# lj-2e: check --files-from resolves the list by the same rules and compares its entries

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land LIST_JOBS slice 2 (check): check --files-from resolves …`)
**Reviewer**: none — a plan's slice (`docs/plan/LIST_JOBS.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6): by hand with the stack's build, its own mutations; for the next openreview.

## What the plan asks
"`check` with a list": the same rules, the entries compared, the skipped lines said the same way, exit 2 where any was skipped; no job, no question.

## What
- `check::compare_selection`: the list's entries on each side, each reached beneath its root as a list's job reaches it; a listed folder with everything in it.
- The skipped lines and the exit status as `copy`'s; `--json` gains a `list` object.
- A list's source typed as a link is held as typed, and compared as the link.
- Stacked on master, `compare_trees` holds both this and `tf-5m` (a link named as the source is compared as the link, first; then the body this commit moved to `compare_trees_of`) — merged by the working agent, `scripts/resolve_lj2e_check.py` in its notes.

## Guard proof
- `check_with_a_list_compares_its_entries_and_says_what_it_skipped`, `a_list_given_with_a_source_typed_as_a_link_is_of_the_link_itself`; `tf-5m`'s guards of `check link other` still pass on the merge.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2959 passed over 93 binaries where master's was 2903 over 92. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-core/src/check.rs`; `crates/blit-cli/src/check.rs`; tests.
- `docs/cli/blit.1.md`, `CHANGELOG.md`.

## Known gaps
- None found.
