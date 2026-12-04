//! TREE_FIDELITY slice 3 (D1–D4, D7, D9–D11): directories are carried — the
//! empty ones too — with the real binaries on each of the four routes: local,
//! a push to a daemon, a pull from one, and daemon to daemon.
//!
//! Before, a transfer carried regular files alone: a directory was at the
//! destination only as some file's parent, so an empty one never arrived,
//! and `mirror` removed an empty directory both sides had.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

const EXIT_PARTIAL_FAILURE: i32 = 2;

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

/// One route's two ends: where the source and destination trees are on this
/// machine, how the command names them, and what keeps the daemons alive.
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
    /// Both trees beneath `name/` at each end, so one daemon serves several
    /// cases.
    fn new(route: Route) -> Self {
        let with_slash = |path: &Path| format!("{}/", path.display());
        match route {
            Route::Local => {
                let tmp = tempfile::tempdir().expect("tempdir");
                let workspace = tmp.path().to_path_buf();
                let config_dir = workspace.join("cli-config");
                fs::create_dir_all(&config_dir).unwrap();
                Rig {
                    route,
                    config_dir,
                    src_arg: with_slash(&workspace.join("src")),
                    dst_arg: with_slash(&workspace.join("dst")),
                    src_dir: workspace.join("src"),
                    dst_dir: workspace.join("dst"),
                    _ctx: None,
                    _second: None,
                    _tmp: Some(tmp),
                }
            }
            Route::Push => {
                let ctx = TestContext::new();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: with_slash(&ctx.workspace.join("src")),
                    dst_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    src_dir: ctx.workspace.join("src"),
                    dst_dir: ctx.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                }
            }
            Route::Pull => {
                let ctx = TestContext::new();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: with_slash(&ctx.workspace.join("dst")),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir: ctx.workspace.join("dst"),
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                }
            }
            Route::DaemonToDaemon => {
                let ctx = TestContext::new();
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

    /// The case `name`'s two trees: `(source, destination)` on this machine,
    /// made empty, and how the command names them.
    fn case(&self, name: &str) -> (PathBuf, PathBuf, String, String) {
        let (src, dst) = (self.src_dir.join(name), self.dst_dir.join(name));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        (
            src,
            dst,
            format!("{}{name}/", self.src_arg),
            format!("{}{name}/", self.dst_arg),
        )
    }

    /// The daemon that is the destination, as `jobs list` names it — a
    /// push's and daemon to daemon's; none for a local copy or a pull.
    fn destination_daemon(&self) -> Option<String> {
        match self.route {
            Route::Push | Route::DaemonToDaemon => {
                let host = self.dst_arg.rsplit_once(":/").map(|(host, _)| host)?;
                Some(host.to_string())
            }
            Route::Local | Route::Pull => None,
        }
    }

    fn blit(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
    }

    /// `blit VERB --yes --retries 0 [extra] SRC DST`.
    fn run(&self, verb: &str, extra: &[&str], src: &str, dst: &str) -> Output {
        let mut args = vec![verb, "--yes", "--retries", "0"];
        args.extend_from_slice(extra);
        args.push(src);
        args.push(dst);
        self.blit(&args)
    }

    fn said(&self, output: &Output) -> String {
        format!(
            "{:?}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            self.route,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn json(&self, output: &Output) -> serde_json::Value {
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("no JSON summary ({error}): {}", self.said(output)))
    }

    /// `blit copy --yes --json --retries 1 --retry-wait 4 SRC DST`, started,
    /// counting into `counters`; once its retry wait has begun,
    /// `meanwhile`. How it ended, and whether a retry wait began at all.
    fn copy_retrying(
        &self,
        src: &str,
        dst: &str,
        counters: &Path,
        meanwhile: impl FnOnce(),
    ) -> (Output, bool) {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir")
            .arg(&self.config_dir)
            .arg("--diagnostics-counter-file")
            .arg(counters)
            .args([
                "copy",
                "--yes",
                "--json",
                "--retries",
                "1",
                "--retry-wait",
                "4",
                src,
                dst,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn blit");
        let started = Instant::now();
        let waited = loop {
            if counter_seen(counters, "retry_wait_seconds") {
                break true;
            }
            if child.try_wait().expect("wait for blit").is_some() {
                break false;
            }
            if started.elapsed() > Duration::from_secs(120) {
                let _ = child.kill();
                panic!("{:?}: neither a retry wait nor an end", self.route);
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        if waited {
            meanwhile();
        }
        (child.wait_with_output().expect("wait for blit"), waited)
    }

    /// The run this machine recorded last, by its ID.
    fn last_run(&self) -> String {
        let listed = self.blit(&["jobs", "list", "--json"]);
        let listing: serde_json::Value = serde_json::from_slice(&listed.stdout)
            .unwrap_or_else(|error| panic!("jobs list ({error}): {}", self.said(&listed)));
        listing["jobs"][0]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("a recorded run: {listing}"))
            .to_string()
    }
}

/// Whether the `--diagnostics-counter-file` `counters` has counted `event`.
fn counter_seen(counters: &Path, event: &str) -> bool {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .any(|line| line.split_once(' ').is_some_and(|(name, _)| name == event))
}

/// The one failure a `--json` summary names at `path`.
fn failure_at(summary: &serde_json::Value, path: &str) -> serde_json::Value {
    summary["failures"]
        .as_array()
        .expect("a failures list")
        .iter()
        .find(|failure| failure["relative_path"] == path)
        .unwrap_or_else(|| panic!("no failure at {path}: {summary}"))
        .clone()
}

/// Every directory below `root`, sorted, by its path below it.
fn directories_below(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut walk = vec![root.to_path_buf()];
    while let Some(at) = walk.pop() {
        for entry in fs::read_dir(&at).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                let path = entry.path();
                found.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
                walk.push(path);
            }
        }
    }
    found.sort();
    found
}

/// The paths of the failures a `--json` summary names.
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

/// AC-1 (directories, D2, D9): an empty directory, a directory holding only
/// an empty directory, and a directory of files arrive on every route; the
/// summary counts the directories made beside the files, as text and in
/// `--json`; copied again, nothing is to do.
#[test]
fn directories_the_empty_ones_too_arrive_on_every_route_and_are_counted() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("tree");
        for dir in ["empty", "only/inner", "full/deep", "with space"] {
            fs::create_dir_all(src.join(dir)).unwrap();
        }
        fs::write(src.join("full/deep/f.txt"), b"f").unwrap();
        fs::write(src.join("top.txt"), b"top").unwrap();

        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            directories_below(&dst),
            [
                "empty",
                "full",
                "full/deep",
                "only",
                "only/inner",
                "with space"
            ],
            "{what}"
        );
        let summary = rig.json(&output);
        assert_eq!(summary["files_transferred"], 2, "{what}");
        assert_eq!(summary["directories_made"], 6, "{what}");
        assert_eq!(fs::read(dst.join("full/deep/f.txt")).unwrap(), b"f");
        // A daemon's record of the job says it too, as the summary did.
        if let Some(host) = rig.destination_daemon() {
            let listed = rig.blit(&["jobs", "list", "--json", &host]);
            let state: serde_json::Value = serde_json::from_slice(&listed.stdout)
                .unwrap_or_else(|error| panic!("jobs list ({error}): {}", rig.said(&listed)));
            let made: Vec<u64> = state["recent"]
                .as_array()
                .unwrap_or_else(|| panic!("a recent list: {state}"))
                .iter()
                .filter_map(|record| record["directories_made"].as_u64())
                .collect();
            assert!(made.contains(&6), "the daemon's record: {state}");
        }

        // Again: nothing to do, nothing made.
        let again = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&again);
        assert_eq!(again.status.code(), Some(0), "{what}");
        let summary = rig.json(&again);
        assert_eq!(summary["files_transferred"], 0, "{what}");
        assert_eq!(summary["directories_made"], 0, "{what}");

        // The text summary says it, beside the files.
        let (src2, _, src_arg2, dst_arg2) = rig.case("text");
        fs::create_dir_all(src2.join("a/b")).unwrap();
        let text = rig.run("copy", &[], &src_arg2, &dst_arg2);
        let what = rig.said(&text);
        assert_eq!(text.status.code(), Some(0), "{what}");
        assert!(
            String::from_utf8_lossy(&text.stdout).contains("Directories made: 2"),
            "{what}"
        );
    }
}

/// AC-2's last clause (D3): a source that is an empty directory, copied to a
/// destination that is not there, makes it, exit 0, and says the source was
/// empty — on every route.
#[test]
fn an_empty_source_makes_a_destination_that_is_not_there_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        fs::create_dir_all(rig.src_dir.join("nothing")).unwrap();
        fs::create_dir_all(&rig.dst_dir).unwrap();
        let dst = rig.dst_dir.join("not/yet");
        assert!(!dst.exists());
        let output = rig.run(
            "copy",
            &[],
            &format!("{}nothing/", rig.src_arg),
            &format!("{}not/yet/", rig.dst_arg),
        );
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert!(dst.is_dir(), "the destination is made\n{what}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Source is empty"),
            "and the report says the source was empty\n{what}"
        );
    }
}

/// AC-3 (D4): under a filter, which directories are made — on every route.
#[test]
fn a_filter_carries_the_directories_the_run_selects_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let tree = |src: &Path| {
            for dir in ["photos/sub", "docs", "empty", "cache"] {
                fs::create_dir_all(src.join(dir)).unwrap();
            }
            for file in [
                "photos/x.jpg",
                "photos/sub/y.jpg",
                "docs/readme.txt",
                "cache/z.jpg",
            ] {
                fs::write(src.join(file), b"x").unwrap();
            }
        };

        // An exclude of a directory: not made.
        let (src, dst, src_arg, dst_arg) = rig.case("excluded");
        tree(&src);
        let output = rig.run("copy", &["--exclude", "cache"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            directories_below(&dst),
            ["docs", "empty", "photos", "photos/sub"],
            "{what}"
        );

        // An include: the directories on the way to a `.jpg`, and the one
        // physically empty; one holding only other files is not made.
        let (src, dst, src_arg, dst_arg) = rig.case("included");
        tree(&src);
        let output = rig.run("copy", &["--include", "*.jpg"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            directories_below(&dst),
            ["cache", "empty", "photos", "photos/sub"],
            "{what}"
        );

        // A list that names nothing sends nothing — LIST_JOBS slice 2: its
        // job, run at once, holds no entry; and a list through a daemon is
        // refused (not taken there yet), nothing made.
        let (src, dst, src_arg, dst_arg) = rig.case("listed");
        tree(&src);
        let list = rig.config_dir.join("empty-list");
        fs::write(&list, b"").unwrap();
        let list = list.display().to_string();
        let output = rig.run(
            "copy",
            &["--now", "--files-from", &list],
            &src_arg,
            &dst_arg,
        );
        let what = rig.said(&output);
        let refused = !matches!(route, Route::Local);
        assert_eq!(
            output.status.code(),
            Some(if refused { 1 } else { 0 }),
            "{what}"
        );
        assert_eq!(
            what.contains("is taken between two local paths only"),
            refused,
            "{what}"
        );
        assert!(directories_below(&dst).is_empty(), "{what}");
    }
}

/// AC-3 (D4): a directory that cannot be read is reported, exit 2 — no
/// directory's entry — and under `mirror` its counterpart is untouched, on
/// every route. Unix: a directory this process may not read.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_read_is_reported_and_its_counterpart_kept() {
    use std::os::unix::fs::PermissionsExt as _;
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("locked");
        fs::create_dir_all(src.join("locked")).unwrap();
        fs::write(src.join("locked/hidden.txt"), b"h").unwrap();
        fs::write(src.join("ok.txt"), b"ok").unwrap();
        fs::create_dir_all(dst.join("locked/kept")).unwrap();
        fs::write(dst.join("locked/kept/own.txt"), b"keep me").unwrap();
        fs::create_dir_all(dst.join("gone_only_if_complete")).unwrap();
        fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let refused = fs::read_dir(src.join("locked")).is_err();
        if refused {
            let output = rig.run("mirror", &["--json"], &src_arg, &dst_arg);
            let what = rig.said(&output);
            assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
            assert_eq!(
                fs::read(dst.join("locked/kept/own.txt")).unwrap(),
                b"keep me",
                "{what}"
            );
            assert!(
                dst.join("gone_only_if_complete").is_dir(),
                "deletes nothing\n{what}"
            );
            assert_eq!(fs::read(dst.join("ok.txt")).unwrap(), b"ok", "{what}");
        } else {
            eprintln!("SKIPPED {route:?}: this process reads what it may not");
        }
        fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// AC-4 (directories, D10): an empty directory both sides have stays; one
/// only the destination has goes; one only the source has is made — on
/// every route.
#[test]
fn a_mirror_keeps_the_sources_directories_and_removes_its_own_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("mirrored");
        fs::create_dir_all(src.join("both/inner")).unwrap();
        fs::create_dir_all(src.join("source_only")).unwrap();
        fs::write(src.join("f.txt"), b"f").unwrap();
        fs::create_dir_all(dst.join("both/inner")).unwrap();
        fs::create_dir_all(dst.join("dest_only/deeper")).unwrap();
        let output = rig.run("mirror", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            directories_below(&dst),
            ["both", "both/inner", "source_only"],
            "{what}"
        );
        // Again: nothing to do.
        let again = rig.run("mirror", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&again);
        assert_eq!(again.status.code(), Some(0), "{what}");
        let summary = rig.json(&again);
        assert_eq!(summary["files_transferred"], 0, "{what}");
        assert_eq!(summary["directories_made"], 0, "{what}");
        assert_eq!(
            directories_below(&dst),
            ["both", "both/inner", "source_only"],
            "{what}"
        );
    }
}

/// AC-5 (directory and file, D7): a file where the source has a directory,
/// and a directory where the source has a file — under `copy` and `mirror`,
/// with an excluded child, with `--ignore-existing`, and (locally) under
/// `--dry-run`: the directory's entry fails and is said, exit 2; nothing is
/// replaced, and what stands in the way is not deleted — on every route.
#[test]
fn what_stands_where_the_source_has_a_directory_fails_it_and_is_kept_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let mut cases: Vec<(&str, Vec<&str>)> = vec![
            ("copy", vec![]),
            ("mirror", vec![]),
            ("copy", vec!["--ignore-existing"]),
            ("mirror", vec!["--exclude", "skipped.txt"]),
        ];
        if route == Route::Local {
            cases.push(("copy", vec!["--dry-run"]));
            cases.push(("mirror", vec!["--dry-run"]));
        }
        for (at, (verb, extra)) in cases.into_iter().enumerate() {
            let (src, dst, src_arg, dst_arg) = rig.case(&format!("way{at}"));
            fs::create_dir_all(src.join("was_file/inner")).unwrap();
            fs::write(src.join("was_file/inner/c.txt"), b"c").unwrap();
            fs::write(src.join("was_dir"), b"the source's file").unwrap();
            fs::write(src.join("fine.txt"), b"fine").unwrap();
            fs::write(dst.join("was_file"), b"the destination's file").unwrap();
            fs::create_dir_all(dst.join("was_dir")).unwrap();
            fs::write(dst.join("was_dir/kept.txt"), b"kept").unwrap();
            fs::write(dst.join("was_dir/skipped.txt"), b"skipped").unwrap();
            let mut args = vec!["--json"];
            args.extend(extra.iter().copied());
            let output = rig.run(verb, &args, &src_arg, &dst_arg);
            let what = format!("{verb} {extra:?}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
            assert_eq!(
                fs::read(dst.join("was_file")).unwrap(),
                b"the destination's file",
                "a file is never replaced by a directory\n{what}"
            );
            assert_eq!(
                fs::read(dst.join("was_dir/kept.txt")).unwrap(),
                b"kept",
                "a directory is never replaced\n{what}"
            );
            assert_eq!(
                fs::read(dst.join("was_dir/skipped.txt")).unwrap(),
                b"skipped"
            );
            let summary = rig.json(&output);
            let failed = failed_paths(&summary);
            assert!(failed.contains(&"was_file".to_string()), "{what}");
            // Said as a directory's, by the kind it carries.
            let said_as = summary["failures"]
                .as_array()
                .unwrap()
                .iter()
                .find(|failure| failure["relative_path"] == "was_file")
                .unwrap()
                .clone();
            assert_eq!(said_as["directory"], true, "{what}");
            if !extra.contains(&"--dry-run") {
                assert_eq!(fs::read(dst.join("fine.txt")).unwrap(), b"fine", "{what}");
            }
        }
    }
}

/// D8 (T2), the folding run's question: a source holding `Album/` and
/// `album/` — two directories where names keep case — copied to a
/// destination that folds case (APFS, NTFS; on Linux a casefold mount,
/// `scripts/linux/fold-run.sh`) makes ONE directory there, and both merge
/// into it: no failure, exit 0, each file of both beneath it. Where the
/// destination keeps case, two directories. Asked of the disk, never
/// assumed. The source is kept in the build's own scratch, which keeps
/// case, so that a destination in a folding TMPDIR meets two names; locally
/// and in a push (the other routes' sources are a daemon's module, in TMPDIR).
#[test]
fn two_directory_names_of_one_spelling_where_case_folds_are_one_directory() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("scratch");
    for route in [Route::Local, Route::Push] {
        let rig = Rig::new(route);
        let src = scratch.path().join(format!("{route:?}"));
        fs::create_dir_all(&src).unwrap();
        if fs::create_dir(src.join("Album")).is_err() || fs::create_dir(src.join("album")).is_err()
        {
            eprintln!("SKIPPED {route:?}: the source folds case itself");
            continue;
        }
        let (_, dst, _, dst_arg) = rig.case("folded");
        fs::create_dir_all(src.join("Album/empty")).unwrap();
        fs::write(src.join("Album/one.txt"), b"1").unwrap();
        fs::write(src.join("album/two.txt"), b"2").unwrap();
        fs::write(dst.join("probe"), b"").unwrap();
        let folds = dst.join("PROBE").exists();
        fs::remove_file(dst.join("probe")).unwrap();
        let src_arg = format!("{}/", src.display());
        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = format!("folds {folds}: {}", rig.said(&output));
        assert_eq!(output.status.code(), Some(0), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["files_failed"], 0, "{what}");
        assert_eq!(fs::read(dst.join("Album/one.txt")).unwrap(), b"1", "{what}");
        assert_eq!(fs::read(dst.join("album/two.txt")).unwrap(), b"2", "{what}");
        assert!(dst.join("Album/empty").is_dir(), "{what}");
        let top: Vec<String> = directories_below(&dst)
            .into_iter()
            .filter(|dir| !dir.contains('/'))
            .collect();
        if folds {
            assert_eq!(
                top.len(),
                1,
                "one directory where case folds: {top:?}\n{what}"
            );
            assert_eq!(summary["directories_made"], 2, "{what}");
        } else {
            assert_eq!(top, ["Album", "album"], "{what}");
            assert_eq!(summary["directories_made"], 3, "{what}");
        }
    }
}
/// D7 (a retry): a directory's entry that failed — a file stood at its name
/// — and was freed while the run waited is made by the retry, which asks
/// for it as the directory it is: the run ends well, each directory there,
/// empty or with what it holds, and counted — on every route. Asked for by
/// its name alone, as a `--files-from` line naming a folder is, the empty
/// one was a name the source reported not found, and the run exited 2.
#[test]
fn a_directory_whose_entry_failed_is_made_by_the_retry_once_freed_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("freed");
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::create_dir_all(src.join("full/deeper")).unwrap();
        fs::write(src.join("full/deeper/f.txt"), b"f").unwrap();
        fs::write(src.join("top.txt"), b"top").unwrap();
        fs::write(dst.join("empty"), b"in the way").unwrap();
        fs::write(dst.join("full"), b"in the way").unwrap();
        let counters = rig.config_dir.join("freed-counters");
        let (output, waited) = rig.copy_retrying(&src_arg, &dst_arg, &counters, || {
            fs::remove_file(dst.join("empty")).unwrap();
            fs::remove_file(dst.join("full")).unwrap();
        });
        let what = rig.said(&output);
        assert!(waited, "the first pass failed the directories\n{what}");
        assert_eq!(output.status.code(), Some(0), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["files_failed"], 0, "{what}");
        assert!(dst.join("empty").is_dir(), "{what}");
        assert_eq!(
            fs::read(dst.join("full/deeper/f.txt")).unwrap(),
            b"f",
            "{what}"
        );
        assert_eq!(fs::read(dst.join("top.txt")).unwrap(), b"top", "{what}");
        // `empty`, `full` and `full/deeper`, each made by the retry.
        assert_eq!(summary["directories_made"], 3, "{what}");
    }
}

/// D7 (a retry): a directory's entry still in the way when the retry runs
/// fails again, said as a directory's, exit 2, and what stands there is
/// kept — on every route.
#[test]
fn a_directory_still_in_the_way_fails_its_retry_as_a_directory_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("stays");
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::write(dst.join("empty"), b"in the way").unwrap();
        let counters = rig.config_dir.join("stays-counters");
        let (output, waited) = rig.copy_retrying(&src_arg, &dst_arg, &counters, || {});
        let what = rig.said(&output);
        assert!(waited, "the first pass failed the directory\n{what}");
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["files_failed"], 1, "{what}");
        assert_eq!(failed_paths(&summary), ["empty"], "{what}");
        assert_eq!(
            failure_at(&summary, "empty")["directory"],
            true,
            "said as a directory's\n{what}"
        );
        assert_eq!(
            fs::read(dst.join("empty")).unwrap(),
            b"in the way",
            "{what}"
        );
    }
}

/// D7: a link at a directory's name that leads out of the destination is
/// refused as the directory's entry — failed as a directory's, exit 2, the
/// link and what it leads to left as they are — on every route.
#[cfg(unix)]
#[test]
fn a_link_out_where_the_source_has_a_directory_fails_it_as_a_directory_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("linked");
        fs::create_dir_all(src.join("x")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dst.join("x")).unwrap();
        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        let summary = rig.json(&output);
        assert_eq!(failed_paths(&summary), ["x"], "{what}");
        assert_eq!(
            failure_at(&summary, "x")["directory"],
            true,
            "said as a directory's\n{what}"
        );
        assert!(
            fs::symlink_metadata(dst.join("x"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "{what}"
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0, "{what}");
    }
}

/// D7 (a later retry): `blit jobs retry` of a recorded run whose only
/// failure was a directory's entry makes the directory, once what stood in
/// its way is gone — the record says the entry is a directory's, and the
/// retry asks for it so — on every route.
#[test]
fn a_jobs_retry_of_a_run_whose_directory_failed_makes_it_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("later");
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::write(src.join("top.txt"), b"top").unwrap();
        fs::write(dst.join("empty"), b"in the way").unwrap();
        let first = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&first);
        assert_eq!(first.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(failed_paths(&rig.json(&first)), ["empty"], "{what}");
        let run_id = rig.last_run();
        fs::remove_file(dst.join("empty")).unwrap();
        let retried = rig.blit(&["jobs", "retry", &run_id]);
        let what = rig.said(&retried);
        assert_eq!(retried.status.code(), Some(0), "{what}");
        assert!(dst.join("empty").is_dir(), "{what}");
    }
}

/// D7 (a retry), a directory whose name is not text: its failed entry is
/// asked for again by its exact bytes, and made — on every route. Where a
/// name cannot be other than text (macOS, Windows) there is no such case.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_whose_name_is_not_text_is_made_by_the_retry_by_its_bytes() {
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::OsStr::from_bytes(b"raw\xff");
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("raw");
        fs::create_dir_all(src.join(name)).unwrap();
        fs::write(dst.join(name), b"in the way").unwrap();
        let counters = rig.config_dir.join("raw-counters");
        let (output, waited) = rig.copy_retrying(&src_arg, &dst_arg, &counters, || {
            fs::remove_file(dst.join(name)).unwrap();
        });
        let what = rig.said(&output);
        assert!(waited, "the first pass failed the directory\n{what}");
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert!(dst.join(name).is_dir(), "{what}");
    }
}

/// D9: one file copied to a place whose directories are not there makes
/// them, and says how many — as text and in `--json` — on every route
/// (TREE_FIDELITY slice 4, `tf-4e`: a local copy made them before its
/// session, by their path, and counted none). So does a tree copied to a
/// place whose directories are not there: the missing ones above its root,
/// and its root.
#[test]
fn one_file_copied_where_its_directories_are_not_there_says_how_many_it_made() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("onefile");
        fs::write(src.join("one.txt"), b"1").unwrap();
        let one = format!("{src_arg}one.txt");
        let output = rig.run("copy", &["--json"], &one, &format!("{dst_arg}a/b/one.txt"));
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(fs::read(dst.join("a/b/one.txt")).unwrap(), b"1", "{what}");
        assert_eq!(
            rig.json(&output)["directories_made"],
            2,
            "a and a/b\n{what}"
        );
        let output = rig.run("copy", &[], &one, &format!("{dst_arg}c/d/one.txt"));
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Directories made: 2"),
            "c and c/d\n{what}"
        );
        fs::create_dir_all(src.join("tree/sub")).unwrap();
        fs::write(src.join("tree/sub/f"), b"f").unwrap();
        let output = rig.run(
            "copy",
            &["--json"],
            &format!("{src_arg}tree/"),
            &format!("{dst_arg}p/q/"),
        );
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(fs::read(dst.join("p/q/sub/f")).unwrap(), b"f", "{what}");
        assert_eq!(
            rig.json(&output)["directories_made"],
            3,
            "p, p/q and p/q/sub\n{what}"
        );
    }
}

/// D11 (`check`) — no transfer: `check` compares directories by their
/// presence. A missing empty directory is a difference, both ways; two
/// trees that hold the same directories are the same.
#[test]
fn check_compares_directories_by_their_presence() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    for dir in ["empty", "full"] {
        fs::create_dir_all(src.join(dir)).unwrap();
    }
    fs::write(src.join("full/f.txt"), b"f").unwrap();
    fs::create_dir_all(dst.join("full")).unwrap();
    fs::create_dir_all(dst.join("extra")).unwrap();
    fs::copy(src.join("full/f.txt"), dst.join("full/f.txt")).unwrap();
    let stamp = blit_core::wire_metadata::system_time_of(1_700_000_000);
    std::fs::set_times(
        src.join("full/f.txt"),
        std::fs::FileTimes::new().set_modified(stamp),
    )
    .unwrap();
    std::fs::set_times(
        dst.join("full/f.txt"),
        std::fs::FileTimes::new().set_modified(stamp),
    )
    .unwrap();
    let check = |extra: &[&str]| {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir")
            .arg(tmp.path().join("cfg"))
            .arg("check")
            .arg("--json")
            .args(extra)
            .arg(&src)
            .arg(&dst);
        run_with_timeout(cmd, Duration::from_secs(60))
    };
    let output = check(&[]);
    let what = format!(
        "exit {:?}\n{}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect(&what);
    let missing_on_dest: Vec<&str> = report["missing_on_dest"]
        .as_array()
        .expect(&what)
        .iter()
        .map(|path| path.as_str().unwrap())
        .collect();
    assert_eq!(missing_on_dest, ["empty"], "{what}");
    let missing_on_src: Vec<&str> = report["missing_on_src"]
        .as_array()
        .expect(&what)
        .iter()
        .map(|path| path.as_str().unwrap())
        .collect();
    assert_eq!(missing_on_src, ["extra"], "{what}");
    assert_ne!(output.status.code(), Some(0), "{what}");

    // The same directories on both sides: the same trees.
    fs::create_dir_all(dst.join("empty")).unwrap();
    fs::remove_dir(dst.join("extra")).unwrap();
    let output = check(&[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}
