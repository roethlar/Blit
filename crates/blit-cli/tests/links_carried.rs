//! TREE_FIDELITY slice 5 (D1, D2, D5, D9; D-2026-11-27-4): a symbolic link is
//! carried as a link — made again at the destination holding the target the
//! source's holds, byte for byte, never followed — with the real binaries on
//! each of the four routes: local, a push to a daemon, a pull from one, and
//! daemon to daemon. Links are made on Linux only for now (D12): a macOS
//! destination says each it does not make, in a kind of its own.
//!
//! Before, a link below the source was not carried: counted, said, exit 2.
#![cfg(unix)]
// The routes and the trees serve the Linux guards; macOS runs one of its own.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

/// One route's two ends, as `directories_carried.rs` has them.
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

    /// The case `name`'s two trees, made empty, and how the command names
    /// them.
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
    /// counting into `counters`; once its retry wait has begun, `meanwhile`.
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
            if fs::read_to_string(counters)
                .unwrap_or_default()
                .lines()
                .any(|line| line.starts_with("retry_wait_seconds "))
            {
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
}

/// The tree AC-1 carries: an empty directory, a directory holding only an
/// empty directory, a file, links to a file, to a directory, out of the
/// tree and to nothing, a link whose target is no text and one whose name is
/// no text, and a directory holding only a link.
fn every_kind_of_link(src: &Path) {
    for dir in ["empty", "only/inner", "sub", "holds-a-link"] {
        fs::create_dir_all(src.join(dir)).unwrap();
    }
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("sub/b.txt"), b"b").unwrap();
    symlink("a.txt", src.join("to-file")).unwrap();
    symlink("sub", src.join("to-dir")).unwrap();
    symlink("/etc/hostname", src.join("out")).unwrap();
    symlink("nothing/here", src.join("dangling")).unwrap();
    symlink(OsStr::from_bytes(b"bytes-\xff\xfe"), src.join("raw-target")).unwrap();
    symlink("a.txt", src.join(OsStr::from_bytes(b"raw-\xffname"))).unwrap();
    symlink("../a.txt", src.join("holds-a-link/l")).unwrap();
}

/// Every link below `root`, by its name below it, with what it holds — both
/// as bytes.
fn links_below(root: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut found = Vec::new();
    let mut walk = vec![root.to_path_buf()];
    while let Some(at) = walk.pop() {
        for entry in fs::read_dir(&at).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                found.push((
                    path.strip_prefix(root)
                        .unwrap()
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                    fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                ));
            } else if kind.is_dir() {
                walk.push(path);
            }
        }
    }
    found.sort();
    found
}

/// AC-1 (links, D1, D2, D5, D9): every kind of link arrives on every route
/// as a link — the links unfollowed, each holding the source's target byte
/// for byte, a name and a target that are no text among them — beside the
/// empty directories; exit 0; the summary counts files, directories and
/// links, as text and in `--json`; copied again, nothing is to do.
#[cfg(target_os = "linux")]
#[test]
fn every_kind_of_link_arrives_as_a_link_on_every_route_and_is_counted() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("tree");
        every_kind_of_link(&src);

        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(links_below(&dst), links_below(&src), "{what}");
        assert_eq!(links_below(&dst).len(), 7, "{what}");
        assert!(
            fs::symlink_metadata(dst.join("to-dir"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "{what}: a link to a directory is no directory"
        );
        assert!(dst.join("empty").is_dir() && dst.join("only/inner").is_dir());
        let summary = rig.json(&output);
        assert_eq!(summary["links_made"], 7, "{what}");
        assert_eq!(summary["files_transferred"], 2, "{what}");
        assert_eq!(summary["files_failed"], 0, "{what}");
        assert!(
            summary["not_carried"].is_null() || summary["not_carried"]["total"] == 0,
            "a link is no longer not carried: {what}"
        );

        // Said as text, too.
        let (src2, _dst2, src2_arg, dst2_arg) = rig.case("text");
        symlink("x", src2.join("l")).unwrap();
        let text = rig.run("copy", &[], &src2_arg, &dst2_arg);
        let said = String::from_utf8_lossy(&text.stdout);
        assert_eq!(text.status.code(), Some(0), "{}", rig.said(&text));
        assert!(
            said.contains("Links made: 1"),
            "{:?}: the links made are said: {said}",
            route
        );

        // Copied again: nothing to do.
        let again = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&again);
        assert_eq!(again.status.code(), Some(0), "{what}");
        let summary = rig.json(&again);
        assert_eq!(summary["links_made"], 0, "{what}");
        assert_eq!(summary["files_transferred"], 0, "{what}");
        assert_eq!(summary["files_failed"], 0, "{what}");
        assert_eq!(links_below(&dst), links_below(&src), "{what}");

        // And compared by --checksum, freshly too: a link is never hashed
        // (a link entry holding a checksum is the peer's breach).
        let (src3, dst3, src3_arg, dst3_arg) = rig.case("checksum");
        every_kind_of_link(&src3);
        for pass in ["fresh", "again"] {
            let output = rig.run("copy", &["--json", "--checksum"], &src3_arg, &dst3_arg);
            let what = format!("--checksum {pass}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(0), "{what}");
            assert_eq!(links_below(&dst3), links_below(&src3), "{what}");
        }
    }
}

/// TREE_FIDELITY D5, D7, D9 (slice 5): a link whose name something else
/// holds at the destination — a directory — fails, said as a link's (`1 link
/// did not land`, `(link)`, `"link": true`), exit 2, nothing replaced; and
/// (item 11) the run's own retry asks for it again as the link it is: freed
/// meanwhile, the retry makes it, and the run ends with exit 0, the link
/// counted.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_link_is_said_as_one_and_retried_as_the_link_it_is() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("retried");
        fs::write(src.join("a.txt"), b"a").unwrap();
        symlink("a.txt", src.join("latest")).unwrap();
        fs::create_dir_all(dst.join("latest")).unwrap();
        fs::write(dst.join("latest/kept"), b"kept").unwrap();

        let failed = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&failed);
        assert_eq!(failed.status.code(), Some(2), "{what}");
        let said = String::from_utf8_lossy(&failed.stdout);
        assert!(said.contains("1 link did not land"), "{what}");
        assert!(said.contains("latest (link): "), "{what}");
        assert_eq!(
            fs::read(dst.join("latest/kept")).unwrap(),
            b"kept",
            "{what}"
        );
        let json = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let summary = rig.json(&json);
        let failure = summary["failures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|failure| failure["relative_path"] == "latest")
            .unwrap_or_else(|| panic!("{}", rig.said(&json)))
            .clone();
        assert_eq!(failure["link"], true, "{failure}");

        let counters = rig.config_dir.join(format!("counters-{route:?}"));
        let latest = dst.join("latest");
        let (output, waited) = rig.copy_retrying(&src_arg, &dst_arg, &counters, || {
            fs::remove_dir_all(&latest).unwrap();
        });
        let what = rig.said(&output);
        assert!(waited, "a retry wait began: {what}");
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            fs::read_link(dst.join("latest")).unwrap(),
            Path::new("a.txt"),
            "{what}"
        );
        let summary = rig.json(&output);
        assert_eq!(
            summary["links_made"], 1,
            "the retry's link is counted: {what}"
        );
    }
}

/// TREE_FIDELITY D2, D4 (slice 5), and LIST_JOBS slice 2: under a list, a
/// line that names a link takes the link itself — as the list is resolved,
/// an entry of its own kind — and the job, run at once, makes it, exit 0;
/// nothing is missing, nothing followed. With a daemon at either end a list
/// is refused (slice 3 takes it there). (It was taken on every route.)
#[cfg(target_os = "linux")]
#[test]
fn a_listed_link_is_taken_as_the_link_it_is_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("listed");
        fs::write(src.join("a.txt"), b"a").unwrap();
        fs::write(src.join("b.txt"), b"b").unwrap();
        symlink("b.txt", src.join("l")).unwrap();
        symlink("a.txt", src.join("unlisted")).unwrap();
        let list = rig.config_dir.join(format!("list-{route:?}.txt"));
        fs::write(&list, "a.txt\nl\n").unwrap();
        let output = rig.run(
            "copy",
            &["--json", "--now", "--files-from", list.to_str().unwrap()],
            &src_arg,
            &dst_arg,
        );
        let what = rig.said(&output);
        if !matches!(route, Route::Local) {
            assert_eq!(output.status.code(), Some(1), "refused: {what}");
            assert!(fs::symlink_metadata(dst.join("l")).is_err(), "{what}");
            continue;
        }
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            fs::read_link(dst.join("l")).unwrap(),
            Path::new("b.txt"),
            "{what}"
        );
        assert!(
            fs::symlink_metadata(dst.join("unlisted")).is_err(),
            "{what}"
        );
        assert!(!dst.join("b.txt").exists(), "not followed: {what}");
        // `--json --now`: what the list became, then the run's own summary.
        let documents: Vec<serde_json::Value> =
            serde_json::Deserializer::from_slice(&output.stdout)
                .into_iter()
                .collect::<Result<_, _>>()
                .unwrap_or_else(|error| panic!("JSON documents ({error}): {what}"));
        assert_eq!(documents.len(), 2, "{what}");
        assert_eq!(documents[0]["list"]["links"], 1, "{what}");
        assert_eq!(documents[0]["ran"], true, "{what}");
        let summary = &documents[1];
        assert_eq!(summary["links_made"], 1, "{what}");
        assert_eq!(summary["files_failed"], 0, "{what}");
    }
}

/// TREE_FIDELITY D12 (slice 5): links are not carried to a macOS destination
/// yet — its local copy still acts by name. Each link fails in a kind of its
/// own, exit 2, what stands at its name left; the rest is copied.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_destination_says_each_link_it_does_not_make() {
    let rig = Rig::new(Route::Local);
    let (src, dst, src_arg, dst_arg) = rig.case("refused");
    fs::write(src.join("a.txt"), b"a").unwrap();
    symlink("a.txt", src.join("latest")).unwrap();
    let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
    let what = rig.said(&output);
    assert_eq!(output.status.code(), Some(2), "{what}");
    assert!(dst.join("a.txt").is_file(), "{what}");
    assert!(fs::symlink_metadata(dst.join("latest")).is_err(), "{what}");
    let summary = rig.json(&output);
    let failure = &summary["failures"][0];
    assert_eq!(failure["link"], true, "{what}");
    assert_eq!(failure["link_failure"], "not_on_this_system", "{what}");
}

/// AC-5's routes: locally and through a daemon.
const LOCAL_AND_DAEMON: [Route; 2] = [Route::Local, Route::Push];

/// Say that a guard's case was NOT run, and why — in one write to the
/// process's own stderr, past the harness's capture, for the gate to see.
fn not_run(guard: &str, route: Route, case: &str, why: &str) {
    use std::io::Write as _;
    let notice = format!("{guard} {route:?}: the {case} was NOT run — {why}\n");
    let _ = std::io::stderr().write_all(notice.as_bytes());
}

/// What D7 pairs, at the source and at the destination: a link where a link
/// holding another target stands; a link where a file stands; a link where a
/// directory stands, holding a file and a child the filter leaves out; and a
/// file where a link to a file stands.
fn in_the_way(src: &Path, dst: &Path) {
    symlink("new-1", src.join("over-link")).unwrap();
    symlink("new-2", src.join("over-file")).unwrap();
    symlink("new-3", src.join("over-dir")).unwrap();
    fs::write(src.join("through.txt"), b"the source's").unwrap();
    symlink("old", dst.join("over-link")).unwrap();
    fs::write(dst.join("over-file"), b"a file").unwrap();
    fs::create_dir_all(dst.join("over-dir")).unwrap();
    fs::write(dst.join("over-dir/inner.txt"), b"inner").unwrap();
    fs::write(dst.join("over-dir/x.keep"), b"excluded").unwrap();
    fs::write(dst.join("backing.txt"), b"before").unwrap();
    symlink("backing.txt", dst.join("through.txt")).unwrap();
}

fn holds(path: &Path) -> Vec<u8> {
    fs::read_link(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .as_os_str()
        .as_bytes()
        .to_vec()
}

/// AC-5 (D7, D8): under `copy` and `mirror`, locally and through a daemon,
/// with a child the filter leaves out: a link holding another target is
/// replaced; a file is replaced by the link; a directory is never replaced —
/// that entry fails, said as a link's, exit 2 — and what it holds is kept,
/// the excluded child too; a file the source has where a link stands is
/// written through it, and `mirror` keeps the file it was written to.
#[cfg(target_os = "linux")]
#[test]
fn what_stands_at_a_links_name_is_replaced_or_kept_as_d7_says() {
    for route in LOCAL_AND_DAEMON {
        let rig = Rig::new(route);
        for verb in ["copy", "mirror"] {
            let (src, dst, src_arg, dst_arg) = rig.case(verb);
            in_the_way(&src, &dst);
            let output = rig.run(verb, &["--json", "--exclude", "*.keep"], &src_arg, &dst_arg);
            let what = format!("{verb}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(2), "{what}");
            assert_eq!(holds(&dst.join("over-link")), b"new-1", "{what}");
            assert_eq!(holds(&dst.join("over-file")), b"new-2", "{what}");
            assert!(dst.join("over-dir").is_dir(), "{what}: never replaced");
            assert_eq!(fs::read(dst.join("over-dir/inner.txt")).unwrap(), b"inner");
            assert_eq!(fs::read(dst.join("over-dir/x.keep")).unwrap(), b"excluded");
            assert_eq!(holds(&dst.join("through.txt")), b"backing.txt", "{what}");
            assert_eq!(
                fs::read(dst.join("backing.txt")).unwrap(),
                b"the source's",
                "{what}: written through the link, and kept"
            );
            let summary = rig.json(&output);
            assert_eq!(summary["links_made"], 2, "{what}");
            assert_eq!(summary["files_failed"], 1, "{what}");
            let failed = summary["failures"]
                .as_array()
                .and_then(|failures| {
                    failures
                        .iter()
                        .find(|failure| failure["relative_path"] == "over-dir")
                })
                .unwrap_or_else(|| panic!("over-dir is said: {what}"))
                .clone();
            assert_eq!(failed["link"], true, "{what}");
        }
    }
}

/// AC-5 (D7): `--ignore-existing` keeps whatever stands at a link's name, of
/// any kind — a link holding another target, a file, a directory — under
/// `copy` and `mirror`, locally and through a daemon. The directory is kept
/// as it is without the option: its link fails (exit 2), and all it holds is
/// protected from the mirror's deletion; nothing else fails.
#[cfg(target_os = "linux")]
#[test]
fn ignore_existing_keeps_whatever_stands_at_a_links_name() {
    for route in LOCAL_AND_DAEMON {
        let rig = Rig::new(route);
        for verb in ["copy", "mirror"] {
            let (src, dst, src_arg, dst_arg) = rig.case(verb);
            in_the_way(&src, &dst);
            symlink("made", src.join("fresh")).unwrap();
            let output = rig.run(verb, &["--json", "--ignore-existing"], &src_arg, &dst_arg);
            let what = format!("{verb}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(2), "{what}");
            assert_eq!(holds(&dst.join("over-link")), b"old", "{what}");
            assert_eq!(
                fs::read(dst.join("over-file")).unwrap(),
                b"a file",
                "{what}"
            );
            assert!(dst.join("over-dir/inner.txt").is_file(), "{what}");
            assert_eq!(fs::read(dst.join("backing.txt")).unwrap(), b"before");
            assert_eq!(holds(&dst.join("fresh")), b"made", "{what}");
            let summary = rig.json(&output);
            assert_eq!(summary["links_made"], 1, "{what}");
            assert_eq!(summary["files_failed"], 1, "{what}: the directory's link");
            assert!(dst.join("over-dir/x.keep").is_file(), "{what}");
        }
    }
}

/// AC-5 (D7, D9): a local `--dry-run` says how many links it would make —
/// the three it would replace among them — and that the directory stands in
/// the way, and changes nothing; a mirror's dry run says it would delete
/// what the run then deletes — what a replaced link led to among it.
#[cfg(target_os = "linux")]
#[test]
fn a_local_dry_run_says_what_it_would_replace_and_changes_nothing() {
    let rig = Rig::new(Route::Local);
    for verb in ["copy", "mirror"] {
        let (src, dst, src_arg, dst_arg) = rig.case(verb);
        in_the_way(&src, &dst);
        symlink("new", src.join("swap")).unwrap();
        symlink("extra", dst.join("swap")).unwrap();
        fs::create_dir_all(dst.join("extra")).unwrap();
        fs::write(dst.join("extra/x"), b"x").unwrap();
        let output = rig.run(verb, &["--json", "--dry-run"], &src_arg, &dst_arg);
        let what = format!("{verb}: {}", rig.said(&output));
        assert_eq!(output.status.code(), Some(2), "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["links_made"], 3, "{what}");
        assert_eq!(summary["files_failed"], 1, "{what}");
        assert_eq!(holds(&dst.join("over-link")), b"old", "{what}");
        assert_eq!(holds(&dst.join("swap")), b"extra", "{what}");
        assert_eq!(fs::read(dst.join("over-file")).unwrap(), b"a file");
        assert_eq!(fs::read(dst.join("backing.txt")).unwrap(), b"before");
        assert!(dst.join("over-dir/x.keep").is_file() && dst.join("extra/x").is_file());
        if verb == "mirror" {
            let run = rig.run(verb, &["--json"], &src_arg, &dst_arg);
            let done = rig.json(&run);
            assert!(!dst.join("extra").exists(), "{}", rig.said(&run));
            for count in ["deleted_files", "deleted_dirs", "links_made"] {
                assert_eq!(
                    summary[count],
                    done[count],
                    "{count}: the dry run says what the run does: {what}\n{}",
                    rig.said(&run)
                );
            }
        }
    }
}

/// AC-5 (D8): what a run wrote or accepted through destination links is not
/// deleted by its `mirror`, nor anything on the way to it: a source file
/// `report` written through `report -> middle -> backing` leaves `backing`,
/// holding the bytes, and `middle`; a source's empty `album/` accepted
/// through `album -> storage` keeps the empty `storage/`. What the source
/// lacks otherwise goes. Locally the keeping is said.
#[cfg(target_os = "linux")]
#[test]
fn a_mirror_keeps_what_it_wrote_or_accepted_through_a_link_and_the_way_to_it() {
    for route in LOCAL_AND_DAEMON {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("way");
        fs::write(src.join("report"), b"delivered").unwrap();
        fs::create_dir_all(src.join("album")).unwrap();
        symlink("middle", dst.join("report")).unwrap();
        symlink("backing", dst.join("middle")).unwrap();
        fs::write(dst.join("backing"), b"before").unwrap();
        symlink("storage", dst.join("album")).unwrap();
        fs::create_dir_all(dst.join("storage")).unwrap();
        fs::write(dst.join("stale.txt"), b"the source lacks it").unwrap();
        symlink("backing", dst.join("stale-link")).unwrap();
        let output = rig.run("mirror", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            fs::read(dst.join("backing")).unwrap(),
            b"delivered",
            "{what}"
        );
        assert_eq!(holds(&dst.join("middle")), b"backing", "{what}");
        assert_eq!(holds(&dst.join("report")), b"middle", "{what}");
        assert_eq!(holds(&dst.join("album")), b"storage", "{what}");
        assert!(dst.join("storage").is_dir(), "{what}: storage/ is kept");
        assert!(!dst.join("stale.txt").exists(), "{what}");
        assert!(
            fs::symlink_metadata(dst.join("stale-link")).is_err(),
            "{what}: a link only the destination has goes"
        );
        if route == Route::Local {
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(
                said.contains("on the way from the link"),
                "the keeping is said: {what}"
            );
        }
    }
}

/// AC-5 (D8): a source file `a` and a link `A` to a destination that folds
/// case: one is made, the other fails, said, and neither is made over or
/// written through the other — fresh, and again over what the first run
/// left. Run under `scripts/linux/fold-run.sh`; elsewhere it says on stderr
/// that its folding case was NOT run.
#[cfg(target_os = "linux")]
#[test]
fn a_file_and_a_link_one_name_where_case_folds_are_never_made_one_over_the_other() {
    for route in LOCAL_AND_DAEMON {
        let rig = Rig::new(route);
        let (_, dst, _, dst_arg) = rig.case("fold");
        fs::write(dst.join("probe"), b"").unwrap();
        let folds = dst.join("PROBE").exists();
        fs::remove_file(dst.join("probe")).unwrap();
        if !folds {
            not_run(
                "a_file_and_a_link_one_name_where_case_folds_are_never_made_one_over_the_other",
                route,
                "folding case",
                "the destination keeps case (run it under scripts/linux/fold-run.sh)",
            );
            continue;
        }
        // The source beside the build, which keeps case: both names stand.
        let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("scratch");
        let src = scratch.path().join("fold");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a"), b"the file").unwrap();
        if symlink("elsewhere", src.join("A")).is_err() {
            not_run(
                "a_file_and_a_link_one_name_where_case_folds_are_never_made_one_over_the_other",
                route,
                "folding case",
                "the build's own directory folds case too: no source holds both names",
            );
            continue;
        }
        let src_arg = format!("{}/", src.display());
        for pass in ["fresh", "again"] {
            let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
            let what = format!("{pass}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(2), "{what}");
            let at = fs::symlink_metadata(dst.join("a")).unwrap();
            assert!(at.is_file(), "{what}: the file stands, not made over");
            assert_eq!(fs::read(dst.join("a")).unwrap(), b"the file", "{what}");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 1, "{what}: one entry");
            let summary = rig.json(&output);
            assert_eq!(summary["files_failed"], 1, "{what}");
            assert_eq!(summary["links_made"], 0, "{what}");
        }
    }
}

/// AC-4 (D10): `mirror` on every route — a destination link whose source is
/// gone goes, as itself: what it pointed to, in the destination or out of
/// it, is untouched byte for byte; a link whose target differs is replaced;
/// one that holds the source's target stays; a directory that holds only a
/// link the source lacks is removed.
#[cfg(target_os = "linux")]
#[test]
fn a_mirror_removes_each_link_the_source_lacks_as_itself() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("mirror");
        let outside = rig.dst_dir.parent().unwrap().join("outside.txt");
        fs::write(&outside, b"outside").unwrap();
        fs::create_dir_all(src.join("d")).unwrap();
        fs::write(src.join("d/file"), b"the source's").unwrap();
        symlink("same", src.join("kept-link")).unwrap();
        symlink("new", src.join("changed")).unwrap();
        // What only the destination has.
        fs::create_dir_all(dst.join("d")).unwrap();
        fs::write(dst.join("d/file"), b"the source's").unwrap();
        symlink("same", dst.join("kept-link")).unwrap();
        // A second name of the source's own link (D8: claimed, kept).
        fs::hard_link(dst.join("kept-link"), dst.join("kept-link-2")).unwrap();
        // The source's own link to a directory only the destination has: a
        // link is data — what it leads to is not the source's, and goes.
        symlink("extra", src.join("to-extra")).unwrap();
        symlink("extra", dst.join("to-extra")).unwrap();
        fs::create_dir_all(dst.join("extra")).unwrap();
        fs::write(dst.join("extra/x"), b"x").unwrap();
        symlink("old", dst.join("changed")).unwrap();
        symlink("d/file", dst.join("gone-to-file")).unwrap();
        symlink("d", dst.join("gone-to-dir")).unwrap();
        symlink(&outside, dst.join("gone-out")).unwrap();
        fs::create_dir_all(dst.join("only-links")).unwrap();
        symlink("../d", dst.join("only-links/l")).unwrap();
        let output = rig.run("mirror", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(holds(&dst.join("kept-link-2")), b"same", "{what}");
        assert_eq!(holds(&dst.join("to-extra")), b"extra", "{what}");
        for gone in [
            "gone-to-file",
            "gone-to-dir",
            "gone-out",
            "only-links",
            "extra",
        ] {
            assert!(
                fs::symlink_metadata(dst.join(gone)).is_err(),
                "{gone} goes: {what}"
            );
        }
        assert_eq!(
            fs::read(dst.join("d/file")).unwrap(),
            b"the source's",
            "{what}"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"outside", "{what}");
        assert_eq!(holds(&dst.join("changed")), b"new", "{what}");
        assert_eq!(holds(&dst.join("kept-link")), b"same", "{what}");
        let summary = rig.json(&output);
        assert_eq!(summary["links_made"], 1, "{what}");
        assert_eq!(summary["files_failed"], 0, "{what}");
    }
}

/// AC-0's closing guard (D0, D11): a tree of files, directories and links
/// moved whole on every route — every link at the destination holding the
/// source's target byte for byte, nothing left at the source; and, where one
/// link's delivery failed (a directory stands at its name), the whole source
/// kept, its links and files as they were, and the move said so.
#[cfg(target_os = "linux")]
#[test]
fn a_tree_with_links_is_moved_whole_and_kept_whole_when_one_link_fails() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("whole");
        every_kind_of_link(&src);
        let sent = links_below(&src);
        let output = rig.run("move", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(links_below(&dst), sent, "{what}");
        assert_eq!(fs::read(dst.join("sub/b.txt")).unwrap(), b"b", "{what}");
        assert!(dst.join("empty").is_dir(), "{what}");
        let left: Vec<_> = fs::read_dir(&src)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        assert!(
            left.is_empty(),
            "nothing left at the source: {left:?}\n{what}"
        );

        let (src, dst, src_arg, dst_arg) = rig.case("kept");
        every_kind_of_link(&src);
        let before = links_below(&src);
        fs::create_dir_all(dst.join("to-file")).unwrap();
        let output = rig.run("move", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_ne!(output.status.code(), Some(0), "{what}");
        assert_eq!(links_below(&src), before, "the source's links kept: {what}");
        assert_eq!(fs::read(src.join("sub/b.txt")).unwrap(), b"b", "{what}");
        assert_eq!(fs::read(src.join("a.txt")).unwrap(), b"a", "{what}");
        assert!(dst.join("to-file").is_dir(), "{what}: never replaced");
        let summary = rig.json(&output);
        assert_eq!(summary["files_failed"], 1, "{what}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(
            said.contains("1 link did not land at the destination"),
            "the move says what did not land by its kind: {what}"
        );
        // Item 12: and the daemon's record of it, in `blit jobs` — the
        // destination's, or a pull's source's.
        let daemon = match route {
            Route::Local => None,
            Route::Pull => Some(&rig.src_arg),
            Route::Push | Route::DaemonToDaemon => Some(&rig.dst_arg),
        };
        if let Some(arg) = daemon {
            let host = arg.trim_end_matches(":/test/").to_string();
            let listed = rig.blit(&["jobs", "list", &host]);
            let listed = String::from_utf8_lossy(&listed.stdout).to_string();
            assert!(
                listed.contains("FAILED: 1 link did not land"),
                "the daemon's record says it by its kind: {listed}"
            );
        }
    }
}

/// AC-9 (D11): `blit check` says trees that hold the same links are the
/// same — every kind of link, never followed — and reports a link whose
/// target differs, by its name.
#[cfg(target_os = "linux")]
#[test]
fn check_says_the_same_links_are_the_same_and_names_one_that_differs() {
    let rig = Rig::new(Route::Local);
    let (src, dst, src_arg, dst_arg) = rig.case("check");
    every_kind_of_link(&src);
    let copied = rig.run("copy", &[], &src_arg, &dst_arg);
    assert_eq!(copied.status.code(), Some(0), "{}", rig.said(&copied));
    let same = rig.blit(&["check", &src_arg, &dst_arg]);
    assert_eq!(same.status.code(), Some(0), "{}", rig.said(&same));
    fs::remove_file(dst.join("dangling")).unwrap();
    symlink("somewhere/else", dst.join("dangling")).unwrap();
    let differ = rig.blit(&["check", &src_arg, &dst_arg]);
    let what = rig.said(&differ);
    assert_ne!(differ.status.code(), Some(0), "{what}");
    assert!(
        what.contains("dangling") && what.contains("link target differs"),
        "the link is named, and why: {what}"
    );
}
