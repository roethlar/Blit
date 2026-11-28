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

/// TREE_FIDELITY D2, D4 (slice 5): under a list, a line that names a link
/// takes the link itself — filtered by its name as a file is — where slice 4
/// said it once as not carried. Exit 0, on every route; nothing is missing.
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
            &["--json", "--files-from", list.to_str().unwrap()],
            &src_arg,
            &dst_arg,
        );
        let what = rig.said(&output);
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
        let summary = rig.json(&output);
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
