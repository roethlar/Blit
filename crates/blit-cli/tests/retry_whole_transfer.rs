//! retry-not-on-refused: `--retry N` runs the whole transfer again after
//! a transient failure — a connection refused or reset among them — and
//! never after a refusal the daemon meant. cr-r49-5: daemon to daemon as
//! well, where the failure is the destination daemon's and crosses to the
//! command as a field of its error.
//!
//! Attempts are counted by structured signals, never by the clock or by
//! the words of a message: the diagnostics counter file records each
//! rerun (`transfer_retry <n>`), and a listener that resets every
//! connection counts the connections it was offered.

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

mod common;
use common::{cli_command, pick_unused_port, run_with_timeout, TestContext};

fn reruns(counters: &Path) -> Vec<u64> {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == "transfer_retry")
                .then(|| value.parse().ok())
                .flatten()
        })
        .collect()
}

/// `blit copy --retry 2 --wait 0 <src> <dst>`, with the counter file.
fn copy_retrying(src: &Path, dst: &str, counters: &Path) -> Output {
    copy_retrying_from(&format!("{}/", src.display()), dst, counters)
}

/// [`copy_retrying`] from a source written as an operand — a daemon's.
fn copy_retrying_from(src: &str, dst: &str, counters: &Path) -> Output {
    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.args(["copy", "--retry", "2", "--wait", "0", "--retries", "0"]);
    cmd.arg(src).arg(dst);
    run_with_timeout(cmd, Duration::from_secs(120))
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn source(root: &Path) -> std::path::PathBuf {
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a"), b"a").unwrap();
    src
}

/// Nothing listens: each connection is refused, and the transfer is run
/// again as many times as asked. It failed at once, its refusal carried
/// as words alone.
#[test]
fn a_refused_connection_is_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let src = source(work.path());
    let counters = work.path().join("counters");
    let port = pick_unused_port();
    let output = copy_retrying(&src, &format!("127.0.0.1:{port}:/test/x/"), &counters);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), [1, 2], "{}", said(&output));
}

/// A listener that resets every connection it accepts, on the port it
/// returns, counting the connections it was offered.
#[cfg(unix)]
fn resetting_listener() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&accepted);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counted.fetch_add(1, Ordering::SeqCst);
            // Read what the client sent first, so the close is a reset of
            // a connection in use, then close with SO_LINGER 0: RST.
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .ok();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            reset(&stream);
        }
    });
    (port, accepted)
}

/// A listener that resets every connection it accepts: the transfer runs
/// three times — the first run and two more — each offered a connection.
#[cfg(unix)]
#[test]
fn a_reset_connection_is_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let src = source(work.path());
    let counters = work.path().join("counters");
    let (port, accepted) = resetting_listener();
    let output = copy_retrying(&src, &format!("127.0.0.1:{port}:/test/x/"), &counters);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), [1, 2], "{}", said(&output));
    // Each run is offered at least one connection (a run may open more).
    let offered = accepted.load(std::sync::atomic::Ordering::SeqCst);
    assert!(offered >= 3, "{offered} connections\n{}", said(&output));
}

/// d2d-cli-connection-kind-lost: daemon to daemon, the DESTINATION daemon
/// resets every connection the command opens to it — the command's own
/// connection, not the destination's to the source. The transfer is run
/// again as many times as asked, as a reset of a direct route's is. It
/// ended at once, "delegated remote-to-remote transfer failed: operation
/// was canceled", the status's kind dropped for its words. (A `--detach`ed
/// run is not: an open question — see `run_delegated_pull_until_started`.)
#[cfg(unix)]
#[test]
fn a_destination_daemon_that_resets_is_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let counters = work.path().join("counters");
    let source = TestContext::new();
    fs::write(source.module_dir.join("a"), b"a").unwrap();
    let (port, accepted) = resetting_listener();
    let output = copy_retrying_from(
        &format!("127.0.0.1:{}:/test/", source.daemon_port),
        &format!("127.0.0.1:{port}:/test/x/"),
        &counters,
    );
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), [1, 2], "{}", said(&output));
    let offered = accepted.load(std::sync::atomic::Ordering::SeqCst);
    assert!(offered >= 3, "{offered} connections\n{}", said(&output));
}

/// d2d-cli-connection-kind-lost: daemon to daemon, the command's own
/// connection to the destination daemon is reset in mid-transfer, after
/// the destination's first message reached it ("delegation stream lost").
/// The transfer is run again, through a relay that is whole again, and
/// lands. It ended at once, exit 1.
#[cfg(unix)]
#[test]
fn a_delegation_stream_lost_in_mid_transfer_is_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let counters = work.path().join("counters");
    let source = TestContext::new();
    for i in 0..5 {
        fs::write(
            source.module_dir.join(format!("f{i}.txt")),
            format!("small {i}"),
        )
        .unwrap();
    }
    let dst = TestContext::builder().delegation(true).build();
    let relay = FrameCuttingRelay::to(dst.daemon_port);
    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(&counters);
    cmd.args(["copy", "--retry", "1", "--wait", "1", "--retries", "0"]);
    cmd.arg(format!("127.0.0.1:{}:/test/", source.daemon_port))
        .arg(format!("127.0.0.1:{}:/test/x/", relay.port));
    let output = run_with_timeout(cmd, Duration::from_secs(120));
    assert_eq!(relay.cuts(), 1, "the relay cut once\n{}", said(&output));
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        reruns(&counters),
        [1],
        "the cut must have made the run try again\n{}",
        said(&output)
    );
    for i in 0..5 {
        assert_eq!(
            fs::read_to_string(dst.module_dir.join(format!("x/f{i}.txt"))).unwrap(),
            format!("small {i}")
        );
    }
}

#[cfg(unix)]
fn reset(stream: &std::net::TcpStream) {
    use std::os::unix::io::AsRawFd;
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: a valid socket descriptor and a correctly sized option value.
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            std::ptr::addr_of!(linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
}

/// What the daemon refuses on purpose is not tried again: a module it
/// does not have, a module it serves read-only.
#[test]
fn a_refusal_the_daemon_meant_is_not_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let src = source(work.path());

    let ctx = TestContext::new();
    let counters = work.path().join("unknown-module");
    let output = copy_retrying(
        &src,
        &format!("127.0.0.1:{}:/nosuch/x/", ctx.daemon_port),
        &counters,
    );
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), Vec::<u64>::new(), "{}", said(&output));

    let read_only = TestContext::new_read_only();
    let counters = work.path().join("read-only");
    let output = copy_retrying(
        &src,
        &format!("127.0.0.1:{}:/test/x/", read_only.daemon_port),
        &counters,
    );
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), Vec::<u64>::new(), "{}", said(&output));
}

/// cr-r49-5: daemon to daemon, the destination daemon cannot reach the
/// source — nothing listens there, and its connection is refused. The
/// destination says so as a field, and the transfer is run again as many
/// times as asked, as a refused connection of the command's own is. It
/// failed at once: the refusal crossed as words alone.
#[test]
fn a_source_the_destination_daemon_cannot_reach_is_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let counters = work.path().join("counters");
    let dst = TestContext::builder().delegation(true).build();
    let port = pick_unused_port();
    let output = copy_retrying_from(
        &format!("127.0.0.1:{port}:/test/"),
        &format!("127.0.0.1:{}:/test/x/", dst.daemon_port),
        &counters,
    );
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), [1, 2], "{}", said(&output));
}

/// cr-r49-5: daemon to daemon, what a daemon refuses on purpose is not
/// tried again — at the destination: a module it does not have, a module
/// it serves read-only, a source it does not allow, delegation it does not
/// do; at the source: a module it does not have. (A source of another
/// contract, and a source whose own gate refuses, are guarded in
/// `remote_remote.rs`, beside the daemons that answer so.)
#[test]
fn a_refusal_a_daemon_meant_daemon_to_daemon_is_not_tried_again() {
    let work = tempfile::tempdir().unwrap();
    let source = TestContext::new();
    fs::write(source.module_dir.join("a"), b"a").unwrap();
    let from = format!("127.0.0.1:{}:/test/", source.daemon_port);
    let delegating = TestContext::builder().delegation(true).build();
    let read_only = TestContext::builder()
        .delegation(true)
        .read_only(true)
        .build();
    let not_delegating = TestContext::new();
    let cases = [
        (
            "unknown destination module",
            from.clone(),
            format!("127.0.0.1:{}:/nosuch/x/", delegating.daemon_port),
        ),
        (
            "read-only destination",
            from.clone(),
            format!("127.0.0.1:{}:/test/x/", read_only.daemon_port),
        ),
        (
            // The destination allows 127.0.0.1 alone; 127.0.0.2 is a
            // loopback address, which only an address entry allows.
            "a source the destination does not allow",
            format!("127.0.0.2:{}:/test/", source.daemon_port),
            format!("127.0.0.1:{}:/test/x/", delegating.daemon_port),
        ),
        (
            "a destination that does not delegate",
            from.clone(),
            format!("127.0.0.1:{}:/test/x/", not_delegating.daemon_port),
        ),
        (
            "unknown source module",
            format!("127.0.0.1:{}:/nosuch/", source.daemon_port),
            format!("127.0.0.1:{}:/test/x/", delegating.daemon_port),
        ),
    ];
    for (case, src, dst) in cases {
        let counters = work.path().join(case.replace(' ', "-"));
        let output = copy_retrying_from(&src, &dst, &counters);
        assert_eq!(output.status.code(), Some(1), "{case}\n{}", said(&output));
        assert_eq!(
            reruns(&counters),
            Vec::<u64>::new(),
            "{case}\n{}",
            said(&output)
        );
    }
    // And a source that is there is copied from: the refusals above are
    // the daemons', not the route's.
    let counters = work.path().join("copied");
    let output = copy_retrying_from(
        &from,
        &format!("127.0.0.1:{}:/test/x/", delegating.daemon_port),
        &counters,
    );
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(fs::read(delegating.module_dir.join("x/a")).unwrap(), b"a");
}

/// A relay between the CLI and a daemon that forwards every byte, slowly,
/// until it is told to cut: then it resets every connection it is relaying
/// (an RST, as a dropped network or a daemon killed leaves; a plain close
/// in the middle of a message is not tried again today, a fault of its
/// own) and forwards every later one at full speed. A pull through it is cut off part-way, and the
/// next attempt meets a daemon that is there again.
#[cfg(unix)]
struct CuttingRelay {
    port: u16,
    cut: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The CLI's end of every connection opened before the cut.
    doomed: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
}

#[cfg(unix)]
impl CuttingRelay {
    fn to(upstream: u16) -> Self {
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cut = Arc::new(AtomicBool::new(false));
        let doomed: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let (cut_seen, doomed_kept) = (Arc::clone(&cut), Arc::clone(&doomed));
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { continue };
                let Ok(daemon) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    continue;
                };
                // Short read timeouts, so each pump sees the cut at once.
                for end in [&client, &daemon] {
                    end.set_read_timeout(Some(Duration::from_millis(20)))
                        .unwrap();
                }
                let before_cut = !cut_seen.load(Ordering::SeqCst);
                if before_cut {
                    doomed_kept
                        .lock()
                        .unwrap()
                        .push(client.try_clone().unwrap());
                }
                let doom = before_cut.then(|| Arc::clone(&cut_seen));
                Self::pump(
                    client.try_clone().unwrap(),
                    daemon.try_clone().unwrap(),
                    doom.clone(),
                    false,
                );
                Self::pump(daemon, client, doom, true);
            }
        });
        Self { port, cut, doomed }
    }

    /// Copy `from` into `to` until either ends. A connection opened before
    /// the cut (`doom`) stops at the cut without a word to either end, and
    /// until then the daemon's bytes (`slow`) pause after every read.
    fn pump(
        mut from: std::net::TcpStream,
        mut to: std::net::TcpStream,
        doom: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        slow: bool,
    ) {
        use std::io::{ErrorKind, Read, Write};
        use std::sync::atomic::Ordering;
        std::thread::spawn(move || {
            let cut = || doom.as_ref().is_some_and(|cut| cut.load(Ordering::SeqCst));
            let mut buf = [0u8; 16 * 1024];
            loop {
                if cut() {
                    // Dropped, never shut: the reset is the last word.
                    return;
                }
                let read = match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                        continue
                    }
                    Err(_) => break,
                };
                if cut() || to.write_all(&buf[..read]).is_err() {
                    return;
                }
                if slow && doom.is_some() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
    }

    /// Reset every connection opened so far: the CLI's end of each closes
    /// with no lingering, which is an RST.
    fn cut(&self) {
        let doomed: Vec<_> = self.doomed.lock().unwrap().drain(..).collect();
        for stream in &doomed {
            reset(stream);
        }
        self.cut.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// retry-pull-lands-deeper: `blit copy --retry 1 H:/m/src ./dst`, with
/// `./dst` not there, cut off after its first attempt has made `./dst`
/// and written into it, and tried again — the second attempt asked the
/// disk again where the source goes, found the directory the first had
/// made, and wrote the whole tree a second time under `./dst/src/`, exit
/// 0. Where the command writes is settled once, before the first
/// attempt: one tree, where the first attempt was going, and the same
/// `starting` line for each attempt.
#[cfg(unix)]
#[test]
fn a_pull_tried_again_after_a_cut_writes_where_its_first_attempt_did() {
    use std::io::Read as _;
    let ctx = TestContext::new();
    let src = ctx.module_dir.join("src");
    fs::create_dir_all(&src).unwrap();
    // One file big enough that the first attempt, slowed by the relay,
    // is still under way when it is cut; and small ones beside it.
    let big: Vec<u8> = (0..4u32 << 20).map(|i| (i % 251) as u8).collect();
    fs::write(src.join("big.bin"), &big).unwrap();
    for i in 0..5 {
        fs::write(src.join(format!("f{i}.txt")), format!("small {i}")).unwrap();
    }
    let relay = CuttingRelay::to(ctx.daemon_port);
    let work = tempfile::tempdir().unwrap();
    let dst = work.path().join("dst");
    let counters = work.path().join("counters");

    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(&counters);
    // `--force-grpc`: every byte through the relay, so the cut lands
    // inside the transfer.
    cmd.args([
        "copy",
        "--retry",
        "1",
        "--wait",
        "1",
        "--retries",
        "0",
        "--force-grpc",
    ]);
    cmd.arg(format!("127.0.0.1:{}:/test/src", relay.port))
        .arg(&dst);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    // The first attempt has made the destination and written into it.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !fs::read_dir(&dst).is_ok_and(|mut entries| entries.next().is_some()) {
        assert!(
            std::time::Instant::now() < deadline,
            "the first attempt never wrote into {}",
            dst.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    relay.cut();
    let output = {
        use wait_timeout::ChildExt as _;
        let status = child
            .wait_timeout(Duration::from_secs(120))
            .unwrap()
            .unwrap_or_else(|| {
                let _ = child.kill();
                panic!("the pull did not end");
            });
        Output {
            status,
            stdout: stdout.join().unwrap(),
            stderr: stderr.join().unwrap(),
        }
    };
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        reruns(&counters),
        [1],
        "the cut must have made the run try again\n{}",
        said(&output)
    );
    assert!(
        !dst.join("src").exists(),
        "the second attempt wrote one level deeper\n{}",
        said(&output)
    );
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), big);
    for i in 0..5 {
        assert_eq!(
            fs::read_to_string(dst.join(format!("f{i}.txt"))).unwrap(),
            format!("small {i}")
        );
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let starting: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("starting "))
        .collect();
    assert_eq!(starting.len(), 2, "{}", said(&output));
    assert_eq!(starting[0], starting[1], "{}", said(&output));
}

/// A relay to a daemon that reads what the daemon sends frame by frame —
/// HTTP/2's own framing: a nine-byte header that says how many bytes
/// follow — and cuts the first connection to carry a DATA frame of a
/// stream, the first message of a response: once that frame has reached
/// the command whole, with an RST, as a dropped network or a daemon killed
/// leaves — or, at once, with a plain close ([`Cut`]). Every other
/// connection, and the command's bytes on every
/// connection, it relays as they come. The place of the cut is counted in
/// frames, never in time: it lands inside the transfer every run.
#[cfg(unix)]
struct FrameCuttingRelay {
    port: u16,
    cuts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// How a [`FrameCuttingRelay`] ends the connection it cuts.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Cut {
    /// 300 ms after the message, so the command has read it and is waiting
    /// for the next: an RST.
    ResetWhileReceiving,
    /// As soon as the message is written: a plain close, FIN, no RST. The
    /// message reaches the command whole, and the next frame it SENDS meets
    /// the closed connection.
    CloseAtOnce,
}

#[cfg(unix)]
impl FrameCuttingRelay {
    fn to(upstream: u16) -> Self {
        Self::cutting(upstream, Cut::ResetWhileReceiving)
    }

    fn cutting(upstream: u16, how: Cut) -> Self {
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cuts = Arc::new(AtomicUsize::new(0));
        let fired = Arc::new(AtomicBool::new(false));
        let counted = Arc::clone(&cuts);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { continue };
                let Ok(daemon) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    continue;
                };
                let (fired, counted) = (Arc::clone(&fired), Arc::clone(&counted));
                std::thread::spawn(move || Self::relay(client, daemon, how, &fired, &counted));
            }
        });
        Self { port, cuts }
    }

    /// How many connections it has cut.
    fn cuts(&self) -> usize {
        self.cuts.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn relay(
        client: std::net::TcpStream,
        mut daemon: std::net::TcpStream,
        how: Cut,
        fired: &std::sync::atomic::AtomicBool,
        cuts: &std::sync::atomic::AtomicUsize,
    ) {
        use std::io::{ErrorKind, Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // The command's bytes to the daemon, as they come, until told to
        // stop (a short read timeout, so it sees that at once).
        let stop = Arc::new(AtomicBool::new(false));
        client
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let upward = {
            let (mut from, mut to) = (client.try_clone().unwrap(), daemon.try_clone().unwrap());
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                while !stop.load(Ordering::SeqCst) {
                    match from.read(&mut buf) {
                        Ok(0) => break,
                        Ok(read) => {
                            if to.write_all(&buf[..read]).is_err() {
                                break;
                            }
                        }
                        Err(e)
                            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                        Err(_) => break,
                    }
                }
                let _ = to.shutdown(std::net::Shutdown::Write);
            })
        };
        // The daemon's frames to the command, each whole.
        let mut to = client;
        let mut header = [0u8; 9];
        loop {
            if daemon.read_exact(&mut header).is_err() {
                break;
            }
            let length = (usize::from(header[0]) << 16)
                | (usize::from(header[1]) << 8)
                | usize::from(header[2]);
            let stream =
                u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
            let mut payload = vec![0u8; length];
            if daemon.read_exact(&mut payload).is_err() {
                break;
            }
            // DATA (type 0) of a stream, carrying a message.
            let a_message = header[3] == 0 && stream != 0 && length > 1;
            if a_message && !fired.swap(true, Ordering::SeqCst) {
                let _ = to.write_all(&header);
                let _ = to.write_all(&payload);
                match how {
                    Cut::ResetWhileReceiving => {
                        // The command reads it before the reset, which could
                        // otherwise overtake it.
                        std::thread::sleep(Duration::from_millis(300));
                        stop.store(true, Ordering::SeqCst);
                        let _ = upward.join();
                        // The last descriptor of the command's end, closed
                        // with no lingering: an RST.
                        reset(&to);
                    }
                    Cut::CloseAtOnce => {
                        // Both ways at once: the command's FIN follows the
                        // message on the wire; the daemon's end goes too.
                        let _ = to.shutdown(std::net::Shutdown::Both);
                        let _ = daemon.shutdown(std::net::Shutdown::Both);
                        stop.store(true, Ordering::SeqCst);
                        let _ = upward.join();
                    }
                }
                cuts.fetch_add(1, Ordering::SeqCst);
                return;
            }
            if to.write_all(&header).is_err() || to.write_all(&payload).is_err() {
                break;
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    }
}

/// The three routes on which one end of a session is the command's or a
/// daemon's CLIENT, and sends.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Route {
    /// `blit copy ./src H:/test/x/` — the command sends the files.
    Push,
    /// `blit copy H:/test/ ./dst` — the command asks for them.
    Pull,
    /// `blit copy S:/test/ D:/test/x/` — the destination daemon asks the
    /// source daemon for them.
    DaemonToDaemon,
}

/// What one run through a relay that cuts its first session did.
#[cfg(unix)]
struct CutRun {
    output: Output,
    cuts: usize,
    reruns: Vec<u64>,
    landed: bool,
}

/// `blit copy --retry 1 --wait 0` on `route`, the session's connection to
/// the daemon that answers it going through a [`FrameCuttingRelay`] that
/// closes it as soon as the daemon's first message has reached the
/// command ([`Cut::CloseAtOnce`]), once; and what landed.
#[cfg(unix)]
fn cut_once(route: Route) -> CutRun {
    let how = Cut::CloseAtOnce;
    let work = tempfile::tempdir().unwrap();
    let counters = work.path().join("counters");
    let files: Vec<(String, String)> = (0..5)
        .map(|i| (format!("f{i}.txt"), format!("small {i}")))
        .collect();
    let write = |root: &Path| {
        fs::create_dir_all(root).unwrap();
        for (name, body) in &files {
            fs::write(root.join(name), body).unwrap();
        }
    };
    let landed = |root: &Path| {
        files
            .iter()
            .all(|(name, body)| fs::read_to_string(root.join(name)).ok().as_ref() == Some(body))
    };
    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(&counters);
    cmd.args(["copy", "--retry", "1", "--wait", "0", "--retries", "0"]);
    let (output, cuts, landed) = match route {
        Route::Push => {
            let daemon = TestContext::new();
            let relay = FrameCuttingRelay::cutting(daemon.daemon_port, how);
            let src = work.path().join("src");
            write(&src);
            cmd.arg(format!("{}/", src.display()))
                .arg(format!("127.0.0.1:{}:/test/x/", relay.port));
            let output = run_with_timeout(cmd, Duration::from_secs(120));
            (output, relay.cuts(), landed(&daemon.module_dir.join("x")))
        }
        Route::Pull => {
            let daemon = TestContext::new();
            write(&daemon.module_dir);
            let relay = FrameCuttingRelay::cutting(daemon.daemon_port, how);
            let dst = work.path().join("dst");
            cmd.arg(format!("127.0.0.1:{}:/test/", relay.port))
                .arg(format!("{}/", dst.display()));
            let output = run_with_timeout(cmd, Duration::from_secs(120));
            (output, relay.cuts(), landed(&dst))
        }
        Route::DaemonToDaemon => {
            let source = TestContext::new();
            write(&source.module_dir);
            let relay = FrameCuttingRelay::cutting(source.daemon_port, how);
            let dst = TestContext::builder().delegation(true).build();
            cmd.arg(format!("127.0.0.1:{}:/test/", relay.port))
                .arg(format!("127.0.0.1:{}:/test/x/", dst.daemon_port));
            let output = run_with_timeout(cmd, Duration::from_secs(120));
            (output, relay.cuts(), landed(&dst.module_dir.join("x")))
        }
    };
    CutRun {
        reruns: reruns(&counters),
        output,
        cuts,
        landed,
    }
}

/// [`cut_once`] with the connection closed as soon as the daemon's first
/// message has reached the command: the transfer is run again, once, and
/// lands.
#[cfg(unix)]
fn closed_at_once_is_tried_again(route: Route) {
    let run = cut_once(route);
    let said = said(&run.output);
    assert_eq!(run.cuts, 1, "{route:?}: the relay cut once\n{said}");
    assert_eq!(run.output.status.code(), Some(0), "{route:?}\n{said}");
    assert_eq!(
        run.reruns,
        [1],
        "{route:?}: the close must have made the run try again\n{said}"
    );
    assert!(run.landed, "{route:?}: the files landed\n{said}");
}

/// send-side-close-no-kind: a push whose connection is closed — a plain
/// close, FIN — as soon as the daemon's HELLO has reached the command: the
/// command's next frame cannot be sent, and the transfer is run again. It
/// ended at once, exit 1, "transfer transport peer closed": the frame that
/// could not be sent was told of no kind (five runs in five), while the same
/// close met while receiving was tried again.
#[cfg(unix)]
#[test]
fn a_push_closed_as_it_starts_is_tried_again() {
    closed_at_once_is_tried_again(Route::Push);
}

/// send-side-close-no-kind: the same, for a pull (five runs in five).
#[cfg(unix)]
#[test]
fn a_pull_closed_as_it_starts_is_tried_again() {
    closed_at_once_is_tried_again(Route::Pull);
}

/// send-side-close-no-kind: the same, daemon to daemon — the destination
/// daemon's connection to the source closed as its pull starts. Its kind
/// crosses to the command as cr-r49-5's field (four runs in five ended
/// at once; in the fifth the close was met while receiving).
#[cfg(unix)]
#[test]
fn a_daemon_to_daemon_pull_closed_as_it_starts_is_tried_again() {
    closed_at_once_is_tried_again(Route::DaemonToDaemon);
}

/// `cmd`, its standard input given `answer` and then closed — what
/// `printf 'y\n' | blit …` gives it — and its output.
#[cfg(unix)]
fn answered(mut cmd: std::process::Command, answer: &[u8]) -> Output {
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;
    use wait_timeout::ChildExt as _;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    // Written, then closed: there is no second answer to read.
    child.stdin.take().unwrap().write_all(answer).unwrap();
    let status = child
        .wait_timeout(Duration::from_secs(120))
        .unwrap()
        .unwrap_or_else(|| {
            let _ = child.kill();
            panic!("the command did not end");
        });
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// retry-asks-again: `printf 'y\n' | blit mirror --retry 2 …` and the same
/// `move`, to a destination that resets every connection. The question
/// before the deletion is asked once, when the command starts, and its
/// answer serves every attempt: the transfer is tried three times, the
/// question asked once. Each attempt asked it again, so the second read
/// the end of the input and stopped the command — "no answer could be
/// read" — with no third attempt.
#[cfg(unix)]
#[test]
fn the_question_before_a_deletion_is_asked_once_for_every_attempt() {
    for verb in ["mirror", "move"] {
        let work = tempfile::tempdir().unwrap();
        let src = source(work.path());
        let counters = work.path().join("counters");
        let (port, accepted) = resetting_listener();
        let mut cmd = cli_command();
        cmd.arg("--diagnostics-counter-file").arg(&counters);
        cmd.args([verb, "--retry", "2", "--wait", "0"]);
        cmd.arg(format!("{}/", src.display()))
            .arg(format!("127.0.0.1:{port}:/test/x/"));
        let output = answered(cmd, b"y\n");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{verb}\n{}", said(&output));
        assert_eq!(reruns(&counters), [1, 2], "{verb}\n{}", said(&output));
        let offered = accepted.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            offered >= 3,
            "{verb}: {offered} connections\n{}",
            said(&output)
        );
        assert_eq!(
            stderr.matches("Continue? [y/N]").count(),
            1,
            "{verb}: asked once\n{}",
            said(&output)
        );
        assert!(
            !stderr.contains("the question got no answer"),
            "{verb}\n{}",
            said(&output)
        );
        // Nothing landed, so nothing was deleted.
        assert_eq!(fs::read(src.join("a")).unwrap(), b"a", "{verb}");

        // No: nothing is done — no attempt, no connection — exit 0.
        let counters = work.path().join("counters-no");
        let (port, accepted) = resetting_listener();
        let mut cmd = cli_command();
        cmd.arg("--diagnostics-counter-file").arg(&counters);
        cmd.args([verb, "--retry", "2", "--wait", "0"]);
        cmd.arg(format!("{}/", src.display()))
            .arg(format!("127.0.0.1:{port}:/test/x/"));
        let output = answered(cmd, b"n\n");
        assert_eq!(output.status.code(), Some(0), "{verb}\n{}", said(&output));
        assert_eq!(
            reruns(&counters),
            Vec::<u64>::new(),
            "{verb}\n{}",
            said(&output)
        );
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{verb}: nothing was tried\n{}",
            said(&output)
        );
        assert_eq!(fs::read(src.join("a")).unwrap(), b"a", "{verb}");
    }
}
