use crate::clipboard::ClipboardProvider;
use crate::commands::EventEmitter;
use crate::commands::pipeline_state::PipelineState;
use crate::commands::window_controller::WindowController;
use crate::data_saving::SaveResult;
use crate::error::{AppError, CommandError};
use crate::perf::{PerfMetrics, PerfTimer};
use crate::state::StateTag;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, info, warn};

use super::recording_session::SessionPolicy;

/// User-facing payload for the `injection-error` event: the floating/review
/// windows have no room for the raw clipboard error string, so they show this
/// fixed Chinese summary while the English detail stays in the `warn!` log.
pub(crate) const INJECTION_ERROR_USER_MSG: &str = "粘贴失败，本次文字未保存，原剪贴板已恢复";

/// Metadata from the transcription pipeline needed for data-saving JSON update.
pub(crate) struct ReviewData {
    pub json_path: PathBuf,
    pub raw_transcription: String,
    pub llm_text: Option<String>,
}

/// Mutable delivery context held for the duration of a review cycle.
///
/// `foreground_hwnd`, `data_saving`, and `perf` are accumulated while the
/// review window is visible and consumed by `confirm_review` / `cancel_review`.
struct DeliveryContext {
    foreground_hwnd: Option<isize>,
    data_saving: Option<ReviewData>,
    perf: Option<PerfMetrics>,
    press_timer: Option<PerfTimer>,
}

impl DeliveryContext {
    fn new() -> Self {
        Self {
            foreground_hwnd: None,
            data_saving: None,
            perf: None,
            press_timer: None,
        }
    }
}

/// The delivery context handed from `take_context()` into `finish()` — named
/// shape for what used to be an anonymous 4-tuple. `perf` is bare (never
/// `Option`): when nothing was stored for the cycle, `take_context()`
/// substitutes a fresh `PerfMetrics` seeded from the next cycle id.
pub(crate) struct TakenContext {
    pub(crate) foreground_hwnd: Option<isize>,
    pub(crate) review_data: Option<ReviewData>,
    pub(crate) perf: PerfMetrics,
    pub(crate) press_timer: Option<PerfTimer>,
}

/// Build the review context payload.
///
/// The `llm_text` rule — "the LLM output is persisted only when the LLM
/// actually ran" — used to be spelled out at each of the three sites
/// that build a `ReviewData`. Changing the persisted shape meant three
/// edits, and a missed one compiled fine (the rule had no name and no
/// guard).
fn build_review_data(
    save_result: &Option<SaveResult>,
    raw_transcription: &str,
    llm_text: &str,
    llm_enabled: bool,
) -> Option<ReviewData> {
    save_result.as_ref().map(|sr| ReviewData {
        json_path: sr.json_path.clone(),
        raw_transcription: raw_transcription.to_string(),
        llm_text: if llm_enabled {
            Some(llm_text.to_string())
        } else {
            None
        },
    })
}

/// Single authority for the post-transcription delivery lifecycle.
///
/// Owns clipboard ordering, focus restoration, window visibility, state
/// transitions, data-saving JSON updates, and perf recording for both the
/// direct-inject and review-before-paste paths.
pub(crate) struct DeliveryController {
    emitter: Arc<dyn EventEmitter>,
    window_controller: Arc<dyn WindowController>,
    clipboard: Arc<dyn ClipboardProvider>,
    perf_history: Arc<crate::perf::PerfHistory>,
    context: Mutex<DeliveryContext>,
}

/// Focus-settle delay after SetForegroundWindow before SendInput (Ctrl+V).
const FOCUS_SETTLE_MS: Duration = Duration::from_millis(100);

/// Win32 focus operations for detached delivery, injectable for tests
/// (production: `WIN32_FOCUS_OPS`; tests pass plain fn pointers).
pub(crate) struct FocusOps {
    pub(crate) is_valid: fn(isize) -> bool,
    pub(crate) focus: fn(isize) -> bool,
}

pub(crate) const WIN32_FOCUS_OPS: FocusOps = FocusOps {
    is_valid: crate::win32::is_window_valid,
    focus: crate::win32::restore_foreground_hwnd_checked,
};

/// Failure modes of `inject_to_hwnd`. `WindowGone` / `FocusFailed` mean the
/// paste was never attempted — the text stays in the clipboard as 留底.
/// `Clipboard` means the paste was attempted and failed — the saved clipboard
/// content has been restored.
pub(crate) enum InjectError {
    WindowGone,
    FocusFailed,
    Clipboard(AppError),
}

// -------------------------------------------------------------------------
// FinishOutcome: centralized post-delivery cleanup
// -------------------------------------------------------------------------

/// Encodes the post-delivery cleanup recipe. Each variant carries only the
/// data finish() actually needs; site-specific pre-side-effects (entry guards,
/// clipboard save, window show, save_and_inject itself, pre-inject foreground
/// restore) stay in the caller.
enum FinishOutcome {
    /// Successful paste delivery. Caller has already done save_and_inject;
    /// review paths have already restored foreground pre-inject. finish handles
    /// sm_finish_injecting, emit injection-complete, hide windows, JSON update,
    /// perf record.
    ///
    /// If sm_finish_injecting returns false (TOCTOU — watchdog reset state
    /// machine mid-deliver), finish follows current source semantics: warn!
    /// and continue with injection-complete (paste already happened, clipboard
    /// already self-restored by inject_inner).
    Deliver {
        final_text: String, // for JSON final_text field (raw/llm come from ctx.review_data)
        hide_review: bool,
    },
    /// User-cancel from Reviewing. No paste happened. Caller has taken context;
    /// finish does restore_clipboard_if_saved (clipboard was saved on show_review),
    /// restore_foreground, hide_windows, set_shown_on_press(false), and JSON
    /// with None final_text.
    Cancel,
    /// confirm_review / cancel_review called from wrong state (Recording /
    /// Transcribing / Idle). Caller has taken context; finish does stop_resources,
    /// sm_reset, and cleanup_review_ui. Caller returns Err(CommandError) AFTER
    /// finish runs.
    EarlyStateMismatch,
    /// Inject failed (save_and_inject returned Err): paste did not complete, so
    /// this is best-effort cleanup only — emit injection-error, restore_clipboard
    /// (unconditional; ClipboardManager.restore no-ops when nothing was saved),
    /// conditional foreground restore, conditional hide_review, hide_floating,
    /// sm_reset. No JSON update, no perf record, no set_shown_on_press — the
    /// recipe is line-for-line identical to the two former inline failure blocks
    /// (confirm_from_reviewing / inject_via_finish). The warn! carrying the
    /// error detail stays at the call site (caller knowledge; finish never
    /// sees `e`).
    Failure {
        /// Foreground hwnd to restore after the failed paste. Some only on the
        /// confirm_from_reviewing site (focus captured before showing the
        /// review window); the direct-injection sites pass None — no restore
        /// there today.
        foreground_hwnd: Option<isize>,
        /// Whether the review window is visible and must be hidden (confirm
        /// path: always true; inject_direct: false; show_review fallback: true).
        review_ui_active: bool,
    },
}

/// Arguments for `inject_via_finish` (the shared tail of the two
/// direct-injection sites). Struct form since 2026-09 (was 9 positional
/// params + too_many_arguments allow).
struct DirectInject<'a> {
    ps: &'a PipelineState,
    text: String,
    transcription: String,
    save_result: Option<SaveResult>,
    policy: &'a SessionPolicy,
    perf: &'a mut PerfMetrics,
    press_timer: PerfTimer,
    /// Controls both the finish hide_review flag and the error-path review
    /// window hide (the two sites differ in exactly this).
    review_ui_active: bool,
    site_label: &'static str,
}

/// Which delivery path the request takes.
#[derive(Clone, Copy)]
pub(crate) enum DeliveryRoute {
    Review,
    Direct,
}

impl DeliveryRoute {
    /// Short label for log lines. The enum deliberately has no `Debug`
    /// derive (see the `delivery_request_does_not_derive_debug` guard), so
    /// the route is logged via this label instead of `{:?}`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Direct => "direct",
        }
    }
}

/// The single request shape for the delivery entry point.
///
/// Deliberately has no `Debug` derive: it aggregates the user's full
/// transcription, so a `{:?}` would spill speech content into logs. The
/// `delivery_request_does_not_derive_debug` guard in
/// `src/tests/delivery_controller_test.rs` pins this.
pub(crate) struct DeliveryRequest<'a> {
    pub(crate) route: DeliveryRoute,
    /// The final delivery text (after LLM correction and punctuation
    /// normalization) — what gets pasted or shown in the review window.
    pub(crate) text: String,
    /// The raw transcription (before correction) — persisted into the
    /// data-saving JSON as `transcription` (carried inside the delivery
    /// layer as `ReviewData::raw_transcription`).
    pub(crate) transcription: String,
    pub(crate) save_result: Option<SaveResult>,
    pub(crate) policy: &'a SessionPolicy,
    pub(crate) perf: PerfMetrics,
    pub(crate) press_timer: PerfTimer,
}

impl DeliveryController {
    pub(crate) fn new(
        emitter: Arc<dyn EventEmitter>,
        window_controller: Arc<dyn WindowController>,
        clipboard: Arc<dyn ClipboardProvider>,
        perf_history: Arc<crate::perf::PerfHistory>,
    ) -> Self {
        Self {
            emitter,
            window_controller,
            clipboard,
            perf_history,
            context: Mutex::new(DeliveryContext::new()),
        }
    }

    // -------------------------------------------------------------------------
    // Single delivery entry
    // -------------------------------------------------------------------------

    /// The single entry point for post-transcription delivery.
    ///
    /// Dispatch is by `request.route`; the LLM-vs-direct state transition is
    /// always derived from `request.policy.llm_enabled` — there is no second
    /// source of truth for it.
    pub(crate) async fn deliver(&self, ps: &PipelineState, request: DeliveryRequest<'_>) {
        match request.route {
            DeliveryRoute::Direct => self.inject_direct(ps, request).await,
            DeliveryRoute::Review => self.show_review(ps, request).await,
        }
    }

    // -------------------------------------------------------------------------
    // Direct injection path
    // -------------------------------------------------------------------------

    /// Inject text directly and finish the cycle.
    ///
    /// Caller must have already stopped recording. This method transitions
    /// `Transcribing -> Injecting` (or `LLMRefining -> Injecting` when the
    /// policy enables the LLM), performs the clipboard paste, and returns to
    /// `Idle`.
    async fn inject_direct(&self, ps: &PipelineState, request: DeliveryRequest<'_>) {
        let DeliveryRequest {
            text,
            transcription,
            save_result,
            policy,
            mut perf,
            press_timer,
            // Named ignore: when DeliveryRequest gains a field, this
            // exhaustive destructure stops compiling and forces an explicit
            // wiring decision here instead of silently dropping it on both
            // delivery paths.
            route: _,
        } = request;
        let llm_transition = policy.llm_enabled;
        let transitioned = if llm_transition {
            ps.sm_llm_to_injecting()
        } else {
            ps.sm_transcribing_to_injecting()
        };
        if !transitioned {
            warn!(
                "inject_direct: sm entry transition failed (llm_transition={llm_transition}); aborting inject"
            );
            ps.sm_reset();
            return;
        }

        self.inject_via_finish(DirectInject {
            ps,
            text,
            transcription,
            save_result,
            policy,
            perf: &mut perf,
            press_timer,
            review_ui_active: false,
            site_label: "inject_direct",
        })
        .await;
    }

    // -------------------------------------------------------------------------
    // Review path
    // -------------------------------------------------------------------------

    /// Show the review window and store the delivery context for the
    /// subsequent confirm/cancel call.
    ///
    /// If the review window cannot be shown, falls back to direct injection.
    async fn show_review(&self, ps: &PipelineState, request: DeliveryRequest<'_>) {
        let DeliveryRequest {
            text,
            transcription,
            save_result,
            policy,
            mut perf,
            press_timer,
            // Named ignore: when DeliveryRequest gains a field, this
            // exhaustive destructure stops compiling and forces an explicit
            // wiring decision here instead of silently dropping it on both
            // delivery paths.
            route: _,
        } = request;
        let llm_transition = policy.llm_enabled;
        info!(
            "show_review: ENTER ({} chars, llm_transition={})",
            text.len(),
            llm_transition
        );

        // Save clipboard before entering review state.
        if let Err(e) = self.clipboard.save() {
            warn!("show_review: clipboard save failed: {e}");
        }

        // Transition to Reviewing.
        let transitioned = if llm_transition {
            ps.sm_llm_to_reviewing()
        } else {
            ps.sm_transcribing_to_reviewing()
        };
        if !transitioned {
            warn!(
                "show_review: sm entry transition failed (llm_transition={llm_transition}); restoring clipboard and aborting"
            );
            if let Err(e) = self.restore_clipboard() {
                warn!("show_review: clipboard restore failed on transition-failure path: {e}");
            }
            ps.sm_reset();
            return;
        }

        let was_shown_on_press = ps.review().was_shown_on_press();

        if was_shown_on_press {
            info!(
                "show_review: was_shown_on_press=true, final_text={} chars",
                text.len()
            );

            // Migrate foreground ownership from PendingReview to DeliveryController.
            if let Some(hwnd) = ps.review().take_foreground() {
                self.store_foreground(hwnd);
            }

            // Push the final transcription into the already-visible textarea.
            if self.window_controller.set_review_text(&text) {
                info!("show_review: set final text OK ({} chars)", text.len());
            } else {
                warn!("show_review: get_webview_window('review') returned None");
            }

            let review_data =
                build_review_data(&save_result, &transcription, &text, policy.llm_enabled);
            self.store_context(review_data, perf, press_timer);
            return;
        }

        // Classic review path: capture foreground, then show the window.
        ps.review().save_foreground();
        if let Some(hwnd) = ps.review().take_foreground() {
            self.store_foreground(hwnd);
        }

        // Store text for the review window to fetch on load. Classic
        // (hidden-window) arrival path only — the already-visible window
        // receives text via set_review_text instead, so the was_shown_on_press
        // branch above must NOT write the slot (stale text would leak into the
        // next RealtimeReview session's on-press show, which fetches the slot
        // via get_review_text without storing first — the Classic path always
        // overwrites the slot before show, so it can never see residue).
        ps.review().store_text(text.clone());
        debug!("show_review: stored pending text ({} chars)", text.len());

        if self.window_controller.show_review_near_caret() {
            debug!("show_review: window shown, review-show emitted");
            let review_data =
                build_review_data(&save_result, &transcription, &text, policy.llm_enabled);
            self.store_context(review_data, perf, press_timer);
        } else {
            warn!("show_review: review window not found. Falling back to direct injection.");
            // Clear residual context from any prior cycle; the inject path below
            // stores fresh context and finishes with Deliver.
            let _ = self.take_context();
            // Reviewing -> Injecting, then inject.
            ps.sm_reviewing_to_injecting();
            self.inject_via_finish(DirectInject {
                ps,
                text,
                transcription,
                save_result,
                policy,
                perf: &mut perf,
                press_timer,
                review_ui_active: true,
                site_label: "show_review_fallback",
            })
            .await;
        }
    }

    /// RealtimeReview handoff on hotkey release.
    ///
    /// The review window was already shown on press, so this only saves the
    /// clipboard, advances the state machine, hides the floating window, and
    /// migrates the foreground handle into our context. If the entry
    /// transitions fail (state is not Recording), the handoff aborts instead:
    /// clipboard restored, state reset to Idle, no window or foreground moves.
    pub(crate) fn realtime_review_handoff(&self, ps: &PipelineState, accumulated: Option<String>) {
        info!(
            "realtime_review_handoff: accumulated={} chars",
            accumulated.as_ref().map(|s| s.len()).unwrap_or(0)
        );

        if let Err(e) = self.clipboard.save() {
            warn!("realtime_review_handoff: clipboard save failed: {e}");
        }

        let stopped = ps.sm_stop_recording();
        let transitioned = ps.sm_transcribing_to_reviewing();
        if !stopped || !transitioned {
            warn!(
                "realtime_review_handoff: sm entry transition failed (stopped={stopped}, transitioned={transitioned}); restoring clipboard and aborting"
            );
            if let Err(e) = self.restore_clipboard() {
                warn!(
                    "realtime_review_handoff: clipboard restore failed on transition-failure path: {e}"
                );
            }
            ps.sm_reset();
            return;
        }
        self.window_controller.hide_floating();

        if let Some(hwnd) = ps.review().take_foreground() {
            self.store_foreground(hwnd);
        }
    }

    /// Confirm the reviewed text and inject it.
    pub(crate) async fn confirm_review(
        &self,
        ps: &PipelineState,
        text: String,
    ) -> Result<(), CommandError> {
        info!("confirm_review: start ({} chars)", text.len());

        match ps.sm_state() {
            Some(StateTag::Reviewing) => {
                self.confirm_from_reviewing(ps, text).await;
                info!("confirm_review: done");
                Ok(())
            }
            Some(StateTag::Recording) | Some(StateTag::Transcribing) => {
                info!("confirm_review: early confirm during recording/transcribing");
                let ctx = self.take_context();
                self.finish(
                    ps,
                    ctx,
                    FinishOutcome::EarlyStateMismatch,
                    "confirm_review_recording_transcribing",
                )
                .await;
                Err(CommandError::state("cannot confirm from current state"))
            }
            _ => {
                let ctx = self.take_context();
                self.finish(
                    ps,
                    ctx,
                    FinishOutcome::EarlyStateMismatch,
                    "confirm_review_catchall",
                )
                .await;
                Err(CommandError::state("cannot confirm from current state"))
            }
        }
    }

    /// Cancel the review and return to idle.
    pub(crate) async fn cancel_review(&self, ps: &PipelineState) -> Result<(), CommandError> {
        info!("cancel_review: start");

        match ps.sm_state() {
            Some(StateTag::Reviewing) => {
                if !ps.sm_cancel_reviewing() {
                    let ctx = self.take_context();
                    self.finish(
                        ps,
                        ctx,
                        FinishOutcome::EarlyStateMismatch,
                        "cancel_review_sm_cancel_failed",
                    )
                    .await;
                    return Err(CommandError::state("cancel_reviewing failed"));
                }
            }
            Some(StateTag::Recording) | Some(StateTag::Transcribing) => {
                info!("cancel_review: early cancel during recording/transcribing");
                // No DeliveryContext exists yet in Recording/Transcribing (store_context runs in
                // show_review), so there is nothing to take; resource stop + reset happen here and
                // the shared Cancel cleanup below handles the rest.
                ps.stop_recording_resources_graceful();
                ps.sm_reset();
            }
            _ => {
                let ctx = self.take_context();
                self.finish(
                    ps,
                    ctx,
                    FinishOutcome::EarlyStateMismatch,
                    "cancel_review_catchall",
                )
                .await;
                return Err(CommandError::state("cannot cancel from current state"));
            }
        }

        // Take the stored delivery context before any await point.
        let ctx = self.take_context();
        self.finish(ps, ctx, FinishOutcome::Cancel, "cancel_review")
            .await;

        info!("cancel_review: done");
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Private helpers
    // -------------------------------------------------------------------------

    async fn confirm_from_reviewing(&self, ps: &PipelineState, text: String) {
        // 0. Take context at method TOP (decision#8 exception): pre-inject
        // foreground restore needs ctx.foreground_hwnd, and the
        // sm_reviewing_to_injecting early-return must not leak context.
        let mut ctx = self.take_context();

        // 1. Restore focus to target app BEFORE paste.
        info!(
            "confirm_from_reviewing: saved_hwnd={:?}",
            ctx.foreground_hwnd
        );
        if let Some(hwnd_val) = ctx.foreground_hwnd {
            self.window_controller.restore_foreground_hwnd(hwnd_val);
            // Wait for OS to fully process the focus change before simulating
            // keyboard input. Without this delay, SendInput (Ctrl+V) may still
            // be dispatched to the review window.
            std::thread::sleep(FOCUS_SETTLE_MS);
        }

        // 2. Inject text in a blocking thread to avoid starving the runtime.
        let t_inject = PerfTimer::start();
        let inject_result = self.save_and_inject(&text).await;

        ctx.perf.injection_ms = Some(t_inject.finish_ms());
        ctx.perf.text_length = text.len();
        if let Some(press_timer) = ctx.press_timer {
            ctx.perf.end_to_end_ms = Some(press_timer.finish_ms());
        }

        if let Err(ref e) = inject_result {
            warn!("confirm_from_reviewing: inject failed: {e}");
            // Outcome built before ctx is moved: ctx.foreground_hwnd is a Copy
            // read that must happen while ctx is still alive (argument
            // evaluation is left-to-right).
            let outcome = FinishOutcome::Failure {
                foreground_hwnd: ctx.foreground_hwnd,
                review_ui_active: true,
            };
            self.finish(ps, ctx, outcome, "confirm_from_reviewing")
                .await;
            return;
        }

        // 3. State transition Reviewing -> Injecting.
        if !ps.sm_reviewing_to_injecting() {
            warn!("confirm_from_reviewing: reviewing_to_injecting failed");
            return;
        }

        // 4. Centralized post-delivery cleanup.
        self.finish(
            ps,
            ctx,
            FinishOutcome::Deliver {
                final_text: text,
                hide_review: true,
            },
            "confirm_from_reviewing",
        )
        .await;
    }

    /// Shared tail of the two direct-injection sites (`inject_direct` and
    /// the `show_review` fallback): inject → perf fill → error cleanup →
    /// ReviewData build → store_context → finish(Deliver). Entry transitions
    /// and context preparation stay at the callers. `review_ui_active`
    /// controls both the finish hide_review flag and the error-path review
    /// window hide (the two sites differ in exactly this).
    async fn inject_via_finish(&self, args: DirectInject<'_>) {
        let DirectInject {
            ps,
            text,
            transcription,
            save_result,
            policy,
            perf,
            press_timer,
            review_ui_active,
            site_label,
        } = args;
        let t_inject = PerfTimer::start();
        let inject_result = self.save_and_inject(&text).await;

        perf.injection_ms = Some(t_inject.finish_ms());
        perf.end_to_end_ms = Some(press_timer.finish_ms());
        perf.text_length = text.len();

        if let Err(ref e) = inject_result {
            warn!("{site_label}: injection failed: {e}");
            self.finish(
                ps,
                TakenContext {
                    foreground_hwnd: None,
                    review_data: None,
                    perf: perf.clone(),
                    press_timer: Some(press_timer),
                },
                FinishOutcome::Failure {
                    foreground_hwnd: None,
                    review_ui_active,
                },
                site_label,
            )
            .await;
            return;
        }

        let review_data =
            build_review_data(&save_result, &transcription, &text, policy.llm_enabled);
        self.store_context(review_data, perf.clone(), press_timer);
        let ctx = self.take_context();
        self.finish(
            ps,
            ctx,
            FinishOutcome::Deliver {
                final_text: text,
                hide_review: review_ui_active,
            },
            site_label,
        )
        .await;
    }

    /// Single authority for post-delivery cleanup ordering. Caller passes the
    /// already-taken context (`TakenContext`; callers call take_context
    /// themselves — default timing is immediately before finish() to minimize
    /// the panic window; the ONE exception is confirm_from_reviewing which
    /// takes at method top because its pre-inject foreground restore needs
    /// ctx.foreground_hwnd).
    ///
    /// The inject-failure sites pass a synthesized TakenContext — the Failure
    /// arm reads only the variant's own fields (foreground_hwnd /
    /// review_ui_active ride on the variant, not on ctx).
    ///
    /// `site_label` is emitted via `debug!(target: "delivery", ...)` so production
    /// traces can distinguish the call sites.
    async fn finish(
        &self,
        ps: &PipelineState,
        ctx: TakenContext,
        outcome: FinishOutcome,
        site_label: &'static str,
    ) {
        let TakenContext {
            foreground_hwnd,
            review_data,
            perf: ctx_perf,
            press_timer: _ctx_press_timer,
        } = ctx;
        debug!(target: "delivery", "finish({site_label}): entered");

        match outcome {
            FinishOutcome::Deliver {
                final_text,
                hide_review,
            } => {
                // Caller has already done save_and_inject; review paths have
                // already restored foreground pre-inject.
                if !ps.sm_finish_injecting() {
                    // TOCTOU: watchdog reset state machine mid-deliver.
                    // Pre-refactor semantics (former inject_and_finish): warn
                    // and continue — paste already happened, clipboard already
                    // self-restored by inject_inner.
                    warn!(target: "delivery",
                        "finish({site_label}): sm_finish_injecting failed (TOCTOU) — paste already happened, continuing injection-complete"
                    );
                }
                self.emitter
                    .emit("injection-complete", serde_json::Value::Null);
                if hide_review {
                    self.window_controller.hide_review();
                }
                self.window_controller.hide_floating();
                ps.review().set_shown_on_press(false);
                match self.update_json_deliver(review_data.as_ref(), &final_text) {
                    Ok(()) => {}
                    Err(e) => {
                        warn!(target: "delivery", "finish({site_label}): json update failed: {e}")
                    }
                }
                self.record_perf(&ctx_perf);
            }
            FinishOutcome::Cancel => {
                // Cancel from Reviewing: no paste happened.
                self.restore_clipboard_if_saved();
                if let Some(hwnd) = foreground_hwnd {
                    self.window_controller.restore_foreground_hwnd(hwnd);
                }
                self.window_controller.hide_floating();
                self.window_controller.hide_review();
                ps.review().set_shown_on_press(false);
                match self.update_json_cancel(review_data.as_ref()) {
                    Ok(()) => {}
                    Err(e) => {
                        warn!(target: "delivery", "finish({site_label}): cancel json update failed: {e}")
                    }
                }
            }
            FinishOutcome::EarlyStateMismatch => {
                // Reachable from any non-Reviewing state, including Injecting: a concurrent
                // save_and_inject runs on a spawn_blocking thread and is unaffected by sm_reset;
                // the in-flight Deliver path tolerates the reset via its sm_finish_injecting
                // TOCTOU handling (warn + continue).
                ps.stop_recording_resources_graceful();
                ps.sm_reset();
                self.cleanup_review_ui(ps).await;
            }
            FinishOutcome::Failure {
                foreground_hwnd,
                review_ui_active,
            } => {
                // Inject failed: paste did not complete — best-effort cleanup,
                // line-for-line the two former inline failure blocks. No JSON
                // update, no perf record, no set_shown_on_press.
                self.emitter.emit(
                    "injection-error",
                    serde_json::to_value(INJECTION_ERROR_USER_MSG).unwrap_or_default(),
                );
                // Unconditional: ClipboardManager.restore no-ops when nothing
                // was saved this cycle (the "gating" lives in restore itself).
                let _ = self.restore_clipboard();
                if let Some(hwnd) = foreground_hwnd {
                    debug!(
                        target: "delivery",
                        "finish({site_label}): restoring foreground on inject failure, hwnd={hwnd}"
                    );
                    self.window_controller.restore_foreground_hwnd(hwnd);
                }
                if review_ui_active {
                    self.window_controller.hide_review();
                }
                self.window_controller.hide_floating();
                ps.sm_reset();
            }
        }
        debug!(target: "delivery", "finish({site_label}): done");
    }

    /// Restore clipboard only if save_and_inject (or save alone) was called this
    /// cycle. Uses ClipboardProvider::was_saved() trait method (mirrors
    /// recover() usage in recording_session). No ctx parameter.
    fn restore_clipboard_if_saved(&self) {
        if self.clipboard.was_saved()
            && let Err(e) = self.clipboard.restore()
        {
            warn!(target: "delivery", "restore_clipboard_if_saved: restore failed: {e}");
        }
    }

    /// Build + write success JSON. Mirrors the pre-refactor inject_and_finish
    /// success-path JSON update behavior.
    /// ReviewData carries raw_transcription + llm_text; only final_text comes from caller.
    fn update_json_deliver(
        &self,
        review_data: Option<&ReviewData>,
        final_text: &str,
    ) -> Result<(), crate::error::AppError> {
        let Some(rd) = review_data else {
            return Ok(());
        };
        crate::data_saving::set_transcription_result(
            &rd.json_path,
            &rd.raw_transcription,
            rd.llm_text.as_deref(),
            Some(final_text),
        )
    }

    /// Build + write cancel JSON (final_text=None per existing cancel_review behavior).
    fn update_json_cancel(
        &self,
        review_data: Option<&ReviewData>,
    ) -> Result<(), crate::error::AppError> {
        let Some(rd) = review_data else {
            return Ok(());
        };
        crate::data_saving::set_transcription_result(
            &rd.json_path,
            &rd.raw_transcription,
            rd.llm_text.as_deref(),
            None,
        )
    }

    /// Record perf + emit perf-metrics event.
    fn record_perf(&self, perf: &PerfMetrics) {
        self.perf_history.record(perf.clone());
        self.emitter.emit(
            "perf-metrics",
            serde_json::to_value(perf).unwrap_or_default(),
        );
        info!("{}", perf.summary());
    }

    /// Save the current clipboard and inject text. Returns `Ok(())` on success
    /// or an error string on failure.
    async fn save_and_inject(&self, text: &str) -> Result<(), String> {
        let cb = self.clipboard.clone();
        let text_for_inject = text.to_string();
        match tokio::task::spawn_blocking(move || {
            cb.save_and_inject(&text_for_inject)
                .map_err(|e| e.to_string())
        })
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => {
                let msg = format!("inject task panicked: {e}");
                error!("{msg}");
                Err(msg)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Detached delivery (transcribe window) — ADR-0014
    // -------------------------------------------------------------------------

    /// Deliver `text` to `hwnd` outside a hotkey session (transcribe window).
    ///
    /// Sequence: IsWindow precheck → checked focus → settle wait → atomic
    /// `save_and_inject` (op-lock spans save+inject, with self-restore on the
    /// success path inside the unit, closing the Tray-Reset interleaving
    /// window per ADR-0010; the failure-path restore below runs outside the
    /// lock — same benign was_saved check-act race ADR-0010 documents for
    /// recover()). Three-tier failure contract: window gone / focus failed →
    /// text left in the clipboard as 留底 (manual paste fallback); inject
    /// failed → saved content restored.
    pub(crate) async fn inject_to_hwnd(
        &self,
        hwnd: isize,
        text: &str,
        ops: &FocusOps,
    ) -> Result<(), InjectError> {
        if !(ops.is_valid)(hwnd) {
            if let Err(e) = self.clipboard.set_text(text) {
                warn!(target: "delivery", "inject_to_hwnd: fallback set_text failed: {e}");
            }
            return Err(InjectError::WindowGone);
        }
        if !(ops.focus)(hwnd) {
            // Do NOT restore: the transcript stays in the clipboard as 留底.
            if let Err(e) = self.clipboard.set_text(text) {
                warn!(target: "delivery", "inject_to_hwnd: fallback set_text failed: {e}");
            }
            return Err(InjectError::FocusFailed);
        }
        // Let the OS process the focus change before simulating keystrokes —
        // same rationale as confirm_from_reviewing: without the wait Ctrl+V
        // may still be dispatched to the previously focused (transcribe) window.
        std::thread::sleep(FOCUS_SETTLE_MS);
        let cb = self.clipboard.clone();
        let text_owned = text.to_string();
        let inject_result =
            tokio::task::spawn_blocking(move || cb.save_and_inject(&text_owned)).await;
        let outcome = match inject_result {
            Ok(r) => r,
            Err(e) => Err(AppError::Clipboard(format!("inject task panicked: {e}"))),
        };
        if let Err(e) = outcome {
            warn!(target: "delivery", "inject_to_hwnd: inject failed: {e}");
            // inject_inner does not self-restore on failure — restore the
            // saved content explicitly. Unified exit covers both paste
            // failure and panic-after-save (no-op when nothing was saved).
            if self.clipboard.was_saved()
                && let Err(re) = self.clipboard.restore()
            {
                warn!(target: "delivery", "inject_to_hwnd: clipboard restore failed: {re}");
            }
            return Err(InjectError::Clipboard(e));
        }
        info!(
            target: "delivery",
            "inject_to_hwnd: injected {} chars",
            text.chars().count()
        );
        Ok(())
    }

    fn restore_clipboard(&self) -> Result<(), String> {
        self.clipboard.restore().map_err(|e| e.to_string())
    }

    fn store_foreground(&self, hwnd: isize) {
        if let Some(mut ctx) = crate::util::lock_mutex(&self.context, "delivery_context") {
            ctx.foreground_hwnd = Some(hwnd);
        }
    }

    fn store_context(
        &self,
        review_data: Option<ReviewData>,
        perf: PerfMetrics,
        press_timer: PerfTimer,
    ) {
        if let Some(mut ctx) = crate::util::lock_mutex(&self.context, "delivery_context") {
            ctx.data_saving = review_data;
            ctx.perf = Some(perf);
            ctx.press_timer = Some(press_timer);
        }
    }

    pub(crate) fn take_context(&self) -> TakenContext {
        let mut perf = PerfMetrics::new(self.perf_history.next_cycle_id());
        let mut press_timer = None;
        let (foreground_hwnd, review_data) =
            crate::util::lock_mutex(&self.context, "delivery_context")
                .map(|mut ctx| {
                    let foreground_hwnd = ctx.foreground_hwnd.take();
                    let review_data = ctx.data_saving.take();
                    if let Some(p) = ctx.perf.take() {
                        perf = p;
                    }
                    press_timer = ctx.press_timer.take();
                    (foreground_hwnd, review_data)
                })
                .unwrap_or((None, None));
        TakenContext {
            foreground_hwnd,
            review_data,
            perf,
            press_timer,
        }
    }

    async fn cleanup_review_ui(&self, ps: &PipelineState) {
        self.window_controller.hide_floating();
        self.window_controller.hide_review();
        ps.review().set_shown_on_press(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn save_result() -> SaveResult {
        SaveResult {
            wav_path: PathBuf::from("/tmp/a.wav"),
            json_path: PathBuf::from("/tmp/a.json"),
        }
    }

    /// The rule the three former call sites each spelled out: the LLM
    /// output is persisted only when the LLM actually ran.
    #[test]
    fn review_data_omits_the_llm_text_when_the_llm_did_not_run() {
        let data = build_review_data(&Some(save_result()), "raw", "final", false);
        let data = data.expect("a save result yields review data");
        assert!(data.llm_text.is_none());
        assert_eq!(data.raw_transcription, "raw");
    }

    #[test]
    fn review_data_carries_the_llm_text_when_the_llm_ran() {
        let data = build_review_data(&Some(save_result()), "raw", "final", true);
        let data = data.expect("a save result yields review data");
        assert_eq!(data.llm_text, Some("final".to_string()));
    }

    #[test]
    fn review_data_is_none_without_a_save_result() {
        assert!(build_review_data(&None, "raw", "final", true).is_none());
    }
}
