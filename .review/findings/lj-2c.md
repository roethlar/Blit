# lj-2c: copy --files-from resolves the list, saves a job and copies nothing until it is run, or --now

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land LIST_JOBS slice 2 (the command): copy --files-from reso…`)
**Reviewer**: none — a plan's slice (`docs/plan/LIST_JOBS.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6): by hand with the stack's build, its own mutations; for the next openreview.

## What the plan asks
Rules 8, 10 and 11, "What the user is shown" and "Saving is not running": a command with a list always saves a job, and runs it only with `--now`; the user is never left to guess.

## What a typed command does, before → after
| typed | before | after |
|---|---|---|
| `copy --files-from list src/ dst/` | copied at once | `The list list (2 lines): 2 entries…` / `Saved as job copy_…. Nothing has been copied yet.` / `Run it: blit jobs run …` / `Saved jobs: blit jobs list`; nothing copied, exit 0 |
| a line `a.txt ` with a space at its end | copied `a.txt` — the wrong file | names the file with the space |
| a full path inside the source | failed after the retry pass, exit 2 | an entry |
| a folder line | copied nothing, exit 2 | the folder and everything in it, at the run |
| a UTF-16 list (PowerShell 5.1) | a raw error, exit 1 | read |
| `find . > list` | seven failures, exit 2 | one entry, the root |
| `--now` | no such option | runs the saved job at once; asks first when a line was skipped |

## What
- The report, always in the plan's order and words; `--json` the same as fields (the skipped lines with their numbers and the kind of each reason, the first 1000).
- A job is published only when every line is accounted for; `--save NAME` keeps the old job until then; no run is recorded for a command that only saved.
- `--now` and its question (`confirm::ask_skipped`): `l`, `y`, anything else, `-y`, nobody to answer.
- A retry's exact list replaces the selection (`lj-2d`: folded here, because `--now`'s own retry passes otherwise ran the whole selection again).
- Routes not built are refused at the command, in the core's entry points, at a session's OPEN on either role, and by both initiators: a daemon at either end; `mirror`; `move`.
- The help of `copy` says a list saves a job; `--now` is offered on `copy` only.
- Stacked on master: the retry guard ages its file with the standard library (`ci-filetime-deprecated` removed the crate it used) — the working agent's.

## Guard proof
- `crates/blit-cli/tests/list_jobs.rs`, the real binary: the plan's AC-2, AC-3, AC-5, AC-6, AC-7, AC-8 (a folder entry of three files, one failing: the retry sends that one), AC-10, AC-11, AC-13 for the local route.
- **The working agent's own**: twelve scenarios by hand with the stack's build, in a scratch outside the repository with a home of its own — a list of good lines saved and nothing copied; the job listed, and run after the list file was removed; `--now`; four skipped lines (names nothing, a full path outside the source, a FIFO, a climb with `..`) without `--now` (exit 2, saved), with `--now` and nobody to answer (saved, not run, exit 1, `-y` named) and with `-y` (run, exit 2); a line with a space at its end naming that file; a folder line; a link line taken as the link; `find . > list` as one entry, the root; a list holding a NUL refused whole; a UTF-16 list read; a listed file gone, one exchanged for a link out of the source, and a folder above one exchanged for a link, since resolving — each skipped and said by its number, exit 2, nothing read through either link; `mirror`, `move`, a daemon at one end and `--now` with no list refused; one JSON value from `--json` and from `--json --now`; `check --files-from`; a destination inside the source. And three mutations, each run alone and put back from a kept copy, all red: at the run an entry inside the destination taken all the same (`a_destination_inside_a_listed_folder_is_not_walked_into`); `--now` with skipped lines and nobody to answer running all the same (`now_with_a_skipped_line_asks_and_runs_only_on_yes`, `json_is_one_document_whether_the_job_runs_or_not`); a session opening for a list of names (`an_open_that_mirrors_a_list_is_refused_on_either_role`).
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2959 passed over 93 binaries where master's was 2903 over 92. Windows and macOS: compiled and linted, not run.

## Measured (the agent's; release, local)
- No list: 46,000 files 473 → 463 ms fresh, 184 → 185 nothing to do; 500,000 files 5335 → 5148, 1912 → 1944 (within the spread).
- Three lines in the 500,000-file tree: resolve and save 7 ms; a run 28 ms — the old reading took 1355 ms, walking the whole tree.
- 100,000 lines: resolve and save 463 ms; a run 1265 ms fresh against 1069 with no list.

## Files changed
- `crates/blit-cli/src/main.rs`, `list_command.rs` (new), `cli.rs`, `jobs.rs`, `confirm.rs`, `transfers/`, `check.rs`; `crates/blit-core/src/transfers/`, `run_log.rs`, `job_record.rs`; the tests the old reading had (each changed to the new rule: `case_note`, `directories_carried`, `links_carried`, `not_carried`, `pattern_files`, `single_file_copy`, `ignore_case`, `retry_pass`, `saved_jobs`, `unreadable_directory`, `mirror_list_refusal`).
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`.

## Known gaps
- **AC-1 (the owner's Windows example) is not run**: its parser is tested here; the rest waits for a Windows machine.
- **AC-8's `--retry` clause** (a fresh run that keeps the destination the first attempt settled on) is by reading.
- A list with a daemon at either end is refused until slice 3; `mirror` with a list until slice 4.
- Removed tests, with what replaces each: `a_list_is_built_from_what_its_caller_read` and run_log's `an_unreadable_list_keeps_no_job_and_says_why` (the old reading is gone) → the resolver's tests and `a_list_that_is_not_plain_text_is_refused_whole_and_saves_nothing`.
