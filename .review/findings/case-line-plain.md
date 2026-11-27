# case-line-plain: the line about capital letters is one fixed sentence

**Severity**: MEDIUM — a change of what every run with a lettered pattern prints, ruled by the owner; and the end of the code that composed the old line.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix case-line-plain`)
**Reviewer**: none — owner ruling 2026-11-27 (D-2026-11-27-5, "Fixed sentence only"); written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
The line composed a worked example — `"*Cache" matches Cache only; capital letters matter (--ignore-case would also match cache, CACHE).` — by putting names to the run's filter in both modes, comparing spellings, and bounding its own questions. Thirty review rounds (`exclude-case-r10` to `combined-r44`) each found more in it. The owner, asked 2026-11-27 with the alternative the plan had always named: "Fixed sentence only".

## Intake
Admitted by the owner's ruling. `docs/plan/EXCLUDE_CASE_MATCHING.md`'s open choice is made; AC-3's example goes.

## What
- The line is `patterns match exactly as typed; capital letters matter (--ignore-case ignores them)`, always: no pattern echoed, no spelling, no example, no `may`, no count, no file named. **The working agent's wording**: the owner chose the words `matches exactly as typed; capital letters matter (--ignore-case ignores them)`, which had the quoted pattern as their subject; with no pattern echoed they are given one — `patterns match` — so the line is a sentence. One constant, `CASE_NOTE`.
- **When it is printed is not changed** — on `copy` (a note on stderr) and in `mirror`'s question; never with a case mode typed, with `-y`, with a list of names, or on a retry. **Whether a pattern brings it is now read off its text**: at least one pattern the run's filter applies holds a letter that has another case, anywhere in it (`case_fold::holds_a_cased_letter`). An exclude that can match nothing still does not count, and an absolute exclude still counts by what it names below the source.
- What that changes, measured on old and new binaries:
  - silent before, the line now: a pattern whose two readings were proved the same (`{a,A}`), and one whose classes already hold both cases (`[Aa]`, `*.[Jj][Pp][Gg]`);
  - the line before, silent now: a class range that spans letters with none written in it (`[@-[]*`).
- Removed, with nothing left that used it: in `case_fold.rs` everything that composed or checked the old line (some 3,300 lines: `Asked`, `Spellings`, `Compared`, `Whole`, the bounded questions, the samples and trials); `FileFilter::probing`; `filter::case_note_on`; `ResolvedExcludes::became`; the origin of each pattern read from a file (`TransferArgs::exclude_origin`, `include_origin`). The matcher's own widening (`case_variants`, `widen_case`, the class code) stays.
- No wire, proto or contract change.

## Guard proof
- The agent's four mutations, each restored byte for byte: the sentence given an example (2 core guards and 13 of `case_note`'s red); a letter found in any character (the silent cases red); the typed excludes asked in place of the resolved ones (`the_line_is_said_of_the_filter_the_run_uses` red); a typed `--match-case` no longer silencing it (3 red).
- The working agent's own: `holds_a_cased_letter` made always false — 3 core guards and 15 of `case_note`'s 19 red; restored, all green.
- Every `case_note` guard checks that the sentence appears once and alone on its line, that no pattern is echoed, and that none of `would also match`, `would stop matching`, `may stop matching`, `changes what`, `only as typed`, `more pattern` appears in the run's output.
- The agent ran the touched binaries on a filesystem that folds case (`scripts/linux/fold-run.sh`) and on Btrfs: pass.

## Files changed
- `crates/blit-core/src/case_fold.rs`, `crates/blit-core/src/transfers/filter.rs`, `crates/blit-core/src/fs_enum.rs`.
- `crates/blit-cli/src/transfers/mod.rs`, `transfers/remote_remote_direct.rs`, `check.rs`, `cli.rs`.
- `crates/blit-cli/tests/case_note.rs`, `crates/blit-cli/tests/pattern_files.rs`.
- `CHANGELOG.md`, `README.md`, `docs/RELEASE_NOTES_1_0.md`, `docs/plan/EXCLUDE_CASE_MATCHING.md`, `docs/DECISIONS.md`, `docs/STATE.md` — the words.

## Known gaps
- **The test count drops by ten, and this is the removal called out**: 2164 listed before, 2154 after. Removed with the code they guarded — fourteen in `case_fold::tests` (`the_case_note_says_what_the_first_lettered_pattern_matches`, `a_spelling_that_reads_as_what_the_pattern_has_as_typed_is_not_printed`, `the_case_note_shows_only_spellings_ignore_case_matches`, `the_case_note_says_which_patterns_came_from_a_file`, `the_case_note_follows_what_the_matcher_does`, `the_case_note_is_one_line_whatever_the_pattern_holds`, `the_case_note_says_what_a_negated_class_would_stop_matching`, `the_case_note_describes_the_pattern_as_the_filter_reads_it`, `every_spelling_the_line_shows_names_only_what_the_filter_names`, `the_case_note_claims_only_what_the_filter_bears_out`, `the_line_does_not_build_a_long_filter_a_second_time`, `a_pattern_the_option_cannot_read_gets_the_rule_and_no_example`, `the_line_asks_a_bounded_number_of_questions`, `each_claim_is_checked_against_the_filter`) and two in `transfers::filter::tests` (`the_case_note_offers_nothing_of_a_command_that_would_be_refused`, `the_case_note_is_derived_from_the_effective_filter`). Added: three in the core, three in `case_note` (16 → 19).
- A class range that spans capital letters with no letter written (`[@-[]`) brings no line, though capitals matter to it. Read off the text, by the ruling; said here.
- `ResolvedExcludes::became` and `filter::case_note`'s old signature were public in the core crate; nothing in this repository or in `BlitAdmin_UIs` used them.
- Found by the agent, not this finding's: with `CARGO_TARGET_DIR` set to a directory not named `target`, the test harness takes its name for a cross-compile triple and every guard that starts a daemon fails at setup (`ensure_daemon_built`, `crates/blit-cli/tests/common/mod.rs`). For the consistency sweep.
