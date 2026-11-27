# scan-entry-look-ends-run: an entry the walk cannot look at is that entry's failure, and the walk goes on

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix scan-entry-look-ends-run`)
**Reviewer**: none — met by the consistency sweep's measuring agent, measured again by the working agent, 2026-11-27 (the ledger's F17); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`mkdir -p s/rnox s/ok; echo h > s/rnox/hidden1.txt; echo o > s/ok/o.txt; echo t > s/top.txt; chmod 644 s/rnox; blit copy --retries 0 ./s/ ./o/` — exit 1, `session INTERNAL: stat file ./s/rnox/hidden1.txt: IO error … Permission denied (os error 13)`, no `o/` (the working agent's run, build of `47a0ba0f`). The agent that fixed it measured the same on that build and on the one before unreadable-dir-exit-0. The same on every route, and for `mirror`, `move` and `check`.

## Intake
Admitted. One survivable entry ends a run (D-2026-07-09-1).

## What
- The walk's three looks at an entry — a directory, a file, a link — no longer end the walk when one fails: the entry is recorded as one that could not be looked at (`UnreadableKind::Unlooked`, "cannot look at this entry: …"), a directory so met is not gone into, and the walk goes on. A file or a link is recorded only when the run's patterns take its name (its size and age are not known).
- It is that entry's failure: named, exit 2, the rest lands; the scan is incomplete, so a `mirror` deletes nothing and a `move` keeps its source; a retry pass looks at it again (`reads_again`).

## Guard proof
- With the real binaries: `an_entry_that_cannot_be_looked_at_fails_alone_on_every_route` (copy, mirror and move, four routes), `entries_that_could_not_be_looked_at_land_on_the_retry` (local and pull). Unit (Unix): `enumeration::an_entry_that_cannot_be_looked_at_is_its_own_error_and_the_walk_goes_on`.
- A file's failed look ending the walk again: the unit and the route guard red (local copy, exit 1). Such an entry counted as a whole scan: the mirror guard red. Not read again: the retry guard red. Restored: green.

## Files changed
- `crates/blit-core/src/enumeration.rs`, `remote/transfer/source.rs`, `transfer_session/mod.rs`; the guards in `crates/blit-cli/tests/unreadable_directory.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **`blit check`** is not this walk: it still stops at such an entry (and passes over a directory it cannot read: `check-unread-dir-silent`).
- An entry the run's include, size or age rule would leave out, whose look fails, is still reported: only the patterns on its name are asked first (with `unselected-vanished-blocks`).
- Where a filesystem's listing does not say what an entry is, the words are still "cannot read this directory".
- Windows takes an entry's facts from the listing, so this may not arise there; not run there, nor on macOS.
