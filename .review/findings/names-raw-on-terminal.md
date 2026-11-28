# names-raw-on-terminal: a file's name reaches the terminal as it is: it can move the cursor, set the title and hide lines

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
A tree whose names hold escape sequences, a carriage return, a backspace, a newline (transcripts under `target/agents/sweep4-target/transcripts/`, `C*`): `blit ls HOST:/m/names/` at a terminal emitted 6 ESC, 2 BEL, a bare CR and 3 BS — the window's title was set to "PWNED", text turned red, one name erased the two lines above it, and `nl\nline2.txt` printed as two names; `ls -l`, `find`, `du -a`, `check` and `completions remote` likewise, and so do the `-v` lists and the per-file warnings of a push and a pull (the title set twice, lines overwritten). On the same terminal GNU `ls` quotes such names (`'red'$'\033''[31mRED'…`), GNU `find` and `rsync -v` print `?` or `\#033`; none emits a control byte. blit's own other places differ again: `jobs log` and `jobs list` escape (`red\u{1b}[31mRED`), and local progress, local warnings and every closing failure block show `\u{fffd}`. The manual (ls): "one name to a line always, with no columns and no quoting on a terminal".

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
**Without a question**: what blit says FOR PEOPLE — warnings, `-v` lists, progress, failure blocks, on every route — never passes a control byte to a terminal, and shows a name one way, the way `jobs list` escapes it (nothing lossy, nothing a name can use). **With the owner's ruling** (the batch): what the listing verbs print — `ls`, `find`, `du`, `check`, whose manual says no quoting on a terminal and whose output is a path they take — when standard output is a terminal.

## Known gaps
- Not fixed.
