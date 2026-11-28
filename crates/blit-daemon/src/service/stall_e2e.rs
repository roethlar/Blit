//! grpc-carrier-no-stall-limit: the in-stream carrier's stall limit with
//! the real daemon service and the real session clients, over a relay that
//! is made to go silent — or merely slow — at a moment of the test's
//! choosing. Every limit is shortened through the session's own seams (the
//! clients' `stall_limit`, the service's `with_stall_limit`), so no guard
//! waits the program's thirty seconds.
//!
//! - A link gone silent while the destination is owed bytes ends the
//!   destination's session as stalled — a timeout `--retry` acts on — at
//!   the command (a pull) and at the daemon (a push); one silent before the
//!   first byte ends the opening the same way, at the command and at the
//!   daemon.
//! - A link that is merely slow — every frame taking longer than the limit
//!   to arrive, its bytes still arriving — is never taken for stalled, in
//!   either direction.
//! - A destination busy with its delete pass, owing nothing, is not ended
//!   by its own quiet.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use blit_core::generated::blit_server::BlitServer;
use blit_core::remote::transfer::session_client::{
    run_pull_session, run_push_session, PullSessionOptions, PushSessionOptions,
};
use blit_core::remote::transfer::source::FsTransferSource;
use blit_core::remote::{RemoteEndpoint, RemotePath};
use tokio::sync::oneshot;

use crate::runtime::ModuleConfig;
use crate::service::BlitService;

/// An in-process daemon with one writable module, `test`, whose sessions
/// have the stall limit `limit`.
struct Daemon {
    port: u16,
    root: PathBuf,
    active_jobs: crate::active_jobs::ActiveJobs,
    shutdown: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

impl Daemon {
    async fn start(limit: Duration) -> Self {
        let dir = tempfile::tempdir().expect("module dir");
        let root = dir.path().canonicalize().expect("canonical module dir");
        let mut modules = HashMap::new();
        modules.insert(
            "test".to_string(),
            ModuleConfig {
                name: "test".into(),
                path: root.clone(),
                canonical_root: root.clone(),
                read_only: false,
                _comment: None,
                delegation_allowed: true,
            },
        );
        let service = BlitService::with_modules(modules, false).with_stall_limit(limit);
        let active_jobs = service.active_jobs.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("daemon listener");
        let port = listener.local_addr().expect("listener addr").port();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            blit_core::remote::grpc_server::production_server_builder()
                .add_service(blit_core::remote::grpc_server::watched(BlitServer::new(
                    service,
                )))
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
            root,
            active_jobs,
            shutdown: Some(shutdown_tx),
            server: Some(server),
            _dir: dir,
        }
    }

    /// The daemon's module, reached at `port` (the daemon's own, or a
    /// relay's in front of it).
    fn endpoint(port: u16) -> RemoteEndpoint {
        RemoteEndpoint {
            host: "127.0.0.1".into(),
            port,
            path: RemotePath::Module {
                module: "test".into(),
                rel_path: PathBuf::new(),
            },
        }
    }

    /// The outcome of the daemon's one session, once it has ended: whether
    /// it was ok, and its reason. `None` if it has not ended within
    /// `within`.
    async fn ended_within(&self, within: Duration) -> Option<(bool, String)> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if self.active_jobs.snapshot().is_empty() {
                if let Some(record) = self.active_jobs.recent().last() {
                    return Some((record.ok, record.error_message.clone()));
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(server) = self.server.take() {
            server.abort();
            let _ = server.await;
        }
    }
}

/// A relay to a daemon that forwards every byte both ways — at most
/// `rate` bytes a second each way, 0 for no limit — until it is held:
/// then it forwards nothing more and closes nothing, a link gone silent
/// (a relay frozen, a network that stops carrying). Made certain by the
/// relay itself, never by a clock.
struct Relay {
    port: u16,
    held: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Relay {
    fn to(upstream: u16, rate: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("relay listener");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let held = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (held_seen, done_seen) = (Arc::clone(&held), Arc::clone(&done));
        std::thread::spawn(move || {
            while !done_seen.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((client, _)) => {
                        client.set_nonblocking(false).unwrap();
                        let Ok(daemon) = TcpStream::connect(("127.0.0.1", upstream)) else {
                            continue;
                        };
                        for (from, to) in [
                            (client.try_clone().unwrap(), daemon.try_clone().unwrap()),
                            (daemon, client),
                        ] {
                            let (held, done) = (Arc::clone(&held_seen), Arc::clone(&done_seen));
                            std::thread::spawn(move || Self::pump(from, to, rate, &held, &done));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, held, done }
    }

    fn pump(
        mut from: TcpStream,
        mut to: TcpStream,
        rate: u64,
        held: &AtomicBool,
        done: &AtomicBool,
    ) {
        from.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let most = if rate == 0 {
            64 * 1024
        } else {
            ((rate / 50) as usize).clamp(1, 64 * 1024)
        };
        let mut buf = vec![0u8; most];
        loop {
            if done.load(Ordering::SeqCst) {
                return;
            }
            if held.load(Ordering::SeqCst) {
                // Silent, and open: what the relay holds goes nowhere.
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let read = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => read,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue
                }
                Err(_) => break,
            };
            if held.load(Ordering::SeqCst) {
                continue;
            }
            if to.write_all(&buf[..read]).is_err() {
                break;
            }
            if rate > 0 {
                std::thread::sleep(Duration::from_secs_f64(read as f64 / rate as f64));
            }
        }
        while held.load(Ordering::SeqCst) && !done.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    }

    fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Wait until `path` holds at least `len` bytes.
async fn until_written(path: &Path, len: u64, within: Duration) {
    let deadline = Instant::now() + within;
    while std::fs::metadata(path).map_or(0, |m| m.len()) < len {
        assert!(
            Instant::now() < deadline,
            "{} never reached {len} bytes",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The I/O kind beneath a failed session, as `--retry` reads it.
fn stalled(err: &eyre::Report) -> bool {
    err.chain()
        .find_map(blit_core::remote::retry::io_kind_in)
        .is_some_and(|kind| kind == ErrorKind::TimedOut)
        && blit_core::remote::retry::is_retryable(err)
}

const LIMIT: Duration = Duration::from_secs(1);

/// A pull on the in-stream carrier whose link goes silent in mid-file ends
/// as stalled at the command, about one limit after the last byte — a
/// timeout `--retry` acts on. It waited for ever: the command's channel had
/// no limit of any kind on a link that stopped without closing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_in_stream_pull_whose_link_goes_silent_in_mid_file_ends_as_stalled() {
    let daemon = Daemon::start(LIMIT).await;
    std::fs::write(daemon.root.join("big.bin"), bytes(8 << 20, 1)).unwrap();
    let relay = Relay::to(daemon.port, 2_000_000);
    let dst = tempfile::tempdir().unwrap();
    let dst_root = dst.path().to_path_buf();
    let endpoint = Daemon::endpoint(relay.port);
    let into = dst_root.clone();
    let pull = tokio::spawn(async move {
        run_pull_session(
            &endpoint,
            into,
            PullSessionOptions {
                in_stream_bytes: true,
                stall_limit: Some(LIMIT),
                ..PullSessionOptions::default()
            },
        )
        .await
    });
    until_written(&dst_root.join("big.bin"), 1 << 20, Duration::from_secs(30)).await;
    relay.hold();
    let held = Instant::now();
    let ended = tokio::time::timeout(LIMIT * 15, pull)
        .await
        .expect("the stall limit ends the pull")
        .expect("joins");
    let err = ended.expect_err("the link went silent");
    // Counted from the last byte, which came just before the hold.
    assert!(held.elapsed() >= LIMIT / 2, "{:?}", held.elapsed());
    assert!(stalled(&err), "{err:#}");
    daemon.stop().await;
}

/// A push on the in-stream carrier whose link goes silent in mid-file ends
/// the daemon's session — the destination's, owed the file's bytes — as
/// stalled. It waited for the keep-alive, fifty seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_in_stream_push_whose_link_goes_silent_in_mid_file_ends_the_daemons_session() {
    let daemon = Daemon::start(LIMIT).await;
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("big.bin"), bytes(8 << 20, 2)).unwrap();
    let relay = Relay::to(daemon.port, 2_000_000);
    let mut endpoint = Daemon::endpoint(relay.port);
    endpoint.path = RemotePath::Module {
        module: "test".into(),
        rel_path: PathBuf::from("dst"),
    };
    let push = tokio::spawn(async move {
        run_push_session(
            &endpoint,
            Arc::new(FsTransferSource::new(src.path().to_path_buf())),
            PushSessionOptions {
                in_stream_bytes: true,
                stall_limit: Some(LIMIT),
                ..PushSessionOptions::default()
            },
        )
        .await
    });
    until_written(
        &daemon.root.join("dst").join("big.bin"),
        1 << 20,
        Duration::from_secs(30),
    )
    .await;
    relay.hold();
    let (ok, why) = daemon
        .ended_within(LIMIT * 15)
        .await
        .expect("the stall limit ends the daemon's session");
    assert!(!ok, "{why}");
    assert!(why.contains("transfer stalled"), "{why}");
    push.abort();
    daemon.stop().await;
}

/// A link silent from the start — it takes the connection and forwards
/// nothing — ends the opening of a pull and of a push at the command as
/// stalled, a timeout. Both waited for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_silent_before_the_first_byte_ends_the_opening_as_stalled() {
    let daemon = Daemon::start(LIMIT).await;
    let relay = Relay::to(daemon.port, 0);
    relay.hold();
    for in_stream_bytes in [true, false] {
        let dst = tempfile::tempdir().unwrap();
        let pulled = tokio::time::timeout(
            LIMIT * 15,
            run_pull_session(
                &Daemon::endpoint(relay.port),
                dst.path().to_path_buf(),
                PullSessionOptions {
                    in_stream_bytes,
                    stall_limit: Some(LIMIT),
                    ..PullSessionOptions::default()
                },
            ),
        )
        .await
        .expect("the opening is bounded");
        let err = pulled.expect_err("nothing answered");
        assert!(stalled(&err), "{err:#}");

        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a"), b"a").unwrap();
        let pushed = tokio::time::timeout(
            LIMIT * 15,
            run_push_session(
                &Daemon::endpoint(relay.port),
                Arc::new(FsTransferSource::new(src.path().to_path_buf())),
                PushSessionOptions {
                    in_stream_bytes,
                    stall_limit: Some(LIMIT),
                    ..PushSessionOptions::default()
                },
            ),
        )
        .await
        .expect("the opening is bounded");
        let err = pushed.expect_err("nothing answered");
        assert!(stalled(&err), "{err:#}");
    }
    daemon.stop().await;
}

/// A peer that opens a session and then says nothing — its connection
/// alive, answering every keep-alive — is owed nothing by the daemon but
/// owes it the opening: the daemon's session ends as stalled within its
/// limit. It waited for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_opened_and_then_silent_ends_the_daemons_opening() {
    let daemon = Daemon::start(LIMIT).await;
    let channel = blit_core::client::endpoint(format!("http://127.0.0.1:{}", daemon.port))
        .unwrap()
        .connect()
        .await
        .expect("connects");
    let mut client = blit_core::generated::blit_client::BlitClient::new(channel);
    let (_said_nothing, quiet) = tokio::sync::mpsc::channel(1);
    let _call = client
        .transfer(tokio_stream::wrappers::ReceiverStream::new(quiet))
        .await
        .expect("the call opens");
    let (ok, why) = daemon
        .ended_within(LIMIT * 15)
        .await
        .expect("the daemon's opening is bounded");
    assert!(!ok, "{why}");
    assert!(why.contains("transfer stalled"), "{why}");
    daemon.stop().await;
}

/// A link that is merely SLOW — each mebibyte frame of the in-stream
/// carrier taking more than twice the stall limit to arrive, its bytes
/// arriving all the while — is never taken for stalled: a pull (the
/// command is owed) and a push (the daemon is) both land every byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_in_stream_transfer_over_a_slow_link_is_never_taken_for_stalled() {
    let daemon = Daemon::start(LIMIT).await;
    let content = bytes(2 << 20, 3);
    std::fs::write(daemon.root.join("slow.bin"), &content).unwrap();
    let relay = Relay::to(daemon.port, 400_000);
    let dst = tempfile::tempdir().unwrap();
    let pulled = run_pull_session(
        &Daemon::endpoint(relay.port),
        dst.path().to_path_buf(),
        PullSessionOptions {
            in_stream_bytes: true,
            stall_limit: Some(LIMIT),
            ..PullSessionOptions::default()
        },
    )
    .await
    .expect("a slow pull is not a stalled one");
    assert_eq!(pulled.summary.files_transferred, 1);
    assert_eq!(std::fs::read(dst.path().join("slow.bin")).unwrap(), content);

    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("slow.bin"), &content).unwrap();
    let mut endpoint = Daemon::endpoint(relay.port);
    endpoint.path = RemotePath::Module {
        module: "test".into(),
        rel_path: PathBuf::from("pushed"),
    };
    let pushed = run_push_session(
        &endpoint,
        Arc::new(FsTransferSource::new(src.path().to_path_buf())),
        PushSessionOptions {
            in_stream_bytes: true,
            stall_limit: Some(LIMIT),
            ..PushSessionOptions::default()
        },
    )
    .await
    .expect("a slow push is not a stalled one");
    assert_eq!(pushed.files_transferred, 1);
    assert_eq!(
        std::fs::read(daemon.root.join("pushed").join("slow.bin")).unwrap(),
        content
    );
    daemon.stop().await;
}

/// A destination busy with a delete pass longer than the stall limit owes
/// nothing, and its own quiet ends nothing: a mirror over the in-stream
/// carrier whose daemon removes thousands of entries — and whose command
/// waits all the while for the summary — lands, at both ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_destination_busy_with_its_delete_pass_is_not_ended_by_its_own_quiet() {
    const EXTRA: usize = 100_000;
    let limit = Duration::from_millis(100);
    let daemon = Daemon::start(limit).await;
    let extra = daemon.root.join("dst").join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    for i in 0..EXTRA {
        std::fs::write(extra.join(format!("x{i:05}")), b"x").unwrap();
    }
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("kept.bin"), bytes(64 << 10, 4)).unwrap();
    let mut endpoint = Daemon::endpoint(daemon.port);
    endpoint.path = RemotePath::Module {
        module: "test".into(),
        rel_path: PathBuf::from("dst"),
    };
    let started = Instant::now();
    let pushed = run_push_session(
        &endpoint,
        Arc::new(FsTransferSource::new(src.path().to_path_buf())),
        PushSessionOptions {
            in_stream_bytes: true,
            mirror_enabled: true,
            mirror_kind: blit_core::generated::MirrorMode::All,
            stall_limit: Some(limit),
            ..PushSessionOptions::default()
        },
    )
    .await
    .expect("a busy destination is not a stalled one");
    assert!(
        started.elapsed() > limit * 2,
        "the delete pass must outlast the limit: {:?}",
        started.elapsed()
    );
    assert_eq!(pushed.entries_deleted, EXTRA as u64 + 1, "{pushed:?}");
    assert!(!extra.exists());
    let (ok, why) = daemon
        .ended_within(Duration::from_secs(10))
        .await
        .expect("the daemon's session ended");
    assert!(ok, "{why}");
    daemon.stop().await;
}
