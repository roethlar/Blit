# tf-4c: a directory the source has and does not carry keeps its counterpart under mirror

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 4 (kept directories): under mirror …`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 4), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
Found at slice 3's check: `mirror --exclude '*.tmp'` with `src/x/a.tmp` and an empty `dst/x/` removed `dst/x`. `TREE_FIDELITY` D10: "a destination directory … is removed only when the source has nothing at that path". The same for a directory holding only what is not carried.

## Fix
- The walk's leave of a directory it read whole and did not carry is recorded (not under a list of names).
- On a mirror the names ride `ManifestNotCarried.kept_directories`; a destination refuses them on a session that does not mirror.
- The delete pass adds their destination spellings to the kept set: the directory is not made, not counted and said nothing of, and is not removed for being empty. What is in it is judged by the delete scope as before — an in-scope entry the source lacks still goes.

## Guard proof
- `crates/blit-cli/tests/directories_kept.rs`, four routes: an exclude, and `--include '*.jpg'` with a directory of other files, under both scopes — the empty counterpart stays, an in-scope entry inside it the source lacks goes.
- `scope_tests`: a kept directory's spelling is read beneath the root held; intake refuses kept directories off a mirror.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations: the source recording none; the mirror keeping none; kept directories sent on a copy; taken off a mirror.
- **The working agent's own**: with `tf-4a`'s; and by hand — `x` and `x2` kept, `x2/stale.txt` and the unrelated `w` gone.

## Files changed
- `crates/blit-core/proto/blit.proto`, `src/remote/transfer/source.rs`, `not_carried.rs`, `transfer_session/mod.rs`; `crates/blit-cli/tests/directories_kept.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`, `docs/plan/CONSISTENCY_SWEEP.md`.

## Known gaps
- A `mirror` with a list is refused, so a list sends no kept directory.
