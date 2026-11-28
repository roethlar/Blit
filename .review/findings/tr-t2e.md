# tr-t2e: a summary with every list full still fits its frame

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T2 (a later retry): a summary with eve…`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
The agent that built `tr-t2c` measured a summary with every bounded list at its ceiling at about 3.8 MiB, against the 4 MiB a message may be. Nothing guarded that total: the two guards there were filled the failures list only. A summary that does not decode ends a whole run at its last message.

## What
- **A guard on the whole message**, with every list that grows with a run full at once — failures, failed paths with their raw twins and unread marks, left in place and its raw twins, removed, clashes, places — each made by the producer the session uses, every name at the path bound with a twin that is not text and a reason of 64 KiB: the whole `TransferFrame` and the whole `DelegatedPullProgress` must come to no more than 4 MiB less 512 KiB. The summary is written out field by field, so a field added to the message stops the guard compiling until it says how large the field can grow.
- **Measured before**: 3,887,760 and 3,887,802 bytes — 299 KiB to spare. **Two budgets lowered to leave the room**: the places list from 256 KiB to 128 KiB, the clash list from 512 KiB to 384 KiB; both now count each entry at its exact cost (`sink::listed_entry_cost`), so a list of small entries carries more than before in fewer bytes. **Measured now**: 3,625,224 and 3,625,266 bytes — 569,080 to spare.
- **What the shorter lists cost**: some 5,200 places that held the entry's own file fit, or some 32,000 empty ones; a failed file past the cut has no recorded place, so a later retry leaves it failed if something stands at its name (an empty place is still made). Some 8,700 clashes of two 20-byte names fit; past the cut a clash is still counted and listed among the failed paths, `--json` says the list was cut, and a `move`'s refusal names in full only the clashes the list carries.

## Guard proof
- `delegated_summary::tests::a_summary_with_every_list_full_fits_its_frame_with_room_to_spare` — every system. It asserts each list really was cut by its own bound.
- The agent's mutations: the clash budget back at 512 KiB (red: 3,756,464 bytes); the failed-paths budget 64 KiB larger (red). The working agent's own, on the rebased tree: the places list given its 256 KiB back — red. Restored: green.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`, `delegated_summary.rs`.

## Known gaps
- The destination copies the source's ticket into the summary without a bound of its own; only a peer that misbehaves could make it large.
- The 512 KiB to spare is this guard's number: the two changes that follow (T3, the manifest's keys) must keep it.
