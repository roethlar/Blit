# cr-jlr1-6: two wording guards write English where the system may not

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`

## Evidence
"The `df` and daemon `rm` guards also hard-code English where the product returns the operating system's own words. An independent native error message would keep those assertions valid on localized systems." (`crates/blit-cli/tests/du_df.rs`, `crates/blit-daemon/src/service/admin.rs`.) Note: the owner ruled on 2026-11-27 that a daemon gives GNU's words on every system (D-2026-11-27-5, `windows-gnu-words`); the guards are to follow that ruling when it is built.

## Intake
Admitted: The `df` guard and the daemon's `rm` guard hard-code the system's words in English (cr-ecm43-7's fix), which a localized system does not give.

## The fix to be made
The guards take the expected words from a source independent of the formatter under test and true on a localized system; settled together with `windows-gnu-words`.

## Known gaps
- Not fixed.
