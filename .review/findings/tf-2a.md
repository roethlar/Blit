# tf-2a: a source file is read beneath the root the transfer holds, never through a link

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (the rooted read): a source file …`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D2: the entry that is read is the entry that was verified. Until now a source file was opened by its whole path after the walk had judged it: a directory on the way, or the file itself, exchanged for a symbolic link in between had the bytes of whatever the link led to copied under the file's name.

## What
- `crates/blit-core/src/rooted.rs`, `SourceRoot`: the source's root is held open from the moment the source is made, and every file is opened beneath it — on Linux by one `openat2` that refuses to leave the root or pass any link (`RESOLVE_BENEATH`, `RESOLVE_NO_SYMLINKS`, `RESOLVE_NO_MAGICLINKS`), and where that call is not to be had (an older kernel, a filter, and always off Linux) one name at a time, each opened without following a link. A link met anywhere is `ThroughALink`, told by the system's error number and a look at the name — never by words. The root itself is the operand as typed: a link AT it is followed once, as before.
- Every reader of a source's bytes goes through it: the streamed file (`FsTransferSource::open_file` — so checksums and resume hashes too), the packer of small files (`prepare_payload_beneath`, `build_tar_shard_beneath`, `open_member_beneath`), and the local copy.
- Such a file fails as that file, exit 2; every other file is copied.

## Guard proof
- `rooted::tests` (each case by the kernel's walk and, with it switched off, a name at a time): a file beneath the root is read; a directory exchanged for a link before the read is not followed; a file exchanged for a link is not followed; a link within the source is not followed either; the root is the one held; a root typed as a link is followed; a FIFO is refused without waiting. Through a session, `a_source_directory_exchanged_for_a_link_before_its_read_is_not_followed` — over the wire in both layouts, and locally — where what lies outside has exactly the sizes the manifest names, so only the rooted read can stop it.
- The agent's mutations: the read made by path (the rooted tests and both session guards red: what lies outside the source was sent); the walk without its no-follow (the three a-name-at-a-time cases red); the kernel's walk allowed links (its cases red). The working agent's own: the root not held when the source is made — `the_root_is_the_one_held` red; restored, green.

## Measured
46,000 small files on Btrfs, release build, five runs each, on a machine other agents were loading: local, pushed and pulled, fresh and with nothing to do — no difference above the run-to-run noise (local fresh 636 ms before, 709 ms after in one set; 839 ms before, 705 ms after in the next). System calls could not be counted (no tracer installed); by construction each open is one `openat2` where it was one `open`.

## Files changed
- `crates/blit-core/src/rooted.rs` (new), `lib.rs`, `copy/mod.rs`, `copy/file_copy/mod.rs` (`openat2_resolving` drawn out of `openat2_beneath`), `remote/transfer/source.rs`, `payload.rs`, `sink.rs`, `transfer_session/mod.rs`, `local.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **The walk itself still goes by path**: a directory exchanged for a link while the source is being walked can put an outside tree's names, sizes and times in the list of what is to be copied. Their bytes are refused by the read, and those entries fail.
- A source's metadata is still read by path in three places (the times put back on packed files, Windows' metadata, the scan's probe).
- On macOS the walk costs one open for each directory on the way to a file, where Linux pays one call; not measured.
- **Windows holds nothing**: there a source file is still opened by its path, links and junctions followed, and what is deleted or written is reached by its path. Blocked on a host; no Windows behaviour was written.
- The guards are Unix's and ran on Linux; macOS's CI is their first run there — the walk a name at a time is macOS's only way.
