# cr-jlr1-5: the no-room guards make the write fail whatever the filesystem

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-jlr1-5`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"On APFS, a successful clone skips the retry assertions, so the fixture should force a failing write."

## Intake
Admitted (ci-macos-clone-no-room's fix stood the guards down where a copy is a clone).

## What
The file that is to fail is served by the test's daemon and pulled: its bytes arrive over the wire and are written by the size-limited command, so no clone can be made on any filesystem. The stand-down (`met_no_limit`) is gone. Both guards pull over the control stream (`--force-grpc`), since over the data plane this failure ends the whole session — a fault of its own, below.

## Guard proof
- `an_ignore_existing_run_leaves_no_partial_for_a_retry_to_write_over`, `a_retry_writes_where_the_run_it_retries_wrote`: with the limit taken away both are red (exit 0 where 2 is due) — nothing is left to stand down; with it, `job_retry` 18 of 18 on tmpfs and on Btrfs.

## Files changed
- `crates/blit-cli/tests/job_retry.rs`.

## Known gaps
- On APFS itself: the next macOS CI run. The guards stay Unix's (`ulimit -f`).
- **Found by the agent, a fault of the product, to be admitted on its own**: a pull over the data plane ends the whole session when one file's write fails — `session INTERNAL: receiving : writing …/big.bin: writing received bytes to disk: File too large`, exit 1 — where a local copy, or the same pull over the control stream, fails that one file, exit 2 (`sink.rs`, `write_from`: "stays fatal"). One survivable error ends a run (D-2026-07-09-1).
