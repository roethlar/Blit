# jobs-list-raw-paths: a path holding a line break makes a line of its own in `blit jobs list`

**Severity**: LOW — what is shown can be made to look like another job; nothing acts on it.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the agent that built `lj-notes`, 2026-11-27; for the next openreview once fixed.

## Evidence
On the build before `lj-notes`: `blit copy --save x $'a\n  forged  mirror  /home -> /dev/null/' dst/`, then `blit jobs list` shows `  forged  mirror  /home -> /dev/null/ -> …/dst/` as a line of its own among the saved jobs.

## Intake
Admitted. `lj-notes` shows a note on one line with every character that would move it written out (`shown_note`); a job's paths are shown as they are.

## The fix to be made
Every text of a job that `blit jobs list` and `blit jobs log` show — a source, a destination, a name — is shown as a note is: on one line, the characters that would move the line written out; `--json` keeps the exact text.

## Known gaps
- Not fixed.
