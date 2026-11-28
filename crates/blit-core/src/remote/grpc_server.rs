//! Production-shaped tonic server construction.
//!
//! Single owner of the gRPC control-plane HTTP/2 policy — keepalive, and
//! the flow-control windows of both ends — so the real daemon and every
//! in-process test server start from the same builder and cannot drift
//! apart (w9-3, tests-fake-server-config-skew — before this module, every
//! fake tonic server in the test tree was a bare `Server::builder()` with
//! no keepalive, while production set it, so wire tests exercised a
//! server shaped differently from every deployed daemon). Clients take
//! their half of the window policy through [`crate::client::endpoint`].

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tonic::body::Body;
use tonic::codegen::{http, Bytes, Service};
use tonic::server::NamedService;
use tonic::transport::Server;

use crate::transfer_session::transport::InboundProgress;

/// HTTP/2 keepalive PING interval for Blit gRPC servers.
///
/// audit-1 (owner decision 2026-05-23): a subscriber (TUI F2 /
/// `jobs watch`) that vanishes mid-stream — crash, network partition,
/// killed laptop lid — would otherwise leave the daemon holding the
/// gRPC stream + broadcast Receiver + spawned forwarder task forever,
/// because TCP alone doesn't notice a silently-dead peer. Keepalive
/// PINGs idle connections at this interval.
pub const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// How long an unanswered keepalive PING may hang before the
/// connection is reaped. Healthy idle subscribers answer PINGs and
/// stay connected (Subscribe is legitimately silent during quiet
/// periods), so this reclaims leaked resources without the reconnect
/// churn an app-level "no events for N seconds" close would cause.
pub const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// grpc-carrier-no-stall-limit: how long an unanswered keep-alive PING of
/// a CLIENT may hang before its connection is given up — what tells a
/// client that its peer, or the link, has gone silent while its call owes
/// nothing, or while it is the end SENDING the payload of an in-stream
/// session, where no limit counted on its own sends can tell a link that
/// stopped from a destination that is busy (D-2026-11-27-1).
///
/// Longer than the server's on purpose: a PING waits behind what the
/// sender has in flight, and a client sending a push has up to one
/// server stream window ([`HTTP2_SERVER_STREAM_WINDOW`], 1 MiB) ahead of
/// it. Ninety seconds lets that window drain over any link carrying more
/// than about 11.6 KB/s; a link slower than that is the slowest one the
/// window's own updates come over within the stall limit, three updates
/// a window. A dead link is told in at most the interval and this.
pub const HTTP2_CLIENT_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(90);

/// grpc-carrier-no-stall-limit: the path of the `Transfer` RPC, whose
/// requests a served Blit service watches ([`watched`]).
pub const TRANSFER_PATH: &str = "/blit.v2.Blit/Transfer";

/// The HTTP/2 CONNECTION window of every Blit gRPC connection, on both
/// ends: the largest the protocol allows (h2-small-frames, 2026-11-20).
///
/// The `h2` library closes a connection with `ENHANCE_YOUR_CALM`
/// ("too_many_data_frames") once the small DATA frames — under 256 bytes —
/// that the application has not yet taken have used up a budget, and that
/// budget is HALF THE CONNECTION WINDOW (never under 25,600). The rule
/// came with h2 0.4.16; this workspace took 0.4.20 on 2026-10-17 for
/// RUSTSEC-2026-0258. hyper and tonic offer no setting for the budget
/// itself, only for the window it is derived from.
///
/// Blit's streams are made of small frames — a file header, a manifest
/// entry, one `find` or `du` row — so with the libraries' default
/// connection windows (5 MiB on a client, 1 MiB on a server) any receiver
/// slower than its sender met that limit:
///
/// - a push of 200,000 empty files to a daemon on the same machine failed
///   after 43 ms with 1,159 files written ("transfer transport peer
///   closed");
/// - `blit find` and `blit du -a` into a reader that paused for two
///   seconds, as a pager does, ended with "h2 protocol error: error
///   reading a body from connection" and part of the listing.
///
/// With the window at its maximum the budget is 1 GiB — more than every
/// stream a connection may carry at once can use with its whole window
/// full of the smallest frames a gRPC message makes
/// (`the_small_frame_budget_covers_every_stream_a_connection_carries`), so
/// flow control stops each sender before the budget is spent.
///
/// cr-ecm6-5: the connection window used to be what bounded the payload a
/// connection held unread. At its maximum it bounds nothing, so the bound
/// is stated instead: [`HTTP2_MAX_CONCURRENT_STREAMS`] bodies at a time,
/// each holding at most its own stream window — 8 MiB on a server, 16 MiB
/// on a client, per connection.
///
/// cr-ecm8-4: and it is a bound on BODIES NOT YET READ, which a limit on
/// streams does not give by itself — a stream that has ended gives up its
/// place while its body can still be held, unread. On a client the bound
/// is therefore enforced where responses are handed out
/// ([`crate::client::BoundedResponses`]): a place is held until a
/// response's body is read to its end or dropped. On a server a request's
/// body belongs to the call that is answering it and goes when that call
/// ends, with its stream.
pub const HTTP2_CONNECTION_WINDOW: u32 = (1 << 31) - 1;

/// The most streams one connection carries at once (cr-ecm6-5). A server
/// tells its peer so, and a request beyond it waits its turn on the
/// client — it is not refused. tonic's own default is no limit at all.
///
/// It is the other half of the window policy: with the connection window
/// at its maximum, this is the number that bounds the payload one
/// connection can hold unread (that many stream windows), and the number
/// the small-frame budget is proved against. On a client it is also the
/// most responses that may be unread at once, ended or not
/// ([`crate::client::BoundedResponses`], cr-ecm8-4). Blit opens one or two
/// streams on a connection; a front end that multiplexes more than eight
/// long-lived streams on one channel, or keeps more than eight responses
/// unread, must open another.
pub const HTTP2_MAX_CONCURRENT_STREAMS: u32 = 8;

/// The per-stream window a Blit client advertises: hyper's client
/// default, stated so the rule on [`HTTP2_CONNECTION_WINDOW`] can be
/// checked against it.
pub const HTTP2_CLIENT_STREAM_WINDOW: u32 = 2 * 1024 * 1024;

/// The per-stream window a Blit server advertises: hyper's server
/// default, stated for the same reason.
pub const HTTP2_SERVER_STREAM_WINDOW: u32 = 1024 * 1024;

/// The `Server::builder()` every Blit gRPC server starts from — the
/// production daemon and in-process test fakes alike — so the
/// keepalive and window policies above are applied in exactly one place.
pub fn production_server_builder() -> Server {
    Server::builder()
        .http2_keepalive_interval(Some(HTTP2_KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(HTTP2_KEEPALIVE_TIMEOUT))
        .initial_stream_window_size(Some(HTTP2_SERVER_STREAM_WINDOW))
        .initial_connection_window_size(Some(HTTP2_CONNECTION_WINDOW))
        .max_concurrent_streams(Some(HTTP2_MAX_CONCURRENT_STREAMS))
}

/// grpc-carrier-no-stall-limit: `service` as every Blit gRPC server
/// serves it — the daemon and every in-process test server alike, added
/// to [`production_server_builder`] as `watched(BlitServer::new(..))`.
/// Each `Transfer` request carries in its extensions an
/// [`InboundProgress`] told of every DATA frame of its body as it
/// arrives: the in-stream carrier's byte-level clock at the server end,
/// which the handler hands to the session's transport.
pub fn watched<S>(service: S) -> Watched<S> {
    Watched(service)
}

/// See [`watched`].
#[derive(Clone, Debug)]
pub struct Watched<S>(S);

impl<S: NamedService> NamedService for Watched<S> {
    const NAME: &'static str = S::NAME;
}

impl<S> Service<http::Request<Body>> for Watched<S>
where
    S: Service<http::Request<Body>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        if request.uri().path() == TRANSFER_PATH {
            let progress = InboundProgress::new();
            request.extensions_mut().insert(progress.clone());
            request = request.map(|body| Body::new(Noted { body, progress }));
        }
        self.0.call(request)
    }
}

/// A request body whose DATA frames tell its call's clock as they arrive.
struct Noted {
    body: Body,
    progress: InboundProgress,
}

impl http_body::Body for Noted {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled {
            if frame.data_ref().is_some_and(|data| !data.is_empty()) {
                self.progress.note();
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the owner-decided keepalive values (audit-1, 2026-05-23):
    /// interval 30s / timeout 20s. Changing them is an owner call,
    /// not a refactor side effect.
    #[test]
    fn keepalive_values_match_owner_decision() {
        assert_eq!(HTTP2_KEEPALIVE_INTERVAL, Duration::from_secs(30));
        assert_eq!(HTTP2_KEEPALIVE_TIMEOUT, Duration::from_secs(20));
    }

    /// h2-small-frames, cr-ecm6-5: the budget h2 derives from the
    /// connection window (half of it) covers every stream a connection
    /// may carry at once, each with its whole window full of the smallest
    /// frames a gRPC message makes. A DATA frame of `p` bytes (under 256)
    /// uses `256 - p` of the budget and `p` of its stream's window; a gRPC
    /// message is never under 5 bytes (its length prefix), so a window `W`
    /// costs at most `W / 5 * 251`, and flow control then stops the
    /// sender. Smaller frames come only where a window runs out mid
    /// message, once per refill — or from a peer sending them on purpose,
    /// which the library's limit exists to cut off.
    ///
    /// And the payload a connection can hold unread is what the policy
    /// says it is: streams times a stream window.
    #[test]
    fn the_small_frame_budget_covers_every_stream_a_connection_carries() {
        const SMALLEST_FRAME: u64 = 5;
        let budget = u64::from(HTTP2_CONNECTION_WINDOW) / 2;
        let streams = u64::from(HTTP2_MAX_CONCURRENT_STREAMS);
        for window in [HTTP2_CLIENT_STREAM_WINDOW, HTTP2_SERVER_STREAM_WINDOW] {
            let cost = streams * (u64::from(window) / SMALLEST_FRAME) * (256 - SMALLEST_FRAME);
            assert!(
                cost <= budget,
                "{streams} streams of window {window} can use {cost} of a budget of {budget}"
            );
        }
        // One more stream on a client connection would not be covered: the
        // limit is what the proof rests on, not slack.
        let one_more = (streams * 2)
            * (u64::from(HTTP2_CLIENT_STREAM_WINDOW) / SMALLEST_FRAME)
            * (256 - SMALLEST_FRAME);
        assert!(one_more > budget, "twice the streams are not covered");

        // The stated bound on unread payload, per connection.
        assert_eq!(streams * u64::from(HTTP2_SERVER_STREAM_WINDOW), 8 << 20);
        assert_eq!(streams * u64::from(HTTP2_CLIENT_STREAM_WINDOW), 16 << 20);
        // The largest window HTTP/2 has, and the stream windows as hyper
        // has them by default: the policy changes only the connection's.
        assert_eq!(HTTP2_CONNECTION_WINDOW, i32::MAX as u32);
        assert_eq!(HTTP2_CLIENT_STREAM_WINDOW, 2 << 20);
        assert_eq!(HTTP2_SERVER_STREAM_WINDOW, 1 << 20);
        assert_eq!(HTTP2_MAX_CONCURRENT_STREAMS, 8);
    }
}
