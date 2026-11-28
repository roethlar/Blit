# failure-block-names-no-log-command: a long failure block names the command that lists every failed file

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix failure-block-names-no-log-command`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
10,000 failures between two local paths: the block listed 64 and ended "… and 9936 more — see destination log", which names nothing a person can run. After Ctrl-C in the retry wait the summary began on the `^C` line.

## Intake
Admitted.

## What
- The block's last line names the command: "… and N more — `blit jobs log RUN_ID` lists them all"; for a push or a daemon-to-daemon run, `blit jobs log HOST RUN_ID` — the destination daemon's log of it. A run with no record says to see the destination's log of the run.
- After Ctrl-C in the retry passes or their wait, a line's end comes before the summary.

## Guard proof
- `crates/blit-cli/tests/failure_block_log.rs`: local and push with 70 blocked files — the block names the command, the guard RUNS it, and it lists all 70; Ctrl-C on a pseudo-terminal in a retry wait (Linux): exit 130, and `^C` is followed by a line's end. The agent's mutations: no command named; a push naming this machine's log; no line's end — each red. Changed in place: `a_capped_list_reports_the_elided_remainder`, and a check of `the_block_names_every_carried_file_with_its_reason`.

## Files changed
- `crates/blit-cli/src/transfers/failures.rs`, `retry.rs`, `mod.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- None known.
