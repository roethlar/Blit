# move-refusal-late: a move refuses a source it cannot remove before it asks, saves or copies

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix move-refusal-late`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased onto `tr-t2` and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`printf 'y\n' | blit move ./c/f21/ro/src ./c/f21/dst`, the source's parent read-only: the question was asked, the file copied, `src/a.txt` removed and `src` left — exit 1, `cannot remove './c/f21/ro/src': Permission denied; 1 entries were removed`. And `blit move -y --save f21job LINK DST` printed `saved job f21job…` and then refused the link (the sweep's F21).

## Intake
Admitted — the rule of cr-r46-6, where it can be told beforehand.

## What
- What a local move can tell before it copies is refused before the question is asked, before a job is saved and before a run is recorded: the refusals that existed (a source that is a link, `..`, a filesystem's root) moved there, for the local and push routes.
- One more is told: **a source that sits in a directory this user may not write** — its name could never be removed. Asked of the system itself (so permissions and access lists are both counted); **on Linux only**. "source 'X' cannot be removed once it is copied: it is in 'P', which you may not write, and a move removes its source by its name there. Nothing was copied. Copy it instead, or make 'P' writable first".
- A source that is a dangling link now gets the link's refusal before the question, where it got "source path does not exist" after it; a `--save` of a move that is refused saves no job.

## Guard proof
- With the real binary: `a_move_from_a_directory_it_may_not_write_is_refused_before_the_question` (local and push, `./ro/src` and `./ro/src/`; Linux; stands down when run as a privileged user), `a_move_of_a_source_it_cannot_remove_saves_no_job_and_asks_nothing`. Unit: `the_move_dispatch_refuses_a_source_it_cannot_remove_before_its_question`.
- The check never refusing: red, with the measured fault. No refusal before the save: red (`saved job f21job…`). The call before the question removed: red. Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/mod.rs`, `crates/blit-core/src/moved.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **Left to fail after the copy, as before**: a source on a filesystem mounted read-only; a sticky directory holding another user's entry; anything below the source; and a source on a daemon (a pull, daemon to daemon) — refusing that beforehand needs the daemon to refuse when the session opens, as it does for a read-only module (cr-r50-3).
- **macOS and Windows do not make the new check** (it cannot be run there): a move from a directory the user may not write still copies first on those systems.
