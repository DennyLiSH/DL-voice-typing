// ui/transcribe.js
//
// Transcribe window orchestration (record-only mode): recording list,
// on-demand transcription with progress/cancel, segment-level editing,
// click-to-seek playback highlight, and text injection.
//
// State cross-check rules (design review §E):
//   1. Switching recordings stops playback and clears segments/edits/inject
//      state; a deleted selection is cleared.
//   2. While any operation is in flight (loading/transcribing/injecting),
//      list switching and the transcribe/inject buttons are disabled
//      (unified phase guard; transcribing-only before 2026-08).
//   3. Only the timestamp badge seeks; clicking the text area just focuses.
//   4. Highlight auto-scroll is suppressed while a segment input is focused.
//   5. Segment edits never write back into segments; they only feed the
//      merged text (backend persists it as final_text on inject).
//   6. Enter inside a segment input never triggers injection.
//   7. Badges (pending/done/failed + dropped-blocks warning), progress bar
//      with stage label, active-segment highlight, inject spinner, toasts.
//   8. Window refocus refreshes the list; done recordings render stored
//      segments without re-transcribing.

import { call, rawInvoke, reportError } from './lib/api.js';
import { hideBanner, showBanner } from './lib/banner.js';
import { confirmDialog } from './lib/confirm-dialog.js';
import {
    buildStatusBadges,
    formatStemForDisplay,
} from './lib/data-management.js';
import { errorMessage } from './lib/errors.js';
import { decodeObjectPayload, EVENTS, listen } from './lib/events.js';
import { setProgressBar } from './lib/progress.js';
import { createAudioSlot, createRovingList } from './lib/recording-list.js';
import { loadRecordings, releaseAudio } from './lib/recordings.js';
import {
    filterRecordOnly,
    findActiveSegmentIndex,
    formatTimestamp,
    injectTargetLabel,
    llmConfigured,
    mergeSegmentTexts,
    PHASE,
    shouldAutoScroll,
    uiFlags,
} from './lib/transcribe.js';
import { createTranscribeController } from './lib/transcribe-controller.js';
import {
    buildModelOptions,
    populateTranscribeModelSelect,
} from './lib/transcribe-models.js';

const state = {
    items: [],
    segments: [],
    edits: new Map(),
    activeSegment: -1,
    durationMs: 0,
    status: null,
    droppedBlocks: 0,
};

// The decision layer: the phase state machine, the transcription
// ownership token, the merged-edit lock and the selection guard. The
// rendering stays here — the controller only decides.
const controller = createTranscribeController({
    onRender: () => {
        syncUI();
        renderList();
    },
});

const $ = (id) => document.getElementById(id);

// --- List controllers -----------------------------------------------------
//
// createRovingList owns the keyboard model (Arrow keys move focus,
// Enter/Space activate — see lib/recording-list.js for DR-2.2/2.3). The
// list rows are rebuilt on every renderList(), so we call sync() at the
// tail to re-apply tabindex against the freshly-rendered nodes.
//
// createAudioSlot wraps the one-at-a-time audio fetch+attach lifecycle:
// identity guard (element !== el + isConnected) + caller isStale predicate
// keep stale responses from ever attaching. The transcribe window has no
// persistent failure UI (toast on first error is enough — the row's
// status badge covers subsequent edits), so onFail is omitted and fetch
// errors propagate to the outer catch in selectRecording.
let listNav = null;
let audioSlot = null;

// --- Toast -----------------------------------------------------------------

let toastTimer = null;

function showToast(msg, isError = false) {
    const toast = $('toast');
    if (!toast) return;
    toast.textContent = msg;
    toast.classList.toggle('error', isError);
    toast.hidden = false;
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
        toast.hidden = true;
    }, 4000);
}

// --- Audio -----------------------------------------------------------------

function audioEl() {
    return $('audio');
}

// --- List ------------------------------------------------------------------

async function loadList() {
    const errBar = $('list-error');
    try {
        const resp = await loadRecordings({
            offset: 0,
            limit: 200,
            query: null,
        });
        state.items = filterRecordOnly(resp.items);
        // Rule 1: selection deleted elsewhere → clear it.
        const selected = controller.selectedStem();
        if (selected && !state.items.some((it) => it.filename === selected)) {
            clearDetail();
            controller.clearSelection();
        }
        hideBanner(errBar);
        // Cap hint is based on the PRE-filter length: the 200 limit is applied
        // server-side across all recordings (classic + record_only), so a full
        // page means record-only items may have been cut even if the filtered
        // list below shows fewer than 200.
        const cap = $('list-cap');
        if (cap) cap.hidden = resp.items.length < 200;
        renderList();
    } catch (e) {
        showBanner(errBar, errorMessage(e, '加载失败'));
    }
}

function renderList() {
    const list = $('rec-list');
    if (!list) return;
    list.textContent = '';
    for (const item of state.items) {
        list.appendChild(buildListRow(item));
    }
    // Re-apply roving tabindex against the freshly rendered nodes. The
    // controller owns the model; rows themselves carry no tabIndex here —
    // listNav.sync() is the single source of truth (DR-2.3).
    if (listNav) listNav.sync();
    const empty = $('rec-empty');
    if (empty) empty.hidden = state.items.length > 0;
}

function buildListRow(item) {
    const row = document.createElement('div');
    row.className = 'rec-row';
    row.dataset.filename = item.filename;
    row.setAttribute('role', 'option');
    const isSelected = item.filename === controller.selectedStem();
    row.setAttribute('aria-selected', String(isSelected));
    if (isSelected) row.classList.add('selected');
    // Rule 2 + BC(C5)#1: any in-flight phase locks list switching (visual
    // symmetry with the selectRecording entry guard).
    if (controller.phase() !== PHASE.IDLE) row.classList.add('disabled');

    const ts = document.createElement('span');
    ts.className = 'rec-row-ts';
    ts.textContent = formatStemForDisplay(item.filename);
    row.appendChild(ts);

    const meta = document.createElement('span');
    meta.className = 'rec-row-meta';

    for (const badge of buildStatusBadges(
        item.transcription_status,
        item.dropped_blocks,
    )) {
        meta.appendChild(badge);
    }

    row.appendChild(meta);
    return row;
}

// --- Detail ----------------------------------------------------------------

function clearDetail() {
    releaseAudio(audioEl());
    // BehaviorChange: wipe stale DOM too — without this, the previous
    // recording's segment rows (and its empty-state badge) stayed visible
    // during the next recording's LOADING phase.
    const segs = $('segments');
    if (segs) segs.textContent = '';
    const empty = $('segments-empty');
    if (empty) empty.hidden = true;
    state.segments = [];
    state.edits.clear();
    controller.clearEdits();
    state.activeSegment = -1;
    state.durationMs = 0;
    state.status = null;
    state.droppedBlocks = 0;
    const detail = $('detail');
    if (detail) detail.hidden = true;
    const placeholder = $('detail-empty');
    if (placeholder) placeholder.hidden = false;
}

// Map a get_recording_segments response into the shared state fields.
// Both the initial load (selectRecording) and the post-transcription
// re-read (reloadSelectedDetail) apply the same mapping — one copy, so
// the two paths cannot drift apart.
function applySegmentsResponse(segs) {
    state.segments = Array.isArray(segs.segments) ? segs.segments : [];
    state.durationMs = segs.duration_ms || 0;
    state.status = segs.transcription_status || 'pending';
    state.droppedBlocks = segs.dropped_blocks || 0;
}

async function selectRecording(filename) {
    // Unified entry guard (BC(C5)#1): no switching while any op is in flight.
    if (!controller.canSelect()) return;
    if (controller.selectedStem() === filename) return;
    // Rule 1: full state reset on switch.
    clearDetail();
    controller.select(filename);
    renderList();

    const detail = $('detail');
    const placeholder = $('detail-empty');
    if (placeholder) placeholder.hidden = true;
    if (detail) detail.hidden = false;

    const title = $('detail-title');
    if (title) title.textContent = formatStemForDisplay(filename);

    setPhase(PHASE.LOADING);
    try {
        const [segs] = await Promise.all([
            call('get_recording_segments', { filename }),
            // audioSlot owns the fetch + identity guard (DR-1.2). On success
            // it calls attachAudio internally; on failure it rethrows so the
            // outer catch folds it into the existing toast path (no onFail).
            audioSlot.bind(audioEl(), filename, {
                isStale: () => !controller.isSelected(filename),
            }),
        ]);
        // Stale guard: selection cleared/changed while loading.
        if (!controller.isSelected(filename)) return;
        applySegmentsResponse(segs);
        renderDetail();
    } catch (e) {
        if (!controller.isSelected(filename)) return;
        showToast(errorMessage(e, '加载录音失败'), true);
    } finally {
        // DR-1.2: phase reset covers every exit (success / stale ×2 / toast)
        // — a leftover LOADING phase would lock list switching forever.
        setPhase(PHASE.IDLE);
    }
}

function renderDetail() {
    renderBadges();
    renderSegments();
    updateMerged();
    syncUI();
}

function renderBadges() {
    const wrap = $('detail-badges');
    if (!wrap) return;
    wrap.textContent = '';
    for (const badge of buildStatusBadges(state.status, state.droppedBlocks)) {
        wrap.appendChild(badge);
    }
}

function renderSegments() {
    const wrap = $('segments');
    if (!wrap) return;
    wrap.textContent = '';
    state.activeSegment = -1;
    for (let i = 0; i < state.segments.length; i++) {
        wrap.appendChild(buildSegmentRow(i, state.segments[i]));
    }
    const empty = $('segments-empty');
    if (empty) {
        // Only meaningful after a completed transcription returned nothing.
        empty.hidden = !(
            state.status === 'done' && state.segments.length === 0
        );
    }
}

function buildSegmentRow(index, seg) {
    const row = document.createElement('div');
    row.className = 'segment-row';
    row.dataset.index = String(index);

    // Rule 3: only the timestamp badge seeks.
    const ts = document.createElement('button');
    ts.type = 'button';
    ts.className = 'segment-ts';
    ts.textContent = formatTimestamp(seg.start_ms);
    ts.setAttribute('aria-label', `跳转到 ${formatTimestamp(seg.start_ms)}`);
    ts.addEventListener('click', () => seekTo(seg.start_ms));
    row.appendChild(ts);

    const input = document.createElement('input');
    input.type = 'text';
    input.className = 'segment-text';
    input.value = state.edits.has(index) ? state.edits.get(index) : seg.text;
    input.setAttribute('aria-label', `段落 ${index + 1}`);
    // M1-a: while the user is editing the full merged text, segment inputs
    // are disabled to prevent the merge from clobbering their edits.
    if (controller.isMergedEditing()) {
        input.disabled = true;
    }
    // Rule 5: edits feed the merged text only, never the segment.
    input.addEventListener('input', () => {
        state.edits.set(index, input.value);
        controller.markEditsDirty();
        updateMerged();
    });
    row.appendChild(input);

    return row;
}

function seekTo(startMs) {
    const audio = audioEl();
    if (!audio) return;
    audio.currentTime = startMs / 1000;
    try {
        const p = audio.play();
        if (p && typeof p.catch === 'function') p.catch(() => {});
    } catch (_e) {
        /* jsdom: play() not implemented */
    }
}

function updateMerged() {
    const merged = $('merged');
    if (merged) merged.value = mergeSegmentTexts(state.segments, state.edits);
    // BC(C5)#2: inject disabled refreshes live while editing (e.g. clearing
    // all text grays the button immediately).
    syncUI();
}

// --- Merged-text edit mode (M1-a) ------------------------------------------
// Default state: merged textarea is readonly; users edit segments one at a
// time. To find/replace across the whole transcript, the user clicks
// 「编辑」 which unlocks the merged textarea AND locks segment editing
// (bidirectional write would clobber unsaved full-text edits when a
// segment changes). 「完成」 returns to default state; final_text absorbs
// the full-text edit (single direction: edit → final_text on inject).
function enterMergedEditMode() {
    const merged = $('merged');
    const edit = $('btn-edit-merged');
    const done = $('btn-done-edit-merged');
    if (!merged || !edit || !done) return;
    merged.readOnly = false;
    merged.classList.add('editing');
    edit.hidden = true;
    done.hidden = false;
    // Lock segment edits to prevent segment changes from clobbering the
    // user's full-text edit (the mergeSegmentTexts call in updateMerged
    // would otherwise overwrite whatever they typed).
    controller.enterMergedEdit();
    merged.focus();
}

function exitMergedEditMode() {
    const merged = $('merged');
    const edit = $('btn-edit-merged');
    const done = $('btn-done-edit-merged');
    if (!merged || !edit || !done) return;
    merged.readOnly = true;
    merged.classList.remove('editing');
    edit.hidden = false;
    done.hidden = true;
    controller.exitMergedEdit();
    // final_text is captured from #merged.value at inject time; nothing
    // to persist here. Trigger syncUI in case button states depend on
    // emptiness (they do via mergedEmpty).
    syncUI();
}

// --- Phase / UI sync -------------------------------------------------------

// Table-driven UI sync — uiFlags() is the single authority for what each
// phase means visually. Cheap; safe to call on every keystroke.
function syncUI() {
    const flags = uiFlags({
        phase: controller.phase(),
        selected: controller.selectedStem(),
        status: state.status,
        mergedEmpty:
            mergeSegmentTexts(state.segments, state.edits).trim() === '',
    });
    const btnT = $('btn-transcribe');
    if (btnT) {
        btnT.disabled = flags.transcribeDisabled;
        btnT.textContent = flags.transcribeLabel;
    }
    const btnCancel = $('btn-cancel');
    if (btnCancel) btnCancel.hidden = !flags.cancelVisible;
    const progress = $('progress-wrap');
    if (progress) progress.hidden = !flags.progressVisible;
    const skeleton = $('segments-loading');
    if (skeleton) skeleton.hidden = !flags.segmentsLoading;
    // The skeleton is aria-hidden, so aria-busy on #detail is the only
    // screen-reader feedback while a recording switch is loading.
    const detail = $('detail');
    if (detail)
        detail.setAttribute('aria-busy', flags.detailBusy ? 'true' : 'false');
    const btnInject = $('btn-inject');
    if (btnInject) btnInject.disabled = flags.injectDisabled;
    const spinner = $('inject-spinner');
    if (spinner) spinner.hidden = !flags.injectSpinnerVisible;
}

// Single transition point for the phase state machine. The controller
// owns the transition table (illegal transitions are rejected); the
// render happens through its `onRender` callback — phase changes are rare
// events, so re-rendering the list (row .disabled ↔ listLocked) here is
// acceptable and keeps the two in sync by construction.
function setPhase(phase) {
    return controller.setPhase(phase);
}

// --- Transcription ---------------------------------------------------------

async function startTranscription() {
    if (controller.phase() !== PHASE.IDLE || !controller.selectedStem()) return;
    // Re-transcribing wipes the user's segment edits on completion
    // (reloadSelectedDetail re-reads stored segments) — confirm first.
    if (controller.hasEdits()) {
        const ok = await confirmDialog({
            title: '重新转录',
            message: '重新转录将清除当前所有编辑，确定继续？',
            // Wiping all edits is destructive (no undo) — focus CANCEL so a
            // stray Enter cannot confirm, matching the delete dialogs.
            danger: true,
        });
        if (!ok) return;
    }
    controller.beginTranscription(controller.selectedStem());
    setProgress(0, 'whisper');
    try {
        await call('transcribe_recording', {
            filename: controller.selectedStem(),
            useLlm: Boolean($('chk-llm')?.checked),
            model: $('transcribe-model')?.value || null,
        });
        // Outcome arrives via transcription-* events.
    } catch (e) {
        // Stem cleared at the same site as the phase reset (DR-1.2).
        controller.endTranscription();
        showToast(errorMessage(e, '转录启动失败'), true);
    }
}

async function cancelTranscription() {
    try {
        await call('cancel_transcription');
    } catch (e) {
        showToast(errorMessage(e, '取消失败'), true);
    }
}

// Percent mechanics (clamp + aria-valuenow + scaleX transform) live in
// lib/progress.js; the stage-label TEXT stays here on purpose — settings'
// progress label is a bare percent, this window's carries stage text
// (see lib/progress.js module header).
function setProgress(percent, stage) {
    setProgressBar({
        fill: $('progress-fill'),
        wrap: $('progress-wrap'),
        percent,
        label: $('progress-label'),
        labelText: stage === 'llm' ? 'LLM 纠错中…' : `转录中 ${percent}%`,
    });
}

function finishTranscriptionUI() {
    // Stem cleared at the same site as the phase reset (DR-1.2).
    controller.endTranscription();
}

// Rule 8: after done, re-read stored segments (single source of truth).
async function reloadSelectedDetail() {
    const selected = controller.selectedStem();
    if (!selected) return;
    try {
        const segs = await call('get_recording_segments', {
            filename: selected,
        });
        applySegmentsResponse(segs);
        state.edits.clear();
        controller.clearEdits();
        renderDetail();
    } catch (e) {
        reportError(e, 'reload_segments');
    }
}

// --- Injection -------------------------------------------------------------

async function injectText() {
    if (!controller.canInject()) return;
    // M1-a: when the user is editing the merged text, the textarea holds
    // their authoritative version; segments + edits may be stale relative
    // to it. Otherwise rebuild from segments (which respects per-segment
    // edits via the state.edits map).
    const text = controller.textForInjection(
        $('merged')?.value ?? '',
        mergeSegmentTexts(state.segments, state.edits),
    );
    if (text.trim() === '') return;
    setPhase(PHASE.INJECTING);
    try {
        await call('inject_transcript_text', {
            filename: controller.selectedStem(),
            text,
        });
        showToast('粘贴成功');
    } catch (e) {
        // Backend messages include the clipboard-fallback guidance.
        showToast(errorMessage(e, '粘贴失败'), true);
    } finally {
        setPhase(PHASE.IDLE);
        refreshInjectTarget();
    }
}

// --- Playback highlight ----------------------------------------------------

function onTimeUpdate() {
    const audio = audioEl();
    if (!audio || state.segments.length === 0) return;
    const idx = findActiveSegmentIndex(
        state.segments,
        audio.currentTime * 1000,
    );
    if (idx === state.activeSegment) return;
    state.activeSegment = idx;
    const wrap = $('segments');
    if (!wrap) return;
    const rows = wrap.querySelectorAll('.segment-row');
    rows.forEach((row, i) => {
        row.classList.toggle('active', i === idx);
    });
    // Rule 4: never scroll while the user is editing a segment.
    if (idx >= 0 && shouldAutoScroll(document.activeElement)) {
        rows[idx]?.scrollIntoView?.({ block: 'nearest' });
    }
}

// --- Event wiring ----------------------------------------------------------

// --- Inject target indicator (D2-a/D2-b) -----------------------------------

function renderInjectTarget(title) {
    const el = $('inject-target');
    if (!el) return;
    const { text, muted } = injectTargetLabel(title);
    el.textContent = text;
    el.classList.toggle('muted', muted);
    el.hidden = false;
}

async function refreshInjectTarget() {
    let title = null;
    try {
        title = await call('get_inject_target');
    } catch (_e) {
        // Command failed (transient) — keep the previously rendered state
        // instead of falsely showing the "no target" hint (reportError
        // already ran inside call()).
        return;
    }
    renderInjectTarget(typeof title === 'string' ? title : null);
}

// --- LLM checkbox availability (D3-b/D3-c) ----------------------------------

async function refreshLlmAvailability() {
    const chk = $('chk-llm');
    if (!chk) return;
    let configured = false;
    try {
        configured = llmConfigured(await call('get_config'));
    } catch (_e) {
        // Keep the previous state; call() already reported the error.
        return;
    }
    if (!configured) {
        chk.checked = false;
    }
    chk.disabled = !configured;
    chk.title = configured ? '' : '未配置 LLM（设置 → LLM 纠错）';
}

function wireEvents() {
    $('btn-refresh')?.addEventListener('click', loadList);
    $('btn-transcribe')?.addEventListener('click', startTranscription);
    $('btn-cancel')?.addEventListener('click', cancelTranscription);
    $('btn-inject')?.addEventListener('click', injectText);
    $('btn-edit-merged')?.addEventListener('click', enterMergedEditMode);
    $('btn-done-edit-merged')?.addEventListener('click', exitMergedEditMode);

    const list = $('rec-list');
    if (list) {
        list.addEventListener('click', (e) => {
            const row = e.target.closest('.rec-row');
            if (!row || row.classList.contains('disabled')) return;
            const filename = row.dataset.filename;
            if (filename) selectRecording(filename);
        });
        // Roving keyboard model lives in the controller; we only tell it
        // what to do on activate. Phase-locked rows render with .disabled
        // (renderList), which is exactly "the controller is not idle" —
        // the controller's onActivate gate is equivalent.
        listNav = createRovingList({
            container: list,
            rowSelector: '.rec-row',
            onActivate: (filename) => {
                if (!controller.canSelect()) return;
                selectRecording(filename);
            },
        });
        audioSlot = createAudioSlot({
            fetchBytes: (filename) =>
                call('read_recording_audio', { filename }),
        });
    }

    // Rule 6: Enter inside a segment input never injects.
    $('segments')?.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' && e.target.closest?.('.segment-text')) {
            e.preventDefault();
        }
    });

    const audio = audioEl();
    if (audio) {
        audio.addEventListener('timeupdate', onTimeUpdate);
        audio.addEventListener('error', () => {
            const badge = $('audio-error');
            if (badge) badge.hidden = false;
        });
        audio.addEventListener('loadedmetadata', () => {
            const badge = $('audio-error');
            if (badge) badge.hidden = true;
        });
    }

    // Rule 8 + D2-a: window re-shown refreshes the list and inject target
    // (the target HWND is a snapshot; a hide/show cycle may have re-captured it).
    // D3-c: LLM availability too (the user may have just configured LLM in
    // the settings window and come back).
    window.addEventListener('focus', () => {
        loadList();
        refreshInjectTarget();
        refreshLlmAvailability();
    });
}

wireEvents();
loadList();
refreshInjectTarget();
refreshLlmAvailability();
initModelSelect();

async function initModelSelect() {
    const select = $('transcribe-model');
    if (!select) return;
    try {
        // rawInvoke, not call: both the invoke failure and the local
        // processing failure are reported exactly once by the
        // reportError below. call() would forward its own rejection too,
        // and a second reportError on top of that would double-report.
        const models = await rawInvoke('get_whisper_models', {});
        populateTranscribeModelSelect(select, buildModelOptions(models));
    } catch (_e) {
        // Visible feedback rather than silent degradation (global rule
        // "Prefer Errors Over Silent Degradation"): hide the dropdown and
        // tell the user; core transcription is unaffected.
        reportError(_e, 'transcribe-init-model-select');
        select.hidden = true;
        showToast('模型列表加载失败，使用默认模型', true);
    }
}

// --- Backend events --------------------------------------------------------
//
// Ownership guard: transcription-* events are app-global. If this window did
// not start the in-flight transcription (transcribingStem === null — e.g. the
// window was re-created while a previous session's task is still running),
// every handler ignores the event instead of resetting UI it never set up or
// popping a misleading toast. error/progress payloads carry no filename
// (transcribe_cmd.rs), so the stem's presence is the ownership proof there
// (ownsByToken); done/cancelled carry a filename that must equal the stem
// (ownsByFilename — a payload that lost its field is rejected, not admitted).

listen(EVENTS.transcriptionProgress, (event) => {
    if (!controller.ownsByToken()) return;
    const { percent, stage } = decodeObjectPayload(event.payload);
    setProgress(percent ?? 0, stage ?? 'whisper');
});

listen(EVENTS.transcriptionDone, (event) => {
    const { filename } = decodeObjectPayload(event.payload);
    if (!controller.ownsByFilename(filename)) return;
    finishTranscriptionUI();
    showToast('转录完成');
    if (filename === controller.selectedStem()) {
        reloadSelectedDetail();
    }
});

listen(EVENTS.transcriptionCancelled, (event) => {
    const { filename } = decodeObjectPayload(event.payload);
    if (!controller.ownsByFilename(filename)) return;
    finishTranscriptionUI();
    showToast('转录已取消');
});

listen(EVENTS.transcriptionError, (event) => {
    if (!controller.ownsByToken()) return;
    finishTranscriptionUI();
    const { message } = decodeObjectPayload(event.payload);
    showToast(
        typeof message === 'string' && message ? message : '转录失败',
        true,
    );
});

// A new record-only recording landed while the window is open.
listen(EVENTS.recordOnlyFinished, () => {
    loadList();
});
