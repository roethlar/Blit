# tr-t2c: a retry never writes a name over the file that won

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T2 (a later retry): a retry never writ…`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
T2, "A later retry", and AC-3. Measured before: `blit jobs retry` of a run in which `y` was reported as the same file as `x` at the destination sent `y` again and wrote it over `x`'s file — the run's record did not carry the clash, and a later retry has no claims to meet.

## What
- **A run records what stood at each failed file's place.** As a session ends the destination looks up every entry that failed anywhere — at the source too, before the destination ever saw it — and records one of: nothing there (`Empty`); a file no other name of the run vouched for, with its identity (`Own`); a file the run claimed under another name, with that name (`OtherName`); or no fact at all — a directory there, a link to nothing, a look that failed. One look at the name and one through it for each failed entry, nothing on a run that failed nothing; the stored spelling and the link count are not asked (`claims::Place`, `claims::place_at_end`).
- **It travels as fields** on every route into the run's record and its log: `TransferSummary.failed_paths_place` (20), `DelegatedPullSummary.failed_paths_place` (21), the new messages `FailedPlace` and `RetryPlace` and the enum `PlaceKind`; `job_record::Failure.place`; the log's new event `file-place`, written as the log closes (which is how a detached daemon-to-daemon run's record gets its places). The list is bounded at 256 KiB; a place past the bound is not known.
- **The retry obeys it.** A name whose place was another name's is NOT SENT: it is carried as the retry's own failure from its start and reported again in the clash's words, exit 2. Every other failed name is sent with its place (`FilterSpec.retry_places`, 17), and the destination holds it to that (`claims::place_verdict`): nothing there now — made, by a creation that fails if the name is taken; another name's, and something stands there — the clash; empty or not known, and something stands there — refused, the entry stays failed; its own file, and that same file stands there — written, the writer held to that file; its own, and another file stands there — refused. Under `--ignore-existing` a file standing there is passed over as in any run, unless the record says it is another name's.
- **The second look is the writer's.** Every writer of a retry makes a name the record shows empty by exclusive creation, and one that opens a file it did not make checks it is the file the rule names before anything of it changes (`Claimer::must_make`, `claim_found`).
- **A `move`'s retry** reads the whole source again; every failed file in the record carries its place, and a clash still standing keeps the source, exit 2.
- A retry that runs in two parts carries its clashes once.

## Guard proof
- With the real binaries (`crates/blit-cli/tests/one_file_two_names.rs`, Unix): `a_later_retry_does_not_write_a_clash_over_the_winner_on_every_route` (hard links; `--retries 0`; the loser unreadable at the source) and `…_after_a_retry_pass_…` (`--retries 1`); `a_later_retry_does_not_write_through_a_link_made_since` (four routes); `a_later_retry_of_a_move_keeps_the_source_while_its_clash_stands` (four routes; the winner taken out of the source, so only the record can protect it); the case pair to a folding destination on each route, which say aloud whether they ran — one of nine ran on tmpfs and on Btrfs, nine of nine on the folding filesystem. Units in `claims`, `job_log`, `job_record`, `run_log`, the sink, the session, `jobs` and `retry`.
- The agent's mutations, each by hand: the destination's rule off (the link-made-since and move guards red); the command sending recorded clashes (its unit red; with the rule off as well, all four red); the look at the run's end off, or the record's place dropped (the winner guards and the move guard red); the writers' exclusive creation and their check, each (units red); the carried clashes off; the log's event unread or unwritten; the two-part retry carrying twice.
- The working agent's own, on the rebased tree: a file come since to a place recorded empty written by the retry — `a_retry_holds_each_entry_to_what_its_run_found_at_its_place` and `a_later_retry_does_not_write_through_a_link_made_since` red; the look at the run's end calling another name's file the entry's own — `a_failed_entrys_place_is_looked_at_by_what_the_file_is`, the winner guard and the move guard red. Restored: green.

## Files changed
- `crates/blit-core/proto/blit.proto`; `src/claims.rs`, `job_log.rs`, `job_record.rs`, `run_log.rs`, `remote/transfer/sink.rs`, `delegated_summary.rs`, `operation_spec.rs`, `transfer_session/mod.rs`, `local.rs`, `data_plane.rs`, `copy/file_copy/mod.rs`, `resume.rs`, `transfers/filter.rs`, `remote.rs`; `crates/blit-cli/src/jobs.rs`, `main.rs`, `cli.rs` (two fields that are no options), `run_log.rs`, `transfers/retry.rs`, `mod.rs`, `local.rs`, `failures.rs`, `remote_remote_direct.rs`; `crates/blit-daemon/src/service/delegated_pull.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TRANSFER_RULINGS.md` — the words.

## Known gaps
- **No version was raised with these fields.** A peer of this same contract built before them ignores a retry's places and sends none: through such a destination daemon a retry is held only by the command not sending recorded clashes. The raise that follows (T3's, to contract 37 and spec 17) names this rule.
- **A run recorded by an earlier blit says nothing of places**: its retry makes what is empty and writes no file that stands at a failed name ("the run this retries kept no account of what stood there") — so a file left half written by such a run is not finished by its retry. Put to the owner.
- **A file's identity is its device and file number.** Where a device's number changes when it is mounted again, a retry made after that leaves every failed file that had its own file at its place failed. Put to the owner.
- **A file that came since to a place recorded empty is reported not copied even when it is up to date** — so that a `move`'s retry never removes a source whose bytes it did not land. Put to the owner.
- **Windows**: no file identity is read there, so nothing is claimed and no other name's file can be recorded; a failed name whose place holds a file is recorded as its own with no identity, and its retry writes it as before. Blocked on a host. The exclusive creation needs no identity and was not run there.
- A `move`'s retry takes places from the record's list of failures only; past the list's bound (some 16,000 names) an entry is held to nothing.
- ~~The whole summary with every bounded list full was unguarded~~ — guarded by `tr-t2e` (2026-11-28), which lowered the places list to 128 KiB and the clash list to 384 KiB to leave 512 KiB of the frame.
- An older blit reads a record that carries a place as damaged — as with every field the record has gained.
