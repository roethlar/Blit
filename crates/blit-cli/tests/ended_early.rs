//! A run that ends before its end — cancelled from elsewhere, its daemon
//! gone, its command stopped — and what it knows and says of itself: its
//! record, its retry, its words (`docs/cli/blit.1.md` JOBS).
//!
//! A transfer is caught in mid-flight by a relay that holds one way of the
//! connection still once a number of bytes has passed it — counted in
//! bytes, never in time — so the cancel lands inside the transfer every
//! run.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{cli_bin, run_with_timeout, TestContext};

/// The command's way to the daemon, and the daemon's way back.
#[derive(Clone, Copy)]
enum Way {
    Up = 0,
    Down = 1,
}

#[derive(Default)]
struct Ways {
    /// Bytes each way has passed.
    passed: [AtomicU64; 2],
    /// Each way stops once it has passed this many (0: never).
    hold_after: [AtomicU64; 2],
    held: [AtomicBool; 2],
}

/// A relay to a daemon: every connection to it is carried to the daemon,
/// each way as it comes, until that way is held.
struct HoldingRelay {
    port: u16,
    ways: Arc<Ways>,
    /// No daemon answers here yet: each connection is closed as it comes.
    gone: Arc<AtomicBool>,
    /// Both ends of every connection it carries, for a cut.
    carried: Arc<std::sync::Mutex<Vec<TcpStream>>>,
}

impl HoldingRelay {
    fn to(upstream: u16) -> Self {
        Self::listening(upstream, false)
    }

    /// One whose daemon is gone: every connection to it is closed as it
    /// comes, until [`Self::back`]. Its port is held from the first.
    ///
    /// retry-test-port-taken: the guard that needs a daemon gone picked a
    /// port, let it go, and ran its command against it. The system gives a
    /// port let go to the next that asks for any — another test's relay
    /// ([`Self::to`]) now and then — and the command that should have found
    /// no daemon reached that test's, and ended well.
    fn gone(upstream: u16) -> Self {
        Self::listening(upstream, true)
    }

    /// The daemon is there again, at the same port.
    fn back(&self) {
        self.gone.store(false, Ordering::SeqCst);
    }

    fn listening(upstream: u16, gone: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ways = Arc::new(Ways::default());
        let shared = Arc::clone(&ways);
        let gone = Arc::new(AtomicBool::new(gone));
        let answering = Arc::clone(&gone);
        let carried: Arc<std::sync::Mutex<Vec<TcpStream>>> = Arc::default();
        let kept = Arc::clone(&carried);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { continue };
                if answering.load(Ordering::SeqCst) {
                    // Gone: closed as it comes, nothing read, nothing said.
                    drop(client);
                    continue;
                }
                let Ok(daemon) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    continue;
                };
                let _ = client.set_nodelay(true);
                let _ = daemon.set_nodelay(true);
                kept.lock()
                    .unwrap()
                    .extend([client.try_clone().unwrap(), daemon.try_clone().unwrap()]);
                pump(
                    client.try_clone().unwrap(),
                    daemon.try_clone().unwrap(),
                    Way::Up,
                    Arc::clone(&shared),
                );
                pump(daemon, client, Way::Down, Arc::clone(&shared));
            }
        });
        Self {
            port,
            ways,
            gone,
            carried,
        }
    }

    /// Close every connection carried so far, both ends: the connection is
    /// lost, as a network that went away or a daemon gone leaves it.
    fn cut(&self) {
        for stream in self.carried.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Hold `way` still once it has passed `bytes` more — going on until
    /// then if it is held now.
    fn hold_after(&self, way: Way, bytes: u64) {
        let at = self.ways.passed[way as usize].load(Ordering::SeqCst) + bytes.max(1);
        self.ways.hold_after[way as usize].store(at, Ordering::SeqCst);
        self.ways.held[way as usize].store(false, Ordering::SeqCst);
    }

    fn passed(&self, way: Way) -> u64 {
        self.ways.passed[way as usize].load(Ordering::SeqCst)
    }

    fn held(&self, way: Way) -> bool {
        self.ways.held[way as usize].load(Ordering::SeqCst)
    }

    /// Let every way go on, at full speed.
    fn release(&self) {
        for way in [Way::Up, Way::Down] {
            self.ways.hold_after[way as usize].store(0, Ordering::SeqCst);
            self.ways.held[way as usize].store(false, Ordering::SeqCst);
        }
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream, way: Way, ways: Arc<Ways>) {
    std::thread::spawn(move || {
        let index = way as usize;
        let mut buf = [0u8; 16 * 1024];
        loop {
            if ways.held[index].load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            // Never past the hold: a read takes at most what is left.
            let limit = ways.hold_after[index].load(Ordering::SeqCst);
            let passed = ways.passed[index].load(Ordering::SeqCst);
            let room = if limit == 0 {
                buf.len()
            } else if passed >= limit {
                ways.held[index].store(true, Ordering::SeqCst);
                continue;
            } else {
                buf.len().min((limit - passed) as usize)
            };
            let read = match from.read(&mut buf[..room]) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            if to.write_all(&buf[..read]).is_err() {
                break;
            }
            ways.passed[index].fetch_add(read as u64, Ordering::SeqCst);
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn said(output: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout:\n{}\n--- stderr:\n{}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    )
}

/// `blit` in this test's workspace, with its own per-user folder.
fn blit(ctx: &TestContext, args: &[&str]) -> Output {
    let mut cmd = Command::new(cli_bin());
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args);
    run_with_timeout(cmd, Duration::from_secs(120))
}

/// A command going, its output drained as it runs.
struct Going {
    child: Child,
    stdout: std::thread::JoinHandle<Vec<u8>>,
    stderr: std::thread::JoinHandle<Vec<u8>>,
}

fn start(ctx: &TestContext, args: &[&str]) -> Going {
    let mut cmd = Command::new(cli_bin());
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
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
    Going {
        child,
        stdout,
        stderr,
    }
}

impl Going {
    fn end(mut self) -> Output {
        use wait_timeout::ChildExt as _;
        let status = self
            .child
            .wait_timeout(Duration::from_secs(120))
            .unwrap()
            .unwrap_or_else(|| {
                let _ = self.child.kill();
                panic!("the command did not end");
            });
        Output {
            status,
            stdout: self.stdout.join().unwrap(),
            stderr: self.stderr.join().unwrap(),
        }
    }
}

/// Wait, bounded, until `what` holds.
fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The daemon's state, as `blit jobs list --json HOST` gives it.
fn daemon_state(ctx: &TestContext) -> serde_json::Value {
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let listed = blit(ctx, &["jobs", "list", "--json", &host]);
    assert!(listed.status.success(), "{}", said(&listed));
    serde_json::from_slice(&listed.stdout).unwrap()
}

/// The ID of the one transfer active on the context's daemon, once it has
/// landed a file.
fn landed_one(ctx: &TestContext) -> String {
    let mut id = String::new();
    wait_until("the daemon's transfer has landed a file", || {
        let state = daemon_state(ctx);
        match state["active"].as_array().and_then(|active| active.first()) {
            Some(row) if row["files_completed"].as_u64() >= Some(1) => {
                id = row["transfer_id"].as_str().unwrap().to_string();
                true
            }
            _ => false,
        }
    });
    id
}

/// The state of the daemon at `port`.
fn state_at(ctx: &TestContext, port: u16) -> serde_json::Value {
    let host = format!("127.0.0.1:{port}");
    let listed = blit(ctx, &["jobs", "list", "--json", &host]);
    assert!(listed.status.success(), "{}", said(&listed));
    serde_json::from_slice(&listed.stdout).unwrap()
}

/// The ID of the transfer active on the daemon at `port`, once it has landed
/// a file.
fn landed_one_at(ctx: &TestContext, port: u16) -> String {
    let mut id = String::new();
    wait_until("the daemon's transfer has landed a file", || {
        let state = state_at(ctx, port);
        match state["active"].as_array().and_then(|active| active.first()) {
            Some(row) if row["files_completed"].as_u64() >= Some(1) => {
                id = row["transfer_id"].as_str().unwrap().to_string();
                true
            }
            _ => false,
        }
    });
    id
}

/// The jobs this machine ran, newest first.
fn jobs(ctx: &TestContext) -> Vec<serde_json::Value> {
    let listed = blit(ctx, &["jobs", "list", "--json"]);
    assert!(listed.status.success(), "{}", said(&listed));
    let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    listing["jobs"].as_array().unwrap().clone()
}

const FILES: usize = 8;
const FILE_BYTES: usize = 1 << 20;
/// A pull's source: more than its daemon queues for the pulling command.
const PULLED_FILES: usize = 96;
/// What a daemon has handed on for a pull held at three files: well past
/// what came through.
const QUEUED_AT_LEAST: u64 = 12 * FILE_BYTES as u64;
/// What can be on a connection already, past what has crossed it: a
/// stream's window (2 MiB) and what the sockets hold.
const ON_THE_CONNECTION_AT_MOST: u64 = 8 * FILE_BYTES as u64;

/// `FILES` files of `FILE_BYTES`, each its own bytes, under `dir`.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    tree_of(dir, FILES)
}

/// `count` files of `FILE_BYTES`, each its own bytes, under `dir`.
fn tree_of(dir: &Path, count: usize) -> Vec<(PathBuf, Vec<u8>)> {
    fs::create_dir_all(dir).unwrap();
    (0..count)
        .map(|n| {
            let bytes: Vec<u8> = (0..FILE_BYTES)
                .map(|i| ((i * 7 + n * 13) % 251) as u8)
                .collect();
            let name = PathBuf::from(format!("f{n}.bin"));
            fs::write(dir.join(&name), &bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

/// How many of `files` stand whole under `dir`.
fn landed(dir: &Path, files: &[(PathBuf, Vec<u8>)]) -> u64 {
    files
        .iter()
        .filter(|(name, bytes)| fs::read(dir.join(name)).is_ok_and(|landed| landed == *bytes))
        .count() as u64
}

fn all_landed(dir: &Path, files: &[(PathBuf, Vec<u8>)]) -> bool {
    files
        .iter()
        .all(|(name, bytes)| fs::read(dir.join(name)).is_ok_and(|landed| landed == *bytes))
}

/// `blit <verb> --force-grpc <src>/ RELAY:/test/<dst>/`, held once two
/// files' worth has gone up and a file has landed, then cancelled with
/// `blit jobs cancel` on the daemon, then let go. The pushing command's
/// output, and the cancel's.
fn push_cancelled(ctx: &TestContext, verb: &[&str], src: &Path, dst: &str) -> (Output, Output) {
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Up, 2 * FILE_BYTES as u64);
    let mut args: Vec<String> = verb.iter().map(|word| word.to_string()).collect();
    args.extend([
        "--force-grpc".to_string(),
        format!("{}/", src.display()),
        format!("127.0.0.1:{}:/test/{dst}/", relay.port),
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let going = start(ctx, &args);
    wait_until("the relay holds the push", || relay.held(Way::Up));
    let id = landed_one(ctx);
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let cancel = blit(ctx, &["jobs", "cancel", &host, &id]);
    relay.release();
    (going.end(), cancel)
}

/// retry-of-unfinished-run-noop: a push cancelled after its first file
/// landed, 7 of 8 unsent, said "failed no files; nothing to retry" to its
/// retry, exit 0. A run that did not reach its end never listed what it
/// failed: its retry is the run again, and lands the rest.
#[test]
fn the_retry_of_a_cancelled_push_runs_it_again() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let files = tree(&src);
    let dst = ctx.module_dir.join("dst");
    let (pushed, cancel) = push_cancelled(&ctx, &["copy"], &src, "dst");
    assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
    assert_eq!(pushed.status.code(), Some(1), "{}", said(&pushed));
    assert!(!all_landed(&dst, &files), "the cancel came too late");

    let run_id = jobs(&ctx)[0]["run_id"].as_str().unwrap().to_string();
    let retried = blit(&ctx, &["jobs", "retry", &run_id]);
    assert_eq!(retried.status.code(), Some(0), "{}", said(&retried));
    assert!(
        !text(&retried.stdout).contains("nothing to retry"),
        "{}",
        said(&retried)
    );
    assert!(
        text(&retried.stderr).contains(&format!("job {run_id} did not finish")),
        "{}",
        said(&retried)
    );
    assert!(all_landed(&dst, &files), "{}", said(&retried));
    let retry = &jobs(&ctx)[0];
    assert_eq!(retry["parent"], run_id.as_str(), "{retry}");
    assert_eq!(retry["outcome"], "ok", "{retry}");
}

/// retry-of-unfinished-run-noop: a `move` cancelled with its source whole
/// had nothing to retry. Its retry is the move again: what has not landed
/// is sent, and the source is removed only once everything has.
#[test]
fn the_retry_of_a_cancelled_move_is_the_move_again() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let files = tree(&src);
    let dst = ctx.module_dir.join("dst");
    let (moved, _) = push_cancelled(&ctx, &["move", "-y"], &src, "dst");
    assert_eq!(moved.status.code(), Some(1), "{}", said(&moved));
    assert!(
        all_landed(&src, &files),
        "a cancelled move keeps its source"
    );

    let run_id = jobs(&ctx)[0]["run_id"].as_str().unwrap().to_string();
    let retried = blit(&ctx, &["jobs", "retry", &run_id]);
    assert_eq!(retried.status.code(), Some(0), "{}", said(&retried));
    assert!(all_landed(&dst, &files), "{}", said(&retried));
    assert!(!src.exists(), "the move again removes its source");
}

/// retry-of-unfinished-run-noop: the retry of a mirror deletes nothing,
/// finished or not. A mirror cancelled before its deletions has its retry
/// copy what the mirror sends — what the destination holds that the mirror
/// would delete stays — and say that the mirror did not finish, that its
/// deletions were not made, and the way to make them: the mirror itself, run
/// again with the options it had — the run saved as a job, and that job run.
/// The guard does what the words say, and the mirror's deletion is made. No
/// command is made up from the mirror's two paths (one without the run's
/// options is another mirror), and nothing of a name that holds an escape
/// sequence reaches the terminal.
#[test]
fn the_retry_of_a_cancelled_mirror_copies_and_deletes_nothing() {
    let ctx = TestContext::new();
    // On Unix, a source whose name holds an escape sequence.
    let src = ctx
        .workspace
        .join(if cfg!(unix) { "src\u{1b}[7m" } else { "src" });
    let files = tree(&src);
    let dst = ctx.module_dir.join("dst");
    fs::create_dir_all(&dst).unwrap();
    fs::write(dst.join("only-here.txt"), b"the mirror would delete me").unwrap();
    let (mirrored, _) = push_cancelled(&ctx, &["mirror", "-y"], &src, "dst");
    assert_eq!(mirrored.status.code(), Some(1), "{}", said(&mirrored));
    assert!(
        dst.join("only-here.txt").exists(),
        "the cancel came after the deletions"
    );

    let run_id = jobs(&ctx)[0]["run_id"].as_str().unwrap().to_string();
    let retried = blit(&ctx, &["jobs", "retry", &run_id]);
    assert_eq!(retried.status.code(), Some(0), "{}", said(&retried));
    assert!(all_landed(&dst, &files), "{}", said(&retried));
    assert_eq!(
        fs::read(dst.join("only-here.txt")).unwrap(),
        b"the mirror would delete me",
        "the retry of a mirror deleted\n{}",
        said(&retried)
    );
    let stderr = text(&retried.stderr);
    assert!(
        stderr.contains(&format!("job {run_id} did not finish"))
            && stderr.contains("deletes nothing")
            && stderr.contains(&format!(
                "blit jobs save {run_id} NAME, then blit jobs run NAME"
            ))
            && !stderr.contains("blit mirror "),
        "{}",
        said(&retried)
    );
    assert!(!stderr.contains('\u{1b}'), "{}", said(&retried));
    let retry = &jobs(&ctx)[0];
    assert_eq!(retry["verb"], "copy", "{retry}");
    assert_eq!(retry["files_deleted"], 0, "{retry}");

    // What the words say to do is the mirror, with what it deletes.
    let saved = blit(&ctx, &["jobs", "save", &run_id, "again"]);
    assert_eq!(saved.status.code(), Some(0), "{}", said(&saved));
    let again = blit(&ctx, &["jobs", "run", "again"]);
    assert_eq!(again.status.code(), Some(0), "{}", said(&again));
    assert!(
        !dst.join("only-here.txt").exists(),
        "the mirror run again makes its deletions\n{}",
        said(&again)
    );
    assert!(all_landed(&dst, &files), "{}", said(&again));
    assert_eq!(jobs(&ctx)[0]["verb"], "mirror", "{}", said(&again));
}

/// retry-of-unfinished-run-noop: a run whose daemon was not there stopped
/// before it sent anything; its retry, once the daemon is back, is the run
/// again. retry-test-port-taken: the port the daemon is gone from is held by
/// this test throughout ([`HoldingRelay::gone`]).
#[test]
fn the_retry_of_a_run_whose_daemon_was_gone_runs_it_again() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let files = tree(&src);
    let daemon = HoldingRelay::gone(ctx.daemon_port);
    let gone = daemon.port;
    let first = blit(
        &ctx,
        &[
            "copy",
            &format!("{}/", src.display()),
            &format!("127.0.0.1:{gone}:/test/dst/"),
        ],
    );
    assert_eq!(first.status.code(), Some(1), "{}", said(&first));
    let run_id = jobs(&ctx)[0]["run_id"].as_str().unwrap().to_string();

    daemon.back();
    let retried = blit(&ctx, &["jobs", "retry", &run_id]);
    assert_eq!(retried.status.code(), Some(0), "{}", said(&retried));
    assert!(
        all_landed(&ctx.module_dir.join("dst"), &files),
        "{}",
        said(&retried)
    );
}

/// cancelled-record-zero-counts: the run's record, and what the command said
/// as it ended, hold what landed — `landed` files — never "0 copied".
fn records_what_landed(ctx: &TestContext, output: &Output, landed: u64) {
    assert!(landed >= 1, "the guard needs a file landed first");
    let record = &jobs(ctx)[0];
    assert_eq!(record["files_copied"], landed, "{record}\n{}", said(output));
    assert_eq!(record["reached_end"], false, "{record}");
    assert!(record.get("counts_not_known").is_none(), "{record}");
    assert!(
        text(&output.stderr).contains(&format!("before it stopped: {landed} copied, 0 deleted")),
        "{}",
        said(output)
    );
    let listed = blit(ctx, &["jobs", "list"]);
    assert!(
        text(&listed.stdout).contains(&format!("({landed} copied, 0 deleted, 0 failed)")),
        "{}",
        said(&listed)
    );
}

/// cancelled-record-zero-counts: a push cancelled after a file landed was
/// recorded "(0 copied, 0 deleted, 0 failed)". The daemon, its destination,
/// says what it had done as it cancels, and the record keeps it.
#[test]
fn a_cancelled_push_records_what_landed() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let files = tree(&src);
    let (pushed, _) = push_cancelled(&ctx, &["copy"], &src, "dst");
    assert_eq!(pushed.status.code(), Some(1), "{}", said(&pushed));
    let landed = landed(&ctx.module_dir.join("dst"), &files);
    records_what_landed(&ctx, &pushed, landed);
}

/// A pull of `PULLED_FILES` through a relay held once three files' worth
/// has come down and a file has landed here, cancelled on its daemon, then
/// let go: the pulling command's output, and how many files stand whole.
fn pull_cancelled(ctx: &TestContext) -> (Output, u64) {
    // More than a daemon holds queued for its peer, so the cancel lands
    // before the last file whatever it had queued.
    let files = tree_of(&ctx.module_dir.join("src"), PULLED_FILES);
    let dst = ctx.workspace.join("dst");
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Down, 3 * FILE_BYTES as u64);
    let going = start(
        ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("127.0.0.1:{}:/test/src/", relay.port),
            &format!("{}/", dst.display()),
        ],
    );
    wait_until("the relay holds the pull", || relay.held(Way::Down));
    wait_until("a file has landed here", || landed(&dst, &files) >= 1);
    let id = landed_one(ctx);
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let cancel = blit(ctx, &["jobs", "cancel", &host, &id]);
    assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
    relay.release();
    let pulled = going.end();
    let landed = landed(&dst, &files);
    assert!(landed < PULLED_FILES as u64, "the cancel came too late");
    (pulled, landed)
}

/// cancelled-record-zero-counts: a pull cancelled with files written here:
/// this end, the destination, counts what it wrote.
#[test]
fn a_cancelled_pull_records_what_landed() {
    let ctx = TestContext::new();
    let (pulled, landed) = pull_cancelled(&ctx);
    assert_eq!(pulled.status.code(), Some(1), "{}", said(&pulled));
    records_what_landed(&ctx, &pulled, landed);
}

/// cancelled-record-zero-counts: a delegated copy, daemon to daemon,
/// cancelled on its destination daemon: that daemon says what it had done.
#[test]
fn a_cancelled_delegated_copy_records_what_landed() {
    let ctx = TestContext::new();
    let files = tree(&ctx.module_dir.join("src"));
    let dst = ctx.spawn_second_daemon(
        "dst",
        &common::DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    // The destination daemon reaches the source through the relay.
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Down, 3 * FILE_BYTES as u64);
    let going = start(
        &ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("127.0.0.1:{}:/test/src/", relay.port),
            &format!("127.0.0.1:{}:/test/dst/", dst.port),
        ],
    );
    wait_until("the relay holds the transfer", || relay.held(Way::Down));
    let id = landed_one_at(&ctx, dst.port);
    let host = format!("127.0.0.1:{}", dst.port);
    let cancel = blit(&ctx, &["jobs", "cancel", &host, &id]);
    assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
    relay.release();
    let copied = going.end();
    assert_eq!(copied.status.code(), Some(1), "{}", said(&copied));
    let landed = landed(&dst.module_dir.join("dst"), &files);
    records_what_landed(&ctx, &copied, landed);
}

/// cancelled-record-zero-counts: a push whose connection was lost after a
/// file landed knows nothing of what landed — its destination could not say
/// — and its record and its words say that, never "0 copied".
#[test]
fn a_push_whose_connection_was_lost_says_what_landed_is_not_known() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    tree(&src);
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Up, 2 * FILE_BYTES as u64);
    let going = start(
        &ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("{}/", src.display()),
            &format!("127.0.0.1:{}:/test/dst/", relay.port),
        ],
    );
    wait_until("the relay holds the push", || relay.held(Way::Up));
    landed_one(&ctx);
    relay.cut();
    let pushed = going.end();
    assert_eq!(pushed.status.code(), Some(1), "{}", said(&pushed));
    let record = &jobs(&ctx)[0];
    assert_eq!(record["counts_not_known"], true, "{record}");
    assert!(
        text(&pushed.stderr).contains("what landed before it stopped is not known"),
        "{}",
        said(&pushed)
    );
    let listed = blit(&ctx, &["jobs", "list"]);
    assert!(
        text(&listed.stdout).contains("(what landed before it stopped is not known)"),
        "{}",
        said(&listed)
    );
}

/// cancel-has-no-kind: what a person is told of a cancel, in one set of
/// plain words, with no wire name and no source location.
fn told_cancelled(output: &Output) {
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("the transfer was cancelled on the daemon"),
        "{}",
        said(output)
    );
    for wire in ["CancelJob", "session CANCELLED", "Location:", ".rs:"] {
        assert!(!stderr.contains(wire), "{wire}: {}", said(output));
    }
    assert_eq!(output.status.code(), Some(1), "{}", said(output));
}

/// cancel-has-no-kind: the run's record and its log say it was cancelled,
/// by their outcome.
fn recorded_cancelled(ctx: &TestContext) {
    let record = &jobs(ctx)[0];
    assert_eq!(record["outcome"], "cancelled", "{record}");
    let run_id = record["run_id"].as_str().unwrap();
    let log = blit(ctx, &["jobs", "log", run_id]);
    let last = text(&log.stdout);
    let last = last.lines().last().unwrap_or_default();
    assert!(
        last.contains("end") && last.ends_with("cancelled"),
        "{}",
        said(&log)
    );
}

/// cancel-has-no-kind: a pushed copy cancelled on its daemon was told as
/// "session CANCELLED: transfer cancelled via CancelJob" with a source
/// location; the daemon's list said "FAILED: cancelled via CancelJob", its
/// `--json` had no field that said cancelled, and `jobs watch` the same
/// words. Each place tells it by the kind the daemon carries.
#[test]
fn a_cancelled_push_is_told_cancelled_everywhere() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    tree(&src);
    // On Unix, a destination whose name holds an escape sequence: every
    // place that names it shows it as every name is shown.
    let dst = if cfg!(unix) { "dst\u{1b}[7m" } else { "dst" };
    let (pushed, _) = push_cancelled(&ctx, &["copy"], &src, dst);
    told_cancelled(&pushed);
    recorded_cancelled(&ctx);

    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let state = daemon_state(&ctx);
    let row = &state["recent"].as_array().unwrap()[0];
    assert_eq!(row["cancelled"], true, "{row}");
    let id = row["transfer_id"].as_str().unwrap().to_string();
    let listed = blit(&ctx, &["jobs", "list", &host]);
    let line = text(&listed.stdout)
        .lines()
        .find(|line| line.contains(&id))
        .unwrap_or_default()
        .to_string();
    assert!(line.ends_with("CANCELLED"), "{}", said(&listed));
    let watched = blit(&ctx, &["jobs", "watch", &host, &id]);
    assert!(
        text(&watched.stderr).contains("CANCELLED") && !text(&watched.stderr).contains("CancelJob"),
        "{}",
        said(&watched)
    );
    if cfg!(unix) {
        for (said_there, output) in [(line.clone(), &listed), (text(&watched.stderr), &watched)] {
            assert!(
                !said_there.contains('\u{1b}') && said_there.contains("dst\\u{1b}[7m"),
                "{}",
                said(output)
            );
        }
    }
    let watched = blit(&ctx, &["jobs", "watch", "--json", &host, &id]);
    let last: serde_json::Value =
        serde_json::from_str(text(&watched.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(last["cancelled"], true, "{last}");
    let daemon_log = blit(&ctx, &["jobs", "log", &host, &id]);
    assert!(
        text(&daemon_log.stdout).trim_end().ends_with("cancelled"),
        "{}",
        said(&daemon_log)
    );
}

/// cancel-has-no-kind: a delegated copy cancelled on its destination daemon
/// ended "delegation ended before summary", no word of a cancel.
#[test]
fn a_cancelled_delegated_copy_is_told_cancelled() {
    let ctx = TestContext::new();
    tree(&ctx.module_dir.join("src"));
    let dst = ctx.spawn_second_daemon(
        "dst",
        &common::DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Down, 3 * FILE_BYTES as u64);
    let going = start(
        &ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("127.0.0.1:{}:/test/src/", relay.port),
            &format!("127.0.0.1:{}:/test/dst/", dst.port),
        ],
    );
    wait_until("the relay holds the transfer", || relay.held(Way::Down));
    let id = landed_one_at(&ctx, dst.port);
    let cancel = blit(
        &ctx,
        &["jobs", "cancel", &format!("127.0.0.1:{}", dst.port), &id],
    );
    assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
    relay.release();
    told_cancelled(&going.end());
    recorded_cancelled(&ctx);
}

/// cancel-has-no-kind: a pull cancelled on its daemon is told so here, the
/// end that was writing, as every other place tells it.
#[test]
fn a_cancelled_pull_is_told_cancelled() {
    let ctx = TestContext::new();
    let (pulled, _) = pull_cancelled(&ctx);
    told_cancelled(&pulled);
    recorded_cancelled(&ctx);
}

/// `blit jobs watch HOST ID` going, each line of its standard error handed
/// on as it comes.
fn watching(ctx: &TestContext, host: &str, id: &str) -> (Child, std::sync::mpsc::Receiver<String>) {
    use std::io::BufRead as _;
    let mut child = Command::new(cli_bin())
        .current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(["jobs", "watch", host, id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (lines_tx, lines) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    (child, lines)
}

/// The next line `lines` hands on that `holds`, and every line before it.
fn line_that(
    lines: &std::sync::mpsc::Receiver<String>,
    what: &str,
    holds: impl Fn(&str) -> bool,
) -> (String, Vec<String>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) if holds(&line) => return (line, seen),
            Ok(line) => seen.push(line),
            Err(_) => panic!("never: {what}\n{}", seen.join("\n")),
        }
    }
}

/// cancel-has-no-kind: a watch that sees the cancel as it happens told it
/// as "transfer ... failed: cancelled ..." — it says CANCELLED, as a watch
/// of a transfer already ended does.
#[test]
fn a_watch_that_sees_the_cancel_says_cancelled() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    tree(&src);
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Up, 2 * FILE_BYTES as u64);
    let going = start(
        &ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("{}/", src.display()),
            &format!("127.0.0.1:{}:/test/dst/", relay.port),
        ],
    );
    wait_until("the relay holds the push", || relay.held(Way::Up));
    let id = landed_one(&ctx);
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let (mut watch, lines) = watching(&ctx, &host, &id);
    line_that(&lines, "the watch shows the transfer active", |line| {
        line.starts_with("[active]")
    });
    let cancel = blit(&ctx, &["jobs", "cancel", &host, &id]);
    assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
    let (done, _) = line_that(&lines, "the watch says how it ended", |line| {
        line.starts_with("[done]") || line.contains("failed")
    });
    assert!(done.ends_with("CANCELLED"), "{done}");
    assert_eq!(watch.wait().unwrap().code(), Some(1));
    relay.release();
    going.end();
}

/// What a terminal shows of `bytes`, line by line: a carriage return goes
/// back to the start of the line, `ESC [ K` erases, and what is written
/// after overwrites what was there; colours and the other sequences show
/// nothing.
#[cfg(target_os = "linux")]
fn visible_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let mut line: Vec<char> = Vec::new();
        let mut col = 0;
        let mut chars = raw.chars().peekable();
        while let Some(character) = chars.next() {
            match character {
                '\r' => col = 0,
                '\u{1b}' => match chars.next() {
                    Some('[') => {
                        let mut params = String::new();
                        for next in chars.by_ref() {
                            if ('@'..='~').contains(&next) {
                                if next == 'K' {
                                    match params.as_str() {
                                        "" | "0" => line.truncate(col),
                                        _ => line.clear(),
                                    }
                                }
                                break;
                            }
                            params.push(next);
                        }
                    }
                    Some(']') => {
                        for next in chars.by_ref() {
                            if next == '\u{7}' {
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                c if c.is_control() => {}
                c => {
                    while line.len() < col {
                        line.push(' ');
                    }
                    if col < line.len() {
                        line[col] = c;
                    } else {
                        line.push(c);
                    }
                    col += 1;
                }
            }
        }
        lines.push(line.into_iter().collect::<String>().trim_end().to_string());
    }
    lines
}

/// cancel-has-no-kind: on a terminal, with the live row drawn, the words a
/// cancelled run ends with come out whole on a line of their own — never
/// torn into the row.
#[cfg(target_os = "linux")]
#[test]
fn a_cancel_beside_a_live_row_is_said_whole() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let files = tree(&src);
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Up, 2 * FILE_BYTES as u64);
    let mut cmd = Command::new(cli_bin());
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(["copy", "-p", "--force-grpc"])
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/dst/", relay.port));
    let run = std::thread::scope(|scope| {
        scope.spawn(|| {
            wait_until("the relay holds the push", || relay.held(Way::Up));
            let id = landed_one(&ctx);
            let host = format!("127.0.0.1:{}", ctx.daemon_port);
            let cancel = blit(&ctx, &["jobs", "cancel", &host, &id]);
            assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
            relay.release();
        });
        common::on_terminal(cmd, 80, "xterm-256color", &[])
    });
    let shown = visible_lines(&run.bytes);
    assert_eq!(run.status.code(), Some(1), "{shown:#?}");
    let landed = landed(&ctx.module_dir.join("dst"), &files);
    let words = format!(
        "blit: the transfer was cancelled on the daemon; before it stopped: {landed} copied, 0 \
         deleted, 0 failed"
    );
    assert!(
        shown.contains(&words),
        "{words:?} is not a line of its own: {shown:#?}\n{:?}",
        String::from_utf8_lossy(&run.bytes)
    );
}

/// cancelled-pull-keeps-writing: a pull cancelled while its daemon had
/// frames queued for it went on writing them all — for as long as they
/// took to cross the link — after the canceller was told it had stopped.
/// The cancel overtakes what the daemon queued: the pulling command writes
/// no file the daemon had not already put on the connection, and leaves
/// what it was writing as any failed write is.
#[test]
fn a_cancelled_pull_stops_writing_what_its_daemon_had_queued() {
    let ctx = TestContext::new();
    let files = tree_of(&ctx.module_dir.join("src"), PULLED_FILES);
    let dst = ctx.workspace.join("dst");
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Down, 3 * FILE_BYTES as u64);
    let going = start(
        &ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("127.0.0.1:{}:/test/src/", relay.port),
            &format!("{}/", dst.display()),
        ],
    );
    wait_until("the relay holds the pull", || relay.held(Way::Down));
    // The daemon has queued as much as it will for the held pull: its
    // count of what it handed on stands still well past what came through.
    let mut id = String::new();
    let mut handed = 0;
    wait_until("the daemon queues frames for the held pull", || {
        let state = daemon_state(&ctx);
        let Some(row) = state["active"].as_array().and_then(|active| active.first()) else {
            return false;
        };
        id = row["transfer_id"].as_str().unwrap().to_string();
        handed = row["bytes_completed"].as_u64().unwrap_or(0);
        handed >= QUEUED_AT_LEAST
    });
    let landed_then = landed(&dst, &files);
    let passed_then = relay.passed(Way::Down);
    let cancel = blit(
        &ctx,
        &[
            "jobs",
            "cancel",
            &format!("127.0.0.1:{}", ctx.daemon_port),
            &id,
        ],
    );
    assert_eq!(cancel.status.code(), Some(0), "{}", said(&cancel));
    relay.release();
    let pulled = going.end();
    told_cancelled(&pulled);
    // What crossed the link after the cancel is what was already on the
    // connection — at most a stream's window and the sockets' buffers —
    // never the daemon's queue behind it.
    let after = relay.passed(Way::Down) - passed_then;
    assert!(
        after < ON_THE_CONNECTION_AT_MOST,
        "{after} bytes came down after the cancel, of the {handed} the daemon had handed on"
    );
    let landed_after = landed(&dst, &files);
    assert!(
        landed_after - landed_then < ON_THE_CONNECTION_AT_MOST / FILE_BYTES as u64,
        "{} files were written after the cancel",
        landed_after - landed_then
    );
    // What it was writing is left as any failed write is: removed.
    let names: Vec<String> = fs::read_dir(&dst)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len() as u64, landed_after, "{names:?}");
}

/// jobs-watch-counts-from-watch-start: a watch that began mid-transfer
/// showed the transfer's totals, then counted it from nothing again — the
/// daemon replays the events from before the watch began — each line with
/// the rate of one tick, nothing while bytes waited and a burst when they
/// came. Its lines give the transfer's own totals from its start, never
/// behind its first line, and the transfer's rate over its run.
#[test]
fn a_watch_begun_mid_transfer_shows_its_own_totals_and_rate() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    tree(&src);
    let relay = HoldingRelay::to(ctx.daemon_port);
    relay.hold_after(Way::Up, FILE_BYTES as u64);
    let going = start(
        &ctx,
        &[
            "copy",
            "--force-grpc",
            &format!("{}/", src.display()),
            &format!("127.0.0.1:{}:/test/dst/", relay.port),
        ],
    );
    wait_until("the relay holds the push", || relay.held(Way::Up));
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let mut id = String::new();
    let mut early = 0;
    wait_until("the push is active", || {
        let state = daemon_state(&ctx);
        match state["active"].as_array().and_then(|active| active.first()) {
            Some(row) => {
                id = row["transfer_id"].as_str().unwrap().to_string();
                early = row["bytes_completed"].as_u64().unwrap_or(0);
                true
            }
            None => false,
        }
    });
    // A first watch sees a tick of the daemon's at these totals: the
    // daemon keeps it for whoever watches next.
    let (mut first, lines) = watching(&ctx, &host, &id);
    let bytes_of = |line: &str| -> u64 {
        let pair = line.split("bytes=").nth(1).unwrap_or_default();
        pair.split('/')
            .next()
            .unwrap_or_default()
            .parse()
            .unwrap_or(0)
    };
    line_that(&lines, "a tick at the held totals", |line| {
        line.starts_with("[progress]") && bytes_of(line) == early
    });
    // Further on, held again: what was early is history now.
    relay.hold_after(Way::Up, 2 * FILE_BYTES as u64);
    line_that(&lines, "a tick past them", |line| {
        line.starts_with("[progress]") && bytes_of(line) > early
    });
    let _ = first.kill();
    let _ = first.wait();

    let watched = blit(&ctx, &["jobs", "watch", "--timeout-secs", "1", &host, &id]);
    let stderr = text(&watched.stderr);
    let active = stderr
        .lines()
        .find(|line| line.starts_with("[active]"))
        .unwrap_or_else(|| panic!("{}", said(&watched)));
    let from = bytes_of(active);
    assert!(from > early, "{}", said(&watched));
    let progress: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("[progress]"))
        .collect();
    for line in &progress {
        assert!(
            bytes_of(line) >= from,
            "behind the watch's first line: {line}\n{stderr}"
        );
        assert!(
            !line.ends_with("throughput=0 B/s"),
            "the rate of a transfer that has moved {from} bytes: {line}\n{stderr}"
        );
    }
    relay.release();
    going.end();
}
