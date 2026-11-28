# tf-5e: a source typed as a link is the link itself, on every route

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5e: a source typed as a link is the link itself, on e…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 5: D3, AC-2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6): read, by hand with its build on this machine and through a daemon, its own mutations; for the next openreview.

## What the plan asks
`docs/plan/TREE_FIDELITY.md` D3 and AC-2 (D-2026-11-27-4): `copy link dst/` makes the link, dangling or not; `copy link/ dst/` copies what it points to; `move link dst/` leaves no link at the source and the link at the destination; `move link/ dst/` is refused on every route, nothing copied.

## What a typed command does, before → after (the same local, pushed, pulled and daemon to daemon)
- **`copy link dst/`** (and `mirror link dst/`): a directory's contents arrived as `dst/link/…`; a link to a file said "Source is empty", exit 0; a dangling link failed, exit 1; from a daemon a link out of the module was refused → `dst/link` is a link holding the source's target byte for byte, `Links made: 1`, exit 0, a link out of the module too.
- **A destination name not there**: that name is the link. **Copied again**: nothing to do.
- **`copy link/ dst/`**: unchanged — what the link points to.
- **`move link dst/`**: refused → the link at the destination, gone from the source, what it pointed to untouched.
- **`move link/ dst/`**: refused on every route before anything is copied, whatever the link points to, in one set of words (it was "symbolic link to a directory" here, "Not a directory" at a daemon for a link to a file, and not refused at all for a dangling one).

## How
- **One fact, read once**: whether the operand ended in a `/` (`rooted::RootLink` — `Itself` or `Followed`), read where the operand becomes the source the transfer holds and carried as that value. It travels there as the operand itself: the path as typed on this machine; the `/` the wire keeps in `SessionOpen.path` and in a daemon-to-daemon request's source path (cr-uv2-1); a saved job and a run's record keep the operand as typed.
- **The source, here** (`SourceRoot::hold_as_typed`): the directory that holds the operand's last name is held; the name is opened in it as a directory, never through a link (`O_NOFOLLOW`) — a directory is held and walked; anything else is looked at there (`fstatat`, `AT_SYMLINK_NOFOLLOW`) and read there (`readlinkat`; a file with `O_NOFOLLOW`). A file operand is so read by its name in its held directory too, where it was read by its path.
- **The source, on a daemon** (`SourceRoot::reach_within_as`): the directory that holds the last name is resolved, must lie in the module — checked by the resolver and again by the hold — and is opened from `/` a name at a time, never through a link; the name in it is never followed. A link there that leads out of the module is the link: carried, and nothing it points to looked at. `HOST:/module/link/` is gone through only while it stays in the module, as before.
- **The destination** makes a link's entry under the empty name AS its root, by the root's own name in the directory that holds it; where a link stood at the root's name when the root was held, in the directory that held that name, held then — on a daemon only where that directory lies in the module. What stands there is replaced or kept as at any link's name (`tf-5b`).
- **`mirror link dst/`** runs no delete pass (`tf-5e-mirror-one-file`): nothing is planned or removed through the link.
- **Versions**: no new field; contract 41 → 42, spec 21 → 22. A peer of 41 follows `link` and sends what it points to, and as a destination takes the root link's entry for a directory to hold it: the two refuse each other before anything is written.
- The `--help` of `copy`, `mirror` and `move` says what a SOURCE that is a link is.

## Guard proof
- `crates/blit-cli/tests/links_operand.rs`, the real binaries on four routes: every kind of link, with nothing outside read; copied again; a name not there; `link/`; what stands at the name (a link of another target, a dangling link, a file; a directory: exit 2 and kept); `mirror` through the root link; `move`, and the `link/` refusal; a link to an ancestor; a saved job and `jobs retry`; a module's link out whose target cannot be listed; a dry run.
- In the core and the daemon: the exchange both ways (a file at the look and a link out at the read; a link at the look and a file at the read); the parent exchanged after the hold; the containment of the directory that holds the name; how the operand was typed, for this machine's paths and the wire's; the version refusals.
- By the working agent, with the stack's build, on this machine and through a daemon of its own: a link to a directory, to a file, to nothing and out of the tree each arrive as the link, nothing read through one; again, nothing to do; a name not there is the link; `link/` copies what it points to; a directory at the name fails and is kept, a file and a link of another target are replaced; `move link` takes the link and leaves what it points to, `move link/` is refused with nothing copied; `mirror link dst/` leaves the file beside it; a dry run makes nothing; a saved job run again makes the link. Through a daemon: a module's link out of the module pulled as the link, nothing outside read; `link/` out of the module refused; a link that stays inside gone through; the operand's link pushed into the module; a push through a link out refused, nothing made outside; a move of the daemon's link takes the link and leaves what it points to, and of `link/` is refused.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the two — 2885 passed over 91 binaries where master's was 2859 over 89. Windows and macOS: compiled and linted, not run.
- The agent's mutations (21: each no-follow, each look and read by descriptor, each containment, each refusal, the `/` on this machine and on the wire, both versions), all red — one after its guard was strengthened (the local reader following: the outside file was given the source's size).
- **The working agent's own**: four, the same way — all red: the directory that holds the operand's name not required to lie in the module at the hold (`a_root_typed_as_itself_within_a_module_is_held_where_it_stands`), and at the daemon's resolver, the parent joined to the module's path unresolved (`a_source_typed_as_itself_in_a_directory_out_of_the_module_is_refused`) — each of the two alone, and under each the real-binary guards stayed green, the other line standing; a daemon holding the directory of its root's own name though it lies out of the module (`a_roots_own_name_is_held_only_in_a_directory_of_the_module`); a daemon letting a move's source typed `link/` through (`a_move_through_a_link_typed_as_a_directory_is_refused_before_copying`, `a_move_of_a_link_typed_as_itself_moves_it_and_one_typed_through_it_is_refused`). And the mirror's delete pass run for a source that is one entry turned `a_mirror_of_a_link_typed_as_the_source_removes_nothing_through_it` red too.

## Tests changed, old → new (each because `link` with nothing after it is now the link that is carried)
- `local_move_semantics.rs`: a move of a link to a file now moves it on Unix; the `link/` refusals in the new words; the refusals of `alias` and `./flink` are Windows-only now.
- `remote_move.rs`: its cases became `link/` and `flink/` with the new words. `pull_session_cutover.rs`: words.
- The daemon's `a_served_source_is_read_beneath…`: the escaping case is `d/`; `d` resolves to the link itself. `f2_pull_through_symlink_rejected`: `escape/`; added `f2_pull_of_the_link_itself_reads_nothing_outside`.
- The CLI's `the_move_dispatch_refuses…`: `alias/`, the new words.

## Files changed
- `crates/blit-core/src/rooted.rs`, `enumeration.rs`, `fs_enum.rs`, `moved.rs`, `copy/file_copy/{mod,resume}.rs`, `remote/transfer/{source,sink,operation_spec}.rs`, `transfer_session/{mod,local}.rs`, `transfers/{remote,resolution}.rs`; `crates/blit-cli/src/cli.rs`, `transfers/{mod,local}.rs`; `crates/blit-daemon/src/service/transfer.rs`; tests (`links_operand.rs` new).
- `docs/cli/blit.1.md`, `docs/cli/blit-daemon.1.md`, `README.md`, `CHANGELOG.md`, `docs/RELEASE_NOTES_1_0.md`, `docs/TRANSFER_SESSION.md`, `docs/plan/TREE_FIDELITY.md`.

## Known gaps
- **On macOS, and to a Windows destination, `copy link dst/` now FAILS** — the operand's link is a link that did not land, exit 2, and a move keeps its source — where it copied what the link points to: links are not made there yet. By reading; never run. For the owner (the batch, Q26).
- **A Windows source** keeps the operand followed, and `move link` refused, by build; never run.
- A daemon destination whose root name is already a link out of the module is refused at the open, so a pushed link cannot replace it: a safe refusal, not guarded.
- The CLI's own checks of the operand (that it is there, that source and destination do not overlap, the move's refusal) are by path; the hold opens the parent by its path once, and everything after is by descriptor.
- That a move keeps its whole source when the operand's link failed at a destination that makes no links is by reading; the session's failure and the account are guarded.
- Found beside it and not fixed (ledger F106, F107): `copy link-to-file/` and `copy dangling/` say different things by route (one of them `INTERNAL`); `check link other` follows operand links, and `check link-to-file its-own-target` says "Missing on source".
