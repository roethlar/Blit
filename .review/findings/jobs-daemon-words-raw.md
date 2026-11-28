# jobs-daemon-words-raw: what a daemon sends is shown, not obeyed, in every line of blit jobs

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix jobs-daemon-words-raw`)
**Reviewer**: none — found by an Opus 5.5 agent while it brought the cancel fixes across, 2026-11-29; fixed by the working agent; for the next openreview.

## Evidence
Read, by the agent that brought the cancel fixes onto the terminal fixes: three places in `blit jobs` still printed what a daemon sent as it was — `jobs watch`'s line for a failure it sees happen ("blit: transfer 'ID' failed: WORDS"), the status of a finished transfer in `jobs list HOST` and `jobs watch` ("FAILED: WORDS"), and three of `jobs cancel`'s four lines (the ID, the host, the daemon's words). A daemon's words for a failure can hold a file's name, and a name can hold an escape sequence: the fault names-raw-on-terminal fixed everywhere else.

## Intake
Admitted with its fix (a fault of a kind already ruled on: nothing blit says to a person passes a control character).

## What
- Each of the three goes through the one rendering for people (`shown::text`). `jobs cancel`'s lines and the watch's failure line are made by functions of their own (`cancel_line`, `watch_failed_line`), so that they can be asked what they say.
- `--json` is unchanged: it gives every text exactly.

## Guard proof
- Unit `jobs::…::a_daemons_words_are_shown_not_obeyed`: an ID, a host and a daemon's words that hold ESC, BEL and a carriage return — in none of the six lines is there a control character, each shows the escape sequence, and three are compared whole.
- The working agent's own mutations: a finished transfer's status printing the daemon's words as they are; `jobs cancel` printing an ID as it is; a watch printing a failure's words as they are — the guard red each time. Restored: green.

## Files changed
- `crates/blit-cli/src/jobs.rs`.
- `REVIEW.md`, `CHANGELOG.md` — the words.

## Known gaps
- No guard drives a real daemon to send hostile words; the refusal's line is driven with a hostile ID by `jobs_lifecycle::a_cancel_the_daemon_refuses_exits_two_and_says_so`.
