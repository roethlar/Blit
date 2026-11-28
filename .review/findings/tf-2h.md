# tf-2h: a daemon pulling from another daemon writes beneath the destination its check judged and held

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (a daemon pulling from another, i…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own, stacked on what had landed meanwhile and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D12: a daemon that pulls from another daemon checked its destination by its PATH (`resolve_contained_path`) and handed the path on. The session then held whatever that path named when it began — after the connection to the source was made. Made to happen with a seam placed after the check, and with a relay in the real binaries: a link out of the module put at the path in between had the whole tree written **outside the module**, exit 0, "complete: 2 file(s)"; another directory put there had the tree written into it.

## What
- `DestinationTarget::Held(PathBuf, Arc<Within>)` (and `From<PathBuf>`): a destination initiator given a root its caller judged and held installs that hold as the session's resolved destination, so its sink writes beneath it exactly as a served push's does. `run_pull_session_with_client` takes `impl Into<DestinationTarget>`; callers that pass a path are unchanged.
- `delegated_pull` holds the destination where it judged it (`transfer::hold_the_destination`, the served push's own: the deepest part that stands, reached a name at a time, never through a link, inside the module) and hands the hold on. **The path check is kept.**
- Added once for a run: one canonicalize, and an open for each name of the held path. For each file: nothing.
- Off Unix nothing is held, and the destination is written by its path as before.

## Guard proof
- `transfer_session::tests::a_pulled_destination_writes_beneath_the_root_its_caller_held` (each way a destination reaches a place; a root that is there, and one two names of which are not; a link out, or another directory). The agent's mutation — the hold not installed: 2 files in the directory put at the path, or written outside.
- `delegated_session_e2e::a_delegated_destination_is_written_beneath_the_root_its_check_held` (the real service, in-process daemons) and `crates/blit-cli/tests/delegated_destination_held.rs` (**the real binaries**: a relay holds the destination daemon's connection to its source while the path is given away).
- The working agent's own mutation, on the stacked tree: the daemon hands the destination on by its path again — both red (written outside the module; into the other directory, exit 0). Restored: green.

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs`, `remote/transfer/session_client.rs`; `crates/blit-daemon/src/service/delegated_pull.rs`, `transfer.rs`; the guards.
- `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- The writers' own checks still judge by the path (`tf-2f`'s gap): with another directory at the path, files are written into the held directory and then removed again — those entries fail, and empty directories are left in the held one.
- The sink still makes a hold by path first, which the given hold replaces (two canonicalizes and an open, once for a run).
- `DestinationTarget::Held` is a new variant of a public enum of `blit-core`.
- The daemon-crate guard runs by the kernel's walk only (the switch that turns it off is the core crate's own); the core guard runs both ways. Windows and macOS: compiled and linted only.
