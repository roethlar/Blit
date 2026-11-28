# check-dir-vs-file-missed: a file where the other side has a directory is a difference whichever side has which

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix check-dir-vs-file-missed`)
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`mkdir -p s2/x d2; echo f > d2/x; blit check ./s2/ ./d2/` — "no differences found", exit 0; the manual says a file at a path where the other side has a directory is a difference. The source's loop passed over directories, and the destination's asked only whether its path was among the source's files.

## Intake
Admitted.

## What
- A destination file at a path where the source has a directory is a difference, by its name, `type mismatch` — with `--one-way` too, since the destination holds that path differently. (A source file against a destination directory already was.)
- What the directory holds is reported missing on the other side, file by file, as every regular file is compared by its path; the manual names one exception only (a directory that could not be read).

## Guard proof
- `check::tests::a_directory_against_a_file_is_a_difference_whichever_side_has_which`; with the real binary, `check_reports_a_directory_against_a_file_whichever_side_has_which` (`crates/blit-cli/tests/single_file_copy.rs`): both ways round, an empty directory and one holding a file, with and without `--one-way`, text and `--json`. Every system.
- The new arm made to do nothing: both red, the binary's with the finding's own symptom. Restored: green.

## Files changed
- `crates/blit-core/src/check.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Run on Linux only.
