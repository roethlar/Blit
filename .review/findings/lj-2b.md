# lj-2b: the saved selection, and the engine taking its entries as the manifest

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land LIST_JOBS slice 2 (the selection): a job keeps a list's…`)
**Reviewer**: none — a plan's slice (`docs/plan/LIST_JOBS.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6): by hand with the stack's build, its own mutations; for the next openreview.

## What the plan asks
Rules 7, 9 and 14, "The saved selection" and "Running": the saved list is blit's, not the user's — entries, not lines; the entries are the manifest; each entry is opened beneath the source's root as what it was when resolved.

## What
- `JobSpec.selection`: `format: "blit-selection"`, `version: 1`; the list's name, its line count and how many were skipped, for people; `entries`, each `{number, line, was, names}` — `was` a file, a folder or a link, `names` each name as text or, where it is not text, its bytes. The root entry has no names and is told from a job with no entry. Unknown fields, and names that are not plain names, are refused as the job is read.
- A generated name (`copy_2026-11-27_15-22-08`, `_2` if taken) is reserved under the jobs' lock as the job is saved.
- **Running**: the entries are the manifest (`FsTransferSource::with_selection`, `enumerate_selection_carrying`). Nothing is matched against a walk; only listed folders are walked. Each entry is reached beneath the source's root by descriptor, a name at a time, never through a link, and taken only as what it was: gone, now another kind, or with a link now on its way → skipped and said by its number, the rest copied, exit 2 (`RunSkip`, a kind). An entry is checked again at the run for lying inside the destination.
- The engine's old reading of a list — its lines matched over a walk of the whole source — is gone for a local copy: `FilterInputs.files_from`, `FileFilter::load_files_from` and `files_from_text` are removed; a retry's exact paths (`files_from_exact`) are the only list a filter holds.
- A session refuses a selection under `mirror` or `move`; a job an earlier blit saved with a list's lines is refused when run, in words that say to give the list to the command again.

## Guard proof
- The core's run tests (`list_jobs/run_tests.rs`): gone, a folder where a file was, a file where a folder was, a link where either was; a listed folder exchanged between its look and its hold; a folder the list does not name never entered (locked and search-only folders); the selection's form and its refusals; three names reserved at one moment.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2959 passed over 93 binaries where master's was 2903 over 92. Windows and macOS: compiled and linted, not run.
- The agent's mutations: see `lj-2a`.

## Files changed
- `crates/blit-core/src/enumeration.rs`, `list_jobs/`, `job_record.rs`, `remote/transfer/{source,operation_spec}.rs`, `transfer_session/{mod,local}.rs`, `transfers/filter.rs`, `fs_enum.rs`, `run_log.rs`, `check.rs`.

## Known gaps
- A 100,000-line job: its file is 18.8 MB and a run takes about three times the memory of the same files with no list (265 MiB against 87). In the ledger.
- Windows runs the entries by path (`take_by_path`), as its own walk does.
