//! otp-9b loopback e2e: a delegated transfer rides the unified
//! `Transfer` session. Two in-process daemons — the CLI-facing dst
//! daemon (delegation-enabled) and the source daemon — with the
//! `DelegatedPull` RPC driven exactly as the CLI drives it. The dst
//! daemon validates through the gate, then initiates the session as
//! DESTINATION against the source daemon; this file pins that the
//! bytes land byte-identically, that mirror deletions run LOCALLY via
//! the session's one delete rule (no source-attested delete list),
//! and that `force_grpc` maps onto the session's in-stream carrier
//! (surfacing as the wire-compat `tcp_fallback_used` summary bit).
//!
//! The CLI-side byte-path isolation pin (no payload bytes through the
//! CLI) lives in `crates/blit-cli/tests/remote_remote.rs` and keeps
//! guarding the outer contract.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use blit_core::generated::blit_client::BlitClient;
use blit_core::generated::{
    delegated_pull_progress::Payload as ProgressPayload, DelegatedPullError, DelegatedPullProgress,
    DelegatedPullRequest, DelegatedPullSummary, MirrorMode, RemoteSourceLocator,
    TransferOperationSpec, TransportFailureKind,
};
use tokio::sync::oneshot;

use super::transfer_session_e2e::{assert_trees_identical, non_loopback_v4, write_tree, FileSpec};
use crate::delegation_gate::DelegationConfig;
use crate::metrics::TransferMetrics;
use crate::runtime::ModuleConfig;
use crate::service::BlitService;

/// One in-process daemon over a single module, with delegation
/// optionally enabled (the dst daemon needs it; the source does not).
struct Daemon {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<()>>,
    _root: tempfile::TempDir,
    root: PathBuf,
    /// ph-1c: this daemon's own isolated history store; the recording
    /// matrix asserts what each participant wrote here.
    perf_dir: tempfile::TempDir,
    /// jl-1b: this daemon's state dir; every job logs here.
    _job_state: tempfile::TempDir,
}

impl Daemon {
    async fn start(module: &str, delegation_enabled: bool) -> Self {
        Self::start_bound(module, delegation_enabled, Ipv4Addr::LOCALHOST.into()).await
    }

    /// data-plane-binds-all-addresses: a daemon whose client listener is
    /// bound to `bind`, what `--bind` names.
    async fn start_bound(module: &str, delegation_enabled: bool, bind: IpAddr) -> Self {
        let dir = tempfile::tempdir().expect("module dir");
        let canonical = dir.path().canonicalize().expect("canonical root");
        let mut modules = HashMap::new();
        modules.insert(
            module.to_string(),
            ModuleConfig {
                name: module.into(),
                path: canonical.clone(),
                canonical_root: canonical.clone(),
                read_only: false,
                _comment: None,
                delegation_allowed: true,
            },
        );
        let delegation = DelegationConfig {
            allow_delegated_pull: delegation_enabled,
            // Empty allowlist + master switch on = any host; the
            // operator-facing allowlist mechanics are pinned in
            // delegation_gate.rs.
            allowed_source_hosts: Vec::new(),
        };
        let perf_dir = tempfile::tempdir().expect("perf dir");
        let job_state = tempfile::tempdir().expect("job log state dir");
        let service = BlitService::from_runtime(
            modules,
            None,
            false,
            true,
            TransferMetrics::disabled(),
            delegation,
            Some(blit_core::perf_history::HistoryStore::at_dir(
                perf_dir.path().to_path_buf(),
            )),
        )
        .with_job_logs(Some(
            crate::job_logs::JobLogs::open(job_state.path(), blit_core::job_log::DEFAULT_KEEP)
                .expect("job logs"),
        ));
        let listener = tokio::net::TcpListener::bind((bind, 0))
            .await
            .unwrap_or_else(|err| panic!("bind daemon listener on {bind}: {err}"));
        let port = listener.local_addr().expect("listener addr").port();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            blit_core::remote::grpc_server::production_server_builder()
                .add_service(blit_core::remote::grpc_server::watched(
                    blit_core::generated::blit_server::BlitServer::new(service),
                ))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    async {
                        let _ = shutdown_rx.await;
                    },
                )
                .await
                .expect("in-process daemon serves");
        });
        Daemon {
            port,
            shutdown: Some(shutdown_tx),
            server: Some(server),
            _root: dir,
            root: canonical,
            perf_dir,
            _job_state: job_state,
        }
    }

    /// jl-1b: this daemon's finished log of job `id`, read back over
    /// `GetJobLog`, as `(role, events)`. Waits for the dispatcher to close
    /// it, which it does after the stream already ended.
    async fn job_log(&self, id: &str) -> (String, Vec<blit_core::job_log::EventBody>) {
        let endpoint = blit_core::remote::RemoteEndpoint {
            host: "127.0.0.1".into(),
            port: self.port,
            path: blit_core::remote::RemotePath::Discovery,
        };
        for _ in 0..500 {
            let fetched = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = std::sync::Arc::clone(&fetched);
            let read = blit_core::admin::jobs::read_job_logs(
                &endpoint,
                id,
                None,
                false,
                move |header, lines| {
                    let mut events = Vec::new();
                    for line in blit_core::job_log::LogLines::new(lines) {
                        if let blit_core::job_log::LogLine::Event(event) = line? {
                            events.push(event.body);
                        }
                    }
                    sink.lock()
                        .unwrap()
                        .push((header.role, header.finished, events));
                    Ok(())
                },
            )
            .await;
            if read.is_ok() {
                let mut logs = std::mem::take(&mut *fetched.lock().unwrap());
                if logs.len() == 1 && logs[0].1 {
                    let (role, _, events) = logs.remove(0);
                    return (role, events);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("job {id}'s log never finished");
    }

    /// The records this daemon's own store holds, oldest first.
    fn perf_records(&self) -> Vec<blit_core::perf_history::PerformanceRecord> {
        blit_core::perf_history::HistoryStore::at_dir(self.perf_dir.path().to_path_buf())
            .read_recent_records(0)
            .expect("read daemon perf store")
    }

    /// Wait for this daemon's own append: a served end records after
    /// it has already sent the peer its summary, so stream completion
    /// does not order the store write.
    async fn wait_for_perf_records(
        &self,
        n: usize,
    ) -> Vec<blit_core::perf_history::PerformanceRecord> {
        for _ in 0..200 {
            let records = self.perf_records();
            if records.len() >= n {
                return records;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "daemon store never reached {n} record(s): {:?}",
            self.perf_records()
        );
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(server) = self.server.take() {
            server.await.expect("server task joins");
        }
    }
}

fn spec(source_module: &str) -> TransferOperationSpec {
    TransferOperationSpec {
        spec_version: blit_core::remote::transfer::operation_spec::SUPPORTED_SPEC_VERSION,
        module: source_module.into(),
        source_path: String::new(),
        ..Default::default()
    }
}

/// Drive `DelegatedPull` on the dst daemon as the CLI does and collect
/// every progress event until the stream ends.
async fn run_delegated(
    dst_port: u16,
    src_port: u16,
    dst_module: &str,
    spec: TransferOperationSpec,
) -> Vec<DelegatedPullProgress> {
    run_delegated_as(dst_port, src_port, dst_module, spec, Default::default()).await
}

/// [`run_delegated`] for a run the CLI made (JOB_LOGS jl-2).
async fn run_delegated_as(
    dst_port: u16,
    src_port: u16,
    dst_module: &str,
    spec: TransferOperationSpec,
    run: blit_core::job_log::RunTag,
) -> Vec<DelegatedPullProgress> {
    run_delegated_from(dst_port, "127.0.0.1", src_port, dst_module, spec, run).await
}

/// [`run_delegated_as`] naming the source daemon as `src_host`.
async fn run_delegated_from(
    dst_port: u16,
    src_host: &str,
    src_port: u16,
    dst_module: &str,
    spec: TransferOperationSpec,
    run: blit_core::job_log::RunTag,
) -> Vec<DelegatedPullProgress> {
    let mut client = BlitClient::connect(format!("http://127.0.0.1:{dst_port}"))
        .await
        .expect("connect dst daemon");
    let mut stream = client
        .delegated_pull(DelegatedPullRequest {
            dst_module: dst_module.into(),
            dst_destination_path: String::new(),
            src: Some(RemoteSourceLocator {
                host: src_host.into(),
                port: src_port as u32,
            }),
            spec: Some(spec),
            trace_data_plane: false,
            detach: false,
            run_id: run.run_id.clone(),
            attempt: run.attempt,
        })
        .await
        .expect("delegated_pull opens")
        .into_inner();
    let mut events = Vec::new();
    while let Some(msg) = stream.message().await.expect("progress stream") {
        events.push(msg);
    }
    events
}

fn summary_of(events: &[DelegatedPullProgress]) -> &DelegatedPullSummary {
    events
        .iter()
        .find_map(|e| match &e.payload {
            Some(ProgressPayload::Summary(s)) => Some(s),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "no Summary event; events: {:?}",
                events.iter().map(|e| &e.payload).collect::<Vec<_>>()
            )
        })
}

fn assert_no_error(events: &[DelegatedPullProgress]) {
    if let Some(ProgressPayload::Error(e)) = events.iter().find_map(|e| match &e.payload {
        err @ Some(ProgressPayload::Error(_)) => err.as_ref(),
        _ => None,
    }) {
        panic!("delegated transfer errored: {e:?}");
    }
}

const SRC_TREE: &[FileSpec] = &[
    ("a.txt", b"alpha", 1_600_000_001),
    ("dir one/b.log", b"beta beta beta", 1_600_000_002),
    ("dir one/deeper/c.dat", b"gamma-content", 1_600_000_003),
];

/// otp-9b: the delegated transfer rides the unified session — bytes
/// land byte-identically on the dst module over the session's TCP data
/// plane, Started precedes Summary, and the summary counts what this
/// destination actually applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_transfer_rides_the_session_and_lands_bytes() {
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);

    let events = run_delegated(dst.port, src.port, "dstmod", spec("srcmod")).await;
    assert_no_error(&events);
    assert!(
        matches!(
            events.first().and_then(|e| e.payload.as_ref()),
            Some(ProgressPayload::Started(_))
        ),
        "Started leads the stream"
    );
    let summary = summary_of(&events);
    assert_eq!(summary.files_transferred, SRC_TREE.len() as u64);
    assert_eq!(
        summary.bytes_transferred,
        SRC_TREE.iter().map(|(_, c, _)| c.len() as u64).sum::<u64>()
    );
    assert!(
        !summary.tcp_fallback_used,
        "default delegated carrier is the session's TCP data plane"
    );
    assert_trees_identical(&src.root, &dst.root);

    src.stop().await;
    dst.stop().await;
}

/// ph-1c recording matrix, delegated legs (plan §Acceptance): BOTH
/// delegated daemon participants append to their OWN stores — the dst
/// daemon as a daemon-initiated remote→remote DESTINATION (the row a
/// flat `daemon_served` bucket would have collapsed, plan §Design), the
/// src daemon as a served SOURCE that is wire-indistinguishable from a
/// CLI-driven pull (`Initiator` enum docs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_participants_record_their_own_perf_history() {
    use blit_core::perf_history::{Initiator, LocalRole, Topology};

    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);

    let events = run_delegated(dst.port, src.port, "dstmod", spec("srcmod")).await;
    assert_no_error(&events);

    let total_bytes: u64 = SRC_TREE.iter().map(|(_, c, _)| c.len() as u64).sum();

    let dst_records = dst.wait_for_perf_records(1).await;
    assert_eq!(dst_records.len(), 1, "dst daemon appends exactly one row");
    let rec = &dst_records[0];
    assert_eq!(rec.topology, Topology::RemoteToRemote);
    assert_eq!(rec.local_role, LocalRole::Destination);
    assert_eq!(rec.initiator, Initiator::Daemon);
    assert_eq!(
        rec.peer_key.as_deref(),
        Some(format!("127.0.0.1:{}", dst.root.display()).as_str()),
        "dst keys the src host + its own destination root"
    );
    assert_eq!(rec.file_count, SRC_TREE.len());
    assert_eq!(rec.total_bytes, total_bytes);

    let src_records = src.wait_for_perf_records(1).await;
    assert_eq!(src_records.len(), 1, "src daemon appends exactly one row");
    let rec = &src_records[0];
    assert_eq!(
        rec.topology,
        Topology::Remote,
        "a served delegated leg is wire-indistinguishable from a CLI pull"
    );
    assert_eq!(rec.local_role, LocalRole::Source);
    assert_eq!(rec.initiator, Initiator::Cli);
    assert_eq!(rec.peer_key.as_deref(), Some("127.0.0.1"));
    assert_eq!(rec.total_bytes, total_bytes);

    src.stop().await;
    dst.stop().await;
}

/// ph-1c recording matrix, coordinator leg (plan §Acceptance): the CLI
/// coordinator of a delegated run records into the OPERATOR's store
/// from the destination's re-encoded summary — topology
/// `remote_to_remote`, role `coordinator`, keyed by the destination
/// endpoint it addressed. Drives the real library entry point
/// ([`run_delegated_pull`]) rather than the raw RPC so the record path
/// under test is the one the CLI ships.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_records_delegated_run_in_operator_store() {
    use blit_core::config;
    use blit_core::perf_history::{HistoryStore, Initiator, LocalRole, Topology};
    use blit_core::remote::endpoint::{RemoteEndpoint, RemotePath};
    use blit_core::remote::transfer::TransferLifecycleTrace;
    use blit_core::transfers::remote::{run_delegated_pull, DelegatedPullExecution};

    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);

    // The coordinator writes to `HistoryStore::user()` (the operator's
    // config dir); point the process-global override at a temp dir for
    // the duration. No other test in this binary touches it.
    let operator_dir = tempfile::tempdir().expect("operator store dir");
    let prev = config::config_dir_override();
    config::set_config_dir(operator_dir.path());

    let endpoint = |port: u16, module: &str| RemoteEndpoint {
        host: "127.0.0.1".into(),
        port,
        path: RemotePath::Module {
            module: module.into(),
            rel_path: PathBuf::new(),
        },
    };
    let execution = DelegatedPullExecution {
        src: endpoint(src.port, "srcmod"),
        dst: endpoint(dst.port, "dstmod"),
        options: Default::default(),
        trace_data_plane: false,
        dst_label: "dst".into(),
        detach: false,
        lifecycle_trace: TransferLifecycleTrace::disabled(),
        perf_history: true,
        run: Default::default(),
    };
    let outcome = run_delegated_pull(execution, None, |_| {}).await;

    // Restore the global before asserting so a failure cannot leak the
    // override into later tests.
    match prev {
        Some(prev) => config::set_config_dir(prev),
        None => config::clear_config_dir_override(),
    }
    let outcome = outcome.expect("delegated run succeeds");
    assert_eq!(outcome.summary.files_transferred, SRC_TREE.len() as u64);

    let records = HistoryStore::at_dir(operator_dir.path().to_path_buf())
        .read_recent_records(0)
        .expect("read operator store");
    assert_eq!(records.len(), 1, "coordinator appends exactly one row");
    let rec = &records[0];
    assert_eq!(rec.topology, Topology::RemoteToRemote);
    assert_eq!(rec.local_role, LocalRole::Coordinator);
    assert_eq!(rec.initiator, Initiator::Cli);
    assert_eq!(
        rec.peer_key.as_deref(),
        Some("127.0.0.1:/dstmod/"),
        "coordinator keys the destination endpoint it addressed"
    );
    assert_eq!(rec.file_count, SRC_TREE.len());
    assert_eq!(
        rec.total_bytes,
        SRC_TREE.iter().map(|(_, c, _)| c.len() as u64).sum::<u64>()
    );

    src.stop().await;
    dst.stop().await;
}

/// otp-9b: mirror deletions run LOCALLY on the dst daemon via the
/// session's one delete rule — there is no source-attested delete list
/// anymore, and a plain copy (mirror off) must not delete anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_mirror_purges_extraneous_locally() {
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);
    std::fs::write(dst.root.join("stale.bin"), b"extraneous").unwrap();

    // Plain copy first: the extraneous file must survive.
    let events = run_delegated(dst.port, src.port, "dstmod", spec("srcmod")).await;
    assert_no_error(&events);
    assert!(
        dst.root.join("stale.bin").exists(),
        "a plain delegated copy never deletes"
    );
    assert_eq!(summary_of(&events).entries_deleted, 0);

    // Mirror: the session's destination-local delete pass purges it.
    let events = run_delegated(
        dst.port,
        src.port,
        "dstmod",
        TransferOperationSpec {
            mirror_mode: MirrorMode::All as i32,
            ..spec("srcmod")
        },
    )
    .await;
    assert_no_error(&events);
    assert!(
        !dst.root.join("stale.bin").exists(),
        "delegated mirror purges extraneous dst entries locally"
    );
    assert_eq!(summary_of(&events).entries_deleted, 1);
    assert_trees_identical(&src.root, &dst.root);

    src.stop().await;
    dst.stop().await;
}

/// mirror-list-deletes-unlisted: a delegated request for a mirror together
/// with a list of files — handed to the destination daemon as a client of
/// an earlier build sends it — is refused at the request's gate, at the
/// DELEGATION_REJECTED phase and in the refusal's own words, before the
/// destination daemon contacts the source: no `Started`, and neither tree
/// changes. Under either scope, with a list of names, one that names
/// nothing, and a retry's exact paths (no retry asks for a mirror).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegated_mirror_of_a_list_is_refused_before_either_tree_changes() {
    use blit_core::generated::delegated_pull_error::Phase;
    use blit_core::generated::FilterSpec;
    use blit_core::transfer_session::MirrorListRefusal;

    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);
    write_tree(
        &dst.root,
        &[
            ("a.txt", b"old", 1_500_000_000),
            ("only.txt", b"not listed", 1_500_000_001),
            ("keep/deep.txt", b"not listed either", 1_500_000_002),
        ],
    );
    let tree = |root: &std::path::Path| {
        let mut out = std::collections::BTreeMap::new();
        for entry in walkdir_entries(root) {
            let rel = entry.strip_prefix(root).unwrap().to_path_buf();
            out.insert(rel, std::fs::read(&entry).ok());
        }
        out
    };
    let (src_before, dst_before) = (tree(&src.root), tree(&dst.root));
    let lists = [
        FilterSpec {
            files_from: vec!["a.txt".into()],
            files_from_set: true,
            ..FilterSpec::default()
        },
        FilterSpec {
            files_from_unnamed: vec!["./a.txt".into()],
            files_from_set: true,
            ..FilterSpec::default()
        },
        FilterSpec {
            files_from: vec!["a.txt".into()],
            files_from_set: true,
            files_from_exact: true,
            ..FilterSpec::default()
        },
    ];
    for mirror in [MirrorMode::All, MirrorMode::FilteredSubset] {
        for list in &lists {
            let case = format!("{mirror:?}, {list:?}");
            let events = run_delegated(
                dst.port,
                src.port,
                "dstmod",
                TransferOperationSpec {
                    mirror_mode: mirror as i32,
                    filter: Some(list.clone()),
                    ..spec("srcmod")
                },
            )
            .await;
            let payloads: Vec<_> = events.iter().map(|e| e.payload.clone()).collect();
            match payloads.as_slice() {
                [Some(ProgressPayload::Error(error))] => {
                    assert_eq!(error.phase, Phase::DelegationRejected as i32, "{case}");
                    assert_eq!(
                        error.upstream_message,
                        MirrorListRefusal.to_string(),
                        "{case}"
                    );
                }
                other => panic!("{case}: refused and nothing else, not {other:?}"),
            }
            assert_eq!(tree(&dst.root), dst_before, "{case}: the destination");
            assert_eq!(tree(&src.root), src_before, "{case}: the source");
        }
    }

    src.stop().await;
    dst.stop().await;
}

/// Every entry under `root`, directories included, deepest last.
fn walkdir_entries(root: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

/// cr-pfc4-1: a delegated MIRROR is the topology where the destination
/// contains a per-file failure and still deletes extraneous entries
/// (Q1(a)). The destination's
/// report must survive the re-encode into `DelegatedPullSummary` and
/// reach the initiating CLI: exact count plus the failing path. Pre-fix
/// the re-encode dropped both fields, so this delegated mirror reported
/// "3 files transferred" with a file silently absent.
///
/// A directory where the file belongs is the portable way to fail
/// exactly one file's write (the same fixture the sink's containment
/// unit tests use).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_summary_carries_the_destination_failure_report() {
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);
    std::fs::create_dir_all(dst.root.join("a.txt")).expect("block one destination path");

    let events = run_delegated(
        dst.port,
        src.port,
        "dstmod",
        TransferOperationSpec {
            mirror_mode: MirrorMode::All as i32,
            ..spec("srcmod")
        },
    )
    .await;
    assert_no_error(&events);

    let summary = summary_of(&events);
    assert_eq!(
        summary.files_failed, 1,
        "the initiator must see the destination's contained failure"
    );
    assert_eq!(summary.failures.len(), 1);
    assert_eq!(
        summary.failures[0].relative_path, "a.txt",
        "the report names the file that did not land"
    );
    assert!(
        !summary.failures[0].reason.is_empty(),
        "a carried failure keeps its reason chain"
    );
    // A failed file is never a transferred file: the other two landed.
    assert_eq!(summary.files_transferred, SRC_TREE.len() as u64 - 1);
    for (rel, content, _) in SRC_TREE.iter().filter(|(rel, _, _)| *rel != "a.txt") {
        assert_eq!(
            std::fs::read(dst.root.join(rel)).expect("healthy file landed"),
            *content,
            "containment keeps the rest of the manifest landing"
        );
    }

    src.stop().await;
    dst.stop().await;
}

/// otp-9b: `force_grpc` on the spec maps onto the session's in-stream
/// carrier, surfacing on the wire-compat `tcp_fallback_used` summary
/// bit (its historical meaning: "the gRPC byte fallback carried the
/// payload").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_force_grpc_rides_the_in_stream_carrier() {
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);

    let events = run_delegated(
        dst.port,
        src.port,
        "dstmod",
        TransferOperationSpec {
            force_grpc: true,
            ..spec("srcmod")
        },
    )
    .await;
    assert_no_error(&events);
    assert!(
        summary_of(&events).tcp_fallback_used,
        "force_grpc rides the in-stream carrier and reports on the wire-compat bit"
    );
    assert_trees_identical(&src.root, &dst.root);

    src.stop().await;
    dst.stop().await;
}

/// jl-1b: the delegated destination's log names the file that did not
/// land, with its reason, and the files that did; the job ends failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegated_pull_logs_each_file_and_the_failure() {
    use blit_core::job_log::{EventBody, Outcome, Role};
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);
    std::fs::create_dir_all(dst.root.join("a.txt")).expect("block one destination path");

    let events = run_delegated(dst.port, src.port, "dstmod", spec("srcmod")).await;
    assert_no_error(&events);
    let transfer_id = events
        .iter()
        .find_map(|event| match &event.payload {
            Some(ProgressPayload::Started(started)) => Some(started.transfer_id.clone()),
            _ => None,
        })
        .expect("Started names the job");

    let (role, log) = dst.job_log(&transfer_id).await;
    assert_eq!(role, "destination");
    // jl-1c: the destination's record of the job carries the count.
    let state = blit_core::admin::jobs::query(
        &blit_core::remote::RemoteEndpoint {
            host: "127.0.0.1".into(),
            port: dst.port,
            path: blit_core::remote::RemotePath::Discovery,
        },
        0,
    )
    .await
    .expect("GetState");
    let record = state
        .recent
        .iter()
        .find(|record| record.transfer_id == transfer_id)
        .expect("the job is in the recent list");
    assert!(record.ok);
    assert_eq!(record.files_failed, 1);
    let EventBody::RunStart(start) = &log[0] else {
        panic!("first event: {:?}", log[0]);
    };
    assert_eq!(
        (start.role, start.run.verb.as_str()),
        (Role::Destination, "delegated-pull")
    );
    // daemon-log-source-form: both ends as blit writes a daemon's path
    // everywhere else, and takes it back — the source by its locator, this
    // daemon by the address of it the request reached. The source was
    // `127.0.0.1:PORT/srcmod/`, a local path pasted back, and the
    // destination `/dstmod/`, with no host.
    assert_eq!(
        (start.run.source.as_str(), start.run.destination.as_str()),
        (
            format!("127.0.0.1:{}:/srcmod/", src.port).as_str(),
            format!("127.0.0.1:{}:/dstmod/", dst.port).as_str()
        ),
        "{start:?}"
    );
    for end in [&start.run.source, &start.run.destination] {
        let read = blit_core::remote::RemoteEndpoint::parse(end)
            .unwrap_or_else(|err| panic!("{end}: {err:#}"));
        assert!(
            matches!(read.path, blit_core::remote::RemotePath::Module { .. }),
            "{end}"
        );
    }
    let mut copied: Vec<&str> = log
        .iter()
        .filter_map(|event| match event {
            EventBody::FileCopied { path, .. } => Some(path.as_str()),
            _ => None,
        })
        .collect();
    copied.sort();
    assert_eq!(copied, ["dir one/b.log", "dir one/deeper/c.dat"]);
    let failed: Vec<(&str, &str)> = log
        .iter()
        .filter_map(|event| match event {
            EventBody::FileFailed { path, reason, .. } => Some((path.as_str(), reason.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(failed.len(), 1, "named once: {failed:?}");
    assert_eq!(failed[0].0, "a.txt");
    assert!(!failed[0].1.is_empty());
    assert!(matches!(
        log.last(),
        Some(EventBody::RunEnd { outcome: Outcome::Failed, detail: Some(detail) })
            if detail == "1 file(s) failed"
    ));

    src.stop().await;
    dst.stop().await;
}

/// RELEASE_1_0 G3: a delegated pull that fails once it has started — the
/// shape a `--detach` job's failure takes, the CLI long gone — keeps the
/// handler's own reason on its jobs row, so `blit jobs list` says why it
/// failed. The row used to carry only the marker
/// `delegated_pull handler failed`; the reason reached the log alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_delegated_pull_keeps_its_reason_on_the_jobs_row() {
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;

    // The source has no such module: its session refuses the open,
    // after the destination has connected and sent Started.
    let events = run_delegated(dst.port, src.port, "dstmod", spec("nosuchmod")).await;
    let transfer_id = events
        .iter()
        .find_map(|event| match &event.payload {
            Some(ProgressPayload::Started(started)) => Some(started.transfer_id.clone()),
            _ => None,
        })
        .expect("Started names the job");
    let reason = events
        .iter()
        .find_map(|event| match &event.payload {
            Some(ProgressPayload::Error(error)) => Some(error.upstream_message.clone()),
            _ => None,
        })
        .expect("the source refuses the open");
    assert!(reason.contains("nosuchmod"), "{reason}");

    let state = blit_core::admin::jobs::query(
        &blit_core::remote::RemoteEndpoint {
            host: "127.0.0.1".into(),
            port: dst.port,
            path: blit_core::remote::RemotePath::Discovery,
        },
        0,
    )
    .await
    .expect("GetState");
    let record = state
        .recent
        .iter()
        .find(|record| record.transfer_id == transfer_id)
        .expect("the job is in the recent list");
    assert!(!record.ok);
    assert_eq!(record.error_message, reason, "the row carries the reason");
    assert_ne!(record.error_message, "delegated_pull handler failed");

    src.stop().await;
    dst.stop().await;
}

/// jl-1b: a delegated pull refused before it starts keeps its own reason in
/// the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_delegated_pull_logs_why() {
    use blit_core::job_log::{EventBody, Outcome};
    let src = Daemon::start("srcmod", false).await;
    // Delegation off on the destination: the gate refuses.
    let dst = Daemon::start("dstmod", false).await;

    let events = run_delegated(dst.port, src.port, "dstmod", spec("srcmod")).await;
    let refusal = events
        .iter()
        .find_map(|event| match &event.payload {
            Some(ProgressPayload::Error(error)) => Some(error.upstream_message.clone()),
            _ => None,
        })
        .expect("the gate refuses");
    // The gate refuses before Started, so the stream names no job; the
    // job's one log on disk does.
    let logs_dir = dst._job_state.path().join("jobs").join("logs");
    let mut transfer_id = None;
    for _ in 0..500 {
        transfer_id = std::fs::read_dir(&logs_dir).ok().and_then(|entries| {
            entries.flatten().find_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(".jsonl.gz")?;
                blit_core::job_log::LogKey::from_file_stem(stem).map(|key| key.run_id().to_string())
            })
        });
        if transfer_id.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let transfer_id = transfer_id.expect("the refused job left a finished log");
    assert!(
        events
            .iter()
            .all(|event| !matches!(event.payload, Some(ProgressPayload::Started(_)))),
        "the refusal comes before Started"
    );

    let (_, log) = dst.job_log(&transfer_id).await;
    assert!(
        matches!(
            log.last(),
            Some(EventBody::RunEnd { outcome: Outcome::Failed, detail: Some(detail) })
                if *detail == refusal
        ),
        "{log:?}"
    );

    src.stop().await;
    dst.stop().await;
}

/// JOB_LOGS jl-2: both daemons of a delegated job log it under the run ID
/// the CLI sent — the destination from the request, the source from the
/// destination's own open — and with the session's number.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_daemons_log_a_delegated_job_under_one_run_id() {
    use blit_core::job_log::{EventBody, RunTag};
    let src = Daemon::start("srcmod", false).await;
    let dst = Daemon::start("dstmod", true).await;
    write_tree(&src.root, SRC_TREE);
    let run = RunTag {
        run_id: "0123456789abcdef0123456789abcdef".into(),
        attempt: 2,
    };

    let events = run_delegated_as(dst.port, src.port, "dstmod", spec("srcmod"), run.clone()).await;
    assert_no_error(&events);

    for (daemon, role) in [(&dst, "destination"), (&src, "source")] {
        let (logged_role, log) = daemon.job_log(&run.run_id).await;
        assert_eq!(logged_role, role);
        let EventBody::RunStart(start) = &log[0] else {
            panic!("first event: {:?}", log[0]);
        };
        assert_eq!(
            (start.run_id.as_str(), start.attempt),
            (run.run_id.as_str(), 2),
            "{role}"
        );
        assert!(
            start
                .run
                .job_id
                .as_deref()
                .is_some_and(|job| job.starts_with('t')),
            "{role} records its own job ID: {start:?}"
        );
    }

    src.stop().await;
    dst.stop().await;
}

/// The one error a failed delegated pull ended with.
fn error_of(events: &[DelegatedPullProgress]) -> &DelegatedPullError {
    events
        .iter()
        .find_map(|e| match &e.payload {
            Some(ProgressPayload::Error(error)) => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "no Error event; events: {:?}",
                events.iter().map(|e| &e.payload).collect::<Vec<_>>()
            )
        })
}

/// A proxy on the loopback to `127.0.0.1:target` that ends each connection
/// it carries once `cut_after` bytes have come back from the target — the
/// source's connection lost in mid-transfer. It ends it between two HTTP/2
/// frames: one ended in the middle of a frame is read by the HTTP/2
/// framing as an I/O error whose kind names nothing (tokio-util's
/// `decode_eof`, "bytes remaining on stream"), and is a gap of its own.
/// Its port.
async fn cutting_proxy(target: u16, cut_after: usize) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind proxy");
    let port = listener.local_addr().expect("proxy addr").port();
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            let Ok(outbound) = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, target)).await
            else {
                continue;
            };
            tokio::spawn(async move {
                let (mut in_read, mut in_write) = inbound.into_split();
                let (mut out_read, mut out_write) = outbound.into_split();
                let upstream =
                    tokio::spawn(
                        async move { tokio::io::copy(&mut in_read, &mut out_write).await },
                    );
                // The server's side is frames from its first byte: a 9-byte
                // header whose first three bytes are the payload's length.
                let mut carried = 0usize;
                let mut pending = Vec::new();
                let mut buf = vec![0u8; 16 * 1024];
                'carry: while carried < cut_after {
                    match out_read.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => pending.extend_from_slice(&buf[..n]),
                    }
                    while pending.len() >= 9 {
                        let length = usize::from(pending[0]) << 16
                            | usize::from(pending[1]) << 8
                            | usize::from(pending[2]);
                        if pending.len() < 9 + length {
                            break;
                        }
                        let frame: Vec<u8> = pending.drain(..9 + length).collect();
                        if in_write.write_all(&frame).await.is_err() {
                            break 'carry;
                        }
                        carried += frame.len();
                        if carried >= cut_after {
                            break 'carry;
                        }
                    }
                }
                // Both halves of both connections go: the destination
                // daemon's connection ends with no word from the source.
                upstream.abort();
                let _ = upstream.await;
            });
        }
    });
    port
}

/// cr-r49-5: a delegated pull that fails for a transport's failure says
/// which, as a field of its error — the kind its initiator's `--retry`
/// decides by, exactly as it decides on its own connection's: a source
/// that refuses the connection; a source whose connection is reset in
/// mid-transfer. A refusal the source means — a module it does not have —
/// carries none. It was all text, and the initiator could not tell one
/// from another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegated_pull_says_what_kind_of_transport_failure_ended_it() {
    use blit_core::generated::delegated_pull_error::Phase;
    use blit_core::remote::retry::{io_kind_of_transport_failure, is_retryable_io_kind};
    let dst = Daemon::start("dstmod", true).await;

    // Nothing listens where the source is said to be.
    let unused = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let events = run_delegated(dst.port, unused, "dstmod", spec("srcmod")).await;
    let error = error_of(&events);
    assert_eq!(error.phase, Phase::ConnectSource as i32, "{error:?}");
    assert_eq!(
        error.transport_failure,
        TransportFailureKind::ConnectionRefused as i32,
        "{error:?}"
    );

    // The source's connection is reset in mid-transfer: everything rides
    // the control connection (`force_grpc`), through a proxy that resets it
    // after the first 256 KiB the source sends of an 8 MiB file.
    let src = Daemon::start("srcmod", false).await;
    std::fs::write(src.root.join("big.bin"), vec![0x5au8; 8 * 1024 * 1024]).unwrap();
    let proxy = cutting_proxy(src.port, 256 * 1024).await;
    let mut in_stream = spec("srcmod");
    in_stream.force_grpc = true;
    let events = run_delegated(dst.port, proxy, "dstmod", in_stream).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.payload, Some(ProgressPayload::Started(_)))),
        "the transfer had started"
    );
    let error = error_of(&events);
    assert_eq!(error.phase, Phase::Transfer as i32, "{error:?}");
    let kind = io_kind_of_transport_failure(error.transport_failure);
    assert!(
        kind.is_some_and(is_retryable_io_kind),
        "the source gone in mid-transfer is a transport's failure: {kind:?}, {error:?}"
    );

    // A refusal the source means.
    let events = run_delegated(dst.port, src.port, "dstmod", spec("nosuchmod")).await;
    let error = error_of(&events);
    assert_eq!(error.phase, Phase::Negotiate as i32, "{error:?}");
    assert_eq!(
        error.transport_failure,
        TransportFailureKind::Unspecified as i32,
        "{error:?}"
    );

    src.stop().await;
    dst.stop().await;
}

/// data-plane-binds-all-addresses, delegated: the source daemon serves the
/// delegated session's data plane where the destination daemon's control
/// connection reached it, and the destination daemon dials that same
/// address — so the transfer rides the data plane whether the source daemon
/// is bound to the loopback, to one address of this machine, or to every
/// address reached on any of them. Cases this machine cannot stand up are
/// skipped, loudly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegated_transfer_rides_the_data_plane_whatever_the_source_is_bound_to() {
    let v4_loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let every_v4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    // (what the source daemon binds, the address the destination is told)
    let mut cases = vec![(v4_loopback, v4_loopback), (every_v4, v4_loopback)];
    match non_loopback_v4() {
        Some(lan) => {
            cases.push((lan, lan));
            cases.push((every_v4, lan));
        }
        None => eprintln!("SKIPPED (non-loopback cases): no non-loopback IPv4 address here"),
    }
    // delegated-ipv6-source-uri: and an IPv6 source, where this machine
    // has IPv6 — the destination daemon bracketed the validated literal
    // into the endpoint's host and the control URI bracketed it again
    // (`http://[[::1]]:…`), so the delegation failed at ConnectSource.
    let v6_loopback = IpAddr::V6(Ipv6Addr::LOCALHOST);
    if std::net::TcpListener::bind((v6_loopback, 0)).is_ok() {
        cases.push((v6_loopback, v6_loopback));
        cases.push((IpAddr::V6(Ipv6Addr::UNSPECIFIED), v6_loopback));
    } else {
        eprintln!("SKIPPED (IPv6 cases): no IPv6 loopback here");
    }
    for (bind, reach) in cases {
        let case = format!("source daemon bound to {bind}, reached on {reach}");
        let src = Daemon::start_bound("srcmod", false, bind).await;
        let dst = Daemon::start("dstmod", true).await;
        write_tree(&src.root, SRC_TREE);

        let events = run_delegated_from(
            dst.port,
            &reach.to_string(),
            src.port,
            "dstmod",
            spec("srcmod"),
            Default::default(),
        )
        .await;
        assert_no_error(&events);
        let summary = summary_of(&events);
        assert_eq!(summary.files_transferred, SRC_TREE.len() as u64, "{case}");
        assert!(
            !summary.tcp_fallback_used,
            "{case}: the delegated transfer rides the data plane"
        );
        assert_trees_identical(&src.root, &dst.root);

        src.stop().await;
        dst.stop().await;
    }
}

/// Drive `DelegatedPull` on the dst daemon into `dst_path` below its
/// module, and collect every progress event until the stream ends.
#[cfg(unix)]
async fn run_delegated_into(
    dst_port: u16,
    src_port: u16,
    dst_module: &str,
    dst_path: &str,
    spec: TransferOperationSpec,
) -> Vec<DelegatedPullProgress> {
    let mut client = BlitClient::connect(format!("http://127.0.0.1:{dst_port}"))
        .await
        .expect("connect dst daemon");
    let mut stream = client
        .delegated_pull(DelegatedPullRequest {
            dst_module: dst_module.into(),
            dst_destination_path: dst_path.into(),
            src: Some(RemoteSourceLocator {
                host: "127.0.0.1".into(),
                port: src_port as u32,
            }),
            spec: Some(spec),
            ..Default::default()
        })
        .await
        .expect("delegated_pull opens")
        .into_inner();
    let mut events = Vec::new();
    while let Some(msg) = stream.message().await.expect("progress stream") {
        events.push(msg);
    }
    events
}

/// TREE_FIDELITY D12 (slice 2), the real delegated service: once a delegated
/// pull's destination is judged and held — before the connection to the
/// source — `at`, a directory of the module, is moved aside to `at.saved`
/// and its path given a link to `to`, or another directory (with
/// `victims`, holding a `victim.txt` of its own).
#[cfg(unix)]
fn given_to_another_once_held(
    at: &std::path::Path,
    to: &std::path::Path,
    a_link: bool,
    victims: bool,
) -> impl Drop {
    struct Cleared(PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = super::delegated_pull::AFTER_THE_DESTINATION_IS_HELD.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    let (hook_at, to) = (at.to_path_buf(), to.to_path_buf());
    super::delegated_pull::AFTER_THE_DESTINATION_IS_HELD
        .lock()
        .expect("seams")
        .push((
            at.to_path_buf(),
            std::sync::Arc::new(move |_: &std::path::Path| {
                let mut saved = hook_at.clone().into_os_string();
                saved.push(".saved");
                std::fs::rename(&hook_at, saved).expect("move the destination aside");
                if a_link {
                    std::os::unix::fs::symlink(&to, &hook_at).expect("a link in its place");
                } else {
                    std::fs::create_dir(&hook_at).expect("another directory in its place");
                    if victims {
                        std::fs::write(hook_at.join("victim.txt"), b"keep").unwrap();
                    }
                }
            }),
        ));
    Cleared(at.to_path_buf())
}

/// TREE_FIDELITY D12 (slice 2): a daemon pulling from another holds its
/// destination where its check judged it, and the session writes beneath
/// that hold — for a destination that is there, and for one two names of
/// which are not there yet (made by descriptor beneath the part that was).
/// Once it is judged and held, before the connection to the source, the
/// part that stood is moved aside and its path given a link out of the
/// module, or another directory: nothing is written outside the module, and
/// nothing into what took the path, and nothing anywhere in the module but
/// beneath the directory held. (The writers' checks still judge by the
/// path: what the held place received is then refused, and those entries
/// fail.) Handed on by its path, the destination was held
/// only when the session made it, and everything went through the link
/// out, or into the other directory.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegated_destination_is_written_beneath_the_root_its_check_held() {
    for (missing, a_link) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("missing {missing}, a link {a_link}");
        let src = Daemon::start("srcmod", false).await;
        let dst = Daemon::start("dstmod", true).await;
        write_tree(&src.root, SRC_TREE);
        let outside = tempfile::tempdir().expect("outside");
        let outside = outside.path().canonicalize().expect("canonical outside");
        let at = dst.root.join("d");
        std::fs::create_dir_all(&at).unwrap();
        let _seam = given_to_another_once_held(&at, &outside, a_link, false);
        let dst_path = if missing { "d/new/deeper" } else { "d" };
        let events =
            run_delegated_into(dst.port, src.port, "dstmod", dst_path, spec("srcmod")).await;
        assert!(
            dst.root.join("d.saved").is_dir(),
            "{case}: the seam ran: {events:?}"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "{case}: nothing is written outside the module: {events:?}"
        );
        if !a_link {
            assert_eq!(
                std::fs::read_dir(&at).unwrap().count(),
                0,
                "{case}: nothing in the directory put at its path: {events:?}"
            );
        }
        // Nothing anywhere in the module but beneath the directory held.
        assert!(
            walkdir_entries(&dst.root)
                .iter()
                .all(|entry| entry.starts_with(dst.root.join("d.saved")) || entry == &at),
            "{case}: {:?}",
            walkdir_entries(&dst.root)
        );
        src.stop().await;
        dst.stop().await;
    }
}

/// TREE_FIDELITY D10 (slice 2), the real delegated service: a daemon
/// pulling from another under `mirror` deletes nothing in what took its
/// destination's path once it held it — a link out of the module, or
/// another directory, each holding a file the source does not have — nor
/// in the directory it held, which has one too: the delete pass starts
/// from the root held and refuses a root whose path names something else.
/// Its delete pass reaching the root again by its path, the other
/// directory's file was deleted — and, before the destination was held,
/// the session held whatever the path named and deleted there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegated_mirror_deletes_nothing_in_what_took_its_destinations_path() {
    for a_link in [false, true] {
        let case = format!("a link {a_link}");
        let src = Daemon::start("srcmod", false).await;
        let dst = Daemon::start("dstmod", true).await;
        write_tree(&src.root, SRC_TREE);
        let outside = tempfile::tempdir().expect("outside");
        let outside = outside.path().canonicalize().expect("canonical outside");
        std::fs::write(outside.join("victim.txt"), b"keep").unwrap();
        let at = dst.root.join("d");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("victim.txt"), b"keep").unwrap();
        let _seam = given_to_another_once_held(&at, &outside, a_link, true);
        let events = run_delegated_into(
            dst.port,
            src.port,
            "dstmod",
            "d",
            TransferOperationSpec {
                mirror_mode: MirrorMode::All as i32,
                ..spec("srcmod")
            },
        )
        .await;
        let kept = |path: &std::path::Path| std::fs::read(path).ok() == Some(b"keep".to_vec());
        assert!(
            kept(&outside.join("victim.txt")),
            "{case}: nothing outside the module is deleted: {events:?}"
        );
        assert!(
            kept(&dst.root.join("d.saved/victim.txt")),
            "{case}: nothing in the root held by a plan made of another: {events:?}"
        );
        if !a_link {
            assert!(
                kept(&at.join("victim.txt")),
                "{case}: nothing in the directory put at its path: {events:?}"
            );
        }
        src.stop().await;
        dst.stop().await;
    }
}
