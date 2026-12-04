# ci-win-stack-budget: a session's poll frames made small again

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-win-stack-budget: a session's poll frames made small …`)
**Reviewer**: none — CI's Windows job, run 46295765580 (`99032534`); read to its cause from CI's log by an Opus 5.5 agent, which was stopped by the owner before its report: the commit and its message are its; checked and landed by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
CI, Windows, run 46295765580: `thread 'stack-budget' (…) has overflowed its stack`, `STATUS_STACK_OVERFLOW`, after `running 3 tests` in `crates/blit-core/tests/stack_budget.rs`. It passed on Linux and macOS.

## Cause
The guard runs each session on a thread of 256 KiB. Measured on Linux (debug, the smallest stack each session fits): 256 / 240 / 224 KiB (a local mirror; a pull on the in-stream carrier; a pull on the data plane) at `b9cf859c`, against 224 / 224 / 208 at the last commit Windows CI passed. A debug build gives every temporary of a function its own place in the function's frame, so a poll frame grows with the code in the function: the destination's receive loop was 74 KB, the source's send half 69 KB and 33 KB, and each next session layer was laid out in its caller's frame before it was boxed. Windows' debug frames are larger than Linux's, and went over first.

## Fix
- `transfer_session::boxed_apart`: a future built and boxed in a frame of its own; each session layer builds the next through it.
- The destination's receive loop handles each larger frame (a manifest entry, a file's begin, a block, a shard's header, …) in a boxed future of its own; the source's send half runs its walk, the manifest's end, the payload phase and the close each in one.
- The same code in the same order; only where its temporaries live. After: 164 / 152 / 152 KiB. **The budget is unchanged.**

## What a Windows user met
Nothing, by the agent's reading: the guard holds a session alone to 256 KiB, the real debug binary's main thread (1 MiB) ran every guarded shape in the same CI run (`main_thread_stack_budget`: passed on Windows), and a release build's frames are a fraction of a debug build's.

## What it costs (a boxed future for each manifest entry is an allocation for each)
Measured by the working agent against master before it landed (release builds, Btrfs, base and head alternating, medians of five; the machine was not quiet — a 1-minute load of 6 to 18, the measurement's own included): 500,000 files — a first copy 5082 → 5123 ms between local paths, 5555 → 5597 pushed, 5577 → 5569 pulled; nothing to do 1888 → 1907, 2374 → 2410, 2216 → 2222. 46,000 files — a first copy 455 → 435, 472 → 480, 469 → 476; nothing to do 182 → 188, 225 → 235, 309 → 214 (the base's pulled runs were split 206–361). At most about one in a hundred, inside the runs' spread on every row: taken as the price of a session that fits its stack on Windows.

## Guard proof
- `tests/stack_budget.rs` itself, at the unchanged budget; the smallest stack each session fits, before and after, measured by the agent.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2965 passed over 93 binaries where master's was 2959 over 93.
- **Not run on Windows**: no Windows machine can be reached. The cause is argued from CI's log and the code; CI after the next push is the proof. What CI must show: `stack_budget` passes on Windows.

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs`, `local.rs`; `tests/stack_budget.rs` (its note).

## Known gaps
- The margin on Windows is not known in bytes: only that Linux went from 256 to 164 KiB of 256.
