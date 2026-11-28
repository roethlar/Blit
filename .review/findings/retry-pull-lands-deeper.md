# retry-pull-lands-deeper: a command tried again writes where its first attempt did

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix retry-pull-lands-deeper`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased onto `tr-t2` and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit copy --retry 1 --wait 3 H:/m/f12/src ./c/f12dst`, `./c/f12dst` not there, the daemon stopped in mid-transfer and started again within the wait: attempt 1 wrote into `./c/f12dst/`; attempt 2 printed `starting copy … -> ./c/f12dst/src`, wrote the whole tree under `c/f12dst/src/` beside the first attempt's files, and the run ended `Pull complete`, exit 0 (the sweep's F12).

## Intake
Admitted. Where a run puts its files is decided once: the first attempt made the destination, and the second read that as "an existing directory".

## What
- The destination is settled once, when the command starts — before anything is refused, saved or attempted (`transfers::settle_destination`, from `run_command`) — and every later reading takes that one answer: each `--retry` attempt, each part of a retry, the question, and the `starting …` line, which is now the same on every attempt.
- Route by route: a pull had the fault; a local copy asks the disk the same way and is mended by the same change; a push and a daemon-to-daemon transfer never ask a disk about a remote destination and had none. `copy`, `mirror`, `move` and `blit jobs run` all pass through the one place; `blit jobs retry` takes the answer from the run it retries, as before; the retry PASSES inside one run never resolved again.

## Guard proof
- With the real binaries (`crates/blit-cli/tests/retry_whole_transfer.rs`, Unix): `a_pull_tried_again_after_a_cut_writes_where_its_first_attempt_did` — a relay in the test slows the first attempt and resets it once the destination holds an entry: exit 0, exactly one rerun, no `dst/src`, every file whole, two identical `starting` lines. Unit: `a_destination_settled_before_it_is_made_is_read_after`.
- The settling taken out — the agent's mutation, three runs in three, and the working agent's own on the rebased tree: the guard red, with the measured fault. Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/mod.rs`, `main.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- The local route cannot be cut off in a test: it is guarded by the unit alone.
- Found beside it: the question (`mirror`, `move`) is asked again on every `--retry` attempt (`retry-asks-again`, admitted beside this batch); a connection closed in the middle of a message is not tried again (`retry-not-on-mid-frame-loss`).
- Not run on Windows or macOS.
