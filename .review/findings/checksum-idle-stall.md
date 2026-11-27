# checksum-idle-stall: a transfer fails when the data plane is idle past the stall limit, though nothing is owed

**Severity**: HIGH — a transfer that has nothing wrong with it fails, exit 1; verifying a large tree that is already in step is the case that always meets it.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix checksum-idle-stall`)
**Reviewer**: none — found by GitHub CI run 45957225651 (`c8d5bbb5`, 2026-11-27) on macOS and reproduced on Linux; the rule is the owner's (D-2026-11-27-1); written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
- **macOS CI**: `remote_move::a_move_never_removes_bytes_nobody_was_sent` — a pull-move with `--checksum` of six 512 MiB files that are the same at both ends, which there took 123 s — ended `session DATA_PLANE_FAILED: data-plane send pipeline failed: writing transfer terminator: Broken pipe (os error 32)`, exit 1. Nothing was removed at the source: the failure was safe, and wrong.
- **Linux, release build**, a local daemon, a `--checksum` pull of 24 files of 16 GiB, sparse and identical at both ends: **exit 1 after 184 s** before the fix; with the fix **exit 0 after 146 s**; with the fix taken out of the same build by hand, exit 1 after 196 s with the same message.
- **Why**: every data-plane socket was read under a guard that gave it up after 30 s without a byte, whether or not a byte was due. While both ends hash, none is; the source's terminator, written when the hashing is done, met a closed pipe.
- **The same fault, wider than first seen**: a `mirror`, which must hold every payload until its scan is whole, failed the same way when the scan outlasted the limit after its first grant (`needs_held_until_manifest_complete_are_not_owed_in_both_layouts` is red without the fix, `writing tar shard count: Broken pipe`).

## Intake
Admitted 2026-11-27; the owner ruled option (a) the same day — "Only when bytes are owed" (D-2026-11-27-1).

## What
- **The limit counts only while bytes are owed.** A socket counts a pending read only while (1) a record is in flight on it — from the record's tag to its end, a resume record from its first block to its last (`RecordInFlight`), the clock running from that socket's last byte as before; or (2) the session is owed bytes no record has begun to carry (`SessionOwed`), the clock running from when that became so, and held off while any socket of the session is receiving. With nothing owed a read waits without a limit; a change in the account wakes it (`StallGuard::while_owed`).
- **Who keeps the account**: the destination's need ledger, which already holds every grant. A need is owed once it has been asked for in full — at its grant, or for a resume need when its hash list has gone out — **and the source's `ManifestComplete` has arrived**: until then the contract lets the source hold every payload, and a `mirror` must. From `SourceDone` every socket owes its END, so a socket whose END never comes is still given up.
- **Not changed**: the sending side's guard (it counts only while bytes sit unsent, which hashing never causes); the wait that chooses which error to report after a data-plane failure; the wire, the proto, the contract number; any option.
- A session that ends still aborts its receive tasks; a socket whose account's keeper is gone applies the limit, so no task can linger.

## Guard proof
- Fourteen new guards, none platform-gated: the guard on a paused clock (5), the ledger's account (2), a receive worker on in-memory sockets (5), and two whole sessions over real TCP in both socket layouts with a 1 s limit — a `--checksum` copy whose source is held for three limits after `ManifestComplete`, and a `mirror` whose walk pauses after its first chunk is granted.
- The agent's mutations, each made by hand and restored: the fix removed (5 red — `transfer stalled: no data received` where nothing was owed — and the two "must still trip" guards green); the guard ignoring the account (4 red); no `ManifestComplete` gate (the mirror session red, `Broken pipe`); no `SourceDone` rule (`owed bytes that never come must trip the stall limit`); a guard that never counts (7 red: the fix cannot be made too weak unseen); a resume grant owed at its grant, and no hold-off for a sibling's bytes (3 red).
- The working agent's own: the account made always true — the old rule in the new code — 6 red; restored, 34 green.
- `a_move_never_removes_bytes_nobody_was_sent` passes on Linux; on macOS it is the next CI run's to say.

## Files changed
- `crates/blit-core/src/remote/transfer/stall_guard.rs` — `RecordInFlight`, `SessionOwed`, `StallGuard::while_owed`.
- `crates/blit-core/src/transfer_session/need_ledger.rs` — the account (`owed_bytes`, `manifest_complete`, `source_done`, `hashes_sent`).
- `crates/blit-core/src/transfer_session/data_plane.rs`, `transfer_session/mod.rs` — the account carried to every receive worker, in both layouts.
- `crates/blit-core/src/remote/transfer/pipeline.rs`, `session_client.rs` — the record's flag.
- `CHANGELOG.md`, `docs/STATE.md` — the words.

## Known gaps
- **A source that wedges while it scans is no longer given up after 30 s by the data plane**: nothing is owed until its scan is whole. That is the ruling's own consequence ("a connection on which nothing is owed waits without a limit"); a peer that is gone is still told by the control stream and the sockets' keepalive.
- **Read by the agent, not measured, and older than this change**: the destination does not notice a receive worker that has given its socket up until `SourceDone` — so a source that wedges with bytes owed leaves the session hung after the limit trips, where it should fail. Admitted separately (`stall-unnoticed-until-source-done`).
- A record's clock still includes the destination's own time handling it.
- Not run on Windows or macOS: there is no code for one platform in the change; Windows was held to the cross-target lint.
- `probe_checksum_idle.sh` addresses the daemon's root export as a module (`HOST:PORT:/tree/`), which this build refuses; the agent ran a copy with `HOST:PORT://tree/`. The script is a session tool, not the repository's.
