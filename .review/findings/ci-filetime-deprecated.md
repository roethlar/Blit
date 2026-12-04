# ci-filetime-deprecated: file times are set and read with the standard library

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-filetime-deprecated: file times are set and read with…`)
**Reviewer**: none — found by CI on every system after the owner's `Cargo.lock` update (run 46923236937, `b9cf859c`); fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
CI's Check & Format, run 46923236937 (`b9cf859c`, the owner's `Cargo.lock` update): 76 errors, `use of deprecated function filetime::set_file_mtime` (48), `FileTime::from_last_modification_time` (19), `set_file_handle_times` (8), `set_symlink_file_times` (1). Most are in tests. Master itself no longer passed its own gate.

## Fix
- Every call uses the standard library: `fs::set_times`, `fs::set_times_nofollow`, `File::set_modified`, `Metadata::modified`, and `wire_metadata::{system_time_of, unix_seconds}` for the conversions. No `#[allow(deprecated)]`, no pinned version.
- `filetime` is removed from all three crates' `Cargo.toml` (it stays in the lock as `tar`'s own dependency).
- What each replacement keeps, read from the standard library's source (1.100.1) for Linux, Apple and Windows: a time set on a link stays on the link (`AT_SYMLINK_NOFOLLOW`, `FSOPT_NOFOLLOW`, `FILE_FLAG_OPEN_REPARSE_POINT`); a call through a handle stays on the handle; setting only the modification time leaves the access time alone; nanoseconds (100 ns on Windows); a directory still works on Windows.
- Two differences, both where the old call FAILED and the new one works: a file of mode 000 (run here), and a read-only file on Windows (argued from the source: the old call asked for `GENERIC_WRITE`, the new one for `FILE_WRITE_ATTRIBUTES`).
- `blit_core::remote::transfer::tar_safety::ExtractedFile::mtime` is now `Option<std::time::SystemTime>`.

## Guard proof
- The agent's probe, here on Btrfs: `filetime` 0.2.29 beside each replacement on twin files at five times (three days before 1970 with a fraction, 2^31 s, the year 2096 with a nanosecond, a time with nine digits of fraction, zero), through a link, on a link, on a directory, through a handle, modes 444, 222 and 000, a missing path and a dangling link: the same times and results but for mode 000.
- The existing guards of times at both ends of the range and of nanoseconds (`same_size_another_time`, the walk's, `ls`'s).
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, nothing excused; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2885 passed over 91 binaries, as before the lock update. Windows and macOS: compiled and linted, not run; CI after the next push is the proof there.

## Files changed
- 42 files across the three crates (most of them tests), the three `Cargo.toml`, `Cargo.lock`.

## Known gaps
- **Building blit now needs Rust 1.99 or later** (the standard library's `set_times` family). Nothing blit promises is raised — the README says the current stable toolchain, CI uses it — but a packager's older `rustc` no longer builds it.
- Windows and macOS: by reading the standard library; not run.
