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

  A partial that is the source's own is no slower to resume, and over a network that costs anything it is faster (a quarter of the bytes are sent). Two cases break the owner's rule: where the copy could be a clone, and where what stands at the destination is not the source's bytes — both ends hash it and then send everything anyway.
- **A destination with a second name, under `--resume`**: not written through — what stands there is removed and a fresh private partial made, and the other name keeps its bytes (D-2026-11-23-1; `a_destination_with_a_second_name_is_not_patched_in_place`). Without `--resume` the same destination is written through.
- **A FAT volume's times** (the reviewer's image, `transfer-rulings-plan-r1`): seconds 20, 21 and 22 read back as 20, 20 and 22.
- **`move --help`** lists `--dry-run`, `--detach`, the seven filter options, `--ignore-existing`, `--null`, `--force`, `--ignore-times`, `--size-only`; `move` refuses each with its own words. The help's own guard today requires `--dry-run` to appear.

## Design

**T1 — same size, another time: copied.** The default comparison calls a file up to date when its size and its time — whole seconds, compared exactly — are the source's, and copies it otherwise, a destination that is older or newer alike. `--size-only`, `--checksum`, `--ignore-times`, `--force` and `--ignore-existing` mean what they mean today. There are two places that make this comparison — the session's (`header_transfer_status`) and the local sink's second look (`copy/compare.rs`) — and they become one rule in one place. *A destination that keeps coarser times.* Only where the destination's filesystem is known to be FAT — from the filesystem's own type, asked once for a run, never guessed from a file's time — the times are also the same when the destination's is the source's rounded to an even second, down or up (Linux's driver rounds down, as measured; Windows' is documented to round up). Everywhere else the comparison is exact. A share whose server keeps coarse times it does not declare is compared exactly, and the manual says such a destination is copied again each run. No option is added.

**T2 — one run never accounts one destination file to two source names.** The destination is the only place that knows two names are one file there — by case, by the form of an accented letter, by a hard link — so it decides, and by what the file *is*, not by its name. Each destination file a run vouches for is claimed under the exact source name it is vouched for: when a file is accepted as up to date, and when a file is opened to be written — there, before it is cut short, before any of its attributes are changed, before any cleanup. The claim is the file's identity (the device and file number; on Windows the volume and file ID) and is made in one step, so of two writers at once exactly one holds it. A second name that meets a claimed file is not written and not counted as delivered: it fails, in a kind of its own that carries the other name exactly (a structured field, D-2026-11-24-1; every such path, not a sample of them), reported as `not copied: <name> is the same file as <other> at the destination`, exit 2. Which of two names is taken first is not promised. Two source folders that are one at the destination still merge; only a file is claimed. A destination file that stood there before the run under one name is written through as before.
- *A retry cannot mend this.* The failure's kind says so: the run's own retry pass does not send it again, and `blit jobs retry` carries it forward as failed and checks again before it writes anything — a retry that saw only the losing name would otherwise write over the winner.
- *`move`* removes no source whose name lost: its bytes are nowhere else.
- *FAST*: the identity comes with the look the comparison already makes of a destination file; where a platform's look cannot give it, the cost is measured on the no-change run the project already keeps (the 46,041-file tree to a share) before the slice lands.

**T3 — `--resume` never costs more than starting over.**
- *Where the copy can be a clone, it is one.* A local copy tries a real clone (a reflink; not a kernel copy that still moves the bytes) with `--resume` as without it — provided a failed attempt leaves what stands at the destination as it was. Where a platform's clone needs the name empty (macOS), the name is emptied for it only when both files are on one volume that clones.
- *What stands at the destination is resumed only if it starts as the source does.* The first block is compared first; if it differs, what stands there is no partial of this file and the copy starts over, with nothing more hashed. If it matches, the blocks are compared as today.
- Through a daemon each end still reads and hashes its own copy and only what differs is sent.

**T4 — `move --help` shows what `move` takes.** The fourteen options are hidden from `move`'s help as the two case modes already are; typed, each is still refused in its own words. The help's guard takes an option `move` accepts (`--checksum`) as its proof that options are shown at all.

**T5 — said.** The help and the manual state: when a file is up to date (T1); what happens to two names that are one file at the destination (T2); that a destination name which is a link — a hard link to another file, or a link inside the destination — is written through, so the other name changes too, **and that under `--resume` a destination with a second name is instead replaced by a fresh file, the other name keeping its bytes** (as the code is; see Open questions); and that under `--ignore-existing` a write that fails removes the partial file it made, so with `--resume --ignore-existing` a retry starts that file again — or, where the partial could not be removed, keeps it and reports the file as not copied. The CHANGELOG names T1 as a changed default.

**Both wire versions are raised** — the session's and the daemon-to-daemon operation's — because T1 changes what the default comparison means and T2 what counts as delivered; an older peer on either side refuses before anything is written.

## Non-goals

- Carrying empty directories and links (`TREE_FIDELITY.md`).
- Lists (`LIST_JOBS.md`).
- Breaking a destination's hard links, or staging writes (D-2026-11-23-1 stands).
- Coarse times on anything but a filesystem that says it is FAT.
- A new option for any of this.

## Acceptance criteria

- [ ] **AC-1 (T1)**: on local, push, pull and daemon to daemon: same size and a newer destination → copied, the destination's bytes and time the source's; same size and the same time → untouched, `Up to date`; one second apart either way → copied; `--size-only` leaves the newer file. The one comparison's own guard covers the FAT rule (source 21 against 20 or 22 on FAT: the same; 20 against 22: copied; any of them where the filesystem is not FAT: copied). On a real FAT volume, where one can be mounted (CI's Linux job can): a second run copies nothing.
- [ ] **AC-2 (T2)**: a source that demonstrably holds both `A` and `a`, to a destination that folds case: one written, the other reported in T2's words, exit 2, the file holding the bytes of the one reported written — on Linux through `scripts/linux/fold-run.sh`, on macOS through CI, on Windows on NETWATCH-01; and on every route. Two destination names that are hard links to one file, the source's two files different: the same. An entry accepted as up to date and another name for the same file, with `--checksum`: the second fails and the first's bytes stand. The two names in different manifest batches: the same. Many writers, 200 pairs: every pair has exactly one written and one reported — all 200 named in the structured outcome.
- [ ] **AC-3 (T2, retries and `move`)**: with the default retries, and again under `blit jobs retry`: the winner's bytes stand, the losing name is reported, exit 2. `move`: the loser's source is still there.
- [ ] **AC-4 (T3)**: on a filesystem that clones, a local `--resume` copy of a file part-way there is made by a clone — the byte-path counters name the primitive, and no block is hashed — and is identical; an attempt that cannot clone leaves the partial as it was and resumes it. What stands at the destination with another first block: one block compared, then a fresh copy (the counters say so), locally and through a daemon. A matching partial is resumed as today.
- [ ] **AC-5 (T4)**: `move --help` names none of the fourteen and does name `--checksum`; each of the fourteen, typed, is refused as today.
- [ ] **AC-6 (versions)**: an older client, an older daemon and an older daemon-to-daemon peer each refuse before anything is written.
- [ ] **AC-7 (T5)**: the help and the manual say T1, T2, the written-through link with `--resume`'s difference, and the `--ignore-existing` partial in both its outcomes; the CHANGELOG names the changed default.

## Slices

1. **T1** — the one comparison, its guards on every route, the versions, the words.
2. **T2** — the destination's claims, the failure's kind on the wire, the retry and `move` rules, the guards on a folding filesystem.
3. **T3** — clone first; the first-block rule; the counter guards.
4. **T4** — `move`'s help.
5. **T5** — the manual and the CHANGELOG (with the manual's own bringing up to date).

## Open questions

- **For the owner, with the consistency sweep's batch**: a destination that is a hard link to another file is written through by a plain copy (ruled 2026-11-27: kept) and replaced by a fresh file under `--resume` (D-2026-11-23-1's text). Two rules for one situation; until ruled, each stays as it is and the manual says both.
- The plan's own assumption: Windows' FAT driver rounds a time up to the even second (documented, not measured here).

## Review history

- **`transfer-rulings-plan-r1`** (Codex openreview, the plan's file alone, at `f0bba76a`; 2026-11-27): `acceptable_with_changes`, capability_ok and guard_confirmed true — "The draft puts comparison and file identity at the right end of the transfer. Its `move --help` design also fits the existing parser. I would retain those choices and revise the following before implementation." Six changes and a note, all made: (1) whole seconds compared exactly; the even-second allowance only where the destination says it is FAT, and the local sink's second comparison held to the same rule — the reviewer's FAT image showed the draft's "within two seconds" would have called 20 and 22 the same (T1, AC-1); (2) a destination file is claimed when it is accepted as up to date as well as when it is written, in one step and before it is cut short (T2, AC-2); (3) the clash is a kind of failure a retry does not send again, carried for every path, and `move` keeps the loser's source (T2, AC-3); (4) both wire versions raised (AC-6); (5) `--resume`'s different treatment of a destination with a second name is stated as it is and put to the owner, and the `--resume --ignore-existing` sentence says both outcomes (T5, Open questions); (6) a real clone only, a failed attempt leaving the partial as it was, and a rule for when a resume starts over, with the divergent cases measured (T3, AC-4, Measured). The note: the help's guard takes `--checksum` as its positive control (T4, AC-5).
