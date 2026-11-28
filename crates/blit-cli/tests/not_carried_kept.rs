//! TREE_FIDELITY slice 4 (D9, D10): under `mirror`, what stands at the
//! destination at the name of an entry the source does not carry is not
//! deleted — under either delete scope, whatever it is, with everything in
//! it and every directory on the way to it — with the real binaries on each
//! of the four routes.
//!
//! Before, such a name was on no kept set: a directory standing where the
//! source has a FIFO was deleted with everything in it as extraneous.
#![cfg(unix)]

mod common;
mod rig;

use std::fs;

use rig::{entries_below, fifo, socket, Rig, EXIT_PARTIAL_FAILURE, ROUTES};

/// The two delete scopes, as a mirror is told them.
const SCOPES: [&[&str]; 2] = [&[], &["--delete-scope", "all"]];

/// Say that a guard's case was NOT run, and why — written to the process's
/// own stderr in one write, past the test harness's capture of `eprintln!`
/// (which shows a passing test's words to no one), so that the gate reading
/// a run's output sees it.
fn not_run(guard: &str, route: rig::Route, case: &str, why: &str) {
    use std::io::Write as _;
    let notice = format!("{guard} {route:?}: the {case} was NOT run — {why}\n");
    let _ = std::io::stderr().write_all(notice.as_bytes());
}

/// AC-7 (D9, D10): a FIFO, a socket, a link, a directory holding only a FIFO
/// and an excluded FIFO in the source; at the destination, at their names, a
/// directory with files in it, a link, a directory with files in it, that
/// directory with what stands at its FIFO's name and one entry more, and an
/// excluded name's counterpart — and an entry only the destination has. A
/// mirror keeps what stands at each name not carried, and every directory on
/// the way to it, under either scope; removes what is in a kept directory
/// that the source lacks, and the unrelated entry; keeps the excluded
/// name's counterpart or removes it as its scope says; and exits 2. (Slice 5:
/// the link is carried, and the directory at its name keeps it out — that
/// entry fails, and what stands there is kept, as D7 says.)
#[test]
fn what_stands_at_a_name_not_carried_is_kept_under_either_scope_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        for (at, scope) in SCOPES.iter().enumerate() {
            let (src, dst, src_arg, dst_arg) = rig.case(&format!("scope{at}"));
            fs::write(src.join("a.txt"), b"a").unwrap();
            fifo(&src.join("pipe"));
            fifo(&src.join("pipe2"));
            socket(&src.join("sock"));
            std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
            fs::create_dir_all(src.join("only")).unwrap();
            fifo(&src.join("only/p"));
            fifo(&src.join("skip.p"));

            fs::create_dir_all(dst.join("pipe/deep")).unwrap();
            fs::write(dst.join("pipe/deep/f"), b"kept").unwrap();
            std::os::unix::fs::symlink("nowhere", dst.join("pipe2")).unwrap();
            fs::write(dst.join("sock"), b"kept").unwrap();
            fs::create_dir_all(dst.join("link")).unwrap();
            fs::write(dst.join("link/f"), b"kept").unwrap();
            fs::create_dir_all(dst.join("only/p")).unwrap();
            fs::write(dst.join("only/p/f"), b"kept").unwrap();
            fs::write(dst.join("only/extra.txt"), b"goes").unwrap();
            fs::create_dir_all(dst.join("skip.p")).unwrap();
            fs::write(dst.join("skip.p/f"), b"scope").unwrap();
            fs::write(dst.join("unrelated.txt"), b"goes").unwrap();

            let mut extra = vec!["--json", "--exclude", "skip.*"];
            extra.extend_from_slice(scope);
            let output = rig.run("mirror", &extra, &src_arg, &dst_arg);
            let what = format!("scope {scope:?}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
            // TREE_FIDELITY slice 5: the link is carried — a directory stands
            // at its name, so that entry fails, said as a link's, and what
            // stands there is kept (D7); it is no longer one not carried.
            let summary = rig.json(&output);
            assert_eq!(summary["not_carried"]["total"], 4, "{what}");
            assert_eq!(summary["files_failed"], 1, "{what}");
            assert_eq!(summary["failures"][0]["relative_path"], "link", "{what}");
            assert_eq!(summary["failures"][0]["link"], true, "{what}");
            let mut expected = vec![
                "a.txt",
                "link/",
                "link/f",
                "only/",
                "only/p/",
                "only/p/f",
                "pipe/",
                "pipe/deep/",
                "pipe/deep/f",
                "pipe2",
                "sock",
            ];
            if scope.is_empty() {
                // Out of a filtered mirror's scope: kept.
                expected.extend(["skip.p/", "skip.p/f"]);
                expected.sort();
            }
            assert_eq!(entries_below(&dst), expected, "{what}");
            assert!(
                fs::symlink_metadata(dst.join("pipe2"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link standing at a FIFO's name is itself: {what}"
            );
        }
    }
}

/// AC-7, bounded: ten thousand names not carried, every counterpart at the
/// destination kept, under either scope, on every route — names long enough
/// that together they cannot ride one frame of the bound, so they ride
/// several (the frame count itself is guarded where frames are seen,
/// `transfer_session`'s `the_names_not_carried_ride_bounded_frames_every_one`).
#[test]
fn ten_thousand_names_not_carried_keep_every_counterpart_and_ride_several_frames() {
    const HOW_MANY: usize = 10_000;
    let name = |at: usize| format!("{at:05}-{}", "n".repeat(120));
    let named_bytes: usize = (0..HOW_MANY).map(|at| name(at).len() + 2).sum();
    assert!(
        named_bytes > blit_core::not_carried::MAX_NOT_CARRIED_FRAME_BYTES,
        "the names cross a frame's bound: {named_bytes}"
    );
    for route in ROUTES {
        let rig = Rig::new(route);
        for (at, scope) in SCOPES.iter().enumerate() {
            let (src, dst, src_arg, dst_arg) = rig.case(&format!("many{at}"));
            fs::create_dir_all(src.join("p")).unwrap();
            fs::create_dir_all(dst.join("p")).unwrap();
            for at in 0..HOW_MANY {
                fifo(&src.join("p").join(name(at)));
                fs::write(dst.join("p").join(name(at)), b"kept").unwrap();
            }
            fs::write(dst.join("p/unrelated"), b"goes").unwrap();
            let mut extra = vec!["--json"];
            extra.extend_from_slice(scope);
            let output = rig.run("mirror", &extra, &src_arg, &dst_arg);
            let what = format!("scope {scope:?}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
            assert_eq!(
                rig.json(&output)["not_carried"]["total"],
                HOW_MANY as u64,
                "{what}"
            );
            let kept = fs::read_dir(dst.join("p")).unwrap().count();
            assert_eq!(kept, HOW_MANY, "every counterpart kept: {what}");
            assert!(!dst.join("p/unrelated").exists(), "{what}");
        }
    }
}

/// D10, the destination's own spelling: on a destination that folds case
/// (APFS, NTFS; on Linux a casefold mount, `scripts/linux/fold-run.sh`), the
/// counterpart of a source's FIFO `Fifo` may be stored `fifo` — it is that
/// name's, and kept. Where case is kept, `fifo` is another name and goes.
/// Asked of the disk, never assumed; the folding case is said when it was
/// not run.
#[test]
fn a_name_not_carried_keeps_the_destinations_own_spelling_where_case_folds() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("folded");
        fs::write(dst.join("PROBE"), b"").unwrap();
        let folds = dst.join("probe").exists();
        fs::remove_file(dst.join("PROBE")).unwrap();
        if !folds {
            not_run(
                "a_name_not_carried_keeps_the_destinations_own_spelling_where_case_folds",
                route,
                "folding case",
                "the destination keeps case (run it under scripts/linux/fold-run.sh)",
            );
        }
        fifo(&src.join("Fifo"));
        fs::create_dir_all(dst.join("fifo")).unwrap();
        fs::write(dst.join("fifo/kept"), b"kept").unwrap();
        let output = rig.run("mirror", &[], &src_arg, &dst_arg);
        let what = format!("folds {folds}: {}", rig.said(&output));
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        if folds {
            assert_eq!(
                fs::read(dst.join("fifo/kept")).unwrap(),
                b"kept",
                "the destination's own spelling is the name's: {what}"
            );
        } else {
            assert!(!dst.join("fifo").exists(), "another name: {what}");
        }
    }
}

/// D10, a name that is not text: it travels by its bytes, and what stands at
/// it is kept. Where a name cannot be other than text (macOS, Windows), or
/// the destination's filesystem takes no such name, there is no such case.
#[cfg(target_os = "linux")]
#[test]
fn a_name_not_carried_that_is_not_text_keeps_what_stands_at_it() {
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::OsStr::from_bytes(b"p\xff");
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("raw");
        if fs::create_dir_all(dst.join(name)).is_err() {
            not_run(
                "a_name_not_carried_that_is_not_text_keeps_what_stands_at_it",
                route,
                "case of a name that is not text",
                "the destination's filesystem takes no name that is not text",
            );
            continue;
        }
        fifo(&src.join(name));
        fs::write(dst.join(name).join("kept"), b"kept").unwrap();
        let output = rig.run("mirror", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(
            fs::read(dst.join(name).join("kept")).unwrap(),
            b"kept",
            "{what}"
        );
        let summary = rig.json(&output);
        assert_eq!(
            summary["not_carried"]["entries"][0]["bytes"],
            serde_json::json!([b'p', 0xff]),
            "{what}"
        );
    }
}

/// A mirror whose source's walk meets nothing it does not carry keeps
/// deleting as it did: an entry only the destination has goes, exit 0 —
/// and so does a destination entry at a name the source does not have at
/// all (`pipe` here, where the source's FIFO is `pipe.p`).
#[test]
fn a_name_the_source_does_not_have_is_no_protection() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("unrelated");
        fs::write(src.join("a.txt"), b"a").unwrap();
        fifo(&src.join("pipe.p"));
        fs::create_dir_all(dst.join("pipe")).unwrap();
        fs::write(dst.join("pipe/f"), b"goes").unwrap();
        let output = rig.run("mirror", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(entries_below(&dst), ["a.txt"], "{what}");
    }
}
