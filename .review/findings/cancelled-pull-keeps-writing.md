# cancelled-pull-keeps-writing: a cancel overtakes the frames a daemon had queued for the pulling command

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cancelled-pull-keeps-writing`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A pull over a 2 MB/s link, cancelled: the canceller printed "Cancelled transfer …" and exited 0; the pulling command went on writing three more files and ended 13 s later; with one 40 MiB file already sent by the daemon, 16 s more, the file whole, then exit 1. A cancelled push stops in 0.02 s.

## Intake
Admitted.

## What
- A daemon queued its cancel behind every frame the session had queued for the peer — thirty-two of them, as much as a megabyte each. The served stream now has a lane of its own for a cancel, read before the queue (`ServedFrames`): the cancel is the next frame the peer reads, and what was queued behind it is never sent.
- Measured by the agent on its first build, the same link: 13 s became 1.4 s. What is already on the link — one stream window — is still written, then removed as any failed write's is.

## Guard proof
- `service::core::…::a_cancel_overtakes_the_frames_queued_for_the_peer`; real binaries through a relay that holds the link: `ended_early::a_cancelled_pull_stops_writing_what_its_daemon_had_queued`.
- The agent's mutation, run again on the ported tree: the cancel put back at the end of the queue — red.

## Files changed
- `crates/blit-daemon/src/service/core.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- The times are the first build's; they were not measured again on the tree that lands.
- What a peer already holds unread is still written before it reads the cancel.
