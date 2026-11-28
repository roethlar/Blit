# tf-2k: the source is walked by descriptor from the root the transfer holds, never through a link

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (the walk at the source by descri…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own, stacked on what had landed meanwhile and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D2: the source was walked by its PATH. A directory exchanged for a symbolic link after its parent's listing called it a directory was opened by that path — through the link — and what the link pointed to, anywhere on the machine, was listed as the source's; each such file then failed at its read (`tf-2a`), exit 2. The walk itself had no hold.

## What
- **On Unix the walk goes by descriptor** from the root the transfer holds (`SourceRoot`, or a daemon's resolver's hold): each directory is opened by its name in the directory that holds it, never through a link, and each entry is looked at by its name there (`enumeration::walk`, `walk_held`). `check`'s two walks and the walk of `mirror`'s plan go the same way. On Windows, and wherever links are followed by request (nothing asks), the walk is the old one by path, on the same decisions.
- **One set of decisions for both walks** (what is filtered, pruned, failed and reported): moved into one place, so that the two cannot drift.
- **What a walk says of an entry is a type of its own** (`EntryMetadata`, from the system's own answer: length, both times to the nanosecond, mode, device, number, links). `EnumeratedEntry.metadata` is one — a change of `blit-core`'s public interface.
- **The scan's own opens of an entry it looked at** — the probe, and the read of a file with several names for a move's account — are by its name in the held directory and never through a link (`EntryOpener`).
- **At most ten directories are held** beside the root's hold, as the walker it replaces held; past that the level nearest the root is read to its end and let go, and reached again a name at a time, each checked to be the directory that was read.
- **A held directory's listing is read straight from its descriptor on Linux** (`getdents64`), which saves the two calls `fdopendir` makes for each directory; elsewhere as before. Nothing `ls`, `find` or `du` lists changes. (The agent's first commit; it lands with the walk, which needs it to cost no more.)
- **What changes for a person**: a source directory that has become a link by the time the walk comes to it is the link it has become — not entered, nothing below what it points to listed, and, as of any link today, nothing said, exit 0. One exchanged and put back is a directory that could not be read.
- **Nothing carried changes**, by a differential guard (below).

## Measured (the agent; Linux, Btrfs, release builds, runs alternating before and after; medians, ms)
- 46,000 files in 460 directories — local: fresh 776 → 776, nothing to do 285 → 289; push 1051 → 964, 430 → 435; pull 899 → 910, 381 → 379.
- The same files four directories deep — local 753 → 837 (ten more alternating runs: 965 → 876), 268 → 249; push 1337 → 1341, 489 → 474; pull 1249 → 1248, 430 → 431.
- 500,000 files in 2,040 directories — local 7989 → 7683, 3278 → 3013; push 11669 → 11621, 4775 → 4541; pull 10378 → 10131, 4080 → 4077.
- Again on the tree that lands, against master without it (local, five runs each): 248 → 240 and 671 → 672; 262 → 250 and 767 → 777; the big tree's nothing to do 2763 → 2766.
- System calls, counted: for each file 1 → 1 (a look by the whole path becomes a look of one name); for each directory 6 → 5.

## Guard proof
- **The race** (`enumeration::walk_by_descriptor_tests`, and through sessions): a directory exchanged for a link before it is entered; one above it exchanged; exchanged and put back; through a session on both layouts, a served source held by a resolver, a local copy, the daemon's real resolver, and `mirror`'s walk of its destination — each with a control where nothing is exchanged.
- **The differential** (`the_walk_by_descriptor_gives_what_the_walk_by_path_gives`): one tree — 3,000 files in one directory, 24 levels, empty directories, links of four kinds, a FIFO, a socket, names that are not UTF-8, times before 1970 and with nanoseconds, a hard link, an unreadable directory — under nine filters, links on and off, an excluded subtree on and off, three bounds (108 comparisons), then eight kinds of root: every entry in order, every fact of the look, every error, the re-read entries and the pruned paths. And of a scan: every manifest entry, every unreadable entry and a move's sightings, walked both ways.
- **The bound** (Linux): 40 levels at three bounds, the descriptors under the tree counted in `/proc/self/fd` at every entry — never more than the bound and the root's hold, none after.
- The agent's ten mutations (entered by path; entered through a link; looked at by path; the caller's hold ignored; the bound ignored; a directory reached again not checked; a fact faked; an excluded subtree walked; an error given a place; the path walk's length changed) — each red.
- **The working agent's own.** Its first run found a refusal no guard held: with the no-follow taken out of the open the scan makes of an entry it has looked at (`Directory::open_entry`: the probe, and the read of a file with several names), every guard of the walk, the scan and the move's account stayed green. The agent added the guards — `held::open_entry_tests::a_name_that_is_a_link_is_not_opened_through` and three of the scan through its own seams (`scan_opens_tests`: on Linux the kernel's own notice of an open shows the file outside is never opened) — and the mutation is red in three. Its second found another: a directory reached by its name from a held one (`search_in`: the walk's way back down past its bound, a root taken from a hold, a look beneath one) reached through a link — every guard green again. The working agent added `held::open_entry_tests::a_directory_is_not_reached_by_name_through_a_link` here and a guard of the two uses with `tf-2l`; red under the mutation. A directory entered through a link standing in its place — six of the agent's guards red. Restored: green.

## Files changed
- `crates/blit-core/src/enumeration.rs`, `held.rs`, `rooted.rs`, `remote/transfer/source.rs`, `moved.rs`, `manifest.rs`, `check.rs`, `mirror_planner.rs`; guards there and in `transfer_session/` and `crates/blit-daemon/src/service/transfer.rs`.
- `docs/cli/blit.1.md`, `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md` — the words.

## Known gaps
- **macOS has run none of it, and is not measured.** By reading Apple's library, reading a directory by descriptor asks two more questions of the system for each directory than opening it by its path; for each file the count is the same. To be measured on a Mac once one can be reached (the push first).
- **A source directory that became a link in mid-walk is silent**, exit 0, and under `mirror` what the destination holds below that name is treated as when the source had the link from the start — until links, and what is not carried, are said (slices 4 and 5).
- A directory exchanged for ANOTHER DIRECTORY between its look and its entering is listed (it lies beneath the root); a held directory moved whole out of the source goes on being listed, and its files' reads fail.
- A file exchanged for a link between its listing and its LOOK is taken for the link it is; that has no guard of its own.
- Still by path: `check --checksum`'s hashing, a move's sighting of its root, Windows' metadata.
- No guard drives these races with the real binaries: the seams are in the process.
- Windows: unchanged, by reading; not run.
