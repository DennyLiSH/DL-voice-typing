// ui/lib/api.js
//
// Unified Tauri invoke wrapper with automatic error forwarding.
// All user-initiated commands should go through `call()` — errors are
// reported to log_frontend_error (fire-and-forget) before re-throwing,
// so callers can focus on UI feedback (showError/setStatus) without
// re-implementing the error-reporting boilerplate.
//
// Use `rawInvoke` for fire-and-forget calls or commands whose failure
// should NOT be reported (e.g., log_frontend_error itself — prevents
// infinite recursion; cancel_download — see Task 3 Step 5).
//
// Access pattern: window.__TAURI__.core — resolved at CALL time, never
// captured at module load. A missing or half-injected global therefore
// degrades a single call (warn + reject) instead of crashing every
// module that imports this one, far from the symptom; the guard shape
// mirrors ui/lib/events.js's call-time listen resolution.
// (@tauri-apps/api npm package is NOT installed in this repo.)

import { errorMessage } from './errors.js';

const INVOKE_UNAVAILABLE_MESSAGE = '[api] __TAURI__.core.invoke unavailable';

/**
 * Resolve the Tauri invoke function.
 *
 * Read at CALL time — never at module load — so a missing or
 * half-injected global can only degrade the call, not crash the
 * module that imports this one.
 *
 * @returns {Function | undefined} the invoke function, if available
 */
function resolveInvoke() {
    return window.__TAURI__?.core?.invoke;
}

/**
 * Invoke a Tauri command without the error-forwarding wrapper.
 *
 * Use this for: log_frontend_error itself, cancel_download (silent cancel path),
 * or any call whose failure is silently ignored by design.
 *
 * A missing __TAURI__ global is reported, never hidden: the call warns
 * once and rejects, because a caller that awaits a return value must
 * see the failure rather than a silent no-op.
 *
 * @param {string} cmd - Command name
 * @param {...unknown} args - Arguments forwarded verbatim to the invoke
 * @returns {Promise<unknown>}
 */
export function rawInvoke(cmd, ...args) {
    const invokeFn = resolveInvoke();
    if (!invokeFn) {
        // Command name only — the arguments may carry credentials
        // (API keys) and must not reach the console or the error text.
        console.warn(`${INVOKE_UNAVAILABLE_MESSAGE}: ${cmd}`);
        return Promise.reject(new Error(INVOKE_UNAVAILABLE_MESSAGE));
    }
    return invokeFn(cmd, ...args);
}

/**
 * Report an error to the backend tracing log. Returns a Promise that
 * never rejects (caller can await or fire-and-forget).
 *
 * @param {unknown} e - Error value (any shape; typically Error or Tauri CommandError)
 * @param {string} context - Operation name for filtering in logs
 * @returns {Promise<void>}
 */
export function reportError(e, context) {
    const message = errorMessage(e, String(e));
    const stack = e instanceof Error ? e.stack : null;
    // rawInvoke (NOT call) — prevents infinite recursion if log_frontend_error itself fails.
    // Return the promise chain so callers CAN await if desired; the .catch() guarantees
    // the returned promise never rejects, preserving the fire-and-forget contract.
    return rawInvoke('log_frontend_error', {
        message,
        stack,
        context,
    }).catch(() => {
        // Swallow: log write failures are non-critical (tracing is fire-and-forget by design).
    });
}

/**
 * Invoke a Tauri command with automatic error reporting.
 *
 * On success: returns the command's result.
 * On error: forwards the error to log_frontend_error (fire-and-forget)
 *          and re-throws the original error so the caller can do UI feedback.
 *
 * @param {string} cmd - Command name (e.g., 'save_settings')
 * @param {Record<string, unknown>} [args] - Arguments object (optional)
 * @param {string} [context] - Operation name for log filtering (defaults to cmd)
 * @returns {Promise<unknown>}
 */
// biome-ignore lint/style/useDefaultParameterLast: default-null-context pattern preserves the "context optional, defaults to cmd" contract from the original boilerplate (cmd, args, context) — required-param-after-default is intentional to keep args={} ergonomic at call sites.
export async function call(cmd, args = {}, context) {
    const ctx = context ?? cmd;
    try {
        return await rawInvoke(cmd, args);
    } catch (e) {
        reportError(e, ctx);
        throw e;
    }
}
