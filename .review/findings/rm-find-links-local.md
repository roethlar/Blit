# rm-find-links-local: `blit rm` and `blit find -delete` treat links as the local commands do

**Severity**: MEDIUM — two verbs treated one thing two ways, and neither as `rm` and `find` do; ruled by the owner.
**Status**: Fixed on Unix; the Windows half blocked (no Windows host answered 2026-11-27); awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix rm-find-links-local`)
**Reviewer**: none — owner ruling 2026-11-27 (D-2026-11-27-5, "Exactly as local rm/find"); written by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
- `blit rm -r HOST:/m/link/`, the link to a directory: removed nothing, where GNU `rm` 9.12 empties the directory the link points to and then says `cannot remove 'link/': Not a directory`, exit 1 (cr-uv1-2's deliberate difference).
- `blit find HOST:/m/alias/entry -delete`, `alias` a link: refused whole (`its path goes through the symbolic link`), where GNU `find` 4.11 removes through it — and `blit rm` already did (cr-uv4-3's).
- The owner, asked 2026-11-27 for one rule for both verbs: "Exactly as local rm/find".

## Intake
Admitted by the ruling. **The working agent's reading, flagged in D-2026-11-27-5 for the owner to overrule: inside the module only** — a link that leads out of the module is refused, since the module is all a client may reach.

## What (Unix)
Every case below is held to the installed GNU tool by a guard that runs both on one tree and compares what is left, the words and the exit status.
- **A link on the way to a path** is followed by both verbs — relative, absolute, a chain — while it stays in the module. `find alias/entry -delete` now removes through `alias`.
- **A link typed with `/` after it**: `rm -r link/` and `find link/ -delete` empty the directory the link points to and then say what the local command says (`Not a directory`; with `rm -rf` nothing, exit 0); `rm link/` without `-r` is `Is a directory`; a link to a file, to nothing, or in a loop is `Not a directory` or `Too many levels of symbolic links` as `rm` gives them.
- **A link named plainly, or met inside a tree being removed**, is removed as the link and never entered — unchanged.
- **Out of the module: refused**, every shape, with or without `-r` and `-f` (`cannot remove 'X': the path leaves the module`; for `find`, the request's containment refusal), and nothing outside is looked at: a link's text is walked a name at a time from the directory already held (`deletion::anchored::reach`), `..` is never asked of the system, and a link to `/etc` is refused without being looked up. A link swapped onto the way before the walk reaches it is one more link; one swapped in once a directory is held cannot turn the walk.
- **A link that leads to the module's root is the root**: `rm -r HOST:/m/up/`, `up -> .`, is refused as `rm -r HOST:/m/` is — decided by the identity of the directory reached, never by a path's text — and nothing is removed. (`find HOST:/m/up/ -delete` does what `find HOST:/m/ -delete` does today: it empties the module and leaves the module; that rule of `find`'s is not this finding's.)
- **Both wire versions are raised: the session's to 34, the daemon-to-daemon operation's to 14.** No message changed; what a request does has, and so has what a move removes (`local-move-loses-uncarried`, whose review asked for the same raise — `tree-fidelity-plan-r3`): a peer of an older build is refused before anything is done.

## Guard proof
- Against the real tools: `rm_follows_links_as_the_system_rm_does`, `find_delete_follows_links_as_the_system_find_does`, and `find_delete_starts_where_the_system_find_starts` with the starts through a link no longer skipped.
- Containment: `rm_never_leaves_the_module_through_a_link`, `find_delete_never_leaves_the_module_through_a_link` (the outside tree compared byte for byte), `a_link_is_followed_within_the_root_and_never_out_of_it`, `a_link_swapped_onto_the_way_to_an_operand_leads_nowhere_out`, the daemon's `find_delete_follows_a_link_within_the_module_and_never_out`.
- The root: `a_link_to_the_root_is_the_root_and_is_refused`, `rm_refuses_the_module_root_reached_through_a_link`, and the pin `find_delete_through_a_link_to_the_module_empties_it_as_find_of_the_module_does`.
- The versions: `a_daemon_of_the_removal_rule_before_14_is_not_asked` (red with the constant put back to 13).
- The agent's eleven mutations, each made by exact replacement and restored byte for byte — a link in the middle not followed (14 guards red), `rm -r link/` not gone through (4), cr-uv4-3's refusal put back (2), entries below `link/` looked for under the link's name (3), the start removed by what the walk saw through the link (2), an absolute link opened by the kernel (6), `..` above the root asked of the system (3), an open without `O_NOFOLLOW` (8), `-rf link/` of an unreadable directory reporting the read (1), the root's check removed, and its identity never compared (2 each).
- The working agent's own, after the rebase onto the three fixes landed since the agent's base: see the commit's gate; one overlap in `deletion.rs` was merged by hand (the move's "only a directory its walk read" and this change's `link/` handling in one removal).

## Files changed
- `crates/blit-core/src/deletion.rs` — the one resolver by descriptor, `rm`'s operand, the root's refusal by type.
- `crates/blit-daemon/src/service/admin.rs` — `find -delete`'s start and each place it removes at.
- `crates/blit-core/src/find.rs`, `proto/blit.proto` (comments), `crates/blit-cli/src/cli.rs` (the help).
- `crates/blit-core/src/transfer_session/mod.rs` (`CONTRACT_VERSION` 34), `remote/transfer/operation_spec.rs` (`SUPPORTED_SPEC_VERSION` 14).
- `crates/blit-cli/tests/rm.rs`, `tests/find.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `README.md`, `docs/TRANSFER_SESSION.md`, `docs/plan/UTILITY_VERBS_LOCAL_PARITY.md`, `docs/STATE.md` — the words.

## Known gaps
- **A Windows daemon is unchanged, and not run**: `rm -r link/` removes nothing there, `find alias/entry -delete` is still refused, and a link in the middle of `rm`'s path is followed by path after a separate check, which is not free of a race (cr-uv2-2, cr-uv3-4). Whether a junction counts as a link there is not known. Blocked until a Windows host answers.
- macOS: compiled, never run; the count of links followed is 32 there.
- **Still not the local commands, on Unix**: a link that names the module by another way in — an absolute path through a link outside it, or out by `..` and back in through a link outside — is refused, where the local command follows it (telling them apart means looking outside the module); and for such a start `find` still lists while `-delete` says the path leaves the module. `find -delete` of a start that is itself a link out of the module, typed without `/`, is refused for every read, where `find` removes the link and `blit rm` does too. A path is resolved once, by descriptor, where the local command looks again on every call.
- A real directory that is a bind mount of the module's root is not told to be the root.
- A doubled `/` after a link is printed as typed (`t/link//`), where `rm` prints one (cr-uv1-1's gap).
- **For the consistency sweep**: `rm` refuses a whole module and `find -delete` empties one.
- The tests removed: `rm_never_removes_through_a_link_typed_as_a_directory`, `find_delete_removes_nothing_through_a_link_in_its_path` — each replaced by the guards above; the count grows by eight.
