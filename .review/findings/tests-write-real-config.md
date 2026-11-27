# tests-write-real-config: the test suite's daemons write into the developer's real per-user folder

**Severity**: MEDIUM — a developer's live data (recent transfers; the performance history that feeds the planner) gains test records.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent and confirmed by the working agent, 2026-11-27; for the next openreview once fixed.

## Evidence
While the suites ran (several agents' gates, 2026-11-27 22:00Z), `~/.config/blit/recents.jsonl` gained records such as `{"transfer_id":"t1795816863688-0","kind":"push","peer":"127.0.0.1:59388","module":"test",…,"bytes":2000010,"files":3,…}` — the suites' own daemons — and `perf_local.jsonl` a record whose `peer_key` is a path under an agent's scratch (`…/target/agents/r49scan/target/measure/…`), from a run by hand. The CLI's guards pass `--config-dir` (`crates/blit-cli/tests/common/mod.rs`, `isolated_config_dir`); the daemons the harness starts are given no folder of their own, and a daemon writes its recent transfers to the user's configuration folder whatever state directory it has (the consistency sweep's H16).

## Intake
Admitted. A test run must leave the developer's own data as it found it.

## The fix to be made
Every daemon the harness starts keeps what it writes in the test's own directory; and the product's own rule is one place — a daemon given a state directory keeps its recent transfers there (H16). Guard: a suite run under a home directory that is watched leaves it unchanged.

## Known gaps
- Not fixed. Records already appended to the developer's files are theirs to keep or remove; nothing was removed.
