# tf-4b: what stands at the name of an entry not carried is kept by mirror

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 4 (not carried: protecting): under …`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 4), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
D9 and D10: "What is reported as not carried protects its counterpart from `mirror`'s deletion: every such name travels to the destination exactly, in bounded messages, under both delete scopes — none may be dropped". Before it, `mirror` deleted what stood at the destination at the name of a source link or FIFO as extraneous — a directory with everything in it among them.

## What
- On a mirror the destination keeps every name `tf-4a`'s frames bring, exactly (`Protection`).
- The delete pass adds them to the set a failed entry's name is in: the entry, everything in it, every directory on the way to it — under either delete scope.
- Each name is paired with the spelling the destination stores it under (`fifo` for the source's `Fifo` on a disk that folds case) by the pairing `ManifestPruned`'s names are read with (`destination_spellings_on`), beneath the root the pass holds, never by path; a name that is not text goes in by its bytes.
- A name the source does not have protects nothing; an excluded entry is kept or removed as its scope says.

## Cost
- About 1 to 1.5 µs a name on a mirror (10,000 FIFOs, nothing to do: push 33 → 48 ms, local 41 → 51).

## Guard proof
- `crates/blit-cli/tests/not_carried_kept.rs`, real binaries, four routes: AC-7 whole — a FIFO, a socket and a link with destination directories holding files at their names; a destination link at a FIFO's name; a directory holding only a FIFO (not made, its counterpart and what stands at the FIFO's name kept); an excluded FIFO kept or removed by its scope; the unrelated entry removed; ten thousand names, every counterpart kept, riding several frames; a name that is not text; the destination's own spelling where case folds (it says on standard error, past the test harness's capture, when its folding case was not run — the gate reads that); a name the source does not have.
- `transfer_session::scope_tests`: the spellings are read beneath the root held.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations: a mirror keeping nothing; the destination's spellings not read; a name that is not text protecting nothing; text names not kept; spellings read by path (red where case folds).
- **The working agent's own**: with `tf-4a`'s.

## Files changed
- `crates/blit-core/src/not_carried.rs`, `transfer_session/mod.rs`, `transfer_session/scope_tests.rs`, `transfers/filter.rs`; `crates/blit-cli/tests/`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`.

## Known gaps
- Windows reads the destination's spellings by path, as all of `mirror`'s pass there (blocked on a host).
- On a mirror the destination holds every protecting name in memory for the pass.
