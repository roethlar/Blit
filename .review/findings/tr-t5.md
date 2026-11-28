# tr-t5: the help and the manual say what the rulings made true

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T5 (said): the help and the manual say…`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T5), read and written by the working agent; for the next openreview.

## What the plan asks
T5 and AC-7: the help and the manual say T1 with its coarse-time consequence, T2, the written-through link with `--resume`'s difference by system, and the `--ignore-existing` partial in both its outcomes; the CHANGELOG names the changed default.

## Read against the tree (2026-11-28, at `b319a4ac`)
- **T1** — the manual: HOW A FILE IS JUDGED UP TO DATE (the three steps; a file changed within one second to the same size; a destination of coarser times, FAT, sent again each run, `--size-only` there). There. The CHANGELOG: "another time is copied — newer as well as older … The default used to send a same-size file only when the source was the newer". There. **The help: said nothing.**
- **T2** — the manual: two names that are one file (a run), `jobs retry` (the places), `--dry-run` (what it can see, and its note). There, each from its slice. **The help: said nothing.**
- **The written-through link, and `--resume`'s difference** — the manual: "At the destination" and the `--resume` option. There. **The help: said nothing.**
- **`--ignore-existing`, a write that fails** — the manual said the first end ("removes the partial file it made") and **not the second**: where the partial could not be removed.

## What
- The manual: under `--ignore-existing` a failed write removes its partial "with `--resume` too: a retry starts that file again. Where the partial could not be removed, it is kept and the file is reported as not copied (`an incomplete copy was left at the destination`); a retry keeps what stands there, and copies the file once nothing does." — as the guards of cr-ecm13-1 and cr-ecm11-2 pin it (`an_ignore_existing_run_leaves_no_partial_for_a_retry_to_write_over`, `an_ignore_existing_retry_of_a_single_file_knows_where_its_copy_was_left`).
- The help: `copy --help` and `mirror --help` gain a section, WHICH FILES ARE SENT — the default comparison and the coarse-times consequence, two names that are one file, the written-through link and `--resume`'s difference — and `--ignore-existing`'s own help says both ends of a failed write. `-h` stays short; `move`, which takes no comparison option, is not shown the section.

## Guard proof
- `cli::tests::the_help_says_which_files_are_sent` (every system): each sentence in the long help of `copy` and of `mirror`; not in `-h`; not in `move`'s.
- Mutations, by hand: `mirror`'s help not given the section — red ("mirror --help lacks …"); `--ignore-existing`'s help as it was — red. Restored: green.

## Files changed
- `crates/blit-cli/src/cli.rs`.
- `docs/cli/blit.1.md`, `docs/plan/TRANSFER_RULINGS.md`, `CHANGELOG.md` — the words.

## Known gaps
- **Windows**: the plan asks that the Windows half of the linked-destination rule be promised in the manual only once it has been run there. The manual says what the code does there by reading ("On Windows it is written through"), as it does for every Windows sentence added in this plan's slices; none has been run. Blocked on a host.
- A write made to fail in the middle could not be produced by hand for a last look (a limit on a file's size fails at the pre-sizing, before any byte; a full disk ends the run): the second end's words rest on the guards named above.
- The acceptance criteria's boxes are the owner's to tick.
