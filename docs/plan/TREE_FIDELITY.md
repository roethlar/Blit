# Empty directories and links are carried

**Status**: Draft
**Created**: 2026-11-27
**Supersedes**: nothing
**Decision ref**: D-2026-11-26-1 (empty directories, before 1.0), D-2026-11-27-4 (links carried as links); D-2026-11-27-6 (built once its review reaches consensus)

## The owner's words

- 2026-11-26, asked whether a transfer that carries no empty directory — and a `mirror` that removes one both sides have — is to be changed: **change before 1.0** (D-2026-11-26-1).
- 2026-11-27, asked whether links should be carried too (a plain `copy` carries none and exits 0): **carry them as links** — a link is made again as a link at the destination, never followed; where the destination cannot make one, it is reported and the exit status is 2.
- 2026-11-26, of every transfer: a tool that can "erroneously delete files or skip files while reporting success … is dangerous."

## Goal

A tree copied by blit is the tree: its files, its directories — the empty ones too — and its links, as links. What a transfer leaves out it says, and the exit status says it. `mirror` removes a destination directory or link only when the source has none there.

## Measured (2026-11-20 and 2026-11-27, Linux)

- Local `mirror --yes`, no filter: `emptydir/` on both sides, and a destination-only empty directory, both gone, exit 0. rsync 3.5.2 `-a --delete` on the same trees kept the one on both sides, created the source's, and removed only the destination's own; robocopy `/MIR` is documented as `/E`, which copies empty directories (not measured).
- A plain `copy` of a tree with a link to a file, a link to a directory and a dangling link: none of the three at the destination, exit 0, nothing said. Stated only in `check --help` ("Transfers don't preserve them today").

## Design

**Owed before this plan is reviewed**: a reading of how enumeration, the manifest, the wire, the destination and `mirror`'s deletion treat directories and links today (in hand 2026-11-27), from which the design is drawn. Its shape, from the rulings:

- **A directory is an entry.** Every directory of the source reaches the destination and is made there, whether or not a file goes into it; `mirror` removes a destination directory only when the source has none at that path.
- **A link is an entry, and never followed.** It travels as its target's text, exactly as stored, and is made again as a link; what it points to is not read, and a link to a directory is not entered. A destination that cannot make a link — Windows without the right to, a filesystem with no links — fails that entry in a kind of its own, said, exit 2; the rest of the transfer goes on.
- **`mirror` and links**: a destination link is one entry — compared by its target's text, replaced when it differs, removed when the source has nothing there — and nothing is ever deleted through one.
- **Said and counted**: the summary counts directories and links made; `check` compares them; the help and the manual say what is carried.
- **The wire**: the manifest gains what it takes to name a directory and a link; the contract is raised, and an older peer refuses before anything changes.

## Non-goals

- Hard links between source files carried as hard links.
- Devices, sockets and FIFOs: not carried; each is said and makes the exit status 2.
- Following links (an option to copy what a link points to).
- A new option: this is what a transfer does.

## Acceptance criteria (to be completed with the design)

- [ ] **AC-1**: a tree with an empty directory, a directory holding only an empty directory, a link to a file, a link to a directory and a dangling link, copied on every route: the destination has each, the links unfollowed with the source's target text; exit 0; the summary counts them.
- [ ] **AC-2**: `mirror`: an empty directory both sides have stays; one only the destination has goes; a destination link whose source is gone goes, and what it pointed to is untouched; a link whose target text differs is replaced.
- [ ] **AC-3**: a destination that cannot make a link: that entry reported, the rest copied, exit 2 (Windows without the right, on NETWATCH-01).
- [ ] **AC-4**: an older peer on either side refuses before anything changes.
- [ ] **AC-5**: `check` reports a missing empty directory and a link that differs; the help and the manual say what is carried.

## Slices

To be drawn with the design.

## Open questions

None the owner's yet; the design's own may follow from the reading.

## Review history

- None yet.
