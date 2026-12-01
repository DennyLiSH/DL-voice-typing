//! Data management commands for the saved training data feature.
//!
//! Provides listing, deletion (with 5s undo window via `PendingDeletes`),
//! disk usage stats, and audio read access for the WAV + JSON pairs written
//! by `crate::data_saving`.
//!
//! The storage logic (locate / list / soft-delete / undo / startup sweep)
//! lives in `crate::recording_store`; this module keeps only the Tauri
//! adapters (Round 7 P6).

use crate::config::ConfigCache;
use crate::error::CommandError;
use crate::recording_name::{
    EXTENSIONS, JSON_EXT, WAV_EXT, is_valid_stem, resolve_recording, sidecar_path,
};
use crate::recording_store::{
    FailedDelete, PendingDeletes, RecordingEntry, RestoreReport, SoftDeleteOutcome,
    UNDO_WINDOW_SECS, resolve_base, scan_and_collect, soft_delete_files,
};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::ipc::Response;
use tracing::info;

/// Paginated list response.
#[derive(Serialize)]
pub struct RecordingListResponse {
    pub items: Vec<RecordingEntry>,
    /// Total matching count (before pagination).
    pub total: u32,
    /// Sum of WAV + JSON sizes for matching entries (bytes).
    pub total_bytes: u64,
    pub offset: u32,
    pub limit: u32,
    /// Whether `data_saving_path` is non-empty. Distinct from "path exists with files".
    pub path_configured: bool,
}

#[derive(Serialize)]
pub struct DataUsage {
    pub total_bytes: u64,
    pub recording_count: u32,
}

/// Result of a soft-delete batch. `id` is the undo handle returned to the
/// frontend; `moved` counts successful stems (录音条数), not files.
#[derive(Serialize)]
pub struct SoftDeleteBatch {
    pub id: u64,
    pub moved: u32,
    pub failed: Vec<FailedDelete>,
    /// Undo window length in seconds — single source for the frontend
    /// toast countdown (the confirm-copy number flows through the frontend
    /// mirror constant + contract test instead).
    pub undo_window_secs: u64,
}

// ---------------------------------------------------------------------------
// List command
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn list_saved_recordings(
    config_cache: tauri::State<'_, ConfigCache>,
    offset: u32,
    limit: u32,
    query: Option<String>,
) -> Result<RecordingListResponse, CommandError> {
    if limit == 0 {
        return Err(CommandError::validation("limit must be > 0"));
    }

    let config = config_cache.read_cached();
    let path_str = config.data_saving_path.clone();
    let query_lower = query
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());

    // Snapshot the inputs we need inside spawn_blocking (config Arc is Send).
    let config_path = path_str.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<RecordingListResponse, CommandError> {
            let base = match resolve_base(&config_path)? {
                Some(p) => p,
                None => {
                    return Ok(RecordingListResponse {
                        items: Vec::new(),
                        total: 0,
                        total_bytes: 0,
                        offset,
                        limit,
                        path_configured: !config_path.is_empty(),
                    });
                }
            };

            let entries = scan_and_collect(&base, query_lower.as_deref())?;
            let total = entries.len() as u32;
            let total_bytes = entries.iter().map(|e| e.wav_size + e.json_size).sum();

            let offset_us = offset as usize;
            let limit_us = limit as usize;
            let paged: Vec<RecordingEntry> = if offset_us >= entries.len() {
                Vec::new()
            } else {
                entries[offset_us..]
                    .iter()
                    .take(limit_us)
                    .cloned()
                    .collect()
            };

            Ok(RecordingListResponse {
                items: paged,
                total,
                total_bytes,
                offset,
                limit,
                path_configured: true,
            })
        })
        .await;

    match result {
        Ok(inner) => inner,
        Err(join_err) => Err(CommandError::new(
            "TASK",
            format!("list task panicked: {join_err}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// Soft-delete + restore commands (replaces the legacy hard-delete commands
// `delete_recording` / `delete_recordings`; see plan §用户控制权专项 commit 2).
// ---------------------------------------------------------------------------

/// Soft-delete: move each stem's WAV+JSON into `.dl_pending/` and schedule
/// the 5-second undo window. The frontend receives the batch id and shows
/// the undo toast. Process exit / crash = undo window lost; startup sweep
/// (`sweep_pending_dir`) handles residual files.
#[tauri::command]
pub async fn soft_delete_recordings(
    config_cache: tauri::State<'_, ConfigCache>,
    pending: tauri::State<'_, Arc<PendingDeletes>>,
    pipeline: tauri::State<'_, crate::commands::pipeline_state::PipelineState>,
    filenames: Vec<String>,
) -> Result<SoftDeleteBatch, CommandError> {
    let config = config_cache.read_cached();
    let path_str = config.data_saving_path.clone();
    // Clone the Arc out of the State reference before crossing into
    // spawn_blocking (State's borrow cannot move into a 'static closure).
    let pending_arc: Arc<PendingDeletes> = pending.inner().clone();
    // Snapshot the emitter in command scope so the spawn_blocking closure
    // captures it by move (pipeline State's borrow cannot cross into a
    // 'static closure). The emitter is an owned Arc<dyn EventEmitter>
    // (Send + Sync), safe to ship into the detached finalize thread via
    // the `on_finalize` closure.
    let emitter = pipeline.emitter();

    let result = tokio::task::spawn_blocking(move || -> Result<SoftDeleteBatch, CommandError> {
        let base = resolve_base_existing(&path_str)?;
        let SoftDeleteOutcome {
            moved,
            failed,
            pairs,
        } = soft_delete_files(&base, &filenames);
        // Only schedule a timer when there is something to undo.
        let id = if !pairs.is_empty() {
            // The finalize thread emits `pending-deletes-finalized` so the
            // toast can render backend truth instead of guessing via its
            // own setInterval (which drifts under throttled background
            // tabs). The callback fires only when finalize actually
            // consumed the entry — restore wins the race and skips.
            let emitter_for_cb = emitter.clone();
            pending_arc.schedule_with_finalize(
                pairs,
                Some(Arc::new(move |batch_id| {
                    emitter_for_cb.emit(
                        "pending-deletes-finalized",
                        serde_json::json!({ "id": batch_id }),
                    );
                })),
            )
        } else {
            0
        };
        info!(
            target: "data",
            id, moved, failed_count = failed.len(),
            "soft_delete_recordings completed"
        );
        Ok(SoftDeleteBatch {
            id,
            moved,
            failed,
            undo_window_secs: UNDO_WINDOW_SECS,
        })
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(join_err) => Err(CommandError::new(
            "TASK",
            format!("soft delete task panicked: {join_err}"),
        )),
    }
}

/// Restore a soft-delete batch by id. The frontend calls this from the
/// undo-toast click. Returns the full report (restored + failed) so a
/// partial restore is user-visible: failed pairs stay in pending until
/// the startup sweep removes them (deviation #14 — do NOT destroy them
/// eagerly when the restore intent itself failed).
#[tauri::command]
pub async fn restore_pending_delete(
    pending: tauri::State<'_, Arc<PendingDeletes>>,
    id: u64,
) -> Result<RestoreReport, CommandError> {
    pending.inner().restore_with_id(id)
}

#[tauri::command]
pub async fn get_data_usage(
    config_cache: tauri::State<'_, ConfigCache>,
) -> Result<DataUsage, CommandError> {
    let config = config_cache.read_cached();
    let path_str = config.data_saving_path.clone();

    let result = tokio::task::spawn_blocking(move || -> Result<DataUsage, CommandError> {
        let base = match resolve_base(&path_str)? {
            Some(p) => p,
            None => {
                return Ok(DataUsage {
                    total_bytes: 0,
                    recording_count: 0,
                });
            }
        };

        let read_dir = match std::fs::read_dir(&base) {
            Ok(rd) => rd,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::PermissionDenied
                {
                    return Ok(DataUsage {
                        total_bytes: 0,
                        recording_count: 0,
                    });
                }
                return Err(CommandError::new(
                    "IO",
                    format!("failed to read data_saving_path: {e}"),
                ));
            }
        };

        let mut total_bytes: u64 = 0;
        let mut recording_count: u32 = 0;
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_stem(stem) {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            // Only count WAV+JSON pairs that match the timestamp pattern.
            // Orphan WAV (no JSON) is excluded — the JSON is the truth source.
            if !EXTENSIONS.contains(&ext) {
                continue;
            }
            if ext == WAV_EXT {
                let json_sibling = sidecar_path(&base, stem, JSON_EXT);
                if !json_sibling.exists() {
                    continue; // orphan WAV, skip
                }
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            total_bytes = total_bytes.saturating_add(size);
            if ext == JSON_EXT {
                recording_count = recording_count.saturating_add(1);
            }
        }

        Ok(DataUsage {
            total_bytes,
            recording_count,
        })
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(join_err) => Err(CommandError::new(
            "TASK",
            format!("usage task panicked: {join_err}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// Audio read command (replaces asset protocol — see plan review decisions)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn read_recording_audio(
    config_cache: tauri::State<'_, ConfigCache>,
    filename: String,
) -> Result<Response, CommandError> {
    let config = config_cache.read_cached();
    let path_str = config.data_saving_path.clone();

    let result = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, CommandError> {
        let base = resolve_base_existing(&path_str)?;
        let wav = resolve_recording(&base, &filename)?.wav;
        if !wav.exists() {
            return Err(CommandError::new(
                "NOT_FOUND",
                format!("audio file not found: {filename}.wav"),
            ));
        }
        std::fs::read(&wav)
            .map_err(|e| CommandError::new("IO", format!("failed to read {filename}.wav: {e}")))
    })
    .await;

    match result {
        Ok(Ok(bytes)) => Ok(Response::new(bytes)),
        Ok(Err(e)) => Err(e),
        Err(join_err) => Err(CommandError::new(
            "TASK",
            format!("read audio task panicked: {join_err}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve base path and require it to exist (returns NOT_FOUND when missing).
/// Used by commands where an empty result would be misleading (delete, read).
///
/// Sibling of [`crate::recording_store::resolve_base`] — read that doc for
/// the three-resolver comparison table. The two disagree on the empty and
/// whitespace-only paths: this resolver rejects an empty path as
/// `VALIDATION` ("not configured") and a whitespace-only path as
/// `NOT_FOUND` (it is configured-looking but absent on disk), while
/// `resolve_base` answers `Ok(None)` for both.
pub(crate) fn resolve_base_existing(path_str: &str) -> Result<PathBuf, CommandError> {
    if path_str.is_empty() {
        return Err(CommandError::validation(
            "data_saving_path is not configured",
        ));
    }
    let raw = PathBuf::from(path_str);
    if !raw.exists() {
        return Err(CommandError::new(
            "NOT_FOUND",
            "data_saving_path does not exist on disk",
        ));
    }
    raw.canonicalize()
        .map_err(|e| CommandError::io(e, "failed to canonicalize data_saving_path"))
}
