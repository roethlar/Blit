# tr-t2d: a dry run says what only a run can find

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T2 (a dry run): a dry run says what on…`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
T2, "A dry run claims by looking, not writing". Measured before, on this build: two names that are hard links to one existing destination file were found by looking and reported, exit 2 — but in a run's words ("1 file(s) did not land at the destination … re-run the same command to converge"); `A` and `a` to an empty destination: "Copied: 2 file(s)", exit 0, and no word; a `mirror --dry-run` that would write `report` through `report -> backing`: "kept …/backing: this run vouched for it…".

## What
- A dry run's block says what WOULD happen: "N file(s) would not be copied:", the clash in a run's words, "Everything else in the manifest would be copied."; a mirror says "…/backing would be kept: a run would vouch for it as report; a mirror deletes nothing it claimed".
- Where nothing stands a dry run cannot see that two names will be one file. When the names it would make where nothing stands hold two, in one folder, that differ only in case, it says so once, on standard error: "NAME and name differ only in case; where the destination ignores case they are one file, which a dry run cannot see: only a run finds it, copies one, and reports the other as not copied" — and counts any further such names.
- **What is said is the same every time**: the pair named is the one that comes first by name, the lesser of the two first — never the order the checkers met the names in, for they run side by side. Found by this slice's own gate: the note named its pair in either order, run by run, and the guard with the real binary failed 9 runs in 24.
- **When it is said** is decided from the source's names alone (a dry run cannot learn whether the destination folds without writing): never for a tree with no such pair, always for one with it. No field on the wire: a dry run is between two local paths only.

## Guard proof
- With the real binary (`one_file_two_names.rs`, Unix): `a_dry_run_reports_the_clash_it_can_see`; `a_dry_run_says_a_clash_where_nothing_stands_is_found_only_by_a_run` (it ran in all three gates, on the folding filesystem against a destination that folds). Units: `failures::a_dry_run_says_what_a_run_would_do`, `transfer_session::a_dry_run_notes_names_that_differ_only_in_case`. Changed in place: `a_mirror_keeps_the_file_it_wrote_through_a_link` asks for "backing would be kept" under a dry run.
- `transfer_session::tests::a_dry_runs_note_is_the_same_whatever_order_the_names_were_met_in` (the working agent's, with the mend): the names not put in order — red; restored, green, and the guard with the real binary passed 25 runs of 25.
- The agent's mutations: the note off; the dry run's wording off; "would be kept" off; the dry run's claim by looking off — each its guard red.

## Files changed
- `crates/blit-core/src/claims.rs`, `transfer_session/mod.rs`, `local.rs`; `crates/blit-cli/src/transfers/failures.rs`, `local.rs`, `mod.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TRANSFER_RULINGS.md` — the words.

## Known gaps
- The note covers case only — not the two forms of an accented letter, nor what else Windows folds.
- It is on standard error only; `--json` does not carry it.
