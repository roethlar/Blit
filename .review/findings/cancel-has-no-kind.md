# cancel-has-no-kind: a cancelled transfer is told as cancelled, by its kind, in one set of words

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cancel-has-no-kind`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
One `blit jobs cancel`, as each place told it: the pushing or pulling command — "session CANCELLED: transfer cancelled via CancelJob" with a source location, exit 1; a daemon-to-daemon command — "delegation ended before summary"; a pull whose daemon had sent everything — "session INTERNAL: transfer transport peer closed"; the daemon's list — "FAILED: cancelled via CancelJob"; its `--json` — no field that says cancelled; `jobs watch` — "FAILED". "CancelJob" is a name from the wire.

## Intake
Admitted.

## What
- **The kind is carried**: the session's `CANCELLED` code, as before; and new, `DelegatedPullError.cancelled` (11), `TransferRecord.cancelled` (19), `TransferError.cancelled` (6). A daemon ends a transfer in one of four kinds (`JobEnd`: done, failed, cancelled, the client hung up) — it told a hang-up from a cancel by comparing words before; that is gone (D-2026-11-24-1).
- **One set of words**, with no wire name: the command that ran the transfer says "blit: the transfer was cancelled on the daemon; before it stopped: N copied, M deleted, K failed" and exits 1, with no error chain and no source location (a typed arm in `main`, beside the kept source's and the unanswered question's); `jobs list HOST` and `jobs watch` say `CANCELLED` — a watch that sees the cancel as it happens too; `--json` has `"cancelled": true`; a detached run its daemon cancelled is recorded cancelled. An empty ID: "a transfer ID is needed".
- Every such line shows a host, an ID and a daemon's words through the one rendering for people.
- **No version is raised** (contract 38, spec 18): every field is additive and none is one a peer must understand — an older command ignores it, and this command with an older daemon is told nothing and says less (below). An older command shows "FAILED: cancelled on the daemon"; this command with an older daemon shows that daemon's own words.

## Guard proof
- Real binaries (`ended_early.rs`): `a_cancelled_push_is_told_cancelled_everywhere` (on Unix to a destination whose name holds an escape sequence: shown escaped in the list and the watch), `a_cancelled_delegated_copy_is_told_cancelled`, `a_cancelled_pull_is_told_cancelled`, `a_watch_that_sees_the_cancel_says_cancelled`. Units: `job_logs::a_cancel_is_told_by_its_kind`, `job_record::a_detached_run_its_daemon_cancelled_is_recorded_cancelled`.
- `a_cancel_beside_a_live_row_is_said_whole` (Linux, a pseudo-terminal) is a regression check, not a proof: the line is said after the display is gone, and no small mutation tears it.
- The agent's mutation: `main`'s arm for a cancel disabled — three red (an error chain and a source location).
- The working agent's own: a daemon's list saying of no transfer that it was cancelled — `a_cancelled_push_is_told_cancelled_everywhere` red. Restored: green.

## Files changed
- `crates/blit-core/proto/blit.proto`, `transfer_session/mod.rs`, `job_record.rs`, `transfers/`; `crates/blit-daemon/src/job_logs.rs`, `active_jobs.rs`, `service/`; `crates/blit-cli/src/main.rs`, `jobs.rs`, `run_log.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **The exit status of a cancelled transfer is 1**, as any failure's; a status of its own goes to the owner with the exit numbers (the batch's sixth question).
- Three lines of `jobs watch` and `jobs cancel` still print a daemon's ID and words as they are (`jobs-daemon-words-raw`, admitted with this landing).
