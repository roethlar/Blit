//! Durable backing store for the `GetState.recent[]` ring.
//!
//! `rec-1` of the recent-persistence feature. The daemon's recent-runs
//! ring ([`crate::active_jobs::ActiveJobs`]) is otherwise in-memory only
//! (lost on restart). This module persists it to a dedicated JSONL file
//! so the TUI's F2 recent list survives daemon restarts.
//!
//! **Separation from planner telemetry.** The recents store lives in its
//! own file, `recents.jsonl`, alongside but entirely separate from
//! `perf_local.jsonl` (the planner's history feed in
//! [`blit_core::perf_history`]). A future `ClearRecent` (rec-2) wipes
//! `recents.jsonl` only — the planner's telemetry is never touched.
//!
//! **Format & durability.** One [`TransferRecord`] per line, oldest
//! first (the ring's own order). The file is rewritten in full on each
//! update — the ring is bounded ([`crate::active_jobs::DEFAULT_RECENT_LIMIT`]),
//! so the file stays small — via a temp file of the write's own and an
//! atomic rename, so neither a crash mid-write nor a second writer at once
//! (two daemons sharing a folder) can leave a torn file. Loading is tolerant: a missing
//! file yields an empty ring, and an unparseable line is skipped rather
//! than failing the daemon (a hand-edited or partially-migrated file
//! must never prevent startup).

use crate::active_jobs::TransferRecord;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Filename of the recents store, inside the daemon's state directory
/// ([`blit_core::config::daemon_state_dir`]) next to `perf_local.jsonl`.
const RECENTS_FILE: &str = "recents.jsonl";

/// Absolute path to the recents store — `daemon_state_dir()/recents.jsonl`.
/// Same directory as the daemon's `perf_local.jsonl` and job logs, separate
/// file. tests-write-real-config (H16): it was the user's configuration
/// folder whatever state directory the daemon had — a daemon given one kept
/// everything there but this, and every test daemon wrote its transfers
/// into the developer's own folder.
pub fn recents_path() -> eyre::Result<PathBuf> {
    Ok(blit_core::config::daemon_state_dir()?.join(RECENTS_FILE))
}

/// Load up to `limit` most-recent records from `path`, oldest first.
///
/// Tolerant by design: a missing file (or empty file) yields an empty
/// `Vec`, and any line that fails to parse as a [`TransferRecord`] is
/// skipped. Never returns an error for a malformed store — recents are
/// informational and must not block daemon startup. Only the last
/// `limit` records are kept (matching the ring's eviction policy), so a
/// file that grew beyond `limit` from an older build is trimmed on load.
///
/// recents-load-one-bad-byte: the file is read as bytes and taken line by
/// line, and a line that is not text is passed over like any other line
/// that is no record, the lines around it kept, in order. It was read as
/// one string: one byte that was not UTF-8 anywhere failed the read and
/// emptied the list, and the next write replaced the store from it.
pub fn load(path: &Path, limit: usize) -> Vec<TransferRecord> {
    let contents = match std::fs::read(path) {
        Ok(c) => c,
        // Missing file is the common first-run case; any other read
        // error (permissions, etc.) degrades to "no recents" rather
        // than failing startup.
        Err(_) => return Vec::new(),
    };
    let mut records: Vec<TransferRecord> = contents
        .split(|&byte| byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<TransferRecord>(line).ok())
        .collect();
    if limit == 0 {
        return Vec::new();
    }
    if records.len() > limit {
        // Keep the newest `limit` (records are oldest-first).
        records.drain(0..records.len() - limit);
    }
    records
}

/// Atomically rewrite `path` with `records` (oldest first), one JSON
/// object per line. Writes to a sibling temp file then renames over the
/// target, so a reader (or a crash) never observes a partially-written
/// store. Creates the parent directory if needed.
///
/// recents-shared-temp-name: the temp file is this write's own —
/// `.recents.jsonl.<random id>.tmp`, made new, never opened over another's
/// — and is removed if the write fails, as each run record is written
/// (cr-jl3a-2, `blit_core::job_record::write_document`). Every write
/// went through one fixed name, `recents.jsonl.tmp`: two daemons sharing
/// a folder wrote into one file at once and renamed it into place torn,
/// and a write that failed left it behind. Two writers at once now each
/// put a whole file in place, the last one standing.
pub fn write_atomic(path: &Path, records: &[TransferRecord]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = staged_path(path)?;
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        for record in records {
            // `to_vec` can only fail on a non-string map key or a
            // custom Serialize that errors; TransferRecord has neither,
            // so this is effectively infallible. Map it to io::Error
            // rather than unwrap so a future field change surfaces
            // cleanly instead of panicking the writer task.
            let line = serde_json::to_vec(record)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            file.write_all(&line)?;
            file.write_all(b"\n")?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// recents-shared-temp-name: a temp file of this write's own, beside
/// `path`: `.<file name>.<random id>.tmp`.
fn staged_path(path: &Path) -> std::io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} names no file", path.display()),
        )
    })?;
    let mut staged = std::ffi::OsString::from(".");
    staged.push(name);
    staged.push(format!(".{}.tmp", blit_core::job_log::new_run_id()?));
    Ok(path.with_file_name(staged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active_jobs::{ActiveJobKind, TransferRecord};

    fn rec(id: &str) -> TransferRecord {
        TransferRecord {
            transfer_id: id.to_string(),
            kind: ActiveJobKind::Pull,
            peer: "peer".to_string(),
            module: "mod".to_string(),
            path: "path".to_string(),
            start_unix_ms: 1,
            duration_ms: 2,
            bytes: 3,
            files: 4,
            tcp_fallback_used: true,
            ok: true,
            error_message: String::new(),
            files_failed: 0,
            run_id: String::new(),
            entries_deleted: 0,
            cancelled: false,
            directories_made: 0,
            links_made: 0,
            failed_by_kind: None,
            not_carried: Default::default(),
        }
    }

    #[test]
    fn load_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        assert!(load(&path, 50).is_empty());
    }

    #[test]
    fn write_then_load_round_trips_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        let records = vec![rec("a"), rec("b"), rec("c")];
        write_atomic(&path, &records).unwrap();
        let loaded = load(&path, 50);
        let ids: Vec<_> = loaded.iter().map(|r| r.transfer_id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn load_skips_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        let good = serde_json::to_string(&rec("good")).unwrap();
        std::fs::write(&path, format!("{good}\nnot json\n\n{good}\n")).unwrap();
        let loaded = load(&path, 50);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.iter().all(|r| r.transfer_id == "good"));
    }

    /// recents-load-one-bad-byte: a store with one line in its middle that
    /// is not text keeps every other record, in order — through a load, and
    /// through the next write, as the daemon makes it: the ring it loaded,
    /// one transfer more, written back. Read as one string, the store was
    /// all or nothing: one byte that was not UTF-8 emptied the list, and the
    /// next write replaced the store from that empty list.
    #[test]
    fn a_line_that_is_not_text_keeps_every_other_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        let line = |id: &str| serde_json::to_vec(&rec(id)).unwrap();
        let mut bytes = Vec::new();
        for id in ["a", "b"] {
            bytes.extend(line(id));
            bytes.push(b'\n');
        }
        // A record with one byte in it that is not UTF-8.
        let mut bad = line("bad");
        let at = bad.iter().position(|&b| b == b'b').unwrap();
        bad[at] = 0xFF;
        bytes.extend(bad);
        bytes.push(b'\n');
        for id in ["c", "d"] {
            bytes.extend(line(id));
            bytes.push(b'\n');
        }
        std::fs::write(&path, bytes).unwrap();

        let ids = |records: &[TransferRecord]| -> Vec<String> {
            records.iter().map(|r| r.transfer_id.clone()).collect()
        };
        let mut ring = load(&path, 50);
        assert_eq!(ids(&ring), ["a", "b", "c", "d"], "through a load");

        ring.push(rec("e"));
        write_atomic(&path, &ring).unwrap();
        assert_eq!(
            ids(&load(&path, 50)),
            ["a", "b", "c", "d", "e"],
            "through the next write"
        );
    }

    #[test]
    fn load_old_record_without_progress_fields_defaults_to_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        let mut old = serde_json::to_value(rec("old")).unwrap();
        let old = old.as_object_mut().unwrap();
        old.remove("files");
        old.remove("tcp_fallback_used");
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&old).unwrap())).unwrap();
        let loaded = load(&path, 50);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].files, 0);
        assert!(!loaded[0].tcp_fallback_used);
    }

    #[test]
    fn load_trims_to_limit_keeping_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        let records = vec![rec("a"), rec("b"), rec("c"), rec("d")];
        write_atomic(&path, &records).unwrap();
        let loaded = load(&path, 2);
        let ids: Vec<_> = loaded.iter().map(|r| r.transfer_id.as_str()).collect();
        assert_eq!(ids, ["c", "d"], "keeps the newest `limit`, oldest-first");
    }

    #[test]
    fn load_zero_limit_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        write_atomic(&path, &[rec("a")]).unwrap();
        assert!(load(&path, 0).is_empty());
    }

    #[test]
    fn write_atomic_replaces_existing_and_leaves_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        write_atomic(&path, &[rec("old1"), rec("old2")]).unwrap();
        write_atomic(&path, &[rec("new")]).unwrap();
        let loaded = load(&path, 50);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].transfer_id, "new");
        assert_eq!(
            entries_of(dir.path()),
            ["recents.jsonl"],
            "temp file is renamed away, not left behind"
        );
    }

    /// The names in `dir`, sorted.
    fn entries_of(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// recents-shared-temp-name: many writers at once — as two daemons
    /// sharing a folder are — each rewriting the store with a ring of its
    /// own, while each reads it back after every write. Every read, and
    /// the file afterwards, is one writer's whole ring, every line whole;
    /// no temp file is left. Through the one fixed temp name the writers
    /// wrote into one file at once: torn lines, rings mixed, renames that
    /// found nothing to rename.
    #[test]
    fn writers_at_once_never_tear_the_store() {
        const WRITERS: usize = 8;
        const WRITES: usize = 40;
        const RING: usize = 40;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        // A ring of writer `w`'s own: every record names it, and its place.
        let ring = |w: usize| -> Vec<TransferRecord> {
            (0..RING).map(|i| rec(&format!("w{w}-{i}"))).collect()
        };
        // Whether `text` is one writer's whole ring, line by line.
        let whole = |text: &str| -> bool {
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() != RING {
                return false;
            }
            let Some(writer) = serde_json::from_str::<TransferRecord>(lines[0])
                .ok()
                .and_then(|first| first.transfer_id.split('-').next().map(str::to_owned))
            else {
                return false;
            };
            lines.iter().enumerate().all(|(i, line)| {
                serde_json::from_str::<TransferRecord>(line)
                    .is_ok_and(|record| record.transfer_id == format!("{writer}-{i}"))
            })
        };
        let failures = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for w in 0..WRITERS {
                let (path, failures, ring) = (&path, &failures, ring(w));
                scope.spawn(move || {
                    for _ in 0..WRITES {
                        if let Err(error) = write_atomic(path, &ring) {
                            failures.lock().unwrap().push(format!("write: {error}"));
                            continue;
                        }
                        match std::fs::read_to_string(path) {
                            Ok(text) if whole(&text) => {}
                            Ok(text) => failures.lock().unwrap().push(format!("torn: {text:?}")),
                            Err(error) => failures.lock().unwrap().push(format!("read: {error}")),
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().unwrap();
        // On Windows a rename may be refused while another replaces the
        // same file; such a write fails whole, its temp file removed, and
        // the store stays the other's. Anywhere, nothing is ever torn.
        let failed: Vec<_> = failures
            .iter()
            .filter(|failure| cfg!(unix) || !failure.starts_with("write: "))
            .collect();
        assert!(
            failed.is_empty(),
            "{} of {} writes went wrong, the first: {}",
            failed.len(),
            WRITERS * WRITES,
            failed[0]
        );
        assert!(whole(&std::fs::read_to_string(&path).unwrap()));
        assert_eq!(load(&path, RING).len(), RING);
        assert_eq!(
            entries_of(dir.path()),
            ["recents.jsonl"],
            "no temp file is left"
        );
    }

    /// recents-shared-temp-name: a write that fails leaves no temp file —
    /// here its rename, over a directory where the store should be.
    #[test]
    fn a_write_that_fails_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"x").unwrap();
        write_atomic(&path, &[rec("a")]).expect_err("a directory stands there");
        assert_eq!(entries_of(dir.path()), ["recents.jsonl"]);
    }
}
