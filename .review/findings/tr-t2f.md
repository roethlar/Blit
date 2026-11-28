# tr-t2f: a retry that sends nothing says why, not that the source is empty

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T2 (a later retry): a retry that sends…`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A copy's retry whose only failures were names that are another name's file at the destination — which `tr-t2c` does not send — printed "Source is empty: 0 files copied" above its block. Untrue, and that change's own doing.

## What
- Told by a fact (`retry::nothing_left_to_send`): the retry's list of what to send is empty and its list of carried clashes is not. Such a retry says, on every route, in place of a summary of what it sent: "Nothing sent: every file left to retry (N) is the same file at the destination as another source name, and a retry does not send it." — then the block naming each; exit 2. A local `--json` document says `"outcome": "nothing_to_send"`; the run's record says none copied and N failed.

## Guard proof
- The guards of `tr-t2c` with the real binaries, on four routes, now also ask for the line, for no "Source is empty", and for the record's counts; `retry::a_retry_has_nothing_left_to_send_only_by_its_facts`; `local::summary_tests::a_retry_with_nothing_left_to_send_is_not_said_to_have_an_empty_source`.
- The agent's mutations: the fact forced off (red, locally and in the unit); the daemon-to-daemon printer's check off (red there); the `--json` word off (red). The working agent's own: the pull's printer not asking whether nothing was left to send — the winner guard red, at the pull. Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/retry.rs`, `local.rs`, `remote.rs`, `remote_remote_direct.rs`; the guards.
- `docs/cli/blit.1.md` — the words.

## Known gaps
- `blit jobs retry` has no `--json` of its own; the remote documents never carried an outcome and are unchanged (they say none transferred and N failed, with the clashes).
