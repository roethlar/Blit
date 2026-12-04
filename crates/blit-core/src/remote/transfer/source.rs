use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use eyre::Result;
use tokio::fs;
use tokio::sync::mpsc;

use crate::fs_enum::FileFilter;
use crate::generated::FileHeader;
use crate::remote::transfer::abort_on_drop::AbortOnDrop;
use crate::remote::transfer::payload::{PreparedPayload, TransferPayload};
use crate::transfer_session::phase_probe::{LocalPhase, LocalPhaseProbe};

/// All tasks that produce one streamed manifest. Decorators append their
/// forwarding or hashing tasks instead of detaching them, so a failed session
/// can abort and reap the complete validation chain before returning.
enum SourceScanTask {
    Count {
        task: AbortOnDrop<Result<u64>>,
        reported: bool,
    },
    Auxiliary(AbortOnDrop<()>),
}

enum SourceScanJoin {
    Count(std::result::Result<Result<u64>, tokio::task::JoinError>),
    Auxiliary(std::result::Result<(), tokio::task::JoinError>),
}

impl SourceScanTask {
    async fn join(&mut self) -> SourceScanJoin {
        match self {
            Self::Count { task, .. } => SourceScanJoin::Count(task.join_mut().await),
            Self::Auxiliary(task) => SourceScanJoin::Auxiliary(task.join_mut().await),
        }
    }

    async fn abort_and_join(&mut self) {
        match self {
            Self::Count { task, .. } => {
                let _ = task.abort_and_join_mut().await;
            }
            Self::Auxiliary(task) => {
                let _ = task.abort_and_join_mut().await;
            }
        }
    }

    fn is_reported_count(&self) -> bool {
        matches!(self, Self::Count { reported: true, .. })
    }
}

pub struct SourceScan {
    /// Creation order is dependency order: each decorator/replacement owns
    /// the preceding stage's receiver. Error cleanup reaps this stack in
    /// reverse so downstream receivers close before upstream producers.
    tasks: Vec<SourceScanTask>,
    /// cr-g3fix6-2: what the walk pruned, when a [`FilteredSource`] that
    /// records it ran this scan; complete once [`Self::finish`] returns.
    pruned: Option<Arc<crate::enumeration::PrunedPaths>>,
    /// cr-uv6-4: what THIS scan's walk saw of each file, when it was asked
    /// to record it ([`TransferSource::scan_seeing`]); complete once
    /// [`Self::finish`] returns.
    sightings: Option<Arc<crate::moved::Sightings>>,
    /// cr-r49-4: each entry a retry's list reads again that THIS scan's walk
    /// looked at, by its own bytes ([`Self::reread_seen`]); complete once
    /// [`Self::finish`] returns.
    reread_seen: Option<RereadSeen>,
    /// TREE_FIDELITY D9, D10 (slice 4): what THIS scan's walk did not carry
    /// ([`Self::take_passed_over`]); complete once [`Self::finish`] returns.
    passed_over: Option<Arc<crate::not_carried::PassedOver>>,
}

/// cr-r49-4: what a walk records of the entries a retry's list reads
/// again — each it looked at, by its own bytes.
pub type RereadSeen = Arc<Mutex<std::collections::HashSet<Vec<u8>>>>;

impl SourceScan {
    pub fn new(primary: tokio::task::JoinHandle<Result<u64>>) -> Self {
        Self {
            tasks: vec![SourceScanTask::Count {
                task: AbortOnDrop::new(primary),
                reported: true,
            }],
            pruned: None,
            sightings: None,
            reread_seen: None,
            passed_over: None,
        }
    }

    /// TREE_FIDELITY D9, D10 (slice 4): this scan's walk records what it does
    /// not carry into `record`. Public, as [`Self::seeing`] is, for a source
    /// outside this crate that walks a disk of its own.
    pub fn passing_over(mut self, record: Arc<crate::not_carried::PassedOver>) -> Self {
        self.passed_over = Some(record);
        self
    }

    /// TREE_FIDELITY D9, D10 (slice 4): every entry this scan's walk met and
    /// did not carry that the run selects by name, each by its exact name and
    /// kind; and every directory it read whole and did not carry — both
    /// empty from a source whose walk does not say them. Complete after
    /// [`Self::finish`]; taken, so a second call is empty.
    pub fn take_passed_over(
        &self,
    ) -> (
        Vec<crate::generated::NotCarriedEntry>,
        Vec<crate::generated::KeptDirectory>,
    ) {
        self.passed_over
            .as_ref()
            .map(|record| record.take())
            .unwrap_or_default()
    }

    /// cr-r49-4: this scan's walk records the entries a retry's list reads
    /// again that it looked at, into `seen`. Public, as
    /// [`Self::seeing`] is, for a source outside this crate that walks a
    /// disk of its own.
    pub fn reading_again(mut self, seen: RereadSeen) -> Self {
        self.reread_seen = Some(seen);
        self
    }

    /// cr-r49-4: the entries a retry's list reads again that this scan's
    /// walk looked at, each by its own bytes — a directory come to, whose
    /// listing was read whole unless the scan reported it unreadable, a file
    /// whose look was taken. `None` from a source whose walk does not say
    /// it. Complete after [`Self::finish`].
    pub fn reread_seen(&self) -> Option<std::collections::HashSet<Vec<u8>>> {
        self.reread_seen
            .as_ref()
            .map(|seen| seen.lock().map(|seen| seen.clone()).unwrap_or_default())
    }

    /// cr-uv6-4: this scan carries what its walk records, for its caller
    /// alone. cr-uv7-3: public, so that a source outside this crate that
    /// walks a disk of its own can hand its record back from
    /// [`TransferSource::scan_seeing`] — it was the crate's alone, and such
    /// a source could record what it saw and give it to nobody.
    pub fn seeing(mut self, sightings: Arc<crate::moved::Sightings>) -> Self {
        self.sightings = Some(sightings);
        self
    }

    /// cr-uv6-4: what this scan's walk saw of each file — `None` unless it
    /// was asked to record it and its source could. Complete after
    /// [`Self::finish`].
    pub fn sightings(&self) -> Option<Arc<crate::moved::Sightings>> {
        self.sightings.clone()
    }

    /// cr-g3fix6-2: the relative paths (POSIX form, as the source spells
    /// them) of every entry this scan's walk pruned because an exclude
    /// named them — empty unless a recording [`FilteredSource`] ran it.
    /// Complete after [`Self::finish`]; taken, so a second call is empty.
    pub fn take_pruned(&self) -> Vec<String> {
        self.pruned
            .as_ref()
            .map(|pruned| pruned.take())
            .unwrap_or_default()
    }

    pub fn add_auxiliary(&mut self, task: tokio::task::JoinHandle<()>) {
        self.tasks
            .push(SourceScanTask::Auxiliary(AbortOnDrop::new(task)));
    }

    /// Replace the reported count producer while retaining the prior scan as
    /// an owned child whose failure and lifetime remain part of this run.
    pub fn replace_primary(&mut self, primary: tokio::task::JoinHandle<Result<u64>>) {
        for task in &mut self.tasks {
            if let SourceScanTask::Count { reported, .. } = task {
                *reported = false;
            }
        }
        self.tasks.push(SourceScanTask::Count {
            task: AbortOnDrop::new(primary),
            reported: true,
        });
    }

    pub async fn finish(&mut self) -> Result<u64> {
        let reported_index = self
            .tasks
            .iter()
            .position(SourceScanTask::is_reported_count)
            .expect("SourceScan::finish called once");
        let reported = self.tasks[reported_index].join().await;
        self.tasks.remove(reported_index);
        let count = match reported {
            SourceScanJoin::Count(Ok(Ok(count))) => count,
            SourceScanJoin::Count(Ok(Err(error))) => {
                self.abort_and_join().await;
                return Err(error);
            }
            SourceScanJoin::Count(Err(error)) => {
                self.abort_and_join().await;
                return Err(eyre::eyre!("manifest scan task panicked: {error}"));
            }
            SourceScanJoin::Auxiliary(_) => unreachable!("reported task is always a count"),
        };

        while !self.tasks.is_empty() {
            let joined = self
                .tasks
                .last_mut()
                .expect("non-empty manifest task stack")
                .join()
                .await;
            self.tasks.pop();
            match joined {
                SourceScanJoin::Count(Ok(Ok(_))) | SourceScanJoin::Auxiliary(Ok(())) => {}
                SourceScanJoin::Count(Ok(Err(error))) => {
                    self.abort_and_join().await;
                    return Err(error);
                }
                SourceScanJoin::Count(Err(error)) => {
                    self.abort_and_join().await;
                    return Err(eyre::eyre!("manifest scan task panicked: {error}"));
                }
                SourceScanJoin::Auxiliary(Err(error)) => {
                    self.abort_and_join().await;
                    return Err(eyre::eyre!("manifest helper panicked: {error}"));
                }
            }
        }
        Ok(count)
    }

    pub async fn abort_and_join(&mut self) {
        while !self.tasks.is_empty() {
            self.tasks
                .last_mut()
                .expect("non-empty manifest task stack")
                .abort_and_join()
                .await;
            self.tasks.pop();
        }
    }
}

#[async_trait]
pub trait TransferSource: Send + Sync {
    /// Scans the source and streams discovered file headers.
    /// Returns a receiver for the headers and the owned validation-task run.
    fn scan(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan);

    /// Scan under the explicit lossy policy. Implementations that can avoid
    /// inspecting Windows metadata should override this; the default remains
    /// correct for abstract/test sources by stripping their emitted headers.
    fn scan_without_windows_metadata(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        let (header_rx, scan) = self.scan(filter, unreadable_paths);
        strip_windows_metadata_from_scan(header_rx, scan)
    }

    /// Prepares a payload for transfer (e.g. opens a file or builds a tar shard).
    async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload>;

    /// Opens a file for reading. The returned handle is the one the
    /// bytes are read from AND the one every size check consults
    /// (SOURCE_SIDE_CONTAINMENT D-A: a path re-stat could describe a
    /// replacement inode; the handle cannot).
    async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile>;

    /// Returns the root path of the source (if applicable).
    fn root(&self) -> &Path;

    /// cr-ssc6-1: the exact-path set this source's scan is scoped to
    /// (`FileFilter.files_from`), when there is one — a retry pass (D-I)
    /// scans exactly the paths that failed. The session's source half
    /// reports every requested path the scan did not enumerate as that
    /// file's failure (`ManifestComplete.scan_failures`). Wrappers
    /// delegate; sources with no scope answer `None`.
    fn files_from_scope(&self) -> Option<std::collections::HashSet<PathBuf>> {
        None
    }

    /// cr-ecm7-1: the lines of that list that name no entry
    /// (`FileFilter.files_from_unnamed`). The scan cannot find them, and
    /// the session's source half reports each as it does a requested path
    /// the scan did not enumerate. Wrappers delegate.
    fn files_from_unnamed(&self) -> Vec<String> {
        Vec::new()
    }

    /// cr-ecm12-1: whether that list holds exact paths
    /// (`FileFilter.files_from_exact`), and so names a source that is one
    /// file by nothing but the mark for it. Wrappers delegate.
    fn files_from_exact(&self) -> bool {
        false
    }

    /// cr-r49-1: the entries of that list the run's scan could not read
    /// (`FileFilter.files_from_unread`) — read again by the run's own rules,
    /// and accounted for by what the walk finds there. Wrappers delegate.
    fn files_from_unread(&self) -> std::collections::HashSet<PathBuf> {
        std::collections::HashSet::new()
    }

    /// cr-uv5-2, cr-uv6-4: a scan whose walk RECORDS each file as it saw
    /// it — the look a manifest entry's size and time come from — for a
    /// move's account (`moved::Sightings`). The record is this scan's,
    /// handed back in the [`SourceScan`] (`SourceScan::sightings`): it
    /// was kept on the source, which scans can share, and one walk wrote
    /// over another's. Wrappers scan through their inner source's
    /// `scan_seeing`. A source that reads no disk scans as ever and
    /// records nothing: a move from it is given no account, and removes
    /// nothing.
    fn scan_seeing(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        if preserve_windows_metadata {
            self.scan(filter, unreadable_paths)
        } else {
            self.scan_without_windows_metadata(filter, unreadable_paths)
        }
    }
}

/// One opened source file (contract v7, SOURCE_SIDE_CONTAINMENT D-A):
/// the reader the record's bytes come from, plus the same handle's
/// length. Production sources return [`OpenedSourceFile::Fs`], which owns
/// the descriptor/handle so the local copy cascade (ssc-4) can drive the
/// platform fast paths on the opened file; test and fault-injecting
/// sources return [`OpenedSourceFile::Virtual`] with the length they
/// declare.
pub enum OpenedSourceFile {
    /// Owns the descriptor/handle; `len()` is `metadata()` on it.
    Fs {
        file: tokio::fs::File,
        path: PathBuf,
    },
    /// Any reader with a declared length (tests, fault injection,
    /// relays).
    Virtual {
        reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        len: u64,
        /// Test hook (ssc-3): the length every `len()` call AFTER the
        /// first reports — a file that changed size while its body was
        /// being read. `None` keeps `len` stable.
        len_after: Option<u64>,
        /// Test hook (cr-ssc1-5): every `len()` call fails — a handle
        /// that opened but whose metadata cannot be read.
        len_fails: bool,
    },
}

impl OpenedSourceFile {
    pub fn fs(file: tokio::fs::File, path: PathBuf) -> Self {
        Self::Fs { file, path }
    }

    pub fn virtual_reader(reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>, len: u64) -> Self {
        Self::Virtual {
            reader,
            len,
            len_after: None,
            len_fails: false,
        }
    }

    /// A virtual reader whose handle opened but whose `len()` always
    /// fails (cr-ssc1-5 guards: a metadata error on the opened handle is
    /// a per-file skip, never fatal).
    pub fn virtual_reader_stat_fails(
        reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        len: u64,
    ) -> Self {
        Self::Virtual {
            reader,
            len,
            len_after: None,
            len_fails: true,
        }
    }

    /// A virtual reader whose first `len()` reports `len` and every later
    /// one `len_after` — a file that drifted while being read (ssc-3
    /// post-body re-stat guards).
    pub fn virtual_reader_drifting(
        reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        len: u64,
        len_after: u64,
    ) -> Self {
        Self::Virtual {
            reader,
            len,
            len_after: Some(len_after),
            len_fails: false,
        }
    }

    /// The file's current length, read from the opened handle itself.
    pub async fn len(&mut self) -> std::io::Result<u64> {
        match self {
            Self::Fs { file, .. } => Ok(file.metadata().await?.len()),
            Self::Virtual {
                len,
                len_after,
                len_fails,
                ..
            } => {
                if *len_fails {
                    return Err(std::io::Error::other(
                        "Input/output error reading file metadata (os error 5)",
                    ));
                }
                let now = *len;
                if let Some(after) = len_after.take() {
                    *len = after;
                }
                Ok(now)
            }
        }
    }

    /// TRANSFER_RULINGS T3: whether the handle can go back to a block it
    /// has read — a resume sends again the blocks it compared and found
    /// differing. A virtual reader (a test's) cannot.
    pub fn can_seek(&self) -> bool {
        matches!(self, Self::Fs { .. })
    }

    /// Stand the handle at `offset` ([`Self::can_seek`]).
    pub async fn seek_to(&mut self, offset: u64) -> std::io::Result<()> {
        match self {
            Self::Fs { file, .. } => {
                use tokio::io::AsyncSeekExt as _;
                file.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map(|_| ())
            }
            Self::Virtual { .. } => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "a virtual reader cannot go back",
            )),
        }
    }

    /// The path the handle was opened by, when there is one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Fs { path, .. } => Some(path.as_path()),
            Self::Virtual { .. } => None,
        }
    }

    /// The owned descriptor/handle as a blocking `std::fs::File`, for the
    /// synchronous local copy cascade (ssc-4, D-C): the same handle every
    /// size check consulted. `None` for a virtual reader.
    pub fn try_into_std(self) -> Option<(std::fs::File, PathBuf)> {
        match self {
            Self::Fs { file, path } => file.try_into_std().ok().map(|f| (f, path)),
            Self::Virtual { .. } => None,
        }
    }

    /// Give up the handle's identity and keep only the byte stream.
    pub fn into_reader(self) -> Box<dyn tokio::io::AsyncRead + Unpin + Send> {
        match self {
            Self::Fs { file, .. } => Box::new(file),
            Self::Virtual { reader, .. } => reader,
        }
    }
}

impl tokio::io::AsyncRead for OpenedSourceFile {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Fs { file, .. } => std::pin::Pin::new(file).poll_read(cx, buf),
            Self::Virtual { reader, .. } => std::pin::Pin::new(reader).poll_read(cx, buf),
        }
    }
}

pub struct FsTransferSource {
    root: PathBuf,
    /// clp-1: when set, enumeration liveness rides the progress lane and
    /// this source prints nothing. Only a caller that owns the terminal
    /// row attaches one (`run_local_session` under `-p`); every other
    /// construction keeps the legacy stderr lines, which are the
    /// daemon's enumeration log.
    progress: Option<crate::remote::transfer::RemoteTransferProgress>,
    /// ls-1: default-off enumerate timing. Only `run_local_session` attaches
    /// a live probe; every other construction leaves it disabled, so the
    /// remote routes that share this source are byte-identical.
    phase_probe: LocalPhaseProbe,
    /// audit-16: gates the sink-less heartbeat's raw stderr lines
    /// (`EnumerationHeartbeat`'s legacy path, used when `progress` is
    /// `None`). Default `false` keeps every construction quiet, matching
    /// `docs/plan/LOCAL_TRANSFER_HEURISTICS.md`'s original intent
    /// ("Default mode remains quiet unless a stall occurs"); only a
    /// caller that threads the CLI's `--verbose`/`-v` flag through
    /// [`Self::with_verbose`] gets the lines back.
    verbose: bool,
    /// SOURCE_SIDE_CONTAINMENT D-E (ssc-4): how this source hydrates a
    /// header's Windows metadata before the payload goes out. Production
    /// is `windows_metadata::hydrate_payload_header`; a test installs a
    /// failing hydrator through [`Self::with_hydrator`] to prove that a
    /// per-file hydration failure is a skip, never a session fault.
    hydrator: crate::remote::transfer::payload::Hydrator,
    excluded_subtree: Option<PathBuf>,
    /// TREE_FIDELITY D2 (slice 2): the root, held from now on; every file
    /// this source reads is opened beneath it, never through a link
    /// (`crate::rooted`).
    rooted: Arc<crate::rooted::SourceRoot>,
    /// LIST_JOBS "Running": a list's selection — the entries that ARE the
    /// manifest, and where the scan says each it could not take. `None`:
    /// the source is walked whole.
    selection: Option<Selected>,
}

/// LIST_JOBS "Running": a selection a source's scan is given.
#[derive(Clone)]
pub struct Selected {
    pub entries: Arc<Vec<crate::list_jobs::RunEntry>>,
    pub skips: Arc<crate::list_jobs::SelectionSkips>,
}

impl FsTransferSource {
    pub fn new(root: PathBuf) -> Self {
        let rooted = Arc::new(crate::rooted::SourceRoot::hold(&root));
        Self::rooted(root, rooted)
    }

    /// TREE_FIDELITY D3 (`tf-5e`): the source a command's operand on this
    /// machine names, as it was typed ([`crate::rooted::RootLink::as_typed`],
    /// read once, here): `link` — the link itself, the transfer's one entry,
    /// never followed; `link/` — what it points to, as always.
    pub fn of_operand(root: PathBuf) -> Self {
        let link = crate::rooted::RootLink::as_typed(&root);
        let rooted = Arc::new(crate::rooted::SourceRoot::hold_as_typed(&root, link));
        Self::rooted(root, rooted)
    }

    /// A source whose root is held already — a daemon's, reached from its
    /// module's root by descriptor (TREE_FIDELITY D12). `root` is its path,
    /// for the walk and for what is said.
    pub fn rooted(root: PathBuf, rooted: Arc<crate::rooted::SourceRoot>) -> Self {
        Self {
            rooted,
            root,
            progress: None,
            phase_probe: LocalPhaseProbe::disabled(),
            verbose: false,
            hydrator: crate::remote::transfer::payload::default_hydrator(),
            excluded_subtree: None,
            selection: None,
        }
    }

    /// LIST_JOBS "Running": scan `selected`'s entries as the manifest, and
    /// nothing else of the source.
    pub fn with_selection(mut self, selected: Option<Selected>) -> Self {
        self.selection = selected;
        self
    }

    /// Exclude a relative subtree (such as a nested local destination) from
    /// `FileEnumerator` traversal before descending into it.
    pub fn with_excluded_subtree(mut self, excluded_subtree: Option<PathBuf>) -> Self {
        self.excluded_subtree = excluded_subtree;
        self
    }

    /// Test hook (ssc-4, A11): replace the Windows-metadata hydrator this
    /// source runs at payload preparation. Production never calls this.
    pub fn with_hydrator(mut self, hydrator: crate::remote::transfer::payload::Hydrator) -> Self {
        self.hydrator = hydrator;
        self
    }

    /// Attach the ls-1 phase probe. `LocalPhaseProbe::disabled()` (the
    /// default) leaves enumeration behavior and cost unchanged.
    pub fn with_phase_probe(mut self, phase_probe: LocalPhaseProbe) -> Self {
        self.phase_probe = phase_probe;
        self
    }

    /// Attach (or clear) the enumeration progress lane — see the
    /// `progress` field. `None` leaves behavior byte-identical.
    pub fn with_progress(
        mut self,
        progress: Option<crate::remote::transfer::RemoteTransferProgress>,
    ) -> Self {
        self.progress = progress;
        self
    }

    /// audit-16: gate the sink-less heartbeat's raw lines behind the
    /// caller's verbose flag. `false` (the default) leaves a sink-less
    /// scan silent; `true` restores the legacy unconditional lines.
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }
}

#[async_trait]
impl TransferSource for FsTransferSource {
    fn scan(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        let seen = RereadSeen::default();
        let passed_over = Arc::new(crate::not_carried::PassedOver::default());
        let (headers, task) = spawn_manifest_task_with(
            self.root.clone(),
            Some(Arc::clone(&self.rooted)),
            filter.unwrap_or_default(),
            unreadable_paths,
            true,
            EnumerationHeartbeat::new(self.progress.clone(), self.verbose),
            self.phase_probe.clone(),
            open_for_scan,
            self.excluded_subtree.clone(),
            None,
            Some(Arc::clone(&seen)),
            Some(Arc::clone(&passed_over)),
            self.selection.clone(),
        );
        (
            headers,
            SourceScan::new(task)
                .reading_again(seen)
                .passing_over(passed_over),
        )
    }

    fn scan_without_windows_metadata(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        let seen = RereadSeen::default();
        let passed_over = Arc::new(crate::not_carried::PassedOver::default());
        let (headers, task) = spawn_manifest_task_with(
            self.root.clone(),
            Some(Arc::clone(&self.rooted)),
            filter.unwrap_or_default(),
            unreadable_paths,
            false,
            EnumerationHeartbeat::new(self.progress.clone(), self.verbose),
            self.phase_probe.clone(),
            open_for_scan,
            self.excluded_subtree.clone(),
            None,
            Some(Arc::clone(&seen)),
            Some(Arc::clone(&passed_over)),
            self.selection.clone(),
        );
        (
            headers,
            SourceScan::new(task)
                .reading_again(seen)
                .passing_over(passed_over),
        )
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
        use crate::remote::transfer::payload::prepare_payload_beneath;
        prepare_payload_beneath(
            payload,
            Arc::clone(&self.rooted),
            Arc::clone(&self.hydrator),
        )
        .await
    }

    async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
        // An empty relative_path means "the root itself" — used when the
        // enumeration root is a single file. Don't join, because
        // PathBuf::join with some Path representations can produce a
        // trailing-slash form that OS interprets as "descend into" and
        // fails with ENOTDIR when the root is a regular file.
        // Contract v7 (D-F): a header carrying raw name bytes is opened
        // by those bytes — the lossy text names nothing on disk.
        let path = crate::raw_name::source_path(&self.root, header);
        // cr-ecm31-4: opened without waiting — a FIFO put in a file's place
        // after the scan cannot hold the transfer — and sent only if what was
        // opened is a regular file. Opened to be read, a FIFO waited for a
        // writer, and the transfer with it.
        // TREE_FIDELITY D2: and opened beneath the root this source holds,
        // never through a link — the entry the walk saw, not whatever its
        // path leads to now (`crate::rooted`).
        let rooted = Arc::clone(&self.rooted);
        let relative = crate::rooted::SourceRoot::relative_of(header);
        let file = tokio::task::spawn_blocking(move || rooted.open_regular(&relative))
            .await
            .map_err(|joined| eyre::eyre!("source open worker failed: {joined}"))??;
        Ok(OpenedSourceFile::fs(fs::File::from_std(file), path))
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn scan_seeing(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        // cr-uv6-4: this scan's own record, and nobody else's.
        let sightings = Arc::new(crate::moved::Sightings::default());
        let seen = RereadSeen::default();
        let passed_over = Arc::new(crate::not_carried::PassedOver::default());
        let (headers, task) = spawn_manifest_task_with(
            self.root.clone(),
            Some(Arc::clone(&self.rooted)),
            filter.unwrap_or_default(),
            unreadable_paths,
            preserve_windows_metadata,
            EnumerationHeartbeat::new(self.progress.clone(), self.verbose),
            self.phase_probe.clone(),
            open_for_scan,
            self.excluded_subtree.clone(),
            Some(Arc::clone(&sightings)),
            Some(Arc::clone(&seen)),
            Some(Arc::clone(&passed_over)),
            self.selection.clone(),
        );
        (
            headers,
            SourceScan::new(task)
                .seeing(sightings)
                .reading_again(seen)
                .passing_over(passed_over),
        )
    }
}

/// Enumeration liveness for one manifest scan: the once-per-second
/// running count and the completion line.
///
/// With a progress sink attached (clp-1) both ride the progress lane
/// and NOTHING reaches raw stderr — the caller owns a live terminal row
/// there, and a library `eprintln!` scrolls it off-row once a second
/// (the motivating failure in `docs/plan/CLI_LIVE_PROGRESS.md`). With no
/// sink attached, the legacy lines are gated behind `verbose` (audit-16):
/// `docs/plan/LOCAL_TRANSFER_HEURISTICS.md`'s original intent was a
/// quiet default with `--verbose` restoring the heartbeat, but the
/// shipped code never wired that check in until now.
struct EnumerationHeartbeat {
    progress: Option<crate::remote::transfer::RemoteTransferProgress>,
    /// audit-16: when `progress` is `None`, only emit the legacy lines
    /// if this is `true`. Sink-attached scans ignore this entirely — the
    /// progress lane above is unconditional whenever a sink exists.
    verbose: bool,
    /// Minimum spacing between reports. Only tests vary it.
    interval: std::time::Duration,
    /// Set by [`Self::begin`] inside the scan task, so the completion
    /// line's elapsed time measures the scan and not construction.
    started: Option<std::time::Instant>,
    last: Option<std::time::Instant>,
    /// Count already reported on the lane; the lane carries deltas.
    reported: u64,
    /// Test seam: legacy lines land here instead of stderr, so
    /// "zero raw lines while a sink is attached" is observable without
    /// touching fd 2.
    lines: Option<Arc<Mutex<Vec<String>>>>,
}

impl EnumerationHeartbeat {
    fn new(
        progress: Option<crate::remote::transfer::RemoteTransferProgress>,
        verbose: bool,
    ) -> Self {
        Self {
            progress,
            verbose,
            interval: std::time::Duration::from_secs(1),
            started: None,
            last: None,
            reported: 0,
            lines: None,
        }
    }

    /// Capturing variant: every legacy line is collected instead of
    /// printed, and `interval` is zero so each entry reports (the
    /// wall-clock cadence is untestable without sleeping).
    #[cfg(test)]
    fn capturing(
        progress: Option<crate::remote::transfer::RemoteTransferProgress>,
        verbose: bool,
    ) -> (Self, Arc<Mutex<Vec<String>>>) {
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut heartbeat = Self::new(progress, verbose);
        heartbeat.interval = std::time::Duration::ZERO;
        heartbeat.lines = Some(Arc::clone(&lines));
        (heartbeat, lines)
    }

    /// Start the clock. Called once, at the top of the scan task.
    fn begin(&mut self) {
        let now = std::time::Instant::now();
        self.started = Some(now);
        self.last = Some(now);
    }

    /// One enumerated entry has been queued; `enumerated` is the running
    /// absolute count.
    fn tick(&mut self, enumerated: u64) {
        let due = match self.last {
            Some(last) => last.elapsed() >= self.interval,
            None => true,
        };
        if !due {
            return;
        }
        match &self.progress {
            Some(progress) => {
                let delta = enumerated.saturating_sub(self.reported);
                if delta > 0 {
                    progress.report_enumerated(delta);
                    self.reported = enumerated;
                }
            }
            None if self.verbose => self.emit_line(format!(
                "Enumerated {} entries… (streaming manifest)",
                enumerated
            )),
            None => {}
        }
        self.last = Some(std::time::Instant::now());
    }

    /// The scan finished with `enumerated` entries.
    fn finish(&mut self, enumerated: u64) {
        match &self.progress {
            Some(progress) => {
                let delta = enumerated.saturating_sub(self.reported);
                if delta > 0 {
                    progress.report_enumerated(delta);
                    self.reported = enumerated;
                }
            }
            None if self.verbose => self.emit_line(format!(
                "Manifest enumeration complete in {:.2?} ({} entries)",
                self.started.map(|s| s.elapsed()).unwrap_or_default(),
                enumerated
            )),
            None => {}
        }
    }

    fn emit_line(&self, line: String) {
        match &self.lines {
            Some(lines) => lines
                .lock()
                .expect("enumeration line capture poisoned")
                .push(line),
            None => eprintln!("{line}"),
        }
    }
}

/// Stream a manifest scan of `root` as `FileHeader`s (otp-10c-2:
/// relocated verbatim from the deleted push driver's
/// `client::helpers` — `FsTransferSource` is its only consumer now).
///
/// R46-F2: suppressed walk errors and unreadable files land in
/// `unreadable` so a downstream mirror-deletion gate sees "scan was
/// incomplete" via a single check.
#[cfg(test)]
fn spawn_manifest_task(
    root: PathBuf,
    filter: FileFilter,
    unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    preserve_windows_metadata: bool,
    heartbeat: EnumerationHeartbeat,
    phase_probe: LocalPhaseProbe,
) -> (
    mpsc::Receiver<FileHeader>,
    tokio::task::JoinHandle<Result<u64>>,
) {
    spawn_manifest_task_with(
        root,
        None,
        filter,
        unreadable,
        preserve_windows_metadata,
        heartbeat,
        phase_probe,
        open_for_scan,
        None,
        None,
        None,
        None,
        None,
    )
}

/// The scan's per-file readability probe: can the file be opened at all?
/// cr-ecm32-3: without waiting, and only a regular file — a FIFO put in a
/// file's place held the scan, waiting for a writer. TREE_FIDELITY D2
/// (slice 2): opened where the walk found it (`opener`) — on Unix by its
/// name in the directory the walk holds, never through a link.
fn open_for_scan(path: &Path, opener: &crate::enumeration::EntryOpener<'_>) -> std::io::Result<()> {
    #[cfg(test)]
    if GONE_AT_SCAN_OPEN_IN_TESTS
        .lock()
        .is_ok_and(|paths| paths.iter().any(|gone| gone == path))
    {
        let _ = std::fs::remove_file(path);
    }
    #[cfg(all(test, unix))]
    {
        let hooks: Vec<ContentOpenHook> = BEFORE_THE_SCAN_OPENS_HOOKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == path)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(path);
        }
    }
    opener.open_regular(path).map(drop)
}

/// Tests' hooks on the moment the scan's probe opens a file the walk looked
/// at, by its path — after the look, before the open.
#[cfg(all(test, unix))]
pub(crate) static BEFORE_THE_SCAN_OPENS_HOOKS: std::sync::Mutex<Vec<(PathBuf, ContentOpenHook)>> =
    std::sync::Mutex::new(Vec::new());

/// The scan's probe: how [`spawn_manifest_task_with`] asks whether a file it
/// walked opens (a test puts its own).
type ScanOpen = fn(&Path, &crate::enumeration::EntryOpener<'_>) -> std::io::Result<()>;

#[cfg(test)]
static GONE_AT_SCAN_OPEN_IN_TESTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Test seam: while the guard lives, a scan finds the file at `path` gone
/// when it opens it — the walk has looked at it, and it is removed then
/// (unselected-vanished-blocks). No outside process can time that moment.
#[cfg(test)]
pub(crate) fn gone_at_scan_open(path: PathBuf) -> impl Drop {
    struct Kept(PathBuf);
    impl Drop for Kept {
        fn drop(&mut self) {
            if let Ok(mut paths) = GONE_AT_SCAN_OPEN_IN_TESTS.lock() {
                paths.retain(|gone| gone != &self.0);
            }
        }
    }
    GONE_AT_SCAN_OPEN_IN_TESTS
        .lock()
        .expect("gone-at-open paths")
        .push(path.clone());
    Kept(path)
}

/// cr-uv8-1: the moment between a move's walk looking at a file with
/// several names and opening it to read what it holds, for a test to
/// change the tree in.
#[cfg(unix)]
fn before_a_content_is_opened(_path: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<ContentOpenHook> = BEFORE_A_CONTENT_IS_OPENED_HOOKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _path)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_path);
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) type ContentOpenHook = Arc<dyn Fn(&Path) + Send + Sync>;

/// Tests' hooks on that moment, by the path about to be opened.
#[cfg(all(test, unix))]
pub(crate) static BEFORE_A_CONTENT_IS_OPENED_HOOKS: std::sync::Mutex<
    Vec<(PathBuf, ContentOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

/// [`spawn_manifest_task`] with the per-file open probe injected, so a
/// unit test can make an enumerated file fail to open with any error.
#[allow(clippy::too_many_arguments)]
///
/// TREE_FIDELITY D2 (slice 2): `rooted` is the root the source holds; the
/// walk goes beneath it (on Unix by descriptor, never through a link). With
/// none, the walk holds the root itself as it begins.
fn spawn_manifest_task_with(
    root: PathBuf,
    rooted: Option<Arc<crate::rooted::SourceRoot>>,
    filter: FileFilter,
    unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    preserve_windows_metadata: bool,
    mut heartbeat: EnumerationHeartbeat,
    phase_probe: LocalPhaseProbe,
    scan_open: ScanOpen,
    excluded_subtree: Option<PathBuf>,
    sightings: Option<Arc<crate::moved::Sightings>>,
    reread_seen: Option<RereadSeen>,
    passed_over: Option<Arc<crate::not_carried::PassedOver>>,
    selection: Option<Selected>,
) -> (
    mpsc::Receiver<FileHeader>,
    tokio::task::JoinHandle<Result<u64>>,
) {
    use crate::enumeration::{EntryKind, FileEnumerator};
    use eyre::eyre;
    use std::io::ErrorKind;

    let (manifest_tx, manifest_rx) = mpsc::channel::<FileHeader>(64);
    let handle = tokio::task::spawn_blocking(move || -> Result<u64> {
        // cr-r50-5, unselected-vanished-blocks: the run's selection, which an
        // entry must pass before anything of it that could not be read — its
        // time, the file itself gone at its open, its Windows metadata — can
        // fail it (`FileFilter::selects_file`).
        let selection_rules = filter.clone_without_cache();
        // TREE_FIDELITY D10 (slice 4): a directory read whole and not carried
        // is recorded for a mirror to keep — save under a list of names, by
        // which a mirror removes no directory the list does not name.
        let kept_directories = passed_over
            .clone()
            .filter(|_| !selection_rules.selection_lists());
        // TREE_FIDELITY D2 (slice 5): every link the walk meets below the
        // source is an entry — on Unix; a Windows walk passes its links over
        // as not carried, as before.
        let enumerator = FileEnumerator::new(filter)
            .with_excluded_subtree(excluded_subtree)
            .passing_over(passed_over)
            .carrying_links(true);
        heartbeat.begin();
        let mut enumerated: u64 = 0;
        // cr-uv5-2: each file as this walk's own look finds it, for a
        // move's account.
        let mut seen: Vec<crate::moved::Sighting> = Vec::new();
        // cr-uv7-1: and what a file with several names holds.
        let mut seen_contents: Vec<(u128, u128)> = Vec::new();
        // local-move-loses-uncarried: and each directory this walk read,
        // the source itself among them, as the directory it is — so that
        // the removal empties no directory but one the walk read, and one
        // put at the source since stays.
        let mut seen_directories: Vec<crate::moved::DirectorySighting> = Vec::new();
        if sightings.is_some() {
            if let Ok(found) = std::fs::symlink_metadata(&root) {
                if found.is_dir() {
                    seen_directories.push(crate::moved::directory_sighting(
                        b"",
                        &crate::moved::Version::of(&found),
                    ));
                }
            }
        }
        let unreadable = unreadable;
        // ls-1: the walk's own wall clock. The bounded send below is measured
        // separately and subtracted, so this reads as enumeration work rather
        // than as whatever the destination is doing downstream.
        let walk_started = phase_probe.is_enabled().then(std::time::Instant::now);
        // TREE_FIDELITY D4 (slice 3): the directories the walk is in, the
        // source itself first, each with whether something carried lies
        // beneath it — decided as the walk leaves it (below).
        let open = std::cell::RefCell::new(crate::enumeration::CarriedDirectories::default());
        let send = |header: FileHeader| {
            phase_probe.measure(LocalPhase::EnumerateBackpressure, || {
                manifest_tx
                    .blocking_send(header)
                    .map_err(|_| eyre!("failed to queue manifest entry"))
            })
        };
        let leave = |left: crate::enumeration::DirectoryLeft<'_>| -> Result<()> {
            // TREE_FIDELITY D4: carried when something carried lies beneath
            // it, or when the run selects it by itself; one that could not be
            // read whole is the walk's reported failure, and no entry.
            let carried = open.borrow_mut().left(left, &selection_rules);
            if carried {
                send(crate::entry_kind::directory_header(
                    crate::path_posix::relative_path_to_posix(left.rel),
                    crate::raw_name::raw_relative_bytes(left.rel),
                ))?;
            } else if left.read_whole && !left.rel.as_os_str().is_empty() {
                // TREE_FIDELITY D10 (slice 4): a directory the source has
                // and does not carry — the filter left nothing of it, or it
                // holds only what is not carried. It is not made and not
                // counted; a mirror keeps its counterpart.
                if let Some(record) = &kept_directories {
                    record.directory_kept(left.rel);
                }
            }
            Ok(())
        };
        // LIST_JOBS "Running": a list's entries are the manifest — each
        // reached beneath the root as what it was, only listed folders
        // walked — and an entry that is not that is said, by its number.
        let mut skipped = |entry: &crate::list_jobs::RunEntry, why: crate::list_jobs::RunSkip| {
            if let Some(selected) = &selection {
                selected.skips.skip(crate::list_jobs::EntrySkipped {
                    number: entry.number,
                    names: entry.names.clone(),
                    was: entry.was,
                    why,
                });
            }
        };
        let selected = selection.as_ref().map(|selected| {
            (
                selected.entries.as_slice(),
                &mut skipped
                    as &mut dyn FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
            )
        });
        let scan_outcome = enumerator.walk_selected(
            &root,
            rooted.as_deref(),
            selected,
            |entry, opener| {
                if matches!(entry.kind, EntryKind::Directory) {
                    open.borrow_mut().entered(&entry.relative_path);
                }
                if matches!(entry.kind, EntryKind::Directory) && sightings.is_some() {
                    let rel = crate::path_posix::relative_path_to_posix(&entry.relative_path);
                    let raw = crate::raw_name::raw_relative_bytes(&entry.relative_path);
                    let name = match raw.as_deref() {
                        Some(raw) if !raw.is_empty() => raw,
                        _ => rel.as_bytes(),
                    };
                    seen_directories.push(crate::moved::directory_sighting(
                        name,
                        &crate::moved::Version::of_entry(&entry.metadata),
                    ));
                }
                // TREE_FIDELITY D1, D2 (slice 5): a link the walk gave is an
                // entry that holds its target as the walk read it — nothing
                // of it is opened, nothing it points to looked at. The walk
                // took or left it by its name; it is carried, and so is every
                // directory it lies in (D4: a directory holding only a link
                // has something carried beneath it).
                if let EntryKind::Link { target, points_to } = &entry.kind {
                    let rel = crate::path_posix::relative_path_to_posix(&entry.relative_path);
                    let raw = crate::raw_name::raw_relative_bytes(&entry.relative_path);
                    // TREE_FIDELITY D11 (slice 5): a move's account holds the
                    // link with the target this read gave; the removal takes
                    // it only while it holds that target still.
                    if sightings.is_some() {
                        let name = match raw.as_deref() {
                            Some(raw) if !raw.is_empty() => raw,
                            _ => rel.as_bytes(),
                        };
                        seen.push(crate::moved::link_sighting(name, target));
                    }
                    send(crate::link::header(rel, raw, target.clone(), *points_to))?;
                    open.borrow_mut().carried_here();
                    return Ok(());
                }
                if let EntryKind::File { size } = entry.kind {
                    let rel = crate::path_posix::relative_path_to_posix(&entry.relative_path);
                    // Contract v7 (D-F): a name with a non-UTF-8 component also
                    // carries its exact bytes, so the payload paths open the
                    // real file and a capable destination creates the real name.
                    let raw_relative_path =
                        crate::raw_name::raw_relative_bytes(&entry.relative_path);
                    let absolute = entry.absolute_path.clone();

                    // The time by the one conversion (TRANSFER_RULINGS T1), read
                    // before anything is failed: the run's selection is asked with
                    // it where it could be read.
                    let mtime = scanned_mtime_seconds(&absolute, &entry.metadata);
                    let selected = |mtime: Option<i64>| {
                        selection_rules.selects_file(
                            &entry.relative_path,
                            &root,
                            Some(size),
                            mtime.map(crate::wire_metadata::system_time_of),
                        )
                    };
                    if let Err(err) = scan_open(&absolute, opener) {
                        match err.kind() {
                            // unselected-vanished-blocks: a file gone since the
                            // walk looked at it fails the run only when the run
                            // selects it, by what that look found — an unselected
                            // one made the scan incomplete, and a mirror withheld
                            // its deletions over a file nobody asked for.
                            ErrorKind::NotFound => {
                                if selected(mtime) {
                                    record_unreadable_entry(
                                        &unreadable,
                                        &rel,
                                        raw_relative_path.clone(),
                                        UnreadableKind::Vanished,
                                        "not found",
                                    );
                                }
                                return Ok(());
                            }
                            // win-2 (D-2026-09-28-2, D-2026-09-28-4): any other
                            // failure — a Windows sharing violation (a file held
                            // open with no sharing: NTUSER.DAT, a live database),
                            // a transient EIO or EMFILE — is one file's problem,
                            // never the session's, and the file DID enumerate. Its
                            // header goes on the manifest like any other, so it
                            // cannot be mistaken for extraneous by a mirror, the
                            // scan stays complete, and the payload path reports it
                            // per file (`source: cannot open: …`) if it still
                            // cannot be read then — which is also what puts it in
                            // the retry passes' set. Before this, the error ended
                            // the whole session at scan time. D8 (D-2026-10-04-1,
                            // owner: "consistency"): a permission refusal is no
                            // different — it used to mark the scan incomplete, so
                            // one access-denied file refused a whole mirror's
                            // deletions. Only a file that vanished since the walk
                            // stays an unreadable entry.
                            _ => {
                                log::debug!(
                                    "scan: '{}' enumerated but did not open ({}); \
                                 listing it so the payload path reports it per file",
                                    rel,
                                    err
                                );
                            }
                        }
                    }

                    // TRANSFER_RULINGS T1: a time that cannot be read is no
                    // time, never 1970: the entry is failed as itself (reported
                    // with the run's failures, its destination left alone), and
                    // goes on no manifest and in no move's account. cr-r50-5: an
                    // entry the run selects — one it does not was failed too,
                    // before the selection (which runs on the headers) had seen
                    // it.
                    let Some(mtime) = mtime else {
                        if !selected(None) {
                            return Ok(());
                        }
                        record_unreadable_entry(
                            &unreadable,
                            &rel,
                            raw_relative_path,
                            UnreadableKind::TimeUnread,
                            TIME_UNREADABLE_REASON,
                        );
                        return Ok(());
                    };

                    // cr-uv5-2: the file as THIS look found it — the look its
                    // size and time on the manifest come from, before anything
                    // of it is read. A move's account holds it so, and the
                    // removal takes it only while it still stands so.
                    if sightings.is_some() {
                        let name = match raw_relative_path.as_deref() {
                            Some(raw) if !raw.is_empty() => raw,
                            _ => rel.as_bytes(),
                        };
                        let version = crate::moved::Version::of_entry(&entry.metadata);
                        seen.push(crate::moved::sighting(name, &version));
                        // cr-uv7-1: a file with several names is read too —
                        // its later names are taken by what it holds. One that
                        // cannot be read is recorded without it, and its later
                        // names stay.
                        //
                        // cr-uv8-1: read through a descriptor of the entry
                        // itself — no link followed, no wait on what is no
                        // file — and AS THE FILE THIS LOOK SAW: another file at
                        // the name by then, or this one changed, is not it,
                        // and is recorded without what it holds.
                        #[cfg(unix)]
                        if entry.metadata.nlink() > 1 {
                            before_a_content_is_opened(&absolute);
                            if let Ok(content) = opener
                                .open_unfollowed(&absolute)
                                .and_then(|file| crate::moved::content_of(&file, &version))
                            {
                                seen_contents.push(crate::moved::content_sighting(name, &content));
                            }
                        }
                    }
                    let permissions = entry.metadata.permissions_mode();
                    let Some(mut header) = file_header_with_windows_metadata_policy(
                        rel,
                        size,
                        mtime,
                        permissions,
                        &absolute,
                        &unreadable,
                        preserve_windows_metadata,
                        crate::windows_metadata::read_manifest,
                        || selected(Some(mtime)),
                    ) else {
                        return Ok(());
                    };
                    header.raw_relative_path = raw_relative_path;
                    send(header)?;
                    // TREE_FIDELITY D4: carried, where the run's whole selection
                    // takes it (the filter after this walk asks the same) — and
                    // so is every directory it lies in.
                    if selected(Some(mtime)) {
                        open.borrow_mut().carried_here();
                    }
                    enumerated += 1;
                    // R46-F4: liveness to stderr, never stdout — the CLI's
                    // `--json` modes own stdout. clp-1: with a progress sink
                    // attached it rides the lane instead of stderr.
                    heartbeat.tick(enumerated);
                }
                Ok(())
            },
            leave,
        );
        // cr-ls1-4: record the walk BEFORE `?` propagates. A scan that dies
        // partway through a large tree spent that time walking, and
        // reporting ENUMERATE as zero on the failure path would read as
        // "enumeration was instant" — a truncated measurement disguised as a
        // fast one. The report's `session_failed` flag is what tells a
        // reader the number is a floor.
        if let Some(started) = walk_started {
            // Walk total minus the send wait already folded into
            // EnumerateBackpressure. `saturating_sub` because the two clocks
            // are read independently; a negative remainder would mean the
            // sends outlasted the walk, which is a measurement fault, not a
            // negative duration to propagate.
            let backpressure = phase_probe.total(LocalPhase::EnumerateBackpressure);
            phase_probe.record(
                LocalPhase::Enumerate,
                started.elapsed().saturating_sub(backpressure),
            );
        }
        if let Some(sightings) = &sightings {
            sightings.publish(std::mem::take(&mut seen));
            sightings.publish_contents(std::mem::take(&mut seen_contents));
            sightings.publish_directories(std::mem::take(&mut seen_directories));
        }
        let scan_outcome = scan_outcome?;
        // cr-r49-4: the entries a retry's list reads again that the walk
        // came to, each by its own bytes.
        if let Some(seen) = &reread_seen {
            if let Ok(mut seen) = seen.lock() {
                seen.extend(scan_outcome.reread_seen.iter().map(|rel| {
                    crate::raw_name::raw_relative_bytes(rel).unwrap_or_else(|| {
                        crate::path_posix::relative_path_to_posix(rel).into_bytes()
                    })
                }));
            }
        }
        // unreadable-dir-exit-0: each walk error by the entry it is about —
        // its path below the source and, where that is not text, its exact
        // bytes. It was recorded by the path as the walk was given it
        // (`src/locked`), which names nothing below the source, and so
        // could be no failure of the run. scan-entry-look-ends-run: an
        // entry's own look is its own kind.
        for suppressed in &scan_outcome.suppressed_errors {
            record_unreadable(&unreadable, Unreadable::of_walk_error(suppressed, "source"));
        }
        heartbeat.finish(enumerated);
        Ok(enumerated)
    });

    (manifest_rx, handle)
}

#[allow(clippy::too_many_arguments)]
fn file_header_with_windows_metadata_policy(
    relative_path: String,
    size: u64,
    mtime_seconds: i64,
    permissions: u32,
    absolute_path: &Path,
    unreadable: &Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    preserve_windows_metadata: bool,
    read_metadata: impl FnOnce(&Path) -> Result<Option<crate::generated::WindowsFileMetadata>>,
    selected: impl FnOnce() -> bool,
) -> Option<FileHeader> {
    if !preserve_windows_metadata {
        return Some(FileHeader {
            relative_path,
            size,
            mtime_seconds,
            permissions,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: crate::generated::ManifestEntryKind::File as i32,
            link: None,
        });
    }
    file_header_with_windows_metadata(
        relative_path,
        size,
        mtime_seconds,
        permissions,
        absolute_path,
        unreadable,
        read_metadata,
        selected,
    )
}

/// The header of a file with its Windows metadata, or `None` when that
/// cannot be read — the file's failure, recorded when the run `selected` it
/// (unselected-vanished-blocks: an unselected file is passed over, as its
/// header would have been).
#[allow(clippy::too_many_arguments)]
fn file_header_with_windows_metadata(
    relative_path: String,
    size: u64,
    mtime_seconds: i64,
    permissions: u32,
    absolute_path: &Path,
    unreadable: &Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    read_metadata: impl FnOnce(&Path) -> Result<Option<crate::generated::WindowsFileMetadata>>,
    selected: impl FnOnce() -> bool,
) -> Option<FileHeader> {
    let windows_metadata = match read_metadata(absolute_path) {
        Ok(metadata) => metadata,
        Err(_) if !selected() => return None,
        Err(error) => {
            record_unreadable_entry(
                unreadable,
                &relative_path,
                None,
                UnreadableKind::WindowsMetadata,
                &format!("Windows metadata: {error:#}"),
            );
            return None;
        }
    };
    Some(FileHeader {
        relative_path,
        size,
        mtime_seconds,
        permissions,
        checksum: vec![],
        windows_metadata,
        raw_relative_path: None,
        kind: crate::generated::ManifestEntryKind::File as i32,
        link: None,
    })
}

fn record_unreadable_entry(
    list: &Arc<Mutex<Vec<Unreadable>>>,
    rel: &str,
    raw: Option<Vec<u8>>,
    kind: UnreadableKind,
    reason: &str,
) {
    record_unreadable(
        list,
        Unreadable {
            path: rel.to_string(),
            raw,
            reason: reason.to_string(),
            kind,
        },
    );
}

fn record_unreadable(list: &Arc<Mutex<Vec<Unreadable>>>, entry: Unreadable) {
    log::warn!("scan skipping '{}' ({})", entry.path, entry.reason);
    if let Ok(mut guard) = list.lock() {
        guard.push(entry);
    }
}

/// The words for an entry whose time could not be read — for people; the
/// kind is [`UnreadableKind::TimeUnread`].
pub const TIME_UNREADABLE_REASON: &str = "cannot read its modification time";

#[cfg(test)]
static TIME_UNREADABLE_IN_TESTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// The time a scan puts on a file's manifest header: the one conversion of
/// a time (`wire_metadata::mtime_seconds`), `None` where it cannot be read.
/// In this crate's tests a path can be made one whose time cannot be read
/// ([`time_unreadable_at`]) — no filesystem this suite runs on has such a
/// file.
fn scanned_mtime_seconds(path: &Path, metadata: &crate::enumeration::EntryMetadata) -> Option<i64> {
    #[cfg(test)]
    if TIME_UNREADABLE_IN_TESTS
        .lock()
        .is_ok_and(|paths| paths.iter().any(|unread| unread == path))
    {
        return None;
    }
    let _ = path;
    metadata.mtime_seconds()
}

/// Test seam: while the guard lives, a scan reads no time for `path`.
#[cfg(test)]
pub(crate) fn time_unreadable_at(path: PathBuf) -> impl Drop {
    struct Readable(PathBuf);
    impl Drop for Readable {
        fn drop(&mut self) {
            if let Ok(mut paths) = TIME_UNREADABLE_IN_TESTS.lock() {
                paths.retain(|unread| unread != &self.0);
            }
        }
    }
    TIME_UNREADABLE_IN_TESTS
        .lock()
        .expect("time-unreadable paths")
        .push(path.clone());
    Readable(path)
}

/// What a scan could not read, as a fact (unreadable-dir-exit-0,
/// D-2026-11-24-1) — never read from the reason, which is for people.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnreadableKind {
    /// A directory the walk could not read, or not read whole: nothing
    /// below it was seen. `path` is the directory's.
    Subtree,
    /// scan-entry-look-ends-run: an entry the walk listed and could not
    /// look at — its own `lstat` failed (a directory that can be listed and
    /// not entered refuses every look below it). What it is is not known:
    /// it is on no manifest and, were it a directory, nothing below it was
    /// seen. `path` is the entry's. It ended the whole scan.
    Unlooked,
    /// A walk error that names no entry below the source — walkdir does not
    /// say which directory a listing that failed partway was of. Somewhere
    /// in the source something was not seen; `path` is only for people and
    /// names no entry.
    Unplaced,
    /// A file the walk listed that had gone when it was opened.
    Vanished,
    /// A file whose Windows metadata could not be read; it is not on the
    /// manifest.
    WindowsMetadata,
    /// Its modification time could not be read (TRANSFER_RULINGS T1). A
    /// time that cannot be read is no time — never 1970 — so the entry can
    /// be neither compared nor carried: it is that entry's failure,
    /// reported with the run's others (so a mirror leaves its destination
    /// alone), and the scan is complete without it.
    TimeUnread,
}

/// An entry a scan could not read: its path and why, kept apart
/// (cr-ecm35-8, D-2026-11-24-1) — a path is found by itself, never by a
/// prefix of a message, which another file's name can begin with. Shown to
/// people as `path (reason)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub path: String,
    /// cr-ecm36-4: its exact bytes where its name is not text — two names of
    /// one text are two entries.
    pub raw: Option<Vec<u8>>,
    pub reason: String,
    /// unreadable-dir-exit-0: what it is.
    pub kind: UnreadableKind,
}

impl UnreadableKind {
    /// cr-r49-1: an entry the scan could not read — a directory it could
    /// not list, an entry it could not look at — which a retry reads again
    /// by the run's own rules, and which hides what lies below it. Every
    /// other kind is a file the scan selected.
    pub fn reads_again(self) -> bool {
        matches!(self, Self::Subtree | Self::Unlooked)
    }
}

impl Unreadable {
    /// What a walk could not read, by the walk's own facts — the entry the
    /// error is about, and whether it was a directory's listing or an
    /// entry's own look — never by its words (unreadable-dir-exit-0,
    /// scan-entry-look-ends-run). `tree` names the walk's root for people
    /// where the error names no entry below it. A transfer's scan and
    /// `check` record their walks' errors by this one reading
    /// (check-unread-dir-silent).
    pub fn of_walk_error(error: &crate::enumeration::SuppressedScanError, tree: &str) -> Self {
        let Some(below) = &error.relative_path else {
            return Self {
                path: error.path.clone(),
                raw: None,
                reason: format!(
                    "the scan could not read part of the {tree}: {}",
                    error.cause
                ),
                kind: UnreadableKind::Unplaced,
            };
        };
        let (kind, reason) = if error.of_entry {
            (
                UnreadableKind::Unlooked,
                format!("cannot look at this entry: {}", error.cause),
            )
        } else {
            (
                UnreadableKind::Subtree,
                format!("cannot read this directory: {}", error.cause),
            )
        };
        Self {
            path: crate::path_posix::relative_path_to_posix(below),
            raw: crate::raw_name::raw_relative_bytes(below),
            reason,
            kind,
        }
    }

    /// The entry's name below the source: its exact bytes where it is not
    /// text, its text's otherwise; `None` when it names no entry
    /// ([`UnreadableKind::Unplaced`]).
    pub fn name(&self) -> Option<&[u8]> {
        if self.kind == UnreadableKind::Unplaced {
            return None;
        }
        Some(match self.raw.as_deref() {
            Some(raw) if !raw.is_empty() => raw,
            _ => self.path.as_bytes(),
        })
    }
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.path, self.reason)
    }
}

/// Decorator that applies a `FileFilter` uniformly to any inner
/// `TransferSource`'s scan output. This is the SINGLE filter chokepoint
/// for every src/dst combination (local→local, push, pull, remote→remote);
/// per-source filtering is intentionally avoided so that future source
/// implementations get filtering for free and parity is enforced.
///
/// The orchestrator/CLI wraps the real source once with this decorator
/// before handing it to the pipeline. All other methods delegate to the
/// inner source unchanged.
pub struct FilteredSource {
    inner: Arc<dyn TransferSource>,
    filter: FileFilter,
    /// cr-g3fix6-2: record what each scan's walk prunes
    /// ([`Self::recording_pruned`]).
    record_pruned: bool,
}

/// Explicit lossy-policy decorator. It removes Windows attributes and named
/// stream descriptors before the manifest leaves the SOURCE. Payload planning
/// therefore never hydrates, reads, or sends the discarded stream content.
pub struct WindowsMetadataDroppingSource {
    inner: Arc<dyn TransferSource>,
}

impl WindowsMetadataDroppingSource {
    pub fn new(inner: Arc<dyn TransferSource>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl TransferSource for WindowsMetadataDroppingSource {
    fn scan(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.inner
            .scan_without_windows_metadata(filter, unreadable_paths)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn files_from_scope(&self) -> Option<std::collections::HashSet<PathBuf>> {
        self.inner.files_from_scope()
    }

    fn files_from_unnamed(&self) -> Vec<String> {
        self.inner.files_from_unnamed()
    }

    fn files_from_exact(&self) -> bool {
        self.inner.files_from_exact()
    }

    fn files_from_unread(&self) -> std::collections::HashSet<PathBuf> {
        self.inner.files_from_unread()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn scan_seeing(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        _preserve_windows_metadata: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.inner.scan_seeing(filter, unreadable_paths, false)
    }
}

impl FilteredSource {
    pub fn new(inner: Arc<dyn TransferSource>, filter: FileFilter) -> Self {
        Self {
            inner,
            filter,
            record_pruned: false,
        }
    }

    /// cr-g3fix6-2: when `record` is set, each scan records every entry
    /// its walk prunes because an exclude names it, for
    /// [`SourceScan::take_pruned`]. Set by a mirror that deletes only
    /// within its filter's scope: its destination keeps its own spelling
    /// of each one. Off, nothing is recorded (the default).
    pub fn recording_pruned(mut self, record: bool) -> Self {
        self.record_pruned = record;
        self
    }
}

#[async_trait]
impl TransferSource for FilteredSource {
    fn scan(
        &self,
        // Ignored: the wrapper carries the filter that's been calculated
        // by the orchestrator. The inner source walks with its exclude
        // rules only (audit-19 pruning); the whole filter runs here.
        _filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(unreadable_paths, true, false)
    }

    fn scan_without_windows_metadata(
        &self,
        _filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(unreadable_paths, false, false)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn files_from_scope(&self) -> Option<std::collections::HashSet<PathBuf>> {
        self.filter
            .files_from
            .clone()
            .or_else(|| self.inner.files_from_scope())
    }

    fn files_from_unnamed(&self) -> Vec<String> {
        if self.filter.files_from.is_some() {
            self.filter.files_from_unnamed.clone()
        } else {
            self.inner.files_from_unnamed()
        }
    }

    fn files_from_exact(&self) -> bool {
        if self.filter.files_from.is_some() {
            self.filter.files_from_exact
        } else {
            self.inner.files_from_exact()
        }
    }

    fn files_from_unread(&self) -> std::collections::HashSet<PathBuf> {
        if self.filter.files_from.is_some() {
            self.filter.files_from_unread.clone()
        } else {
            self.inner.files_from_unread()
        }
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn scan_seeing(
        &self,
        _filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(unreadable_paths, preserve_windows_metadata, true)
    }
}

impl FilteredSource {
    fn scan_with_metadata_policy(
        &self,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
        seeing: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        // audit-19: the inner walk gets the exclude rules alone, so an
        // excluded directory is pruned where it is walked — never read,
        // never reported unreadable. Every rule still applies below, so a
        // source that ignores its `scan(filter)` arg filters the same.
        let mut pruning = self.filter.pruning_rules();
        // cr-g3fix6-2: the recorder rides the exclude rules alone, so every
        // entry the walk records is one an exclude left out.
        let recorder = match pruning.as_mut() {
            Some(rules) if self.record_pruned => {
                let recorder = Arc::new(crate::enumeration::PrunedPaths::default());
                rules.pruned = Some(Arc::clone(&recorder));
                Some(recorder)
            }
            _ => None,
        };
        // cr-r50-5: and with them the run's whole selection, which the walk
        // asks of an entry whose time it cannot read before it fails it —
        // the selection below runs on headers, and such an entry has none.
        // An unselected file failed the run over its time.
        let pruning = if self.filter.is_empty() {
            pruning
        } else {
            let mut rules = pruning.unwrap_or_default();
            rules.selection = Some(Arc::new(self.filter.clone_without_cache()));
            Some(rules)
        };
        let (header_rx, mut scan) = if seeing {
            self.inner
                .scan_seeing(pruning, unreadable_paths, preserve_windows_metadata)
        } else if preserve_windows_metadata {
            self.inner.scan(pruning, unreadable_paths)
        } else {
            self.inner
                .scan_without_windows_metadata(pruning, unreadable_paths)
        };
        if recorder.is_some() {
            scan.pruned = recorder;
        }
        if self.filter.is_empty() {
            // Fast path — no filter installed, return the inner channel
            // directly so we don't add a per-header forwarding hop.
            return (header_rx, scan);
        }
        let filter = self.filter.clone_without_cache();
        let (tx, rx_filtered) = mpsc::channel::<FileHeader>(64);
        // R59 finding #4: pass the inner source root so filter_headers
        // can fall back to the root's basename when relative_path is
        // empty. For single-file push, FsTransferSource emits the
        // entry with relative_path = "" (see open_file at source.rs:100);
        // pre-fix filter_headers asked allows_entry to match against
        // an empty PathBuf, so basename globs like `*.txt` silently
        // rejected the file.
        let source_root = self.inner.root().to_path_buf();
        let task = tokio::spawn(filter_headers(header_rx, tx, filter, source_root));
        scan.add_auxiliary(task);
        (rx_filtered, scan)
    }
}

/// Decorator that fills each scanned header's `checksum` by hashing the
/// file's content through the inner source's own `open_file` (otp-10b-1:
/// the SOURCE side of a `COMPARISON_MODE_CHECKSUM` session). Reading via
/// the trait keeps it source-impl-agnostic — the same chokepoint
/// reasoning as [`FilteredSource`], which it composes with (wrap OUTSIDE
/// the filter so only in-scope files pay the hash).
///
/// A file that cannot be opened or read for hashing is still EMITTED,
/// with an empty checksum — `compare_file`'s missing-checksum arm then
/// transfers it unconditionally (review otp-10b-1 F1: dropping it would
/// let a pull "succeed" with the file silently absent, since only the
/// SOURCE end sees its own unreadable list; a genuinely unreadable file
/// then fails loudly at payload time like any other read failure).
pub struct ChecksummingSource {
    inner: Arc<dyn TransferSource>,
}

impl ChecksummingSource {
    pub fn new(inner: Arc<dyn TransferSource>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl TransferSource for ChecksummingSource {
    fn scan(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(filter, unreadable_paths, true, false)
    }

    fn scan_without_windows_metadata(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(filter, unreadable_paths, false, false)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn files_from_scope(&self) -> Option<std::collections::HashSet<PathBuf>> {
        self.inner.files_from_scope()
    }

    fn files_from_unnamed(&self) -> Vec<String> {
        self.inner.files_from_unnamed()
    }

    fn files_from_exact(&self) -> bool {
        self.inner.files_from_exact()
    }

    fn files_from_unread(&self) -> std::collections::HashSet<PathBuf> {
        self.inner.files_from_unread()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn scan_seeing(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(filter, unreadable_paths, preserve_windows_metadata, true)
    }
}

impl ChecksummingSource {
    fn scan_with_metadata_policy(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
        seeing: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        let (mut header_rx, mut scan) = if seeing {
            self.inner
                .scan_seeing(filter, unreadable_paths, preserve_windows_metadata)
        } else if preserve_windows_metadata {
            self.inner.scan(filter, unreadable_paths)
        } else {
            self.inner
                .scan_without_windows_metadata(filter, unreadable_paths)
        };
        let (tx, rx_hashed) = mpsc::channel::<FileHeader>(64);
        let inner = Arc::clone(&self.inner);
        // review otp-10b-1 F2: the hashing task must not outlive its
        // consumer by a whole (arbitrarily large) file — the stop probe
        // is checked between 64 KiB hash chunks, bounding residual work
        // after a session ends to one chunk.
        let stop_probe = tx.clone();
        let task = tokio::spawn(async move {
            let stop = move || stop_probe.is_closed();
            while let Some(mut header) = header_rx.recv().await {
                // TREE_FIDELITY D1 (slice 3): a directory has no content to
                // hash — (slice 5) nor has a link.
                if !crate::entry_kind::has_payload(&header) {
                    if tx.send(header).await.is_err() {
                        break;
                    }
                    continue;
                }
                match hash_header_content(inner.as_ref(), &header, &stop).await {
                    Ok(Some(checksum)) => header.checksum = checksum,
                    // Receiver gone mid-hash — the session ended; stop.
                    Ok(None) => break,
                    Err(err) => {
                        log::warn!(
                            "checksum scan: cannot hash '{}', transferring \
                             unconditionally: {err:#}",
                            header.relative_path
                        );
                        header.checksum = Vec::new();
                    }
                }
                if tx.send(header).await.is_err() {
                    break;
                }
            }
        });
        scan.add_auxiliary(task);
        (rx_hashed, scan)
    }
}

fn strip_windows_metadata_from_scan(
    mut header_rx: mpsc::Receiver<FileHeader>,
    mut scan: SourceScan,
) -> (mpsc::Receiver<FileHeader>, SourceScan) {
    let (tx, rx_stripped) = mpsc::channel::<FileHeader>(64);
    let task = tokio::spawn(async move {
        while let Some(mut header) = header_rx.recv().await {
            header.windows_metadata = None;
            if tx.send(header).await.is_err() {
                break;
            }
        }
    });
    scan.add_auxiliary(task);
    (rx_stripped, scan)
}

/// Blake3 of one header's content via the source's `open_file`.
/// Incremental 64 KiB reads keep memory flat; blake3 itself is fast
/// enough that hashing inline with the (I/O-bound) read is the simple
/// and adequate shape here. Returns `Ok(None)` when `stop` reports the
/// consumer is gone (checked between chunks — review otp-10b-1 F2).
async fn hash_header_content(
    source: &dyn TransferSource,
    header: &FileHeader,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;
    let mut reader = source.open_file(header).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if stop() {
            return Ok(None);
        }
        let got = reader.read(&mut buf).await?;
        if got == 0 {
            break;
        }
        hasher.update(&buf[..got]);
    }
    Ok(Some(hasher.finalize().as_bytes().to_vec()))
}

async fn filter_headers(
    mut rx: mpsc::Receiver<FileHeader>,
    tx: mpsc::Sender<FileHeader>,
    filter: FileFilter,
    source_root: PathBuf,
) {
    while let Some(header) = rx.recv().await {
        // TREE_FIDELITY D4 (slice 3): a directory's entry was decided by the
        // walk as it left it, by this same filter (the scan's selection);
        // size and age are about files and take no directory. (Slice 5: a
        // link's entry was taken by the walk by its name, by the same
        // selection; size and age take no link either.)
        if !crate::entry_kind::has_payload(&header) {
            if tx.send(header).await.is_err() {
                break;
            }
            continue;
        }
        // cr-ecm2-2: a name that is not valid UTF-8 is filtered by its own
        // bytes (the scan carries them beside the lossy text), so `?` and
        // a class count one byte of it, as on a walk of the disk.
        let rel = match header.raw_relative_path.as_deref() {
            Some(raw) => crate::raw_name::path_from_raw(raw),
            None => PathBuf::from(&header.relative_path),
        };
        // The header's second read back by the one conversion: a time at
        // or before 1970 is a time too, and its age is tested like any.
        let mtime = Some(crate::wire_metadata::system_time_of(header.mtime_seconds));
        // R59 finding #4: an empty relative_path is the wire signal
        // for "this entry IS the source root" (single-file push).
        // Use the source root itself for filter matching so basename
        // globs work — otherwise filename derives from PathBuf::new(),
        // which has no file_name(), and `--include '*.txt'` rejects
        // every single-file push regardless of the actual filename.
        //
        // cr-ecm11-1: and such an entry — the source itself — passes a
        // retry's list by the mark that list has for it.
        let allowed = if rel.as_os_str().is_empty() {
            let root_name = source_root.file_name().map(Path::new);
            filter.allows_root_file(root_name, source_root.as_path(), header.size, mtime)
        } else {
            filter.allows_entry(Some(rel.as_path()), rel.as_path(), header.size, mtime)
        };
        if !allowed {
            continue;
        }
        if tx.send(header).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod enumeration_heartbeat_tests {
    use super::*;
    use crate::remote::transfer::{ProgressEvent, RemoteTransferProgress};

    /// Three files, so the running count is (1, 2, 3) whatever order the
    /// walk visits them in.
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.path().join(name), b"x").expect("fixture write");
        }
        dir
    }

    /// Drive the real production scan and return the enumerated count.
    async fn run_scan(root: PathBuf, heartbeat: EnumerationHeartbeat) -> u64 {
        let unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let (mut headers, task) = spawn_manifest_task(
            root,
            FileFilter::default(),
            unreadable,
            true,
            heartbeat,
            LocalPhaseProbe::disabled(),
        );
        // TREE_FIDELITY slice 3: the scan counts the files it enumerated;
        // its directories ride the same manifest.
        let mut streamed = 0u64;
        while let Some(header) = headers.recv().await {
            if !crate::entry_kind::is_directory(&header) {
                streamed += 1;
            }
        }
        let enumerated = task
            .await
            .expect("scan task joined")
            .expect("scan succeeded");
        assert_eq!(streamed, enumerated, "every enumerated entry is streamed");
        enumerated
    }

    /// clp-1 gate: with a progress sink attached, enumeration liveness
    /// rides the lane and the scan writes NO line — the caller owns a
    /// live row on stderr for the whole transfer, and a library print
    /// scrolls it off-row.
    #[tokio::test]
    async fn sink_attached_scan_reports_on_the_lane_and_writes_no_line() {
        let dir = fixture();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ProgressEvent>();
        let (heartbeat, lines) =
            EnumerationHeartbeat::capturing(Some(RemoteTransferProgress::new(tx)), false);

        assert_eq!(run_scan(dir.path().to_path_buf(), heartbeat).await, 3);

        assert!(
            lines.lock().expect("line capture").is_empty(),
            "a sink-attached scan must emit zero raw lines, got {:?}",
            lines.lock().expect("line capture")
        );
        let mut reported = 0u64;
        while let Ok(event) = rx.try_recv() {
            match event {
                ProgressEvent::Enumerated { files } => reported += files,
                other => panic!("enumeration owns only the walk lane, got {other:?}"),
            }
        }
        assert_eq!(reported, 3, "the whole count reaches the sink");
    }

    /// audit-16 guard: sink-less callers must stay silent by default —
    /// `docs/plan/LOCAL_TRANSFER_HEURISTICS.md`'s original intent was a
    /// quiet default with `--verbose` restoring the heartbeat. Before the
    /// fix, `EnumerationHeartbeat` printed unconditionally whenever no
    /// progress sink was attached, regardless of verbosity.
    #[tokio::test]
    async fn sinkless_default_scan_emits_no_raw_lines() {
        let dir = fixture();
        let (heartbeat, lines) = EnumerationHeartbeat::capturing(None, false);

        assert_eq!(run_scan(dir.path().to_path_buf(), heartbeat).await, 3);

        assert!(
            lines.lock().expect("line capture").is_empty(),
            "a sink-less, non-verbose scan must emit zero raw lines, got {:?}",
            lines.lock().expect("line capture")
        );
    }

    /// Sink-less + verbose callers keep the legacy lines verbatim: a
    /// caller that explicitly asked for `--verbose` still gets the
    /// heartbeat, byte-identical to the pre-audit-16 unconditional print.
    #[tokio::test]
    async fn sinkless_verbose_scan_keeps_the_legacy_lines_verbatim() {
        let dir = fixture();
        let (heartbeat, lines) = EnumerationHeartbeat::capturing(None, true);

        assert_eq!(run_scan(dir.path().to_path_buf(), heartbeat).await, 3);

        let lines = lines.lock().expect("line capture").clone();
        assert_eq!(
            lines.len(),
            4,
            "one line per heartbeat plus the completion line: {lines:?}"
        );
        assert_eq!(lines[0], "Enumerated 1 entries… (streaming manifest)");
        assert_eq!(lines[1], "Enumerated 2 entries… (streaming manifest)");
        assert_eq!(lines[2], "Enumerated 3 entries… (streaming manifest)");
        assert!(
            lines[3].starts_with("Manifest enumeration complete in ")
                && lines[3].ends_with(" (3 entries)"),
            "completion line drifted: {}",
            lines[3]
        );
    }
}

/// win-2: what the scan does with a file that enumerated but does not
/// open. A vanished file stays an unreadable entry (the scan is
/// incomplete, which a mirror refuses — owner-pinned); every other open
/// error — a permission refusal too since D8 (D-2026-10-04-1) — lists the
/// file, so it fails per file at payload time instead of ending the
/// session or blocking a mirror's deletions.
#[cfg(test)]
mod scan_open_tests {
    use super::*;

    /// The injected probe fails `locked.bin` with `error`'s shape and opens
    /// everything else for real.
    fn probe(
        path: &Path,
        opener: &crate::enumeration::EntryOpener<'_>,
        error: fn() -> std::io::Error,
    ) -> std::io::Result<()> {
        if path.file_name() == Some(std::ffi::OsStr::new("locked.bin")) {
            return Err(error());
        }
        open_for_scan(path, opener)
    }

    /// What Windows returns for a file held open with no sharing
    /// (ERROR_SHARING_VIOLATION): std maps it to no specific kind.
    fn busy(path: &Path, opener: &crate::enumeration::EntryOpener<'_>) -> std::io::Result<()> {
        probe(path, opener, || {
            std::io::Error::other(
                "The process cannot access the file because it is being used by \
                 another process. (os error 32)",
            )
        })
    }

    fn denied(path: &Path, opener: &crate::enumeration::EntryOpener<'_>) -> std::io::Result<()> {
        probe(path, opener, || {
            std::io::Error::from(std::io::ErrorKind::PermissionDenied)
        })
    }

    /// Scan `ok.txt` + `locked.bin` with `scan_open`; return the listed
    /// names, the unreadable entries, and the scan's own result.
    async fn scan_with(scan_open: ScanOpen) -> (Vec<String>, Vec<String>, Result<u64>) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("ok.txt"), b"fine").expect("fixture");
        std::fs::write(dir.path().join("locked.bin"), b"held").expect("fixture");
        let unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let (mut headers, task) = spawn_manifest_task_with(
            dir.path().to_path_buf(),
            None,
            FileFilter::default(),
            Arc::clone(&unreadable),
            true,
            EnumerationHeartbeat::new(None, false),
            LocalPhaseProbe::disabled(),
            scan_open,
            None,
            None,
            None,
            None,
            None,
        );
        // The files the scan listed (TREE_FIDELITY slice 3: its directories
        // ride the same manifest, and are not what these guards ask about).
        let mut listed = Vec::new();
        while let Some(header) = headers.recv().await {
            if !crate::entry_kind::is_directory(&header) {
                listed.push(header.relative_path);
            }
        }
        listed.sort();
        let result = task.await.expect("scan task joined");
        let unreadable = unreadable
            .lock()
            .expect("unreadable list")
            .iter()
            .map(ToString::to_string)
            .collect();
        (listed, unreadable, result)
    }

    #[tokio::test]
    async fn a_file_that_enumerates_but_will_not_open_is_listed_and_the_scan_completes() {
        let (listed, unreadable, result) = scan_with(busy).await;
        assert_eq!(
            result.expect("one file's open error never ends the scan"),
            2
        );
        assert_eq!(
            listed,
            ["locked.bin", "ok.txt"],
            "the file is on the manifest"
        );
        assert!(
            unreadable.is_empty(),
            "the scan is complete — the payload path reports the file: {unreadable:?}"
        );
    }

    /// D8 (D-2026-10-04-1): a permission refusal at scan is listed like
    /// every other open error; before, it marked the scan incomplete and a
    /// mirror refused all its deletions over one file.
    #[tokio::test]
    async fn a_permission_refusal_at_scan_is_listed_like_any_other_open_error() {
        let (listed, unreadable, result) = scan_with(denied).await;
        assert_eq!(result.expect("scan completes"), 2);
        assert_eq!(listed, ["locked.bin", "ok.txt"]);
        assert!(unreadable.is_empty(), "{unreadable:?}");
    }
}

#[cfg(test)]
mod filtered_source_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc::channel;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn windows_metadata_scan_error_marks_one_file_unreadable_and_keeps_neighbor() {
        let unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let failed = file_header_with_windows_metadata(
            "bad.bin".into(),
            1,
            0,
            0,
            Path::new("bad.bin"),
            &unreadable,
            |_| Err(eyre::eyre!("oversized named stream")),
            || true,
        );
        assert!(
            failed.is_none(),
            "the affected file must not enter the manifest"
        );

        let neighbor = file_header_with_windows_metadata(
            "good.bin".into(),
            1,
            0,
            0,
            Path::new("good.bin"),
            &unreadable,
            |_| Ok(None),
            || panic!("the selection is asked only of a file that fails"),
        )
        .expect("an unrelated readable file still enters the manifest");
        assert_eq!(neighbor.relative_path, "good.bin");
        let unreadable = unreadable.lock().unwrap();
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].path, "bad.bin");
        assert!(unreadable[0].reason.starts_with("Windows metadata:"));
    }

    /// unselected-vanished-blocks: a file whose Windows metadata cannot be
    /// read and that the run does not select is passed over — on no
    /// manifest, as the selection would have left it, and no failure: it
    /// made the scan incomplete. (The reader is a stand-in here; the scan's
    /// own reader reads metadata on Windows only.)
    #[test]
    fn an_unselected_file_fails_nothing_over_its_windows_metadata() {
        let unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let header = file_header_with_windows_metadata(
            "left-out.bin".into(),
            1,
            0,
            0,
            Path::new("left-out.bin"),
            &unreadable,
            |_| Err(eyre::eyre!("oversized named stream")),
            || false,
        );
        assert!(header.is_none(), "on no manifest");
        assert!(
            unreadable.lock().unwrap().is_empty(),
            "an unselected file fails nothing"
        );
    }

    #[test]
    fn explicit_lossy_fs_scan_does_not_inspect_windows_metadata() {
        let unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let header = file_header_with_windows_metadata_policy(
            "file.bin".into(),
            7,
            11,
            0,
            Path::new("file.bin"),
            &unreadable,
            false,
            |_| panic!("lossy source scan must not enumerate or hash named streams"),
            || panic!("nothing failed to be read"),
        )
        .expect("the primary file still enters the manifest");
        assert_eq!(header.relative_path, "file.bin");
        assert!(header.windows_metadata.is_none());
        assert!(unreadable.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn abort_reaps_downstream_replacement_before_blocked_scan_producer() {
        let (tx, rx) = mpsc::channel(1);
        let second_send = Arc::new(tokio::sync::Notify::new());
        let second_send_task = Arc::clone(&second_send);
        let child = tokio::task::spawn_blocking(move || {
            tx.blocking_send(()).expect("first manifest item queued");
            second_send_task.notify_one();
            let _ = tx.blocking_send(());
            Ok(1)
        });

        let replacement_dropped = Arc::new(AtomicBool::new(false));
        let replacement_dropped_task = Arc::clone(&replacement_dropped);
        let replacement_entered = Arc::new(tokio::sync::Notify::new());
        let replacement_entered_task = Arc::clone(&replacement_entered);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let replacement = tokio::spawn(async move {
            let _drop_flag = DropFlag(replacement_dropped_task);
            replacement_entered_task.notify_one();
            let _ = release_rx.await;
            drop(rx);
            Ok(2)
        });
        let mut scan = SourceScan::new(child);
        scan.replace_primary(replacement);
        replacement_entered.notified().await;
        second_send.notified().await;

        if tokio::time::timeout(std::time::Duration::from_secs(5), scan.abort_and_join())
            .await
            .is_err()
        {
            // Mutation cleanup: release the replacement so an upstream-first
            // implementation cannot strand the blocking pool after failing.
            let _ = release_tx.send(());
            scan.abort_and_join().await;
            panic!("scan cleanup awaited its blocked producer before closing the receiver");
        }
        assert!(
            replacement_dropped.load(Ordering::SeqCst),
            "downstream receiver owner is destroyed before cleanup returns"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scan_error_reaps_pending_validation_helpers_before_return() {
        let release = Arc::new(tokio::sync::Notify::new());
        let release_task = Arc::clone(&release);
        let primary = tokio::spawn(async move {
            release_task.notified().await;
            Err(eyre::eyre!("injected manifest failure"))
        });
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_task = Arc::clone(&entered);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_task = Arc::clone(&dropped);
        let helper = tokio::spawn(async move {
            let _drop_flag = DropFlag(dropped_task);
            entered_task.notify_one();
            std::future::pending::<()>().await;
        });
        let mut scan = SourceScan::new(primary);
        scan.add_auxiliary(helper);
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("validation helper entered");
        release.notify_one();

        let error = tokio::time::timeout(std::time::Duration::from_secs(5), scan.finish())
            .await
            .expect("scan failure cleanup timed out")
            .expect_err("primary scan must fail");
        assert!(format!("{error:#}").contains("injected manifest failure"));
        assert!(
            dropped.load(Ordering::SeqCst),
            "validation helper must be destroyed before scan failure returns"
        );
    }

    /// Stub source that emits a fixed list of headers. Lets us verify
    /// `FilteredSource` filtering behavior independent of the real fs/remote
    /// source impls.
    struct StubSource {
        headers: StdMutex<Option<Vec<FileHeader>>>,
        root: PathBuf,
    }

    impl StubSource {
        fn new(headers: Vec<FileHeader>) -> Self {
            Self {
                headers: StdMutex::new(Some(headers)),
                root: PathBuf::from("/stub"),
            }
        }

        fn with_root(headers: Vec<FileHeader>, root: PathBuf) -> Self {
            Self {
                headers: StdMutex::new(Some(headers)),
                root,
            }
        }
    }

    #[async_trait]
    impl TransferSource for StubSource {
        fn scan(
            &self,
            _filter: Option<FileFilter>,
            _unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let headers = self.headers.lock().unwrap().take().unwrap_or_default();
            let (tx, rx) = channel(64);
            let count = headers.len() as u64;
            let handle = tokio::spawn(async move {
                for h in headers {
                    if tx.send(h).await.is_err() {
                        break;
                    }
                }
                Ok(count)
            });
            (rx, SourceScan::new(handle))
        }

        async fn prepare_payload(&self, _: TransferPayload) -> Result<PreparedPayload> {
            unimplemented!()
        }

        async fn open_file(&self, _: &FileHeader) -> Result<OpenedSourceFile> {
            unimplemented!()
        }

        fn root(&self) -> &Path {
            &self.root
        }
    }

    fn header(rel: &str, size: u64) -> FileHeader {
        FileHeader {
            relative_path: rel.into(),
            size,
            mtime_seconds: 0,
            permissions: 0,
            checksum: vec![],
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    /// cr-ecm31-4: a FIFO at a source's name — put in a file's place after
    /// the scan — does not hold the source's open: it is refused at once,
    /// no file to send. Opened to be read, it waited for a writer, and the
    /// transfer with it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_a_sources_name_does_not_hold_its_open() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("pipe.bin");
        let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let root = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let opened = runtime.block_on(async {
                    FsTransferSource::new(root)
                        .open_file(&header("pipe.bin", 0))
                        .await
                        .map(|_| ())
                });
                let _ = done.send(opened.is_err());
            });
        }
        let Ok(refused) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            // A writer lets the waiting open go, so the test can end.
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the source's open waited on the FIFO");
        };
        assert!(refused, "a FIFO is no file to send");
    }

    async fn collect(mut rx: mpsc::Receiver<FileHeader>) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(h) = rx.recv().await {
            out.push(h.relative_path);
        }
        out
    }

    #[tokio::test]
    async fn explicit_lossy_source_strips_windows_metadata_before_manifest() {
        let mut metadata_header = header("metadata.bin", 10);
        metadata_header.windows_metadata = Some(crate::generated::WindowsFileMetadata {
            file_attributes: 0x20,
            named_streams: vec![crate::generated::WindowsNamedStream {
                name: "tag".into(),
                size: 3,
                checksum: blake3::hash(b"tag").as_bytes().to_vec(),
                content: Vec::new(),
            }],
        });
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::new(vec![
            metadata_header,
            header("plain.bin", 5),
        ]));
        let source = WindowsMetadataDroppingSource::new(inner);
        let (mut rx, mut scan) = source.scan(None, Arc::new(Mutex::new(Vec::new())));

        let mut emitted = Vec::new();
        while let Some(header) = rx.recv().await {
            emitted.push(header);
        }
        assert_eq!(scan.finish().await.expect("scan completes"), 2);
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].relative_path, "metadata.bin");
        assert!(
            emitted
                .iter()
                .all(|header| header.windows_metadata.is_none()),
            "the lossy policy must remove metadata from every emitted header"
        );
    }

    #[tokio::test]
    async fn empty_filter_passes_everything() {
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::new(vec![
            header("a.txt", 10),
            header("b.log", 20),
        ]));
        let filtered = FilteredSource::new(inner, FileFilter::default());
        let (rx, _h) = filtered.scan(None, Arc::new(Mutex::new(Vec::new())));
        let names = collect(rx).await;
        assert_eq!(names, vec!["a.txt", "b.log"]);
    }

    #[tokio::test]
    async fn exclude_pattern_drops_match() {
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::new(vec![
            header("keep.txt", 10),
            header("drop.tmp", 20),
            header("also.tmp", 30),
        ]));
        let mut filter = FileFilter::default();
        filter.exclude_files = vec!["*.tmp".to_string()];
        let filtered = FilteredSource::new(inner, filter);
        let (rx, _h) = filtered.scan(None, Arc::new(Mutex::new(Vec::new())));
        let names = collect(rx).await;
        assert_eq!(names, vec!["keep.txt"]);
    }

    #[tokio::test]
    async fn include_pattern_restricts_to_match() {
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::new(vec![
            header("a.log", 10),
            header("b.txt", 20),
            header("c.log", 30),
        ]));
        let mut filter = FileFilter::default();
        filter.include_files = vec!["*.log".to_string()];
        let filtered = FilteredSource::new(inner, filter);
        let (rx, _h) = filtered.scan(None, Arc::new(Mutex::new(Vec::new())));
        let mut names = collect(rx).await;
        names.sort();
        assert_eq!(names, vec!["a.log", "c.log"]);
    }

    #[tokio::test]
    async fn size_filter_applied() {
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::new(vec![
            header("small", 50),
            header("medium", 500),
            header("large", 5000),
        ]));
        let mut filter = FileFilter::default();
        filter.min_size = Some(100);
        filter.max_size = Some(1000);
        let filtered = FilteredSource::new(inner, filter);
        let (rx, _h) = filtered.scan(None, Arc::new(Mutex::new(Vec::new())));
        let names = collect(rx).await;
        assert_eq!(names, vec!["medium"]);
    }

    /// R59 finding #4: single-file push emits a header with an
    /// empty `relative_path`. Pre-fix the filter ran allows_entry
    /// against an empty PathBuf, so `--include '*.txt'` rejected
    /// the file even when the source root's basename matched.
    /// Post-fix the filter falls back to the source root's
    /// basename when the relative path is empty.
    #[tokio::test]
    async fn single_file_root_matches_basename_globs() {
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::with_root(
            vec![header("", 42)],
            PathBuf::from("/tmp/payload.txt"),
        ));
        let mut filter = FileFilter::default();
        filter.include_files = vec!["*.txt".to_string()];
        let filtered = FilteredSource::new(inner, filter);
        let (rx, _h) = filtered.scan(None, Arc::new(Mutex::new(Vec::new())));
        let names = collect(rx).await;
        assert_eq!(
            names,
            vec![""],
            "single-file root with basename matching --include must pass"
        );
    }

    /// R59 finding #4 (negative case): with the same wire shape,
    /// a non-matching basename glob must reject — confirms the
    /// fallback uses the actual basename, not a permissive
    /// "anything passes when rel is empty" shortcut.
    #[tokio::test]
    async fn single_file_root_basename_glob_can_exclude() {
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::with_root(
            vec![header("", 42)],
            PathBuf::from("/tmp/payload.log"),
        ));
        let mut filter = FileFilter::default();
        filter.include_files = vec!["*.txt".to_string()];
        let filtered = FilteredSource::new(inner, filter);
        let (rx, _h) = filtered.scan(None, Arc::new(Mutex::new(Vec::new())));
        let names = collect(rx).await;
        assert!(
            names.is_empty(),
            "single-file root that doesn't match --include must be rejected"
        );
    }

    #[tokio::test]
    async fn ignores_caller_filter_using_baked_in() {
        // Verify the decorator's filter wins over any filter passed to
        // scan() — this ensures the universal chokepoint isn't bypassed
        // by leaf code passing its own filter.
        let inner: Arc<dyn TransferSource> = Arc::new(StubSource::new(vec![header("a.tmp", 10)]));
        let mut baked_in = FileFilter::default();
        baked_in.exclude_files = vec!["*.tmp".to_string()];
        let filtered = FilteredSource::new(inner, baked_in);
        // Caller passes empty filter; baked-in still applies
        let (rx, _h) = filtered.scan(
            Some(FileFilter::default()),
            Arc::new(Mutex::new(Vec::new())),
        );
        let names = collect(rx).await;
        assert!(names.is_empty(), "baked-in filter should drop a.tmp");
    }

    /// audit-19: the decorator hands its exclude rules to the inner walk,
    /// so an excluded directory is pruned where the real fs source walks —
    /// never opened. Unreadable, it would otherwise land on the unreadable
    /// list ("scan suppressed"), marking the scan incomplete and refusing
    /// a mirror's deletions over a tree the operator excluded.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_excluded_directory_is_pruned_by_the_inner_walk() {
        use std::os::unix::fs::PermissionsExt;
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, PermissionsExt::from_mode(0o755));
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("keep.txt"), b"k").expect("write");
        let blocked = dir.path().join("blocked");
        std::fs::create_dir(&blocked).expect("mkdir");
        std::fs::write(blocked.join("inner.txt"), b"i").expect("write");
        std::fs::set_permissions(&blocked, PermissionsExt::from_mode(0o000)).expect("chmod");
        let _restore = Restore(blocked.clone());
        let privileged = std::fs::read_dir(&blocked).is_ok();

        let inner: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(dir.path().to_path_buf()));
        let mut filter = FileFilter::default();
        filter.exclude_files = vec!["blocked".to_string()];
        let unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let (rx, mut scan) = FilteredSource::new(inner, filter).scan(None, Arc::clone(&unreadable));
        let names = collect(rx).await;
        scan.finish().await.expect("scan completes");

        // TREE_FIDELITY slice 3: and the source's own root, a directory.
        assert_eq!(names, vec!["keep.txt", ""]);
        if privileged {
            eprintln!("skipping the never-opened assertion: running privileged");
            return;
        }
        assert!(
            unreadable.lock().expect("unreadable list").is_empty(),
            "an excluded directory must never be opened: {:?}",
            unreadable.lock().expect("unreadable list")
        );
    }

    /// cr-g3fix6-2: a recording `FilteredSource` names every entry its
    /// walk pruned because an exclude named it — a pruned directory once
    /// (nothing below it is listed: it is never opened), a pruned file once
    /// — as the source spells it, for a mirror's destination; an entry
    /// another rule leaves out (here a size limit) is not among them, and a
    /// source that does not record names nothing. Real walk, every OS.
    #[tokio::test]
    async fn a_recording_filtered_source_names_what_its_walk_pruned() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (rel, body) in [
            ("keep.txt", "kk"),
            ("small.txt", "s"),
            ("x/cache/a.txt", "aa"),
            ("x/cache/sub/b.txt", "bb"),
            ("y/n.tmp", "nn"),
            ("y/k.txt", "kk"),
            ("z/q.tmp", "qq"),
        ] {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
            std::fs::write(path, body).expect("write");
        }
        let scan = |record: bool| {
            let inner: Arc<dyn TransferSource> =
                Arc::new(FsTransferSource::new(dir.path().to_path_buf()));
            let mut filter = FileFilter::default();
            filter.exclude_files = vec!["cache".to_string(), "*.tmp".to_string()];
            filter.min_size = Some(2);
            FilteredSource::new(inner, filter)
                .recording_pruned(record)
                .scan(None, Arc::default())
        };

        let (rx, mut recorded) = scan(true);
        let mut names = collect(rx).await;
        recorded.finish().await.expect("scan completes");
        names.sort();
        // TREE_FIDELITY D4 (slice 3): with the directories it carries — `y`,
        // which holds a file carried, and the root; `x` and `z` hold only
        // what the filter leaves out, and are not made.
        assert_eq!(names, vec!["", "keep.txt", "y", "y/k.txt"]);
        let mut pruned = recorded.take_pruned();
        pruned.sort();
        assert_eq!(pruned, vec!["x/cache", "y/n.tmp", "z/q.tmp"]);
        assert!(recorded.take_pruned().is_empty(), "taken once");

        let (rx, mut unrecorded) = scan(false);
        collect(rx).await;
        unrecorded.finish().await.expect("scan completes");
        assert!(
            unrecorded.take_pruned().is_empty(),
            "a source that does not record names nothing"
        );
    }
}

#[cfg(test)]
mod checksumming_source_tests {
    use super::*;
    use eyre::bail;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc::channel;

    /// Stub whose `open_file` serves bytes for every header except
    /// ones named `unhashable*`, which error — the review otp-10b-1 F1
    /// shape (a file the scan listed but the hash pass cannot read).
    struct HashStub {
        headers: StdMutex<Option<Vec<FileHeader>>>,
        root: PathBuf,
        /// What it was asked to open, in order.
        opened: StdMutex<Vec<String>>,
    }

    #[async_trait]
    impl TransferSource for HashStub {
        fn scan(
            &self,
            _filter: Option<FileFilter>,
            _unreadable: Arc<Mutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let headers = self.headers.lock().unwrap().take().unwrap_or_default();
            let (tx, rx) = channel(64);
            let count = headers.len() as u64;
            let handle = tokio::spawn(async move {
                for h in headers {
                    if tx.send(h).await.is_err() {
                        break;
                    }
                }
                Ok(count)
            });
            (rx, SourceScan::new(handle))
        }

        async fn prepare_payload(&self, _: TransferPayload) -> Result<PreparedPayload> {
            unimplemented!()
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.opened
                .lock()
                .unwrap()
                .push(header.relative_path.clone());
            if header.relative_path.starts_with("unhashable") {
                bail!("permission denied (stub)");
            }
            Ok(OpenedSourceFile::virtual_reader(
                Box::new(std::io::Cursor::new(b"content".to_vec())),
                7,
            ))
        }

        fn root(&self) -> &Path {
            &self.root
        }
    }

    /// TREE_FIDELITY D1 (slice 3): a directory's entry is never hashed — it
    /// has no content: it is passed on as it is, with no checksum, and the
    /// source is never asked to open it.
    #[tokio::test]
    async fn a_directory_is_never_hashed() {
        let stub = Arc::new(HashStub {
            headers: StdMutex::new(Some(vec![
                crate::entry_kind::directory_header("d".into(), None),
                header("d/f.txt"),
            ])),
            root: PathBuf::from("/stub"),
            opened: StdMutex::new(Vec::new()),
        });
        let source = ChecksummingSource::new(Arc::clone(&stub) as Arc<dyn TransferSource>);
        let (mut rx, mut scan) = source.scan(None, Arc::default());
        let mut got = Vec::new();
        while let Some(h) = rx.recv().await {
            got.push((h.relative_path.clone(), h.checksum.is_empty()));
        }
        scan.finish().await.unwrap();
        assert_eq!(
            got,
            [("d".to_string(), true), ("d/f.txt".to_string(), false)]
        );
        assert_eq!(
            *stub.opened.lock().unwrap(),
            ["d/f.txt"],
            "never opened to hash"
        );
    }

    fn header(rel: &str) -> FileHeader {
        FileHeader {
            relative_path: rel.into(),
            size: 7,
            mtime_seconds: 0,
            permissions: 0,
            checksum: vec![],
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    /// review otp-10b-1 F1: an unhashable file must still be EMITTED —
    /// with an empty checksum, so the destination's missing-checksum
    /// arm transfers it unconditionally. Dropping it would let a pull
    /// report success with the file silently absent (only the SOURCE
    /// sees its own unreadable list). Hashable neighbors get real
    /// checksums.
    #[tokio::test]
    async fn unhashable_files_are_emitted_with_empty_checksums() {
        let stub = Arc::new(HashStub {
            headers: StdMutex::new(Some(vec![header("ok.txt"), header("unhashable.txt")])),
            root: PathBuf::from("/stub"),
            opened: StdMutex::new(Vec::new()),
        });
        let source = ChecksummingSource::new(stub);
        let (mut rx, mut scan) = source.scan(None, Arc::default());

        let mut got = std::collections::BTreeMap::new();
        while let Some(h) = rx.recv().await {
            got.insert(h.relative_path.clone(), h.checksum);
        }
        scan.finish().await.unwrap();

        assert_eq!(
            got.len(),
            2,
            "every scanned header is emitted, hashable or not"
        );
        assert_eq!(
            got["ok.txt"],
            blake3::hash(b"content").as_bytes().to_vec(),
            "hashable files carry their real Blake3"
        );
        assert!(
            got["unhashable.txt"].is_empty(),
            "unhashable files carry the empty checksum (conservative transfer)"
        );
    }

    /// TREE_FIDELITY D1 (slice 5): a link has no content — a checksum
    /// session never opens one to hash it, and its entry goes on as it came,
    /// holding no checksum (one would be the peer's breach).
    #[tokio::test]
    async fn a_checksum_session_never_opens_a_link_to_hash_it() {
        let link = crate::link::header(
            "l".into(),
            None,
            b"ok.txt".to_vec(),
            crate::generated::LinkPointsTo::NotKnown,
        );
        let stub = Arc::new(HashStub {
            headers: StdMutex::new(Some(vec![header("ok.txt"), link])),
            root: PathBuf::from("/stub"),
            opened: StdMutex::new(Vec::new()),
        });
        let source = ChecksummingSource::new(Arc::clone(&stub) as Arc<dyn TransferSource>);
        let (mut rx, mut scan) = source.scan(None, Arc::default());
        let mut got = std::collections::BTreeMap::new();
        while let Some(h) = rx.recv().await {
            got.insert(h.relative_path.clone(), h);
        }
        scan.finish().await.unwrap();
        assert!(got["l"].checksum.is_empty() && got["l"].link.is_some());
        assert!(!got["ok.txt"].checksum.is_empty());
        let opened = stub.opened.lock().unwrap().clone();
        assert!(
            !opened.iter().any(|name| name.as_str() == "l"),
            "the link is never opened: {opened:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod raw_name_filter_tests {
    use super::*;

    /// The relative paths `filter_headers` lets through for `exclude`.
    async fn kept(exclude: &[&str], headers: Vec<FileHeader>) -> Vec<String> {
        let mut filter = FileFilter::default();
        filter.exclude_files = exclude.iter().map(|p| p.to_string()).collect();
        let (in_tx, in_rx) = mpsc::channel(8);
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let task = tokio::spawn(filter_headers(in_rx, out_tx, filter, PathBuf::from("/src")));
        for header in headers {
            in_tx.send(header).await.unwrap();
        }
        drop(in_tx);
        let mut kept = Vec::new();
        while let Some(header) = out_rx.recv().await {
            kept.push(header.relative_path);
        }
        task.await.unwrap();
        kept
    }

    /// cr-ecm2-2: a scanned header whose name is not valid UTF-8 is
    /// filtered by the name's own bytes, which the scan carries beside the
    /// lossy text. `?` counts one byte of it: the file named `0xFF` then
    /// `.txt` is left out by `?.txt` and passes `???.txt`. Filtered by its
    /// text — where the bad byte is the three bytes of U+FFFD — it was the
    /// other way round.
    #[tokio::test]
    async fn a_header_is_filtered_by_its_names_own_bytes() {
        let headers = || {
            let header = |text: &str, raw: Option<&[u8]>| FileHeader {
                relative_path: text.to_string(),
                raw_relative_path: raw.map(<[u8]>::to_vec),
                size: 1,
                ..FileHeader::default()
            };
            vec![
                header("\u{fffd}.txt", Some(b"\xff.txt")),
                header("a.txt", None),
                header("abc.txt", None),
                header("dir/\u{fffd}.txt", Some(b"dir/\xff.txt")),
            ]
        };
        assert_eq!(kept(&["?.txt"], headers()).await, ["abc.txt"]);
        assert_eq!(
            kept(&["???.txt"], headers()).await,
            ["\u{fffd}.txt", "a.txt", "dir/\u{fffd}.txt"]
        );
        assert_eq!(
            kept(&["dir/?.txt"], headers()).await,
            ["\u{fffd}.txt", "a.txt", "abc.txt"]
        );
    }
}

/// TREE_FIDELITY D2 (slice 2): what a scan CARRIES is the same walked by
/// descriptor as walked by path — wherever nothing is exchanged while it
/// walks: every manifest header in its order (its path, raw name bytes,
/// size, time, mode, Windows metadata), every entry it reports it could not
/// read (its path, bytes, reason and kind), the count, and the move's
/// account of each file, each directory and what a file of several names
/// holds — under the filters a run walks with, keeping Windows metadata and
/// not.
#[cfg(all(test, unix))]
mod walked_either_way_tests {
    use super::*;

    #[tokio::test]
    async fn what_a_scan_carries_is_the_same_walked_by_descriptor_or_by_path() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (root, outside) = (base.join("tree"), base.join("outside"));
        let _restore =
            crate::enumeration::walk_by_descriptor_tests::every_kind_of_tree(&root, &outside);
        type Carried = (Vec<FileHeader>, Vec<Unreadable>, u64, String);
        async fn scanned(root: &Path, filter: FileFilter, preserve: bool) -> Carried {
            let unreadable: Arc<Mutex<Vec<Unreadable>>> = Arc::default();
            let source = FsTransferSource::new(root.to_path_buf());
            let (mut headers, mut scan) =
                source.scan_seeing(Some(filter), Arc::clone(&unreadable), preserve);
            let mut carried = Vec::new();
            while let Some(header) = headers.recv().await {
                carried.push(header);
            }
            let count = scan.finish().await.expect("the scan completes");
            let sightings = scan.sightings().expect("a scan that sees").recorded();
            let unreadable = unreadable.lock().unwrap().clone();
            (carried, unreadable, count, format!("{sightings:?}"))
        }
        let mut compared = 0;
        for (name, filter) in crate::enumeration::walk_by_descriptor_tests::every_filter() {
            for preserve in [true, false] {
                let held = scanned(&root, filter.clone_without_cache(), preserve).await;
                let by_path = {
                    let _by_path = crate::enumeration::walk_by_path_beneath(&root);
                    scanned(&root, filter.clone_without_cache(), preserve).await
                };
                assert_eq!(held, by_path, "{name}, Windows metadata kept {preserve}");
                if name == "none" {
                    assert!(held.0.len() > 3000, "{name}: the tree was carried");
                    assert!(!held.1.is_empty(), "{name}: what could not be read is said");
                }
                compared += 1;
            }
        }
        assert_eq!(
            compared,
            crate::enumeration::walk_by_descriptor_tests::every_filter().len() * 2
        );
    }
}

/// TREE_FIDELITY D2 (slice 2): the scan's own opens of a file the walk
/// looked at — its probe, and its read of a file of several names for a
/// move's account — open the entry the walk saw, by its name in the
/// directory that holds it, NEVER THROUGH A LINK put at that name since.
#[cfg(all(test, unix))]
mod scan_opens_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Where the scan's probe of `at` opens, or where it reads a file of
    /// several names (`content`): `at` exchanged for a link to `to` first.
    fn exchange_before(at: &Path, to: &Path, content: bool) -> impl Drop {
        struct Cleared(PathBuf, bool);
        impl Drop for Cleared {
            fn drop(&mut self) {
                let hooks = if self.1 {
                    &BEFORE_A_CONTENT_IS_OPENED_HOOKS
                } else {
                    &BEFORE_THE_SCAN_OPENS_HOOKS
                };
                if let Ok(mut hooks) = hooks.lock() {
                    hooks.retain(|(at, _)| at != &self.0);
                }
            }
        }
        let (target, to) = (at.to_path_buf(), to.to_path_buf());
        let once = std::sync::Once::new();
        let hook: ContentOpenHook = Arc::new(move |_: &Path| {
            once.call_once(|| {
                std::fs::remove_file(&target).unwrap();
                symlink(&to, &target).unwrap();
            })
        });
        let hooks = if content {
            &BEFORE_A_CONTENT_IS_OPENED_HOOKS
        } else {
            &BEFORE_THE_SCAN_OPENS_HOOKS
        };
        hooks.lock().unwrap().push((at.to_path_buf(), hook));
        Cleared(at.to_path_buf(), content)
    }

    /// Opens of `path` the system tells of, from now on — counted by the
    /// kernel as each open is made (inotify's `IN_OPEN`), not by a moment
    /// guessed after it.
    #[cfg(target_os = "linux")]
    struct Opens(std::os::unix::io::OwnedFd);

    #[cfg(target_os = "linux")]
    impl Opens {
        fn of(path: &Path) -> Self {
            use std::os::unix::io::FromRawFd as _;
            // SAFETY: plain calls; the descriptor is owned at once.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            // A guard that cannot look has proved nothing: it fails, and
            // says why — a user's instances or watches all held by others
            // as that, never as a disk with no room.
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EMFILE) {
                    panic!(
                        "no inotify instance left for this user \
                         (fs.inotify.max_user_instances): this guard cannot run ({error})"
                    );
                }
                panic!("inotify: {error}");
            }
            // SAFETY: `fd` is open and nothing else owns it.
            let owned = unsafe { std::os::unix::io::OwnedFd::from_raw_fd(fd) };
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("a path");
            // SAFETY: `fd` is open; `name` is NUL-terminated and outlives it.
            let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) };
            if watch < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ENOSPC) {
                    panic!(
                        "no inotify watch left for this user (fs.inotify.max_user_watches): this \
                         guard cannot run — watching {}",
                        path.display()
                    );
                }
                panic!("inotify watch: {error}");
            }
            Self(owned)
        }

        /// Whether anything opened it since.
        fn any(&self) -> bool {
            use std::os::unix::io::AsRawFd as _;
            let mut events = [0u8; 4096];
            // SAFETY: the buffer is writable for its length.
            let read =
                unsafe { libc::read(self.0.as_raw_fd(), events.as_mut_ptr().cast(), events.len()) };
            read > 0
        }
    }

    /// A source `src` with `good.txt`, `d/victim.txt` (and, for a read of
    /// a file of several names, its second name `d/second.txt`), and
    /// outside it `outside/secret.txt`.
    fn tree(several_names: bool) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (src, outside) = (base.join("src"), base.join("outside"));
        std::fs::create_dir_all(src.join("d")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(src.join("good.txt"), b"good").unwrap();
        std::fs::write(src.join("d/victim.txt"), b"inside").unwrap();
        if several_names {
            std::fs::hard_link(src.join("d/victim.txt"), src.join("d/second.txt")).unwrap();
        }
        std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
        (tmp, src, outside)
    }

    /// The scan of `src` as a move's (it reads files of several names):
    /// the paths it lists, and what it reports it could not read.
    async fn scanned(src: &Path) -> (Vec<String>, Vec<(String, UnreadableKind)>) {
        let unreadable: Arc<Mutex<Vec<Unreadable>>> = Arc::default();
        let source = FsTransferSource::new(src.to_path_buf());
        let (mut headers, mut scan) = source.scan_seeing(None, Arc::clone(&unreadable), true);
        // The files the scan listed (TREE_FIDELITY slice 3: not its
        // directories, which these guards do not ask about).
        let mut listed = Vec::new();
        while let Some(header) = headers.recv().await {
            if !crate::entry_kind::is_directory(&header) {
                listed.push(header.relative_path);
            }
        }
        scan.finish().await.expect("the scan completes");
        listed.sort();
        let unreadable = unreadable
            .lock()
            .unwrap()
            .iter()
            .map(|entry| (entry.path.clone(), entry.kind))
            .collect();
        (listed, unreadable)
    }

    /// The probe: a file the walk looked at as a regular file, exchanged
    /// for a link before the probe opens it — to a file outside the source,
    /// to one inside it, to nothing — is not opened through: nothing
    /// outside is opened (the kernel says no open was made of it), and the
    /// entry is what the walk saw — listed, a file whose read then fails as
    /// that file's (`tf-2a`: a link stands at its name), NOT one that
    /// vanished; every other file is listed. The control, nothing
    /// exchanged, lists them all. Opened through the link, the probe opened
    /// the file outside — and found a link to nothing gone, a file that
    /// vanished.
    #[tokio::test]
    async fn the_scans_probe_never_opens_through_a_link_put_at_a_name_it_looked_at() {
        for to in ["nothing", "outside", "inside", "dangling"] {
            let (_tmp, src, outside) = tree(false);
            let victim = src.join("d/victim.txt");
            #[cfg(target_os = "linux")]
            let opens = Opens::of(&outside.join("secret.txt"));
            let _seam = (to != "nothing").then(|| {
                let target = match to {
                    "outside" => outside.join("secret.txt"),
                    "inside" => src.join("good.txt"),
                    _ => outside.join("missing.txt"),
                };
                exchange_before(&victim, &target, false)
            });
            let (listed, unreadable) = scanned(&src).await;
            assert_eq!(
                std::fs::symlink_metadata(&victim).is_ok_and(|v| v.is_symlink()),
                to != "nothing",
                "{to}: the seam ran"
            );
            #[cfg(target_os = "linux")]
            assert!(!opens.any(), "{to}: the file outside was opened");
            assert_eq!(
                listed,
                ["d/victim.txt", "good.txt"],
                "{to}: every file listed"
            );
            assert!(
                unreadable.is_empty(),
                "{to}: nothing said to have vanished: {unreadable:?}"
            );
            // The watch sees an open when one is made.
            #[cfg(target_os = "linux")]
            {
                drop(std::fs::File::open(outside.join("secret.txt")).unwrap());
                assert!(opens.any(), "{to}: the kernel tells of an open");
            }
        }
    }

    /// The same through a local copy, end to end: the file exchanged for a
    /// link to a file outside before the probe opens it is listed and then
    /// fails, by its name, as a link at its name — the outside file's bytes
    /// are nowhere — and every other file is copied.
    #[tokio::test]
    async fn a_file_exchanged_for_a_link_before_the_probe_fails_as_that_file() {
        let (_tmp, src, outside) = tree(false);
        let dst = src.parent().unwrap().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let _seam = exchange_before(
            &src.join("d/victim.txt"),
            &outside.join("secret.txt"),
            false,
        );
        let summary = crate::transfer_session::local::run_local_session(
            &src,
            &dst,
            crate::transfer_session::local::LocalMirrorOptions::default(),
        )
        .await
        .expect("the run completes");
        assert_eq!(summary.failed_paths, ["d/victim.txt"], "{summary:?}");
        assert_eq!(std::fs::read(dst.join("good.txt")).unwrap(), b"good");
        assert!(std::fs::symlink_metadata(dst.join("d/victim.txt")).is_err());
    }

    /// The read of a file of several names for a move's account: the file
    /// exchanged for a link to a file outside the source before it is read
    /// is not read through — nothing outside is opened — and the scan goes
    /// on: the file is listed (its look stands), its second name too, and
    /// nothing is said of it. The control, nothing exchanged, reads it.
    /// Read through the link, the scan opened the file outside.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_file_of_several_names_is_never_read_through_a_link_put_at_its_name() {
        for exchanged in [false, true] {
            let (_tmp, src, outside) = tree(true);
            let victim = src.join("d/victim.txt");
            let opens = Opens::of(&outside.join("secret.txt"));
            let _seam =
                exchanged.then(|| exchange_before(&victim, &outside.join("secret.txt"), true));
            let (listed, unreadable) = scanned(&src).await;
            assert_eq!(
                std::fs::symlink_metadata(&victim).is_ok_and(|v| v.is_symlink()),
                exchanged,
                "exchanged {exchanged}: the seam ran"
            );
            assert!(
                !opens.any(),
                "exchanged {exchanged}: the file outside was opened"
            );
            assert_eq!(
                listed,
                ["d/second.txt", "d/victim.txt", "good.txt"],
                "exchanged {exchanged}: every file listed"
            );
            assert!(
                unreadable.is_empty(),
                "exchanged {exchanged}: {unreadable:?}"
            );
            drop(std::fs::File::open(outside.join("secret.txt")).unwrap());
            assert!(
                opens.any(),
                "exchanged {exchanged}: the kernel tells of an open"
            );
        }
    }
}

/// cr-ecm32-3: the scan's probe does not wait on a FIFO put in a file's
/// place: it is refused at once. Opened as any file is, it waited for a
/// writer, and the scan with it.
#[cfg(all(test, unix))]
mod fifo_scan_tests {
    use super::*;

    #[test]
    fn the_scans_probe_does_not_wait_on_a_fifo() {
        let fifo = |at: &std::path::Path| {
            let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `name` is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        };
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("pipe.bin");
        fifo(&at);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let at = at.clone();
            std::thread::spawn(move || {
                let opener = crate::enumeration::EntryOpener::by_path();
                let _ = done.send(open_for_scan(&at, &opener).is_err());
            });
        }
        let Ok(refused) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the scan's probe waited on the FIFO");
        };
        assert!(refused, "a FIFO is no file to send");
    }
}

/// TREE_FIDELITY D4 (slice 3): which directories a scan carries, decided as
/// its walk leaves each — what the manifest says of them, under each kind
/// of selection a run makes.
#[cfg(all(test, unix))]
mod directory_entries_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// Every entry a scan put on its manifest, in order: its name and
    /// whether it is a directory's.
    async fn scanned(root: &Path, filter: FileFilter) -> (Vec<(String, bool)>, Vec<String>) {
        let unreadable = Arc::new(Mutex::new(Vec::new()));
        let source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(root.to_path_buf()));
        let (mut rx, mut scan) =
            FilteredSource::new(source, filter).scan(None, Arc::clone(&unreadable));
        let mut out = Vec::new();
        while let Some(header) = rx.recv().await {
            out.push((
                header.relative_path.clone(),
                crate::entry_kind::is_directory(&header),
            ));
        }
        scan.finish().await.expect("the scan completes");
        let unread = unreadable
            .lock()
            .unwrap()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        (out, unread)
    }

    fn directories(entries: &[(String, bool)]) -> Vec<String> {
        let mut found: Vec<String> = entries
            .iter()
            .filter(|(_, directory)| *directory)
            .map(|(name, _)| name.clone())
            .collect();
        found.sort();
        found
    }

    /// The tree every case walks: files, a directory physically empty, one
    /// holding only an empty one, one holding only what an exclude takes,
    /// one holding only what an include leaves, and — where this process
    /// can be refused — one that cannot be read.
    fn tree() -> (tempfile::TempDir, PathBuf, bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        for sub in [
            "photos/sub",
            "docs",
            "empty",
            "nested/inner",
            "cache",
            "locked",
        ] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        for file in [
            "a.txt",
            "photos/x.jpg",
            "photos/sub/y.jpg",
            "docs/readme.txt",
            "cache/z.tmp",
            "locked/hidden.jpg",
        ] {
            std::fs::write(root.join(file), b"x").unwrap();
        }
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let refused = std::fs::read_dir(root.join("locked")).is_err();
        (dir, root, refused)
    }

    fn unlock(root: &Path) {
        let _ =
            std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o755));
    }

    /// Each directory comes after everything beneath it, the root last.
    fn after_what_is_beneath(entries: &[(String, bool)]) {
        for (at, (name, directory)) in entries.iter().enumerate() {
            if !*directory {
                continue;
            }
            for (later, _) in &entries[at + 1..] {
                let beneath = if name.is_empty() {
                    true
                } else {
                    later.starts_with(&format!("{name}/"))
                };
                assert!(!beneath, "{later:?} is beneath {name:?} and comes after it");
            }
        }
        if let Some((last, directory)) = entries.last() {
            if entries
                .iter()
                .any(|(name, directory)| *directory && name.is_empty())
            {
                assert!(
                    last.is_empty() && *directory,
                    "the root comes last: {entries:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_scan_carries_the_directories_the_run_selects() {
        let (_dir, root, refused) = tree();
        let unread_root = root.clone();
        let _unlock = scopeguard(move || unlock(&unread_root));

        // No filter: every directory read whole, the empty ones too, and the
        // source itself; one that could not be read is its failure, and no
        // directory's entry.
        let (entries, unread) = scanned(&root, FileFilter::default()).await;
        after_what_is_beneath(&entries);
        let mut every = vec![
            "",
            "cache",
            "docs",
            "empty",
            "nested",
            "nested/inner",
            "photos",
            "photos/sub",
        ];
        if refused {
            assert_eq!(unread, ["locked"], "the unreadable directory is a failure");
        } else {
            every.push("locked");
            every.sort();
        }
        assert_eq!(directories(&entries), every, "{entries:?}");

        // An exclude that takes a directory: not made.
        let mut excluded = FileFilter::default();
        excluded.exclude_files = vec!["cache".into(), "locked".into()];
        let (entries, _) = scanned(&root, excluded).await;
        assert!(
            !directories(&entries).contains(&"cache".to_string()),
            "{entries:?}"
        );

        // A directory the filter leaves nothing of: not made.
        let mut tmp = FileFilter::default();
        tmp.exclude_files = vec!["*.tmp".into(), "locked".into()];
        let (entries, _) = scanned(&root, tmp).await;
        assert!(
            !directories(&entries).contains(&"cache".to_string()),
            "{entries:?}"
        );
        assert!(
            directories(&entries).contains(&"empty".to_string()),
            "{entries:?}"
        );

        // An include: the directories on the way to what it takes, and those
        // physically empty; one holding only other files is not made.
        let mut jpg = FileFilter::default();
        jpg.include_files = vec!["*.jpg".into()];
        jpg.exclude_files = vec!["locked".into()];
        let (entries, _) = scanned(&root, jpg).await;
        after_what_is_beneath(&entries);
        assert_eq!(
            directories(&entries),
            [
                "",
                "empty",
                "nested",
                "nested/inner",
                "photos",
                "photos/sub"
            ],
            "{entries:?}"
        );

        // A list that names nothing sends nothing — no directory, no root.
        let mut nothing = FileFilter::default();
        nothing.files_from = Some(std::collections::HashSet::new());
        let (entries, _) = scanned(&root, nothing).await;
        assert!(entries.is_empty(), "{entries:?}");

        // A retry of one file makes no directory but that file's own.
        let mut one = FileFilter::default();
        one.files_from = Some([PathBuf::from("photos/sub/y.jpg")].into_iter().collect());
        one.files_from_exact = true;
        let (entries, _) = scanned(&root, one).await;
        assert_eq!(
            entries,
            [
                ("photos/sub/y.jpg".to_string(), false),
                ("photos/sub".to_string(), true),
                ("photos".to_string(), true),
                (String::new(), true),
            ],
        );

        // A list that names a directory that cannot be read: not carried —
        // it is the walk's reported failure, and no directory's entry.
        if refused {
            let mut locked = FileFilter::default();
            locked.files_from = Some([PathBuf::from("locked")].into_iter().collect());
            let (entries, unread) = scanned(&root, locked).await;
            assert!(entries.is_empty(), "{entries:?}");
            assert_eq!(unread, ["locked"]);
            // Nor a retry's directory whose entry failed, and which cannot be
            // read now.
            let mut retried = FileFilter::default();
            retried.files_from = Some([PathBuf::from("locked")].into_iter().collect());
            retried.files_from_exact = true;
            retried.files_from_directories =
                Some(Box::new([PathBuf::from("locked")].into_iter().collect()));
            let (entries, unread) = scanned(&root, retried).await;
            assert!(entries.is_empty(), "{entries:?}");
            assert_eq!(unread, ["locked"]);
        }

        // A list that names a directory carries none (LIST_JOBS rules 4
        // and 5): a `--files-from` line naming a folder is a name the source
        // reports not found — and so is a retry's entry that is not said to
        // be a directory's.
        let names = || -> std::collections::HashSet<PathBuf> {
            [PathBuf::from("empty"), PathBuf::from("docs")]
                .into_iter()
                .collect()
        };
        for exact in [false, true] {
            let mut listed = FileFilter::default();
            listed.files_from = Some(names());
            listed.files_from_exact = exact;
            let (entries, _) = scanned(&root, listed).await;
            assert!(entries.is_empty(), "exact {exact}: {entries:?}");
        }
        // D7: a retry's entries said to be a directory's that failed are
        // carried as the directories they are, and nothing else of them; a
        // list of names that says so is not a retry's, and carries none.
        for exact in [false, true] {
            let mut retried = FileFilter::default();
            retried.files_from = Some(names());
            retried.files_from_exact = exact;
            retried.files_from_directories = Some(Box::new(names()));
            let (entries, _) = scanned(&root, retried).await;
            if exact {
                assert_eq!(directories(&entries), ["", "docs", "empty"], "{entries:?}");
                assert!(
                    entries.iter().all(|(_, directory)| *directory),
                    "{entries:?}"
                );
            } else {
                assert!(entries.is_empty(), "{entries:?}");
            }
        }
    }

    /// A source that is an empty directory: its root alone (D3).
    #[tokio::test]
    async fn an_empty_source_is_its_root_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (entries, unread) = scanned(dir.path(), FileFilter::default()).await;
        assert_eq!(entries, [(String::new(), true)]);
        assert!(unread.is_empty());
        // And a source that is one file has no directory at all.
        std::fs::write(dir.path().join("one"), b"1").unwrap();
        let (entries, _) = scanned(&dir.path().join("one"), FileFilter::default()).await;
        assert_eq!(entries, [(String::new(), false)]);
    }

    /// A directory whose name is not text is carried by its bytes; two of
    /// one text are two (D-2026-11-29-1).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_directory_whose_name_is_not_text_is_carried_by_its_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        for name in [&b"x\x80"[..], &b"x\x81"[..]] {
            std::fs::create_dir(dir.path().join(std::ffi::OsStr::from_bytes(name))).unwrap();
        }
        let unreadable = Arc::new(Mutex::new(Vec::new()));
        let source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(dir.path().to_path_buf()));
        let (mut rx, mut scan) = source.scan(None, unreadable);
        let mut raw = Vec::new();
        while let Some(header) = rx.recv().await {
            assert!(crate::entry_kind::is_directory(&header));
            raw.push(header.raw_relative_path.clone());
        }
        scan.finish().await.unwrap();
        raw.sort();
        assert_eq!(
            raw,
            [None, Some(b"x\x80".to_vec()), Some(b"x\x81".to_vec())]
        );
    }

    fn scopeguard(on_drop: impl FnOnce()) -> impl Drop {
        struct Guard<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for Guard<F> {
            fn drop(&mut self) {
                if let Some(on_drop) = self.0.take() {
                    on_drop();
                }
            }
        }
        Guard(Some(on_drop))
    }
}

/// TREE_FIDELITY D1, D2, D4 (slice 5): what a source's scan puts on its
/// manifest of a link.
#[cfg(all(test, unix))]
mod link_entry_tests {
    use super::*;

    /// A link is an entry of its own kind, holding its target's bytes and
    /// nothing of a file's, and is never counted among the files the scan
    /// found; a directory that holds only a link has something carried
    /// beneath it, and is carried; no link is not carried.
    #[tokio::test]
    async fn a_link_is_an_entry_and_carries_the_directory_it_is_in() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("only")).unwrap();
        std::os::unix::fs::symlink("../x", root.join("only/l")).unwrap();
        let unreadable = Arc::new(Mutex::new(Vec::new()));
        let source = FsTransferSource::new(root.clone());
        let (mut rx, mut scan) = source.scan(None, unreadable);
        let mut headers = Vec::new();
        while let Some(header) = rx.recv().await {
            headers.push(header);
        }
        let files = scan.finish().await.unwrap();
        assert_eq!(files, 0, "a link is no file found");
        let names: Vec<(String, i32)> = headers
            .iter()
            .map(|header| (header.relative_path.clone(), header.kind))
            .collect();
        assert_eq!(
            names,
            [
                (
                    "only/l".to_string(),
                    crate::generated::ManifestEntryKind::Link as i32
                ),
                (
                    "only".to_string(),
                    crate::generated::ManifestEntryKind::Directory as i32
                ),
                (
                    String::new(),
                    crate::generated::ManifestEntryKind::Directory as i32
                ),
            ],
            "the link, the directory it is in, and the root"
        );
        let link = &headers[0];
        assert_eq!(
            crate::link::target_of(link).map(|link| link.target.clone()),
            Some(b"../x".to_vec())
        );
        assert_eq!(crate::link::breach(link), None, "nothing of a file's");
        assert!(
            scan.take_passed_over().0.is_empty(),
            "no link is not carried"
        );
    }
}

/// TREE_FIDELITY D3 (`tf-5e`): what a source's scan puts on its manifest of
/// an operand that is itself a link, typed with nothing after it.
#[cfg(all(test, unix))]
mod operand_link_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Every entry a scan of `source` sends, and what it could not read.
    async fn scanned(
        source: &FsTransferSource,
    ) -> (Vec<FileHeader>, Vec<Unreadable>, eyre::Result<u64>) {
        let unreadable = Arc::new(Mutex::new(Vec::new()));
        let (mut rx, mut scan) = source.scan(None, Arc::clone(&unreadable));
        let mut headers = Vec::new();
        while let Some(header) = rx.recv().await {
            headers.push(header);
        }
        let finished = scan.finish().await;
        let unreadable = std::mem::take(&mut *unreadable.lock().unwrap());
        (headers, unreadable, finished)
    }

    /// The link itself is the scan's one entry — under the empty name, a
    /// link's entry holding the target byte for byte and nothing of a file's,
    /// what it points to not known and not asked — for a link to a file, to
    /// a directory out of the tree, and to nothing; nothing it points to is
    /// listed or opened. Typed through it (`link/`), the directory it points
    /// to is the source, as ever.
    #[tokio::test]
    async fn a_source_typed_as_one_link_sends_that_link_alone() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
        std::fs::write(outside.join("deep/more.txt"), b"MORE").unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        symlink(outside.join("secret.txt"), src.join("to-file")).unwrap();
        symlink(&outside, src.join("to-dir")).unwrap();
        symlink("nothing/here", src.join("dangling")).unwrap();
        for name in ["to-file", "to-dir", "dangling"] {
            let target = std::fs::read_link(src.join(name)).unwrap();
            let source = FsTransferSource::of_operand(src.join(name));
            let (headers, unreadable, finished) = scanned(&source).await;
            assert_eq!(finished.unwrap(), 0, "{name}: no file found");
            assert!(unreadable.is_empty(), "{name}: {unreadable:?}");
            assert_eq!(headers.len(), 1, "{name}: {headers:?}");
            let link = &headers[0];
            assert!(crate::entry_kind::is_link(link), "{name}: {link:?}");
            assert_eq!(
                (link.relative_path.as_str(), link.raw_relative_path.as_ref()),
                ("", None),
                "{name}: the source itself"
            );
            assert_eq!(crate::link::breach(link), None, "{name}");
            let held = crate::link::target_of(link).unwrap();
            assert_eq!(held.target, target.as_os_str().as_encoded_bytes(), "{name}");
            assert_eq!(
                held.points_to,
                crate::generated::LinkPointsTo::NotKnown as i32,
                "{name}: what it points to is not asked"
            );
        }
        let through = FsTransferSource::of_operand(PathBuf::from(format!(
            "{}/",
            src.join("to-dir").display()
        )));
        let (headers, _, finished) = scanned(&through).await;
        assert_eq!(finished.unwrap(), 2, "{headers:?}");
        let mut names: Vec<String> = headers.into_iter().map(|h| h.relative_path).collect();
        names.sort();
        assert_eq!(names, ["", "deep", "deep/more.txt", "secret.txt"]);
    }

    /// A name exchanged between the scan's look at the operand and the read
    /// of its bytes is not followed: a file when it was looked at, a link out
    /// of the tree by the read — the read is refused as a link met, and
    /// nothing outside is read. (A push reads so; a daemon's served source is
    /// held the same way.)
    #[tokio::test]
    async fn a_file_operand_become_a_link_out_before_its_read_is_not_read_through() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, b"SECRET").unwrap();
        let one = dir.path().join("one.txt");
        std::fs::write(&one, b"inside").unwrap();
        let source = FsTransferSource::of_operand(one.clone());
        let (headers, unreadable, finished) = scanned(&source).await;
        assert_eq!(finished.unwrap(), 1);
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(headers.len(), 1, "{headers:?}");
        let (at, to) = (one.clone(), outside.clone());
        let _seam = crate::rooted::before_each_rooted_read(&one, move |_| {
            if std::fs::symlink_metadata(&at).is_ok_and(|found| found.is_file()) {
                std::fs::remove_file(&at).unwrap();
                symlink(&to, &at).unwrap();
            }
        });
        let refused = match source.open_file(&headers[0]).await {
            Ok(_) => panic!("read through a link"),
            Err(refused) => refused,
        };
        assert!(
            refused
                .downcast_ref::<std::io::Error>()
                .is_some_and(crate::rooted::is_through_a_link),
            "{refused:#}"
        );
    }

    /// A name exchanged between the scan's look at the operand and its read
    /// of what the link holds is not followed: a link when it was looked at,
    /// a file by the read — nothing of the file is sent or opened, and the
    /// source itself is said not read.
    #[tokio::test]
    async fn a_link_operand_become_a_file_before_its_read_sends_nothing_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        symlink("anywhere", &link).unwrap();
        let source = FsTransferSource::of_operand(link.clone());
        let at = link.clone();
        let _seam = crate::rooted::before_each_rooted_read(&link, move |_| {
            if std::fs::symlink_metadata(&at).is_ok_and(|found| found.file_type().is_symlink()) {
                std::fs::remove_file(&at).unwrap();
                std::fs::write(&at, b"a file now").unwrap();
            }
        });
        let (headers, unreadable, finished) = scanned(&source).await;
        assert!(headers.is_empty(), "{headers:?}");
        assert!(
            !unreadable.is_empty() || finished.is_err(),
            "the source is said not read: {unreadable:?} {finished:?}"
        );
    }
}
