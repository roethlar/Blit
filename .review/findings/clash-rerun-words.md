# clash-rerun-words: a clash is not said to be settled by running again

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix clash-rerun-words: a clash is not said to be settled by …`)
**Reviewer**: none — met by the agent that built T2's later retry, 2026-11-28; fixed by it and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A run in which two names were one file at the destination ended its block "Everything else in the manifest landed; re-run the same command to converge." Running again never settles such a clash. The words came with `tr-t2`.

## Intake
Admitted.

## What
- The block is told how many of its failures are clashes by the summary's structured clash list and its cut flag (`failures::Clashes`), on every route — never by a failure's words. No clash: the ending as it was. Clashes only: "Everything else in the manifest landed. A name that is the same file as another at the destination is not copied however often the command runs: rename one of the two at the source." Both kinds: "…re-run the same command to converge the rest." and then the clash's sentence. A dry run adds the sentence after its own ending.

## Guard proof
- `failures::tests::a_clash_is_not_said_to_be_settled_by_running_again` (a clash alone, both kinds, a list that was cut, and no clash though a reason holds clash-like words); with the real binaries on four routes, `a_clash_is_not_said_to_be_settled_by_running_again` (a clash alone, then a clash beside a folder that blocks a file). Changed in place: `a_dry_run_says_what_a_run_would_do` expects the sentence after the dry run's ending.
- The agent's mutations: no block counted as holding a clash (both red, and the dry run's unit); the others never counted (both red). The working agent's own: a clash list that was cut short and lists none counted for nothing — the unit red (the guard with the real binaries stays green: its lists are not cut). Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/failures.rs`, `local.rs`, `remote.rs`, `remote_remote_direct.rs`, `mod.rs`; the guards.
- `docs/cli/blit.1.md` — the words.

## Known gaps
- The guards with the real binaries are Unix's.
