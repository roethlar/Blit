# tests-write-real-config: a daemon given a state directory keeps everything there, and the suites write nothing into the developer's own folder

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tests-write-real-config`)
**Reviewer**: none — met by a fixing agent and confirmed by the working agent, 2026-11-27; fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
While suites ran, the developer's `~/.config/blit/recents.jsonl` gained the test daemons' records (49 of its 50 lines), and `perf_local.jsonl` held 1,424 of 1,462 lines naming scratch paths. Observed again by the agent that fixed it, with the home and configuration folders pointed at an empty, watched directory: at the commit before, a whole suite left `recents.jsonl` (33 records from the harness's daemons, one line torn) and `perf_local.jsonl` (2 records from the core's own unit tests) there.

## Intake
Admitted. A test run must leave the developer's own data as it found it; and a daemon given a state directory should keep what it writes there.

## What
- **The product**: a daemon's recent transfers go where everything else it keeps goes — its state directory (`recents_path` was the one writer that used the per-user configuration folder whatever state directory was set). With no state directory nothing moves. Nothing already written is read or moved: a `recents.jsonl` at the old place is left there, and `blit jobs list HOST` shows recent transfers from the upgrade on.
- **The suites**: the core's own unit tests have no per-user folder unless one names it (the lookup answers "none" under test); every command a suite starts is given a folder of its own (`TestContext::cli()`; the spawns in `blit_utils.rs`, `jobs_lifecycle.rs`, `admin_verbs.rs` and `diagnostics_dump.rs` that named none); a daemon the harness starts can be given its environment.
- With the fix, the same watched run left the watched directory empty.

## Guard proof
- `jobs_lifecycle::a_daemon_keeps_its_recent_transfers_in_its_state_directory` (a real daemon and a push: the state directory holds the record, the daemon's per-user folder holds nothing); `config::tests::a_test_has_no_per_user_folder_unless_it_names_one`.
- The agent's mutations, each seen under the watch: the recent transfers sent to the per-user folder again (red); the test fence off (red, and the core's tests wrote a history there); the isolation off one daemon, and off one command — the watch saw each.
- The working agent's own, on the rebased tree: the recent transfers sent to the per-user folder — the guard red (and the guard of jobs-watch-other-pass with it); restored, green.

## Files changed
- `crates/blit-daemon/src/recents_store.rs`, `crates/blit-core/src/config.rs`; `crates/blit-cli/tests/common/mod.rs` and four test files; the guards.
- `docs/cli/blit-daemon.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **No guard runs the whole suite under a watched home**: a suite cannot run a check last. The check is a command (in this record's history: the suite with `HOME` and `XDG_CONFIG_HOME` on an empty directory, which must stay empty) and belongs in the gate; it is not there yet.
- The core's integration tests and the two binaries' unit tests are not fenced by construction; they were observed to write nothing.
- On Windows the folder comes from the system, not the environment: isolation there rests on the command's `--config-dir` and the daemon's state directory. Not run there.
- **Records already in a developer's files are theirs**: nothing was removed.
- Found beside it: the recent-transfers file is rewritten through one fixed temporary name, so two daemons sharing a folder can tear a line (`recents-shared-temp-name`, admitted beside this batch).
