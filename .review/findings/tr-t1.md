# tr-t1: same size and another time is copied (TRANSFER_RULINGS slice T1)

**Severity**: HIGH — a changed default: what "up to date" means, on every route.
**Status**: Landed; awaiting review
**Branch**: — (default-branch mode; slices land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T1`)
**Reviewer**: none — a slice of `docs/plan/TRANSFER_RULINGS.md` (Active, D-2026-11-27-8; the owner's ruling D-2026-11-27-4: "Copy when times differ"); written by an Opus 5.5 agent in a checkout of its own; rebased onto the sweep's and the move's fixes, merged with them and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
The default comparison sent a file only when the sizes differed or the source was the newer, so a destination file of the source's size and a NEWER time was reported up to date with other bytes in it. The rule was written out in several places that did not agree: the session's destination diff, the local sink's second look (which copied only when the source was newer by more than two seconds), three by-path helpers, the public `MirrorPlanner`'s three comparisons, and `blit check` (times within two seconds matched). And a time that could not be read was carried as 0 — 1970, which is a time.

Measured by the agent before the change, a fault the slice ends: a local copy of a large file whose source was newer by one or two seconds — the session said copy, the sink's second look said no, and the sink then stamped the destination with the source's time: stale bytes that looked up to date ever after.

## What
- **One comparison**, `manifest::compare_file(&FileFacts, &FileFacts, CompareMode)`. Default: up to date exactly when the two sizes are equal and both times are known and the same whole second; every other pair is copied — a destination older or newer alike. `--size-only`, `--checksum`, `--ignore-times`, `--force` and `--ignore-existing` mean what they did. The nine places that compared now ask it. Gone: the "source newer" test, both two-second allowances, the partial-hash check before a default copy, and 1970 for a time that could not be read.
- **One conversion**, `wire_metadata::unix_seconds`: the second a time falls in, before 1970 as after (half a second before 1970 is −1, where it was 0). No message changed (`FileHeader.mtime_seconds` was already signed). Every second is stamped on what arrives — streamed files, resume completions, tar-shard members — those at and before 1970 too. A local copy still keeps the source's time to the fraction.
- **A source file whose time cannot be read is that file's failure** (`UnreadableKind::TimeUnread`): it goes on no manifest, is reported with the run's failures (exit 2), its destination is left alone by a mirror, and the scan is complete without it. **A destination time that cannot be read is never up to date**, so the file is copied.
- **`blit check`** compares by the same rule: the same second, not within two; a time it cannot read is an error of that entry.
- **A run in which a file failed never says "up to date"** (the local outcome; a push's summary line) — met while building the guards: a run whose only change failed said so.
- **Versions**: contract 35 and daemon-to-daemon spec 15. One raise for the three rules a peer of 34 / 14 does not follow, and the history lines name each: this comparison; the move's removal as cr-r46-1 and cr-r46-7 left it; a scan that reports every entry it could not read (unreadable-dir-exit-0).
- `--force`'s help: "Transfer every file, whatever the destination already holds".

## The merge with the sweep's fix
The agent's checkout predated unreadable-dir-exit-0, and each had given `source::Unreadable` a kind and changed what an ordinary scan reports. Merged by the working agent: one list of kinds (the sweep's four and `TimeUnread`), one recorder, and the sweep's report — every entry a scan could not read, by its name — which already carries an entry whose time was not read; the agent's narrower report (those entries alone) is not kept. A scan is complete when everything it could not read is of the `TimeUnread` kind.

## Guard proof
- The rule's own table in `manifest::tests` (`the_default_is_up_to_date_only_at_the_same_size_and_second`, `a_newer_target_of_the_same_size_is_copied`, and the modes'); `MirrorPlanner` and `check` asked against `compare_file`; `wire_metadata`'s seconds on both sides of 1970.
- The four routes with the real binaries, `crates/blit-cli/tests/same_size_another_time.rs`: `local_copy_`, `push_`, `pull_` and `daemon_to_daemon_compares_size_and_second_exactly`; `a_failed_local_run_is_never_up_to_date`, `a_failed_push_is_never_up_to_date`.
- `transfer_session::local::a_source_file_whose_time_cannot_be_read_fails_as_that_entry` (its neighbour lands, a mirror leaves its destination and still removes what is extraneous).
- The versions: `transfer_session_roles::a_peer_of_the_comparison_before_contract_35_is_refused`, `operation_spec::tests::a_daemon_of_the_comparison_before_15_is_not_asked`.
- The agent reverted each part by hand and saw its guards fail. The working agent's own, on the merged tree: a destination of the same size and a newer time made up to date again — the two table guards and all four routes red; restored, green.
- Four guards renamed and three changed in place to the new rule; none removed.

## Files changed
- `crates/blit-core/src/manifest.rs`, `copy/compare.rs`, `mirror_planner.rs`, `check.rs`, `wire_metadata.rs`, `transfer_session/{mod,local,dir_stat}.rs`, `remote/transfer/{source,sink,tar_safety,operation_spec}.rs`, `transfers/remote.rs`, `proto/blit.proto` (comments); `crates/blit-cli/src/{cli.rs,transfers/remote.rs}`; the guards.
- `docs/cli/blit.1.md`, `README.md`, `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`, `docs/plan/TRANSFER_RULINGS.md` — the words.

## Known gaps
- **A destination that keeps coarser times than the source has those files copied again on every run** (FAT keeps even seconds). By the ruling there is no allowance; `--size-only` is the option, and the manual says so.
- **Differs from the plan**: a destination time that cannot be read is "never up to date, so copied", not a failure of that entry — there is no per-entry failure path at the destination's comparison.
- A local `--resume` reports a resumed file's whole size as bytes sent (slice T3's).
- A local move refused over an entry whose time was not read says "scan was incomplete", which is not why.
- `ls -l` shows a time it could not read as time 0 (display only).
- Until this commit the move's and the scan's rule changes stood at contract 34 in commits that were never published; the raise lands with them in the same unpublished series.
- Not run on Windows or macOS (cross-target lint only); no code for one platform.
