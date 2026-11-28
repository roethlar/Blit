//! `jobs list` — fetch the in-flight + recent-transfer snapshot
//! from a remote daemon's `GetState` RPC.
//!
//! Used by `blit jobs list <remote>` (sub-slice b-5) and, in
//! the future, the TUI's F1/F2 panes (A.1). Returns the raw
//! wire `DaemonState` plus typed helpers; the CLI/TUI layer
//! does its own formatting.

use crate::generated::{
    job_log_chunk, CancelJobRequest, ClearRecentRequest, DaemonEvent, DaemonState,
    GetJobLogRequest, GetStateRequest, JobLogHeader, SubscribeRequest,
};
use crate::job_log::Role;
use crate::remote::endpoint::RemoteEndpoint;
use eyre::Result;
use std::io::{self, BufRead, Read};
use tonic::Code;

/// Issue the `GetState` RPC against `remote`. `recent_limit = 0`
/// asks the daemon for its default ring depth (50 today).
/// Larger non-zero values truncate the response server-side;
/// values larger than the ring return everything the ring
/// holds, no error.
pub async fn query(remote: &RemoteEndpoint, recent_limit: u32) -> Result<DaemonState> {
    let uri = remote.control_plane_uri();
    let mut client = crate::client::connect_with_timeout(uri.clone()).await?;

    let response = client
        .get_state(GetStateRequest { recent_limit })
        .await
        .map_err(|status| eyre::eyre!(status.message().to_string()))?;

    Ok(response.into_inner())
}

/// Outcome of a `CancelJob` RPC. The wire surface encodes
/// cancel / not-found / unsupported via gRPC status codes;
/// this enum is the typed view CLI / TUI consumers match on
/// without re-deriving status semantics each time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelJobOutcome {
    /// The daemon fired the cancellation token. The handler
    /// will tear down on its next `.await` resolve.
    Cancelled { transfer_id: String },
    /// No active transfer matched the requested id.
    NotFound { transfer_id: String },
    /// The transfer exists but its kind's dispatch policy gates
    /// `CancelJob` off. Since D-2026-07-04-3 flipped push and
    /// pull_sync on, only the daemon's history-only `Pull` kind is
    /// gated — no active row of that kind can exist, so this arm
    /// is kept for contract completeness, not as an expected
    /// outcome.
    Unsupported {
        transfer_id: String,
        message: String,
    },
    /// cancel-refusal-wrong-exit: the transfer is there, and the daemon
    /// does not let this caller cancel it — only the address that started
    /// it, or a loopback address, may (`PermissionDenied`).
    Refused { transfer_id: String },
}

/// Issue the `CancelJob` RPC against `remote`. Errors only on
/// transport failures or an unexpected status; outcomes that
/// are part of the contract (NotFound, FailedPrecondition,
/// Ok) get mapped onto [`CancelJobOutcome`] for the caller to
/// render.
pub async fn cancel(remote: &RemoteEndpoint, transfer_id: &str) -> Result<CancelJobOutcome> {
    let uri = remote.control_plane_uri();
    let mut client = crate::client::connect_with_timeout(uri.clone()).await?;

    let result = client
        .cancel_job(CancelJobRequest {
            transfer_id: transfer_id.to_string(),
        })
        .await;

    match result {
        Ok(response) => {
            let body = response.into_inner();
            // The daemon echoes the transfer_id back; fall
            // back to the request id if the server returned
            // empty (shouldn't happen with the current
            // implementation, but defensive).
            let id = if body.transfer_id.is_empty() {
                transfer_id.to_string()
            } else {
                body.transfer_id
            };
            Ok(CancelJobOutcome::Cancelled { transfer_id: id })
        }
        Err(status) => match status.code() {
            Code::NotFound => Ok(CancelJobOutcome::NotFound {
                transfer_id: transfer_id.to_string(),
            }),
            Code::FailedPrecondition => Ok(CancelJobOutcome::Unsupported {
                transfer_id: transfer_id.to_string(),
                message: status.message().to_string(),
            }),
            // cancel-refusal-wrong-exit: by the status's code, never its
            // words.
            Code::PermissionDenied => Ok(CancelJobOutcome::Refused {
                transfer_id: transfer_id.to_string(),
            }),
            _ => Err(eyre::eyre!(
                "the daemon did not cancel transfer '{transfer_id}' ({}): {}",
                status.code(),
                status.message()
            )),
        },
    }
}

/// Issue the `ClearRecent` RPC against `remote` (rec-2). Wipes the
/// daemon's recent-transfers list (`GetState.recent[]`) — both the
/// in-memory ring and its persisted `recents.jsonl` store — and returns
/// the number of entries removed. Never affects the daemon's
/// `perf_local.jsonl` planner telemetry. Errors only on transport /
/// unexpected-status failures; clearing an already-empty list is a
/// well-defined no-op that returns `0`.
pub async fn clear_recent(remote: &RemoteEndpoint) -> Result<u32> {
    let uri = remote.control_plane_uri();
    let mut client = crate::client::connect_with_timeout(uri.clone()).await?;

    let response = client
        .clear_recent(ClearRecentRequest {})
        .await
        .map_err(|status| {
            eyre::eyre!(
                "ClearRecent failed ({}): {}",
                status.code(),
                status.message()
            )
        })?;

    Ok(response.into_inner().cleared)
}

/// Open a `Subscribe` stream against `remote`, optionally
/// filtered to a single `transfer_id`. Returns the raw tonic
/// streaming response — CLI / TUI consumers iterate the stream
/// and map `DaemonEvent` payloads to their own rendering shape.
///
/// `transfer_id_filter` of `""` subscribes to all transfer-
/// related events on the daemon; a non-empty value scopes the
/// stream to that transfer_id (c-5a). `event_mask` is reserved
/// for future event-category filtering and passed through as 0.
///
/// `replay_recent` (c-5b): when true AND `transfer_id_filter`
/// is non-empty, the daemon replays the row's recent event
/// ring before forwarding live broadcast events. Lets a
/// late-joining consumer (e.g. `blit jobs watch`) pick up
/// the in-flight history without waiting for the next live
/// progress tick.
pub async fn subscribe(
    remote: &RemoteEndpoint,
    transfer_id_filter: &str,
    replay_recent: bool,
) -> Result<tonic::Streaming<DaemonEvent>> {
    let uri = remote.control_plane_uri();
    let mut client = crate::client::connect_with_timeout(uri.clone()).await?;
    let response = client
        .subscribe(SubscribeRequest {
            event_mask: 0,
            replay_recent,
            transfer_id_filter: transfer_id_filter.to_string(),
        })
        .await
        .map_err(|status| eyre::eyre!(status.message().to_string()))?;
    Ok(response.into_inner())
}

/// Single-poll snapshot for the watch path. Either we found
/// the row alive in `GetState.active[]`, or it had already
/// drained into `recent[]`, or it isn't in either (transfer
/// completed before the ring rotated it out, or never
/// existed).
#[derive(Debug, Clone)]
pub enum WatchSnapshot {
    /// Transfer is in flight. Embeds the active row.
    Active(crate::generated::ActiveTransfer),
    /// Transfer has completed (success or failure). Embeds
    /// the record from the ring.
    Finished(crate::generated::TransferRecord),
    /// No row found in either table. The transfer either
    /// never existed or rotated out of the recent ring.
    NotFound,
}

/// Look the transfer up in a freshly fetched daemon state.
/// Pure helper used by the watch loop; carved out so unit
/// tests can drive it with synthetic `DaemonState` values
/// without standing up a tonic server.
///
/// `recent[]` precedence intentional: if the same id somehow
/// appears in both (it shouldn't — Drop removes-then-pushes
/// atomically under the table lock), we report Finished
/// rather than Active because the row's terminal record is
/// the authoritative one.
pub fn watch_snapshot(state: &DaemonState, transfer_id: &str) -> WatchSnapshot {
    for r in state.recent.iter().rev() {
        if r.transfer_id == transfer_id {
            return WatchSnapshot::Finished(r.clone());
        }
    }
    for a in &state.active {
        if a.transfer_id == transfer_id {
            return WatchSnapshot::Active(a.clone());
        }
    }
    WatchSnapshot::NotFound
}

/// Human-readable label for a `TransferKind` proto enum value.
/// Stable across releases — the CLI formatter and any TUI both
/// render to this string. Unknown values (from a forward-version
/// daemon emitting a kind we don't know yet) render as
/// `"unknown"` so the row stays visible.
pub fn kind_label(kind: i32) -> &'static str {
    use crate::generated::TransferKind;
    match TransferKind::try_from(kind) {
        Ok(TransferKind::Push) => "push",
        Ok(TransferKind::Pull) => "pull",
        Ok(TransferKind::PullSync) => "pull_sync",
        Ok(TransferKind::DelegatedPull) => "delegated_pull",
        Ok(TransferKind::Unspecified) | Err(_) => "unknown",
    }
}

/// Fetch the logs `remote` kept for job `transfer_id` — in `role` only, when
/// given — and hand each to `consume` as it streams in (JOB_LOGS jl-1b):
/// its header, and its JSON lines decoded (see
/// [`crate::job_log::decode`]). `consume` runs on a blocking thread and
/// reads each log as its bytes arrive, so a log of any size is never held
/// in memory; it should read each log to its end before returning. With
/// `wait_finished` the daemon first waits, bounded, for the job's logs to
/// finish (review cr-jl1c-1); a log still unfinished then arrives with
/// `finished` false.
pub async fn read_job_logs<F>(
    remote: &RemoteEndpoint,
    transfer_id: &str,
    role: Option<Role>,
    wait_finished: bool,
    mut consume: F,
) -> Result<()>
where
    F: FnMut(JobLogHeader, Box<dyn BufRead + Send>) -> Result<()> + Send + 'static,
{
    let uri = remote.control_plane_uri();
    let mut client = crate::client::connect_with_timeout(uri.clone()).await?;
    let mut stream = client
        .get_job_log(GetJobLogRequest {
            transfer_id: transfer_id.to_string(),
            role: role
                .map(|role| role.as_str().to_string())
                .unwrap_or_default(),
            wait_finished,
        })
        .await
        .map_err(|status| match status.code() {
            Code::NotFound | Code::InvalidArgument => eyre::eyre!("{}", status.message()),
            _ => eyre::eyre!("GetJobLog failed ({}): {}", status.code(), status.message()),
        })?
        .into_inner();

    let (logs_tx, logs_rx) = std::sync::mpsc::channel::<(JobLogHeader, ChunkReader)>();
    let consumer = tokio::task::spawn_blocking(move || -> Result<()> {
        for (header, chunks) in logs_rx {
            consume(header, crate::job_log::decode(chunks)?)?;
        }
        Ok(())
    });
    // The sender for the log being received; replacing it ends the last
    // log for the consumer.
    let mut current: Option<tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>> = None;
    let mut fetched = Ok(());
    loop {
        match stream.message().await {
            Ok(Some(chunk)) => match chunk.payload {
                Some(job_log_chunk::Payload::Header(header)) => {
                    let (tx, rx) = tokio::sync::mpsc::channel(16);
                    current = Some(tx);
                    if logs_tx.send((header, ChunkReader::new(rx))).is_err() {
                        break;
                    }
                }
                Some(job_log_chunk::Payload::Data(bytes)) => {
                    let Some(tx) = &current else {
                        fetched = Err(eyre::eyre!("the daemon sent log bytes before a log header"));
                        break;
                    };
                    // The consumer stopped reading; its error is the one to report.
                    if tx.send(Ok(bytes)).await.is_err() {
                        break;
                    }
                }
                None => {}
            },
            Ok(None) => break,
            Err(status) => {
                if let Some(tx) = &current {
                    let _ = tx
                        .send(Err(io::Error::other(status.message().to_string())))
                        .await;
                }
                fetched = Err(eyre::eyre!(
                    "reading the job log failed ({}): {}",
                    status.code(),
                    status.message()
                ));
                break;
            }
        }
    }
    drop(current);
    drop(logs_tx);
    let consumed = consumer
        .await
        .map_err(|error| eyre::eyre!("the log reader stopped: {error}"))?;
    fetched?;
    consumed
}

/// One log's bytes as they arrive, read on a blocking thread.
struct ChunkReader {
    rx: tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    pos: usize,
}

impl ChunkReader {
    fn new(rx: tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>) -> Self {
        Self {
            rx,
            chunk: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChunkReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.chunk.len() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => {
                    self.chunk = chunk;
                    self.pos = 0;
                }
                Some(Err(error)) => return Err(error),
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.chunk.len() - self.pos);
        out[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::TransferKind;

    #[test]
    fn kind_label_maps_known_variants() {
        assert_eq!(kind_label(TransferKind::Push as i32), "push");
        assert_eq!(kind_label(TransferKind::Pull as i32), "pull");
        assert_eq!(kind_label(TransferKind::PullSync as i32), "pull_sync");
        assert_eq!(
            kind_label(TransferKind::DelegatedPull as i32),
            "delegated_pull"
        );
    }

    #[test]
    fn kind_label_unknown_or_unspecified_is_safe() {
        assert_eq!(kind_label(TransferKind::Unspecified as i32), "unknown");
        // A value the enum doesn't know about (forward-version
        // daemon) shouldn't panic and shouldn't be silently
        // miscategorised.
        assert_eq!(kind_label(999), "unknown");
    }

    fn empty_state() -> DaemonState {
        DaemonState::default()
    }

    fn active_row(id: &str) -> crate::generated::ActiveTransfer {
        crate::generated::ActiveTransfer {
            transfer_id: id.to_string(),
            kind: TransferKind::DelegatedPull as i32,
            peer: "p".to_string(),
            module: "m".to_string(),
            path: "/".to_string(),
            start_unix_ms: 1,
            bytes_completed: 0,
            bytes_total: 0,
            files_completed: 0,
            files_total: 0,
        }
    }

    fn recent_row(id: &str, ok: bool, err: &str) -> crate::generated::TransferRecord {
        crate::generated::TransferRecord {
            transfer_id: id.to_string(),
            kind: TransferKind::DelegatedPull as i32,
            peer: "p".to_string(),
            module: "m".to_string(),
            path: "/".to_string(),
            start_unix_ms: 1,
            duration_ms: 100,
            bytes: 0,
            files: 0,
            tcp_fallback_used: false,
            ok,
            error_message: err.to_string(),
            files_failed: 0,
            run_id: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn watch_snapshot_finds_active_row() {
        let mut state = empty_state();
        state.active.push(active_row("t-1"));
        match watch_snapshot(&state, "t-1") {
            WatchSnapshot::Active(a) => assert_eq!(a.transfer_id, "t-1"),
            other => panic!("expected Active, got {other:?}"),
        }
    }

    #[test]
    fn watch_snapshot_finds_finished_row() {
        let mut state = empty_state();
        state.recent.push(recent_row("t-2", true, ""));
        match watch_snapshot(&state, "t-2") {
            WatchSnapshot::Finished(r) => {
                assert_eq!(r.transfer_id, "t-2");
                assert!(r.ok);
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn watch_snapshot_not_found_when_absent_from_both() {
        let state = empty_state();
        assert!(matches!(
            watch_snapshot(&state, "t-nope"),
            WatchSnapshot::NotFound
        ));
    }

    #[test]
    fn watch_snapshot_prefers_finished_when_both_present() {
        // If a Drop-then-push race somehow leaves the same
        // id in both tables, the terminal record wins —
        // that's the authoritative outcome.
        let mut state = empty_state();
        state.active.push(active_row("t-3"));
        state
            .recent
            .push(recent_row("t-3", false, "handler failed"));
        match watch_snapshot(&state, "t-3") {
            WatchSnapshot::Finished(r) => {
                assert!(!r.ok);
                assert_eq!(r.error_message, "handler failed");
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }
}
