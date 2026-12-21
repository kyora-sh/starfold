//! Applies the unified diffs in `patches/` to the copy of libaom's source that is built.

use std::path::Path;

/// starfold's changes to libaom, in the order they are applied: these and nothing else.
pub const PATCHES: &[(&str, &str)] = &[
    (
        "0001-upstream-3ca3bea9a3-extend-intrabc-frame-borders-with-2-threads.patch",
        include_str!("patches/0001-upstream-3ca3bea9a3-extend-intrabc-frame-borders-with-2-threads.patch"),
    ),
    (
        "0002-scroll-hints.patch",
        include_str!("patches/0002-scroll-hints.patch"),
    ),
    (
        "0003-upstream-ffaff5c59b-store-the-intrabc-hash-table-in-flat-arrays.patch",
        include_str!("patches/0003-upstream-ffaff5c59b-store-the-intrabc-hash-table-in-flat-arrays.patch"),
    ),
    (
        "0004-upstream-6343c41604-build-one-intrabc-hash-table-per-tile-in-parallel.patch",
        include_str!("patches/0004-upstream-6343c41604-build-one-intrabc-hash-table-per-tile-in-parallel.patch"),
    ),
    (
        "0005-upstream-19ad10ac60-pad-the-rows-of-the-intrabc-frame-hash-buffers.patch",
        include_str!("patches/0005-upstream-19ad10ac60-pad-the-rows-of-the-intrabc-frame-hash-buffers.patch"),
    ),
    (
        "0006-upstream-e025e24ca1-share-intrabc-hash-tables-between-tiles.patch",
        include_str!("patches/0006-upstream-e025e24ca1-share-intrabc-hash-tables-between-tiles.patch"),
    ),
    (
        "0007-upstream-f469a9e23e-add-crc-kernels-for-the-intrabc-hash-passes.patch",
        include_str!("patches/0007-upstream-f469a9e23e-add-crc-kernels-for-the-intrabc-hash-passes.patch"),
    ),
    (
        "0008-upstream-05acd5cd25-hash-intrabc-blocks-up-to-8x8-in-one-pass.patch",
        include_str!("patches/0008-upstream-05acd5cd25-hash-intrabc-blocks-up-to-8x8-in-one-pass.patch"),
    ),
    (
        "0009-upstream-b25cd10360-make-intrabc-hashes-independent-of-byte-order.patch",
        include_str!("patches/0009-upstream-b25cd10360-make-intrabc-hashes-independent-of-byte-order.patch"),
    ),
    (
        "0010-upstream-b854870a0a-reset-the-tx-type-map-when-intrabc-wins.patch",
        include_str!("patches/0010-upstream-b854870a0a-reset-the-tx-type-map-when-intrabc-wins.patch"),
    ),
];

/// Applies `diff` to the files under `root`. Every context and removed line must be in the file
/// at the line the hunk names; there is no fuzz.
pub fn apply(root: &Path, diff: &str) -> Result<(), String> {
    let mut lines = diff.lines().peekable();
    let mut files = 0;
    while let Some(line) = lines.next() {
        if !line.starts_with("--- a/") {
            if ["--- ", "+++ ", "@@ "].iter().any(|h| line.starts_with(h)) {
                return Err(format!("{line:?} belongs to no file of libaom's"));
            }
            continue;
        }
        let name = lines
            .next()
            .and_then(|l| l.strip_prefix("+++ b/"))
            .ok_or("a file header without its +++ line")?;
        let path = root.join(name);
        let old = std::fs::read_to_string(&path).map_err(|e| format!("{name}: {e}"))?;
        let old: Vec<&str> = old.lines().collect();
        let mut new: Vec<&str> = Vec::with_capacity(old.len());
        let (mut at, mut hunks) = (0, 0);
        while let Some(header) = lines.next_if(|l| l.starts_with("@@ ")) {
            let (start, mut removed, mut added) =
                hunk(header).ok_or_else(|| format!("{name}: bad hunk header {header:?}"))?;
            let skipped = old
                .get(at..start)
                .ok_or_else(|| format!("{name}: {header:?} is out of place"))?;
            new.extend(skipped);
            at = start;
            while removed > 0 || added > 0 {
                let line = lines
                    .next()
                    .ok_or_else(|| format!("{name}: the patch ends inside {header:?}"))?;
                // An editor may have stripped an empty context line's space.
                let (kind, text) = line.split_at_checked(1).unwrap_or((" ", ""));
                let (takes, puts) = match kind {
                    " " => (1, 1),
                    "-" => (1, 0),
                    "+" => (0, 1),
                    _ => return Err(format!("{name}: bad line {line:?} in {header:?}")),
                };
                if removed < takes || added < puts {
                    return Err(format!("{name}: {header:?} has the wrong line counts"));
                }
                if takes == 1 && old.get(at) != Some(&text) {
                    return Err(format!("{name}:{}: expected {text:?}", at + 1));
                }
                if puts == 1 {
                    new.push(text);
                }
                at += takes;
                removed -= takes;
                added -= puts;
            }
            if let Some(line) = lines.peek() {
                if !line.starts_with("@@ ") && !line.starts_with("--- a/") {
                    return Err(format!("{name}: {line:?} follows the end of {header:?}"));
                }
            }
            hunks += 1;
        }
        if hunks == 0 {
            return Err(format!("{name}: no hunks"));
        }
        new.extend(&old[at..]);
        // The copy keeps the source's permissions, which may be read-only.
        std::fs::remove_file(&path)
            .and_then(|()| std::fs::write(&path, new.join("\n") + "\n"))
            .map_err(|e| format!("{name}: {e}"))?;
        files += 1;
    }
    if files == 0 {
        return Err("it names no file".into());
    }
    Ok(())
}

/// `@@ -start,removed +start,added @@` as (lines before the hunk, removed, added). A hunk without
/// old lines is refused: its start would be the line before it, and nothing would check its place.
fn hunk(header: &str) -> Option<(usize, usize, usize)> {
    let mut parts = header.split(' ').skip(1);
    let (start, removed) = parts.next()?.strip_prefix('-')?.split_once(',')?;
    let (_, added) = parts.next()?.strip_prefix('+')?.split_once(',')?;
    let start = start.parse::<usize>().ok()?.checked_sub(1)?;
    let removed = removed.parse().ok().filter(|&n| n > 0)?;
    Some((start, removed, added.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str =
        "why\n\n--- a/f.c\n+++ b/f.c\n@@ -2,3 +2,4 @@\n two\n-three\n+3\n+3.5\n four\n";

    fn on(name: &str, text: &str, diff: &str) -> (Result<(), String>, String) {
        let dir = std::env::temp_dir().join(format!("aom-patch-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.c"), text).unwrap();
        let r = apply(&dir, diff);
        let after = std::fs::read_to_string(dir.join("f.c")).unwrap();
        std::fs::remove_file(dir.join("f.c")).unwrap();
        std::fs::remove_dir(dir).unwrap();
        (r, after)
    }

    #[test]
    fn applies_at_the_line_named_only() {
        let (r, after) = on("fits", "one\ntwo\nthree\nfour\nfive\n", DIFF);
        r.unwrap();
        assert_eq!(after, "one\ntwo\n3\n3.5\nfour\nfive\n");
        for (name, text) in [
            ("shifted", "zero\none\ntwo\nthree\nfour\n"),
            ("changed", "one\ntwo\nTHREE\nfour\n"),
            ("short", "one\ntwo\nthree\n"),
        ] {
            let (r, after) = on(name, text, DIFF);
            assert!(r.is_err(), "{name}");
            assert_eq!(after, text);
        }
    }

    #[test]
    fn refuses_a_truncated_miscounted_or_empty_patch() {
        let text = "one\ntwo\nthree\nfour\n";
        assert!(on("cut", text, DIFF.trim_end_matches(" four\n")).0.is_err());
        let (r, after) = on("low", text, &DIFF.replace("-2,3 +2,4", "-2,1 +2,1"));
        assert!(r.is_err());
        assert_eq!(after, text);
        assert!(on("empty", text, "why\n").0.is_err());
    }

    #[test]
    fn refuses_new_files_and_hunks_without_old_lines() {
        let text = "one\ntwo\nthree\nfour\n";
        let new = "--- /dev/null\n+++ b/g.c\n@@ -0,0 +1,1 @@\n+one\n";
        let bare = "--- a/f.c\n+++ b/f.c\n@@ -2,0 +3,1 @@\n+2.5\n";
        for (name, diff) in [
            ("new", format!("{new}{DIFF}")),
            ("bare", bare.into()),
            ("stray", format!("@@ -1,1 +1,1 @@\n{DIFF}")),
        ] {
            let (r, after) = on(name, text, &diff);
            assert!(r.is_err(), "{name}");
            assert_eq!(after, text);
        }
    }

    #[test]
    fn every_patch_file_is_listed() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("patches");
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        assert_eq!(files, PATCHES.iter().map(|p| p.0).collect::<Vec<_>>());
    }
}
