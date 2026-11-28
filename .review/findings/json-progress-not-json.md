# json-progress-not-json: under --json -p every progress line is one JSON event, the same on every route

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix json-progress-not-json`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
The manual: "With `-p`, progress goes to standard error as JSON lines." Local: plain text. Push: a text line, then JSON whose every `file_complete` said `"bytes": 0`. Pull: the same zero. Daemon to daemon: `progress` events only.

## Intake
Admitted.

## What
- One monitor makes the JSON on every route; no route writes a plain heartbeat under `--json`. A file's own size reaches the display by a new event of the display's lane alone (`ProgressEvent::FileSize`), never counted in a total.
- **The events**, each a line on standard error: `manifest` (`total_files`) each second before the first file moves; `progress` (`files`, `total_files`, `bytes_copied`, `avg_bytes_sec`, `current_bytes_sec`) each second while moving; `file_complete` (`path` exactly; `size`, the file's own, or `null`; and `bytes`, an array, for a name that is not UTF-8 — as `failures` and `clashes` give it); `final` (`files_transferred`, `total_bytes`, `avg_bytes_sec`) once for each pass, never for a `move`.
- `file_complete`'s size was called `bytes` and was always 0; it is `size` now, and `bytes` is the name's.

## Guard proof
- `crates/blit-cli/tests/json_progress.rs` (every system): on four routes every line parses, each event has exactly its fields, `final` is there, each `file_complete`'s size is the file's; a name with a line break, and one that is not UTF-8 where it can be stored.
- The agent's mutations: plain lines under `--json`; a size of 0; no size sent where an entry is asked for, or where one is granted; the name's bytes as an escaped string; sizes keyed by text — each red.

## Files changed
- `crates/blit-core/src/remote/transfer/progress.rs`, `transfer_session/mod.rs`; `crates/blit-cli/src/transfers/`; the guard.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **Between two daemons there is no `file_complete`**: the delegated progress message carries running totals only; it needs a per-file completion on the wire.
- Under `--json -p` a warning and `-v`'s run-ID line are still text on standard error.
- A source that is one file has `"path": ""`, as its record does.
