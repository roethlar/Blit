# retry-not-on-refused: `--retry` does not try again after a refused connection

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — release build at `6309b34f`, Linux, measured by the working agent 2026-11-27 (found by the manual's rewriting; the consistency sweep's ledger); for the next openreview.

## Evidence
`blit copy --retry 3 --retry-wait 1 src/ 127.0.0.1:1:/m/x/` (nothing listening): exit 1 after 0.04 s, `connecting to http://127.0.0.1:1: transport error` — no second attempt, though the code lists a refused connection among the failures to retry (`crates/blit-core/src/remote/retry.rs`).

## Intake
Admitted. The option's own help: "Re-run the WHOLE transfer up to N times on a transient failure". A daemon that is restarting refuses connections; that is the case the option is for.

## The fix to be made
A refused connection is retried as the option says — the kind of the failure reaches the retry as a structured field through the transport's error, never by its words (D-2026-11-24-1).

## Known gaps
- Not fixed.
