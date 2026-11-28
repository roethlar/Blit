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

/// A listener that resets every connection it accepts: the transfer runs
/// three times — the first run and two more — each offered a connection.
#[cfg(unix)]
#[test]
fn a_reset_connection_is_tried_again() {
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let work = tempfile::tempdir().unwrap();
    let src = source(work.path());
    let counters = work.path().join("counters");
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
    let output = copy_retrying(&src, &format!("127.0.0.1:{port}:/test/x/"), &counters);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(reruns(&counters), [1, 2], "{}", said(&output));
    // Each run is offered at least one connection (a run may open more).
    let offered = accepted.load(Ordering::SeqCst);
    assert!(offered >= 3, "{offered} connections\n{}", said(&output));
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
