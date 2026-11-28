//! Standard output: every command's answer is written here, and nowhere
//! else (closed-output-endings).
//!
//! `println!` and `std::io::stdout` are refused everywhere else in this
//! crate by its lints (`#![deny(clippy::print_stdout)]` in `main.rs`, the
//! `disallowed-methods` of `clippy.toml`): one rule for every command, in
//! one place. A command writes its answer with `outln!` or [`put`], or
//! through [`Stdout`] where an [`std::io::Write`] is wanted.
//!
//! **When nobody reads it any more** — the reader closed its end (`blit …
//! | head -1`, a pager quit) — the command
//!
//! - writes nothing more there and says nothing of it: no crash report,
//!   no error text;
//! - does not stop for it unless its output is all its work: a transfer
//!   finishes its work and its run's record (a command that only reads
//!   may stop early, by [`still_read`]);
//! - ends with status 141 ([`READER_GONE_EXIT`]) — what a shell reports
//!   for a command the broken-pipe signal ended (128 + SIGPIPE's 13), and
//!   so what the system's own tools end with there. A command that ran to
//!   its end and failed for a reason of its own ends with its own status
//!   (1, 2, 130) and says why on standard error: that it was not read
//!   takes nothing from what happened.
//!
//! These commands used to end five ways there: a crash report and exit 101
//! (`println!` panics), `Error: Broken pipe` and exit 1, exit 141 (`find`,
//! by hand), and exit 0 (`ls`, `--help`) — and a local transfer whose
//! summary crashed so lost its run's record.
//!
//! Any other failure to write standard output (a full disk under `>`) is
//! said once, on standard error, and the command ends with status 1.
//!
//! **A transfer's summary waits for its run's record**: [`hold`] keeps what
//! is written — standard output, and what `sayln!` says on standard
//! error after it — until [`release`], which `run_command` calls once the
//! run's record is written. A run whose summary has been seen is listed
//! and can be retried.
//!
//! Windows has no broken-pipe signal; a write to a pipe whose reader has
//! gone fails there with `ERROR_NO_DATA` or `ERROR_BROKEN_PIPE`, which the
//! standard library names [`io::ErrorKind::BrokenPipe`] too, and the same
//! rule — the same status, 141 — applies.

use std::fmt;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The status a command ends with when the reader of its output went away
/// (see the module's account).
pub(crate) const READER_GONE_EXIT: u8 = 141;

/// Nobody reads standard output any more.
static GONE: AtomicBool = AtomicBool::new(false);

static STATE: Mutex<State> = Mutex::new(State {
    failed: None,
    held: None,
});

struct State {
    /// Standard output failed otherwise than by its reader going; said
    /// once, when the command ends.
    failed: Option<io::Error>,
    /// While a summary waits for its run's record: what is said, in
    /// order, and on which stream.
    held: Option<Vec<(Stream, Vec<u8>)>>,
}

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write `bytes` on standard output — held while a summary waits, dropped
/// once nobody reads it or it has failed.
pub(crate) fn put(bytes: &[u8]) {
    let mut state = state();
    if let Some(held) = state.held.as_mut() {
        held.push((Stream::Out, bytes.to_vec()));
        return;
    }
    if GONE.load(Ordering::Relaxed) || state.failed.is_some() {
        return;
    }
    #[allow(clippy::disallowed_methods)] // the one place that writes it
    let written = io::stdout().lock().write_all(bytes);
    if let Err(error) = written {
        failed(&mut state, error);
    }
}

/// [`put`] a line, as `println!` prints it.
pub(crate) fn put_line(args: fmt::Arguments<'_>) {
    let mut line = args.to_string();
    line.push('\n');
    put(line.as_bytes());
}

/// [`put`] text, as `print!` prints it.
fn put_text(args: fmt::Arguments<'_>) {
    match args.as_str() {
        Some(text) => put(text.as_bytes()),
        None => put(args.to_string().as_bytes()),
    }
}

/// Say a line on standard error, as `eprintln!` does — but after what is
/// held, in its order, while a summary waits for its run's record. A
/// standard error that cannot be written is not a reason to stop.
pub(crate) fn say_line(args: fmt::Arguments<'_>) {
    let mut line = args.to_string();
    line.push('\n');
    let mut state = state();
    if let Some(held) = state.held.as_mut() {
        held.push((Stream::Err, line.into_bytes()));
        return;
    }
    drop(state);
    let _ = io::stderr().write_all(line.as_bytes());
}

fn failed(state: &mut State, error: io::Error) {
    if error.kind() == io::ErrorKind::BrokenPipe {
        GONE.store(true, Ordering::Relaxed);
    } else {
        state.failed.get_or_insert(error);
    }
}

/// Flush standard output; what cannot be written counts as above.
pub(crate) fn flush() {
    let mut state = state();
    if GONE.load(Ordering::Relaxed) || state.failed.is_some() {
        return;
    }
    #[allow(clippy::disallowed_methods)] // the one place that writes it
    let flushed = io::stdout().lock().flush();
    if let Err(error) = flushed {
        failed(&mut state, error);
    }
}

/// failure-block-names-no-log-command: Ctrl-C was pressed. The terminal
/// echoed `^C` and left the cursor after it; what the command says next —
/// its summary — starts on a line of its own. The line end goes where a
/// person reads: standard error when it is a terminal, at once, or else
/// standard output when it is one, in its order with what is held.
pub(crate) fn after_interrupt() {
    use std::io::IsTerminal as _;
    if io::stderr().is_terminal() {
        let _ = io::stderr().write_all(b"\n");
    } else if is_terminal() {
        put(b"\n");
    }
}

/// Whether standard output is a terminal.
#[allow(clippy::disallowed_methods)] // asked, not written
pub(crate) fn is_terminal() -> bool {
    use std::io::IsTerminal as _;
    io::stdout().is_terminal()
}

/// Nobody reads standard output any more.
pub(crate) fn reader_gone() -> bool {
    GONE.load(Ordering::Relaxed)
}

/// Why a command stopped early: nobody read its output. It travels as
/// this type and is known by it ([`settle`]) — never by its words.
#[derive(Debug)]
pub(crate) struct ReaderGone;

impl fmt::Display for ReaderGone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("nobody reads standard output any more")
    }
}

impl std::error::Error for ReaderGone {}

/// `Err(ReaderGone)` once nobody reads standard output: for a command
/// whose output is all its work, to stop there (`?`) — the command then
/// ends quietly with [`READER_GONE_EXIT`].
pub(crate) fn still_read() -> eyre::Result<()> {
    if reader_gone() {
        return Err(eyre::Report::new(ReaderGone));
    }
    Ok(())
}

/// From here, what is written is held until [`release`]: a transfer's
/// summary waits for its run's record.
pub(crate) fn hold() {
    state().held.get_or_insert_with(Vec::new);
}

/// Write what is held, in its order, and hold nothing more.
pub(crate) fn release() {
    let held = state().held.take();
    for (stream, bytes) in held.into_iter().flatten() {
        match stream {
            Stream::Out => put(&bytes),
            Stream::Err => {
                let _ = io::stderr().write_all(&bytes);
            }
        }
    }
}

/// The command is over: what is held is written, standard output is
/// flushed, and its ending is the rule above's.
pub(crate) fn settle(result: eyre::Result<ExitCode>) -> eyre::Result<ExitCode> {
    release();
    flush();
    let stopped_unread =
        matches!(&result, Err(error) if error.downcast_ref::<ReaderGone>().is_some());
    if reader_gone() {
        return match result {
            Ok(code) if code == ExitCode::SUCCESS => Ok(ExitCode::from(READER_GONE_EXIT)),
            _ if stopped_unread => Ok(ExitCode::from(READER_GONE_EXIT)),
            other => other,
        };
    }
    let failure = state().failed.take();
    match (failure, result) {
        (Some(error), Ok(code)) if code == ExitCode::SUCCESS => {
            let _ = writeln!(io::stderr(), "blit: cannot write standard output: {error}");
            Ok(ExitCode::from(1))
        }
        (_, result) => result,
    }
}

/// A command line clap did not run — `--help`, `--version`, or one it
/// refused: what clap says, where clap says it, and the status it gives.
/// Help asked for is the command's answer: written on standard output,
/// under the rule above.
pub(crate) fn parse_ended(error: clap::Error) -> ExitCode {
    let printed = error.print();
    if !error.use_stderr() {
        if let Err(error) = printed {
            failed(&mut state(), error);
        }
    }
    ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(1))
}

/// Standard output as an [`io::Write`], for what writes through one. It
/// never fails: what cannot be written is dropped, and the command's end
/// says what became of it ([`settle`]).
pub(crate) struct Stdout;

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        put(buf);
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        put(buf);
        Ok(())
    }

    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> io::Result<()> {
        put_text(args);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        flush();
        Ok(())
    }
}

/// `println!` for a command's answer: standard output, under this
/// module's rule.
macro_rules! outln {
    () => {
        $crate::output::put(b"\n")
    };
    ($($arg:tt)*) => {
        $crate::output::put_line(format_args!($($arg)*))
    };
}

/// `eprintln!` for what is said after a summary: in its order with it.
macro_rules! sayln {
    ($($arg:tt)*) => {
        $crate::output::say_line(format_args!($($arg)*))
    };
}
