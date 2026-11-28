//! One route's two ends for the real binaries — local, a push to a daemon,
//! a pull from one, daemon to daemon — shared by the guards of what a
//! transfer does not carry (TREE_FIDELITY slice 4). Every test binary that
//! takes this module uses a subset of it.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use crate::common::{self, run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

pub const EXIT_PARTIAL_FAILURE: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Local,
    Push,
    Pull,
    DaemonToDaemon,
}

pub const ROUTES: [Route; 4] = [
    Route::Local,
    Route::Push,
    Route::Pull,
    Route::DaemonToDaemon,
];

/// One route's two ends: where the source and destination trees are on this
/// machine, how the command names them, and what keeps the daemons alive.
pub struct Rig {
    pub route: Route,
    pub config_dir: PathBuf,
    pub src_dir: PathBuf,
    pub dst_dir: PathBuf,
    pub src_arg: String,
    pub dst_arg: String,
    _ctx: Option<TestContext>,
    _second: Option<SpawnedDaemon>,
    _tmp: Option<tempfile::TempDir>,
}

impl Rig {
    /// Both trees beneath `name/` at each end, so one daemon serves several
    /// cases.
    pub fn new(route: Route) -> Self {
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
    pub fn case(&self, name: &str) -> (PathBuf, PathBuf, String, String) {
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
    pub fn destination_daemon(&self) -> Option<String> {
        match self.route {
            Route::Push | Route::DaemonToDaemon => {
                let host = self.dst_arg.rsplit_once(":/").map(|(host, _)| host)?;
                Some(host.to_string())
            }
            Route::Local | Route::Pull => None,
        }
    }

    pub fn blit(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(180))
    }

    /// `blit VERB --yes --retries 0 [extra] SRC DST`.
    pub fn run(&self, verb: &str, extra: &[&str], src: &str, dst: &str) -> Output {
        let mut args = vec![verb, "--yes", "--retries", "0"];
        args.extend_from_slice(extra);
        args.push(src);
        args.push(dst);
        self.blit(&args)
    }

    pub fn said(&self, output: &Output) -> String {
        format!(
            "{:?}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            self.route,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    pub fn json(&self, output: &Output) -> serde_json::Value {
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("no JSON summary ({error}): {}", self.said(output)))
    }

    /// The records the destination daemon keeps of its recent jobs.
    pub fn daemon_records(&self, host: &str) -> Vec<serde_json::Value> {
        let listed = self.blit(&["jobs", "list", "--json", host]);
        let state: serde_json::Value = serde_json::from_slice(&listed.stdout)
            .unwrap_or_else(|error| panic!("jobs list ({error}): {}", self.said(&listed)));
        state["recent"]
            .as_array()
            .unwrap_or_else(|| panic!("a recent list: {state}"))
            .clone()
    }

    /// The destination's log of run `run_id`, as text, once it has closed:
    /// this machine's own for a local run and a pull, the destination
    /// daemon's otherwise — which closes its log after the command has its
    /// summary, so it is asked again until the log says how the run ended.
    pub fn destination_log(&self, run_id: &str) -> String {
        let started = std::time::Instant::now();
        loop {
            let log = match self.destination_daemon() {
                Some(host) => self.blit(&["jobs", "log", &host, run_id]),
                None => self.blit(&["jobs", "log", run_id]),
            };
            let text = String::from_utf8_lossy(&log.stdout).to_string();
            if text.lines().any(|line| line.contains("end      "))
                || started.elapsed() > Duration::from_secs(60)
            {
                return text;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The runs this machine recorded, newest first.
    pub fn local_records(&self) -> Vec<serde_json::Value> {
        let listed = self.blit(&["jobs", "list", "--json"]);
        let listing: serde_json::Value = serde_json::from_slice(&listed.stdout)
            .unwrap_or_else(|error| panic!("jobs list ({error}): {}", self.said(&listed)));
        listing["jobs"]
            .as_array()
            .unwrap_or_else(|| panic!("a jobs list: {listing}"))
            .clone()
    }
}

/// A FIFO at `path`.
#[cfg(unix)]
pub fn fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(name.as_ptr(), 0o644) },
        0,
        "mkfifo {path:?}"
    );
}

/// A socket at `path`, its listener closed: the name stays a socket.
#[cfg(unix)]
pub fn socket(path: &Path) {
    drop(std::os::unix::net::UnixListener::bind(path).expect("bind a socket"));
}

/// Every entry below `root`, sorted, by its path below it — a directory's
/// with a `/` after it — never following a link.
pub fn entries_below(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut walk = vec![root.to_path_buf()];
    while let Some(at) = walk.pop() {
        for entry in fs::read_dir(&at).unwrap().flatten() {
            let path = entry.path();
            let mut shown = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type().unwrap().is_dir() {
                shown.push('/');
                walk.push(path);
            }
            found.push(shown);
        }
    }
    found.sort();
    found
}
