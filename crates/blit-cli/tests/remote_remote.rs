use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::tempdir;

mod common;
use common::{run_with_timeout, spawn_fake_blit_server, DaemonOptions, SpawnedDaemon, TestContext};

/// Dual real daemons in one workspace: daemon A (the context's own
/// daemon) is the plain source; daemon B is the destination whose
/// delegation gate is under test. Harness lives in `common` (w9-3).
struct DualDaemonContext {
    _ctx: TestContext,
    _daemon_b: SpawnedDaemon,
    workspace: PathBuf,
    daemon_a_port: u16,
    daemon_b_port: u16,
    cli_bin: PathBuf,
    config_dir: PathBuf,
    module_a_dir: PathBuf,
    module_b_dir: PathBuf,
}

impl DualDaemonContext {
    fn new(dest_delegation: bool) -> Self {
        let ctx = TestContext::new();
        let daemon_b = ctx.spawn_second_daemon(
            "daemon_b",
            &DaemonOptions {
                delegation: dest_delegation,
                ..Default::default()
            },
        );

        Self {
            workspace: ctx.workspace.clone(),
            daemon_a_port: ctx.daemon_port,
            daemon_b_port: daemon_b.port,
            cli_bin: ctx.cli_bin.clone(),
            config_dir: ctx.config_dir.clone(),
            module_a_dir: ctx.module_dir.clone(),
            module_b_dir: daemon_b.module_dir.clone(),
            _ctx: ctx,
            _daemon_b: daemon_b,
        }
    }

    fn source_remote(&self) -> String {
        format!("127.0.0.1:{}:/test/", self.daemon_a_port)
    }

    fn dest_remote(&self) -> String {
        format!("127.0.0.1:{}:/test/", self.daemon_b_port)
    }

    fn counter_path(&self, name: &str) -> PathBuf {
        self.workspace.join(format!("{name}.counter"))
    }
}

#[test]
fn remote_to_remote_copy_delegates_directly_without_cli_byte_path() {
    let ctx = DualDaemonContext::new(true);
    let payload = vec![b'x'; 2 * 1024 * 1024];
    fs::write(ctx.module_a_dir.join("payload.bin"), &payload).expect("write src file");

    let counter = ctx.counter_path("direct");
    let output = run_blit(
        &ctx,
        &["copy", &ctx.source_remote(), &ctx.dest_remote()],
        Some(&counter),
    );
    assert_success(&output);

    assert_eq!(
        fs::read(ctx.module_b_dir.join("payload.bin")).unwrap(),
        payload
    );
    // The load-bearing byte-path-isolation pin (and the otp-10 deletion
    // proof's CLI half): a delegated remote→remote transfer moves its
    // payload daemon-to-daemon — the CLI process sends ZERO data-plane
    // bytes. Since otp-10c-1 there is no CLI relay source left in the
    // tree, so this counter is the sole (and sufficient) observable.
    let counters = read_counters(&counter);
    assert_eq!(
        counters.cli_data_plane_outbound_bytes, 0,
        "direct path must not send payload bytes from the CLI data plane"
    );
}

/// review otp-10c-1 F1: the POSITIVE control for the diagnostics
/// counter. Every other assertion in this file is
/// `cli_data_plane_outbound_bytes == 0`, and `read_counters` maps a
/// missing or unreadable counter file to zero — so if the
/// `--diagnostics-counter-file` wiring or the recording hook silently
/// broke, the load-bearing zero pins above would stay green vacuously.
/// A local→remote push puts the CLI in the byte path BY DESIGN (it is
/// the session SOURCE; payloads leave through its TCP data plane), so
/// the same flag, file, and parser must observe payload-sized bytes.
#[test]
fn local_to_remote_push_is_the_positive_counter_control() {
    let ctx = DualDaemonContext::new(false);
    let payload = vec![b'p'; 2 * 1024 * 1024];
    let src_dir = ctx.workspace.join("push_src");
    fs::create_dir_all(&src_dir).expect("mkdir push src");
    fs::write(src_dir.join("payload.bin"), &payload).expect("write src file");

    let counter = ctx.counter_path("positive_control");
    let output = run_blit(
        &ctx,
        &[
            "copy",
            src_dir.to_str().expect("utf8 src path"),
            &ctx.dest_remote(),
        ],
        Some(&counter),
    );
    assert_success(&output);
    // No trailing slash on the source, so the rsync rule copies the
    // directory itself into the module root.
    assert_eq!(
        fs::read(ctx.module_b_dir.join("push_src/payload.bin")).unwrap(),
        payload
    );

    let counters = read_counters(&counter);
    assert!(
        counters.cli_data_plane_outbound_bytes >= payload.len() as u64,
        "a CLI-source push must record payload-sized outbound data-plane \
         bytes through the same counter the zero pins read; counters={counters:?}"
    );
}

#[test]
fn remote_to_remote_gate_reject_does_not_fall_back_to_relay() {
    let ctx = DualDaemonContext::new(false);
    fs::write(ctx.module_a_dir.join("payload.bin"), b"payload").expect("write src file");

    let counter = ctx.counter_path("gate_reject");
    let output = run_blit(
        &ctx,
        &["copy", &ctx.source_remote(), &ctx.dest_remote()],
        Some(&counter),
    );
    assert!(
        !output.status.success(),
        "delegation-disabled destination should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("delegated pull is disabled"),
        "expected gate reason in stderr, got:\n{stderr}"
    );
    assert!(!ctx.module_b_dir.join("payload.bin").exists());

    let counters = read_counters(&counter);
    assert_eq!(counters.cli_data_plane_outbound_bytes, 0);
}

#[test]
fn stale_destination_unimplemented_does_not_fall_back_to_relay() {
    let work = tempdir().expect("tempdir");
    let config_dir = work.path().join("cli-config");
    fs::create_dir_all(&config_dir).expect("cli config");
    let cli_bin = common::cli_bin();
    let stale = spawn_fake_blit_server(UnimplementedBlit, "fake unimplemented destination");
    let counter = work.path().join("stale.counter");

    let src_remote = "127.0.0.1:9:/test/";
    let dst_remote = format!("127.0.0.1:{}:/test/", stale.port);
    let mut cmd = Command::new(cli_bin);
    cmd.arg("--config-dir")
        .arg(&config_dir)
        .arg("--diagnostics-counter-file")
        .arg(&counter)
        .arg("copy")
        .arg(src_remote)
        .arg(dst_remote);

    let output = run_with_timeout(cmd, Duration::from_secs(20));
    assert!(
        !output.status.success(),
        "stale destination should fail without fallback"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does not implement DelegatedPull"),
        "expected explicit upgrade/relay message, got:\n{stderr}"
    );

    let counters = read_counters(&counter);
    assert_eq!(counters.cli_data_plane_outbound_bytes, 0);
}

/// UTILITY_VERBS_LOCAL_PARITY AC-11 for `find`, a newer asker against a
/// daemon of an earlier contract: that daemon does not serve `FindPaths`
/// at all and answers "unimplemented" — it knows only the old request,
/// with other tests. `blit find` reports it as what it is, the two are
/// different builds, and prints nothing as an answer.
#[test]
fn find_against_a_daemon_too_old_to_know_it_is_refused_as_another_build() {
    let work = tempdir().expect("tempdir");
    let config_dir = work.path().join("cli-config");
    fs::create_dir_all(&config_dir).expect("cli config");
    let stale = spawn_fake_blit_server(UnimplementedBlit, "fake daemon of an earlier contract");
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(&config_dir)
        .arg("find")
        .arg(format!("127.0.0.1:{}:/test/", stale.port))
        .args(["-name", "*.txt"]);
    let output = run_with_timeout(cmd, Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(output.stdout.is_empty(), "nothing is answered: {stderr}");
    assert!(
        stderr.contains("does not serve `find`") && stderr.contains("another contract version"),
        "{stderr}"
    );
}

/// cr-uv1-5: a removal's answer is complete only when the daemon says it
/// is done. One that reports an entry and then ends — or fails — is not:
/// what it reported is printed, the command says the removal did not
/// finish, and it exits 1. Taken for a complete answer, it would read as
/// "one entry could not be removed, the rest is gone".
#[test]
fn rm_says_so_when_the_answer_stops_before_it_is_done() {
    let work = tempdir().expect("tempdir");
    let config_dir = work.path().join("cli-config");
    fs::create_dir_all(&config_dir).expect("cli config");
    let fake = spawn_fake_blit_server(UnimplementedBlit, "a daemon whose answer stops early");
    for (module, why) in [
        ("cut-short", "ended before it said it was done"),
        ("dies", "the disk went away"),
    ] {
        let operand = format!("127.0.0.1:{}:/{module}/tree", fake.port);
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir")
            .arg(&config_dir)
            .args(["rm", "-r", "-y"])
            .arg(&operand);
        let output = run_with_timeout(cmd, Duration::from_secs(20));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{module}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "blit rm: cannot remove '{operand}/sub/held': Permission denied"
            )),
            "{module}: what was reported is printed\n{stderr}"
        );
        assert!(
            stderr.contains("the removal did not finish") && stderr.contains(why),
            "{module}\n{stderr}"
        );

        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir")
            .arg(&config_dir)
            .args(["rm", "-r", "-y", "--json"])
            .arg(&operand);
        let output = run_with_timeout(cmd, Duration::from_secs(20));
        assert_eq!(output.status.code(), Some(1), "{module}");
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("JSON on stdout");
        assert_eq!(
            report["failures"].as_array().map(Vec::len),
            Some(1),
            "{report}"
        );
        assert_eq!(
            report["unfinished"].as_array().map(Vec::len),
            Some(1),
            "{report}"
        );
    }
}

/// cr-uv2-3: a request that got no answer is not a refusal. It was
/// reported as one — `cannot remove 'X'` for each operand, as if none had
/// gone — where the daemon may have removed some or all before the
/// connection was lost. It is unfinished: exit 1, and no operand named as
/// still there.
#[test]
fn rm_does_not_call_a_request_that_got_no_answer_a_refusal() {
    let work = tempdir().expect("tempdir");
    let config_dir = work.path().join("cli-config");
    fs::create_dir_all(&config_dir).expect("cli config");
    let fake = spawn_fake_blit_server(UnimplementedBlit, "a daemon that is lost mid-request");
    let operand = format!("127.0.0.1:{}:/no-answer/tree", fake.port);
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(&config_dir)
        .args(["rm", "-r", "-y"])
        .arg(&operand);
    let output = run_with_timeout(cmd, Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("the removal did not finish")
            && stderr.contains("no answer came")
            && stderr.contains("connection reset by peer"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("cannot remove"),
        "nothing is said to be still there\n{stderr}"
    );

    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(&config_dir)
        .args(["rm", "-r", "-y", "--json"])
        .arg(&operand);
    let output = run_with_timeout(cmd, Duration::from_secs(20));
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    assert_eq!(
        report["failures"].as_array().map(Vec::len),
        Some(0),
        "{report}"
    );
    assert_eq!(
        report["unfinished"].as_array().map(Vec::len),
        Some(1),
        "{report}"
    );
}

/// UTILITY_VERBS_LOCAL_PARITY AC-11 for removal, a newer asker against a
/// daemon of an earlier contract: that daemon does not serve `Rm` at all
/// and answers "unimplemented" — it knows only the old request, which
/// deleted a tree without being asked for a recursive removal. `blit rm`
/// reports it as what it is, the two are different builds, for every
/// operand, and exits 1.
#[test]
fn rm_against_a_daemon_too_old_to_know_it_is_refused_as_another_build() {
    let work = tempdir().expect("tempdir");
    let config_dir = work.path().join("cli-config");
    fs::create_dir_all(&config_dir).expect("cli config");
    let stale = spawn_fake_blit_server(UnimplementedBlit, "fake daemon of an earlier contract");
    let (one, other) = (
        format!("127.0.0.1:{}:/test/one", stale.port),
        format!("127.0.0.1:{}:/test/other", stale.port),
    );
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(&config_dir)
        .args(["rm", "-r", "-f"])
        .arg(&one)
        .arg(&other);
    let output = run_with_timeout(cmd, Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "{stderr}");
    for operand in [&one, &other] {
        assert!(
            stderr.contains(&format!(
                "blit rm: cannot remove '{operand}': the daemon does not serve `rm`"
            )),
            "{operand}: {stderr}"
        );
    }
    assert!(stderr.contains("another contract version"), "{stderr}");
}

/// UTILITY_VERBS_LOCAL_PARITY AC-11, a newer asker against a daemon of an
/// earlier contract: that daemon does not serve `Du`, `Df` or `Ls` at all
/// and answers "unimplemented". `blit du`, `blit df` and `blit ls` report it as what it
/// is — the two are different builds — naming the verb, and exit non-zero
/// with nothing printed as an answer.
#[test]
fn du_df_and_ls_against_a_daemon_too_old_to_know_them_are_refused_as_another_build() {
    let work = tempdir().expect("tempdir");
    let config_dir = work.path().join("cli-config");
    fs::create_dir_all(&config_dir).expect("cli config");
    let stale = spawn_fake_blit_server(UnimplementedBlit, "fake daemon of an earlier contract");
    let target = format!("127.0.0.1:{}:/test/", stale.port);
    for verb in ["du", "df", "ls"] {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir")
            .arg(&config_dir)
            .arg(verb)
            .arg(&target);
        let output = run_with_timeout(cmd, Duration::from_secs(20));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{verb}: {stderr}");
        assert!(output.stdout.is_empty(), "{verb}: nothing is answered");
        assert!(
            stderr.contains(&format!("does not serve `{verb}`"))
                && stderr.contains("another contract version"),
            "{verb}: {stderr}"
        );
    }
}

#[test]
fn source_refuses_destination_negotiation_does_not_fall_back_to_relay() {
    let ctx = DualDaemonContext::new(true);
    let rejecting_source = spawn_fake_blit_server(RejectingTransferBlit, "fake rejecting source");
    let counter = ctx.counter_path("source_refuses");
    let src_remote = format!("127.0.0.1:{}:/test/", rejecting_source.port);

    let output = run_blit(
        &ctx,
        &["copy", &src_remote, &ctx.dest_remote()],
        Some(&counter),
    );
    assert!(
        !output.status.success(),
        "source negotiation refusal should fail without fallback"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("source refused delegated pull"),
        "expected NEGOTIATE wording in stderr, got:\n{stderr}"
    );
    assert!(
        stderr.contains("source ACL rejected delegated peer"),
        "expected source refusal reason in stderr, got:\n{stderr}"
    );
    assert!(
        fs::read_dir(&ctx.module_b_dir).unwrap().next().is_none(),
        "destination should remain empty after source negotiation refusal"
    );

    let counters = read_counters(&counter);
    assert_eq!(counters.cli_data_plane_outbound_bytes, 0);
}

/// cr-r49-5: a source that refuses the destination daemon on purpose —
/// one of another contract (it does not serve a transfer at all), one whose
/// own gate refuses it — is not tried again under `--retry`: the refusal
/// carries no transport failure. Reruns are counted by the diagnostics
/// counter file's `transfer_retry` lines, never by words.
#[test]
fn a_source_that_refuses_on_purpose_is_not_tried_again() {
    let ctx = DualDaemonContext::new(true);
    let stale = spawn_fake_blit_server(UnimplementedBlit, "fake source of another contract");
    let rejecting = spawn_fake_blit_server(RejectingTransferBlit, "fake rejecting source");
    for (case, port) in [("stale", stale.port), ("rejecting", rejecting.port)] {
        let counter = ctx.counter_path(case);
        let src_remote = format!("127.0.0.1:{port}:/test/");
        let output = run_blit(
            &ctx,
            &[
                "copy",
                "--retry",
                "2",
                "--wait",
                "0",
                &src_remote,
                &ctx.dest_remote(),
            ],
            Some(&counter),
        );
        assert_eq!(output.status.code(), Some(1), "{case}: {output:?}");
        let reruns: Vec<String> = fs::read_to_string(&counter)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.split_whitespace().next() == Some("transfer_retry"))
            .map(str::to_string)
            .collect();
        assert!(reruns.is_empty(), "{case}: {reruns:?}\n{output:?}");
    }
}

fn run_blit(
    ctx: &DualDaemonContext,
    args: &[&str],
    counter: Option<&Path>,
) -> std::process::Output {
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir").arg(&ctx.config_dir);
    // audit-l39: --diagnostics-counter-file replaced the pre-0.1.1
    // BLIT_TEST_COUNTER_FILE env var. Both flags are global, so they
    // must appear before the subcommand.
    if let Some(path) = counter {
        cmd.arg("--diagnostics-counter-file").arg(path);
    }
    for arg in args {
        cmd.arg(arg);
    }
    run_with_timeout(cmd, Duration::from_secs(60))
}

fn assert_success(output: &std::process::Output) {
    if !output.status.success() {
        panic!(
            "blit failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[derive(Debug, Default)]
struct CounterValues {
    cli_data_plane_outbound_bytes: u64,
}

fn read_counters(path: &Path) -> CounterValues {
    let mut out = CounterValues::default();
    let Ok(contents) = fs::read_to_string(path) else {
        return out;
    };
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let value = parts
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if name == "cli_data_plane_outbound_bytes" {
            out.cli_data_plane_outbound_bytes =
                out.cli_data_plane_outbound_bytes.saturating_add(value);
        }
    }
    out
}

struct UnimplementedBlit;

#[tonic::async_trait]
impl blit_core::generated::blit_server::Blit for UnimplementedBlit {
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

    // otp-1: unified-session wire surface; fakes refuse like the
    // real service until otp-3/otp-4 (docs/TRANSFER_SESSION.md).
    async fn transfer(
        &self,
        _: tonic::Request<tonic::Streaming<blit_core::generated::TransferFrame>>,
    ) -> Result<tonic::Response<Self::TransferStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("otp-1 stub"))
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
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn ls(
        &self,
        _: tonic::Request<blit_core::generated::LsRequest>,
    ) -> Result<tonic::Response<Self::LsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn rm(
        &self,
        request: tonic::Request<blit_core::generated::RmRequest>,
    ) -> Result<tonic::Response<Self::RmStream>, tonic::Status> {
        use blit_core::generated::{rm_reply::Reply, RmFailure, RmFailures, RmReply};
        // cr-uv1-5: an answer that reports one entry and then stops —
        // ending, or failing — before it says it is done.
        let module = request.into_inner().module;
        // cr-uv2-3: no answer at all — the request went out and the
        // connection was lost.
        if module == "no-answer" {
            return Err(tonic::Status::unavailable("connection reset by peer"));
        }
        if module != "cut-short" && module != "dies" {
            return Err(tonic::Status::unimplemented("stale daemon"));
        }
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(RmReply {
                    reply: Some(Reply::Failures(RmFailures {
                        failures: vec![RmFailure {
                            operand: 0,
                            relative_path: "sub/held".into(),
                            raw_relative_path: None,
                            reason: "Permission denied".into(),
                        }],
                    })),
                }))
                .await;
            if module == "dies" {
                let _ = tx
                    .send(Err(tonic::Status::internal("the disk went away")))
                    .await;
            }
        });
        Ok(tonic::Response::new(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
    }

    async fn complete_path(
        &self,
        _: tonic::Request<blit_core::generated::CompletionRequest>,
    ) -> Result<tonic::Response<blit_core::generated::CompletionResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn list_modules(
        &self,
        _: tonic::Request<blit_core::generated::ListModulesRequest>,
    ) -> Result<tonic::Response<blit_core::generated::ListModulesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn find_paths(
        &self,
        _: tonic::Request<blit_core::generated::FindPathsRequest>,
    ) -> Result<tonic::Response<Self::FindPathsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn du(
        &self,
        _: tonic::Request<blit_core::generated::DuRequest>,
    ) -> Result<tonic::Response<Self::DuStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn df(
        &self,
        _: tonic::Request<blit_core::generated::DfRequest>,
    ) -> Result<tonic::Response<blit_core::generated::DfReply>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn delegated_pull(
        &self,
        _: tonic::Request<blit_core::generated::DelegatedPullRequest>,
    ) -> Result<tonic::Response<Self::DelegatedPullStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn get_state(
        &self,
        _: tonic::Request<blit_core::generated::GetStateRequest>,
    ) -> Result<tonic::Response<blit_core::generated::DaemonState>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn cancel_job(
        &self,
        _: tonic::Request<blit_core::generated::CancelJobRequest>,
    ) -> Result<tonic::Response<blit_core::generated::CancelJobResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }

    async fn clear_recent(
        &self,
        _: tonic::Request<blit_core::generated::ClearRecentRequest>,
    ) -> Result<tonic::Response<blit_core::generated::ClearRecentResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("stale daemon"))
    }
}

struct RejectingTransferBlit;

#[tonic::async_trait]
impl blit_core::generated::blit_server::Blit for RejectingTransferBlit {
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

    // otp-9b: the delegated dst daemon now opens the unified session
    // against this fake source, so the ACL refusal this fake models
    // lives on the Transfer surface too (the session client maps an
    // open-time PermissionDenied onto DELEGATION_REFUSED → NEGOTIATE).
    async fn transfer(
        &self,
        _: tonic::Request<tonic::Streaming<blit_core::generated::TransferFrame>>,
    ) -> Result<tonic::Response<Self::TransferStream>, tonic::Status> {
        Err(tonic::Status::permission_denied(
            "source ACL rejected delegated peer",
        ))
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
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn ls(
        &self,
        _: tonic::Request<blit_core::generated::LsRequest>,
    ) -> Result<tonic::Response<Self::LsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn rm(
        &self,
        _: tonic::Request<blit_core::generated::RmRequest>,
    ) -> Result<tonic::Response<Self::RmStream>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn complete_path(
        &self,
        _: tonic::Request<blit_core::generated::CompletionRequest>,
    ) -> Result<tonic::Response<blit_core::generated::CompletionResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn list_modules(
        &self,
        _: tonic::Request<blit_core::generated::ListModulesRequest>,
    ) -> Result<tonic::Response<blit_core::generated::ListModulesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn find_paths(
        &self,
        _: tonic::Request<blit_core::generated::FindPathsRequest>,
    ) -> Result<tonic::Response<Self::FindPathsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn du(
        &self,
        _: tonic::Request<blit_core::generated::DuRequest>,
    ) -> Result<tonic::Response<Self::DuStream>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn df(
        &self,
        _: tonic::Request<blit_core::generated::DfRequest>,
    ) -> Result<tonic::Response<blit_core::generated::DfReply>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn delegated_pull(
        &self,
        _: tonic::Request<blit_core::generated::DelegatedPullRequest>,
    ) -> Result<tonic::Response<Self::DelegatedPullStream>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn get_state(
        &self,
        _: tonic::Request<blit_core::generated::GetStateRequest>,
    ) -> Result<tonic::Response<blit_core::generated::DaemonState>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn cancel_job(
        &self,
        _: tonic::Request<blit_core::generated::CancelJobRequest>,
    ) -> Result<tonic::Response<blit_core::generated::CancelJobResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }

    async fn clear_recent(
        &self,
        _: tonic::Request<blit_core::generated::ClearRecentRequest>,
    ) -> Result<tonic::Response<blit_core::generated::ClearRecentResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "test only exercises pull_sync",
        ))
    }
}
