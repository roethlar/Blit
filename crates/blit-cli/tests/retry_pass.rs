//! ssc-6 (D-2026-09-28-1, D-2026-09-28-3): the end-of-run retry passes,
//! exercised through the real CLI on a real local session (A20).
//!
//! The owner's rule — "collect all errors, then … retry at the end of the
//! transfer that will rescan and retry" — with robocopy-shaped switches:
//! `--retries N` passes over the files that failed, `--retry-wait S`
//! seconds before each. What only a process can prove: a file that is
//! freed while the run waits lands on the retry and the run exits 0; a
//! file that keeps failing is reported once, marked `(retried)`, after
//! exactly N passes; a clean run retries nothing; `--retries 0` is today's
//! behaviour; the wait is honoured (recorded, and not slept when the
//! hidden diagnostics switch says so); mirror still deletes and still
//! shields; move deletes the source only once everything landed.
//!
//! Timing: the run records `retry_wait_seconds` to the diagnostics
//! counter file the moment a wait begins, so a test can free the blocked
//! file inside that window without racing the transfer.
//!
//! Why every fixture fails on the DESTINATION side: a source file a test
//! makes unreadable before the run is caught by the scan (an
//! `unreadable_paths` entry, not a per-file failure), and a source that
//! fails only at payload time needs a change between scan and read that
//! no outside process can time. The source-side skip/retract path is
//! pinned at the session level (`source_side_containment.rs`); the loop's
//! own unit tests drive it with source-shaped failures; here the CLI
//! proves the loop against the failure a process can stage.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{cli_command, run_with_timeout, TestContext};

const EXIT_PARTIAL_FAILURE: i32 = 2;

/// Two source files; one cannot land because a DIRECTORY occupies its
/// destination path (the pfc fixture). Removing that directory is how a
/// test "frees" the file between passes.
fn one_blocked_file_fixture(root: &Path) -> (PathBuf, PathBuf) {
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir_all(&src).expect("mkdir src");
    fs::create_dir_all(&dst).expect("mkdir dst");
    fs::write(src.join("landed.txt"), b"alpha").expect("write landed");
    fs::write(src.join("blocked.txt"), b"lands on retry").expect("write blocked");
    fs::create_dir_all(dst.join("blocked.txt")).expect("block the destination path");
    (src, dst)
}

fn command(verb: &str, extra: &[&str], src: &Path, dst: &Path, counters: &Path) -> Command {
    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.arg(verb).arg("--yes");
    for arg in extra {
        cmd.arg(arg);
    }
    cmd.arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    cmd
}

fn run(verb: &str, extra: &[&str], src: &Path, dst: &Path, counters: &Path) -> Output {
    run_with_timeout(
        command(verb, extra, src, dst, counters),
        Duration::from_secs(90),
    )
}

fn spawn(verb: &str, extra: &[&str], src: &Path, dst: &Path, counters: &Path) -> Child {
    command(verb, extra, src, dst, counters)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit")
}

fn counter_lines(counters: &Path, event: &str) -> Vec<u64> {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == event).then(|| value.parse::<u64>().ok()).flatten()
        })
        .collect()
}

/// Block until the counter file carries `event`, or fail loudly.
fn wait_for_counter(counters: &Path, event: &str, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if !counter_lines(counters, event).is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("no `{event}` counter within {timeout:?}");
}

fn finish(child: Child) -> Output {
    let start = Instant::now();
    let output = child.wait_with_output().expect("wait for blit");
    assert!(
        start.elapsed() < Duration::from_secs(120),
        "blit did not finish in time"
    );
    output
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A20 (a): the file fails the main pass, is freed during the wait, and
/// lands on the retry — exit 0, no failure block, one retry pass recorded.
#[test]
fn a_file_freed_during_the_wait_lands_on_the_retry_pass() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_dir_all(dst.join("blocked.txt")).expect("free the blocked path");
    let output = finish(child);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "the retry landed the file\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        fs::read(dst.join("blocked.txt")).expect("landed on retry"),
        b"lands on retry"
    );
    assert!(
        !stdout.contains("did not land") && !stdout.contains("blocked.txt"),
        "no failure block after a successful retry:\n{stdout}"
    );
    // cr-ssc6-2: the run transferred a file; it is not "up to date".
    assert!(
        !stdout.contains("Up to date"),
        "a file landed on retry, so the outcome is a transfer:\n{stdout}"
    );
    assert!(
        stderr.contains("retrying 1 file(s) (pass 1 of 1)"),
        "the pass is announced:\n{stderr}"
    );
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1]);
    assert_eq!(counter_lines(&counters, "retry_wait_seconds"), vec![4]);
}

/// cr-ecm10-3: a source that is ONE FILE, blocked and then freed, lands
/// on the retry — with the file named in `--files-from` and without. The
/// retry was handed the empty path its failure is recorded under; a list
/// reads that as a line naming nothing, so the pass sent nothing, said
/// `source: missing at retry`, and exited 2 with the file there and its
/// destination free.
#[test]
fn a_single_file_freed_during_the_wait_lands_on_the_retry_pass() {
    for listed in [false, true] {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("Report.txt");
        fs::write(&src, b"lands on retry").expect("write the source");
        // Copied INTO `out/`, where a directory stands at the file's place.
        let out = temp.path().join("out");
        let dst = out.join("Report.txt");
        fs::create_dir_all(&dst).expect("block the destination path");
        let list = temp.path().join("list.txt");
        fs::write(&list, "Report.txt\n").expect("write the list");
        let counters = temp.path().join("counters.txt");

        let mut cmd = cli_command();
        cmd.arg("--diagnostics-counter-file").arg(&counters);
        cmd.args(["copy", "--yes", "--retries", "1", "--retry-wait", "4"]);
        // LIST_JOBS slice 2: a list's job, run at once.
        if listed {
            cmd.arg("--now").arg("--files-from").arg(&list);
        }
        cmd.arg(&src).arg(format!("{}/", out.display()));
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn blit");
        wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
        fs::remove_dir_all(&dst).expect("free the blocked path");
        let output = finish(child);
        let (stdout, stderr) = (stdout_of(&output), stderr_of(&output));
        assert_eq!(
            output.status.code(),
            Some(0),
            "listed {listed}: the retry landed the file\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            fs::read(&dst).expect("landed on retry"),
            b"lands on retry",
            "listed {listed}"
        );
        assert!(
            !stdout.contains("did not land") && !stdout.contains("missing at retry"),
            "listed {listed}: no failure after a successful retry\n{stdout}"
        );
        assert!(
            stderr.contains("retrying 1 file(s) (pass 1 of 1)"),
            "listed {listed}: the pass is announced\n{stderr}"
        );
        assert_eq!(
            counter_lines(&counters, "retry_pass"),
            vec![1],
            "listed {listed}"
        );
    }
}

/// cr-ecm38-1, changed by LIST_JOBS slice 2: of a source that is ONE FILE,
/// the line `.` names the source itself (the root entry), and a line
/// naming another file is skipped at once, its job holding no entry — the
/// source the list never selected is not copied, by the first pass or any
/// retry, and the run says so, exit 2. (It was: `.` named no file, failed
/// the first pass and every retry.)
#[test]
fn a_list_entry_naming_no_file_is_never_retried_into_the_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("Report.txt");
    fs::write(&src, b"selected or not").expect("write the source");
    let out = temp.path().join("out");
    fs::create_dir_all(&out).expect("the destination");
    let list = temp.path().join("list.txt");
    for (line, copied, code) in [("other.txt\n", false, 2), (".\n", true, 0)] {
        let _ = fs::remove_file(out.join("Report.txt"));
        fs::write(&list, line).expect("write the list");
        let output = cli_command()
            .args([
                "copy",
                "--now",
                "--yes",
                "--retries",
                "2",
                "--retry-wait",
                "0",
            ])
            .arg("--files-from")
            .arg(&list)
            .arg(&src)
            .arg(format!("{}/", out.display()))
            .stdin(Stdio::null())
            .output()
            .expect("run blit");
        let (stdout, stderr) = (stdout_of(&output), stderr_of(&output));
        assert_eq!(
            output.status.code(),
            Some(code),
            "{line:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            out.join("Report.txt").exists(),
            copied,
            "{line:?}: the source is copied only where the list names it\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            !stderr.contains("retrying"),
            "{line:?}: nothing to retry\n{stderr}"
        );
    }
}

/// cr-ecm11-1: the same within one command. The file that failed is
/// replaced, during the wait, by a directory holding another file of its
/// name: the retry pass asks for the source itself, finds no file there,
/// and reports it — it used to send the inner file into the destination
/// and exit 0.
#[test]
fn a_single_file_replaced_by_a_directory_during_the_wait_is_not_retried_into() {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("Report.txt");
    fs::write(&src, b"the file that failed").expect("write the source");
    let out = temp.path().join("out");
    let dst = out.join("Report.txt");
    fs::create_dir_all(&dst).expect("block the destination path");
    fs::write(dst.join("Report.txt"), b"not the run's to touch").expect("a file of that name");
    let counters = temp.path().join("counters.txt");

    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(&counters);
    cmd.args(["copy", "--yes", "--retries", "1", "--retry-wait", "4"]);
    cmd.arg(&src).arg(format!("{}/", out.display()));
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit");
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_file(&src).expect("the source goes");
    fs::create_dir_all(&src).expect("a directory in its place");
    fs::write(src.join("Report.txt"), b"another file altogether").expect("its own file");
    let output = finish(child);
    let (stdout, stderr) = (stdout_of(&output), stderr_of(&output));
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("missing at retry") || stderr.contains("missing at retry"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        fs::read(dst.join("Report.txt")).expect("still there"),
        b"not the run's to touch",
        "nothing of the directory was sent"
    );
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1]);
}

/// A20 (b): a file that fails on every pass is reported once, marked
/// `(retried)`, after exactly `--retries` passes; exit 2.
#[test]
fn a_persistent_failure_is_reported_once_after_exactly_n_passes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let output = run(
        "copy",
        &["--retries", "2", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    let stdout = stdout_of(&output);
    assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{stdout}");
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1, 2]);
    assert_eq!(
        counter_lines(&counters, "retry_wait_seconds"),
        vec![30, 30],
        "the default wait is honoured (recorded) before each pass"
    );
    assert_eq!(
        stdout.matches("blocked.txt").count(),
        1,
        "reported exactly once:\n{stdout}"
    );
    assert!(stdout.contains("(retried)"), "marked as retried:\n{stdout}");
    assert_eq!(
        fs::read(dst.join("landed.txt")).expect("landed"),
        b"alpha",
        "the rest of the manifest landed on the main pass"
    );
    assert!(dst.join("blocked.txt").is_dir(), "the blocker is untouched");
}

/// A20 (b), JSON shape: the final state is what the document carries.
#[test]
fn json_carries_the_post_retry_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let output = run(
        "copy",
        &["--json", "--retries", "1", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE));
    let stdout = stdout_of(&output);
    let doc: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON document");
    assert_eq!(doc["files_failed"], 1);
    let failures = doc["failures"].as_array().expect("failures array");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["relative_path"], "blocked.txt");
    assert!(
        failures[0]["reason"]
            .as_str()
            .expect("reason")
            .ends_with("(retried)"),
        "{doc}"
    );
    assert!(
        !stderr_of(&output).contains("retrying"),
        "no human notice in JSON mode"
    );
}

/// A20 (c): a clean run performs no wait, no retry pass, no extra scan.
#[test]
fn a_clean_run_retries_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::create_dir_all(&src).expect("mkdir src");
    fs::write(src.join("a.txt"), b"a").expect("write");
    let counters = temp.path().join("counters.txt");
    let output = run("copy", &["--retries", "3"], &src, &dst, &counters);
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(counter_lines(&counters, "retry_pass").is_empty());
    assert!(counter_lines(&counters, "retry_wait_seconds").is_empty());
    assert!(!stderr_of(&output).contains("retrying"));
}

/// A20 (d): `--retries 0` is today's behaviour — no pass, exit 2, the
/// reason unmarked.
#[test]
fn retries_zero_performs_no_pass() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let output = run("copy", &["--retries", "0"], &src, &dst, &counters);
    let stdout = stdout_of(&output);
    assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE));
    assert!(counter_lines(&counters, "retry_pass").is_empty());
    assert!(counter_lines(&counters, "retry_wait_seconds").is_empty());
    assert!(stdout.contains("blocked.txt") && !stdout.contains("(retried)"));
}

/// A20 (e): the wait is the one asked for, recorded before each pass;
/// with the diagnostics switch it is recorded but not slept (the run
/// finishes far inside the wait it would otherwise take).
#[test]
fn the_requested_wait_is_honoured() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let start = Instant::now();
    let output = run(
        "copy",
        &[
            "--retries",
            "1",
            "--retry-wait",
            "600",
            "--diagnostics-no-retry-wait",
        ],
        &src,
        &dst,
        &counters,
    );
    assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE));
    assert_eq!(counter_lines(&counters, "retry_wait_seconds"), vec![600]);
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "the diagnostics switch replaced the sleep"
    );
}

/// A20 (f): mirror + retry — extraneous entries are still deleted, the
/// persistent failure's destination subtree is still shielded, and a
/// file freed during the wait lands.
#[test]
fn mirror_with_retries_still_deletes_and_still_shields() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    fs::write(dst.join("blocked.txt").join("inner.txt"), b"keep").expect("populate blocker");
    fs::write(dst.join("stale.txt"), b"extraneous").expect("stale");
    let counters = temp.path().join("counters.txt");
    let output = run(
        "mirror",
        &["--retries", "1", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE));
    assert!(!dst.join("stale.txt").exists(), "extraneous entry deleted");
    assert_eq!(
        fs::read(dst.join("blocked.txt").join("inner.txt")).expect("shielded"),
        b"keep",
        "the failed path's destination subtree is shielded (A19)"
    );
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1]);

    // Freed during the wait: the file lands on the retry, exit 0.
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    fs::write(dst.join("stale.txt"), b"extraneous").expect("stale");
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "mirror",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_dir_all(dst.join("blocked.txt")).expect("free the blocked path");
    let output = finish(child);
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(!dst.join("stale.txt").exists(), "extraneous entry deleted");
    assert_eq!(
        fs::read(dst.join("blocked.txt")).expect("landed on retry"),
        b"lands on retry"
    );
}

/// A20 (g): move + retry — the source is deleted only once everything has
/// landed by the end: freed during the wait → moved; persistent → refused,
/// source intact.
#[test]
fn move_with_retries_deletes_the_source_only_once_everything_landed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "move",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_dir_all(dst.join("blocked.txt")).expect("free the blocked path");
    let output = finish(child);
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(!src.exists(), "source removed after everything landed");
    assert_eq!(
        fs::read(dst.join("blocked.txt")).expect("landed on retry"),
        b"lands on retry"
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let output = run(
        "move",
        &["--retries", "1", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    assert_ne!(output.status.code(), Some(0), "the move is refused");
    assert!(
        stderr_of(&output).contains("refusing to remove source"),
        "{}",
        stderr_of(&output)
    );
    assert!(src.join("blocked.txt").is_file(), "source intact");
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1]);
}

/// cr-ssc6-1: a failed file that is gone from the SOURCE by the time the
/// retry pass scans is still a failure — the pass names it as missing —
/// so the run exits 2 and says so instead of reporting a clean retry
/// while the destination lacks the file.
#[test]
fn a_failed_file_missing_at_retry_stays_reported() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    // Free the destination so a retry COULD land it, then remove the
    // source: the retry scan has nothing to re-land.
    fs::remove_dir_all(dst.join("blocked.txt")).expect("free the blocked path");
    fs::remove_file(src.join("blocked.txt")).expect("remove the source file");
    let output = finish(child);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "a file the retry could not find is still a failure\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !dst.join("blocked.txt").exists(),
        "nothing landed for the missing file"
    );
    assert!(
        stdout.contains("blocked.txt") && stdout.contains("missing at retry"),
        "the failure block names the file and says it was missing at retry:\n{stdout}"
    );
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1]);
}

/// cr-ssc6-2: when the sole file lands only on the retry pass, the
/// final outcome is a transfer (not "up to date") and the duration spans
/// the whole operation, the retry wait included.
#[test]
fn a_retry_landed_file_reports_a_transfer_and_the_whole_duration() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &["--json", "--retries", "1", "--retry-wait", "2"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_dir_all(dst.join("blocked.txt")).expect("free the blocked path");
    let output = finish(child);
    let stdout = stdout_of(&output);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let doc: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON document");
    assert_eq!(doc["outcome"], "transferred", "{doc}");
    assert_eq!(doc["files_failed"], 0, "{doc}");
    assert!(
        doc["files_transferred"].as_u64().unwrap_or(0) >= 1,
        "the retry-landed file is counted: {doc}"
    );
    assert!(
        doc["duration_ms"].as_u64().unwrap_or(0) >= 2000,
        "the duration spans the retry wait: {doc}"
    );
}

/// Replace a blocking directory with a file of the source's size holding
/// `bytes`, its mtime the source's plus `newer_by` seconds.
fn plant(source: &Path, blocked: &Path, bytes: &[u8], newer_by: u64) {
    fs::remove_dir_all(blocked).expect("free the blocked path");
    assert_eq!(
        fs::metadata(source).expect("stat source").len(),
        bytes.len() as u64
    );
    fs::write(blocked, bytes).expect("plant");
    let mtime = fs::metadata(source)
        .and_then(|meta| meta.modified())
        .expect("source mtime")
        + Duration::from_secs(newer_by);
    fs::File::options()
        .write(true)
        .open(blocked)
        .and_then(|file| file.set_modified(mtime))
        .expect("set the planted mtime");
}

/// cr-win-1: a retry pass compares exactly as the main pass does. Two
/// files fail the main pass; during the wait one destination becomes a
/// current copy (same bytes, same mtime) and the other a NEWER same-size
/// file. The retry re-sends the newer one only — TRANSFER_RULINGS T1: a
/// destination of the source's size and another time is copied on any
/// run, newer too — keeps the current copy, and the run converges. (The
/// 501c408d fix re-sent both; the failed copy itself is never left
/// looking finished — the sink's guards.) Local and push routes; the one
/// retry loop serves both.
#[test]
fn a_retry_pass_compares_like_the_main_pass() {
    fn fixture(src: &Path, dst: &Path) {
        fs::create_dir_all(src).expect("mkdir src");
        fs::create_dir_all(dst).expect("mkdir dst");
        fs::write(src.join("landed.txt"), b"alpha").expect("write landed");
        fs::write(src.join("current.txt"), b"same bytes").expect("write current");
        fs::write(src.join("newer.txt"), b"older text").expect("write newer");
        fs::create_dir_all(dst.join("current.txt")).expect("block current");
        fs::create_dir_all(dst.join("newer.txt")).expect("block newer");
    }
    fn settle_during_wait(src: &Path, dst: &Path, counters: &Path) {
        wait_for_counter(counters, "retry_wait_seconds", Duration::from_secs(60));
        plant(
            &src.join("current.txt"),
            &dst.join("current.txt"),
            b"same bytes",
            0,
        );
        plant(
            &src.join("newer.txt"),
            &dst.join("newer.txt"),
            b"NEWER TEXT",
            3600,
        );
    }
    fn check(route: &str, output: &Output, dst: &Path) {
        let stdout = stdout_of(output);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{route}\nstdout:\n{stdout}\nstderr:\n{}",
            stderr_of(output)
        );
        let doc: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("one JSON document");
        assert_eq!(
            doc["files_transferred"], 2,
            "{route}: the main pass's landed file and the retry's newer one — \
             the current copy is not re-sent: {doc}"
        );
        assert_eq!(fs::read(dst.join("current.txt")).unwrap(), b"same bytes");
        assert_eq!(
            fs::read(dst.join("newer.txt")).unwrap(),
            b"older text",
            "{route}: the newer destination file is copied over, the source is the truth"
        );
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (temp.path().join("src"), temp.path().join("dst"));
    fixture(&src, &dst);
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &["--json", "--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    settle_during_wait(&src, &dst, &counters);
    check("local", &finish(child), &dst);

    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    fixture(&src, &ctx.module_dir);
    let counters = ctx.workspace.join("counters.txt");
    let child = Command::new(&ctx.cli_bin)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("--diagnostics-counter-file")
        .arg(&counters)
        .args([
            "copy",
            "--yes",
            "--json",
            "--retries",
            "1",
            "--retry-wait",
            "4",
        ])
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/", ctx.daemon_port))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit");
    settle_during_wait(&src, &ctx.module_dir, &counters);
    check("push", &finish(child), &ctx.module_dir);
}

/// Block until the counter file carries at least `n` lines of `event`.
fn wait_for_counter_count(counters: &Path, event: &str, n: usize, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if counter_lines(counters, event).len() >= n {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("fewer than {n} `{event}` counters within {timeout:?}");
}

/// cr-fix2-2: three files fail the main pass; during the first wait all
/// three sources vanish, and the retry scan (name cap 1) can name only
/// one of them — the other two are counted, not named. During the second
/// wait the named one reappears and lands on pass 2. The two the retry
/// could never name must survive that clean pass: exit 2, reported once
/// as not retried, and the run never claims success.
#[test]
fn counted_but_unnamed_scan_failures_survive_a_clean_retry_pass() {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::create_dir_all(&src).expect("mkdir src");
    fs::create_dir_all(&dst).expect("mkdir dst");
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(src.join(name), b"payload").expect("write source");
        fs::create_dir_all(dst.join(name)).expect("block the destination path");
    }
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &[
            "--retries",
            "2",
            "--retry-wait",
            "4",
            "--diagnostics-scan-failure-name-cap",
            "1",
        ],
        &src,
        &dst,
        &counters,
    );
    // Wait 1: every source vanishes and every destination path is freed,
    // so pass 1 finds nothing to re-land and can name only one failure.
    wait_for_counter_count(&counters, "retry_wait_seconds", 1, Duration::from_secs(60));
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::remove_file(src.join(name)).expect("remove the source file");
        fs::remove_dir_all(dst.join(name)).expect("free the blocked path");
    }
    // Wait 2: the one named file (sorted first) reappears; pass 2 lands it.
    wait_for_counter_count(&counters, "retry_wait_seconds", 2, Duration::from_secs(60));
    fs::write(src.join("a.txt"), b"payload").expect("restore the named source");
    let output = finish(child);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        counter_lines(&counters, "retry_pass"),
        vec![1, 2],
        "{stderr}"
    );
    assert!(
        dst.join("a.txt").is_file(),
        "the named file landed on pass 2\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "two failures no pass could name are still failures\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("2 file(s) were not retried"),
        "the unretried remainder is reported once:\n{stdout}"
    );
}

/// win-2 end to end, on the platform where it happens: a SOURCE file held
/// open with no sharing (what NTUSER.DAT or a live database looks like to
/// a backup). Before win-2 the scan's open check ended the whole session
/// on it. Now the scan lists it, the main pass reports it per file, the
/// retry pass retries it, and under mirror its destination counterpart is
/// kept while a genuinely extraneous entry still goes; freed during the
/// wait, it lands on the retry.
#[cfg(windows)]
#[test]
fn windows_a_locked_source_file_is_retried_and_its_counterpart_kept() {
    use std::os::windows::fs::OpenOptionsExt;

    fn fixture(root: &Path) -> (PathBuf, PathBuf, fs::File) {
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).expect("mkdir src");
        fs::create_dir_all(&dst).expect("mkdir dst");
        fs::write(src.join("landed.txt"), b"alpha").expect("write landed");
        fs::write(src.join("locked.bin"), b"current").expect("write locked");
        fs::write(dst.join("locked.bin"), b"previous version").expect("counterpart");
        fs::write(dst.join("stale.txt"), b"extraneous").expect("stale");
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(src.join("locked.bin"))
            .expect("hold the source file with no sharing");
        (src, dst, held)
    }

    // Held for the whole run: reported once, marked retried, exit 2.
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst, held) = fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let output = run(
        "mirror",
        &["--retries", "1", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        stdout.matches("locked.bin").count(),
        1,
        "reported exactly once:\n{stdout}"
    );
    assert!(stdout.contains("(retried)"), "marked as retried:\n{stdout}");
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1]);
    assert_eq!(
        fs::read(dst.join("locked.bin")).expect("counterpart kept"),
        b"previous version",
        "the held file is on the manifest, so its counterpart is never extraneous"
    );
    assert!(!dst.join("stale.txt").exists(), "extraneous entry deleted");
    assert_eq!(fs::read(dst.join("landed.txt")).expect("landed"), b"alpha");
    drop(held);

    // Freed during the wait: the retry lands it, exit 0.
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst, held) = fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "mirror",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    drop(held);
    let output = finish(child);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
    assert_eq!(
        fs::read(dst.join("locked.bin")).expect("landed on retry"),
        b"current"
    );
    assert!(!dst.join("stale.txt").exists(), "extraneous entry deleted");
}

/// cr-win-1 on the platform where it happens: a push whose destination
/// rejects a file's named stream after the file's bytes landed. The stale
/// destination stream is held open with no sharing, so the stream write
/// fails; the bytes stay in place at the write time (same size, newer) —
/// what the copy compare skipped before TRANSFER_RULINGS T1 (it copies
/// another time now, but the failed copy must not look finished whatever
/// the rule). Freed during the wait, the retry must re-send the file and
/// land the stream, not skip it and exit 0.
#[cfg(windows)]
#[test]
fn windows_a_rejected_named_stream_is_re_sent_on_the_retry_pass() {
    use std::ffi::OsString;
    use std::os::windows::fs::OpenOptionsExt;

    fn stream(path: &Path, name: &str) -> PathBuf {
        let mut value: OsString = path.as_os_str().to_owned();
        value.push(":");
        value.push(name);
        value.into()
    }

    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    let source = src.join("tagged.bin");
    fs::write(&source, b"current bytes").expect("write source");
    fs::write(stream(&source, "meta"), b"current stream").expect("write source stream");
    fs::File::options()
        .write(true)
        .open(&source)
        .and_then(|file| {
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        })
        .expect("age the source");
    let destination = ctx.module_dir.join("tagged.bin");
    fs::write(&destination, b"old").expect("write destination");
    fs::write(stream(&destination, "meta"), b"stale stream").expect("write stale stream");
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(stream(&destination, "meta"))
        .expect("hold the destination stream with no sharing");

    let counters = ctx.workspace.join("counters.txt");
    let child = Command::new(&ctx.cli_bin)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("--diagnostics-counter-file")
        .arg(&counters)
        .args(["copy", "--yes", "--retries", "1", "--retry-wait", "4"])
        .arg(format!("{}\\", src.display()))
        .arg(format!("127.0.0.1:{}:/test/", ctx.daemon_port))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit");
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    // cr-win-1: the failed copy is removed — or, if the held stream keeps
    // it from being removed, left one byte longer than the source — never
    // left at the source's size, which every compare takes for finished.
    let left = fs::metadata(&destination).map(|meta| meta.len()).ok();
    assert_ne!(
        left,
        Some(b"current bytes".len() as u64),
        "the failed copy is not left looking finished"
    );
    drop(held);
    let output = finish(child);
    assert_eq!(
        output.status.code(),
        Some(0),
        "the retry landed the file\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
    assert_eq!(
        fs::read(stream(&destination, "meta")).expect("read destination stream"),
        b"current stream",
        "the retry re-sent the file and replaced the stale stream"
    );

    // A plain re-run converges too: with no retry pass the run reports the
    // file (exit 2); once the stream is free, the next ordinary run — the
    // default compare, which never looks at streams — re-sends it, because
    // the failed copy was not left looking finished.
    fs::remove_file(&destination).expect("reset the destination");
    fs::write(&destination, b"old").expect("write destination");
    fs::write(stream(&destination, "meta"), b"stale stream").expect("write stale stream");
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(stream(&destination, "meta"))
        .expect("hold the destination stream again");
    let push = || {
        let mut cmd = Command::new(&ctx.cli_bin);
        cmd.arg("--config-dir")
            .arg(&ctx.config_dir)
            .args(["copy", "--yes", "--retries", "0"])
            .arg(format!("{}\\", src.display()))
            .arg(format!("127.0.0.1:{}:/test/", ctx.daemon_port));
        run_with_timeout(cmd, Duration::from_secs(90))
    };
    let first = push();
    assert_eq!(
        first.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "the rejected stream is reported\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&first),
        stderr_of(&first)
    );
    drop(held);
    let second = push();
    assert_eq!(
        second.status.code(),
        Some(0),
        "a plain re-run lands the file\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&second),
        stderr_of(&second)
    );
    assert_eq!(
        fs::read(stream(&destination, "meta")).expect("read destination stream"),
        b"current stream",
        "the plain re-run replaced the stale stream"
    );
}

/// D8 (D-2026-10-04-1, owner: "consistency"): a SOURCE file that enumerates
/// but whose open is refused with a permission error follows win-2's locked
/// files. Before, it marked the scan incomplete and the mirror refused every
/// deletion over that one file. Now it is listed and reported once (retried),
/// its destination counterpart is kept, and a genuinely extraneous entry
/// still goes.
#[cfg(unix)]
#[test]
fn a_permission_denied_source_file_is_reported_and_the_mirror_still_deletes() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (temp.path().join("src"), temp.path().join("dst"));
    fs::create_dir_all(&src).expect("mkdir src");
    fs::create_dir_all(&dst).expect("mkdir dst");
    fs::write(src.join("landed.txt"), b"alpha").expect("write landed");
    fs::write(src.join("denied.bin"), b"current").expect("write denied");
    fs::write(dst.join("denied.bin"), b"previous version").expect("counterpart");
    fs::write(dst.join("stale.txt"), b"extraneous").expect("stale");
    fs::set_permissions(src.join("denied.bin"), fs::Permissions::from_mode(0o000))
        .expect("deny the source file");
    if fs::read(src.join("denied.bin")).is_ok() {
        fs::set_permissions(src.join("denied.bin"), fs::Permissions::from_mode(0o644)).ok();
        eprintln!("skipped: a privileged user reads through mode 000");
        return;
    }
    let counters = temp.path().join("counters.txt");
    let output = run(
        "mirror",
        &["--retries", "1", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    fs::set_permissions(src.join("denied.bin"), fs::Permissions::from_mode(0o644)).ok();
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        stdout.matches("denied.bin").count(),
        1,
        "reported exactly once:\n{stdout}"
    );
    assert!(stdout.contains("(retried)"), "marked as retried:\n{stdout}");
    assert_eq!(
        fs::read(dst.join("denied.bin")).expect("counterpart kept"),
        b"previous version",
        "the denied file is on the manifest, so its counterpart is never extraneous"
    );
    assert!(
        !dst.join("stale.txt").exists(),
        "the mirror's other deletions run:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(fs::read(dst.join("landed.txt")).expect("landed"), b"alpha");
}

/// 2026-10-07 defect (b): Ctrl-C during the retry wait no longer loses the
/// report. The first pass already ran (and, for a mirror, deleted); the
/// run prints its report — the file that did not land — notes the
/// interruption, and exits 130.
#[cfg(unix)]
#[test]
fn an_interrupt_during_the_retry_wait_still_prints_the_report() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let counters = temp.path().join("counters.txt");
    // Its own per-user folder, to read the run's record after.
    let config = temp.path().join("config");
    let child = Command::new(common::cli_bin())
        .arg("--config-dir")
        .arg(&config)
        .arg("--diagnostics-counter-file")
        .arg(&counters)
        .args(["copy", "--yes", "--retries", "1", "--retry-wait", "30"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit");
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    let status = Command::new("kill")
        .arg("-INT")
        .arg(child.id().to_string())
        .status()
        .expect("send SIGINT");
    assert!(status.success());
    let started = Instant::now();
    let output = finish(child);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the interrupt cuts the 30 s wait short"
    );
    assert_eq!(
        output.status.code(),
        Some(130),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("did not land") && stdout.contains("blocked.txt"),
        "the report names the file that did not land:\n{stdout}"
    );
    assert!(
        stderr.contains("interrupted during the retries"),
        "the interruption is said:\n{stderr}"
    );
    assert_eq!(fs::read(dst.join("landed.txt")).expect("landed"), b"alpha");
    // JOB_LOGS jl-3: the run's record says it was interrupted, with what
    // the first pass did.
    let runs = config.join("jobs").join("runs");
    let record_file = fs::read_dir(&runs)
        .expect("the runs folder")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().ends_with(".run.json"))
        .expect("a run record");
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file).unwrap()).unwrap();
    assert_eq!(record["state"], "interrupted", "{record}");
    assert_eq!(record["outcome"], "interrupted", "{record}");
    assert_eq!(record["files_failed"], 1, "{record}");
    assert_eq!(record["failures"][0]["path"], "blocked.txt", "{record}");
}

/// retry-wait-silent: at a terminal a run said nothing for the whole of a
/// retry wait — "retrying 1 file(s)" came once the wait was over — and the
/// record of a run interrupted in that wait kept the terminal's words, "the
/// files listed above", where nothing is listed above. The run says, as
/// the wait begins, how many files it will try again and in how long; the
/// record's words stand on their own.
#[cfg(unix)]
#[test]
fn a_retry_wait_is_said_as_it_begins_and_its_interruption_recorded_in_words_of_its_own() {
    use std::io::BufRead as _;
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let config = temp.path().join("config");
    let mut child = Command::new(common::cli_bin())
        .arg("--config-dir")
        .arg(&config)
        .args(["copy", "--retries", "1", "--retry-wait", "3600"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit");
    let (lines_tx, lines) = std::sync::mpsc::channel::<String>();
    let stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            let _ = lines_tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) => {
                let announced =
                    line.contains("waiting 3600 s, then retrying 1 file(s) (pass 1 of 1)");
                seen.push(line);
                if announced {
                    break;
                }
            }
            Err(_) => {
                let _ = child.kill();
                panic!(
                    "the wait was never announced as it began:\n{}",
                    seen.join("\n")
                );
            }
        }
    }
    let status = Command::new("kill")
        .arg("-INT")
        .arg(child.id().to_string())
        .status()
        .expect("send SIGINT");
    assert!(status.success());
    let status = child.wait().expect("the command ends");
    reader.join().unwrap();
    assert_eq!(status.code(), Some(130));
    let runs = config.join("jobs").join("runs");
    let record_file = fs::read_dir(&runs)
        .expect("the runs folder")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().ends_with(".run.json"))
        .expect("a run record");
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file).unwrap()).unwrap();
    let detail = record["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("Ctrl-C during the retries") && !detail.contains("listed above"),
        "{record}"
    );
}

/// retry-wait-silent: on a terminal, with the live row drawn (`-p`), the
/// wait's words come out whole on a line of their own — never torn into
/// the row.
#[cfg(target_os = "linux")]
#[test]
fn a_retry_wait_beside_a_live_row_is_said_whole() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = one_blocked_file_fixture(temp.path());
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(temp.path().join("config"))
        .args(["copy", "-p", "--retries", "1", "--retry-wait", "1"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let run = common::on_terminal(cmd, 80, "xterm-256color", &[]);
    let text = String::from_utf8_lossy(&run.bytes).into_owned();
    let shown = visible_lines(&text);
    let words = "waiting 1 s, then retrying 1 file(s) (pass 1 of 1)";
    assert!(
        shown.iter().any(|line| line == words),
        "{words:?} is not a line of its own: {shown:#?}\n{text:?}"
    );
}

/// What a terminal shows of `text`, line by line: a carriage return goes
/// back to the start of the line, `ESC [ K` erases, and what is written
/// after overwrites what was there; colours show nothing.
#[cfg(target_os = "linux")]
fn visible_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let mut line: Vec<char> = Vec::new();
        let mut col = 0;
        let mut chars = raw.chars();
        while let Some(character) = chars.next() {
            match character {
                '\r' => col = 0,
                '\u{1b}' => {
                    if chars.next() == Some('[') {
                        let mut params = String::new();
                        for next in chars.by_ref() {
                            if ('@'..='~').contains(&next) {
                                if next == 'K' {
                                    match params.as_str() {
                                        "" | "0" => line.truncate(col),
                                        _ => line.clear(),
                                    }
                                }
                                break;
                            }
                            params.push(next);
                        }
                    }
                }
                c if c.is_control() => {}
                c => {
                    while line.len() < col {
                        line.push(' ');
                    }
                    if col < line.len() {
                        line[col] = c;
                    } else {
                        line.push(c);
                    }
                    col += 1;
                }
            }
        }
        lines.push(line.into_iter().collect::<String>().trim_end().to_string());
    }
    lines
}

/// cr-ecm13-3: a retry asks for the file that failed, by its own name. A
/// name that is not text — `dup` and the byte `FF` — was asked for by the
/// text it is shown as, `dup` and U+FFFD, which is another name: with a
/// file of THAT name at the source, the retry sent it, found nothing wrong
/// with it, and the command exited 0 with the file that had failed never
/// retried. Here the file of the other name is made during the wait, at
/// the source and (other bytes) at the destination: the retry lands the
/// file that failed, and leaves the other alone at both ends.
#[cfg(unix)]
#[test]
fn a_failed_name_that_is_not_text_is_retried_as_itself() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::create_dir_all(&src).expect("mkdir src");
    let raw = OsStr::from_bytes(b"dup\xff");
    if fs::write(src.join(raw), b"the one that fails").is_err() {
        eprintln!("this filesystem refuses a name that is not text: nothing to retry");
        return;
    }
    // A folder in the way of it.
    fs::create_dir_all(dst.join(raw)).expect("block the destination path");
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_dir(dst.join(raw)).expect("free it during the wait");
    fs::write(src.join("dup\u{fffd}"), b"another file, of the text's name").expect("the other");
    fs::write(dst.join("dup\u{fffd}"), b"theirs").expect("and one there");
    let output = finish(child);
    let said = format!("{}{}", stdout_of(&output), stderr_of(&output));
    assert!(output.status.success(), "{said}");
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1], "{said}");
    assert_eq!(
        fs::read(dst.join(raw)).expect("landed"),
        b"the one that fails",
        "{said}"
    );
    assert_eq!(
        fs::read(dst.join("dup\u{fffd}")).expect("the other"),
        b"theirs",
        "the retry asked for one file, and not that one\n{said}"
    );
}

/// cr-ecm13-3, manifest-key-display-text: two names of one text both
/// arrive. A source holding `dup` and the byte `FF`, and `dup` and U+FFFD,
/// sends each by its exact name, and the end that writes takes both in the
/// main pass — no retry pass is needed, whichever the listing gives first.
/// (Keyed by the text, the end that writes refused the second, and only a
/// retry that asked for it by its own bytes landed it.)
#[cfg(unix)]
#[test]
fn two_names_of_one_text_both_arrive() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::create_dir_all(&src).expect("mkdir src");
    fs::create_dir_all(&dst).expect("mkdir dst");
    let raw = OsStr::from_bytes(b"dup\xff");
    if fs::write(src.join(raw), b"named by a byte").is_err() {
        eprintln!("this filesystem refuses a name that is not text: one name only");
        return;
    }
    fs::write(src.join("dup\u{fffd}"), b"named by the character").expect("the other");
    let counters = temp.path().join("counters.txt");
    let output = run(
        "copy",
        &["--retries", "1", "--diagnostics-no-retry-wait"],
        &src,
        &dst,
        &counters,
    );
    let said = format!("{}{}", stdout_of(&output), stderr_of(&output));
    assert!(
        counter_lines(&counters, "retry_pass").is_empty(),
        "both land in the main pass: {said}"
    );
    assert!(output.status.success(), "{said}");
    assert_eq!(
        fs::read(dst.join(raw)).expect("the one named by a byte"),
        b"named by a byte",
        "{said}"
    );
    assert_eq!(
        fs::read(dst.join("dup\u{fffd}")).expect("the one named by the character"),
        b"named by the character",
        "{said}"
    );
}

/// cr-ecm14-1: of two names of one text that both failed, the one that
/// has gone from the source by the retry is reported missing — the other,
/// found, does not answer for it. The reviewer's case: `dup` and the byte
/// `FF`, and `dup` and U+FFFD; the first removed during the wait. The
/// retry copied the second and exited 0, with the first never copied and
/// never mentioned.
#[cfg(unix)]
#[test]
fn a_name_that_has_gone_is_missing_though_another_of_its_text_was_found() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::create_dir_all(src.join("sub")).expect("mkdir src");
    fs::create_dir_all(&dst).expect("mkdir dst");
    let raw = OsStr::from_bytes(b"dup\xff");
    if fs::write(src.join("sub").join(raw), b"named by a byte").is_err() {
        eprintln!("this filesystem refuses a name that is not text: nothing to tell apart");
        return;
    }
    fs::write(src.join("sub/dup\u{fffd}"), b"named by the character").expect("the other");
    // A file where their directory is to be: neither can land.
    fs::write(dst.join("sub"), b"in the way").expect("block the directory");
    let counters = temp.path().join("counters.txt");
    let child = spawn(
        "copy",
        &["--retries", "1", "--retry-wait", "4"],
        &src,
        &dst,
        &counters,
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    // Both could land now — and one of them is no longer there to send.
    fs::remove_file(dst.join("sub")).expect("free the directory's place");
    fs::remove_file(src.join("sub").join(raw)).expect("remove the name that is not text");
    let output = finish(child);
    let said = format!("{}{}", stdout_of(&output), stderr_of(&output));
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1], "{said}");
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "a name the retry could not find is still a failure\n{said}"
    );
    assert!(said.contains("missing at retry"), "{said}");
    assert_eq!(
        fs::read(dst.join("sub/dup\u{fffd}")).expect("the one that was found"),
        b"named by the character",
        "{said}"
    );
    assert!(!dst.join("sub").join(raw).exists(), "{said}");
}
