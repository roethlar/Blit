# cancel-refusal-wrong-exit: a cancel the daemon refuses exits 2 and says so, under --json too

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cancel-refusal-wrong-exit`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit jobs cancel --json HOST ID` from an address that did not start the transfer: nothing on standard output; "CancelJob failed (The caller does not have permission …)" with a source location, exit 1; the transfer ran on. The manual gives 2 for "the daemon cannot cancel it" and did not say who may cancel.

## Intake
Admitted.

## What
- A refusal is read by the status's CODE, never its words (`CancelJobOutcome::Refused`): exit 2; "blit: HOST did not cancel transfer 'ID': a transfer is cancelled only from the address that started it, or from a loopback address (127.0.0.1, ::1) of the daemon's machine"; `--json` prints `{"outcome": "refused", …}`. The host and the ID are shown as every text for people is.
- The manual says who may cancel. The address rule is the one that landed with the address faults: a mapped 127.0.0.1 is the loopback address it is.

## Guard proof
- Real binaries: `jobs_lifecycle::a_cancel_the_daemon_refuses_exits_two_and_says_so` (and an ID that holds an escape sequence is shown escaped); the unit `cancel_exit_code_maps_each_outcome_to_the_contract_code`.
- The agent's mutation: the ID shown as it is — red.
- The working agent's own: the refusal's status code not read — red (exit 1, an error chain). Restored: green.

## Files changed
- `crates/blit-core/src/admin/jobs.rs`; `crates/blit-cli/src/jobs.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- None known.
