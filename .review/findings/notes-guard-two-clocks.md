# notes-guard-two-clocks: a guard of the job's notes compared two jobs stamped a call apart

**Severity**: LOW — a guard fails now and then; the code is right.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix notes-guard-two-clocks`)
**Reviewer**: none — found by this session's own gate, 2026-11-27; for the next openreview.

## Evidence
The gate at the head of the cr-r47 batch, suite on tmpfs: 2317 passed, 1 failed — `job_record::tests::a_job_without_a_note_is_written_and_read_as_before_notes`, `assertion left == right failed` at the comparison of the job read back with the job written. The guard built the job it wrote from one call of the test's `spec()` and the document it read from another; `JobSpec::new` stamps `created_ms` with the clock, so the two differ whenever a millisecond's edge falls between the calls. It had passed the slice's own gates (four suite runs).

## Intake
Admitted. A guard that fails by the clock teaches people to run a gate again.

## What
- The guard makes its job once and uses it for both: the document a build before notes would have written is made from the same job the file holds. Nothing under test changed.
- The other guards in the module were read for the same shape (two `spec()` calls compared for equality): none.

## Guard proof
- The fault made certain — the second job made three milliseconds after the first: the guard red, every time. With the fix: `job_record::` green six runs in a row (22 tests).

## Files changed
- `crates/blit-core/src/job_record.rs` (the test only).

## Known gaps
- None known.
