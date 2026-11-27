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
- **A local `move` of such a tree deletes the links and the empty directories with the source, exit 0** (`local-move-loses-uncarried`, HIGH, admitted 2026-11-27; its fix is made first and on its own — a move removes what it carried and nothing else).

## What the code does today (read 2026-11-27; file and line in the session's record)

- **One walk serves every route** (`remote/transfer/source.rs`, `spawn_manifest_task_with`), over `FileEnumerator` (`enumeration.rs`). The walker yields directories; the manifest task keeps regular files only. A link of any kind is dropped where it is met, and a link to a directory is not entered; a FIFO, a device and a socket match no branch. Nothing counts or says what was dropped. A source operand that is itself a link is followed — that is the walk's root, and stays.
- **The manifest entry (`FileHeader`) cannot say what it is**: path, size, time, permissions, checksum, Windows metadata, the name's bytes. No kind, no target; the next free field is 8. Every consumer takes an entry for a file. `LsFacts` already carries a kind and a link's target for the listing verbs.
- **The destination makes a directory only as a file's parent**, beneath the root it holds (`create_dirs_within`); no directory is given a time or a mode. A link already at the destination is followed and written through while it stays inside the root, and refused where it leads out.
- **`mirror` deletes a directory "iff no kept source file lives under it"** (`mirror_planner.rs`): the manifest lists files only, so an empty directory the source has is deleted. The destination walk does not list links, so a destination link is never compared, deleted or counted — and a directory that holds one cannot be removed.
- **Two version numbers guard the wire**: the session's (`CONTRACT_VERSION`, 33) and the daemon-to-daemon operation's (`SUPPORTED_SPEC_VERSION`, 13). Each is an exact match or a refusal.
- **Windows can make a link** (`win_fs::create_symlink`, `has_symlink_privilege`): written, and called by nothing.
- **`check`** compares regular files only and says so in its help.
- The summaries count files and bytes; deletions are one number on the wire (`entries_deleted`).

## Design

**D1 — an entry says what it is.** The manifest entry gains a kind — file (as now, and what an older record means), directory, link — and, for a link, its target exactly as the source stores it (its bytes; never a text made for showing, D-2026-11-24-1) and whether it points at a directory (Windows makes the two kinds of link differently; a dangling link is made as a link to a file). A directory and a link have no payload: they are never planned as bytes, never put in a tar shard, never resumed. Both version numbers are raised; an older peer refuses before anything changes.

**D2 — the source's walk emits what it sees.** Every directory it enters and every link it meets becomes an entry; a link below the source is never followed and never entered. Anything else that is not a regular file — a FIFO, a socket, a device, on Windows a junction or another reparse point that is no symbolic link — is not carried, and is counted and named (D6).

**D3 — which directories, under a filter.** A directory is carried when something carried lies under it, or when it is empty at the source and no exclude takes it. A directory the filter leaves nothing of — it holds only files the filter left out — is not made: the run did not ask for it. (rsync makes every directory it walks and offers an option to prune; one rule and no option is what SIMPLE asks.) A link is filtered by its name as a file is; size and age filters are about files and take no link or directory.

**D4 — the destination makes them, beneath its root.** A directory is made as a parent is made today. A link is made by its target's text, beneath the held root, without the target being looked at: a link is data, and one that points out of the destination is made as it is. Nothing in the same run is written through a carried link — the source never enters one — and a later run that would write through one that leads out is refused as today. A destination that cannot make a link — Windows without the right, a filesystem with none — fails that entry in a kind of its own; the right is asked once, not per link. Between unlike systems a relative target's separators are those of the destination; an absolute target cannot mean anything there and that entry is failed and said.

**D5 — what stands in the way.** One rule, from what `copy` and `mirror` already are: `copy` overwrites and never removes; `mirror` makes the destination the source.
- A file or a link where the source has a link: replaced by the link (as a file is overwritten).
- A link where the source has a file or a directory: written through, as today (D-2026-11-27-4).
- A directory where the source has a file or a link, or a file where the source has a directory: under `copy` that entry — and what lies under it — fails and is said, exit 2; under `mirror` what stands there is extraneous, is removed by the deletion `mirror` already plans and asks about, and the entry is then made.

**D6 — said, counted, and in the exit status.** The summary counts directories and links made, beside files; what was not carried (D2) is counted by kind and named with `-v`, and makes the exit status 2 — the rule a list's line already follows (`LIST_JOBS.md` rule 5): nothing is left out in silence. A source that holds only empty directories is no longer "empty".

**D7 — `mirror`.** The source's directories and links are in the set `mirror` keeps; the destination's walk lists links, as entries. A destination directory or link is removed only when the source has nothing at that path (D5 aside); a link is removed as a link and nothing is deleted through one. A link whose target text differs from the source's is replaced.

**D8 — `move` and `check`.** A move removes what it carried — now the directories and links too, each as itself. `check` compares directories by their presence and links by their target's text, and its help stops saying it skips them.

**D9 — a module stays a module.** Carrying links lets a client put a link in a module that points out of it. Every operation on a daemon already resolves beneath the module's root and refuses what leads out (the containment of `SOURCE_SIDE_CONTAINMENT`); this plan adds the guards that prove it for a link a transfer made: it cannot be read through, written through, listed through or deleted through from outside the module.

## Non-goals

- Hard links between source files carried as hard links.
- A directory's own time and permissions (none is carried today; a question for the consistency sweep, with the owner's word).
- FIFOs, sockets, devices and Windows junctions: not carried; said, exit 2 (D6).
- Following links below the source (copying what a link points to).
- A new option: this is what a transfer does.

## Acceptance criteria

- [ ] **AC-1 (carried)**: a tree with an empty directory, a directory holding only an empty directory, a link to a file, a link to a directory, a link out of the tree and a dangling link, copied on local, push, pull and daemon to daemon: the destination has each, the links unfollowed with the source's target text byte for byte; exit 0; the summary counts files, directories and links.
- [ ] **AC-2 (filters, D3)**: with `--exclude` of a directory: not made; with `--include '*.jpg'`: the directories on the way to a `.jpg` are made, a directory holding only other files is not, and a directory empty at the source is; a link is taken or left by its name.
- [ ] **AC-3 (`mirror`, D7)**: an empty directory both sides have stays; one only the destination has goes; a destination link whose source is gone goes, and what it pointed to is untouched byte for byte; a link whose target text differs is replaced; a directory that holds only a link the source lacks is removed.
- [ ] **AC-4 (in the way, D5)**: each pairing of D5, under `copy` and under `mirror`, on local and through a daemon: the outcome D5 names, and under `copy` nothing removed.
- [ ] **AC-5 (cannot make a link, D4)**: on Windows without the right to make links: each link entry reported in its own kind, the rest copied, exit 2 (NETWATCH-01); with the right: made, a link to a directory as a directory link. A Unix source's absolute target to a Windows destination: that entry failed and said.
- [ ] **AC-6 (not carried, D6)**: a FIFO and a socket in the source: counted, named with `-v`, exit 2, everything else copied.
- [ ] **AC-7 (older peers)**: an older client, an older daemon and an older daemon-to-daemon peer each refuse before anything changes.
- [ ] **AC-8 (`move`, `check`, D8)**: a move of AC-1's tree leaves the source empty and the destination whole, on every route; `check` reports a missing empty directory and a link whose target differs, and says trees that hold both are the same when they are.
- [ ] **AC-9 (a module, D9)**: a link pushed into a module that points out of it: a pull of `HOST:/m/link/`, a push into it, `ls`, `du`, `find` and `rm` through it are each refused, and nothing outside the module is read or changed.
- [ ] **AC-10 (said)**: `copy`, `mirror`, `move` and `check --help`, the manual and the CHANGELOG say what is carried and what is not; README's protocol number is the code's.

## Slices

1. **`local-move-loses-uncarried`** — its own finding and commit, first: a move removes what it carried.
2. **Directories** — D1's kind, D2 and D3 for directories, D4, D6's counts, D7 and D8 for directories; both versions raised.
3. **Links** — D1's target, D2 for links, D4 on Unix and Windows, D5, D7 and D8 for links, D9's guards.
4. **Not carried, said** — D6 for the rest.
5. **Said** — the help, the manual, the CHANGELOG, README.

## Open questions

None the owner's. One for the consistency sweep's batch: whether a directory carries its own time and permissions, as a file does.

## Review history

- None yet.
