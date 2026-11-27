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

Four things every transfer does are made what the owner ruled, and said where a user reads: a file is up to date only when its size and time are the source's; one run never writes one destination file under two names; `--resume` never costs more than a fresh copy; and `move --help` shows what `move` takes.

## Measured (2026-11-27, release build at `c8d5bbb5`, Linux)

- **Newer destination**: same size, destination newer → skipped, `Up to date`, exit 0 (`crates/blit-core/src/manifest.rs`, `CompareMode::Default`: "Target is same age or newer - skip (safe)"). rsync and robocopy copy whenever the times differ.
- **Two names, one entry**: `A` and `a` to a destination that folds case (a casefold tmpfs; macOS and Windows fold too): `Copied: 2 file(s)`, exit 0, one file, with the other's bytes.
- **`--resume` against starting over**, one 4 GiB file with 3 GiB of it already at the destination, three runs each, warm cache:

  | Route | Start over | `--resume` |
  |---|---|---|
  | Local, one Btrfs volume (a clone can be made) | 0.03–0.07 s | 1.2–1.4 s |
  | Local, tmpfs to Btrfs (no clone) | 0.8–7.7 s | 1.1–1.5 s |
  | Pull from a daemon over loopback | 1.3–1.6 s | 1.3–1.6 s (1 GiB sent, not 4) |

  Only the first row breaks the owner's rule: where the copy can be a clone, `--resume` hashes both files instead of cloning. (The machine was busy; the second row's spread is its noise.)
- **`move --help`** lists `--dry-run`, `--detach`, the seven filter options, `--ignore-existing`, `--null`, `--force`, `--ignore-times`, `--size-only`; `move` refuses each with its own words.

## Design

**T1 — same size, another time: copied.** The default comparison calls a file up to date when its size and its time (whole seconds, as today) are the source's, and copies it otherwise — a destination that is older or newer alike. `--size-only`, `--checksum`, `--ignore-times`, `--force` and `--ignore-existing` mean what they mean today. One comparison decides this for every route (`header_transfer_status`); every other place that compares for a transfer is found and held to it. *A destination that keeps coarser times* — FAT keeps even seconds — would be copied again on every run under a bare "differs"; so the times are also the same when the destination's is an even second within two seconds of the source's. **Assumption, not measured**: no FAT volume can be mounted here without root; the rule is drawn from how FAT stores a time. No option is added.

**T2 — one run never writes one destination file under two names.** The destination is the only place that knows two names are one file there — by case, by the form of an accented letter, by a hard link — so it decides, and by what the file *is*, not by its name: as it opens a file to write, before it cuts the file short, it takes the file's identity (the device and file number; on Windows the volume and file ID) and looks it up among the files this run has already written. Found under another name, the entry is not written: it is a failure of that entry with a kind of its own (a structured field, D-2026-11-24-1), reported as `not copied: <name> is the same file as <other> at the destination, which this run already wrote`, exit 2. Which of the two is written first is not promised. Two source folders that are one at the destination still merge, as they do everywhere; only a file written twice is refused. A destination file that stood there before the run under one name is written through as before.

**T3 — `--resume` never costs more than starting over.** A local copy that can be made as a clone is made as one, with `--resume` as without it; block comparison is for the copies that cannot. Through a daemon nothing changes: each end reads and hashes its own copy and only what differs is sent.

**T4 — `move --help` shows what `move` takes.** The fourteen options are hidden from `move`'s help as the two case modes already are; typed, each is still refused in its own words.

**T5 — said.** The help and the manual state: when a file is up to date (T1); what happens to two names that are one file at the destination (T2); that a destination name which is a link — a hard link to another file, or a link inside the destination — is written through, so the other name changes too; and that under `--ignore-existing` a write that fails removes the partial file it made, so `--resume --ignore-existing` together start a failed file again. The CHANGELOG names T1 as a changed default.

## Non-goals

- Carrying empty directories and links (`TREE_FIDELITY.md`).
- Lists (`LIST_JOBS.md`).
- Breaking a destination's hard links, or staging writes (D-2026-11-23-1 stands).
- A new option for any of this.

## Acceptance criteria

- [ ] **AC-1 (T1)**: on local, push, pull and daemon to daemon: same size and a newer destination → copied, the destination's bytes and time the source's; same size and the same time → untouched, `Up to date`; `--size-only` leaves the newer file. The comparison's own guard covers the even-second rule both ways (within two seconds and even: the same; odd, or further: copied).
- [ ] **AC-2 (T2)**: `A` and `a` to a destination that folds case: one written, the other reported in T2's words, exit 2, and the file holds the bytes of the one reported written — on Linux through `scripts/linux/fold-run.sh`, on macOS through CI, on Windows on NETWATCH-01; and on every route. Two destination names that are hard links to one file, the source's two files different: the same outcome. With many workers, 200 such pairs: every pair has exactly one written and one reported.
- [ ] **AC-3 (T3)**: on a filesystem that clones, a local `--resume` copy of a file part-way there is made by a clone — no block is hashed (the byte-path counters say so) — and is identical; where no clone can be made, `--resume` still compares blocks.
- [ ] **AC-4 (T4)**: `move --help` names none of the fourteen; each, typed, is refused as today.
- [ ] **AC-5 (T5)**: the help and the manual say T1, T2, the written-through link and the `--ignore-existing` partial; the CHANGELOG names the changed default.

## Slices

1. **T1** — the comparison, its guards on every route, the words.
2. **T2** — the destination's identity check, the failure's kind on the wire if it needs one (a contract raised if so), the guards on a folding filesystem.
3. **T3** — clone first under `--resume`; the counter guard.
4. **T4** — `move`'s help.
5. **T5** — the manual and the CHANGELOG (with `LIST_JOBS.md`'s last slice, which brings the manual up to date).

## Open questions

None the owner's. One assumption is the plan's own: FAT's even seconds (T1).

## Review history

- None yet.
