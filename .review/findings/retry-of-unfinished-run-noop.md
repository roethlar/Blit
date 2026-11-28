# retry-of-unfinished-run-noop: the retry of a run that did not reach its end runs it again; a mirror's as a copy that deletes nothing

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix retry-of-unfinished-run-noop`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit jobs retry ID` of a cancelled push with 19 of 20 files unsent: "Job ID failed no files; nothing to retry.", exit 0. The same for a cancelled pull, a cancelled detached run (13 unsent), a cancelled `move` (its source whole), and a pull `move` stopped by Ctrl-C while it removed its source (129,083 source files left).

## Intake
Admitted.

## What
- **A record says whether its run reached its end** (`RunRecord.reached_end`, written by this build as a run closes). A record from before is read by its outcome and its account, never by its words: an `ok` run did; a `failed` one did when it counted or named a file that failed, and stopped before its end when it counted none; a cancelled, interrupted or detached one did not.
- **"Nothing to retry" is said only of a run that reached its end and failed nothing.** The retry of one that did not says so first — "blit: job ID did not finish (it was cancelled); its retry runs the copy again" — and runs it again with its own options, as a new run of that job: its compare sends what did not land.
- **A `move`'s is the move again** (it removes its source only once everything has landed). A detached run's detaches again.
- **A `mirror`'s is a copy: it deletes nothing** — the manual's rule for every retry of a mirror — and says that the mirror did not finish, that its deletions were not made or not all of them, and how to make them: the mirror itself, run again with the options it had (`blit jobs save ID NAME`, then `blit jobs run NAME`).
- **Changed twice on the way.** The agent's first build ran an unfinished mirror again WITH its deletions; the working agent had that changed (a retry that deletes is the one surprise a retry must never spring). Its second build named `blit mirror SRC DST` for the deletions — a mirror made up from the run's two paths, without its filters or what it may delete: another mirror, deleting by other rules. The working agent mended the words to name the run itself, and the guard now does what the words say.

## Guard proof
- Real binaries (`crates/blit-cli/tests/ended_early.rs`): `the_retry_of_a_cancelled_push_runs_it_again`; `the_retry_of_a_cancelled_move_is_the_move_again` (the source kept by the cancel, gone after the retry); `the_retry_of_a_cancelled_mirror_copies_and_deletes_nothing` — a file only the destination holds is still there after the retry, the words are said, the retry's record is a copy with nothing deleted, no escape sequence of a hostile source name reaches the terminal, and then `jobs save` and `jobs run`, as the words say, make the mirror's deletion; `the_retry_of_a_run_whose_daemon_was_gone_runs_it_again`. Unit: `job_record::a_record_says_whether_its_run_reached_its_end`.
- The agent's mutations: an unfinished mirror retried as a mirror (the destination's file deleted); the mirror's words removed — each red.
- The working agent's own, on the stacked tree: every run taken for one that did not reach its end — twelve of the eighteen guards of a finished run's retry (`tests/job_retry.rs`) red. The mirror's words naming a mirror made up from its two paths — the mirror guard red. Restored: green.

## Files changed
- `crates/blit-core/src/job_record.rs`; `crates/blit-cli/src/jobs.rs`, `run_log.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A run made with `--ignore-existing` whose command was killed in the middle of a file** leaves that file half written, and its retry — like the same command typed again — keeps it, as `--ignore-existing` keeps a file "in any state". A cancel, a lost connection and a failed write remove what they were writing; a killed command cannot. With the owner (the batch's twenty-second question, which says of a half-written file that "the next run copies it again": not so under `--ignore-existing`).
- A record of this build read by an OLDER blit (after a downgrade) is skipped with a warning: a run's record refuses fields it does not know.
- The retry is exit 0 when its copy lands, though the mirror's deletions are still to be made; it says so.
- One test of this file failed once while the agent worked and passed in five runs alone and in every suite since (`the_retry_of_a_run_whose_daemon_was_gone_runs_it_again`: a port picked and then bound is the inferred cause). A watch item.
