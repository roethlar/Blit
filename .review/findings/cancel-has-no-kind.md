# cancel-has-no-kind: a cancelled transfer ends in many different words, and in none as a fact

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
One `blit jobs cancel`, as each place tells it: the pushing or pulling command — "session CANCELLED: transfer cancelled via CancelJob" with a source location, exit 1; a daemon-to-daemon command — "delegation ended before summary", no word of a cancel; a pull whose daemon had already sent everything — "session INTERNAL: transfer transport peer closed", exit 1, the file landed whole; the daemon's list — "FAILED: cancelled via CancelJob"; its `--json` — `"ok": false, "error_message": "cancelled via CancelJob"`, no field that says cancelled; `jobs watch` — "FAILED: cancelled via CancelJob". "CancelJob" is a name from the wire. And small: an empty ID is refused as "CancelJobRequest.transfer_id must not be empty".

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
That a transfer was cancelled is a fact with a kind of its own, carried from the daemon to every place that tells it — the command that ran it on every route, the record, the daemon's list and its `--json`, `jobs watch` — and said in one set of plain words that names no wire message; a status for it is put to the owner with the exit numbers if none fits.

## Known gaps
- Not fixed.
