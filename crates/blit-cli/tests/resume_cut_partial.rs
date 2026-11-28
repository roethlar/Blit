//! resume-push-cut-leaves-no-partial: under `--resume`, a write that ends
//! early — the connection reset, the transfer cancelled — leaves what it
//! wrote at the destination, marked unfinished (one byte longer than its
//! source, `cr-win-1`), and the next `--resume` sends only the rest; a
//! write without `--resume` still removes what it made. With the real
//! binaries and a daemon, over the in-stream carrier, through a relay that
//! cuts at a byte count — never at a time — so the cut lands in mid-file
//! every run. The counters (`--diagnostics-counter-file`) say what the
//! next run compared and reused; its summary, what it sent. Unix (the
//! relay's reset).
#![cfg(unix)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Output;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod common;
use common::{run_with_timeout, TestContext};

const MIB: u64 = 1024 * 1024;
/// The file: 24 blocks of the default 1 MiB.
const SIZE: u64 = 24 * MIB;
/// Where the relay cuts: this much of the file has gone by.
const CUT_AT: u64 = 6 * MIB;
/// How fast the relay carries the file before the cut: slow enough that
/// most of it is still to come when the cut lands.
const RATE: u64 = 4_000_000;

fn content() -> Vec<u8> {
    (0..SIZE as usize)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

/// Which way the file's bytes go through the relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// Command to daemon: a push.
    Up,
    /// Daemon to command: a pull.
    Down,
}

/// A relay to a daemon that forwards both ways — the file's way at
/// [`RATE`] — and, once [`CUT_AT`] bytes have gone the file's way, resets
/// every connection it relays (an RST, as a dropped network leaves);
/// every later connection it relays whole, at full speed.
struct CuttingRelay {
    port: u16,
    cut: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl CuttingRelay {
    fn to(upstream: u16, way: Way) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let carried = Arc::new(AtomicU64::new(0));
        let (cut_seen, done_seen) = (Arc::clone(&cut), Arc::clone(&done));
        std::thread::spawn(move || {
            while !done_seen.load(Ordering::SeqCst) {
                let client = match listener.accept() {
                    Ok((client, _)) => client,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                client.set_nonblocking(false).unwrap();
                let Ok(daemon) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    continue;
                };
                // Only a connection made before the cut is cut.
                let doomed = !cut_seen.load(Ordering::SeqCst);
                for (from, to, file_way) in [
                    (
                        client.try_clone().unwrap(),
                        daemon.try_clone().unwrap(),
                        way == Way::Up,
                    ),
                    (daemon, client, way == Way::Down),
                ] {
                    let (cut, done, carried) = (
                        Arc::clone(&cut_seen),
                        Arc::clone(&done_seen),
                        Arc::clone(&carried),
                    );
                    std::thread::spawn(move || {
                        Self::pump(from, to, doomed, file_way, &cut, &done, &carried)
                    });
                }
            }
        });
        Self { port, cut, done }
    }

    fn pump(
        mut from: TcpStream,
        mut to: TcpStream,
        doomed: bool,
        file_way: bool,
        cut: &AtomicBool,
        done: &AtomicBool,
        carried: &AtomicU64,
    ) {
        from.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let slow = doomed && file_way;
        let mut buf = vec![0u8; if slow { 64 * 1024 } else { 256 * 1024 }];
        loop {
            if done.load(Ordering::SeqCst) || (doomed && cut.load(Ordering::SeqCst)) {
                break;
            }
            let read = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => read,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue
                }
                Err(_) => break,
            };
            if doomed && cut.load(Ordering::SeqCst) {
                break;
            }
            if to.write_all(&buf[..read]).is_err() {
                break;
            }
            if slow {
                let total = carried.fetch_add(read as u64, Ordering::SeqCst) + read as u64;
                if total >= CUT_AT {
                    cut.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_secs_f64(read as f64 / RATE as f64));
            }
        }
        if doomed && cut.load(Ordering::SeqCst) {
            // Both ends of this connection, closed with no lingering: an
            // RST each way, the last word.
            reset(&from);
            reset(&to);
            let _ = from.shutdown(std::net::Shutdown::Both);
            let _ = to.shutdown(std::net::Shutdown::Both);
        } else {
            let _ = to.shutdown(std::net::Shutdown::Write);
        }
    }

    fn was_cut(&self) -> bool {
        self.cut.load(Ordering::SeqCst)
    }
}

impl Drop for CuttingRelay {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

fn reset(stream: &TcpStream) {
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

fn counted(counters: &Path, event: &str) -> u64 {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == event).then(|| value.parse::<u64>().ok()).flatten()
        })
        .sum()
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn sent(output: &Output) -> u64 {
    let summary: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", said(output)));
    summary["bytes_transferred"]
        .as_u64()
        .unwrap_or_else(|| panic!("{}", said(output)))
}

/// `blit copy --force-grpc [--resume] <src> <dst>`, with the counter file.
fn copy(ctx: &TestContext, resume: bool, src: &str, dst: &str, counters: &Path) -> Output {
    let mut cmd = ctx.cli();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.args(["copy", "--yes", "--json", "--force-grpc"]);
    if resume {
        cmd.arg("--resume");
    }
    cmd.args([src, dst]);
    run_with_timeout(cmd, Duration::from_secs(120))
}

/// How much of `path` holds data (Linux: up to its first hole), and its
/// length.
fn what_stands(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|meta| meta.len())
}

/// The first run, cut; what it left; the next `--resume` run, uncut.
struct Cut {
    first: Output,
    left: Option<u64>,
    again: Output,
    counters: std::path::PathBuf,
}

fn push_cut(resume: bool) -> (TestContext, Cut, Vec<u8>) {
    let ctx = TestContext::new();
    let data = content();
    let src = ctx.workspace.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("big.bin"), &data).unwrap();
    let relay = CuttingRelay::to(ctx.daemon_port, Way::Up);
    let src_arg = format!("{}/", src.display());
    let first = copy(
        &ctx,
        resume,
        &src_arg,
        &format!("127.0.0.1:{}:/test/dst/", relay.port),
        &ctx.workspace.join("counters-first"),
    );
    assert!(relay.was_cut(), "the relay never cut\n{}", said(&first));
    assert!(
        !first.status.success(),
        "a cut push failed\n{}",
        said(&first)
    );
    let at = ctx.module_dir.join("dst").join("big.bin");
    // The daemon's session ends as its connection does; wait for it to have
    // let go of the file.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut left = what_stands(&at);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        let now = what_stands(&at);
        if now == left {
            break;
        }
        left = now;
    }
    let counters = ctx.workspace.join("counters");
    let again = copy(
        &ctx,
        true,
        &src_arg,
        &format!("127.0.0.1:{}:/test/dst/", ctx.daemon_port),
        &counters,
    );
    assert!(again.status.success(), "{}", said(&again));
    assert_eq!(fs::read(&at).unwrap(), data, "{}", said(&again));
    (
        ctx,
        Cut {
            first,
            left,
            again,
            counters,
        },
        data,
    )
}

fn pull_cut(resume: bool) -> (TestContext, Cut) {
    let ctx = TestContext::new();
    let data = content();
    fs::create_dir_all(ctx.module_dir.join("src")).unwrap();
    fs::write(ctx.module_dir.join("src/big.bin"), &data).unwrap();
    let dest = ctx.workspace.join("dest");
    let relay = CuttingRelay::to(ctx.daemon_port, Way::Down);
    let dest_arg = format!("{}/", dest.display());
    let first = copy(
        &ctx,
        resume,
        &format!("127.0.0.1:{}:/test/src/", relay.port),
        &dest_arg,
        &ctx.workspace.join("counters-first"),
    );
    assert!(relay.was_cut(), "the relay never cut\n{}", said(&first));
    assert!(
        !first.status.success(),
        "a cut pull failed\n{}",
        said(&first)
    );
    let at = dest.join("big.bin");
    let left = what_stands(&at);
    let counters = ctx.workspace.join("counters");
    let again = copy(
        &ctx,
        true,
        &format!("127.0.0.1:{}:/test/src/", ctx.daemon_port),
        &dest_arg,
        &counters,
    );
    assert!(again.status.success(), "{}", said(&again));
    assert_eq!(fs::read(&at).unwrap(), data, "{}", said(&again));
    (
        ctx,
        Cut {
            first,
            left,
            again,
            counters,
        },
    )
}

/// A push under `--resume` whose connection is reset in mid-file leaves
/// the file it was writing at the daemon, one byte longer than its
/// source; the next `--resume` compares what is there, reuses every block
/// the first run landed, and sends only the rest. The daemon's write
/// removed its partial, and the next run sent the whole file again.
#[test]
fn a_resumed_push_cut_in_mid_file_leaves_its_partial_marked_for_the_next_run() {
    let (_ctx, cut, _) = push_cut(true);
    assert_eq!(
        cut.left,
        Some(SIZE + 1),
        "the partial, marked unfinished\n{}",
        said(&cut.first)
    );
    let reused = counted(&cut.counters, "resume_source_reused_blocks");
    assert!(
        reused >= 2,
        "the next run reuses what the first landed ({reused} blocks)\n{}",
        said(&cut.again)
    );
    let sent = sent(&cut.again);
    assert!(
        sent <= SIZE - reused * MIB,
        "only the rest is sent: {sent} of {SIZE}\n{}",
        said(&cut.again)
    );
}

/// The same under `--resume` for a pull: the command's own destination
/// keeps what it wrote, marked, and the next run sends only the rest.
#[test]
fn a_resumed_pull_cut_in_mid_file_leaves_its_partial_marked_for_the_next_run() {
    let (_ctx, cut) = pull_cut(true);
    assert_eq!(
        cut.left,
        Some(SIZE + 1),
        "the partial, marked unfinished\n{}",
        said(&cut.first)
    );
    // What the command says of the file is true: it claims nothing of the
    // partial, and says what the next run does.
    let told = String::from_utf8_lossy(&cut.first.stderr).to_string();
    assert!(
        told.contains(
            "affected file: big.bin — the same command with --resume sends only what is \
             still missing of it"
        ),
        "{}",
        said(&cut.first)
    );
    assert!(!told.contains("preserved"), "{}", said(&cut.first));
    let hashed = counted(&cut.counters, "resume_dest_hashed_blocks");
    assert!(
        hashed >= 2,
        "{}\ncounters:\n{}",
        said(&cut.again),
        fs::read_to_string(&cut.counters).unwrap_or_default()
    );
    let sent = sent(&cut.again);
    assert!(
        sent <= SIZE - 2 * MIB,
        "only the rest is sent: {sent} of {SIZE}\n{}",
        said(&cut.again)
    );
}

/// Without `--resume` nothing changes: a write cut in mid-file removes
/// what it made, at the daemon and at the command.
#[test]
fn without_resume_a_write_cut_in_mid_file_removes_what_it_made() {
    let (_ctx, cut, _) = push_cut(false);
    assert_eq!(cut.left, None, "{}", said(&cut.first));
    let (_ctx, cut) = pull_cut(false);
    assert_eq!(cut.left, None, "{}", said(&cut.first));
    // And the command does not say the partial it removed was kept.
    let told = String::from_utf8_lossy(&cut.first.stderr).to_string();
    assert!(
        told.contains("affected file: big.bin — re-run the same command to copy it again"),
        "{}",
        said(&cut.first)
    );
    assert!(!told.contains("preserved"), "{}", said(&cut.first));
}

/// A pull under `--resume` cancelled at the daemon in mid-file
/// (`blit jobs cancel`) leaves the command's partial in place, marked, and
/// the next `--resume` sends only the rest. It was removed. The file is
/// larger than what the daemon has queued for the command when the cancel
/// lands, so the cancel ends it in mid-file.
#[test]
fn a_resumed_pull_cancelled_in_mid_file_leaves_its_partial_marked() {
    const BIG: u64 = 96 * MIB;
    let ctx = TestContext::new();
    let data: Vec<u8> = (0..BIG as usize)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8)
        .collect();
    fs::create_dir_all(ctx.module_dir.join("src")).unwrap();
    fs::write(ctx.module_dir.join("src/big.bin"), &data).unwrap();
    let dest = ctx.workspace.join("dest");
    let relay = SlowRelay::to(ctx.daemon_port, Way::Down);
    let mut cmd = ctx.cli();
    cmd.args(["copy", "--force-grpc", "--resume"])
        .arg(format!("127.0.0.1:{}:/test/src/", relay.port))
        .arg(format!("{}/", dest.display()));
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut pull = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while relay.carried() < BIG / 6 {
        assert!(Instant::now() < deadline, "the pull never got going");
        std::thread::sleep(Duration::from_millis(5));
    }
    let listed = {
        let mut cmd = ctx.cli();
        cmd.args(["jobs", "list", "--json"])
            .arg(format!("127.0.0.1:{}", ctx.daemon_port));
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    let state: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let id = state["active"][0]["transfer_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{}", said(&listed)))
        .to_string();
    let cancelled = {
        let mut cmd = ctx.cli();
        cmd.args(["jobs", "cancel"])
            .arg(format!("127.0.0.1:{}", ctx.daemon_port))
            .arg(&id);
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    assert!(cancelled.status.success(), "{}", said(&cancelled));
    {
        use wait_timeout::ChildExt as _;
        let status = match pull.wait_timeout(Duration::from_secs(60)).unwrap() {
            Some(status) => status,
            None => {
                let _ = pull.kill();
                panic!("the cancelled pull did not end");
            }
        };
        assert!(!status.success(), "a cancelled pull fails");
    }
    assert!(
        relay.carried() < BIG,
        "the cancel ended it in mid-file ({} of {BIG} carried)",
        relay.carried()
    );
    let at = dest.join("big.bin");
    assert_eq!(what_stands(&at), Some(BIG + 1), "the partial, marked");
    let counters = ctx.workspace.join("counters");
    let again = copy(
        &ctx,
        true,
        &format!("127.0.0.1:{}:/test/src/", ctx.daemon_port),
        &format!("{}/", dest.display()),
        &counters,
    );
    assert!(again.status.success(), "{}", said(&again));
    assert_eq!(fs::read(&at).unwrap(), data);
    let hashed = counted(&counters, "resume_dest_hashed_blocks");
    assert!(hashed >= 2, "{}", said(&again));
    assert!(sent(&again) <= BIG - 2 * MIB, "{}", said(&again));
}

/// A push under `--resume` cancelled at the daemon in mid-file
/// (`blit jobs cancel`) leaves its partial there, marked, as a cut one
/// does. The relay here only slows the file, so the cancel lands while
/// most of it is still to come; it never cuts.
#[test]
fn a_resumed_push_cancelled_in_mid_file_leaves_its_partial_marked() {
    let ctx = TestContext::new();
    let data = content();
    let src = ctx.workspace.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("big.bin"), &data).unwrap();
    let relay = SlowRelay::to(ctx.daemon_port, Way::Up);
    let mut cmd = ctx.cli();
    cmd.args(["copy", "--force-grpc", "--resume"])
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/dst/", relay.port));
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut push = cmd.spawn().unwrap();
    // Once a quarter of the file has gone up, cancel the daemon's job.
    let deadline = Instant::now() + Duration::from_secs(60);
    while relay.carried() < SIZE / 4 {
        assert!(Instant::now() < deadline, "the push never got going");
        std::thread::sleep(Duration::from_millis(5));
    }
    let listed = {
        let mut cmd = ctx.cli();
        cmd.args(["jobs", "list", "--json"])
            .arg(format!("127.0.0.1:{}", ctx.daemon_port));
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    let state: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let id = state["active"][0]["transfer_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{}", said(&listed)))
        .to_string();
    let cancelled = {
        let mut cmd = ctx.cli();
        cmd.args(["jobs", "cancel"])
            .arg(format!("127.0.0.1:{}", ctx.daemon_port))
            .arg(&id);
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    assert!(cancelled.status.success(), "{}", said(&cancelled));
    let carried_at_cancel = relay.carried();
    {
        use wait_timeout::ChildExt as _;
        if push
            .wait_timeout(Duration::from_secs(60))
            .unwrap()
            .is_none()
        {
            let _ = push.kill();
            panic!("the cancelled push did not end");
        }
    }
    assert!(
        carried_at_cancel < SIZE,
        "the cancel landed in mid-file ({carried_at_cancel} of {SIZE} carried)"
    );
    let at = ctx.module_dir.join("dst").join("big.bin");
    assert_eq!(what_stands(&at), Some(SIZE + 1), "the partial, marked");
    let counters = ctx.workspace.join("counters");
    let again = copy(
        &ctx,
        true,
        &format!("{}/", src.display()),
        &format!("127.0.0.1:{}:/test/dst/", ctx.daemon_port),
        &counters,
    );
    assert!(again.status.success(), "{}", said(&again));
    assert_eq!(fs::read(&at).unwrap(), data);
    let reused = counted(&counters, "resume_source_reused_blocks");
    assert!(reused >= 2, "{}", said(&again));
    assert!(sent(&again) <= SIZE - reused * MIB, "{}", said(&again));
}

/// A relay that carries the file's way (`way`) at [`RATE`] and the other
/// way at full speed, counting what it carried the file's way.
struct SlowRelay {
    port: u16,
    carried: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
}

impl SlowRelay {
    fn to(upstream: u16, way: Way) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let carried = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let (carried_seen, done_seen) = (Arc::clone(&carried), Arc::clone(&done));
        std::thread::spawn(move || {
            while !done_seen.load(Ordering::SeqCst) {
                let client = match listener.accept() {
                    Ok((client, _)) => client,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                client.set_nonblocking(false).unwrap();
                let Ok(daemon) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    continue;
                };
                for (from, to, up) in [
                    (
                        client.try_clone().unwrap(),
                        daemon.try_clone().unwrap(),
                        way == Way::Up,
                    ),
                    (daemon, client, way == Way::Down),
                ] {
                    let (carried, done) = (Arc::clone(&carried_seen), Arc::clone(&done_seen));
                    std::thread::spawn(move || {
                        let (mut from, mut to) = (from, to);
                        from.set_read_timeout(Some(Duration::from_millis(10)))
                            .unwrap();
                        let mut buf = vec![0u8; 64 * 1024];
                        while !done.load(Ordering::SeqCst) {
                            let read = match from.read(&mut buf) {
                                Ok(0) => break,
                                Ok(read) => read,
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    continue
                                }
                                Err(_) => break,
                            };
                            if to.write_all(&buf[..read]).is_err() {
                                break;
                            }
                            if up {
                                carried.fetch_add(read as u64, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_secs_f64(
                                    read as f64 / RATE as f64,
                                ));
                            }
                        }
                        let _ = to.shutdown(std::net::Shutdown::Write);
                    });
                }
            }
        });
        Self {
            port,
            carried,
            done,
        }
    }

    fn carried(&self) -> u64 {
        self.carried.load(Ordering::SeqCst)
    }
}

impl Drop for SlowRelay {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}
