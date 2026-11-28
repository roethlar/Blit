# send-worker-cause-lost: a failed send worker's cause could be dropped and the session told only that the pipeline was missing

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix send-worker-cause-lost: a send pipeline's failure is kep…`)
**Reviewer**: none — found by the working agent's gate (a whole-suite run under load) and fixed by the working agent, small and alone; for the next openreview.

## Symptom
Seen once, 2026-11-28, in the landing gate of `diff-resolve-uncached` — in the suite's third run, where case folds, on a machine another agent's suite was loading (load about 30): `transfer_session::tests::a_source_whose_own_send_worker_fails_is_named_at_both_ends_in_both_layouts` failed with the source's end saying `DATA_PLANE_FAILED: data-plane send pipeline handle missing after payload queue closed` where it must name what failed (`injected send worker fault`). The same gate's runs on tmpfs and on Btrfs passed. Run alone it did not fail in 180 runs — 60 plain and 30 where case folds, with the speed fix and without it — so nothing of that fix is in it.

To a user: a transfer whose sending side failed — a file it could not read, a socket given up at the stall limit — could end with those words in place of the cause. The kind stays `DATA_PLANE_FAILED`; but the cause's I/O kind went with it, and that is what `--retry` reads to tell a transient failure: such a run was then not retried.

## Cause
cr-r49-3 made the whole of the source's send half race one signal — a send worker failed (`SourceDataPlane::worker_failed`) — and joined the send pipeline where it is held, so that a join the session stops waiting for leaves the pipeline for the next asker. But the asker whose join COMPLETES was given the failure and the slot was left empty. That asker is one step of the send half (the queue's error path, the seal's), and it carries the failure across its next wait. Where the race against the signal is decided during that wait, the send half is dropped with the failure in its hand, the session asks the plane again (`stopped_error`), finds the slot empty, and reports the symptom. cr-r49-3's guard covered the join dropped before it completes, not after.

## Fix
- The slot keeps what a joined pipeline ended with (`HeldPipeline { running, failed }`): set under the lock, before the asker is given it.
- Every later asker is given the same cause — the fault itself, with its kind, its I/O kind and its path — by `stopped_error`, by the queue's error path, and by a seal that fails after the join (which told the seal's own symptom).
- A pipeline that ended cleanly keeps nothing, and asked again is still said to be gone.

## Guard proof
- `transfer_session::data_plane::tests::a_cause_given_to_an_asker_the_session_stopped_waiting_for_is_given_again`: the first asker joins a failed pipeline, is given its cause, and is dropped; asked again, twice, the plane gives the worker's own error with its I/O kind and its words; a seal that fails after the join gives it too; a clean end keeps nothing.
- **The working agent's mutations**, each run alone and restored: the failure not kept where the pipeline was held — red (`a_cause_given_to_an_asker_the_session_stopped_waiting_for_is_given_again`: asked again, the plane said the pipeline was missing); a seal that fails after the join told as the seal's — red (the same guard's second part). With the fix back, the 36 tests of the data plane are green.
- Linux: the whole suite on tmpfs, on Btrfs and where case folds, with `diff-resolve-uncached` on top (its gate is this one's).

## Files changed
- `crates/blit-core/src/transfer_session/data_plane.rs`.
- `CHANGELOG.md`.

## Known gaps
- **The race itself is not driven by a test**: no seam stands between the asker's join and its next wait, and the session-level test that showed it does so once in hundreds of runs, under load. The guard holds the slot to its rule.
- `SourceDataPlane::finish` still expects to be the one that joins the pipeline (it is not reached after a worker's failure).
- Windows and macOS: compiled and linted only; nothing here is conditional.
