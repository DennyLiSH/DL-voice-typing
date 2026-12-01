//! Self-tests for the mock components (MockEngine, MockClipboard,
//! MockCorrector, MockAudioCapture, MockEmitter) plus smoke tests that
//! combine them with the state machine / ConfigCache. No full PipelineState
//! is constructed here — that would pull in TauriWindowController and its
//! win32 DLL dependencies at link time.

use crate::audio::{AudioCaptureProvider, MockAudioCapture};
use crate::clipboard::{ClipboardProvider, MockClipboard};
use crate::commands::{EventEmitter, MockEmitter};
use crate::config::AppConfig;
use crate::llm::{MockCorrector, TextCorrector};
use crate::speech::{SpeechEngine, mock::MockEngine};
use crate::state::StateMachine;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Mock component interactions
// ---------------------------------------------------------------------------

#[test]
fn test_mock_engine_transcribes() {
    let engine = MockEngine::new("test transcription");
    let result = engine.transcribe_sync(&[0.5f32; 1600]);
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), "test transcription");
}

#[test]
fn test_mock_engine_is_ready() {
    let engine = MockEngine::new("test");
    assert!(engine.is_ready());
}

#[test]
fn test_mock_clipboard_cycle() {
    let cb = MockClipboard::new();
    assert!(cb.save().is_ok());
    assert!(cb.inject_text("hello").is_ok());
    assert!(cb.restore().is_ok());
}

#[test]
fn test_mock_corrector_corrects() {
    let corrector = MockCorrector::new("corrected");
    let result = corrector.correct_sync("original");
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), "corrected");
}

#[test]
fn test_mock_audio_capture_lifecycle() {
    let mut ac = MockAudioCapture::new();
    assert!(!ac.is_capturing());
    assert!(ac.sample_rate().is_none());
    assert!(ac.start(Box::new(|_data: &[f32]| {})).is_ok());
    assert!(ac.is_capturing());
    ac.stop();
    assert!(!ac.is_capturing());
}

#[test]
fn test_config_cache_round_trip() {
    let config = AppConfig {
        language: crate::config::Language::Zh,
        ..Default::default()
    };
    let cache = crate::config::ConfigCache::new(config.clone());
    let cached = cache.read_cached();
    assert_eq!(cached.language, crate::config::Language::Zh);
}

// ---------------------------------------------------------------------------
// State machine + mock engine integration
// ---------------------------------------------------------------------------

#[test]
fn test_state_machine_with_mock_engine() {
    let mut sm = StateMachine::new();
    sm.start_recording().unwrap();
    sm.stop_recording().unwrap();

    let engine = MockEngine::new("hello world");
    let audio = vec![0.5f32; 1600];
    let text = engine.transcribe_sync(&audio).unwrap();

    sm.transcribing_to_injecting().unwrap();

    let cb = MockClipboard::new();
    cb.save().unwrap();
    cb.inject_text(&text).unwrap();

    sm.finish_injecting().unwrap();
    assert_eq!(sm.state(), crate::state::StateTag::Idle);
}

// ---------------------------------------------------------------------------
// EventEmitter integration
// ---------------------------------------------------------------------------

#[test]
fn test_emitter_records_events() {
    let emitter = MockEmitter::new();
    emitter.emit("test-event", serde_json::json!("payload"));
    emitter.emit("another", serde_json::Value::Null);

    let events = emitter.take_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "test-event");
    assert_eq!(events[1].0, "another");
}

#[test]
fn test_emitter_trait_object_dispatch() {
    // Two handles share one MockEmitter: one is erased to the trait object
    // (the dispatch under test — Arc<dyn EventEmitter> cannot be downcast
    // back to the concrete type), the other keeps the concrete type so the
    // recorded events can be read back.
    let emitter = Arc::new(MockEmitter::new());
    let dyn_emitter: Arc<dyn EventEmitter> = emitter.clone();
    dyn_emitter.emit("injection-complete", serde_json::Value::Null);
    dyn_emitter.emit("speech-error", serde_json::json!("test error"));

    let events = emitter.take_events();
    assert_eq!(events.len(), 2, "expected both events, got {events:?}");
    assert_eq!(events[0].0, "injection-complete");
    assert_eq!(events[0].1, serde_json::Value::Null);
    assert_eq!(events[1].0, "speech-error");
    assert_eq!(events[1].1, serde_json::json!("test error"));
}

/// The `on_event` hook must be re-entrant: a hook that calls `emit` again
/// from inside the callback must not deadlock on the `on_event` lock.
/// Watchdog form: the emit sequence runs on a worker thread; the main
/// thread panics after 5s instead of hanging the whole test harness.
#[test]
fn mock_emitter_hook_may_reenter_emit() {
    let emitter = Arc::new(MockEmitter::new());
    {
        let hooked = emitter.clone();
        emitter.set_on_event(Arc::new(move |event: &str| {
            // Guard: without this, the hook re-emits its own event forever.
            if event != "inner" {
                hooked.emit("inner", serde_json::Value::Null);
            }
        }));
    }

    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let worker = emitter.clone();
    std::thread::spawn(move || {
        worker.emit("outer", serde_json::Value::Null);
        let _ = tx.send(());
    });

    if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
        rx.recv_timeout(std::time::Duration::from_secs(5))
    {
        panic!("deadlock regression: MockEmitter hook re-entered emit while holding the lock");
    }

    let events = emitter.take_events();
    assert_eq!(events.len(), 2, "expected outer + inner, got {events:?}");
    assert_eq!(events[0].0, "outer");
    assert_eq!(events[1].0, "inner");
}
