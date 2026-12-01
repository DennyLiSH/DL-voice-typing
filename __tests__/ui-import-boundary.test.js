import { readdirSync, readFileSync, statSync } from 'node:fs';
import { extname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';

const UI_DIR = fileURLToPath(new URL('../ui/', import.meta.url));

function listJsFiles(dir) {
    const out = [];
    for (const name of readdirSync(dir)) {
        const full = join(dir, name);
        if (statSync(full).isDirectory()) out.push(...listJsFiles(full));
        else if (extname(name) === '.js') out.push(full);
    }
    return out;
}

describe('ui/ import boundary contract', () => {
    it('no ui/*.js imports a path that escapes ui/', () => {
        const violations = [];
        const re = /\bfrom\s+['"](\.\.[\\/]|\/)/g;
        for (const file of listJsFiles(UI_DIR)) {
            const src = readFileSync(file, 'utf8');
            for (const m of src.matchAll(re))
                violations.push(`${file}: ${m[0]}`);
        }
        expect(violations).toEqual([]);
    });

    it('no ui/*.js destructures window.__TAURI__ at module load', () => {
        // A module-level destructure (`const { invoke } = window.__TAURI__.core`)
        // evaluates while the module is being imported: if the global is
        // missing or half-injected, the TypeError kills every importer and
        // the stack trace points at a file none of them mentioned. The
        // call-time guarded form (`window.__TAURI__?.core?.invoke`) is the
        // only acceptable shape — it degrades one call, not the module.
        const violations = [];
        const re = /const\s*\{[^}]*\}\s*=\s*window\.__TAURI__/g;
        const files = listJsFiles(UI_DIR);
        // Check-face: an empty file list would make the zero-violation
        // assertion vacuously true (a moved UI_DIR would silently pass).
        expect(files.length).toBeGreaterThan(0);
        for (const file of files) {
            const src = readFileSync(file, 'utf8');
            for (const m of src.matchAll(re))
                violations.push(`${file}: ${m[0]}`);
        }
        expect(violations).toEqual([]);
    });
});
