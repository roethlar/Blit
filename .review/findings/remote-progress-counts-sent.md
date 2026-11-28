# remote-progress-counts-sent: a push's progress says it counts what it sent

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix remote-progress-counts-sent`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A push through a 2 MB/s link: "25.00 MiB copied • 173.21 MiB/s avg" after a second, when one file had landed; `bytes_copied` the same in `-p --json`.

## Intake
Admitted.

## What
- Found: the destination tells the pushing end nothing of each file — no acknowledgement, no completion of a need — until its closing summary. So the push SAYS what it counts: its row and its plain lines say "sending", where every other route says "copying" (a pull and a local copy count what landed; between two daemons the destination's own count); every `progress` and `final` event carries `"counted": "sent"` or `"landed"`.

## Guard proof
- `json_progress` asks `counted` of each route; the row's unit test. The agent's mutations: a push counted as landed; a push's row saying "copying" — each red.

## Files changed
- `crates/blit-cli/src/transfers/`; the guards.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- A push cannot show what has landed without the destination saying so as it goes: a wire change.
