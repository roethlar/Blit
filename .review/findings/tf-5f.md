# tf-5f: guards that a module stays a module, with the real binaries

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 5 (a module's guards): a link pushe…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 5: D12, AC-10), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
D12 and AC-10: "Carrying links lets a client put a link in a module that points out of it … this plan adds the guards that prove it for a link a transfer made — including a name exchanged between the look and the use."

## What
`crates/blit-cli/tests/module_stays_a_module.rs` — ten guards with the real `blit` and `blit-daemon`, Linux. A module holds links a transfer pushed: two that lead out of it (absolute; relative with `..`) to a directory of files of the same names and sizes as the module's, and two that stay inside. Then:
- a pull through a link out (`copy`, `mirror`, `move`; to this machine and daemon to daemon): refused, exit 1, nothing arrives; the link itself (`HOST:/m/link`) arrives as the link;
- a push into a link out, and a push of a tree through one (`copy`, `mirror` under both delete scopes, `move`): refused or those entries failed, nothing made, changed or deleted outside, a move's source kept;
- `ls`, `du`, `find`, `df`, a path's completion through a link out: refused, nothing listed or measured; `rm`, `rm -r`, `find -delete` through it remove nothing; of the link itself they remove the link alone;
- a name exchanged for a link out between a walk and its read, and between a check and a listing: not followed (a relay drives the real race);
- a link that stays inside is gone through by every one of them; a read-only module refuses the same, in the same words.
"Nothing outside opened" is seen with inotify on the outside tree. The watch SETTLES first (events are drained until none has come for 200 ms), because a file watcher on the machine opens every new directory; a later read of the outside tree by another process fails the guard in words that say so; a watch that cannot be had (`ENOSPC`) fails saying that — never passes.

## Guard proof
- The agent's mutations, each alone and in the combinations that stand behind one guard: the path check alone — pull and push-into stay green (the holds refuse), push-through, completions and `df` red; the source hold, the destination hold, the listing's root, the writers' `RESOLVE_BENEATH`, each alone green; path check + holds red (outside files read; written outside); path check + listing root red; path check + `RESOLVE_BENEATH` red; `rm`'s root red; the rooted read without both its flags red. With `tf-5e`'s three lines out together, `HOST:/m/out` still arrives as the link and reads nothing outside; `HOST:/m/out/` then reads the outside file — each line is load-bearing there.
- By the working agent: the binary run five times on Btrfs outside the repository tree and three on tmpfs, ten of ten each; beneath the repository tree, where the session's file watcher reads, four or five of ten fail, each saying another process read.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-cli/tests/module_stays_a_module.rs` (new); the inotify words in `remote/transfer/source.rs`'s scan guards.

## Known gaps
- **`dest-comparison-by-path` (HIGH, open; the ledger)**: one of these guards is not committed because it is red — a daemon destination's COMPARISON looks at an entry's place by path after the path was judged (its directory's sweep, its stat, its hash under `--checksum`): a name exchanged for a link out between the two has the daemon list, stat and read what lies outside the module. Nothing is written there. And the refusal of an entry pushed through a link out tells whether what it points to is there.
- Windows: containment is by the path check alone; nothing here runs there. macOS: the same Unix code, not run.
