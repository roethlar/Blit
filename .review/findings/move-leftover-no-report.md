# move-leftover-no-report: a move says what it copied, whatever became of its source

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix move-leftover-no-report`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased onto `tr-t2` and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`mkdir -p s/emptyd s/full; echo f > s/full/f.txt; blit move -y --json ./s/ ./o/` — standard output empty; `Error: 0: cannot remove '…/s/emptyd': it is a directory nothing was carried into …; 2 entries were removed`; exit 1 — though `o/full/f.txt` landed and `s/full` was gone. The same on all four routes (the sweep's F26).

## Intake
Admitted for the report. Which exit status such a move ends with is the owner's, and is as it was.

## What
- Every move settles what became of its source — removed; kept whole because something failed; or partly left by the removal — and THEN prints its summary, or its one JSON document, exactly as a copy does for the transfer it made, and then the same error as before, which names what stayed.
- **`--json`** gains `left_at_source` — each entry's `path`, a `kind` and its `reason` — and `left_at_source_not_named`, the count past the entries named. Kinds: `link`, `not_a_file`, `not_sent`, `not_read`, `not_carried`, `replaced`, `os_error` (with `os_error_kind`); `deliveries_failed` — the source kept whole; `removal_failed`. An empty list: the source went whole.
- The local removal's leftover is a typed list in the core (`admin::rm::LeftAtSource`).

## The merge with `tr-t2`
Both rewrote the four places a move decides about its source. Merged by the working agent: the gate is handed the run's clashes (`tr-t2b`), and the summary comes whatever the gate answers. A move kept by a clash still exits 2 (its guard is green on the merged tree).

## Guard proof
- With the real binaries, four routes, text and `--json`: `a_move_that_leaves_an_entry_reports_what_it_moved_on_every_route`, `a_move_kept_whole_reports_what_it_moved_on_every_route` (Unix). Two units.
- Each of the four routes in turn returning before its summary: both guards red on that route. The local removal losing its kinds: red. Restored: green.
- Rewritten to the new rule: `a_local_move_removes_what_it_carried_and_leaves_what_it_did_not` (it asserted no summary); renamed and rewritten: `local_move_json_no_premature_success_output_on_refusal` → `local_move_json_on_refusal_is_one_document_that_says_the_source_stayed` — the rule it held (R49-F3: no document when the move is refused) is replaced: one document, which says the source stayed.

## Files changed
- New `crates/blit-cli/src/transfers/left_at_source.rs`; `transfers/{mod,local,remote,remote_remote_direct}.rs`; `crates/blit-core/src/admin/rm.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A pull and a daemon-to-daemon move have the daemon's words only** (`kind: null`): why an entry stays does not cross the wire (`RmFailure` would need a field, with a raise).
- **A source kept by a clash shows as `deliveries_failed`**, with the clashes in `clashes`.
- Entries left on a daemon are named relative to the module, without host or module (the sweep's C23).
- The two new keys' names go with the owner's question on one report for every route.
- Not run on Windows or macOS.
