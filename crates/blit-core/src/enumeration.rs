use eyre::{bail, Context, Result};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::fs_enum::{FileEntry, FileFilter};

/// Describes the kind of entry returned by the enumerator.
#[derive(Debug, Clone)]
pub enum EntryKind {
    File { size: u64 },
    Directory,
    Symlink { target: Option<PathBuf> },
}

/// One non-root WalkDir error suppressed during enumeration.
/// Surfaced via [`EnumerationOutcome`] so destructive follow-ups
/// (mirror-deletion, move) can refuse to act on an incomplete scan.
#[derive(Debug, Clone)]
pub struct SuppressedScanError {
    /// Path from the WalkDir error if it was attached, else
    /// `"<unknown>"`. Best-effort and not necessarily a clean
    /// relative path.
    pub path: String,
    /// IO error kind (PermissionDenied, NotFound, etc.) if the
    /// underlying WalkDir error wrapped one. WalkDir's loop and
    /// recursion errors do not carry an IO kind.
    pub kind: Option<std::io::ErrorKind>,
    /// Human-readable error message from WalkDir.
    pub message: String,
    /// unreadable-dir-exit-0: the entry the error is about, as its path
    /// below the walk's root — exact, never a rendering — when the error
    /// names one there. `None` when it names none: walkdir reports a
    /// listing that failed partway without the directory it was reading.
    pub relative_path: Option<PathBuf>,
    /// What went wrong, for people: the I/O error alone when there is one
    /// (`message` repeats the path, spelled as the walk was given it).
    pub cause: String,
    /// scan-entry-look-ends-run: the error is an entry's own look — its
    /// `lstat`, after a listing that named it — and not a directory's
    /// listing: what the entry is is not known, it is on no manifest, and,
    /// were it a directory, nothing below it was seen. A fact of where the
    /// error arose, never read from `message`.
    pub of_entry: bool,
}

impl SuppressedScanError {
    /// scan-entry-look-ends-run: `rel`'s own look (at `path`) failed.
    fn look_failed(
        rel: &Path,
        path: &Path,
        kind: Option<std::io::ErrorKind>,
        error: String,
    ) -> Self {
        Self {
            path: path.display().to_string(),
            kind,
            message: format!("{}: {error}", path.display()),
            relative_path: Some(rel.to_path_buf()),
            cause: error,
            of_entry: true,
        }
    }
}

/// Outcome of a [`FileEnumerator::enumerate_local_streaming_capturing`]
/// run. `suppressed_errors` is empty on a fully clean walk; non-empty
/// means at least one subtree was skipped (most commonly because of
/// EACCES / ENOENT during traversal). Callers must NOT use the
/// resulting header set to drive destructive destination work
/// without first inspecting this field.
#[derive(Debug, Default, Clone)]
pub struct EnumerationOutcome {
    pub suppressed_errors: Vec<SuppressedScanError>,
    /// cr-r49-4: each entry a retry's list reads again
    /// (`FileFilter::files_from_unread`) that this walk looked at — a
    /// directory it came to, a file whose look it took — whether or not the
    /// rules then took it. A directory's own listing was read whole unless
    /// one of `suppressed_errors` names it; what lies below it is accounted
    /// for by its own entries. Empty on any other walk.
    pub reread_seen: Vec<PathBuf>,
}

/// cr-g3fix6-2: the entries a source walk pruned because an exclude named
/// them — one relative path per pruned directory (never opened, so nothing
/// below it is listed) and one per pruned file or symlink, in POSIX form,
/// spelled as the source stores it. A mirror that deletes only within its
/// filter's scope sends them to its destination, whose deletion pass keeps
/// the entry its own filesystem pairs with each spelling (`aSS` for `aß`
/// on APFS, NFC `É` for an NFD `é`) — a pairing no reading of the
/// exclude's text can reproduce. Recorded by a walk whose filter carries
/// it ([`FileFilter`]'s `pruned`); the session attaches one to the exclude
/// rules alone (`FilteredSource::recording_pruned`), so every path in it
/// is one an exclude left out. A name that is not valid UTF-8 is not
/// recorded: the destination resolves a path by its text.
#[derive(Debug, Default)]
pub struct PrunedPaths(parking_lot::Mutex<Vec<String>>);

impl PrunedPaths {
    /// Record `rel`, a path below the walk's root.
    pub(crate) fn record(&self, rel: &Path) {
        if rel.as_os_str().is_empty() || crate::raw_name::raw_relative_bytes(rel).is_some() {
            return;
        }
        self.0
            .lock()
            .push(crate::path_posix::relative_path_to_posix(rel));
    }

    /// Every path recorded so far, leaving none behind.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock())
    }
}

/// Result of filesystem enumeration. `absolute_path` is the full path on disk,
/// `relative_path` is the path relative to the enumeration root, and
/// `metadata` always refers to the filesystem object (captured via
/// `metadata()` for files/dirs and `symlink_metadata()` for symlinks).
#[derive(Debug, Clone)]
pub struct EnumeratedEntry {
    pub absolute_path: PathBuf,
    pub relative_path: PathBuf,
    pub metadata: Metadata,
    pub kind: EntryKind,
}

/// Unified filesystem enumerator used by both local and remote paths. The
/// enumerator honours the same filtering logic as the CLI and can be configured
/// to follow symlinks or include them as standalone entries.
#[derive(Debug, Clone)]
pub struct FileEnumerator {
    filter: FileFilter,
    follow_symlinks: bool,
    include_symlinks: bool,
    excluded_subtree: Option<PathBuf>,
    /// The name a root that is ONE FILE is filtered under, when it is not
    /// that file's own ([`Self::answering_to`]).
    root_file_name: Option<std::ffi::OsString>,
}

impl FileEnumerator {
    pub fn new(filter: FileFilter) -> Self {
        Self {
            filter,
            follow_symlinks: false,
            include_symlinks: false,
            excluded_subtree: None,
            root_file_name: None,
        }
    }

    /// A root that is one file is filtered under `name` and not under its
    /// own (cr-ecm10-4). A copy of `Report.txt` to `Saved.bin` is one
    /// entry, which a list and every pattern know as `Report.txt`: the
    /// destination file is that same entry, whatever it is called on
    /// disk, and has to be asked about by that name or `check` looks for
    /// `Saved.bin` in a list that names `Report.txt`. `None`: its own
    /// name. A root that is a directory is not affected.
    pub fn answering_to(mut self, name: Option<std::ffi::OsString>) -> Self {
        self.root_file_name = name;
        self
    }

    /// Exclude a relative subtree (such as a nested destination directory)
    /// from traversal without recording it as a user `--exclude` in
    /// `pruned_paths`.
    pub fn with_excluded_subtree(mut self, excluded_subtree: Option<PathBuf>) -> Self {
        self.excluded_subtree = excluded_subtree.filter(|p| !p.as_os_str().is_empty());
        self
    }

    /// Configure whether symlinks should be followed during traversal.
    pub fn follow_symlinks(mut self, follow: bool) -> Self {
        self.follow_symlinks = follow;
        self
    }

    /// Configure whether symlinks should be returned as entries. When combined
    /// with `follow_symlinks`, only one of these should typically be enabled.
    pub fn include_symlinks(mut self, include: bool) -> Self {
        self.include_symlinks = include;
        self
    }

    /// Enumerate local filesystem entries beneath `root`, applying the
    /// configured filters.
    ///
    /// **Drops suppressed errors.** This is the convenience entry
    /// point for callers that already accept best-effort
    /// enumeration semantics. Anything destructive — mirror-delete,
    /// move-then-delete-source, or the daemon-side delete-list
    /// generation in pull_sync — MUST use
    /// [`enumerate_local_capturing`] instead and refuse the
    /// destructive follow-up when the outcome reports suppressed
    /// errors.
    pub fn enumerate_local(&self, root: &Path) -> Result<Vec<EnumeratedEntry>> {
        let (results, _outcome) = self.enumerate_local_capturing(root)?;
        Ok(results)
    }

    /// Same as [`enumerate_local`] but returns the
    /// [`EnumerationOutcome`] alongside the entries so destructive
    /// callers can detect an incomplete scan. R47-F3 closes the
    /// gap where `collect_pull_entries_with_checksums` (daemon
    /// pull_sync) used `enumerate_local` and then drove a
    /// delete-list build off the partial header set — an
    /// unreadable source subtree would translate into the matching
    /// client subtree being deleted.
    pub fn enumerate_local_capturing(
        &self,
        root: &Path,
    ) -> Result<(Vec<EnumeratedEntry>, EnumerationOutcome)> {
        let mut results = Vec::new();
        let outcome = self.enumerate_local_streaming_capturing(root, |entry| {
            results.push(entry);
            Ok(())
        })?;
        Ok((results, outcome))
    }

    /// Enumerate entries and invoke `visit` for each discovered item.
    ///
    /// **Suppressed errors**: non-root WalkDir errors (e.g.
    /// permission-denied on a child directory) are silently
    /// skipped to keep the scan resilient. Callers that need to
    /// know about these — most importantly anything driving
    /// mirror-deletion, where "not seen during scan" must NOT mean
    /// "delete from destination" — must use
    /// [`enumerate_local_streaming_capturing`] instead, which
    /// surfaces the suppressed paths so the caller can refuse
    /// destructive follow-up work.
    pub fn enumerate_local_streaming<F>(&self, root: &Path, visit: F) -> Result<()>
    where
        F: FnMut(EnumeratedEntry) -> Result<()>,
    {
        let outcome = self.enumerate_local_streaming_capturing(root, visit)?;
        // Drop the captured errors — any caller using this entry
        // point has already opted into "best-effort" semantics.
        let _ = outcome;
        Ok(())
    }

    /// Same as [`enumerate_local_streaming`] but returns an
    /// [`EnumerationOutcome`] enumerating any non-root errors that
    /// were suppressed during the walk. R46-F2 (data-loss): any
    /// caller that uses the resulting headers to drive
    /// destructive behavior on the *destination* (mirror-delete,
    /// move-then-delete-source) MUST inspect
    /// `outcome.suppressed_errors` and either refuse to delete or
    /// fail the operation — otherwise an unreadable source
    /// subtree would silently translate into the destination
    /// subtree being deleted.
    pub fn enumerate_local_streaming_capturing<F>(
        &self,
        root: &Path,
        mut visit: F,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry) -> Result<()>,
    {
        if !root.exists() {
            bail!("enumeration root does not exist: {}", root.display());
        }

        let filter = self.filter.clone_without_cache();
        let mut outcome = EnumerationOutcome::default();

        let mut walker = WalkDir::new(root)
            .follow_links(self.follow_symlinks)
            .into_iter();

        while let Some(next) = walker.next() {
            let entry = match next {
                Ok(e) => e,
                Err(err) => {
                    if err.depth() == 0 {
                        return Err(err.into());
                    }
                    // Non-root walkdir error: capture it so callers
                    // that drive destructive work can detect the
                    // incomplete scan. Pre-R46-F2 this `continue`
                    // silently dropped permission-denied
                    // subdirectories, and a follow-up
                    // mirror-deletion would treat the unscanned
                    // subtree as "absent at source" and delete the
                    // corresponding destination subtree.
                    let path_display = err
                        .path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    let io_kind = err.io_error().map(|e| e.kind());
                    let relative_path = err
                        .path()
                        .and_then(|at| at.strip_prefix(root).ok())
                        .filter(|below| !below.as_os_str().is_empty())
                        .map(Path::to_path_buf);
                    // unselected-vanished-blocks: a directory the run selects
                    // nothing at or below is no failure of it, read or not.
                    if let Some(below) = &relative_path {
                        if !filter.selects_below(below) {
                            filter.note_pruned(below);
                            continue;
                        }
                    }
                    let cause = err
                        .io_error()
                        .map_or_else(|| err.to_string(), ToString::to_string);
                    outcome.suppressed_errors.push(SuppressedScanError {
                        path: path_display,
                        kind: io_kind,
                        message: err.to_string(),
                        relative_path,
                        cause,
                        of_entry: false,
                    });
                    continue;
                }
            };

            let path = entry.path();

            if entry.depth() == 0 {
                // If the root is itself a regular file (not a directory),
                // emit it as an entry — otherwise single-file sources get
                // silently dropped. Directory roots are still skipped to
                // avoid emitting the root as a child of itself.
                if entry.file_type().is_file() {
                    let metadata = entry
                        .metadata()
                        .with_context(|| format!("stat file root {}", path.display()))?;
                    let size = metadata.len();
                    let mtime = metadata.modified().ok();
                    let rel = PathBuf::new();
                    // cr-ecm9-3: filtered under the file's OWN NAME, as a
                    // transfer of the same source filters it
                    // (`filter_manifest`). Asked about the empty path, a
                    // `--files-from` list never held it and a rule that
                    // names it never matched: `check` compared nothing —
                    // or everything — where `copy` did the opposite. The
                    // empty relative path is still what is emitted.
                    //
                    // cr-ecm10-4: or under the name it is told to answer
                    // to — a destination file compared with a source file
                    // of another name is the same one entry.
                    // By that name for a list AND for a pattern, which
                    // reads an entry's name off the path it is given.
                    let renamed = self
                        .root_file_name
                        .as_deref()
                        .map(|name| path.with_file_name(name));
                    let asked = renamed.as_deref().unwrap_or(path);
                    let named = asked.file_name().map(Path::new).unwrap_or(&rel);
                    // cr-ecm11-1: or because a retry's list holds the
                    // source itself — which only a root that IS a file
                    // answers to, here and nowhere below.
                    if filter.allows_root_file(Some(named), asked, size, mtime) {
                        visit(EnumeratedEntry {
                            absolute_path: path.to_path_buf(),
                            // Empty relative path so src_root.join(rel) === src_root
                            // and dest_root.join(rel) === dest_root.
                            relative_path: rel,
                            metadata,
                            kind: EntryKind::File { size },
                        })?;
                    }
                }
                continue;
            }

            let rel = relative_path(root, path);
            if let Some(excluded) = &self.excluded_subtree {
                if rel_starts_with_excluded(&rel, excluded) {
                    if entry.file_type().is_dir() {
                        walker.skip_current_dir();
                    }
                    continue;
                }
            }

            // cr-r49-4: an entry the list reads again, come to — said by the
            // walk, whatever it holds or the rules then make of it.
            let reread = filter.rereads() && filter.files_from_unread.contains(&rel);
            if entry.file_type().is_dir() {
                if reread {
                    outcome.reread_seen.push(rel.clone());
                }
                // audit-19: a pruned directory is skipped before walkdir
                // reads it, so nothing beneath it is ever opened.
                if !filter.allows_dir(&rel, path) {
                    filter.note_pruned(&rel);
                    walker.skip_current_dir();
                    continue;
                }

                // scan-entry-look-ends-run: a directory the walk listed and
                // could not look at is that directory's failure — nothing
                // below it is read — and the walk goes on. It ended the
                // whole scan, and the run with it.
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        // unselected-vanished-blocks: when the run selects
                        // something at or below it.
                        if filter.selects_below(&rel) {
                            outcome
                                .suppressed_errors
                                .push(SuppressedScanError::look_failed(
                                    &rel,
                                    path,
                                    err.io_error().map(std::io::Error::kind),
                                    err.io_error()
                                        .map_or_else(|| err.to_string(), ToString::to_string),
                                ));
                        } else {
                            filter.note_pruned(&rel);
                        }
                        walker.skip_current_dir();
                        continue;
                    }
                };

                visit(EnumeratedEntry {
                    absolute_path: path.to_path_buf(),
                    relative_path: rel,
                    metadata,
                    kind: EntryKind::Directory,
                })?;
            } else if entry.file_type().is_file() {
                // scan-entry-look-ends-run: a file the walk listed and could
                // not look at is that file's failure, when the rules that
                // read a name take it (its size and time are not known); the
                // walk goes on. It ended the whole scan. unselected-vanished-
                // blocks: the run's rules, not the walk's excludes alone.
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        if filter.allows_name(&rel, path)
                            && filter.selects_file(&rel, root, None, None)
                        {
                            outcome
                                .suppressed_errors
                                .push(SuppressedScanError::look_failed(
                                    &rel,
                                    path,
                                    err.io_error().map(std::io::Error::kind),
                                    err.io_error()
                                        .map_or_else(|| err.to_string(), ToString::to_string),
                                ));
                        } else {
                            filter.note_pruned(&rel);
                        }
                        continue;
                    }
                };
                if reread {
                    outcome.reread_seen.push(rel.clone());
                }
                let size = metadata.len();
                let mtime = metadata.modified().ok();

                if !filter.allows_entry(Some(&rel), path, size, mtime) {
                    filter.note_pruned(&rel);
                    continue;
                }

                visit(EnumeratedEntry {
                    absolute_path: path.to_path_buf(),
                    relative_path: rel,
                    metadata,
                    kind: EntryKind::File { size },
                })?;
            } else if entry.file_type().is_symlink() && self.include_symlinks {
                if self.follow_symlinks {
                    continue;
                }

                // scan-entry-look-ends-run: as a file's.
                let metadata = match fs::symlink_metadata(path) {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        if filter.allows_name(&rel, path)
                            && filter.selects_file(&rel, root, None, None)
                        {
                            outcome
                                .suppressed_errors
                                .push(SuppressedScanError::look_failed(
                                    &rel,
                                    path,
                                    Some(err.kind()),
                                    err.to_string(),
                                ));
                        } else {
                            filter.note_pruned(&rel);
                        }
                        continue;
                    }
                };
                let mtime = metadata.modified().ok();

                if !filter.allows_entry(Some(&rel), path, 0, mtime) {
                    filter.note_pruned(&rel);
                    continue;
                }

                let target = fs::read_link(path).ok();

                visit(EnumeratedEntry {
                    absolute_path: path.to_path_buf(),
                    relative_path: rel,
                    metadata,
                    kind: EntryKind::Symlink { target },
                })?;
            }
        }

        Ok(outcome)
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn rel_starts_with_excluded(rel: &Path, excluded: &Path) -> bool {
    let mut rel_comps = rel.components();
    for ex_comp in excluded.components() {
        let Some(r_comp) = rel_comps.next() else {
            return false;
        };
        if r_comp != ex_comp
            && r_comp.as_os_str().to_string_lossy().to_lowercase()
                != ex_comp.as_os_str().to_string_lossy().to_lowercase()
        {
            return false;
        }
    }
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
fn rel_starts_with_excluded(rel: &Path, excluded: &Path) -> bool {
    rel.starts_with(excluded)
}

fn relative_path(root: &Path, path: &Path) -> PathBuf {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => PathBuf::from("."),
        Ok(rel) => rel.to_path_buf(),
        Err(_) => PathBuf::from(path),
    }
}

impl EnumeratedEntry {
    pub fn into_file_entry(self) -> Option<FileEntry> {
        match self.kind {
            EntryKind::File { size } => Some(FileEntry {
                path: self.absolute_path,
                size,
                is_directory: false,
            }),
            EntryKind::Directory => Some(FileEntry {
                path: self.absolute_path,
                size: 0,
                is_directory: true,
            }),
            EntryKind::Symlink { .. } => None,
        }
    }
}

#[cfg(test)]
impl FileEnumerator {
    pub fn enumerate_local_with_symlinks(&self, root: &Path) -> Result<Vec<EnumeratedEntry>> {
        self.clone().include_symlinks(true).enumerate_local(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// scan-entry-look-ends-run: an entry the walk lists and cannot look at
    /// — every one in a directory that can be read and not entered — is a
    /// suppressed error of that entry's own, said to be so, and the walk
    /// goes on; one whose name the rules leave out is no error. One such
    /// look ended the whole walk with an error.
    #[cfg(unix)]
    #[test]
    fn an_entry_that_cannot_be_looked_at_is_its_own_error_and_the_walk_goes_on() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("half/sub")).unwrap();
        std::fs::write(root.join("half/f"), b"f").unwrap();
        std::fs::write(root.join("half/x.log"), b"x").unwrap();
        std::fs::write(root.join("top"), b"t").unwrap();
        let half = root.join("half");
        std::fs::set_permissions(&half, std::fs::Permissions::from_mode(0o644)).unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = Restore(half.clone());
        if std::fs::symlink_metadata(half.join("f")).is_ok() {
            eprintln!("skipping: running privileged, a look below mode 644 is not refused");
            return;
        }
        let mut filter = FileFilter::default();
        filter.exclude_files = vec!["*.log".into()];
        let (entries, outcome) = FileEnumerator::new(filter)
            .enumerate_local_capturing(root)
            .expect("the walk goes on");
        let seen: Vec<PathBuf> = entries.into_iter().map(|e| e.relative_path).collect();
        assert!(seen.contains(&PathBuf::from("top")), "{seen:?}");
        let mut failed: Vec<(PathBuf, bool)> = outcome
            .suppressed_errors
            .iter()
            .map(|error| (error.relative_path.clone().expect("named"), error.of_entry))
            .collect();
        failed.sort();
        assert_eq!(
            failed,
            [
                (PathBuf::from("half/f"), true),
                (PathBuf::from("half/sub"), true)
            ]
        );
    }

    #[test]
    fn enumerate_file_root_emits_file() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("solo.txt");
        std::fs::write(&file, b"hello").unwrap();

        let enumerator = FileEnumerator::new(FileFilter::default());
        let entries = enumerator.enumerate_local(&file).unwrap();

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(matches!(entry.kind, EntryKind::File { size: 5 }));
        assert_eq!(entry.absolute_path, file);
        // Empty relative path so downstream join(src_root, rel) == src_root.
        assert_eq!(entry.relative_path, PathBuf::new());
    }

    #[test]
    fn enumerate_empty_dir_root_emits_nothing() {
        let tmp = tempdir().unwrap();
        let enumerator = FileEnumerator::new(FileFilter::default());
        let entries = enumerator.enumerate_local(tmp.path()).unwrap();
        assert!(entries.is_empty(), "empty dir should yield no entries");
    }

    #[test]
    fn enumerate_dir_root_does_not_emit_self() {
        // Pre-existing behavior: the directory root itself is never emitted;
        // only its contents are. Regression guard for the depth-0 skip.
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        std::fs::write(tmp.path().join("b.txt"), b"b").unwrap();

        let enumerator = FileEnumerator::new(FileFilter::default());
        let entries = enumerator.enumerate_local(tmp.path()).unwrap();

        // Two files, no Directory entry for the root itself.
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|e| matches!(e.kind, EntryKind::File { .. })));
    }

    #[test]
    fn enumerate_file_root_respects_filter() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("blocked.log");
        std::fs::write(&file, b"data").unwrap();

        let mut filter = FileFilter::default();
        filter.exclude_files.push("*.log".to_string());
        let enumerator = FileEnumerator::new(filter);
        let entries = enumerator.enumerate_local(&file).unwrap();

        assert!(
            entries.is_empty(),
            "excluded file at root should be skipped"
        );
    }

    #[test]
    fn excluded_subtree_prunes_directory_without_recording_in_pruned_paths() {
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("keep.txt"), b"keep").unwrap();
        std::fs::write(tmp.path().join("ignored.log"), b"log").unwrap();
        let backup_sub = tmp.path().join("backup").join("sub");
        std::fs::create_dir_all(&backup_sub).unwrap();
        std::fs::write(tmp.path().join("backup").join("old.txt"), b"old").unwrap();
        std::fs::write(backup_sub.join("deep.log"), b"deep").unwrap();

        let pruned = std::sync::Arc::new(PrunedPaths::default());
        let mut filter = FileFilter::default();
        filter.exclude_files.push("*.log".to_string());
        filter.pruned = Some(std::sync::Arc::clone(&pruned));

        let enumerator =
            FileEnumerator::new(filter).with_excluded_subtree(Some(PathBuf::from("backup")));
        let entries = enumerator.enumerate_local(tmp.path()).unwrap();

        let rels: Vec<PathBuf> = entries.into_iter().map(|e| e.relative_path).collect();
        assert_eq!(rels, vec![PathBuf::from("keep.txt")]);
        // Only the top-level `ignored.log` is recorded in `pruned_paths`;
        // `backup` and `backup/sub/deep.log` were skipped before filter/pruned tracking.
        assert_eq!(pruned.take(), vec!["ignored.log".to_string()]);
    }

    /// cr-ecm11-1: a retry's mark for the source itself is answered by a
    /// root that is a file, and by NOTHING in a root that is a directory —
    /// not by an entry of the name the file had. With `Report.txt`
    /// replaced by a directory holding another `Report.txt`, the retry
    /// asked for the name, was given the inner file, and wrote it to
    /// `out/Report.txt/Report.txt`.
    #[test]
    fn the_source_itself_is_not_an_entry_of_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Report.txt");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("Report.txt"), b"another file").unwrap();
        std::fs::write(root.join("sub/Report.txt"), b"another file").unwrap();
        let visited = |names: &[&str]| -> Vec<PathBuf> {
            let mut filter = FileFilter::default();
            filter.files_from = Some(names.iter().map(PathBuf::from).collect());
            let mut seen = Vec::new();
            FileEnumerator::new(filter)
                .enumerate_local_streaming(&root, |entry| {
                    if matches!(entry.kind, EntryKind::File { .. }) {
                        seen.push(entry.relative_path.clone());
                    }
                    Ok(())
                })
                .unwrap();
            seen
        };
        assert_eq!(visited(&[""]), Vec::<PathBuf>::new());
        // A name still names the entry of that name.
        assert_eq!(visited(&["Report.txt"]), [PathBuf::from("Report.txt")]);
    }

    /// cr-ecm9-3: a root that is one file is filtered under the file's own
    /// name — by a list, by a rule that names it, in either case mode —
    /// and emitted under the empty relative path. Asked about the empty
    /// path, a list of names never held it and a rule naming it never
    /// matched, so `check` saw the file a `copy` of the same source and
    /// options left out, and missed the one a `copy` took.
    #[test]
    fn a_root_that_is_one_file_is_filtered_by_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Report.txt");
        std::fs::write(&root, b"x").unwrap();
        let visited = |filter: FileFilter| -> Vec<PathBuf> {
            let mut seen = Vec::new();
            FileEnumerator::new(filter)
                .enumerate_local_streaming(&root, |entry| {
                    seen.push(entry.relative_path.clone());
                    Ok(())
                })
                .unwrap();
            seen
        };
        let emitted = vec![PathBuf::new()];
        assert_eq!(visited(FileFilter::default()), emitted);
        let listing = |names: &[&str]| {
            let mut filter = FileFilter::default();
            filter.files_from = Some(names.iter().map(PathBuf::from).collect());
            filter
        };
        assert_eq!(
            visited(listing(&["Report.txt"])),
            emitted,
            "listed by its name"
        );
        assert_eq!(visited(listing(&["other.txt"])), Vec::<PathBuf>::new());
        assert_eq!(visited(listing(&[])), Vec::<PathBuf>::new());
        // cr-ecm11-1: and by a retry's mark for the source itself.
        assert_eq!(visited(listing(&[""])), emitted, "listed as itself");
        let excluding = |pattern: &str, ignore_case: bool| {
            let mut filter = FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            filter.ignore_case = ignore_case;
            filter
        };
        for (pattern, ignore_case, left_out) in [
            ("./Report.txt", false, true),
            ("./report.txt", false, false),
            ("./report.txt", true, true),
            ("Report.txt", false, true),
            ("*.txt", false, true),
            ("other.txt", true, false),
        ] {
            assert_eq!(
                visited(excluding(pattern, ignore_case)).is_empty(),
                left_out,
                "--exclude {pattern}, ignore_case {ignore_case}"
            );
        }
        let including = |pattern: &str| {
            let mut filter = FileFilter::default();
            filter.include_files = vec![pattern.to_string()];
            filter
        };
        assert_eq!(visited(including("Report.txt")), emitted);
        assert_eq!(visited(including("*.md")), Vec::<PathBuf>::new());
    }
}
