# unselected-vanished-blocks: only an entry the run selects can make its scan incomplete or fail the run, whatever of it could not be read

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix unselected-vanished-blocks`)
**Reviewer**: none — met by a fixing agent and confirmed by the working agent, 2026-11-27; fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A file the run's filters leave out, gone between the walk and its open, was recorded before the selection was asked — the scan was then incomplete, a `mirror` withheld its deletions and a `move` was refused, over a file nobody asked for; the same for Windows metadata that could not be read, and for an entry whose look failed where only the patterns on its name had been asked. cr-r50-5 had put the selection first for a time that could not be read, and for that kind only.

## Intake
Admitted — the rule of cr-r50-5, for the kinds it did not reach.

## What
Kind by kind, what the selection is asked before the entry is recorded: **a file that vanished** — the whole selection (its name, and the size and time the walk's look found); **a time not read** — name and size (as before); **Windows metadata not read** — the whole selection; **a file or link that could not be looked at** — the run's rules on names (a list, includes, excludes; its size and age are unknown, so limits on them take it); **a directory that could not be read or looked at** — only a list can say no (one naming nothing at or below it); **an error with no place** — cannot be asked, unchanged.

## Guard proof
- `transfer_session::local::tests`: `only_a_selected_entry_that_vanished_withholds_a_mirrors_deletions`, `only_a_selected_entry_that_cannot_be_looked_at_withholds_a_mirrors_deletions` (Unix), `a_directory_a_list_names_nothing_in_fails_nothing_when_it_cannot_be_read` (Unix); on the wire, both layouts, `only_a_selected_entry_that_vanished_fails_on_the_wire`; `an_unselected_file_fails_nothing_over_its_windows_metadata` (a stand-in reader: the scan's own Windows reader compiles and was not run).
- Each check taken out in turn: its guard red. Restored: green.

## Files changed
- `crates/blit-core/src/fs_enum.rs` (`selects_file`, `selects_below`), `enumeration.rs`, `remote/transfer/source.rs`; the guards.

## Known gaps
- A directory that cannot be read still fails a run under includes, sizes or ages: what is in it cannot be ruled out.
- On a remote route the rule holds where the SOURCE is of this build.
- The Windows half is not run.
