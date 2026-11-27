# openat2-walk-raced: a file fails with "Resource temporarily unavailable" because something else renamed a file

**Severity**: MEDIUM — a file's failure for no fault of the file; the run says so (exit 2) and its retry pass most likely delivers it.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix openat2-walk-raced`)
**Reviewer**: none — found by this session's own gate, 2026-11-27, and fixed by the working agent (a small change that stood in the gate's way; D-2026-11-27-6 gives large jobs to agents); for the next openreview.

## Evidence
The gate at the head of the cr-r50 batch, suite on tmpfs, while four other suites ran on the machine: 2333 passed, 1 failed — `copy::file_copy::mode_tests::a_link_the_kernel_will_not_follow_is_not_followed`: `no openat2: false: /tmp/…/dst/sticky/dlink/leaf: to make: Resource temporarily unavailable (os error 11)`. openat2(2): with `RESOLVE_BENEATH` the kernel returns `EAGAIN` when it "could not ensure that a `..` component didn't escape (due to a race condition)" — a rename or a mount anywhere on the system during the walk — and "callers may choose to retry". `openat2_beneath` (`crates/blit-core/src/copy/file_copy/mod.rs`) returned it at once; its four callers open a destination file, find its directory and make what is missing.

## Intake
Admitted. Not a guard's fault: any destination path the kernel walks through a `..` — a link whose text has one — fails so on a machine where something is renaming files, which a busy machine always is. One survivable moment must not fail a file.

## What
- A walk the kernel answers `EAGAIN` is asked again, up to 64 times with a yield between; an answer that persists is still returned, so the wait is bounded. Nothing else of the walk changes: the kernel still refuses any way out, and no walk falls back to a weaker one because it was raced.

## Guard proof
- `copy::file_copy::mode_tests::a_walk_a_rename_raced_is_asked_again` (Linux; a seam answers the next N walks as raced, the call itself not made): three raced walks, then opened; raced without end, the kernel's answer after exactly 65 walks.
- The asking-again set to none: red ("each raced walk was asked again", 2 left of 3). Restored: green, with the rest of `file_copy` (83).

## Files changed
- `crates/blit-core/src/copy/file_copy/mod.rs` (`openat2_beneath`, the seam `OPENAT2_RACED`, `WALKS_ASKED_AGAIN`).

## Known gaps
- The real race is not reproduced by a guard: it needs a rename landing inside the kernel's walk. The seam stands for it.
- `EAGAIN` from an open made without waiting has one other source — a lease another process holds on the file: that is asked again 64 times too (microseconds) and then returned as before.
- Linux only; other systems have no such walk.
