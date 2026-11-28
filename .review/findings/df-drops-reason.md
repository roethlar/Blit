# df-drops-reason: df says why a daemon could not be reached, in the one line rm gives it

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix df-drops-reason`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit df HOST:/m/` against a daemon that is not there: `blit df: …: connecting to http://127.0.0.1:47399`, exit 1, with no reason; `blit rm -y` gave the whole chain ending `Connection refused (os error 111)` (the sweep's F31).

## Intake
Admitted.

## What
- `df` prints the whole reason, as `rm` does. A daemon's own answer is one link, so a missing path reads as before.

## Guard proof
- `df_says_why_a_daemon_could_not_be_reached_as_rm_does` (`crates/blit-cli/tests/du_df.rs`): `df`'s reason must equal `rm`'s for the same daemon that is not there. The first link alone printed again: red. Restored: green.

## Files changed
- `crates/blit-cli/src/df.rs`; the guard.

## Known gaps
- `du`, `ls`, `find`, `completions` and `list-modules` still report a daemon that is not there as a numbered report of several lines with a source location (the sweep's C27, C6).
