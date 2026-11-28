# jobs-watch-other-pass: a transfer ID's failures and log are that pass's own, and the run's other passes are named

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix jobs-watch-other-pass`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A daemon-to-daemon run with a main pass (2 files failed) and a retry pass in which one of them landed: `blit jobs watch HOST <the retry pass's ID>` named the file that pass had landed — `1 file(s) failed …: noread.txt … (the job's log names 2 of the 1 failed file(s))`, exit 1 — and `blit jobs log HOST <that ID>` printed the main pass's log (the sweep's F20).

## Intake
Admitted.

## What
- A daemon keeps one log for each run, participant, role and attempt, and each log's start names its job. Asked by a JOB's ID, the daemon now sends that job's logs alone (asked by a run's ID, every log of the run, as before) — found by that field, never by a log's text.
- The command keeps only a log whose start names the ID asked for, reading past the others: so it is right against an older daemon too.
- When the transfer's run has other passes on that daemon, `jobs log` and `jobs watch` say so: "transfer T is one pass of run R; its other pass(es) on HOST: …; `blit jobs log HOST R` shows every pass".

## Guard proof
- With the real binaries, two daemons: `jobs_lifecycle::a_pass_shows_its_own_failures_and_log_and_names_its_runs_other_passes` (it reproduced the fault at the commit before). The daemon's `a_job_id_is_served_its_own_log_and_a_run_id_every_pass`; the command's `a_log_another_pass_wrote_is_not_the_one_asked_for`.
- The daemon put back: its unit red. Daemon and command both: the route guard and the command's unit red. The note removed: the route guard red. Restored: green.

## Files changed
- `crates/blit-core/src/job_log.rs`, `crates/blit-daemon/src/service/job_logs.rs`, `crates/blit-cli/src/jobs.rs`; the guards.

## Known gaps
- `--json` has no field for a run's other passes; passes no longer among the daemon's recent ones, or still running, are not named.
- With an older daemon the other passes' logs still travel and are read past.
