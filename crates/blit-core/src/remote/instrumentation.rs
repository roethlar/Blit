//! Diagnostics instrumentation hooks for remote byte-path assertions.
//!
//! These hooks are inert unless a counter file path has been installed
//! via [`set_counter_path`]. The path is installed by the `blit` CLI
//! from the global `--diagnostics-counter-file <PATH>` flag at startup,
//! before any RPC fires.
//!
//! audit-l39 (2026-06-04): pre-0.1.1 this module read the
//! `BLIT_TEST_COUNTER_FILE` env var instead of the CLI flag. Env vars
//! are out for app + diagnostic config per owner directive; the
//! integration tests (`crates/blit-cli/tests/remote_remote.rs`) and
//! the operator bench script (`scripts/bench_remote_remote.sh`) now
//! pass `--diagnostics-counter-file PATH` explicitly. The CLI flag
//! is marked `hide_short_help = true` so it's hidden from the short
//! `-h` summary (de-emphasized for operators who don't need it) but
//! still appears in the full `--help` output where troubleshooting
//! flags belong — diagnostics-discoverable, not advertised.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// CLI-installed diagnostics counter file path. Set once at startup
/// by `blit-cli`'s main when `--diagnostics-counter-file` is supplied;
/// `None` otherwise (and `record` is a no-op).
static COUNTER_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Install the diagnostics counter file path. Called by the CLI from
/// `main` after parsing `Cli`. A second call is silently ignored — the
/// path is installed once per process.
pub fn set_counter_path(path: PathBuf) {
    let _ = COUNTER_PATH.set(path);
}

/// cr-fix2-2 diagnostics: an upper bound on how many requested-but-
/// unscanned paths a retry scan NAMES on `ManifestComplete.scan_failures`
/// (the rest are counted as dropped). Production has no cap beyond the
/// wire budget; the CLI's hidden `--diagnostics-scan-failure-name-cap`
/// installs one so an integration test can force the unnamed-remainder
/// path without a megabyte of paths. Installed once per process.
static SCAN_FAILURE_NAME_CAP: OnceLock<usize> = OnceLock::new();

pub fn set_scan_failure_name_cap(cap: usize) {
    let _ = SCAN_FAILURE_NAME_CAP.set(cap);
}

pub fn scan_failure_name_cap() -> Option<usize> {
    SCAN_FAILURE_NAME_CAP.get().copied()
}

fn record(event: &str, value: u64) {
    let Some(path) = COUNTER_PATH.get() else {
        return;
    };
    append_counter(path, event, value);
}

/// One `<event> <value>` line appended to the counter file at `path`, in
/// ONE write of the whole line with its newline (perf-history-append-two-
/// writes: `writeln!` wrote the event, the space, the value and the newline
/// apart, and the data plane's streams record at once, with no lock between
/// them — one line could take another's pieces). What one appending write
/// promises: `perf_history::append_record_line`.
fn append_counter(path: &Path, event: &str, value: u64) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{event} {value}\n").as_bytes());
    }
}

/// ssc-6: one line per end-of-run retry pass (`retry_pass <k>`), so a
/// test can count passes without timing the run.
pub fn record_retry_pass(pass: u64) {
    record("retry_pass", pass);
}

/// ssc-6: the wait the retry loop was asked to honour before a pass
/// (`retry_wait_seconds <n>`), recorded whether or not the diagnostics
/// switch replaced the real sleep.
pub fn record_retry_wait_seconds(seconds: u64) {
    record("retry_wait_seconds", seconds);
}

/// retry-not-on-refused: one line per rerun of the whole transfer under
/// `--retry` (`transfer_retry <n>`), so a test counts attempts without
/// timing the run or reading its messages.
pub fn record_transfer_retry(attempt: u64) {
    record("transfer_retry", attempt);
}

pub(crate) fn record_cli_data_plane_outbound_bytes(bytes: u64) {
    if bytes > 0 {
        record("cli_data_plane_outbound_bytes", bytes);
    }
}

/// TRANSFER_RULINGS T3: a local `--resume` finished by a clone — a reflink
/// of `bytes` of the source into the partial, no byte of them moved
/// (`resume_clone <bytes>`), so a test names the primitive by its counter.
#[cfg(target_os = "linux")]
pub(crate) fn record_resume_clone(bytes: u64) {
    record("resume_clone", bytes);
}

/// TRANSFER_RULINGS T3: the system refused a resume's clone before it
/// changed anything (`resume_clone_refused <errno>`; 0 where the source is
/// shorter than one block), and the partial was compared instead.
#[cfg(target_os = "linux")]
pub(crate) fn record_resume_clone_refused(errno: i32) {
    record("resume_clone_refused", u64::from(errno.unsigned_abs()));
}

/// TRANSFER_RULINGS T3: a local `--resume` that compared — the `windows` it
/// compared in, the blocks it `compared` and `reused`, the bytes it wrote
/// of the blocks that differed, and the `rest` it copied as a fresh copy
/// does once it stopped comparing (`resume_local_windows <n>`, …).
pub(crate) fn record_resume_local(
    windows: u64,
    compared: u64,
    reused: u64,
    written: u64,
    rest: u64,
) {
    record("resume_local_windows", windows);
    record("resume_local_compared_blocks", compared);
    record("resume_local_reused_blocks", reused);
    record("resume_local_written_bytes", written);
    record("resume_local_rest_bytes", rest);
}

/// TRANSFER_RULINGS T3, a resume's flush: a resumed file that was written to
/// was flushed to disk before it was brought to its length (`resume_flush 1`,
/// one line a file; locally, and at the destination of a wire resume).
pub(crate) fn record_resume_flush() {
    record("resume_flush", 1);
}

/// TRANSFER_RULINGS T3: a resumed file's comparing at its SOURCE, once it
/// ended — the `windows` of hashes compared, the `received` hashes (each
/// 32 bytes on the wire), the source's own blocks `hashed`, the blocks
/// `compared` and those `reused` (`resume_source_windows <n>`, …).
pub(crate) fn record_resume_source(
    windows: u64,
    received: u64,
    hashed: u64,
    compared: u64,
    reused: u64,
) {
    record("resume_source_windows", windows);
    record("resume_source_hashes_received", received);
    record("resume_source_hashed_blocks", hashed);
    record("resume_source_compared_blocks", compared);
    record("resume_source_reused_blocks", reused);
}

/// TRANSFER_RULINGS T3: one window of a resumed file's hashes its
/// DESTINATION made and sent — the blocks of what stands there it hashed
/// (`resume_dest_hashed_blocks <n>`, one line a window).
pub(crate) fn record_resume_dest_window(hashed: u64) {
    record("resume_dest_hashed_blocks", hashed);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// perf-history-append-two-writes: the data plane's streams record at
    /// once. Eight writers on handles of their own, thousands of lines each:
    /// afterwards every line is one writer's whole `<event> <value>`, and
    /// none is lost. Through `writeln!` the event, the space, the value and
    /// the newline went out apart, and the pieces of two lines mixed.
    #[test]
    fn counters_at_once_never_tear_a_line() {
        const WRITERS: usize = 8;
        const LINES: usize = 4000;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("counters");
        std::thread::scope(|scope| {
            for w in 0..WRITERS {
                let path = &path;
                scope.spawn(move || {
                    let event = format!("writer_{w}");
                    for value in 0..LINES {
                        append_counter(path, &event, value as u64);
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let mut seen = vec![vec![false; LINES]; WRITERS];
        let mut torn = Vec::new();
        for line in text.lines() {
            let parsed = line.split_once(' ').and_then(|(event, value)| {
                let writer = event.strip_prefix("writer_")?.parse::<usize>().ok()?;
                Some((writer, value.parse::<usize>().ok()?))
            });
            match parsed {
                Some((w, v)) if w < WRITERS && v < LINES && !seen[w][v] => seen[w][v] = true,
                _ => torn.push(line),
            }
        }
        assert!(
            torn.is_empty(),
            "{} lines are not one whole line, the first: {:?}",
            torn.len(),
            torn[0]
        );
        let lost = seen.iter().flatten().filter(|seen| !**seen).count();
        assert_eq!(lost, 0, "lines lost");
    }
}
