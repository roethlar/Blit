# json-progress-not-json: `--json -p` is not JSON lines on every route, and its files carry no bytes

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
The manual: "With `-p`, progress goes to standard error as JSON lines." Local: four lines of plain text ("Enumerated … (streaming manifest)"), no JSON. Push: a text line ("Manifest enumeration complete in …"), then JSON whose every `file_complete` has `"bytes": 0` for 5 MiB files. Pull: JSON, the same `bytes: 0`. Daemon to daemon: `progress` events only.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
Under `--json -p` every line on standard error is one JSON event, on every route, with the same events and a file's own bytes.

## Known gaps
- Not fixed.
