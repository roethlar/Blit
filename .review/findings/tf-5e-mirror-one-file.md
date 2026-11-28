# tf-5e-mirror-one-file: a mirror of one file to a name where nothing stands ends well

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5e-mirror-one-file: a mirror of one file to a name wh…`)
**Reviewer**: none — found by the Opus 5.5 agent building `tf-5e`, by hand, and fixed by it; checked by the working agent; for the next openreview.

## Symptom
`blit mirror a.txt dst/` (and `dst/new`), nothing standing at the file's name: the file was copied, and the run then ended `session INTERNAL: mirror delete failed: mirror delete containment dst/a.txt: Not a directory`, exit 1 — local, push, pull, daemon to daemon, and with the retry passes left as they are. Where a file stood there already, it ended well. Found by hand by the agent building `tf-5e`, reading what `mirror link dst/` should be ("as `mirror` of a single file is today").

## Fix
- The destination knows its source is one entry by its manifest: the empty name, of the file kind — by the kind, never the name's shape (D-2026-11-24-1).
- For such a source the delete pass is not run: nothing lies below a file for a mirror to remove. (It made the file and then took it for the directory to plan beneath.)

## Guard proof
- `crates/blit-cli/tests/mirror_one_file.rs`, the real binaries on four routes: exit 0, the file there, what is beside its name kept; again; under a new name.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the two — 2885 passed over 91 binaries where master's was 2859 over 89. Windows and macOS: compiled and linted, not run.
- The agent's mutation (the pass run for one file): red on every route, restored.
- **The working agent's own**: one, on the commits stacked on master, run alone and put back from a kept copy, every named test green before and after — red: the delete pass run for a source that is one file (`mirror_one_file.rs`, every route).

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs`; `crates/blit-cli/tests/mirror_one_file.rs` (new).
- `docs/cli/blit.1.md`, `CHANGELOG.md`.

## Known gaps
- None found: a mirror whose source is one file had, and has, nothing to delete; a dry run is the same.
