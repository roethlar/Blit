# write-failure-ends-pull: a pull whose one file cannot be written ends the whole run

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the job-log fix's agent, measured by the working agent 2026-11-27; for the next openreview once fixed.

## Evidence
Build `47a0ba0f`, Linux. A source of `big.bin` (1 MiB) and `small.txt`, served by a daemon; the client run with a file-size limit of 128 KiB (`ulimit -f 128`, `SIGXFSZ` ignored so the write returns its error):

- `blit copy --retries 0 HOST:/m/ dst/` — exit 1: `session INTERNAL: receiving big.bin: writing …/big.bin: writing received bytes to disk: File too large (os error 27)`, with `Location: crates/blit-core/src/transfer_session/mod.rs:4719` under it.
- the same with `--force-grpc` — exit 1: `transfer aborted: while transferring 'big.bin': …`.
- `blit copy --retries 0 src/ dst/`, both local — exit 2: `Copied: 1 file(s)`, `1 file(s) did not land at the destination: big.bin: pre-size destination for sparse copy: File too large`, `Everything else in the manifest landed`.

`small.txt` landed in all three; the pull says the run failed, names no file as failed in its summary, and gives no retry pass a file to try.

## Intake
Admitted. One survivable entry ends a run (D-2026-07-09-1), and one situation has two endings by route. A destination that is out of room is the sweep's F5 and the owner's to rule (every later file may fail too); a limit on one file's size is that file's failure whatever is ruled there.

## The fix to be made
A write that fails for one record fails that record — in a structured kind, reported with the run's failures, exit 2 — and the rest of the manifest lands, on both carriers and on a push's daemon side as on a pull's client side. What is left at the destination for that file follows the rule every other failed write follows. The error printed for it is an operator's, with no source location.

## Known gaps
- Not fixed.
- A push to a daemon whose write fails has not been measured.
