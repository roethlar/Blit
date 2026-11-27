# manifest-key-display-text: an entry is known by the text shown for its name

**Severity**: MEDIUM — a file that could be delivered is not; the run says so (exit 2), so nothing is lost in silence.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured 2026-11-27 while the list plans were reviewed; `list-jobs-plan-r5` (Codex) asked that it be owned by a slice; for the next openreview.

## Evidence
Release build `c8d5bbb5`, Linux, a source holding two files whose names are not valid UTF-8 and show as one text (`x\x80`, `x\x81`): a whole-tree `copy` delivers one, fails the other, exit 2, `duplicate manifest path (lossy name collision)`. The receiver refuses the second at manifest intake, and a file request carries only the text shown (`crates/blit-core/src/transfer_session/mod.rs`, manifest intake; `crates/blit-core/proto/blit.proto`, the file request).

## Intake
Admitted. A display string is never an identity (D-2026-11-24-1): the name's bytes already travel in the manifest (`raw_relative_path`); the keys do not use them.

## The fix to be made
From manifest to outcome — grants, requests, payloads, failures, a retry's list — an entry is known by its name's exact components. On a destination that can hold both names, both land with their own bytes, and a retry sends the one that failed. A contract change; `LIST_JOBS.md`'s second slice waits for it.

## Known gaps
- Not fixed.
