# lj-notes: a saved job carries the user's own description (LIST_JOBS slice 5)

**Severity**: LOW — new surface the owner asked for: `--note` and `blit jobs note`.
**Status**: Landed; awaiting review
**Branch**: — (default-branch mode; slices land on master)
**Commit**: this commit (`Land LIST_JOBS notes`)
**Reviewer**: none — a slice of `docs/plan/LIST_JOBS.md` (Active, D-2026-11-27-8; rule 12, the owner's ruling D-2026-11-27-3: "I meant comments as a job description or notes made by the user, not code comments."); written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## What
- **A saved job has one optional text, the user's.** In the job's file it is a field of its own, `note`, written only when there is one — a job without a note is written byte for byte as before, the format's version stays 1, and a job saved before notes reads, lists, runs and takes a note.
- **`--note TEXT`** is taken wherever a job is saved: on `copy`, `mirror` and `move` with `--save NAME`, and on `blit jobs save`. On a command that saves no job it is refused before anything is read, kept or transferred, with why and what to do.
- **`blit jobs note NAME TEXT`** sets or replaces the note; `blit jobs note NAME ""` removes it; `blit jobs note NAME` shows it and changes nothing. An unknown NAME is refused in the words the other `jobs` commands use.
- **Every command that changes a note says what became of it**, naming the job: set, replaced (with the note before), kept, removed, none. Saving again under a name keeps the job's note unless `--note` gives another, and says so.
- **`blit jobs list`** shows the note on a line of its own under the job, `note: …`; `--json` gives it exactly, as `note` (`null` when there is none). `blit jobs export NAME FILE` writes it.
- **A note cannot forge what is shown**: shown, it is on one line, with every control character, line and paragraph separator and text-reordering mark written as `\n`, `\t` or `\u{…}`; its exact text is in the file and in `--json`.
- **At most 1000 characters** (characters, not bytes); a longer one is refused with its length. A longer note found in a hand-edited file still reads: a note decides nothing.
- **Nothing reads a note for a decision.** A run and a retry never rewrite the saved job. A note never reaches a daemon.
- Saving, noting and deleting a saved job now take a lock on the saved jobs' folder: without it `jobs note` could write a job back over one just saved, or bring back one just deleted.
- One place answers "does this command save a job" (`saves_a_job`), which the slice that makes a command with a list save one will extend.

## Guard proof
- `crates/blit-cli/tests/job_notes.rs` (nine, the real binary): a note given with `--save` is set, listed and exported on every verb; `jobs note` shows, sets, replaces and removes; a run and a retry keep it, byte for byte; `--note` on a command that saves none is refused before anything is done; a note cannot forge a line of what is shown; a job saved before notes reads, runs and takes one; a save without a note keeps the note of the job it replaces; a save over a job that cannot be read says its note is not kept; the help offers a note wherever a job is saved. Four in `job_record`, one in `jobs.rs`.
- The agent's fifteen mutations, each by hand, each red, each put back. The working agent's own: every command taken to save a job — `a_note_on_a_command_that_saves_no_job_is_refused_before_anything_is_done` red; restored, nine green.
- `job_record::tests::saved_jobs_keep_a_spec_by_name_until_deleted` changed in place for `save`'s new signature. None removed.

## Files changed
- `crates/blit-core/src/job_record.rs` (`JobFile.note`, `NoteChange`, `NoteChanged`, `Saved`, `SavedJobs::save`, `set_note`, the lock, `note_problem`, `NOTE_MAX_CHARS`); `crates/blit-cli/src/{cli.rs,jobs.rs,run_log.rs,main.rs}`, `transfers/{mod.rs,remote_remote_direct.rs}`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/LIST_JOBS.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **Public API**: `SavedJobs::save` takes a `NoteChange` and returns `Saved` (it returned `bool`).
- **A build before this one cannot read a job that has a note**: it lists it as unreadable and will not run it, and saving under its name there replaces it and loses the note. Saved jobs are new in 1.0, which is not released, so no released build meets one; no version was raised.
- **A run's own file** (`--export FILE`, `blit jobs export RUN`) holds no note; only a saved job's file does. `--save N --note T --export F` therefore writes F without the note.
- There is no command that turns a file into a saved job, so a note edited in an exported file is carried nowhere by blit; the rule's "where it can be edited" is true of the file only.
- In `blit jobs list --json` a run's row already has a key `note` — the status of a `--detach` run — and a saved job's `note` is the user's: one key, two meanings (the consistency sweep's C40).
- A typed backslash-n looks, when shown, like an escaped line break. A note starting with `-` needs `--note=-x`.
- Found beside it, not fixed: a saved job's or a run's source and destination are printed raw by `blit jobs list`, so a path holding a line break makes a line of its own (`jobs-list-raw-paths`, admitted beside this commit).
- Not run on Windows or macOS (cross-target lint only).
