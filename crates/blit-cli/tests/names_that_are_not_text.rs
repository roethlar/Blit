//! manifest-key-display-text (D-2026-11-24-1: a display string is never an
//! identity), with the real binaries on each of the four routes — local, a
//! push to a daemon, a pull from one, daemon to daemon — and on both byte
//! carriers of the routes that have two (the data plane, and in-stream with
//! `--force-grpc`).
//!
//! Two names that are not text can show as one text: `x` + byte `80` and
//! `x` + byte `81` are both `x` + U+FFFD. An entry is known by its exact
//! name — its text, and its bytes where its name is not text — so they are
//! two entries: both land, each with its own bytes, exit 0. Before, the
//! destination refused the second at manifest intake ("duplicate manifest
//! path"), and every need, record and failure named an entry by its text.
//!
//! Linux only: a file's name is bytes there (tmpfs, Btrfs and ext4 keep any
//! bytes). macOS refuses a name that is not UTF-8, so the case cannot arise
//! from a macOS source; Windows names are UTF-16.

#![cfg(all(unix, not(target_os = "macos")))]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonToDaemon,
}

const ROUTES: [Route; 4] = [
    Route::Local,
    Route::Push,
    Route::Pull,
    Route::DaemonToDaemon,
];

/// The carriers a route's bytes can ride: a local copy has one.
fn carriers(route: Route) -> &'static [&'static [&'static str]] {
    if route == Route::Local {
        &[&[]]
    } else {
        &[&[], &["--force-grpc"]]
    }
}

/// One route's two ends: where the source and the destination trees are on
/// this machine, how the command names them, and what keeps the daemons
/// alive.
struct Rig {
    route: Route,
    config_dir: PathBuf,
    src_dir: PathBuf,
    dst_dir: PathBuf,
    src_arg: String,
    dst_arg: String,
    _ctx: Option<TestContext>,
    _second: Option<SpawnedDaemon>,
    _tmp: Option<tempfile::TempDir>,
}

impl Rig {
    fn new(route: Route) -> Self {
        let with_slash = |path: &Path| format!("{}/", path.display());
        match route {
            Route::Local => {
                let tmp = tempfile::tempdir().expect("tempdir");
                let workspace = tmp.path().to_path_buf();
                let (src_dir, dst_dir) = (workspace.join("src"), workspace.join("dst"));
                fs::create_dir_all(&src_dir).unwrap();
                fs::create_dir_all(&dst_dir).unwrap();
                let config_dir = workspace.join("cli-config");
                fs::create_dir_all(&config_dir).unwrap();
                Rig {
                    route,
                    config_dir,
                    src_arg: with_slash(&src_dir),
                    dst_arg: with_slash(&dst_dir),
                    src_dir,
                    dst_dir,
                    _ctx: None,
                    _second: None,
                    _tmp: Some(tmp),
                }
            }
            Route::Push => {
                let ctx = TestContext::new();
                let src_dir = ctx.workspace.join("src");
                fs::create_dir_all(&src_dir).unwrap();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: with_slash(&src_dir),
                    dst_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    src_dir,
                    dst_dir: ctx.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                }
            }
            Route::Pull => {
                let ctx = TestContext::new();
                let dst_dir = ctx.workspace.join("dst");
                fs::create_dir_all(&dst_dir).unwrap();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: with_slash(&dst_dir),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir,
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                }
            }
            Route::DaemonToDaemon => {
                let ctx = TestContext::new();
                // The destination daemon pulls from the source daemon.
                let second = ctx.spawn_second_daemon(
                    "daemon_b",
                    &DaemonOptions {
                        delegation: true,
                        ..Default::default()
                    },
                );
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: format!("127.0.0.1:{}:/test/", second.port),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir: second.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: Some(second),
                    _tmp: None,
                }
            }
        }
    }

    fn blit(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
    }

    /// `blit VERB --yes --retries 0 [extra] SRC DST` — no retry pass: the
    /// main pass alone must do what is asked (a retry pass landed a name
    /// the main pass refused).
    fn run(&self, verb: &str, extra: &[&str]) -> std::process::Output {
        let mut args = vec![verb, "--yes", "--retries", "0"];
        args.extend_from_slice(extra);
        args.push(&self.src_arg);
        args.push(&self.dst_arg);
        self.blit(&args)
    }

    fn said(&self, output: &std::process::Output) -> String {
        format!(
            "{:?}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            self.route,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

/// The path of the name `name` — bytes, not text — under `root`.
fn at(root: &Path, name: &[u8]) -> PathBuf {
    root.join(OsStr::from_bytes(name))
}

/// A file of `bytes` at the name `name` under `root`, its parents made,
/// dated so every comparison copies it.
fn put(root: &Path, name: &[u8], bytes: &[u8]) {
    let path = at(root, name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    std::fs::set_times(
        &path,
        std::fs::FileTimes::new()
            .set_modified(blit_core::wire_metadata::system_time_of(1_700_000_000)),
    )
    .unwrap();
}

/// Bytes of `len`, a pattern of their own for each `seed`.
fn patterned(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Two MiB: a file sent by a record of its own, never packed with others.
const LARGE: usize = 2 * 1024 * 1024;

/// The tree every guard here begins from: two small files of one text
/// (packed together), two directories of one text with a file beneath each,
/// and two large files of one text (each its own record) — each name with
/// bytes of its own.
fn twins() -> Vec<(Vec<u8>, Vec<u8>)> {
    vec![
        (b"x\x80".to_vec(), b"the small file x80".to_vec()),
        (b"x\x81".to_vec(), b"the small file x81, longer".to_vec()),
        (b"d\x80/f".to_vec(), b"beneath d80".to_vec()),
        (b"d\x81/f".to_vec(), b"beneath d81".to_vec()),
        (b"L\x80".to_vec(), patterned(LARGE, 1)),
        (b"L\x81".to_vec(), patterned(LARGE, 2)),
    ]
}

/// Whether both ends of `rig` keep a name that is not text — a filesystem
/// that validates names (a strict casefold mount) refuses one. Said aloud
/// where they do not: the guard did not run there.
fn both_ends_keep_names_that_are_not_text(rig: &Rig) -> bool {
    for root in [&rig.src_dir, &rig.dst_dir] {
        let probe = at(root, b"probe\x80");
        if fs::write(&probe, b"probe").is_err() {
            eprintln!(
                "SKIPPED {:?}: {} refuses a name that is not text",
                rig.route,
                root.display()
            );
            return false;
        }
        fs::remove_file(&probe).unwrap();
    }
    true
}

fn plant(root: &Path, tree: &[(Vec<u8>, Vec<u8>)]) {
    for (name, bytes) in tree {
        put(root, name, bytes);
    }
}

/// Every name of `tree` stands at `root` with its own bytes.
fn assert_each_has_its_own_bytes(rig: &Rig, tree: &[(Vec<u8>, Vec<u8>)], what: &str) {
    for (name, bytes) in tree {
        let found = fs::read(at(&rig.dst_dir, name))
            .unwrap_or_else(|e| panic!("{what}: {:?} is not there: {e}", OsStr::from_bytes(name)));
        assert!(
            found == *bytes,
            "{what}: {:?} holds {} bytes that are not its own",
            OsStr::from_bytes(name),
            found.len()
        );
    }
}

/// The names `root` holds, each by its bytes, `/`-joined, files only.
fn files_under(root: &Path) -> Vec<Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// Two names of one text both land, each with its own bytes, exit 0 — small
/// and packed, large and streamed, a directory pair with files beneath —
/// on every route and both carriers.
#[test]
fn two_names_of_one_text_both_land_on_every_route_and_carrier() {
    for route in ROUTES {
        for carrier in carriers(route) {
            let rig = Rig::new(route);
            if !both_ends_keep_names_that_are_not_text(&rig) {
                continue;
            }
            let tree = twins();
            plant(&rig.src_dir, &tree);
            let output = rig.run("copy", carrier);
            let what = format!("{route:?} {carrier:?}");
            assert!(
                output.status.success(),
                "{what}: both names land, exit 0\n{}",
                rig.said(&output)
            );
            assert!(
                !String::from_utf8_lossy(&output.stderr).contains("duplicate manifest path"),
                "{what}: neither is refused as the other\n{}",
                rig.said(&output)
            );
            assert_each_has_its_own_bytes(&rig, &tree, &what);
            assert_eq!(
                files_under(&rig.dst_dir).len(),
                tree.len(),
                "{what}: and nothing else"
            );
        }
    }
}

/// `mirror` keeps both names and deletes neither; what the source no longer
/// has is deleted by its exact name — the twin of a name that stays is
/// another name.
#[test]
fn a_mirror_keeps_both_names_and_deletes_by_the_exact_name() {
    for route in ROUTES {
        let rig = Rig::new(route);
        if !both_ends_keep_names_that_are_not_text(&rig) {
            continue;
        }
        let tree = twins();
        plant(&rig.src_dir, &tree);
        put(&rig.dst_dir, b"extra", b"only at the destination");
        let output = rig.run("mirror", &[]);
        assert!(output.status.success(), "{}", rig.said(&output));
        assert_each_has_its_own_bytes(&rig, &tree, &format!("{route:?} mirror"));
        assert!(
            !rig.dst_dir.join("extra").exists(),
            "{route:?}: the mirror still deletes"
        );

        // The source loses one of each pair: the destination loses that
        // one, and keeps its twin.
        for gone in [&b"x\x81"[..], b"d\x81/f", b"L\x81"] {
            fs::remove_file(at(&rig.src_dir, gone)).unwrap();
        }
        fs::remove_dir(at(&rig.src_dir, b"d\x81")).unwrap();
        let output = rig.run("mirror", &[]);
        assert!(output.status.success(), "{}", rig.said(&output));
        let kept: Vec<(Vec<u8>, Vec<u8>)> = tree
            .iter()
            .filter(|(name, _)| !name.contains(&0x81))
            .cloned()
            .collect();
        assert_each_has_its_own_bytes(&rig, &kept, &format!("{route:?} second mirror"));
        assert_eq!(
            files_under(&rig.dst_dir),
            {
                let mut names: Vec<Vec<u8>> = kept.iter().map(|(name, _)| name.clone()).collect();
                names.sort();
                names
            },
            "{route:?}: the twin the source lost is deleted, and only it\n{}",
            rig.said(&output)
        );
    }
}

/// `--resume` onto partials of both names finishes each from its own
/// partial, with its own bytes.
#[test]
fn a_resume_onto_partials_of_both_names_finishes_each_with_its_own_bytes() {
    for route in ROUTES {
        for carrier in carriers(route) {
            let rig = Rig::new(route);
            if !both_ends_keep_names_that_are_not_text(&rig) {
                continue;
            }
            let tree = twins();
            plant(&rig.src_dir, &tree);
            // Each large name's partial: the first half of its own bytes.
            for (name, bytes) in &tree {
                if name.starts_with(b"L") {
                    let path = at(&rig.dst_dir, name);
                    fs::write(&path, &bytes[..LARGE / 2]).unwrap();
                }
            }
            let mut extra = vec!["--resume"];
            extra.extend_from_slice(carrier);
            let output = rig.run("copy", &extra);
            let what = format!("{route:?} {carrier:?} --resume");
            assert!(output.status.success(), "{what}\n{}", rig.said(&output));
            assert_each_has_its_own_bytes(&rig, &tree, &what);
        }
    }
}

/// A dry run says nothing of case for two names of one text: they differ in
/// their bytes, which no filesystem folds — and it says what it would copy,
/// both of them.
#[test]
fn a_dry_run_says_nothing_of_case_for_two_names_of_one_text() {
    let rig = Rig::new(Route::Local);
    if !both_ends_keep_names_that_are_not_text(&rig) {
        return;
    }
    let tree = twins();
    plant(&rig.src_dir, &tree);
    let output = rig.run("copy", &["--dry-run"]);
    assert!(output.status.success(), "{}", rig.said(&output));
    let said = rig.said(&output);
    assert!(
        !said.contains("differ only in case"),
        "two names of one text are said to differ only in case:\n{said}"
    );
    assert!(
        files_under(&rig.dst_dir).is_empty(),
        "a dry run writes nothing"
    );
}

/// `name` at the source made unreadable (`false`) or readable again.
fn readable(rig: &Rig, name: &[u8], yes: bool) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = if yes { 0o644 } else { 0o000 };
    fs::set_permissions(at(&rig.src_dir, name), fs::Permissions::from_mode(mode)).unwrap();
}

/// The bytes a JSON entry gives a name by: its `bytes` array where it has
/// one, its text's otherwise.
fn named_in_json(entry: &serde_json::Value, text_key: &str) -> Vec<u8> {
    match entry["bytes"].as_array() {
        Some(bytes) => bytes.iter().map(|b| b.as_u64().unwrap() as u8).collect(),
        None => entry[text_key].as_str().unwrap().as_bytes().to_vec(),
    }
}

/// The run this machine ran last.
fn last_run(rig: &Rig) -> serde_json::Value {
    let listed = rig.blit(&["jobs", "list", "--json"]);
    assert!(listed.status.success(), "{}", rig.said(&listed));
    let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    listing["jobs"][0].clone()
}

/// A log's events of `kind`, each by the name's escaped bytes where it has
/// them, its text otherwise.
fn logged(rig: &Rig, run_id: &str, kind: &str) -> Vec<String> {
    let log = rig.blit(&["jobs", "log", run_id, "--json"]);
    assert!(log.status.success(), "{}", rig.said(&log));
    let mut names: Vec<String> = String::from_utf8_lossy(&log.stdout)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["kind"] == kind)
        .map(|event| {
            event["raw"]
                .as_str()
                .or_else(|| event["path"].as_str())
                .unwrap()
                .to_string()
        })
        .collect();
    names.sort();
    names
}

/// One of two names of one text made to fail at the source (unreadable) is
/// failed as itself: `--json` names it by its bytes, never its twin; the
/// run's record and its log name it; the run's own retry pass sends it
/// alone; and `blit jobs retry` sends it alone — the twin that landed, since
/// changed at the source, is not sent again.
#[test]
fn one_of_two_names_that_fails_is_failed_reported_and_retried_as_itself() {
    let failing: [&[u8]; 2] = [b"x\x81", b"L\x81"];
    for route in ROUTES {
        let rig = Rig::new(route);
        if !both_ends_keep_names_that_are_not_text(&rig) {
            continue;
        }
        let tree = twins();
        plant(&rig.src_dir, &tree);
        for name in failing {
            readable(&rig, name, false);
        }
        let output = rig.blit(&[
            "copy",
            "--yes",
            "--retries",
            "1",
            "--retry-wait",
            "0",
            "--json",
            &rig.src_arg,
            &rig.dst_arg,
        ]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{route:?}: the two fail, exit 2\n{}",
            rig.said(&output)
        );
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{route:?}: not JSON ({e})\n{}", rig.said(&output)));
        assert_eq!(doc["files_failed"], 2, "{route:?}: {doc}");
        let mut failed: Vec<Vec<u8>> = doc["failures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| named_in_json(entry, "relative_path"))
            .collect();
        failed.sort();
        assert_eq!(
            failed,
            [b"L\x81".to_vec(), b"x\x81".to_vec()],
            "{route:?}: --json names the ones that failed, by their bytes: {doc}"
        );
        // What landed is the twins'.
        let landed: Vec<(Vec<u8>, Vec<u8>)> = tree
            .iter()
            .filter(|(name, _)| !failing.contains(&name.as_slice()))
            .cloned()
            .collect();
        assert_each_has_its_own_bytes(&rig, &landed, &format!("{route:?} first run"));
        for name in failing {
            assert!(
                !at(&rig.dst_dir, name).exists(),
                "{route:?}: {:?} did not land",
                OsStr::from_bytes(name)
            );
        }

        // The run's record names them, by their bytes.
        let run = last_run(&rig);
        let run_id = run["run_id"].as_str().unwrap().to_string();
        assert_eq!(run["files_failed"], 2, "{route:?}: {run}");
        // Its log: each landed twin copied — or, by the source, sent — once,
        // in the main pass alone; each failing name failed, by its bytes,
        // in the main pass and in the retry pass, which sent nothing else.
        let failed_logged = logged(&rig, &run_id, "file-failed");
        assert!(
            !failed_logged.is_empty()
                && failed_logged
                    .iter()
                    .all(|name| name == "L\\x81" || name == "x\\x81"),
            "{route:?}: the log names only the ones that failed: {failed_logged:?}"
        );
        for name in ["x\\x81", "L\\x81"] {
            assert!(
                failed_logged.iter().any(|logged| logged == name),
                "{route:?}: the log names {name} as failed: {failed_logged:?}"
            );
        }
        // A push's log is the sending end's; the others' the receiving end's
        // (daemon to daemon, the command's log names no file: skipped).
        let moved_kind = if route == Route::Push {
            "file-sent"
        } else {
            "file-copied"
        };
        // The run's own retry pass was given the two, and only them: what
        // landed in the main pass is logged moved once — not again — and
        // neither of the two is.
        let moved = logged(&rig, &run_id, moved_kind);
        assert!(
            route == Route::DaemonToDaemon || !moved.is_empty(),
            "{route:?}: the command's log names what it moved"
        );
        if !moved.is_empty() {
            assert_eq!(
                moved.iter().filter(|name| *name == "x\\x80").count(),
                1,
                "{route:?}: the twin that landed moved once, not again in the retry pass: \
                 {moved:?}"
            );
            assert!(
                !moved
                    .iter()
                    .any(|name| name == "x\\x81" || name == "L\\x81"),
                "{route:?}: {moved:?}"
            );
        }

        // `blit jobs retry` sends the two alone: the twin that landed has
        // changed at the source since, and is not sent again.
        for name in failing {
            readable(&rig, name, true);
        }
        put(
            &rig.src_dir,
            b"x\x80",
            b"changed at the source since the run",
        );
        let retried = rig.blit(&["jobs", "retry", &run_id]);
        assert!(
            retried.status.success(),
            "{route:?}\n{}",
            rig.said(&retried)
        );
        assert_each_has_its_own_bytes(&rig, &tree, &format!("{route:?} after jobs retry"));
        let retry = last_run(&rig);
        assert_eq!(retry["files_copied"], 2, "{route:?}: {retry}");
    }
}

/// TRANSFER_RULINGS T2's claims: two names of one text are two names — no
/// clash where they are two files at the destination (every guard above),
/// and one clash, both names exact, where they ARE one file there: the
/// destination's second name a hard link to the first's.
#[test]
fn two_names_of_one_text_are_one_file_only_where_they_are_one_file() {
    for route in ROUTES {
        let rig = Rig::new(route);
        if !both_ends_keep_names_that_are_not_text(&rig) {
            continue;
        }
        put(&rig.src_dir, b"x\x80", b"the source's x80");
        put(&rig.src_dir, b"x\x81", b"the source's x81");
        let first = at(&rig.dst_dir, b"x\x80");
        fs::write(&first, b"old").unwrap();
        std::fs::set_times(
            &first,
            std::fs::FileTimes::new()
                .set_modified(blit_core::wire_metadata::system_time_of(1_600_000_000)),
        )
        .unwrap();
        fs::hard_link(&first, at(&rig.dst_dir, b"x\x81")).unwrap();
        let output = rig.run("copy", &["--json"]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{route:?}: one clash, exit 2\n{}",
            rig.said(&output)
        );
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{route:?}: not JSON ({e})\n{}", rig.said(&output)));
        let entries = doc["clashes"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{route:?}: {doc}");
        let mut pair = vec![
            named_in_json(&entries[0]["relative_path"], "path"),
            named_in_json(&entries[0]["same_file_as"], "path"),
        ];
        pair.sort();
        assert_eq!(
            pair,
            [b"x\x80".to_vec(), b"x\x81".to_vec()],
            "{route:?}: the clash names both, by their bytes: {doc}"
        );
        // The file holds the bytes of the name that won, and only it.
        let held = fs::read(&first).unwrap();
        assert!(
            held == b"the source's x80" || held == b"the source's x81",
            "{route:?}: {held:?}"
        );
    }
}

/// `blit check` of two trees holding two names of one text compares each
/// name with its own: the same trees match; one name's bytes changed is one
/// difference, of that name.
#[test]
fn check_compares_each_name_with_its_own() {
    let rig = Rig::new(Route::Local);
    if !both_ends_keep_names_that_are_not_text(&rig) {
        return;
    }
    let tree = twins();
    plant(&rig.src_dir, &tree);
    let output = rig.run("copy", &[]);
    assert!(output.status.success(), "{}", rig.said(&output));
    let check = |extra: &[&str]| {
        let mut args = vec!["check", "--json"];
        args.extend_from_slice(extra);
        args.push(&rig.src_arg);
        args.push(&rig.dst_arg);
        let output = rig.blit(&args);
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("not JSON ({e})\n{}", rig.said(&output)));
        (output.status.code(), doc)
    };
    let (code, doc) = check(&["--checksum"]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["matching"], tree.len(), "{doc}");
    // The same size, other bytes, the same time: only the hash tells.
    let changed = at(&rig.dst_dir, b"x\x81");
    let when = fs::metadata(&changed).unwrap().modified().unwrap();
    let mut bytes = fs::read(&changed).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&changed, &bytes).unwrap();
    std::fs::set_times(&changed, std::fs::FileTimes::new().set_modified(when)).unwrap();
    let (code, doc) = check(&["--checksum"]);
    assert_eq!(code, Some(1), "{doc}");
    assert_eq!(doc["matching"], tree.len() - 1, "{doc}");
    assert_eq!(doc["differing"].as_array().unwrap().len(), 1, "{doc}");
}
