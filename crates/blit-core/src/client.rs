//! Shared control-plane gRPC client construction.
//!
//! audit-2: every `BlitClient::connect(uri)` in the app/CLI layer had
//! no connect deadline, so an unreachable daemon (slow DNS, hung TCP
//! handshake, network partition) made admin verbs and transfer commands
//! hang for the OS TCP timeout (60-127s). [`connect_with_timeout`]
//! centralizes the connection and bounds the whole `connect()` future
//! (DNS resolution + TCP handshake) in an outer `tokio::time::timeout`,
//! matching the `feedback-server-await-timeouts` principle. (An inner
//! `Endpoint::connect_timeout` alone does NOT bound slow DNS — see the
//! function docs.)

use crate::generated::blit_client::BlitClient;
use eyre::{Context, Result};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::body::Body;
use tonic::codegen::{http, Bytes, Service};
use tonic::transport::{Channel, Endpoint};

/// Connect deadline for control-plane gRPC connections. Used two ways in
/// [`connect_with_timeout`]: as the outer `tokio::time::timeout` bounding
/// the whole `connect()` future (DNS + TCP), and as the inner
/// `Endpoint::connect_timeout` bounding just the post-resolution TCP
/// phase. The outer bound is what makes an unreachable daemon (incl. slow
/// DNS) fail predictably rather than hanging for the OS timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The [`Endpoint`] every Blit gRPC client connects through: `uri` with
/// the HTTP/2 window policy of [`crate::remote::grpc_server`]
/// (h2-small-frames). A client built from a bare `Endpoint` keeps the
/// library's 5 MiB connection window, and with it a limit on unread small
/// frames that a listing read slowly, or a pull of many small files,
/// runs into — the connection is closed under it.
///
/// grpc-carrier-no-stall-limit: and with HTTP/2 keep-alive
/// ([`crate::remote::grpc_server::HTTP2_KEEPALIVE_INTERVAL`],
/// [`crate::remote::grpc_server::HTTP2_CLIENT_KEEPALIVE_TIMEOUT`]), so
/// that a peer, or a link, gone silent while the call owes nothing is told
/// — the connection is closed, and the call ends with a timeout `--retry`
/// acts on. A client without it waited for ever on a link that stopped
/// forwarding without closing.
pub fn endpoint(uri: String) -> std::result::Result<Endpoint, tonic::transport::Error> {
    use crate::remote::grpc_server::{
        HTTP2_CLIENT_KEEPALIVE_TIMEOUT, HTTP2_CLIENT_STREAM_WINDOW, HTTP2_CONNECTION_WINDOW,
        HTTP2_KEEPALIVE_INTERVAL,
    };
    let (interval, timeout) =
        client_keepalive(HTTP2_KEEPALIVE_INTERVAL, HTTP2_CLIENT_KEEPALIVE_TIMEOUT);
    Ok(Endpoint::from_shared(uri)?
        .initial_stream_window_size(HTTP2_CLIENT_STREAM_WINDOW)
        .initial_connection_window_size(HTTP2_CONNECTION_WINDOW)
        .http2_keep_alive_interval(interval)
        .keep_alive_timeout(timeout))
}

/// The client's keep-alive interval and timeout: the policy's, or — in a
/// test of this crate, on its own thread — shorter ones it set, so that a
/// guard of the keep-alive need not wait the real numbers.
fn client_keepalive(interval: Duration, timeout: Duration) -> (Duration, Duration) {
    #[cfg(test)]
    if let Some(shortened) = TEST_CLIENT_KEEPALIVE.with(std::cell::Cell::get) {
        return shortened;
    }
    (interval, timeout)
}

#[cfg(test)]
thread_local! {
    /// Test seam: the keep-alive a client endpoint made on this thread uses.
    pub(crate) static TEST_CLIENT_KEEPALIVE: std::cell::Cell<Option<(Duration, Duration)>> =
        const { std::cell::Cell::new(None) };
}

/// What a Blit client talks through: the channel, behind the bound on
/// what one connection may hold unread ([`BoundedResponses`]).
pub type BlitChannel = BoundedResponses<Channel>;

/// `channel` behind that bound. Every client blit builds goes through
/// here ([`connect_with_timeout`], the transfer session's own connect).
pub fn bounded(channel: Channel) -> BlitChannel {
    BoundedResponses::new(channel)
}

/// cr-ecm8-4: at most [`HTTP2_MAX_CONCURRENT_STREAMS`] responses at a time
/// whose bodies have neither been read to their end nor dropped; a request
/// beyond that waits for one of them, as a request beyond the stream limit
/// waits for a stream.
///
/// This is what bounds the payload a client holds unread on one
/// connection, and what the small-frame budget is proved against
/// ([`crate::remote::grpc_server::HTTP2_CONNECTION_WINDOW`]): each
/// response holds at most its stream window unread, so the connection
/// holds at most this many windows. The stream limit alone did not give
/// that. It counts streams that are OPEN, and a stream that has ended
/// gives up its place while its body can still sit in the connection,
/// unread — nine one-row listings were held unread on one channel of
/// eight streams. With the connection window at its maximum nothing else
/// stood in the way of a tenth, or a thousandth.
///
/// The place is held by the response's BODY: taken before the request is
/// sent, given back when the body has been read to its end, or is
/// dropped. A front end that keeps more than eight responses unread on
/// one channel must read or drop one, or open another channel.
///
/// [`HTTP2_MAX_CONCURRENT_STREAMS`]: crate::remote::grpc_server::HTTP2_MAX_CONCURRENT_STREAMS
#[derive(Debug, Clone)]
pub struct BoundedResponses<S> {
    inner: S,
    places: Arc<Semaphore>,
}

impl<S> BoundedResponses<S> {
    pub fn new(inner: S) -> Self {
        let most = crate::remote::grpc_server::HTTP2_MAX_CONCURRENT_STREAMS as usize;
        Self {
            inner,
            places: Arc::new(Semaphore::new(most)),
        }
    }
}

impl<S> Service<http::Request<Body>> for BoundedResponses<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        // The service that was polled ready is the one that is called.
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);
        let places = Arc::clone(&self.places);
        // grpc-carrier-no-stall-limit: a call that asks to be told when its
        // response's bytes arrive carries the clock in its extensions.
        let progress = request
            .extensions()
            .get::<crate::transfer_session::transport::InboundProgress>()
            .cloned();
        Box::pin(async move {
            let place = places
                .acquire_owned()
                .await
                .expect("the places are never closed");
            let response = inner.call(request).await?;
            Ok(response.map(|body| {
                Body::new(Held {
                    body,
                    place: Some(place),
                    progress,
                })
            }))
        })
    }
}

/// A response body with the place it holds on its connection.
struct Held {
    body: Body,
    place: Option<OwnedSemaphorePermit>,
    /// grpc-carrier-no-stall-limit: told of every DATA frame of the body
    /// as it arrives, for a call that asked.
    progress: Option<crate::transfer_session::transport::InboundProgress>,
}

impl http_body::Body for Held {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if let (Some(progress), Poll::Ready(Some(Ok(frame)))) = (&self.progress, &polled) {
            if frame.data_ref().is_some_and(|data| !data.is_empty()) {
                progress.note();
            }
        }
        // Read to its end: nothing of it is left in the connection.
        if matches!(polled, Poll::Ready(None))
            || (polled.is_ready() && http_body::Body::is_end_stream(&self.body))
        {
            self.place = None;
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        http_body::Body::is_end_stream(&self.body)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::Body::size_hint(&self.body)
    }
}

/// The address a channel's connection is connected to (cr-r47-5): the
/// peer of the last connection [`connect_recording_peer`]'s channel made,
/// as the system connected it — never the name the client was given
/// looked up again, which may give another address of the same daemon,
/// where no data plane listens. Shared by the channel's clones.
#[derive(Debug, Clone, Default)]
pub struct ConnectedPeer(Arc<std::sync::Mutex<Option<std::net::SocketAddr>>>);

impl ConnectedPeer {
    /// The address the channel's connection is connected to; `None` before
    /// it has connected, or for a channel not made through
    /// [`connect_recording_peer`].
    pub fn get(&self) -> Option<std::net::SocketAddr> {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set(&self, addr: std::net::SocketAddr) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(addr);
    }
}

/// tonic's own connector — the connector a channel is made with when none
/// is given, set as tonic sets it — that records where each connection it
/// makes is connected.
#[derive(Clone)]
struct PeerRecordingConnector {
    http: hyper_util::client::legacy::connect::HttpConnector,
    peer: ConnectedPeer,
}

impl PeerRecordingConnector {
    fn new(peer: ConnectedPeer) -> Self {
        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        // As tonic's `Endpoint::connect` sets its connector.
        http.enforce_http(false);
        http.set_nodelay(true);
        http.set_connect_timeout(Some(CONNECT_TIMEOUT));
        Self { http, peer }
    }
}

impl Service<http::Uri> for PeerRecordingConnector {
    type Response = hyper_util::rt::TokioIo<tokio::net::TcpStream>;
    type Error = <hyper_util::client::legacy::connect::HttpConnector as Service<http::Uri>>::Error;
    type Future =
        Pin<Box<dyn Future<Output = std::result::Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        self.http.poll_ready(cx)
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let connecting = self.http.call(uri);
        let peer = self.peer.clone();
        Box::pin(async move {
            let io = connecting.await?;
            if let Ok(addr) = io.inner().peer_addr() {
                peer.set(addr);
            }
            Ok(io)
        })
    }
}

/// Connect `endpoint` through tonic's own connector, recording where its
/// connection is connected ([`ConnectedPeer`]). The endpoint's
/// `connect_timeout` applies as it does to `Endpoint::connect`.
pub async fn connect_recording_peer(
    endpoint: &Endpoint,
) -> std::result::Result<(Channel, ConnectedPeer), tonic::transport::Error> {
    let peer = ConnectedPeer::default();
    let channel = endpoint
        .connect_with_connector(PeerRecordingConnector::new(peer.clone()))
        .await?;
    Ok((channel, peer))
}

/// cr-r49-6: a connector that dials one address, exactly — an IPv6
/// address's zone with it — whatever the URI it is asked for names. The
/// URI is never read for where to dial: no text is made from the address
/// and read again, and no resolver is asked. Set as tonic sets its own
/// connector: no delay, and [`CONNECT_TIMEOUT`] on the dial; the I/O error
/// of a dial that fails is the connection's error, its kind intact.
#[derive(Clone)]
struct AddressConnector {
    addr: std::net::SocketAddr,
    peer: ConnectedPeer,
}

impl Service<http::Uri> for AddressConnector {
    type Response = hyper_util::rt::TokioIo<tokio::net::TcpStream>;
    type Error = std::io::Error;
    type Future =
        Pin<Box<dyn Future<Output = std::result::Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        _cx: &mut TaskContext<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _uri: http::Uri) -> Self::Future {
        let addr = self.addr;
        let peer = self.peer.clone();
        Box::pin(async move {
            let stream =
                tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(addr))
                    .await
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("no connection to {addr} within {CONNECT_TIMEOUT:?}"),
                        )
                    })??;
            stream.set_nodelay(true)?;
            peer.set(stream.peer_addr().unwrap_or(addr));
            Ok(hyper_util::rt::TokioIo::new(stream))
        })
    }
}

/// Connect `endpoint` to `addr` exactly ([`AddressConnector`]), recording
/// where the connection is connected ([`ConnectedPeer`]) as
/// [`connect_recording_peer`] does. `endpoint`'s URI names the connection's
/// authority only; it is not where the connection goes.
pub async fn connect_to_address(
    endpoint: &Endpoint,
    addr: std::net::SocketAddr,
) -> std::result::Result<(Channel, ConnectedPeer), tonic::transport::Error> {
    let peer = ConnectedPeer::default();
    let channel = endpoint
        .connect_with_connector(AddressConnector {
            addr,
            peer: peer.clone(),
        })
        .await?;
    Ok((channel, peer))
}

/// Connect a [`BlitClient`] to `uri` with a bounded connect deadline.
/// Drop-in replacement for `BlitClient::connect(uri)` (which connects
/// with no deadline). Errors carry the URI for context.
///
/// audit-2a round 2: `Endpoint::connect_timeout` alone does NOT bound
/// slow DNS — tonic/hyper-util resolve the name *before* applying the
/// connect timeout, so it only bounds the post-resolution TCP attempt.
/// To honor the "slow DNS / hung handshake / partition" contract we
/// wrap the whole `connect()` future (DNS + TCP) in an outer
/// `tokio::time::timeout`. `connect_timeout` is kept as the inner,
/// TCP-phase bound.
pub async fn connect_with_timeout(uri: String) -> Result<BlitClient<BlitChannel>> {
    let endpoint = endpoint(uri.clone())
        .with_context(|| format!("invalid daemon endpoint {uri}"))?
        .connect_timeout(CONNECT_TIMEOUT);
    let channel = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect())
        .await
        .map_err(|_| {
            // retry-not-on-refused: the deadline is a timeout, as a fact.
            eyre::Report::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no connection within {CONNECT_TIMEOUT:?}"),
            ))
            .wrap_err(format!(
                "connecting to {uri} timed out after {CONNECT_TIMEOUT:?}"
            ))
        })?
        .with_context(|| format!("connecting to {uri}"))?;
    Ok(BlitClient::new(bounded(channel)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service that answers every request at once, with a body of
    /// `frames` data frames.
    #[derive(Clone)]
    struct Answers {
        frames: usize,
    }

    impl Service<http::Request<Body>> for Answers {
        type Response = http::Response<Body>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<std::result::Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _: &mut TaskContext<'_>,
        ) -> Poll<std::result::Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: http::Request<Body>) -> Self::Future {
            let frames: Vec<std::result::Result<http_body::Frame<Bytes>, tonic::Status>> = (0
                ..self.frames)
                .map(|_| Ok(http_body::Frame::data(Bytes::from_static(b"row"))))
                .collect();
            std::future::ready(Ok(http::Response::new(Body::new(Frames(frames.into())))))
        }
    }

    /// A body of ready frames.
    struct Frames(
        std::collections::VecDeque<std::result::Result<http_body::Frame<Bytes>, tonic::Status>>,
    );

    impl http_body::Body for Frames {
        type Data = Bytes;
        type Error = tonic::Status;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
        ) -> Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    async fn next_frame(
        body: &mut Body,
    ) -> Option<std::result::Result<http_body::Frame<Bytes>, tonic::Status>> {
        std::future::poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut *body), cx)).await
    }

    /// cr-ecm8-4: a channel holds a place for each response until its body
    /// has been read to its end or dropped — whether or not its stream has
    /// ended. Every response here is COMPLETE the moment it is answered,
    /// which is the case the stream limit does not cover: the ninth
    /// request waits while eight complete responses sit unread, and goes
    /// through when one of them is dropped, or read to its end.
    #[tokio::test]
    async fn a_ninth_response_waits_while_eight_are_unread() {
        let most = crate::remote::grpc_server::HTTP2_MAX_CONCURRENT_STREAMS as usize;
        let mut channel = BoundedResponses::new(Answers { frames: 2 });
        let ask = |channel: &mut BoundedResponses<Answers>| {
            channel.call(http::Request::new(Body::empty()))
        };
        /// The answer, when it comes within a moment; `None` while the
        /// request is still waiting.
        async fn soon<F: Future + Unpin>(asked: &mut F) -> Option<F::Output> {
            tokio::time::timeout(Duration::from_millis(100), asked)
                .await
                .ok()
        }

        let mut unread = Vec::new();
        for _ in 0..most {
            unread.push(ask(&mut channel).await.unwrap());
        }
        // A clone of the client is the same connection, and the same places.
        let mut other = channel.clone();
        let mut ninth = Box::pin(ask(&mut other));
        assert!(
            soon(&mut ninth).await.is_none(),
            "eight complete, unread responses: the ninth request must wait"
        );

        // Dropped: its place is free.
        unread.pop();
        let ninth = soon(&mut ninth)
            .await
            .expect("a place was given back")
            .unwrap();
        unread.push(ninth);
        let mut tenth = Box::pin(ask(&mut channel));
        assert!(soon(&mut tenth).await.is_none(), "eight again");

        // Read part of the way: still unread. Read to its end, and kept:
        // its place is free.
        let mut read = unread.remove(0);
        assert!(next_frame(read.body_mut()).await.is_some());
        assert!(
            soon(&mut tenth).await.is_none(),
            "one frame of two is not the end"
        );
        assert!(next_frame(read.body_mut()).await.is_some());
        assert!(next_frame(read.body_mut()).await.is_none());
        soon(&mut tenth).await.expect("read to its end").unwrap();
        drop(read);
    }

    /// A link-local IPv6 address of this machine, with its interface's index
    /// as its zone, that can be listened on — or why there is none. Read
    /// from Linux's table of addresses; elsewhere there is none to read.
    pub(crate) fn link_local_v6() -> std::result::Result<std::net::SocketAddrV6, String> {
        let table = std::fs::read_to_string("/proc/net/if_inet6").map_err(|err| {
            format!("no /proc/net/if_inet6 to look in ({err}): this guard runs on Linux")
        })?;
        for line in table.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [addr, index, _prefix, scope, flags, _name] = fields[..] else {
                continue;
            };
            let (Ok(addr), Ok(index), Ok(scope), Ok(flags)) = (
                u128::from_str_radix(addr, 16),
                u32::from_str_radix(index, 16),
                u32::from_str_radix(scope, 16),
                u32::from_str_radix(flags, 16),
            ) else {
                continue;
            };
            // Link scope; not tentative (0x40), not a failed duplicate (0x08).
            if scope != 0x20 || flags & (0x40 | 0x08) != 0 {
                continue;
            }
            let candidate = std::net::SocketAddrV6::new(addr.into(), 0, 0, index);
            if std::net::TcpListener::bind(candidate).is_ok() {
                return Ok(candidate);
            }
        }
        Err("no link-local IPv6 address this machine can listen on".to_string())
    }

    /// cr-r49-6: a connection made to an address goes to that address —
    /// never to where its URI names, which is not read for the dial — and,
    /// for a link-local address, by the interface its zone names.
    /// The link-local half is said aloud, and not run, where this machine
    /// has no such address.
    #[tokio::test]
    async fn a_connection_to_an_address_dials_that_address_and_its_zone() {
        // The URI names a port of the loopback where nothing listens: the
        // dial never goes there.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let nowhere = {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            gone.local_addr().unwrap()
        };
        let elsewhere = endpoint(format!("http://{nowhere}")).unwrap();
        let (_channel, peer) = connect_to_address(&elsewhere, addr)
            .await
            .expect("the address is dialled, not the URI's host");
        assert_eq!(peer.get(), Some(addr));
        listener.accept().await.expect("the connection arrived");

        let scoped = match link_local_v6() {
            Ok(scoped) => scoped,
            Err(why) => {
                eprintln!("SKIPPED (link-local half): {why}");
                return;
            }
        };
        let listener = tokio::net::TcpListener::bind(scoped).await.unwrap();
        let std::net::SocketAddr::V6(listening) = listener.local_addr().unwrap() else {
            unreachable!("bound to an IPv6 address");
        };
        let client = crate::remote::transfer::session_client::connect_transfer_client_at(
            std::net::SocketAddr::V6(listening),
            &crate::remote::transfer::TransferLifecycleTrace::disabled(),
        )
        .await
        .unwrap_or_else(|err| panic!("dial {listening}: {err:#}"));
        let Some(std::net::SocketAddr::V6(reached)) = client.peer_addr() else {
            panic!("no address recorded: {:?}", client.peer_addr());
        };
        assert_eq!(
            (reached.ip(), reached.port(), reached.scope_id()),
            (listening.ip(), listening.port(), listening.scope_id()),
            "the address and its interface"
        );
        listener.accept().await.expect("the connection arrived");
    }

    #[tokio::test]
    async fn connect_with_timeout_rejects_a_malformed_uri() {
        // A non-URI must surface a clear error (the from_shared parse
        // path), not a panic — exercises the helper's error wiring.
        let err = connect_with_timeout("not a uri".to_string())
            .await
            .expect_err("malformed URI must error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("invalid daemon endpoint"),
            "unexpected error: {msg}"
        );
    }

    /// grpc-carrier-no-stall-limit: a client whose link accepts the
    /// connection and then forwards nothing, never closing it — a relay
    /// frozen, a peer stopped — gives the connection up by its keep-alive,
    /// and the call ends with a timeout `--retry` acts on (read from its
    /// types, never its words). Without keep-alive it waited for ever.
    #[tokio::test]
    async fn a_call_over_a_link_gone_silent_ends_by_keep_alive_as_a_timeout() {
        TEST_CLIENT_KEEPALIVE.with(|keepalive| {
            keepalive.set(Some((
                Duration::from_millis(200),
                Duration::from_millis(300),
            )))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Takes the connection, and never says a word on it.
        let silent = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(socket);
        });
        let mut client = connect_with_timeout(format!("http://{addr}"))
            .await
            .expect("the connection is made");
        let asked = client.list_modules(crate::generated::ListModulesRequest::default());
        let status = tokio::time::timeout(Duration::from_secs(20), asked)
            .await
            .expect("the keep-alive ends the call")
            .expect_err("nothing answered");
        assert_eq!(
            crate::remote::retry::io_kind_in(&status),
            Some(std::io::ErrorKind::TimedOut),
            "{status:?}"
        );
        assert!(crate::remote::retry::is_retryable(&eyre::Report::new(
            status
        )));
        silent.abort();
    }
}
