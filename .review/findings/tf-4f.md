# tf-4f: a run that exited 2 for what it did not carry was recorded ok

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-4f: a run that left what it did not carry is recorded…`)
**Reviewer**: none — found by the working agent's check of slice 4 (thirteen scenarios by hand), fixed by the Opus 5.5 agent that built the slice before it landed; for the next openreview.

## Symptom
`blit copy src/ dst/` with a FIFO and a link: exit 2, and `blit jobs list` said `ok (2 copied, …, not carried: 4 (2 link, 2 FIFO))`; `--json` said `"outcome": "ok"`. One run, two answers.

## Fix
- One rule, `job_log::Outcome::of_an_ended_run(files_failed, not_carried)`: `ok` only when nothing failed and nothing was left; else `failed`, its detail "N file(s) failed", "not carried: …", or both. No outcome was added to the vocabulary.
- Read by this machine's record (a dry run's too), the daemon's job log, a waiting `--detach` run settled from its job's record, `blit jobs list HOST`, `blit jobs watch` and the watch's exit. `TransferComplete.not_carried` (7) carries the counts to a live watch. `TransferRecord.ok` keeps its meaning — the job ran to its end — as it does for failed files.
- `blit jobs retry` of a run that failed nothing and left what it did not carry says so, and that a retry cannot carry them; exit 0, a retry with nothing to retry.

## Guard proof
- `a_run_that_did_not_carry_everything_is_recorded_as_it_exits_on_every_route` (the record, its JSON, the row, the daemon's list, the log's end, the retry, failed files with it, a dry run); `a_detached_job_that_did_not_carry_everything_did_not_succeed`; unit tests of the rule and each reader.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations, one for each place the rule is read (nine): all red.
- **The working agent's own**: with `tf-4a`'s.

## Files changed
- `crates/blit-core/src/job_log.rs`, `job_record.rs`, `proto/blit.proto`; `crates/blit-cli/src/jobs.rs`, `run_log.rs`; `crates/blit-daemon/src/` (`job_logs.rs`, `service/core.rs`); tests.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`.

## Known gaps
- A daemon's JSON row keeps `"ok": true` for such a job, as for one whose files failed; `not_carried` and `files_failed` say why it did not succeed.
