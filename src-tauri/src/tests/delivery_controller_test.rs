//! DeliveryController unit tests.
//!
//! These tests exercise the single authority for the post-transcription
//! delivery lifecycle: direct inject, review show/fallback, confirm, cancel,
//! and clipboard restore on failure.

use crate::audio::MockAudioCapture;
use crate::clipboard::MockClipboard;
use crate::commands::MockEmitter;
use crate::commands::pipeline_state::PipelineState;
use crate::commands::recording_session::SessionPolicy;
use crate::commands::review_provider::{MockReviewProvider, ReviewProvider};
use crate::commands::window_controller::WindowController;
use crate::config::AppConfig;
use crate::data_saving::SaveResult;
use crate::llm::MockCorrector;
use crate::perf::PerfTimer;
use crate::speech::mock::MockEngine;
use crate::state::{StateMachine, StateTag};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::commands::delivery_controller::{
    DeliveryRequest, DeliveryRoute, FocusOps, InjectError, TakenContext,
};

fn build_ps() -> (PipelineState, Arc<MockEmitter>) {
    build_ps_with_clipboard(Arc::new(MockClipboard::new()))
}

fn build_ps_with_clipboard(clipboard: Arc<MockClipboard>) -> (PipelineState, Arc<MockEmitter>) {
    build_ps_with_clipboard_and_review(clipboard, Arc::new(MockReviewProvider::new()))
}

fn build_ps_with_clipboard_and_review(
    clipboard: Arc<MockClipboard>,
    review: Arc<MockReviewProvider>,
) -> (PipelineState, Arc<MockEmitter>) {
    let sm = Arc::new(Mutex::new(StateMachine::new()));
    let ac = Arc::new(Mutex::new(MockAudioCapture::new()));
    let engine = Arc::new(MockEngine::new("test"));
    let emitter = Arc::new(MockEmitter::new());
    let ps = crate::commands::pipeline_state::TestComponents::default()
        .with_sm(sm)
        .with_ac(ac)
        .with_engine(engine)
        .with_clipboard(clipboard)
        .with_cached_llm(Arc::new(Mutex::new(Some(Arc::new(MockCorrector::new(
            "corrected",
        ))))))
        .with_emitter(emitter.clone())
        .with_review(review)
        .build();
    (ps, emitter)
}

fn build_policy() -> SessionPolicy {
    SessionPolicy::from_config(&AppConfig::default())
}

fn to_reviewing(ps: &PipelineState) {
    ps.sm_start_recording();
    ps.sm_stop_recording();
    ps.sm_transcribing_to_reviewing();
}

fn to_transcribing(ps: &PipelineState) {
    ps.sm_start_recording();
    ps.sm_stop_recording();
}

fn event_names(emitter: &MockEmitter) -> Vec<String> {
    emitter
        .take_events()
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

#[tokio::test]
async fn test_inject_direct_succeeds() {
    let (ps, emitter) = build_ps();
    // inject_direct's entry transition moves Transcribing -> Injecting, so the
    // state must be Transcribing (not pre-advanced to Injecting) when called.
    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Direct,
                text: "hello world".to_string(),
                transcription: "hello world".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let names = event_names(&emitter);
    assert!(names.contains(&"injection-complete".to_string()));
}

#[tokio::test]
async fn test_show_review_enters_reviewing() {
    let (ps, emitter) = build_ps();
    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "review me".to_string(),
                transcription: "review me".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));
    let names = event_names(&emitter);
    assert!(!names.contains(&"injection-complete".to_string()));
}

#[tokio::test]
async fn test_show_review_fallback_injects_when_window_missing() {
    // NoopWindowController::show_review_near_caret always returns false, so
    // show_review must fall back to direct injection.
    let (ps, emitter) = build_ps();
    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    // Swap to a window controller that pretends the review window is missing.
    let ps = ps
        .test_components()
        .with_window_controller(Arc::new(HiddenReviewWindowController))
        .build();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "fallback text".to_string(),
                transcription: "fallback text".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let names = event_names(&emitter);
    assert!(names.contains(&"injection-complete".to_string()));
}

#[tokio::test]
async fn show_review_fallback_clears_context() {
    // Regression for M1 fix: fallback path must clear DeliveryContext to prevent
    // residual foreground_hwnd from polluting the next review cycle's focus
    // restoration (stale HWND → data delivery target confusion security channel).
    let (ps, _emitter) = build_ps();
    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    // Swap to a window controller that pretends the review window is missing,
    // forcing show_review into the fallback direct-injection branch.
    let ps = ps
        .test_components()
        .with_window_controller(Arc::new(HiddenReviewWindowController))
        .build();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "fallback text".to_string(),
                transcription: "fallback text".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    // After M1 fix, fallback path calls take_context() to clear residual state.
    // show_review's classic-review prefix (save_foreground + take_foreground +
    // store_foreground at delivery_controller.rs:243-246) runs before the
    // fallback branch, so without the fix foreground_hwnd would leak a sentinel
    // value (MockReviewProvider uses 42) into the next review cycle. This
    // indirectly guarantees stale HWND cannot hijack the next inject_text path.
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _perf,
        press_timer: t_press,
    } = ps.delivery().take_context();
    assert!(
        hwnd.is_none(),
        "foreground_hwnd must be cleared after fallback (got {hwnd:?})"
    );
    assert!(data.is_none(), "review_data must be cleared after fallback");
    assert!(
        t_press.is_none(),
        "t_press_for_e2e must be cleared after fallback"
    );
}

#[tokio::test]
async fn test_confirm_review_injects_and_returns_idle() {
    let (ps, emitter) = build_ps();
    to_reviewing(&ps);

    let confirm_result = ps
        .delivery()
        .confirm_review(&ps, "confirmed text".to_string())
        .await;
    assert!(
        confirm_result.is_ok(),
        "confirm from Reviewing should succeed"
    );

    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let names = event_names(&emitter);
    assert!(names.contains(&"injection-complete".to_string()));
}

#[tokio::test]
async fn test_confirm_review_from_idle_returns_error() {
    let (ps, _emitter) = build_ps();

    let result = ps.delivery().confirm_review(&ps, "text".to_string()).await;
    assert!(result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
}

#[tokio::test]
async fn test_confirm_review_from_recording_returns_error_and_resets() {
    let (ps, _emitter) = build_ps();
    ps.sm_start_recording();

    let result = ps.delivery().confirm_review(&ps, "text".to_string()).await;
    assert!(result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
}

#[tokio::test]
async fn test_cancel_review_returns_to_idle() {
    let (ps, _emitter) = build_ps();
    to_reviewing(&ps);

    let cancel_result = ps.delivery().cancel_review(&ps).await;
    assert!(
        cancel_result.is_ok(),
        "cancel from Reviewing should succeed"
    );

    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
}

#[tokio::test]
async fn test_cancel_review_from_idle_returns_error() {
    let (ps, _emitter) = build_ps();
    // No state setup: starts in Idle.

    let cancel_result = ps.delivery().cancel_review(&ps).await;
    assert!(cancel_result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
}

#[tokio::test]
async fn test_cancel_review_clipboard_restore_failure_still_returns_idle() {
    let (ps, _emitter) = build_ps();
    to_reviewing(&ps);

    let failing_clipboard = Arc::new(MockClipboard::new().with_restore_error("restore failed"));
    let ps_with_failing = ps
        .test_components()
        .with_clipboard(failing_clipboard)
        .build();

    let cancel_result = ps_with_failing
        .delivery()
        .cancel_review(&ps_with_failing)
        .await;
    assert!(
        cancel_result.is_ok(),
        "cancel must return Ok even when clipboard restore fails"
    );
    assert_eq!(ps_with_failing.sm_state(), Some(StateTag::Idle));
}

#[tokio::test]
async fn test_clipboard_restore_on_inject_failure() {
    let (ps, emitter) = build_ps();
    // inject_direct's entry transition expects Transcribing, not Injecting.
    to_transcribing(&ps);

    let mock = Arc::new(MockClipboard::new().with_inject_error("inject failed"));
    let failing_clipboard = mock.clone();
    let ps_with_failing = ps
        .test_components()
        .with_clipboard(failing_clipboard)
        .build();

    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();
    ps_with_failing
        .delivery()
        .deliver(
            &ps_with_failing,
            DeliveryRequest {
                route: DeliveryRoute::Direct,
                text: "hello".to_string(),
                transcription: "hello".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    assert_eq!(ps_with_failing.sm_state(), Some(StateTag::Idle));
    assert!(
        mock.restored(),
        "clipboard should be restored on inject failure"
    );
    let events = emitter.take_events();
    let injection_error = events
        .iter()
        .find(|(n, _)| n == "injection-error")
        .map(|(_, v)| v.clone())
        .expect("injection-error must be emitted on inject failure");
    assert_eq!(
        injection_error,
        serde_json::Value::String(
            crate::commands::delivery_controller::INJECTION_ERROR_USER_MSG.to_string()
        )
    );
}

/// Window controller that records every call name (cleanup-ordering asserts).
/// `set_review_text` entries carry the delivered text as a payload suffix
/// (same convention as the watchdog mock's `set_tray_tooltip:{tooltip}`).
struct CallRecordingWindowController {
    calls: Arc<Mutex<Vec<String>>>,
}

impl WindowController for CallRecordingWindowController {
    fn show_floating_near_caret(&self) -> bool {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push("show_floating".into());
        }
        true
    }
    fn hide_floating(&self) {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push("hide_floating".into());
        }
    }
    fn show_review_near_caret(&self) -> bool {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push("show_review".into());
        }
        true
    }
    fn hide_review(&self) {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push("hide_review".into());
        }
    }
    fn set_review_text(&self, text: &str) -> bool {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push(format!("set_review_text:{text}"));
        }
        true
    }
    fn restore_foreground_hwnd(&self, _hwnd: isize) {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push("restore_foreground".into());
        }
    }
    fn show_floating_corner(&self) -> bool {
        if let Some(mut c) = crate::util::lock_mutex(&self.calls, "rw_controller") {
            c.push("show_floating_corner".into());
        }
        true
    }
    fn set_tray_tooltip(&self, _tooltip: &str) {}
}

/// Window controller that simulates a missing review window so the fallback
/// direct-injection path in `show_review` is exercised.
struct HiddenReviewWindowController;

impl WindowController for HiddenReviewWindowController {
    fn show_floating_near_caret(&self) -> bool {
        true
    }
    fn hide_floating(&self) {}
    fn show_review_near_caret(&self) -> bool {
        false
    }
    fn hide_review(&self) {}
    fn set_review_text(&self, _text: &str) -> bool {
        true
    }
    fn restore_foreground_hwnd(&self, _hwnd: isize) {}
    fn show_floating_corner(&self) -> bool {
        true
    }
    fn set_tray_tooltip(&self, _tooltip: &str) {}
}

// -----------------------------------------------------------------------------
// Task 2 regression: confirm_from_reviewing must restore foreground focus again
// when injection fails, so the user is not left in the review window.
// -----------------------------------------------------------------------------

/// Window controller that records restore_foreground_hwnd calls for verification.
struct RecordingWindowController {
    calls: Mutex<Vec<(String, Option<isize>)>>,
}

impl RecordingWindowController {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, name: &str, hwnd: Option<isize>) {
        if let Ok(mut guard) = self.calls.lock() {
            guard.push((name.to_string(), hwnd));
        }
    }

    fn take_calls(&self) -> Vec<(String, Option<isize>)> {
        crate::util::lock_mutex(&self.calls, "RecordingWindowController::calls")
            .map(|mut guard| guard.drain(..).collect())
            .unwrap_or_default()
    }
}

impl WindowController for RecordingWindowController {
    fn show_floating_near_caret(&self) -> bool {
        true
    }
    fn hide_floating(&self) {}
    fn show_review_near_caret(&self) -> bool {
        true
    }
    fn hide_review(&self) {
        self.record("hide_review", None);
    }
    fn set_review_text(&self, _text: &str) -> bool {
        true
    }
    fn restore_foreground_hwnd(&self, hwnd: isize) {
        self.record("restore_foreground_hwnd", Some(hwnd));
    }
    fn show_floating_corner(&self) -> bool {
        true
    }
    fn set_tray_tooltip(&self, _tooltip: &str) {}
}

#[tokio::test]
async fn confirm_review_error_branch_restores_focus() {
    // Clipboard that succeeds at save() but fails at inject_text().
    let failing_clipboard = Arc::new(MockClipboard::new().with_inject_error("inject failed"));

    let recording = Arc::new(RecordingWindowController::new());

    let (base_ps, emitter) = build_ps();
    let ps = base_ps
        .test_components()
        .with_clipboard(failing_clipboard)
        .with_window_controller(recording.clone())
        .build();

    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "review me".to_string(),
                transcription: "review me".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));

    let result = ps
        .delivery()
        .confirm_review(&ps, "confirmed text".to_string())
        .await;
    assert!(
        result.is_ok(),
        "confirm_review returns Ok even on inject failure"
    );

    let restore_calls: Vec<_> = recording
        .take_calls()
        .into_iter()
        .filter(|(name, _)| name == "restore_foreground_hwnd")
        .collect();

    assert_eq!(
        restore_calls.len(),
        2,
        "focus must be restored before inject and again on inject failure"
    );
    assert_eq!(restore_calls[0].1, Some(42));
    assert_eq!(restore_calls[1].1, Some(42));

    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    let events = emitter.take_events();
    let injection_error = events
        .iter()
        .find(|(n, _)| n == "injection-error")
        .map(|(_, v)| v.clone())
        .expect("injection-error must be emitted on confirm inject failure");
    assert_eq!(
        injection_error,
        serde_json::Value::String(
            crate::commands::delivery_controller::INJECTION_ERROR_USER_MSG.to_string()
        )
    );
}

// -----------------------------------------------------------------------------
// Task 4 (arch-deepening round 6): inject-failure cleanup routes through
// FinishOutcome::Failure. The two tests above each cover a subset of the
// failure recipe (restore + injection-error payload; focus-restore count).
// This test asserts the FULL recipe end-to-end on the confirm path: emit,
// clipboard restore, second foreground restore, hide_review → hide_floating
// ORDER, sm reset to Idle, and the two negatives — no perf finalize (no
// perf-metrics event) and no data-saving JSON rewrite (byte-identical file).
// -----------------------------------------------------------------------------

#[tokio::test]
async fn confirm_inject_failure_asserts_full_failure_recipe() {
    // Clipboard that succeeds at save() but fails at inject_text().
    let mock = Arc::new(MockClipboard::new().with_inject_error("inject failed"));

    let calls = Arc::new(Mutex::new(Vec::new()));

    // A real recording JSON so "no JSON update" is observable: if the Failure
    // arm wrongly ran update_json_deliver/update_json_cancel, the file would
    // be rewritten (set_transcription_result is load → mutate → atomic write).
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dl-voice-typing-test-dc-failure-no-json-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let json_path = dir.join("failure-recipe.json");
    std::fs::write(&json_path, "{\"dropped_blocks\":0}").expect("write metadata fixture");

    let (base_ps, emitter) = build_ps();
    let ps = base_ps
        .test_components()
        .with_clipboard(mock.clone())
        .with_window_controller(Arc::new(CallRecordingWindowController {
            calls: calls.clone(),
        }))
        .build();

    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();
    let save_result = Some(SaveResult {
        wav_path: dir.join("failure-recipe.wav"),
        json_path: json_path.clone(),
    });

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "review me".to_string(),
                transcription: "raw transcription".to_string(),
                save_result,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;
    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));

    let json_before = std::fs::read(&json_path).expect("read metadata before confirm");

    let result = ps
        .delivery()
        .confirm_review(&ps, "confirmed text".to_string())
        .await;
    assert!(
        result.is_ok(),
        "confirm_review returns Ok even on inject failure"
    );

    // Failure recipe end-state: state machine reset to Idle.
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    // Clipboard restored on the failure path (unconditional restore_clipboard).
    assert!(
        mock.restored(),
        "clipboard must be restored on inject failure"
    );

    // injection-error emitted with the fixed user-facing summary.
    let events = emitter.take_events();
    let injection_error = events
        .iter()
        .find(|(n, _)| n == "injection-error")
        .map(|(_, v)| v.clone())
        .expect("injection-error must be emitted on confirm inject failure");
    assert_eq!(
        injection_error,
        serde_json::Value::String(
            crate::commands::delivery_controller::INJECTION_ERROR_USER_MSG.to_string()
        )
    );
    // No injection-complete: the paste did not happen.
    assert!(
        !events.iter().any(|(n, _)| n == "injection-complete"),
        "failure path must not emit injection-complete"
    );
    // No perf-metrics event: the Failure arm must not finalize perf.
    assert!(
        !events.iter().any(|(n, _)| n == "perf-metrics"),
        "failure path must not record perf"
    );

    // Window-controller call order: classic show_review, pre-inject focus
    // restore, failure-path focus restore again, then hide_review →
    // hide_floating (Failure-arm order; the Cancel arm hides in the opposite
    // order, so this pins the recipe's distinct sequence).
    let recorded = crate::util::lock_mutex(&calls, "rw_controller")
        .map(|c| c.clone())
        .unwrap_or_default();
    assert_eq!(
        recorded,
        vec![
            "show_review".to_string(),
            "restore_foreground".to_string(),
            "restore_foreground".to_string(),
            "hide_review".to_string(),
            "hide_floating".to_string(),
        ],
        "failure recipe: foreground restored again on failure, review hidden before floating"
    );

    // No JSON update side effect: the recording file is byte-identical.
    let json_after = std::fs::read(&json_path).expect("read metadata after confirm");
    assert_eq!(
        json_before, json_after,
        "inject failure must not rewrite the recording JSON"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------------
// M2 regression: confirm_review / cancel_review early-exception paths must
// clear DeliveryContext so residual foreground_hwnd cannot hijack the next
// cycle's restore_foreground_hwnd (same root cause as M1 commit 72cb57e).
// -----------------------------------------------------------------------------

/// Drive show_review through the classic-review path to populate
/// DeliveryContext.foreground_hwnd with the MockReviewProvider sentinel (42),
/// plus perf and t_press_for_e2e.
async fn populate_context_via_show_review(ps: &PipelineState) {
    to_transcribing(ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();
    ps.delivery()
        .deliver(
            ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "review me".to_string(),
                transcription: "review me".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;
    // Sanity: show_review entered Reviewing and populated context.
    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: _data,
        perf: _perf,
        press_timer: _t_press,
    } = ps.delivery().take_context();
    assert_eq!(
        hwnd,
        Some(42),
        "test setup invariant: show_review must populate foreground_hwnd before disturbance"
    );
    // Re-populate because the sanity check above just took it.
    to_transcribing(ps);
    let perf = crate::perf::PerfMetrics::new(0);
    ps.delivery()
        .deliver(
            ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "review me".to_string(),
                transcription: "review me".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;
}

#[tokio::test]
async fn confirm_review_recording_branch_clears_context() {
    let (ps, _emitter) = build_ps();
    populate_context_via_show_review(&ps).await;

    // Disturb state machine back to Recording (e.g., user pressed hotkey again
    // while review window was visible).
    ps.sm_reset();
    ps.sm_start_recording();
    assert_eq!(ps.sm_state(), Some(StateTag::Recording));

    let result = ps.delivery().confirm_review(&ps, "text".to_string()).await;
    assert!(result.is_err());

    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _perf,
        press_timer: t_press,
    } = ps.delivery().take_context();
    assert!(
        hwnd.is_none(),
        "foreground_hwnd must be cleared after Recording branch (got {hwnd:?})"
    );
    assert!(data.is_none(), "review_data must be cleared");
    assert!(t_press.is_none(), "t_press_for_e2e must be cleared");
}

#[tokio::test]
async fn confirm_review_catchall_branch_clears_context() {
    let (ps, _emitter) = build_ps();
    populate_context_via_show_review(&ps).await;

    // Reset to Idle so confirm_review falls through to the catch-all arm.
    ps.sm_reset();
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    let result = ps.delivery().confirm_review(&ps, "text".to_string()).await;
    assert!(result.is_err());

    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _perf,
        press_timer: t_press,
    } = ps.delivery().take_context();
    assert!(
        hwnd.is_none(),
        "foreground_hwnd must be cleared after catch-all branch (got {hwnd:?})"
    );
    assert!(data.is_none(), "review_data must be cleared");
    assert!(t_press.is_none(), "t_press_for_e2e must be cleared");
}

#[tokio::test]
async fn cancel_review_sm_cancel_failure_branch_clears_context() {
    let (ps, _emitter) = build_ps();
    populate_context_via_show_review(&ps).await;

    // Simulate the TOCTOU outcome: sm_state() observes Reviewing, but the
    // real state has already left Reviewing, so sm_cancel_reviewing() fails.
    ps.force_state_tag(StateTag::Idle); // real tag
    ps.force_sm_state(StateTag::Reviewing); // reported tag

    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));

    let result = ps.delivery().cancel_review(&ps).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.code, "STATE");
    assert_eq!(err.message, "cancel_reviewing failed");

    // The failure branch must clear the leaked DeliveryContext.
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _perf,
        press_timer: t_press,
    } = ps.delivery().take_context();
    assert!(
        hwnd.is_none(),
        "foreground_hwnd must be cleared after sm_cancel_reviewing failure (got {hwnd:?})"
    );
    assert!(data.is_none(), "review_data must be cleared");
    assert!(t_press.is_none(), "t_press_for_e2e must be cleared");

    // Demonstrate the clear_forced_sm_state hygiene helper. After clearing,
    // sm_state() must reflect the real tag (Idle, set above by force_state_tag)
    // rather than the previously-forced Reviewing override.
    ps.clear_forced_sm_state();
    assert_eq!(
        ps.sm_state(),
        Some(StateTag::Idle),
        "clear_forced_sm_state must drop the override so sm_state reads the real tag"
    );
}

#[tokio::test]
async fn cancel_review_catchall_branch_clears_context() {
    let (ps, _emitter) = build_ps();
    populate_context_via_show_review(&ps).await;

    // Reset to Idle so cancel_review falls through to the catch-all arm.
    ps.sm_reset();
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    let result = ps.delivery().cancel_review(&ps).await;
    assert!(result.is_err());

    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _perf,
        press_timer: t_press,
    } = ps.delivery().take_context();
    assert!(
        hwnd.is_none(),
        "foreground_hwnd must be cleared after catch-all branch (got {hwnd:?})"
    );
    assert!(data.is_none(), "review_data must be cleared");
    assert!(t_press.is_none(), "t_press_for_e2e must be cleared");
}

// P1-1 regression: inject_direct / show_review must abort cleanly when the
// entry state-machine transition returns false (TOCTOU — real state already
// moved away from Transcribing/LLMRefining, e.g. watchdog reset or concurrent
// cancel_review won the lock). Pre-fix: bool return was dropped, inject
// proceeded anyway and the subsequent sm_finish_injecting also failed
// silently, leaving the state machine tag inconsistent with reality.

#[tokio::test]
async fn inject_direct_aborts_when_entry_transition_fails() {
    let (ps, emitter) = build_ps();
    // Real state stays Idle (default) — sm_transcribing_to_injecting() will
    // return false because the state machine is not in Transcribing.
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Direct,
                text: "hello".to_string(),
                transcription: "hello".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    let names = event_names(&emitter);
    assert!(
        !names.contains(&"injection-complete".to_string()),
        "inject_direct must not emit injection-complete when entry transition fails (got {names:?})"
    );
    assert_eq!(
        ps.sm_state(),
        Some(StateTag::Idle),
        "inject_direct must leave state at Idle after guard fires"
    );
}

#[tokio::test]
async fn show_review_aborts_when_entry_transition_fails() {
    let mock_cb = Arc::new(MockClipboard::new());
    let (ps, emitter) = build_ps_with_clipboard(mock_cb.clone());
    // Real state stays Idle — sm_transcribing_to_reviewing() will return false.
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "hello".to_string(),
                transcription: "hello".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    let names = event_names(&emitter);
    assert!(
        !names.contains(&"injection-complete".to_string()),
        "show_review must not fall through to inject on entry transition failure (got {names:?})"
    );
    assert_eq!(
        ps.sm_state(),
        Some(StateTag::Idle),
        "show_review must leave state at Idle after guard fires"
    );

    // Clipboard must have been saved (pre-transition) then restored (guard
    // recovery). Assert through the concrete MockClipboard handle.
    assert!(
        mock_cb.saved(),
        "clipboard must be saved before attempting transition"
    );
    assert!(
        mock_cb.restored(),
        "clipboard must be restored when entry transition fails (else user's clipboard is silently held)"
    );
}

#[tokio::test]
async fn realtime_review_handoff_saves_clipboard_and_advances_state() {
    let mock_cb = Arc::new(MockClipboard::new());
    let review = Arc::new(MockReviewProvider::new());
    let (ps, _emitter) = build_ps_with_clipboard_and_review(mock_cb.clone(), review.clone());

    // Pre-seed review_provider.foreground via save_foreground() (MockReviewProvider
    // hardcodes sentinel 42 in MockReviewProvider::save_foreground). realtime_review_handoff will
    // call take_foreground() to migrate this hwnd into delivery context.
    review.save_foreground();

    // Drive state to Recording; realtime_review_handoff internally runs
    // sm_stop_recording -> sm_transcribing_to_reviewing, so the test enters from
    // the production path.
    ps.sm_start_recording();

    // Call realtime_review_handoff with some accumulated text:
    ps.delivery()
        .realtime_review_handoff(&ps, Some("accumulated".to_string()));

    // Assertions on current documented behavior:
    assert!(mock_cb.saved(), "clipboard must be saved");
    assert_eq!(
        mock_cb.injected(),
        Vec::<String>::new(),
        "realtime_review_handoff must NOT inject (no paste path)"
    );
    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));
    // The slot stays empty: the review window was already visible on press —
    // text reaches it via transcription-partial events, never through the slot.
    assert_eq!(
        review.get_text(),
        None,
        "realtime_review_handoff must not store accumulated text in the review text slot"
    );
    // foreground was migrated from review_provider.take_foreground() to delivery context.
    // DeliveryContext.context is private — use pub(crate) take_context() to inspect.
    let TakenContext {
        foreground_hwnd,
        review_data: _data_saving,
        perf: _perf,
        press_timer: _t_press,
    } = ps.delivery().take_context();
    assert_eq!(
        foreground_hwnd,
        Some(42),
        "sentinel from MockReviewProvider::save_foreground"
    );
}

#[tokio::test]
async fn review_text_slot_stays_empty_after_realtime_handoff() {
    let mock_cb = Arc::new(MockClipboard::new());
    let review = Arc::new(MockReviewProvider::new());
    let (ps, _emitter) = build_ps_with_clipboard_and_review(mock_cb.clone(), review.clone());

    // Drive state to Recording; realtime_review_handoff internally runs
    // sm_stop_recording -> sm_transcribing_to_reviewing.
    ps.sm_start_recording();

    ps.delivery()
        .realtime_review_handoff(&ps, Some("上一段".to_string()));

    // The review window was already visible when the handoff happened — text
    // reaches it via transcription-partial events, never through the slot. The
    // slot must stay empty so the NEXT RealtimeReview session's on-press show
    // (whose review-show handler fetches the slot via get_review_text without
    // storing first) cannot show this session's leftover text.
    assert_eq!(
        review.get_text(),
        None,
        "realtime_review_handoff must not write the review text slot (already-visible window path)"
    );
}

#[tokio::test]
async fn realtime_review_handoff_aborts_and_restores_clipboard_when_not_recording() {
    let mock_cb = Arc::new(MockClipboard::new());
    let review = Arc::new(MockReviewProvider::new());
    let calls = Arc::new(Mutex::new(Vec::new()));

    let (base_ps, _emitter) = build_ps();
    let ps = base_ps
        .test_components()
        .with_clipboard(mock_cb.clone())
        .with_review(review.clone())
        .with_window_controller(Arc::new(CallRecordingWindowController {
            calls: calls.clone(),
        }))
        .build();

    // No state driving — the machine stays at Idle, so both entry transitions
    // (sm_stop_recording / sm_transcribing_to_reviewing) fail. This is the
    // "not recording" premise, not an oversight.
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    // Seed the foreground sentinel (MockReviewProvider hardcodes 42) so the
    // abort path has something to NOT migrate. Without seeding, the "context
    // foreground == None" assertion would pass vacuously — nothing was ever
    // stored. With a seeded sentinel, the pre-fix code (unconditional
    // take_foreground + store_foreground) puts 42 into the delivery context
    // and empties the provider, so BOTH foreground assertions below go red.
    review.save_foreground();

    ps.delivery()
        .realtime_review_handoff(&ps, Some("accumulated".to_string()));

    // Entry-transition failure recipe (mirrors show_review's abort arm):
    // clipboard restored, no window manipulation, no foreground capture.
    assert!(
        mock_cb.restored(),
        "clipboard must be restored when the entry transition fails (else user's clipboard is silently held)"
    );
    let recorded = crate::util::lock_mutex(&calls, "rw_controller")
        .map(|c| c.clone())
        .unwrap_or_default();
    assert!(
        !recorded.contains(&"hide_floating".to_string()),
        "hide_floating must not run on the abort path (got {recorded:?})"
    );

    // Foreground double assertion — both halves exist so this cannot pass
    // vacuously: (a) the delivery context must NOT hold the sentinel (abort
    // arm stores no foreground); (b) the review provider must STILL hold it
    // (abort arm neither consumes nor migrates it). Pre-fix, the
    // unconditional take+store moved 42 into the context, failing both.
    let TakenContext {
        foreground_hwnd,
        review_data: _,
        perf: _,
        press_timer: _,
    } = ps.delivery().take_context();
    assert_eq!(
        foreground_hwnd, None,
        "foreground must not be stored into the delivery context on the abort path"
    );
    assert_eq!(
        review.take_foreground(),
        Some(42),
        "sentinel must still live in the review provider (abort path must not consume it)"
    );

    assert_eq!(
        ps.sm_state(),
        Some(StateTag::Idle),
        "realtime_review_handoff must leave state at Idle after the abort"
    );
}

#[tokio::test]
async fn show_review_was_shown_on_press_branch_stores_context_no_inject() {
    let mock_cb = Arc::new(MockClipboard::new());
    let mock_review = Arc::new(MockReviewProvider::new());
    let (ps, _emitter) = build_ps_with_clipboard_and_review(mock_cb.clone(), mock_review.clone());

    // Pre-seed via the existing ReviewProvider::set_shown_on_press trait method.
    mock_review.set_shown_on_press(true);

    // Drive state to Transcribing:
    ps.sm_start_recording();
    ps.sm_stop_recording();

    let policy = SessionPolicy::from_config(&AppConfig::default());
    let perf = crate::perf::PerfMetrics::new(0);

    let save_result = Some(SaveResult {
        wav_path: PathBuf::from("test.wav"),
        json_path: PathBuf::from("test.json"),
    });

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "final text".to_string(),
                transcription: "raw transcription".to_string(),
                save_result,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    // Assertions on current documented behavior:
    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));
    assert_eq!(
        mock_cb.injected(),
        Vec::<String>::new(),
        "was_shown_on_press path must NOT inject"
    );
    // show_review UNCONDITIONALLY calls clipboard.save() before the
    // was_shown_on_press branch — saved() returns true.
    assert!(
        mock_cb.saved(),
        "show_review always calls clipboard.save before branching"
    );
    // The slot stays empty: the was_shown_on_press path delivers text via
    // set_review_text (direct write into the already-visible window).
    assert_eq!(
        mock_review.get_text(),
        None,
        "show_review must not store final text when the window is already visible"
    );
    // store_context populated. The storage side (`DeliveryContext`) is private;
    // its field is `data_saving` (holding a `ReviewData`). `take_context()`
    // returns a `TakenContext`, whose corresponding field is named
    // `review_data` — the local below binds it as `data_saving` to keep the
    // storage-side name in view. Use take_context() to inspect.
    // show_review builds ReviewData from save_result via Option::map, so
    // with save_result=Some(...) the stored data_saving must be Some(...).
    let TakenContext {
        foreground_hwnd: _foreground_hwnd,
        review_data: data_saving,
        perf: _perf,
        press_timer: _t_press,
    } = ps.delivery().take_context();
    assert!(
        data_saving.is_some(),
        "data_saving must be stored for later confirm"
    );

    let rd = data_saving.unwrap();
    assert_eq!(rd.json_path, PathBuf::from("test.json"));
    assert_eq!(rd.raw_transcription, "raw transcription");
    // AppConfig::default().llm_enabled is false, so llm_text is None per
    // ReviewData construction in the was_shown_on_press branch.
    assert!(
        rd.llm_text.is_none(),
        "llm_text must be None when llm_enabled is false"
    );
}

#[tokio::test]
async fn review_text_slot_stays_empty_when_shown_on_press() {
    let mock_cb = Arc::new(MockClipboard::new());
    let mock_review = Arc::new(MockReviewProvider::new());
    let (ps, _emitter) = build_ps_with_clipboard_and_review(mock_cb.clone(), mock_review.clone());

    // Review window already visible on press.
    mock_review.set_shown_on_press(true);

    // Drive state to Transcribing:
    to_transcribing(&ps);

    // AppConfig::default().llm_enabled is false, so llm_transition must be
    // false (must equal SessionPolicy.llm_enabled).
    let policy = SessionPolicy::from_config(&AppConfig::default());
    let perf = crate::perf::PerfMetrics::new(0);
    let save_result = Some(SaveResult {
        wav_path: PathBuf::from("test.wav"),
        json_path: PathBuf::from("test.json"),
    });

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "final text".to_string(),
                transcription: "raw transcription".to_string(),
                save_result,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;

    // The was_shown_on_press path delivers text via set_review_text (direct
    // write into the already-visible window) — the slot must stay empty so
    // the NEXT RealtimeReview session's on-press show cannot show leftover
    // text (its review-show handler fetches the slot via get_review_text).
    assert_eq!(
        mock_review.get_text(),
        None,
        "show_review must not write the review text slot when the window is already visible"
    );
}

// --- inject_to_hwnd (transcribe window detached delivery, ADR-0014) ---

const DEAD_WINDOW_OPS: FocusOps = FocusOps {
    is_valid: |_| false,
    focus: |_| false,
};

#[tokio::test]
async fn test_inject_to_hwnd_success() {
    let clipboard = Arc::new(MockClipboard::new());
    let (ps, _emitter) = build_ps_with_clipboard(clipboard.clone());
    let ops = FocusOps {
        is_valid: |_| true,
        focus: |_| true,
    };

    let result = ps.delivery().inject_to_hwnd(7, "成功文本", &ops).await;

    assert!(result.is_ok());
    assert!(clipboard.saved());
    assert_eq!(clipboard.injected(), vec!["成功文本".to_string()]);
    // Success goes through the atomic save_and_inject only — no fallback set_text.
    assert!(clipboard.set_texts().is_empty());
}

#[tokio::test]
async fn test_inject_to_hwnd_window_gone_leaves_text() {
    let clipboard = Arc::new(MockClipboard::new());
    let (ps, _emitter) = build_ps_with_clipboard(clipboard.clone());

    let result = ps
        .delivery()
        .inject_to_hwnd(0, "留底文本", &DEAD_WINDOW_OPS)
        .await;

    assert!(matches!(result, Err(InjectError::WindowGone)));
    // Fallback: text left in the clipboard for manual paste, no paste simulated.
    assert_eq!(clipboard.set_texts(), vec!["留底文本".to_string()]);
    assert!(clipboard.injected().is_empty());
    // New order: window validity is checked before any clipboard op.
    assert!(!clipboard.saved());
}

#[tokio::test]
async fn test_inject_to_hwnd_focus_failed_leaves_text_no_save() {
    let clipboard = Arc::new(MockClipboard::new());
    let (ps, _emitter) = build_ps_with_clipboard(clipboard.clone());
    let ops = FocusOps {
        is_valid: |_| true,
        focus: |_| false,
    };

    let result = ps.delivery().inject_to_hwnd(1, "聚焦失败文本", &ops).await;

    assert!(matches!(result, Err(InjectError::FocusFailed)));
    assert_eq!(clipboard.set_texts(), vec!["聚焦失败文本".to_string()]);
    assert!(clipboard.injected().is_empty());
    // Behavior change vs old do_inject: focus runs before save, so the failed
    // path no longer performs a wasted clipboard save (ADR-0014).
    assert!(!clipboard.saved());
    assert!(!clipboard.restored());
}

#[tokio::test]
async fn test_inject_to_hwnd_inject_failed_restores_clipboard() {
    let clipboard = Arc::new(MockClipboard::new().with_inject_error("paste failed"));
    let (ps, _emitter) = build_ps_with_clipboard(clipboard.clone());
    let ops = FocusOps {
        is_valid: |_| true,
        focus: |_| true,
    };

    let result = ps.delivery().inject_to_hwnd(1, "注入失败文本", &ops).await;

    assert!(matches!(result, Err(InjectError::Clipboard(_))));
    assert!(clipboard.saved());
    assert!(clipboard.injected().is_empty());
    // Paste attempted and failed → saved clipboard content is restored.
    assert!(clipboard.restored());
}

#[tokio::test]
async fn test_inject_to_hwnd_save_failure_no_restore() {
    let clipboard = Arc::new(MockClipboard::new().with_save_error("clipboard busy"));
    let (ps, _emitter) = build_ps_with_clipboard(clipboard.clone());
    let ops = FocusOps {
        is_valid: |_| true,
        focus: |_| true,
    };

    let result = ps.delivery().inject_to_hwnd(1, "保存失败文本", &ops).await;

    assert!(matches!(result, Err(InjectError::Clipboard(_))));
    // Save failed → nothing saved: no paste, no restore (was_saved()=false),
    // and no fallback set_text (the paste was never the issue).
    assert!(!clipboard.saved());
    assert!(clipboard.injected().is_empty());
    assert!(!clipboard.restored());
    assert!(clipboard.set_texts().is_empty());
}

#[tokio::test]
async fn catchall_confirm_from_injecting_resets_clears_context() {
    let (ps, _) = build_ps();
    ps.force_state_tag(StateTag::Injecting);
    let result = ps.delivery().confirm_review(&ps, "text".to_string()).await;
    assert!(result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _,
        press_timer: _,
    } = ps.delivery().take_context();
    assert!(hwnd.is_none());
    assert!(data.is_none());
}

#[tokio::test]
async fn catchall_confirm_from_llm_refining_resets_clears_context() {
    let (ps, _) = build_ps();
    ps.force_state_tag(StateTag::LLMRefining);
    let result = ps.delivery().confirm_review(&ps, "text".to_string()).await;
    assert!(result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _,
        press_timer: _,
    } = ps.delivery().take_context();
    assert!(hwnd.is_none());
    assert!(data.is_none());
}

#[tokio::test]
async fn catchall_cancel_from_injecting_hides_windows_and_clears_context() {
    let (ps, _) = build_ps();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ps = ps
        .test_components()
        .with_window_controller(Arc::new(CallRecordingWindowController {
            calls: calls.clone(),
        }))
        .build();
    ps.force_state_tag(StateTag::Injecting);
    let result = ps.delivery().cancel_review(&ps).await;
    assert!(result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _,
        press_timer: _,
    } = ps.delivery().take_context();
    assert!(hwnd.is_none());
    assert!(data.is_none());
    let recorded = crate::util::lock_mutex(&calls, "rw_controller")
        .map(|c| c.clone())
        .unwrap_or_default();
    assert!(recorded.contains(&"hide_review".to_string()));
    assert!(recorded.contains(&"hide_floating".to_string()));
}

#[tokio::test]
async fn catchall_cancel_from_llm_refining_hides_windows_and_clears_context() {
    let (ps, _) = build_ps();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ps = ps
        .test_components()
        .with_window_controller(Arc::new(CallRecordingWindowController {
            calls: calls.clone(),
        }))
        .build();
    ps.force_state_tag(StateTag::LLMRefining);
    let result = ps.delivery().cancel_review(&ps).await;
    assert!(result.is_err());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));
    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _,
        press_timer: _,
    } = ps.delivery().take_context();
    assert!(hwnd.is_none());
    assert!(data.is_none());
    let recorded = crate::util::lock_mutex(&calls, "rw_controller")
        .map(|c| c.clone())
        .unwrap_or_default();
    assert!(recorded.contains(&"hide_review".to_string()));
    assert!(recorded.contains(&"hide_floating".to_string()));
}

/// was_shown_on_press=true path: show_review stores context with the
/// migrated foreground handle; confirm consumes it end-to-end — context
/// cleared, review UI hidden, state Idle, delivery events emitted, and the
/// shown-on-press flag reset for the next cycle.
#[tokio::test]
async fn was_shown_on_press_confirm_clears_context_and_resets_flag() {
    let (ps, emitter) = build_ps();
    // show_review's entry transition moves Transcribing -> Reviewing; starting
    // from Reviewing would fail the transition and reset to Idle.
    to_transcribing(&ps);
    let perf = crate::perf::PerfMetrics::new(0);
    let policy = build_policy();
    ps.review().set_shown_on_press(true);

    ps.delivery()
        .deliver(
            &ps,
            DeliveryRequest {
                route: DeliveryRoute::Review,
                text: "text".to_string(),
                transcription: "text".to_string(),
                save_result: None,
                policy: &policy,
                perf,
                press_timer: PerfTimer::start(),
            },
        )
        .await;
    assert_eq!(ps.sm_state(), Some(StateTag::Reviewing));

    let result = ps
        .delivery()
        .confirm_review(&ps, "confirmed".to_string())
        .await;
    assert!(result.is_ok());
    assert_eq!(ps.sm_state(), Some(StateTag::Idle));

    let TakenContext {
        foreground_hwnd: hwnd,
        review_data: data,
        perf: _,
        press_timer: _,
    } = ps.delivery().take_context();
    assert!(hwnd.is_none());
    assert!(data.is_none());
    assert!(!ps.review().was_shown_on_press());
    let names = event_names(&emitter);
    assert!(names.contains(&"injection-complete".to_string()));
}

/// DeliveryRequest aggregates the user's full transcription, so it must
/// never gain a Debug implementation in any form (a `{:?}` would spill
/// speech into logs). The pin covers the whole production region of
/// delivery_controller.rs (also covering DirectInject and DeliveryRoute)
/// across every form a Debug impl can take: plain or path-qualified
/// derive items, cfg_attr-wrapped derives, and hand-written Debug impls.
#[test]
fn delivery_request_does_not_derive_debug() {
    let sources = crate::tests::scrape::rs_sources();
    let (path, src) = sources
        .iter()
        .find(|(p, _)| p == "src/commands/delivery_controller.rs")
        .expect("delivery_controller.rs must appear in rs_sources()");
    let production = crate::tests::scrape::production_region(src);
    let stripped = crate::tests::scrape::strip_line_comments(production);

    // No hand-written Debug impls (`impl Debug for X` in any path spelling
    // contains this substring).
    assert!(
        !stripped.contains("Debug for"),
        "{path}: production code must not hand-write a Debug impl — \
         DeliveryRequest aggregates the user's full transcription"
    );

    // Every derive list — a plain attribute or one wrapped in cfg_attr —
    // must stay free of Debug, including path-qualified spellings.
    let mut rest = stripped.as_str();
    let mut seen = 0;
    while let Some(idx) = rest.find("derive(") {
        let after = &rest[idx + "derive(".len()..];
        let end = after.find(')').expect("a derive list must close with ')'");
        let args = &after[..end];
        assert!(
            !args
                .split(',')
                .any(|a| a.trim() == "Debug" || a.trim().ends_with("::Debug")),
            "{path}: production code must not derive Debug in any form (found a \
             derive list [{args}]) — DeliveryRequest aggregates the user's full \
             transcription"
        );
        seen += 1;
        rest = &after[end..];
    }
    // Check-surface evidence: the scan must actually visit derive lists
    // (DeliveryRoute's Clone+Copy attribute guarantees at least one) — a
    // zero-hit scan would make the loop above vacuously green.
    assert!(
        seen >= 1,
        "{path}: the scan saw zero derive lists — the guard is vacuous"
    );
}
