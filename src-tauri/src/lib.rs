pub mod audio;
pub mod clipboard;
pub mod commands;
pub mod config;
pub mod crypto;
pub mod data_saving;
pub mod error;
pub mod hotkey;
pub mod llm;
pub mod perf;
pub mod realtime;
pub mod recording_name;
pub mod redaction;
pub mod speech;
pub mod state;
pub mod streaming_recorder;
pub mod tray;
pub mod util;
pub mod watchdog;
pub mod wav;
pub mod win32;

use audio::{AudioCapture, AudioCaptureProvider};
use clipboard::{ClipboardManager, ClipboardProvider};
use commands::DownloadState;
use config::{AppConfig, ConfigCache};
use hotkey::HotkeyManager;
use hotkey::windows::WindowsHotkeyManager;
use perf::PerfHistory;
use speech::SpeechEngine;
#[cfg(feature = "whisper")]
use speech::whisper_factory::WhisperEngineFactory;
use state::StateMachine;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(feature = "whisper")]
use tauri::Emitter;
use tauri::Manager;
use time::UtcOffset;
use time::format_description::well_known::Rfc3339;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::time::OffsetTime;

/// Application entry point: initializes logging, state, engine, windows, hotkey, and watchdog,
/// then runs the Tauri event loop.
///
/// # Startup topological order
///
/// The init steps inside the setup closure have strict ordering
/// dependencies: some are hard constraints (wrong order panics or
/// breaks first-construction semantics), some are deliberate
/// conventional positions. The canonical order and each step's
/// rationale follow; the `startup_order_ratchet` test pins the
/// critical orderings by scraping this source — reordering must
/// update this contract block, that test, and each step's one-line
/// pointer below:
///
/// 1. **config load** — ConfigCache is the input of every later step
///    (salvage/sweep read data_saving_path, engine init reads the
///    model/language, hotkeys read the key specs).
/// 2. **salvage/sweep** (skipped when data_saving_path is empty) —
///    crash recovery must precede engine init: truncated record-only
///    WAVs are repaired into place before the engine starts using
///    the recordings directory.
/// 3. **engine init** — depends on 1; the background model-loading
///    thread cannot reach PipelineState yet (not managed — see the
///    spawn_model_loading one-liner); failures surface on the tray
///    tooltip via the raw AppHandle.
/// 4. **overlay windows** — floating/review/transcribe are created
///    (hidden by default). No hard dependency on the manage steps;
///    deliberately earlier so later watchdog resets / error
///    teardowns never hide a missing window.
/// 5. **ErrorHistory manage** — hard constraint: must precede
///    manage_pipeline_state; from_app's first RecordingEmitter
///    decorator build must find it via try_state.
/// 6. **PendingDeletes manage** — the soft-delete 5s undo window's
///    registry; precedes any component that can soft-delete / undo
///    (the mistouch scheduler closure takes it at runtime).
/// 7. **mistouch scheduler** — depends on 6; precedes hotkey
///    register: only after registration can a record-only session
///    dispatch a mistouch.
/// 8. **manage_pipeline_state** — the command surface's single
///    aggregate root. Hard constraint: 5 first; hotkey register /
///    watchdog state extraction depend on it, wrong order panics.
/// 9. **hotkey register** — the callback extracts PipelineState, so
///    it must run after 8.
/// 10. **cancel-esc register** — the dispatcher must reach the
///     installed hook proc, so it must run after 9.
/// 11. **watchdog** — extracts PipelineState (after 8); monitoring
///     starts last, facing only the post-initialization state
///     machine.
/// 12. **first-run guard** — opens settings straight to the model
///     page when the model is missing; fallback in nature, placed
///     last: it requires every other step to have completed.
///
/// The remaining manages (hotkey manager / DownloadState /
/// PendingReview / PendingTranscribe) are interleaved between 9-11
/// with no ordering constraints among themselves.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _log_guard = init_logging();

    let state_machine = Arc::new(Mutex::new(StateMachine::new()));
    let audio_capture: Arc<Mutex<dyn AudioCaptureProvider>> =
        Arc::new(Mutex::new(AudioCapture::new()));
    let clipboard_manager: Arc<dyn ClipboardProvider> = Arc::new(ClipboardManager::new());
    let perf_history = Arc::new(PerfHistory::new());
    let cached_llm: Arc<Mutex<Option<Arc<dyn crate::llm::TextCorrector>>>> =
        Arc::new(Mutex::new(None));
    let shutting_down = Arc::new(AtomicBool::new(false));

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            setup_tray_and_plugins(app)?;
            let config = load_and_manage_config(app.handle());
            // Crash salvage + pending sweep, before engine init — ordering contract: run() doc's "startup topological order" contract block.
            if !config.data_saving_path.trim().is_empty() {
                streaming_recorder::salvage_incomplete_recordings(std::path::Path::new(
                    &config.data_saving_path,
                ));
                // Sweep residual .dl_pending/ files from a previous crashed
                // or killed process. The 5s undo window is gone — these are
                // either successfully-restored (file not present) or stale.
                commands::data_management_cmd::sweep_pending_dir(&config);
            }
            let _engine = init_and_manage_engine(app.handle(), &config);
            create_overlay_windows(app)?;
            // Managed BEFORE manage_pipeline_state (RecordingEmitter decorator, first build) — ordering contract: run() doc's "startup topological order" contract block.
            app.manage(Arc::new(commands::error_history::ErrorHistory::new()));
            // PendingDeletes registry for the soft-delete 5s undo window
            // (P2 user-control workstream). Process-lifetime; the timer
            // threads hold Arc clones.
            app.manage(std::sync::Arc::new(
                commands::data_management_cmd::PendingDeletes::default(),
            ));
            // M2-a mistouch scheduling (non-IPC; see record_only_session.rs
            // MISTOUCH_SCHEDULER doc for why this is not an event listener).
            commands::record_only_session::set_mistouch_scheduler(make_mistouch_scheduler(
                app.handle().clone(),
            ));
            manage_pipeline_state(
                app.handle(),
                state_machine.clone(),
                audio_capture.clone(),
                clipboard_manager.clone(),
                perf_history.clone(),
                shutting_down.clone(),
                cached_llm.clone(),
            );
            let hotkey_manager = register_hotkey(app.handle(), &config);
            app.manage(Mutex::new(hotkey_manager));
            app.manage(DownloadState::new());
            app.manage(commands::PendingReview::new());
            app.manage(commands::transcribe_cmd::PendingTranscribe::new());
            start_watchdog(app.handle());
            maybe_open_settings_on_missing_model(app.handle(), &config);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::config_cmd::get_config,
            commands::config_cmd::get_default_config,
            commands::config_cmd::save_settings,
            commands::config_cmd::is_autostart_available,
            commands::config_cmd::get_compute_mode,
            commands::download::get_whisper_models,
            commands::download::download_whisper_model,
            commands::download::cancel_download,
            commands::download::delete_custom_model,
            commands::llm_cmd::test_llm_connection,
            commands::log_cmd::log_frontend_error,
            commands::perf_cmd::get_perf_history,
            commands::error_history::get_last_errors,
            commands::data_management_cmd::list_saved_recordings,
            commands::data_management_cmd::soft_delete_recordings,
            commands::data_management_cmd::restore_pending_delete,
            commands::data_management_cmd::get_data_usage,
            commands::data_management_cmd::read_recording_audio,
            commands::review::confirm_inject,
            commands::review::cancel_review,
            commands::review::get_review_text,
            commands::transcribe_cmd::open_transcribe_window,
            commands::transcribe_cmd::transcribe_recording,
            commands::transcribe_cmd::cancel_transcription,
            commands::transcribe_cmd::get_recording_segments,
            commands::transcribe_cmd::get_inject_target,
            commands::transcribe_cmd::inject_transcript_text,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                use tauri::Manager;
                let shutting_down = window.state::<Arc<AtomicBool>>();
                if shutting_down.load(Ordering::SeqCst) {
                    return; // allow close during shutdown
                }
                api.prevent_close();
                if window.label() == "transcribe" {
                    // Cancel any in-flight transcription and clear the
                    // take-once HWND so later injects are rejected until the
                    // window is reopened.
                    let pt = window.state::<commands::transcribe_cmd::PendingTranscribe>();
                    commands::transcribe_cmd::on_transcribe_window_closed(&pt);
                }
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .inspect_err(|e| tracing::error!("fatal: error running application: {e}"))
        .ok();
}

// ---------------------------------------------------------------------------
// Setup stage functions — each handles one logical concern of app bootstrap.
// ---------------------------------------------------------------------------

/// Whether autostart registry operations should run.
/// - Release builds: always true.
/// - Debug builds: only when DL_AUTOSTART=1 env var is set.
///
/// Single source of the autostart gate: both the startup sync path
/// (this module) and the `is_autostart_available` command
/// (commands/config_cmd.rs) read it. The command previously carried a
/// verbatim copy of this predicate, so any drift made the settings page
/// offer a toggle the backend silently ignored.
pub(crate) fn autostart_gate() -> bool {
    if cfg!(debug_assertions) {
        std::env::var("DL_AUTOSTART").as_deref() == Ok("1")
    } else {
        true
    }
}

/// Initialize structured logging to file (%APPDATA%\dl-voice-typing\logs\).
/// Returns the WorkerGuard which MUST be held for the app lifetime — dropping it
/// kills the background writer thread and silently discards all log output.
fn init_logging() -> tracing_appender::non_blocking::WorkerGuard {
    let log_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("dl-voice-typing")
        .join("logs");

    let file_appender = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("dl-voice-typing")
        .filename_suffix("log")
        .build(&log_dir)
        .expect("failed to initialize log file appender");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_timer(OffsetTime::new(
            UtcOffset::current_local_offset().expect("failed to get local time offset"),
            Rfc3339,
        ))
        .init();

    guard
}

/// Setup tray icon and register autostart plugin.
fn setup_tray_and_plugins(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    tray::setup_tray(app)?;

    #[cfg(desktop)]
    app.handle().plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        None,
    ))?;

    Ok(())
}

/// Load config from disk, manage the in-memory cache, and sync autostart.
fn load_and_manage_config(app: &tauri::AppHandle) -> AppConfig {
    let config = match AppConfig::load() {
        Ok(c) => c,
        Err(e) => {
            warn!("failed to load config, using defaults: {e}");
            AppConfig::default()
        }
    };

    let config_cache = ConfigCache::new(config.clone());
    app.manage(config_cache);

    // Sync autostart registry with config preference.
    #[cfg(desktop)]
    {
        if autostart_gate() {
            use tauri_plugin_autostart::ManagerExt;
            let manager = app.autolaunch();
            if config.autostart {
                if let Err(e) = manager.enable() {
                    warn!("failed to enable autostart: {e}");
                }
            } else if let Err(e) = manager.disable() {
                warn!("failed to disable autostart: {e}");
            }
        } else {
            info!("autostart management skipped (debug build without DL_AUTOSTART=1)");
        }
    }

    config
}

/// Create the speech engine, manage it in Tauri state, and return it.
fn init_and_manage_engine(app: &tauri::AppHandle, _config: &AppConfig) -> Arc<dyn SpeechEngine> {
    #[cfg(feature = "whisper")]
    {
        let config = _config;
        let model_path = config::model_path_for_size(&config.whisper_model);
        let whisper_engine = WhisperEngineFactory::create(model_path, config.language);
        let engine: Arc<dyn SpeechEngine> = whisper_engine.clone();
        app.manage(engine.clone());
        spawn_model_loading(whisper_engine, app.clone());
        engine
    }
    #[cfg(not(feature = "whisper"))]
    {
        let engine: Arc<dyn SpeechEngine> = Arc::new(speech::noop::NoopEngine::new());
        app.manage(engine.clone());
        engine
    }
}

/// Load the Whisper model in a background thread so the UI stays responsive.
#[cfg(feature = "whisper")]
fn spawn_model_loading(
    engine: Arc<crate::speech::whisper::WhisperEngine>,
    app_handle: tauri::AppHandle,
) {
    tauri::async_runtime::spawn_blocking(move || {
        info!("background model loading started");
        if let Err(e) = engine.load_model() {
            warn!(
                "model load failed: {e}. This may be due to missing GPU drivers or a corrupted model file."
            );
            // Surface the failure on the tray via the raw app handle (not PipelineState — managed later per run() doc's "startup topological order" contract block): state access here could panic, and panic=abort kills the whole process.
            if let Some(tray) = app_handle.tray_by_id(crate::tray::TRAY_ID) {
                let _ = tray.set_tooltip(Some("语文兔 - 模型加载失败"));
            }
        }
        let _ = app_handle.emit("model-loaded", ());
        info!("background model loading finished");
    });
}

/// First-run dead-end guard: when the selected Whisper model file is missing,
/// open the settings window straight at the model page so a fresh install
/// lands on the download UI instead of hitting the misleading "loading"
/// error on the first hotkey press. Runs off the setup thread so window
/// creation cannot block app startup.
fn maybe_open_settings_on_missing_model(app: &tauri::AppHandle, config: &AppConfig) {
    #[cfg(feature = "whisper")]
    {
        if config::model_path_for_size(&config.whisper_model).exists() {
            return;
        }
        info!("whisper model file missing; opening settings at the model page");
        let app = app.clone();
        std::thread::spawn(move || open_settings_at_model_page(&app));
    }
    #[cfg(not(feature = "whisper"))]
    {
        let _ = (app, config);
    }
}

/// Show the settings window (creating it on first open, mirroring the tray
/// menu handler) and navigate to the model sub-page. The navigation eval is
/// attached via `on_page_load(Finished)` on the fresh window — evaluating
/// during setup would race the page load and silently no-op. `.catch` keeps
/// genuine failures degraded to the default general page, never a crash.
fn open_settings_at_model_page(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        // Already opened once (and navigated to the model page then) — keep
        // whatever page the user is on now.
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    match crate::tray::build_settings_window(
        app,
        tauri::WebviewUrl::App("settings.html?model_missing=1".into()),
        Some("import('./app-shell.js').then(m => m.switchPage('model')).catch(() => {})"),
    ) {
        Ok(window) => {
            let _ = window.show();
        }
        Err(e) => warn!("failed to open settings for missing model: {e}"),
    }
}

/// Create the floating indicator and review windows (both hidden by default).
fn create_overlay_windows(app: &mut tauri::App) -> Result<(), tauri::Error> {
    let _floating = tauri::webview::WebviewWindowBuilder::new(
        app,
        "floating",
        tauri::WebviewUrl::App("floating.html".into()),
    )
    .title("语文兔语音输入法")
    .inner_size(180.0, 180.0)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .always_on_top(true)
    .focusable(false)
    .skip_taskbar(true)
    .visible(false)
    .center()
    .build()?;

    let _review = tauri::webview::WebviewWindowBuilder::new(
        app,
        "review",
        tauri::WebviewUrl::App("review.html".into()),
    )
    .title("确认粘贴")
    .inner_size(420.0, 220.0)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .always_on_top(true)
    .focusable(true)
    .skip_taskbar(true)
    .visible(false)
    .center()
    .build()?;

    let _transcribe = tauri::webview::WebviewWindowBuilder::new(
        app,
        "transcribe",
        tauri::WebviewUrl::App("transcribe.html".into()),
    )
    .title("录音转录")
    .inner_size(720.0, 560.0)
    .resizable(true)
    .visible(false)
    .center()
    .build()?;

    Ok(())
}

/// M2-a mistouch scheduler factory (non-IPC; see record_only_session.rs
/// MISTOUCH_SCHEDULER doc for why this is not an event listener).
/// Soft-deletes the mistouch WAV into the pending dir and wires the tray
/// undo item; the finalize callback clears the tray entry when the 5s
/// undo window ends. Stays in lib.rs because it assembles tray +
/// PendingDeletes + ConfigCache — pure composition, no logic of its own
/// beyond the dir-mismatch defense.
fn make_mistouch_scheduler(
    app_h: tauri::AppHandle,
) -> commands::record_only_session::MistouchScheduler {
    std::sync::Arc::new(move |stem: &str, dir: &str| {
        let pending = app_h
            .state::<std::sync::Arc<commands::data_management_cmd::PendingDeletes>>()
            .inner()
            .clone();
        // Defense-in-depth: the scheduler is process-internal (no IPC
        // surface), but still pin the dir to the CURRENT configured data
        // dir so no future caller can point it elsewhere.
        let cfg_dir = {
            let cfg = app_h.state::<crate::config::ConfigCache>();
            cfg.read_cached().data_saving_path.clone()
        };
        if dir != cfg_dir {
            tracing::warn!(
                "mistouch dispatch: dir mismatch (payload != config data dir); ignoring"
            );
            return;
        }
        let base = std::path::PathBuf::from(dir);
        let filenames = vec![stem.to_string()];
        let app_for_cb = app_h.clone();
        let outcome = commands::data_management_cmd::soft_delete_files(&base, &filenames);
        if outcome.moved == 0 {
            // Known limitation (registered below): the floating copy already
            // said "已自动丢弃" — a failed move leaves an orphan WAV in the
            // data dir with no JSON. Rare disk-failure path; log-visible only.
            tracing::warn!(
                "mistouch discard: no file moved for {stem} dir={dir} (failed_count={})",
                outcome.failed.len()
            );
            return;
        }
        let id = pending.schedule_with_finalize(
            outcome.pairs,
            Some(std::sync::Arc::new(move |_batch_id| {
                crate::tray::set_mistouch_undo(&app_for_cb, None);
            })),
        );
        crate::tray::set_mistouch_undo(&app_h, Some(id));
    })
}

/// Manage all shared state that the pipeline and commands depend on.
fn manage_pipeline_state(
    app: &tauri::AppHandle,
    state_machine: Arc<Mutex<StateMachine>>,
    audio_capture: Arc<Mutex<dyn AudioCaptureProvider>>,
    clipboard_manager: Arc<dyn ClipboardProvider>,
    perf_history: Arc<PerfHistory>,
    shutting_down: Arc<AtomicBool>,
    cached_llm: Arc<Mutex<Option<Arc<dyn crate::llm::TextCorrector>>>>,
) {
    app.manage(state_machine);
    app.manage(audio_capture);
    app.manage(clipboard_manager);
    app.manage(perf_history);
    app.manage(shutting_down);
    app.manage(cached_llm);
    app.manage(Arc::new(Mutex::new(None::<realtime::RealtimeTranscriber>)));
    // Register PipelineState as the canonical command-facing aggregate so that
    // review commands and future commands no longer lock StateMachine directly.
    app.manage(commands::pipeline_state::PipelineState::from_app(app));
}

/// Register the global hotkey from config. Warns but does not fail on error.
///
/// Uses the SAME managed PipelineState instance as review commands — calling
/// `PipelineState::from_app` here would construct a second instance with an
/// independent `DeliveryController.context`, breaking the show_review →
/// confirm/cancel context flow (stored on one instance, taken on the other).
/// Must be called after manage_pipeline_state — ordering contract: run() doc's "startup topological order" contract block.
fn register_hotkey(app: &tauri::AppHandle, config: &AppConfig) -> WindowsHotkeyManager {
    let mut hotkey_manager = WindowsHotkeyManager::new();
    let ps = app
        .state::<commands::pipeline_state::PipelineState>()
        .inner()
        .clone();
    let callback = commands::make_hotkey_callback(ps.clone());
    // Stage 6 fix #2 — preserve load-path observability. The object-form
    // HotkeySpec accepts any u32 vk on load; warn here if vk_to_key_name
    // round-trip fails so the spec is a known "dead" hotkey.
    if !crate::hotkey::is_resolvable_vk(config.hotkey.vk) {
        warn!(
            "config hotkey vk={:#x} has no name representation; keydown will not match",
            config.hotkey.vk
        );
    }
    if let Err(e) = hotkey_manager.register(config.hotkey, callback) {
        warn!(
            "failed to register hotkey '{}': {e}",
            config.hotkey.display()
        );
    }
    // P1 Esc-cancel: the hook must already be installed (above) so the dispatcher reaches the hook proc — ordering contract: run() doc's "startup topological order" contract block.
    {
        let ps_cancel = ps.clone();
        if let Err(e) =
            hotkey_manager.register_cancel_esc(Box::new(move || ps_cancel.cancel_active_pipeline()))
        {
            warn!("failed to register cancel-esc slot: {e}");
        }
    }
    if config.record_only_enabled {
        let callback = commands::record_only_session::make_record_only_callback(ps);
        if let Err(e) = hotkey_manager.register_record_only(config.record_only_hotkey, callback) {
            warn!(
                "failed to register record-only hotkey '{}': {e}",
                config.record_only_hotkey.display()
            );
        }
    }

    // M6-a optional open-windows slots (default: not registered).
    if let Some(spec) = config.open_settings_hotkey {
        let cb = commands::make_open_window_callback(app.clone(), commands::WindowKind::Settings);
        if let Err(e) = hotkey_manager.register_open_settings(spec, cb) {
            warn!(
                "failed to register open-settings hotkey '{}': {e}",
                spec.display()
            );
        }
    }
    if let Some(spec) = config.open_transcribe_hotkey {
        let cb = commands::make_open_window_callback(app.clone(), commands::WindowKind::Transcribe);
        if let Err(e) = hotkey_manager.register_open_transcribe(spec, cb) {
            warn!(
                "failed to register open-transcribe hotkey '{}': {e}",
                spec.display()
            );
        }
    }
    hotkey_manager
}

/// Start the background watchdog thread that monitors pipeline-state health.
///
/// The watchdog holds an `Arc<PipelineState>` clone (all fields are shared
/// Arcs, so the clone observes the same components — same `.inner().clone()`
/// extraction shape as config_cmd's rebuild path). The managed PipelineState
/// itself is not re-managed or rewrapped; the three existing
/// `app.state::<PipelineState>()` extraction sites stay untouched.
fn start_watchdog(app: &tauri::AppHandle) {
    let ps = Arc::new(
        app.state::<commands::pipeline_state::PipelineState>()
            .inner()
            .clone(),
    );
    std::thread::spawn(move || {
        let wd = crate::watchdog::Watchdog::new(
            ps,
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(30),
        );
        wd.run();
    });
}

#[cfg(test)]
mod tests {
    pub(crate) mod policy_audit;
    pub(crate) mod scrape;

    mod data_management_test;
    mod delivery_controller_test;
    mod pipeline_integration_test;
    mod pipeline_lifecycle_test;
    mod pipeline_test;
    mod recording_session_test;

    /// Startup-order ratchet (Round 6 P8 Task 2): include_str! scrapes
    /// lib.rs's own source and asserts the setup call anchors' byte
    /// offsets follow the canonical order. Anchors = unique statement
    /// markers (call sites, not line numbers; `fn` definitions and the
    /// test module itself never match), so rustfmt reflowing a
    /// statement's internals is not flagged — only a real reorder
    /// turns this red. Each step's rationale lives in the run() doc's
    /// "startup topological order" contract block — reordering must
    /// update that block and this test's anchors/pairs together.
    /// Scanned region = production region with whole-line comments
    /// stripped, and every anchor must occur exactly once in it.
    #[test]
    fn startup_order_ratchet() {
        const RUN_SRC: &str = include_str!("lib.rs");

        // Unique statement markers (call sites, not `fn` definitions). If a
        // marker ever goes stale (rustfmt reflow / refactor), update it
        // together with the contract block on run().
        const ERR_HISTORY: &str = "commands::error_history::ErrorHistory::new";
        const MPS_CALL: &str = "manage_pipeline_state(\n                app.handle(),";
        const HOTKEY_CALL: &str = "register_hotkey(app.handle()";
        const CANCEL_ESC: &str = "register_cancel_esc(";
        const SALVAGE: &str = "salvage_incomplete_recordings(";
        const SWEEP: &str = "sweep_pending_dir(";
        const ENGINE_INIT: &str = "init_and_manage_engine(app.handle()";

        // Scan the production region only (the test module's own const
        // definitions would otherwise match these anchors), with whole-line
        // comments stripped. Anchor uniqueness is the seam's contract: a
        // missing or duplicated anchor panics inside `unique_offset`.
        let scanned = crate::tests::scrape::strip_line_comments(
            crate::tests::scrape::production_region(RUN_SRC),
        );
        let locate = |marker: &str| crate::tests::scrape::unique_offset(&scanned, marker);

        let err_history = locate(ERR_HISTORY);
        let mps_call = locate(MPS_CALL);
        let hotkey_call = locate(HOTKEY_CALL);
        let cancel_esc = locate(CANCEL_ESC);
        let salvage = locate(SALVAGE);
        let sweep = locate(SWEEP);
        let engine_init = locate(ENGINE_INIT);

        // Ordered pairs (a must appear before b). Failure messages name both
        // anchors and their offsets so a future reordering is diagnosable
        // from the output alone.
        let pairs: [(&str, usize, &str, &str, usize, &str); 6] = [
            ("salvage", salvage, SALVAGE, "sweep", sweep, SWEEP),
            (
                "salvage",
                salvage,
                SALVAGE,
                "engine init",
                engine_init,
                ENGINE_INIT,
            ),
            (
                "sweep",
                sweep,
                SWEEP,
                "engine init",
                engine_init,
                ENGINE_INIT,
            ),
            (
                "error_history manage",
                err_history,
                ERR_HISTORY,
                "manage_pipeline_state call",
                mps_call,
                MPS_CALL,
            ),
            (
                "manage_pipeline_state call",
                mps_call,
                MPS_CALL,
                "register_hotkey call",
                hotkey_call,
                HOTKEY_CALL,
            ),
            (
                "register_hotkey call",
                hotkey_call,
                HOTKEY_CALL,
                "register_cancel_esc call",
                cancel_esc,
                CANCEL_ESC,
            ),
        ];
        for (a_name, a_off, a_marker, b_name, b_off, b_marker) in pairs {
            assert!(
                a_off < b_off,
                "startup order violated: {a_name} (marker {a_marker:?}, offset {a_off}) must come before \
                 {b_name} (marker {b_marker:?}, offset {b_off}) — see the startup topological order \
                 contract block on run() in lib.rs"
            );
        }
    }

    /// Hazard-pin (Round 7 P3 Task 1): every tray lookup must go through
    /// the shared `tray::TRAY_ID` constant — a string-literal lookup
    /// (`tray_by_id("...")`) silently returns None at runtime (the real
    /// id is `main-tray`, assigned via `TrayIconBuilder::with_id`), which
    /// is exactly the dead-signal bug this batch fixes: both `"default"`
    /// lookups made seven tooltip update sites no-op. Scans the
    /// production region of tray.rs, commands/window_controller.rs and
    /// lib.rs itself with whole-line comments stripped; the assert needle
    /// lives inside this test module, which `production_region` cuts
    /// away, so the guard cannot match itself.
    #[test]
    fn tray_lookups_go_through_the_shared_tray_id() {
        for (name, src) in [
            ("tray.rs", include_str!("tray.rs")),
            (
                "commands/window_controller.rs",
                include_str!("commands/window_controller.rs"),
            ),
            ("lib.rs", include_str!("lib.rs")),
        ] {
            let scanned = crate::tests::scrape::strip_line_comments(
                crate::tests::scrape::production_region(src),
            );
            assert!(
                !scanned.contains("tray_by_id(\""),
                "{name} must look the tray up via crate::tray::TRAY_ID, not a string literal"
            );
        }
    }
}
