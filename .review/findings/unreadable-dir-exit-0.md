# unreadable-dir-exit-0: a directory the scan could not read is a failure of the run

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix unreadable-dir-exit-0`)
**Reviewer**: none — found by the manual's rewriting, measured by the working agent 2026-11-27 (the consistency sweep's ledger); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Measured at `6309b34f`: `blit copy src/ dst/` with one directory of the source unreadable — `scan skipping 'src/locked'`, `Copied: 1 file(s)`, **exit 0**. After the fix:
```
blit: warn: scan skipping 'locked' (cannot read this directory: Permission denied (os error 13))
1 file(s) did not land at the destination:
  locked: source: cannot read this directory: Permission denied (os error 13)
```
exit 2.

## Intake
Admitted 2026-11-27: a skip reported as success.

## What
- The walk's errors were recorded with the path the command was given, which names nothing below the source, and a scan's failures were sent to the destination only for a retry's exact list; an ordinary scan merely set "the scan was not whole", which `mirror` and `move` look at and `copy` does not. A push kept a count of its own and failed afterwards, exit 1, naming nothing.
- **Every scan now reports each entry it could not read, by its path below the source and its exact bytes**, as a failure of that entry (`source::UnreadableKind`: a directory's listing, an entry that vanished, …), through the list the session already carries. An error the walker cannot place is counted: the count is exact past the cap on names, and the exit status does not depend on the cap.
- **On every route**: `copy` lands the rest, names the directory, exit 2. **`mirror` lands the rest too and deletes nothing** — it used to refuse the whole run before anything was copied — exit 2. `move` keeps its whole source, exit 1, as before, now naming the entry.
- **A retry takes the directory as one failed entry**: in a retry's exact list, what lies below a listed path passes; a directory freed during the wait lands whole, deeper levels with it; one still unreadable fails again.
- A source that is itself unreadable is as it was: the run fails, exit 1.

## Guard proof
- `crates/blit-cli/tests/unreadable_directory.rs` (new; Unix, standing down for root): `copy_fails_an_unreadable_directory_on_every_route`; `mirror_over_an_unreadable_directory_lands_the_rest_and_deletes_nothing`; `move_keeps_its_source_when_a_directory_cannot_be_read` — each on local, push, pull and daemon to daemon; `every_unreadable_directory_is_counted_past_the_cap_on_names`; `a_directory_freed_during_the_wait_lands_whole_on_the_retry`; `a_directory_named_by_bytes_is_retried_by_its_bytes`.
- The agent's mutations, each restored: the reporting for an ordinary scan undone — all six red, the move guard among them (a pushed move removed its source); the mirror's refusal put back and the list's rule off — the mirror guard and both retry guards red; the name's bytes dropped — the bytes guard red.
- Rewritten to the new rule: `mirror_refuses_when_source_scan_incomplete` → `mirror_over_an_incomplete_scan_deletes_nothing_and_lands_the_rest` (and its scripted twin in `transfer_session_roles.rs`); `push_verb_fails_when_source_has_unreadable_entries` → `push_reports_an_unreadable_directory_as_a_failure`; two `local_move_semantics` guards take `--retries 0`.

## Files changed
- `crates/blit-core/src/enumeration.rs`, `remote/transfer/source.rs`, `transfer_session/mod.rs` (`requested_but_unscanned`, the destination at `ManifestComplete`), `fs_enum.rs` (`allows_entry`, `listed_above`), `remote/transfer/session_client.rs`, `crates/blit-cli/src/transfers/remote.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **`mirror` over a scan that was not whole now deletes nothing at all** — the finer rule of `TREE_FIDELITY.md` D4 (nothing under the unreadable directory's counterpart; the rest as usual) is not built.
- **A source of an earlier build does not send these failures**: with a new destination, its `mirror` completes, deletes nothing and exits 0. The contract is raised for it (35, with the batch).
- Found by the agent, not this finding's: a file whose own look fails during the walk still ends the whole scan (read, not reproduced); `--json` says `up_to_date` with files failed; a directory is counted in "file(s) did not land".
- Not run on Windows or macOS (cross-target lint only); the fixture is a Unix permission.
