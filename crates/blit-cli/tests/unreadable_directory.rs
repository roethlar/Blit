//! unreadable-dir-exit-0: a source directory that cannot be read is a
//! reported failure of that directory — on every route, through the real
//! binaries.
//!
//! `copy` exited 0 without what the directory held (a warning was all
//! that said it, and on a push the run failed with a count, exit 1). Now
//! each verb says it as it says an unreadable file: the rest lands, the
//! directory is in the run's failures by its own name, and the exit status
//! is 2 — except `move`, which keeps its source and refuses, as it does
//! for any file that did not land. A `mirror` lands the rest and deletes
//! nothing; it refused the whole run before. A retry pass tries the
//! directory again whole.
//!
//! Mode 000 does not stop a privileged reader: each test skips itself
//! then, saying so.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{cli_command, run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

const EXIT_PARTIAL_FAILURE: i32 = 2;

/// Gives every directory made unreadable its mode back, so the temporary
/// tree can be removed whatever the test did.
struct Unlock(Vec<PathBuf>);

impl Drop for Unlock {
    fn drop(&mut self) {
        // The last locked first: one locked inside another is reached then.
        for dir in self.0.iter().rev() {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
}

/// `ok/a`, `top` and `locked/b` (with `locked/deeper/d`) under `root`,
/// `locked` made unreadable. `None` when the run is privileged and reads
/// through mode 000 anyway.
fn tree_with_a_locked_directory(root: &Path) -> Option<Unlock> {
    fs::create_dir_all(root.join("ok")).unwrap();
    fs::create_dir_all(root.join("locked/deeper")).unwrap();
    fs::write(root.join("ok/a"), b"a").unwrap();
    fs::write(root.join("top"), b"top").unwrap();
    fs::write(root.join("locked/b"), b"b").unwrap();
    fs::write(root.join("locked/deeper/d"), b"d").unwrap();
    lock(&[root.join("locked")])
}

fn lock(dirs: &[PathBuf]) -> Option<Unlock> {
    for dir in dirs {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let unlock = Unlock(dirs.to_vec());
    if dirs.iter().any(|dir| fs::read_dir(dir).is_ok()) {
        eprintln!("skipping: running privileged, mode 000 does not block reads");
        return None;
    }
    Some(unlock)
}

/// The three ends a route can be made of: this machine's paths, daemon
/// A's module and daemon B's (B pulls from A for a daemon-to-daemon run).
struct Routes {
    ctx: TestContext,
    b: SpawnedDaemon,
}

impl Routes {
    fn new() -> Self {
        let ctx = TestContext::new();
        let b = ctx.spawn_second_daemon(
            "b",
            &DaemonOptions {
                delegation: true,
                ..Default::default()
            },
        );
        Self { ctx, b }
    }

    /// The source tree and destination of `route` for a case named `case`:
    /// where each is on disk, and how the command names it.
    fn ends(&self, route: &str, case: &str) -> (PathBuf, String, PathBuf, String) {
        let local = self.ctx.workspace.join("local");
        let a = &self.ctx.module_dir;
        let b = &self.b.module_dir;
        let at_a = |name: &str| format!("127.0.0.1:{}:/test/{name}/", self.ctx.daemon_port);
        let at_b = |name: &str| format!("127.0.0.1:{}:/test/{name}/", self.b.port);
        let src = format!("{case}-src");
        let dst = format!("{case}-dst");
        let on_disk =
            |root: &Path, name: &str| (root.join(name), format!("{}/", root.join(name).display()));
        match route {
            "local" => {
                let (s, sn) = on_disk(&local, &src);
                let (d, dn) = on_disk(&local, &dst);
                (s, sn, d, dn)
            }
            "push" => {
                let (s, sn) = on_disk(&local, &src);
                (s, sn, a.join(&dst), at_a(&dst))
            }
            "pull" => {
                let (d, dn) = on_disk(&local, &dst);
                (a.join(&src), at_a(&src), d, dn)
            }
            "daemon to daemon" => (a.join(&src), at_a(&src), b.join(&dst), at_b(&dst)),
            other => panic!("no route {other}"),
        }
    }
}

const ROUTES: [&str; 4] = ["local", "push", "pull", "daemon to daemon"];

fn blit(args: &[&str]) -> Output {
    let mut cmd = cli_command();
    cmd.args(args);
    run_with_timeout(cmd, Duration::from_secs(120))
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json_of(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("no JSON summary ({err}):\n{}", said(output)))
}

/// The failed entries a `--json` summary names, by their paths.
fn failed_paths(summary: &serde_json::Value) -> Vec<String> {
    let mut paths: Vec<String> = summary["failures"]
        .as_array()
        .expect("a failures list")
        .iter()
        .map(|failure| failure["relative_path"].as_str().unwrap().to_string())
        .collect();
    paths.sort();
    paths
}

/// `copy` on every route: the readable rest lands, the directory is the
/// run's one failure, by its name, and the exit status is 2. It was 0 on
/// three routes, with only a warning, and 1 on a push, naming no entry.
#[test]
fn copy_fails_an_unreadable_directory_on_every_route() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "copy");
        let Some(_unlock) = tree_with_a_locked_directory(&src) else {
            return;
        };
        let output = blit(&["copy", "--json", "--retries", "0", &src_named, &dst_named]);
        assert_eq!(
            output.status.code(),
            Some(EXIT_PARTIAL_FAILURE),
            "{route}: {}",
            said(&output)
        );
        let summary = json_of(&output);
        assert_eq!(summary["files_failed"], 1, "{route}: {summary}");
        assert_eq!(failed_paths(&summary), ["locked"], "{route}: {summary}");
        assert_eq!(
            fs::read(dst.join("ok/a")).unwrap(),
            b"a",
            "{route}: the rest landed"
        );
        assert!(!dst.join("locked/b").exists(), "{route}");
    }
}

/// `mirror` on every route lands the rest and deletes nothing — the
/// destination's own entries and what stands where the directory is — and
/// says the directory as `copy` does, exit 2. It refused the whole run
/// before, exit 1, with nothing copied.
#[test]
fn mirror_over_an_unreadable_directory_lands_the_rest_and_deletes_nothing() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "mirror");
        fs::create_dir_all(dst.join("locked")).unwrap();
        fs::write(dst.join("locked/b"), b"the destination's").unwrap();
        fs::write(dst.join("extraneous"), b"kept").unwrap();
        let Some(_unlock) = tree_with_a_locked_directory(&src) else {
            return;
        };
        let output = blit(&[
            "mirror",
            "--yes",
            "--json",
            "--retries",
            "0",
            &src_named,
            &dst_named,
        ]);
        assert_eq!(
            output.status.code(),
            Some(EXIT_PARTIAL_FAILURE),
            "{route}: {}",
            said(&output)
        );
        let summary = json_of(&output);
        assert_eq!(failed_paths(&summary), ["locked"], "{route}: {summary}");
        assert_eq!(
            fs::read(dst.join("ok/a")).unwrap(),
            b"a",
            "{route}: the rest landed"
        );
        assert_eq!(
            fs::read(dst.join("extraneous")).unwrap(),
            b"kept",
            "{route}"
        );
        assert_eq!(
            fs::read(dst.join("locked/b")).unwrap(),
            b"the destination's",
            "{route}"
        );
    }
}

/// `move` on every route keeps its whole source, and fails — as it does
/// for any file that did not land.
#[test]
fn move_keeps_its_source_when_a_directory_cannot_be_read() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, _dst, dst_named) = routes.ends(route, "move");
        let Some(unlock) = tree_with_a_locked_directory(&src) else {
            return;
        };
        let output = blit(&["move", "--yes", "--retries", "0", &src_named, &dst_named]);
        assert!(!output.status.success(), "{route}: {}", said(&output));
        drop(unlock);
        for kept in ["ok/a", "top", "locked/b", "locked/deeper/d"] {
            assert!(
                src.join(kept).exists(),
                "{route}: {kept} kept\n{}",
                said(&output)
            );
        }
    }
}

/// move-leftover-no-report: a move kept whole by a directory it could not
/// read reports the transfer it made as a copy does — the summary and the
/// block of what did not land, or under `--json` the one document, which
/// names the source as left, kept because a delivery failed — and then
/// refuses, on every route, with the status it had. It printed nothing on
/// standard output.
#[test]
fn a_move_kept_whole_reports_what_it_moved_on_every_route() {
    let routes = Routes::new();
    for json in [false, true] {
        for route in ROUTES {
            let case = format!("kept-{}", if json { "json" } else { "text" });
            let (src, src_named, dst, dst_named) = routes.ends(route, &case);
            let Some(unlock) = tree_with_a_locked_directory(&src) else {
                return;
            };
            let mut args = vec!["move", "--yes", "--retries", "0"];
            if json {
                args.push("--json");
            }
            args.extend([src_named.as_str(), dst_named.as_str()]);
            let output = blit(&args);
            let at = format!("{route}, {case}");
            assert_eq!(output.status.code(), Some(1), "{at}: {}", said(&output));
            assert_eq!(fs::read(dst.join("ok/a")).unwrap(), b"a", "{at}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            if json {
                let summary = json_of(&output);
                assert_eq!(summary["files_failed"], 1, "{at}: {summary}");
                assert_eq!(failed_paths(&summary), ["locked"], "{at}: {summary}");
                let left = summary["left_at_source"].as_array().expect("a list");
                assert_eq!(left.len(), 1, "{at}: {summary}");
                assert_eq!(left[0]["kind"], "deliveries_failed", "{at}: {summary}");
                assert!(
                    left[0]["path"].as_str().is_some_and(|path| path
                        .trim_end_matches('/')
                        .ends_with(&format!("{case}-src"))),
                    "{at}: {summary}"
                );
            } else {
                assert!(
                    stdout.contains("1 file(s) did not land at the destination:")
                        && stdout.contains("locked: "),
                    "{at}: the summary, and what did not land\n{}",
                    said(&output)
                );
            }
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("refusing to remove source"),
                "{at}: {}",
                said(&output)
            );
            drop(unlock);
            for kept in ["ok/a", "top", "locked/b"] {
                assert!(src.join(kept).exists(), "{at}: {kept} kept");
            }
        }
    }
}

/// The count is exact past the report's cap on names: three directories,
/// one named, three failed — and the exit status is the same.
#[test]
fn every_unreadable_directory_is_counted_past_the_cap_on_names() {
    let work = tempfile::tempdir().unwrap();
    let src = work.path().join("src");
    let dirs: Vec<PathBuf> = ["one", "two", "three"]
        .iter()
        .map(|d| src.join(d))
        .collect();
    for dir in &dirs {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("f"), b"f").unwrap();
    }
    fs::write(src.join("plain"), b"plain").unwrap();
    let Some(_unlock) = lock(&dirs) else {
        return;
    };
    let output = blit(&[
        "--diagnostics-scan-failure-name-cap",
        "1",
        "copy",
        "--json",
        "--retries",
        "0",
        &format!("{}/", src.display()),
        &format!("{}/", work.path().join("dst").display()),
    ]);
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "{}",
        said(&output)
    );
    let summary = json_of(&output);
    assert_eq!(summary["files_failed"], 3, "{summary}");
    assert_eq!(failed_paths(&summary).len(), 1, "one named: {summary}");
}

fn counter_seen(counters: &Path, event: &str) -> bool {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .any(|line| line.split_once(' ').is_some_and(|(name, _)| name == event))
}

/// Start `blit VERB --retries 1` (`verb`, with its own options) from
/// `src_named`, wait until its retry pass is about to run, unlock the
/// directory, and return how it ended.
fn freed_during_the_wait(
    verb: &[&str],
    dir: &Path,
    src_named: &str,
    dst_named: &str,
    counters: &Path,
) -> Output {
    freed_during_the_wait_with(verb, &[dir], &[], src_named, dst_named, counters)
}

/// [`freed_during_the_wait`], the run given `rules` besides, `dirs` all
/// freed.
fn freed_during_the_wait_with(
    verb: &[&str],
    dirs: &[&Path],
    rules: &[&str],
    src_named: &str,
    dst_named: &str,
    counters: &Path,
) -> Output {
    let mut cmd: Command = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.args(verb).args(["--retries", "1", "--retry-wait", "4"]);
    cmd.args(rules);
    cmd.arg(src_named).arg(dst_named);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit");
    let started = Instant::now();
    while !counter_seen(counters, "retry_wait_seconds") {
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "no retry wait began"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    for dir in dirs {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    child.wait_with_output().expect("wait for blit")
}

/// A retry pass tries the directory again whole: freed while the run
/// waits, all it holds lands — below it too — and the run ends well. A
/// retry's list named it and nothing below it, and the pass reported it
/// missing. Locally and from a daemon, whose scan reads the list.
#[test]
fn a_directory_freed_during_the_wait_lands_whole_on_the_retry() {
    let routes = Routes::new();
    for route in ["local", "pull"] {
        let (src, src_named, dst, dst_named) = routes.ends(route, "retry");
        let Some(_unlock) = tree_with_a_locked_directory(&src) else {
            return;
        };
        let counters = routes.ctx.workspace.join(format!("{route}-counters"));
        let output = freed_during_the_wait(
            &["copy", "--json"],
            &src.join("locked"),
            &src_named,
            &dst_named,
            &counters,
        );
        assert_eq!(output.status.code(), Some(0), "{route}: {}", said(&output));
        assert_eq!(json_of(&output)["files_failed"], 0, "{route}");
        assert_eq!(fs::read(dst.join("locked/b")).unwrap(), b"b", "{route}");
        assert_eq!(
            fs::read(dst.join("locked/deeper/d")).unwrap(),
            b"d",
            "{route}"
        );
    }
}

/// cr-r50-6: a move whose retry reads what its first pass could not, and
/// lands it, moves it all and ends well — on this machine as on a push, by
/// what is still failed once the retries are done and what its sessions
/// confirmed. A local move kept its whole source and exited 1 over its
/// first pass's list of what it could not read ("scan was incomplete"), the
/// retry's landing notwithstanding; a push moved it all.
///
/// pull-move-unread-dir-copies-nothing: and so on every route. A move
/// from a daemon asked for a complete scan: over the directory it copied
/// nothing, was refused, and never ran its retry pass.
#[test]
fn a_move_whose_retry_reads_what_its_first_pass_could_not_moves_it_all() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "move-retry");
        let Some(_unlock) = tree_with_a_locked_directory(&src) else {
            return;
        };
        let counters = routes.ctx.workspace.join(format!("{route}-move-counters"));
        let output = freed_during_the_wait(
            &["move", "--yes"],
            &src.join("locked"),
            &src_named,
            &dst_named,
            &counters,
        );
        assert_eq!(output.status.code(), Some(0), "{route}: {}", said(&output));
        for (name, body) in [
            ("ok/a", &b"a"[..]),
            ("top", b"top"),
            ("locked/b", b"b"),
            ("locked/deeper/d", b"d"),
        ] {
            assert_eq!(
                fs::read(dst.join(name)).unwrap(),
                body,
                "{route}: {name}\n{}",
                said(&output)
            );
        }
        assert!(
            !src.exists(),
            "{route}: the source went whole\n{}",
            said(&output)
        );
    }
}

/// pull-move-unread-dir-copies-nothing: a move over a directory that stays
/// locked through its retry lands the rest at the destination, keeps its
/// whole source and names the directory — on every route, one rule. A move
/// from a daemon copied nothing, and its retry pass never ran.
#[test]
fn a_move_over_a_directory_still_locked_lands_the_rest_and_keeps_its_source() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "move-locked");
        let Some(unlock) = tree_with_a_locked_directory(&src) else {
            return;
        };
        let counters = routes
            .ctx
            .workspace
            .join(format!("{route}-locked-counters"));
        let mut cmd = cli_command();
        cmd.arg("--diagnostics-counter-file").arg(&counters);
        cmd.args(["move", "--yes", "--retries", "1", "--retry-wait", "0"]);
        cmd.arg(&src_named).arg(&dst_named);
        let output = run_with_timeout(cmd, Duration::from_secs(120));
        assert!(!output.status.success(), "{route}: {}", said(&output));
        assert!(
            counter_seen(&counters, "retry_pass"),
            "{route}: the directory was tried again\n{}",
            said(&output)
        );
        for (name, body) in [("ok/a", &b"a"[..]), ("top", b"top")] {
            assert_eq!(
                fs::read(dst.join(name)).unwrap(),
                body,
                "{route}: {name} landed\n{}",
                said(&output)
            );
        }
        assert!(!dst.join("locked/b").exists(), "{route}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("locked: "),
            "{route}: the directory is named\n{}",
            said(&output)
        );
        drop(unlock);
        for kept in ["ok/a", "top", "locked/b", "locked/deeper/d"] {
            assert!(
                src.join(kept).exists(),
                "{route}: {kept} kept\n{}",
                said(&output)
            );
        }
    }
}

/// A directory whose name is not text is named by its bytes: freed during
/// the wait, the retry asks for it by them and lands what it holds — not
/// the other directory whose name has the same text.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_named_by_bytes_is_retried_by_its_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let work = tempfile::tempdir().unwrap();
    let src = work.path().join("src");
    let dst = work.path().join("dst");
    let locked = src.join(OsStr::from_bytes(b"dup\xff"));
    let sibling = src.join(OsStr::from_bytes(b"dup\xfe"));
    fs::create_dir_all(&locked).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(locked.join("inside"), b"its own").unwrap();
    fs::write(sibling.join("inside"), b"the sibling's").unwrap();
    let Some(_unlock) = lock(std::slice::from_ref(&locked)) else {
        return;
    };
    let counters = work.path().join("counters");
    let output = freed_during_the_wait(
        &["copy", "--json"],
        &locked,
        &format!("{}/", src.display()),
        &format!("{}/", dst.display()),
        &counters,
    );
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        fs::read(dst.join(OsStr::from_bytes(b"dup\xff/inside"))).unwrap(),
        b"its own"
    );
    assert_eq!(
        fs::read(dst.join(OsStr::from_bytes(b"dup\xfe/inside"))).unwrap(),
        b"the sibling's"
    );
}

/// cr-r49-1: a retry reads a directory freed during the wait by the run's
/// own rules — what the run's exclude and size rule leave out stays out —
/// on every route. The retry's list took the directory whole, the rules
/// bypassed: `locked/skip.secret` landed, and the run exited 0.
#[test]
fn a_directory_freed_during_the_wait_is_read_by_the_runs_own_rules() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "rules");
        fs::create_dir_all(src.join("locked/deeper")).unwrap();
        fs::write(src.join("kept.secret"), b"out").unwrap();
        fs::write(src.join("locked/b"), b"b").unwrap();
        fs::write(src.join("locked/skip.secret"), b"out").unwrap();
        fs::write(src.join("locked/big"), vec![b'x'; 100]).unwrap();
        fs::write(src.join("locked/deeper/d"), b"d").unwrap();
        let Some(_unlock) = lock(&[src.join("locked")]) else {
            return;
        };
        let counters = routes.ctx.workspace.join(format!("{route}-rules-counters"));
        let output = freed_during_the_wait_with(
            &["copy", "--json"],
            &[&src.join("locked")],
            &["--exclude", "*.secret", "--max-size", "10"],
            &src_named,
            &dst_named,
            &counters,
        );
        assert_eq!(output.status.code(), Some(0), "{route}: {}", said(&output));
        assert_eq!(json_of(&output)["files_failed"], 0, "{route}");
        assert_eq!(fs::read(dst.join("locked/b")).unwrap(), b"b", "{route}");
        assert_eq!(
            fs::read(dst.join("locked/deeper/d")).unwrap(),
            b"d",
            "{route}"
        );
        for out in ["kept.secret", "locked/skip.secret", "locked/big"] {
            assert!(
                !dst.join(out).exists(),
                "{route}: {out} is left out, as the run's rules say\n{}",
                said(&output)
            );
        }
    }
}

/// cr-r49-1: a `--files-from` line that names a directory selects what the
/// run's first pass selects for it — nothing below it: the directory is
/// reported not found, exit 2 — and its retry does exactly the same, on
/// every route. The retry's list took the directory whole: what it held
/// landed, listed or not, and the run exited 0.
#[test]
fn a_listed_directory_is_retried_as_the_first_pass_read_it() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "listed");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::write(src.join("dir/unlisted"), b"u").unwrap();
        fs::write(src.join("other"), b"o").unwrap();
        let list = routes.ctx.workspace.join(format!("{route}-list"));
        fs::write(&list, b"dir\n").unwrap();
        let list = list.display().to_string();
        let output = blit(&[
            "copy",
            "--json",
            "--retries",
            "1",
            "--retry-wait",
            "0",
            "--files-from",
            &list,
            &src_named,
            &dst_named,
        ]);
        assert_eq!(
            output.status.code(),
            Some(EXIT_PARTIAL_FAILURE),
            "{route}: {}",
            said(&output)
        );
        let summary = json_of(&output);
        assert_eq!(summary["files_failed"], 1, "{route}: {summary}");
        assert_eq!(failed_paths(&summary), ["dir"], "{route}: {summary}");
        assert!(
            !dst.join("dir/unlisted").exists(),
            "{route}: nothing the list does not name lands\n{}",
            said(&output)
        );
        assert!(!dst.join("other").exists(), "{route}");
        // LIST_JOBS rules 4 and 5: nor the directory — a line naming a
        // folder is not acted on until a folder is "the folder and
        // everything in it".
        assert!(
            !dst.join("dir").exists(),
            "{route}: the directory listed is not made\n{}",
            said(&output)
        );
    }
}

/// cr-r49-4: a directory freed during the wait that holds nothing the run
/// takes — only an empty directory, or only what the run's exclude leaves
/// out — is read, and the run ends well, on every route. The retry judged
/// it by what it found on the manifest below it, called it missing, and
/// exited 2.
#[test]
fn a_freed_directory_holding_nothing_the_run_takes_is_read() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named) = routes.ends(route, "holds-nothing");
        fs::create_dir_all(src.join("only-empty/empty")).unwrap();
        fs::create_dir_all(src.join("only-excluded")).unwrap();
        fs::write(src.join("only-excluded/x.secret"), b"out").unwrap();
        fs::write(src.join("top"), b"top").unwrap();
        let dirs = [src.join("only-empty"), src.join("only-excluded")];
        let Some(_unlock) = lock(&dirs) else {
            return;
        };
        let counters = routes
            .ctx
            .workspace
            .join(format!("{route}-nothing-counters"));
        let output = freed_during_the_wait_with(
            &["copy", "--json"],
            &[&dirs[0], &dirs[1]],
            &["--exclude", "*.secret"],
            &src_named,
            &dst_named,
            &counters,
        );
        assert_eq!(output.status.code(), Some(0), "{route}: {}", said(&output));
        assert_eq!(json_of(&output)["files_failed"], 0, "{route}");
        assert_eq!(fs::read(dst.join("top")).unwrap(), b"top", "{route}");
        assert!(!dst.join("only-excluded/x.secret").exists(), "{route}");
    }
}

/// cr-r49-4: a directory freed during the wait whose one child still
/// cannot be read is read; the child is the run's one failure, named, on
/// every route. Both were counted, the directory as missing.
#[test]
fn a_freed_directory_with_a_child_still_locked_fails_the_child_alone() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, _dst, dst_named) = routes.ends(route, "child-locked");
        fs::create_dir_all(src.join("locked/inner")).unwrap();
        fs::write(src.join("top"), b"top").unwrap();
        let (inner, locked) = (src.join("locked/inner"), src.join("locked"));
        let Some(_unlock) = lock(&[inner, locked.clone()]) else {
            return;
        };
        let counters = routes.ctx.workspace.join(format!("{route}-child-counters"));
        let output = freed_during_the_wait_with(
            &["copy", "--json"],
            &[&locked],
            &[],
            &src_named,
            &dst_named,
            &counters,
        );
        assert_eq!(
            output.status.code(),
            Some(EXIT_PARTIAL_FAILURE),
            "{route}: {}",
            said(&output)
        );
        let summary = json_of(&output);
        assert_eq!(summary["files_failed"], 1, "{route}: {summary}");
        assert_eq!(
            failed_paths(&summary),
            ["locked/inner"],
            "{route}: {summary}"
        );
    }
}

/// scan-entry-look-ends-run: `half/f` (and `half/sub/g`) under `root`, with
/// `ok/a` and `top`, `half` made readable and not searchable — it lists,
/// and every look at what it holds is refused. `None` when the run is
/// privileged and looks through anyway.
fn tree_with_entries_that_cannot_be_looked_at(root: &Path) -> Option<Unlock> {
    fs::create_dir_all(root.join("ok")).unwrap();
    fs::create_dir_all(root.join("half/sub")).unwrap();
    fs::write(root.join("ok/a"), b"a").unwrap();
    fs::write(root.join("top"), b"top").unwrap();
    fs::write(root.join("half/f"), b"f").unwrap();
    fs::write(root.join("half/sub/g"), b"g").unwrap();
    let half = root.join("half");
    fs::set_permissions(&half, fs::Permissions::from_mode(0o644)).unwrap();
    let unlock = Unlock(vec![half.clone()]);
    if fs::symlink_metadata(half.join("f")).is_ok() {
        eprintln!("skipping: running privileged, a look below mode 644 is not refused");
        return None;
    }
    Some(unlock)
}

/// scan-entry-look-ends-run: an entry the walk lists and cannot look at is
/// that entry's own failure, named, on every route — `copy` lands the
/// rest, exit 2; `mirror` lands the rest and deletes nothing; `move` keeps
/// its source. One such look ended the whole scan, and the run: exit 1,
/// nothing copied.
#[test]
fn an_entry_that_cannot_be_looked_at_fails_alone_on_every_route() {
    let routes = Routes::new();
    for route in ROUTES {
        for verb in ["copy", "mirror", "move"] {
            let case = format!("look-{verb}");
            let (src, src_named, dst, dst_named) = routes.ends(route, &case);
            fs::create_dir_all(&dst).unwrap();
            fs::write(dst.join("extraneous"), b"kept").unwrap();
            let Some(unlock) = tree_with_entries_that_cannot_be_looked_at(&src) else {
                return;
            };
            let mut args = vec![verb, "--json", "--retries", "0"];
            if verb != "copy" {
                args.push("--yes");
            }
            args.extend([src_named.as_str(), dst_named.as_str()]);
            let output = blit(&args);
            let at = format!("{route}, {verb}");
            if verb == "move" {
                assert!(!output.status.success(), "{at}: {}", said(&output));
                drop(unlock);
                for kept in ["ok/a", "top", "half/f", "half/sub/g"] {
                    assert!(
                        src.join(kept).exists(),
                        "{at}: {kept} kept\n{}",
                        said(&output)
                    );
                }
                continue;
            }
            assert_eq!(
                output.status.code(),
                Some(EXIT_PARTIAL_FAILURE),
                "{at}: {}",
                said(&output)
            );
            let summary = json_of(&output);
            assert_eq!(
                failed_paths(&summary),
                ["half/f", "half/sub"],
                "{at}: {summary}"
            );
            assert_eq!(summary["files_failed"], 2, "{at}: {summary}");
            assert_eq!(
                fs::read(dst.join("ok/a")).unwrap(),
                b"a",
                "{at}: the rest landed"
            );
            assert_eq!(fs::read(dst.join("top")).unwrap(), b"top", "{at}");
            assert_eq!(
                fs::read(dst.join("extraneous")).unwrap(),
                b"kept",
                "{at}: nothing deleted"
            );
        }
    }
}

/// scan-entry-look-ends-run: entries that could not be looked at are read
/// again on the retry, by the run's own rules, once they can be: freed
/// during the wait, what they hold lands and the run ends well.
#[test]
fn entries_that_could_not_be_looked_at_land_on_the_retry() {
    let routes = Routes::new();
    for route in ["local", "pull"] {
        let (src, src_named, dst, dst_named) = routes.ends(route, "look-retry");
        let Some(_unlock) = tree_with_entries_that_cannot_be_looked_at(&src) else {
            return;
        };
        let counters = routes.ctx.workspace.join(format!("{route}-look-counters"));
        let output = freed_during_the_wait_with(
            &["copy", "--json"],
            &[&src.join("half")],
            &[],
            &src_named,
            &dst_named,
            &counters,
        );
        assert_eq!(output.status.code(), Some(0), "{route}: {}", said(&output));
        assert_eq!(json_of(&output)["files_failed"], 0, "{route}");
        assert_eq!(fs::read(dst.join("half/f")).unwrap(), b"f", "{route}");
        assert_eq!(fs::read(dst.join("half/sub/g")).unwrap(), b"g", "{route}");
    }
}

/// check-unread-dir-silent: two trees for `check` under `root` — `s` and
/// `d`, every file at one time: `ok/a` the same on both sides, `ok/changed`
/// of another size, `locked/b` of another size (with `locked/deeper/d` the
/// same), `half/f` and `half/sub/g` the same.
fn two_trees_to_check(root: &Path) -> (PathBuf, PathBuf) {
    let (src, dst) = (root.join("s"), root.join("d"));
    for (tree, b, changed) in [(&src, "one", "short"), (&dst, "DIFFERENT", "much longer")] {
        for (rel, body) in [
            ("ok/a", "a"),
            ("ok/changed", changed),
            ("locked/b", b),
            ("locked/deeper/d", "d"),
            ("half/f", "f"),
            ("half/sub/g", "g"),
        ] {
            let path = tree.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            std::fs::set_times(
                &path,
                std::fs::FileTimes::new()
                    .set_modified(blit_core::wire_metadata::system_time_of(1_700_000_000)),
            )
            .unwrap();
        }
    }
    (src, dst)
}

/// `dir` made readable and not searchable: it lists, and every look at
/// what it holds is refused. `None` when the run is privileged.
fn unsearchable(dir: &Path) -> Option<Unlock> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o644)).unwrap();
    let unlock = Unlock(vec![dir.to_path_buf()]);
    if fs::read_dir(dir)
        .unwrap()
        .any(|entry| fs::symlink_metadata(entry.unwrap().path()).is_ok())
    {
        eprintln!("skipping: running privileged, a look below mode 644 is not refused");
        return None;
    }
    Some(unlock)
}

/// `blit check ARGS SRC/ DST/`.
fn check(args: &[&str], src: &Path, dst: &Path) -> Output {
    let (src, dst) = (format!("{}/", src.display()), format!("{}/", dst.display()));
    let mut all = vec!["check"];
    all.extend(args);
    all.extend([src.as_str(), dst.as_str()]);
    blit(&all)
}

/// The system's words for the refusal mode 000 and 644 meet.
fn denied() -> String {
    std::io::Error::from_raw_os_error(libc::EACCES).to_string()
}

/// What a `check --json` document says, each list sorted:
/// (matching, differing paths, missing on source, missing on destination,
/// errors as path and reason).
type Checked = (
    u64,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<(String, String)>,
);

fn checked(output: &Output) -> Checked {
    let summary = json_of(output);
    let texts = |key: &str| -> Vec<String> {
        let mut texts: Vec<String> = summary[key]
            .as_array()
            .unwrap_or_else(|| panic!("a {key} list: {summary}"))
            .iter()
            .map(|text| text.as_str().unwrap().to_string())
            .collect();
        texts.sort();
        texts
    };
    let mut differing: Vec<String> = summary["differing"]
        .as_array()
        .expect("a differing list")
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_string())
        .collect();
    differing.sort();
    let mut errors: Vec<(String, String)> = summary["errors"]
        .as_array()
        .expect("an errors list")
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_string(),
                pair[1].as_str().unwrap().to_string(),
            )
        })
        .collect();
    errors.sort();
    (
        summary["matching"].as_u64().unwrap(),
        differing,
        texts("missing_on_src"),
        texts("missing_on_dest"),
        errors,
    )
}

/// `check --json`, with and without `-c`: exit 2 ("a file could not be
/// compared") and the document `expected`.
fn check_says(case: &str, extra: &[&str], src: &Path, dst: &Path, expected: &Checked) {
    for hashing in [false, true] {
        let mut args = vec!["--json"];
        if hashing {
            args.push("-c");
        }
        args.extend(extra);
        let output = check(&args, src, dst);
        let at = format!("{case}, {args:?}");
        assert_eq!(output.status.code(), Some(2), "{at}: {}", said(&output));
        assert_eq!(&checked(&output), expected, "{at}: {}", said(&output));
    }
}

fn strings(texts: &[&str]) -> Vec<String> {
    texts.iter().map(ToString::to_string).collect()
}

/// check-unread-dir-silent: a directory `check` cannot read on BOTH sides
/// is an error of that directory on each — named by its path, with the
/// system's reason — the rest is compared (a difference elsewhere is still
/// found), the exit status is 2, and the summary never says "no
/// differences found". It said exactly that, exit 0, though what the two
/// directories held differed.
#[test]
fn check_names_a_directory_unreadable_on_both_sides_and_compares_the_rest() {
    let work = tempfile::tempdir().unwrap();
    let (src, dst) = two_trees_to_check(work.path());
    let Some(_unlock) = lock(&[src.join("locked"), dst.join("locked")]) else {
        return;
    };
    let errors = vec![
        (
            "locked".to_string(),
            format!("destination: cannot read this directory: {}", denied()),
        ),
        (
            "locked".to_string(),
            format!("source: cannot read this directory: {}", denied()),
        ),
    ];
    check_says(
        "both sides",
        &[],
        &src,
        &dst,
        &(3, strings(&["ok/changed"]), vec![], vec![], errors),
    );
    for hashing in [&[][..], &["-c"][..]] {
        let output = check(hashing, &src, &dst);
        let text = String::from_utf8_lossy(&output.stdout);
        let at = format!("text {hashing:?}");
        assert_eq!(output.status.code(), Some(2), "{at}: {}", said(&output));
        assert!(
            !text.contains("no differences found") && text.contains("could not be compared"),
            "{at}: {}",
            said(&output)
        );
        for side in ["source", "destination"] {
            let line = format!(
                "  ! locked: {side}: cannot read this directory: {}",
                denied()
            );
            assert!(text.contains(&line), "{at}: {line}\n{}", said(&output));
        }
        assert!(
            text.contains("  * ok/changed") && !text.contains("Missing on"),
            "{at}: {}",
            said(&output)
        );
    }
}

/// check-unread-dir-silent: a directory unreadable on the SOURCE only is
/// the source's error, and the files the destination holds in it are not
/// called missing on the source: they could not be compared. They were
/// listed as missing, exit 1, and `--json` had no error.
#[test]
fn check_names_a_directory_unreadable_on_the_source_only() {
    let work = tempfile::tempdir().unwrap();
    let (src, dst) = two_trees_to_check(work.path());
    let Some(_unlock) = lock(&[src.join("locked")]) else {
        return;
    };
    let errors = vec![(
        "locked".to_string(),
        format!("source: cannot read this directory: {}", denied()),
    )];
    check_says(
        "source only",
        &[],
        &src,
        &dst,
        &(3, strings(&["ok/changed"]), vec![], vec![], errors.clone()),
    );
    // `--one-way` asks what the destination lacks: what the source holds
    // there is not known, so the error stands.
    check_says(
        "source only, one way",
        &["--one-way"],
        &src,
        &dst,
        &(3, strings(&["ok/changed"]), vec![], vec![], errors),
    );
}

/// check-unread-dir-silent: a directory unreadable on the DESTINATION only
/// is the destination's error, and the source's files in it are not called
/// missing on the destination — with `--one-way` too, which asks about
/// them.
#[test]
fn check_names_a_directory_unreadable_on_the_destination_only() {
    let work = tempfile::tempdir().unwrap();
    let (src, dst) = two_trees_to_check(work.path());
    let Some(_unlock) = lock(&[dst.join("locked")]) else {
        return;
    };
    for one_way in [&[][..], &["--one-way"][..]] {
        let errors = vec![(
            "locked".to_string(),
            format!("destination: cannot read this directory: {}", denied()),
        )];
        check_says(
            "destination only",
            one_way,
            &src,
            &dst,
            &(3, strings(&["ok/changed"]), vec![], vec![], errors),
        );
    }
}

/// check-unread-dir-silent: with `--one-way`, which asks only what the
/// destination lacks or holds differently, a destination directory that
/// cannot be read and holds nothing of the source's is not asked about:
/// the trees match. Without `--one-way` it is the destination's error.
#[test]
fn check_one_way_asks_nothing_of_an_unreadable_directory_only_the_destination_has() {
    let work = tempfile::tempdir().unwrap();
    let (src, dst) = (work.path().join("s"), work.path().join("d"));
    for (path, body) in [
        (src.join("ok/a"), "a"),
        (dst.join("ok/a"), "a"),
        (dst.join("extra/e"), "e"),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        std::fs::set_times(
            &path,
            std::fs::FileTimes::new()
                .set_modified(blit_core::wire_metadata::system_time_of(1_700_000_000)),
        )
        .unwrap();
    }
    let Some(_unlock) = lock(&[dst.join("extra")]) else {
        return;
    };
    let output = check(&["--one-way", "--json"], &src, &dst);
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(checked(&output), (1, vec![], vec![], vec![], vec![]));
    check_says(
        "both ways",
        &[],
        &src,
        &dst,
        &(
            1,
            vec![],
            vec![],
            vec![],
            vec![(
                "extra".to_string(),
                format!("destination: cannot read this directory: {}", denied()),
            )],
        ),
    );
}

/// check-unread-dir-silent (the sweep's F17): a directory whose names can
/// be listed and whose entries cannot be looked at (mode 644) — each entry
/// is an error of its own on the side it is on, the rest is compared, and
/// nothing is called missing on the other. `check` stopped at the first
/// such entry (exit 1, `stat file …`), and then passed over them, calling
/// them missing.
#[test]
fn check_names_each_entry_it_cannot_look_at_on_either_side() {
    for side in ["source", "destination"] {
        let work = tempfile::tempdir().unwrap();
        let (src, dst) = two_trees_to_check(work.path());
        let half = if side == "source" { &src } else { &dst }.join("half");
        let Some(_unlock) = unsearchable(&half) else {
            return;
        };
        let errors = ["half/f", "half/sub"]
            .map(|path| {
                (
                    path.to_string(),
                    format!("{side}: cannot look at this entry: {}", denied()),
                )
            })
            .to_vec();
        check_says(
            side,
            &[],
            &src,
            &dst,
            &(
                2,
                strings(&["locked/b", "ok/changed"]),
                vec![],
                vec![],
                errors,
            ),
        );
    }
}
