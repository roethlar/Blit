# tf-5d: a move removes each link it carried, check compares links, and what did not land is said by its kind

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5d: a move removes each link it carried while it hold…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 5, first job), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6): read, thirteen scenarios by hand with its build, its own mutations; for the next openreview.

## What the plan asks
D11 (`move` and `check` for links) and D9's kinds where they were still said as files.

## What
- **`move`**: the walk records each link it puts on the manifest with the target it read; a move's account holds a digest of the path and that target; the removal reads what the link holds in the directory that holds it (`readlinkat`) and takes it, as itself, only while it holds that target still. One that holds another since, or was put there since, stays and is said as a link. A tree of files, directories and links moves whole, exit status 0, on every route; one link whose delivery failed keeps the whole source, as any failed entry does (D-2026-07-30-1). A Windows source carries no link yet: its links stay, as before.
- **`check`**: each walk lists links as entries, compared by the bytes each holds against what a link made here of the source's must hold (`link::must_hold` — the rule a link is made by, asked also on a system that makes none): another target is `link target differs`, a link only one side has is missing on the other. `check --help` says so, and no longer that links are skipped.
- **Said by kind**: one function says failed entries by what they are — the failure block, a move's refusal (from its failures where they are every one; `N entries` where they are not) and a daemon's row in `blit jobs` (`FAILED: 1 file(s), 1 directory and 1 link did not land`, from `TransferRecord.failed_by_kind`, the summary's exact set; absent where that set was cut). What a move leaves that is no file, directory or link is said as that.

## Guard proof
- By the real binaries: a tree with links is moved whole, locally and through a daemon each way, and kept whole when one link fails (`links_carried.rs`, `local_move_semantics.rs`, `remote_move.rs`); `check` says the same links are the same and names one that differs and one that is missing.
- In the core: a link goes only while it holds the target that was sent; links compared by what each holds; a link only one side has is missing on the other; failed entries said by what they are where the set says it; a daemon's record of a failed link on a push, on a pull's source and on a delegated pull's destination; `check --help`.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the three — 2859 passed over 89 binaries where master's was 2808 over 88. Windows and macOS: compiled and linted, not run — every refusal those systems make of a link is by build, and is guarded here only through a seam that names the system.
- The agent's mutations (eleven): nine red; the daemon's two notes of the count by kind are each green alone and red together, as its other counts are.
- **The working agent's own**: two, the same way — both red: a move taking a link whatever target it holds now (`a_link_goes_only_while_it_holds_the_target_that_was_sent`, `a_local_moves_removal_takes_what_was_sent_and_nothing_else`, `a_local_moves_removal_after_a_retry_takes_only_what_its_sessions_sent`; the real-binary move guards stayed green under it); `check` taking any two links for the same (`links_are_compared_by_what_each_holds`, and the real binaries' `check_says_the_same_links_are_the_same_and_names_one_that_differs`).

## Files changed
- `crates/blit-core/proto/blit.proto`; `src/moved.rs`, `deletion.rs`, `check.rs`, `entry_kind.rs`, `link.rs`, `remote/transfer/source.rs`, `transfers/failures.rs`; `crates/blit-cli/src/{cli,jobs}.rs`, `transfers/failures.rs`; `crates/blit-daemon/src/` (`active_jobs.rs`, `recents_store.rs`, `service/`); tests.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`, `docs/plan/TREE_FIDELITY.md`.

## Known gaps
- A move from a Windows source leaves its links, named, exit 1 (it sends none yet).
- `check` on macOS compares links by their bytes, as everywhere: a tree copied to a Mac lacks its links, and `check` says so.
- Each of the daemon's two notes of the count by kind is unguarded alone.
