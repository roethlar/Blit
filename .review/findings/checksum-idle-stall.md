# checksum-idle-stall: a `--checksum` transfer fails when hashing keeps the data plane idle past the stall limit

**Severity**: HIGH — a transfer that has nothing wrong with it fails, exit 1; verifying a large tree that is already in step is the case that always meets it.
**Status**: Admitted — open. Ruled 2026-11-27 (D-2026-11-27-1): option (a), the limit counts only while bytes are owed; the fix is to be made.
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — found by GitHub CI run 45957225651 (`c8d5bbb5`, 2026-11-27) on macOS and reproduced on Linux; for the next openreview.

## Evidence
- **macOS CI**: `remote_move::a_move_never_removes_bytes_nobody_was_sent` — a pull-move with `--checksum` of six 512 MiB files that are the same at both ends, which there took 123 s — ended `session DATA_PLANE_FAILED: data-plane send pipeline failed: writing transfer terminator: Broken pipe (os error 32)`, exit 1. Nothing was removed at the source: the failure is safe, and wrong.
- **Linux, release build at `c8d5bbb5`**, a local daemon, `blit copy --checksum --retries 0 127.0.0.1:PORT:/test/tree/ landed/`, the files sparse and identical at both ends:
  - 4 files of 2 GiB: exit 0 after 3 s;
  - 24 files of 16 GiB: **exit 1 after 184 s**, the same message.
- **Why**: every data-plane socket is given a receive task under a stall guard the moment it is accepted (`StallGuard::new(socket, TRANSFER_STALL_TIMEOUT)`, `crates/blit-core/src/transfer_session/data_plane.rs`; 30 s, `remote/transfer/stall_guard.rs` — "Owner decision … no-bytes-for-30s"). While both ends hash, no byte is due on those sockets; after 30 s of none the receiver gives the socket up, and the source's terminator, written when the hashing is done, meets a closed pipe. The guard measures bytes on a socket, not whether any are owed.

## Intake
Admitted. The run's own outcome was right until the guard cut it: nothing needed sending. It is older than every Active plan; CI's macOS job, slower at hashing, is where it first showed.

## Options (the owner's)
- **(a) The guard waits only while bytes are owed** [recommended]: a data-plane receiver counts idle time only while the destination has asked for something it has not yet received in full, or a record is in flight. With nothing asked for, a socket waits for its next record or its terminator without a limit; a dead peer is still told by the control stream closing. No change on the wire.
- **(b) The source says it is alive**: a keep-alive record on the data plane while the source hashes or waits. A change on the wire (a contract version); it keeps the 30 s rule as it is, and tells a source at work from a wedged one.
- **(c) The sockets are opened only when the first payload is ready**: no idle socket before then; idle gaps between payloads later in a run (a long hash between two needed files) remain.

## Known gaps
- Not fixed. Until it is, `a_move_never_removes_bytes_nobody_was_sent` fails wherever hashing its files takes more than 30 s (macOS CI), and a `--checksum` run over a large unchanged tree through a daemon fails.
