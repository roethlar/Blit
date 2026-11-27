I would use `--files-from` to author a saved job. Resolve the list on the machine that owns the source, report skipped lines, and save exact paths and entry kinds. `--now` or `blit jobs run NAME` then runs that selection. A listed folder contributes its contents at run time. For `mirror`, only a fully scanned listed folder authorizes deletion within its destination counterpart.

**Verdict — `acceptable_with_changes`.** The draft takes this approach. I would keep its first slice, which closes the existing `mirror --files-from` deletion hazard independently. I would require five changes to the plan.

1. **Save the job independently of starting a run.** Today the CLI starts a run record before saving. A save-only command should appear in `jobs list` as a saved job with no transfer run. Publish a named replacement only after the resolver has accounted for the entire input. Test a remote disconnect halfway through the resolution reply with `--save nightly --now`. The previous `nightly` should still run its original selection, and the interrupted command should have started no transfer. [Current save path](/home/michael/dev/gitea_repos/blit_v2/target/plan-review/list-jobs-plan-r5/crates/blit-cli/src/main.rs:274)

2. **Protect mirror roots that become nested at the destination.** AC-4 covers two roots that become the same folder. On a case-sensitive source, `Photos` and `photos/Trips` can be independent roots. On a case-folding destination, the second sits inside the first. If `Photos` is empty and `photos/Trips` is unreadable, purging `Photos` can erase `Trips`. Carry completion status per root and test that the failed root and its contents survive the parent’s purge under both delete scopes. [Mirror acceptance case](/home/michael/dev/gitea_repos/blit_v2/target/plan-review/list-jobs-plan-r5/docs/plan/LIST_JOBS.md:106)

3. **Give exact filename identity an implementation slice and a test.** A plain-text list can name a folder containing two Unix filenames that both display as `x�`. The receiver currently rejects the second at manifest intake, and file requests carry only the display path. Specify how exact components identify grants, payloads, and retry outcomes. On a destination that supports both names, verify that both files land with their own bytes and that a retry selects the one that failed. [Manifest intake](/home/michael/dev/gitea_repos/blit_v2/target/plan-review/list-jobs-plan-r5/crates/blit-core/src/transfer_session/mod.rs:4933) · [File request format](/home/michael/dev/gitea_repos/blit_v2/target/plan-review/list-jobs-plan-r5/crates/blit-core/proto/blit.proto:1547)

4. **Keep the effective destination across a connection retry.** A pull into an initially absent `backup` can create it before disconnecting. Resolving the operands again can send the second attempt into `backup/src`, changing where a mirror deletes. AC-8 should require `--retry` to rescan selected folders while retaining the first attempt’s destination, using the nesting decision already recorded for `jobs retry`. [Destination resolution](/home/michael/dev/gitea_repos/blit_v2/target/plan-review/list-jobs-plan-r5/crates/blit-core/src/transfers/resolution.rs:154)

5. **Ship the help and manual with each behavior change.** The pinned manual already documents filters and explicitly says a list under `--delete-scope subset` deletes nothing. That assurance becomes unsafe when folder mirroring is enabled. Update the save-only instructions with the `copy` slice and the deletion guidance before lifting the `mirror` refusal. [Current manual](/home/michael/dev/gitea_repos/blit_v2/target/plan-review/list-jobs-plan-r5/docs/cli/blit.1.md:563)

I read `AGENTS.md` and `git rev-parse` returned the pinned head. In the disposable export, the full-range `git diff --check` passed. `check-docs.sh` exited 1 when I gave the plan an invalid status and 0 after I restored it byte for byte. I verified the restored blob against the head and removed the export.

```text
base: 7471fc31d8d26ead533c62ecb41ca2e37acdf0a2
head: 4370ddc8e960d5b74c24855fc2e50bb510cbdced
capability_ok: true
guard_confirmed: true
```