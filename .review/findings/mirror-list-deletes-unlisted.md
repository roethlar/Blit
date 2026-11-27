# mirror-list-deletes-unlisted: `mirror` with a list deletes what the list does not name

**Severity**: HIGH — one command, with an option that reads as "only these files", empties a destination.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured 2026-11-26 while the owner's list (`(Get-ChildItem D:\ -Recurse).FullName > filelist.txt`) was tried; upheld as the first thing to close by every Codex review of the list plans (`files-from-plan-r1` to `-r7`, `list-jobs-plan-r1` to `-r4`); for the next openreview.

## Evidence
Release build `ebc9d81c`, Linux (the whole record: `docs/plan/FILES_FROM_LISTS.md`, Measured):
- `blit mirror -y --delete-scope all --files-from list src/ dst/`: every destination file the list does not name is deleted, exit 0.
- The same with the list's lines written `./a.txt`: no line matches, nothing is copied, **the whole destination is deleted**, exit 2.
- Why: the list is read as a filter on the source's walk, and under `--delete-scope all` a filter "chooses what is copied and protects nothing at the destination".

## Intake
Admitted. The owner, 2026-11-26: "lists from whatever tool in whatever format cannot erroneously delete files or skip files while reporting success or this tool is dangerous." The owner has since ruled what `mirror` with a list is to be — folders only, each mirrored whole, nothing deleted outside them (D-2026-11-27-2, -3; `docs/plan/LIST_JOBS.md`) — which is not what the command does today under any delete scope.

## The fix to be made
`mirror` with `--files-from` is refused — at the command, in the core's entry points, and by a daemon asked for it by any client — in words that say why and what to use instead, until `LIST_JOBS.md` gives a list's `mirror` its own way. A retry's exact list of failed files is not the user's list: a retry of a `mirror` deletes nothing and is not refused. `copy` with a list is untouched by this fix.

## Known gaps
- Not fixed.
