//! tf-5e-mirror-one-file: a `mirror` whose source is one file, to a name
//! where nothing stands yet, copies the file and ends well — on every route
//! (local, a push to a daemon, a pull from one, daemon to daemon). It copied
//! the file and then ended INTERNAL, exit 1 (`mirror delete failed: … Not a
//! directory`): its delete pass took the destination's one file for a
//! directory to plan beneath. A source that is one file has a destination
//! that is one file, and nothing below it to remove.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

#[derive(Clone, Copy, Debug)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonToDaemon,
}

/// One route's two ends: where each lies, and how a command names each.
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
                let config_dir = tmp.path().join("cli-config");
                fs::create_dir_all(&config_dir).unwrap();
                Rig {
                    route,
                    config_dir,
                    src_arg: with_slash(&tmp.path().join("src")),
                    dst_arg: with_slash(&tmp.path().join("dst")),
                    src_dir: tmp.path().join("src"),
                    dst_dir: tmp.path().join("dst"),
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

    fn blit(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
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
}

#[test]
fn a_mirror_of_one_file_to_a_name_not_there_ends_well_on_every_route() {
    for route in [
        Route::Local,
        Route::Push,
        Route::Pull,
        Route::DaemonToDaemon,
    ] {
        let rig = Rig::new(route);
        let (src, dst) = (rig.src_dir.join("one"), rig.dst_dir.join("one"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.txt"), b"the file").unwrap();
        fs::write(dst.join("other.txt"), b"beside it").unwrap();
        let (from, to) = (
            format!("{}one/a.txt", rig.src_arg),
            format!("{}one/", rig.dst_arg),
        );
        let first = rig.blit(&["mirror", "--yes", "--retries", "0", &from, &to]);
        assert_eq!(first.status.code(), Some(0), "{}", rig.said(&first));
        assert_eq!(
            fs::read(dst.join("a.txt")).unwrap(),
            b"the file",
            "{route:?}"
        );
        assert_eq!(
            fs::read(dst.join("other.txt")).unwrap(),
            b"beside it",
            "{route:?}: what is beside the file's name is no part of the mirror"
        );
        // Again, now that the file stands there; and under a new name.
        let again = rig.blit(&["mirror", "--yes", "--retries", "0", &from, &to]);
        assert_eq!(again.status.code(), Some(0), "{}", rig.said(&again));
        let renamed = format!("{}one/renamed.txt", rig.dst_arg);
        let named = rig.blit(&["mirror", "--yes", "--retries", "0", &from, &renamed]);
        assert_eq!(named.status.code(), Some(0), "{}", rig.said(&named));
        assert_eq!(
            fs::read(dst.join("renamed.txt")).unwrap(),
            b"the file",
            "{route:?}"
        );
        assert_eq!(fs::read(dst.join("other.txt")).unwrap(), b"beside it");
    }
}
