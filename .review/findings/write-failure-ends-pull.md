# write-failure-ends-pull: a write that fails for one file fails that file, and the run goes on

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix write-failure-ends-pull`)
**Reviewer**: none — met by the job-log fix's agent, measured by the working agent 2026-11-27; fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Build `47a0ba0f`, Linux: a source of `big.bin` (1 MiB) and `small.txt` served by a daemon, the client under a file-size limit of 128 KiB — `blit copy --retries 0 HOST:/m/ dst/` exits 1, `session INTERNAL: receiving big.bin: writing …: File too large (os error 27)`, with a source location under it; the same with `--force-grpc`; between two local paths the one file fails, exit 2. Measured again by the agent that fixed it, and for a push with the daemon under the limit: all four the same. Twenty small files under a 4 KiB limit were already contained (exit 2), on both carriers, both ways: only the writer of a single streamed file was at fault.

## Intake
Admitted. One survivable entry ends a run (D-2026-07-09-1), and one situation had two endings by route. A destination that is out of room is the consistency sweep's F5 and the owner's to rule.

## What
- The copy of a record's bytes tells which side failed, as a value (`StreamCopyFailure::{Read, Write}`). A write failure that the one existing test of containment calls this file's (`failure_is_containable`) is handled where it happens: what was written is settled as every failed write's is (removed, or left one byte longer and marked), the bytes counted are withdrawn, and the rest of the record is read off the stream so it stays in step — the protocol has no word to stop a record, so the rest still crosses the wire.
- The record then closes as a failure of that file: in the summary's failures, exit 2, taken by the retry pass like any other. On both carriers; on a pull's client and a push's daemon alike — they share the writer.
- **Left as it is, by the error's kind and never its words: a destination that is out of room** (`ENOSPC`), over quota (`EDQUOT`) or read-only (`EROFS`) still ends the run. Measured after the change: a pull into a volume of 512 KiB exits 1 on both carriers, as before.
- A failure of the READ side — the stream itself — is the session's, as before.

## Guard proof
- With the real binaries (`crates/blit-cli/tests/one_write_that_fails.rs`, Unix): `a_pull_whose_one_file_cannot_be_written_lands_the_rest_on_both_carriers`, `a_push_whose_one_file_the_daemon_cannot_write_lands_the_rest_on_both_carriers` (the daemon under the limit), `a_file_that_could_not_be_written_is_retried`. In the writer: `a_write_that_fails_for_one_file_fails_its_record_and_reads_the_rest` (exactly the body is read, the next record's bytes are left), `a_chunk_that_fails_for_one_file_fails_its_record_at_commit`, `a_write_with_no_room_left_is_not_one_files_failure`, `a_record_written_to_a_full_volume_still_ends_the_session` (Linux, `/dev/full`).
- The agent's mutations: the failure returned as before (4 red); the rest of the record not read (red); the test of containment passed over (the two out-of-room guards red); the chunk path returning the error (red); the record not closed as failed (5 red); what was written not settled (5 red). Every guard twenty runs green.
- The working agent's own, on the rebased tree: a failed write ending the session again — the writer's guard and all three with the real binaries red; restored, green.

## Files changed
- `crates/blit-core/src/remote/transfer/{data_plane,sink}.rs`; `crates/blit-cli/tests/one_write_that_fails.rs`, `tests/common/mod.rs` (a daemon started under a file-size limit), a comment in `tests/job_retry.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Found beside it, not fixed: when the run does end on a write (out of room, with `--force-grpc`), the command prints "partial data at the destination is preserved; re-run…", which is not so for a single streamed file — its partial is removed (to the consistency sweep's wordings, H27).
- A daemon under a file-size limit logs its own performance-history write failure with a source location (C6).
- Over quota was not produced by a run: it goes through the same test as out of room, which is guarded.
- No message changed. A destination of the build before still ends the session; the next raise names this rule.
- Unix guards; not run on macOS or Windows.
