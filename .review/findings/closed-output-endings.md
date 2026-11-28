# closed-output-endings: a command whose output nobody reads ends quietly with 141, and a transfer's record is written before its summary

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix closed-output-endings`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Into a reader that closes at once: a crash report and exit 101 from `copy`, `find --json`, `list-modules`, `check`, `completions`, `profile`, `diagnostics dump`; `Error: Broken pipe`, exit 1, from `jobs list`, `du`, `df`, `jobs log`; exit 141 from `find`; exit 0 from `ls`. And a local transfer that died so was missing from `blit jobs list`, and could not be retried, though its files landed (the sweep's F9, F28).

## Intake
Admitted. The rule a user would guess is the system's tools': a command ends quietly when nobody is reading.

## What
- **One writer.** Everything the command writes on standard output goes through one module (`crates/blit-cli/src/output.rs`); a lint refuses `println!` in the crate and another refuses the standard output handle anywhere else, so a line added later cannot go round it. `--help` and `--version` go through it too. That nobody is reading is told by the error's kind, never its words.
- **141.** A command whose reader has gone, and which otherwise did what it was asked, exits 141 — what a shell shows for a command the broken-pipe signal ended — and says nothing. **A command that failed for a reason of its own keeps its own status and message**: a transfer finishes its work whatever becomes of its output, and "files did not land" must not be hidden behind 141. `find` and `du` stop early once nobody reads.
- Another failure of standard output (a full disk) is one line on standard error, exit 1.
- **The record first.** A transfer's summary is held until the run's record is written and its `--export` made; lines said after the summary keep their order behind it.

## Guard proof
- `crates/blit-cli/tests/closed_output.rs` (Unix; the reader is a pipe closed before the command starts): `every_command_ends_quietly_with_141_when_nobody_reads_it` (the finding's table, and a push, `jobs list HOST`, `--version`); `a_transfer_unread_finishes_its_work_and_its_record` (a local copy and a `-v` push: every file lands, the run is listed finished, `jobs retry` finds it); `the_runs_record_is_written_before_its_summary` (the pipe filled first, so the summary's write waits: the run must be listed meanwhile).
- The writer made to panic as `println!` does: the table and the transfer guard red. The status left alone: the table red (exit 0 everywhere), and `find_stops_quietly_when_its_reader_goes`. The summary released before the record: the record guard red. Restored: green.

## The merge
The conversion of every print met the lines three later fixes had added (`check`'s "incomplete" summary, a move's `left_at_source`, the exit status of a move kept by a clash): each kept, through the one writer.

## Files changed
- New `crates/blit-cli/src/output.rs`, `crates/blit-cli/clippy.toml`; nearly every file of `crates/blit-cli/src/` (the print macro alone); `main.rs`, `transfers/mod.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **141 only where the command otherwise succeeded** — the system's tools end 141 whatever happened before. Put to the owner with the question on exit numbers.
- A closed standard ERROR still crashes the command and the daemon.
- `jobs watch --json` and `jobs log HOST ID` run to their end unread (and then exit 141); a push's or pull's `[progress] final:` line is still printed before the record; in a two-part `jobs retry` the first part's summary comes with the second's.
- **Windows, read not run**: there is no such signal; a write to a pipe nobody reads is expected to come back as the same kind of error, and then the ending is the same (141 is only a number there); were it another kind, one line and exit 1 — never a crash.
