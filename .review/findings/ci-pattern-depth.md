# ci-pattern-depth: a pattern the glob parser refuses once widened is refused

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-pattern-depth: a pattern the glob parser refuses once…`)
**Reviewer**: none — found by CI on every system after the owner's `Cargo.lock` update (run 46923236937, `b9cf859c`); fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
CI, every system, run 46923236937 (`b9cf859c`): seven pattern tests failed — `one level deeper still parses`, `an include is compiled too`. Behind them, run by the agent with the base's binary: `blit copy --ignore-case --include '<s inside 100 nested braces>' src/ dst/` → `Source is empty: 0 files copied`, exit 0, where `--match-case` copies `s`. (An `--exclude` of that shape was still refused, by the check of the rule derived from it, in that rule's words.)

## Cause
`globset` 0.4.22 refuses alternations nested more than 100 deep in its PARSER; 0.4.20 parsed any depth and left the limit to the regex compiler. A pattern at that depth parses as typed; widened for `--ignore-case` it is one level deeper and does not parse. `CompiledPatterns::build` leaves a pattern that does not parse out of its set and compares it as text, and `validate_globs` asked only whether the SET could be built.

## Fix
- `validate_globs` refuses any pattern left out of a set it built, naming it (`… cannot be compiled with --ignore-case: …`), whatever stage of the library refused it. A daemon has the same check (`filter_from_spec` goes through it).
- The guards no longer take a number for the library's limit: `fs_enum::a_pattern_that_parses_and_cannot_be_compiled()` searches two shapes against the library that is linked and panics if neither gives one; the CLI's guard finds its depth by bisection against the binary. A later lock update moves nothing.

## Guard proof
- With the new check taken out, five core tests and the CLI's `ignore_case` guard fail in CI's own words; with every refusal of a widened pattern taken out, the CLI's mirror guard DELETES a file and fails (the agent's two mutations, restored).
- **The working agent's own**, on the commits stacked on master: one, run alone and put back from a kept copy, every named test green before and after — red: a pattern left out of a set that was built let through (`a_pattern_that_cannot_be_compiled_as_it_will_be_read_is_refused`, `an_open_is_validated_in_the_case_mode_it_carries`, `ignore_case_reaches_the_filter_and_the_wire`, `the_case_note_is_one_sentence_whatever_the_patterns_hold`, and the real binaries' `a_pattern_that_cannot_be_compiled_widened_is_refused_before_anything_is_deleted`).
- A pattern that cannot be read as typed (`[abc`) was refused before and is refused the same now — run by hand with both builds.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, nothing excused; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2885 passed over 91 binaries, as before the lock update. Windows and macOS: compiled and linted, not run; CI after the next push is the proof there.

## Files changed
- `crates/blit-core/src/fs_enum.rs`, `transfers/filter.rs`, `remote/transfer/operation_spec.rs`; `crates/blit-cli/tests/case_note.rs`.
- `CHANGELOG.md`.

## Known gaps
- **`[[:alpha:]]` (ledger F109, found and not fixed)**: `globset` 0.4.22 also reads a POSIX class; blit's own reader of a bracket class, which widens it for `--ignore-case`, does not. `--include '[[:alpha:]]'` copies `a` and `A` with `--match-case` and `a]` and `p]` with `--ignore-case`: the two modes name different files, and as an exclude under `mirror` that deletes what the typed pattern keeps. What such a pattern means changed with the lock update itself. It needs its own job.
