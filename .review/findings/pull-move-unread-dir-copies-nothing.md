# pull-move-unread-dir-copies-nothing: a move from a daemon copies what it can read, tries the rest again, and keeps its source while anything failed

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix pull-move-unread-dir-copies-nothing`)
**Reviewer**: none — met by the agent that fixed cr-r50-6, 2026-11-27; fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A move from a daemon (pull, and daemon to daemon) asked for a complete scan, so over a source directory it could not read its source wrote nothing: the move was refused and nothing was tried again. A push and a local move copy the rest, try the directory again in their retry pass, and move everything if it can then be read.

## Intake
Admitted. One survivable entry stopped a run (D-2026-07-09-1), and one situation ended two ways by route.

## What
- A move from a daemon no longer asks for a complete scan — as a push does not. What could not be read is a named failure; the retry pass reads it again; and the gate that exists keeps the WHOLE source while anything is still failed (D-2026-07-30-1). The removal takes only what was carried, as before.

## Guard proof
- With the real binaries, four routes (`crates/blit-cli/tests/unreadable_directory.rs`, Unix): `a_move_whose_retry_reads_what_its_first_pass_could_not_moves_it_all` (it ran on two routes before), and new `a_move_over_a_directory_still_locked_lands_the_rest_and_keeps_its_source` (the retry pass ran, the rest landed, the directory is named, the source is whole). Unit `delegated_move_transfers_unconditionally_on_the_wire`, rewritten to the new rule.
- The pull asking for a complete scan again: both route guards red at "pull". The daemon-to-daemon route: both red there, and the unit. Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/{remote,remote_remote_direct,mod}.rs`; the guards.
- `docs/cli/blit.1.md` — the words.

## Known gaps
- A daemon of the build before behaves the same: the field is one it already honours for a copy. A move from a daemon now sends file data before the source's listing is complete, as a copy does.
- Not run on Windows or macOS.
