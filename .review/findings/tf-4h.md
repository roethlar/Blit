# tf-4h: a name not carried was checked by rules written beside the session's own

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-4h: a name not carried, and a kept directory's, goes …`)
**Reviewer**: none — found by the working agent's check of slice 4 (thirteen scenarios by hand), fixed by the Opus 5.5 agent that built the slice before it landed; for the next openreview.

## Symptom
Read at slice 4's check: `not_carried::checked_name` held a name's raw bytes to rules of its own — no NUL, no `..` part, not absolute — beside `path_safety::validate_wire_name`, which every manifest entry's name goes through.

## Fix
- It calls `validate_wire_name` exactly as a manifest entry does (the bytes win), plus the refusal of the root's own name. Newly refused by their bytes: `C:/x`, `\\server\share`, `./.`.

## Guard proof
- `source_side_containment`: four more refusal cases beside the slice's.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations: the text rule, the bytes rule, the root, and the old hand check put back — all red.

## Files changed
- `crates/blit-core/src/not_carried.rs`, `tests/source_side_containment.rs`.

## Known gaps
- On a destination that cannot store a name's bytes (macOS, Windows) such a name is checked by its text: by reading; it cannot run here.
