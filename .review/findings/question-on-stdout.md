# question-on-stdout: the question before a deletion is asked on standard error, and standard output is the answer alone

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix question-on-stdout`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`printf 'y\n' | blit mirror --json ./a/ ./b/ | python3 -c 'import json,sys; json.load(sys.stdin)'` — `JSONDecodeError`: standard output began `Mirror will delete extraneous files at destination …. Continue? [y/N]: {`. The same with `rm --json`. With output sent to a file or a pipe the question went with it (the sweep's F27).

## Intake
Admitted.

## What
- The note, the question, its line end and `Aborted.` are written on standard error, by the one function that asks (`confirm`), for `mirror`, `move`, `rm` and `find -delete`. Standard output carries only the command's answer. What an answer means is unchanged.

## Guard proof
- `the_question_is_asked_on_standard_error_and_standard_output_is_the_answer` (`crates/blit-cli/tests/rm.rs`; the four commands, with and without `--json`, real binary and daemon; with `--json` standard output must parse as one JSON object; every system).
- The question back on standard output — the agent's mutation, and the working agent's own on the rebased tree: red (four guards of `rm.rs` there). `Aborted.` back on standard output: three red. Restored: green.
- Changed to the new rule (they read the question from standard output): in `rm.rs` `rm_asks_once_before_anything_is_sent`, `mirror_and_move_fail_when_nobody_can_answer`, `rm_removes_what_was_typed_and_nothing_tidier`; in `case_note.rs` the helper `asked_with_the_sentence` and seven guards of the question's line; in `pattern_files.rs` `the_line_about_capital_letters_is_one_sentence_for_patterns_from_a_file`. Two of the agent's commits as one (the second mended a guard the first missed).

## Files changed
- `crates/blit-cli/src/confirm.rs`, `rm.rs`, `find.rs`, `transfers/mod.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- The question at a real terminal was not looked at (none here).
- The question is asked again on each attempt `--retry` makes (`retry-asks-again`).
