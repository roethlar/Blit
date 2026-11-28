# tf-2j: ls, find and du of a module reach their start by one walk beneath the root held, and read the place they reached

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (a listing's start beneath the he…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own, stacked on what had landed meanwhile and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D12: a listing's start was found with a canonicalize and then reached from the root a name at a time — an exchange between the two was an error, never a way out. But a start read THROUGH a link (typed `link/`, or a link `ls` follows, or `find -H`) was found by its path again at each look and at each entering: its target exchanged between them, another directory was listed.

## What
- With a root, the start's root is held, and the start is reached by one walk beneath it (`copy::lead_beneath`). A start read through a link is reached ONCE; what was reached is kept, and it is what is looked at and what is entered.
- **The rule is the listing's own, kept**: where the start leads, through every link on the way and the one it is read through, must lie in the root; its own last name is not followed unless it was typed with `/` or the verb follows it. A link that climbs above the root and comes back in by name (`alias -> ../module/real`) is followed, as it always was; the copy's walk refuses that one (a writer never leaves its destination), which is why the copy's `resolve_beneath` is not used here. The walk shares its primitives.
- A refusal for leading out is a TYPE (`path_safety::LeadsOutOfTheRoot`; D-2026-11-24-1): the copy walk makes it, the listing maps it by type to its own refusal (`Permission denied`, "it leads out of the directory it is read in", unchanged), and `deletion`'s private type is the same one in its own words.
- `ls`, `find` and `du` share the start. `df` lists nothing (unchanged); `rm` and `find -delete` reach their starts by deletion's walk (unchanged). The daemon's checks of the request by path are kept as its gate.
- System calls for a start M names deep (Linux): `ls m/a/b` about 2M+5 before, M+4 now; `ls m/a/b/` about 6M+13 before, M+8 now.
- **Mended by the working agent**: once a way had climbed above the root, the agent's walk read ALL that followed by its names — so `../module/hop/../x`, where `hop` is a link, was taken for `x` in the root, and a target typed as a directory (`…/file/`) lost that. Neither left the root; both read another place than the kernel does. Now only the `..` that follow at once are taken by name (above the root a name is what it says: the root's path has no link in it), what comes after a name is walked, and a way typed as a directory stays one.

## Guard proof
- `held::start_tests` (each way): `a_start_read_through_a_link_lists_the_place_it_was_reached_at`, `a_start_is_reached_by_one_walk_never_judged_by_its_path_first`, `a_link_that_climbs_out_and_back_in_by_name_is_followed`, `a_start_whose_way_leads_out_is_refused_by_a_type`, and the working agent's `a_way_that_climbs_and_comes_back_is_walked_not_read_by_its_names`. Rewritten: the second case of `listing::tests::a_listing_reads_nothing_outside_its_root`.
- The agent's mutations: look and enter by path again (the other directory listed); the old canonicalize first; an above-root `..` refused; the walk's refusal untyped; the mapping removed — each red.
- The working agent's own: what follows a climb read by its names again; a way typed as a directory losing that after a climb — each red in the new guard. Restored: green.

## Files changed
- `crates/blit-core/src/held.rs`, `listing.rs`, `copy/file_copy/resume.rs`, `copy/mod.rs`, `path_safety.rs`, `deletion.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md` — the words.

## Known gaps
- A start with a root whose last name is `..` or `/` still goes by its path; the daemon never sends one.
- The walks disagree on two corners, as before: the copy's refuses `../module/x`, which the listing, `rm` and `find -delete` follow; a link to the root by another path through an outside link is taken by the listing and the copy and refused by `rm` and `find -delete`.
- Windows: unchanged (by reading). macOS: compiled and linted only; its way — a name at a time — ran on Linux with the kernel's walk switched off.
