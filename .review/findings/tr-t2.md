# tr-t2: one destination file is never accounted to two source names (TRANSFER_RULINGS slice T2)

**Severity**: HIGH
**Status**: Landed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T2 (a run)`)
**Reviewer**: none — a slice of `docs/plan/TRANSFER_RULINGS.md` (Active, D-2026-11-27-8; the owner's ruling D-2026-11-27-4: "Fail the second, exit 2"); written by an Opus 5.5 agent in a checkout of its own, re-created on thirty later commits by a second, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Two source names that are one file at the destination — `A` and `a` on a filesystem that folds case; two destination names that are hard links to one file — were each written in turn: the second wrote over the first, both were counted as delivered, and the run ended well with one file holding the bytes of whichever came last. The owner's ruling (D-2026-11-27-4): "Fail the second, exit 2".

## What
- **The claim** (`blit_core::claims`). Each destination file a run vouches for is claimed by what the file IS — its device and file number — under the exact source name it is vouched for: when it is accepted as up to date, when `--ignore-existing` passes it over, when its attributes are mended, and when it is opened to be written — there before it is cut short, before any attribute is changed, before any cleanup. One step, so of two writers at once exactly one holds it. Where a write replaces what stood at a name with a new file (`--resume`), both are claimed. An entry the comparison refuses, or cannot compare, is not claimed.
- **The clash.** A second name that meets a claimed file is not written and not counted: it fails in a kind of its own that carries both names exactly — text, and bytes where a name is not text (`SameFile`; on the wire `FileFailure.same_file`, `same_file_as`, `same_file_as_raw`, and `FileClash` lists in both summaries) — reported as `not copied: <name> is the same file as <other> at the destination`, exit 2. A clash never triggers cleanup. Every clash is carried, past the sixty-four a report samples, in bounded messages (384 KiB (lowered from 512 KiB by `tr-t2e`, each entry counted at its exact cost); past that the list says it is cut and the count stays exact), and all are in `--json` (`clashes`).
- **The run's own retry pass meets the same claims** — they are the run's, kept by its ID at a daemon (thirty minutes idle, sixteen runs) and by the process locally — and never sends a clash again.
- **FAST**: the identity comes with the look the comparison already makes. Measured, a no-change copy of 46,041 files, release build, five runs: local 0.29–0.73 s before, 0.26–0.41 s after; push 0.38–0.41 s before and after.
- **Versions: contract 36, spec 16** — the one raise for this and for every rule and field changed since 35 / 15, each named in the two history comments.

## The merge
Re-created on thirty commits that had landed under it. Decided there: the mirror's one delete pass both shields failed entries (cr-r50-1) and keeps claimed files; the destination's driver is boxed where it races its workers (cr-r49-3) — the sessions had 0–4 KiB left of the 256 KiB stack they are held to, and T2 needed 260; no allowance for the large-variant lint; the proto's landed fields keep their numbers and T2's take the next; a write that fails on a claimed file is settled as any failed write and its claim is NOT released (a file number the system gives out again within the run is then reported as a clash, never written over).

## Guard proof
- With the real binaries on four routes (`one_file_two_names.rs`): two links to one file; the same under `--resume`; `--checksum` (the up-to-date name wins); `--ignore-existing`; the two names in different batches; 200 pairs, all 200 in `--json`; and the case pair `A`/`a`, whose source sits where case is kept and whose destination where it is folded — each proves both at run time and says "could not run" otherwise: **0 of 4 ran in the tmpfs and Btrfs gates, 4 of 4 ran and passed under `scripts/linux/fold-run.sh`** (the agent's run). Units in `claims.rs`. The versions: `a_peer_that_writes_one_file_under_two_names_is_refused`, `a_daemon_that_writes_one_file_under_two_names_is_not_asked`.
- The agents' mutations: the claim never clashing (10 guards red; the 4 case guards red under folding); the claim at the comparison off; the writer's claim off; the constants set back.
- The working agent's own, on the rebased tree: no file having an identity — which is what a Windows build does today — eleven guards red; restored, green (the core's suite 1353, the daemon's 250).

## Files changed
- New `crates/blit-core/src/claims.rs`; `proto/blit.proto`, `transfer_session/{mod,local,dir_stat}.rs`, `remote/transfer/{sink,operation_spec}.rs`, `copy/file_copy/`, `remote/retry.rs`, the summaries; `crates/blit-cli/src/transfers/` and `run_log.rs`; the daemon's delegated summary; the guards.
- `docs/cli/blit.1.md`, `README.md`, `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`, `docs/plan/TRANSFER_RULINGS.md` — the words.

## Known gaps
- **`blit jobs retry` of a run that had a clash still writes the second name over the first**: the run's record does not carry the clash, and a later retry neither looks at the place again nor creates exclusively (the plan's "a later retry": not built; next).
- **Windows claims nothing**: no identity is read there, so a transfer behaves as before T2 — on the system that folds case by default. Blocked on a host.
- **macOS**: a local copy into an empty name clones first and claims after; two names reaching one empty place at the same moment can both write before either claims. Needs macOS CI.
- The dry run's sentence (a clash at an empty place is found only by a run) is not built.
- A daemon restarted between a run's passes, or thirty idle minutes, forgets the run's claims.
- **Public API**: new `claims` module; new fields on `FileFailure`, `FsSinkConfig`, `LocalMirrorOptions`, `LocalMirrorSummary`, `dir_stat::SweptEntry::File`.
