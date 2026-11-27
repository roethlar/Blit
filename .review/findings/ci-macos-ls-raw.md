# ci-macos-ls-raw: the `ls` guards' tree wrote a name APFS refuses

**Severity**: MEDIUM — two `ls` guards fail on macOS, where the code is right.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-macos-ls-raw`)
**Reviewer**: none — GitHub CI run 45957225651 (`c8d5bbb5`, 2026-11-27), macOS; for the next openreview.

## Evidence
GitHub CI run 45957225651, macOS, the first run under `--no-fail-fast` (every binary run):
- `ls_json_gives_the_entries_and_what_the_path_was` and `ls_prints_names_and_tells_a_file_from_a_directory_holding_one`: `crates/blit-cli/tests/ls.rs:116`, `Os { code: 92, … "Illegal byte sequence" }` — the tree's `bad\xffname`, which APFS does not take. ci-macos-find-raw's fault, in the `ls` fixture.

## Intake
Admitted; the fixture's, not the code's.

## What
The tree makes the name that is not text only where the filesystem takes one, and says whether it did (`Made { twins, raw_name }`); the JSON guard checks that name's bytes only where it was made.

## Guard proof
- The `ls` guards: 10 pass on Linux.
- APFS's answer made here — the name refused: with the fixture as fixed, 10 pass; with the fixture as it was, four fail (the two CI names, and the two Linux comparisons).
- On APFS itself: the next CI run.

## Files changed
- `crates/blit-cli/tests/ls.rs` — `tree`, `Made`; the JSON guard.

## Known gaps
- On macOS the name that is not text is not listed: it cannot be made there.
