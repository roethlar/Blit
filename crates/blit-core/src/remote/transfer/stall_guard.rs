//! audit-1c / audit-h3: a `StallGuard<R>` `AsyncRead` adapter that turns
//! a *stalled* transfer — no bytes received for `timeout` — into a clean
//! `io::ErrorKind::TimedOut`, while leaving a steadily-progressing
//! transfer untouched.
//!
//! Why an `AsyncRead` adapter and not a `tokio::time::timeout` around the
//! receive call: the receive pipeline reads each wire frame through many
//! separate socket awaits (record tag, file header, length-prefixed
//! fields, file-data streaming, tar shards). A stall can happen at *any*
//! of them, mid-frame. Sitting at the `AsyncRead` layer catches a stall
//! at every read without touching the parsing logic, and — crucially —
//! it is an **idle** timeout (re-armed on every read that makes progress)
//! NOT a total-duration deadline, so a legitimate large transfer that
//! keeps making progress is never aborted. (Owner decision, memory
//! `audit-owner-decisions`: no-bytes-for-30s.)
//!
//! Scope:
//! - audit-1c shipped [`StallGuard`] on the CLI pull-receive TCP path
//!   (the original AsyncRead idle adapter).
//! - audit-h3a extended [`StallGuard`] to the daemon push-receive socket
//!   — another receive path.
//! - audit-h3b adds [`StallGuardWriter`] (this slice), an AsyncWrite
//!   adapter mirroring [`StallGuard`] for **write** progress. The
//!   daemon-side pull data plane is a SENDER (daemon writes bytes to
//!   the puller), so the stall surface is a slow / wedged reader
//!   causing TCP write backpressure on the daemon. `StallGuardWriter`
//!   trips after `TRANSFER_STALL_TIMEOUT` of no successful write
//!   progress, with the same idle-vs-total-deadline semantics as the
//!   read side. The earlier R2/R3 wording for h3b ("daemon pull-data-
//!   plane accepts") was imprecise — the accept + token phases are
//!   already bounded by the shared `DATA_PLANE_ACCEPT_TIMEOUT` /
//!   `DATA_PLANE_TOKEN_TIMEOUT` pair (`remote::transfer::socket`);
//!   the missing guard is daemon pull-data-plane **write progress
//!   after token acceptance**, addressed here by wiring this writer
//!   inside `DataPlaneSession`.
//! - audit-h3c is the gRPC-fallback class, re-scoped 2026-06-05 to a
//!   two-slice contract because message-granular timeouts can't be
//!   reused from `StallGuard`'s byte-level model. **Slice 1 shipped**
//!   (structural frame cap + unified receive helper at
//!   `crates/blit-core/src/remote/transfer/grpc_fallback.rs`). Slice 2
//!   — the in-stream carrier's own stall limit — is
//!   `grpc-carrier-no-stall-limit`: a wait on the control lane counts
//!   while the lane is owed bytes, by when the call's bytes last arrived
//!   (`transfer_session::transport::FrameTransport::recv_owed`), and ends
//!   with the same `TimedOut` in the same words.
//!
//! D-2026-11-27-1 (`checksum-idle-stall`): on a session's receiving
//! sockets the limit counts **only while bytes are owed**
//! ([`StallGuard::while_owed`]). A socket with a record in flight owes
//! that record's bytes ([`RecordInFlight`]); every socket of the session
//! owes what the session has asked for and no record has begun to carry,
//! and owes its END once the source has said it is done
//! ([`SessionOwed`]). With nothing owed — both ends hashing a tree that is
//! already in step — a socket waits for its next record or its
//! terminator without a limit; a dead peer is told by the control stream
//! and the socket's keepalive, and the session aborts its receive tasks
//! when it ends.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio::time::{Instant, Sleep};

/// Idle/stall timeout applied to every data-plane transfer path: if no
/// data-plane progress (read or write) is observable for this long, the
/// transfer is aborted with `TimedOut` rather than pinning resources
/// forever. Owner-decided 30s. On a session's receiving sockets it counts
/// only while bytes are owed (D-2026-11-27-1, [`StallGuard::while_owed`]).
///
/// Applied by (the audit-1c / audit-h3a receive surfaces, now both
/// inside the unified session):
/// - Session DESTINATION receive TCP via [`StallGuard`].
/// - Daemon pull-data-plane **write progress after token acceptance**
///   (`daemon::service::pull_sync` — audit-h3b; the `pull` service died
///   at ue-r2-1h) via [`StallGuardWriter`] inside `DataPlaneSession`.
///   The accept + token phases on those paths are separately bounded by
///   the shared `DATA_PLANE_ACCEPT_TIMEOUT` / `DATA_PLANE_TOKEN_TIMEOUT`
///   pair (`remote::transfer::socket`, w1-4).
///
/// The in-stream carrier rides below `tonic::Streaming<T>` rather than
/// `AsyncRead` / `AsyncWrite`; its receive is counted by the session's
/// transport against this same limit (`grpc-carrier-no-stall-limit`).
pub const TRANSFER_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// D-2026-11-27-1: whether a record is in flight on ONE receiving socket —
/// its tag has been read and the record is not complete (a resume record
/// runs from its first BLOCK to its BLOCK_COMPLETE). Set by the receive
/// pipeline that reads the socket, read by that socket's
/// [`StallGuard::while_owed`]; both run in one task.
#[derive(Clone, Debug, Default)]
pub struct RecordInFlight(Arc<AtomicBool>);

impl RecordInFlight {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, in_flight: bool) {
        self.0.store(in_flight, Ordering::Relaxed);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// D-2026-11-27-1: the session's half of "bytes are owed", shared by
/// every receiving socket of one session (clone it per socket).
///
/// `owed` is published by whoever keeps the session's account (the
/// destination's need ledger): true while the session has asked for
/// something that no record has begun to carry, or once the source has
/// said it is done and every socket owes its END. Bytes arriving on any
/// socket of the session are progress on that account, so an idle socket
/// is not counted stalled while a sibling is receiving.
#[derive(Clone, Debug)]
pub struct SessionOwed {
    owed: watch::Receiver<bool>,
    progress: Arc<SessionProgress>,
}

#[derive(Debug)]
struct SessionProgress {
    base: Instant,
    /// Nanoseconds after `base` at which a socket of the session last
    /// received bytes, plus one; 0 = none yet.
    last: AtomicU64,
}

impl SessionOwed {
    pub fn new(owed: watch::Receiver<bool>) -> Self {
        Self {
            owed,
            progress: Arc::new(SessionProgress {
                base: Instant::now(),
                last: AtomicU64::new(0),
            }),
        }
    }

    fn note_progress(&self, at: Instant) {
        let nanos = at.saturating_duration_since(self.progress.base).as_nanos();
        let nanos = u64::try_from(nanos).unwrap_or(u64::MAX - 1);
        self.progress
            .last
            .fetch_max(nanos.saturating_add(1), Ordering::Relaxed);
    }

    fn last_progress(&self) -> Option<Instant> {
        match self.progress.last.load(Ordering::Relaxed) {
            0 => None,
            plus_one => Some(self.progress.base + Duration::from_nanos(plus_one - 1)),
        }
    }
}

/// A watch receiver's next change, as an owned future (the receiver rides
/// inside it and comes back with the result). `true` = the publisher is
/// gone.
type OwedChange = Pin<Box<dyn Future<Output = (bool, watch::Receiver<bool>)> + Send>>;

fn next_owed_change(mut owed: watch::Receiver<bool>) -> OwedChange {
    Box::pin(async move {
        let gone = owed.changed().await.is_err();
        (gone, owed)
    })
}

/// What a [`StallGuard::while_owed`] guard counts against.
struct Owed {
    record: RecordInFlight,
    session: SessionOwed,
    /// The session's next change; `None` once its publisher is gone.
    change: Option<OwedChange>,
    /// The session's value as last seen.
    session_owed: bool,
}

impl Owed {
    /// Take every change of the session's value that is ready, leaving
    /// the waker registered for the next. Returns whether any came.
    fn poll_changes(&mut self, cx: &mut Context<'_>) -> bool {
        let mut changed = false;
        while let Some(change) = self.change.as_mut() {
            match change.as_mut().poll(cx) {
                Poll::Pending => break,
                Poll::Ready((true, _)) => {
                    // Nothing keeps the session's account any more, so
                    // nothing will say bytes stopped being owed: the
                    // limit applies from here, and the task cannot linger.
                    self.change = None;
                    self.session_owed = true;
                    changed = true;
                }
                Poll::Ready((false, mut owed)) => {
                    self.session_owed = *owed.borrow_and_update();
                    self.change = Some(next_owed_change(owed));
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Wraps an `AsyncRead` so a read that makes no progress within `timeout`
/// resolves to `io::ErrorKind::TimedOut`. The deadline is re-armed on
/// every read that returns (data or clean EOF), so it is a per-gap idle
/// timeout, not a cap on the whole transfer.
///
/// [`Self::new`] counts every pending read. [`Self::while_owed`]
/// (D-2026-11-27-1) counts a pending read only while bytes are owed on the
/// socket, and from the moment they became owed.
pub struct StallGuard<R> {
    inner: R,
    timeout: Duration,
    deadline: Pin<Box<Sleep>>,
    /// Whether `deadline` is counting. Cleared only while nothing is owed.
    counting: bool,
    owed: Option<Owed>,
}

impl<R> StallGuard<R> {
    pub fn new(inner: R, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            deadline: Box::pin(tokio::time::sleep(timeout)),
            counting: true,
            owed: None,
        }
    }

    /// D-2026-11-27-1: a guard on one of a session's receiving sockets
    /// that counts idle time only while bytes are owed on it — while
    /// `record` says a record is in flight on this socket (the record's
    /// own clock, from this socket's last byte, exactly as [`Self::new`]
    /// counts), or while `session` says the session is owed bytes no
    /// record has begun to carry (counted from when that became so, and
    /// held off while any socket of the session is receiving). With
    /// nothing owed, a pending read waits without a limit.
    pub fn while_owed(
        inner: R,
        timeout: Duration,
        record: RecordInFlight,
        session: SessionOwed,
    ) -> Self {
        let mut owed = session.owed.clone();
        let session_owed = *owed.borrow_and_update();
        Self {
            inner,
            timeout,
            deadline: Box::pin(tokio::time::sleep(timeout)),
            counting: true,
            owed: Some(Owed {
                record,
                session,
                change: Some(next_owed_change(owed)),
                session_owed,
            }),
        }
    }

    /// The inner read is pending: decide whether that counts, and trip
    /// once it has counted for the whole window.
    fn poll_stalled(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut held_by_session = false;
        if let Some(owed) = self.owed.as_mut() {
            let changed = owed.poll_changes(cx);
            if owed.record.get() {
                // A record in flight on this socket owes its own bytes:
                // its clock runs from this socket's last progress.
                if !self.counting {
                    self.deadline.as_mut().reset(Instant::now() + self.timeout);
                    self.counting = true;
                }
            } else if owed.session_owed {
                // The session is owed bytes no record has begun to
                // carry, or every socket owes its END. The clock runs
                // from when that became so (a change re-arms it).
                if !self.counting || changed {
                    self.deadline.as_mut().reset(Instant::now() + self.timeout);
                    self.counting = true;
                }
                held_by_session = true;
            } else {
                // Nothing is owed: wait for the next record or the
                // terminator without a limit (a change of the session's
                // account wakes this read; `poll_changes` registered it).
                self.counting = false;
                return Poll::Pending;
            }
        }
        loop {
            match self.deadline.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => {
                    if held_by_session {
                        // Bytes arriving on another socket of the session
                        // are progress on what the session is owed.
                        let last = self.owed.as_ref().and_then(|o| o.session.last_progress());
                        if let Some(last) = last {
                            let until = last + self.timeout;
                            if until > Instant::now() {
                                self.deadline.as_mut().reset(until);
                                continue;
                            }
                        }
                    }
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("transfer stalled: no data received for {:?}", self.timeout),
                    )));
                }
            }
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for StallGuard<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                // The read completed (delivered bytes, or a clean EOF) —
                // that's progress, so re-arm the idle deadline.
                let now = Instant::now();
                this.deadline.as_mut().reset(now + this.timeout);
                this.counting = true;
                if let Some(owed) = &this.owed {
                    if buf.filled().len() > before {
                        owed.session.note_progress(now);
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            // No data available yet. Trip only if the whole idle window
            // has counted; otherwise stay pending (the deadline poll
            // registers our waker).
            Poll::Pending => this.poll_stalled(cx),
        }
    }
}

/// Wraps an `AsyncWrite` so a write that makes no progress within `timeout`
/// resolves to `io::ErrorKind::TimedOut`. The deadline is re-armed on every
/// successful `poll_write` (any byte count > 0 counts as progress), so it
/// is a per-gap idle timeout, not a cap on the whole transfer.
///
/// audit-h3b: the daemon-side pull data plane writes bytes to the puller.
/// If the puller stops reading mid-stream, TCP flow control fills the
/// kernel send buffer and `write_all` blocks indefinitely (until OS-level
/// TCP retransmit exhaustion, often 15+ minutes). Wrapping the inner
/// stream in this adapter turns that into a clean
/// `io::ErrorKind::TimedOut` after `TRANSFER_STALL_TIMEOUT` of no
/// observable write progress.
///
/// Symmetric in spirit with [`StallGuard`] on the read side: same idle-
/// timeout semantics, same load-bearing property that a steadily-
/// progressing transfer (any non-trivial network at all) is never
/// aborted.
pub struct StallGuardWriter<W> {
    inner: W,
    timeout: Duration,
    deadline: Pin<Box<Sleep>>,
}

impl<W> StallGuardWriter<W> {
    pub fn new(inner: W, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            deadline: Box::pin(tokio::time::sleep(timeout)),
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for StallGuardWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(0)) => {
                // Per the doc contract above, "no progress" means zero
                // bytes accepted. A 0-byte poll_write does NOT reset
                // the deadline — otherwise a peer that accepts zero
                // bytes per poll would never trip the guard. The
                // caller (write_all loop) will keep polling; if real
                // progress doesn't show up within the window the
                // Pending arm below trips. (h3b round 2: review
                // flagged Ok(0) as a doc/code mismatch.)
                Poll::Ready(Ok(0))
            }
            Poll::Ready(Ok(n)) => {
                // n > 0: real progress. Reset the idle deadline so a
                // steadily-progressing transfer is never aborted.
                this.deadline.as_mut().reset(Instant::now() + this.timeout);
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => {
                // The inner stream is back-pressuring (kernel send
                // buffer full → no kernel space available). Trip only
                // if the whole idle window has elapsed since the last
                // progress; otherwise stay pending (the deadline poll
                // registers our waker).
                match this.deadline.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("transfer stalled: no write progress for {:?}", this.timeout),
                    ))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Flush is a no-op for most AsyncWrite impls; we don't gate it
        // on the deadline because a stuck flush manifests as a stuck
        // poll_write upstream, which IS gated. Pass through cleanly.
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn times_out_when_reader_stalls() {
        // A duplex whose writer half is held open but never written: the
        // read side is perpetually Pending, so the idle deadline fires.
        let (rx, _tx) = tokio::io::duplex(64);
        let mut guard = StallGuard::new(rx, Duration::from_millis(20));
        let mut buf = [0u8; 8];
        let err = guard
            .read(&mut buf)
            .await
            .expect_err("a stalled read must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    }

    #[tokio::test]
    async fn passes_data_through_unchanged() {
        let (rx, mut tx) = tokio::io::duplex(64);
        tokio::spawn(async move {
            tx.write_all(b"hello").await.unwrap();
            // tx dropped here → EOF after the 5 bytes.
        });
        let mut guard = StallGuard::new(rx, Duration::from_secs(5));
        let mut buf = [0u8; 5];
        guard
            .read_exact(&mut buf)
            .await
            .expect("data should arrive");
        assert_eq!(&buf, b"hello");
    }

    /// The load-bearing property (owner: idle timeout, NOT a total
    /// deadline): a trickle whose total span exceeds the window must NOT
    /// trip, as long as no single gap exceeds it.
    #[tokio::test]
    async fn does_not_trip_on_steady_trickle_past_total_window() {
        let (rx, mut tx) = tokio::io::duplex(64);
        tokio::spawn(async move {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                tx.write_all(b"x").await.unwrap();
            }
            // tx dropped → EOF.
        });
        // 3 writes 20ms apart = ~60ms total, but each gap (20ms) is under
        // the 50ms window, so the idle timeout must not trip.
        let mut guard = StallGuard::new(rx, Duration::from_millis(50));
        let mut buf = Vec::new();
        let n = guard
            .read_to_end(&mut buf)
            .await
            .expect("a steady trickle must not trip the idle timeout");
        assert_eq!(n, 3);
        assert_eq!(buf, b"xxx");
    }

    // ----- audit-h3b: write-side StallGuardWriter tests -----

    /// audit-h3b: a writer whose peer stops reading must trip with
    /// TimedOut once the kernel send buffer fills and no further
    /// write progress is observable. We simulate this with a duplex
    /// whose reader half is held open but never drained — the small
    /// buffer fills on the first write, the second write goes
    /// Pending, and the StallGuardWriter's idle deadline trips.
    #[tokio::test]
    async fn write_times_out_when_reader_stalls() {
        // 64-byte duplex buffer. Reader half is held but never read.
        let (mut guarded, _rx) = {
            let (tx, rx) = tokio::io::duplex(64);
            (StallGuardWriter::new(tx, Duration::from_millis(20)), rx)
        };
        // First write fills the buffer.
        let _ = guarded.write_all(&[0u8; 64]).await;
        // Second write goes Pending because the buffer is full; the
        // StallGuardWriter must surface a TimedOut error from inside
        // the writer's poll_write path.
        let err = guarded
            .write_all(&[0u8; 16])
            .await
            .expect_err("a stalled writer must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    }

    /// audit-h3b: an actively-draining peer keeps writes progressing,
    /// so the StallGuardWriter must not trip on a fast healthy
    /// connection.
    #[tokio::test]
    async fn write_passes_data_through_unchanged() {
        let (tx, mut rx) = tokio::io::duplex(64);
        let drain = tokio::spawn(async move {
            let mut buf = Vec::new();
            rx.read_to_end(&mut buf).await.unwrap();
            buf
        });
        let mut guarded = StallGuardWriter::new(tx, Duration::from_secs(5));
        guarded
            .write_all(b"hello world")
            .await
            .expect("writes must succeed on a healthy peer");
        guarded.shutdown().await.expect("shutdown ok");
        drop(guarded); // close the writer half so the reader EOFs.
        let received = drain.await.unwrap();
        assert_eq!(received, b"hello world");
    }

    /// audit-h3b: the load-bearing property — an idle timeout, NOT a
    /// total deadline. A trickle of writes whose total span exceeds
    /// the window must NOT trip, as long as no single gap exceeds it.
    /// Mirrors `does_not_trip_on_steady_trickle_past_total_window`
    /// on the read side.
    #[tokio::test]
    async fn write_does_not_trip_on_steady_trickle_past_total_window() {
        let (tx, mut rx) = tokio::io::duplex(64);
        let drain = tokio::spawn(async move {
            let mut buf = Vec::new();
            rx.read_to_end(&mut buf).await.unwrap();
            buf
        });
        let mut guarded = StallGuardWriter::new(tx, Duration::from_millis(50));
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            guarded
                .write_all(b"x")
                .await
                .expect("steady-trickle write must not trip");
        }
        guarded.shutdown().await.expect("shutdown ok");
        drop(guarded);
        let received = drain.await.unwrap();
        assert_eq!(received, b"xxx");
    }

    // ----- D-2026-11-27-1: the limit counts only while bytes are owed -----

    const LIMIT: Duration = Duration::from_secs(30);

    /// A session account the test publishes; keep the sender alive for as
    /// long as the account should be.
    fn session(owed: bool) -> (watch::Sender<bool>, SessionOwed) {
        let (tx, rx) = watch::channel(owed);
        (tx, SessionOwed::new(rx))
    }

    /// Bounded on the paused clock, so a guard that stopped counting fails
    /// the test instead of hanging it.
    async fn trip(read: impl Future<Output = io::Result<usize>>) -> io::Error {
        match tokio::time::timeout(LIMIT * 20, read).await {
            Ok(Ok(n)) => panic!("read {n} byte(s); the guard was expected to trip"),
            Ok(Err(err)) => err,
            Err(_) => panic!("the guard never tripped"),
        }
    }

    fn assert_tripped_after(err: io::Error, started: Instant, at: Duration) {
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= at && elapsed < at + Duration::from_secs(1),
            "tripped after {elapsed:?}, expected {at:?}"
        );
    }

    /// `checksum-idle-stall`: with nothing owed, a socket idle for ten
    /// limits is not given up, and takes its terminator when it comes.
    #[tokio::test(start_paused = true)]
    async fn nothing_owed_waits_past_the_limit_for_the_terminator() {
        let (rx, mut tx) = tokio::io::duplex(64);
        let (_account, session) = session(false);
        let mut guard = StallGuard::while_owed(rx, LIMIT, RecordInFlight::new(), session);
        let started = Instant::now();
        let source = tokio::spawn(async move {
            tokio::time::sleep(LIMIT * 10).await;
            tx.write_all(b"E").await.unwrap();
            tx
        });
        let mut buf = [0u8; 1];
        guard
            .read_exact(&mut buf)
            .await
            .expect("nothing was owed, so a long wait is not a stall");
        assert_eq!(&buf, b"E");
        assert!(started.elapsed() >= LIMIT * 10);
        drop(source.await.unwrap());
    }

    /// Bytes owed by the session and none arriving trip the limit, counted
    /// from when they became owed — not from the socket's last byte.
    #[tokio::test(start_paused = true)]
    async fn owed_bytes_trip_the_limit_from_when_they_became_owed() {
        let (rx, _tx) = tokio::io::duplex(64);
        let (account, session) = session(false);
        let mut guard = StallGuard::while_owed(rx, LIMIT, RecordInFlight::new(), session);
        let started = Instant::now();
        let publisher = tokio::spawn(async move {
            tokio::time::sleep(LIMIT * 3).await;
            account.send_replace(true);
            account
        });
        let mut buf = [0u8; 1];
        let err = trip(guard.read_exact(&mut buf)).await;
        assert_tripped_after(err, started, LIMIT * 4);
        drop(publisher.await.unwrap());
    }

    /// A record in flight on the socket owes its bytes whatever the
    /// session's account says: a peer that stalls mid-record trips.
    #[tokio::test(start_paused = true)]
    async fn a_record_in_flight_trips_the_limit() {
        let (rx, mut tx) = tokio::io::duplex(64);
        let (_account, session) = session(false);
        let record = RecordInFlight::new();
        let mut guard = StallGuard::while_owed(rx, LIMIT, record.clone(), session);
        tx.write_all(b"T").await.unwrap();
        let mut buf = [0u8; 1];
        guard.read_exact(&mut buf).await.expect("the record's tag");
        record.set(true);
        let started = Instant::now();
        let err = trip(guard.read_exact(&mut buf)).await;
        assert_tripped_after(err, started, LIMIT);
    }

    /// While the session is owed bytes, an idle socket is not stalled as
    /// long as a sibling socket of the session is receiving; once every
    /// socket is quiet for the limit, it trips. A record in flight is not
    /// excused by a sibling's bytes.
    #[tokio::test(start_paused = true)]
    async fn bytes_on_a_sibling_hold_off_an_idle_socket_but_not_a_stalled_record() {
        let (_account, session) = session(true);
        let (idle_rx, _idle_tx) = tokio::io::duplex(64);
        let (mid_rx, _mid_tx) = tokio::io::duplex(64);
        let (busy_rx, mut busy_tx) = tokio::io::duplex(64);
        let mut idle =
            StallGuard::while_owed(idle_rx, LIMIT, RecordInFlight::new(), session.clone());
        let mid_record = RecordInFlight::new();
        mid_record.set(true);
        let mut mid = StallGuard::while_owed(mid_rx, LIMIT, mid_record, session.clone());
        let mut busy = StallGuard::while_owed(busy_rx, LIMIT, RecordInFlight::new(), session);
        let started = Instant::now();
        let feeder = tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(LIMIT / 3).await;
                busy_tx.write_all(b"x").await.unwrap();
            }
            busy_tx
        });
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 10];
            busy.read_exact(&mut buf).await.expect("a steady sibling");
        });
        // A stalled record trips on its own clock.
        let err = trip(mid.read_exact(&mut [0u8; 1])).await;
        assert_tripped_after(err, started, LIMIT);
        // Owed bytes and every socket quiet for the limit trip.
        let err = trip(idle.read_exact(&mut [0u8; 1])).await;
        // The sibling's last byte came at 10 × LIMIT/3.
        assert_tripped_after(err, started, LIMIT / 3 * 10 + LIMIT);
        reader.await.unwrap();
        drop(feeder.await.unwrap());
    }

    /// A session whose account is gone can no longer say bytes stopped
    /// being owed: the limit applies, so the socket's task cannot linger.
    #[tokio::test(start_paused = true)]
    async fn a_socket_whose_session_account_is_gone_applies_the_limit() {
        let (rx, _tx) = tokio::io::duplex(64);
        let (account, session) = session(false);
        let mut guard = StallGuard::while_owed(rx, LIMIT, RecordInFlight::new(), session);
        let started = Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(LIMIT * 2).await;
            drop(account);
        });
        let err = trip(guard.read_exact(&mut [0u8; 1])).await;
        assert_tripped_after(err, started, LIMIT * 3);
    }
}
