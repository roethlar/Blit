# local-move-loses-uncarried: a local `move` deletes what it never carried, and reports success

**Severity**: HIGH — data is destroyed while the command exits 0: every link in the source (its target's text is the data), and every directory that held only links or nothing.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — found 2026-11-27 by the reading made for `docs/plan/TREE_FIDELITY.md`, then measured; for the next openreview.

## Evidence
Release build at `c8d5bbb5`, Linux, `blit move -y src/ dst/`, both local:
- the source: `a.txt`; `link-to-file -> a.txt`; `link-to-dir -> sub`; `onlylinks/out -> ../elsewhere/target.txt`; `dangling -> nowhere`; `sub/empty/` (an empty directory);
- the run: `Copied: 1 file(s), 5 B`, **exit 0**;
- the destination afterwards: `a.txt`, and nothing else;
- the source afterwards: gone, all of it.
- **Why**: no transfer carries a link or an empty directory (the one source walk keeps regular files only), and a local move then removes the source whole (`remove_dir_all`, `crates/blit-cli/src/transfers/mod.rs`) instead of removing what was carried.
- A move through a daemon does not do this to a link: it leaves it and exits 1, saying it is something "a move does not carry" (`crates/blit-cli/tests/remote_move.rs`, `a_move_removes_what_it_sent_and_leaves_what_it_did_not`). It does remove the empty directories it never carried.

## Intake
Admitted. It is the fault the owner named on 2026-11-26 — a tool that can "erroneously delete files or skip files while reporting success … is dangerous" — in the one verb whose purpose is to delete. Older than every Active plan.

## The fix to be made
A local move removes what it carried and nothing else, by the account the daemon's move already keeps: what it did not carry stays where it was, is said, and makes the exit status non-zero — one rule for a move on every route. When `TREE_FIDELITY.md` lands, links and empty directories are carried and a move then removes them rightly.

## Known gaps
- Not fixed.
