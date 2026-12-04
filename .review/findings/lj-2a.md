# lj-2a: a list resolved into exact entries, as a library wired to nothing

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land LIST_JOBS slice 2 (the resolver): a list's lines are lo…`)
**Reviewer**: none — a plan's slice (`docs/plan/LIST_JOBS.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6): by hand with the stack's build, its own mutations; for the next openreview.

## What the plan asks
`docs/plan/LIST_JOBS.md` rules 1, 3, 4, 5 and 13 and its "Resolving": a list is text, one path to a line, exactly as written; each line names a path on the machine that holds the source; a folder is the folder and everything in it; a line that cannot be acted on is skipped with a log line.

## What
- `blit_core::list_jobs` (`text`, `syntax`, `resolve`, `selection`): the list decoded (UTF-8; UTF-16 or UTF-8 with a byte-order mark; bytes that are not text, or a NUL, refuse the whole list); `#` comments and empty lines passed over; every other line the path exactly as written.
- Each line parsed by this machine's path syntax — Windows' (drives, UNC, verbatim and device forms) is a pure function tested here — relative to the source or a full path inside it; `.` or the source's own path is the root; a source that is one file, or one link typed as itself (`tf-5e`), takes only the line naming it.
- Looked up beneath the source's root BY DESCRIPTOR, a name at a time, never through a link (`held::search_in`, `stat_in`): a file, a folder, a link (on a source that carries links) — saved under the name the source's own directory stores for it; two lines that are one entry are one; a line inside a listed folder is covered by it.
- A skip is a KIND, with the line's number: names nothing; outside the source; climbs above it; inside the destination; through a link; not carried (a FIFO, a socket, a device; a link on Windows); not one directory entry; could not be looked at.
- Wired to nothing a user can reach: `lj-2c` is the command.

## Guard proof
- The resolver's, text's and syntax's unit tests (the folding cases run under `scripts/linux/fold-run.sh` and say on stderr when they did not); each no-follow and by-descriptor step and each skip reason has a mutation of the agent's (80 over the slice: 77 red alone, 3 red only with the other layer that catches the same thing also out).
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2959 passed over 93 binaries where master's was 2903 over 92. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-core/src/list_jobs/` (new), `lib.rs`.

## Known gaps
- A full path that does not match the source by its text is resolved by canonicalizing its leading parts by path: links on the way are read (never file contents).
- Windows: the parser is tested here; everything past it there is by reading.
