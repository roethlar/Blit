# retry-test-port-taken: a guard that needs a daemon gone let its port go, and another test's relay took it

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix retry-test-port-taken: the guard of a retry whose daemon…`)
**Reviewer**: none — a fault of a test, found and fixed by the working agent, small and alone; for the next openreview.

## Symptom
`ended_early::the_retry_of_a_run_whose_daemon_was_gone_runs_it_again` failed now and then in a whole-suite run and never alone (the ledger's C79, a watch item since the cancel faults landed). Seen again on 2026-11-28 in the working agent's run of slice 4 stacked on master: the first command, which must find no daemon and exit 1, ended `Transfer complete: 8 file(s), 8388608 bytes … Destination: 127.0.0.1:45105:/test/dst`, exit 0.

## Cause
The guard picked a port (`pick_unused_port`: bind, read the number, let go), and ran its command against it as the place where no daemon is. Fourteen other tests run beside it in the same process, and nine of them open a relay with `TcpListener::bind("127.0.0.1:0")`: the system gives a port let go to the next that asks for any. When one of those relays got it, the command reached that test's daemon through it — every test's module is named `test` — copied its tree there, and ended well. A fault of the test, not of the program.

## Fix
- The guard holds the port from the first: a relay whose daemon is gone (`HoldingRelay::gone`) closes every connection as it comes — nothing read, nothing said — until the daemon is back (`back`), at the same port, never let go between.
- No other test changes; the relay's other uses (`to`) are as they were.

## Guard proof
- On master with the fix alone: the guard 40 times by itself, and its whole binary — fifteen tests side by side, nine of them opening relays — 12 times: no failure. Before the fix the same guard had failed in two whole-suite runs of this session and in none of its runs alone. fmt and the native lint of the CLI's tests are clean; the whole suite runs with it at the head of slice 4's batch (tmpfs, Btrfs, and where case folds).
- No mutation can show it: the fault was a race between two tests for one port, and with the port held there is nothing left to race for.

## Files changed
- `crates/blit-cli/tests/ended_early.rs` (the test and its relay).
- `REVIEW.md`, `docs/plan/CONSISTENCY_SWEEP.md`.

## Known gaps
- The first command now meets a connection closed as it opens where it met one refused; both end the run before anything is sent, exit 1, and its retry is the run again — what the guard asks.
- Four other guards use a picked port as a place where nobody listens (`du_df.rs`, `readonly_enforcement.rs`, `retry_whole_transfer.rs` twice). Their binaries open no relay on a port of the system's choosing beside them, and none has failed so; not changed.
