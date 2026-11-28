//! The retryable-error classifier — single owner of retry policy.
//!
//! w5-2: moved here from `blit_core::transfers::retry` (which still
//! re-exports it) so the policy lives next to the transfer code that
//! produces the errors it classifies, and so in-crate tests can pin
//! chain-preservation behavior (the queued W1.1 work). The dead,
//! contradictory `blit_core::errors` module this replaces classified
//! ConnectionRefused/UnexpectedEof/NotConnected as fatal and
//! Interrupted/WouldBlock as retryable — the exact inversions the
//! contract test below pins against.

use std::io;

/// Decide whether a failed transfer is worth retrying. Conservative: only
/// transient transport-level failures are retryable. A fatal error
/// (path-safety rejection, gate denial, auth, invalid argument — all
/// surfaced as plain `eyre` messages with no transient I/O source) is
/// NOT retried, so we never loop forever on a deterministic failure.
///
/// Retryable = the error chain contains a `std::io::Error` whose kind is
/// a transient transport condition, which is exactly what a mid-transfer
/// network drop or the audit-1c `StallGuard` timeout surfaces.
///
/// The unified session reports its failures as `SessionFault` values
/// that REPLACE the original chain (the fault is what crosses the wire
/// and the driver boundary), so the fault carries the underlying
/// `io::ErrorKind` in `SessionFault::io_kind` and classifies here by
/// the same kind set (review otp-10a F5) — a mid-transfer socket reset
/// stays retryable under `--retry` on the session paths.
pub fn is_retryable(err: &eyre::Report) -> bool {
    err.chain()
        .any(|cause| kind_of(cause).is_some_and(is_retryable_io_kind))
}

/// The I/O kind one link of an error chain carries as a fact, read from
/// its type and never from its words:
///
/// - an `io::Error`'s own kind;
/// - the kind a [`SessionFault`] captured — directly, or inside the
///   refusal of a session's opening (retry-not-on-refused: that refusal
///   held the fault out of the chain, and a reset at the opening was never
///   retried);
/// - the kind a frame that could not be sent carries ([`PeerClosed`]): the
///   one beneath the status that ended its call;
/// - what the HTTP/2 client says in its own types: a connection given up
///   because its keep-alive went unanswered is a timeout; a request cancelled
///   because its connection closed, or the connection closed, is an
///   aborted connection; a message the connection ended before it was
///   whole is an early end; a stream over a broken connection carries the
///   connection's I/O error; a connection the peer sent away is aborted;
///   a stream the peer refused before it began is a refused connection.
///
/// [`SessionFault`]: crate::transfer_session::SessionFault
/// [`PeerClosed`]: crate::transfer_session::transport::PeerClosed
fn kind_of(cause: &(dyn std::error::Error + 'static)) -> Option<io::ErrorKind> {
    if let Some(io_err) = cause.downcast_ref::<io::Error>() {
        return Some(io_err.kind());
    }
    if let Some(fault) = cause.downcast_ref::<crate::transfer_session::SessionFault>() {
        return fault.io_kind;
    }
    if let Some(refusal) =
        cause.downcast_ref::<crate::remote::transfer::session_client::TransferOpenRefusal>()
    {
        return refusal.0.io_kind;
    }
    // cr-r49-5: a delegated transfer's failure carries the kind of the
    // transport failure its destination daemon met, as that daemon sent it
    // (`DelegatedPullError.transport_failure`).
    if let Some(failure) = cause.downcast_ref::<crate::remote::transfer::TransferLifecycleFailure>()
    {
        return failure.io_kind();
    }
    // send-side-close-no-kind: a frame that could not be sent carries the
    // kind of the status that ended its call, as the inbound said it.
    if let Some(closed) = cause.downcast_ref::<crate::transfer_session::transport::PeerClosed>() {
        return closed.io_kind();
    }
    if let Some(http) = cause.downcast_ref::<hyper::Error>() {
        // grpc-carrier-no-stall-limit: a connection the HTTP/2 client gave
        // up because its keep-alive went unanswered — the peer, or the
        // link, gone silent — is a timeout, as the stall limit's is.
        if http.is_timeout() {
            return Some(io::ErrorKind::TimedOut);
        }
        if http.is_canceled() || http.is_closed() {
            return Some(io::ErrorKind::ConnectionAborted);
        }
        if http.is_incomplete_message() {
            return Some(io::ErrorKind::UnexpectedEof);
        }
    }
    if let Some(stream) = cause.downcast_ref::<h2::Error>() {
        if let Some(io_err) = stream.get_io() {
            return Some(io_err.kind());
        }
        if stream.is_go_away() {
            return Some(io::ErrorKind::ConnectionAborted);
        }
        if stream.reason() == Some(h2::Reason::REFUSED_STREAM) {
            return Some(io::ErrorKind::ConnectionRefused);
        }
    }
    None
}

/// retry-not-on-refused: the first I/O kind in `error`'s chain of sources
/// ([`kind_of`] for each link) — what a transport's error (a gRPC status,
/// a connection's) says of the I/O beneath it, as a fact. A caller that
/// must replace the error with its own keeps this, never its words.
pub fn io_kind_in(error: &(dyn std::error::Error + 'static)) -> Option<io::ErrorKind> {
    let mut next = Some(error);
    while let Some(cause) = next {
        if let Some(kind) = kind_of(cause) {
            return Some(kind);
        }
        next = cause.source();
    }
    None
}

/// The transient-transport kind set. Public so callers (and the W1.1
/// chain-preservation tests) can classify a bare kind without
/// constructing a Report.
///
/// retry-not-on-refused: a host or network that cannot be reached is a
/// network failure as a dropped connection is — a route that comes back,
/// a link that is up again.
pub fn is_retryable_io_kind(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
    )
}

/// cr-r49-5: `kind` as the wire carries it (`TransportFailureKind`) — every
/// kind [`is_retryable_io_kind`] takes has its value, and every other kind
/// is `Unspecified`: a failure a whole transfer is not run again for. What a
/// daemon that met the failure sends to the one that decides.
pub fn transport_failure_kind(kind: io::ErrorKind) -> crate::generated::TransportFailureKind {
    use crate::generated::TransportFailureKind as Wire;
    match kind {
        io::ErrorKind::TimedOut => Wire::TimedOut,
        io::ErrorKind::ConnectionReset => Wire::ConnectionReset,
        io::ErrorKind::ConnectionAborted => Wire::ConnectionAborted,
        io::ErrorKind::ConnectionRefused => Wire::ConnectionRefused,
        io::ErrorKind::BrokenPipe => Wire::BrokenPipe,
        io::ErrorKind::UnexpectedEof => Wire::UnexpectedEof,
        io::ErrorKind::NotConnected => Wire::NotConnected,
        io::ErrorKind::HostUnreachable => Wire::HostUnreachable,
        io::ErrorKind::NetworkUnreachable => Wire::NetworkUnreachable,
        io::ErrorKind::NetworkDown => Wire::NetworkDown,
        _ => Wire::Unspecified,
    }
}

/// cr-r49-5: the I/O kind a `TransportFailureKind` on the wire names —
/// `None` for `Unspecified`, and for a value this build does not know.
pub fn io_kind_of_transport_failure(wire: i32) -> Option<io::ErrorKind> {
    use crate::generated::TransportFailureKind as Wire;
    match Wire::try_from(wire).ok()? {
        Wire::Unspecified => None,
        Wire::TimedOut => Some(io::ErrorKind::TimedOut),
        Wire::ConnectionReset => Some(io::ErrorKind::ConnectionReset),
        Wire::ConnectionAborted => Some(io::ErrorKind::ConnectionAborted),
        Wire::ConnectionRefused => Some(io::ErrorKind::ConnectionRefused),
        Wire::BrokenPipe => Some(io::ErrorKind::BrokenPipe),
        Wire::UnexpectedEof => Some(io::ErrorKind::UnexpectedEof),
        Wire::NotConnected => Some(io::ErrorKind::NotConnected),
        Wire::HostUnreachable => Some(io::ErrorKind::HostUnreachable),
        Wire::NetworkUnreachable => Some(io::ErrorKind::NetworkUnreachable),
        Wire::NetworkDown => Some(io::ErrorKind::NetworkDown),
    }
}

/// cr-r49-5: the transport failure beneath `report`, as the wire carries
/// it — the first I/O kind its chain holds ([`io_kind_in`]), read from
/// types alone, never from words.
pub fn transport_failure_in(report: &eyre::Report) -> crate::generated::TransportFailureKind {
    report.chain().find_map(io_kind_in).map_or(
        crate::generated::TransportFailureKind::Unspecified,
        transport_failure_kind,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io_err(kind: io::ErrorKind) -> eyre::Report {
        // Wrap in a context layer so the io::Error is a *source* in the
        // chain, mirroring how the transfer code reports it.
        eyre::Report::new(io::Error::new(kind, "boom")).wrap_err("receiving data")
    }

    /// The full retry contract, pinned kind by kind. The deleted
    /// `blit_core::errors` module disagreed on five of these; any
    /// future edit that flips one must consciously break this test.
    #[test]
    fn retryable_kind_contract() {
        let retryable = [
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::NotConnected,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::NetworkDown,
        ];
        for kind in retryable {
            assert!(is_retryable_io_kind(kind), "{kind:?} must be retryable");
            assert!(is_retryable(&io_err(kind)), "{kind:?} via chain");
        }
        // The dead classifier marked Interrupted/WouldBlock retryable
        // and the three connection kinds above fatal — both wrong.
        let fatal = [
            io::ErrorKind::Interrupted,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::NotFound,
            io::ErrorKind::WriteZero,
            io::ErrorKind::AddrInUse,
            io::ErrorKind::InvalidData,
        ];
        for kind in fatal {
            assert!(!is_retryable_io_kind(kind), "{kind:?} must be fatal");
            assert!(!is_retryable(&io_err(kind)), "{kind:?} via chain");
        }
    }

    /// retry-not-on-refused: what a transport says of the I/O beneath it
    /// is read through its chain of sources — a gRPC status over a reset,
    /// the refusal of a session's opening — and never from its words.
    #[test]
    fn the_kind_beneath_a_transport_error_classifies() {
        let reset = || io::Error::new(io::ErrorKind::ConnectionReset, "reset");
        let status = tonic::Status::from_error(Box::new(reset()));
        assert_eq!(io_kind_in(&status), Some(io::ErrorKind::ConnectionReset));
        assert!(is_retryable(
            &eyre::Report::new(status).wrap_err("gRPC transport error")
        ));
        // A stream the peer refused before it began is retried; one it
        // cancelled is not read as anything.
        let refused = h2::Error::from(h2::Reason::REFUSED_STREAM);
        let status = tonic::Status::from_error(Box::new(refused));
        assert_eq!(io_kind_in(&status), Some(io::ErrorKind::ConnectionRefused));
        let cancelled = h2::Error::from(h2::Reason::CANCEL);
        assert_eq!(io_kind_in(&cancelled), None);
        // A status with no I/O beneath it — the daemon's own answer.
        let meant = tonic::Status::not_found("no such module: connection reset");
        assert_eq!(io_kind_in(&meant), None);
        assert!(!is_retryable(&eyre::Report::new(meant)));
        // The refusal of an opening carries its fault's kind.
        let mut fault = crate::transfer_session::SessionFault::refusal(
            crate::generated::session_error::Code::Internal,
            "opening Transfer RPC: operation was canceled",
        );
        fault.io_kind = Some(io::ErrorKind::ConnectionReset);
        let refusal = crate::remote::transfer::session_client::TransferOpenRefusal(fault);
        assert!(is_retryable(
            &eyre::Report::new(refusal).wrap_err("pushing")
        ));
    }

    /// cr-r49-5: every kind a whole transfer is run again for crosses the
    /// wire as itself, and comes back as itself; every other kind, and a
    /// value this build does not know, crosses as none. A kind added to the
    /// retried set without a wire value of its own fails here.
    #[test]
    fn a_retried_kind_crosses_the_wire_as_itself() {
        use crate::generated::TransportFailureKind as Wire;
        let retried = [
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::NotConnected,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::NetworkDown,
        ];
        let mut values = std::collections::HashSet::new();
        for kind in retried {
            assert!(is_retryable_io_kind(kind), "{kind:?}");
            let wire = transport_failure_kind(kind);
            assert_ne!(wire, Wire::Unspecified, "{kind:?} has a wire value");
            assert!(values.insert(wire), "{kind:?} has a value of its own");
            assert_eq!(io_kind_of_transport_failure(wire as i32), Some(kind));
        }
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::NotFound,
            io::ErrorKind::Interrupted,
            io::ErrorKind::Other,
        ] {
            assert_eq!(transport_failure_kind(kind), Wire::Unspecified, "{kind:?}");
        }
        assert_eq!(io_kind_of_transport_failure(Wire::Unspecified as i32), None);
        assert_eq!(io_kind_of_transport_failure(9_999), None);
        // The kind beneath a report, as the wire carries it.
        let reset = eyre::Report::new(io::Error::new(io::ErrorKind::ConnectionReset, "x"))
            .wrap_err("connecting to source");
        assert_eq!(transport_failure_in(&reset), Wire::ConnectionReset);
        assert_eq!(
            transport_failure_in(&eyre::eyre!("no such module: connection reset")),
            Wire::Unspecified
        );
    }

    /// cr-r49-5: a delegated transfer's failure is retried by the kind its
    /// destination daemon sent, and only by it — never by its words.
    #[test]
    fn a_delegated_failure_classifies_by_the_kind_it_carries() {
        use crate::remote::transfer::{TransferLifecycleFailure, TransferLifecycleOutcome};
        let failure = |kind| {
            eyre::Report::new(
                TransferLifecycleFailure::new(
                    TransferLifecycleOutcome::Error,
                    "destination daemon cannot reach source (connection refused)",
                )
                .with_io_kind(kind),
            )
        };
        assert!(is_retryable(&failure(Some(
            io::ErrorKind::ConnectionRefused
        ))));
        assert!(is_retryable(&failure(Some(io::ErrorKind::UnexpectedEof))));
        assert!(!is_retryable(&failure(None)), "its words are not read");
        assert!(!is_retryable(&failure(Some(
            io::ErrorKind::PermissionDenied
        ))));
    }

    #[test]
    fn plain_eyre_messages_are_fatal() {
        assert!(!is_retryable(&eyre::eyre!("path escapes module root")));
    }

    /// Chain-preservation: the io::Error may sit arbitrarily deep in
    /// the context chain and must still classify (the W1.1 class —
    /// a chain-amputating wrapper would break this).
    #[test]
    fn classifies_through_deep_context_chains() {
        let deep = eyre::Report::new(io::Error::new(io::ErrorKind::TimedOut, "boom"))
            .wrap_err("layer 1")
            .wrap_err("layer 2")
            .wrap_err("layer 3");
        assert!(is_retryable(&deep));
    }

    /// review otp-10a F5: a `SessionFault` replaces the original error
    /// chain at the session-driver boundary, so its captured `io_kind`
    /// must classify exactly as the raw io::Error would — retryable
    /// kinds retry, fatal kinds and kind-less faults do not.
    #[test]
    fn session_fault_io_kind_classifies_like_the_raw_error() {
        use crate::generated::session_error::Code;
        use crate::transfer_session::SessionFault;

        let fault = |io_kind: Option<io::ErrorKind>| {
            eyre::Report::new(SessionFault {
                code: Code::DataPlaneFailed,
                message: "dialing session data plane: reset".into(),
                local_build_id: String::new(),
                peer_build_id: String::new(),
                peer_notified: false,
                relative_path: None,
                io_kind,
                so_far: None,
            })
            .wrap_err("pushing to host:/mod/")
        };

        assert!(is_retryable(&fault(Some(io::ErrorKind::ConnectionReset))));
        assert!(is_retryable(&fault(Some(io::ErrorKind::TimedOut))));
        assert!(!is_retryable(&fault(Some(io::ErrorKind::PermissionDenied))));
        assert!(!is_retryable(&fault(None)), "kind-less faults stay fatal");
    }
}
