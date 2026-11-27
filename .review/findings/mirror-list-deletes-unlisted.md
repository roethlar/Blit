# mirror-list-deletes-unlisted: `mirror` with a list deleted what the list did not name

**Severity**: HIGH — one command, with an option that reads as "only these files", emptied a destination.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix mirror-list-deletes-unlisted`)
**Reviewer**: none — measured 2026-11-26; upheld as the first thing to close by every Codex review of the list plans (`files-from-plan-r1` to `-r7`, `list-jobs-plan-r1` to `-r5`); `LIST_JOBS.md`'s first slice; written by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
The agent's reproduction, a build of `4370ddc8`, `blit mirror -y --delete-scope <S> --files-from <list> src/ dst/` (`src`: `a.txt`, `b.txt`, `sub/c.txt`; `dst`: `a.txt`, `only.txt`, `keep/precious.txt`, `sub/c.txt`):

| Scope and list | Exit | What it did | The destination after |
|---|---|---|---|
| `all`, the list `a.txt` | 0 | deleted 3 files, 2 directories | `a.txt` alone |
| `all`, the list `./a.txt`, `./b.txt` | 2 | copied 0, deleted 4 files, 2 directories | **empty** |
| `subset`, either list | 0 / 2 | deleted nothing | as it was |

After the fix all four exit 1 with the refusal, and the destination is byte for byte what it was.

## Intake
Admitted 2026-11-27 (D-2026-11-27-7: a measured fault does not wait for a plan). The owner, 2026-11-26: "lists from whatever tool in whatever format cannot erroneously delete files or skip files while reporting success or this tool is dangerous."

## What
- **`mirror` given a list is refused, under every delete scope, with or without `-y` or `--dry-run`, before anything is read, copied or deleted**: `mirror does not take --files-from: a list chooses files, and a mirror would delete what it does not name. Use copy --files-from to copy the listed files.` Exit 1, as the other refusals of an option.
- **At the command** (`reject_mirror_list`), asked first — before pattern files, before the list is read, before a run's record, before `--save` or `--export` can keep or replace a job — and again where a command is dispatched, which is where a saved or hand-edited job of an earlier build that holds `mirror` and a list is refused (`blit jobs run`).
- **In the core, so no front end can do it**: one typed error, `transfer_session::MirrorListRefusal`, from the local session's entry (`run_local_session`), the client's push and pull before they connect, the daemon-to-daemon operation before either daemon is contacted, and the session's own initiators before a frame is sent.
- **At a daemon, whoever asks**: a session opened for a mirror with a list is refused at open, as destination and as source, before anything is resolved (`PROTOCOL_VIOLATION`, carrying the sentence); a delegated operation that asks it is rejected before a name is looked up. So an older client, and an older daemon at the other end of a delegated pair, are refused by a new one.
- **A retry is not this**: `blit jobs retry` of a mirror, and the run's own retry pass, send their failed files as a copy and delete nothing; they never ask for a mirror, and are untouched. The core and a daemon therefore refuse a mirror with *any* list, a retry's mark on it or not — nothing rightful sends one, and a peer cannot get past by marking its list.
- `mirror --help` no longer offers `--files-from`; typed, it is refused in the words above. `copy` and `check` with a list are untouched.
- No proto change and no contract number: the change only refuses, and nothing decides on the refusal's code.

## Guard proof
- `mirror_list_refusal.rs` (new, 10): the measured command on local, push, pull and daemon to daemon — eight cases each (three scopes, both lists, no `-y`, `--dry-run`): refused, the destination whole; no job saved and none replaced; a saved job and a hand-edited job file holding `mirror` and a list refused at `jobs run`; the help; a mirror's retry on three routes still sends its failed file and deletes nothing.
- The core's six and the daemon's two: each entry refuses with the typed error; a hand-built open, both roles, four kinds of list, refused at open with nothing written or deleted; a delegated mirror of a list refused before either tree changes.
- The agent's mutations, each restored: every refusal off — the command's guards red on all four routes with the destination emptied, a saved job's run emptying its destination, the six core guards and both daemon guards red; the command's alone off — the core still refuses and the trees stand, the guards red on the job replaced and the list read; each core layer off alone — its own guard red; the refusal widened to a retry's copy — all five retry guards red.
- The working agent's own, on the tree rebased onto the six changes landed since the agent's base: the command's refusal off — five of the ten red; restored, ten green.

## Files changed
- `crates/blit-cli/src/transfers/mod.rs`, `main.rs`, `cli.rs` — the refusal, asked first; `mirror`'s help.
- `crates/blit-core/src/transfer_session/mod.rs`, `local.rs`, `remote/transfer/session_client.rs`, `operation_spec.rs` — the typed refusal at every entry and at a daemon's open.
- `crates/blit-cli/tests/mirror_list_refusal.rs` (new), `case_note.rs`, `ignore_case.rs`; `crates/blit-daemon/src/service/transfer_session_e2e.rs`, `delegated_session_e2e.rs`.
- `docs/cli/blit.1.md`, `README.md`, `CHANGELOG.md`, `docs/plan/LIST_JOBS.md`, `docs/STATE.md` — the words.

## Known gaps
- **Two builds from before this, together, still do it**: only an upgrade of one end closes it for them.
- A daemon's refusal travels as `PROTOCOL_VIOLATION` — a code that reads as a fault of the program where it is a refusal of the request. A code of its own is a wire change; for the consistency sweep (C6).
- Four guards that used `mirror` with a list were rewritten to the refusal or to `copy`; none was removed. One scenario is no longer reachable and its guard is gone with it: a list changed while `mirror`'s question stood open (`copy` asks nothing). That a list is read once is still held by three other guards.
- `blit jobs run` still writes a job's list to a temporary file before it refuses (removed as the command ends).
- The core's public face grew: `MirrorListRefusal`, `operation_spec::spec_holds_a_list`.
- Not run on Windows or macOS (cross-target lint only); the new guards are not platform-gated, so CI runs them there.
