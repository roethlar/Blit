# tf-4i: a destination whose directory cannot be made was said as session INTERNAL

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-4i: a destination directory that cannot be made is a …`)
**Reviewer**: none — found by the working agent's check of slice 4 (thirteen scenarios by hand), fixed by the Opus 5.5 agent that built the slice before it landed; for the next openreview.

## Symptom
`blit copy one.txt afile/sub/one.txt` where `afile` is a file: `session INTERNAL: writing payload: creating directory …/afile/sub: Not a directory (os error 20)` — on the local route since `tf-4e` moved that making into the session (it said "failed to create destination parent …" before), and on a pull at the base.

## Fix
- The four places that make a destination directory fail with a typed `faulted_path::DestinationNotMade { directory, error }`; the I/O error stays its source, so what classifies a retry or a full volume reads the same kind.
- Where it ends the session — the rule for that is unchanged — the fault is found by its type and has a code of its own, `DESTINATION_NOT_MADE` (11, contract 40). People are told without the code: `the destination's directory …/afile/sub cannot be made: Not a directory (os error 20)`, exit 1 — local, pull, push, daemon to daemon.
- A file below a directory that cannot be made still fails alone, in the same words.

## Guard proof
- `a_destination_whose_directory_cannot_be_made_is_said_as_such_on_every_route` (one file, a one-file tree, a batch of small files, a pull with the small-file probe on); not gated by platform, its path comparison takes either separator.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations (six: the code, the words without it, each of the four places): all red, two after the guard was strengthened.

## Files changed
- `crates/blit-core/proto/blit.proto`, `src/faulted_path.rs`, `remote/transfer/sink.rs`, `transfer_session/mod.rs`; tests.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`.

## Known gaps
- Any error is still printed with a `Location:` and "Backtrace omitted" block (older than this slice).
