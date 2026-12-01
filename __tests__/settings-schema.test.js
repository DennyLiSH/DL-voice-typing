/**
 * Contract test: the settings field list has ONE authority —
 * ui/lib/settings-schema.js :: SETTINGS_FIELDS. settings-form.js's
 * DOM_DEFS must wire exactly those keys (no missing wiring, no dead
 * wiring). Follows the text-scrape precedent of
 * undo-window-contract.test.js (settings-form.js touches DOM at module
 * load, so it cannot be imported in a pure test environment).
 */
import { describe, expect, it } from 'vitest';
import { MASKED_MARKER } from '../ui/lib/api-key-mask.js';
import {
    HOTKEY_SLOTS,
    hotkeySpecsOf,
    SETTINGS_FIELDS,
} from '../ui/lib/settings-schema.js';
import { blockOf, readSource } from './helpers.js';

const SETTINGS_HTML = readSource('ui/settings.html');

const SRC = readSource('ui/settings-form.js');

function scrapeDomDefsKeys() {
    const start = SRC.indexOf('const DOM_DEFS = {');
    expect(
        start,
        'DOM_DEFS block not found in settings-form.js',
    ).toBeGreaterThanOrEqual(0);
    const end = SRC.indexOf('};', start);
    const block = SRC.slice(start, end);
    // Two valid shapes per key: inline `{ ... }` (toggle / delegated
    // fields) and a factory call like `hotkeyField({ ... })` /
    // `valueField({ ... })` (hotkey slots and plain fields). Both must
    // register the key against SETTINGS_FIELDS — the scrape here is the
    // schema-wiring contract, not a structural equivalence check.
    const inline = [...block.matchAll(/^ {4}([a-z_0-9]+): \{$/gm)].map(
        (m) => m[1],
    );
    const factory = [
        ...block.matchAll(/^ {4}([a-z_0-9]+): (hotkeyField|valueField)\(\{$/gm),
    ].map((m) => m[1]);
    return [...inline, ...factory];
}

describe('settings field list single-source contract', () => {
    it('DOM_DEFS keys exactly match SETTINGS_FIELDS keys', () => {
        const domKeys = scrapeDomDefsKeys();
        const schemaKeys = SETTINGS_FIELDS.map((f) => f.key);
        expect([...new Set(domKeys)].sort()).toEqual(
            [...new Set(schemaKeys)].sort(),
        );
        expect(domKeys.length, 'no duplicate DOM_DEFS keys').toBe(
            new Set(domKeys).size,
        );
    });

    it('custom equal comparators follow the unchanged-predicate contract (reflexive)', async () => {
        // Locks the equal-slot POLARITY: equal(v, v) must be true ("unchanged").
        // A dirty-predicate pasted into the equal slot (the Iteration 1 review's
        // S4-M1 bug class) fails reflexivity for hotkey objects and fails the
        // masked-key identical case — either way this test goes red.
        const { isConfigDirty } = await import('../ui/lib/settings-utils.js');
        for (const { key, equal } of SETTINGS_FIELDS) {
            if (!equal) continue;
            expect(
                equal,
                `${key}.equal must be an unchanged predicate`,
            ).toBeTypeOf('function');
        }
        // Identical configs (including masked key + hotkey objects) are never dirty.
        const cfg = Object.fromEntries(
            SETTINGS_FIELDS.map((f) => [f.key, 'x']),
        );
        cfg.llm_api_key = MASKED_MARKER;
        cfg.hotkey = { ctrl: true, shift: false, alt: false, vk: 65 };
        cfg.record_only_hotkey = {
            ctrl: false,
            shift: false,
            alt: true,
            vk: 66,
        };
        expect(isConfigDirty(cfg, structuredClone(cfg))).toBe(false);
    });

    it('object-valued fields must carry a custom equal (reference-equality trap)', () => {
        // Shallow !== is always true on objects — a field whose value is an
        // object MUST NOT rely on the default comparator (hotkey specs hit
        // this trap before 2026-09-06). Known object fields today: the two
        // hotkey specs. If a NEW object-valued field is added without equal,
        // the field lists here must be updated — and this test reminds you.
        const objectFieldsWithEqual = ['hotkey', 'record_only_hotkey'];
        for (const key of objectFieldsWithEqual) {
            const entry = SETTINGS_FIELDS.find((f) => f.key === key);
            expect(entry, `${key} must exist in SETTINGS_FIELDS`).toBeDefined();
            expect(
                entry.equal,
                `${key} is object-valued and needs a custom equal`,
            ).toBeTypeOf('function');
        }
    });
});

describe('DOM_DEFS plain-field factory hazard-pin', () => {
    it('plain setting fields must go through the valueField factory', () => {
        // The DOM_DEFS block is taken with an EXPLICIT end marker: the
        // default '}' would stop at the first entry and scan only one of
        // the 17 fields (a check surface that is nearly empty — the guard
        // would then be green for the wrong reason).
        const block = blockOf(SRC, 'const DOM_DEFS = {', '\n};');

        // Check-surface non-empty assertion: every schema key must be
        // present as a 4-space-indented entry of the block. If the block
        // were not captured (or a key were renamed), the violation scan
        // below would vacuously find nothing.
        const entryRe = /^ {4}([a-z_0-9]+):/gm;
        const entryMatches = [...block.matchAll(entryRe)];
        const entries = entryMatches.map((m) => m[1]);
        for (const key of SETTINGS_FIELDS.map((f) => f.key)) {
            expect(
                entries,
                `DOM_DEFS block must contain key "${key}" (block capture broken?)`,
            ).toContain(key);
        }
        expect(entries.length).toBeGreaterThan(0);

        // Hazard-pin: a plain field written as a hand-written object
        // literal (`get: () => <el>.value`) is the drift this pin guards
        // against — it splits the field's wiring from its dirty listener
        // and makes "add a field" a two-place edit again.
        // llm_api_key is exempt by shape: its get is a channel call, not
        // an element read (and it keeps its own hand-written entry).
        const bareGetRe = /get:\s*\(\)\s*=>\s*[A-Za-z_$][\w$]*\.value/;
        const violations = [];
        for (let i = 0; i < entryMatches.length; i++) {
            const m = entryMatches[i];
            const end =
                i + 1 < entryMatches.length
                    ? entryMatches[i + 1].index
                    : block.length;
            if (bareGetRe.test(block.slice(m.index, end))) {
                violations.push(m[1]);
            }
        }
        expect(
            violations,
            'plain fields must use valueField({ ... }), not hand-written get/set literals',
        ).toEqual([]);
    });
});

describe('hotkey slot single source (HOTKEY_SLOTS)', () => {
    it('derives exactly 4 slots in canonical order with prefix/label/optional', () => {
        expect(HOTKEY_SLOTS.map((s) => s.key)).toEqual([
            'hotkey',
            'record_only_hotkey',
            'open_settings_hotkey',
            'open_transcribe_hotkey',
        ]);
        for (const s of HOTKEY_SLOTS) {
            expect(s.prefix).toBe(s.key.replaceAll('_', '-'));
            expect(typeof s.label).toBe('string');
            expect(s.label.length).toBeGreaterThan(0);
        }
    });

    it('settings-form.js derives its hotkey prefixes from HOTKEY_SLOTS', () => {
        // The prefix loops used to hardcode the four slot prefixes. A
        // fifth slot would have been known to the schema and the preview
        // path while these loops silently skipped it.
        const src = readSource('ui/settings-form.js');
        // A single prefix may still appear (the DOM_DEFS entry for the
        // primary slot, one-off preview calls) — what must not come back
        // is an ARRAY literal listing the slots.
        const literals = src.match(/\[[^\]]*\]/g) ?? [];
        for (const literal of literals) {
            const listed = HOTKEY_SLOTS.filter((s) =>
                literal.includes(`'${s.prefix}'`),
            );
            expect(
                listed.length,
                `settings-form.js must not list slot prefixes in an array literal: ${literal}`,
            ).toBeLessThan(2);
        }
        expect(src).toContain('for (const { prefix } of HOTKEY_SLOTS)');
    });

    it('optional set is exactly the two open-window slots', () => {
        expect(
            HOTKEY_SLOTS.filter((s) => s.optional).map((s) => s.key),
        ).toEqual(['open_settings_hotkey', 'open_transcribe_hotkey']);
    });

    it('hotkeySpecsOf builds the specs object in canonical key order', () => {
        const config = {
            hotkey: 1,
            record_only_hotkey: 2,
            open_settings_hotkey: null,
            open_transcribe_hotkey: 3,
        };
        expect(Object.keys(hotkeySpecsOf(config))).toEqual(
            HOTKEY_SLOTS.map((s) => s.key),
        );
        expect(hotkeySpecsOf(config).open_transcribe_hotkey).toBe(3);
    });

    it('every slot has its 7 DOM elements in settings.html', () => {
        for (const slot of HOTKEY_SLOTS) {
            const ids = [
                slot.prefix,
                `${slot.prefix}-ctrl`,
                `${slot.prefix}-shift`,
                `${slot.prefix}-alt`,
                `${slot.prefix}-preview`,
                `${slot.prefix}-warning`,
                `${slot.prefix}-conflict-warning`,
            ];
            for (const id of ids) {
                expect(
                    SETTINGS_HTML.includes(`id="${id}"`),
                    `settings.html must contain id="${id}" (slot ${slot.key})`,
                ).toBe(true);
            }
        }
    });
});
