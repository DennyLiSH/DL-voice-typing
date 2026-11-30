//! Shared scrape contract for source-scraping guard tests (ratchets and
//! cross-file contracts). Every guard that reads Rust source text goes
//! through these four decisions instead of re-deciding them:
//! - WHICH files: `rs_sources` — every `.rs` under `src/`, anchored at
//!   the manifest dir, sorted, fail-loud on any read error;
//! - WHAT counts as production: `production_region` — everything before
//!   the file's test module (NOT before the first `#[cfg(test)]`
//!   attribute: an inline `#[cfg(test)] { .. }` block in a production
//!   function used to cut the scan window short);
//! - WHAT is code: `strip_line_comments` — whole-line `//` comments go,
//!   indentation stays;
//! - WHERE an anchor is: `unique_offset` — exactly one hit in the
//!   scanned region, otherwise the guard is measuring air.
//!
//! Self-scrape note: a test that `include_str!`s its own file must
//! search `strip_line_comments(production_region(..))`, never the raw
//! text (the test module's own const definitions would match).

use std::path::{Path, PathBuf};

/// (manifest-relative path with `/` separators, contents) for every
/// `.rs` file under `src/`.
pub(crate) fn rs_sources() -> Vec<(String, String)> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.join("src");
    let mut out = Vec::new();
    walk(&root, &manifest, &mut out);
    assert!(
        out.len() >= 50,
        "scrape: suspiciously few .rs sources under {} ({})",
        root.display(),
        out.len()
    );
    out
}

fn walk(dir: &Path, manifest: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("scrape: read_dir {} failed: {e}", dir.display()))
        .map(|e| {
            e.unwrap_or_else(|e| panic!("scrape: dir entry failed: {e}"))
                .path()
        })
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            walk(&path, manifest, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("scrape: read {} failed: {e}", path.display()));
            let rel = path
                .strip_prefix(manifest)
                .unwrap_or_else(|_| panic!("scrape: {} outside manifest", path.display()))
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, src));
        }
    }
}

/// The production part of a Rust source file: everything before its test
/// module (`#[cfg(test)]` on its own line directly followed by
/// `mod <name> {`). Inline `#[cfg(test)] { .. }` blocks and test-only
/// items declared ABOVE the test module stay inside the scanned region on
/// purpose — they are not release code, but scanning them can only make
/// a guard stricter. A file without a test module is production in full.
pub(crate) fn production_region(src: &str) -> &str {
    match src.find("#[cfg(test)]\nmod ") {
        Some(idx) => &src[..idx],
        None => src,
    }
}

/// Drop whole-line `//` comments. Leading whitespace is PRESERVED on the
/// surviving lines — a multi-line anchor such as
/// `manage_pipeline_state(\n                app.handle(),` depends on it.
pub(crate) fn strip_line_comments(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Offset of `needle` in `hay`, which must occur EXACTLY once.
pub(crate) fn unique_offset(hay: &str, needle: &str) -> usize {
    let count = hay.matches(needle).count();
    assert_eq!(
        count, 1,
        "scrape: anchor {needle:?} must occur exactly once in the scanned region, found {count}"
    );
    hay.find(needle).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_region_cuts_at_the_test_module_not_at_an_inline_test_block() {
        let src = "fn a() {}\n#[cfg(test)]\n{\n}\nfn b() {}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
        assert_eq!(
            production_region(src),
            "fn a() {}\n#[cfg(test)]\n{\n}\nfn b() {}\n"
        );
        assert_eq!(production_region("fn only() {}"), "fn only() {}");
    }

    #[test]
    fn strip_line_comments_drops_comments_but_keeps_indentation() {
        let src =
            "// comment\nfn f() {\n    call(\n        arg,\n    );\n    // trailing note\n}\n";
        let stripped = strip_line_comments(src);
        assert!(!stripped.contains("comment"));
        assert!(!stripped.contains("trailing note"));
        assert!(stripped.contains("call(\n        arg,"));
    }

    #[test]
    fn unique_offset_rejects_zero_and_multiple_hits() {
        assert_eq!(unique_offset("ab", "a"), 0);
        assert!(std::panic::catch_unwind(|| unique_offset("ab", "z")).is_err());
        assert!(std::panic::catch_unwind(|| unique_offset("aa", "a")).is_err());
    }

    #[test]
    fn rs_sources_covers_the_source_tree_in_sorted_order() {
        let sources = rs_sources();
        assert!(sources.iter().any(|(p, _)| p == "src/lib.rs"));
        assert!(sources.windows(2).all(|w| w[0].0 < w[1].0));
    }
}
