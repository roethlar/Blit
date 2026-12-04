# ci-claim-outlives-file: a claim ends with the file it names

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-claim-outlives-file: a claim ends with the file it na…`)
**Reviewer**: none — CI's Linux job, run 46295765580 (`99032534`); reproduced and fixed by an Opus 5.5 agent, which was stopped by the owner before its report: the commit and its message are its; checked and landed by the working agent; for the next openreview.

## Symptom
CI, Linux, run 46295765580: `the_removed_set_reaches_the_summary_past_the_report_cap` — "the removed set is exact": 44 where 70; `in_stream_read_error_mid_body_is_retracted_and_reported` and two more — "exactly the faulted file fails": 2 where 1. All pass on this machine.

## Cause
TRANSFER_RULINGS T2 claims each destination file a run writes by its device and file number. A failed write that removed the file it had claimed kept the claim. ext4 and XFS give a freed number to the next file made: on CI's runner that next file, another entry's, met the stale claim and failed as "not copied: B is the same file as A at the destination". tmpfs and Btrfs never give a number back — which is why two hundred gates here never saw it.

## What a user met
Copying to ext4 or XFS, whenever one file's write failed after the file was made — a source read error, a file that changed size during the copy, a failed metadata tail: another file of the run then failed under a false reason, was not retried (a clash never is), and an empty file was left at its name, unreported.

## Fix
The settling of a failed write ends the claim where its removal takes the file's last name: it counts the names before the removal (through the write's handle, else by a look at the name). The same where the file is already gone from the name, and where a made file is removed because it could not be cut to length.

## Guard proof
- As CI saw it, on a FUSE passthrough that gives numbers back as ext4 does (the agent's): before, the removed-set test failed 20 of 20 and the in-stream tests in 15 of 20 runs; after, 20 of 20 pass; the control, passing real numbers through, passed both before.
- Guards that fail on any filesystem with the releases taken out: `a_retracted_record_gives_its_files_number_back_with_the_file`, `a_local_copy_removed_after_its_tail_failed_gives_its_files_number_back`, `a_run_holds_no_claim_on_a_file_it_removed`.
- **The working agent's own**: three mutations on the commits stacked on master, each run alone and put back from a kept copy. Red: a failed write's removal of its file's last name leaving the claim (`a_local_copy_removed_after_its_tail_failed_gives_its_files_number_back`, `a_retracted_record_gives_its_files_number_back_with_the_file`, `a_run_holds_no_claim_on_a_file_it_removed`). **Green, each alone**: the claim kept for a file already gone from its name — in the record's own settling (`gone`) and in the write's — the two other places the fix ends a claim.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2965 passed over 93 binaries where master's was 2959 over 93.
- What CI must show: the four tests pass on Linux.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`, `copy/file_copy/mod.rs`, `transfer_session/local.rs`.
- `CHANGELOG.md`.

## Known gaps
- The fifth Linux failure (`the_summary_after_ctrl_c_starts_on_a_line_of_its_own`: the process died of the signal where exit 130 is expected) is not this, and was not reached.
- **The local gate could not have seen this**: neither tmpfs nor Btrfs gives a file number back. A gate run on ext4 or XFS would have (ledger F114).
- **Two of the three places a claim now ends have no guard of their own** (the working agent's mutations, above): a file found already gone from its name, in the record's own settling and in the write's. Ledger F115.
- Stacked on master, the guards' helper `sink_with_claims` is gated to Unix as its users are (the Windows lint called it dead code) — the working agent's one line.
