# grpc-carrier-no-stall-limit: a pull on the in-stream carrier over a link that goes silent never ends

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit copy --force-grpc HOST:/m/slowsrc/ ./hang1/` with the relay frozen: "[progress] … stalled" once a second, for as long as it was left (50 s, and in another case over six minutes) — it ended only when killed. The data plane against a frozen daemon ends in 30 s: "transfer stalled: no data received for 30s". Read: HTTP/2 keep-alive is set on the daemon's side only (`crates/blit-core/src/remote/grpc_server.rs`); the client's channel sets a connect timeout and nothing else (`session_client.rs`). The manual: `--retry` acts "after a network failure such as a dropped connection or a stall".

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
The stall limit holds on both carriers and at both ends, by the rule of D-2026-11-27-1 (counted only while bytes are owed): a session on the in-stream carrier whose peer goes silent ends as stalled, with that kind, and `--retry` acts on it.

## Known gaps
- Not fixed.
