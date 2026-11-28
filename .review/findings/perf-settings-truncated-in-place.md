# perf-settings-truncated-in-place: the performance history's settings are emptied before they are written, and a reader at that moment takes the defaults

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
`perf_history::store_settings_at` truncates the settings file in place, then writes the document and its end separately. A reader at that moment sees an empty file, which it treats as the defaults — recording ENABLED, even for an operator who turned it off — or half a document, which is an error. Two setters at once can tear it. Read, not run.

## Intake
Admitted.

## The fix to be made
The settings written whole to a file of their own and renamed over the old; a reader sees the old settings or the new, never none.

## Known gaps
- Not fixed.
