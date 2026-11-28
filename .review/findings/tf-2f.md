# tf-2f: a served destination is written beneath the root the resolver reached and held

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (a daemon's resolver, for what it…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D12, for what a daemon WRITES (`tf-2d` did what it reads): the daemon checked a destination's path against its module and then handed the path on; the writers held their root by whatever that path named when they began.

## What
- `Within::reach_within`: the deepest part of the destination's path that exists — through every link — must lie in the module; that place is opened from the top a name at a time, never through a link, and HELD; the names not there yet are made by descriptor beneath it when the first entry needs them. A destination that is one file is held by nothing, as before.
- The daemon's resolver holds the destination whenever this end writes (`hold_the_destination`); the hold travels with the resolved endpoint (`ResolvedEndpoint::destination_root`, a new public field) into the sink (`with_held_root`), whose checks judge against the same root.

## Guard proof
- `transfer_session::tests::a_served_destination_writes_beneath_the_root_its_resolver_held` — each way, for a root that is there and for one whose last two names are not: after the resolve the root's path is given a link out, or another directory; nothing is written outside the module, nothing into what took the path. `held_parent_tests::a_destination_reached_within_a_module_is_held_where_it_was_judged`. The daemon's `a_served_destination_is_written_beneath_the_root_the_resolver_held` (the real resolver).
- The agent's mutations: the sink ignoring the held root (the files landed in the directory put at the path, and were called a success); the daemon holding nothing; no module check — each red.
- The working agent's own: a destination not there yet held at its deepest part with its missing names forgotten — `a_destination_reached_within_a_module_is_held_where_it_was_judged` and the daemon's guard red. Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/mod.rs`, `remote/transfer/sink.rs`, `transfer_session/mod.rs`; `crates/blit-daemon/src/service/transfer.rs`.
- `docs/cli/blit-daemon.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **A daemon pulling from another daemon still holds its destination by path** (the delegated route's own way in). Next.
- **The writers' checks still judge by the path**: once a root's path has been given to something else, they refuse what the held place would take — the entries fail, or the session ends as for a destination that is gone. Nothing goes outside or into what took the path; the files are reported as not copied, which is true of the path the user named.
- `mirror`'s delete pass on a daemon reaches its root again by its path as the pass begins, not from the resolver's hold.
- **Windows holds nothing**: files are made, opened and removed by path there, links and junctions followed, as before. No Windows behaviour was written; it compiles and lints.
- **macOS has not run any of this.** Its way — a name at a time, no kernel walk — was run here on Linux with `openat2` switched off, in every guard; macOS's CI is its first run there.
