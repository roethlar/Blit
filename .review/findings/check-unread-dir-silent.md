# check-unread-dir-silent: what check could not read is an error of that entry, and the rest is compared

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix check-unread-dir-silent`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`mkdir -p s/locked d/locked; echo one > s/locked/x.txt; echo DIFFERENT > d/locked/x.txt; chmod 000 s/locked d/locked; blit check ./s/ ./d/` — `Check complete: 0 files match, no differences found.`, exit 0 (also with `-c`); with `d/locked` readable, `Missing on source (1): - locked/x.txt`, exit 1, `"errors": []` (the sweep's agent, and the working agent's own run). And a directory whose names can be listed and whose entries cannot be looked at stopped `check` at the first of them, exit 1.

## Intake
Admitted. A check that says two trees are the same without having read them is the worst thing a check can do.

## What
- `check` walks both sides with the transfer's own walk, which keeps what it could not read, and the walk's errors are turned into a kind and words in ONE place for both (`Unreadable::of_walk_error`): a directory that could not be listed, an entry that could not be looked at, an error with no place.
- Each is **an error of that entry**, on the side it was met — `locked: source: cannot read this directory: Permission denied` — in the text and in `--json`'s `errors`; the exit status is 2, "could not be compared", as it already was for a file.
- **A file at or below such an entry is not called missing on that side**: it could not be compared. The rest of the trees is compared as before.
- With `--one-way`, an unreadable directory of the destination's is reported only when the source has a file there: that option does not ask what the destination holds that the source lacks.
- When anything could not be compared the summary says so: `Check incomplete: N matching, D difference(s) found, E could not be compared.` — never "no differences found".
- No decision reads a message: the walk's own fields and the paths' components.

## Guard proof
- With the real binary (`crates/blit-cli/tests/unreadable_directory.rs`, Unix; each stands down when run as a privileged user): `check_names_a_directory_unreadable_on_both_sides_and_compares_the_rest` (text and `--json`, with and without `-c`; a difference elsewhere still found), `…on_the_source_only`, `…on_the_destination_only` (each also under `--one-way`), `check_one_way_asks_nothing_of_an_unreadable_directory_only_the_destination_has`, `check_names_each_entry_it_cannot_look_at_on_either_side`.
- The agent's mutations: the walk's errors dropped (all five red, exit 0 for 2); nothing hidden on the destination, or on the source (the matching guards red); the `--one-way` rule removed (red); the old headline (red); the walk's "entry" kind ignored (the look guard red — the transfer's own guards do not see that distinction).
- The working agent's own: nothing taken to lie under an entry that could not be read — three red (its files called missing again); restored, ten green.

## Files changed
- `crates/blit-core/src/check.rs`, `remote/transfer/source.rs` (`Unreadable::of_walk_error`, `record_unreadable`); `crates/blit-cli/src/check.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A source or destination that cannot be read AT ITS ROOT still ends `check`, exit 1** — the status `check` also gives for "differences were found" (the owner's, with the question on exit numbers); and a root that cannot be looked at is said "not to exist".
- An error of the walk that names no place hides its whole side: nothing is called missing there. It cannot be made on purpose and has no guard.
- Paths are matched across the two sides by their exact components, as `check` always did: a destination that folds case is not considered.
- Found beside it, not fixed: a destination FILE where the source has a DIRECTORY is not reported at all (`check-dir-vs-file-missed`, admitted beside this commit).
- Not run on Windows or macOS; the guards are Unix's.
