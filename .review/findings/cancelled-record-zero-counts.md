# cancelled-record-zero-counts: a run that ends early records, and says, what it had done by then

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cancelled-record-zero-counts`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A push cancelled after its first file had landed: `jobs list` — "(0 copied, 0 deleted, 0 failed)"; the destination holds the file whole. A pull with six landed: "0 copied". A `mirror` cancelled in its delete pass: the daemon's log has 3 copied and 60,335 deleted; the record says zeros. A detached run cancelled the same way is recorded rightly.

## Intake
Admitted.

## What
- **The destination's account travels with a cancel**: `AccountSoFar` (files and bytes copied, entries deleted, files failed) on `SessionError` (field 9) and on `DelegatedPullError` (10); a daemon's own record of a transfer gains what it deleted (`TransferRecord` 18). A daemon counts deletions and failures on its destination lane as they happen.
- **At the command** the run's log tallies what the run did from the events a finished run's summary comes from (`EventTally`), by each entry's EXACT name — a failure is cleared only when that name lands later, never its twin of the same text. A run that ends early closes its record with that account where the destination is here (a pull, a local run), with the daemon's where the daemon said it (a cancelled push, a delegated copy), and with `counts_not_known` where neither can be had (a push whose connection was lost).
- **It is said as the command ends**: "blit: before it stopped: N copied, M deleted, K failed", or "blit: what landed before it stopped is not known"; `jobs list` shows the same.
- **No version is raised** (contract 38, spec 18): every field is additive and none is one a peer must understand — an older command ignores it, and this command with an older daemon is told nothing and says less (below). An older command records a cancelled push as before; this command with an older daemon gets no account and says "not known".

## Guard proof
- Real binaries (`ended_early.rs`): `a_cancelled_push_records_what_landed`, `a_cancelled_pull_records_what_landed`, `a_cancelled_delegated_copy_records_what_landed`, `a_push_whose_connection_was_lost_says_what_landed_is_not_known`. Units: `run_log::a_closing_log_tallies_what_its_run_did` (with two names of one text: one fails, one lands), `job_record::a_log_with_no_summary_gives_the_account_its_lines_give`, `active_jobs::the_destination_lane_counts_deletions_and_failures_as_they_happen`.
- The agent's mutation on the ported tree: the tally keyed by text alone — the twin case red.
- The working agent's own: a daemon's cancel carrying no account — `a_cancelled_push_records_what_landed` red (the pull's account is its own, and the delegated copy's travels in its own message). Restored: green.

## Files changed
- `crates/blit-core/proto/blit.proto`, `run_log.rs`, `job_record.rs`, `transfer_session/mod.rs`, `transfers/`, `remote/`; `crates/blit-daemon/src/active_jobs.rs`, `service/core.rs`, `service/delegated_pull.rs`, `recents_store.rs`; `crates/blit-cli/src/run_log.rs`, `jobs.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- A push whose connection is lost records "not known"; it does not ask the daemon afterwards.
- The SOURCE daemon of a cancelled daemon-to-daemon copy records "FAILED: peer closed before TransferSummary".
- A daemon's list of recent transfers, kept on disk, gains two fields an older daemon reads past.
