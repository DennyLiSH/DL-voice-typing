//! Transcribe window commands (record-only mode).
//!
//! Six commands per the API contract: `open_transcribe_window`,
//! `transcribe_recording`, `cancel_transcription`, `get_recording_segments`,
//! `get_inject_target`, `inject_transcript_text`. `PendingTranscribe` owns
//! the take-once target HWND and the in-flight cancellation token.
//! Long-running work (Whisper, LLM, clipboard injection) runs in
//! `spawn_blocking`; user-facing outcomes are delivered as
//! `transcription-*` events, while setup-time failures (validation, paths,
//! re-entry) return `CommandError`.

use crate::commands::delivery_controller::{InjectError, WIN32_FOCUS_OPS};
use crate::commands::pipeline_state::PipelineState;
use crate::config::WhisperModel;
use crate::data_saving::RecordingMetadata;
use crate::error::{AppError, CommandError};
use crate::llm::correction::CorrectionOutcome;
use crate::recording_name::resolve_recording;
use crate::speech::Segment;
use crate::util::TakeOnceSlot;
use crate::wav::{WavReadError, read_mono_pcm16_16k};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Manager;
use tracing::{error, info, warn};

/// Shared state for the transcribe window: take-once target HWND and the
/// in-flight transcription cancel token.
pub struct PendingTranscribe {
    /// Foreground HWND captured when the transcribe window opens. Taken by
    /// `inject_transcript_text` (success or failure) and cleared on window
    /// close — a second inject without reopening finds None and errors.
    hwnd: TakeOnceSlot<isize>,
    /// Cancel token for the in-flight transcription; claimed per run.
    cancel_token: TakeOnceSlot<Arc<AtomicBool>>,
}

impl PendingTranscribe {
    pub fn new() -> Self {
        Self {
            hwnd: TakeOnceSlot::new("pt_hwnd"),
            cancel_token: TakeOnceSlot::new("pt_cancel_token"),
        }
    }
}

impl Default for PendingTranscribe {
    fn default() -> Self {
        Self::new()
    }
}

/// Response payload for `get_recording_segments`.
#[derive(Serialize)]
pub struct RecordingSegments {
    segments: Vec<Segment>,
    duration_ms: u32,
    transcription_status: String,
    dropped_blocks: u64,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Open the transcribe window: reject while a transcription is in flight,
/// capture the current foreground HWND (take-once semantics), then show.
#[tauri::command]
pub fn open_transcribe_window(
    app: tauri::AppHandle,
    pt: tauri::State<'_, PendingTranscribe>,
) -> Result<(), CommandError> {
    open_window_impl(&app, &pt)
}

/// Start a transcription for the given recording. Returns after the run
/// completes (or fails to start); progress and results arrive via
/// `transcription-*` events.
#[tauri::command]
pub async fn transcribe_recording(
    pt: tauri::State<'_, PendingTranscribe>,
    ps: tauri::State<'_, PipelineState>,
    filename: String,
    use_llm: bool,
    model: Option<String>,
) -> Result<(), CommandError> {
    let ps_owned = ps.inner().clone();
    transcribe_impl(&pt, ps_owned, filename, use_llm, model).await
}

/// Testable body of `transcribe_recording` (the command only adapts Tauri
/// `State` borrows into owned values).
///
/// The in-flight slot is claimed BEFORE any filesystem work: a Cancel that
/// arrives while this command is still resolving/reading the WAV must find
/// a token to set. With the old claim-after-read order, a fast Cancel
/// errored "没有进行中的转录任务" and the transcription then ran to
/// completion (E2E 2026-09-12). Validation + read live INSIDE the blocking
/// task (a 30-min recording is ~55 MB — the async runtime must not block),
/// so validation errors surface after the slot is released. Release is
/// RAII (`TranscribeSlotGuard`): every exit path — including the future
/// being dropped mid-await — frees the slot.
async fn transcribe_impl(
    pt: &PendingTranscribe,
    ps: PipelineState,
    filename: String,
    use_llm: bool,
    model: Option<String>,
) -> Result<(), CommandError> {
    let token = begin_transcription(pt)?;
    let _slot = TranscribeSlotGuard(pt);
    let token_for_task = token.clone();
    let join = tokio::task::spawn_blocking(move || -> Result<(), CommandError> {
        let base = recordings_base_dir(&ps)?;
        let files = resolve_recording(&base, &filename)?;
        let wav_path = files.wav;
        let json_path = files.json;

        // Per-recording model override: whisper builds resolve to either
        // the global engine or a temporary one; non-whisper builds always
        // use the global engine and reject overrides (they have no
        // WhisperEngine to load).
        #[cfg(feature = "whisper")]
        let resolved = resolve_request_engine(&ps, model.as_deref())?;
        #[cfg(feature = "whisper")]
        let (engine, model_used): (
            &dyn crate::speech::SpeechEngine,
            Option<&WhisperModel>,
        ) = match &resolved {
            RequestEngine::Default(arc) => (arc.as_ref(), None),
            RequestEngine::Override { engine, model } => (engine.as_ref(), Some(model)),
        };
        #[cfg(not(feature = "whisper"))]
        let default_engine_arc = ps.engine();
        #[cfg(not(feature = "whisper"))]
        let (engine, model_used): (
            &dyn crate::speech::SpeechEngine,
            Option<&WhisperModel>,
        ) = {
            if model.is_some() {
                return Err(CommandError::validation(
                    "按次模型覆盖在未启用 whisper 的构建中不可用",
                ));
            }
            (default_engine_arc.as_ref(), None)
        };

        // Cancel gate after the (potentially long, override) model load:
        // a Cancel issued during load must not run transcription on top.
        if token_for_task.load(Ordering::Relaxed) {
            info!("transcription_cancelled_after_model_load: {filename}");
            ps.emitter().emit(
                "transcription-cancelled",
                serde_json::json!({"filename": filename}),
            );
            return Ok(());
        }

        let (samples, _duration_ms) = read_wav_samples(&wav_path)?;
        run_transcription(
            &ps,
            engine,
            &json_path,
            &filename,
            &samples,
            use_llm,
            token_for_task,
            model_used,
        );
        Ok(())
    })
    .await;
    match join {
        Ok(result) => result,
        Err(join_err) => Err(CommandError::new(
            "INTERNAL",
            format!("transcription task failed: {join_err}"),
        )),
    }
}

/// Cancel the in-flight transcription. Errors when nothing is running.
#[tauri::command]
pub fn cancel_transcription(pt: tauri::State<'_, PendingTranscribe>) -> Result<(), CommandError> {
    cancel_in_flight(&pt)
}

/// Testable core of `cancel_transcription`: set the in-flight token, or
/// error when no transcription is running (shared with tests).
fn cancel_in_flight(pt: &PendingTranscribe) -> Result<(), CommandError> {
    match pt.cancel_token.snapshot() {
        Some(token) => {
            token.store(true, Ordering::SeqCst);
            Ok(())
        }
        // The fold maps a poisoned lock to None — a sync failure must
        // not masquerade as "nothing is running" (LOCK, not STATE).
        None if pt.cancel_token.is_poisoned() => {
            Err(CommandError::lock("cancel token lock poisoned"))
        }
        None => Err(CommandError::state("没有进行中的转录任务")),
    }
}

/// Return the stored segments and metadata for a recording.
#[tauri::command]
pub fn get_recording_segments(
    ps: tauri::State<'_, PipelineState>,
    filename: String,
) -> Result<RecordingSegments, CommandError> {
    let base = recordings_base_dir(&ps)?;
    let json_path = resolve_recording(&base, &filename)?.json;
    let metadata =
        crate::data_saving::load_metadata_lenient(&json_path).map_err(metadata_load_error)?;
    Ok(segments_from_metadata(&metadata))
}

/// Return the window title of the inject target. The HWND is captured at
/// window open (take-once); the title and window validity are read live on
/// each call (read-only peek — never consumes the HWND). `None` when the
/// target was never captured, was already consumed by an inject, or the
/// window no longer exists.
#[tauri::command]
pub fn get_inject_target(
    pt: tauri::State<'_, PendingTranscribe>,
) -> Result<Option<String>, CommandError> {
    Ok(peek_inject_target(&pt))
}

fn peek_inject_target(pt: &PendingTranscribe) -> Option<String> {
    // Copy the HWND out and drop the guard before any Win32 call — same
    // lock discipline as the inject path's take-then-call (GetWindowTextW
    // sends WM_GETTEXT and can block).
    let hwnd: isize = pt.hwnd.snapshot()?;
    if crate::win32::is_window_valid(hwnd) {
        crate::win32::get_window_title(hwnd)
    } else {
        None
    }
}

/// Inject text into the window that was foreground when the transcribe
/// window opened. Fallback: leave the text in the clipboard with a warning
/// when the target window is gone or cannot be focused. After the delivery
/// attempt (success or clipboard fallback), the recording JSON `final_text`
/// is updated with the injected text — write failure is logged, not fatal,
/// because the delivery already happened and cannot be rolled back.
#[tauri::command]
pub async fn inject_transcript_text(
    pt: tauri::State<'_, PendingTranscribe>,
    ps: tauri::State<'_, PipelineState>,
    filename: String,
    text: String,
) -> Result<(), CommandError> {
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err(CommandError::validation("粘贴文本不能为空"));
    }
    // Validate the filename BEFORE consuming the take-once HWND.
    let base = recordings_base_dir(&ps)?;
    let json_path = resolve_recording(&base, &filename)?.json;
    let hwnd = pt.hwnd.take();
    let Some(hwnd) = hwnd else {
        return Err(CommandError::state(
            "目标窗口句柄已失效，请重新打开转录窗口",
        ));
    };
    let ps_owned = ps.inner().clone();
    let text_for_task = trimmed.clone();
    let inject_result = ps_owned
        .delivery()
        .inject_to_hwnd(hwnd, &text_for_task, &WIN32_FOCUS_OPS)
        .await
        .map_err(inject_error_to_command);
    if let Err(e) = write_final_text(&json_path, &trimmed) {
        warn!("transcribe inject: final_text write failed for {filename}: {e}");
    }
    inject_result
}

/// Persist the injected text as `final_text` in the recording JSON,
/// preserving the existing transcription / llm_corrected fields.
fn write_final_text(json_path: &Path, text: &str) -> Result<(), CommandError> {
    let metadata = crate::data_saving::load_metadata(json_path)
        .map_err(|e| CommandError::io(e, "failed to read recording metadata"))?;
    crate::data_saving::set_transcription_result(
        json_path,
        metadata.transcription.as_deref().unwrap_or(""),
        metadata.llm_corrected.as_deref(),
        Some(text),
    )
    .map_err(CommandError::from)
}

// ---------------------------------------------------------------------------
// Window lifecycle helpers
// ---------------------------------------------------------------------------

/// Shared open logic for the command and the tray menu entry.
pub(crate) fn open_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pt: &PendingTranscribe,
) -> Result<(), CommandError> {
    // Reject re-entry while a transcription is in flight.
    if pt.cancel_token.snapshot().is_some() {
        return Err(CommandError::state("转录进行中，请等待完成或取消"));
    }
    // Capture the target HWND BEFORE showing our window (which would steal
    // the foreground). Overwrites any stale handle from a previous session.
    let hwnd = crate::win32::get_foreground_hwnd();
    pt.hwnd.replace(hwnd);
    let win = app
        .get_webview_window("transcribe")
        .ok_or_else(|| CommandError::state("转录窗口未初始化"))?;
    win.show()
        .map_err(|e| CommandError::state(format!("显示转录窗口失败: {e}")))?;
    let _ = win.set_focus();
    Ok(())
}

/// Window closed: cancel any in-flight transcription, clear the HWND so
/// later injects are rejected until the window is reopened.
pub(crate) fn on_transcribe_window_closed(pt: &PendingTranscribe) {
    pt.hwnd.clear();
    if let Some(token) = pt.cancel_token.take() {
        token.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Transcription task
// ---------------------------------------------------------------------------

/// Claim the in-flight slot, returning the fresh cancel token.
fn begin_transcription(pt: &PendingTranscribe) -> Result<Arc<AtomicBool>, CommandError> {
    let token = Arc::new(AtomicBool::new(false));
    if !pt.cancel_token.claim(token.clone()) {
        // claim folds a poisoned lock into "occupied" — a sync failure
        // must not masquerade as "another task is running".
        if pt.cancel_token.is_poisoned() {
            return Err(CommandError::lock("cancel token lock poisoned"));
        }
        return Err(CommandError::state("已有转录任务进行中，请等待完成或取消"));
    }
    Ok(token)
}

/// Release the in-flight slot (called after the task finishes for any reason).
fn end_transcription(pt: &PendingTranscribe) {
    pt.cancel_token.clear();
}

/// RAII release for the in-flight slot: Drop runs on every exit path,
/// including the command future being dropped mid-await (e.g. window
/// closed) — the manual post-await call could not cover that.
struct TranscribeSlotGuard<'a>(&'a PendingTranscribe);

impl Drop for TranscribeSlotGuard<'_> {
    fn drop(&mut self) {
        end_transcription(self.0);
    }
}

/// Which engine a transcription request should run on (pure resolution,
/// no engine construction). `models_base` is injected for testability;
/// production passes `config::models_dir()`.
#[derive(Debug, PartialEq, Eq)]
enum EngineChoice {
    /// The globally loaded engine (current behavior).
    Default,
    /// Load a fresh engine for this recording only.
    Override(WhisperModel),
}

/// The resolved engine a request will run on. `Default` holds the
/// shared global engine; `Override` owns a temporary engine loaded for
/// this recording only (dropped when the request ends).
enum RequestEngine {
    Default(std::sync::Arc<dyn crate::speech::SpeechEngine>),
    #[cfg(feature = "whisper")]
    Override {
        engine: std::sync::Arc<crate::speech::whisper::WhisperEngine>,
        model: WhisperModel,
    },
}

fn resolve_transcribe_engine(
    config_model: &WhisperModel,
    requested: Option<&str>,
    models_base: &Path,
) -> Result<EngineChoice, CommandError> {
    let Some(id) = requested else {
        return Ok(EngineChoice::Default);
    };
    if id == config_model.to_id() {
        return Ok(EngineChoice::Default);
    }
    let model = WhisperModel::parse_id(id).map_err(|e| CommandError::validation(e.to_string()))?;
    let path = models_base.join(model.filename().as_ref());
    if !path.is_file() {
        return Err(CommandError::validation(format!(
            "所选模型未下载：{}",
            model.filename()
        )));
    }
    Ok(EngineChoice::Override(model))
}

/// Resolve + (for overrides) load the engine for one transcription
/// request. Whisper builds only; the non-whisper arm in the caller
/// degrades to the global engine with a validation error on override.
#[cfg(feature = "whisper")]
fn resolve_request_engine(
    ps: &crate::commands::pipeline_state::PipelineState,
    requested: Option<&str>,
) -> Result<RequestEngine, CommandError> {
    let config_model = ps.config_cache().read_cached().whisper_model.clone();
    match resolve_transcribe_engine(&config_model, requested, &crate::config::models_dir())? {
        EngineChoice::Default => Ok(RequestEngine::Default(ps.engine())),
        EngineChoice::Override(model) => {
            let language = ps.config_cache().read_cached().language;
            // Invariant: the is_file gate in resolve_transcribe_engine uses
            // `models_base.join(filename())` with production models_dir(),
            // byte-identical to model_path_for_size. Keep the two
            // constructions in sync if either ever changes (validate-A /
            // load-B divergence guard, 2026-09-27 Iter2 Stage 5).
            let engine = crate::speech::whisper_factory::WhisperEngineFactory::create(
                crate::config::model_path_for_size(&model),
                language,
            );
            if let Err(e) = engine.load_model() {
                error!("transcribe: override model load failed: {e}");
                return Err(CommandError::new(
                    "MODEL_LOAD",
                    format!("模型加载失败：{e}"),
                ));
            }
            Ok(RequestEngine::Override { engine, model })
        }
    }
}

/// The blocking transcription body. All user-facing outcomes are emitted as
/// events; this function never returns an error to the command layer.
#[allow(clippy::too_many_arguments)] // 8 args; merging engine+model_used into a struct obscures the call-site pairing with samples+json_path+filename+cancel.
fn run_transcription(
    ps: &PipelineState,
    engine: &dyn crate::speech::SpeechEngine,
    json_path: &Path,
    filename: &str,
    samples: &[f32],
    use_llm: bool,
    cancel: Arc<AtomicBool>,
    model_used: Option<&WhisperModel>,
) {
    info!("transcription_requested: {filename} use_llm={use_llm}");
    let emitter = ps.emitter();
    let progress: Box<dyn Fn(u8) + Send + Sync> = Box::new(move |p: u8| {
        emitter.emit(
            "transcription-progress",
            serde_json::json!({"percent": p, "stage": "whisper"}),
        );
    });

    let result = engine.transcribe_with_segments_sync(samples, cancel.clone(), progress);

    if cancel.load(Ordering::Relaxed) {
        info!("transcription_cancelled: {filename}");
        ps.emitter().emit(
            "transcription-cancelled",
            serde_json::json!({"filename": filename}),
        );
        return;
    }

    let segments = match result {
        Ok(s) => s,
        Err(e) => {
            error!("transcription failed for {filename}: {e}");
            ps.emitter().emit(
                "transcription-error",
                serde_json::json!({"message": "转录失败，请查看日志"}),
            );
            return;
        }
    };

    let transcription: String = segments.iter().map(|s| s.text.as_str()).collect();
    let llm_corrected = if use_llm {
        match run_llm_correction(ps, &transcription) {
            Some(outcome) if outcome.used_llm => Some(outcome.text),
            Some(_) => {
                // The correction failed — the raw transcription is kept
                // and the user gets the fixed Chinese summary (the
                // redacted English detail went to the log inside
                // `llm::correction::correct_with_fallback`).
                ps.emitter().emit(
                    "transcription-error",
                    serde_json::json!({
                        "message": crate::llm::correction::LLM_FALLBACK_USER_MSG
                    }),
                );
                None
            }
            None => None,
        }
    } else {
        None
    };

    if let Err(e) = crate::data_saving::set_segment_result(
        json_path,
        &segments,
        &transcription,
        llm_corrected.as_deref(),
        model_used,
    ) {
        error!("transcribe: failed to write results for {filename}: {e}");
        ps.emitter().emit(
            "transcription-error",
            serde_json::json!({"message": "转录结果写入失败"}),
        );
        return;
    }
    ps.emitter().emit(
        "transcription-done",
        serde_json::json!({"filename": filename}),
    );
}

/// Run LLM correction on the merged transcription.
/// `None` = LLM not attempted (disabled or incomplete config);
/// `Some(outcome)` = attempted — `outcome.used_llm` tells whether the
/// correction succeeded (the caller keeps the raw transcription when it
/// did not).
///
/// The corrector resolution + correction + fallback live in
/// `llm::correction`, shared with the classic pipeline — including the
/// cache write-back policy (the transcribe window writes the rebuilt
/// corrector back into the shared slot, so the next classic session
/// benefits from it).
fn run_llm_correction(ps: &PipelineState, text: &str) -> Option<CorrectionOutcome> {
    let cfg = ps.config_cache().read_cached();
    if !cfg.llm_enabled
        || cfg.llm_api_url.is_empty()
        || cfg.llm_api_key.is_empty()
        || cfg.llm_model.is_empty()
    {
        return None;
    }
    ps.emitter().emit(
        "transcription-progress",
        serde_json::json!({"percent": 100, "stage": "llm"}),
    );
    // The LLM API key stays in-process — never logged, never sent to the
    // frontend.
    //
    // Lock-window + poison + config-source protocol: see `llm::correction` module doc.
    let outcome = ps
        .with_cached_llm(|slot| {
            crate::llm::correction::correct_locked(
                slot,
                &cfg.llm_api_url,
                &cfg.llm_api_key,
                &cfg.llm_model,
                text,
            )
        })
        .unwrap_or_else(|| {
            crate::llm::correction::poison_outcome_uncached(
                &cfg.llm_api_url,
                &cfg.llm_api_key,
                &cfg.llm_model,
                text,
            )
        });
    Some(outcome)
}

// ---------------------------------------------------------------------------
// Injection
// ---------------------------------------------------------------------------

/// Map the detached-delivery domain error to command-layer `CommandError`.
/// The two Chinese messages are a byte-identical frontend contract
/// (toast display) — guarded by test_inject_error_messages_byte_identical.
fn inject_error_to_command(e: InjectError) -> CommandError {
    match e {
        InjectError::WindowGone => {
            CommandError::state("目标窗口已关闭，文本已复制到剪贴板，请尽快粘贴并覆盖")
        }
        InjectError::FocusFailed => {
            CommandError::state("无法聚焦目标窗口，文本已复制到剪贴板，请尽快粘贴并覆盖")
        }
        InjectError::Clipboard(e) => CommandError::from(e),
    }
}

// ---------------------------------------------------------------------------
// WAV + path helpers
// ---------------------------------------------------------------------------

/// Base directory for recordings. MUST be canonicalized: `resolve_recording`
/// compares the canonicalized child (which carries the `\\?\` verbatim
/// prefix on Windows) with `starts_with(base)` — a raw-string base never
/// matches, so every existing file would be rejected as "path escapes".
///
/// A thin adapter over [`crate::recording_store::resolve_base`] with its
/// own emptiness rule (`trim().is_empty()`): whitespace-only counts as
/// unset here, and `None` is re-mapped to a `VALIDATION` error with a
/// Chinese message. It therefore answers `Err` where `resolve_base`
/// answers `Ok(None)`. Read `resolve_base`'s doc for the three-resolver
/// comparison table; its sibling
/// `commands::data_management_cmd::resolve_base_existing` uses yet
/// another rule (`is_empty()`, so whitespace-only becomes `NOT_FOUND`).
/// The three are deliberately not merged.
fn recordings_base_dir(ps: &PipelineState) -> Result<PathBuf, CommandError> {
    let cfg = ps.config_cache().read_cached();
    if cfg.data_saving_path.trim().is_empty() {
        return Err(CommandError::validation("未设置数据保存路径"));
    }
    match crate::recording_store::resolve_base(&cfg.data_saving_path)? {
        Some(base) => Ok(base),
        None => Err(CommandError::validation("数据保存路径不存在")),
    }
}

/// Read a 16kHz mono 16-bit PCM WAV into f32 samples, validating the header.
/// Returns (samples, duration_ms). Byte-format knowledge (chunk walk,
/// lenient lengths, format checks) lives in `wav::read_mono_pcm16_16k`;
/// this wrapper only maps the read error to the user-facing message. The
/// mapping is an exhaustive match with no wildcard arm — a new
/// `WavReadError` variant is a compile error here, forcing the new failure
/// mode to get a reviewed message.
fn read_wav_samples(path: &Path) -> Result<(Vec<f32>, u32), CommandError> {
    let bytes = std::fs::read(path).map_err(|e| CommandError::io(e, "failed to read recording"))?;
    match read_mono_pcm16_16k(&bytes) {
        Ok(result) => Ok(result),
        Err(WavReadError::TooShort) => Err(CommandError::validation("录音文件损坏（头部不完整）")),
        Err(WavReadError::NotWav) => Err(CommandError::validation("录音文件损坏（非 WAV 格式）")),
        Err(WavReadError::UnsupportedFormat) => Err(CommandError::validation(
            "录音格式不支持（需要 16kHz 单声道 16-bit PCM）",
        )),
        Err(WavReadError::MissingDataChunk) => {
            Err(CommandError::validation("录音文件损坏（缺少 data 块）"))
        }
        Err(WavReadError::OddDataLength) => {
            Err(CommandError::validation("录音文件损坏（数据长度为奇数）"))
        }
    }
}

/// Lenient metadata → RecordingSegments mapping: missing fields get
/// defaults (classic recordings lack segments/status/dropped_blocks).
/// The metadata itself is read by the data layer
/// (`data_saving::load_metadata_lenient`), which tolerates field values
/// that do not fit the schema.
fn segments_from_metadata(metadata: &RecordingMetadata) -> RecordingSegments {
    let duration_ms = metadata
        .duration_seconds
        .map(|s| (s * 1000.0).round().min(u32::MAX as f64) as u32)
        .unwrap_or(0);
    RecordingSegments {
        segments: metadata.segments.clone(),
        duration_ms,
        transcription_status: metadata
            .transcription_status
            .clone()
            .unwrap_or_else(|| "pending".to_string()),
        dropped_blocks: metadata.dropped_blocks,
    }
}

/// Map a metadata load failure to the user-facing context that keeps the
/// two failure modes apart: an I/O failure is a read problem, a JSON
/// failure is a parse problem.
fn metadata_load_error(e: AppError) -> CommandError {
    match e {
        AppError::Io(e) => CommandError::io(e, "failed to read recording metadata"),
        AppError::Json(e) => CommandError::io(e, "failed to parse recording metadata"),
        other => CommandError::io(other, "failed to read recording metadata"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::clipboard::MockClipboard;
    use crate::commands::record_only_session::RecordOnlySession;

    use crate::commands::{EventEmitter, MockEmitter};
    use crate::config::{AppConfig, ConfigCache};
    use crate::llm::MockCorrector;

    use crate::speech::mock::MockEngine;

    fn build_ps(
        config: AppConfig,
        corrector: Option<Arc<dyn crate::llm::TextCorrector>>,
    ) -> (PipelineState, Arc<MockEmitter>, Arc<MockClipboard>) {
        let emitter = Arc::new(MockEmitter::new());
        let clipboard = Arc::new(MockClipboard::new());
        let ps = crate::commands::pipeline_state::TestComponents::default()
            .with_engine(Arc::new(MockEngine::new("测试转录文本")))
            .with_clipboard(clipboard.clone())
            .with_config_cache(ConfigCache::new(config))
            .with_cached_llm(Arc::new(Mutex::new(corrector)))
            .with_emitter(emitter.clone() as Arc<dyn EventEmitter>)
            .build();
        (ps, emitter, clipboard)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dl-vt-transcribe-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());
        dir
    }

    fn event_names(emitter: &MockEmitter) -> Vec<String> {
        emitter.take_events().into_iter().map(|(e, _)| e).collect()
    }

    // --- WAV reading ---

    #[test]
    fn test_read_wav_samples_valid() {
        let dir = temp_dir("wav-valid");
        let rec = crate::streaming_recorder::StreamingRecorder::start(&dir, 16_000);
        assert!(rec.is_ok());
        let Some(mut rec) = rec.ok() else { return };
        rec.push_samples(&vec![0.5f32; 16000]);
        let info = rec.finalize();
        assert!(info.is_ok());
        let Some(info) = info.ok() else { return };

        let read = read_wav_samples(&info.wav_path);
        assert!(read.is_ok());
        let Ok((samples, duration_ms)) = read else {
            return;
        };
        assert_eq!(samples.len(), 16000);
        assert_eq!(duration_ms, 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_wav_samples_rejects_bad_magic() {
        let dir = temp_dir("wav-magic");
        let path = dir.join("bad.wav");
        assert!(std::fs::write(&path, [0u8; 100]).is_ok());
        assert!(read_wav_samples(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_wav_samples_rejects_too_small() {
        let dir = temp_dir("wav-small");
        let path = dir.join("small.wav");
        assert!(std::fs::write(&path, [0u8; 10]).is_ok());
        assert!(read_wav_samples(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_wav_samples_rejects_wrong_rate() {
        let dir = temp_dir("wav-rate");
        let path = dir.join("rate.wav");
        let mut bytes = vec![0u8; 44];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WAVE");
        // The chunk id and size must be present: the reader walks the chunk
        // list, so without them the walk finds no `fmt ` chunk at all and
        // this fixture would fail for the wrong reason (missing fmt rather
        // than the sample rate under test).
        bytes[12..16].copy_from_slice(b"fmt ");
        bytes[16..20].copy_from_slice(&16u32.to_le_bytes()); // fmt body size
        bytes[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
        bytes[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
        bytes[24..28].copy_from_slice(&8_000u32.to_le_bytes()); // wrong rate
        bytes[34..36].copy_from_slice(&16u16.to_le_bytes());
        bytes[36..40].copy_from_slice(b"data");
        assert!(std::fs::write(&path, &bytes).is_ok());
        assert!(read_wav_samples(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Behavior-level RED test (Round 7 R13): a third-party WAV whose data
    /// chunk is preceded by a LIST/INFO chunk must still be readable. The
    /// old reader assumed a fixed 44-byte header and rejected this layout
    /// with "缺少 data 块".
    #[test]
    fn read_wav_samples_accepts_a_leading_list_chunk() {
        let dir = temp_dir("wav-list");
        let path = dir.join("list.wav");
        let samples_in: [i16; 5] = [100, -200, 300, -400, 500];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&[0u8; 4]); // patched below
        bytes.extend_from_slice(b"WAVE");
        // fmt chunk (16-byte PCM mono 16kHz 16-bit)
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&16_000u32.to_le_bytes());
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        // LIST/INFO chunk between fmt and data (26-byte even payload, no pad)
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&26u32.to_le_bytes());
        bytes.extend_from_slice(b"INFOISFT0123456789abcdefgh");
        // data chunk
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&((samples_in.len() * 2) as u32).to_le_bytes());
        for s in &samples_in {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let riff = (bytes.len() as u32 - 8).to_le_bytes();
        bytes[4..8].copy_from_slice(&riff);
        assert!(std::fs::write(&path, &bytes).is_ok());

        let read = read_wav_samples(&path);
        assert!(
            read.is_ok(),
            "WAV with a LIST chunk before data must be accepted, got: {:?}",
            read.as_ref().err().map(|e| e.message.clone())
        );
        let Ok((samples, duration_ms)) = read else {
            return;
        };
        let expected: Vec<f32> = samples_in.iter().map(|&s| s as f32 / 32768.0).collect();
        assert_eq!(samples, expected, "samples must match one for one");
        assert_eq!(duration_ms, 0); // 5 samples * 1000 / 16000 = 0 (int div)
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pin the five user-facing messages byte-for-byte: one assertion per
    /// `WavReadError` variant, each driving `read_wav_samples` through a
    /// purpose-built malformed file.
    #[test]
    fn read_wav_samples_reports_each_user_facing_message() {
        fn err_message(read: Result<(Vec<f32>, u32), CommandError>) -> String {
            match read {
                Err(e) => e.message,
                Ok(_) => panic!("expected an error"),
            }
        }
        let dir = temp_dir("wav-messages");

        // TooShort — fewer than 12 bytes.
        let path = dir.join("short.wav");
        assert!(std::fs::write(&path, [0u8; 10]).is_ok());
        assert_eq!(
            err_message(read_wav_samples(&path)),
            "录音文件损坏（头部不完整）"
        );

        // NotWav — 12+ bytes, wrong magic.
        let path = dir.join("magic.wav");
        assert!(std::fs::write(&path, [0u8; 100]).is_ok());
        assert_eq!(
            err_message(read_wav_samples(&path)),
            "录音文件损坏（非 WAV 格式）"
        );

        // UnsupportedFormat — fmt fields outside 16kHz mono 16-bit PCM
        // (sample rate 8kHz, canonical 44-byte layout otherwise).
        let path = dir.join("rate.wav");
        let mut bytes = vec![0u8; 44];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WAVE");
        bytes[12..16].copy_from_slice(b"fmt "); // chunk id (walked, not fixed-offset)
        bytes[16..20].copy_from_slice(&16u32.to_le_bytes()); // fmt size
        bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
        bytes[22..24].copy_from_slice(&1u16.to_le_bytes());
        bytes[24..28].copy_from_slice(&8_000u32.to_le_bytes()); // wrong rate
        bytes[34..36].copy_from_slice(&16u16.to_le_bytes());
        bytes[36..40].copy_from_slice(b"data");
        assert!(std::fs::write(&path, &bytes).is_ok());
        assert_eq!(
            err_message(read_wav_samples(&path)),
            "录音格式不支持（需要 16kHz 单声道 16-bit PCM）"
        );

        // MissingDataChunk — a valid fmt but no data chunk.
        let path = dir.join("no-data.wav");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&28u32.to_le_bytes()); // 36 total - 8
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&16_000u32.to_le_bytes());
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        assert!(std::fs::write(&path, &bytes).is_ok());
        assert_eq!(
            err_message(read_wav_samples(&path)),
            "录音文件损坏（缺少 data 块）"
        );

        // OddDataLength — data chunk whose effective length is odd.
        let path = dir.join("odd.wav");
        let mut bytes = vec![0u8; 44];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WAVE");
        bytes[12..16].copy_from_slice(b"fmt "); // chunk id (walked, not fixed-offset)
        bytes[16..20].copy_from_slice(&16u32.to_le_bytes()); // fmt size
        bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
        bytes[22..24].copy_from_slice(&1u16.to_le_bytes());
        bytes[24..28].copy_from_slice(&16_000u32.to_le_bytes());
        bytes[34..36].copy_from_slice(&16u16.to_le_bytes());
        bytes[36..40].copy_from_slice(b"data");
        bytes[40..44].copy_from_slice(&1u32.to_le_bytes()); // odd declared size
        bytes.push(0x7F); // one actual byte → effective length 1
        assert!(std::fs::write(&path, &bytes).is_ok());
        assert_eq!(
            err_message(read_wav_samples(&path)),
            "录音文件损坏（数据长度为奇数）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Cancel token lifecycle ---

    #[test]
    fn test_begin_transcription_rejects_reentry() {
        let pt = PendingTranscribe::new();
        let first = begin_transcription(&pt);
        assert!(first.is_ok());
        let second = begin_transcription(&pt);
        assert!(second.is_err());
        end_transcription(&pt);
        let third = begin_transcription(&pt);
        assert!(third.is_ok());
    }

    /// Regression (2026-11-16 audit, A1): a poisoned cancel-token lock
    /// must surface as the LOCK error code, not a misleading "no
    /// transcription running" STATE. Pre-migration code (before the
    /// TakeOnceSlot migration) returned exactly this LOCK message.
    #[test]
    fn cancel_in_flight_reports_lock_when_slot_poisoned() {
        let pt = PendingTranscribe::new();
        pt.cancel_token.poison_for_tests();
        let err = cancel_in_flight(&pt).expect_err("a poisoned lock must error");
        assert_eq!(err.code, "LOCK");
        assert_eq!(err.message, "cancel token lock poisoned");
    }

    /// Regression (A1, begin side): claim folding a poisoned lock into
    /// "occupied" must surface as LOCK, not "another task is running".
    #[test]
    fn begin_transcription_reports_lock_when_slot_poisoned() {
        let pt = PendingTranscribe::new();
        pt.cancel_token.poison_for_tests();
        let err = begin_transcription(&pt).expect_err("a poisoned lock must error");
        assert_eq!(err.code, "LOCK");
        assert_eq!(err.message, "cancel token lock poisoned");
    }

    #[test]
    fn test_slot_guard_releases_on_drop() {
        let pt = PendingTranscribe::new();
        let _token = begin_transcription(&pt).expect("first claim succeeds");
        {
            let _slot = TranscribeSlotGuard(&pt);
        } // guard dropped here — must free the slot
        let again = begin_transcription(&pt);
        assert!(again.is_ok(), "slot must be free after guard drop");
    }

    #[test]
    fn test_cancel_token_set_on_window_close() {
        let pt = PendingTranscribe::new();
        let token = begin_transcription(&pt);
        assert!(token.is_ok());
        let Some(token) = token.ok() else { return };
        assert!(!token.load(Ordering::Relaxed));
        on_transcribe_window_closed(&pt);
        assert!(token.load(Ordering::Relaxed));
        // After close, cancel reports nothing in flight.
        assert!(pt.cancel_token.snapshot().is_none());
    }

    // --- fast-cancel race (P3 E2E fix): the in-flight slot must be claimed
    // before the command's first await point, so a Cancel issued right after
    // the command starts finds a token — instead of erroring
    // "没有进行中的转录任务" while the WAV read/validation is still in
    // flight and letting the transcription run to completion. ---

    #[tokio::test]
    async fn fast_cancel_after_command_start_aborts_transcription() {
        let dir = temp_dir("fast-cancel");
        // A real finalized recording (valid WAV) + pending JSON.
        let rec = crate::streaming_recorder::StreamingRecorder::start(&dir, 16_000);
        assert!(rec.is_ok());
        let Some(mut rec) = rec.ok() else { return };
        rec.push_samples(&vec![0.5f32; 16000]);
        let info = rec.finalize();
        assert!(info.is_ok());
        let info = match info {
            Ok(i) => i,
            Err(_) => return,
        };
        let json_path = dir.join(format!("{}.json", info.stem));
        assert!(
            crate::data_saving::atomic_write_json(
                &json_path,
                &serde_json::json!({
                    "transcription": serde_json::Value::Null,
                    "llm_corrected": serde_json::Value::Null,
                    "segments": [],
                    "transcription_status": "pending",
                    "source": "record_only",
                    "dropped_blocks": 0,
                })
            )
            .is_ok()
        );

        let cfg = AppConfig {
            data_saving_path: dir.to_string_lossy().to_string(),
            ..Default::default()
        };
        let (ps, emitter, _) = build_ps(cfg, None);
        let pt = Arc::new(PendingTranscribe::new());
        let pt_for_task = Arc::clone(&pt);
        let stem = info.stem.clone();

        let handle =
            tokio::spawn(async move { transcribe_impl(&pt_for_task, ps, stem, false, None).await });

        // Scheduler passes until the impl has claimed the slot: the claim
        // is the FIRST statement, so this resolves within a couple of
        // yields — long before the blocking task's read could matter.
        let mut claimed = false;
        for _ in 0..1000 {
            tokio::task::yield_now().await;
            if pt.cancel_token.snapshot().is_some() {
                claimed = true;
                break;
            }
        }
        assert!(claimed, "slot must be claimed before the first await");

        // Cancel while the blocking task is still starting / validating.
        let cancelled = match cancel_in_flight(&pt) {
            Ok(()) => true,
            Err(_) => false,
        };
        assert!(cancelled, "cancel must find the in-flight token");

        let joined = match handle.await {
            Ok(r) => r,
            Err(_) => return,
        };
        assert!(joined.is_ok());

        let events = event_names(&emitter);
        assert!(events.iter().any(|e| e == "transcription-cancelled"));
        assert!(!events.iter().any(|e| e == "transcription-done"));
        // JSON stays pending (cancel leaves the recording re-transcribable).
        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let content = match content {
            Ok(c) => c,
            Err(_) => return,
        };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["transcription_status"], "pending");
        // Slot released after the command finishes: a new run can start.
        assert!(begin_transcription(&pt).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn transcribe_validation_failure_releases_slot_and_errors() {
        let dir = temp_dir("transcribe-bad-wav");
        let cfg = AppConfig {
            data_saving_path: dir.to_string_lossy().to_string(),
            ..Default::default()
        };
        let (ps, _emitter, _) = build_ps(cfg, None);
        let pt = PendingTranscribe::new();

        // Valid stem, missing wav file → the read fails inside the task.
        let result = transcribe_impl(&pt, ps, "2026-08-18_10-30-00".to_string(), false, None).await;
        assert!(result.is_err());
        // The slot must be free again (window-open guard / next run).
        assert!(begin_transcription(&pt).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_window_close_clears_hwnd() {
        let pt = PendingTranscribe::new();
        pt.hwnd.replace(12345);
        on_transcribe_window_closed(&pt);
        assert!(pt.hwnd.snapshot().is_none());
    }

    // --- run_transcription ---

    fn write_pending_json(dir: &Path, stem: &str) -> PathBuf {
        let json_path = dir.join(format!("{stem}.json"));
        let metadata = serde_json::json!({
            "transcription": serde_json::Value::Null,
            "llm_corrected": serde_json::Value::Null,
            "segments": [],
            "transcription_status": "pending",
            "source": "record_only",
            "dropped_blocks": 0,
        });
        assert!(crate::data_saving::atomic_write_json(&json_path, &metadata).is_ok());
        json_path
    }

    #[test]
    fn test_run_transcription_happy_path() {
        let dir = temp_dir("run-happy");
        let (ps, emitter, _) = build_ps(AppConfig::default(), None);
        let json_path = write_pending_json(&dir, "2026-08-18_10-00-00");
        let samples = vec![0.0f32; 16000];

        run_transcription(
            &ps,
            ps.engine().as_ref(),
            &json_path,
            "2026-08-18_10-00-00",
            &samples,
            false,
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let events = event_names(&emitter);
        assert!(events.iter().any(|e| e == "transcription-done"));
        assert!(!events.iter().any(|e| e == "transcription-error"));

        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let Ok(content) = content else { return };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["transcription_status"], "done");
        assert_eq!(parsed["transcription"], "测试转录文本");
        assert!(parsed["segments"].is_array());
        assert_eq!(parsed["segments"].as_array().map(|a| a.len()), Some(1));
        assert!(parsed["llm_corrected"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_run_transcription_cancelled_keeps_pending() {
        let dir = temp_dir("run-cancel");
        let (ps, emitter, _) = build_ps(AppConfig::default(), None);
        let json_path = write_pending_json(&dir, "2026-08-18_10-00-01");
        let samples = vec![0.0f32; 16000];
        // Pre-set cancel token: engine aborts immediately.
        let cancel = Arc::new(AtomicBool::new(true));

        run_transcription(
            &ps,
            ps.engine().as_ref(),
            &json_path,
            "2026-08-18_10-00-01",
            &samples,
            false,
            cancel,
            None,
        );

        let events = event_names(&emitter);
        assert!(events.iter().any(|e| e == "transcription-cancelled"));
        assert!(!events.iter().any(|e| e == "transcription-done"));
        // JSON untouched: status stays pending, no segments written.
        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let Ok(content) = content else { return };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["transcription_status"], "pending");
        assert!(parsed["transcription"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_run_transcription_with_llm_correction() {
        let dir = temp_dir("run-llm");
        let cfg = AppConfig {
            llm_enabled: true,
            llm_api_url: "http://llm.local".to_string(),
            llm_api_key: "k".to_string(),
            llm_model: "m".to_string(),
            ..Default::default()
        };
        let corrector =
            MockCorrector::new("纠正后的文本").with_config("http://llm.local", "k", "m");
        let (ps, emitter, _) = build_ps(cfg, Some(Arc::new(corrector)));
        let json_path = write_pending_json(&dir, "2026-08-18_10-00-02");
        let samples = vec![0.0f32; 16000];

        run_transcription(
            &ps,
            ps.engine().as_ref(),
            &json_path,
            "2026-08-18_10-00-02",
            &samples,
            true,
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let events = event_names(&emitter);
        assert!(events.iter().any(|e| e == "transcription-done"));
        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let Ok(content) = content else { return };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["llm_corrected"], "纠正后的文本");
        assert_eq!(parsed["transcription_status"], "done");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_run_transcription_zero_segments() {
        let dir = temp_dir("run-zero-seg");
        let emitter = Arc::new(MockEmitter::new());
        let clipboard = Arc::new(MockClipboard::new());
        let ps = crate::commands::pipeline_state::TestComponents::default()
            // Whisper produced zero segments (all filtered / silence).
            .with_engine(Arc::new(MockEngine::new("").with_segments(vec![])))
            .with_clipboard(clipboard)
            .with_emitter(emitter.clone() as Arc<dyn EventEmitter>)
            .build();
        let json_path = write_pending_json(&dir, "2026-08-18_10-00-03");
        let samples = vec![0.0f32; 16000];

        run_transcription(
            &ps,
            ps.engine().as_ref(),
            &json_path,
            "2026-08-18_10-00-03",
            &samples,
            false,
            Arc::new(AtomicBool::new(false)),
            None,
        );

        // Zero segments is not an error: done, empty segments, empty text.
        let events = event_names(&emitter);
        assert!(events.iter().any(|e| e == "transcription-done"));
        assert!(!events.iter().any(|e| e == "transcription-error"));
        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let Ok(content) = content else { return };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["transcription_status"], "done");
        assert_eq!(parsed["transcription"], "");
        // Empty segments are omitted on serialize (readers treat missing as empty).
        assert!(
            parsed
                .get("segments")
                .is_none_or(|s| s.as_array().is_some_and(|a| a.is_empty()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The transcribe window must write the rebuilt corrector back into the
    /// shared `cached_llm` slot — one cache policy for both callers (the
    /// classic pipeline benefits from the corrector built here).
    ///
    /// Without this assertion a future "don't write back" change would
    /// keep every other gate green: the correction still works, the slot
    /// just stays empty.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_llm_correction_writes_corrector_back_to_cache() {
        let cfg = AppConfig {
            llm_enabled: true,
            // Unreachable endpoint — the correction fails, but the
            // corrector must still have been built and cached.
            llm_api_url: "http://127.0.0.1:1/v1/chat/completions".to_string(),
            llm_api_key: "k".to_string(),
            llm_model: "m".to_string(),
            ..Default::default()
        };
        let (ps, _emitter, _clipboard) = build_ps(cfg, None);
        assert!(
            ps.with_cached_llm(|c| c.is_none()).unwrap_or(false),
            "the slot must start empty"
        );

        let outcome = run_llm_correction(&ps, "文本");
        assert!(outcome.is_some(), "the LLM must have been attempted");
        assert!(
            ps.with_cached_llm(|c| c.is_some()).unwrap_or(false),
            "the rebuilt corrector must be written back into the shared slot"
        );
    }

    /// Poisoned slot must NOT mean "LLM not attempted": the transcribe
    /// window's poison strategy continues with an uncached client (the
    /// cache is an optimization, not a requirement) — correction still
    /// runs and falls back to the raw text. This pins the
    /// `poison_outcome_uncached` continuation against a future unification
    /// with the classic pipeline's poison→Err strategy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_llm_correction_poisoned_slot_continues_uncached() {
        let cfg = AppConfig {
            llm_enabled: true,
            // Unreachable endpoint — the uncached client's correction
            // fails fast and falls back to the raw text.
            llm_api_url: "http://127.0.0.1:1/v1/chat/completions".to_string(),
            llm_api_key: "k".to_string(),
            llm_model: "m".to_string(),
            ..Default::default()
        };
        let (ps, _emitter, _clipboard) = build_ps(cfg, None);
        // Poison the slot lock (panic while holding the guard), the same
        // idiom as the classic pipeline's poison test: PipelineState holds
        // trait-object Arcs (ReviewProvider, EventEmitter) which are not
        // RefUnwindSafe — wrap in AssertUnwindSafe.
        let ps_ptr: *const PipelineState = &ps;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let ps_ref: &PipelineState = unsafe { &*ps_ptr };
            let slot = ps_ref.test_components().cached_llm.clone();
            let _g = slot
                .lock()
                .unwrap_or_else(|_| panic!("initial lock should succeed"));
            panic!("intentional poison");
        }));

        let outcome = run_llm_correction(&ps, "文本");
        assert!(
            outcome.is_some(),
            "a poisoned slot must still attempt the correction (uncached continuation), not report LLM-not-attempted"
        );
        let outcome = outcome.expect("checked above");
        assert!(
            !outcome.used_llm,
            "the uncached client hits an unreachable endpoint and must fall back to raw"
        );
        assert_eq!(outcome.text, "文本");
    }

    /// LLM regression: a 5xx from the LLM endpoint must keep the raw
    /// whisper transcription (status=done, llm_corrected=null) and surface
    /// a user-friendly error event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_transcription_llm_http_5xx_keeps_raw() {
        use std::io::{Read, Write};
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(_) => return, // sandbox without network: skip gracefully
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(_) => return,
        };
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let dir = temp_dir("run-llm-5xx");
        let cfg = AppConfig {
            llm_enabled: true,
            llm_api_url: format!("http://{addr}/v1/chat/completions"),
            llm_api_key: "k".to_string(),
            llm_model: "m".to_string(),
            ..Default::default()
        };
        // No cached corrector → run_llm_correction builds a fresh LLMClient
        // that hits the 5xx mock server.
        let (ps, emitter, _) = build_ps(cfg, None);
        let json_path = write_pending_json(&dir, "2026-08-18_10-00-04");
        let samples = vec![0.0f32; 16000];

        run_transcription(
            &ps,
            ps.engine().as_ref(),
            &json_path,
            "2026-08-18_10-00-04",
            &samples,
            true,
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let events = emitter.take_events();
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"transcription-done"));
        let llm_err = events.iter().find(|(n, _)| n == "transcription-error");
        assert!(llm_err.is_some());
        if let Some((_, payload)) = llm_err {
            assert_eq!(
                payload["message"],
                crate::llm::correction::LLM_FALLBACK_USER_MSG
            );
        }

        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let Ok(content) = content else { return };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["transcription_status"], "done");
        assert_eq!(parsed["transcription"], "测试转录文本");
        assert!(parsed["llm_corrected"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- segments_from_metadata ---

    #[test]
    fn test_segments_from_metadata_defaults_for_classic() {
        let metadata = RecordingMetadata {
            duration_seconds: Some(2.5),
            transcription: Some("你好".to_string()),
            ..Default::default()
        };
        let out = segments_from_metadata(&metadata);
        assert!(out.segments.is_empty());
        assert_eq!(out.duration_ms, 2500);
        assert_eq!(out.transcription_status, "pending");
        assert_eq!(out.dropped_blocks, 0);
    }

    #[test]
    fn test_segments_from_metadata_full() {
        let metadata = RecordingMetadata {
            duration_seconds: Some(1.0),
            segments: vec![Segment {
                text: "你好".to_string(),
                start_ms: 0,
                end_ms: 1000,
            }],
            transcription_status: Some("done".to_string()),
            dropped_blocks: 3,
            ..Default::default()
        };
        let out = segments_from_metadata(&metadata);
        assert_eq!(out.segments.len(), 1);
        assert_eq!(out.segments[0].text, "你好");
        assert_eq!(out.transcription_status, "done");
        assert_eq!(out.dropped_blocks, 3);
    }

    // --- lenient metadata reads ---

    /// Map raw metadata JSON to the payload the transcribe window shows,
    /// through the production data-layer read path.
    fn read_segments(json_text: &str) -> Result<RecordingSegments, String> {
        let dir = temp_dir("lenient-metadata");
        let path = dir.join("meta.json");
        let result = std::fs::write(&path, json_text)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                crate::data_saving::load_metadata_lenient(&path)
                    .map_err(|e| e.to_string())
                    .map(|metadata| segments_from_metadata(&metadata))
            });
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    #[test]
    fn segments_from_metadata_lenient_defaults() {
        // Classic recording: no segments / status / dropped_blocks.
        let out = read_segments(r#"{"duration_seconds": 2.5}"#).unwrap();
        assert!(out.segments.is_empty());
        assert_eq!(out.duration_ms, 2500);
        assert_eq!(out.transcription_status, "pending");
        assert_eq!(out.dropped_blocks, 0);

        // A malformed segment list must not fail the whole read.
        let out = read_segments(r#"{"segments": "not-a-list"}"#).unwrap();
        assert!(out.segments.is_empty());

        // An unknown language must not fail the whole read.
        assert!(read_segments(r#"{"language": "xx"}"#).is_ok());

        // Corrupt JSON still fails.
        assert!(read_segments("{not json").is_err());

        // A syntactically valid but non-object payload is not a metadata
        // document. A scalar fails the parse (the struct cannot be built
        // from it), so the command reports an unusable document instead of
        // silently showing an empty recording.
        assert!(read_segments("\"not an object\"").is_err());

        // An ARRAY, however, is a legal struct encoding in serde: its
        // elements fill the leading fields positionally and the rest come
        // from the container-level `#[serde(default)]`. So `[]` — and
        // `[null]`, whose leading element type-matches the first field —
        // deserialize into an all-defaults RecordingMetadata and read as an
        // empty recording, exactly what the pre-refactor key-by-key reader
        // produced for them. This is a serde artifact rather than a
        // deliberate leniency; it is pinned here so that a future
        // tightening of the loader changes this test on purpose.
        let out = match read_segments("[]") {
            Ok(v) => v,
            Err(e) => panic!("empty array must still read as an empty recording: {e}"),
        };
        assert!(out.segments.is_empty());
        assert_eq!(out.transcription_status, "pending");
        assert!(read_segments("[null]").is_ok());
        assert!(read_segments("[1]").is_err());
    }
    // --- path traversal ---

    #[test]
    fn test_resolve_recording_rejects_traversal() {
        let dir = temp_dir("traversal");
        let result = resolve_recording(&dir, "../../etc/passwd");
        assert!(result.is_err());
        let result = resolve_recording(&dir, "not-a-stem");
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- write_final_text ---

    #[test]
    fn test_write_final_text_preserves_transcription() {
        let dir = temp_dir("final-text");
        let json_path = write_pending_json(&dir, "2026-08-18_11-00-00");
        // Simulate a completed transcription.
        let segments = [crate::speech::Segment {
            text: "原始转录".to_string(),
            start_ms: 0,
            end_ms: 1000,
        }];
        assert!(
            crate::data_saving::set_segment_result(
                &json_path,
                &segments,
                "原始转录",
                Some("LLM纠正"),
                None,
            )
            .is_ok()
        );

        let result = write_final_text(&json_path, "编辑后注入文本");
        assert!(result.is_ok());

        let content = std::fs::read_to_string(&json_path);
        assert!(content.is_ok());
        let Ok(content) = content else { return };
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
        assert_eq!(parsed["final_text"], "编辑后注入文本");
        assert_eq!(parsed["transcription"], "原始转录");
        assert_eq!(parsed["llm_corrected"], "LLM纠正");
        assert_eq!(parsed["transcription_status"], "done");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_write_final_text_missing_json_errors() {
        let dir = temp_dir("final-text-missing");
        let json_path = dir.join("2026-08-18_11-00-01.json");
        assert!(write_final_text(&json_path, "x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    use crate::commands::delivery_controller::{FocusOps, InjectError};

    // --- inject error mapping (byte-identical frontend contract) ---

    #[test]
    fn test_inject_error_messages_byte_identical() {
        assert_eq!(
            inject_error_to_command(InjectError::WindowGone).message,
            "目标窗口已关闭，文本已复制到剪贴板，请尽快粘贴并覆盖"
        );
        assert_eq!(
            inject_error_to_command(InjectError::FocusFailed).message,
            "无法聚焦目标窗口，文本已复制到剪贴板，请尽快粘贴并覆盖"
        );
        // Clipboard variant: only `.code` asserted — the message comes from
        // the unchanged legacy From<AppError> conversion, not a fixed contract.
        assert_eq!(
            inject_error_to_command(InjectError::Clipboard(crate::error::AppError::Clipboard(
                "x".to_string()
            )))
            .code,
            CommandError::from(crate::error::AppError::Clipboard("x".to_string())).code
        );
    }

    /// Mock E2E chain: record-only press → push audio → release (cleanup DAG)
    /// → on-demand transcribe → inject with a dead target window (clipboard
    /// fallback) → final_text persisted.
    const DEAD_WINDOW_OPS: FocusOps = FocusOps {
        is_valid: |_| false,
        focus: |_| false,
    };

    #[tokio::test]
    async fn test_record_only_to_inject_chain() {
        let dir = temp_dir("e2e-chain");
        let cfg = AppConfig {
            record_only_enabled: true,
            data_saving_path: dir.to_string_lossy().to_string(),
            ..Default::default()
        };
        let (ps, emitter, clipboard) = build_ps(cfg, None);

        // 1. Record: press → 1s of audio → cleanup DAG (release path).
        // MockAudioCapture runs at 48kHz; the recorder resamples to 16kHz.
        RecordOnlySession::on_press(&ps);
        assert_eq!(ps.sm_state(), Some(crate::state::StateTag::RecordOnly));
        // Deliver 1s of audio through the real cpal callback path.
        if let Some(mut ac) = crate::util::lock_mutex(&ps.audio_capture(), "audio_capture") {
            ac.deliver(&vec![0.4f32; 48_000]);
        }
        // M2-a: backdate the press so this fast test pair classifies as
        // Normal (elapsed >= MISTOUCH_THRESHOLD) and emits finished.
        if let Some(mut s) = ps.take_record_only_session() {
            s.backdate_press_for_test();
            ps.set_record_only_session(s);
        }
        RecordOnlySession::recover(&ps);
        assert_eq!(ps.sm_state(), Some(crate::state::StateTag::Idle));

        let stem = emitter
            .take_events()
            .into_iter()
            .find(|(e, _)| e == "record-only-finished")
            .and_then(|(_, p)| p["stem"].as_str().map(str::to_string));
        assert!(stem.is_some());
        let Some(stem) = stem else { return };
        let json_path = dir.join(format!("{stem}.json"));
        let read_json = |path: &Path| -> serde_json::Value {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|c| serde_json::from_str(&c).ok())
                .unwrap_or_default()
        };
        assert_eq!(read_json(&json_path)["transcription_status"], "pending");

        // 2. Transcribe on demand.
        let wav_path = dir.join(format!("{stem}.wav"));
        let read = read_wav_samples(&wav_path);
        assert!(read.is_ok());
        let Ok((samples, _)) = read else { return };
        // 48kHz → 16kHz resampling: ~1s of audio (block-granularity tolerance).
        assert!(samples.len() > 16000 - 2048 && samples.len() <= 16000 + 1024);
        run_transcription(
            &ps,
            ps.engine().as_ref(),
            &json_path,
            &stem,
            &samples,
            false,
            Arc::new(AtomicBool::new(false)),
            None,
        );
        let after = read_json(&json_path);
        assert_eq!(after["transcription_status"], "done");
        assert_eq!(after["transcription"], "测试转录文本");

        // 3. Inject with a dead target window: clipboard fallback holds the text.
        let result = ps
            .delivery()
            .inject_to_hwnd(0, "测试转录文本", &DEAD_WINDOW_OPS)
            .await;
        assert!(result.is_err());
        assert_eq!(clipboard.set_texts(), vec!["测试转录文本".to_string()]);
        assert!(clipboard.injected().is_empty());

        // 4. The delivered text is persisted as final_text.
        assert!(write_final_text(&json_path, "测试转录文本").is_ok());
        assert_eq!(read_json(&json_path)["final_text"], "测试转录文本");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- get_inject_target (read-only peek, never takes the HWND) ---

    #[test]
    fn test_peek_inject_target_none_when_unset() {
        let pt = PendingTranscribe::new();
        assert_eq!(peek_inject_target(&pt), None);
    }

    #[test]
    fn test_peek_inject_target_none_for_invalid_hwnd() {
        let pt = PendingTranscribe::new();
        pt.hwnd.replace(0);
        // HWND 0 is never a valid window.
        assert_eq!(peek_inject_target(&pt), None);
    }

    #[test]
    fn test_resolve_engine_none_and_same_id_use_default() {
        assert_eq!(
            resolve_transcribe_engine(&WhisperModel::Base, None, Path::new("/nonexistent"))
                .unwrap(),
            EngineChoice::Default
        );
        assert_eq!(
            resolve_transcribe_engine(&WhisperModel::Base, Some("base"), Path::new("/nonexistent"))
                .unwrap(),
            EngineChoice::Default
        );
    }

    #[test]
    fn test_resolve_engine_override_requires_downloaded_file() {
        let dir = std::env::temp_dir().join("dlvt_resolve_engine_test");
        std::fs::create_dir_all(&dir).unwrap();
        // 文件缺失 → validation 错误
        assert!(resolve_transcribe_engine(&WhisperModel::Base, Some("tiny"), &dir).is_err());
        std::fs::write(dir.join("ggml-tiny.bin"), b"x").unwrap();
        assert_eq!(
            resolve_transcribe_engine(&WhisperModel::Base, Some("tiny"), &dir).unwrap(),
            EngineChoice::Override(WhisperModel::Tiny)
        );
        // 路径样 custom 名在 fs 访问前即被拒
        assert!(
            resolve_transcribe_engine(&WhisperModel::Base, Some("custom:../x.bin"), &dir).is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
