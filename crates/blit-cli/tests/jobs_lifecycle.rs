//! w9-5: jobs/detach lifecycle e2e (tests-jobs-lifecycle-no-e2e).
//!
//! The detached-job lifecycle — `--detach` output, `jobs list`,
//! `jobs watch` to a terminal state, and the `jobs cancel` exit-code
//! contract (`docs/plan/TUI_DESIGN.md` §6.5: 0 cancelled / 1 not
//! found / 2 unsupported) — previously ran in zero tests; coverage
//! stopped at formatting/exit-code unit tests in `jobs.rs`. This file
//! is the regression net W4 needed before changing cancellation
//! (that change has since landed: D-2026-07-04-3 / w4-5 flipped
//! CancelJob dispatch on for the attached push/pull-shaped kinds,
//! so exit 2 no longer occurs for them; 0/1/2 mapping unchanged).
//!
//! Watch exit codes (see `run_jobs_watch`): 0 finished-ok,
//! 1 finished-failed, 2 not-found, 3 timeout-while-active.
//!
//! The dual-daemon delegation harness builds on the shared `common`
//! spawn primitives (consolidated by w9-3).

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

mod common;
use common::{run_with_timeout, spawn_fake_blit_server, DaemonOptions, SpawnedDaemon, TestContext};

// ---------------------------------------------------------------
// Single-daemon cases: list shape, cancel/watch unknown-id codes.
// ---------------------------------------------------------------

#[test]
fn jobs_list_on_idle_daemon_exits_zero_with_empty_active() {
    let ctx = TestContext::new();
    let remote = format!("127.0.0.1:{}", ctx.daemon_port);

    let mut cmd = ctx.cli();
    cmd.arg("jobs").arg("list").arg(&remote).arg("--json");
    let output = run_with_timeout(cmd, Duration::from_secs(30));

    assert_eq!(
        output.status.code(),
        Some(0),
        "jobs list must exit 0 once the RPC returns cleanly\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "jobs list --json must emit valid JSON ({err})\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    let active = json
        .get("active")
        .and_then(|a| a.as_array())
        .expect("JSON must carry an `active` array");
    assert!(
        active.is_empty(),
        "an idle daemon must report no active transfers, got: {active:?}"
    );
}

#[test]
fn jobs_cancel_unknown_id_exits_one() {
    let ctx = TestContext::new();
    let remote = format!("127.0.0.1:{}", ctx.daemon_port);

    let mut cmd = ctx.cli();
    cmd.arg("jobs")
        .arg("cancel")
        .arg(&remote)
        .arg("no-such-transfer-id");
    let output = run_with_timeout(cmd, Duration::from_secs(30));

    assert_eq!(
        output.status.code(),
        Some(1),
        "cancel of an unknown id must exit 1 (NotFound)\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jobs_watch_unknown_id_exits_two() {
    let ctx = TestContext::new();
    let remote = format!("127.0.0.1:{}", ctx.daemon_port);

    let mut cmd = ctx.cli();
    cmd.arg("jobs")
        .arg("watch")
        .arg(&remote)
        .arg("no-such-transfer-id")
        .arg("--timeout-secs")
        .arg("15");
    let output = run_with_timeout(cmd, Duration::from_secs(30));

    assert_eq!(
        output.status.code(),
        Some(2),
        "watch of an unknown id must exit 2 (NotFound)\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// tests-write-real-config (H16): a daemon given a state directory keeps
/// its recent transfers there, with its job logs and performance history,
/// and nothing in the per-user folder of the user it runs as. They went to
/// that folder whatever the state directory was: every daemon the test
/// suites start wrote its transfers into the developer's own.
#[test]
fn a_daemon_keeps_its_recent_transfers_in_its_state_directory() {
    let work = tempfile::tempdir().expect("tempdir");
    let workspace = work.path();
    // The daemon's per-user folder, where this test can look: Linux finds
    // it from XDG_CONFIG_HOME, macOS from the home folder. Windows asks the
    // system, so there only the state directory is looked at.
    let (home, xdg) = (workspace.join("home"), workspace.join("xdg-config"));
    let opts = DaemonOptions {
        envs: vec![
            ("HOME".into(), home.clone()),
            ("XDG_CONFIG_HOME".into(), xdg.clone()),
        ],
        ..Default::default()
    };
    let daemon = common::spawn_daemon(workspace, "blitd", &workspace.join("module"), &opts);
    let src = workspace.join("src");
    fs::create_dir_all(&src).expect("src");
    fs::write(src.join("a.txt"), b"one").expect("write");

    let mut push = Command::new(common::cli_bin());
    push.arg("--config-dir")
        .arg(workspace.join("cli-config"))
        .arg("copy")
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/", daemon.port));
    let output = run_with_timeout(push, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "push: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The record is written a moment after the transfer ends.
    let recents = common::state_directory(workspace, "blitd").join("recents.jsonl");
    let pushes = || -> usize {
        fs::read_to_string(&recents)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["kind"] == "push")
            .count()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pushes() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(pushes(), 1, "{} holds the push", recents.display());
    drop(daemon);

    let kept: Vec<PathBuf> = [&home, &xdg]
        .into_iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .collect();
    assert!(kept.is_empty(), "the per-user folder holds {kept:?}");
}

// ---------------------------------------------------------------
// Delegation harness (dual daemon / fake source) — built on the
// shared `common` spawn primitives (w9-3).
// ---------------------------------------------------------------

struct DelegationContext {
    _ctx: TestContext,
    _second: Option<SpawnedDaemon>,
    src_port: u16,
    dst_port: u16,
    cli_bin: PathBuf,
    config_dir: PathBuf,
    module_src_dir: Option<PathBuf>,
    module_dst_dir: PathBuf,
}

impl DelegationContext {
    /// Real source daemon + delegation-enabled destination daemon.
    fn with_real_source() -> Self {
        // The context's own daemon is the plain source; the
        // destination (whose delegation gate + job table are under
        // test) is the second daemon.
        let ctx = TestContext::new();
        let dst = ctx.spawn_second_daemon(
            "daemon_dst",
            &DaemonOptions {
                delegation: true,
                ..Default::default()
            },
        );

        Self {
            src_port: ctx.daemon_port,
            dst_port: dst.port,
            cli_bin: ctx.cli_bin.clone(),
            config_dir: ctx.config_dir.clone(),
            module_src_dir: Some(ctx.module_dir.clone()),
            module_dst_dir: dst.module_dir.clone(),
            _ctx: ctx,
            _second: Some(dst),
        }
    }

    /// Fake stalling source + delegation-enabled destination daemon.
    /// The fake's port is owned by the caller's `FakeServerGuard`.
    fn with_stalling_source(fake_port: u16) -> Self {
        let ctx = TestContext::builder().delegation(true).build();

        Self {
            src_port: fake_port,
            dst_port: ctx.daemon_port,
            cli_bin: ctx.cli_bin.clone(),
            config_dir: ctx.config_dir.clone(),
            module_src_dir: None,
            module_dst_dir: ctx.module_dir.clone(),
            _ctx: ctx,
            _second: None,
        }
    }

    fn source_remote(&self) -> String {
        format!("127.0.0.1:{}:/test/", self.src_port)
    }

    fn dest_remote(&self) -> String {
        format!("127.0.0.1:{}:/test/", self.dst_port)
    }

    fn dest_host(&self) -> String {
        format!("127.0.0.1:{}", self.dst_port)
    }

    fn run_blit(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(&self.cli_bin);
        cmd.arg("--config-dir").arg(&self.config_dir);
        for arg in args {
            cmd.arg(arg);
        }
        run_with_timeout(cmd, Duration::from_secs(60))
    }
}

/// Run a detached delegated copy and return the transfer_id parsed
/// from the `--json` detach output ({"outcome":"detached", ...}).
fn detach_copy(ctx: &DelegationContext) -> String {
    let src = ctx.source_remote();
    let dst = ctx.dest_remote();
    let output = ctx.run_blit(&["copy", &src, &dst, "--detach", "--json"]);
    assert!(
        output.status.success(),
        "detached copy must succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "--detach --json must emit valid JSON ({err})\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(
        json.get("outcome").and_then(|o| o.as_str()),
        Some("detached"),
        "detach JSON must carry outcome=detached, got: {json}"
    );
    let transfer_id = json
        .get("transfer_id")
        .and_then(|t| t.as_str())
        .expect("detach JSON must carry transfer_id");
    assert!(!transfer_id.is_empty(), "transfer_id must not be empty");
    transfer_id.to_string()
}

#[test]
fn detached_copy_watch_to_terminal_then_cancel_is_not_found() {
    let ctx = DelegationContext::with_real_source();
    fs::write(
        ctx.module_src_dir
            .as_ref()
            .expect("real source")
            .join("payload.txt"),
        b"jobs-lifecycle-e2e",
    )
    .expect("write src file");

    let transfer_id = detach_copy(&ctx);

    // Watch the detached job to its terminal state. Whether the
    // tiny transfer is still active at subscribe time or already in
    // the recent ring, finished-ok exits 0 on both paths.
    let dest_host = ctx.dest_host();
    let watch = ctx.run_blit(&[
        "jobs",
        "watch",
        &dest_host,
        &transfer_id,
        "--timeout-secs",
        "30",
        "--json",
    ]);
    assert_eq!(
        watch.status.code(),
        Some(0),
        "watch must reach finished-ok\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&watch.stdout),
        String::from_utf8_lossy(&watch.stderr)
    );

    // The byte path was daemon-to-daemon; the payload must be on dst.
    let dest_file = ctx.module_dst_dir.join("payload.txt");
    assert_eq!(
        fs::read(&dest_file).expect("dst payload must exist"),
        b"jobs-lifecycle-e2e",
        "delegated copy must land the payload on the destination module"
    );

    // The finished job must be visible in `jobs list` (recent ring).
    let list = ctx.run_blit(&["jobs", "list", &dest_host, "--json"]);
    assert_eq!(list.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        stdout.contains(&transfer_id),
        "finished transfer must appear in jobs list, got:\n{stdout}"
    );

    // Cancelling a finished job is NotFound → exit 1 (§6.5).
    let cancel = ctx.run_blit(&["jobs", "cancel", &dest_host, &transfer_id]);
    assert_eq!(
        cancel.status.code(),
        Some(1),
        "cancel of a finished transfer must exit 1 (NotFound)\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cancel.stdout),
        String::from_utf8_lossy(&cancel.stderr)
    );
}

/// Defect (c) of 2026-10-07, closed by JOB_LOGS jl-1c: a detached
/// remote-to-remote job whose one file failed on its own used to be
/// recorded ok, and `jobs watch` reported success. Now `watch` exits 1 and
/// names the file and its reason (from the job's log), `jobs list` shows
/// the count, and `jobs log` shows the file.
#[test]
fn a_detached_job_with_a_failed_file_is_not_reported_as_success() {
    let ctx = DelegationContext::with_real_source();
    let src_dir = ctx.module_src_dir.as_ref().expect("real source");
    fs::write(src_dir.join("blocked.txt"), b"never lands").expect("write src file");
    fs::write(src_dir.join("fine.txt"), b"lands").expect("write src file");
    // A folder in the way fails the one file on its own.
    fs::create_dir_all(ctx.module_dst_dir.join("blocked.txt")).expect("block one path");

    let transfer_id = detach_copy(&ctx);
    let dest_host = ctx.dest_host();

    let watch = ctx.run_blit(&[
        "jobs",
        "watch",
        &dest_host,
        &transfer_id,
        "--timeout-secs",
        "30",
    ]);
    let watch_err = text(&watch.stderr);
    assert_eq!(
        watch.status.code(),
        Some(1),
        "a job with a failed file is not a success
stderr:
{watch_err}"
    );
    assert!(
        watch_err.contains("1 file(s) failed in transfer"),
        "watch says files failed:
{watch_err}"
    );
    assert!(
        watch_err.contains("  blocked.txt: "),
        "watch names the file and its reason:
{watch_err}"
    );
    assert_eq!(
        fs::read(ctx.module_dst_dir.join("fine.txt")).expect("the healthy file landed"),
        b"lands"
    );

    let list = ctx.run_blit(&["jobs", "list", &dest_host, "--json"]);
    let state: serde_json::Value = serde_json::from_slice(&list.stdout).expect("list JSON");
    let record = state["recent"]
        .as_array()
        .and_then(|recent| {
            recent
                .iter()
                .find(|job| job["transfer_id"] == transfer_id.as_str())
        })
        .unwrap_or_else(|| panic!("the job is in the recent list: {state}"));
    assert_eq!(record["files_failed"], 1, "{record}");
    let human = ctx.run_blit(&["jobs", "list", &dest_host]);
    assert!(
        text(&human.stdout).contains("FAILED: 1 file(s) did not land"),
        "{}",
        text(&human.stdout)
    );

    let log = ctx.run_blit(&["jobs", "log", &dest_host, &transfer_id]);
    assert!(log.status.success(), "{}", text(&log.stderr));
    assert!(
        text(&log.stdout).contains("FAILED   blocked.txt: "),
        "{}",
        text(&log.stdout)
    );
    // JOB_LOGS jl-3, acceptance "Detached": this machine's record of the
    // run, settled from the daemon, names the file that failed.
    let job = settled_local_job(&ctx, 1);
    assert_eq!(job["outcome"], "failed", "{job}");
    assert_eq!(job["files_failed"], 1, "{job}");
    assert_eq!(job["failures"][0]["path"], "blocked.txt", "{job}");
    assert!(
        !job["failures"][0]["reason"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "{job}"
    );
    assert_eq!(job["failures_truncated"], false, "{job}");

    // JOB_LOGS jl-4, acceptance "Detached": with the folder out of the
    // way, `blit jobs retry` sends exactly the file that failed — not the
    // one that landed, though it has changed at the source since — and the
    // retry, detached again, settles from its daemon.
    fs::remove_dir_all(ctx.module_dst_dir.join("blocked.txt")).expect("free the path");
    fs::write(src_dir.join("fine.txt"), b"changed since").expect("change the landed file");
    let run_id = job["run_id"].as_str().expect("run ID").to_string();
    let retried = ctx.run_blit(&["jobs", "retry", &run_id]);
    assert!(retried.status.success(), "{}", text(&retried.stderr));
    let retry = settled_local_job(&ctx, 2);
    assert_eq!(retry["parent"], run_id.as_str(), "{retry}");
    assert_eq!(retry["attempt"], 2, "{retry}");
    assert_eq!(retry["outcome"], "ok", "{retry}");
    assert_eq!(retry["files_copied"], 1, "{retry}");
    assert_eq!(
        fs::read(ctx.module_dst_dir.join("blocked.txt")).expect("landed on retry"),
        b"never lands"
    );
    assert_eq!(
        fs::read(ctx.module_dst_dir.join("fine.txt")).expect("the landed file"),
        b"lands",
        "the retry sent only the failed file"
    );
}

/// RELEASE_1_0 G3: a detached remote-to-remote job that fails on its
/// daemon shows why in `blit jobs list <host>` — the job's own reason, not
/// the marker `delegated_pull handler failed`, which used to be all the list
/// said (the reason reached `blit jobs log` alone).
#[test]
fn a_failed_detached_job_shows_why_in_jobs_list() {
    let ctx = DelegationContext::with_real_source();
    // The source has no such module: its session refuses the open once
    // the destination has started the job and the CLI has detached.
    let missing = format!("127.0.0.1:{}:/nosuchmod/", ctx.src_port);
    let detached = ctx.run_blit(&["copy", &missing, &ctx.dest_remote(), "--detach", "--json"]);
    assert!(
        detached.status.success(),
        "the copy detaches before the job fails\nstdout:\n{}\nstderr:\n{}",
        text(&detached.stdout),
        text(&detached.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&detached.stdout).expect("detach JSON");
    let transfer_id = json["transfer_id"]
        .as_str()
        .expect("transfer_id")
        .to_string();
    let dest_host = ctx.dest_host();

    let watch = ctx.run_blit(&[
        "jobs",
        "watch",
        &dest_host,
        &transfer_id,
        "--timeout-secs",
        "30",
    ]);
    assert_eq!(
        watch.status.code(),
        Some(1),
        "the job failed\nstderr:\n{}",
        text(&watch.stderr)
    );

    let list = ctx.run_blit(&["jobs", "list", &dest_host]);
    assert!(list.status.success(), "{}", text(&list.stderr));
    let listed = text(&list.stdout);
    let row = listed
        .lines()
        .find(|line| line.contains(&transfer_id))
        .unwrap_or_else(|| panic!("the job is in the list:\n{listed}"));
    assert!(
        row.contains("FAILED: ") && row.contains("module 'nosuchmod' not found"),
        "the row says why the job failed: {row}"
    );
    assert!(!row.contains("delegated_pull handler failed"), "{row}");
}

#[test]
fn cancel_of_active_delegated_job_exits_zero() {
    // A fake source that accepts the gRPC connection but never
    // answers the Transfer open: the destination daemon emits
    // Started (the ActiveJobs row registers synchronously at
    // dispatch, before the handler runs), then stalls inside its
    // initiated session — a deterministic window in which the job
    // is active and cancelable.
    let fake = spawn_stalling_source();
    let ctx = DelegationContext::with_stalling_source(fake.port);

    let transfer_id = detach_copy(&ctx);

    let dest_host = ctx.dest_host();
    let cancel = ctx.run_blit(&["jobs", "cancel", &dest_host, &transfer_id]);
    assert_eq!(
        cancel.status.code(),
        Some(0),
        "cancel of an active delegated job must exit 0 (Cancelled)\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cancel.stdout),
        String::from_utf8_lossy(&cancel.stderr)
    );
}

/// mapped-ipv4-not-loopback, through the real binaries: a daemon listening
/// on `::` serves both families, and sees a client at 127.0.0.1 as
/// `::ffff:127.0.0.1`. A job started from `[::1]` and cancelled from
/// 127.0.0.1 — loopback, which may always cancel — is cancelled; it was
/// refused, "may only be cancelled by the peer that started it". And a
/// client at 127.0.0.1 is listed as 127.0.0.1, as a daemon listening on an
/// IPv4 address lists it. Skipped, loudly, where there is no IPv6 loopback
/// or `::` serves no IPv4 here (an IPv6 socket the system makes IPv6-only).
#[test]
fn a_daemon_on_both_families_takes_127_0_0_1_for_loopback() {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
    let Ok(probe) = TcpListener::bind("[::]:0") else {
        eprintln!("SKIPPED: no IPv6 here");
        return;
    };
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let fake = spawn_stalling_source();
    common::ensure_daemon_built();
    let work = tempfile::tempdir().unwrap();
    let module = work.path().join("module");
    fs::create_dir_all(&module).unwrap();
    let config = work.path().join("dst.toml");
    fs::write(
        &config,
        toml::to_string(&common::DaemonConfig {
            daemon: common::DaemonSection {
                bind: "::".into(),
                port,
                no_mdns: true,
            },
            modules: vec![common::ModuleSection {
                name: "test".into(),
                path: module.clone(),
                comment: None,
                read_only: false,
                delegation_allowed: true,
            }],
            delegation: Some(common::DelegationSection {
                allow_delegated_pull: true,
                allowed_source_hosts: vec!["127.0.0.1".into()],
            }),
        })
        .unwrap(),
    )
    .unwrap();
    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut daemon = Daemon(
        Command::new(common::daemon_bin())
            .arg("--config")
            .arg(&config)
            .args(["--bind", "::", "--port", &port.to_string()])
            .env("STATE_DIRECTORY", work.path().join("state"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the daemon"),
    );
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    let started = std::time::Instant::now();
    while TcpStream::connect(v6).is_err() {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "the daemon did not start on [::]:{port}"
        );
        assert!(started.elapsed() < Duration::from_secs(30), "no daemon");
        std::thread::sleep(Duration::from_millis(50));
    }
    if TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).is_err() {
        eprintln!("SKIPPED: a daemon listening on `::` serves no IPv4 here");
        return;
    }

    let blit = |words: &[&str]| {
        let mut cmd = common::cli_command();
        cmd.args(words);
        run_with_timeout(cmd, Duration::from_secs(60))
    };
    let detach = |destination: String| {
        let source = format!("127.0.0.1:{}:/test/", fake.port);
        let output = blit(&["copy", &source, &destination, "--detach", "--json"]);
        assert!(output.status.success(), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["transfer_id"].as_str().unwrap().to_string()
    };
    // One job started from [::1], one from 127.0.0.1.
    let from_v6 = detach(format!("[::1]:{port}:/test/a/"));
    let from_v4 = detach(format!("127.0.0.1:{port}:/test/b/"));

    let list = blit(&["jobs", "list", "--json", &format!("127.0.0.1:{port}")]);
    assert!(list.status.success(), "{list:?}");
    let state: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let peer_of = |id: &str| {
        state["active"]
            .as_array()
            .and_then(|active| active.iter().find(|job| job["transfer_id"] == id))
            .and_then(|job| job["peer"].as_str())
            .unwrap_or_else(|| panic!("{id} is not active: {state}"))
            .to_string()
    };
    let v4_peer: SocketAddr = peer_of(&from_v4).parse().unwrap();
    assert_eq!(
        v4_peer.ip(),
        std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
        "the client at 127.0.0.1 is listed as itself: {state}"
    );
    let v6_peer: SocketAddr = peer_of(&from_v6).parse().unwrap();
    assert_eq!(v6_peer.ip(), std::net::IpAddr::V6(Ipv6Addr::LOCALHOST));

    // 127.0.0.1 is loopback: it cancels the job [::1] started.
    let cancel = blit(&["jobs", "cancel", &format!("127.0.0.1:{port}"), &from_v6]);
    assert_eq!(
        cancel.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cancel.stdout),
        String::from_utf8_lossy(&cancel.stderr)
    );
    let cancel = blit(&["jobs", "cancel", &format!("[::1]:{port}"), &from_v4]);
    assert_eq!(cancel.status.code(), Some(0), "{cancel:?}");
}

/// jobs-list-json-order: a daemon's recent transfers were newest first as
/// text and oldest first under `--json`. One order: newest first.
#[test]
fn a_daemons_recent_transfers_are_newest_first_as_text_and_as_json() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let run = |args: &[&str]| {
        let mut cmd = Command::new(&ctx.cli_bin);
        cmd.arg("--config-dir").arg(&ctx.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(60))
    };
    for dst in ["first", "second", "third"] {
        let pushed = run(&[
            "copy",
            &format!("{}/", src.display()),
            &format!("{host}:/test/{dst}/"),
        ]);
        assert!(
            pushed.status.success(),
            "{}",
            String::from_utf8_lossy(&pushed.stderr)
        );
    }
    let listed = run(&["jobs", "list", "--json", &host]);
    let state: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let paths: Vec<&str> = state["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["third", "second", "first"], "{state}");
    let text = run(&["jobs", "list", &host]);
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    let at = |path: &str| {
        text.find(&format!("test/{path} "))
            .unwrap_or_else(|| panic!("{text}"))
    };
    assert!(
        at("third") < at("second") && at("second") < at("first"),
        "{text}"
    );
}

/// cancel-refusal-wrong-exit: a cancel the daemon refuses exited 1 — the
/// status for "no active transfer has that ID" — with nothing on standard
/// output under `--json`, and words that named the wire's call and a
/// source location. It exits 2, "the daemon cannot cancel it", and says so
/// in its own words, and as its outcome under `--json`.
#[test]
fn a_cancel_the_daemon_refuses_exits_two_and_says_so() {
    let fake = spawn_stalling_source();
    let host = format!("127.0.0.1:{}", fake.port);
    let run = |args: &[&str]| {
        let mut cmd = common::cli_command();
        cmd.args(args);
        run_with_timeout(cmd, Duration::from_secs(60))
    };
    let said = |output: &std::process::Output| {
        format!(
            "exit {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let refused = run(&["jobs", "cancel", &host, "t1-0"]);
    assert_eq!(refused.status.code(), Some(2), "{}", said(&refused));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("did not cancel transfer 't1-0'"),
        "{}",
        said(&refused)
    );
    for wire in ["CancelJob", "Location:", ".rs:"] {
        assert!(!stderr.contains(wire), "{wire}: {}", said(&refused));
    }
    let refused = run(&["jobs", "cancel", "--json", &host, "t1-0"]);
    assert_eq!(refused.status.code(), Some(2), "{}", said(&refused));
    let json: serde_json::Value = serde_json::from_slice(&refused.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", said(&refused)));
    assert_eq!(json["outcome"], "refused", "{json}");
    assert_eq!(json["transfer_id"], "t1-0", "{json}");

    // names-raw-on-terminal: an ID that holds an escape sequence is shown,
    // not obeyed.
    let hostile = run(&["jobs", "cancel", &host, "t1\u{1b}[7m"]);
    assert_eq!(hostile.status.code(), Some(2), "{}", said(&hostile));
    let stderr = String::from_utf8_lossy(&hostile.stderr);
    assert!(
        !stderr.contains('\u{1b}') && stderr.contains("'t1\\u{1b}[7m'"),
        "{}",
        said(&hostile)
    );

    let empty = run(&["jobs", "cancel", &host, ""]);
    assert_eq!(empty.status.code(), Some(2), "{}", said(&empty));
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(
        stderr.contains("a transfer ID is needed"),
        "{}",
        said(&empty)
    );
    assert!(!stderr.contains("CancelJobRequest"), "{}", said(&empty));
}

// ---------------------------------------------------------------
// Fake stalling source: a tonic server whose Transfer open never
// answers. Everything else is unimplemented. Served through the
// shared production-shaped scaffold (common::spawn_fake_blit_server).
// ---------------------------------------------------------------

fn spawn_stalling_source() -> common::FakeServerGuard {
    spawn_fake_blit_server(StallingTransferBlit, "fake stalling source")
}

struct StallingTransferBlit;

#[tonic::async_trait]
impl blit_core::generated::blit_server::Blit for StallingTransferBlit {
    type FindPathsStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::FindPathsReply, tonic::Status>,
    >;
    type DuStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::DuReply, tonic::Status>,
    >;
    type LsStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::LsReply, tonic::Status>,
    >;
    type RmStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::RmReply, tonic::Status>,
    >;
    type DelegatedPullStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::DelegatedPullProgress, tonic::Status>,
    >;
    type SubscribeStream = std::pin::Pin<
        Box<
            dyn tokio_stream::Stream<
                    Item = Result<blit_core::generated::DaemonEvent, tonic::Status>,
                > + Send,
        >,
    >;

    type TransferStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::TransferFrame, tonic::Status>,
    >;

    /// otp-9b: the delegated dst daemon opens the unified session
    /// against this fake, so the stall this fake models lives on the
    /// Transfer surface — accept the RPC and never answer.
    async fn transfer(
        &self,
        _: tonic::Request<tonic::Streaming<blit_core::generated::TransferFrame>>,
    ) -> Result<tonic::Response<Self::TransferStream>, tonic::Status> {
        std::future::pending::<()>().await;
        unreachable!("pending() never resolves")
    }

    type GetJobLogStream = tokio_stream::wrappers::ReceiverStream<
        Result<blit_core::generated::JobLogChunk, tonic::Status>,
    >;

    async fn get_job_log(
        &self,
        _: tonic::Request<blit_core::generated::GetJobLogRequest>,
    ) -> Result<tonic::Response<Self::GetJobLogStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("test double"))
    }

    async fn subscribe(
        &self,
        _: tonic::Request<blit_core::generated::SubscribeRequest>,
    ) -> Result<tonic::Response<Self::SubscribeStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn ls(
        &self,
        _: tonic::Request<blit_core::generated::LsRequest>,
    ) -> Result<tonic::Response<Self::LsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn rm(
        &self,
        _: tonic::Request<blit_core::generated::RmRequest>,
    ) -> Result<tonic::Response<Self::RmStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn complete_path(
        &self,
        _: tonic::Request<blit_core::generated::CompletionRequest>,
    ) -> Result<tonic::Response<blit_core::generated::CompletionResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn list_modules(
        &self,
        _: tonic::Request<blit_core::generated::ListModulesRequest>,
    ) -> Result<tonic::Response<blit_core::generated::ListModulesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn find_paths(
        &self,
        _: tonic::Request<blit_core::generated::FindPathsRequest>,
    ) -> Result<tonic::Response<Self::FindPathsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn du(
        &self,
        _: tonic::Request<blit_core::generated::DuRequest>,
    ) -> Result<tonic::Response<Self::DuStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn df(
        &self,
        _: tonic::Request<blit_core::generated::DfRequest>,
    ) -> Result<tonic::Response<blit_core::generated::DfReply>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn delegated_pull(
        &self,
        _: tonic::Request<blit_core::generated::DelegatedPullRequest>,
    ) -> Result<tonic::Response<Self::DelegatedPullStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn get_state(
        &self,
        _: tonic::Request<blit_core::generated::GetStateRequest>,
    ) -> Result<tonic::Response<blit_core::generated::DaemonState>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }

    async fn cancel_job(
        &self,
        _: tonic::Request<blit_core::generated::CancelJobRequest>,
    ) -> Result<tonic::Response<blit_core::generated::CancelJobResponse>, tonic::Status> {
        // cancel-refusal-wrong-exit: as a daemon refuses a caller that did
        // not start the transfer.
        Err(tonic::Status::permission_denied(
            "transfer may only be cancelled by the peer that started it",
        ))
    }

    async fn clear_recent(
        &self,
        _: tonic::Request<blit_core::generated::ClearRecentRequest>,
    ) -> Result<tonic::Response<blit_core::generated::ClearRecentResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stalling fake source"))
    }
}

/// JOB_LOGS jl-2, jl-3: a `--detach` command's own log ends `detached`,
/// naming the daemon and the job the run went on as; its record here waits
/// on that daemon, and `blit jobs list` here asks it and keeps how the run
/// ended.
#[test]
fn a_detached_run_is_recorded_here_and_settled_from_its_daemon() {
    let ctx = DelegationContext::with_real_source();
    fs::write(
        ctx.module_src_dir
            .as_ref()
            .expect("real source")
            .join("payload.txt"),
        b"jobs-lifecycle-e2e",
    )
    .expect("write src file");

    let transfer_id = detach_copy(&ctx);
    let job = settled_local_job(&ctx, 1);
    let run_id = job["run_id"].as_str().expect("run ID").to_string();
    assert_eq!(job["outcome"], "ok", "{job}");
    assert_eq!(job["files_copied"], 1, "{job}");
    // Kept here: the daemon is not asked again.
    let on_disk: serde_json::Value = serde_json::from_slice(
        &fs::read(job["record_file"].as_str().expect("record file")).expect("the record"),
    )
    .expect("record JSON");
    assert_eq!(on_disk["state"], "finished", "{on_disk}");

    let log = ctx.run_blit(&["jobs", "log", &run_id]);
    assert!(log.status.success(), "{}", text(&log.stderr));
    let own = text(&log.stdout);
    assert!(
        own.contains(&format!(
            "end      detached: runs on {} as job {transfer_id}",
            ctx.dest_host()
        )),
        "{own}"
    );
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The newest of the `count` jobs this machine ran, once `blit jobs list`
/// reports it settled (a detached run is asked of its daemon until it has
/// ended there).
fn settled_local_job(ctx: &DelegationContext, count: usize) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let listed = ctx.run_blit(&["jobs", "list", "--json"]);
        assert!(listed.status.success(), "{}", text(&listed.stderr));
        let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("JSON");
        let jobs = listing["jobs"].as_array().expect("jobs");
        assert_eq!(jobs.len(), count, "{listing}");
        if jobs[0]["state"] == "finished" {
            return jobs[0].clone();
        }
        assert!(
            jobs[0]["state"]["waiting"]["job_id"].is_string(),
            "a detached run waits on its daemon: {listing}"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "never settled: {listing}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The run-start event of each log `jobs log --json` printed: its pass
/// (`attempt`) and the daemon's ID for that pass (`run.job_id`).
fn logged_passes(json_lines: &[u8]) -> Vec<(u64, String)> {
    let mut passes: Vec<(u64, String)> = String::from_utf8_lossy(json_lines)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["kind"] == "run-start")
        .map(|start| {
            (
                start["attempt"].as_u64().expect("attempt"),
                start["run"]["job_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    passes.sort();
    passes
}

/// jobs-watch-other-pass: a run that took two passes through the same
/// destination daemon — the main pass, two files failed; the retry pass,
/// one of them landed. `jobs watch` and `jobs log` of the retry pass's
/// transfer ID show what that pass did, and say that the run has another
/// pass and how to see it. They showed the run's every pass: `jobs watch`
/// named the file the retry had landed ("the job's log names 2 of the 1
/// failed file(s)"), and `jobs log` printed the main pass's log.
#[test]
fn a_pass_shows_its_own_failures_and_log_and_names_its_runs_other_passes() {
    let ctx = DelegationContext::with_real_source();
    let src = ctx.module_src_dir.clone().expect("a real source");
    fs::write(src.join("freed.txt"), b"lands on the retry").expect("write");
    fs::write(src.join("kept.txt"), b"never lands").expect("write");
    // A directory where each file goes: the destination cannot write it.
    for blocked in ["freed.txt", "kept.txt"] {
        fs::create_dir_all(ctx.module_dst_dir.join(blocked)).expect("block");
    }
    let counters = ctx.module_dst_dir.with_file_name("counters.txt");
    let child = Command::new(&ctx.cli_bin)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("--diagnostics-counter-file")
        .arg(&counters)
        .args(["copy", "--yes", "--retries", "1", "--retry-wait", "4"])
        .arg(ctx.source_remote())
        .arg(ctx.dest_remote())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn blit");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(&counters)
        .unwrap_or_default()
        .lines()
        .any(|line| line.starts_with("retry_wait_seconds "))
    {
        assert!(std::time::Instant::now() < deadline, "no retry wait began");
        std::thread::sleep(Duration::from_millis(25));
    }
    fs::remove_dir_all(ctx.module_dst_dir.join("freed.txt")).expect("free one");
    let copied = child.wait_with_output().expect("wait for blit");
    assert_eq!(copied.status.code(), Some(2), "{}", text(&copied.stderr));

    // The destination's two passes, one run.
    let listed = ctx.run_blit(&["jobs", "list", &ctx.dest_host(), "--json"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("JSON");
    let recent = listing["recent"].as_array().expect("recent");
    assert_eq!(recent.len(), 2, "{listing}");
    let run_id = recent[0]["run_id"].as_str().expect("run_id").to_string();
    assert!(!run_id.is_empty() && recent[1]["run_id"] == run_id.as_str());
    let pass = |failed: u64| {
        recent
            .iter()
            .find(|record| record["files_failed"] == failed)
            .and_then(|record| record["transfer_id"].as_str())
            .unwrap_or_else(|| panic!("a pass that failed {failed}: {listing}"))
            .to_string()
    };
    let (main, retry) = (pass(2), pass(1));

    // `jobs watch` of the retry pass: its one failure, not the main pass's.
    let watched = ctx.run_blit(&["jobs", "watch", &ctx.dest_host(), &retry]);
    let said = text(&watched.stderr);
    assert_eq!(watched.status.code(), Some(1), "{said}");
    assert!(said.contains("kept.txt"), "{said}");
    assert!(!said.contains("freed.txt"), "the retry landed it:\n{said}");
    assert!(!said.contains("the job's log names"), "{said}");
    assert!(
        said.contains(&main) && said.contains(&format!("jobs log {} {run_id}", ctx.dest_host())),
        "names the other pass and how to see every one:\n{said}"
    );
    // ... and of the main pass: both of its failures.
    let watched = ctx.run_blit(&["jobs", "watch", &ctx.dest_host(), &main]);
    let said = text(&watched.stderr);
    assert!(
        said.contains("kept.txt") && said.contains("freed.txt"),
        "{said}"
    );
    assert!(!said.contains("the job's log names"), "{said}");

    // `jobs log` of the retry pass: its log alone; of the run: every pass.
    let logged = ctx.run_blit(&["jobs", "log", &ctx.dest_host(), &retry, "--json"]);
    assert!(logged.status.success(), "{}", text(&logged.stderr));
    assert_eq!(logged_passes(&logged.stdout), [(2, retry.clone())]);
    let said = text(&logged.stderr);
    assert!(
        said.contains(&main) && said.contains(&format!("jobs log {} {run_id}", ctx.dest_host())),
        "names the other pass and how to see every one:\n{said}"
    );
    let logged = ctx.run_blit(&["jobs", "log", &ctx.dest_host(), &run_id, "--json"]);
    assert!(logged.status.success(), "{}", text(&logged.stderr));
    assert_eq!(logged_passes(&logged.stdout), [(1, main), (2, retry)]);
}
