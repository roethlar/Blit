# jobs-list-raw-paths: blit jobs list and blit jobs log show every text of a job on one line, as a note is shown

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix jobs-list-raw-paths`)
**Reviewer**: none — met by a fixing agent and confirmed by the working agent, 2026-11-27; fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
On the build before `lj-notes`: `blit copy --save x $'a\n  forged  mirror  /home -> /dev/null/' dst/`, then `blit jobs list` showed `  forged  mirror  /home -> /dev/null/ -> …/dst/` as a line of its own.

## Intake
Admitted.

## What
- The function that shows a note safely on one line (now `shown_text`) is applied to every text of a job that `blit jobs list` and `blit jobs log` show to people: a run's ID, verb, source, destination and detail; a detached run's daemon and job; a saved job's name, verb, source and destination, and the error of one that cannot be read; each line of a log; and, with HOST, a daemon's version, modules, transfer IDs, paths, peers and statuses. `--json` keeps the exact text everywhere.

## Guard proof
- `crates/blit-cli/tests/jobs_list_paths.rs` (Unix): `a_jobs_texts_are_shown_on_one_line_in_jobs_list_and_jobs_log` (the finding's own source), `a_daemons_job_is_shown_on_one_line_in_jobs_list_host`.
- A run's source shown raw, and a daemon's path: both red ("a line of its own"). A saved job's row raw: red. A log's lines raw: red. Restored: green. Two of the agent's commits as one (the second let the guard file compile for Windows).

## Files changed
- `crates/blit-cli/src/jobs.rs`, `run_log.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Shown raw still, listed not changed: the `starting copy SRC -> DST` line; `blit jobs watch`'s lines; a failed file's name in a summary (its own, lossy rule: control characters become a replacement mark, and the marks that reorder text pass through). `ls`, `du`, `find` and `rm` print names as their namesakes do, by design.
