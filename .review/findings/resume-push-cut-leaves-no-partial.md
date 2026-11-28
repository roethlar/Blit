# resume-push-cut-leaves-no-partial: under --resume a write that ends early leaves its partial, marked unfinished, for the next run

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix resume-push-cut-leaves-no-partial`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit copy --resume --force-grpc ./one/ HOST:/m/b3/` cancelled at 9 of 40 MiB: the destination directory is empty, and the next `--resume` sent all 41,943,040 bytes. The same with the connection reset.

## Intake
Admitted. **The record's reading was partial**: made to happen again by the agent, a new file was lost on EVERY route — push and pull, both carriers, a cut and a cancel. (The sweep's "a pull keeps its 9 MiB" was a pull that had been killed, so its cleanup never ran.)

## What
- **Cause**: the one writer every wire destination makes a new file with (`FsRecordWriter`: a daemon's in a push, the command's in a pull) removed what it had made on every early end — dropped by a cancel, a lost connection or a stall; retracted by its source; a failed write; a failed tail — whatever `--resume` said.
- **Under `--resume` it keeps it**, by the local route's own rule (not under `--ignore-existing`, nor where the name must be made fresh): marked unfinished — one byte longer than its source, private to its owner — through the write's own handle, and only while the name still holds the file that write made; a file put there since is left alone. With a held root the name is looked at, and a name with no handle opened to be marked, beneath that root — never by a path looked up again (`tf-2g`'s rule). Its failure carries the left-in-place fact by the entry's EXACT name.
- Without `--resume` nothing changes: the partial is removed, as `tf-2g` removes it.
- **No flush is added or removed.** A resumed file's own writer, and its flush before its length (`tr-t3b`), are untouched; a kept partial is what `tr-t3c` expects — its data, then a hole.
- **The sentence a cut prints was false wherever the partial had been removed** ("partial data at the destination is preserved"). It claims nothing of the partial now: with `--resume`, "affected file: X — the same command with --resume sends only what is still missing of it"; without, "… re-run the same command to copy it again".
- **Measured again by the agent on the tree it brought across**: sixteen cases — push and pull, both carriers, cut and cancelled in mid-file, with and without `--resume`: all eight with it leave the file one byte longer than its source and the next `--resume` reuses what landed; all eight without it remove it.

## Guard proof
- Seven units (`sink::resume_cut_tests`, every system but one): dropped in mid-file; failed by its source; a failed tail kept with `--resume` and removed without; removed under `--ignore-existing`; a file put at the name left alone; `two_names_of_one_text_each_keep_their_own_partial` (Linux); `a_kept_partial_is_marked_beneath_its_held_root_never_through_a_link` (each way a destination reaches a place).
- Real binaries (`crates/blit-cli/tests/resume_cut_partial.rs`, Unix; the relay cuts at a byte count, never at a time): a push cut, a pull cut (with the sentence), a push cancelled, a pull cancelled, and removed without `--resume`.
- The agent's mutations (never kept; kept under `--ignore-existing`; a drop removes; a retraction removes; a failed tail removes; no identity check; not marked; always kept; the old sentence; the command ignoring `--resume`; a failure named by its text; a keep with no held root) — each red.
- The working agent's own, on the stack that lands: a cut write's partial removed whatever `--resume` says — five of the seven units and four of the five runs with the real binaries red. Restored: green.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`, `transfer_session/mod.rs`; `crates/blit-cli/src/transfers/remote.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **Small files that travel batched together are still removed** when their batch ends early, with `--resume` too.
- On Windows a writer with no handle and no identity for its file does not mark it (by reading; not run).
- The two sentences are the agent's words, read and kept by the working agent.
