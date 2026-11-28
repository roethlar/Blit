# remote-progress-not-fitted: one progress display on every route, fitted on a terminal and plain where it is not one

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix remote-progress-not-fitted`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Locally `-p` was one line redrawn in place; through a daemon it was a new line each second of 79 to 81 characters on standard OUTPUT: wrapped at 80 columns, three lines at 40, and a stall printed the same line every second. The local line ended in a stray "•" at 40 columns.

## Intake
Admitted.

## What
- Push, pull and daemon to daemon use the local display. **On a terminal**: one line on standard error, redrawn and cleared at the end, laid out at each repaint against the terminal's own width (by display columns: a wide character takes two), cut at whole segments so no row ends in a separator. **Where standard error is not a terminal, or under `TERM=dumb`**: plain lines, never redrawn, never the same line twice, at most one a second while the copy moves, and at once when the phase changes or a stall begins or ends.
- A copy in which nothing has moved for five seconds while files remain says so once, and once more when it moves again.
- **`-v` lists files through the display, on standard error, on every route** (a push and a pull wrote them on standard output), and `-v` starts the display where none was shown. A source that is one file is still listed by its own name (pull-v-single-file-empty-name).
- The old "[progress]" lines on standard output are gone.

## Guard proof
- `crates/blit-cli/tests/progress_on_a_terminal.rs` (Linux: a pseudo-terminal and a small emulator): local, push and pull at 40, 80 and 200 columns — no row line wraps, every frame is narrower than the terminal and ends in no separator, nothing of the row is left on the last screen; `TERM=dumb`: plain lines, no ESC, no lone CR. Units: `the_row_fits_its_columns_and_never_ends_in_a_separator`, `the_copy_row_says_its_rate_or_that_it_stalls`, `plain_lines_say_a_stall_once_and_once_more_when_it_ends`.
- The agent's mutations: the width fixed at 80; plain lines on a terminal; the row not cleared; a push's source keeping its own heartbeat; a cut in the middle of a segment; an unchanged line repeated; a stall never seen — each red. (The explicit `TERM=dumb` check stayed green under its mutation: the terminal library hides the bar there already.)
- Renamed: `the_row_attaches_only_when_requested_and_drawable` → `the_display_is_a_row_where_it_can_redraw_and_plain_lines_elsewhere`. Changed in place to the display's lines or to JSON: `no_row_is_built_when_progress_was_not_requested`, `truncation_respects_character_boundaries`, the five rate-window tests of `remote.rs`, the four liveness tests of `live_progress_row.rs`, and — for the stream alone — `verbose_lists_a_single_file_by_its_own_name_on_a_push_and_a_pull`.

## Files changed
- `crates/blit-cli/src/transfers/local.rs`, `remote.rs`, `remote_remote_direct.rs`, `mod.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A script that read "[progress]" lines or the `-v` list of a push or a pull from standard output finds them on standard error now**, as the local route always had them.
- The thresholds (five seconds for a stall; a plain line a second) are the program's own.
- Between two daemons `-v` lists no file: no per-file event reaches the command.
- The Windows console was not run.
