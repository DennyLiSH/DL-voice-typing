// @vitest-environment jsdom
//
// Unit tests for ui/lib/api.js wrapper.
// Mock pattern: stubTauri() from ../helpers.js — the suite's default
// __TAURI__ stub path (Round 6 P4 Task 4 adoption sweep).
//
// The Tauri invoke is resolved at CALL time (never captured at module
// load), so a missing __TAURI__ global degrades a single call instead
// of throwing while the module is being evaluated.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { stubTauri } from '../helpers.js';

let invokeMock;

function setupTauriMock() {
    invokeMock = vi.fn();
    stubTauri({
        core: { invoke: invokeMock },
    });
}

// The rejection message a caller sees when the global is missing.
// Kept as a literal here (not imported) so the contract is pinned at
// the consumer boundary: the exact wording is part of the API.
const INVOKE_UNAVAILABLE_MESSAGE = '[api] __TAURI__.core.invoke unavailable';

describe('ui/lib/api.js wrapper', () => {
    beforeEach(() => {
        setupTauriMock();
        // resetModules BEFORE each import — keeps every test's module
        // instance fresh. It is NOT needed to rebind the invoke mock
        // any more (the mock is resolved per call), but the fresh
        // instance keeps the per-test imports independent.
        // Pattern matches __tests__/settings.error_forwarding.test.js.
        vi.resetModules();
    });

    afterEach(() => {
        vi.unstubAllGlobals();
        vi.restoreAllMocks();
    });

    describe('rawInvoke', () => {
        it('delegates to window.__TAURI__.core.invoke with the same arguments', async () => {
            invokeMock.mockResolvedValueOnce('delegated');
            const { rawInvoke } = await import('../../ui/lib/api.js');
            const result = await rawInvoke('some_cmd', { x: 1 });
            expect(result).toBe('delegated');
            expect(invokeMock).toHaveBeenCalledTimes(1);
            expect(invokeMock).toHaveBeenCalledWith('some_cmd', { x: 1 });
        });
    });

    describe('missing __TAURI__ global', () => {
        // A missing global must degrade ONE call, never crash the module
        // graph: the old module-level destructure threw a TypeError while
        // api.js was being evaluated, so every importer died with a stack
        // trace pointing at a file none of them mentioned.
        //
        // The args carry an API-key-shaped sentinel: the warning and the
        // rejection text must name the COMMAND only — the arguments can
        // hold credentials and must never reach the console or the error.
        const SENTINEL = 'sk-SENTINEL-7';

        it('imports without throwing and rejects with a sentinel-free error', async () => {
            vi.stubGlobal('__TAURI__', undefined);
            const warnSpy = vi
                .spyOn(console, 'warn')
                .mockImplementation(() => {});

            const { rawInvoke } = await import('../../ui/lib/api.js');

            const error = await rawInvoke('x', {
                llm_api_key: SENTINEL,
            }).then(
                () => null,
                (e) => e,
            );

            expect(error).toBeInstanceOf(Error);
            expect(error.message).toBe(INVOKE_UNAVAILABLE_MESSAGE);
            expect(error.message).not.toContain(SENTINEL);
            expect(warnSpy).toHaveBeenCalledTimes(1);
            expect(warnSpy.mock.calls.flat().join(' ')).not.toContain(SENTINEL);
        });

        it('call rejects and warns twice (the reportError retry is redundant)', async () => {
            vi.stubGlobal('__TAURI__', undefined);
            const warnSpy = vi
                .spyOn(console, 'warn')
                .mockImplementation(() => {});

            const { call } = await import('../../ui/lib/api.js');

            await expect(call('x')).rejects.toThrow(INVOKE_UNAVAILABLE_MESSAGE);
            // Once for the failed command, once for the reportError retry
            // (which cannot reach the backend either). The second warning
            // is accepted redundancy — the alternative (silently skipping
            // the report) would hide the failure from the log too.
            expect(warnSpy).toHaveBeenCalledTimes(2);
        });
    });

    describe('call', () => {
        it('returns the invoke result on success', async () => {
            invokeMock.mockResolvedValueOnce('ok');
            const { call } = await import('../../ui/lib/api.js');
            const result = await call('some_cmd', { x: 1 });
            expect(result).toBe('ok');
            expect(invokeMock).toHaveBeenCalledWith('some_cmd', { x: 1 });
        });

        it('does not call log_frontend_error on success', async () => {
            invokeMock.mockResolvedValueOnce('ok');
            const { call } = await import('../../ui/lib/api.js');
            await call('some_cmd');
            expect(invokeMock).toHaveBeenCalledTimes(1);
        });

        it('reports error and re-throws on failure', async () => {
            const error = { message: 'fail' };
            invokeMock.mockRejectedValueOnce(error);
            invokeMock.mockResolvedValueOnce(undefined);

            const { call } = await import('../../ui/lib/api.js');
            await expect(
                call('save_settings', {}, 'save_settings'),
            ).rejects.toEqual(error);
            expect(invokeMock).toHaveBeenCalledTimes(2);
            expect(invokeMock).toHaveBeenNthCalledWith(
                2,
                'log_frontend_error',
                {
                    message: 'fail',
                    stack: null,
                    context: 'save_settings',
                },
            );
        });

        it('defaults context to cmd name when not provided', async () => {
            const error = new Error('boom');
            invokeMock.mockRejectedValueOnce(error);
            invokeMock.mockResolvedValueOnce(undefined);

            const { call } = await import('../../ui/lib/api.js');
            await expect(call('test_cmd')).rejects.toThrow('boom');
            expect(invokeMock).toHaveBeenNthCalledWith(
                2,
                'log_frontend_error',
                {
                    message: 'boom',
                    stack: error.stack,
                    context: 'test_cmd',
                },
            );
        });

        it('handles string errors (no .message property)', async () => {
            invokeMock.mockRejectedValueOnce('plain string error');
            invokeMock.mockResolvedValueOnce(undefined);

            const { call } = await import('../../ui/lib/api.js');
            await expect(call('cmd')).rejects.toBe('plain string error');
            expect(invokeMock).toHaveBeenNthCalledWith(
                2,
                'log_frontend_error',
                {
                    message: 'plain string error',
                    stack: null,
                    context: 'cmd',
                },
            );
        });

        it('uses rawInvoke for log_frontend_error call (no recursion if it fails)', async () => {
            invokeMock.mockRejectedValueOnce(new Error('original'));
            invokeMock.mockRejectedValueOnce(new Error('log write failed'));

            const { call } = await import('../../ui/lib/api.js');
            await expect(call('cmd')).rejects.toThrow('original');
            expect(invokeMock).toHaveBeenCalledTimes(2);
        });
    });

    describe('reportError', () => {
        it('swallows log_frontend_error failures silently', async () => {
            invokeMock.mockRejectedValueOnce(new Error('log write failed'));
            const { reportError } = await import('../../ui/lib/api.js');
            await expect(
                reportError(new Error('x'), 'ctx'),
            ).resolves.toBeUndefined();
        });

        it('passes Error.stack through', async () => {
            invokeMock.mockResolvedValueOnce(undefined);
            const err = new Error('boom');
            const { reportError } = await import('../../ui/lib/api.js');
            await reportError(err, 'ctx');
            expect(invokeMock).toHaveBeenCalledWith('log_frontend_error', {
                message: 'boom',
                stack: err.stack,
                context: 'ctx',
            });
        });

        it('handles null error gracefully', async () => {
            invokeMock.mockResolvedValueOnce(undefined);
            const { reportError } = await import('../../ui/lib/api.js');
            await reportError(null, 'ctx');
            expect(invokeMock).toHaveBeenCalledWith('log_frontend_error', {
                message: 'null',
                stack: null,
                context: 'ctx',
            });
        });
    });
});
