use std::sync::Arc;
use tauri::{Emitter, Manager, Position};

/// Abstract window operations for the hotkey pipeline.
/// Decouples pipeline logic from Tauri-specific window names and positioning.
pub trait WindowController: Send + Sync {
    /// Show the floating recording indicator near the text caret.
    /// Returns `true` if the window was found and shown.
    fn show_floating_near_caret(&self) -> bool;
    /// Hide the floating recording indicator.
    fn hide_floating(&self);
    /// Show the review window near the text caret, clamped to monitor bounds.
    /// Returns `true` if the window was found and shown.
    fn show_review_near_caret(&self) -> bool;
    /// Hide the review window.
    fn hide_review(&self);
    /// Set the final transcription text into the visible review window's
    /// textarea (caret to end, scroll to bottom, enable the confirm button).
    /// DOM knowledge lives inside this seam, not at callers.
    /// Returns `true` if the window was found.
    fn set_review_text(&self, text: &str) -> bool;
    /// Emit a review-final-text event.
    fn emit_review_final_text(&self, text: &str);
    /// Restore focus to the saved foreground window handle.
    fn restore_foreground_hwnd(&self, hwnd: isize);
    /// Show the floating indicator pinned to the primary monitor's work-area
    /// bottom-right corner (record-only long sessions — must not cover the
    /// caret where the user keeps typing). Returns `true` if shown.
    fn show_floating_corner(&self) -> bool;
    /// Update the system tray tooltip (secondary status channel for
    /// record-only sessions whose floating window may be occluded).
    fn set_tray_tooltip(&self, tooltip: &str);
}

/// Tauri-based implementation of window operations.
pub struct TauriWindowController {
    app: tauri::AppHandle,
}

impl TauriWindowController {
    /// Create a new Tauri window controller wrapping the given app handle.
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl WindowController for TauriWindowController {
    fn show_floating_near_caret(&self) -> bool {
        let (cx, cy) = crate::win32::get_caret_screen_pos();
        let win_half = 90.0;
        let offset = 40.0;
        let x = cx - offset - win_half;
        let y = cy - offset - win_half;
        if let Some(win) = self.app.get_webview_window("floating") {
            let _ = win.set_position(Position::Logical(tauri::LogicalPosition::new(x, y)));
            let _ = win.show();
            true
        } else {
            false
        }
    }

    fn hide_floating(&self) {
        if let Some(win) = self.app.get_webview_window("floating") {
            let _ = win.hide();
        }
    }

    fn show_review_near_caret(&self) -> bool {
        let (cx, cy) = crate::win32::get_caret_screen_pos();
        let mut x = cx + 10.0;
        let mut y = cy + 20.0;
        let win_w = 420.0_f64;
        let win_h = 220.0_f64;
        if let Some((left, top, right, bottom)) =
            crate::win32::get_monitor_work_area(cx as i32, cy as i32)
        {
            x = x.min(right as f64 - win_w).max(left as f64);
            y = y.min(bottom as f64 - win_h).max(top as f64);
        }
        if let Some(win) = self.app.get_webview_window("review") {
            let _ = win.set_position(Position::Logical(tauri::LogicalPosition::new(x, y)));
            let _ = win.show();
            let _ = self.app.emit("review-show", ());
            let _ = win.set_focus();
            true
        } else {
            false
        }
    }

    fn hide_review(&self) {
        if let Some(win) = self.app.get_webview_window("review") {
            let _ = win.hide();
        }
    }

    fn set_review_text(&self, text: &str) -> bool {
        if let Some(win) = self.app.get_webview_window("review") {
            let json_text = match serde_json::to_string(text) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("set_review_text: failed to serialize final text: {e}");
                    String::new()
                }
            };
            let js = format!(
                "(function(){{\
                 var t=document.getElementById('review-text');\
                 if(t){{t.value={json_text};t.selectionStart=t.selectionEnd=t.value.length;t.scrollTop=t.scrollHeight;}}\
                 var b=document.getElementById('btn-confirm');\
                 if(b){{b.disabled=false;}}\
                 }})()"
            );
            let _ = win.eval(&js);
            true
        } else {
            false
        }
    }

    fn emit_review_final_text(&self, text: &str) {
        let _ = self.app.emit("review-final-text", text);
    }

    fn restore_foreground_hwnd(&self, hwnd: isize) {
        crate::win32::restore_foreground_hwnd(hwnd);
    }

    fn show_floating_corner(&self) -> bool {
        // (0, 0) = monitor-from-point origin → the primary monitor's work
        // area (the point (0,0) always lies on the primary). Deliberately NOT
        // the caret coordinates — the record-only indicator must stay away
        // from where the user is typing.
        let win_w = 180.0_f64;
        let win_h = 180.0_f64;
        let margin = 12.0;
        let mut x = 0.0;
        let mut y = 0.0;
        if let Some((_left, _top, right, bottom)) = crate::win32::get_monitor_work_area(0, 0) {
            x = (right as f64 - win_w - margin).max(0.0);
            y = (bottom as f64 - win_h - margin).max(0.0);
        }
        if let Some(win) = self.app.get_webview_window("floating") {
            let _ = win.set_position(Position::Logical(tauri::LogicalPosition::new(x, y)));
            let _ = win.show();
            true
        } else {
            false
        }
    }

    fn set_tray_tooltip(&self, tooltip: &str) {
        if let Some(tray) = self.app.tray_by_id(crate::tray::TRAY_ID) {
            let _ = tray.set_tooltip(Some(tooltip));
        }
    }
}

/// No-op window controller for tests or headless environments.
pub struct NoopWindowController;

impl WindowController for NoopWindowController {
    fn show_floating_near_caret(&self) -> bool {
        true
    }
    fn hide_floating(&self) {}
    fn show_review_near_caret(&self) -> bool {
        true
    }
    fn hide_review(&self) {}
    fn set_review_text(&self, _text: &str) -> bool {
        true
    }
    fn emit_review_final_text(&self, _text: &str) {}
    fn restore_foreground_hwnd(&self, _hwnd: isize) {}
    fn show_floating_corner(&self) -> bool {
        true
    }
    fn set_tray_tooltip(&self, _tooltip: &str) {}
}

/// Helper to create the appropriate window controller from an AppHandle.
pub fn window_controller_from_app(app: &tauri::AppHandle) -> Arc<dyn WindowController> {
    Arc::new(TauriWindowController::new(app.clone()))
}
