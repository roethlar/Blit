//! data-plane-binds-all-addresses, against the real daemon binary: the
//! harness starts it with `--bind 127.0.0.1`, and every session it serves
//! opens its data plane on the loopback only. While a session waits for its
//! data connections, its data-plane port refuses connections on this
//! machine's other addresses and accepts them on the loopback — in both
//! socket layouts (a push, where the daemon accepts and receives, and a
//! pull, where it accepts and sends).
//!
//! The session is opened by hand with the frames a client sends, so the
//! test can read the granted port and hold the session at that point; the
//! in-process daemon suite (`blit-daemon`, `transfer_session_e2e`) covers
//! the other bind cases.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use blit_core::generated::blit_client::BlitClient;
use blit_core::generated::transfer_frame::Frame;
use blit_core::generated::{
    ComparisonMode, SessionHello, SessionOpen, TransferFrame, TransferRole,
};

mod common;
use common::{run_with_timeout, TestContext};

/// An IPv4 address of this machine that is not a loopback: the one the
/// system would send from toward TEST-NET-1 (RFC 5737). A UDP connect sends
/// nothing.
fn non_loopback_v4() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// A session held open after the daemon's `SessionAccept`; dropping it
/// hangs the session up.
struct HeldSession {
    data_port: u16,
    _client: BlitClient<tonic::transport::Channel>,
    _tx: tokio::sync::mpsc::Sender<TransferFrame>,
    _inbound: tonic::Streaming<TransferFrame>,
}

async fn hold_session_open(control_port: u16, initiator_role: TransferRole) -> HeldSession {
    let mut client = BlitClient::connect(format!("http://127.0.0.1:{control_port}"))
        .await
        .expect("connect the daemon's control port");
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    for frame in [
        Frame::Hello(SessionHello {
            build_id: blit_core::transfer_session::session_build_id().into(),
            contract_version: blit_core::transfer_session::CONTRACT_VERSION,
        }),
        Frame::Open(Box::new(SessionOpen {
            initiator_role: initiator_role as i32,
            module: "test".into(),
            compare_mode: ComparisonMode::SizeMtime as i32,
            ..Default::default()
        })),
    ] {
        tx.send(TransferFrame { frame: Some(frame) })
            .await
            .expect("queue an opening frame");
    }
    let mut inbound = client
        .transfer(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("the daemon opens the session")
        .into_inner();
    loop {
        let frame = inbound
            .message()
            .await
            .expect("the session answers")
            .expect("the session stays open until it accepts");
        match frame.frame {
            Some(Frame::Hello(_)) => continue,
            Some(Frame::Accept(accept)) => {
                let grant = accept
                    .data_plane
                    .expect("the daemon grants a TCP data plane");
                return HeldSession {
                    data_port: u16::try_from(grant.tcp_port).expect("a TCP port"),
                    _client: client,
                    _tx: tx,
                    _inbound: inbound,
                };
            }
            other => panic!("expected the daemon's SessionAccept, got {other:?}"),
        }
    }
}

#[test]
fn a_daemon_bound_to_loopback_opens_each_data_plane_on_loopback_only() {
    let Some(lan) = non_loopback_v4() else {
        eprintln!(
            "SKIPPED: this machine has no non-loopback IPv4 address with a route out, \
             so no address other than the loopback can be tried"
        );
        return;
    };
    let mut ctx = TestContext::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let control_port = ctx.daemon_port;
    runtime.block_on(async {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let held = hold_session_open(control_port, initiator_role).await;
            let port = held.data_port;
            let elsewhere = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::TcpStream::connect((lan, port)),
            )
            .await;
            match elsewhere {
                Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Ok(Err(err)) => panic!("{initiator_role:?}: connecting {lan}:{port}: {err}"),
                Ok(Ok(_)) => panic!(
                    "{initiator_role:?} initiator: a daemon bound to 127.0.0.1 accepted a \
                     data-plane connection on {lan}:{port}"
                ),
                Err(_) => {} // never answered: not accepted either
            }
            tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap_or_else(|err| {
                    panic!("{initiator_role:?}: the data plane must accept on the loopback: {err}")
                });
            drop(held);
        }
    });
    ctx.daemon.terminate();
}

/// cr-r47-5, with the real binaries: a client that reached its daemon by a
/// name dials each data-plane socket at the address its control connection
/// is connected to — the harness's daemon listens on 127.0.0.1 alone, and
/// the client names it `localhost` — never at the name, looked up again,
/// which may give another address of the same daemon where no data plane
/// listens. Read from the client's data-plane trace, a push and a pull.
/// Skipped, loudly, where `localhost` does not name 127.0.0.1.
#[test]
fn a_transfer_dials_its_data_plane_where_its_control_connection_is_connected() {
    use std::net::ToSocketAddrs;
    let names_it = ("localhost", 9)
        .to_socket_addrs()
        .map(|mut found| found.any(|addr| addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)))
        .unwrap_or(false);
    if !names_it {
        eprintln!("SKIPPED: `localhost` does not name 127.0.0.1 here");
        return;
    }
    let mut ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.txt"), b"alpha").unwrap();
    std::fs::write(src.join("sub/b.txt"), b"beta beta").unwrap();
    let remote = format!("localhost:{}:/test/in/", ctx.daemon_port);
    let back = ctx.workspace.join("back");
    for (what, from, to) in [
        ("push", format!("{}/", src.display()), remote.clone()),
        ("pull", remote.clone(), format!("{}/", back.display())),
    ] {
        let mut cmd = std::process::Command::new(&ctx.cli_bin);
        cmd.arg("--config-dir")
            .arg(&ctx.config_dir)
            .args(["copy", "--retries", "0", "--trace-data-plane"])
            .arg(&from)
            .arg(&to);
        let output = run_with_timeout(cmd, Duration::from_secs(60));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{what}: {output:?}");
        let dials: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("[data-plane-client] connecting to "))
            .collect();
        assert!(
            !dials.is_empty(),
            "{what}: the data plane is dialed:\n{stderr}"
        );
        for dial in dials {
            assert!(
                dial.starts_with("[data-plane-client] connecting to 127.0.0.1:"),
                "{what}: dialed at the address the control connection reached, not the \
                 name: {dial}"
            );
        }
    }
    assert_eq!(std::fs::read(back.join("sub/b.txt")).unwrap(), b"beta beta");
    ctx.daemon.terminate();
}
