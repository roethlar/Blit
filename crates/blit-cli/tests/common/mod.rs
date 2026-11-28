//! Shared integration-test harness (w9-3 consolidation).
//!
//! The single daemon-spawn implementation for every blit-cli test
//! binary: config serialization, port picking, the once-per-binary
//! `cargo build`, spawn + readiness poll, plus the shared `cli_bin()`
//! / `run_with_timeout` helpers and the production-shaped fake-server
//! scaffold. The per-file clones of this logic (remote_remote,
//! remote_pull_mirror, remote_checksum_negotiation,
//! remote_tcp_fallback, and the newer jobs_lifecycle /
//! readonly_enforcement mini-harnesses) were deleted in its favor —
//! extend this file instead of re-cloning it
//! (tests-five-daemon-harness-clones).

// Every test binary compiles this module and each uses a different
// subset of it, so per-binary dead_code lints would fire on whatever
// that binary happens not to touch. The blanket allow is the honest
// setting for a shared harness, not a mask for genuinely dead code.
#![allow(dead_code)]

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use blit_core::generated::{blit_client::BlitClient, ListModulesRequest};

/// ci-linux-ls-reference: GNU coreutils' own `tool` — the reference the
/// utility verbs are pinned to (UTILITY_VERBS_LOCAL_PARITY) — where this
/// system has it: as `tool`, or as `gnu<tool>` beside another
/// implementation. Ubuntu from 25.10 ships uutils as `ls`, and its words
/// for a link loop are not GNU's.
pub fn gnu_coreutils(tool: &str) -> Option<PathBuf> {
    [tool.to_string(), format!("gnu{tool}")]
        .into_iter()
        .find_map(|name| {
            let out = Command::new(&name)
                .arg("--version")
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .output()
                .ok()?;
            let first = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()?
                .to_string();
            (out.status.success() && first.contains("(GNU coreutils)")).then(|| PathBuf::from(name))
        })
}
use serde::Serialize;
use tempfile::tempdir;
use tonic::transport::Endpoint;
use wait_timeout::ChildExt;

// ---------------------------------------------------------------
// blitd.toml serialization — superset of every knob the deleted
// clones expressed.
// ---------------------------------------------------------------

#[derive(Serialize)]
pub struct DaemonConfig {
    pub daemon: DaemonSection,
    #[serde(rename = "module")]
    pub modules: Vec<ModuleSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationSection>,
}

#[derive(Serialize)]
pub struct DaemonSection {
    pub bind: String,
    pub port: u16,
    pub no_mdns: bool,
}

#[derive(Serialize)]
pub struct ModuleSection {
    pub name: String,
    pub path: PathBuf,
    pub comment: Option<String>,
    pub read_only: bool,
    /// The daemon defaults this to `true` when the key is absent
    /// (runtime.rs `default_true`), so serializing an explicit `true`
    /// is behavior-identical to the pre-w9-3 configs that omitted it.
    pub delegation_allowed: bool,
}

#[derive(Serialize)]
pub struct DelegationSection {
    pub allow_delegated_pull: bool,
    pub allowed_source_hosts: Vec<String>,
}

// ---------------------------------------------------------------
// Binary discovery + the once-per-binary daemon build.
// ---------------------------------------------------------------

/// Where cargo puts this package's finished binaries: the directory of the
/// path cargo hands an integration test for its own package's binary
/// (`CARGO_BIN_EXE_blit`). It was once walked up from the test executable
/// (`<profile>/deps/<test>`), but cargo 1.100 moved test executables to
/// `<profile>/build/<package>/<hash>/out/`: the walk then named a folder
/// holding no binaries, and that folder's name, read below as a
/// cross-target triple, broke the nested daemon build as well.
fn bin_dir() -> PathBuf {
    cli_bin()
        .parent()
        .expect("the blit binary's directory")
        .to_path_buf()
}

pub fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_blit"))
}

/// The per-user folder for a CLI run whose test names none: one under the
/// target directory, never the developer's own — every transfer keeps a
/// job log there (JOB_LOGS jl-2), and its retention would evict theirs.
pub fn isolated_config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("blit-cli-config")
}

/// `blit`, with [`isolated_config_dir`] as its per-user folder.
pub fn cli_command() -> Command {
    let mut cmd = Command::new(cli_bin());
    cmd.arg("--config-dir").arg(isolated_config_dir());
    cmd
}

pub fn daemon_bin() -> PathBuf {
    bin_dir().join(if cfg!(windows) {
        "blit-daemon.exe"
    } else {
        "blit-daemon"
    })
}

/// Build `blit-daemon` at most once per test binary.
///
/// The build exists because `cargo test -p blit-cli` does not build
/// another package's binary; each test binary triggers it itself so
/// no test depends on suite ordering for the daemon to exist (R16-F1,
/// `docs/reviews/followup_review_2026-05-02.md`). Pre-w9-3 every
/// `TestContext::new()` ran its own nested `cargo build` (~75 per
/// full-suite run), all contending for cargo's build-dir lock — the
/// OnceLock keeps the per-process independence guarantee while paying
/// the subprocess cost once per binary
/// (tests-per-test-cargo-build-subprocess).
pub fn ensure_daemon_built() {
    static DAEMON_BUILT: OnceLock<()> = OnceLock::new();
    DAEMON_BUILT.get_or_init(|| {
        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("workspace root");
        let mut build = Command::new("cargo");
        build.current_dir(workspace_root);
        build
            .arg("build")
            .arg("-p")
            .arg("blit-daemon")
            .arg("--bin")
            .arg("blit-daemon");
        // Cross-target layout (target/<triple>/debug): the triple must
        // be passed through or the daemon lands in the wrong directory.
        let maybe_target = bin_dir()
            .parent()
            .and_then(|p| p.file_name())
            .map(|component| component.to_string_lossy().to_string());
        if let Some(triple) = maybe_target {
            if triple != "target" {
                build.arg("--target").arg(triple);
            }
        }
        let output = build.output().expect("invoke cargo build for blit-daemon");
        assert!(
            output.status.success(),
            "cargo build blit-daemon failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    });
}

// ---------------------------------------------------------------
// Daemon spawn primitive + TestContext builder.
// ---------------------------------------------------------------

/// Pick a port no other test in THIS process has been handed.
///
/// The probe listener is dropped before the daemon binds, so the OS
/// can hand the same port to two parallel tests probing in the same
/// window — the losing daemon exits on "address in use" and its test
/// then talks to the *winner's* daemon (empty/wrong module, spurious
/// failures). Pre-w9-3 the per-test `cargo build` accidentally
/// serialized bring-ups and mostly hid this; the OnceLock build makes
/// parallel probes routine, so uniqueness is enforced with a
/// process-global claimed-set. Cargo runs test binaries sequentially,
/// so per-process uniqueness is exactly the needed scope; collisions
/// with unrelated system processes remain possible but are caught by
/// the child-death check in `spawn_daemon`.
/// Every port handed out in this process — by `pick_unused_port` AND
/// by the fake-server scaffold — goes through this one set, so a fake
/// server can never be assigned a port a daemon was promised (review
/// review of f6e592e caught the fake-server path bypassing the set).
fn claim_port(port: u16) -> bool {
    static CLAIMED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    CLAIMED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .expect("claimed-port set")
        .insert(port)
}

pub fn pick_unused_port() -> u16 {
    loop {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .expect("bind probe listener")
            .local_addr()
            .expect("listener addr")
            .port();
        if claim_port(port) {
            return port;
        }
    }
}

/// Poll until something listens on `127.0.0.1:port` (50 × 100 ms).
///
/// Fake servers own their bound listener before this runs, so a TCP-level
/// readiness check is sufficient for them. Real daemon processes must use
/// [`wait_for_owned_readiness`], which proves application identity as well as a
/// listening socket.
pub fn wait_for_port(port: u16, label: &str) {
    for _ in 0..50 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("{label} failed to listen on {port}");
}

pub(crate) fn exported_modules_include_path<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    expected_path: &Path,
) -> bool {
    paths
        .into_iter()
        .any(|path| Path::new(path) == expected_path)
}

/// Wait for the spawned process to answer a positive identity probe.
///
/// A bare TCP connect can hit a foreign daemon during the probe-to-bind port
/// gap. The process can then lose its bind and exit after the harness has
/// already returned. Keeping the liveness check and the identity probe in one
/// loop prevents that false-ready state.
pub(crate) fn wait_for_owned_readiness(
    attempts: usize,
    pause: Duration,
    mut exited: impl FnMut() -> Result<Option<String>, String>,
    mut identity_matches: impl FnMut() -> bool,
) -> Result<(), String> {
    for attempt in 0..attempts {
        if let Some(status) = exited()? {
            return Err(format!("spawned daemon exited during startup ({status})"));
        }
        if identity_matches() {
            return Ok(());
        }
        if attempt + 1 < attempts {
            thread::sleep(pause);
        }
    }
    Err("spawned daemon did not answer its identity probe".to_string())
}

fn daemon_identity_matches(
    runtime: &tokio::runtime::Runtime,
    port: u16,
    expected_module_path: &Path,
) -> bool {
    // Avoid constructing a tonic runtime/probe until a listener exists. The
    // TCP check is only an optimization; the module-path match below is the
    // readiness proof.
    if TcpStream::connect(("127.0.0.1", port)).is_err() {
        return false;
    }

    let uri = format!("http://127.0.0.1:{port}");
    runtime.block_on(async {
        let endpoint = match Endpoint::from_shared(uri) {
            Ok(endpoint) => endpoint
                .connect_timeout(Duration::from_millis(250))
                .timeout(Duration::from_millis(250)),
            Err(_) => return false,
        };
        let channel =
            match tokio::time::timeout(Duration::from_millis(250), endpoint.connect()).await {
                Ok(Ok(channel)) => channel,
                _ => return false,
            };
        let response = match tokio::time::timeout(
            Duration::from_millis(250),
            BlitClient::new(channel).list_modules(ListModulesRequest {}),
        )
        .await
        {
            Ok(Ok(response)) => response.into_inner(),
            _ => return false,
        };

        exported_modules_include_path(
            response.modules.iter().map(|module| module.path.as_str()),
            expected_module_path,
        )
    })
}

/// Per-daemon knobs — everything the deleted harness clones existed
/// to express. (`delegation_allowed` on the module stays hardcoded
/// `true`, the daemon's own default; no test exercises `false` today
/// — add a knob here when one does.)
#[derive(Clone, Default)]
pub struct DaemonOptions {
    /// Export the module `read_only = true` (w9-4's three write gates).
    pub read_only: bool,
    /// Write a `[delegation]` table enabling delegated pull from
    /// loopback. Sources must be authorized by IP/CIDR form, not
    /// hostname — mirrors the production SSRF rule.
    pub delegation: bool,
    /// Extra daemon CLI flags (e.g. `--no-server-checksums`,
    /// `--force-grpc-data`).
    pub extra_args: Vec<String>,
    /// write-failure-ends-pull: no file the daemon writes may grow past
    /// this many bytes (`RLIMIT_FSIZE`, its signal ignored so the write
    /// returns its error) — one file the daemon receives can then fail to
    /// be written. Unix only.
    pub file_size_limit: Option<u64>,
    /// Extra environment for the daemon's process (tests-write-real-config:
    /// a per-user folder of the test's own, to see that the daemon keeps
    /// nothing there).
    pub envs: Vec<(String, PathBuf)>,
}

/// One spawned daemon: its port, its module directory, and the child
/// guard that kills it on drop.
pub struct SpawnedDaemon {
    pub port: u16,
    pub module_dir: PathBuf,
    pub daemon: ChildGuard,
}

const CAPTURED_STDERR_LIMIT: usize = 256 * 1024;
const DAEMON_STARTUP_ATTEMPTS: usize = 3;

#[derive(Default)]
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

fn append_bounded(output: &mut CapturedOutput, chunk: &[u8]) {
    if chunk.len() >= CAPTURED_STDERR_LIMIT {
        output.bytes.clear();
        output
            .bytes
            .extend_from_slice(&chunk[chunk.len() - CAPTURED_STDERR_LIMIT..]);
        output.truncated = true;
        return;
    }

    let overflow = output
        .bytes
        .len()
        .saturating_add(chunk.len())
        .saturating_sub(CAPTURED_STDERR_LIMIT);
    if overflow > 0 {
        output.bytes.copy_within(overflow.., 0);
        output.bytes.truncate(output.bytes.len() - overflow);
        output.truncated = true;
    }
    output.bytes.extend_from_slice(chunk);
}

struct StderrCapture {
    output: Arc<Mutex<CapturedOutput>>,
    drain: Option<thread::JoinHandle<()>>,
}

impl StderrCapture {
    fn start(mut stderr: std::process::ChildStderr) -> Self {
        let output = Arc::new(Mutex::new(CapturedOutput::default()));
        let drain_output = Arc::clone(&output);
        let drain = thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        let mut output = drain_output.lock().unwrap_or_else(|e| e.into_inner());
                        append_bounded(&mut output, &chunk[..count]);
                    }
                    Err(error) => {
                        let mut output = drain_output.lock().unwrap_or_else(|e| e.into_inner());
                        append_bounded(
                            &mut output,
                            format!("\n[harness failed to drain daemon stderr: {error}]\n")
                                .as_bytes(),
                        );
                        break;
                    }
                }
            }
        });
        Self {
            output,
            drain: Some(drain),
        }
    }

    fn finish(&mut self) {
        if let Some(drain) = self.drain.take() {
            let _ = drain.join();
        }
    }

    fn text(&self) -> String {
        let output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let body = String::from_utf8_lossy(&output.bytes);
        if output.truncated {
            format!(
                "[earlier daemon stderr truncated; showing last {} bytes]\n{}",
                CAPTURED_STDERR_LIMIT, body
            )
        } else {
            body.into_owned()
        }
    }
}

/// Spawn one daemon under `workspace`: writes `<name>.toml`, creates
/// `module_dir` if missing, picks a fresh port, waits for readiness.
/// `TestContext` routes through this; dual-daemon tests call it (via
/// `TestContext::spawn_second_daemon`) for their second daemon.
pub fn spawn_daemon(
    workspace: &Path,
    name: &str,
    module_dir: &Path,
    opts: &DaemonOptions,
) -> SpawnedDaemon {
    let config_text = |port: u16| {
        let config = DaemonConfig {
            daemon: DaemonSection {
                bind: "127.0.0.1".into(),
                port,
                no_mdns: true,
            },
            modules: vec![ModuleSection {
                name: "test".into(),
                path: module_dir.to_path_buf(),
                comment: None,
                read_only: opts.read_only,
                delegation_allowed: true,
            }],
            delegation: opts.delegation.then(|| DelegationSection {
                allow_delegated_pull: true,
                // Loopback sources must be authorized by IP/CIDR form, not
                // hostname form. This mirrors the production SSRF rule.
                allowed_source_hosts: vec!["127.0.0.1".to_string()],
            }),
        };
        toml::to_string(&config).expect("serialize config")
    };
    spawn_daemon_with_config_limited(
        workspace,
        name,
        module_dir,
        &opts.extra_args,
        opts.file_size_limit,
        &opts.envs,
        config_text,
    )
}

/// [`spawn_daemon`] with the config file's text written by `config_text`
/// for the port picked, for a test that writes the file by hand. The
/// module it serves must be `module_dir`, named `test`: readiness is the
/// daemon listing that path. `--bind 127.0.0.1 --port <port>` are passed
/// on the command line either way.
pub fn spawn_daemon_with_config(
    workspace: &Path,
    name: &str,
    module_dir: &Path,
    extra_args: &[String],
    config_text: impl Fn(u16) -> String,
) -> SpawnedDaemon {
    spawn_daemon_with_config_limited(
        workspace,
        name,
        module_dir,
        extra_args,
        None,
        &[],
        config_text,
    )
}

/// [`spawn_daemon_with_config`], with no file the daemon writes allowed to
/// grow past `file_size_limit` bytes ([`DaemonOptions::file_size_limit`])
/// and `envs` added to its environment ([`DaemonOptions::envs`]).
pub fn spawn_daemon_with_config_limited(
    workspace: &Path,
    name: &str,
    module_dir: &Path,
    extra_args: &[String],
    file_size_limit: Option<u64>,
    envs: &[(String, PathBuf)],
    config_text: impl Fn(u16) -> String,
) -> SpawnedDaemon {
    ensure_daemon_built();

    // What is already there is exported as it stands: a module may be
    // one file (cr-uv5-5).
    if !module_dir.exists() {
        fs::create_dir_all(module_dir).expect("module dir");
    }
    let config_path = workspace.join(format!("{name}.toml"));
    // The daemon canonicalizes exported roots before serving them. Matching
    // the unique temporary module path proves the RPC response came from this
    // child, rather than from any process that happened to own the port first.
    let expected_module_path = module_dir.canonicalize().expect("canonical module dir");
    let readiness_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("daemon readiness runtime");

    for attempt in 1..=DAEMON_STARTUP_ATTEMPTS {
        let port = pick_unused_port();
        fs::write(&config_path, config_text(port)).expect("write config");

        let mut cmd = Command::new(daemon_bin());
        cmd.arg("--config")
            .arg(&config_path)
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string());
        for arg in extra_args {
            cmd.arg(arg);
        }
        // Everything the daemon keeps (job logs, performance history,
        // recent transfers) stays in this test's workspace, never the
        // developer's config folder (tests-write-real-config).
        cmd.env("STATE_DIRECTORY", state_directory(workspace, name));
        cmd.envs(envs.iter().map(|(key, value)| (key, value)));
        if let Some(limit) = file_size_limit {
            limit_file_size(&mut cmd, limit);
        }
        // Drain stderr concurrently so daemon logging cannot fill an unread pipe.
        // The bounded tail is retained for readiness failures and test panics.
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn daemon");
        let stderr = child.stderr.take().expect("take daemon stderr");
        let mut daemon = ChildGuard::new(child, StderrCapture::start(stderr));

        let readiness = wait_for_owned_readiness(
            50,
            Duration::from_millis(100),
            || {
                daemon
                    .child
                    .as_mut()
                    .expect("daemon child present during readiness")
                    .try_wait()
                    .map(|status| status.map(|status| status.to_string()))
                    .map_err(|err| format!("poll spawned daemon: {err}"))
            },
            || daemon_identity_matches(&readiness_runtime, port, &expected_module_path),
        );
        match readiness {
            Ok(()) => {
                return SpawnedDaemon {
                    port,
                    module_dir: module_dir.to_path_buf(),
                    daemon,
                };
            }
            Err(reason) => {
                daemon.terminate();
                let stderr = daemon.take_diagnostics();
                if attempt < DAEMON_STARTUP_ATTEMPTS
                    && reason.starts_with("spawned daemon exited during startup")
                {
                    continue;
                }
                panic!(
                    "daemon {name} was not ready on port {port} after {attempt} attempt(s): \
                     {reason}; port taken or config rejected\ndaemon stderr:\n{stderr}"
                );
            }
        }
    }

    unreachable!("daemon startup loop always returns or panics")
}

/// Where the daemon `name` spawned under `workspace` keeps its state
/// (`$STATE_DIRECTORY`).
pub fn state_directory(workspace: &Path, name: &str) -> PathBuf {
    workspace.join(format!("{name}-state"))
}

/// No file `cmd`'s process writes may grow past `limit` bytes: a write
/// that would fails with `EFBIG` (the `SIGXFSZ` it is sent is ignored, so
/// the write returns its error), as one file a destination cannot write.
#[cfg(unix)]
pub fn limit_file_size(cmd: &mut Command, limit: u64) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: the closure runs in the child before it executes the
    // program, and calls only `setrlimit` and `signal`, which are safe to
    // call there.
    unsafe {
        cmd.pre_exec(move || {
            let limit = libc::rlimit {
                rlim_cur: limit as libc::rlim_t,
                rlim_max: limit as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub fn limit_file_size(_cmd: &mut Command, _limit: u64) {
    panic!("a file-size limit is set only on unix");
}

pub struct TestContext {
    pub _work: tempfile::TempDir,
    pub workspace: PathBuf,
    pub daemon_port: u16,
    pub daemon: ChildGuard,
    pub cli_bin: PathBuf,
    pub config_dir: PathBuf,
    pub module_dir: PathBuf,
}

/// Knob surface for the primary daemon; `build()` yields the context.
pub struct TestContextBuilder {
    opts: DaemonOptions,
}

impl TestContextBuilder {
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.opts.read_only = read_only;
        self
    }

    pub fn delegation(mut self, delegation: bool) -> Self {
        self.opts.delegation = delegation;
        self
    }

    /// [`DaemonOptions::file_size_limit`].
    pub fn file_size_limit(mut self, bytes: u64) -> Self {
        self.opts.file_size_limit = Some(bytes);
        self
    }

    pub fn extra_daemon_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.opts.extra_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn build(self) -> TestContext {
        let work = tempdir().expect("tempdir");
        let workspace = work.path().to_path_buf();

        let config_dir = workspace.join("cli-config");
        fs::create_dir_all(&config_dir).expect("cli config");

        let spawned = spawn_daemon(&workspace, "blitd", &workspace.join("module"), &self.opts);

        TestContext {
            _work: work,
            workspace,
            daemon_port: spawned.port,
            daemon: spawned.daemon,
            cli_bin: cli_bin(),
            config_dir,
            module_dir: spawned.module_dir,
        }
    }
}

impl TestContext {
    pub fn builder() -> TestContextBuilder {
        TestContextBuilder {
            opts: DaemonOptions::default(),
        }
    }

    pub fn new() -> Self {
        Self::builder().build()
    }

    /// w9-4: same daemon + module, but the module is exported
    /// `read_only: true` so tests can exercise the three write gates
    /// (push, purge, delegated pull). Before this knob existed no
    /// test config in the workspace could express a read-only module.
    pub fn new_read_only() -> Self {
        Self::builder().read_only(true).build()
    }

    /// `blit` with this context's own per-user folder (`config_dir`):
    /// what it keeps — job logs, performance history — stays in this
    /// test's workspace, never the developer's folder
    /// (tests-write-real-config).
    pub fn cli(&self) -> Command {
        let mut cmd = Command::new(&self.cli_bin);
        cmd.arg("--config-dir").arg(&self.config_dir);
        cmd
    }

    /// Spawn an additional daemon in this context's workspace with its
    /// own module dir (`module_<name>`) and config (`<name>.toml`).
    /// The dual-daemon delegation tests build on this.
    pub fn spawn_second_daemon(&self, name: &str, opts: &DaemonOptions) -> SpawnedDaemon {
        spawn_daemon(
            &self.workspace,
            name,
            &self.workspace.join(format!("module_{name}")),
            opts,
        )
    }
}

// ---------------------------------------------------------------
// Child-process plumbing shared across binaries.
// ---------------------------------------------------------------

pub fn run_with_timeout(mut cmd: Command, timeout: Duration) -> std::process::Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn command");
    // Both pipes are drained while the command runs: one whose output
    // outgrows the pipe buffer (`blit completions shell bash` passed 64 KiB
    // with JOB_LOGS jl-3b's sub-verbs) would otherwise block writing and
    // never exit.
    fn drain<R: std::io::Read + Send + 'static>(
        pipe: Option<R>,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    match child.wait_timeout(timeout).expect("wait for process") {
        Some(status) => std::process::Output {
            status,
            stdout: stdout.join().expect("read stdout"),
            stderr: stderr.join().expect("read stderr"),
        },
        None => {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "command timed out after {:?}\nstdout:\n{}\nstderr:\n{}",
                timeout,
                String::from_utf8_lossy(&stdout.join().unwrap_or_default()),
                String::from_utf8_lossy(&stderr.join().unwrap_or_default())
            );
        }
    }
}

pub struct ChildGuard {
    pub child: Option<std::process::Child>,
    stderr: StderrCapture,
    diagnostics_reported: bool,
}

impl ChildGuard {
    fn new(child: std::process::Child, stderr: StderrCapture) -> Self {
        Self {
            child: Some(child),
            stderr,
            diagnostics_reported: false,
        }
    }

    /// Kill + reap now instead of at scope end — for tests that must
    /// assert on filesystem state after the daemon is gone.
    pub fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stderr.finish();
    }

    fn take_diagnostics(&mut self) -> String {
        self.diagnostics_reported = true;
        self.stderr.text()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let report = thread::panicking() && !self.diagnostics_reported;
        self.terminate();
        if report {
            let stderr = self.take_diagnostics();
            if !stderr.trim().is_empty() {
                eprintln!("captured daemon stderr during test panic:\n{stderr}");
            }
        }
    }
}

// ---------------------------------------------------------------
// In-process fake Blit gRPC servers (wire-shape tests).
// ---------------------------------------------------------------

/// A fake server running on its own thread + current_thread runtime;
/// Drop signals shutdown and joins the thread.
pub struct FakeServerGuard {
    pub port: u16,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Drop for FakeServerGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Serve `svc` on an ephemeral loopback port, production-shaped: the
/// builder comes from `blit_core::remote::grpc_server`, so fakes carry
/// the same HTTP/2 keepalive config as a real daemon
/// (tests-fake-server-config-skew).
pub fn spawn_fake_blit_server<S>(svc: S, label: &str) -> FakeServerGuard
where
    S: blit_core::generated::blit_server::Blit,
{
    // Unlike the daemon path there is no probe-to-bind gap here — the
    // listener is kept and handed to tonic — but the OS-assigned port
    // must still go through the shared claimed-set: it could otherwise
    // be a port `pick_unused_port` already promised to a daemon whose
    // own bind is still pending (that daemon would then die on
    // "address in use" or, worse, its test would ready-check against
    // this fake). Loop until the OS hands us an unclaimed port.
    let listener = loop {
        let candidate = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind fake server");
        let port = candidate.local_addr().expect("fake server addr").port();
        if claim_port(port) {
            break candidate;
        }
    };
    let port = listener.local_addr().expect("fake server addr").port();
    listener
        .set_nonblocking(true)
        .expect("set fake server nonblocking");
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let join = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fake server runtime");
        runtime.block_on(async move {
            use blit_core::generated::blit_server::BlitServer;
            use tokio_stream::wrappers::TcpListenerStream;

            let listener =
                tokio::net::TcpListener::from_std(listener).expect("tokio fake listener");
            blit_core::remote::grpc_server::production_server_builder()
                .add_service(blit_core::remote::grpc_server::watched(BlitServer::new(
                    svc,
                )))
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("fake server");
        });
    });

    wait_for_port(port, label);
    FakeServerGuard {
        port,
        shutdown: Some(shutdown_tx),
        join: Some(join),
    }
}

// ---------------------------------------------------------------
// local-move-loses-uncarried: the finding's tree, for every route.
// ---------------------------------------------------------------

/// A symbolic link at `link` holding `target`, made as a link to a
/// directory when `to_directory`. `false` where none can be made: Windows
/// makes one only for a privileged user, or in developer mode — and only
/// what needs links is then left out of a test.
pub fn symlink(target: &str, link: &Path, to_directory: bool) -> bool {
    #[cfg(unix)]
    {
        let _ = to_directory;
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        if to_directory {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
        } else {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link, to_directory);
        false
    }
}

/// The finding's tree (local-move-loses-uncarried), under `root`: one
/// file, `a.txt`; a link to it, a link to a directory, a link out of the
/// tree and one to nothing; an empty directory, `sub/empty`; and a
/// directory holding only a link, `onlylinks`. Returns the source and
/// the links made, each with the text it holds — none where no link can
/// be made.
pub fn finding_tree(root: &Path) -> (PathBuf, Vec<(&'static str, &'static str)>) {
    let src = root.join("src");
    fs::create_dir_all(src.join("sub/empty")).unwrap();
    fs::create_dir_all(src.join("onlylinks")).unwrap();
    fs::create_dir_all(root.join("elsewhere")).unwrap();
    fs::write(root.join("elsewhere/target.txt"), b"out of the tree").unwrap();
    fs::write(src.join("a.txt"), b"hello").unwrap();
    let mut links = Vec::new();
    for (name, target, to_directory) in [
        ("link-to-file", "a.txt", false),
        ("link-to-dir", "sub", true),
        ("onlylinks/out", "../../elsewhere/target.txt", false),
        ("dangling", "nowhere", false),
    ] {
        if symlink(target, &src.join(name), to_directory) {
            links.push((name, target));
        }
    }
    (src, links)
}

/// Where a move names an entry NAME (written with a slash between its
/// names) below a source typed as TYPED: the typed path with the
/// entry's names after it, as this system joins them.
pub fn entry_below(typed: &str, name: &str) -> PathBuf {
    name.split('/')
        .fold(PathBuf::from(typed), |at, part| at.join(part))
}

// ---------------------------------------------------------------
// A pseudo-terminal, to see what a person at a terminal sees.
// ---------------------------------------------------------------

/// What a run wrote to its terminal, and how it ended.
#[cfg(target_os = "linux")]
pub struct OnTerminal {
    pub bytes: Vec<u8>,
    pub status: std::process::ExitStatus,
}

/// Run `cmd` on a new pseudo-terminal of `cols` columns — standard input,
/// output and error, the terminal its controlling one, so Ctrl-C written
/// to it interrupts as a key does — with `TERM` set to `term`. Each of
/// `input` is written to the terminal `after` the start, as typed.
#[cfg(target_os = "linux")]
pub fn on_terminal(
    mut cmd: Command,
    cols: u16,
    term: &str,
    input: &[(Duration, &[u8])],
) -> OnTerminal {
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize {
        ws_row: 50,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes two descriptors it opened; `size` outlives it.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    };
    assert_eq!(opened, 0, "openpty");
    // SAFETY: both descriptors were just opened for us and are owned here.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    cmd.stdin(Stdio::from(slave.try_clone().expect("slave")))
        .stdout(Stdio::from(slave.try_clone().expect("slave")))
        .stderr(Stdio::from(slave))
        .env("TERM", term)
        .env_remove("COLUMNS");
    // SAFETY: only async-signal-safe calls, in the child before exec: a
    // session of its own, whose controlling terminal is its standard input.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn on the terminal");
    drop(cmd);
    let mut reading = fs::File::from(master);
    let mut writing = reading.try_clone().expect("the terminal");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 65536];
        // EIO once the last writer is gone: the run is over.
        while let Ok(read @ 1..) = reading.read(&mut buffer) {
            bytes.extend_from_slice(&buffer[..read]);
        }
        bytes
    });
    let started = std::time::Instant::now();
    let mut pending: Vec<(Duration, Vec<u8>)> = input
        .iter()
        .map(|(after, bytes)| (*after, bytes.to_vec()))
        .collect();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        pending.retain(|(after, bytes)| {
            if started.elapsed() < *after {
                return true;
            }
            writing.write_all(bytes).expect("type on the terminal");
            false
        });
        assert!(
            started.elapsed() < Duration::from_secs(180),
            "the run did not end"
        );
        thread::sleep(Duration::from_millis(10));
    };
    drop(writing);
    OnTerminal {
        bytes: reader.join().expect("read the terminal"),
        status,
    }
}
