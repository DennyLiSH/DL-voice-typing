/// Build a policy unsnapshoted-field list: the shared base entries in this
/// macro body followed by the given per-policy extensions.
///
/// The base literals below are the single source of the fields neither
/// session policy snapshots — `NON_PIPELINE_FIELDS` (the zero-argument
/// invocation) and both session policies' exclusion lists expand from
/// here. Per-field comments live only at this definition site (comments
/// are not part of macro expansion); invoke with string literals only,
/// one per field the policy additionally excludes.
///
/// Must be defined before the `pub mod` declarations below: `macro_rules!`
/// scoping is textual, and the session modules invoke it.
macro_rules! unsnapshoted_fields {
    ($($field:literal),* $(,)?) => {
        &[
            // Shared base: fields neither session policy snapshots.
            "llm_api_key",            // live-read per LLM call for key rotation
            "autostart",              // app-lifecycle concern, not pipeline
            "review_before_paste",    // delivery route decided per pipeline (mode fold / on-demand paste)
            "hotkey",                 // hotkey re-registration is independent of the session policy
            "download_mirror",        // only used at model fetch time
            "record_only_enabled",    // mode gate lives at the hotkey level, not in a session policy
            "record_only_hotkey",     // hotkey re-registration is independent of the session policy
            "open_settings_hotkey",   // window-lifecycle concern (M6-a)
            "open_transcribe_hotkey", // window-lifecycle concern (M6-a)
            // Per-policy extensions.
            $($field,)*
        ]
    };
}

/// AppConfig fields that neither session policy snapshots — the shared base
/// of the two session policies' unsnapshoted-field lists.
///
/// `SessionPolicy` (recording_session) expands this base with zero
/// extensions into `KNOWN_UNSNAPSHOTED_FIELDS`; `RecordOnlyPolicy`
/// (record_only_session) appends its LLM/realtime/data-saving extensions
/// into `RECORD_ONLY_KNOWN_UNSNAPSHOTED_FIELDS`. Adding a new AppConfig
/// field requires snapshotting it in each policy or listing it in that
/// policy's list — the two field-coverage audits plus the base-subset test
/// in `crate::tests::policy_audit` enforce the decision.
#[allow(dead_code)] // referenced by the base-subset audit test (crate::tests::policy_audit)
pub(crate) const NON_PIPELINE_FIELDS: &[&str] = unsnapshoted_fields!();

pub mod config_cmd;
pub mod data_management_cmd;
pub mod delivery_controller;
pub mod download;
pub mod error_history;
pub mod hotkey_pipeline;
pub mod llm_cmd;
pub mod log_cmd;
pub(crate) mod open_window_hotkey;
pub mod perf_cmd;
pub(crate) mod pipeline_state;
pub(crate) mod record_only_session;
pub(crate) mod recording_session;
pub(crate) use open_window_hotkey::{WindowKind, make_open_window_callback};
pub mod review;
pub(crate) mod review_provider;
pub mod transcribe_cmd;
pub mod window_controller;

use std::sync::Arc;
use tauri::Emitter as TauriEmitter;

/// Trait for emitting events to the frontend.
/// Abstracts `tauri::AppHandle.emit()` for testability.
/// Uses `serde_json::Value` for trait-object safety.
pub trait EventEmitter: Send + Sync {
    fn emit(&self, event: &str, payload: serde_json::Value);
}

/// Build the throttled RMS-emitting audio callback.
///
/// Single source for the `audio-rms` contract: the event name and the
/// payload shape (a BARE f32 — not an object) live here. The throttle
/// interval is a PARAMETER — the classic pipeline uses 33 ms, the
/// record-only session 100 ms — so each call site keeps choosing its
/// own interval.
///
/// RETURN SHAPE: despite the `_sink` in its name, this returns the
/// AUDIO-BLOCK callback — `impl Fn(&[f32]) + Send + Sync`, one audio
/// block in, at most one `audio-rms` event out per throttle window. The
/// inner per-sample `Fn(f32)` sink is an implementation detail of this
/// function, NOT the value handed back to the caller.
pub(crate) fn throttled_rms_emit_sink(
    emitter: Arc<dyn EventEmitter>,
    interval_ms: u64,
) -> impl Fn(&[f32]) + Send + Sync {
    let sink = Arc::new(move |rms_val: f32| {
        emitter.emit(
            "audio-rms",
            serde_json::to_value(rms_val).unwrap_or_default(),
        );
    });
    crate::audio::throttled_rms_callback(interval_ms, sink)
}

/// Tauri-based event emitter for production use.
pub(crate) struct TauriEventEmitter {
    app: tauri::AppHandle,
}

impl TauriEventEmitter {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl EventEmitter for TauriEventEmitter {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        let _ = TauriEmitter::emit(&self.app, event, payload);
    }
}

type EventHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Mock event emitter for testing. Records all emitted events.
pub struct MockEmitter {
    events: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    /// Optional test hook fired on every emit AFTER the event is recorded.
    /// Used by cancel-gate tests to flip the cancel token at a precise
    /// pipeline point (e.g. on `transcription-complete`, which is emitted
    /// between gate 1 and gate 2 — preset-true tokens exit at gate 1 and
    /// make every downstream gate test vacuous).
    on_event: std::sync::Mutex<Option<EventHook>>,
}

impl Default for MockEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl MockEmitter {
    /// Create a new mock emitter with an empty event log.
    pub fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(Vec::new()),
            on_event: std::sync::Mutex::new(None),
        }
    }

    /// Install a callback fired on every `emit` (after recording). The
    /// callback receives the event name; filter inside it.
    pub fn set_on_event(&self, cb: EventHook) {
        if let Some(mut guard) =
            crate::util::lock_mutex(&self.on_event, "MockEmitter::set_on_event")
        {
            *guard = Some(cb);
        }
    }

    /// Drain and return all recorded (event, payload) pairs.
    pub fn take_events(&self) -> Vec<(String, serde_json::Value)> {
        crate::util::lock_mutex(&self.events, "MockEmitter::take_events")
            .map(|mut guard| guard.drain(..).collect())
            .unwrap_or_default()
    }
}

impl EventEmitter for MockEmitter {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        if let Some(mut guard) = crate::util::lock_mutex(&self.events, "MockEmitter::emit") {
            guard.push((event.to_string(), payload));
        }
        // The hook is cloned out and invoked WITHOUT holding the on_event
        // lock (the guard is dropped when the and_then closure returns),
        // so the callback may safely re-enter emit — or call take_events
        // — without deadlocking.
        let hook = crate::util::lock_mutex(&self.on_event, "MockEmitter::emit_on_event")
            .and_then(|guard| guard.clone());
        if let Some(cb) = hook {
            cb(event);
        }
    }
}

// Type re-exports used by lib.rs / tests + the hotkey callback ctor.
// Command functions are always referenced by full path in
// generate_handler; do not re-add function re-exports.
pub use download::{DownloadState, ModelsResponse};
pub(crate) use hotkey_pipeline::make_hotkey_callback;
pub use review::PendingReview;
pub use window_controller::WindowController;

#[cfg(test)]
mod tests {
    use super::*;

    /// The `audio-rms` payload contract: the event name is "audio-rms"
    /// and the payload is a BARE f32 (a JSON number) — NOT an object.
    /// The frontend reads the payload as a number, so an object shape
    /// would silently break the level meter.
    #[test]
    fn throttled_rms_emit_sink_emits_bare_f32_payload() {
        let emitter = Arc::new(MockEmitter::new());
        let sink_emitter: Arc<dyn EventEmitter> = emitter.clone();
        // interval 0 → the throttle window is always open.
        let on_rms = throttled_rms_emit_sink(sink_emitter, 0);
        on_rms(&vec![0.5f32; 128]);

        let events = emitter.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "audio-rms");
        assert!(
            events[0].1.is_number(),
            "payload must be a bare f32 number, not an object: {:?}",
            events[0].1
        );
        assert_eq!(events[0].1.as_f64(), Some(0.5));
    }
}
