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
        // (mend 1: as a run that did not succeed — what was not carried
        // its detail, its count beside the failed files'.)
        let listed = rig.blit(&["jobs", "list"]);
        let listed = String::from_utf8_lossy(&listed.stdout).to_string();
        assert!(
            listed.contains("failed: not carried: 4 (1 link, 2 FIFO, 1 socket) (")
                && listed.contains("0 failed, 4 not carried)"),
            "{route:?}: {listed}"
        );
        if let Some(host) = rig.destination_daemon() {
            let listed = rig.blit(&["jobs", "list", &host]);
            let listed = String::from_utf8_lossy(&listed.stdout).to_string();
            assert!(
                listed.contains("FAILED: not carried: 4 (1 link, 2 FIFO, 1 socket)"),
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

/// D9 (slice 4, mend 1): a run that left what its source held and it did not
/// carry is recorded as its exit status tells it — as a run whose file
/// failed is, what was not carried its detail, both said where both
/// happened — by this machine (`blit jobs list`, its `--json`), by the
/// destination daemon (`blit jobs list HOST`, the job's log), and of a dry
/// run; and its retry says what was left and that no retry carries it,
/// with the status of a retry with nothing to retry (0) — on every route.
#[test]
fn a_run_that_did_not_carry_everything_is_recorded_as_it_exits_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("left");
        fs::write(src.join("a.txt"), b"a").unwrap();
        fifo(&src.join("p"));
        let output = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let record = rig.local_records().remove(0);
        assert_eq!(record["outcome"], "failed", "{route:?}: {record}");
        assert_eq!(
            record["detail"], "not carried: 1 (1 FIFO)",
            "{route:?}: {record}"
        );
        let run_id = record["run_id"].as_str().unwrap().to_string();
        let listed = rig.blit(&["jobs", "list"]);
        let listed = String::from_utf8_lossy(&listed.stdout).to_string();
        let row = listed
            .lines()
            .find(|line| line.trim_start().starts_with(&run_id))
            .unwrap_or_else(|| panic!("{route:?}: no row for {run_id}:\n{listed}"));
        assert!(
            row.contains("  failed: not carried: 1 (1 FIFO) (1 copied")
                && row.ends_with(", 0 failed, 1 not carried)"),
            "{route:?}: {row}"
        );
        if let Some(host) = rig.destination_daemon() {
            let listed = rig.blit(&["jobs", "list", &host]);
            let listed = String::from_utf8_lossy(&listed.stdout).to_string();
            assert!(
                listed.contains("FAILED: not carried: 1 (1 FIFO)"),
                "{route:?}: {listed}"
            );
            assert!(!listed.contains(" ok"), "{route:?}: {listed}");
        }
        let logged = rig.destination_log(&run_id);
        assert!(
            logged.contains("end      failed: not carried: 1 (1 FIFO)"),
            "{route:?}: {logged}"
        );

        // Its retry: nothing failed to send again, and it says what was
        // left, and that no retry carries it.
        let retried = rig.blit(&["jobs", "retry", &run_id]);
        let what = rig.said(&retried);
        assert_eq!(retried.status.code(), Some(0), "{what}");
        assert!(
            String::from_utf8_lossy(&retried.stdout).contains(&format!(
                "Job {run_id} failed no files; not carried: 1 (1 FIFO) — a retry cannot carry \
                 them; nothing to retry."
            )),
            "{what}"
        );

        // A file that failed, and what was not carried: both said.
        fs::remove_file(dst.join("a.txt")).unwrap();
        fs::create_dir_all(dst.join("a.txt")).unwrap();
        let output = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let record = rig.local_records().remove(0);
        assert_eq!(record["outcome"], "failed", "{route:?}: {record}");
        assert_eq!(
            record["detail"], "1 file(s) failed; not carried: 1 (1 FIFO)",
            "{route:?}: {record}"
        );
        if let Some(host) = rig.destination_daemon() {
            let listed = rig.blit(&["jobs", "list", &host]);
            let listed = String::from_utf8_lossy(&listed.stdout).to_string();
            assert!(
                listed.contains("FAILED: 1 file(s) did not land; not carried: 1 (1 FIFO)"),
                "{route:?}: {listed}"
            );
        }

        // A dry run's record follows its exit status (a dry run is a local
        // copy's alone).
        if route == rig::Route::Local {
            let (src, _, src_arg, dst_arg) = rig.case("dry");
            fifo(&src.join("p"));
            let output = rig.run("copy", &["--dry-run"], &src_arg, &dst_arg);
            let what = rig.said(&output);
            assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
            let record = rig.local_records().remove(0);
            assert_eq!(record["outcome"], "failed", "{route:?}: {record}");
        }

        // And one that carried everything is ok, by every account.
        let (src, _, src_arg, dst_arg) = rig.case("whole");
        fs::write(src.join("a.txt"), b"a").unwrap();
        let output = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        let record = rig.local_records().remove(0);
        assert_eq!(record["outcome"], "ok", "{route:?}: {record}");
    }
}

/// D9 (slice 4, mend 1): a detached daemon-to-daemon job that left what its
/// source did not carry is watched to an end that did not succeed (exit 1,
/// as a job whose file failed), and this machine's record of the run,
/// settled from what its daemon says, tells it as its exit status would.
#[test]
fn a_detached_job_that_did_not_carry_everything_did_not_succeed() {
    let rig = Rig::new(rig::Route::DaemonToDaemon);
    let (src, _, src_arg, dst_arg) = rig.case("detached");
    fs::write(src.join("a.txt"), b"a").unwrap();
    fifo(&src.join("p"));
    let output = rig.blit(&["copy", "--detach", "--json", &src_arg, &dst_arg]);
    let what = rig.said(&output);
    assert!(output.status.success(), "{what}");
    let detached = rig.json(&output);
    let transfer_id = detached["transfer_id"].as_str().unwrap().to_string();
    let host = rig.destination_daemon().unwrap();
    let watched = rig.blit(&["jobs", "watch", &host, &transfer_id, "--timeout-secs", "30"]);
    let what = rig.said(&watched);
    assert_eq!(watched.status.code(), Some(1), "{what}");
    assert!(
        String::from_utf8_lossy(&watched.stderr).contains("FAILED: not carried: 1 (1 FIFO)"),
        "{what}"
    );
    let watched = rig.blit(&[
        "jobs",
        "watch",
        &host,
        &transfer_id,
        "--timeout-secs",
        "30",
        "--json",
    ]);
    assert_eq!(watched.status.code(), Some(1), "{}", rig.said(&watched));
    let started = std::time::Instant::now();
    let record = loop {
        let record = rig.local_records().remove(0);
        if record["outcome"] != "detached" || started.elapsed() > std::time::Duration::from_secs(60)
        {
            break record;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert_eq!(record["outcome"], "failed", "{record}");
    assert_eq!(record["detail"], "not carried: 1 (1 FIFO)", "{record}");
}

/// D9 (slice 4, mend 1), LIST_JOBS rule 5: a name a list asks for that is
/// there and not carried — a FIFO, a link — is said once, as not carried,
/// with its kind; it is no failed path, not "missing", and not retried. A
/// name that is not there stays what it was: missing, and retried. Exit 2,
/// on every route.
#[test]
fn a_listed_name_that_is_not_carried_is_said_once_and_not_retried_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("listed");
        fs::write(src.join("a.txt"), b"a").unwrap();
        fifo(&src.join("p"));
        std::os::unix::fs::symlink("a.txt", src.join("l")).unwrap();
        let list = rig.config_dir.join("list.txt");
        fs::write(&list, "a.txt\np\nl\ngone\n").unwrap();
        let output = rig.blit(&[
            "copy",
            "--yes",
            "--retries",
            "1",
            "--retry-wait",
            "0",
            "--files-from",
            list.to_str().unwrap(),
            &src_arg,
            &dst_arg,
        ]);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"a", "{what}");
        let said = String::from_utf8_lossy(&output.stdout);
        let warned = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("Not carried: 2 (1 link, 1 FIFO)"), "{what}");
        for name in ["p", "l"] {
            for text in [&said, &warned] {
                assert!(
                    !text.contains(&format!("{name}: source: missing"))
                        && !text.contains(&format!("{name} (source: missing")),
                    "{name} is not missing: {what}"
                );
            }
        }
        // The one not there is missing, as before, and the only one retried.
        assert!(
            said.contains("1 file(s) did not land at the destination:")
                && said.contains("\n  gone: source: missing at retry"),
            "{what}"
        );
        assert!(
            warned.contains("retrying 1 file(s) (pass 1 of 1)"),
            "{what}"
        );
    }
}

/// D9 (slice 4, mend 1; the gap slice 4 left): a file that failed, and was
/// a FIFO by the time its retry read it, is not carried — said, counted,
/// exit 2 — and no longer a failure: the retry's own list is read as the
/// first pass's is, and what the retry did not carry is the run's.
#[test]
fn a_failed_file_become_a_fifo_before_its_retry_is_not_carried_on_every_route() {
    use std::io::{BufRead as _, Read as _};
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("became");
        fs::write(src.join("a.txt"), b"a").unwrap();
        fs::write(src.join("b.txt"), b"b").unwrap();
        // a.txt fails: a directory stands at its name.
        fs::create_dir_all(dst.join("a.txt")).unwrap();
        let mut child = std::process::Command::new(common::cli_bin())
            .arg("--config-dir")
            .arg(&rig.config_dir)
            .args([
                "copy",
                "--yes",
                "--retries",
                "1",
                "--retry-wait",
                "3",
                &src_arg,
                &dst_arg,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (waiting, waited) = std::sync::mpsc::channel();
        let warned = std::thread::spawn(move || {
            let mut all = String::new();
            for line in std::io::BufReader::new(stderr)
                .lines()
                .map_while(Result::ok)
            {
                if line.contains("then retrying 1 file(s)") {
                    let _ = waiting.send(());
                }
                all.push_str(&line);
                all.push('\n');
            }
            all
        });
        let in_the_wait = waited.recv_timeout(std::time::Duration::from_secs(120));
        if in_the_wait.is_ok() {
            fs::remove_file(src.join("a.txt")).unwrap();
            fifo(&src.join("a.txt"));
        }
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > std::time::Duration::from_secs(180) {
                let _ = child.kill();
                break child.wait().unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let mut said = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        let warned = warned.join().unwrap();
        let what = format!("{route:?}: {status:?}\nstdout:\n{said}\nstderr:\n{warned}");
        assert!(in_the_wait.is_ok(), "the retry waited: {what}");
        assert_eq!(status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(fs::read(dst.join("b.txt")).unwrap(), b"b", "{what}");
        assert!(said.contains("Not carried: 1 (1 FIFO)"), "{what}");
        assert!(
            !said.contains("did not land"),
            "no longer a failure: {what}"
        );
        assert!(!warned.contains("missing at retry"), "not missing: {what}");
        let record = rig.local_records().remove(0);
        assert_eq!(record["outcome"], "failed", "{what}\n{record}");
        assert_eq!(
            record["detail"], "not carried: 1 (1 FIFO)",
            "{what}\n{record}"
        );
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
