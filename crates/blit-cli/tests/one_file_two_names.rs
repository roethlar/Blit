//! One destination file under two names, with the real binaries on each of
//! the four routes — local, a push to a daemon, a pull from one, and daemon
//! to daemon.
//!
//! `resume-linked-dest-writers` (D-2026-11-23-1): under `--resume` a
//! destination that has a second name — a hard link — is not written
//! through: it is replaced by a fresh file and the other name keeps its
//! bytes. That holds for every writer: the small files written together from
//! one batch, and a destination of no length, as for the resumed one. A plain
//! copy writes through such a name (D-2026-11-27-4 (4): kept, and documented).

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::MetadataExt as _;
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

/// One route's two ends: where the source and the destination trees are
/// on this machine, how the command names them, and what keeps the
/// daemons alive.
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

    /// `blit copy --yes [extra] SRC DST`.
    fn copy(&self, extra: &[&str]) -> std::process::Output {
        let mut args = vec!["copy", "--yes"];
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

/// A source file of `bytes`, dated long after the destination's files so
/// every comparison copies it.
fn source(rig: &Rig, name: &str, bytes: &[u8]) {
    let path = rig.src_dir.join(name);
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_700_000_000, 0)).unwrap();
}

/// A destination name `name` that is a hard link to `other`, which holds
/// `bytes`, dated before the source.
fn linked(rig: &Rig, name: &str, other: &str, bytes: &[u8]) {
    let other = rig.dst_dir.join(other);
    fs::write(&other, bytes).unwrap();
    filetime::set_file_mtime(&other, filetime::FileTime::from_unix_time(1_600_000_000, 0)).unwrap();
    fs::hard_link(&other, rig.dst_dir.join(name)).unwrap();
}

/// resume-linked-dest-writers: under `--resume` the other name keeps its
/// bytes — for a small file written with others from one batch, and for a
/// destination of no length — and the name written holds the source's bytes
/// and mode, alone.
fn resume_leaves_the_other_name_alone_on(route: Route) {
    let rig = Rig::new(route);
    for name in ["b.txt", "c.txt", "d.txt", "e.txt"] {
        source(&rig, name, format!("small {name} of the source").as_bytes());
    }
    source(&rig, "small.txt", b"the source's small file");
    source(&rig, "empty.txt", b"the source's bytes for the empty one");
    linked(&rig, "small.txt", "small.other", b"the other name's bytes");
    linked(&rig, "empty.txt", "empty.other", b"");

    let output = rig.copy(&["--resume"]);
    assert!(output.status.success(), "{}", rig.said(&output));

    for (name, other, kept, wanted) in [
        (
            "small.txt",
            "small.other",
            &b"the other name's bytes"[..],
            &b"the source's small file"[..],
        ),
        (
            "empty.txt",
            "empty.other",
            &b""[..],
            &b"the source's bytes for the empty one"[..],
        ),
    ] {
        assert_eq!(
            fs::read(rig.dst_dir.join(other)).unwrap(),
            kept,
            "{route:?}: {other} keeps its bytes under --resume\n{}",
            rig.said(&output)
        );
        let written = rig.dst_dir.join(name);
        assert_eq!(fs::read(&written).unwrap(), wanted, "{route:?}: {name}");
        let meta = fs::metadata(&written).unwrap();
        assert_eq!(meta.nlink(), 1, "{route:?}: {name} is a file of its own");
        assert_eq!(
            meta.mode() & 0o777,
            0o644,
            "{route:?}: {name} has its source's mode"
        );
    }
}

#[test]
fn resume_leaves_the_other_name_alone_on_every_route() {
    for route in ROUTES {
        resume_leaves_the_other_name_alone_on(route);
    }
}

/// D-2026-11-27-4 (4), kept: without `--resume` a destination name that is a
/// hard link to another file is written through, so the other name changes
/// too.
#[test]
fn a_plain_copy_writes_through_a_linked_destination() {
    let rig = Rig::new(Route::Local);
    source(&rig, "small.txt", b"the source's small file");
    source(&rig, "empty.txt", b"the source's bytes for the empty one");
    linked(&rig, "small.txt", "small.other", b"the other name's bytes");
    linked(&rig, "empty.txt", "empty.other", b"");
    let output = rig.copy(&[]);
    assert!(output.status.success(), "{}", rig.said(&output));
    assert_eq!(
        fs::read(rig.dst_dir.join("small.other")).unwrap(),
        b"the source's small file"
    );
    assert_eq!(
        fs::read(rig.dst_dir.join("empty.other")).unwrap(),
        b"the source's bytes for the empty one"
    );
}
