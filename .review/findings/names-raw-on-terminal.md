# names-raw-on-terminal: what blit says for people never passes a control byte to the terminal

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix names-raw-on-terminal`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A tree whose names hold escape sequences, a carriage return, a backspace, a newline: the `-v` lists of a push and a pull and the per-file warnings a daemon's failures produce wrote them to the terminal as they were — the window's title was set twice, lines were overwritten. Local progress, local warnings and every closing failure block showed the replacement character instead (two names became one text, and nothing could be pasted); `jobs log` and `jobs list` escaped. One name, three ways.

## Intake
Admitted. **This is the part that needs no ruling**: what blit says FOR PEOPLE. What the listing verbs print (`ls`, `find`, `du`, `check`, whose manual says "no quoting on a terminal") is with the owner, and untouched.

## What
- **One rendering** (`blit_core::shown`): every character is shown as itself but the C0 controls, DEL, the C1 controls, the line and paragraph separators, the marks that reorder text (U+061C, U+200E, U+200F, U+202A–U+202E, U+2066–U+2069) and U+FEFF. A line break is `\n`, a carriage return `\r`, a tab `\t`, any other `\u{hex}`; a byte that is not UTF-8 is `\xNN`. In a NAME a backslash that would read as one of these is doubled, so that two names never show as one text (4,000 hostile names are read back to their exact bytes by a guard). A local path as typed and prose (a reason, a log line, an error) escape the same characters and double nothing.
- **Every message goes through it**, on every route: the command's own warnings and errors (its log backend; the error report, wrapped so each message of the chain is rendered); the two per-file warnings; the `-v` lists; the live row; the failure block; the dry run's note; a move's refusal; the banner; the questions of `mirror`, `move`, `rm` and `find -delete`; the summaries; `jobs list`, `jobs log` (which wrote `raw:` and `utf8:` labels before) and `jobs watch`.
- The reordering marks are escaped though GNU `ls`, `find` and `rsync` print them as they are: `rtl\u{202e}gnp.exe` displays as "rtlexe.png" — a different name from the file's — and `jobs list` escaped them already.
- `--json`, what is stored, and the listing verbs keep names exactly.
- With the manifest's exact names landed beneath it, the receiving end's warning shows a name that is not UTF-8 by its bytes too (it showed the replacement character in the agent's first build).

## Guard proof
- `shown` (four tests, every system: the round trip, the forms, that rendering twice changes nothing, paths); `stderr_log::a_line_for_people_carries_no_control_byte`; `report::an_error_naming_a_hostile_file_says_it_without_a_control_byte`; with the real binaries (`crates/blit-cli/tests/names_for_people.rs`, Unix): local, push, pull and daemon-to-daemon runs and `jobs log`, names of nine kinds through the `-v` lists, the warnings and the failure blocks — as BYTES: no ESC, BEL, CR, BS, DEL, C1 control, override or raw name; each name in its escaped form; `--json` exact.
- The agent's mutations: a `-v` list raw; the block's path raw; the backend not escaped; the error report raw; no doubling of backslashes; `jobs log` naming by the lossy text; the local `-v` line raw; the receiving end's warning by its text alone — each red.
- The working agent's own, on the ported tree: the right-to-left overrides shown as they are; a carriage return in a name shown as it is — each time the rendering's own guards and all three runs with the real binaries red. Restored: green. No check or exit path was removed (the diff was scanned for it), and every commit is rustfmt-clean on its own.
- Changed in place: `failures::control_bytes_never_add_lines_to_the_block`, `jobs::failed_names_are_told_apart_by_identity` (labels to escapes), `job_log::events_read_as_text`, `local::control_bytes_in_a_path_cannot_break_the_row` (made stronger).

## Files changed
- `crates/blit-core/src/shown.rs` (new) and the places that render; `crates/blit-cli/src/report.rs` (new), `stderr_log.rs`, `confirm.rs`, `transfers/`, `jobs.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **The listing verbs print names as they are** — and so do `rm`'s and `find -delete`'s per-entry error lines and `df`'s first column, which are of their kind. With the owner.
- A reason that holds a path (a system's error text) is escaped as prose, not shown byte for byte.
- JSON has two forms for a name's bytes: an array (`bytes`) in a transfer's `failures`, `clashes` and progress events; an escaped string (`raw`) in the listing verbs.
- Windows: an unpaired surrogate shows as `\xNN` (by reading; not run).
