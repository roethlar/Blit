# ci-win-resume-partial: a resumed write dropped with a write in flight marks its partial through a second handle

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-win-resume-partial: a resumed write dropped with a wr…`)
**Reviewer**: none — CI's Windows job, run 46295765580 (`99032534`); read to its cause from CI's log by an Opus 5.5 agent, which was stopped by the owner before its report: the commit and its message are its; checked and landed by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
CI, Windows (`sink.rs:15551`): "range end index 524288 out of range for slice of length 0" — the test's look found the partial other than it must be.

## Cause
Under `--resume`, a record dropped in mid-file keeps its partial, marked unfinished (one byte longer than its source). tokio's `File::write_all` returns once the bytes are handed to the blocking pool, so a record dropped after a write still has that write in flight: `Drop` cannot wait for it, and the handle cannot be taken back. Without the handle, `keep_own_partial` marked the NAME only while it held the file the write made — told by the file's identity, which is `None` off Unix. So on Windows the partial was not marked at all, and was left at what the write left.

## What a Windows user met
A copy with `--resume` cut while a file was being written — cancelled, the connection lost, a stall — could leave that file's partial unmarked: half a file that the next run's comparison has nothing to tell from a finished one of that size and time. (Linux and macOS told it by the file's identity.)

## Fix
The writer of a write that keeps what it wrote holds a second handle to the very file it made (`try_clone`, taken where the file is claimed), dropped once its own handle is back; a record dropped with a write in flight marks its partial through it — never through the name. Writes that remove what they made take no second handle.

## Guard proof
- `a_resumed_write_ended_early_keeps_its_partial_marked_unfinished`, and the resume guards around it, here.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2965 passed over 93 binaries where master's was 2959 over 93.
- **Not run on Windows**: no Windows machine can be reached. The cause is argued from CI's log and the code; CI after the next push is the proof. What CI must show: the test passes on Windows.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`.

## Known gaps
- One more file handle for the length of each resumed write. The agent wrote no mutation record for it before it was stopped.
