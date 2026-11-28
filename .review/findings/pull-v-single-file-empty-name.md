# pull-v-single-file-empty-name: -v lists a source that is one file by its own name

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix pull-v-single-file-empty-name`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit copy -v HOST:/m/p1/a.txt ./q4/`: a blank line where the name goes. The same for a push of one file, a mirror pull, a move, and on a terminal between two local paths (the live row's current file empty too).

## Intake
Admitted.

## What
- A source that is one file lands under no name (its record and log keep that, by design); what is LISTED for a person is its own name (`one_file_name`, `listed_name` in the CLI), on every route that lists files.

## Guard proof
- `verbose_lists_a_source_that_is_one_file_by_its_own_name`, `a_source_that_is_one_file_is_listed_by_its_own_name`; with the real binaries, `verbose_lists_a_single_file_by_its_own_name_on_a_push_and_a_pull`.
- The agent's mutations: the name never substituted; the remote monitor ignoring it; the local lane ignoring it — each red.
- Merged by the working agent with the manifest's exact names, which landed first (a file's event now carries its bytes as well).

## Files changed
- `crates/blit-cli/src/transfers/mod.rs`, `remote.rs`, `local.rs`, `remote_remote_direct.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- `--json` still reports such a file under an empty path, as its record and log do.
- Between two local paths without a terminal, and between two daemons, `-v` lists no file names at all — one file or many.
