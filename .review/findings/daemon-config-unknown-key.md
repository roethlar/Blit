# daemon-config-unknown-key: a daemon ignores a configuration key it does not know

**Severity**: HIGH — a daemon told to protect a module does not, and says nothing: one letter wrong in `read_only` leaves the module writable.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — found 2026-11-27 by the agent that rewrote the manual, measured again by the working agent; for the next openreview.

## Evidence
Release build, Linux, one module, a push of one file into it (`blit copy src/ 127.0.0.1:PORT:/test/in/`):
- `read_only = true` (the key the code reads): exit 1, `session READ_ONLY: destination module is read-only`, nothing written;
- `readonly = true`: **exit 0, the file is in the module**, and the daemon's log has no line about the key;
- `bogus_key = 1`: the same.
- Why: the configuration is read into structures that take what they know and drop the rest (`crates/blit-daemon/src/runtime.rs`, `RawConfig`, `RawModule`).

## Intake
Admitted. A setting that is not understood must stop the daemon, not be dropped: the two settings that guard a module — `read_only` and the delegation switch — are the ones a slip of the hand turns off.

## The fix to be made
A daemon refuses to start on a configuration with a key it does not know, in any section — naming the key, the section and the file, and listing what it does take there. No key is accepted under two spellings.

## Known gaps
- Not fixed.
