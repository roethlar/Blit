# DECISIONS — settled choices

**Status**: Active

Append-only ledger of decisions that future sessions must not relitigate or miss.
Add entries via the `decision` procedure in `docs/agent/PROTOCOL.md`. Newest last.
When a decision supersedes plan text, the plan text gets edited in the same
session — this file is the index, not a substitute for fixing the doc.

Format:

```
## D-<YYYY-MM-DD>-<n> — <short title>
- Decision: <one line>
- Why: <one line>
- Supersedes: <doc §/decision ID, or "nothing">
```

---

## D-2026-05-31-1 — v0.1.0 shipped; release plan frozen
- Decision: `RELEASE_PLAN_v2_2026-05-04.md` is a frozen reference, no longer the active source of truth.
- Why: 0.1.0 tagged 2026-05-31; the plan served its purpose.
- Supersedes: RELEASE_PLAN_v2_2026-05-04.md as active plan.

## D-2026-05-31-2 — Pick-not-Type TUI direction
- Decision: `TUI_REWORK.md` (dual-pane, M1–M6) supersedes `TUI_DESIGN.md` §6 trigger-modal text inputs and the F3 free-text destination prompt.
- Why: any field requiring the operator to recall and type an off-screen path is an interface failure.
- Supersedes: TUI_DESIGN.md §6 (portions).

## D-2026-06-04-1 — R3 overrides R2 in the audit chain
- Decision: where R2 and R3 disagree on a finding's severity or content, R3 wins; see the ID-override table in `AUDIT_REPORT_2026-06-04_INDEX.md`.
- Why: R3 incorporates the GPT R2 critique and severity rebalance.
- Supersedes: conflicting R2 entries.

## D-2026-06-04-2 — Env vars are out for app + diagnostic config
- Decision: no environment-variable configuration carve-out (R3-L39); purge completed via `audit-l39-m27-env-var-purge`.
- Why: owner policy — config surfaces stay explicit.
- Supersedes: nothing (clarifies prior ambiguity).

## D-2026-06-04-3 — Streaming planner ratified, build deferred
- Decision: `greenfield_plan_v6.md` §1.1 (streaming planner + 1 s heartbeat + 10 s stall detector) is canonical but not yet built; multi-slice implementation queued after audit Round 1 (H10b).
- Why: data-loss/DoS hardening takes priority; the plan claim is ratified rather than retired.
- Supersedes: nothing.

## D-2026-06-06-1 — STATE.md precedence model adopted
- Decision: `docs/STATE.md` is the single entry point for current state, with the precedence order in `AGENTS.md` §1; DEVLOG.md is write-only history, TODO.md is backlog-only, tool-local memories are scratch.
- Why: state smeared across TODO/DEVLOG/plan-README/Serena was the drift mechanism the 2026-06-04 audit documented (drift-* findings, M28).
- Supersedes: "Agent-Specific Expectations" in the previous AGENTS.md (Serena memories as session persistence).

## D-2026-06-07-1 — Keep the `c793df2` octopus on master; no history rewrite
- Decision: `c793df2` (a `git merge -s ours` octopus whose parents are `600023a` + `eafb187` + `d9d4ec7`) stays on `origin/master`; we do **not** rewrite history or force-push to remove it.
- Why: its tree is byte-identical to `600023a` (`git diff 600023a c793df2` is empty) and the workspace builds, so it is cosmetically ugly but harmless; rewriting already-pushed shared history is riskier than the wart. The merge was pushed without owner approval — the corrective is the new AGENTS.md §8 Git-safety contract, not a second unsafe operation.
- Consequence (the trap): because `eafb187` and `d9d4ec7` are now *ancestors* of master, `git branch --merged` falsely reports them merged and a plain `git merge` of either no-ops without landing code. `d9d4ec7` (adaptive-streams-pr3-resizable) does **not** build and its files are not in master's tree. Branch cleanup in this repo is by explicit name only, never `--merged`.
- Supersedes: nothing.

## D-2026-06-07-2 — Adaptive-streams lands via cherry-pick/rebase, excluding the WIP
- Decision: the adaptive-streams stack (live-progress → PR1 telemetry → PR2 work-queue → PR2 review fix, up to `eafb187`) lands later as a planned `docs/plan/` slice via cherry-pick or rebase onto fresh commits — never via `git merge` of the branch (see D-2026-06-07-1 trap). `d9d4ec7` (PR3 WIP, "DOES NOT BUILD") is explicitly excluded until it is finished and compiles.
- Why: the `-s ours` octopus recorded those tips as parents without landing their code, so the feature is not actually in master; a real merge would no-op. The one real conflict (`data_plane.rs`: `StallGuardWriter` vs the `Probe` generic) must be resolved by hand, which only a cherry-pick/rebase surfaces.
- Supersedes: nothing.

## D-2026-06-11-1 — Design-coherence review plan Active; ratification covers Phase A only
- Decision: `docs/plan/DESIGN_COHERENCE_REVIEW.md` flipped Draft → Active. Owner approval authorizes **Phase A only** (concept-ownership map + per-crate stratum inventory); Phases B and C each need a fresh go/no-go at the preceding checkpoint. Interview decisions bound into the plan: blit-tui light pass, owner ratifies each Phase C finding, wire-breaking recommendations in scope (proto not frozen).
- Why: the repo was built by many models across several greenfield restarts and the owner judges it too inconsistently designed to trust as-is; mapping concept ownership precedes any re-scope (audit-h3c slice 2) or feature landing (adaptive-streams) so the fixes get designed once.
- Supersedes: nothing.

## D-2026-06-11-2 — Design-review queue ratified in full; Pull-RPC delete; zero_copy gets a FAST evaluation
- Decision: All Phase C slices (`AUDIT_REPORT_2026-06-11_DESIGN.md`) ratified as proposed and entered into REVIEW.md in the proposed order. Embedded decisions: (a) **W2.4** — the deprecated Pull RPC is deleted once W2.3 has harvested its multi-stream pattern; criterion applied: not needed for FAST/SIMPLE/RELIABLE in any scenario. (b) **W8.1** — `zero_copy.rs` is **excluded** from the dead-code deletion sweep; owner judges it has FAST potential; disposition is an evaluation slice (`w8-1b`) that either produces a plan doc to wire splice into the receive pipeline or concludes deletion. (c) **W2.3** — writing the multi-stream-pull plan doc is authorized (no code before Status: Active).
- Why: review program (D-2026-06-11-1) delivered all three phases; owner is the gate for queue entry and exercised it in full.
- Supersedes: nothing (completes D-2026-06-11-1; `DESIGN_COHERENCE_REVIEW.md` flips Active → Shipped).

## D-2026-06-12-1 — zero_copy.rs: delete (w8-1b verdict)
- Decision: `zero_copy.rs` is deleted rather than wired in. The w8-1b evaluation (`docs/plan/ZERO_COPY_RECEIVE_EVAL.md`) recommended deletion and the owner agreed (2026-06-12 session). The deletion executes inside w8-1 once the w5-1 sentinel (lib.rs) is graded — it is no longer excluded from that sweep.
- Why: the dead draft busy-waits on EAGAIN (would be rewritten, not revived); wiring needs a raw-fd special case beside a permanent buffered fallback; the CPU saving is a fraction of one core, Linux-only, and unmeasured. Revisit gate: 10 GbE benchmarks showing receive-side CPU saturation — design notes preserved in the eval doc.
- Supersedes: D-2026-06-11-2 item (b) (zero_copy exclusion from W8.1 was pending this evaluation; the evaluation is done).

## D-2026-06-20-1 — Transfer-core architecture conflict resolved: convergence, not ground-up redesign
- Decision: The 2026-06-14 "redesign the transfer subsystem from the ground up" framing is resolved as **convergence**, not a rebuild. One src/dst-agnostic sequencer owns all four paths (local↔local, push, pull, daemon↔daemon); the dial (stream count + all transfer knobs) is a single live object adjusted from measured telemetry; the already-shared byte-moving leaf stays. Dials are **bounded-unilateral** (receiver advertises a capacity ceiling; sender owns the dial within it) ~~and **size-gated** (small transfers skip the probe entirely)~~ **(size-gate framing superseded by D-2026-06-20-2 q1 — there is no probe phase to skip; the engine moves within ~1s and tunes live)**. The adaptive-streams stack (PR1 telemetry + PR2 work-stealing queue, up to `eafb187`) is salvaged as the substrate per D-2026-06-07-2; PR3 WIP (`d9d4ec7`) stays excluded. ~~Built A-first (warmup), C-ready by construction (mutable dial + elastic stream-set exist from A, so continuous adjustment is a later feed, not a retrofit).~~ **(A/warmup staging superseded by D-2026-06-20-2 q1 — conservative start + live tuning from the first byte; C shipped as `ue-r2-2` under REV4/D-2026-06-20-5.)** Plan: `docs/plan/UNIFIED_TRANSFER_ENGINE.md` (Draft — awaiting owner Draft→Active flip). *(Stale wording struck 2026-07-04 on owner direction — "follow the existing pattern": the in-place-annotation pattern of D-2026-06-20-3/-6. The convergence direction itself stands unchanged.)*
- Why: owner (30-year IT veteran, not a developer) judges the fragmentation — one engine for local, hand-wired loops for push/pull, three competing static stream-count tables, no live tuning — is the root of the "local↔local 10× slower than local→daemon" class of drift; a single engine makes that class impossible by construction and gives the LLM agent one place to update. Ground-up rebuild was judged too much; convergence on the existing shared leaf is the FAST/SIMPLE/RELIABLE fit. The adaptive substrate was purpose-built by an earlier Fable session as C's foundation, so building A on it does not paint the design into a corner.
- Scope consequence: this **moots the standalone premise** of the queued incremental work and absorbs the goals — w2-2 (three ladders → one dial) is `ue-1b`; w2-3 multi-stream pull (`MULTISTREAM_PULL.md`) is `ue-1d` via the unified sequencer; w2-4 (delete deprecated Pull RPC) is `ue-1e`; adaptive-streams cherry-pick is `ue-1a`. `MULTISTREAM_PULL.md` is superseded as a standalone plan (kept as reference); its goal survives inside this plan. The design-review queue's correctness findings (w4-1 etc.) are independent and unaffected.
- Supersedes: the "ground-up redesign" framing of the 2026-06-14 open question recorded in STATE.md (that open question is now closed); `MULTISTREAM_PULL.md` as a standalone plan (goal absorbed into `UNIFIED_TRANSFER_ENGINE.md` slice `ue-1d`).

## D-2026-06-20-2 — UNIFIED_TRANSFER_ENGINE.md flipped Draft → Active; four bound parameters
- Decision: `docs/plan/UNIFIED_TRANSFER_ENGINE.md` is **Active**. Owner approved with four parameters that bind the design: (q1) **no probe-then-go phase** — the engine starts moving within ~1s at conservative defaults bounded by the receiver ceiling and the tuner adjusts dials live from the first byte; the "small-transfer threshold" is obviated (no probe to skip), and the **planner** carries the workload-shape judgment (file count vs bytes) that the old size gate proxied. (q2) the receiver advertises a **rich capacity profile** (CPU cores, disk class, load, max streams, drain estimate) — "more data serves the ubergoal"; do not minimize the negotiation payload. (q3) engine type **deferred to the agent**, who recommends a new src/dst-agnostic `TransferEngine` + a local adapter over renaming `TransferOrchestrator` in place — ratified at `ue-1c`. (q4) `ue-2` (mid-transfer stream add/drop via PR3's resize proto) is **in scope at Active**, sequenced last; 11 months of owner benchmarking is the justification, the 10 GbE rig is sign-off not a gate.
- Why: owner answered the four gating questions (the stated Draft→Active condition) and said "active now." q1 materially improved the design — live-from-first-byte removes the fragile size threshold and collapses the A/B/C probe staging into "adjust what is cheap in `ue-1b`, add stream resize in `ue-2`."
- Inference flagged for owner (now vetoed — see D-2026-06-20-3): the agent had proposed folding the ratified-but-unbuilt streaming planner (D-2026-06-04-3 / H10b) in as the planner half and superseding its "after audit Round 1" timing. **Owner vetoed 2026-06-20.** The absorption is dropped; D-2026-06-04-3 stands unchanged. The engine's workload-shape-awareness + first-byte-within-~1s requirements remain, stated on their own merits, not as the H10b concept.
- Supersedes: the "A-first warmup probe" and "size-gated skip-probe" framings in the Draft version of `UNIFIED_TRANSFER_ENGINE.md` (already edited in-place). *(The proposed supersession of D-2026-06-04-3's streaming-planner timing is withdrawn per the owner veto — see D-2026-06-20-3.)*

## D-2026-06-20-3 — Veto: do NOT fold the streaming planner (H10b) into the unified engine
- Decision: The flagged inference in D-2026-06-20-2 is **vetoed by the owner.** The unified engine does **not** absorb the ratified-but-unbuilt streaming planner (D-2026-06-04-3 / H10b), and D-2026-06-04-3's "after audit Round 1" sequencing **stands unchanged** — the convergence plan does not supersede it. What survives from the vetoed inference: the engine's planner is **workload-shape-aware** (file count vs bytes; 100k×10B ≠ 1×20MB) and must meet the **first-byte-within-~1s** commitment by yielding an initial plan from a partial scan and refining. That is an engine-internal requirement stated on its own merits, **not** the H10b streaming-planner concept and **not** a supersession of D-2026-06-04-3. Whether the engine's fast-start enumeration and the separate H10b streaming planner overlap is left to the owner at audit Round 1, not pre-resolved here.
- Why: owner did not intend to revive H10b by way of the convergence plan; the inference was the agent's, flagged for confirmation, and the owner declined it. The workload-shape-awareness goal was always standalone and stands.
- Supersedes: nothing. Reverts the conditional H10b supersession that D-2026-06-20-2 had proposed (that entry is edited in-place to drop the inference and point here).

## D-2026-06-20-4 — Unified transfer engine plan review freeze
- Decision: `docs/plan/UNIFIED_TRANSFER_ENGINE_REV2.md` is a Draft review candidate next to the original plan, and all unified-transfer-engine coding is frozen until the owner makes a final plan decision.
- Why: review found the Active plan's direction is sound but several slices need tightening before code starts: streaming initial planning was hidden inside `ue-1c`, local fast paths need to become engine-owned strategies, work-stealing is observable behavior, wire compatibility needs concrete shape, and pull parity gates must wait for multistream pull.
- Supersedes: D-2026-06-20-2 only as an implementation greenlight; it does not supersede the convergence direction or the owner's four bound parameters.

## D-2026-06-20-5 — REV4 replaces UNIFIED_TRANSFER_ENGINE.md as the Active convergence plan
- Decision: `docs/plan/UNIFIED_TRANSFER_ENGINE_REV4.md` is the **Active** unified-transfer-engine plan (owner: "rev4 replaces v1"). `UNIFIED_TRANSFER_ENGINE.md` (v1) flips Active → Superseded; the intermediate review candidates `REV2.md` and `REV3.md` flip Draft → Superseded — all three superseded by REV4. REV4 carries v1's lineage/absorption header forward, so the supersessions v1 recorded (MULTISTREAM_PULL absorbed as the pull-multistream slice `ue-r2-1g`; PIPELINE_UNIFICATION/UNIFIED_RECEIVE_PIPELINE Historical) remain in force. The plan-review freeze (D-2026-06-20-4) is lifted as to the **plan decision**; coding still requires a fresh per-slice owner authorization (AGENTS.md §9) — no slice (`ue-r2-1a` first) starts on this decision alone.
- Why: REV4 is the only candidate whose code-reality section was verified against the tree (`HEAD` `09268eb`). REV3's headline "two static tables, not three" correction was itself wrong — all three stream-count ladders are live (`remote/tuning.rs::determine_remote_tuning`, `push/control.rs::desired_streams:476`, `pull.rs::pull_stream_count:904`), v1's three-ladder count was substantially right, and `tuning.rs`'s own doc comment confirms the daemon "runs its own ladder and wins". REV3 also wrongly said `determine_remote_tuning` drives local (it drives push + daemon pull) and conflated single-stream PullSync with the already-multistream deprecated Pull. REV4 = REV3 + corrected code reality, every symbol grounded with `file:line`, v1 lineage preserved. One Active plan avoids drift between candidates.
- Supersedes: `docs/plan/UNIFIED_TRANSFER_ENGINE.md` (v1, Active → Superseded) and the review candidates `REV2.md` / `REV3.md` (Draft → Superseded) — all by `REV4.md`. Lifts D-2026-06-20-4's implementation freeze (the plan decision is now made). Does **not** supersede the convergence direction (D-2026-06-20-1), the four bound parameters (D-2026-06-20-2), or the H10b veto (D-2026-06-20-3). ~~The D-2026-06-20-1 warmup/size-gate cleanup remains an open owner question, untouched here.~~ *(Resolved 2026-07-04 — cleanup applied in place; see the edited D-2026-06-20-1.)*

## D-2026-06-20-6 — Code→GPT-review→fix loop for the unified engine; ungated per-slice commits
- Decision: Adopt a synchronous code→review→fix loop for the `ue-r2-*` slices (`docs/agent/GPT_REVIEW_LOOP.md`, Active). Claude codes + commits each slice, invokes GPT-5.5 via `codex` (headless here via the local `headroom` proxy) to review that commit, adjudicates every finding against source/tests, fixes the accepted ones, and proceeds. Three standing authorizations the owner gave this session: (a) **per-slice commits to `master` are ungated** for this loop — no agent branches, never push (push stays owner-only); (b) **per-slice code-quality acceptance is delegated** to the loop + validation suite — the owner is not a developer and will NOT be asked to bless code that passed validation+review ("that would just be theater"); (c) the agent proceeds autonomously and pauses only for genuine decisions/issues/blockers/plan-changes and the remaining owner gates (push; 10 GbE sign-off).
- Why: the owner wants forward progress without rubber-stamp checkpoints. An external reviewer (GPT-5.5) catches what a single author misses, while Claude's adjudication guards against the reviewer's false positives — demonstrated necessary the same day: a codex-class review's confident "two static tables, not three" claim was wrong (all three ladders are live). Commits are low-risk and reversible (nothing publishes until the owner pushes), so per-commit gating was pure friction.
- Supersedes: nothing. ~~Scopes `.review/` usage for `ue-r2-*` only~~ **(scope clause superseded by D-2026-07-04-1 — the loop is now repo-wide for all code and plan changes)** — the async sentinel (`ready/`) + `reviewer-wait.sh` hand-off is not used (records `findings/` + `results/` are reused). Records the owner's explicit relaxation of the §9 per-slice-code checkpoint (code acceptance delegated to this loop); the §8 push gate and all other §9 owner gates stand.

## D-2026-07-04-1 — Codex review loop for ALL code and plan changes; async sentinel loop retired
- Decision: The synchronous code→codex-review→fix loop (`docs/agent/GPT_REVIEW_LOOP.md`) now governs **every code change and every plan change** in this repo — owner, 2026-07-04: "use codex review loop for all code and plan changes", "NO EXCEPTIONS". The `.review/README.md` async two-agent hand-off (`ready/` sentinels + `reviewer-wait.sh` + a separate reviewer agent) is retired as the grading mechanism for new work; its record formats (`.review/findings/`, `.review/results/`, the `REVIEW.md` status index) remain in use by the codex loop. Reviewer identity on verdicts: `gpt-5.5` (codex), adjudicated by the coding agent per the loop's adjudication step. For docs/plan-only changes the validation gate is `bash scripts/agent/check-docs.sh` (the cargo suite is not required, per `.agents/repo-guidance.md` Verification); the review step still runs.
- Why: the codex loop demonstrably catches real defects (every `ue-r2-*` slice) while the async reviewer role sat structurally unfilled — w4-1 landed 2026-07-04 and immediately stalled at "awaiting reviewer verdict" with no reviewer in existence; a review mechanism that actually runs beats one that waits for an agent nobody spawns.
- Supersedes: the scope clause of D-2026-06-20-6 ("Scopes `.review/` usage for `ue-r2-*` only" — the loop is now repo-wide; D-2026-06-20-6's standing authorizations (a)/(b)/(c) carry over unchanged to the widened scope). Also supersedes `.review/README.md`'s sentinel/reviewer-wake sections and `docs/agent/PROTOCOL.md` `slice` step 2's sentinel requirement (both edited in place, annotated).

## D-2026-07-04-2 — Keep the `9f37a7a`/`48c5a11` staging-slip commits; no history rewrite
- Decision: The two Windows-session commits that don't build in isolation (`9f37a7a` clippy baseline carrying a stray `pull.rs` deletion, `48c5a11` win-1) stay on `master` as pushed; no rebase, no force-push. `git bisect` runs must skip them (both are documented in the ue-r2-1h finding doc and DEVLOG). This closes the erratum question opened 2026-07-04.
- Why: owner call 2026-07-04 ("leave as-is"). HEAD is fully gated and every later commit builds; the only cost is two skippable commits in bisect. Rewriting already-pushed shared history is the riskier operation — same calculus as D-2026-06-07-1, which is this repo's precedent for keeping a pushed wart over a second unsafe git operation.
- Supersedes: nothing (closes the STATE.md "commit erratum" blocked item).

## D-2026-07-04-3 — Flip `supports_cancellation` for Push/PullSync: CancelJob works on attached transfers
- Decision: The `CancelJob` dispatch policy stops refusing attached Push/PullSync jobs. After the flip, `blit jobs cancel` (and the TUI F2 cancel) fires the row's cancel token for those kinds and the handlers — which race that token since w4-3 — tear down cleanly; the CLI contract changes from exit 2 / `FailedPrecondition` ("unsupported") to exit 0 on success, and the TUI's Unsupported surface for these kinds disappears. Implementation is a queued review-loop slice (`w4-5-supports-cancellation-flip` in REVIEW.md) through the codex loop, with tests pinning the new contract.
- Why: owner call 2026-07-04 ("flip it"). The original "disconnect is the cancel" rationale predates w4-3's race wiring; the flip is now policy-only, and cancel-from-anywhere (second terminal, TUI) is strictly more operable than find-and-kill-the-client.
- Supersedes: the DelegatedPull-only cancellation policy recorded in `active_jobs.rs`'s `supports_cancellation` rustdoc (edited when the slice lands) and the corresponding "policy deliberately unchanged" scope note in the w4-3 finding doc (which anticipated exactly this flip).

## D-2026-07-04-4 — SMALL_FILE_CEILING.md flipped Draft → Active
- Decision: `docs/plan/SMALL_FILE_CEILING.md` is **Active** (owner "go", 2026-07-04). sf-1 (tripwire harness) starts now; the in-plan gates stand unchanged — sf-6's wire-design owner sign-off before any code, and the sf-4/sf-7 acceptance reviews with the owner.
- Why: the codex plan review is complete (5/5 accepted + fixed, records `219cecf`) and the plan binds the measured small-file/mixed ceiling gaps (`docs/bench/10gbe-2026-07-05/`) to the owner's ceiling-driven principle. The other four 10 GbE gate declarations (ue-1, ue-2, zero-copy a/b/c, REV4 → Shipped) were NOT part of this go and stay in STATE.md Blocked.
- Supersedes: nothing (the plan's "(pending owner approval)" decision ref now points here).

## D-2026-07-05-1 — One transfer path; direction-invariance by construction; SMALL_FILE_CEILING paused
- Decision: All byte transfer in blit must flow through ONE `TransferSession` implementation — direction, initiator, and CLI verb select *roles* (SOURCE/DESTINATION), never code. The per-direction drivers (client push driver, daemon push-receive, client pull driver, daemon pull-send, delegated-pull driver, separate local orchestration) and the `Push`/`PullSync` RPCs are deleted when the migration completes — owner, 2026-07-05: "ONE BLOCK OF CODE that does the transfer. no POSSIBILITY OF ANYTHING EVER using anything else because anything else does not exist"; "I NEVER see a situation where pull is faster than push or vice versa... because of something blit did." Benchmark methodology corollary: cross-direction performance comparisons are valid only on symmetric endpoints ("tmp on one side, spinning rust on the other is not a valid test"); tmpfs cells are wire-reference only. Plan: `docs/plan/ONE_TRANSFER_PATH.md` (Draft; no code until the owner flips it Active). `docs/plan/SMALL_FILE_CEILING.md` is **paused** effective immediately at sf-2 (done): sf-3a and later slices are blocked until ONE_TRANSFER_PATH ships, then resume/re-derive against the unified baseline (owner delegated this sequencing: "I DO NOT CARE. FIX IT.").
- Why: the measured push/pull disparity recurred because direction symmetry was discipline spread across four driver loops, not structure — the sf-2 stream-count bug existed only in the push driver, the slow-start defect only in the pull driver. Deleting the alternatives is the only arrangement in which the owner's invariant cannot regress.
- Supersedes: the post-REV4 residue item "pull 1s-start restructuring" (STATE Queue item 4 — absorbed by ONE_TRANSFER_PATH's streaming-manifest choreography); SMALL_FILE_CEILING's queue position (paused, not superseded — its principle D-2026-07-04-4 stands); ~~and, effective only at ONE_TRANSFER_PATH's cutover slice (otp-10), REV4 §Constraints' "mixed old/new peers must negotiate down" rule (annotated in place; until that slice lands the rule governs)~~ **(the "only at cutover" scoping is superseded by D-2026-07-05-2 — no version compatibility, ever, effective immediately)**. The bounded-unilateral dial contract (D-2026-06-20-1/-2) is NOT superseded — it carries into the unified session unchanged.

## D-2026-07-05-2 — No version compatibility, ever: same-build peers only
- Decision: Blit has NO version-compatibility obligation of any kind, in any direction, at any time — owner standing rule, restated with force 2026-07-05: "backward compatibility is NOT a consideration. I expect blit 1.2.3 not to be able to talk to blit-daemon 1.2.3.1. period. same build only. do not engineer tech debt into an unshipped product." Client and daemon interoperate only when built from the same source; the wire handshake must REFUSE a mismatched peer outright at session open (exact protocol/build identity — mechanism specified in ONE_TRANSFER_PATH otp-1 and pinned by test). Feature-capability bits that exist to tolerate version skew ("advisory until both peers advertise support", `supports_stream_resize`-style flags) are dead weight and go away with the unified session. NOT affected: the receiver capacity profile (runtime capacity of the receiving machine, D-2026-06-20-1/-2) — that is hardware negotiation, not version negotiation.
- Why: REV4 §Constraints carried a written "mixed old/new peers must negotiate down" rule while the owner's contrary rule lived only in chat; the ONE_TRANSFER_PATH plan review then resolved the document conflict in favor of the written rule ("governs until cutover"). Wrong direction — recording the owner's rule as a decision ends the unrecorded-intent-loses-to-stale-paper failure mode.
- Supersedes: REV4 §Constraints mixed-version clause (annotated in place, effective immediately — not at cutover); SMALL_FILE_CEILING §Constraints "mixed-version peers keep working via existing negotiation" clause and sf-6's mixed-version-test deliverable (annotated); the "effective only at ONE_TRANSFER_PATH's cutover slice" scoping inside D-2026-07-05-1's Supersedes line (the supersession is immediate and total); ONE_TRANSFER_PATH's Non-goals compat wording (rewritten same commit).

## D-2026-07-05-3 — Zero-copy receive unparked: revisit gate declared met (UNAS rig)
- Decision: The D-2026-06-12-1 revisit gate ("receive-side CPU saturation") is **declared met by the owner** (2026-07-05): a UniFi UNAS 8 Pro daemon target whose CPU cannot saturate 10 GbE even from SSD cache. Zero-copy receive is unparked as sanctioned FAST work. Two clarifications: (a) the dead `zero_copy.rs` module still gets deleted as ratified — its EAGAIN busy-wait draft is a rewrite, not a revival (eval doc); (b) the capability returns the one-path way (owner exchange 2026-07-05): a **runtime-selected write strategy inside the unified receive sink** — the eval doc's revisit design (`AsyncFd`-readiness splice loop beside the buffered relay, selected when the reader is a raw TcpStream and the payload is a file record, buffered relay as universal fallback), capability-gated by kernel/fs support, identical in both roles — never a side path. Sequenced after ONE_TRANSFER_PATH's cutover (otp-10) as its own slice set; the UNAS is the measurement rig and the symmetric-endpoint benchmark rule (D-2026-07-05-2 era methodology) applies to its cells.
- Why: the 10 GbE session showed skippy's 32-core receiver at 1.43 cores — gate not met on that rig — but the gate was always about CPU-bound receivers, and the owner now operates one. On a CPU-bound receiver, cutting the userspace copy is exactly the FAST lever the eval preserved design notes for.
- Supersedes: the STATE Blocked "zero-copy option a/b/c" question and the "zero-copy revisit verdict" item among the four 10 GbE owner declarations (both resolved by this entry); amends D-2026-06-12-1's revisit-gate framing from "10 GbE benchmarks showing receive-side CPU saturation" to "a CPU-bound receiver exists" (annotated in the eval doc). D-2026-06-12-1's deletion of the dead module stands.

## D-2026-07-05-4 — ONE_TRANSFER_PATH flipped Draft → Active
- Decision: `docs/plan/ONE_TRANSFER_PATH.md` is **Active** (owner: "flip the plan and go", 2026-07-05). Slice execution starts at otp-1 (wire+session contract, doc + proto, no behavior). The owner re-affirmed the per-slice codex review loop in the same message ("reviewloop codex for each slice") — already binding via D-2026-07-04-1; recorded here as an explicit re-affirmation. All in-plan gates stand: converge-up baseline pins (otp-2), deletion proof + DelegatedPull no-payload-bytes assertion (otp-10), symmetric-rig acceptance (otp-12), owner checklist walk (otp-13). Standing constraints in force: D-2026-07-05-2 (same-build only), zoey activity restricted to the blit-temp test folder with the zero-copy test pre-authorized there (STATE queue item 5).
- Why: the codex plan review completed (5 findings accepted + fixed, `496357d`); D-2026-07-05-2/-3 propagated; the owner's flip is the approval the plan procedure requires.
- Supersedes: nothing (the plan's "Active flip gets its own entry" placeholder now points here).

## D-2026-07-09-1 — OTP7_RESUME flipped Draft → Active (Q1–Q3 settled)
- Decision: `docs/plan/OTP7_RESUME.md` is **Active** (owner, 2026-07-09). The three open questions are settled by the owner's principle — "FAST, SIMPLE, RELIABLE file transfer. if we abort the whole thing when we could have fixed or surfaced a single error, we are violating all of those." — plus an explicit "confirmed. no collapse.": **Q1** stale/mismatched partial ⇒ graceful full-file fallback (contract wins over the old data-plane hard error, D1 as drafted). **Q2** in-place patch stays (no temp+rename atomicity, parity with the code being replaced), with an owner rider: a mid-resume fault must appear in the CLI's **end-of-operation summary**, naming the file(s) and suggesting a re-run to converge — not only as a scrolling mid-stream line; this small CLI deliverable lands within otp-7 (plan D4). No atomicity follow-up filed — convergence-on-retry is the reliability model. **Q3** staging is 7a (in-stream) then 7b (data plane), one slice per codex loop pass ("keep the reviewloop codex playbook going slice by slice").
- Why: owner answered Q1–Q3 in session 2026-07-09; the flip is the approval the plan procedure requires. In the same exchange the owner re-confirmed the broader progress-display redesign (persistent stats block + scrolling file frame, "probably a TUI") — that stays a queued TODO.md item ("CLI transfer output redesign"), NOT otp-7 scope, and needs its own plan.
- Supersedes: nothing (the plan doc's Open-questions section is rewritten as resolved in the same commit).

## D-2026-07-10-1 — Resume wire bounds on the in-stream carrier (amends OTP7_RESUME D5)
- Decision: The session's resume block phase is bounded so no legal open can produce a frame the gRPC-served in-stream carrier cannot deliver, nor an amplified hash list (codex otp-7a F1). The DESTINATION clamps `ResumeSettings.block_size` into **[64 KiB, 2 MiB]** (`MIN_RESUME_BLOCK_SIZE`, `MAX_IN_STREAM_RESUME_BLOCK_SIZE`; `0` ⇒ 1 MiB default) — floor kills block_size=1's 32× hash-list amplification, ceiling keeps a one-block `BlockTransfer` frame under tonic's default 4 MiB decode limit — and caps any one `BlockHashList` at **65_536 hashes** (2 MiB of hashes); a partial with more blocks degrades to the empty list, i.e. the plan-D1 graceful full-transfer fallback, never an oversized frame. The SOURCE range-validates the wire block size at frame arrival (same-build peers, D-2026-07-05-2: out-of-range is a protocol violation, not a negotiation). otp-7b revisits the ceiling for the TCP data plane, whose binary block records carry no protobuf envelope.
- Why: plan D5 as drafted clamped only to `MAX_BLOCK_SIZE` (64 MiB), which is fine for local block copies but 16× over the unraised tonic frame limit the served in-stream carrier actually has — a legal open would fail mid-transfer (RELIABLE violation), and a hostile-or-buggy tiny block size would OOM-amplify the hash list. Pinned by `resume_block_size_floor_clamps_tiny_requests`, `resume_block_size_ceiling_clamps_oversized_requests` (guard-proven by clamp removal), and the pure-fn cap boundary test.
- Supersedes: OTP7_RESUME.md D5's "clamped to `MAX_BLOCK_SIZE`" wording (amended in place, same commit).

## D-2026-07-10-2 — Resume block-size ceiling is per carrier (completes the D-2026-07-10-1 revisit)
- Decision: The resume block-size ceiling the DESTINATION clamps to (and the SOURCE range-validates at `BlockHashList` arrival) is **the carrier's**: **2 MiB** on the in-stream carrier (unchanged, D-2026-07-10-1) and **64 MiB** on the TCP data plane (`MAX_DATA_PLANE_RESUME_BLOCK_SIZE` = the receive pipeline's `MAX_WIRE_BLOCK_BYTES` = the old resume path's `MAX_BLOCK_SIZE`). Both ends decide by grant presence — grant ⇒ data plane — so same-build peers agree without negotiation. The floor (64 KiB) and the 65_536-hash `BlockHashList` cap are carrier-independent (the hash list always rides the control lane as protobuf); a partial with more blocks than the cap still degrades to the D1 full-transfer fallback. Session-wide block size stays; per-file block-size auto-scaling for very large partials (>4 TiB at 64 MiB blocks) remains future work.
- Why: binary data-plane `BLOCK` records carry no protobuf envelope, so the 2 MiB tonic-frame rationale does not apply there; the wire already enforces `MAX_WIRE_BLOCK_BYTES` = 64 MiB on the receive side. A larger ceiling lets a data-plane session keep block-wise resume for partials up to 4 TiB (65_536 × 64 MiB) instead of degrading to full transfer at 128 GiB (the 2 MiB-ceiling limit).
- Supersedes: nothing — completes the revisit D-2026-07-10-1 explicitly deferred to otp-7b (OTP7_RESUME.md D5 amended in place, same commit).

## D-2026-07-11-1 — `--relay-via-cli` removed; remote→remote is delegated-only
- Decision: The `--relay-via-cli` escape hatch is **removed** (owner, 2026-07-11, otp-10c-1). Remote→remote transfers are delegated-only; the CLI is never in the byte path. The relay's read half was the PullSync client's on-demand per-file remote read — a capability the unified session deliberately does not have — so PullSync's deletion (otp-10c) makes a streaming relay unrebuildable; offered the choice, the owner picked removal over a stage-to-temp-dir reimplementation. The topology the flag served (destination cannot reach source, CLI can reach both) is handled by two manual commands — pull to a local path, then push it — and the delegated CONNECT_SOURCE error hint now says exactly that. `RemoteTransferSource`, its `remote_transfer_source_constructed` counter, and every relay-combination gate (mirror/move/detach/resume × relay) die with the flag; the delegated no-CLI-byte-path pin (`cli_data_plane_outbound_bytes == 0`) remains the byte-path-isolation proof and doubles as the otp-10 deletion proof's CLI half.
- Why: unshipped product (no compat bar, D-2026-07-05-2 era posture); the ONE_TRANSFER_PATH directive is deletion of bespoke side paths, and a staged relay would merely automate what two commands already do — not worth a maintained transfer-adjacent code path.
- Supersedes: `REMOTE_REMOTE_DELEGATION_PLAN.md` (already Historical) §§relay-fallback/escape-hatch design — dated header note added, body kept verbatim per that doc's own precedent; the relay-combination gates R50-F1/R51-F2 (move×relay), audit-h1 rounds 1–2 (mirror×relay), codex otp-10a F4 (resume×relay), and the detach×relay gate — deleted with the flag they guarded (their data-loss reasoning is moot once no relay path exists to combine with); `scripts/bench_remote_remote.sh`'s relay leg (removed same commit).

## D-2026-07-12-1 — otp-12 cross-direction bar: platform-residue cells count as satisfied
- Decision: On the owner-designated cross-direction rig (Mac↔Windows), an otp-12 cell that (a) meets per-direction converge-up (new ≤ old, same direction, ±10%) and (b) is initiator/verb-invariant within ±10%, but (c) exceeds `min(old_push, old_pull) × 1.10` with the platform-residue discriminator attributing the gap to the destination write path (the old arm shows the same direction gap in the same interleaved session), **counts as satisfying the cross-direction half of ONE_TRANSFER_PATH acceptance criterion 2** (owner "yes", 2026-07-12, to the plain-English framing: "if a direction is exactly as fast as the old code, and the time is identical no matter which machine starts the copy, but it still misses that bar purely because of the Windows write path — does it count as a pass?"). The evidence README still records BOTH computations per cell (the F4 arithmetic and the discriminator); the otp-13 walk reviews the numbers, but a platform-residue cell is not a blocker.
- Why: the plan's Non-goals already exclude making different hardware perform identically, and D-2026-07-05-1 restricts cross-direction verdicts to symmetric endpoints; no truly fs-identical pair exists in the fleet, so on the designated closest-spec rig the "better of the two old directions" bar can only bind net of the destination write-path residue the discriminator isolates. Settling the rule before the run prevents re-litigating it with numbers in hand.
- Supersedes: nothing — refines how acceptance criterion 2 is evaluated on the designated rig (`docs/plan/ONE_TRANSFER_PATH.md` criterion annotated in place, same commit); resolves `docs/plan/OTP12_ACCEPTANCE_RUN.md` Q1 (rewritten as resolved, same commit).

## D-2026-07-13-1 — OTP12_PERF_FINDINGS goes Active after one final codex round; implementation proceeds slice-by-slice
- Decision: `docs/plan/OTP12_PERF_FINDINGS.md` flips **Draft → Active** after ONE final codex round, and implementation then proceeds regardless of whether that round returns a "converged" verdict — owner, 2026-07-13, verbatim: **"one more round with codex on the plan then just write the code and reviewloop slice by slice. that converges faster than plans with no ground truth to test."** Each code slice still goes through the codex review loop (D-2026-07-04-1, unchanged); what is retired is *plan-only* iteration as the gate on starting work. The plan's own Status line ("the flip to Active happens at codex convergence") is amended by this decision: the round happens, its accepted findings are fixed, and then code starts — a non-converged verdict is no longer a blocker, it is input to the first slice.
- Why: rounds 2–4 each returned real findings, but they were increasingly findings about the *plan text* (falsifiability wording, thresholds, bar phrasing) rather than about reality, and the plan's central factual claim was settled not by review but by *measurement* — the same-OS rig, which refuted a claim four review rounds had left standing (`docs/bench/otp12-perf-2026-07-13/`; a wrong "P1 is code" claim was reported and retracted the same day). Ground truth comes from instrumented code and rigs, not from more prose; pf-1 exists precisely to generate it. Continuing to polish the plan has diminishing returns against the cost of not yet having a single measured counterfactual.
- Supersedes: the "flip to Active at codex convergence" gate in `OTP12_PERF_FINDINGS.md`'s Status line (rewritten in place, same commit). Does NOT supersede D-2026-07-04-1 — every code slice is still codex-reviewed before the next begins.

## D-2026-07-13-2 — the local small-file finding queues BEHIND OTP12_PERF_FINDINGS
- Decision: `docs/plan/LOCAL_SMALL_FILE_PATH.md` (Draft) is sequenced **behind** the ACTIVE `docs/plan/OTP12_PERF_FINDINGS.md` — the MTU experiment, then pf-1, then its fix slices. Owner, 2026-07-13, verbatim: **"well, odds that one affects the other? if this is contributory, would we know? probably irrelevant. behind."** No local-path code lands until otp-12's investigation has its attribution. The finding itself (blit vs robocopy, local `D: -> E:`, `docs/bench/win-local-ab-2026-07-13/`) is recorded now; only the *fix* waits.
- Why: two reasons, one causal and one procedural. **Causal**: the local finding is very unlikely to explain either otp-12 finding. P1 is an *initiator-invariance* failure — both arms run identical code and differ only in who dials, so a worker-count or per-file cost cancels between them, and a local copy has no initiator axis at all. P2 is a *new-vs-old* regression, whereas the local cost is *old*: otp-11's own gate measured old-vs-new local `small` at 1684 -> 1750 ms (+3.9% PASS, `docs/bench/otp11-local-2026-07-11/`) and otp-11 D1 explicitly preserved the old pipeline's payload shapes (`PreparedPayload::File`/`TarShard` "exactly as the old local pipeline"). A long-standing cost cannot produce a new regression. **Procedural**: fixing local *first* would touch code shared with the wire sink, perturb P1/P2 mid-investigation, and void the pre-fix baselines pf-final depends on — destroying the attribution rather than adding to it. Sequencing behind keeps every counterfactual legible, and pf-final's full-matrix rerun would still surface any shared-code effect as a number.
- Carried into pf-1 as a cheap check (the one way the two could touch): the local apply pipeline runs **one** worker by default (`transfer_session/local.rs:602`, `sink_workers` is 1 unless the hidden `--workers` flag sets `debug_mode`). If the unified session likewise changed the **remote receive** side's worker count versus old push, that WOULD be new, per-file, and a live P2 candidate. Establish it by reading the executed old path, not by assuming.
- Supersedes: nothing. Adds `LOCAL_SMALL_FILE_PATH.md` to the `docs/STATE.md` queue behind item 1a.

## D-2026-07-13-3 — Windows attribute/ADS loss is a real gap; fix it AFTER otp-12
- Decision: `blit` silently drops Windows file attributes (ReadOnly/Hidden/System) and alternate data streams on the tar-shard path — **on both the local and the remote route**, exit code 0, no warning — and it will be **fixed after the current phase (otp-12) completes**, not now. Owner, 2026-07-13, verbatim: **"well that, while funny, makes sense. we started this as a linux alternative to robocopy, and full windows support was always a goal... but obviously not landed. so, good, let's address that. after this current phase is complete."** Finding, repro, and root cause: `docs/bugs/windows-attrs-and-ads-lost-on-tar-path.md`.
- Framing (owner's, and it is the correct one): this is **unlanded Windows support**, NOT a regression. blit began as a Linux alternative to robocopy; full Windows parity was always a goal and the metadata half never shipped. It predates the unified session and is not P1, P2, or otp-11 fallout.
- What makes it more than a missing feature: the loss is **conditional on file count**, so it is silent and non-obvious. `transfer_plan.rs:103-109` sends a transfer down the tar path when there are ≥2 small files AND (≥32 of them OR average ≤128 KiB); otherwise files go through `CopyFileExW`, which carries attributes and ADS for free. So the SAME file keeps its metadata when copied alone and loses it when copied alongside 39 siblings. Proven with identical 200 KiB files where only the count varied (40 → LOST, 3 → PRESERVED), locally and over the wire.
- **Fixing it is a WIRE CONTRACT change.** The tar shard is the wire payload format for small files, so carrying attributes/ADS means extending the shard header or the manifest — a frame change, which trips the stop-and-amend rule: `docs/TRANSFER_SESSION.md` is amended through the codex loop BEFORE any code. Same-build-both-ends (D-2026-07-05-2) means no compatibility surface is created, but the contract doc still governs. The header-vs-manifest choice is a design decision reserved for the owner.
- Sequencing: behind otp-12, and **planned together with `LOCAL_SMALL_FILE_PATH.md`** (D-2026-07-13-2) — they touch the same tar path and pull in opposite directions (a fidelity fix ADDS per-file work to a path already losing 1.9× to robocopy at equal thread count). Planning them separately would optimise one against the other.
- Not in scope / not a bug: **empty directories**. Their absence is a documented design position — `blit check`'s help (`crates/blit-cli/src/cli.rs:20-35`) states the equivalence model skips empty directories and points at `diff -r` for full tree equivalence. blit models files, not directories. (`test_push_empty_directory` only asserts the command succeeds; it never checks the directory arrived — a crash smoke test, not a fidelity test.) **ACLs** are likewise out: robocopy does not copy them either without `/COPY:S`.
- Supersedes: nothing. Adds `docs/bugs/windows-attrs-and-ads-lost-on-tar-path.md` to the `docs/STATE.md` queue behind otp-12, alongside D-2026-07-13-2.

## D-2026-07-14-1 — the committed baselines are RE-RECORDED at MTU 9000 (amends OTP12_ACCEPTANCE_RUN D5's pin, not its freeze)
- Decision: the frozen committed baselines that `pf-final` grades against are **re-recorded with their OLD builds at MTU 9000**, so acceptance compares old and new like-for-like on the fabric the fleet actually runs. Owner, 2026-07-14, choosing between three presented options, verbatim: **"Re-record the baseline at 9000"**. The 2026-07-10 baselines are **retained as historical MTU-1500 records** — superseded as the acceptance reference, never deleted or rewritten.
- **REVISED 2026-07-14 after codex review (`.review/results/pf-0-rebaseline-decision.*`; NOT READY, 6 findings, 6/6 accepted).** The owner's choice stands unchanged; the first draft of this entry was **not executable** and its rationale was over-applied. Corrections are folded in below and marked. The revision does not reopen the decision — it makes it performable.
- Why (**corrected — the first draft over-applied pf-0**): pf-0's "3–4% faster at jumbo" is measured on **one cell (`wm_tcp_large`), one rig (W), and both arms of the NEW build** — it is **not** a measured old-vs-new leniency, and pf-0 measured **no** small cells, **no** rig-Z cells, and **no** OLD-build MTU response at all (its own committed-reference rows were VOID at jumbo). So the justification is **not** "the ceiling is loose by 3–4%" — that number cannot be generalized across cells or rigs. It is **methodological**: *an acceptance reference and the sessions graded against it must share the MTU of the fabric under test.* pf-0 proves the mismatch is real and that MTU moves wall time on at least one cell; that alone makes a mismatched ceiling unsound in an unknown direction. The **known** direction, where measured, is lenient — which is the wrong error for a bar guarding the one class of finding (P1/P2) between blit and shipping.
- Scope — **BOTH rigs, not just rig W.** Each harness hardcodes its own committed reference, and both predate the 2026-07-13 fabric-wide jumbo raise: rig W `scripts/bench_otp12_win.sh:105` → `docs/bench/otp2w-baseline-2026-07-10/`; rig Z `scripts/bench_otp12_zoey.sh:102` → `docs/bench/otp2-baseline-2026-07-10/`. **Verified, not assumed** (2026-07-14): netwatch-01 "ran at MTU 1500 for EVERY benchmark ever recorded" (`.agents/machines.md`), and zoey's pre-jumbo `systemd-networkd` configs — backed up as `*.premtu`, dated 2026-04-30 — carry **no `MTUBytes` stanza**, i.e. the default 1500; the 9000 configs were written 2026-07-13. Rig D (delegated) has **no** old baseline and is unaffected.
- **THE NON-LOOSENING GUARD (added on review — without it this decision breaks the very control it amends).** `OTP12_ACCEPTANCE_RUN.md` D2 exists precisely so that *"the fixed pre-cutover bar must not be loosened by a slower old rerun"* (its design finding F2). A re-record re-rolls **hardware, OS/disk state and day** as well as MTU — rig W's Mac end is now `q`, not the nagatha that recorded 2026-07-10 — so an unguarded re-record could **loosen** the bar, which is exactly what F2 forbids. Therefore, applying F2 (not inventing a new rule): **the acceptance reference for each cell is the per-cell MINIMUM of {the 2026-07-10 committed median, the re-recorded 9000 median}.** It can only tighten, never loosen. Any cell whose re-record is **slower** than 2026-07-10 is **flagged for investigation, never silently adopted** — the old build getting slower on faster hardware would mean the rig or the method drifted, and that must be explained before any acceptance run is graded.
- Implementation constraints (for the re-baseline slice, which goes through the codex loop like any code change):
  * **Rig W** re-records on `0f922de` (its original old build), provenance manifest-verified.
  * **Rig Z has NO clean "original old build" to reuse** (caught on review): the otp-2 baseline's *client* was a clean `e757dcc` but the *daemon* it actually ran was a **dirty** `731023b` build — which D1/D6's clean-matched-pair discipline forbids reusing. Resolution: rig Z re-records on a **CLEAN `e757dcc` pair**, which is sound because `git diff 731023b e757dcc -- crates proto Cargo.toml Cargo.lock` is **empty** (the committed daemon code is identical — otp-2 README correction), and because otp-12a **already** staged a clean `e757dcc` rebuild for its old arm, so this is precedent, not a new reference build.
  * `BASELINE_SUMMARY` is hardcoded **by design** (no override) so a run cannot quietly re-point its own ceiling. Re-pointing it is therefore a reviewed source edit, not an env var — and the new value must be a **committed** dated dir.
  * The MSS gate that pf-0 used (record MSS at session start AND end; VOID the session if it is not the expected value at both) applies to the re-baseline sessions: a baseline recorded at an unverified MTU is exactly the defect being fixed.
- Supersedes: the *pin* in `OTP12_ACCEPTANCE_RUN.md` **D2 and D5** (both name the committed **2026-07-10** median; D2 was missed in the first draft, leaving the two sections contradicting each other — caught on review). The **freeze principle stands**: a baseline is immutable once recorded, no run may re-point its own reference, and **the bar can never be loosened** (the guard above). What changes is only *which* frozen record the harness grades against, once. The 2026-07-10 baselines are **retained, unmodified, as historical MTU-1500 records** and their READMEs are re-labelled accordingly. Closes the OPEN item raised in `OTP12_PERF_FINDINGS.md` §pf-0.

## D-2026-07-14-2 — a SECOND reviewer (grok) may be added to the loop for hard calls; codex remains the default
- Decision: the review loop may run a **second, independent model (`grok`)** alongside codex on high-stakes slices. Owner, 2026-07-14, verbatim: **"Reviewloop grok for another opinion"**. Codex remains the **default and mandatory** reviewer; grok is **additive, never a substitute**, and never runs alone.
- Why the original rule said otherwise, and why this does not break it: `docs/agent/GPT_REVIEW_LOOP.md` says "Codex is the only reviewer... do not add same-model self-review panels, Claude subagent reviewers, or any other substitute". That rule exists to stop **the author's own model grading its own work** (the Identity rule). Grok is neither the author's model nor a substitute for codex, so a second *independent* reviewer serves the rule's purpose rather than defeating it. **Claude subagent reviewers remain forbidden.**
- Evidence it earns its keep (the first use, same day): on the Mac↔Mac instrument, grok reviewed independently, **CONFIRMED both of codex's blockers with its own measurements** (a 500 ms sleep reading as ~3 ms through the broken two-process timer; a rig-W-sized effect still reporting `VANISHES`), and found **three defects codex missed** — including a **RIG-VOID gate that fails open, which grok reproduced** (controls at ratio 1.200/bar FAIL while the session still emitted `VANISHES`). Two independent models converging on a blocker is far stronger than one; a defect only one of them finds is exactly the value of the second. Records: `.review/results/macmac-harness-r2.{gpt,grok}-verdict.md`.
- When to use it: high-stakes slices — a **benchmark instrument** (this project has retracted three claims to harness bugs), a decision rule that will be applied to data, or any adjudication the owner flags. Not every slice; the cost is real (each review is minutes).
- Adjudication is unchanged: **both reviewers are claim sources, not authorities.** Every finding is verified against source before it is accepted, and rejections must cite the file:line that disproves them.
- Supersedes: the "Codex is the only reviewer" sentence in `docs/agent/GPT_REVIEW_LOOP.md` §Shape, which is amended in the same commit to point here.

## D-2026-07-14-3 — the Mac↔Mac decision rule is SIMPLIFIED: one statistic, one threshold, four cell states
- Decision: the mechanized decision rule for the Mac↔Mac rig is **cut back to the smallest thing that still prevents post-hoc rationalization**. Owner, 2026-07-14, verbatim: **"simplify"**, chosen over "harden" after seven review rounds.
- The problem it settles: the instrument has two halves — the **measurement** (harness: transfers, timing, rig gates) and the **decision rule** (engine: what the numbers mean). The measurement half is close to done and is verifiable by running it (`SELFTEST=1`). The decision rule had grown to ~10 outcomes, five thresholds, a certification tier and a precedence stack, and **four of the last five BLOCKERs were in the rule, not the measurement** — each a corner where the branches interacted to produce a confidently wrong verdict. The complexity was buying nothing the owner uses: he reads the table of numbers regardless.
- What is KEPT (this is what pre-registration is actually for): the question, the statistic, and the thresholds are all **fixed before any data exists**, and the harness **computes the verdict** — so no one can look at the numbers and then invent a favourable reading.
- What the rule now IS (rev 8): per cell, the paired ABBA differences `d_i = destinit_i − srcinit_i`, their median, and one **exact order-statistic CI** (coverage ≥95%). One threshold `T = min(10% of the srcinit median, Δ_ref = 230 ms)` — the effect must matter by the project's own invariance bar **and** be the size of the one rig W measured. Four cell states, mutually exclusive **by construction** (no labels a new case can walk past): `EFFECT` (CI_lo ≥ +T), `INVERTED` (CI_hi ≤ −T), `NONE` (CI strictly inside ±T — a genuine equivalence result), `UNCLEAR` (anything else). **Controls must all be `NONE` at the tighter `T/2`**, or no verdict about the measurand is read at all.
- What was DELETED, and why it is safe: the 1.10 bar takes no part in inference (it is the acceptance criterion — computed and reported, never consulted); the sign test is reported, not decided on (at n=8 the CI already implies it); and `UNSTABLE`, `PARTIAL`, `BAR-FAIL-INCONSISTENT`, `UNDERPOWERED` and the precedence stack are gone — **a wide CI absorbs bimodality automatically and lands in `UNCLEAR`**, which is exactly what those branches were hand-coding. All eight runs of every arm are still printed, so bimodality stays visible.
- Cost accepted: `UNCLEAR` and a failed control certification are now the same kind of answer — "not enough power" — and there is **NO escalation**: a noisy rig is fixed by a **quieter rig**, not more pairs. (**CORRECTED 2026-07-14**: this line originally registered `RUNS=16` as the remedy for both. The owner removed the escalation the same day — `n` is **exactly 8**, and the harness refuses any other value (`bench_otp12pf_mac.sh` preflight) because a null is judged on the **full range**, which only *widens* with `n`: more pairs can never rescue an `UNCLEAR` rig nor certify a control. The stale line was found by `drift` while fixing round 11.)
- Supersedes: the rev-4/5/6/7 decision rules in `docs/bench/otp12-macmac-2026-07-14/PREREGISTRATION.md`. **Legitimate only because NO DATA HAS EVER BEEN TAKEN** — before the first run is the only honest time to change a pre-registered rule.

## D-2026-07-14-4 — a rig whose permitted bias reaches HALF the effect threshold is NOT CLEAN: the session refuses to grade
- Decision: on any measurand cell, if the residual arm bias the controls could not exclude (`B`) reaches **`T/2`**, the session verdict is **`CONTROLS-NOT-CLEAN`** and **no verdict is read** — not a reproduction, and not a null. Owner, 2026-07-14, choosing between "refuse to grade" and "grade it anyway, flag it", verbatim: **"Refuse to grade"**.
- The defect it closes (round-11 codex, HIGH, `.review/results/macmac-harness-r11.codex-engine.md`; grok found the same dead-zone independently): `T` is **capped** at Δ_ref = 230 ms, but the bias a *clean* control is permitted to carry is a **fraction of its arm** (≤5%), and that fraction is scaled onto whatever arm it is applied to. On a slow measurand the two diverge: with clean controls at `+49 ms` on a 1000 ms arm (4.9%), a measurand at `src = 10000 ms` gets `T = 230` but `B = 490`. Then `T − B < 0`, so **a null is arithmetically impossible**, while `T + B` still licenses an `EFFECT` of which **up to 68% is permitted rig bias** — at a ratio of only 1.072, i.e. inside the project's own invariance bar. A confidently wrong reproduction, off a rig certified clean.
- Why refusing beats flagging: it is the same principle the rule already applies to a dirty control — *a noisy rig is fixed by a quieter rig, not by grading it with an asterisk*. `B ≥ T/2` means the rig's own permitted noise is at least half the effect being hunted; nothing read off it can be attributed. Cost accepted: a marginal rig yields **no answer** and must be quietened and re-run.
- Also fixed in the same round (mechanical, no owner choice — `B` must only ever HARDEN a verdict): (a) `B` could make the **session** verdict *easier* via `MIXED` precedence — a bigger `B` pushed one cell out of `INVERTED`, the `MIXED` branch stopped firing, and an inconclusive session reported `REPRODUCES`. The `MIXED` test is now taken on the **unhardened** cell states, so extra control noise can never turn an inconclusive session into a reproduction. (b) The **arm** medians used the low-median convention registered only for the paired differences; a bimodal arm therefore pulled `srcinit_med` *down*, shrinking `T`, making an `EFFECT` **easier**. The arms now use the conventional even-`n` median.
- Supersedes: nothing. Amends the rule of D-2026-07-14-3 (rev 10 → rev 11 of the pre-registration); **legitimate only because NO DATA HAS EVER BEEN TAKEN.**

## D-2026-07-14-5 — the FIRST review of anything asks "is this the best way to do it", not "is this correct per the plan"
- **Prompt form superseded by D-2026-07-16-1.** The best-way question remains;
  the prescribed end-goal framing, alternative questions, explicit
  wrong-question invitation, and later-round correctness narrowing below are
  historical and must not be copied into a Claude prompt.
- Decision: the first codex/grok round on a slice, a plan or an instrument is framed around **the end goal**, not around the agent's own plan. It states the goal in plain terms, hands over the artefacts, and asks: will this achieve it? what would you do instead, or first? what does each possible outcome buy? is the *shape* right? — and **only then** correctness. Owner, 2026-07-14, verbatim: **"less 'is this code correct per the plan' and more 'is this the best way to do it'"**, and **"You keep finding problems in the plan you wrote, so it's likely codex will have a more coherent idea."**
- The failure it closes: a prompt that says *"verify these fixes closed the findings"* can only ever return **a longer list of findings**. It grants the plan, the design and the approach and audits the diff against them — so a wrong *approach* survives every round while the *code* gets steadily more correct. The agent wrote the plan; asking the reviewer to grade the code against that plan is **the author grading their own work with extra steps**, which is precisely what the Identity rule (`.review/README.md`) forbids and what codex exists to avoid.
- Evidence: the Mac↔Mac instrument. **ELEVEN review rounds, ~110 findings, all accepted, and it has still never run.** Every round was framed as "here are the previous findings, verify they are closed and find the next ones" — and every round obliged. Not one round was ever asked whether the experiment was worth running at all.
- The prompt must say explicitly that **"this is a well-built thing pointed at the wrong question" is the most valuable answer available and will not offend.** A reviewer told to find bugs finds bugs; a reviewer told to challenge the approach can still report the approach is sound — and *that* report is then worth something, because refusal was available.
- Later rounds may narrow to correctness against the (now-reviewed) spec.
- Supersedes: nothing. Extended `docs/agent/GPT_REVIEW_LOOP.md` historically;
  its prompt details are superseded by D-2026-07-16-1.

## D-2026-07-15-1 — Future reviewloop dispatches use Claude Fable 5 at max effort
- Decision: The already-dispatched otp12 pf-1 rig-W G12 Grok review is the sole grandfathered review and remains valid; the owner clarified that it must finish in flight. Every later synchronous reviewloop dispatch uses Claude CLI with the exact reviewer flags `--model claude-fable-5 --effort max`. Codex and Grok are not substitutes unless a later explicit owner instruction changes the reviewer. Owner, 2026-07-15: **"going forward use reviewloop claude with --model claude-fable-5 and --effort max for reviews"** and, clarifying the boundary, **"going forward, meaning let the in-flight grok review finish."**
- Why: The coding harness is Codex, so Codex reviewing its own work is not an independent second set of eyes. The owner selected a specific external model and effort level for future reviews while preserving the already-running Grok review rather than discarding completed proof.
- Unchanged: D-2026-07-04-1's repo-wide scope, the synchronous fixed-SHA review contract, validation and red-to-green guard proof, structured fail-closed verdict, coder adjudication, commits on `master`, and the no-push rule all stand. D-2026-07-14-5's best-way question stands only in the neutral form required by D-2026-07-16-1.
- Supersedes: only the reviewer identity/dispatch clauses of D-2026-06-20-6 and D-2026-07-04-1, D-2026-07-14-2's Codex-mandatory/Grok-additive selection, and the Codex/Grok model-name examples in D-2026-07-14-5. It does not invalidate historical review results.

## D-2026-07-16-1 — Claude review prompts ask the best-way question without steering
- Decision: every Claude review round receives only a one-sentence neutral goal,
  immutable artifact/base/head identity, and the substantive question **"Is the
  code as implemented the best way to achieve this goal?"** For a plan or other
  non-code artifact, substitute only its noun. Do not ask Claude to validate
  code against the plan. Do not provide an author-written issue list, prior
  findings to confirm, expected outcome, preferred design, suggested
  alternative, concern checklist, persuasive framing, or any other steering.
  This applies to first reviews and re-reviews alike. Mechanical safety bounds,
  the fixed-SHA JSON verdict schema, and a neutral request for an independently
  chosen guard proof remain allowed because they constrain execution and record
  identity, not the substantive answer.
- Why: the owner reports that Fable performs best when it is allowed to decide
  what matters without leading or framing. A prompt that names the author's
  diagnosis or expected fix turns the second opinion back into plan-conformance
  checking and biases the result. Owner, 2026-07-16: **"ask it if the code as
  implemented is 'the best way to achieve the goal'- no leading, no framing. no
  steering. that's how fable performs best."**
- Supersedes: D-2026-07-14-5's prescribed prompt framing, explicit
  wrong-question invitation, alternative-question list, and later-round
  correctness exception. It preserves only that decision's underlying
  best-way-not-plan-conformance question. D-2026-07-15-1's Claude Fable 5/max
  reviewer selection and every fixed-SHA/guard/adjudication safety rule stand.

## D-2026-07-16-2 — Activate the live dial tuning correction
- Decision: `docs/plan/LIVE_DIAL_TUNING.md` moves from Draft to Active. Implement
  its ldt-1 through ldt-4 slices in order through the synchronous reviewloop;
  the owner's activation instruction was **"go"** after the reviewed Draft and
  neutral Claude acceptance were presented.
- Why: production still follows a static ADD-only shape ramp even though the
  settled design requires one SOURCE-owned controller to adjust TCP workers up
  and down from live telemetry in both connection layouts. Claude round 1
  reopened two details, both were corrected one per commit, and a neutral
  D-2026-07-16-1 Claude Fable 5/max round 2 accepted the complete Draft with an
  independent red/green guard.
- Supersedes: only the Draft status and owner-activation checkpoint in
  `docs/plan/LIVE_DIAL_TUNING.md`. The reviewed design, no-push rule, fixed-SHA
  review contract, and any plan-defined endpoint safety gates remain unchanged.

## D-2026-07-16-3 — Use Fable selectively and Grok for tactical slice review
- Decision: formal review is risk-selected rather than an unconditional gate on
  every code and plan change. Use Grok for independent second eyes and slice
  reviews when they add value. Reserve Claude CLI with
  `--model claude-fable-5 --effort max` for final acceptance passes and
  tactical high-risk or contested questions. The current ldt-4 harness gets a
  Grok slice review; the final ldt-4 package gets the Fable pass unless a
  tactical need calls for Fable earlier. Owner, 2026-07-16: **"let's cut back
  on fable reviews. it's getting costly. use fable for final passes and
  tactically when needed. use grok for second-eyes and slice reviews when
  needed."**
- Why: the recorded live-dial Fable spend reached about $90.62 with strong
  value on the design race/cap proof and ldt-3 trace-order defect, but poor
  marginal value on mechanical documentation, clean re-reviews, and a
  declined style-only suggestion. Reviewer cost should follow expected risk
  reduction rather than change count.
- Supersedes: D-2026-07-15-1's Fable-for-every-dispatch selection,
  D-2026-07-04-1's unconditional every-code/every-plan review clause, and the
  corresponding review-frequency clause in D-2026-07-16-2. It preserves the
  synchronous fixed-SHA `openreview` machinery whenever review is selected,
  D-2026-07-16-1's neutral no-steering prompt for Claude, independent
  red/green guard proof, fail-closed structured verdict, coder adjudication,
  one-finding-per-commit fixes, no-agent-branch rule, no-push rule, and all
  historical review results.

## D-2026-07-16-4 — Fable owns formal openreview; Grok remains advisory
- Decision: Every formal `openreview` dispatch uses Claude CLI with `--model claude-fable-5 --effort max`; Grok may provide an advisory second eye or tactical slice check, but a Grok result is never the formal acceptance verdict. Owner, 2026-07-16: **"no don't use grok for openreview. that should be fable."**
- Why: The cost reduction comes from selecting fewer formal reviews, not from substituting Grok at the acceptance boundary; the owner wants Fable's unprimed judgment for every review that carries `openreview` authority.
- Supersedes: D-2026-07-16-3 only where it permitted the ldt-4 harness or another ordinary slice review to use Grok as formal `openreview`. It preserves risk-based review frequency, Grok advisory use, Fable tactical/final use, D-2026-07-16-1's neutral prompt, and every fixed-SHA/guard/adjudication/git-safety rule.

## D-2026-07-21-1 — ldt-4 follows netwatch-01's verified current DHCP identity
- Decision: Change the registered ldt-4 Windows endpoint from stale
  `10.1.10.177` to verified-current `10.1.10.173` and proceed without forcing
  the machine back onto its prior lease. Owner, 2026-07-21: **"no. just adapt
  to reality and go."**
- Why: DNS and strict-host-key SSH identify `.173` as the same `NETWATCH-01`,
  with host keys identical to q's trusted `.177` records; the NIC MAC,
  interface, MTU, and 10 GbE topology remain independently pinned. A DHCP
  address change is not a reason to mutate the rig or discard current reality.
- Supersedes: the `.177` literal introduced by ldt-4 endpoint correction
  `9926bf7` and repeated in the harness/analyzer. It does not weaken endpoint
  identity, host-key verification, MAC/interface/link gates, exact-artifact
  review, or the additive evidence contract.

## D-2026-07-22-1 — Release correctness before further hardware tuning
- Decision: Stop all pre-release data-moving performance experiments. Treat a
  harness or analyzer rejection as a tool outcome, not automatic invalidation
  of complete raw evidence: repair the interpreter and reanalyze immutable,
  unambiguous evidence instead of rerunning it. Move ldt-4 causal tuning,
  Mac↔Mac Thunderbolt testing, P1 performance closure, and other hardware
  ceilings after release. Any later large SSD-write test requires explicit
  owner approval.
- Why: the complete first horizon session was unnecessarily repeated after an
  analyzer expected `ADD`/`REMOVE` instead of production's exact protobuf enum
  spelling, consuming another 160 GiB of destination writes. Performance
  research has delayed a complete release without exposing a data-correctness
  failure. Release work is now limited to correctness, supported-platform CI,
  packaging, installation, startup, and explicit scope decisions.
- Supersedes: D-2026-07-16-2 only where it requires ldt-4 live continuation;
  the P1 performance criterion as a shipping gate in `docs/STATE.md`; the
  pre-release scheduling of `OTP12_PERF_FINDINGS`, performance acceptance
  residue, and the Thunderbolt experiment. It preserves accepted ldt-1..3
  code, all retained evidence, and every endpoint identity and safety rule.

## D-2026-07-22-2 — Resolve P1 from existing evidence without more transfers
- Decision: Identify and close the P1 initiator discrepancy from retained raw
  evidence, exact historical/current code, and deterministic mutation guards;
  do not run another physical transfer for it. Owner, 2026-07-22, verbatim:
  **"no. without doing more pointless transfers, identify and fix the
  discrepancy"**.
- Why: the failing builds' product path is identical to the old-red worker
  guard (SOURCE initiation 3 workers, DESTINATION initiation 2, plus a
  destination-only zero-capacity cap); `a76b785..42b9b38` fixes and
  mutation-proves parity, post-fix `8e019ef` no longer shows the target-cell
  failure, and ldt-2 preserves role parity under the current controller.
- Supersedes: D-2026-07-22-1 only where it deferred P1 closure and
  `OTP12_PERF_FINDINGS` where it required another P1 rig/counterfactual/final
  run. It preserves the ban on unapproved data-moving hardware work and does
  not close the separate P2 finding.

## D-2026-07-22-3 — Every known broken behavior blocks release
- Decision: Activate `docs/plan/RELEASE_COMPLETION.md`. Every known broken
  product behavior must be fixed before release, including P2, Windows metadata
  loss, incomplete progress, CI failures, move hangs, packaging, installation,
  and startup gaps. Classification is agent bookkeeping, not an owner decision
  or a deferral mechanism. Owner, 2026-07-22, verbatim: **"I don't care how you
  classify the broken things. all of them need to be fixed. accounting is your
  problem. you are the only consumer of that. fix it. I need a working app."**
- Why: the owner needs one working cross-platform application, not an internal
  taxonomy or a release assembled by waiving known failures. Optional ceiling
  research remains distinct from a measured product regression or broken
  behavior.
- Supersedes: D-2026-07-22-1 only where it deferred a known broken behavior
  such as P2, every unresolved release-scope question in STATE/readiness, and
  the Draft gate in `RELEASE_COMPLETION.md`. It preserves the ban on
  unapproved data-moving hardware tests and all outward-git approval gates.

## D-2026-07-22-4 — Run one conservative Thunderbolt ceiling probe before publication
- Decision: Move the Mac-to-Mac direct Thunderbolt probe ahead of publication
  as a narrow exception to D-2026-07-22-1. SSD writes are approved only
  conservatively; certify the physical link and routing first, measure the
  bidirectional RAM/network ceiling, then compare exact-candidate Blit against
  unencrypted rsync once on the same byte direction and medium. Owner,
  2026-07-22: **"would like to do the thunderbolt test first to probe the
  ceiling vs rsync, ssd writes approved but stay conservative"**, followed by
  **"go"** for the isolated Thunderbolt configuration and zero-disk test.
- Why: a direct 40 Gb/s path can expose engine headroom hidden by the 10 GbE
  rigs, while a RAM destination and APFS-cloned source fixture avoid another
  large write cycle. The completed probe is recorded in
  `docs/bench/thunderbolt-macmac-2026-07-22/README.md`.
- Supersedes: D-2026-07-22-1 only for this completed, explicitly approved
  probe's pre-publication ordering. It does not turn optional tuning into a
  release gate, approve a repeated or formal matrix, weaken the large-write
  approval rule, authorize code changes, or authorize publication.

## D-2026-07-22-5 — Cap the SSD-backed Thunderbolt follow-up at 40 GB
- Decision: Activate `docs/plan/THUNDERBOLT_SSD_PROBE.md` with up to 40 GB of
  total plan-created SSD writes when the larger fixture materially improves
  the evidence. Realize the ceiling as one physical 12 GiB source plus one
  12 GiB destination per tool: 36 GiB / 38.7 decimal GB of benchmark payload,
  at most 100 MiB of tooling/config/log overhead, one arm per tool, and no
  automatic retry or repeat. Owner, 2026-07-22: **"you can write up to 40gb if
  that will give you more data"**.
- Why: twelve 1 GiB files lengthen the Blit arm by 50% versus the RAM probe,
  exceed Q's comfortable file-cache working set, and remain below the owner's
  ceiling across source creation and both destination writes.
- Supersedes: D-2026-07-22-4 only where its conservative approval did not name
  a numeric budget. It does not approve more than this one plan, any failed-arm
  retry, a repeated/formal matrix, a product change, or publication.

## D-2026-07-23-1 — Profile the remaining Thunderbolt RAM-path gap once
- Decision: Activate `docs/plan/THUNDERBOLT_RAM_PROFILE.md` for one
  exact-candidate Q-to-Nagatha run using the same warm 8 GiB APFS-cloned source
  shape, a RAM-disk destination, existing session-phase telemetry, and process
  CPU/memory accounting. No SSD payload, rsync or iperf arm, reverse direction,
  retry, repeat, product change, or publication is authorized. Owner approved
  the stated RAM-only profiling next action with **"go"** on 2026-07-23.
- Why: the SSD-backed reduction is already attributed chiefly to Q's physical
  source reads. The unresolved 28.6 versus 37.9 Gb/s gap is the warm engine
  path; one observed run can distinguish CPU, fixed-phase, backpressure, and
  controller-lifetime limits without another wear-heavy transfer.
- Supersedes: D-2026-07-22-1 only for this one pre-publication diagnostic and
  D-2026-07-22-4 only where it required a separate approval for later tuning
  observation. It preserves every code-plan, large-write, repeat, git-publication,
  tag, and release gate.

## D-2026-07-23-2 — Retire Fable and use Claude Opus 4.8/max for reviews
- Decision: The already-running end-to-end transfer latency plan review was the
  final Fable review. Every future formal `openreview` uses Claude CLI with
  `--model claude-opus-4-8 --effort max`; Fable is not a review fallback. If
  that exact reviewer is unavailable, the review fails closed and is reported
  rather than silently rerouted. Owner, 2026-07-23: **"after this run, stop
  using fable for reviews."** This applies with the owner's earlier approval to
  switch reviews to Claude Opus 4.8/max.
- Why: the owner explicitly retired Fable after the in-flight run and selected
  Opus 4.8/max as its replacement. The in-flight Fable attempt ended without a
  verdict after reaching its session limit, so it carries no acceptance.
- Supersedes: D-2026-07-15-1 and D-2026-07-16-4 on reviewer identity, plus the
  Fable selection in D-2026-07-16-3. It preserves risk-based review frequency,
  Grok's advisory-only role, D-2026-07-16-1's neutral prompt, exact-SHA and
  independent-guard requirements, finding adjudication, and git safety.

## D-2026-07-23-3 — Activate end-to-end transfer latency attribution
- Decision: Activate `docs/plan/END_TO_END_TRANSFER_LATENCY.md`. Add default-off
  diagnostic lifecycle timing without changing transfer policy, then perform
  exactly one approved 8 GiB Q-to-Nagatha RAM-destination validation under the
  plan's SSD-write and no-repeat limits. Owner, 2026-07-23: **"go"**.
- Why: the clean Opus 4.8/max review verified the plan and its evidence; the
  remaining 0.448-second external interval must be observed before any further
  performance change can be justified.
- Supersedes: nothing. It preserves the separate release, publication, tag,
  transfer-policy-change, SSD-write, retry, and repeat gates.

## D-2026-07-23-4 — Activate terminal data-plane attribution
- Decision: Activate `docs/plan/TERMINAL_DATA_PLANE_ATTRIBUTION.md`. Preserve
  the existing final SOURCE-stream payload and blocked-write counters for
  traced sessions and emit their terminal aggregate after the send pipeline
  joins. No hardware transfer or transfer-policy change is authorized. Owner,
  2026-07-23: **"Continue."**
- Why: short high-speed transfers can finish before the periodic sampler emits
  a record. Terminal aggregation reuses counters already maintained on the
  payload path and supplies the missing attribution without another transfer.
- Supersedes: nothing. It preserves every hardware-run, SSD-write, release,
  publication, tag, transfer-policy, retry, and repeat gate.

## D-2026-07-23-5 — Run one terminal data-plane hardware validation
- Decision: Activate `docs/plan/TERMINAL_DATA_PLANE_VALIDATION.md`. Run the
  accepted terminal observer exactly once over Q-to-Nagatha Thunderbolt with an
  8 GiB read-only Q source and a fresh Nagatha RAM destination. Q SSD writes
  remain below 32 decimal MB and exclude payload; no retry or comparison run is
  authorized. Owner, 2026-07-23: **"go"**.
- Why: the retained 35.578 and 19.153 Gb/s samples share the same data-path
  code, while the accepted terminal observer can now distinguish socket
  backpressure from time outside socket writes in one bounded observation.
- Supersedes: D-2026-07-23-4 only where it withheld later physical validation.
  It preserves every transfer-policy, repeat, larger-write, release,
  publication, tag, and push gate.
- Outcome: The owner declined the administrator authorization required for the
  exact new daemon's firewall entry: **"then no."** The run was canceled before
  listener or payload, all temporary test state was removed, and D-2026-07-23-4
  again governs physical validation.

## D-2026-07-23-6 — Tests own and remove their macOS firewall rules
- Decision: A macOS hardware test that creates an Application Firewall rule
  owns that rule through exact verified removal after the test. Cleanup must
  remove the exact path before deleting its binary or detaching its volume,
  retain complete before/after inventories, and fail visibly rather than claim
  success when removal is unproved. Owner, 2026-07-23: **"the fix is to CLEAN
  UP THE RULES AFTER YOU FINISH TESTING."**
- Why: transient unsigned daemon paths are test artifacts. Installing a daemon,
  adding a login service, signing the product, or leaving persistent benchmark
  rules changes the wrong scope and does not repair the false cleanup record.
- Supersedes: the installation/signing direction proposed after
  D-2026-07-23-5. It preserves every live-firewall, hardware-run, release,
  publication, tag, and push gate.
- Plan approval: `docs/plan/MACOS_TEST_FIREWALL_CLEANUP.md` activated by the
  owner on 2026-07-23: **"go"**.

## D-2026-07-23-7 — External reviews require per-dispatch owner approval
- Decision: Risk-based review selection may recommend a review, but no agent
  may dispatch an external or paid reviewer—formal or advisory—without the
  owner's explicit approval for that exact invocation. A prior model choice or
  permission to use a model is not approval to spend on a review. An invalid,
  failed, or interrupted attempt is not retried without fresh approval. Owner,
  2026-07-23: **"why are you doing unprompted reviews with other agents and
  spending my money when I did not explicitly approve that?"**
- Why: review cost and external agent use are owner-controlled actions. Local
  verification and finding adjudication may continue without inventing an
  external acceptance gate.
- Supersedes: the autonomous-dispatch implication of D-2026-07-23-2 and
  D-2026-07-16-3/-4. It preserves their risk rubric as a recommendation,
  Claude Opus 4.8/max as the only eligible formal reviewer, Fable retirement,
  neutral prompts, exact-SHA/guard requirements, and all git safety gates.

## D-2026-07-23-8 — Publish Blit 0.1.1
- Decision: Create annotated tag `v0.1.1` at exact validated candidate
  `d1f1152d`, push that tag to LAN Gitea and GitHub, and publish the GitHub
  release with the three validated platform archives and their SHA-256
  sidecars. Later `master` changes are not part of the release, and the
  publication action does not push either `master` branch. Owner, 2026-07-23:
  **"go"** after the exact publication target, destinations, and asset scope
  were presented.
- Why: `d1f1152d` passed the full hosted three-platform suite and every packaged
  smoke job with no known release blocker. Publishing only its tag preserves
  that exact evidence boundary.
- Supersedes: the publication hold in D-2026-07-22-3. It preserves all future
  push, tag, release, history-rewrite, hardware-run, and external-review gates.

## D-2026-07-30-1 — PER_FILE_ERROR_CONTAINMENT flipped Draft → Active (Q1 settled)
- Decision: `docs/plan/PER_FILE_ERROR_CONTAINMENT.md` is **Active** (owner,
  2026-07-30: **"plan then use opus-5 agents to fix the code"**, then, after
  the plan draft and the single open question were presented, **"go with
  recommendations"**). Q1 is settled as recommended: **(a)** mirror's
  extraneous-delete phase still runs when per-file write failures occurred —
  the delete set's integrity is guaranteed by the existing otp-6b
  complete-scan refusal, and a write-failed file is in the source manifest so
  it is never classified extraneous; **(b)** move's source deletion refuses
  entirely while any per-file failure exists (convergence-on-retry,
  D-2026-07-09-1 Q2 model). Implementation is dispatched to Opus 5
  implementation agents slice by slice (pfc-1..5), one slice per commit, on
  `master`, under the repo's verification gates. No external or paid review
  dispatch is approved by this entry (D-2026-07-23-7 stands; review
  selection per slice remains a recommendation needing its own approval).
- Why: the owner's D-2026-07-09-1 principle ("if we abort the whole thing
  when we could have fixed or surfaced a single error, we are violating all
  of those") condemns the current first-error-wins session posture, and the
  2026-07-30 `D:\Apps → H:\apps` Samba mirror abort proved the
  synthesized-HIDDEN convergence defect in the field. The owner explicitly
  rejected fixing targets instead of the tool ("the fix is not to modify
  every target system to work with the file copy tool").
- Supersedes: nothing (the plan doc's Open-questions section is rewritten as
  resolved in the same commit).

## D-2026-07-31-1 — pfc-6 metadata-only repair added; CLI_LIVE_PROGRESS drafted
- Decision: Owner (2026-07-31, **"go both"**) approved (a) drafting
  `docs/plan/CLI_LIVE_PROGRESS.md` (honest `-p`/`-v` on one stable row; the
  TUI-scale output redesign stays a separate queued effort) and (b) adding
  slice **pfc-6 — metadata-only attribute repair** to the Active
  `docs/plan/PER_FILE_ERROR_CONTAINMENT.md`: an Unchanged file whose only
  divergence is attributes (streams match by name/size/checksum) is
  repaired in place at the destination diff with zero payload bytes;
  stream divergence still transfers; repair failure degrades to full
  transfer. pfc-6 joins the approved Opus 5 implementation queue behind
  pfc-2..5. CLI_LIVE_PROGRESS remains Draft — implementation needs its own
  Active flip.
- Why: field evidence from the owner's `D:\Apps → H:\apps` mirror — the
  pre-existing backup regions read back `Normal` vs source `Archive`, so
  the metadata-repair path re-sends every byte of otherwise-identical
  files (FAST violation); and the live run showed `-p` reduced to a
  spinner that blit-core's unconditional once-per-second enumeration
  `eprintln!` scrolls off-row (source.rs:336-346), with `-v` changing only
  the end summary.
- Supersedes: nothing. Extends D-2026-07-30-1's slice list in place (plan
  doc amended same commit).

## D-2026-07-31-2 — CLI_LIVE_PROGRESS flipped Draft → Active
- Decision: `docs/plan/CLI_LIVE_PROGRESS.md` is **Active** (owner,
  2026-07-31: **"flip clp"**). Slices clp-1 (progress-lane wiring: local
  sessions construct the RemoteTransferProgress sink behind `-p`;
  enumeration reports via the lane instead of raw `eprintln!` when a sink
  is attached) and clp-2 (render: one stable width-safe status row, `-v`
  per-file lines through the indicatif handle). Implementation uses the
  same Opus 5 agent loop as the pfc plan. Execution order: after pfc-2
  lands (clp rebases on its file-complete semantics), before pfc-3..6.
  No external or paid review dispatch is approved (D-2026-07-23-7 stands).
- Why: the owner's live mirror showed `-p` reduced to a spinner scrolled
  off-row by the core's unconditional once-per-second enumeration print
  and `-v` inert until the end summary; the draft was written from
  verified code anchors and the flip is the approval the plan procedure
  requires.
- Supersedes: nothing (the TUI-scale "CLI transfer output redesign" TODO
  remains queued and separate).

## D-2026-07-31-3 — Standing codex review of landed implementation slices
- Decision: Owner (2026-07-31): **"codereview with codex gpt-5.6-sol xhigh
  for all code changes made so far and as new ones land."** Each landed
  implementation slice of the pfc/clp effort gets a `codereview` generation
  dispatch — harness `codex`, model `gpt-5.6-sol` (owner word, verbatim),
  effort `xhigh` — over that slice's pinned commit range, starting with
  pfc-1 (`0ef4cc7c..8c9a63d5`). This owner instruction IS the per-dispatch
  approval D-2026-07-23-7 requires for these codex dispatches, for this
  effort, in this session's workflow; any other harness, model, or review
  kind still needs its own approval. Codex is an eligible independent
  reviewer here (Opus 5 agents authored the changes, not Codex —
  D-2026-07-23-2's authorship bar). Returned findings use the codereview
  playbook's intake/triage and one-finding-per-commit machinery with this
  repo's record store (`.review/findings/`, `REVIEW.md`) and no-agent-branch
  rule.
- Why: independent cross-vendor eyes on each landed slice while the Opus 5
  implement/verify loop continues; the owner named the exact harness, model,
  and effort at dispatch per the playbook's dispatch grammar.
- Supersedes: nothing. D-2026-07-23-2 (Opus 4.8 formal openreview) and
  D-2026-07-23-7 (per-dispatch approval) stand for everything outside this
  standing scope.

## D-2026-08-01-2 — PER_FILE_ERROR_CONTAINMENT is Shipped
- Decision: Owner declared the plan **Shipped** (2026-08-01), closing the
  last acceptance criterion — re-run convergence — which only they could
  call. `docs/plan/PER_FILE_ERROR_CONTAINMENT.md` flips Active → Shipped.
- Evidence: their 2026-07-31 field run on the originating workload
  (`D:\Apps` → `H:\apps` over Samba). Run 1: 9578 files / 393.01 MiB copied,
  5445 files metadata-repaired with zero bytes re-sent. **Run 2: 0 files,
  0 B** — the no-op the criterion asks for.
- What shipped: pfc-1..6. A single survivable per-file error no longer
  aborts a transfer — the failing file is named and skipped, the rest of the
  manifest lands, the report crosses the wire (CONTRACT_VERSION 5→6), the
  CLI prints an end-of-operation failure block and exits 2, move routes
  refuse to delete sources while any failure exists, and attributes-only
  divergence is repaired in place with no payload re-sent.
- Origin: the owner's mirror abort that opened this effort — one dot-named
  file whose Samba-synthesized HIDDEN bit could never converge killed an
  entire 88k-file transfer, violating D-2026-07-09-1's principle directly.
  audit-17 (one bad filename killing a large copy) is closed by the same
  work.
- Review: 7 range dispatches under D-2026-07-31-3; 11 findings, 10
  verified-closed with guard-confirmed reviewer verdicts, 1 declined with a
  contested record.
- Supersedes: nothing. Closes D-2026-07-30-1 and D-2026-07-31-1.

## D-2026-08-01-1 — Runtime tuning is discovered, never a user-facing CLI option
- Decision: Owner (2026-08-01), rejecting a visible `--checkers` flag:
  **"I didn't ask for a new cli. FAST, SIMPLE, RELIABLE. adding a new cli
  option violates SIMPLE. this can be a diagnostic option ONLY."**
  Tuning the program can determine at runtime **must** be determined at
  runtime. A knob that exists only to help diagnose ships
  `#[arg(hide = true)]` — usable, never advertised — alongside `--workers`
  and `--trace-data-plane`.
- Scope: this is about the ADVERTISED surface, not the implementation.
  Internals may be as complex as the problem requires; the contract a user
  reads must not grow a decision they should not have to make.
- Enforcement: `cli::tests::runtime_tuning_knobs_stay_out_of_help` renders
  each transfer subcommand's long help and fails if any of the diagnostic
  flags appear. Rendered from the SUBCOMMAND deliberately — the first version
  rendered the top-level command, whose help contains no subcommand
  arguments, and passed with the flag fully visible.
- Why it needed a decision entry: FAST, SIMPLE, RELIABLE was recorded only in
  plan docs (D-2026-07-09-1, `UNIFIED_TRANSFER_ENGINE*.md`, `OTP7_RESUME.md`,
  `SMALL_FILE_CEILING.md`) and not in `.agents/repo-guidance.md`, so an agent
  that read the session-startup files and not the plan history could — and
  did — violate it without noticing. A pointer now lives in repo-guidance
  under "Product Principles"; the canonical statement stays in the plans.
- Supersedes: nothing. Extends D-2026-07-09-1's principle to the CLI surface.

## D-2026-07-31-4 — Local transfer speed is priority-1; LOCAL_SMALL_FILE_PATH Active
- Decision: Owner (2026-07-31), ruling on the pfc field check: local mirror
  performance is **too slow**, and single-worker local apply **"should have
  been resolved before this was declared release-worthy."**
  `docs/plan/LOCAL_SMALL_FILE_PATH.md` flips **Draft → Active** at
  **priority-1**, ahead of the remaining post-release performance queue.
  Its `ls-1` measurement gate stands as written (no fix code before it
  lands); the summary-display defect is carved out as `ls-0`, which is
  display-text only and not gated behind ls-1.
- Also ruled, same message: the end-of-run summary is an incoherent status
  display and **must be fixed** (two disjoint populations printed as one; a
  throughput figure the owner ruled not useful in its current form).
- Scope note the plan carries: "set the default worker count higher" is not
  the fix. The plan's own equal-concurrency data has blit winning at one
  thread and losing ~2× at eight, scaling 1.67× where robocopy scales
  3.63× — the defect is that blit does not convert concurrency into
  throughput. Those numbers are flagged untrusted in the plan (bi-stable
  across sessions), which is exactly what ls-1 exists to settle.
- Naming: this is **not** the defect this repo's records already call P1
  (transfer asymmetry, closed by D-2026-07-22-2). The owner's priority-1
  ruling is recorded under this plan's own name so the two labels cannot
  collide in the record. The old P1 name is not retired.
- Why: the finding was recorded 2026-07-13 and 0.1.1 shipped 2026-07-23
  with it, under D-2026-07-13-2's "BEHIND" sequencing. That sequencing's
  stated blockers are both gone — the asymmetry defect closed
  (D-2026-07-22-2) and the pre-fix baselines it protected are no longer a
  shipping prerequisite (D-2026-07-22-1).
- Supersedes: **D-2026-07-13-2's priority ruling** ("BEHIND
  `OTP12_PERF_FINDINGS.md`") only. That decision's technical rationale for
  excluding local cost as a P1/P2 *mechanism* is unaffected and is retained
  in the plan's §Decisions.

## D-2026-08-01-3 — destination named-stream check stays in the default compare
- Decision: the per-file destination stream enumeration on size/mtime-matched files stays; eliding it for stream-less source files (proposed for perf, ~115 s -> ~30 s on the field mirror) is rejected.
- Why: owner ruled "no" (2026-08-01) after full framing — blit's compare keeps detecting destination-only stream divergence every run, deliberately stricter than rsync/robocopy size+mtime defaults.
- Supersedes: nothing (closes the ls-5 owner gate in docs/bench/ls1-phase-2026-07-31/dir-sweep.md).

## D-2026-08-01-4 — destination stream interrogation deleted from the default compare
- Decision: the per-file destination stream enumeration is removed from the default (size+mtime) compare — no runtime probe, no flag; streams are still carried whenever a file transfers, and `--checksum` retains exhaustive stream verification.
- Why: owner walked the full chain (2026-08-01): the remedy for detected divergence is whole-file replacement, so interrogation never protected destination streams — it only found them sooner to destroy them sooner, at ~90 s/run; no peer tool attempts it; F+S+R all land on deletion.
- Supersedes: D-2026-08-01-3, which is VOID — it misrecorded the owner's "no" (which rejected my half-measure framing, not the removal) as a keep ruling.

## D-2026-08-02-1 — 1.0 is gated on the Pick-not-Type TUI rework
- Decision: v1.0.0 is not tagged until `docs/plan/TUI_REWORK.md` M1–M6 are complete; the TUI ships in 1.0 as a first-class surface, not as-is or preview-flagged.
- Why: owner ruled option 3 (2026-08-02) when asked; the TUI has had no interactive UX testing and its rework plan was already Active with all milestones open.
- Supersedes: RELEASE_1_0.md's "TUI rework M1–M6" non-goal (my unratified scope call); the ef9a13b2 candidate and tonight's archives become interim proof of the release pipeline, to be re-cut at the eventual candidate.

## D-2026-08-02-2 — TUI_REWORK scrapped; Blit Console (one core, two faces) replaces it
- Decision: the Pick-not-Type rework and the current TUI surfaces are scrapped whole (owner: "nothing about the current TUI works for me… no arcane picker keys"); the replacement is `docs/plan/BLIT_CONSOLE.md` — a shared `blit-console-core` with a GUI face (rust/tauri-or-egui, D1 pending) AND a file-manager TUI face, because "for headless boxes, a GUI is useless."
- Why: the product's purpose is "manage transfers between daemons and handle the CLI options I don't want to remember"; two prior UI attempts failed by stdout-parsing integration and owner-sees-it-last process, both corrected structurally in the new plan (direct API core, owner-run acceptance gate per milestone).
- Supersedes: D-2026-08-02-1's concrete gate (TUI_REWORK M1–M6) — its intent (no 1.0 with an unusable UI) persists as RELEASE_1_0 G5c re-pointed to BLIT_CONSOLE milestones (scope = D3, pending).

## D-2026-08-04-1 — Blit Console GUI framework is egui (D1 ruled)
- Decision: the GUI face of `docs/plan/BLIT_CONSOLE.md` is built with **egui** — pure Rust, single static binary, no new toolchain. Tauri (webview shell, Node.js/TypeScript toolchain) is rejected.
- Why: owner ruled egui (2026-08-04) when asked, accepting the plan's recommendation: integration simplicity and repo fit; the utilitarian look is an accepted trade because the GUI is a thin view over `blit-console-core` and can be rewritten without touching the brain.
- Effect: BLIT_CONSOLE flips Draft → Active; C1 (`blit-console-core` endpoints/discovery/browse + egui GUI shell) may dispatch. D2 (legacy blit-tui fate) and D3 (1.0 gate scope) remain queued, one at a time.
- Superseded by D-2026-08-15-1: no GUI in this repo; the framework choice is moot.

## D-2026-08-04-2 — legacy blit-tui code deleted at T1 cutover, not before (D2 ruled)
- Decision: the F1/F3 panes, `dual_pane.rs`, and M1's `f3picker.rs` stay in the repo until the TUI v2 lands and the owner judges it usable (BLIT_CONSOLE milestone T1/T3 cutover); they are deleted then, not immediately.
- Why: owner ruled "at cutover" (2026-08-04), accepting the plan's recommendation — the old TUI remains a runnable fallback during the GUI-first milestones, which are months of work before T1.
- Effect: no immediate code deletion; the T3 cutover milestone carries the deletion. M1 `f3picker.rs` stays dead-code-pending-cutover as STATE records.
- Superseded by D-2026-08-15-1: the T1/T3 cutover will never happen; legacy TUI/pane deletion now belongs to the owner-gated UI-crate removal plan.

## D-2026-08-04-3 — 1.0 gates on BOTH Blit Console surfaces (D3 ruled)
- Decision: v1.0.0 is not tagged until BLIT_CONSOLE C1–C4 (GUI) AND T1–T3 (TUI v2) are complete and owner-approved; the new TUI is not post-1.0.
- Why: owner ruled "both surfaces" (2026-08-04) — headless boxes are first-class, so 1.0 ships only when both the egui GUI and the file-manager TUI have passed their owner-run acceptance gates.
- Effect: RELEASE_1_0.md G5c re-points to BLIT_CONSOLE C1–C4 + T1–T3. D-2026-08-02-1's intent ("no 1.0 with an unusable UI") is now fully concrete.
- Superseded by D-2026-08-15-1: 1.0 no longer gates on Console surfaces; the 1.0 UX gate (RELEASE_1_0 G5c) is an open question.

## D-2026-08-04-4 — external/paid review dispatches are OFF by owner default (cost)
- Decision: no further external review dispatches (codereview/openreview, any paid harness) unless the owner explicitly orders that exact dispatch. Findings close on the local guard proof instead (REVIEW.md's local-closure rule). First application: cr-c1-2 closed by local closure after its verification dispatch returned invalid on a transport failure.
- Why: owner, 2026-08-04: "no more reviews. those are very expensive."
- Supersedes/qualifies: the standing landed-slice codex dispatch grant (D-2026-07-31-3) is suspended until the owner reinstates it; D-2026-07-23-7's per-invocation approval rule is unaffected (it already required explicit approval — this ruling removes the expectation that approval will be sought as a matter of course).

## D-2026-08-08-1 — v0.1.2 ships as a patch release; the 1.0 plan is deferred, not closed
- Decision: the next release is **v0.1.2**, cut from the current `master` head, and the workspace version reverts `1.0.0` → `0.1.2`. `docs/plan/RELEASE_1_0.md` stays **Active** with G2–G6 open; **not one of its gates is closed, satisfied, or waived by this release**. A future v1.0.0 still has to close them on its own candidate.
- Why: owner ruled "blit 0.1.2" (2026-08-08) when asked directly whether to cut 1.0.0 or a real 0.1.2 patch, deliberately setting the 1.0 plan aside. `1.0.0` had been staked on 2026-08-02 (`ef9a13b2`) as a *candidate* label for that plan, and G5c alone (BLIT_CONSOLE C1–C4 + T1–T3, D-2026-08-04-3) is months of work; shipping the landed reliability and performance work should not wait on it.
- Scope warning, load-bearing: **reverting the version LABEL reverts no code.** The 0.1.2 candidate carries every commit since `v0.1.1` (177 of them) — per-file error containment, the ls-0..6 compare/apply performance work, the CLI live progress row, CI code signing, and the D-2026-08-01-4 compare-contract change. A future reader must not infer a small diff from the small version number; `CHANGELOG.md` `[0.1.2]` is the authoritative scope statement, not the version bump.
- Supersedes: nothing. D-2026-08-02-1, D-2026-08-04-3 and RELEASE_1_0's gates are untouched and still bind v1.0.0. `ef9a13b2`'s `1.0.0` candidate label is retired; the interim `dist/` archives built off it are now historical pipeline proof only, since no shipped binary will report `1.0.0`.
- Open, deliberately not fixed here: `docs/RELEASE_NOTES_1_0.md` is written as 1.0's notes and dates the compare-contract change "as of 1.0". It is a 1.0-plan artifact (G5, open), so this ruling leaves it alone rather than half-editing an open gate's deliverable — but it now describes changes that ship in 0.1.2, and re-cutting it belongs to whoever closes G5.

## D-2026-08-12-1 — Package managers ship both signed archives and source rebuilds
- Decision: brew / AUR / winget / Scoop are **both** lanes: wrap the signed (or Linux-unsigned) GitHub Release archives, **and** offer source rebuilds where the manager has a source-package convention (Homebrew core formula, AUR source package). Cargo stays a later decision (plan D3).
- Why: owner chose option C (2026-08-12) when asked whether those four channels wrap archives only, rebuild from source only, or both.
- Consequence: source trees from GitHub tag tarballs have no `.git`, so a source formula/PKGBUILD must supply the tag's 12-char SHA into the build (env honored by `build.rs`) or those binaries mint `unknown.<nonce>` and refuse the CI archives. D-2026-07-05-2 is not relaxed.
- Supersedes: the archive-only recommendation in `docs/plan/PACKAGE_MANAGER_DISTRIBUTION.md` (edited in place).

## D-2026-08-12-2 — Package-manager identifiers
- Decision: Homebrew core formula `blit` (source); owner tap `roethlar/blit` formula `blit-bin` (signed macOS archive); AUR `blit` (source) and `blit-bin` (archive); Scoop `blit`; winget `Roethlar.Blit`; crates.io names, if published, are `blit-cli`, `blit-daemon`, `blit-core`, `blit-app` (binary names stay `blit` / `blit-daemon`). Crate name `blit` is not used — it is taken.
- Why: owner approved the recommended set (2026-08-12). Tap/AUR `-bin` names exist so a signed archive package can sit next to a source package.
- Supersedes: nothing.
- Qualified 2026-08-12: the crates.io *user-install* pair (`cargo install blit-cli` plus `cargo install blit-daemon`) is rejected as UX. Binary names and the brew/AUR/Scoop/winget identifiers stand. D3 binds the cargo user command.

## D-2026-08-12-3 — Cargo user install is one command or it is not a user channel
- Decision: a user-facing `cargo install` that must be run twice, or that names two crates, to get `blit` and `blit-daemon` is rejected. Cargo is either one command that installs both binaries, or it is not advertised as an install path.
- Why: owner, 2026-08-12: "that's a terrible user experience" of the two-crate install.
- Supersedes: the two-crate `cargo install blit-cli` + `cargo install blit-daemon` user path in D-2026-08-12-2 (identifiers for brew/AUR/Scoop/winget and the binary names stand).

## D-2026-08-12-4 — Cargo is not a user install channel
- Decision: do not publish blit to crates.io and do not advertise `cargo install` (one crate or two). User install paths are Homebrew, AUR, winget, and Scoop. Developers clone and `cargo build --release`.
- Why: owner chose B (2026-08-12) after rejecting a two-crate cargo UX; crate name `blit` is taken, so a one-command crates.io install could not be `cargo install blit`.
- Supersedes: the crates.io user-package names in D-2026-08-12-2; option A in `docs/plan/PACKAGE_MANAGER_DISTRIBUTION.md` (edited in place). D-2026-08-12-3 stands (two-crate cargo install remains rejected).

## D-2026-08-12-5 — First package-manager payload is v0.1.2
- Decision: the first Homebrew / AUR / winget / Scoop packages wrap the existing **v0.1.2** GitHub Release archives and that tag's source tarball. Do not wait for 1.0 or a new blit tag.
- Why: owner chose A (2026-08-12). v0.1.2 is already published with signed archives.
- Supersedes: nothing.

## D-2026-08-12-6 — Package-manager updates are a bot on tag publish
- Decision: a CI job, not a human, updates Homebrew / AUR / winget / Scoop when a `v*` tag's GitHub Release is published. `workflow_dispatch` with a tag input bootstraps **v0.1.2** (already shipped). The job must not block or roll back `publish-release`.
- Why: owner chose B (2026-08-12) over manual-first.
- Consequence: one-time owner setup still required (empty tap/bucket/AUR remotes, tokens, AUR SSH). Missing secrets skip that channel with a notice; they do not fail the blit release. Signing secrets never go to this job. Third-party repos (`homebrew/core`, `microsoft/winget-pkgs`) get PRs, not direct pushes.
- Supersedes: the manual-until-first-success recommendation in `docs/plan/PACKAGE_MANAGER_DISTRIBUTION.md` (edited in place).

## D-2026-08-12-7 — PACKAGE_MANAGER_DISTRIBUTION flipped Draft → Active
- Decision: `docs/plan/PACKAGE_MANAGER_DISTRIBUTION.md` is **Active**. Implementation starts at pm-1 (injected build-identity SHA), then the generator, then the package-managers CI job. Live channel proofs (pm-4+) still wait on the one-time remotes/secrets.
- Why: owner said "go" (2026-08-12) after D1–D5 were recorded.
- Supersedes: nothing.

## D-2026-08-14-1 — sf-3b review gate closed by owner-accepted in-session review
- Decision: sf-3b is closed. After r1's transport failure the owner ordered the review performed in the working session itself, explicitly without playbooks and without another paid dispatch; the working agent (claude-fable-5) reviewed exact `d5f5781d..dab7bb82`, found no defects, and independently proved the sharing guard bites by mutation (readiness-map bypass reds `fs_sink_prepares_a_shared_parent_once` at 16≠1; byte-identical restore; 20 focused sink tests green on Linux; CI green). Owner accepted 2026-08-14. sf-3c is selectable but not selected.
- Why: r1 completed at $2.18 with an unrecoverable verdict and the owner refused further paid dispatches, choosing an in-session review over waiving review entirely. The reviewer is the session's own working agent — primed by session context, not a neutral second harness — and every record of this closure says so.
- Supersedes: for sf-3b only, the reviewer-selection requirement of D-2026-07-23-2 (no general policy change; future formal reviews remain as ruled there). Resolution detail: `.review/sf-3b-r1.contested.md`.

## D-2026-08-15-1 — Blit is CLI + daemon only; no TUI, no GUI in this repo
- Decision: Blit ships as the CLI and the daemon, nothing else — permanently, not pending rework. The TUI and GUI are out of the product; UIs live in their own repo, `http://q:3000/michael/BlitAdmin_UIs.git`. `docs/plan/BLIT_CONSOLE.md` (both faces) is Superseded. Removing the UI crates (`blit-gui`, `blit-console-core`, `blit-tui`, `blit-app`) is a code change that needs its own approved plan and go; the crates sit untouched until then. Whether any of that code migrates to BlitAdmin_UIs is owner-gated and undecided.
- Why: owner, 2026-08-15, after running the landed C1 shell: "the rust gui is not worth building here. it should not be part of the base app. blit should be the cli and daemon. no tui, no gui. the tui has never been even marginally useful, and the gui is just bloating what should be a small cli utility."
- Supersedes: D-2026-08-04-1 (egui framework — moot, no GUI here), D-2026-08-04-2 (legacy-TUI deletion at T1 cutover — the cutover will never come; deletion folds into the future owner-approved removal plan), D-2026-08-04-3 (1.0 gating on both Console surfaces — that gate dissolves; what, if anything, gates 1.0 on UX is now an open question for RELEASE_1_0 G5c), and the replacement half of D-2026-08-02-2 (Blit Console as the two-faced successor; its scrapping of the old TUI direction stands).

## D-2026-08-15-2 — 1.0 is CLI + daemon only; no UI gate on any release
- Decision: v1.0.0 gates on the CLI and daemon alone. `RELEASE_1_0.md` G5c (usable UI surface) is dissolved, not re-pointed — no UI surface ever gates a release of this repo. UIs are a separate app in `BlitAdmin_UIs` with their own lifecycle. This closes the open question D-2026-08-15-1 left for G5c.
- Why: owner, 2026-08-15: "1.0 is cli only. UIs will be a separate app." (Given while approving the UI-removal plan interview.)
- Supersedes: the gate half of D-2026-08-02-1 (TUI-rework intent as a 1.0 gate — already narrowed by D-2026-08-02-2 and D-2026-08-04-3, both superseded by D-2026-08-15-1); `RELEASE_1_0.md` G5c edited in place. Removal execution: `docs/plan/UI_REMOVAL.md` (Draft).

## D-2026-08-15-3 — all coding by sonnet/opus subagents
- Decision: all code writing is dispatched to sonnet-model subagents; opus only where sonnet demonstrably fails or the task is clearly beyond it, and the escalation is named when it happens. The orchestrating session writes no code itself — it briefs agents, verifies output against the gates, and keeps the records.
- Why: owner, 2026-08-15: "use sonnet (or opus if necessary) agents for all coding. fable tokens are being overspent."
- Supersedes: nothing; generalizes the 2026-08-01 working rule (coding fixes to opus/sonnet subagents, recorded in `RELEASE_1_0.md` Working rules) from that release effort to all coding in this repo.

## D-2026-08-17-1 — Interface-platform direction: one SDK layer, standalone front-ends
- Decision: `docs/plan/INTERFACE_PLATFORM.md` is the direction (R1 approved): exactly one programmatic interface to the engine — a single headless SDK crate consolidating `blit-app` + `blit-console-core` — with the CLI as its reference consumer, and TUI/GUI built later in `BlitAdmin_UIs` as standalone, independently installable, daemon-capable first-class SDK consumers. `docs/plan/UI_REMOVAL.md` is superseded before ever activating.
- Why: owner, 2026-08-17: UIs "need to be first-class interfaces to the blit engines," each working standalone (`winget install blit-gui`) and independently of the others; the CLI is just the first-shipping UI. Deleting the console layer as UI residue would have destroyed the layer that makes that possible.
- Supersedes: `docs/plan/UI_REMOVAL.md` (Draft, never activated) entirely; amends D-2026-08-15-1 — "no TUI, no GUI in this repo" stands, but the headless interface layer is a first-class product of this repo, not UI residue to delete. D-2026-08-15-2 (1.0 gates on CLI + daemon only) unchanged. Plan status stays Draft pending R2–R4 (SDK crate name, `blit-tui`/`blit-gui` dispositions); no code until Active + per-slice go.

## D-2026-08-17-2 — no separate interface crate: everything folds into blit-core; blit-core publishes to crates.io
- Decision: `blit-app` and `blit-console-core` fold into `blit-core`, which is the single programmatic interface for every front-end (CLI, future TUI/GUI in BlitAdmin_UIs) and for third-party Rust apps embedding Blit; non-Rust integration is the daemon's gRPC surface (`proto/blit.proto`). `blit-core` will be published to crates.io (name verified available 2026-08-17; the publish act itself stays owner-gated). INTERFACE_PLATFORM ruling R2 (interface-crate name) is dissolved — there is no new crate to name.
- Why: owner, 2026-08-17: "why can the console stuff not live in blit-core?" — no defensible reason exists (core already carries the gRPC client type and mDNS discovery; the dependency delta is one crate, chrono, plus a sysinfo feature flag). On publication: "I never deliberated or proclaimed anything like that. it should be published" — the plan's crates.io non-goal was agent-invented, never an owner ruling.
- Supersedes: INTERFACE_PLATFORM.md's original merged-SDK-crate shape (slices if-1..if-3) and its crates.io non-goal; the plan is reworked in place this session. D-2026-08-17-1's direction (one interface layer, standalone out-of-repo front-ends, CLI as reference consumer) is unchanged — the layer is now blit-core itself.

## D-2026-08-17-3 — blit-prometheus-bridge is removed
- Decision: `blit-prometheus-bridge` is deleted from the workspace (INTERFACE_PLATFORM ruling R5, slice ip-5; the crate and its 20 inline tests, delta recorded at removal). If metrics are ever wanted, the daemon exposes them itself; git history keeps the code recoverable.
- Why: owner, 2026-08-17: "prometheus bridge has never been executed, tested, requested, or desired… extraordinary lengths to convince me it's worth keeping" → "remove". No defense existed: 877 lines, standalone binary, no integration tests, no consumers, in no release archive, referenced by no plan or decision.
- Supersedes: nothing (the crate was never the subject of a decision — part of why it goes).

## D-2026-08-17-4 — blit-tui is deleted; the future TUI starts fresh
- Decision: `crates/blit-tui` (29,172 lines) is deleted from the workspace (INTERFACE_PLATFORM ruling R3 option (a), slice ip-4); nothing moves to BlitAdmin_UIs. The future TUI is written fresh there as a standalone `blit-core` consumer. Git history keeps the deleted code recoverable.
- Why: owner ruled "(a)", 2026-08-17. The crate predates the one-transfer-path architecture and D-2026-08-15-1; seeding the new repo with it would carry the rejected shape into day one.
- Supersedes: nothing new (the crate's fate was already sealed by D-2026-08-15-1; this settles delete-vs-move).

## D-2026-08-17-5 — blit-gui is deleted; the future GUI starts fresh
- Decision: `crates/blit-gui` (552 lines, the C1 eframe shell) is deleted from the workspace (INTERFACE_PLATFORM ruling R4 option (b), slice ip-3); nothing moves to BlitAdmin_UIs, so this plan pushes nothing to that repo. The future GUI is written fresh there as a standalone `blit-core` consumer. Git history keeps the deleted code recoverable.
- Why: owner ruled "B", 2026-08-17, rejecting the shell as a product ("a two-paned completely non-functional piece of garbage"). Its only value was demonstrating the thin-view-over-headless-layer wiring, and that machinery (session/browse/generation tags) survives inside the folded `blit-core`; the eframe scaffolding on top is trivially rebuilt.
- Supersedes: nothing new (fate sealed by D-2026-08-15-1; this settles move-vs-delete).

## D-2026-08-18-1 — cargo IS a distribution channel; the CLI publishes as blit-transfer
- Decision: crates.io becomes a supported install channel: `cargo install blit-transfer` (crate renamed from `blit-cli`; the produced binary stays `blit`, directory stays `crates/blit-cli`) and `cargo install blit-daemon`, with `blit-core` published as their dependency. Names verified free 2026-08-18 (`blit`/`blit-cli` are squatted by unrelated crates, which is why the crate name and command name differ). Source-lane package templates and platform scripts now build `-p blit-transfer`. The publish acts remain owner-gated.
- Why: owner, 2026-08-18: asked for cargo installability "like cargo install topgrade"; on the name, "blit-transfer works."
- Supersedes: D-2026-08-12-4 (cargo is not a user channel) and the pm plan's derived prohibitions (README may advertise `cargo install blit-transfer` once the crates are live and queryable — same only-live-channels rule as every other channel; the plan text is edited in place this session).

## D-2026-08-18-2 — protocol version is the session gate; build identity becomes informational
- Decision: session open refuses on `contract_version` mismatch only ("protocol version is the key" — owner, 2026-08-18). `build_id` stays in the hello, faults, and diagnostics as information, never a veto. Corollary made load-bearing: any wire-shape or wire-behavior change bumps `CONTRACT_VERSION` in the same commit. Additionally, discovered daemons surface their protocol version — mDNS TXT `contract` property, shown by `blit scan` and carried in the endpoint model for future TUIs/GUIs. Execution: `docs/plan/CONTRACT_VERSION_GATE.md` (cv-1..cv-3).
- Why: the same-build rule was protective scaffolding while the wire churned; it now blocks the shipped channels from interoperating (every cargo build carries a unique `unknown.<nonce>` identity, so plain cargo installs refuse ALL peers), and it would block independently-versioned front-ends and third-party embedders (D-2026-08-17-2).
- Supersedes: D-2026-07-05-2 (same-build peers only, refusal at session open) once cv-1 lands; until then the old gate remains the shipped behavior. Fault code `BuildMismatch` keeps its wire tag; message rewords.

## D-2026-08-20-1 — perf history must be useful before the next release
- Decision: the next release tag is BLOCKED until perf data does both jobs ruled "both" by the owner: feed planning (warm-started adaptive dials from recorded history — local runs, remote runs, daemon-served runs, per machine) and report honestly (`blit profile`/`blit diagnostics perf` show every real transfer, route-labeled, per-route aggregates). Plan: `docs/plan/PERF_HISTORY_PLANNING.md` (Draft; open rulings R1–R3 there).
- Why: verified 2026-08-20 that the daemon records nothing, remote runs record nothing anywhere, and nothing plans from the history — the predictor's only consumer is the `blit profile` display; owner: "we need to make the perf data actually useful."
- Supersedes: the report-completeness-only reading of Post-REV4 residue item (2); the tag-sequencing note in the 2026-08-19 handoff (rig runs → ruling → tag) gains this plan as a prerequisite.

## D-2026-08-20-2 — perf-history design rulings delegated; R1–R5 resolved
- Decision: owner delegated the perf-history design calls ("you're designing this. the principles are 'FAST, SIMPLE, RELIABLE file transfer' don't violate that"; on the daemon-history surface: "it doesn't matter to me. whatever."). Resolved under that bar: R1 — retire the gradient-descent predictor in favor of the settled-dial seed store; R2 — fleet/wire exposure of history stays deferred; R3 — ph-6's rig A/B demonstration is the plan's closing acceptance bar; R4b — worker warm-start is an accelerated post-open ramp, wire frozen, CONTRACT_VERSION untouched; R5b — `blit profile`/`blit diagnostics perf` merge daemon-recorded history with origin labels (chosen over the owner-floated `blit-daemon profile` alternative — one truth-telling surface, no new command).
- Why: each pick is the no-new-surface, no-wire-change option; a seed is a hint, not a contract, so it needs no negotiation; SIMPLE constrains the user-facing surface.
- Supersedes: open rulings R1–R5 in docs/plan/PERF_HISTORY_PLANNING.md (resolved in the doc this session).

## D-2026-08-20-3 — remote-shaped local destination warns, not refuses
- Decision: owner picked (b) of (a) refuse / (b) warn-only / (c) leave-it for the `host:port//path` trap (loopback smoke finding, DEVLOG 2026-08-20T21:20Z): a transfer input that falls through endpoint classification to LOCAL but whose first path segment is shaped like a daemon address (`host:port`) emits a stderr warning naming the `host:port://path` root-export form and the `./` escape hatch; the transfer still runs locally. Parsing is unchanged — no local-wins ambiguity change, consistent with the 2026-07-12 bare-name foot-gun ruling (hint, don't reclassify).
- Why: silently materializing a literal `./host:port/` directory and reporting success violates RELIABLE, but a hard refusal would break legitimate local paths (colons are legal in Unix filenames); the warning preserves both.

## D-2026-08-20-4 — ph-6 rig proof accepted; PERF_HISTORY_PLANNING ships; release blocker cleared
- Decision: owner ruled "pass" on the R3 acceptance bar over the clean A/B evidence (`docs/bench/PERF_HISTORY_PLANNING/`): warm == cold within noise both directions, seeds persist/reuse/settle per class (fwd `workers:4`, rev `workers:1`), merged `[daemon]`/`[operator]` reporting verified live, win ≈ 0 on this rig because the dial settles within the first epochs even cold. `docs/plan/PERF_HISTORY_PLANNING.md` → **Shipped**; the D-2026-08-20-1 release-tag block is cleared.
- Why: the plan's demonstrated claims are seed correctness, reuse, and absence of warm-start regression — R4's design rationale predicted the near-zero win when settle time is already small; the owner accepted the honest result over a manufactured speedup fixture.
- Supersedes: the "Awaiting owner pass/fail" state recorded in the plan's ph-6 section and `docs/STATE.md` 2026-08-20; the next-tag block in D-2026-08-20-1 (its reporting/planning requirements are met and proven).

## D-2026-09-28-1 — Source-side drift is skipped, then retried once at end of run (SOURCE_SIDE_CONTAINMENT D1 + D7)
- Decision: owner confirmed (2026-09-28) two rulings on `docs/plan/SOURCE_SIDE_CONTAINMENT.md` (still Draft). **D1 — skip:** a file whose size changed between the scan and the source's read is skipped and reported through the per-file failure machinery, never landed under the manifest's stale size/mtime. **D7 — one automatic retry pass:** owner's words, on a multi-terabyte transfer with a status file rewritten every 300 s: "collect all errors, then offer a retry at the end of the transfer that will rescan and retry." Recorded as: after the main pass, before mirror deletions and the summary, the orchestrator runs exactly one further session over the failed path set (`FileFilter.files_from`), re-scanned fresh, through the same machinery; survivors are reported once with the re-run hint; zero failures → no retry. Automatic and silent apart from a progress phase word — no prompt (unattended runs must not hang) and no CLI option (SIMPLE, D-2026-08-01-1). Plan design D-I, slice ssc-6, criterion A20.
- Why: hours can separate a file's scan from its read on a large transfer, so any file that changes on a schedule would be skipped every time under D1 alone; a single rescan-and-retry lands it with a consistent header unless it changes again within seconds. Landing the first-pass bytes instead would make the next run's compare call a changing file converged. The pass is bounded by the failure count and reuses the existing exact-path filter, so it adds no wire and no surface.
- Supersedes: nothing outright; **amends** D-2026-07-09-1 Q2's "no in-session retry — convergence-on-retry is the reliability model" to "one bounded end-of-run retry pass; convergence-on-re-run beyond it" (annotated in the plan's Non-goals). D2–D6 in the plan remain open.

## D-2026-09-28-2 — Mid-record source failures are retracted, never run-fatal (SOURCE_SIDE_CONTAINMENT D2)
- Decision: owner ruled (2026-09-28) on D2 of `docs/plan/SOURCE_SIDE_CONTAINMENT.md`: **adopt retraction.** Owner's words: "no one error is EVER fatal to the entire run unless it is genuinely impossible for the run to continue." A single-file record that fails after its bytes have started flowing (read error, shrink mid-copy, size mismatch on the post-body re-check) is closed with a failed terminator, the destination discards the partial, the file is recorded as failed and joins the D7 retry set. The same sentence is the standing test for every class the plan keeps session-fatal: transport death, protocol desynchronisation, destination root unavailable, volume unwritable, path-safety breach — cases where the run genuinely cannot continue — and nothing else.
- Why: the plan's design already expresses retraction as the record's own terminator (no heuristic, no padding), so keeping the case fatal would have been a choice to abort a multi-terabyte run for one live file; that is the exact posture D-2026-07-09-1 rejected. Locking the source during copy was considered and rejected the same day: impossible on Linux/macOS (advisory locks only), and on Windows it works by failing the owning application's writes.
- Supersedes: the "keep fatal" alternative in the plan's D2 text (struck); restates D-2026-07-09-1's principle with force as the acceptance test for fatal classes.

## D-2026-09-28-3 — Retry passes get robocopy-style switches: `--retries` (default 1), `--retry-wait` (default 30)
- Decision: owner ruled (2026-09-28) that D7's retry passes carry user-facing switches — "D7 needs a set of CLI options" … "mimic robocopy. /R:n for number of retries, /W:ss for seconds between tries. adapt to fit this cli" — and confirmed the adaptation: `--retries <N>` (short `-R`; number of end-of-run retry passes over the failed set, pass k retrying pass k-1's failures, early stop at a pass with zero failures, `0` disables) **default 1**, and `--retry-wait <SECONDS>` (short `-W`; wait before each retry pass) **default 30**. Both on every transfer verb, shown in help, no prompt in any mode. This is an owner-requested option pair, so it is not a SIMPLE violation under D-2026-08-01-1's rule; that rule otherwise stands.
- Why: robocopy's defaults (1,000,000 retries, 30 s) are per-file retries against flaky shares; blit's retries are end-of-run passes, so the count default is the single automatic pass ruled in D-2026-09-28-1 while the wait keeps robocopy's 30 s so a file caught mid-rewrite has settled before the rescan. `--retries 0` replaces a separate `--no-retry` switch.
- Supersedes: nothing; extends D-2026-09-28-1 (which recorded D7 as flag-less) — the plan's Non-goals and D-I are amended in the same commit.

## D-2026-09-28-4 — Local availability pre-check and apply-time mirror refusal retired (SOURCE_SIDE_CONTAINMENT D3)
- Decision: owner confirmed (2026-09-28, "D3 confirmed") D3 of `docs/plan/SOURCE_SIDE_CONTAINMENT.md`: the local route's `check_availability`/`filter_readable_headers` pre-open of every needed file (`remote/transfer/source.rs:638-681`) and the apply-time "mirror refused: N source entries could not be read during the transfer" abort (`transfer_session/mod.rs:4736-4748`, R46-F2 posture carried from the old engine) are deleted in slice ssc-4; the `TransferSource` trait loses the method. A file that enumerated but cannot be opened at apply time becomes a per-file failure (`files_failed`, exit 2, D7 retry set). The scan-time incomplete-scan refusals at ManifestComplete stay.
- Why: mirror deletion safety rests on enumeration completeness — a file in the manifest is never extraneous at the destination, so its unopenability cannot make a deletion unsafe; the pre-check duplicated containment the packer and sink now provide per file; and D-2026-09-28-2 forbids ending a run for an error the run can survive.
- Supersedes: the R46-F2/otp-11a-F4 "refuse mirror deletions on ANY unreadable entry" posture for apply-time (post-scan) entries; scan-time handling (otp-6b, otp-9b F1) unchanged.

## D-2026-09-29-1 — SOURCE_SIDE_CONTAINMENT is a 1.0 gate (RELEASE_1_0 G3 fix-now)
- Decision: owner ruled "yes" (2026-09-29) on D4 of `docs/plan/SOURCE_SIDE_CONTAINMENT.md`: the plan is listed under `docs/plan/RELEASE_1_0.md` gate G3 as a fix-now item. v1.0.0 does not tag until slices ssc-1..ssc-6 have shipped and CI is green on the exact candidate.
- Why: backing up a live home directory is the everyday workload, and today the first file that changes during the run aborts the whole transfer (the 2026-09-25 field failure); shipping 1.0 with that posture would contradict D-2026-09-28-2.
- Supersedes: nothing; G3's stale "audit-16 open half" fix-now line is corrected in the same commit (closed 2026-08-02).

## D-2026-09-29-2 — No staging files: destination writes stay in place (SOURCE_SIDE_CONTAINMENT D5 rejected)
- Decision: owner ruled (2026-09-29): "no staging files. that was decided last year." The staged temp+rename design the codex review loop pressed across five rounds (r2–r6 of `docs/plan/SOURCE_SIDE_CONTAINMENT.md`) is rejected. Every destination write — streamed single-file records, the local single-file copy, resume patches, shard members — is in place. A retracted record's `abort` removes the partial target so nothing that looks finished is left behind; an RAII guard on the record writer does the same on drop-cancellation; the D7 retry pass re-lands the file. The staging-space bound, admission budget, stage-name, orphan-sweep and concurrent-session stage concerns are moot and struck from the plan.
- Why: owner's standing ruling (D-2026-07-09-1 Q2: in-place, no temp+rename atomicity, convergence-on-retry is the reliability model), restated with force; the exposure a retraction leaves (path absent until retry or re-run) is what today's abort already costs, now reported instead of fatal.
- Supersedes: the plan's D-H staged-record design and its D5 options (rewritten in place); nothing in the decisions log.

## D-2026-09-29-3 — Non-UTF-8 filenames transfer by raw bytes, rsync-style (SOURCE_SIDE_CONTAINMENT D6)
- Decision: owner ruled option (b), "B." (2026-09-29), on D6 of `docs/plan/SOURCE_SIDE_CONTAINMENT.md`, after asking how rsync handles the case ("so blit will only ever work with utf-8 filenames as written?!?"). `FileHeader` gains `optional bytes raw_relative_path = 7` (contract 7), set only when a name is not valid UTF-8; the source opens such files by those bytes, a Linux/macOS destination creates the real name (`OsStr::from_bytes`, through the existing path-safety chokepoint), and a destination that cannot hold the bytes (Windows; EILSEQ/EINVAL filesystems) reports the file per-file at manifest intake and never grants it. ~~The lossy text remains the protocol identity everywhere~~ (superseded by D-2026-11-29-1: an entry's identity is its exact name); duplicate text collapses are reported, not overwritten. Opaque per-entry IDs (the reviewer's proposal, raised every round) are declined. The 0.1.2 "non-UTF-8 source filenames fail to transfer" known limitation is retired outright when ssc-5 ships.
- Why: rsync sends names as raw bytes and fails only what the destination filesystem refuses; blit's UTF-8 wire string made every such file untransferable on every route. Carrying the bytes alongside reaches rsync's boundary (Windows cannot store arbitrary bytes for rsync either) with one optional field and two branches, where IDs would have changed every frame.
- Supersedes: the plan's `name_lossy` flag-only design (D-F rewritten); the 0.1.2 CHANGELOG known-limitation text at the ssc-5 release.

## D-2026-09-29-4 — SOURCE_SIDE_CONTAINMENT flipped Draft → Active
- Decision: `docs/plan/SOURCE_SIDE_CONTAINMENT.md` is **Active** (owner: "active", 2026-09-29). Slices ssc-1..ssc-6 execute in the order ssc-1 → ssc-2 → ssc-3 → ssc-4 → ssc-6 → ssc-5, each on its own go, with the full gate, a DEVLOG entry, and CI green on all three OSes before the next; landed slices get the standing codex `codereview` (D-2026-07-31-3). The plan is a RELEASE_1_0 G3 fix-now item (D-2026-09-29-1).
- Why: every open ruling is closed (D1 skip, D2 retraction, D3 pre-check retired, D4 1.0 gate, D5 no staging, D6 raw name bytes, D7 retry passes with `--retries`/`--retry-wait`) and the codex openreview loop reached consensus at r6 with every remaining material change resolved by an owner ruling; the flip is the approval the plan procedure requires.
- Supersedes: nothing (the plan's "pending" decision-ref placeholder now points here).

## D-2026-10-04-1 — PermissionDenied at scan is per file, like every other open error (SOURCE_SIDE_CONTAINMENT D8)
- Decision: owner ruled option (b), "consistency" (2026-10-04), on D8 of `docs/plan/SOURCE_SIDE_CONTAINMENT.md`: a file that enumerates but whose scan-time open is refused with PermissionDenied follows win-2 — it is listed, fails per file at payload time, is retried, and under mirror its counterpart is kept while the mirror's other deletions run. It no longer marks the scan incomplete. NotFound at scan (vanished between walk and open) stays an unreadable entry.
- Why: win-2 already made every other open error per file; one access-denied file blocking a whole mirror's deletions is the run-fatal posture D-2026-07-09-1 rejects, and the file enumerated, so under D-2026-09-28-4 its counterpart is never extraneous.
- Supersedes: the D8 OPEN entry in the plan's Open questions (rewritten as RULED); the R46-F2 scan-incomplete treatment for PermissionDenied at scan only.

## D-2026-10-04-2 — pm-5 (Homebrew core) held until everything works
- Decision: owner (2026-10-04): pm-5 does not start "until everything is working 100%." Its mechanical block (a tag carrying pm-1) cleared with v0.1.3; the hold is now the owner's, not a technical one.
- Why: a homebrew-core submission is outward-facing and slow to retract; it waits for a release the owner judges fully working.
- Supersedes: nothing (amends the plan's pm-5 entry and STATE's Blocked line).

## D-2026-10-07-1 — SOURCE_SIDE_CONTAINMENT flipped Active → Shipped
- Decision: owner declared `docs/plan/SOURCE_SIDE_CONTAINMENT.md` **Shipped** ("mark shipped", 2026-10-07). All six slices ssc-1..ssc-6 landed 2026-09-30; the Windows fixes win-1..5 and D8 (D-2026-10-04-1, `85e82f84`) landed after them; cr-win-1 was reworked on the owner's ruling (`0528e78c`, `4a06aec5`), and its codex review and re-reviews' findings cr-rework-1..3 were fixed (`75462ba9`, `a60368b1`, `7c607672`) and closed by owner ruling; CI fully green on the three OSes at `189ae11b` (run 37570469240).
- Why: the plan's goal — a file the SOURCE cannot deliver is skipped or retracted and reported, never run-fatal (D-2026-09-28-2) — is delivered on every route with CI green, and no review row stays open.
- Supersedes: D-2026-09-29-4's Active status (the plan header now reads Shipped); the RELEASE_1_0 G3 "fix now" entry for this plan is met (G3's own checkbox stays the owner's).

## D-2026-10-07-2 — Retry flag names stay as they are
- Decision: owner (2026-10-07): "keep both as-is". `--retries`/`-R` and `--retry-wait`/`-W` (end-of-run per-file retry passes, D-2026-09-28-3) stay beside the older `--retry`/`--wait` (re-run the whole transfer after a transient failure); their help texts keep pointing at each other.
- Why: the new pair follows the owner's robocopy ruling, and the old pair already shipped.
- Supersedes: the open owner note on the naming (SOURCE_SIDE_CONTAINMENT ssc-6 notes; STATE).

## D-2026-10-07-3 — Ship nothing until the open work is done
- Decision: owner (2026-10-07): "ship nothing until this is done" — no release, tag or publish (crates.io included, so 0.1.3 is not published there) until the open decisions and defects recorded in `docs/STATE.md` on 2026-10-07 are resolved. Owner's estimate: single-digit users.
- Why: the next release carries contract 7 and the new retry/containment behavior; it should ship once, complete.
- Supersedes: STATE's "OPEN, owner-only" crates.io publish of 0.1.3 (dropped, not pending).

## D-2026-10-07-4 — Reviews use external models only; formal openreview dispatches Codex
- Decision: owner (2026-10-07), stopping a formal plan review dispatched to Claude Opus 4.8 by a Claude-authored session: "you're running the review with your own family. no. reviews ONLY with external models. use codex." A review is never run by the model family that wrote the change — a Claude-authored change is never reviewed by Claude. Every formal `openreview` dispatches Codex (the frontier pair recorded in the machine-local harness cache, at its highest effort); the existing rule that Codex is not independent when Codex authored the change still holds, and such a change needs another external reviewer named by the owner.
- Why: an author's own model family is not an independent reviewer; the point of the review is a second mind.
- Supersedes: D-2026-07-23-2's selection of Claude Opus 4.8/max for formal `openreview` and the Claude-specific dispatch details in `.agents/repo-guidance.md` (rewritten); `docs/agent/PROTOCOL.md` plan step 5 and slice step; `docs/STATE.md`'s Process line.

## D-2026-10-07-5 — JOB_LOGS flipped Draft → Active
- Decision: owner "go" (2026-10-07) on "mark the plan Active now, so I can start slice jl-1a". `docs/plan/JOB_LOGS.md` is **Active**: owner rulings R1–R17, the codex openreview r1's four material changes adopted (R17) and its findings F1–F4 folded in. Slices jl-1a → jl-1b → jl-1c → jl-2 → jl-3 → jl-4, smallest first; each lands with the full gate, a DEVLOG entry and its own push/CI on the owner's go; reviews of the code are external (Codex, D-2026-10-07-4) on the owner's approval per dispatch. Nothing ships until the open work is done (D-2026-10-07-3).
- Why: the plan is complete and reviewed; the owner chose to start building rather than re-review the plan.
- Supersedes: nothing (the plan's "pending" decision ref now points here).

## D-2026-10-14-1 — 1.0 readiness: the G3 fixes, the plan-status sweep and the JOB_LOGS acceptance go on the agent's recommendations
- Decision: owner, 2026-10-14 — `/goal do everything necessary to get this ready for 1.0`, "Fix now" on audit-19, then "stop stopping to ask me questions". The agent therefore acts on the recommendations already recorded in RELEASE_1_0's readiness table instead of asking per item: audit-19 is fixed (ruled directly); the detached job's recents reason is fixed (recommended); the plan-status sweep is applied as proposed (ONE_TRANSFER_PATH, OTP7_RESUME, OTP11_LOCAL_SESSION, UNIFIED_TRANSFER_ENGINE_REV4, CLI_LIVE_PROGRESS, LOCAL_SMALL_FILE_PATH → Shipped; OTP12_ACCEPTANCE_RUN → Historical; SMALL_FILE_CEILING and PACKAGE_MANAGER_DISTRIBUTION stay Active); the JOB_LOGS acceptance boxes are ticked against the plan's evidence table.
- Why: the owner wants the release readied without per-item rulings; each item was recommended in the plan before the ruling, and none of them publishes anything.
- Unchanged by this ruling: the push (Earned Practices: list refs, then the owner's go), each Codex dispatch (D-2026-07-23-7), the tag `v1.0.0`, the GitHub release and the crates.io publishes (G6) keep their standing gates.
- Supersedes: the "Owner design gates" wording of RELEASE_1_0 G3 for audit-19 and the recents reason (both now fix-now), and the per-plan "owner declares Shipped" step for the seven plans named.

## D-2026-10-19-1 — Finish 1.0 without further review dispatches
- Decision: owner directed the agent to finish the release work and said "FUCK THE REVIEWS." Do not dispatch g3fix7-r1 or another review for this 1.0 candidate; carry fix round 7 as unreviewed and proceed through the remaining verification and release gates.
- Why: no eligible independent model is available for the mixed Claude/Codex fix range, and the owner wants progress toward the release rather than another review loop or wait.
- Supersedes: the g3fix7-r1 dispatch step in `docs/plan/RELEASE_1_0.md` and `docs/STATE.md`; the prior refusal of a one-time review waiver is superseded by this explicit direction to skip reviews. D-2026-10-07-4 and D-2026-07-23-7 continue to govern any future review dispatch.

## D-2026-10-19-2 — Every known imperfection blocks the 1.0 release
- Decision: owner ruled "no release until perfect. everything imperfect is a release blocker." The four observations O1–O4 in `docs/reviews/1.0.0-claude-manual-result.md` now block v1.0.0; do not tag or publish while any remains unresolved. Re-audit the existing "Known limitations shipped open" list and other identified release limitations under the same rule before seeking the tag go.
- Why: the owner rejected the distinction between "no release-blocking defect" and actionable imperfections. FAST, safety and verification gaps must be addressed before release, not merely recorded.
- Supersedes: `docs/plan/RELEASE_1_0.md`'s allowance to ship known limitations open and `docs/STATE.md`'s next action of tagging after CI. D-2026-10-19-1's instruction not to dispatch more reviews still stands.

## D-2026-10-20-1 — Activate AUDIT_2026_10_20 after two owner-directed Claude plan reviews
- Decision: owner directed two rounds of external plan review with Claude (`"review the plan with claude"`, `"don't specify a model. use the default"`, `"B"`) on the Gemini-authored `docs/plan/AUDIT_2026_10_20.md`, then selected `"a"` to flip `docs/plan/AUDIT_2026_10_20.md` from `Draft` to `Active` and execute slices `af-1..af-5` one commit per slice with mutation-proven regression tests.
- Why: the plan was authored by Antigravity (Gemini), so Claude (`claude-opus-5[1m]`) is an independent external model family under D-2026-10-07-4; all findings from `plan-audit-2026-10-20-r1..r2` were adopted in Draft r3 (`f6b63271`), and the owner chose to activate and execute rather than run a third plan review round.
- Supersedes: the pending decision reference in `docs/plan/AUDIT_2026_10_20.md`; clarifies that D-2026-10-07-4 permits owner-directed Claude review when the authoring agent is Gemini rather than Claude.

## D-2026-10-24-1 — Bench scripts take the Mac endpoint as a parameter, not the retired q
- Decision: owner ruled "Make it a parameter" (2026-10-24) on the bench scripts that hard-code the retired host `q`: no hard-coded host; the Mac endpoint comes from an env var or argument, and the script fails clearly when it is unset, with no fallback host. Applied: `scripts/bench_otp12pf_mac.sh`'s `Q_SSH=michael@q` literal becomes a required `Q_SSH` env var (user@host, `${Q_SSH:?…}`, exit 1 naming it), removed from the harness's refuse-if-set list. Its registered NIC/IP/MAC topology pins stay literals, so `topology_gate()` still proves the fabric and refuses any Mac but q until the pre-registration is amended. `scripts/bench_otp12pf_rigw.sh` and `scripts/bench_ldt4_rigw.sh` run ON the Mac and never reach it by an endpoint, so they get no parameter; their q identity gates, and the ldt-4 analyzer's q test data, are unchanged.
- Why: q is retired (owner: "q is gone, so anything that references it is out of date"); a default pointing at a dead host is a trap, and repointing it at another Mac is a bench-venue choice the owner has not made. Bench scripts ship in no release artifact, so this needs no plan; the ruling is the approval.
- Supersedes: the "registered, not overridable" status of `Q_SSH` in `bench_otp12pf_mac.sh` (the NIC/IP/MAC pins keep it); nothing in this log.

## D-2026-11-20-1 — EXCLUDE_CASE_MATCHING flipped Draft → Active
- Decision: owner "yes" (2026-11-20) activates `docs/plan/EXCLUDE_CASE_MATCHING.md`. Patterns match exactly as typed by default (`--match-case`); `--ignore-case` ignores case by Unicode simple case folding for every pattern in the run and never for the `--files-from` list; the matching line prints in the `mirror`/`move` prompt, and as a note on `copy`, only when patterns are given and no mode is typed; `--exclude-from`/`--include-from` pattern files are read by the `--files-from` line rule, saved by their patterns, and refuse rsync rule lines; `?` and classes count bytes and a class holding a non-ASCII character is refused; `check` takes the same options; the three 2026-10-19 APFS cases are expected behavior, documented and not fixed. Regular expressions get a plan of their own.
- Why: the owner rejected every disk-dependent or table-driven mechanism on 2026-10-21 as violating SIMPLE and RELIABLE, and each ruling on 2026-11-20 followed a measurement of rsync, robocopy, git, GNU tar or blit itself recorded in the plan — rsync's pattern-file rule and `copy` with a missed exclude were both measured destroying the file the user meant to keep.
- Supersedes: `docs/plan/MIRROR_GLOB_DEST_ONLY.md` (the loser; its prior-art measurements stand); the first "Known limitations shipped open" bullet of `docs/RELEASE_NOTES_1_0.md` and the G3b pure-glob deletion item, once the plan ships.

## D-2026-11-20-2 — Utility verbs behave like the local commands and run on the daemon; UTILITY_VERBS_LOCAL_PARITY Active
- Decision: owner (2026-11-20): the utility verbs exist "to avoid the speed issues with running checks over nfs/smb" and "need to behave like the local versions, just run directly from the daemon"; "activate" on `docs/plan/UTILITY_VERBS_LOCAL_PARITY.md`. `rm`, `find`, `du`, `df` and `ls` take the short option list of their GNU namesakes (reference locale `C.UTF-8`), refuse everything else by name, and do the work inside the daemon rather than by calling native commands; old spellings are refused with the replacement named (owner "a"); all six slices land before the 1.0 tag (owner "b"); comparing a local tree with a daemon's tree becomes a plan of its own built on remote `--dry-run`, which also decides what `check` is for (owner "a"). Whether `rm` asks before deleting (the plan's Q1) was settled the same day: D-2026-11-20-3.
- Why: no earlier plan recorded either the purpose or the rule, so the verbs were built to a blit-specific matrix; a loopback run on 2026-11-20 found `df` reporting another disk's numbers and `du --max-depth` counting from the module root, and D-2026-10-19-2 blocks 1.0 on every known imperfection.
- Supersedes: the command matrix and UX principles of `docs/plan/BLIT_UTILS_PLAN.md` as the design intent for those five verbs (annotated there).

## D-2026-11-20-3 — `rm` keeps blit's deletion prompt; `-y` and `-f` skip it
- Decision: owner "a" (2026-11-20): `blit rm` asks before deleting, as `mirror` and `move` do; `-y` skips the question as today, and so does `-f`, which means "never ask" in the local command — so `blit rm -rf` behaves as `rm -rf` does and a bare `blit rm -r` asks. The drafting agent reads the same rule onto `find … -delete` (asks unless `-y`); the owner's ruling named `rm` only, and ruled the `find` half the same day (D-2026-11-20-4).
- Why: the owner, on the draft that removed the prompt to match the local command: "mirror has a prompt, so why wouldn't rm?" — blit's own rule is that a command that deletes asks unless told not to, and the draft had set it aside for `rm` alone.
- Supersedes: the removal of the prompt in `docs/plan/UTILITY_VERBS_LOCAL_PARITY.md` as first drafted (rewritten there), and the "still open" clause of D-2026-11-20-2.

## D-2026-11-20-4 — Codex plan review of the utility verbs adopted in full
- Decision: owner "adopt all recommended" (2026-11-20) on `plan-utility-verbs-2026-11-20-r1` (Codex openreview, acceptable_with_changes; `REVIEW.md`). All six material changes are adopted, with these choices: every utility request is gated on the same build in both directions (new request names carrying the contract version; `move`'s source removal asks for recursion explicitly and reads per-path results); a deletion question that can read NO answer exits 1, for `rm`, `find … -delete`, `mirror` and `move` alike, while answering no still exits 0; `find … -delete` asks unless `-y`; `find`'s `?` and classes copy GNU find exactly (a name matches read as characters or as bytes); `find -iname` copies GNU find (lowercase by character, so the final sigma is not paired), not the transfer filters' fold; `-delete` must be the last word of the expression; `df` answers for the path it is given, below the module too; the walks report unreadable entries and exit 1, never follow symbolic links, carry names that are not valid text exactly, and go on past a failed delete; `ls`, `df` and `du` get the wire they need; and `--ignore-case` in the transfer filters widens the pattern and leaves names untouched, so `?` counts the same bytes in both modes.
- Why: the orchestrator checked each change against the code and the GNU commands and found it right — the utility requests skip the contract check that transfers get, so an older daemon would delete a directory a newer client never asked it to; the walker `find` uses drops errors in silence; `df` drops the path after the module; three of the plan's `find` expectations contradicted what GNU find does on the same files; folding names before matching changed what `?` counted.
- Supersedes: the affected text of `docs/plan/UTILITY_VERBS_LOCAL_PARITY.md` and Design §Matching of `docs/plan/EXCLUDE_CASE_MATCHING.md` (both rewritten); the "drafting agent reads" clause of D-2026-11-20-3; the exit status 0 that `mirror` and `move` give today when their question goes unanswered.

## D-2026-11-23-1 — A resume's fresh partial is made in place: no staging (D-2026-09-29-2 upheld)
- Decision: owner chose "Back to in-place" (2026-11-23), asked after `combined-r31` (Codex openreview) said the resume's staging needs "an explicit, acquisition-only exception to the repository's no-staging decision". Where a `--resume` may not reuse what stands at the destination — wider than its source, another user's, unreadable, or with a second name — what stands there is removed (only while it is still what was looked at), and the fresh private (600) partial is made at the empty name by a creation that fails if the name is taken; if anything has come to the name, the file fails and it is left as it is. A partial made and then failed is removed (only while it is still the one made). Nothing is staged in the destination's directory, nothing is renamed or swapped into place, and nothing waits on the filesystem having an exchange. The name stands empty from the removal until the copy writes it; something that comes to the name between the look and the removal is removed with it — both accepted.
- Why: the owner's ruling stands — D-2026-09-29-2 ("no staging files. that was decided last year"), D-2026-07-09-1 Q2 (in place; convergence on retry is the reliability model). The agent had staged the fresh partial beside the destination and renamed or swapped it in since cr-ecm21-3 (2026-11-22) without weighing that ruling, across nine review rounds; the staging's own faults (cr-ecm30-2, -3, -4) and the refusal it forced where there is no exchange (macOS; Linux's NFS and SMB clients) go with it.
- Supersedes: the staged design of the resume's fresh partial (cr-ecm21-3 and the fixes built on it: cr-ecm22-1, cr-ecm25-2, cr-ecm26-1, cr-ecm27-1, cr-ecm28-2, cr-ecm28-3, cr-ecm29-1, cr-ecm29-2's refusal where there is no exchange, cr-ecm29-5, cr-ecm29-6, cr-ecm29-7); `CHANGELOG.md`'s sentence on a filesystem that cannot swap two entries; nothing in this log (D-2026-09-29-2 is upheld).

## D-2026-11-23-2 — A retry pass converges: a conflict a resume detected is retried like any failure
- Decision: owner chose "Retry converges" (2026-11-23), asked after `combined-r31` (Codex openreview) asked that a conflict a `--resume` pass detects — something come to stand at the name while it was being had, left as it is and the file failed — be kept failed across the same command's automatic retries. It is not: a retry pass re-sends that path like any failed one and copies over whatever stands there by then, as any later run would. cr-ecm30-1's part C is declined; its parts A and B (`125231cb`) stand.
- Why: D-2026-07-09-1 — "convergence-on-retry is the reliability model"; keeping such conflicts failed needed a new per-path set from the destination (a wire field and a contract bump, job records, run logs) for a case a re-run treats the same way.
- Supersedes: nothing (D-2026-07-09-1 is upheld); the cr-ecm30-1 recommendation's retry half.

## D-2026-11-24-1 — No decision is read from prose: what the pipeline knows travels as a field
- Decision: owner rule (2026-11-24), asked after `combined-r34` found that whether a failure left this run's incomplete copy in place is decided by searching the failure's message for a sentence: "Display Name is never a unique identifier, everything is mapped to a GUID or SID in real software, so no, searching for a prose error message when you control the entire pipeline is not acceptable. ever. rule." Wherever blit decides something it knows — a failure left this run's copy in place, a failure was already retried, a name was taken, anything of the kind — the fact is carried as a structured field from where it is made to every place that uses it (the summary, the wire, the job log, the job record, a retry), and is never written into a message and searched for there. Messages are for people; they may say the same thing, but nothing reads them back. Likewise a display string is never an identity: things are named by what identifies them.
- Why: a message's words are not an identifier — a path, or any other text carried in the message, can contain the very words searched for, and the decision then goes wrong (an untouched destination counted as left in place); and blit controls every end of its pipeline, so there is no message it must parse.
- Supersedes: the classification of left-in-place by `INCOMPLETE_LEFT_IN_PLACE`'s words (cr-win-1, cr-ecm13-4: the summary, the job record, `blit jobs retry`), and of a retried failure by `RETRIED_SUFFIX`'s; both to be replaced by fields. Nothing in this log.

## D-2026-11-26-1 — Empty directories are carried before 1.0
- Decision: transfers carry empty directories, and a `mirror` keeps an empty destination directory the source also has, before 1.0 (owner, 2026-11-26, asked STATE's open question directly: "Change before 1.0"). A plan is owed; no code until it is Active.
- Why: measured 2026-11-20 — no transfer carries an empty directory, and `mirror` removes one both sides have; rsync `-a --delete` and robocopy `/MIR` keep it. A copy that silently leaves entries out is the fault the owner named again on 2026-11-26 ("skip files while reporting success").
- Supersedes: `check --help`'s "Transfers don't preserve them today" as the product's intent (the text stays true until the plan lands). Nothing in this log.

## D-2026-11-27-1 — The stall limit counts only while bytes are owed
- Decision: a data-plane receiver counts idle time toward the 30 s stall limit only while the destination is waiting for something it has asked for and not yet received in full, or a record is in flight. A connection on which nothing is owed waits without a limit; a dead peer is still told by the control stream closing. No change on the wire (owner, 2026-11-27, of three options put with the measurements: "Only when bytes are owed").
- Why: the limit measured bytes on a socket, not whether any were due — a `--checksum` transfer through a daemon failed once hashing kept the data plane idle past 30 s, with nothing wrong and nothing to send (`checksum-idle-stall`: macOS CI run 45957225651; on Linux 24 identical files of 16 GiB, exit 1 after 184 s, `Broken pipe` on the terminator).
- Supersedes: the reading of "no-bytes-for-30s" (the audit's owner decision, `remote/transfer/stall_guard.rs`) as any 30 s without bytes on a data-plane socket. The limit itself, and its meaning for a transfer that is owed bytes, stand. Nothing in this log.

## D-2026-11-27-2 — A list is compiled into a job; the transfer engine reads no list
- Decision: a list of files is turned into a job by a compile step — it reads the list, resolves every line on the machine that holds the source, says what each line became and which were skipped, and saves the exact entries as a job with its ID and run command — and the job is run as any saved job. The compiled list holds entries, not lines or comments; comments live in the user's own list and on the job. Plan: `docs/plan/LIST_JOBS.md` (Draft). Rulings of the same day, recorded there verbatim: `#` starts a comment and every other line is literal, spaces included; a folder is the folder and everything in it; a line that cannot be acted on is skipped with a log line and makes the exit status 2, for `copy` and `mirror` alike; `mirror` takes folders only; the help and the manual say so, the manual brought up to date; and a sweep for consistency follows.
- Why: owner, 2026-11-27 — "we cannot possibly account for every scenario here"; "simple and reliable mean follow the easy, obvious, CONSISTENT rules"; "the list saved in the job should essentially be compiled code for blit". Seven Codex reviews of the earlier draft each found more cases of one cost: reading a list inside the transfer, on every route.
- Supersedes: `docs/plan/FILES_FROM_LISTS.md` (Draft, never Active) — loser; `docs/plan/LIST_JOBS.md` — winner. And, for the list, the line rule of `EXCLUDE_CASE_MATCHING.md` Q5 "a" (both ends of a line stripped): a list's lines are literal. The pattern files' own rule stands until the consistency sweep looks at it.

## D-2026-11-27-3 — How a list becomes a job: the owner's rulings, and the plan's activation
- Decision: (1) no separate command — a transfer command given `--files-from` resolves the list and saves a job, and runs it only with `--now`; the job is saved either way. (2) Its name is `--save NAME`, or the verb and the local time (`copy_2026-11-27_15-22-08`). (3) A job has notes — the user's own description — given with `--note` where a job is saved and with `blit jobs note NAME "text"` afterwards, shown by `blit jobs list`, kept in the export. (4) With `--now`, a list with skipped lines asks first, unless `-y`: "23 files did not match. Show list (l), Abort (A), or Continue (y)."; continuing runs what resolved. (5) A full path means the same on every system: inside the source it names that entry, outside it is skipped. (6) A list is plain text — UTF-8, or UTF-16/UTF-8 with a byte-order mark; anything else is refused whole; no NUL-separated form. (7) A job saved with a list by an earlier blit is refused when run. (8) The user is always told whether the job was only saved or also run, its name, how to run it and how to list saved jobs. **Activation**: `docs/plan/LIST_JOBS.md` is made Active and built when its Codex review reaches consensus, without a further word from the owner ("Activate and build").
- Why: owner, 2026-11-27 — "jobs save should do that, no need for a separate compile within jobs"; "it needs to do the resolution and save the job, but not run it until the user runs it with the job ID or specifies --now or similar"; "the SIMPLE and RELIABLE parts need to guide how the user is informed and walked through the process"; "generated ID, but make it simple, like \"<verb>_yyyy-MM-dd_HH:mm:ss\" or similar"; "I meant comments as a job description or notes made by the user, not code comments"; "verify unless -y is specified like with destructive ops. summarize the failures."
- Supersedes: `LIST_JOBS.md`'s pending decisions P1–P7 as drafted at `a4df1fa4`. Nothing else in this log.

## D-2026-11-27-4 — Transfer rules: times that differ are copied; one file is never written under two names; links are carried
- Decision: (1) A destination file of the source's size is up to date only when its time is the source's too; older or newer, it is copied (rsync's and robocopy's default). (2) Two source names that are one file at the destination: the first is written, the second is a reported failure, nothing overwritten, exit 2 — for every transfer. (3) Links are carried as links, never followed, with the empty directories of D-2026-11-26-1; a destination that cannot make one reports it, exit 2. (4) A destination name that is a hard link to another file, or a link inside the destination, is written through, and the manual says so. (5) `--resume` must never be slower than starting over. (6) `move --help` hides the options `move` always refuses; the refusals stay. (7) Under `--ignore-existing` a failed write removes the partial file it made (cr-ecm13-1's rule, taken in review, is confirmed). Plans: `docs/plan/TRANSFER_RULINGS.md` (1, 2, 4–7), `docs/plan/TREE_FIDELITY.md` (3).
- Why: owner, 2026-11-27, each asked with what was measured — the source is the truth ("Copy when times differ"); `A` and `a` to a disk that ignores case reported two copied and left one, exit 0 ("Fail the second, exit 2"); "Carry them as links"; "Keep, document it" (D-2026-11-23-1's in-place writes stand); on resume, "it shouldn't be slower than starting over" — measured the same day: through a daemon it is not, and a local copy that could be a clone is (1.3 s against 0.04 s for 4 GiB); "Hide them"; "Keep it".
- Supersedes: the default comparison's "skip if target is newer (safe default)" (`crates/blit-core/src/manifest.rs`) as the product's intent; the text of the code stands until the plan lands. D-2026-11-26-1 is extended to links, not replaced.

## D-2026-11-27-5 — The utility verbs and the case line: four rulings
- Decision: (1) `blit rm` and `blit find -delete` on a daemon treat links exactly as the local `rm` and `find` do — a link in the middle of a path is followed by both, and `rm -r link/` empties the directory the link points to, as GNU's does. (2) The line blit prints about capital letters in patterns is one fixed sentence, always — `matches exactly as typed; capital letters matter (--ignore-case ignores them)` — with no example; the code that composed one, and its guards, are removed. (3) A Windows daemon gives GNU's words for a failure's reason (`No such file or directory`), as every other system's daemon does. (4) `blit du` counts the disk space a file uses on every system, Windows included. **The working agent's reading of (1), an assumption for the owner to overrule**: "as local" holds inside a module — a link that leads out of the module is still refused, because the module is the whole of what a client may reach, and once links are carried (D-2026-11-27-4) a client could otherwise delete anything the daemon's user can.
- Why: owner, 2026-11-27 — "Exactly as local rm/find" (the plan's own rule: the verbs "need to behave like the local versions"); "Fixed sentence only" — the example had drawn new findings in thirty review rounds; "GNU's everywhere"; "Disk space used everywhere" — one tool, one meaning.
- As built (`case-line-plain`, 2026-11-27): the sentence is `patterns match exactly as typed; capital letters matter (--ignore-case ignores them)` — the words chosen, given the subject they had when a quoted pattern stood before them. The working agent's wording; the owner's to change.
- Supersedes: `EXCLUDE_CASE_MATCHING.md`'s design of the line (its example, AC-3's `would also match cache, CACHE`) — loser; the plain rule alone — winner. `UTILITY_VERBS_LOCAL_PARITY.md`'s deliberate differences from `rm` (cr-uv1-2: nothing removed through a link named with `/`; cr-uv4-3: `find -delete` refusing a path through a link), and a Windows daemon's own words (`os_reason`) and lengths (`du`).

## D-2026-11-27-6 — Who does what, and what is built without a further word
- Decision: Opus 5.5 agents write the large coding jobs; Fable drafts the plans and checks the agents' code (the owner's explicit request for that check; AGENTS.md's self-review rule is met by it, and Codex remains the independent reviewer); the Codex openreview process is kept for plans and for code. The changes ruled in D-2026-11-27-3, -4 and -5 go plan → Codex → build with no further word from the owner. The consistency sweep the owner asked for (2026-11-27: "any place where something works differently from all the other things like it gets a plan to fix") is made after the list work; what it finds that the owner has not ruled on comes to the owner as one batch before any of it is built. The fixes since `34c77a48` that have no Codex verdict (combined-r45 was cut off by the reviewer's own filter) are reviewed in two smaller dispatches — the job-log and retry fixes, and the path and alias fixes; if the second is cut off again it is recorded and not retried. The older drafts (`REGEX_PATTERNS.md`, `REMOTE_DRY_RUN.md`) are not dropped: each is owed a review and a place in the queue, and its real product questions go to the owner in plain words.
- Why: owner goal, 2026-11-27 — "use opus 5.5 agents for large coding jobs, fable for plans and code checking. maintain codex review process. ask any remaining questions now, then proceed until work is complete or blocked."; "Plan, Codex, build"; "Split into two reviews"; and, asked what to do with the two older drafts: "again, I don't read plans. plans are for agents. I don't know what these are specifically. I don't recall dropping any work, so no plans should be dropped. they need review and scheduling."
- Supersedes: nothing in this log; D-2026-07-23-7 (each paid review dispatch needs the owner's approval) is met for these dispatches by the goal's own words.

## D-2026-11-27-7 — When a plan under review has its consensus (the working agent's rule, for the owner to overrule)
- Decision: a plan reviewed by Codex has its consensus when two rounds running have upheld its approach and its slices, and every change either round required has been made or answered in the plan's review history — that is, when the reviewer's `acceptable_with_changes` adds cases and alters no design. For the plans the owner has said to build without a further word (D-2026-11-27-3, -6) the plan is then made Active. Each slice's code is still reviewed as it lands, and what a slice's review finds is fixed there. A measured fault does not wait for any plan: it is admitted as a finding and fixed under the review loop — so the hazard `LIST_JOBS.md` names as its first slice is built now, as `mirror-list-deletes-unlisted`.
- Why: the owner's words were "review the plan with codex until consensus" and "Activate and build". Fifteen rounds across the list plans and their two companions (2026-11-27) each upheld the approach and each added five or six further cases; none returned `best_approach`, and none is likely to — the owner named the pattern the same day ("we cannot possibly account for every scenario here"). Without a rule for stopping, no plan is built and the measured hazards stay open. This rule is the working agent's reading of the owner's instruction, recorded so it can be overruled.
- Supersedes: nothing in this log.

## D-2026-11-27-8 — LIST_JOBS, TRANSFER_RULINGS and TREE_FIDELITY are Active
- Decision: `docs/plan/LIST_JOBS.md`, `docs/plan/TRANSFER_RULINGS.md` and `docs/plan/TREE_FIDELITY.md` are made Active on 2026-11-27. Build order, as their reviews left it: the open findings; `mirror-list-deletes-unlisted` (LIST_JOBS's first slice, already in hand); TRANSFER_RULINGS T1 and T4, then T2 (one run's claims); `manifest-key-display-text`; the rooted read and the held parent (TREE_FIDELITY slice 2); TREE_FIDELITY's directories, what is not carried, links; LIST_JOBS's `copy` with a list (local, then remote), `mirror` with a list, notes; TRANSFER_RULINGS T3; the words. Each slice's code is reviewed as it lands.
- Why: the owner said to build each at its review's consensus (D-2026-11-27-3: "Activate and build"; D-2026-11-27-6: "Plan, Codex, build"). By D-2026-11-27-7 each has it: `list-jobs-plan-r4` and `-r5`, `transfer-rulings-plan-r3` and `-r4`, `tree-fidelity-plan-r2` and `-r3` each upheld the approach and the slices and added cases, and every change required is made or answered in the plan's review history.
- Supersedes: their `Draft` status. Nothing else in this log.

## D-2026-11-29-1 — An entry's identity is its exact name everywhere (D-2026-09-29-3's lossy-text identity superseded)
- Decision: from manifest to outcome — intake, needs, grants, requests, records on both carriers, failures, summaries, the log, a retry — an entry is known by its exact name: its text and, where its name is not valid UTF-8, its bytes. Two names that show as one text are two entries. Landed as the finding `manifest-key-display-text`, contract 38 and spec 18. Recorded by the working agent as the application of an owner rule, for the owner to overrule.
- Why: the owner's rule of 2026-11-24 (D-2026-11-24-1) — a display string is never an identity. D-2026-09-29-3 carried a name's bytes beside its text and kept "the lossy text" as "the protocol identity everywhere", reporting a second name of one text as a duplicate; measured 2026-11-27, that delivered one of two such files and failed the other, exit 2. The bytes were already on the wire; the keys did not use them.
- Supersedes: in D-2026-09-29-3, the sentence that the lossy text remains the protocol identity (struck there), and with it "duplicate text collapses are reported, not overwritten" — two names of one text are no longer a collapse; one EXACT name named twice is still refused. The rest of D-2026-09-29-3 stands (names travel as bytes; a destination that cannot store them reports each file).
