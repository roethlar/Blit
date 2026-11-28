# dest-link-out-ends-run: an entry whose destination leads out of it, or cannot be looked up, fails as itself and the rest is copied

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix dest-link-out-ends-run`)
**Reviewer**: none — found by the consistency sweep (the ledger's F4), measured by the working agent 2026-11-27; fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit copy src/ dst/` where `dst/f.txt` is a link to a file outside `dst`: exit 1, `session PROTOCOL_VIOLATION: manifest path 'f.txt' escapes the destination root`, and `g.txt`, which has nothing wrong with it, is not copied. And, met by the agent that fixed the alias findings: with `dst/entry` a chain of 43 links, `blit copy --retries 0 src/ dst/` ends the same way.

## Intake
Admitted. One survivable entry ends a run (D-2026-07-09-1). The link must not be written through — that is right — but it is one file's failure.

## What
- The containment check's refusal for what the destination HOLDS is a kind of its own (`path_safety::Uncontained`): the entry leads outside (naming the link — the first part of its path that resolves outside), or it cannot be looked up (any error of the lookup but "not there": too many links, a directory that may not be searched). **What is refused is exactly what was refused.**
- The destination's comparison tells that kind by its type, never its words, and fails the entry — by its exact name, never granted, so nothing is written there or through it — and goes on with the rest: the run exits 2. One comparison serves every route and `--resume`.
- The words are an operator's and never show a path outside the destination: "`f.txt` at the destination is a link that leads outside the destination; nothing is written through it. Remove the link, or copy to the place it leads to, and copy again".
- A manifest path that is itself hostile (`..`, an absolute path) is the peer's doing and stays a protocol violation that ends the session.
- **`mirror`**: the entry fails, its link is kept — the name is the source's, and a failed entry is shielded (cr-r50-1) — what the link points to is untouched, and the rest is mirrored.

## The merge with cr-r50-4
Both changed the same match in the destination's comparison. Merged by the working agent: an entry that cannot be compared (cr-r50-4) is passed over and recorded as before; an entry refused is told by its type; neither is asked for.

## Guard proof
- `path_safety::uncontained_tests` (three, Unix): a link at the file, a link at a directory on the way, a new file below a linked directory — each "leads outside", at the link; a chain of 43 links — "cannot be looked up"; hostile paths are neither. `transfer_session::tests::the_diff_refuses_an_entry_behind_a_link_out_and_no_other` (Unix). With the real binaries on four routes, `crates/blit-cli/tests/dest_link_out.rs` (Unix; four: copy, `--resume`, mirror, the chain): exit 2 and no protocol violation; the failed names read from `--json`; the words; the other files copied; the links still links; what they lead to byte for byte as it was.
- The agent's mutations: the refusal made a protocol violation again — all four and the unit red, with the measured message; "cannot be looked up" made a plain error again — the chain guards alone red. The working agent's own, on the rebased tree: an entry's refusal ending the session again — the four red; restored, green with the neighbouring binaries.

## Files changed
- `crates/blit-core/src/path_safety.rs`, `transfer_session/mod.rs`; `crates/blit-cli/tests/dest_link_out.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- ~~A link that appears between the comparison and the write still ends the session~~ — closed by `tf-2b` (2026-11-28): every writer fails that entry alone. What was left — off Linux the write after the writer's own check was made by name — is closed by `tf-2e` (2026-11-28) for every writer of a session on every Unix; it stands for macOS's copy between two local folders and for Windows.
- The kind does not cross the wire: the initiator sees one more failed file, and with the default `--retries 1` such an entry is tried once more and fails again. (Whether retries should pass it over goes with the consistency sweep's question on a failure's kind in `--json`.)
- A peer of the build before, as the destination, still ends the run on such a link; no message changed, and the next raise names this rule.
- Unix guards only; the rule compiles for Windows and was not run there.
