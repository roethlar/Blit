# Empty directories and links are carried

**Status**: Draft
**Created**: 2026-11-27
**Supersedes**: nothing
**Decision ref**: D-2026-11-26-1 (empty directories, before 1.0), D-2026-11-27-4 (links carried as links); D-2026-11-27-6 (built once its review reaches consensus)

## The owner's words

- 2026-11-26, asked whether a transfer that carries no empty directory — and a `mirror` that removes one both sides have — is to be changed: **change before 1.0** (D-2026-11-26-1).
- 2026-11-27, asked whether links should be carried too (a plain `copy` carries none and exits 0): **carry them as links** — a link is made again as a link at the destination, never followed; where the destination cannot make one, it is reported and the exit status is 2.
- 2026-11-26, of every transfer: a tool that can "erroneously delete files or skip files while reporting success … is dangerous."
- 2026-11-27, of rules in general: "simple and reliable mean follow the easy, obvious, CONSISTENT rules."

## Goal

A tree copied by blit is the tree: its files, its directories — the empty ones too — and its links, as links. What a transfer does not carry it says, and the exit status says it. `mirror` removes a destination directory or link only when the source has none there, and nothing is ever read, written or deleted through a link that was carried.

## Measured (2026-11-20 and 2026-11-27, Linux, release build)

- Local `mirror --yes`, no filter: `emptydir/` on both sides, and a destination-only empty directory, both gone, exit 0. rsync 3.5.2 `-a --delete` on the same trees kept the one on both sides, created the source's, and removed only the destination's own; robocopy `/MIR` is documented as `/E`, which copies empty directories (not measured).
- A plain `copy` of a tree with a link to a file, a link to a directory and a dangling link: none of the three at the destination, exit 0, nothing said.
- **A local `move` of such a tree deletes the links and the empty directories with the source, exit 0** (`local-move-loses-uncarried`, HIGH, admitted 2026-11-27). A push to a daemon removes the source the same way (`remove_dir_all`, read; the fix covers both).

## What the code does today (read 2026-11-27; file and line in the session's record)

- **One walk serves every route** (`remote/transfer/source.rs`, `spawn_manifest_task_with`), over `FileEnumerator` (`enumeration.rs`). The walker yields directories — a child directory before what is in it is known, and never the root; the manifest task keeps regular files only. A link of any kind is dropped where it is met, and a link to a directory is not entered; a FIFO, a device and a socket match no branch. Nothing counts or says what was dropped. A source operand that is itself a link is followed, with or without a `/` after it.
- **The source opens a file by a path it builds again** after the walk (`source.rs`), and `mirror`'s deletion checks a whole path and then removes by path (`deletion.rs`): a name exchanged between the look and the use is followed.
- **The manifest entry (`FileHeader`) cannot say what it is**: path, size, time, permissions, checksum, Windows metadata, the name's bytes. No kind, no target; the next free field is 8. Every consumer takes an entry for a file. `LsFacts` already carries a kind and a link's target for the listing verbs.
- **The destination makes a directory only as a file's parent**, beneath the root it holds (`create_dirs_within`); no directory is given a time or a mode. A link already at the destination is followed and written through while it stays inside the root, and refused where it leads out.
- **`mirror` deletes a directory "iff no kept source file lives under it"** (`mirror_planner.rs`): the manifest lists files only, so an empty directory the source has is deleted. Its deletion runs after the payloads and passes over every name the source has. The destination walk does not list links, so a destination link is never compared, deleted or counted — and a directory that holds one cannot be removed.
- **A file where the source has a directory, or a directory where it has a file, fails that entry today** under `copy` and `mirror` alike; nothing is replaced.
- **Two version numbers guard the wire**: the session's (`CONTRACT_VERSION`, 33) and the daemon-to-daemon operation's (`SUPPORTED_SPEC_VERSION`, 13). Each is an exact match or a refusal.
- **Windows can make a link** (`win_fs::create_symlink`, `has_symlink_privilege`): written, and called by nothing.
- **`check`** compares regular files only and says so in its help.
- The summaries count files and bytes; deletions are one number on the wire (`entries_deleted`).

## Design

**D0 — a move removes what it carried (the first slice, a finding of its own).** On every route a move keeps an account of each entry confirmed at the destination, with the source's identity of it, and removes exactly those: a file only while it is still the file that was sent; a directory only while it is empty, never by a removal that descends; nothing that arrived, changed or failed after the scan — also after a retry. What it leaves it says, and the exit status is not 0.

**D1 — an entry says what it is.** The manifest entry gains a kind — file (as now, and what an older record means), directory, link. A link carries its target as the source stores it — its bytes, never a text made for showing (D-2026-11-24-1) — with the family of system that stored it (Unix or Windows) and, where the source knows it, whether it is a link to a directory (Windows records that even for a dangling link; Unix knows it only when the target resolves). A directory and a link have no payload: never planned as bytes, never put in a tar shard, never resumed. **Each slice that changes what peers must understand raises both version numbers again** — once for directories, once for links — and an older or newer peer refuses before anything changes.

**D2 — the source's walk emits what it sees, and reads what it looked at.** Every directory it enters and every link it meets below the source becomes an entry; a link below the source is never followed and never entered. Anything else that is not a regular file — a FIFO, a socket, a device, on Windows a junction or another reparse point that is no symbolic link — is not carried, and is counted and named (D6). A file's bytes are read from the entry the walk verified — opened beneath the source's root, a component at a time — so a name exchanged for a link between the walk and the read is not followed (the rooted read `LIST_JOBS.md` also needs; built once).

**D3 — the source operand.** `blit copy link dst/`, the operand a link with no `/` after it: the link itself is the entry, carried as a link, dangling or not — the rule of D2, for the name the user typed. `link/`: the directory it points to is the source, as today and as `cp` and `rsync` read it. `move` reads the two spellings the same way: `move link dst/` moves the link. A source that is an empty directory, copied to a destination that is not there: the destination directory is made, exit 0, and the report says the source was empty.

**D4 — which directories, under a filter.** A directory is carried when something carried lies under it, or when it is physically empty at the source and no exclude takes it. A directory the filter leaves nothing of is not made: the run did not ask for it. A directory that could not be read whole is neither: it is a reported failure, and under `mirror` nothing under its counterpart is deleted. So a directory's entry is decided when the walk leaves it — by then it is known whether it sent something, held nothing at all, held only what the filter left out, or could not be read. A link is filtered by its name as a file is; size and age filters are about files and take no link or directory.

**D5 — the destination makes them, by a held parent.** A directory is made as a parent is made today. A link is made, replaced and removed relative to the directory that holds it, held open beneath the destination's root — never by a path resolved again — and without its target being looked at: a link is data, and one that points out of the destination is made as it is, and can be removed as itself while what it points to is untouched. Nothing in the same run is written through a carried link — the source never enters one — and a later run that would write through one that leads out is refused as today. A destination that cannot make a link — Windows without the right, a filesystem with none — fails that entry in a kind of its own; the right is asked once, not per link.

**D6 — a link's target between systems.** Same family: the target is made byte for byte. Unlike families: a relative target is taken apart by the source family's separator and put together with the destination's, each part held to being one name there (a Unix name holding `\` is not one name on Windows); a target that cannot be put so — a part that is not a name there, an absolute target — fails that entry in its own kind. A Windows link's recorded kind is kept. **The same function decides what a made link must hold** for `mirror`'s comparison and for `check`, so a tree just transferred compares equal.

**D7 — what stands in the way.** A link where the source has a link: replaced when its target differs. A file where the source has a link: replaced by the link, as a file is overwritten. A link where the source has a file or a directory: written through, as today (D-2026-11-27-4). **A directory where the source has a file or a link, or a file where the source has a directory: that entry fails and is said, exit 2, under `copy` and under `mirror` alike — as it does today — and what stands there is protected from the run's deletion.** `mirror` replacing one kind with another by itself is not in this plan (Open questions). `--ignore-existing` keeps whatever stands at a name, of any kind.

**D8 — one run's claims.** Every entry a run makes, replaces, writes or accepts is claimed by the identity of what stands at the destination, under the source name it is vouched for (`TRANSFER_RULINGS.md` T2, which this plan builds on): a second source name that meets a claimed entry — a file `a` and a link `A` where the destination folds case — fails and is said, and is never made over or written through the first. And nothing a run has claimed is deleted by it: where a source file `report` was written through a destination link `report -> backing`, `backing` holds the delivered bytes and `mirror` leaves it, and says so.

**D9 — said, counted, and in the exit status.** The summary counts directories and links made, beside files; what was not carried (D2) is counted by kind and named with `-v`, and makes the exit status 2 — the rule a list's line already follows (`LIST_JOBS.md` rule 5): nothing is left out in silence. What is reported as not carried protects its counterpart from `mirror`'s deletion.

**D10 — `mirror`.** The source's directories and links are in the set `mirror` keeps; the destination's walk lists links, as entries. A destination directory or link is removed only when the source has nothing at that path; a link is removed as a link, relative to its held parent, and nothing is deleted through one.

**D11 — `move` and `check`.** A move removes what it carried (D0) — now the directories and links too, each as itself, a link only while its target is still the one that was sent. `check` compares directories by their presence and links by D6's function, and its help stops saying it skips them.

**D12 — a module stays a module.** Carrying links lets a client put a link in a module that points out of it. D2's rooted read and D5's held parent are what keep it in: every read, write, listing and removal on a daemon is made beneath the module's root by descriptor, and this plan adds the guards that prove it for a link a transfer made — including a name exchanged between the look and the use.

## Non-goals

- Hard links between source files carried as hard links.
- A directory's own time and permissions (none is carried today; for the owner's batch).
- `mirror` replacing a directory with a file or a link, or a file with a directory (Open questions).
- FIFOs, sockets, devices and Windows junctions: not carried; said, exit 2 (D9).
- Following links below the source (copying what a link points to).
- A new option: this is what a transfer does.

## Acceptance criteria

- [ ] **AC-0 (`move`, D0)**: the finding's tree — a file, links to a file, to a directory, out of the tree and dangling, an empty directory — moved locally and pushed to a daemon: the file is at the destination, every link is still at the source with its target's text, exit not 0, what was left is said. Each survives the cleanup, also after a retry: a file whose delivery failed; a link retargeted after the scan; an empty directory that arrived after the scan. A tree of files only still moves whole, exit 0.
- [ ] **AC-1 (carried)**: a tree with an empty directory, a directory holding only an empty directory, a link to a file, a link to a directory, a link out of the tree and a dangling link, copied on local, push, pull and daemon to daemon between like systems: the destination has each, the links unfollowed with the source's target byte for byte; exit 0; the summary counts files, directories and links. Copied again: nothing to do.
- [ ] **AC-2 (the operand, D3)**: `copy link dst/` makes the link, dangling or not; `copy link/ dst/` copies what it points to; `move link dst/` leaves no link at the source and the link at the destination; an empty source to a destination that is not there makes it.
- [ ] **AC-3 (filters, D4)**: with `--exclude` of a directory: not made; with `--include '*.jpg'`: the directories on the way to a `.jpg` are made, a directory holding only other files is not, and one physically empty is; a directory that cannot be read: reported, exit 2, and under `mirror` its counterpart untouched; a link is taken or left by its name.
- [ ] **AC-4 (`mirror`, D10)**: an empty directory both sides have stays; one only the destination has goes; a destination link whose source is gone goes, and what it pointed to is untouched byte for byte; a link whose target differs is replaced; a directory that holds only a link the source lacks is removed.
- [ ] **AC-5 (in the way, D7 and D8)**: each pairing of D7, under `copy` and under `mirror`, locally and through a daemon, with an excluded child, with `--ignore-existing` and under a local `--dry-run`: the outcome D7 names, nothing replaced by kind, what stands there not deleted. A source `report` and a destination `report -> backing` under `mirror`: `backing` holds the bytes and is not deleted. A source file `a` and link `A` to a destination that folds case: one made, the other reported, neither over the other.
- [ ] **AC-6 (targets, D5 and D6)**: on Windows without the right to make links: each link entry reported in its own kind, the rest copied, exit 2 (NETWATCH-01); with the right: made, a link to a directory as a directory link, a dangling directory link still one. Unix to Windows: a relative target arrives with `\`; a target with a part holding `\`, and an absolute one, are each failed and said. After each transfer that made its links, `check` and a second `mirror` find nothing to do.
- [ ] **AC-7 (not carried, D9)**: a FIFO and a socket in the source: counted, named with `-v`, exit 2, everything else copied, and under `mirror` their counterparts not deleted.
- [ ] **AC-8 (versions)**: an older client, an older daemon and an older daemon-to-daemon peer each refuse before anything changes; so does a build that carries directories against one that carries links too, both ways and on the delegated route.
- [ ] **AC-9 (`check`, D11)**: `check` reports a missing empty directory and a link whose target differs, and says trees that hold both are the same when they are.
- [ ] **AC-10 (a module, D12)**: a link pushed into a module that points out of it: a pull of `HOST:/m/link/`, a push into it, `ls`, `du`, `find` and `rm` through it are each refused, nothing outside the module read or changed, and `rm HOST:/m/link` removes the link and nothing else. A name in a module exchanged for such a link between a transfer's walk and its read: not followed.
- [ ] **AC-11 (said)**: `copy`, `mirror`, `move` and `check --help`, the manual and the CHANGELOG say what is carried, what is not, and D3's two spellings; README's protocol number is the code's.

## Slices

1. **`local-move-loses-uncarried`** — D0, its own finding and commit, first.
2. **The rooted read and the held parent** — D2's read of the verified entry, D5's and D10's operations by descriptor; no change of what is carried. Shared with `LIST_JOBS.md`.
3. **Directories** — D1's kind, D2 and D4 for directories, D3's empty source, D9's counts, D10 and D11 for directories; both versions raised.
4. **Links** — D1's target, D2, D3, D5, D6, D7, D8, D10 and D11 for links, D12's guards; both versions raised again. After `TRANSFER_RULINGS.md` T2, whose claims D8 uses.
5. **Not carried, said** — D9 for the rest.
6. **Said** — the help, the manual, the CHANGELOG, README.

## Open questions

For the owner, with the consistency sweep's batch — none blocks this plan:
- Whether a directory carries its own time and permissions, as a file does.
- Whether `mirror` should itself replace a directory that stands where the source has a file or a link (and a file where it has a directory). Today, and in this plan, that entry fails and is said.
- `copy link dst/` — the operand a link, no `/` — now carries the link where it used to copy what the link points to (D3). It follows from "carry them as links … never followed"; said here because it changes what a typed command does.

## Review history

- **`tree-fidelity-plan-r1`** (Codex openreview, the plan's file alone, at `fcb2a510`; 2026-11-27): `acceptable_with_changes`, capability_ok and guard_confirmed true — "The draft chooses the right architecture and correctly puts the existing `move` data-loss fix first." Seven revisions. Made as asked: (1) both removing paths of a move, local and push, with the account bound to what was confirmed and the three cases that must survive (D0, AC-0); (3) write-through reconciled with deletion and with two names for one entry — a run's claims, and nothing claimed is deleted (D8, AC-5); (4) containment made at the operation: a read of the verified entry, and making, replacing and removing by a held parent (D2, D5, D12, AC-10, slice 2); (5) the operand that is a link, the empty source, and how a directory is known to be empty, filtered or unreadable (D3, D4, AC-2, AC-3); (6) a link's target between systems, one function for making and comparing, a Windows link's kind kept (D6, AC-6); (7) the versions raised with each slice (D1, AC-8). **Answered otherwise: (2)**, an operation by which `mirror` replaces one kind of entry with another. The reviewer is right that the draft's reliance on the deletion pass could not work — it runs after the payloads and passes over names the source has. But no replacement of a populated directory can survive its own failure without staging, which D-2026-09-29-2 rules out; and the code today fails such an entry under `copy` and `mirror` alike. So the plan keeps that — the entry fails, is said, and what stands there is protected (D7) — and puts the wish for more to the owner (Open questions). The cases the reviewer named — an excluded child, `--ignore-existing`, a dry run — are in AC-5.
