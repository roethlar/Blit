//! Frame transports for the unified transfer session.
//!
//! The session drivers in this module's parent speak
//! [`TransferFrame`]s through the `FrameTx`/`FrameRx` halves and never
//! know what carries them. otp-3 ships the in-process pair below;
//! otp-4 adds a gRPC-backed implementation over the `Transfer` RPC
//! (transport substitution, not new choreography —
//! docs/TRANSFER_SESSION.md); otp-11 reuses the in-process pair for
//! local transfers.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eyre::{eyre, Result};
use tokio::sync::{mpsc, Mutex};
use tokio::time::Instant;
use tonic::{Status, Streaming};

use crate::generated::transfer_frame::Frame;
use crate::generated::TransferFrame;
use crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT;

/// Sending half of a frame transport. `send` applies the transport's
/// own backpressure (bounded channel here, HTTP/2 flow control on the
/// wire) — the session contract deliberately leans on it instead of
/// buffering (docs/TRANSFER_SESSION.md §Phase state machine).
#[async_trait]
pub trait FrameTx: Send {
    async fn send(&mut self, frame: TransferFrame) -> Result<()>;
}

/// Receiving half of a frame transport. `Ok(None)` means the peer
/// closed the stream cleanly; transport-level failures are `Err`.
#[async_trait]
pub trait FrameRx: Send {
    async fn recv(&mut self) -> Result<Option<TransferFrame>>;

    /// grpc-carrier-no-stall-limit (D-2026-11-27-1): receive one frame the
    /// peer OWES — ending as stalled, `TimedOut`, once no byte of the call
    /// has arrived for `limit` while it waits, as a data-plane socket's
    /// stall guard does. A receiver that cannot see bytes arrive (the
    /// in-process pair, which rides no link) waits as [`Self::recv`] does.
    async fn recv_owed(&mut self, limit: Duration) -> Result<Option<TransferFrame>> {
        let _ = limit;
        self.recv().await
    }
}

/// grpc-carrier-no-stall-limit: when bytes of one `Transfer` call last
/// arrived from its peer — every DATA frame of the call's inbound body,
/// as the HTTP/2 layer hands it on, whatever message it is part of. The
/// in-stream carrier's byte-level clock: a message of a mebibyte on a
/// slow link arrives over many such frames, each of them progress, so a
/// link that is merely slow is never taken for one gone silent.
///
/// Made per call where the call's body is read — at the client
/// (`crate::client::BoundedResponses`, for a request that carries one in
/// its extensions) and at the server (the layer of
/// [`crate::remote::grpc_server::production_server_builder`], which puts
/// one in the extensions of every `Transfer` request).
#[derive(Clone, Debug)]
pub struct InboundProgress(Arc<InboundProgressInner>);

#[derive(Debug)]
struct InboundProgressInner {
    base: Instant,
    /// Nanoseconds after `base` at which bytes last arrived, plus one;
    /// 0: none yet.
    last: AtomicU64,
}

impl Default for InboundProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl InboundProgress {
    pub fn new() -> Self {
        Self(Arc::new(InboundProgressInner {
            base: Instant::now(),
            last: AtomicU64::new(0),
        }))
    }

    /// Bytes of the call arrived now.
    pub fn note(&self) {
        let nanos = Instant::now()
            .saturating_duration_since(self.0.base)
            .as_nanos();
        let nanos = u64::try_from(nanos).unwrap_or(u64::MAX - 1);
        self.0
            .last
            .fetch_max(nanos.saturating_add(1), Ordering::Relaxed);
    }

    /// When bytes of the call last arrived; `None` before any did.
    fn last(&self) -> Option<Instant> {
        match self.0.last.load(Ordering::Relaxed) {
            0 => None,
            plus_one => Some(self.0.base + Duration::from_nanos(plus_one - 1)),
        }
    }
}

/// grpc-carrier-no-stall-limit: `work` — one receive of bytes the peer
/// owes — or, once no byte of the call has arrived for `limit` since the
/// later of this wait's start and the last byte, the stall: an I/O error
/// of kind `TimedOut` in the data plane's own words, the kind `--retry`
/// acts on. The clock never counts the time before the wait: what this
/// end did between two receives is not the peer's silence.
async fn until_stalled<T>(
    work: impl std::future::Future<Output = Result<T>>,
    progress: &InboundProgress,
    limit: Duration,
) -> Result<T> {
    tokio::pin!(work);
    let waiting_since = Instant::now();
    let quiet_since = || {
        progress
            .last()
            .map_or(waiting_since, |last| last.max(waiting_since))
    };
    loop {
        tokio::select! {
            biased;
            done = &mut work => return done,
            () = tokio::time::sleep_until(quiet_since() + limit) => {
                if quiet_since() + limit <= Instant::now() {
                    return Err(eyre::Report::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("transfer stalled: no data received for {limit:?}"),
                    )));
                }
            }
        }
    }
}

/// grpc-carrier-no-stall-limit: whether the peer owes this end bytes now,
/// asked before each receive (D-2026-11-27-1).
pub type OwedAccount = Arc<dyn Fn() -> bool + Send + Sync>;

/// One endpoint's bidirectional frame stream, splittable so a driver
/// can run its send and receive halves concurrently (the source
/// driver must keep draining need batches while it streams manifest
/// entries, or a full channel in each direction deadlocks the pair).
pub struct FrameTransport {
    tx: Box<dyn FrameTx>,
    rx: Box<dyn FrameRx>,
    /// The local address of the connection these frames ride, when they
    /// ride one and it is known (cr-r47-5). A responder opens its data
    /// plane on this address and on no other; without one it grants none,
    /// and the session's bytes ride these frames.
    local_addr: Option<SocketAddr>,
    /// grpc-carrier-no-stall-limit: the session's stall limit
    /// ([`TRANSFER_STALL_TIMEOUT`] unless a test shortens it).
    stall_limit: Duration,
    /// grpc-carrier-no-stall-limit: whether the peer owes bytes on these
    /// frames, as the session keeps that account; while it says so a
    /// receive ends as stalled at the limit. `None`: nothing is counted.
    owed: Option<OwedAccount>,
}

impl FrameTransport {
    /// A transport whose frames ride no connection this end knows the
    /// address of: a responder over it grants no data plane.
    pub fn new(tx: Box<dyn FrameTx>, rx: Box<dyn FrameRx>) -> Self {
        Self {
            tx,
            rx,
            local_addr: None,
            stall_limit: TRANSFER_STALL_TIMEOUT,
            owed: None,
        }
    }

    /// This transport, its session's stall limit `limit` — the program's
    /// own number unless a test shortens it.
    pub fn with_stall_limit(mut self, limit: Duration) -> Self {
        self.stall_limit = limit;
        self
    }

    /// The stall limit of the session over this transport.
    pub fn stall_limit(&self) -> Duration {
        self.stall_limit
    }

    /// grpc-carrier-no-stall-limit: from now on, a receive ends as stalled
    /// at the limit whenever `owed` says the peer owes bytes on these
    /// frames (the in-stream carrier's account, kept by the destination);
    /// `None` counts nothing.
    pub fn count_stalls(&mut self, owed: Option<OwedAccount>) {
        self.owed = owed;
    }

    /// This transport, its frames riding a connection whose local address
    /// at this end is `local_addr` (`None`: not known). What an embedder
    /// serving a peer over its own connection gives a responder, so the
    /// data plane it grants is one the peer can reach.
    pub fn with_local_addr(mut self, local_addr: Option<SocketAddr>) -> Self {
        self.local_addr = local_addr;
        self
    }

    /// The local address of the connection these frames ride, if known.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    pub async fn send(&mut self, frame: TransferFrame) -> Result<()> {
        self.tx.send(frame).await
    }

    pub async fn recv(&mut self) -> Result<Option<TransferFrame>> {
        match &self.owed {
            Some(owed) if owed() => self.rx.recv_owed(self.stall_limit).await,
            _ => self.rx.recv().await,
        }
    }

    /// grpc-carrier-no-stall-limit: receive one frame the peer owes now
    /// whatever the account says — an answer to the opening, which a peer
    /// gives at once.
    pub async fn recv_owed(&mut self) -> Result<Option<TransferFrame>> {
        self.rx.recv_owed(self.stall_limit).await
    }

    pub fn split(self) -> (Box<dyn FrameTx>, Box<dyn FrameRx>) {
        (self.tx, self.rx)
    }
}

/// Bounded per-direction capacity of the in-process pair. Small on
/// purpose: the session must stay live under transport backpressure
/// (both drivers are exercised against it in the role suite), and a
/// deep channel would only hide ordering bugs the wire will expose.
pub const IN_PROCESS_CHANNEL_FRAMES: usize = 64;

struct MpscFrameTx {
    tx: mpsc::Sender<TransferFrame>,
}

#[async_trait]
impl FrameTx for MpscFrameTx {
    async fn send(&mut self, frame: TransferFrame) -> Result<()> {
        self.tx
            .send(frame)
            .await
            .map_err(|_| eyre!("in-process transport peer closed"))
    }
}

struct MpscFrameRx {
    rx: mpsc::Receiver<TransferFrame>,
}

#[async_trait]
impl FrameRx for MpscFrameRx {
    async fn recv(&mut self) -> Result<Option<TransferFrame>> {
        Ok(self.rx.recv().await)
    }
}

/// Two connected in-process endpoints: what one sends, the other
/// receives. Both roles of a local transfer (otp-11) — and every
/// otp-3 test — run over this pair. No connection carries it, so it has
/// no address: a responder over it grants no data plane unless it is
/// given one ([`FrameTransport::with_local_addr`]).
pub fn in_process_pair() -> (FrameTransport, FrameTransport) {
    let (a_tx, b_rx) = mpsc::channel(IN_PROCESS_CHANNEL_FRAMES);
    let (b_tx, a_rx) = mpsc::channel(IN_PROCESS_CHANNEL_FRAMES);
    (
        FrameTransport::new(
            Box::new(MpscFrameTx { tx: a_tx }),
            Box::new(MpscFrameRx { rx: a_rx }),
        ),
        FrameTransport::new(
            Box::new(MpscFrameTx { tx: b_tx }),
            Box::new(MpscFrameRx { rx: b_rx }),
        ),
    )
}

// ---------------------------------------------------------------------------
// gRPC-backed transport (otp-4)
// ---------------------------------------------------------------------------
//
// The unified `Transfer` RPC is bidi-streaming and carries `TransferFrame`
// both directions, so a session end reads its inbound `tonic::Streaming`
// as a `FrameRx` and writes its outbound frames through an mpsc whose
// receiver becomes the peer's stream. Two `FrameTx` impls exist only
// because the client's outbound stream item is a bare `TransferFrame`
// (what `BlitClient::transfer` wants) while the daemon's outbound item is
// `Result<TransferFrame, Status>` (what its `ReceiverStream` response
// yields). Session-level refusals travel as `SessionError` *frames*
// (`Ok`); the gRPC `Status` channel is reserved for terminal transport
// faults.

/// One item of a call's inbound stream, as `Streaming::message` yields it.
type InboundItem = std::result::Result<Option<TransferFrame>, Status>;

/// The inbound stream of one gRPC call, shared by the two halves of its
/// transport (send-side-close-no-kind). The receiving half reads frames
/// from it. The sending half, once a frame it sends finds the call over,
/// reads on to the inbound's end to learn why: the call's frames and its
/// end are one stream, so only the inbound can say whether the connection
/// was lost or the peer ended the call. What the sending half reads there
/// is kept, in order, for the receiving half, which reads exactly what it
/// would have read.
struct Inbound {
    stream: Streaming<TransferFrame>,
    /// Read by the sending half, not yet taken by the receiving half.
    read_ahead: VecDeque<InboundItem>,
    /// Once the inbound has ended: the I/O kind beneath the status that
    /// ended it — `None` for a clean end, and for a status the peer
    /// answered, with no I/O beneath it.
    ended: Option<Option<std::io::ErrorKind>>,
    /// The peer sent its own `SessionError`: it ended the session itself,
    /// and what follows is no lost connection.
    peer_refused: bool,
}

impl Inbound {
    fn shared(stream: Streaming<TransferFrame>) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            stream,
            read_ahead: VecDeque::new(),
            ended: None,
            peer_refused: false,
        }))
    }

    /// The next item of the inbound for the receiving half: what the
    /// sending half read ahead first, then the stream.
    async fn next(&mut self) -> InboundItem {
        if let Some(item) = self.read_ahead.pop_front() {
            return item;
        }
        let item = self.stream.message().await;
        self.note(&item);
        item
    }

    /// What one item read from the stream says of how the call ends.
    fn note(&mut self, item: &InboundItem) {
        match item {
            Ok(Some(TransferFrame {
                frame: Some(Frame::Error(_)),
            })) => self.peer_refused = true,
            Ok(Some(_)) => {}
            Ok(None) => {
                self.ended.get_or_insert(None);
            }
            Err(status) => {
                self.ended
                    .get_or_insert_with(|| crate::remote::retry::io_kind_in(status));
            }
        }
    }

    /// Why the call is over, for a frame that could not be sent: read on to
    /// the inbound's end, if it has not been read yet, keeping what is read
    /// for the receiving half. A call the sending half finds over has
    /// ended in both directions — a connection lost ends every stream it
    /// carries, and a peer that ends a call resets it — so the end is near.
    async fn why_over(&mut self) -> PeerClosed {
        while self.ended.is_none() {
            let item = self.stream.message().await;
            self.note(&item);
            self.read_ahead.push_back(item);
        }
        PeerClosed {
            io_kind: if self.peer_refused {
                None
            } else {
                self.ended.flatten()
            },
        }
    }
}

/// send-side-close-no-kind: a frame could not be sent — the call it was to
/// ride is over. It carries the I/O kind beneath the status that ended the
/// call, read from that status's chain of sources as `--retry` reads every
/// transport's error, never from words: a connection lost while this end
/// was SENDING is the same fact it is while this end receives. A call the
/// peer ended — a status it answered, a clean end, or its own
/// `SessionError` before the end — carries none, and stays final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerClosed {
    io_kind: Option<std::io::ErrorKind>,
}

impl PeerClosed {
    /// The I/O kind beneath the end of the call, when the connection
    /// beneath it was lost.
    pub fn io_kind(&self) -> Option<std::io::ErrorKind> {
        self.io_kind
    }
}

impl std::fmt::Display for PeerClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("transfer transport peer closed")
    }
}

impl std::error::Error for PeerClosed {}

/// Inbound half over a tonic server/response stream — shared by both
/// ends (client reads the response stream, daemon reads the request
/// stream). `message()`'s `Ok(None)`/`Err(Status)` map directly onto the
/// `FrameRx` clean-close / transport-error contract.
struct GrpcFrameRx {
    inbound: Arc<Mutex<Inbound>>,
    /// grpc-carrier-no-stall-limit: when bytes of the call last arrived;
    /// `None` where nobody watches them (a call made without one), and
    /// then a receive is never counted.
    progress: Option<InboundProgress>,
}

#[async_trait]
impl FrameRx for GrpcFrameRx {
    async fn recv(&mut self) -> Result<Option<TransferFrame>> {
        self.inbound
            .lock()
            .await
            .next()
            .await
            // Preserve the gRPC code in the message — the FrameRx trait
            // carries only eyre, and the session's own SessionError
            // frames are the semantic error channel; this Err is a raw
            // transport failure the drivers surface as INTERNAL.
            .map_err(transport_error)
    }

    async fn recv_owed(&mut self, limit: Duration) -> Result<Option<TransferFrame>> {
        let Some(progress) = self.progress.clone() else {
            return self.recv().await;
        };
        until_stalled(self.recv(), &progress, limit).await
    }
}

/// A raw transport failure of the inbound stream. retry-not-on-refused:
/// the status stays in the chain, so the I/O beneath it — a connection
/// reset or closed mid-transfer — reaches the fault's `io_kind` and
/// `--retry`. Only its words were kept.
fn transport_error(status: Status) -> eyre::Report {
    let said = format!(
        "gRPC transport error ({:?}): {}",
        status.code(),
        status.message()
    );
    eyre::Report::new(status).wrap_err(said)
}

/// Client outbound half: frames go into the mpsc whose `ReceiverStream`
/// was handed to `BlitClient::transfer` as the request stream. The channel
/// refuses a frame once the HTTP/2 client has let the request stream go:
/// the call is over, and why is the inbound's to say ([`PeerClosed`]).
struct GrpcClientFrameTx {
    tx: mpsc::Sender<TransferFrame>,
    inbound: Arc<Mutex<Inbound>>,
}

#[async_trait]
impl FrameTx for GrpcClientFrameTx {
    async fn send(&mut self, frame: TransferFrame) -> Result<()> {
        if self.tx.send(frame).await.is_ok() {
            return Ok(());
        }
        Err(eyre::Report::new(
            self.inbound.lock().await.why_over().await,
        ))
    }
}

/// Daemon outbound half: the session's frames ride the RPC response
/// stream, whose item type is `Result<TransferFrame, Status>`. Frames
/// are always `Ok` — the `Status` variant is used by the handler for a
/// terminal transport fault, not by the session. A frame refused here
/// finds the call over, as the client's does ([`PeerClosed`]).
struct GrpcDaemonFrameTx {
    tx: mpsc::Sender<Result<TransferFrame, Status>>,
    inbound: Arc<Mutex<Inbound>>,
}

#[async_trait]
impl FrameTx for GrpcDaemonFrameTx {
    async fn send(&mut self, frame: TransferFrame) -> Result<()> {
        if self.tx.send(Ok(frame)).await.is_ok() {
            return Ok(());
        }
        Err(eyre::Report::new(
            self.inbound.lock().await.why_over().await,
        ))
    }
}

/// Bounded capacity of the mpsc feeding a gRPC stream direction — the
/// session leans on transport backpressure (this channel plus HTTP/2
/// flow control), matching the push handler's `mpsc::channel(32)`.
pub const GRPC_CHANNEL_FRAMES: usize = 32;

/// Assemble the CLIENT end's transport: `out_tx` feeds the request
/// stream (build it with `ReceiverStream::new(out_rx)` and hand that to
/// `BlitClient::transfer`), `inbound` is the response stream, and
/// `progress` (grpc-carrier-no-stall-limit) the clock of when its bytes
/// arrive — the one the request carried in its extensions.
pub fn grpc_client_transport(
    out_tx: mpsc::Sender<TransferFrame>,
    inbound: Streaming<TransferFrame>,
    progress: Option<InboundProgress>,
) -> FrameTransport {
    let inbound = Inbound::shared(inbound);
    FrameTransport::new(
        Box::new(GrpcClientFrameTx {
            tx: out_tx,
            inbound: Arc::clone(&inbound),
        }),
        Box::new(GrpcFrameRx { inbound, progress }),
    )
}

/// Assemble the DAEMON end's transport: `out_tx` feeds the RPC response
/// `ReceiverStream`, `inbound` is the request stream
/// (`request.into_inner()`), `local_addr` the local address of the
/// connection the request arrived on (`Request::local_addr()`), where the
/// session's data plane opens (cr-r47-5), and `progress`
/// (grpc-carrier-no-stall-limit) the clock of when the request's bytes
/// arrive, from its extensions.
pub fn grpc_daemon_transport(
    out_tx: mpsc::Sender<Result<TransferFrame, Status>>,
    inbound: Streaming<TransferFrame>,
    local_addr: Option<SocketAddr>,
    progress: Option<InboundProgress>,
) -> FrameTransport {
    let inbound = Inbound::shared(inbound);
    FrameTransport::new(
        Box::new(GrpcDaemonFrameTx {
            tx: out_tx,
            inbound: Arc::clone(&inbound),
        }),
        Box::new(GrpcFrameRx { inbound, progress }),
    )
    .with_local_addr(local_addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::{transfer_frame, SourceDone};

    fn source_done_frame() -> TransferFrame {
        TransferFrame {
            frame: Some(transfer_frame::Frame::SourceDone(SourceDone {})),
        }
    }

    /// retry-not-on-refused: a stream reset beneath the status is a
    /// retryable fault; a status the peer answered is not.
    #[test]
    fn a_transport_error_keeps_the_io_beneath_it() {
        let reset = Status::from_error(Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset by peer",
        )));
        assert!(crate::remote::retry::is_retryable(&transport_error(reset)));
        let answered = Status::unavailable("the daemon is going down");
        assert!(!crate::remote::retry::is_retryable(&transport_error(
            answered
        )));
    }

    #[tokio::test]
    async fn pair_delivers_frames_both_directions() {
        let (mut a, mut b) = in_process_pair();
        a.send(source_done_frame()).await.unwrap();
        b.send(source_done_frame()).await.unwrap();
        assert!(matches!(
            b.recv().await.unwrap().unwrap().frame,
            Some(transfer_frame::Frame::SourceDone(_))
        ));
        assert!(matches!(
            a.recv().await.unwrap().unwrap().frame,
            Some(transfer_frame::Frame::SourceDone(_))
        ));
    }

    #[tokio::test]
    async fn dropped_peer_reads_as_clean_close_and_send_error() {
        let (mut a, b) = in_process_pair();
        drop(b);
        assert!(a.recv().await.unwrap().is_none(), "closed peer = Ok(None)");
        assert!(a.send(source_done_frame()).await.is_err());
    }

    /// One piece of a call's inbound body, as the HTTP/2 layer hands it to
    /// tonic: a frame of bytes, or the error the body ended with.
    type BodyPiece = std::result::Result<
        http_body::Frame<prost::bytes::Bytes>,
        Box<dyn std::error::Error + Send + Sync>,
    >;

    /// The inbound body of a call, piece by piece, then its end.
    struct Body(VecDeque<BodyPiece>);

    impl http_body::Body for Body {
        type Data = prost::bytes::Bytes;
        type Error = Box<dyn std::error::Error + Send + Sync>;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<BodyPiece>> {
            std::task::Poll::Ready(self.0.pop_front())
        }
    }

    /// `frames`, each as gRPC frames a message, then `end`: the error the
    /// connection beneath ended the body with, or a clean end (`None`).
    fn inbound(
        frames: &[TransferFrame],
        end: Option<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Streaming<TransferFrame> {
        use prost::Message as _;
        let mut pieces: VecDeque<BodyPiece> = frames
            .iter()
            .map(|frame| {
                let message = frame.encode_to_vec();
                let mut bytes = vec![0u8];
                bytes.extend_from_slice(&(message.len() as u32).to_be_bytes());
                bytes.extend_from_slice(&message);
                Ok(http_body::Frame::data(prost::bytes::Bytes::from(bytes)))
            })
            .collect();
        pieces.extend(end.map(Err));
        Streaming::new_request(
            tonic_prost::ProstDecoder::<TransferFrame>::new(Default::default()),
            Body(pieces),
            None,
            None,
        )
    }

    fn hello() -> TransferFrame {
        TransferFrame {
            frame: Some(Frame::Hello(crate::generated::SessionHello::default())),
        }
    }

    fn refusal() -> TransferFrame {
        TransferFrame {
            frame: Some(Frame::Error(crate::generated::SessionError {
                code: crate::generated::session_error::Code::ReadOnly as i32,
                message: "destination module is read-only".into(),
                ..Default::default()
            })),
        }
    }

    fn broken_pipe() -> Option<Box<dyn std::error::Error + Send + Sync>> {
        Some(Box::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "stream closed because of a broken pipe",
        )))
    }

    /// Both ends' transports over `inbound`, their outbound already let go
    /// of — a frame sent into either finds its call over.
    fn over_calls(
        inbound: impl Fn() -> Streaming<TransferFrame>,
    ) -> [(&'static str, FrameTransport); 2] {
        let (client_tx, _) = mpsc::channel(GRPC_CHANNEL_FRAMES);
        let (daemon_tx, _) = mpsc::channel(GRPC_CHANNEL_FRAMES);
        [
            ("client", grpc_client_transport(client_tx, inbound(), None)),
            (
                "daemon",
                grpc_daemon_transport(daemon_tx, inbound(), None, None),
            ),
        ]
    }

    /// send-side-close-no-kind: a frame that cannot be sent because the
    /// connection was lost carries the kind of the status that ended the
    /// call — as `--retry` reads it while receiving — at both ends. It was
    /// a "peer closed" of no kind: a plain close at the start of a push, a
    /// pull or a daemon's pull was never tried again. What the sending half
    /// read to learn it reaches the receiving half, in order.
    #[tokio::test]
    async fn a_frame_sent_on_a_lost_connection_carries_its_kind() {
        for (end, mut transport) in over_calls(|| inbound(&[hello()], broken_pipe())) {
            let err = transport.send(source_done_frame()).await.unwrap_err();
            assert_eq!(err.to_string(), "transfer transport peer closed", "{end}");
            let closed = err.downcast_ref::<PeerClosed>().expect("a PeerClosed");
            assert_eq!(
                closed.io_kind(),
                Some(std::io::ErrorKind::BrokenPipe),
                "{end}"
            );
            assert!(crate::remote::retry::is_retryable(&err), "{end}");
            // The receiving half reads what it would have read.
            assert!(
                matches!(
                    transport.recv().await.unwrap().unwrap().frame,
                    Some(Frame::Hello(_))
                ),
                "{end}"
            );
            let lost = transport.recv().await.unwrap_err();
            assert!(crate::remote::retry::is_retryable(&lost), "{end}: {lost:#}");
        }
    }

    /// send-side-close-no-kind: a call the peer ended itself stays final —
    /// one it ended with its own refusal (even when the connection is lost
    /// after it), one with a status it answered, one ended cleanly. No
    /// failed send is called a lost connection for being a failed send.
    #[tokio::test]
    async fn a_frame_sent_on_a_call_the_peer_ended_carries_no_kind() {
        let answered: fn() -> Option<Box<dyn std::error::Error + Send + Sync>> =
            || Some(Box::new(Status::permission_denied("not allowed here")));
        let cases: [(&str, Vec<TransferFrame>, fn() -> Option<_>); 3] = [
            (
                "its refusal, then a lost connection",
                vec![hello(), refusal()],
                broken_pipe,
            ),
            ("a status it answered", vec![hello()], answered),
            ("a clean end", vec![hello()], || None),
        ];
        for (case, frames, end) in cases {
            for (side, mut transport) in over_calls(|| inbound(&frames, end())) {
                let err = transport.send(source_done_frame()).await.unwrap_err();
                let closed = err.downcast_ref::<PeerClosed>().expect("a PeerClosed");
                assert_eq!(closed.io_kind(), None, "{case}, {side}");
                assert!(!crate::remote::retry::is_retryable(&err), "{case}, {side}");
                // The refusal is still the receiving half's to read.
                for frame in &frames {
                    assert_eq!(
                        transport.recv().await.unwrap().as_ref(),
                        Some(frame),
                        "{case}, {side}"
                    );
                }
            }
        }
    }

    /// grpc-carrier-no-stall-limit: a call's inbound body whose pieces
    /// arrive one after another, each `gap` after the last, telling the
    /// call's clock as each arrives (as `client::BoundedResponses` and
    /// `grpc_server::watched` do), and then — if `then_silent` — goes
    /// silent without ending.
    struct Trickle {
        pieces: VecDeque<prost::bytes::Bytes>,
        gap: Duration,
        next: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
        progress: InboundProgress,
        then_silent: bool,
    }

    impl http_body::Body for Trickle {
        type Data = prost::bytes::Bytes;
        type Error = Box<dyn std::error::Error + Send + Sync>;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<BodyPiece>> {
            use std::future::Future as _;
            use std::task::Poll;
            if self.pieces.is_empty() {
                return if self.then_silent {
                    Poll::Pending
                } else {
                    Poll::Ready(None)
                };
            }
            let gap = self.gap;
            let sleep = self
                .next
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(gap)));
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.next = None;
            let piece = self.pieces.pop_front().expect("a piece");
            self.progress.note();
            Poll::Ready(Some(Ok(http_body::Frame::data(piece))))
        }
    }

    /// One `TransferFrame` of `len` bytes of file data, gRPC-framed, cut
    /// into `pieces` pieces.
    fn file_data_in_pieces(len: usize, pieces: usize) -> VecDeque<prost::bytes::Bytes> {
        use prost::Message as _;
        let frame = TransferFrame {
            frame: Some(Frame::FileData(crate::generated::FileData {
                content: vec![7u8; len],
            })),
        };
        let message = frame.encode_to_vec();
        let mut bytes = vec![0u8];
        bytes.extend_from_slice(&(message.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&message);
        let size = bytes.len().div_ceil(pieces);
        bytes
            .chunks(size)
            .map(prost::bytes::Bytes::copy_from_slice)
            .collect()
    }

    fn trickling_transport(
        pieces: VecDeque<prost::bytes::Bytes>,
        gap: Duration,
        then_silent: bool,
        limit: Duration,
    ) -> FrameTransport {
        let progress = InboundProgress::new();
        let body = Trickle {
            pieces,
            gap,
            next: None,
            progress: progress.clone(),
            then_silent,
        };
        let inbound = Streaming::new_request(
            tonic_prost::ProstDecoder::<TransferFrame>::new(Default::default()),
            body,
            None,
            None,
        );
        let (tx, _) = mpsc::channel(GRPC_CHANNEL_FRAMES);
        grpc_client_transport(tx, inbound, Some(progress)).with_stall_limit(limit)
    }

    /// grpc-carrier-no-stall-limit: a link that is merely SLOW — one frame
    /// whose bytes take six times the stall limit to arrive, a piece every
    /// half a limit — is never taken for stalled while the frame is owed.
    /// The clock is the bytes', not the frames'.
    #[tokio::test(start_paused = true)]
    async fn an_owed_frame_arriving_slowly_is_never_taken_for_a_stall() {
        let limit = Duration::from_secs(30);
        let mut transport =
            trickling_transport(file_data_in_pieces(1 << 20, 12), limit / 2, false, limit);
        let started = Instant::now();
        let frame = transport.recv_owed().await.expect("not a stall");
        assert!(matches!(
            frame.and_then(|f| f.frame),
            Some(Frame::FileData(_))
        ));
        assert!(started.elapsed() >= limit * 6, "{:?}", started.elapsed());
    }

    /// grpc-carrier-no-stall-limit: an owed frame whose bytes stop arriving
    /// half way ends as stalled one limit after the last byte — a timeout,
    /// the kind `--retry` acts on, in the data plane's words — where it
    /// waited for ever.
    #[tokio::test(start_paused = true)]
    async fn an_owed_frame_whose_bytes_stop_ends_as_stalled_at_the_limit() {
        let limit = Duration::from_secs(30);
        let mut pieces = file_data_in_pieces(1 << 20, 8);
        pieces.truncate(4);
        let gap = Duration::from_secs(1);
        let mut transport = trickling_transport(pieces, gap, true, limit);
        let started = Instant::now();
        let err = tokio::time::timeout(limit * 10, transport.recv_owed())
            .await
            .expect("the stall ends the wait")
            .expect_err("a stall");
        let waited = started.elapsed();
        assert!(
            waited >= gap * 4 + limit && waited < gap * 4 + limit + gap,
            "{waited:?}"
        );
        let io = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
            .expect("an I/O error beneath");
        assert_eq!(io.kind(), std::io::ErrorKind::TimedOut);
        assert!(crate::remote::retry::is_retryable(&err), "{err:#}");
    }

    /// grpc-carrier-no-stall-limit: the clock never counts this end's own
    /// time — the call's last bytes came two limits ago, while this end
    /// worked (writing, flushing), and the next come half a limit after it
    /// begins to wait for them: not a stall. The wait is counted from its
    /// start, or from the last byte if that is later.
    #[tokio::test(start_paused = true)]
    async fn the_time_before_a_wait_is_not_the_peers_silence() {
        let limit = Duration::from_secs(30);
        let progress = InboundProgress::new();
        progress.note();
        let body = Trickle {
            pieces: file_data_in_pieces(64 << 10, 1),
            gap: limit / 2,
            next: None,
            progress: progress.clone(),
            then_silent: false,
        };
        let inbound = Streaming::new_request(
            tonic_prost::ProstDecoder::<TransferFrame>::new(Default::default()),
            body,
            None,
            None,
        );
        let (tx, _) = mpsc::channel(GRPC_CHANNEL_FRAMES);
        let mut transport =
            grpc_client_transport(tx, inbound, Some(progress)).with_stall_limit(limit);
        tokio::time::sleep(limit * 2).await;
        let frame = transport.recv_owed().await.expect("not a stall");
        assert!(matches!(
            frame.and_then(|f| f.frame),
            Some(Frame::FileData(_))
        ));
    }

    /// grpc-carrier-no-stall-limit: the same silence where nothing is owed
    /// — the account says so — is waited out without a limit
    /// (D-2026-11-27-1); and an account that says bytes are owed ends it.
    #[tokio::test(start_paused = true)]
    async fn a_receive_counts_only_while_the_account_says_bytes_are_owed() {
        let limit = Duration::from_secs(30);
        let mut transport = trickling_transport(VecDeque::new(), limit, true, limit);
        let owed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let account = Arc::clone(&owed);
        transport.count_stalls(Some(Arc::new(move || {
            account.load(std::sync::atomic::Ordering::Relaxed)
        })));
        assert!(
            tokio::time::timeout(limit * 10, transport.recv())
                .await
                .is_err(),
            "nothing owed: no limit"
        );
        owed.store(true, std::sync::atomic::Ordering::Relaxed);
        let err = tokio::time::timeout(limit * 2, transport.recv())
            .await
            .expect("owed: the limit")
            .expect_err("a stall");
        assert!(crate::remote::retry::is_retryable(&err), "{err:#}");
        // No account: nothing is counted.
        transport.count_stalls(None);
        assert!(tokio::time::timeout(limit * 10, transport.recv())
            .await
            .is_err());
    }

    /// grpc-carrier-no-stall-limit: a receiver that cannot see bytes arrive
    /// — the in-process pair, which rides no link — never ends a wait as
    /// stalled, owed or not.
    #[tokio::test(start_paused = true)]
    async fn the_in_process_pair_is_never_stalled() {
        let (a, _b) = in_process_pair();
        let mut a = a.with_stall_limit(Duration::from_secs(1));
        a.count_stalls(Some(Arc::new(|| true)));
        assert!(tokio::time::timeout(Duration::from_secs(60), a.recv_owed())
            .await
            .is_err());
    }
}
