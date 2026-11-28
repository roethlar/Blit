# tf-2e: off Linux a destination's writers open and make beneath the root they hold

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (the held parent on every Unix): …`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D5: each operation on an entry is made relative to its held parent directory. On Linux a destination's opens already went beneath its held root by one `openat2`. Where the kernel has no such walk — macOS always, an older Linux — files were opened and directories made by NAME: a link put on the way between a writer's check and its write was followed, and the file written outside.

## What
- A destination's root is held on every Unix (`copy::Within`), and where the kernel cannot walk beneath it, every open, exclusive creation and directory-making goes a name at a time from that held root, never through a link (the walk that was Linux's alone — `resolve_beneath`, `make_dirs_beneath` — now every Unix's). A link standing AT a file's name inside the destination is still gone through, as ruled; one leading out is refused.
- **So that it costs nothing a file: the parents are held.** A bounded cache of parent directories for the run (`copy/file_copy/parents.rs`): at most min(64, an eighth of the process's limit on open files) across the whole process — 32 at macOS's default limit; at the bound a cache lets its least recently used go; one that holds nothing walks from the root each time, which is right, only slower. Each use first asks, in one call from the held root, whether the place still leads to the directory held (device and file number): if not, it is let go and walked again, and that walk refuses a link out.
- Linux with `openat2` behaves exactly as before; the cache is used only where there is no kernel walk. (And a file made takes one look at its handle where it took two.)

## Measured (46,000 files in 460 directories, release build, five runs, medians in ms; a shared machine, ±10%)
- Linux, as it was and as it is — local fresh, local nothing to do, push fresh, push nothing, pull fresh, pull nothing: 719 / 268 / 915 / 401 / 786 / 344 before; 666 / 286 / 884 / 387 / 795 / 363 after.
- **macOS's way, measured on Linux with `openat2` switched off**, a tree four directories deep, local fresh: 845 by name (as before), **857 with the held parents**, 989 walking from the root for every file. System calls for each new file, counted by construction (no tracer is installed): four before and four now on macOS; three now on Linux where there were four.

## Guard proof
- Each guard runs BOTH ways on Linux — by the kernel's walk and a name at a time — so what macOS will run has been run. `held_parent_tests`: `a_directory_exchanged_for_a_link_after_it_was_held_is_not_written_through`; `a_directory_exchanged_just_before_the_open_is_never_written_through` (the seam runs after the writer's check); `a_link_within_the_destination_is_still_gone_through`; `the_files_of_one_directory_walk_to_it_once`; `a_tree_deeper_and_wider_than_the_bound_lands_whole` (a bound of 4, twelve trees six deep: never more than 4 descriptors beneath the root, counted from `/proc/self/fd`, and none after). `parents::tests::a_cache_holds_no_more_than_its_bound_and_lets_the_oldest_go`. Through a session: `a_link_put_on_the_way_after_the_writers_check_is_never_written_through`.
- The agent's mutations: the held parent answering without its look (files landed in the directory moved aside); opens and directory-making by name again (files written OUTSIDE); the cache never holding (50 walks for 50 files); the bound ignored — each red.
- The working agent's own, on the rebased tree: where the kernel cannot walk, a link standing at a file's name opened by its path — three of `mode_tests` red (`an_absolute_link_to_an_alias_of_a_file_beneath_the_root_is_followed`, `an_alias_goes_up_only_into_the_directory_it_came_down_through`, `an_alias_is_had_in_the_directory_it_reached`). Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/mod.rs`, `parents.rs` (new), `resume.rs`, `copy/mod.rs`, `held.rs`, `rooted.rs`, `transfer_session/mod.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **macOS's copy between two local folders still acts by name** (its own branch: the probe, the clone, the creation, the stamp). It can only be written where it can be run.
- Between a held parent's look and the open in it, a directory exchanged lands the file in the directory HELD — never through the new link; with `openat2` the kernel would refuse instead.
- A held directory moved, whole, out of the destination to a place another name inside leads to passes the look; that needs write access outside the destination.
- Linux's fallback for an absolute link on the way still walks for each open, as before.
- **Windows holds nothing**: files are made, opened and removed by path there, links and junctions followed, as before. No Windows behaviour was written; it compiles and lints.
- **macOS has not run any of this.** Its way — a name at a time, no kernel walk — was run here on Linux with `openat2` switched off, in every guard; macOS's CI is its first run there.
