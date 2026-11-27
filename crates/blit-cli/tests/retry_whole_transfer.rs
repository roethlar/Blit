//! retry-not-on-refused: `--retry N` runs the whole transfer again after
//! a transient failure — a connection refused or reset among them — and
//! never after a refusal the daemon meant.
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
    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.args(["copy", "--retry", "2", "--wait", "0", "--retries", "0"]);
    cmd.arg(format!("{}/", src.display())).arg(dst);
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
