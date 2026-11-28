# check-file-dir-empty-name: a file checked against a directory is compared with the file of its name in it, and every list names it

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix check-file-dir-empty-name`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit check ./file.txt ./dir/` printed `Missing on destination (1):` and `+ ` with nothing after it; `--json`: `"missing_on_dest": [""]` (the sweep's F30). Read and run by the agent that fixed it: a file against a file was meant (one entry, known by the source's name) but a difference was shown with no name; a file against a directory read the directory as a tree; a directory against a file showed `- ` with no name — a pair `copy` cannot make at all.

## Intake
Admitted.

## What
- **A file against a directory** is compared with the file of its name in that directory — where `copy FILE DIR` puts it, with a `/` after the directory or none. Nothing of that name there: `Missing on destination: + Report.txt`. A directory of that name: a type mismatch. What else the directory holds is not asked about.
- **A file against a file, and a file against a directory**, show their one entry by the source's name in every list, text and `--json`.
- **A directory against anything that is not a directory is refused** before anything is read, exit 1: "the source X is a directory and the destination Y is not: give a directory to compare it with".
- How two DIRECTORY operands are read — whether a `/` after the source matters, as it does for `copy` — is untouched: that is the owner's.
- The operands' help says a file may be given.

## Guard proof
- `check_names_the_file_it_compares_and_refuses_a_directory_against_a_file` (`crates/blit-cli/tests/single_file_copy.rs`; runs on every system): a file against a directory with and without `/`, against a file, nothing there, a directory of the name, and a directory against a file refused with and without `--json`.
- No name shown: red (path ""). No join with the directory: red (a type mismatch against the directory itself). "Not there" not told apart: red. A directory of the name walked into: red. No refusal: red (it compared). Restored: green.

## Files changed
- `crates/blit-core/src/check.rs`, `crates/blit-cli/src/cli.rs` (the operands' help); the guard.
- `docs/cli/blit.1.md` — the words.

## Known gaps
- A file against a directory whose entry of that name cannot be looked at still ends the run, exit 1, in words that say the destination "does not exist".
- Not run on Windows or macOS.
