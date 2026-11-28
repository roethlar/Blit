# retry-asks-again: the question before a deletion is asked once, when the command starts, and its answer serves every attempt

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix retry-asks-again`)
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Measured with the real binary: `printf 'y\n' |` into `mirror --retry 2` and `move --retry 2` against a destination that resets every connection — the question was asked, attempt 1 failed, "retrying (1/2)", the question was asked AGAIN, and the command stopped with "no answer could be read … pass -y", exit 1.

## Intake
Admitted.

## What
- What a transfer says before it starts — its warnings, then `mirror`'s or `move`'s question — is said once, by the command, after its job is saved and before its first attempt (`say_before_starting`); each attempt, and each part of a retry, finds it said. No: nothing runs, exit 0, as before. No answer to be read: the error, as before.
- So the warnings are once per command, not once per attempt; and in a `blit jobs retry` split into parts a "no" stops every part, where the second part used to ask again.

## Guard proof
- `the_question_before_a_deletion_is_asked_once_for_every_attempt` (`retry_whole_transfer.rs`, Unix; `mirror` and `move`): `y` piped and the pipe closed — every attempt made, the question once, no "no answer"; `n` — exit 0, no attempt, no connection, the source whole. It was red before the fix: that was the measurement.
- The command not marked as asked: red. The parts run after a "no": red (the transfer ran). Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/mod.rs`, `main.rs`, `cli.rs` (a field that is no option), `transfers/remote_remote_direct.rs`; the guard.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Asked at a real terminal it was not tried: piped answers only.
