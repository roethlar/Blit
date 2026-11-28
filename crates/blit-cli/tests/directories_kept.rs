//! TREE_FIDELITY slice 4 (D10's corner, `tf-4c`): a directory the source has
//! and does not carry — one the filter left nothing of — keeps its
//! counterpart under `mirror`, with the real binaries on each of the four
//! routes. It is not made (D4), not counted, says nothing; what is in the
//! destination's directory is judged by the scope as ever.
//!
//! Before, `mirror --exclude '*.tmp'` with `src/x/a.tmp` and an empty
//! `dst/x/` removed `dst/x`, though the source has a directory at `x`.

mod common;
mod rig;

use std::fs;

use rig::{entries_below, Rig, ROUTES};

/// D10: a destination directory is removed only when the source has nothing
/// at its path. Under an exclude and under an include, a directory of the
/// source's that the filter leaves nothing of keeps its counterpart — under
/// either delete scope — and what is in that counterpart the scope covers
/// and the source lacks goes; a directory the source has nothing at goes.
#[test]
fn a_directory_the_filter_leaves_nothing_of_keeps_its_counterpart_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        for (at, scope) in [&[][..], &["--delete-scope", "all"][..]].iter().enumerate() {
            // An exclude: `x` holds only what it leaves out.
            let (src, dst, src_arg, dst_arg) = rig.case(&format!("excluded{at}"));
            fs::create_dir_all(src.join("x")).unwrap();
            fs::write(src.join("x/a.tmp"), b"t").unwrap();
            fs::create_dir_all(dst.join("x")).unwrap();
            fs::write(dst.join("x/other.txt"), b"goes").unwrap();
            fs::write(dst.join("x/b.tmp"), b"scope").unwrap();
            fs::create_dir_all(dst.join("gone")).unwrap();
            let mut extra = vec!["--json", "--exclude", "*.tmp"];
            extra.extend_from_slice(scope);
            let output = rig.run("mirror", &extra, &src_arg, &dst_arg);
            let what = format!("scope {scope:?}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(0), "{what}");
            let summary = rig.json(&output);
            assert_eq!(summary["not_carried"]["total"], 0, "not counted: {what}");
            assert_eq!(summary["directories_made"], 0, "not made: {what}");
            let expected: &[&str] = if scope.is_empty() {
                // Out of a filtered mirror's scope, the excluded file stays.
                &["x/", "x/b.tmp"]
            } else {
                &["x/"]
            };
            assert_eq!(entries_below(&dst), expected, "{what}");

            // An include: `photos` holds only what it does not take.
            let (src, dst, src_arg, dst_arg) = rig.case(&format!("included{at}"));
            fs::create_dir_all(src.join("photos")).unwrap();
            fs::write(src.join("photos/notes.txt"), b"n").unwrap();
            fs::create_dir_all(dst.join("photos")).unwrap();
            fs::write(dst.join("photos/old.jpg"), b"goes").unwrap();
            let mut extra = vec!["--json", "--include", "*.jpg"];
            extra.extend_from_slice(scope);
            let output = rig.run("mirror", &extra, &src_arg, &dst_arg);
            let what = format!("scope {scope:?}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(0), "{what}");
            assert_eq!(rig.json(&output)["not_carried"]["total"], 0, "{what}");
            assert_eq!(entries_below(&dst), ["photos/"], "{what}");
        }
    }
}
