use std::sync::{Arc, Mutex};
use tracing::{info, warn};

use tauri::Runtime;
use tauri::{
    App, AppHandle, Emitter, Manager, WebviewUrl,
    image::Image,
    menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    webview::{WebviewWindow, WebviewWindowBuilder},
};

/// Tray id used by both `TrayIconBuilder::with_id` and every
/// `tray_by_id` lookup. `TrayIconBuilder::new()` defaults the id to a
/// global incrementing counter (tray-icon crate, see
/// `COUNTER.next().to_string()`), so only an id explicitly assigned via
/// `with_id` can ever be found again — a string-literal lookup would
/// silently return None (seven tooltip update sites no-op'd that way
/// before this constant became the single source). This constant is the
/// single source for all of it: the `with_id` assignment here, the
/// internal lookups in this file, and the lookups in
/// `commands/window_controller.rs` and `lib.rs` (background model-load
/// failure tooltip). The guard test
/// `tray_lookups_go_through_the_shared_tray_id` in lib.rs pins that no
/// string-literal tray lookup returns.
pub(crate) const TRAY_ID: &str = "main-tray";

/// Build the tray menu. `mistouch_undo = Some(batch_id)` prepends the
/// M2-a 「撤销误触丢弃」item (id carries the batch id; the 5s finalize
/// window is the only time it exists — restoring or finalizing rebuilds
/// without it). MVP: only the most recent mistouch batch is offered
/// (rapid double-mistouch within the window keeps only the latest —
/// registered deviation, design review 2026-09-29 finding B).
fn build_tray_menu<R: Runtime>(
    app: &AppHandle<R>,
    mistouch_undo: Option<u64>,
) -> Result<Menu<R>, Box<dyn std::error::Error>> {
    let mut items: Vec<Box<dyn IsMenuItem<R>>> = Vec::new();
    if let Some(id) = mistouch_undo {
        items.push(Box::new(MenuItem::with_id(
            app,
            format!("undo-mistouch:{id}"),
            "撤销误触丢弃",
            true,
            None::<&str>,
        )?));
        items.push(Box::new(PredefinedMenuItem::separator(app)?));
    }
    items.push(Box::new(MenuItem::with_id(
        app,
        "reset",
        "重置状态",
        true,
        None::<&str>,
    )?));
    items.push(Box::new(MenuItem::with_id(
        app,
        "transcribe",
        "录音转录...",
        true,
        None::<&str>,
    )?));
    items.push(Box::new(MenuItem::with_id(
        app,
        "settings",
        "设置...",
        true,
        None::<&str>,
    )?));
    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    items.push(Box::new(MenuItem::with_id(
        app,
        "quit",
        "退出",
        true,
        None::<&str>,
    )?));
    let refs: Vec<&dyn IsMenuItem<R>> = items.iter().map(|b| b.as_ref()).collect();
    Ok(Menu::with_items(app, &refs)?)
}

/// Show/hide the tray mistouch-undo item by rebuilding the menu (the
/// `on_menu_event` handler set at setup persists across `set_menu` calls).
pub(crate) fn set_mistouch_undo<R: Runtime>(app: &AppHandle<R>, mistouch_undo: Option<u64>) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        warn!("set_mistouch_undo: tray not found");
        return;
    };
    match build_tray_menu(app, mistouch_undo) {
        Ok(menu) => {
            if let Err(e) = tray.set_menu(Some(menu)) {
                warn!("set_mistouch_undo: set_menu failed: {e}");
            }
        }
        Err(e) => warn!("set_mistouch_undo: build menu failed: {e}"),
    }
}

/// Setup the system tray.
pub fn setup_tray<R: Runtime>(app: &App<R>) -> Result<(), Box<dyn std::error::Error>> {
    let menu = build_tray_menu(app.handle(), None)?;

    let icon_bytes = include_bytes!("../icons/32x32.png");
    let icon = image::load_from_memory(icon_bytes)
        .expect("embedded icon should be valid")
        .to_rgba8();
    let (w, h) = icon.dimensions();

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::new_owned(icon.into_raw(), w, h))
        .menu(&menu)
        .tooltip("语文兔 - 就绪")
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "reset" => {
                info!("Tray: user triggered manual reset");
                if let Some(ps) = app.try_state::<crate::commands::pipeline_state::PipelineState>()
                {
                    // Managed path: the full-reset recipe owns the resource
                    // cleanup (stops → token drain → was_saved-gated
                    // clipboard restore → sm reset → overlay/review hides).
                    // It deliberately emits nothing and sets no tooltip —
                    // both are caller-facing signals, shared below.
                    ps.recover_to_idle();
                    info!("Tray: state machine reset to Idle");
                } else {
                    // pre-manage bootstrap fallback: menu events can only
                    // fire after setup completes, when PipelineState is
                    // already managed — this raw orchestration is a
                    // defensive bootstrap path, kept verbatim. Its own
                    // ROS-recover step reads try_state::<PipelineState>,
                    // necessarily None in this branch (no-op).
                    // Reset state machine
                    if let Some(sm) = app.try_state::<Arc<Mutex<crate::state::StateMachine>>>()
                        && let Some(mut guard) =
                            crate::util::lock_mutex(&sm, "state_machine_tray_reset")
                    {
                        guard.reset();
                        info!("Tray: state machine reset to Idle");
                    }
                    // Stop audio capture if recording
                    if let Some(ac) =
                        app.try_state::<Arc<Mutex<dyn crate::audio::AudioCaptureProvider>>>()
                        && let Some(mut guard) =
                            crate::util::lock_mutex(&ac, "audio_capture_tray_reset")
                    {
                        guard.stop();
                    }
                    // Hide all windows
                    if let Some(win) = app.get_webview_window("floating") {
                        let _ = win.hide();
                    }
                    if let Some(win) = app.get_webview_window("review") {
                        let _ = win.hide();
                    }
                    // Restore clipboard if needed
                    if let Some(cb) =
                        app.try_state::<Arc<dyn crate::clipboard::ClipboardProvider>>()
                    {
                        let _ = cb.restore();
                    }
                    // Stop any active record-only recording (bounded wait; the
                    // WAV stays playable via finalize or next-startup salvage).
                    if let Some(ps) =
                        app.try_state::<crate::commands::pipeline_state::PipelineState>()
                    {
                        crate::commands::record_only_session::RecordOnlySession::recover(&ps);
                    }
                }
                // Emit event
                let _ = app.emit("tray-reset", ());
                // Update tooltip
                if let Some(tray) = app.tray_by_id(TRAY_ID) {
                    let _ = tray.set_tooltip(Some("语文兔 - 就绪"));
                }
            }
            "transcribe" => {
                open_transcribe_window(app, "Tray");
            }
            "quit" => {
                use std::sync::atomic::Ordering;
                if let Some(flag) = app.try_state::<std::sync::Arc<std::sync::atomic::AtomicBool>>()
                {
                    flag.store(true, Ordering::SeqCst);
                }
                app.exit(0);
            }
            "settings" => {
                open_settings_window(app, "Tray");
            }
            id if id.starts_with("undo-mistouch:") => {
                let batch_id: u64 = id
                    .strip_prefix("undo-mistouch:")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                info!("Tray: undo mistouch discard batch {batch_id}");
                let pending = app
                    .state::<Arc<crate::commands::data_management_cmd::PendingDeletes>>()
                    .inner()
                    .clone();
                if let Err(e) = pending.restore_with_id(batch_id) {
                    // Restore failure must not be silent to the user (data-page
                    // restore surfaces via error bar; tray path has only tooltip).
                    warn!("undo mistouch restore failed: {e:?}");
                    if let Some(tray) = app.tray_by_id(TRAY_ID) {
                        let _ = tray.set_tooltip(Some(
                            "撤销失败：录音未能恢复，可在数据目录 .dl_pending 手动找回",
                        ));
                    }
                }
                set_mistouch_undo(app, None);
            }
            _ => {}
        })
        .build(app)?;

    Ok(())
}

/// Open the transcribe window: show-or-build via `PendingTranscribe` /
/// `open_window_impl`. Shared by the tray menu arm and the M6-a
/// open-window hotkey callback (extracted verbatim from the former tray
/// arm — behavior unchanged). `source` labels the failure log with the
/// actual trigger ("Tray" / "Hotkey") — the helper cannot know its
/// caller.
pub(crate) fn open_transcribe_window<R: Runtime>(app: &AppHandle<R>, source: &'static str) {
    if let Some(pt) = app.try_state::<crate::commands::transcribe_cmd::PendingTranscribe>()
        && let Err(e) = crate::commands::transcribe_cmd::open_window_impl(app, &pt)
    {
        info!("{source}: open transcribe window failed: {e}");
    }
}

/// Single builder for the settings window — the six window parameters
/// (title/size/resizable/center/visible/background) live here once; the
/// two entry-point families (tray menu + M6-a open-window hotkey via
/// `open_settings_window`; first-run missing-model via lib.rs
/// `open_settings_at_model_page`) differ only in url and optional
/// post-load eval. The caller retains its own error handling and any
/// devtools-only behavior.
pub(crate) fn build_settings_window<R: Runtime>(
    app: &AppHandle<R>,
    url: WebviewUrl,
    on_finished_eval: Option<&'static str>,
) -> tauri::Result<WebviewWindow<R>> {
    let mut builder = WebviewWindowBuilder::new(app, "settings", url)
        .title("语文兔语音输入法 - 设置")
        .inner_size(560.0, 620.0)
        .resizable(true)
        .center()
        .visible(false)
        .background_color(tauri::webview::Color(0xFA, 0xFA, 0xF8, 0xFF));
    if let Some(eval) = on_finished_eval {
        builder = builder.on_page_load(move |window, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Finished {
                let _ = window.eval(eval);
            }
        });
    }
    builder.build()
}

/// Open the settings window: show if it exists, build it otherwise.
/// Shared by the tray menu arm and the M6-a open-window hotkey callback
/// (extracted verbatim from the former tray arm — behavior unchanged).
/// `source` labels the build-failure log with the actual trigger ("Tray"
/// / "Hotkey") — the shared helper cannot know its caller.
pub(crate) fn open_settings_window<R: Runtime>(app: &AppHandle<R>, source: &'static str) {
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.set_focus();
    } else {
        match build_settings_window(app, WebviewUrl::App("settings.html".into()), None) {
            Ok(window) => {
                let _ = window.show();
                #[cfg(feature = "devtools")]
                {
                    if let Some(w) = app.get_webview_window("settings") {
                        w.open_devtools();
                    }
                }
            }
            Err(e) => warn!("{source}: open settings window build failed: {e}"),
        }
    }
}
