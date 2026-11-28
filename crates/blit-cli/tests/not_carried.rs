//! TREE_FIDELITY slice 4 (D9): what a transfer does not carry is counted by
//! its kind, said, and makes the exit status 2 — with the real binaries on
//! each of the four routes: local, a push to a daemon, a pull from one, and
//! daemon to daemon.
//!
//! Before, everything the source's walk met that is no file and no
//! directory — a link (until links are carried), a FIFO, a socket, a device
//! — was passed over in silence, exit 0.
#![cfg(unix)]

mod common;
mod rig;

use std::fs;
use std::path::Path;

use rig::{entries_below, fifo, socket, Rig, EXIT_PARTIAL_FAILURE, ROUTES};

/// A source holding a file, a FIFO, a socket, a link, and a directory that
/// holds only a FIFO.
fn tree(src: &Path) {
    fs::write(src.join("kept.txt"), b"kept").unwrap();
    fifo(&src.join("pipe"));
    socket(&src.join("sock"));
    std::os::unix::fs::symlink("kept.txt", src.join("link")).unwrap();
    fs::create_dir_all(src.join("only")).unwrap();
    fifo(&src.join("only/p"));
}

/// The names a `--json` summary's `not_carried` gives, with their kinds,
/// sorted.
fn named(summary: &serde_json::Value) -> Vec<(String, String)> {
    let mut named: Vec<(String, String)> = summary["not_carried"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("a not_carried list: {summary}"))
        .iter()
        .map(|entry| {
            (
                entry["relative_path"].as_str().unwrap().to_string(),
                entry["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    named.sort();
    named
}

/// AC-7 (D9): a FIFO, a socket, a link and a FIFO in a directory of its own
/// are not carried — counted by kind in `--json`, said in one line, each
/// named with `-v`, exit 2 — and everything else is copied; the directory
/// holding only what is not carried is not made (D4). The run's record and
/// the destination daemon's keep the counts, and the destination's log of
/// the run names each, on every route.
#[test]
fn what_is_not_carried_is_counted_by_kind_said_and_exits_2_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("json");
        tree(&src);
        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(entries_below(&dst), ["kept.txt"], "{what}");
        assert_eq!(fs::read(dst.join("kept.txt")).unwrap(), b"kept");
        let summary = rig.json(&output);
        assert_eq!(summary["not_carried"]["total"], 4, "{what}");
        assert_eq!(summary["not_carried"]["by_kind"]["fifo"], 2, "{what}");
        assert_eq!(summary["not_carried"]["by_kind"]["socket"], 1, "{what}");
        assert_eq!(summary["not_carried"]["by_kind"]["link"], 1, "{what}");
        assert_eq!(summary["not_carried"]["truncated"], false, "{what}");
        assert_eq!(
            named(&summary),
            [
                ("link".to_string(), "link".to_string()),
                ("only/p".to_string(), "fifo".to_string()),
                ("pipe".to_string(), "fifo".to_string()),
                ("sock".to_string(), "socket".to_string()),
            ],
            "{what}"
        );
        assert_eq!(summary["files_failed"], 0, "nothing failed: {what}");

        // The run's own record keeps the counts, as does the destination
        // daemon's.
        let record = rig.local_records().remove(0);
        assert_eq!(
            record["not_carried"]["fifo"], 2,
            "the run's record: {record}"
        );
        assert_eq!(
            record["not_carried"]["socket"], 1,
            "the run's record: {record}"
        );
        assert_eq!(
            record["not_carried"]["link"], 1,
            "the run's record: {record}"
        );
        let run_id = record["run_id"].as_str().unwrap().to_string();
        if let Some(host) = rig.destination_daemon() {
            let records = rig.daemon_records(&host);
            assert!(
                records.iter().any(|job| job["not_carried"]["total"] == 4
                    && job["not_carried"]["by_kind"]["fifo"] == 2),
                "the daemon's record: {records:?}"
            );
        }
        // `blit jobs` says them, of this machine's run and of the daemon's.
        let listed = rig.blit(&["jobs", "list"]);
        let listed = String::from_utf8_lossy(&listed.stdout).to_string();
        assert!(
            listed.contains("0 failed, not carried: 4 (1 link, 2 FIFO, 1 socket))"),
            "{route:?}: {listed}"
        );
        if let Some(host) = rig.destination_daemon() {
            let listed = rig.blit(&["jobs", "list", &host]);
            let listed = String::from_utf8_lossy(&listed.stdout).to_string();
            assert!(
                listed.contains("ok; not carried: 4 (1 link, 2 FIFO, 1 socket)"),
                "{route:?}: {listed}"
            );
        }
        // And the destination's log of the run names each.
        let logged = rig.destination_log(&run_id);
        for line in [
            "not carried  pipe (FIFO)",
            "not carried  sock (socket)",
            "not carried  link (link)",
            "not carried  only/p (FIFO)",
        ] {
            assert!(logged.contains(line), "{route:?}: {line} in\n{logged}");
        }

        // In words: one line, and each named with `-v`.
        let (src, _, src_arg, dst_arg) = rig.case("text");
        tree(&src);
        let output = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            said.contains("Not carried: 4 (1 link, 2 FIFO, 1 socket)"),
            "{what}"
        );
        assert!(
            !said.contains("  pipe (FIFO)"),
            "named only with -v: {what}"
        );
        let (src, _, src_arg, dst_arg) = rig.case("verbose");
        tree(&src);
        let output = rig.run("copy", &["-v"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let said = String::from_utf8_lossy(&output.stdout);
        for line in [
            "Not carried: 4 (1 link, 2 FIFO, 1 socket)",
            "\n  pipe (FIFO)",
            "\n  sock (socket)",
            "\n  link (link)",
            "\n  only/p (FIFO)",
        ] {
            assert!(said.contains(line), "{line:?}: {what}");
        }

        // A mirror says the same, and exits 2 too.
        let (src, _, src_arg, dst_arg) = rig.case("mirrored");
        tree(&src);
        let output = rig.run("mirror", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(rig.json(&output)["not_carried"]["total"], 4, "{what}");

        // A tree of files and directories alone exits 0, and says nothing
        // of it.
        let (src, _, src_arg, dst_arg) = rig.case("plain");
        fs::create_dir_all(src.join("d")).unwrap();
        fs::write(src.join("d/f"), b"f").unwrap();
        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(rig.json(&output)["not_carried"]["total"], 0, "{what}");
    }
}

/// D4: a link or a special file is taken by its name as a file is — an
/// exclude leaves it out, and it is neither counted nor said; sizes and
/// ages take none of them.
#[test]
fn what_the_run_does_not_select_by_name_is_not_counted_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, _, src_arg, dst_arg) = rig.case("filtered");
        fs::write(src.join("big.txt"), vec![b'x'; 4096]).unwrap();
        fifo(&src.join("skip.p"));
        fifo(&src.join("taken.p"));
        let output = rig.run(
            "copy",
            &["--json", "--exclude", "skip.*", "--min-size", "1K"],
            &src_arg,
            &dst_arg,
        );
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["not_carried"]["total"], 1, "{what}");
        assert_eq!(
            named(&summary),
            [("taken.p".to_string(), "fifo".to_string())],
            "{what}"
        );
        // Excluded too: nothing not carried is left, exit 0.
        let output = rig.run("copy", &["--json", "--exclude", "*.p"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(rig.json(&output)["not_carried"]["total"], 0, "{what}");
    }
}

/// D3, D9: a source that holds only what is not carried is not an empty
/// source — it is said what it holds, exit 2 — on every route.
#[test]
fn a_source_of_only_what_is_not_carried_is_not_empty() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, _, src_arg, dst_arg) = rig.case("only");
        fifo(&src.join("pipe"));
        let output = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(!said.contains("Source is empty"), "{what}");
        assert!(said.contains("Not carried: 1 (1 FIFO)"), "{what}");
    }
}

/// D9: a dry run says what a run would — the same counts, the same exit —
/// and makes nothing.
#[test]
fn a_dry_run_says_the_same_and_makes_nothing() {
    let rig = Rig::new(rig::Route::Local);
    let (src, dst, src_arg, dst_arg) = rig.case("dry");
    tree(&src);
    for verb in ["copy", "mirror"] {
        let output = rig.run(verb, &["--json", "--dry-run"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["not_carried"]["total"], 4, "{what}");
        assert_eq!(summary["not_carried"]["by_kind"]["fifo"], 2, "{what}");
        assert!(entries_below(&dst).is_empty(), "nothing made: {what}");
    }
}

/// D9, bounded: ten thousand entries not carried are counted exactly; the
/// summary names a sample and says it was cut, `-v` says how many more and
/// where every one is named — and the destination's log names every one.
#[test]
fn ten_thousand_not_carried_are_counted_exactly_and_logged_every_one() {
    const HOW_MANY: usize = 10_000;
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, _, src_arg, dst_arg) = rig.case("many");
        fs::create_dir_all(src.join("pipes")).unwrap();
        for at in 0..HOW_MANY {
            fifo(&src.join(format!("pipes/{at:05}")));
        }
        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["not_carried"]["total"], HOW_MANY as u64, "{what}");
        assert_eq!(summary["not_carried"]["truncated"], true, "{what}");
        let sampled = summary["not_carried"]["entries"].as_array().unwrap().len();
        assert!(sampled > 0 && sampled < HOW_MANY, "{sampled}: {what}");

        let record = rig.local_records().remove(0);
        let run_id = record["run_id"].as_str().unwrap().to_string();
        let logged = rig.destination_log(&run_id);
        assert_eq!(
            logged.matches("not carried  pipes/").count(),
            HOW_MANY,
            "{route:?}: every one in the log"
        );

        let output = rig.run("copy", &["-v"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            said.contains(&format!(
                "… and {} more — `blit jobs log",
                HOW_MANY - sampled
            )),
            "{what}"
        );
    }
}

/// D9, `move` keeps its own rule and status: what it leaves at the source —
/// a FIFO it does not carry among it — is named and the exit status is 1;
/// the file it carried is moved.
#[test]
fn a_move_keeps_its_own_status_for_what_it_leaves() {
    for route in [rig::Route::Local, rig::Route::Push] {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("moved");
        fs::write(src.join("a.txt"), b"a").unwrap();
        fifo(&src.join("p"));
        let output = rig.run("move", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(1), "{what}");
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"a", "{what}");
        assert!(!src.join("a.txt").exists(), "{what}");
        assert!(
            fs::symlink_metadata(src.join("p")).is_ok(),
            "the FIFO stays at the source: {what}"
        );
    }
}
