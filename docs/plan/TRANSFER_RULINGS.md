# Transfer rules ruled 2026-11-27

**Status**: Draft
**Created**: 2026-11-27
**Supersedes**: nothing (the default comparison's "skip if target is newer" is changed by D-2026-11-27-4)
**Decision ref**: D-2026-11-27-4 (the rulings); D-2026-11-27-6 (built once its review reaches consensus)

## The owner's words

- 2026-11-26, of every transfer: a tool that can "erroneously delete files or skip files while reporting success … is dangerous."
- 2026-11-27, asked how a destination file of the same size but newer should be treated (blit keeps it and reports `Up to date`; rsync and robocopy copy): **copy when times differ** — the source is the truth.
- Asked what two source names that are one name at the destination should do (`A` and `a`, copied to a disk that ignores case: `Copied: 2 file(s)`, exit 0, one file left): **fail the second, exit 2** — the first is written, the second is reported as not copied, nothing is overwritten.
- Asked about a destination name that is a hard link to another file, or a link inside the destination: **keep writing through it, and document it** (D-2026-11-23-1: in-place writes, no staging).
- On `--resume`: "it shouldn't be slower than starting over."
- Asked whether `move --help` should go on listing fourteen options `move` always refuses: **hide them**; the refusals stay.
- Asked about `--ignore-existing` removing the partial file a failed write made (cr-ecm13-1, taken in review without the owner's word): **keep it**.

## Goal

Four things every transfer does are made what the owner ruled, and said where a user reads: a file is up to date only when its size and time are the source's; one run never accounts one destination file to two source names; `--resume` never costs more than a fresh copy; and `move --help` shows what `move` takes.

## Measured (2026-11-27, release build at `c8d5bbb5`, Linux; the machine was busy, so the spreads are its noise)

- **Newer destination**: same size, destination newer → skipped, `Up to date`, exit 0 (`crates/blit-core/src/manifest.rs`, `CompareMode::Default`: "Target is same age or newer - skip (safe)"). rsync and robocopy copy whenever the times differ.
- **Two names, one entry**: `A` and `a` to a destination that folds case (a casefold tmpfs; macOS and Windows fold too): `Copied: 2 file(s)`, exit 0, one file, with the other's bytes.
- **`--resume` against starting over**, three runs each, warm cache:

  | Route | What stands at the destination | Start over | `--resume` |
  |---|---|---|---|
  | Local, one Btrfs volume (a clone can be made), 4 GiB | 3 GiB of the source's own bytes | 0.03–0.07 s | 1.2–1.4 s |
  | Local, tmpfs to Btrfs (no clone), 2 GiB | 1.5 GiB of the source's own bytes | 0.66–0.96 s | 0.76–0.98 s |
  | the same | 1.5 GiB of other bytes | 0.66–0.96 s | 1.21–1.35 s |
  | the same | 2 GiB, every block other | 0.66–0.96 s | 0.80–1.12 s |
  | Pull from a daemon over loopback, 2 GiB | 1.5 GiB of the source's own bytes | 0.52–0.77 s | 0.57–0.80 s |
  | the same | 1.5 GiB of other bytes | 0.52–0.77 s | 1.00–1.17 s |
  | the same | 2 GiB, every block other | 0.52–0.77 s | 1.01–1.29 s |

  A partial that is the source's own is no slower to resume, and over a network that costs anything it is faster (a quarter of the bytes are sent). Two cases break the owner's rule: where the copy could be a clone, and where what stands at the destination is not the source's bytes — both ends hash all of it and then send everything anyway.
- **A destination with a second name, under `--resume`**: on Unix it is not written through — what stands there is removed and a fresh private partial made, and the other name keeps its bytes (D-2026-11-23-1; `a_destination_with_a_second_name_is_not_patched_in_place`). On Windows, by the code as read, the local opener writes the existing file and the daemon's check takes it whatever its link count: written through. Without `--resume` it is written through everywhere.
- **A FAT volume's times** (the reviewer's image, read with mtools, `transfer-rulings-plan-r1` and `-r2`): seconds 20, 21 and 22 read back as 20, 20 and 22.
- **A time at or before 1970** is not stamped on a file that arrives over the wire (`remote/transfer/sink.rs`: only positive seconds are applied), so its destination keeps the time it was written.
- **`move --help`** lists `--dry-run`, `--detach`, the seven filter options, `--ignore-existing`, `--null`, `--force`, `--ignore-times`, `--size-only`; `move` refuses each with its own words. The help's own guard today requires `--dry-run` to appear.

## Design

**T1 — same size, another time: copied.** The default comparison calls a file up to date when its size and its time — whole seconds, compared exactly — are the source's, and copies it otherwise, a destination that is older or newer alike. `--size-only`, `--checksum`, `--ignore-times`, `--force` and `--ignore-existing` mean what they mean today. Three places make this comparison today — the session's (`header_transfer_status`), the local sink's second look (`copy/compare.rs`) and the core's public `MirrorPlanner` — and they become one rule in one place. Every time is stamped, the ones at and before 1970 too, or such a file would be copied on every run. **No allowance is made for a destination that cannot keep a time to the second** (FAT keeps even seconds): there the files whose times it rounded are copied again on each run, the manual says so, and `--size-only` is the option for such a destination. An allowance was drafted twice and each time could call two different files the same; exact is the rule that never skips a file wrongly, and no option is added.

**T2 — one run never accounts one destination file to two source names.** The destination is the only place that knows two names are one file there — by case, by the form of an accented letter, by a hard link — so it decides, and by what the file *is*, not by its name.
- *The claim.* Each destination file a run vouches for is claimed under the exact source name it is vouched for: when a file is accepted as up to date, when one is passed over because `--ignore-existing` found it there, and when one is opened to be written — there, before it is cut short, before any of its attributes are changed, before any cleanup. The claim is the file's identity (the device and file number; on Windows the volume and file ID), made in one step, so of two writers at once exactly one holds it. Where a write replaces what stood at a name with a new file (`--resume`'s fresh partial), both are claimed — what stood there and what was made.
- *The clash.* A second name that meets a claimed file is not written and not counted as delivered: it fails, in a kind of its own that carries both names exactly (structured fields, D-2026-11-24-1), reported as `not copied: <name> is the same file as <other> at the destination`, exit 2. Every clash is carried — in bounded messages, past the 64 details a report samples today. Which of two names is taken first is not promised. Two source folders that are one at the destination still merge; only a file is claimed. A destination file that stood there before the run under one name is written through as before.
- *The claims are the job's, not the session's.* The run's own retry pass opens a new session under the same job; it meets the same claims, so a name that failed for another reason is not then written over the file that won.
- *A later retry* (`blit jobs retry`) has no claims to meet. It does not send an entry that failed as a clash; and it does not write into a destination file that it cannot show to be that entry's own — one that is stored under another spelling than the name asked for, or has another name beside it. Such an entry is reported as not copied, in its own kind, with the advice to run the transfer again: a whole run sees both names and settles them.
- *`move`*: a clash is a failure, and a failure already closes the gate on removing the source; nothing is removed, and the exit status is 2.
- *FAST*: the identity comes with the look the comparison already makes of a destination file; where a platform's look cannot give it, the cost is measured on the no-change run the project already keeps (the 46,041-file tree to a share) before the slice lands.

**T3 — `--resume` never costs more than starting over.**
- *Where the copy can be a clone, it is one* — a real clone (a reflink; not a kernel copy that still moves the bytes), made only where a failed attempt leaves what stands at the destination as it was. So: at a name that is empty, or by a clone that fails without harm (Linux's, into the file that is there). Where a platform's clone needs the name empty (macOS) and a partial stands there, the partial is resumed in place — emptying the name first would lose it if the clone then failed, and a clone made aside and moved in is staging, which D-2026-09-29-2 rules out (Open questions).
- *Comparing is bounded.* Today the destination hashes all of what stands there before the source sends anything. Instead the blocks are compared a window at a time, and after each window the source chooses: go on comparing, or stop and send the rest as a fresh copy would. It stops when a window shows what stands there is not this file's — the rule's numbers (the window, the share that must match) are fixed in the slice from measurement, on these four: a real interrupted partial; a first block that matches and nothing after; a first block that differs and everything after matching; every block different. Each, locally and through a daemon, must take no longer than a fresh copy by more than the run-to-run spread, and send no more bytes. Every block that is reused has been compared.
- The exchange changes on the wire: both versions are raised with this slice.

**T4 — `move --help` shows what `move` takes.** The fourteen options are hidden from `move`'s help as the two case modes already are; typed, each is still refused in its own words. The help's guard takes an option `move` accepts (`--checksum`) as its proof that options are shown at all.

**T5 — said.** The help and the manual state: when a file is up to date, and what that means on a filesystem with coarse times (T1); what happens to two names that are one file at the destination, in a run and in a retry (T2); that a destination name which is a link — a hard link to another file, or a link inside the destination — is written through, so the other name changes too; **that under `--resume` on Linux and macOS a destination with a second name is instead replaced by a fresh file, the other name keeping its bytes, and on Windows is written through** (as the code is; see Open questions — the Windows half is promised in the manual only once it has been run there, locally and through a daemon); and that under `--ignore-existing` a write that fails removes the partial file it made, so with `--resume --ignore-existing` a retry starts that file again — or, where the partial could not be removed, keeps it and reports the file as not copied. The CHANGELOG names T1 as a changed default.

**Versions.** Each slice that changes what a peer must understand raises both wire versions — the session's and the daemon-to-daemon operation's — when it lands: T1 (what the default comparison means), T2 (what counts as delivered, and the clash's kind), T3 (the exchange). No build can pass a version check while following an older slice's rules.

## Non-goals

- Carrying empty directories and links (`TREE_FIDELITY.md`).
- Lists (`LIST_JOBS.md`).
- Breaking a destination's hard links, or staging writes (D-2026-11-23-1, D-2026-09-29-2 stand).
- An allowance for coarse times (T1).
- A new option for any of this.

## Acceptance criteria

- [ ] **AC-1 (T1)**: on local, push, pull and daemon to daemon: same size and a newer destination → copied, the destination's bytes and time the source's; same size and the same time → untouched, `Up to date`; one second apart either way → copied; `--size-only` leaves the newer file. A file dated 1970-01-01 and one dated before it, round the same four routes: stamped, and a second run copies nothing. The one comparison's own guard is the only place the rule is tested as a rule; `MirrorPlanner`'s public comparisons give the same answers.
- [ ] **AC-2 (T2, a run)**: a source that demonstrably holds both `A` and `a`, to a destination that folds case: one written, the other reported in T2's words with both names, exit 2, the file holding the bytes of the one reported written — on Linux through `scripts/linux/fold-run.sh`, on macOS through CI, on Windows on NETWATCH-01; and on every route. Two destination names that are hard links to one file, the source's two files different: the same — also under `--resume`, where the first name's file is replaced. An entry accepted as up to date and another name for the same file, with `--checksum`: the second fails and the first's bytes stand. With `--ignore-existing`: the second is the clash, not a file passed over. The two names in different manifest batches: the same. Many writers, 200 pairs: every pair has exactly one written and one reported — all 200 in the structured outcome.
- [ ] **AC-3 (T2, retries and `move`)**: `A` lands and `a` fails at the source for a reason of its own: the run's retry pass does not write `a` over `A`'s file — the winner's bytes stand, `a` is reported, exit 2. `blit jobs retry` of that run: the same, by the later retry's rule. `move` with a clash: nothing removed from the source, exit 2.
- [ ] **AC-4 (T3)**: on a filesystem that clones, a local `--resume` copy onto an empty name is a clone, and onto a partial is a clone where the clone fails without harm — the byte-path counters name the primitive; a clone made to fail there leaves the partial's bytes as they were. The four distributions of T3, locally and through a daemon: elapsed time and bytes sent beside a fresh copy's, recorded in the slice's record, within the bound T3 states; the counters show no block hashed past the window at which the source stopped.
- [ ] **AC-5 (T4)**: `move --help` names none of the fourteen and does name `--checksum`; each of the fourteen, typed, is refused as today.
- [ ] **AC-6 (versions)**: an older client, an older daemon and an older daemon-to-daemon peer each refuse before anything is written; so do builds one slice apart, both ways.
- [ ] **AC-7 (T5)**: the help and the manual say T1 with its coarse-time consequence, T2, the written-through link with `--resume`'s difference by system, and the `--ignore-existing` partial in both its outcomes; the CHANGELOG names the changed default.

## Slices

1. **T1** — the one comparison, every time stamped, its guards on every route, its version, the words.
2. **T4** — `move`'s help.
3. **T2** — the destination's claims, the clash's kind on the wire, the retry rules, the guards on a folding filesystem; its version.
4. **T3** — the clone rule; the windowed exchange, measured; its version.
5. **T5** — the manual and the CHANGELOG (with the manual's own bringing up to date).

## Open questions

For the owner, with the consistency sweep's batch — none blocks this plan:
- A destination that is a hard link to another file is written through by a plain copy (ruled 2026-11-27: kept) and, under `--resume`, replaced by a fresh file on Linux and macOS (D-2026-11-23-1's text) but written through on Windows. One situation, three behaviours; until ruled each stays as it is and the manual says so.
- On macOS a local `--resume` onto a partial cannot be made a clone without a file made aside and moved into place — staging, which is ruled out. There the rule "never slower than starting over" is not met for a copy within one volume.
- A FAT destination is copied again each run for the files whose times it rounded (T1). `--size-only` avoids it.

## Review history

- **`transfer-rulings-plan-r2`** (Codex openreview, the plan's file alone, at `fcb2a510`; 2026-11-27): `acceptable_with_changes`, capability_ok and guard_confirmed true — "The draft puts comparison and collision detection at the right end of all four transfer routes. I would keep its structured collision result, its tests across manifest batches, and its use of the existing `move` parser". Six revisions. (1) **The FAT allowance is withdrawn rather than refined**: the reviewer showed the revised rule still called a source at 21 and a destination at 22 the same; an allowance that is right needs each volume's rounding direction, known per system and cached — more machinery than its use earns, so the comparison is exact everywhere and the consequence is said (T1, Open questions). With it, as asked: the core's public planner held to the one rule, and times at and before 1970 stamped (AC-1). (2) Winners protected when a clash first shows on a retry: the claims are the job's, so the run's own retry meets them; a later retry will not write into a file it cannot show to be the entry's own; `--ignore-existing` is checked against the claims; every clash carried past the sample; `move` removes nothing, exit 2 (T2, AC-3). (3) A claim covers both what stood at a name and what replaced it, and `--resume`'s rule for a linked destination is stated by system, the Windows half unpromised until run there (T2, T5, AC-2). (4) A partial is never emptied for a clone that might fail; macOS resumes in place (T3, Open questions). (5) The first-block rule is replaced by a comparison bounded a window at a time, the choice made before more is hashed, its numbers fixed from four measured distributions and judged by time and bytes, not counters alone (T3, AC-4). (6) Each slice raises the versions it changes when it lands, and builds one slice apart refuse each other (Versions, AC-6).
- **`transfer-rulings-plan-r1`** (Codex openreview, at `f0bba76a`; 2026-11-27): `acceptable_with_changes` — "The draft puts comparison and file identity at the right end of the transfer. Its `move --help` design also fits the existing parser." Six changes and a note, all made then: whole seconds compared exactly; a destination file claimed when accepted as well as when written; the clash a kind of failure a retry does not send again; both wire versions raised; `--resume`'s different treatment of a linked destination stated and put to the owner; a real clone only, and a rule for when a resume starts over, with the divergent cases measured; the help's guard takes `--checksum` as its positive control.
