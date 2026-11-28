# tf-2d: a served source is read beneath the root the resolver reached and held

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (a daemon's resolver, for what it…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D12, as far as what a daemon READS: the daemon checked a request's path against its module and then handed the path on; what the path named when the files were read could be something else.

## What
- `SourceRoot::reach_within`: where the request's path leads, through every link, must lie in the module; that place — a path with no link in it — is opened from the top a name at a time, never through a link, and HELD. The source is then read beneath that held place (`tf-2a`): the directory the check judged, never what its path names later. A root that is one file is held as its directory and its name there.
- The daemon's resolver holds the source whenever this end reads (`hold_the_source`); the hold travels with the resolved endpoint into the source. A root leading out of the module is refused as before.

## Guard proof
- The daemon's `a_served_source_is_read_beneath_the_root_the_resolver_held` (the real resolver: a directory exchanged after the resolve is not read through; a root leading out is refused); `a_served_source_reads_beneath_the_root_its_resolver_held` (the wiring); `a_root_reached_within_a_module_is_held_where_it_was_judged`.
- The agent's mutations: the core ignoring the held root (red: what lay outside arrived); the daemon holding nothing (red); a one-file root opened following a link (red). The working agent's own: a root leading out of the module not refused by `reach_within` — its unit guard red (the daemon's own stays green: its resolver's check by path refuses first); restored, green.
- Folded in: the guards' seam exchanges a directory once however many readers or writers meet it at once (the Btrfs run caught two workers both renaming).

## Files changed
- `crates/blit-core/src/rooted.rs`, `transfer_session/mod.rs` (a new public field, `ResolvedEndpoint::source_root`), `crates/blit-daemon/src/service/transfer.rs`.
- `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md` — the words.

## Known gaps — what of slice 2 is NOT built
- **The destination role of a daemon**: its resolver still hands back a path, and the destination holds its root by that path.
- **The held parent off Linux**: on macOS a destination's opens and the making of directories are still by name (it needs a descriptor kept for each parent, or it costs calls on every file).
- **Listing and the making of directories by descriptor**: listing already went through held directories on Unix, its start still judged by path; directories are made by path off Linux.
- **No guard drives these races with the real binaries**: no seam can be reached from outside the process.
- **Windows holds nothing**: there a source file is still opened by its path, links and junctions followed, and what is deleted or written is reached by its path. Blocked on a host; no Windows behaviour was written.
- The guards are Unix's and ran on Linux; macOS's CI is their first run there — the walk a name at a time is macOS's only way.
