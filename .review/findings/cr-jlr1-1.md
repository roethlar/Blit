# cr-jlr1-1: a header rebuilt from a log's name says so, and is no run's own

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-jlr1-1`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Preserve the origin of a recovered header. Recovery can reconstruct `run-start` entirely from the filename. I placed another run's headerless partial under a run whose saved failure list was truncated. After recovery, `jobs retry` exited 0, overwrote an edited `landed.txt`, and left the actual failure, `real.txt`, missing."

## Intake
Admitted (cr-ecm43-2 incomplete). The one check both readers use (`LogShape`) took any header that named the expected key for the log's own; recovery wrote such a header from the file's name and nothing marked it.

## What
- `run-start` carries `rebuilt_from_name`, always written: `false` by the writer, `true` by recovery.
- A run-start is the log's own only when it says `false`. One that says `true` — and one that does not say, as a log of an earlier blit does not — is not: such a log fills no gap in a saved failure list and settles no detached run.
- `blit jobs log` marks a rebuilt first line (`[rebuilt from the log's name: its own first line was lost]`).
- The log's version stays 1: a field added, which readers that do not know it pass over.

## Guard proof
- `job_log::tests::a_start_rebuilt_from_the_logs_name_is_not_the_runs_own`; `job_record::tests::a_log_whose_start_was_rebuilt_settles_no_detached_run`; `job_retry::a_log_whose_start_was_rebuilt_from_its_name_fills_no_gap_in_a_cut_list` — the reviewer's own scenario at the command: another run's headerless partial under this run's name, `jobs log` (which recovers it), then `jobs retry`.
- The agent's mutations, each restored: the ownership check undone — all three red, the retry exiting 0 having written over `landed.txt`, the reviewer's result; recovery writing `false` — all three red; a header that does not say trusted — the `job_log` guard red.

## Files changed
- `crates/blit-core/src/job_log.rs` (`RunStart`, `LogShape::take`, `rebuilt_header`, `describe`), `job_record.rs` (a comment), `crates/blit-cli/tests/job_retry.rs`.

## Known gaps
- **A log written by an earlier blit does not say, and is no longer its run's own**: it completes no cut failure list (a retry that needs it is refused) and settles no detached run (the daemon's own record of the job is used; a job the daemon no longer knows is an error). `jobs log` and `jobs list` show it as before.
- An earlier build reading a new log passes over the field and still trusts a rebuilt header.
- Found by the agent, not this finding's: `jobs watch` lists failed files from every daemon log of the transfer with no check of whose they are (display only; read, not reproduced).
