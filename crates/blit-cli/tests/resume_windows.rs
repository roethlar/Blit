//! TRANSFER_RULINGS T3, comparing is bounded, with the real binaries and a
//! daemon: a resume compares what stands at the destination a window of
//! hashes at a time, and stops where a window shows it is not the file's.
//! The diagnostics counter file says what was hashed — on a pull this end
//! is the destination and counts each window it hashed
//! (`resume_dest_hashed_blocks`); on a push it is the source and counts the
//! hashes it was sent and the blocks it hashed of its own
//! (`resume_source_*`) — and the summary what was sent. Every system.

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

mod common;
use common::{run_with_timeout, TestContext};

const MIB: usize = 1024 * 1024;
/// The fixture: 48 blocks of the default 1 MiB block — three of the first
/// window's 16.
const BLOCKS: usize = 48;
const FIRST_WINDOW: u64 = 16;

fn source_bytes() -> Vec<u8> {
    (0..BLOCKS * MIB)
        .map(|i: usize| (i.wrapping_mul(2_654_435_761) >> 15) as u8)
        .collect()
}

/// Bytes that match no block of the source.
fn other_bytes() -> Vec<u8> {
    (0..BLOCKS * MIB)
        .map(|i: usize| (i % 239) as u8 ^ 0x3C)
        .collect()
}

/// What stands at the destination, of a time other than the source's, so
/// the file is sent.
fn stand(at: &Path, bytes: &[u8]) {
    fs::write(at, bytes).unwrap();
    std::fs::set_times(
        at,
        std::fs::FileTimes::new()
            .set_modified(blit_core::wire_metadata::system_time_of(1_600_000_000)),
    )
    .unwrap();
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

/// `blit copy --resume --json <src> <dst>` with the counter file.
fn resume_copy(ctx: &TestContext, src: &str, dst: &str, counters: &Path) -> Output {
    let mut cmd = ctx.cli();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.args(["copy", "--yes", "--json", "--resume", src, dst]);
    let output = run_with_timeout(cmd, Duration::from_secs(120));
    assert!(output.status.success(), "{}", said(&output));
    output
}

/// A pull: what stands at this end's name is hashed a window at a time, as
/// the daemon asks; the result is the source byte for byte.
fn pull_onto(standing: &[u8]) -> (Output, u64) {
    let ctx = TestContext::new();
    let data = source_bytes();
    fs::create_dir_all(ctx.module_dir.join("src")).unwrap();
    fs::write(ctx.module_dir.join("src/f.bin"), &data).unwrap();
    let dest = ctx.workspace.join("dest");
    fs::create_dir_all(&dest).unwrap();
    stand(&dest.join("f.bin"), standing);
    let counters = ctx.workspace.join("counters");
    let src = format!("127.0.0.1:{}:/test/src/", ctx.daemon_port);
    let output = resume_copy(&ctx, &src, &format!("{}/", dest.display()), &counters);
    assert_eq!(
        fs::read(dest.join("f.bin")).unwrap(),
        data,
        "{}",
        said(&output)
    );
    let hashed = counted(&counters, "resume_dest_hashed_blocks");
    (output, hashed)
}

/// A push: the daemon hashes what stands there as this end asks.
fn push_onto(standing: &[u8]) -> (Output, u64, u64, u64) {
    let ctx = TestContext::new();
    let data = source_bytes();
    let src = ctx.workspace.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("f.bin"), &data).unwrap();
    fs::create_dir_all(ctx.module_dir.join("dst")).unwrap();
    stand(&ctx.module_dir.join("dst/f.bin"), standing);
    let counters = ctx.workspace.join("counters");
    let dst = format!("127.0.0.1:{}:/test/dst/", ctx.daemon_port);
    let output = resume_copy(&ctx, &format!("{}/", src.display()), &dst, &counters);
    assert_eq!(
        fs::read(ctx.module_dir.join("dst/f.bin")).unwrap(),
        data,
        "{}",
        said(&output)
    );
    (
        output,
        counted(&counters, "resume_source_hashes_received"),
        counted(&counters, "resume_source_hashed_blocks"),
        counted(&counters, "resume_source_compared_blocks"),
    )
}

/// What stands there is not the file's: its first window shows it, and no
/// block past that window is hashed at either end; the file is sent whole,
/// as a fresh copy sends it, and no more.
#[test]
fn a_partial_whose_first_window_is_not_the_files_is_hashed_no_further() {
    let standing = other_bytes();
    let (output, hashed) = pull_onto(&standing);
    assert_eq!(
        hashed,
        FIRST_WINDOW,
        "pull: the destination hashed one window\n{}",
        said(&output)
    );
    assert_eq!(sent(&output), (BLOCKS * MIB) as u64, "pull: sent whole");

    let (output, received, own, compared) = push_onto(&standing);
    assert_eq!(
        received,
        FIRST_WINDOW,
        "push: one window was sent\n{}",
        said(&output)
    );
    assert_eq!(
        own, FIRST_WINDOW,
        "push: the source hashed one window of its own"
    );
    assert_eq!(compared, FIRST_WINDOW);
    assert_eq!(sent(&output), (BLOCKS * MIB) as u64, "push: sent whole");
}

/// What an interrupted copy leaves — the source's first three quarters:
/// compared to their end, and only the missing quarter is sent.
#[test]
fn a_partial_that_is_the_sources_beginning_sends_only_its_missing_quarter() {
    let data = source_bytes();
    let standing = &data[..BLOCKS * 3 / 4 * MIB];
    let (output, hashed) = pull_onto(standing);
    assert_eq!(
        hashed,
        (BLOCKS * 3 / 4) as u64,
        "pull: all of it hashed\n{}",
        said(&output)
    );
    assert_eq!(
        sent(&output),
        (BLOCKS / 4 * MIB) as u64,
        "pull: the missing quarter"
    );

    let (output, received, own, compared) = push_onto(standing);
    assert_eq!(received, (BLOCKS * 3 / 4) as u64, "push\n{}", said(&output));
    assert_eq!(
        own, received,
        "push: the source hashed what it compared, no more"
    );
    assert_eq!(compared, received);
    assert_eq!(
        sent(&output),
        (BLOCKS / 4 * MIB) as u64,
        "push: the missing quarter"
    );
}
