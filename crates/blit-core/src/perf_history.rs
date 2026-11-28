//! Local performance history writer for adaptive planning.
//!
//! Records summarized run information to a capped JSONL file under the user's
//! config directory. The data stays on-device and can be toggled via the CLI
//! (`blit diagnostics perf --enable/--disable`).

use crate::config;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::{Context, Result};
use serde::{Deserialize, Serialize};

const DEFAULT_MAX_BYTES: u64 = 1_000_000; // ~1 MiB cap per design docs
const SETTINGS_FILE: &str = "settings.json";

/// Current schema version for PerformanceRecord.
///
/// Bump this when making changes to the record format. Old records without a
/// version field deserialize as version 0 thanks to `#[serde(default)]`.
///
/// Version history:
///   0 - implicit (records written before versioning was added)
///   1 - added schema_version field
///   2 - added `run_kind` to separate measurement lanes (real transfer
///       vs dry-run vs null-sink vs bench). Pre-v2 records carry their
///       lane implicitly in `options.dry_run` and
///       `fast_path == Some("null_sink")`; migration derives `run_kind`
///       from those without touching `mode`. R56-F1.
///   3 - route identity (PERF_HISTORY_PLANNING ph-1): `topology`,
///       `local_role`, `initiator`, `peer_key`. Every field is
///       serde-defaulted; pre-v3 records were only ever written by the
///       local CLI session path (the sole writer that existed), so the
///       defaults (local / source / cli / no peer key) are historically
///       accurate — migration stamps the version without deriving
///       anything.
pub const CURRENT_SCHEMA_VERSION: u32 = 3;

/// High-level category of a transfer run (intent-side).
///
/// `mode` answers "what was the operator asking for?" — copy or mirror.
/// Orthogonal to `RunKind`, which answers "what kind of measurement is
/// this record?" — a real transfer, a dry-run, a null-sink benchmark,
/// etc. A `(mode=Mirror, run_kind=DryRun)` record means the user asked
/// for a mirror operation but routed it through the dry-run path; that
/// record should NOT teach the seed store anything about real-mirror
/// transfer cost (no writes happened).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    Copy,
    Mirror,
}

/// Measurement lane for a [`PerformanceRecord`]. Determines whether
/// the record is eligible to feed real-transfer aggregates. R56-F1
/// (historical, engine era): dry-run and null-sink records taught the
/// since-retired tuner that destination writes were free; filtering by
/// `run_kind == Real` is the single chokepoint that closes that class
/// of contamination for any consumer (`blit profile` today).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    /// Normal production transfer. Eligible for seed learning and
    /// auto-tune aggregates.
    #[default]
    Real,
    /// `--dry-run`: plan-and-stop, no writes happened. Useful for
    /// debugging but not representative of real transfer cost.
    DryRun,
    /// `--null` / null-sink benchmark: pipeline ran, destination
    /// writes discarded. Useful for diagnostics but writes were zero
    /// cost.
    NullSink,
    /// `blit bench transfer` (planned 0.2.0 verb): real source reads,
    /// null destination. Separate measurement lane.
    BenchTransfer,
    /// `blit bench wire` (planned 0.2.0 verb): synthetic source,
    /// null destination. Pure data-plane measurement.
    BenchWire,
}

impl RunKind {
    /// True iff the record is a "real transfer" — eligible to feed
    /// the seed store and the local auto-tune bucket aggregates.
    /// R56-F1: every consumer of historical
    /// records that drives production behavior MUST filter on this
    /// before consulting per-record fields.
    pub fn is_real_transfer(&self) -> bool {
        matches!(self, RunKind::Real)
    }
}

/// Where the two ends of the recorded session lived (v3, ph-1).
///
/// Orthogonal to [`TransferMode`] (operator intent) and [`RunKind`]
/// (measurement lane): topology answers "which machines were
/// involved?" so per-route aggregates and seeds never mix a local
/// disk-to-disk run with a wire transfer.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    /// Both ends on this machine (the classic local session).
    #[default]
    Local,
    /// One end here, one end on a daemon across the wire.
    Remote,
    /// Delegated remote→remote: neither data end is this process's
    /// filesystem (coordinator), or this end is a delegated daemon
    /// participant.
    RemoteToRemote,
}

/// Which part this process played in the recorded session (v3, ph-1).
///
/// For `Topology::Local` the process owns both ends; those records use
/// `Source` by convention (the run is one machine — the distinction
/// only exists once a session splits across machines).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LocalRole {
    #[default]
    Source,
    Destination,
    /// Delegated remote→remote initiator that moved no bytes itself
    /// (`blit src:// dst://` CLI coordinating two daemons).
    Coordinator,
}

/// What kind of process initiated the recorded session (v3, ph-1).
///
/// A daemon-served push and a daemon-served pull are distinct rows a
/// single `daemon_served` bucket would have collapsed; `initiator`
/// keeps the CLI-initiated and daemon-initiated (delegated) variants
/// separate. Responder-side records tag the initiator by best wire
/// knowledge: the session protocol does not identify the peer's
/// process kind, so served sessions record `Cli` (the delegated
/// dst-daemon→src-daemon serve is indistinguishable on the wire today;
/// wire changes are out of ph-1's scope).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Initiator {
    #[default]
    Cli,
    Daemon,
}

/// Route identity for one recorded session end, as that end
/// experienced it (v3, ph-1). Callers that run a session build one of
/// these and attach it via [`PerformanceRecord::with_route`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTag {
    pub topology: Topology,
    pub local_role: LocalRole,
    pub initiator: Initiator,
    /// Stable destination identity for seed/aggregate keying:
    /// endpoint host + destination root for remote routes, the
    /// destination root for local ones. Plain text — the file is
    /// on-device and debuggable.
    pub peer_key: Option<String>,
}

/// Comparison policy snapshot for performance history. Distinct
/// from `generated::ComparisonMode` (proto enum) because the perf
/// history file is JSONL and shouldn't depend on the generated
/// proto serialization surface. R59 finding #5: pre-fix the
/// tuning window keyed on `checksum: bool` alone, mixing
/// SizeMtime / SizeOnly / Force / IgnoreTimes records into the
/// same bucket.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CompareModeSnapshot {
    #[default]
    SizeMtime,
    Checksum,
    SizeOnly,
    Force,
    IgnoreTimes,
}

/// Snapshot of the options that influence performance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptionSnapshot {
    pub dry_run: bool,
    pub preserve_symlinks: bool,
    pub include_symlinks: bool,
    pub skip_unchanged: bool,
    /// Legacy boolean — kept for back-compat with pre-R59
    /// history records. New records also set `compare_mode` to
    /// preserve the user's intent across the four non-default
    /// comparison policies. Tuning window selection should key
    /// on `compare_mode`; this bool stays as the legacy fallback.
    pub checksum: bool,
    /// R59 finding #5: full comparison policy. `serde(default)`
    /// so old records (which lack this field) deserialize as
    /// `SizeMtime`, which is the historical default behavior.
    #[serde(default)]
    pub compare_mode: CompareModeSnapshot,
    pub workers: usize,
}

/// Telemetry-free performance record captured after each run.
///
/// The `schema_version` field tracks the format version for migration support.
/// See [`CURRENT_SCHEMA_VERSION`] for the version history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceRecord {
    #[serde(default)]
    pub schema_version: u32,
    pub timestamp_epoch_ms: u128,
    pub mode: TransferMode,
    /// R56-F1: measurement lane. Pre-v2 records omit this; the
    /// migration derives it from `options.dry_run` and
    /// `fast_path == Some("null_sink")`. Filtering on
    /// `run_kind.is_real_transfer()` is the single chokepoint
    /// that keeps dry-run / null-sink / bench records out of
    /// production training data.
    #[serde(default)]
    pub run_kind: RunKind,
    /// v3 (ph-1): where the session's ends lived. Serde-defaulted so
    /// v0–v2 records (all written by the local CLI path) stay loadable
    /// with historically-accurate values.
    #[serde(default)]
    pub topology: Topology,
    /// v3 (ph-1): the part this process played.
    #[serde(default)]
    pub local_role: LocalRole,
    /// v3 (ph-1): what kind of process initiated the session.
    #[serde(default)]
    pub initiator: Initiator,
    /// v3 (ph-1): stable destination identity for keying; see
    /// [`RouteTag::peer_key`].
    #[serde(default)]
    pub peer_key: Option<String>,
    pub source_fs: Option<String>,
    pub dest_fs: Option<String>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub options: OptionSnapshot,
    pub fast_path: Option<String>,
    pub planner_duration_ms: u128,
    pub transfer_duration_ms: u128,
    pub stall_events: u32,
    pub error_count: u32,
    #[serde(default)]
    pub tar_shard_tasks: u32,
    #[serde(default)]
    pub tar_shard_files: u32,
    #[serde(default)]
    pub tar_shard_bytes: u64,
    #[serde(default)]
    pub raw_bundle_tasks: u32,
    #[serde(default)]
    pub raw_bundle_files: u32,
    #[serde(default)]
    pub raw_bundle_bytes: u64,
    #[serde(default)]
    pub large_tasks: u32,
    #[serde(default)]
    pub large_bytes: u64,
}

impl PerformanceRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: TransferMode,
        source_fs: Option<String>,
        dest_fs: Option<String>,
        file_count: usize,
        total_bytes: u64,
        options: OptionSnapshot,
        fast_path: Option<String>,
        planner_duration_ms: u128,
        transfer_duration_ms: u128,
        stall_events: u32,
        error_count: u32,
    ) -> Self {
        // R56-F1: derive `run_kind` from the call-site inputs. The
        // callers that need a specific kind (bench verbs, future
        // synthetic source) should mutate `record.run_kind` after
        // construction; this default infers from existing fields so
        // we don't have to thread a new parameter through every
        // caller right now.
        let run_kind = if options.dry_run {
            RunKind::DryRun
        } else if fast_path.as_deref() == Some("null_sink") {
            RunKind::NullSink
        } else {
            RunKind::Real
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            timestamp_epoch_ms: now.as_millis(),
            mode,
            run_kind,
            topology: Topology::Local,
            local_role: LocalRole::Source,
            initiator: Initiator::Cli,
            peer_key: None,
            source_fs,
            dest_fs,
            file_count,
            total_bytes,
            options,
            fast_path,
            planner_duration_ms,
            transfer_duration_ms,
            stall_events,
            error_count,
            tar_shard_tasks: 0,
            tar_shard_files: 0,
            tar_shard_bytes: 0,
            raw_bundle_tasks: 0,
            raw_bundle_files: 0,
            raw_bundle_bytes: 0,
            large_tasks: 0,
            large_bytes: 0,
        }
    }

    /// Attach a [`RouteTag`] (v3, ph-1). Builder-shaped so the
    /// too-many-arguments `new` does not grow four more parameters.
    pub fn with_route(mut self, route: RouteTag) -> Self {
        self.topology = route.topology;
        self.local_role = route.local_role;
        self.initiator = route.initiator;
        self.peer_key = route.peer_key;
        self
    }
}

/// Process-wide writer serialization (ph-1 writer safety). Every
/// append and every compaction in this process runs under this lock,
/// so concurrent session completions (the daemon spawns served
/// transfers independently) cannot interleave an append with a
/// rotation and lose a record. Across processes nothing is locked: an
/// append is one appending write ([`append_record_line`]), each rewrite
/// is staged in a file of its own and renamed into place whole
/// (perf-history-shared-temp-name), and a rotation is skipped when it
/// sees the file grow while it trimmed. An
/// append another process makes after that check, or into the file the
/// rename has just replaced, is lost with it.
static WRITER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Append `record` to the history at `path` as one line, in ONE write of
/// the whole line with its newline — and a newline before it when the
/// history ends in a cut line ([`record_line`]) — on a handle opened for
/// appending.
///
/// perf-history-append-two-writes: the record went out as `writeln!` — the
/// line, then its newline, two writes — and nothing serialises the writes
/// of two processes (two `blit` commands sharing the user's store): another
/// record landed between a line and its newline, and the two came out as
/// one line no reader can parse, both records lost, and an empty line.
///
/// What one write promises, and what it does not:
/// - Appending positions every write at the end of the file, whoever else
///   appends (the standard library's own guarantee for `append`).
/// - On Linux (`O_APPEND`) one `write(2)` of a record this small to a
///   local file goes in whole, and another appending writer's bytes land
///   before it or after it, never inside it: the kernel writes it at the
///   end under the file's own lock. Measured on tmpfs and Btrfs by
///   `appenders_at_once_never_tear_a_record` below. macOS takes the same
///   `O_APPEND` path; it is not run here.
/// - On Windows the standard library opens an appending handle with
///   `FILE_APPEND_DATA` and without `FILE_WRITE_DATA`, and writes with no
///   offset (`NtWriteFile`); that writes go to the end of the file, one
///   after another, is the system's documented behaviour, not something run
///   here.
/// - Nowhere is the whole line promised to go in one write: a full disk, or
///   a file system that takes less, writes part, and `write_all` writes the
///   rest after it, where another writer may come between. A network file
///   system may not keep appends from two machines apart at all. A reader
///   passes over a line that is not a whole record
///   ([`read_records_from_path`]).
fn append_record_line(path: &Path, record: &PerformanceRecord) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open performance history file {}", path.display()))?;
    let line = record_line(path, record)?;
    file.write_all(line.as_bytes())
        .context("write performance record")
}

/// What one append writes: `record` and its newline, and before them a
/// newline when the history at `path` ends inside a line.
///
/// perf-append-after-cut-line: a writer killed in the middle of a record
/// leaves a last line with no end, and the next record was written straight
/// after it: the two were one line no reader can parse, and the new record
/// was lost. Ending the cut line first — in the same single write as the
/// record, so [`append_record_line`]'s one-write rule holds — leaves it a
/// line of its own, which the reader passes over, as the job log ends a
/// torn line (`job_log::close_interrupted`).
///
/// The last byte is read through a handle of its own, so the appending
/// handle is never moved. Two appenders that find the same cut line at once
/// both begin with a newline, and an empty line stands between their
/// records, which the reader and the trim pass over; one that looks while
/// another's record is going in may do the same.
fn record_line(path: &Path, record: &PerformanceRecord) -> Result<String> {
    let mut line = String::new();
    if ends_inside_a_line(path)
        .with_context(|| format!("failed to read performance history file {}", path.display()))?
    {
        line.push('\n');
    }
    line.push_str(&serde_json::to_string(record).context("serialize performance record")?);
    line.push('\n');
    Ok(line)
}

/// Whether the file at `path` has bytes after its last newline: a last
/// line with no end. No file, or an empty one, has none.
fn ends_inside_a_line(path: &Path) -> std::io::Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// One performance-history store rooted at a directory (ph-1).
///
/// The CLI store lives under the user's config dir ([`Self::user`]);
/// the daemon owns a separate store in its writable service data
/// directory ([`Self::daemon`], ruling R5) because the documented
/// service unit runs `ProtectHome=read-only` — and even a writable
/// config dir would be the service account's, invisible to the
/// operator. Enable/disable settings live inside each store's
/// directory, so the toggle controls whichever store the recording
/// process owns.
#[derive(Debug, Clone)]
pub struct HistoryStore {
    dir: PathBuf,
}

impl HistoryStore {
    /// The operator's store: the user config directory.
    pub fn user() -> Result<Self> {
        Ok(Self {
            dir: config::config_dir()?,
        })
    }

    /// The daemon's store: systemd's `$STATE_DIRECTORY` when the unit
    /// sets `StateDirectory=` (the explicitly writable service data
    /// directory under `ProtectSystem=strict`), else the process
    /// config dir (foreground / dev runs, where it is writable).
    pub fn daemon() -> Result<Self> {
        Ok(Self {
            dir: config::daemon_state_dir()?,
        })
    }

    /// A store rooted at an explicit directory (tests, tools).
    pub fn at_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn history_path(&self) -> PathBuf {
        self.dir.join("perf_local.jsonl")
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join(SETTINGS_FILE)
    }

    fn load_settings(&self) -> Result<Settings> {
        load_settings_at(&self.settings_path())
    }

    /// Whether recording to this store is enabled (default: yes).
    pub fn enabled(&self) -> Result<bool> {
        Ok(self.load_settings()?.perf_history_enabled)
    }

    /// Persist the enablement flag for this store.
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        let mut settings = self.load_settings().unwrap_or_default();
        settings.perf_history_enabled = enabled;
        store_settings_at(&self.settings_path(), &settings)
    }

    /// Append a record, honouring this store's enable flag, under the
    /// process writer lock, with capped atomic rotation.
    ///
    /// Errors are bubbled up so callers can decide whether to log or
    /// ignore them.
    pub fn append(&self, record: &PerformanceRecord) -> Result<()> {
        if !self.enabled()? {
            return Ok(());
        }

        let path = self.history_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create performance history directory {}",
                    parent.display()
                )
            })?;
        }

        let _writer = WRITER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        append_record_line(&path, record)?;
        enforce_size_cap(&path, DEFAULT_MAX_BYTES)?;
        Ok(())
    }

    /// Remove this store's history file. `Ok(true)` if it existed.
    pub fn clear(&self) -> Result<bool> {
        let _writer = WRITER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match fs::remove_file(self.history_path()) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// Load up to `limit` most-recent records (0 = all), migrated.
    pub fn read_recent_records(&self, limit: usize) -> Result<Vec<PerformanceRecord>> {
        read_records_from_path(&self.history_path(), limit)
    }
}

/// Where and how one session end records itself (ph-1): the store it
/// owns plus the route as this end experienced it.
#[derive(Debug, Clone)]
pub struct RecordSink {
    pub store: HistoryStore,
    pub route: RouteTag,
}

/// Append a record to the user (CLI) performance history store.
///
/// Back-compat wrapper over [`HistoryStore::user`]; see
/// [`HistoryStore::append`] for the gating and safety contract.
pub fn append_local_record(record: &PerformanceRecord) -> Result<()> {
    HistoryStore::user()?.append(record)
}

/// Migrate a record from an older schema version to the current version.
///
/// Returns the record with `schema_version` set to `CURRENT_SCHEMA_VERSION`.
/// Future migrations (e.g., field renames, type changes) should be added here
/// as version-gated transformations.
pub fn migrate_record(mut record: PerformanceRecord) -> PerformanceRecord {
    // v0 → v1: no field changes; v1 just stamped the version field.
    //
    // v1 → v2: introduced `run_kind`. Older records didn't carry it
    // explicitly; the lane was implicit in `options.dry_run` and
    // `fast_path == Some("null_sink")`. R56-F1: derive the kind
    // without touching `mode` (which already correctly captures
    // copy vs mirror — old mirror records stay mirror, not
    // collapsed to Copy).
    //
    // We re-derive on every load below v2 — serde's #[serde(default)]
    // on the field gives us RunKind::Real for a missing-field
    // deserialize, which is the WRONG default for a dry-run record
    // whose run_kind we never wrote. The explicit migration here
    // is what makes loaded-from-v1 dry-run records actually carry
    // the DryRun lane.
    if record.schema_version < 2 {
        record.run_kind = if record.options.dry_run {
            RunKind::DryRun
        } else if record.fast_path.as_deref() == Some("null_sink") {
            RunKind::NullSink
        } else {
            RunKind::Real
        };
    }
    // v2 → v3: route identity fields. Nothing to derive — pre-v3
    // records were only ever written by the local CLI session path, so
    // the serde defaults (local / source / cli / no peer key) already
    // hold; the version stamp is the whole migration.
    record.schema_version = CURRENT_SCHEMA_VERSION;
    record
}

/// Load up to `limit` most-recent records (`0` = all) from the user
/// (CLI) store, each migrated to [`CURRENT_SCHEMA_VERSION`].
///
/// Back-compat wrapper over [`HistoryStore::read_recent_records`].
pub fn read_recent_records(limit: usize) -> Result<Vec<PerformanceRecord>> {
    HistoryStore::user()?.read_recent_records(limit)
}

// ---------------------------------------------------------------------
// ph-2: merged reporting (ruling R5b) — `blit profile` /
// `blit diagnostics perf` read the daemon's store too and label record
// origin, so a daemon-served transfer is never invisible to the
// operator. One existing surface telling the whole truth; no new
// command.
// ---------------------------------------------------------------------

/// Which store a reported record came from (ph-2, R5b). Attached at
/// read time by [`read_merged_recent_records`] — never persisted; the
/// on-disk row is identical either way.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RecordOrigin {
    /// The operator's store under the user config dir.
    Operator,
    /// The daemon's service-data store (ruling R5).
    Daemon,
}

impl RecordOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Daemon => "daemon",
        }
    }
}

impl Topology {
    /// Stable snake_case label, identical to the serde wire form.
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
            Self::RemoteToRemote => "remote_to_remote",
        }
    }
}

impl LocalRole {
    /// Stable snake_case label, identical to the serde wire form.
    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Destination => "destination",
            Self::Coordinator => "coordinator",
        }
    }
}

impl Initiator {
    /// Stable snake_case label, identical to the serde wire form.
    pub fn label(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Daemon => "daemon",
        }
    }
}

/// A record plus the store it was read from. Serializes as the record's
/// own fields with `origin` alongside them, so the JSON row shape is
/// the ph-1 record shape plus one additive key.
#[derive(Debug, Clone, Serialize)]
pub struct MergedRecord {
    pub origin: RecordOrigin,
    #[serde(flatten)]
    pub record: PerformanceRecord,
}

/// What [`read_merged_recent_records`] found: both stores' rows merged
/// oldest-first by timestamp, capped to the newest `limit` of the
/// union, plus where each side was read from.
#[derive(Debug, Clone)]
pub struct MergedHistory {
    /// The operator store's history file (exists or not).
    pub operator_path: PathBuf,
    /// The daemon store's history file, when a distinct daemon store
    /// was found on this machine. `None` on machines with no daemon
    /// store and in dev runs where the daemon shares the config dir
    /// (those rows already appear as `operator`).
    pub daemon_path: Option<PathBuf>,
    /// Set when a daemon history file exists but could not be read —
    /// the report says so instead of silently narrowing to one store.
    pub daemon_note: Option<String>,
    pub records: Vec<MergedRecord>,
}

/// Locate a daemon store distinct from the operator's, best-effort:
/// `$STATE_DIRECTORY` when set (the daemon process itself, or an
/// operator pointing the CLI at it), else the documented systemd
/// service-data path `/var/lib/blit` (`StateDirectory=blit`,
/// `docs/DAEMON_CONFIG.md`). A candidate counts only when its history
/// file actually exists; the operator's own dir never counts (dev
/// runs share it — those rows are already operator rows).
fn daemon_store_for_reporting(operator_dir: &Path) -> Option<HistoryStore> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(raw) = std::env::var_os("STATE_DIRECTORY") {
        if let Some(first) = std::env::split_paths(&raw).next() {
            if !first.as_os_str().is_empty() {
                candidates.push(first);
            }
        }
    }
    candidates.push(PathBuf::from("/var/lib/blit"));
    candidates
        .into_iter()
        .filter(|dir| dir != operator_dir)
        .map(HistoryStore::at_dir)
        .find(|store| store.history_path().exists())
}

/// Read the operator store and (when present) the daemon store,
/// merged with origin labels (R5b). `limit` caps the merged union to
/// its newest rows (`0` = all) so neither store can push the other out
/// by being read second.
pub fn read_merged_recent_records(limit: usize) -> Result<MergedHistory> {
    let operator = HistoryStore::user()?;
    let daemon = daemon_store_for_reporting(operator.dir());
    read_merged_at(&operator, daemon.as_ref(), limit)
}

/// [`read_merged_recent_records`] with the store resolution factored
/// out (tests inject temp stores; production resolves via
/// [`HistoryStore::user`] + the daemon-store probe).
pub fn read_merged_at(
    operator: &HistoryStore,
    daemon: Option<&HistoryStore>,
    limit: usize,
) -> Result<MergedHistory> {
    let mut records: Vec<MergedRecord> = operator
        .read_recent_records(0)?
        .into_iter()
        .map(|record| MergedRecord {
            origin: RecordOrigin::Operator,
            record,
        })
        .collect();

    let mut daemon_path = None;
    let mut daemon_note = None;
    if let Some(store) = daemon {
        daemon_path = Some(store.history_path());
        match store.read_recent_records(0) {
            Ok(rows) => records.extend(rows.into_iter().map(|record| MergedRecord {
                origin: RecordOrigin::Daemon,
                record,
            })),
            Err(err) => {
                daemon_note = Some(format!(
                    "daemon history at {} could not be read: {err:#}",
                    store.history_path().display()
                ));
            }
        }
    }

    // Stable sort: equal timestamps keep operator-before-daemon
    // insertion order, and each store's own internal order.
    records.sort_by_key(|row| row.record.timestamp_epoch_ms);
    if limit > 0 && records.len() > limit {
        records.drain(..records.len() - limit);
    }

    Ok(MergedHistory {
        operator_path: operator.history_path(),
        daemon_path,
        daemon_note,
        records,
    })
}

/// One per-key aggregate row (ph-2): everything that distinguishes a
/// lane a consumer may not mix — origin, route identity, and peer key —
/// stays a separate group.
#[derive(Debug, Clone, Serialize)]
pub struct RouteAggregate {
    pub origin: RecordOrigin,
    pub topology: Topology,
    pub local_role: LocalRole,
    pub initiator: Initiator,
    pub peer_key: Option<String>,
    /// All rows in the group, any [`RunKind`].
    pub runs: usize,
    /// `RunKind::Real` rows only — the measurement lane eligible to
    /// feed planning (R56-F1). Dry-run / null-sink rows count in
    /// `runs` but never here.
    pub real_runs: usize,
    pub total_files: u64,
    pub total_bytes: u64,
    /// Mean transfer duration across all `runs`, in ms.
    pub avg_transfer_ms: f64,
}

/// Group merged records by `(origin, topology, local_role, initiator,
/// peer_key)` — deterministic label order, so text and JSON report the
/// same rows in the same sequence on every run.
pub fn aggregate_by_route(records: &[MergedRecord]) -> Vec<RouteAggregate> {
    use std::collections::BTreeMap;

    type Key = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        Option<String>,
    );
    let mut groups: BTreeMap<Key, Vec<&MergedRecord>> = BTreeMap::new();
    for row in records {
        groups
            .entry((
                row.origin.label(),
                row.record.topology.label(),
                row.record.local_role.label(),
                row.record.initiator.label(),
                row.record.peer_key.clone(),
            ))
            .or_default()
            .push(row);
    }

    groups
        .into_values()
        .map(|rows| {
            let runs = rows.len();
            let sum_ms: u128 = rows.iter().map(|r| r.record.transfer_duration_ms).sum();
            RouteAggregate {
                origin: rows[0].origin,
                topology: rows[0].record.topology,
                local_role: rows[0].record.local_role,
                initiator: rows[0].record.initiator,
                peer_key: rows[0].record.peer_key.clone(),
                runs,
                real_runs: rows
                    .iter()
                    .filter(|r| r.record.run_kind.is_real_transfer())
                    .count(),
                total_files: rows.iter().map(|r| r.record.file_count as u64).sum(),
                total_bytes: rows.iter().map(|r| r.record.total_bytes).sum(),
                avg_transfer_ms: sum_ms as f64 / runs as f64,
            }
        })
        .collect()
}

fn read_records_from_path(path: &Path, limit: usize) -> Result<Vec<PerformanceRecord>> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let mut records = Vec::new();

    for line in text_lines(File::open(path)?) {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<PerformanceRecord>(&line) {
            records.push(migrate_record(record));
        }
    }

    if limit == 0 || records.len() <= limit {
        return Ok(records);
    }

    let start = records.len().saturating_sub(limit);
    Ok(records[start..].to_vec())
}

/// The lines of a history file that are text, in order — what both the
/// reader ([`read_records_from_path`]) and the trim ([`enforce_size_cap`])
/// go through, so the two pass over the same lines.
///
/// A line that is not UTF-8 is passed over: `read_line` consumed it through
/// its newline before failing validation, so the next line follows, and one
/// corrupt line never hides the rest of the history.
/// perf-rotation-stops-on-bad-line: the trim collected every line and stopped
/// at the first such error, so one line that was not text failed every
/// append after its record was written, and the history grew past its cap.
///
/// Any other I/O error is yielded: it may not have consumed anything
/// (unreadable file, directory where the file should be), and passing over
/// it would retry the same failing read forever at 100% CPU (ph-2 red test,
/// found via the merged-read unreadable-daemon-store guard).
fn text_lines(file: File) -> impl Iterator<Item = std::io::Result<String>> {
    BufReader::new(file)
        .lines()
        .filter(|line| !matches!(line, Err(err) if err.kind() == std::io::ErrorKind::InvalidData))
}

/// Rewrite the user (CLI) history file, migrating all records to the current
/// schema version.
///
/// This is safe to call at any time. Records that fail to parse are dropped.
/// Returns the number of records migrated, or `Ok(0)` if the file doesn't exist.
///
/// Writer safety (ph-1): runs under [`WRITER_LOCK`] and stages the rewritten
/// history in a sibling temp file that is `sync_all`'d and then renamed over
/// the live file. The live file is never truncated in place, so a crash or a
/// concurrent reader can only ever observe the complete old file or the
/// complete new one.
pub fn migrate_history_file() -> Result<usize> {
    let path = HistoryStore::user()?.history_path();

    let _writer = WRITER_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if !path.exists() {
        return Ok(0);
    }

    let records = read_records_from_path(&path, 0)?;
    let count = records.len();

    let lines = records
        .iter()
        .map(|record| serde_json::to_string(record).context("serialize migrated record"))
        .collect::<Result<Vec<String>>>()?;

    write_lines_atomically(&path, &lines)?;

    Ok(count)
}

pub fn config_dir() -> Result<PathBuf> {
    config::config_dir()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settings {
    #[serde(default = "default_perf_history_enabled")]
    perf_history_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            perf_history_enabled: true,
        }
    }
}

fn default_perf_history_enabled() -> bool {
    true
}

/// Read the settings file at `path`, tolerantly: a missing or empty file is
/// the default settings, a malformed one is an error (silently resetting an
/// operator's explicit opt-out would be worse than failing loudly).
///
/// perf-settings-truncated-in-place: no build writes an empty or a
/// half-written file now ([`store_settings_at`] replaces the file whole).
/// One left by an older build — killed between emptying the file and
/// writing it, or two setters at once — cannot say which choice it was
/// written for: an empty file is read as the default, recording on, as it
/// always was; a half-written one stays an error, which the history append
/// refuses on, and the next `--enable` or `--disable` replaces either.
fn load_settings_at(path: &Path) -> Result<Settings> {
    if !path.exists() {
        return Ok(Settings::default());
    }

    let bytes = fs::read(path)
        .with_context(|| format!("failed to read perf history settings {}", path.display()))?;
    if bytes.is_empty() {
        return Ok(Settings::default());
    }

    let settings: Settings =
        serde_json::from_slice(&bytes).context("failed to parse perf history settings JSON")?;
    Ok(settings)
}

/// Persist `settings` to `path`, creating the containing directory.
///
/// perf-settings-truncated-in-place: written whole to a temp file of this
/// write's own, synced, and renamed over the old settings, as the run
/// records are ([`crate::job_record::write_document`]), so a reader sees
/// the old settings or the new, never none. The file was emptied in place
/// and then written: a reader at that moment saw an empty file and took
/// the defaults — recording on, for an operator who had turned it off —
/// or half a document, and two setters at once could tear it. Two setters
/// at once now each put a whole file in place, the later one standing; on
/// Windows a rename refused while another replaces the file fails whole.
fn store_settings_at(path: &Path, settings: &Settings) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create settings directory {}", parent.display()))?;
    }

    crate::job_record::write_document(path, settings)
        .with_context(|| format!("failed to write perf history settings {}", path.display()))
}

/// Returns whether performance history is currently enabled for the user
/// (CLI) store. Back-compat wrapper over [`HistoryStore::enabled`].
pub fn perf_history_enabled() -> Result<bool> {
    HistoryStore::user()?.enabled()
}

/// Persist the performance history enablement flag for the user (CLI) store.
/// Back-compat wrapper over [`HistoryStore::set_enabled`].
pub fn set_perf_history_enabled(enabled: bool) -> Result<()> {
    HistoryStore::user()?.set_enabled(enabled)
}

/// Remove the user (CLI) store's performance history file. Returns `Ok(true)`
/// if the file was removed, `Ok(false)` if it did not exist. Back-compat
/// wrapper over [`HistoryStore::clear`].
pub fn clear_history() -> Result<bool> {
    HistoryStore::user()?.clear()
}

/// perf-history-shared-temp-name: a temp file of this rewrite's own,
/// beside `path` — `.<file name>.<random id>.tmp`, as the run records and
/// the daemon's recent transfers are staged. [`stage_lines`] makes it new,
/// so no other writer, in this process or another, can have it. Every
/// rewrite went through one fixed name, `perf_local.jsonl.tmp`, guarded
/// only by this process's lock: two processes trimming one history at once
/// wrote into one file and renamed it into place torn, and a rename that
/// failed left it behind.
fn staged_path(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| eyre::eyre!("{} names no file", path.display()))?;
    let mut staged = OsString::from(".");
    staged.push(name);
    staged.push(format!(".{}.tmp", crate::job_log::new_run_id()?));
    Ok(path.with_file_name(staged))
}

/// Write `lines` to `tmp`, a file made new here, and `sync_all` the result,
/// removing it if anything fails after it was made. On success `tmp` is a
/// complete history file on disk, ready to be renamed over the live one.
fn stage_lines(tmp: &Path, lines: &[String]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)
        .with_context(|| format!("failed to stage history rewrite at {}", tmp.display()))?;
    let staged = (|| -> Result<()> {
        for line in lines {
            writeln!(file, "{line}")?;
        }
        file.sync_all()
            .with_context(|| format!("failed to flush staged history {}", tmp.display()))?;
        Ok(())
    })();
    drop(file);
    if staged.is_err() {
        let _ = fs::remove_file(tmp);
    }
    staged
}

/// Rename a staged file over the live history file, removing the staged
/// file if the rename fails.
fn swap_into_place(tmp: &Path, path: &Path) -> Result<()> {
    fs::rename(tmp, path)
        .inspect_err(|_| {
            let _ = fs::remove_file(tmp);
        })
        .with_context(|| {
            format!(
                "failed to swap staged history {} over {}",
                tmp.display(),
                path.display()
            )
        })
}

/// Replace `path`'s contents with `lines` atomically: stage to a sibling temp
/// file of this rewrite's own ([`staged_path`]), flush it, then rename. The
/// live file is never truncated in place, so readers and crash recovery see
/// either the whole old file or the whole new one, and two rewrites at once
/// each put a whole file in place, the last one standing.
fn write_lines_atomically(path: &Path, lines: &[String]) -> Result<()> {
    let tmp = staged_path(path)?;
    stage_lines(&tmp, lines)?;
    swap_into_place(&tmp, path)
}

/// True iff `path` is still exactly `observed_len` bytes — the cross-process
/// concurrent-append guard for [`enforce_size_cap`]. A different length means
/// another process appended while we were trimming, and swapping our trimmed
/// copy in would silently drop that record.
fn history_len_unchanged(path: &Path, observed_len: u64) -> bool {
    fs::metadata(path).map(|m| m.len()).unwrap_or(observed_len) == observed_len
}

/// Best-effort rotation that prefers keeping the newest records over enforcing the cap exactly.
/// If a concurrent writer appends while we're trimming, we skip rotation to avoid data loss.
///
/// Callers hold [`WRITER_LOCK`] — both call sites ([`HistoryStore::append`]
/// and this module's tests) take it before calling — so the lock covers
/// in-process races; [`history_len_unchanged`] narrows cross-process ones
/// (what it leaves open: [`WRITER_LOCK`]).
fn enforce_size_cap(path: &Path, max_bytes: u64) -> Result<()> {
    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    if metadata.len() <= max_bytes {
        return Ok(());
    }

    // Capture the size we observed so we can detect concurrent appends.
    let observed_len = metadata.len();

    // A line that is not text is dropped here, the lines around it kept, in
    // order, as the reader passes it over ([`text_lines`]).
    let mut lines: VecDeque<String> = text_lines(File::open(path)?)
        .collect::<std::result::Result<Vec<String>, _>>()
        .context("read performance history for rotation")?
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect();

    if lines.is_empty() {
        return Ok(());
    }

    let mut total_size: usize = lines.iter().map(|l| l.len() + 1).sum();
    while total_size as u64 > max_bytes {
        if lines.pop_front().is_none() {
            break;
        }
        total_size = lines.iter().map(|l| l.len() + 1).sum();
    }

    // Stage the trimmed history in a sibling temp file of this rotation's own
    // first: truncating the live file in place would expose a window where a
    // crash or a concurrent reader sees a half-written history.
    let tmp = staged_path(path)?;
    let survivors: Vec<String> = lines.into_iter().collect();
    stage_lines(&tmp, &survivors)?;

    // Re-read metadata to ensure nothing appended while we trimmed and staged.
    // A cross-process append would be discarded by the rename below, so drop
    // the staged copy and leave the live file alone instead.
    if !history_len_unchanged(path, observed_len) {
        let _ = fs::remove_file(&tmp);
        return Ok(());
    }

    swap_into_place(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_v0_json() -> &'static str {
        // A record without schema_version (pre-versioning format)
        r#"{"timestamp_epoch_ms":1700000000000,"mode":"copy","source_fs":null,"dest_fs":null,"file_count":10,"total_bytes":1024,"options":{"dry_run":false,"preserve_symlinks":true,"include_symlinks":false,"skip_unchanged":true,"checksum":false,"workers":4},"fast_path":null,"planner_duration_ms":50,"transfer_duration_ms":200,"stall_events":0,"error_count":0}"#
    }

    fn sample_v1_json() -> &'static str {
        r#"{"schema_version":1,"timestamp_epoch_ms":1700000000000,"mode":"mirror","source_fs":"apfs","dest_fs":"apfs","file_count":5,"total_bytes":512,"options":{"dry_run":false,"preserve_symlinks":true,"include_symlinks":false,"skip_unchanged":false,"checksum":true,"workers":2},"fast_path":"tiny","planner_duration_ms":10,"transfer_duration_ms":100,"stall_events":0,"error_count":0,"tar_shard_tasks":1,"tar_shard_files":5,"tar_shard_bytes":512,"raw_bundle_tasks":0,"raw_bundle_files":0,"raw_bundle_bytes":0,"large_tasks":0,"large_bytes":0}"#
    }

    #[test]
    fn v0_record_deserializes_with_defaults() {
        let record: PerformanceRecord =
            serde_json::from_str(sample_v0_json()).expect("deserialize v0");
        assert_eq!(record.schema_version, 0);
        assert_eq!(record.tar_shard_tasks, 0);
        assert_eq!(record.file_count, 10);
    }

    #[test]
    fn v1_record_deserializes_fully() {
        let record: PerformanceRecord =
            serde_json::from_str(sample_v1_json()).expect("deserialize v1");
        assert_eq!(record.schema_version, 1);
        assert_eq!(record.tar_shard_files, 5);
        assert_eq!(record.mode, TransferMode::Mirror);
    }

    #[test]
    fn migrate_record_stamps_current_version() {
        let old: PerformanceRecord =
            serde_json::from_str(sample_v0_json()).expect("deserialize v0");
        assert_eq!(old.schema_version, 0);

        let migrated = migrate_record(old.clone());
        assert_eq!(migrated.schema_version, CURRENT_SCHEMA_VERSION);
        // Data preserved
        assert_eq!(migrated.file_count, old.file_count);
        assert_eq!(migrated.total_bytes, old.total_bytes);
    }

    #[test]
    fn read_records_migrates_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test_history.jsonl");

        // Write a mix of v0 and v1 records
        let mut file = File::create(&path).expect("create");
        writeln!(file, "{}", sample_v0_json()).expect("write v0");
        writeln!(file, "{}", sample_v1_json()).expect("write v1");
        drop(file);

        let records = read_records_from_path(&path, 0).expect("read");
        assert_eq!(records.len(), 2);
        // Both should be migrated to current version
        assert_eq!(records[0].schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(records[1].schema_version, CURRENT_SCHEMA_VERSION);
        // Original data intact
        assert_eq!(records[0].mode, TransferMode::Copy);
        assert_eq!(records[1].mode, TransferMode::Mirror);
    }

    #[test]
    fn read_records_skips_invalid_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test_history.jsonl");

        let mut file = File::create(&path).expect("create");
        writeln!(file, "{}", sample_v0_json()).expect("write v0");
        writeln!(file, "{{not valid json}}").expect("write garbage");
        writeln!(file).expect("write empty");
        // A non-UTF-8 line: consumed through its newline by
        // `read_line` before UTF-8 validation fails, so it must be
        // SKIPPED (not spin, not fail the read) — one corrupt line
        // never hides the rest of the history.
        file.write_all(&[0xFF, 0xFE, 0xFD, b'\n'])
            .expect("write non-utf8");
        writeln!(file, "{}", sample_v1_json()).expect("write v1");
        drop(file);

        let records = read_records_from_path(&path, 0).expect("read");
        assert_eq!(records.len(), 2, "should skip invalid/empty lines");
    }

    #[test]
    fn new_record_has_current_version() {
        let options = OptionSnapshot {
            dry_run: false,
            preserve_symlinks: true,
            include_symlinks: false,
            skip_unchanged: true,
            checksum: false,
            compare_mode: CompareModeSnapshot::SizeMtime,
            workers: 4,
        };
        let record = PerformanceRecord::new(
            TransferMode::Copy,
            None,
            None,
            1,
            100,
            options,
            None,
            10,
            20,
            0,
            0,
        );
        assert_eq!(record.schema_version, CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn read_records_respects_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test_history.jsonl");

        let mut file = File::create(&path).expect("create");
        for _ in 0..5 {
            writeln!(file, "{}", sample_v0_json()).expect("write");
        }
        drop(file);

        let records = read_records_from_path(&path, 2).expect("read");
        assert_eq!(records.len(), 2, "should return only the last 2 records");
    }

    // ── R56-F1: run_kind lane + migration ──────────────────────────────

    /// Pre-v2 records carried lane in `options.dry_run` and
    /// `fast_path == Some("null_sink")`. Migration must derive the
    /// lane without collapsing `mode` — an old mirror record stays
    /// mirror.
    #[test]
    fn migration_v1_real_copy_record_lands_in_real_lane() {
        let record: PerformanceRecord =
            serde_json::from_str(sample_v0_json()).expect("deserialize v0");
        let migrated = migrate_record(record);
        assert_eq!(migrated.mode, TransferMode::Copy);
        assert_eq!(
            migrated.run_kind,
            RunKind::Real,
            "real copy record should land in Real lane"
        );
    }

    /// review explicit ask: "old mirror record migrates without
    /// becoming copy."
    #[test]
    fn migration_v1_mirror_record_preserves_mirror_mode_and_real_lane() {
        let record: PerformanceRecord =
            serde_json::from_str(sample_v1_json()).expect("deserialize v1");
        let migrated = migrate_record(record);
        assert_eq!(
            migrated.mode,
            TransferMode::Mirror,
            "mirror must NOT be collapsed to Copy by migration"
        );
        assert_eq!(
            migrated.run_kind,
            RunKind::Real,
            "non-dry-run mirror record should land in Real lane"
        );
    }

    #[test]
    fn migration_dry_run_record_lands_in_dryrun_lane() {
        // Old v1 record with options.dry_run = true and no
        // explicit run_kind field on the wire.
        let json = r#"{"schema_version":1,"timestamp_epoch_ms":1700000000000,"mode":"copy","source_fs":null,"dest_fs":null,"file_count":3,"total_bytes":100,"options":{"dry_run":true,"preserve_symlinks":true,"include_symlinks":false,"skip_unchanged":false,"checksum":false,"workers":1},"fast_path":null,"planner_duration_ms":5,"transfer_duration_ms":0,"stall_events":0,"error_count":0}"#;
        let record: PerformanceRecord = serde_json::from_str(json).expect("deserialize v1 dry-run");
        let migrated = migrate_record(record);
        assert_eq!(
            migrated.run_kind,
            RunKind::DryRun,
            "options.dry_run=true must migrate to DryRun lane"
        );
        assert_eq!(migrated.mode, TransferMode::Copy);
    }

    #[test]
    fn migration_null_sink_record_lands_in_nullsink_lane() {
        // Old v1 record with fast_path = "null_sink".
        let json = r#"{"schema_version":1,"timestamp_epoch_ms":1700000000000,"mode":"copy","source_fs":null,"dest_fs":null,"file_count":3,"total_bytes":100,"options":{"dry_run":false,"preserve_symlinks":true,"include_symlinks":false,"skip_unchanged":false,"checksum":false,"workers":1},"fast_path":"null_sink","planner_duration_ms":5,"transfer_duration_ms":2,"stall_events":0,"error_count":0}"#;
        let record: PerformanceRecord =
            serde_json::from_str(json).expect("deserialize v1 null-sink");
        let migrated = migrate_record(record);
        assert_eq!(
            migrated.run_kind,
            RunKind::NullSink,
            "fast_path=null_sink must migrate to NullSink lane"
        );
    }

    /// New records via the constructor pick up the lane from
    /// `options.dry_run` and `fast_path` so callers don't have to
    /// thread a new parameter through every existing path.
    #[test]
    fn new_record_with_dry_run_options_picks_dryrun_lane() {
        let options = OptionSnapshot {
            dry_run: true,
            preserve_symlinks: true,
            include_symlinks: false,
            skip_unchanged: true,
            checksum: false,
            compare_mode: CompareModeSnapshot::SizeMtime,
            workers: 4,
        };
        let record = PerformanceRecord::new(
            TransferMode::Mirror,
            None,
            None,
            10,
            1024,
            options,
            None,
            5,
            0,
            0,
            0,
        );
        assert_eq!(record.run_kind, RunKind::DryRun);
        assert_eq!(record.mode, TransferMode::Mirror);
    }

    #[test]
    fn new_record_with_null_sink_fast_path_picks_nullsink_lane() {
        let options = OptionSnapshot {
            dry_run: false,
            preserve_symlinks: true,
            include_symlinks: false,
            skip_unchanged: true,
            checksum: false,
            compare_mode: CompareModeSnapshot::SizeMtime,
            workers: 4,
        };
        let record = PerformanceRecord::new(
            TransferMode::Copy,
            None,
            None,
            10,
            1024,
            options,
            Some("null_sink".to_string()),
            5,
            2,
            0,
            0,
        );
        assert_eq!(record.run_kind, RunKind::NullSink);
    }

    #[test]
    fn new_record_default_is_real() {
        let options = OptionSnapshot {
            dry_run: false,
            preserve_symlinks: true,
            include_symlinks: false,
            skip_unchanged: true,
            checksum: false,
            compare_mode: CompareModeSnapshot::SizeMtime,
            workers: 4,
        };
        let record = PerformanceRecord::new(
            TransferMode::Copy,
            None,
            None,
            10,
            1024,
            options,
            None,
            5,
            10,
            0,
            0,
        );
        assert_eq!(record.run_kind, RunKind::Real);
        assert!(record.run_kind.is_real_transfer());
    }

    /// The eligibility helper is the actual chokepoint other modules
    /// gate on; pin it explicitly so changes to RunKind variants
    /// can't accidentally shift the contract.
    #[test]
    fn is_real_transfer_only_true_for_real() {
        assert!(RunKind::Real.is_real_transfer());
        assert!(!RunKind::DryRun.is_real_transfer());
        assert!(!RunKind::NullSink.is_real_transfer());
        assert!(!RunKind::BenchTransfer.is_real_transfer());
        assert!(!RunKind::BenchWire.is_real_transfer());
    }

    // ── ph-1: route identity, per-store settings, writer safety ────────

    fn sample_options() -> OptionSnapshot {
        OptionSnapshot {
            dry_run: false,
            preserve_symlinks: true,
            include_symlinks: false,
            skip_unchanged: true,
            checksum: false,
            compare_mode: CompareModeSnapshot::SizeMtime,
            workers: 4,
        }
    }

    /// A small real-lane record; `file_count` doubles as the identity
    /// the writer-safety and rotation tests match on.
    fn sample_record(file_count: usize) -> PerformanceRecord {
        PerformanceRecord::new(
            TransferMode::Copy,
            None,
            None,
            file_count,
            1024,
            sample_options(),
            None,
            1,
            2,
            0,
            0,
        )
    }

    /// schema_version 2: `run_kind` is explicit, but the v3 route
    /// fields (topology / local_role / initiator / peer_key) do not
    /// exist on the wire yet.
    fn sample_v2_json() -> &'static str {
        r#"{"schema_version":2,"timestamp_epoch_ms":1700000000000,"mode":"copy","run_kind":"real","source_fs":"apfs","dest_fs":"apfs","file_count":7,"total_bytes":2048,"options":{"dry_run":false,"preserve_symlinks":true,"include_symlinks":false,"skip_unchanged":true,"checksum":false,"compare_mode":"size_mtime","workers":4},"fast_path":null,"planner_duration_ms":11,"transfer_duration_ms":22,"stall_events":0,"error_count":0}"#
    }

    /// ph-1 migration: a v2 line has no route fields at all. Pre-v3
    /// records were only ever written by the local CLI session path, so
    /// the serde defaults are historically accurate and the load must
    /// land on local / source / cli / no peer key at v3.
    #[test]
    fn v2_record_migrates_to_local_cli_route_at_v3() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = HistoryStore::at_dir(dir.path().to_path_buf());

        let mut file = File::create(store.history_path()).expect("create");
        writeln!(file, "{}", sample_v2_json()).expect("write v2");
        drop(file);

        let records = store.read_recent_records(0).expect("read");
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(record.schema_version, 3, "v3 is the current stamp");
        assert_eq!(record.topology, Topology::Local);
        assert_eq!(record.local_role, LocalRole::Source);
        assert_eq!(record.initiator, Initiator::Cli);
        assert_eq!(record.peer_key, None);
        // Pre-existing fields survive the migration untouched.
        assert_eq!(record.file_count, 7);
        assert_eq!(record.run_kind, RunKind::Real);
    }

    /// The v1→v2 lane derivation still bites now that migration stamps
    /// v3: an old dry-run line has no `run_kind` on the wire, and
    /// serde's default (`Real`) is the wrong answer for it.
    #[test]
    fn v0_dry_run_record_still_derives_dryrun_lane_at_v3() {
        let json = r#"{"timestamp_epoch_ms":1700000000000,"mode":"copy","source_fs":null,"dest_fs":null,"file_count":3,"total_bytes":100,"options":{"dry_run":true,"preserve_symlinks":true,"include_symlinks":false,"skip_unchanged":false,"checksum":false,"workers":1},"fast_path":null,"planner_duration_ms":5,"transfer_duration_ms":0,"stall_events":0,"error_count":0}"#;
        let record: PerformanceRecord = serde_json::from_str(json).expect("deserialize v0 dry-run");
        assert_eq!(record.schema_version, 0);

        let migrated = migrate_record(record);
        assert_eq!(
            migrated.run_kind,
            RunKind::DryRun,
            "v0 dry-run lane derivation must survive the v3 stamp"
        );
        assert_eq!(migrated.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(migrated.topology, Topology::Local);
    }

    /// A remote, daemon-initiated destination-side record must survive
    /// serialize → append → read → migrate with all four route fields
    /// intact (the round-trip that per-route aggregates depend on).
    #[test]
    fn route_tag_round_trips_through_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = HistoryStore::at_dir(dir.path().to_path_buf());

        let record = sample_record(42).with_route(RouteTag {
            topology: Topology::Remote,
            local_role: LocalRole::Destination,
            initiator: Initiator::Daemon,
            peer_key: Some("host:/root".into()),
        });
        store.append(&record).expect("append");

        let records = store.read_recent_records(0).expect("read");
        assert_eq!(records.len(), 1);
        let loaded = &records[0];
        assert_eq!(loaded.topology, Topology::Remote);
        assert_eq!(loaded.local_role, LocalRole::Destination);
        assert_eq!(loaded.initiator, Initiator::Daemon);
        assert_eq!(loaded.peer_key.as_deref(), Some("host:/root"));
        assert_eq!(loaded.file_count, 42);
        assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
    }

    /// Writer-safety guard (ph-1): the daemon completes served
    /// transfers concurrently, so appends from several threads must all
    /// land. Records are small enough that the size cap never fires.
    #[test]
    fn concurrent_appends_lose_no_records() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 8;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = HistoryStore::at_dir(dir.path().to_path_buf());

        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let store = store.clone();
                scope.spawn(move || {
                    for index in 0..PER_THREAD {
                        let record = sample_record(thread * PER_THREAD + index);
                        store.append(&record).expect("append");
                    }
                });
            }
        });

        let records = store.read_recent_records(0).expect("read");
        assert_eq!(
            records.len(),
            THREADS * PER_THREAD,
            "concurrent appends must not lose records"
        );
        let mut seen: Vec<usize> = records.iter().map(|r| r.file_count).collect();
        seen.sort_unstable();
        let expected: Vec<usize> = (0..THREADS * PER_THREAD).collect();
        assert_eq!(seen, expected, "every distinct record must be present once");
    }

    /// Rotation compacts through a sibling temp file and an atomic
    /// rename, so the live file is always a whole set of parseable
    /// lines and no staging file is left behind.
    ///
    /// Branch coverage note: this exercises the ROTATION branch
    /// end-to-end. The skip branch needs an append to land between
    /// trimming and the rename, which is not reachable from outside
    /// `enforce_size_cap` without adding a test hook inside it; the
    /// guard predicate itself is covered by
    /// `history_len_guard_detects_concurrent_append` below.
    #[test]
    fn enforce_size_cap_rotates_atomically_keeping_newest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");

        let lines: Vec<String> = (0..10usize)
            .map(|i| serde_json::to_string(&sample_record(i)).expect("serialize"))
            .collect();
        // Every record serializes to the same width here, so a cap of
        // three lines keeps exactly the newest three.
        let cap = (lines.last().expect("lines").len() as u64 + 1) * 3;

        // Documented contract: callers of enforce_size_cap hold the
        // writer lock. This test is a caller.
        let _writer = WRITER_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut file = File::create(&path).expect("create");
        for line in &lines {
            writeln!(file, "{line}").expect("write");
        }
        drop(file);
        assert!(fs::metadata(&path).expect("metadata").len() > cap);

        enforce_size_cap(&path, cap).expect("rotate");

        assert!(
            fs::metadata(&path).expect("metadata").len() <= cap,
            "rotation must bring the file under the cap"
        );
        assert_eq!(
            entries_of(dir.path()),
            ["perf_local.jsonl"],
            "staging file must not survive rotation"
        );

        let records = read_records_from_path(&path, 0).expect("read");
        assert!(!records.is_empty(), "rotation must keep the newest records");
        let text = fs::read_to_string(&path).expect("read back");
        let non_empty_lines = text.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(
            non_empty_lines,
            records.len(),
            "every surviving line must be a whole parseable record"
        );

        let survivors: Vec<usize> = records.iter().map(|r| r.file_count).collect();
        let first = *survivors.first().expect("survivor");
        assert_eq!(
            survivors,
            (first..=9).collect::<Vec<usize>>(),
            "survivors must be the newest contiguous tail, ending at the newest record"
        );
    }

    /// The cross-process guard: if the file grew while we were
    /// trimming, rotation must be abandoned rather than renaming a
    /// trimmed copy over the appended record.
    #[test]
    fn history_len_guard_detects_concurrent_append() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");

        let mut file = File::create(&path).expect("create");
        writeln!(file, "{}", sample_v1_json()).expect("write");
        drop(file);

        let observed = fs::metadata(&path).expect("metadata").len();
        assert!(
            history_len_unchanged(&path, observed),
            "an untouched file must stay eligible for rotation"
        );

        let mut file = OpenOptions::new().append(true).open(&path).expect("append");
        writeln!(file, "{}", sample_v1_json()).expect("write");
        drop(file);

        assert!(
            !history_len_unchanged(&path, observed),
            "an append while trimming must abort rotation"
        );
    }

    /// perf-history-append-two-writes: many appenders at once on handles of
    /// their own, as two `blit` commands sharing the user's store are —
    /// threads stand in for them here, for none takes this process's lock.
    /// Thousands of records each: afterwards every line is one whole record,
    /// and none is lost. Through `writeln!` the line and its newline went out
    /// apart: another record landed between them, the two came out as one
    /// line no reader can parse, and an empty line followed.
    ///
    /// Empty lines are passed over here: an appender that looks at the end
    /// of the history while another's record is going in may take it for a
    /// cut line and begin with a newline (perf-append-after-cut-line,
    /// [`record_line`]). The reader and the trim pass an empty line over; a
    /// record joined to another is what this guards against.
    #[test]
    fn appenders_at_once_never_tear_a_record() {
        const WRITERS: usize = 8;
        const RECORDS: usize = 2000;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        std::thread::scope(|scope| {
            for w in 0..WRITERS {
                let path = &path;
                scope.spawn(move || {
                    for i in 0..RECORDS {
                        append_record_line(path, &sample_record(w * 100_000 + i)).expect("append");
                    }
                });
            }
        });
        let text = fs::read_to_string(&path).expect("read back");
        let mut appended = Vec::new();
        let mut torn = Vec::new();
        for line in text.lines().filter(|line| !line.is_empty()) {
            match serde_json::from_str::<PerformanceRecord>(line) {
                Ok(record) => appended.push(record.file_count),
                Err(_) => torn.push(line),
            }
        }
        assert!(
            torn.is_empty(),
            "{} lines are not one whole record, the first: {:?}",
            torn.len(),
            torn[0]
        );
        appended.sort_unstable();
        let every: Vec<usize> = (0..WRITERS)
            .flat_map(|w| (0..RECORDS).map(move |i| w * 100_000 + i))
            .collect();
        assert_eq!(appended, every, "every record is there, once");
    }

    /// perf-append-after-cut-line: a writer killed in the middle of a record
    /// leaves a last line with no end. The next record is a line of its
    /// own: the cut line is passed over alone, and the new record and every
    /// whole record before it are read. A history that ends in a line's end,
    /// or is empty, gets no empty line. The record was written straight
    /// after the cut, the two were one line no reader can parse, and the new
    /// record was lost with it.
    #[test]
    fn a_record_appended_after_a_cut_line_is_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        // Records with timestamps of their own, so their lines can be
        // compared byte for byte.
        let record = |n: usize| {
            let mut record = sample_record(n);
            record.timestamp_epoch_ms = n as u128;
            record
        };
        let line = |n: usize| serde_json::to_string(&record(n)).expect("serialize");
        let read = |path: &Path| -> Vec<usize> {
            read_records_from_path(path, 0)
                .expect("read")
                .iter()
                .map(|record| record.file_count)
                .collect()
        };

        append_record_line(&path, &record(1)).expect("append to no history");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            format!("{}\n", line(1))
        );

        let cut = line(2);
        let cut = &cut[..cut.len() / 2];
        fs::write(&path, format!("{}\n{cut}", line(1))).expect("write a cut line");
        append_record_line(&path, &record(3)).expect("append after the cut");
        assert_eq!(read(&path), [1, 3]);
        append_record_line(&path, &record(4)).expect("append after a whole line");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            format!("{}\n{cut}\n{}\n{}\n", line(1), line(3), line(4))
        );
    }

    /// perf-append-after-cut-line: appenders meeting one cut line at once,
    /// on handles of their own — threads stand in for commands. Each may
    /// find the history ending inside a line and begin its record with a
    /// line's end; two that do leave an empty line between their records,
    /// which the reader passes over. Afterwards the cut line is a line of
    /// its own, every other line is one whole record or empty, and every
    /// record is there once.
    #[test]
    fn appenders_meeting_one_cut_line_lose_no_record() {
        const WRITERS: usize = 8;
        const RECORDS: usize = 200;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        let cut = serde_json::to_string(&sample_record(1)).expect("serialize");
        let cut = &cut[..cut.len() / 2];

        // Two appenders that both looked before either wrote: both begin
        // with a line's end, and an empty line stands between them.
        fs::write(&path, cut).expect("write a cut line");
        let first = record_line(&path, &sample_record(10)).expect("first line");
        let second = record_line(&path, &sample_record(11)).expect("second line");
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(first.as_bytes()).expect("write first");
        file.write_all(second.as_bytes()).expect("write second");
        drop(file);
        let text = fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().nth(2), Some(""), "{text:?}");
        let read: Vec<usize> = read_records_from_path(&path, 0)
            .expect("read")
            .iter()
            .map(|record| record.file_count)
            .collect();
        assert_eq!(read, [10, 11]);

        fs::write(&path, cut).expect("write a cut line");
        let start = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            for w in 0..WRITERS {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    start.wait();
                    for i in 0..RECORDS {
                        append_record_line(path, &sample_record(w * 100_000 + i)).expect("append");
                    }
                });
            }
        });
        let text = fs::read_to_string(&path).expect("read back");
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some(cut), "the cut line stands alone");
        let mut appended = Vec::new();
        for line in lines.filter(|line| !line.is_empty()) {
            match serde_json::from_str::<PerformanceRecord>(line) {
                Ok(record) => appended.push(record.file_count),
                Err(_) => panic!("a line is not one whole record: {line:?}"),
            }
        }
        appended.sort_unstable();
        let every: Vec<usize> = (0..WRITERS)
            .flat_map(|w| (0..RECORDS).map(move |i| w * 100_000 + i))
            .collect();
        assert_eq!(appended, every, "every record is there, once");
    }

    /// perf-history-append-two-writes: a line that is not a whole record —
    /// two records run together into one, as the two-write append left them,
    /// or the start of one, as a writer stopped in mid-write leaves it at the
    /// end — is passed over, and every whole record around it is read.
    #[test]
    fn a_line_that_is_not_a_whole_record_is_passed_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        let line = |n: usize| serde_json::to_string(&sample_record(n)).expect("serialize");
        let cut = line(5);
        let text = format!(
            "{}\n{}{}\n\n{}\n{}",
            line(1),
            line(2),
            line(3),
            line(4),
            &cut[..cut.len() / 2]
        );
        fs::write(&path, text).expect("write");
        let read: Vec<usize> = read_records_from_path(&path, 0)
            .expect("read")
            .iter()
            .map(|record| record.file_count)
            .collect();
        assert_eq!(read, [1, 4]);
    }

    /// perf-rotation-stops-on-bad-line: a history over its cap with lines
    /// that are not text in it — one in the part the trim drops, one among
    /// the newest. The next append succeeds and trims the history under its
    /// cap: the lines that are not text are gone, and the newest records
    /// are kept whole, in order, the neighbours of the bad line among them.
    /// The trim read every line and stopped at the first that was not
    /// UTF-8: the append wrote its record and then returned that error, and
    /// so did every append after it, the history growing past its cap.
    #[test]
    fn a_line_that_is_not_text_never_stops_the_trim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = HistoryStore::at_dir(dir.path().to_path_buf());
        let path = store.history_path();
        let line = |n: usize| serde_json::to_string(&sample_record(n)).expect("serialize");
        let count = (DEFAULT_MAX_BYTES / (line(0).len() as u64 + 1)) as usize + 10;
        let mut bytes = Vec::new();
        for n in 0..count {
            if n == 2 {
                bytes.extend_from_slice(&[0xFF, 0xFE, 0xFD, b'\n']);
            }
            if n == count - 3 {
                bytes.extend_from_slice(b"{\"cut\xC3(\n");
            }
            bytes.extend_from_slice(line(n).as_bytes());
            bytes.push(b'\n');
        }
        fs::write(&path, &bytes).expect("write a history over its cap");
        assert!(bytes.len() as u64 > DEFAULT_MAX_BYTES);

        for n in count..count + 2 {
            store
                .append(&sample_record(n))
                .expect("an append does not fail for a line that is not text");
        }

        let bytes = fs::read(&path).expect("read back");
        assert!(
            bytes.len() as u64 <= DEFAULT_MAX_BYTES,
            "the history is under its cap"
        );
        assert!(
            std::str::from_utf8(&bytes).is_ok(),
            "the lines that are not text are gone"
        );
        let read: Vec<usize> = read_records_from_path(&path, 0)
            .expect("read")
            .iter()
            .map(|record| record.file_count)
            .collect();
        let first = *read.first().expect("records are kept");
        assert!(first > 2, "the front of the history is trimmed away");
        assert!(first < count - 3, "the bad line's neighbours are kept");
        assert_eq!(
            read,
            (first..count + 2).collect::<Vec<usize>>(),
            "the newest records, whole and in order"
        );
    }

    /// perf-rotation-stops-on-bad-line: the trim passes over a line that is
    /// not text as the reader does — that line dropped, every line around it
    /// kept, in order. Here the text lines alone fit the cap, so every one
    /// of them stays.
    #[test]
    fn the_trim_drops_a_line_that_is_not_text_and_keeps_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        let lines: Vec<String> = (0..6usize)
            .map(|i| serde_json::to_string(&sample_record(i)).expect("serialize"))
            .collect();
        let text_len: u64 = lines.iter().map(|line| line.len() as u64 + 1).sum();
        let mut bytes = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i == 3 {
                bytes.extend_from_slice(&[0xC0, 0xAF, b'\n']);
            }
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        fs::write(&path, &bytes).expect("write");

        let _writer = WRITER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        enforce_size_cap(&path, text_len).expect("the trim passes the bad line over");

        let expected: String = lines.iter().map(|line| format!("{line}\n")).collect();
        assert_eq!(fs::read(&path).expect("read back"), expected.into_bytes());
        assert_eq!(entries_of(dir.path()), ["perf_local.jsonl"]);
    }

    /// The names in `dir`, sorted.
    fn entries_of(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// perf-history-shared-temp-name: many rewriters of one history at once,
    /// as processes are — threads stand in for them here, for each rewrite's
    /// temp file is named at random and none takes this process's lock. Each
    /// rewrites the history with lines of its own, trims it under a cap and
    /// reads it back. Every read, and the file afterwards, is the newest
    /// lines of one writer, each line whole, in order; no temp file is left.
    /// Through the one fixed name `perf_local.jsonl.tmp` the writers wrote
    /// into one file at once: torn lines, writers mixed, renames that found
    /// nothing to rename.
    #[test]
    fn rewriters_at_once_never_tear_the_history() {
        const WRITERS: usize = 8;
        const WRITES: usize = 40;
        const LINES: usize = 40;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        // Writer `w`'s lines: each record names the writer and its place.
        let lines_of = |w: usize| -> Vec<String> {
            (0..LINES)
                .map(|i| serde_json::to_string(&sample_record(w * 1000 + i)).expect("serialize"))
                .collect()
        };
        // A cap that keeps about half of a writer's lines.
        let cap = (lines_of(WRITERS)[0].len() as u64 + 1) * (LINES as u64 / 2);
        // Whether `text` is the newest lines of one writer, each whole.
        let whole = |text: &str| -> bool {
            let places: Option<Vec<usize>> = text
                .lines()
                .map(|line| {
                    serde_json::from_str::<PerformanceRecord>(line)
                        .ok()
                        .map(|record| record.file_count)
                })
                .collect();
            let Some(places) = places else {
                return false;
            };
            let Some(&last) = places.last() else {
                return false;
            };
            let writer = last / 1000;
            last == writer * 1000 + LINES - 1
                && places
                    .iter()
                    .rev()
                    .enumerate()
                    .all(|(back, &place)| place + back == last)
        };
        let failures = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for w in 0..WRITERS {
                let (path, failures, lines) = (&path, &failures, lines_of(w));
                scope.spawn(move || {
                    for _ in 0..WRITES {
                        let rewritten = write_lines_atomically(path, &lines)
                            .and_then(|()| enforce_size_cap(path, cap));
                        if let Err(error) = rewritten {
                            failures.lock().unwrap().push(format!("write: {error:#}"));
                            continue;
                        }
                        match fs::read_to_string(path) {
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
        // same file; such a rewrite fails whole, its temp file removed, and
        // the history stays the other's. Anywhere, nothing is ever torn.
        let failed: Vec<_> = failures
            .iter()
            .filter(|failure| cfg!(unix) || !failure.starts_with("write: "))
            .collect();
        assert!(
            failed.is_empty(),
            "{} of {} rewrites went wrong ({} read back torn), the first: {}",
            failed.len(),
            WRITERS * WRITES,
            failed.iter().filter(|f| f.starts_with("torn: ")).count(),
            failed[0]
        );
        assert!(whole(&fs::read_to_string(&path).expect("read back")));
        assert_eq!(
            entries_of(dir.path()),
            ["perf_local.jsonl"],
            "no temp file is left"
        );
    }

    /// perf-history-shared-temp-name: a rewrite that fails leaves no temp
    /// file — here its rename, over a directory where the history should be.
    /// The fixed-name rewrite left `perf_local.jsonl.tmp` behind.
    #[test]
    fn a_rewrite_that_fails_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("perf_local.jsonl");
        fs::create_dir(&path).expect("a directory where the history goes");
        fs::write(path.join("inside"), b"x").expect("write inside");
        let line = serde_json::to_string(&sample_record(1)).expect("serialize");
        let _ = write_lines_atomically(&path, &[line]).expect_err("a directory stands there");
        assert_eq!(entries_of(dir.path()), ["perf_local.jsonl"]);
    }

    /// Settings live inside each store's directory, so the toggle
    /// controls whichever store the recording process owns — a disabled
    /// CLI store must not silence the daemon's store, or vice versa.
    #[test]
    fn disable_is_per_store() {
        let off_dir = tempfile::tempdir().expect("tempdir");
        let on_dir = tempfile::tempdir().expect("tempdir");
        let off = HistoryStore::at_dir(off_dir.path().to_path_buf());
        let on = HistoryStore::at_dir(on_dir.path().to_path_buf());

        off.set_enabled(false).expect("disable");
        assert!(!off.enabled().expect("read disabled store"));
        assert!(
            on.enabled().expect("read sibling store"),
            "a sibling store keeps its own (default-on) setting"
        );

        let record = sample_record(1);
        off.append(&record).expect("append to disabled store");
        on.append(&record).expect("append to enabled store");

        assert!(
            !off.history_path().exists(),
            "a disabled store must not create a history file"
        );
        assert_eq!(on.read_recent_records(0).expect("read").len(), 1);
    }

    /// Tolerant settings load: absent and empty files are the default,
    /// malformed JSON is an error (never a silent re-enable).
    #[test]
    fn load_settings_at_is_tolerant_of_missing_and_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SETTINGS_FILE);

        assert!(
            load_settings_at(&path)
                .expect("missing")
                .perf_history_enabled
        );

        File::create(&path).expect("create empty");
        assert!(load_settings_at(&path).expect("empty").perf_history_enabled);

        store_settings_at(
            &path,
            &Settings {
                perf_history_enabled: false,
            },
        )
        .expect("store");
        assert!(
            !load_settings_at(&path)
                .expect("stored")
                .perf_history_enabled
        );

        fs::write(&path, b"{not json}").expect("write garbage");
        assert!(
            load_settings_at(&path).is_err(),
            "malformed settings must surface as an error"
        );
    }

    /// perf-settings-truncated-in-place: an operator has turned recording
    /// off, and setters write that choice again while readers read it —
    /// threads stand in for commands, and share no lock. Every read is the
    /// operator's choice, recording off; no temp file is left. Truncated in
    /// place and then written, the file stood empty for a moment, and a
    /// reader took that for the defaults — recording on — and two setters at
    /// once could tear it.
    #[test]
    fn readers_never_see_the_settings_missing_while_they_are_written() {
        const SETTERS: usize = 4;
        const READERS: usize = 4;
        const ROUNDS: usize = 300;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SETTINGS_FILE);
        let off = Settings {
            perf_history_enabled: false,
        };
        store_settings_at(&path, &off).expect("the operator turns recording off");
        let failures = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..SETTERS {
                let (path, off, failures) = (&path, &off, &failures);
                scope.spawn(move || {
                    for _ in 0..ROUNDS {
                        if let Err(error) = store_settings_at(path, off) {
                            failures.lock().unwrap().push(format!("write: {error:#}"));
                        }
                    }
                });
            }
            for _ in 0..READERS {
                let (path, failures) = (&path, &failures);
                scope.spawn(move || {
                    for _ in 0..ROUNDS {
                        match load_settings_at(path) {
                            Ok(settings) if !settings.perf_history_enabled => {}
                            Ok(_) => failures.lock().unwrap().push("read: recording on".into()),
                            Err(error) => failures.lock().unwrap().push(format!("read: {error:#}")),
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().unwrap();
        // On Windows a rename may be refused while another replaces the
        // same file; such a write fails whole, its temp file removed, and
        // the settings stay the other's. Anywhere, every read is the choice.
        let failed: Vec<_> = failures
            .iter()
            .filter(|failure| cfg!(unix) || !failure.starts_with("write: "))
            .collect();
        assert!(
            failed.is_empty(),
            "{} of {} reads and writes went wrong ({} read recording on), the first: {}",
            failed.len(),
            (SETTERS + READERS) * ROUNDS,
            failed
                .iter()
                .filter(|f| f.as_str() == "read: recording on")
                .count(),
            failed[0]
        );
        assert!(
            !load_settings_at(&path)
                .expect("read back")
                .perf_history_enabled
        );
        assert_eq!(
            entries_of(dir.path()),
            [SETTINGS_FILE],
            "no temp file is left"
        );
    }

    // -----------------------------------------------------------------
    // ph-2: merged reporting (R5b) + per-key aggregates
    // -----------------------------------------------------------------

    fn stamped(file_count: usize, ts: u128, route: RouteTag) -> PerformanceRecord {
        let mut record = sample_record(file_count).with_route(route);
        record.timestamp_epoch_ms = ts;
        record
    }

    fn route(
        topology: Topology,
        local_role: LocalRole,
        initiator: Initiator,
        peer_key: Option<&str>,
    ) -> RouteTag {
        RouteTag {
            topology,
            local_role,
            initiator,
            peer_key: peer_key.map(str::to_string),
        }
    }

    /// R5b: rows from both stores come back origin-labeled, merged
    /// oldest-first by timestamp, and the limit caps the UNION's newest
    /// rows — neither store can push the other out by being read second.
    #[test]
    fn merged_read_labels_origin_and_caps_the_union() {
        let op_dir = tempfile::tempdir().expect("op dir");
        let dm_dir = tempfile::tempdir().expect("dm dir");
        let operator = HistoryStore::at_dir(op_dir.path().to_path_buf());
        let daemon = HistoryStore::at_dir(dm_dir.path().to_path_buf());

        let remote_src = || route(Topology::Remote, LocalRole::Source, Initiator::Cli, None);
        operator
            .append(&stamped(1, 100, remote_src()))
            .expect("append");
        operator
            .append(&stamped(3, 300, remote_src()))
            .expect("append");
        daemon
            .append(&stamped(2, 200, remote_src()))
            .expect("append");
        daemon
            .append(&stamped(4, 400, remote_src()))
            .expect("append");

        let merged = read_merged_at(&operator, Some(&daemon), 0).expect("merged");
        assert_eq!(merged.operator_path, operator.history_path());
        assert_eq!(merged.daemon_path.as_deref(), Some(&*daemon.history_path()));
        assert!(merged.daemon_note.is_none());
        let shape: Vec<(u128, RecordOrigin)> = merged
            .records
            .iter()
            .map(|r| (r.record.timestamp_epoch_ms, r.origin))
            .collect();
        assert_eq!(
            shape,
            vec![
                (100, RecordOrigin::Operator),
                (200, RecordOrigin::Daemon),
                (300, RecordOrigin::Operator),
                (400, RecordOrigin::Daemon),
            ]
        );

        let capped = read_merged_at(&operator, Some(&daemon), 3).expect("capped");
        let shape: Vec<u128> = capped
            .records
            .iter()
            .map(|r| r.record.timestamp_epoch_ms)
            .collect();
        assert_eq!(shape, vec![200, 300, 400], "cap keeps the union's newest");
    }

    /// No daemon store on the machine: pure operator report, no daemon
    /// path, no note.
    #[test]
    fn merged_read_without_daemon_store_is_operator_only() {
        let op_dir = tempfile::tempdir().expect("op dir");
        let operator = HistoryStore::at_dir(op_dir.path().to_path_buf());
        operator
            .append(&stamped(
                1,
                100,
                route(Topology::Local, LocalRole::Source, Initiator::Cli, None),
            ))
            .expect("append");

        let merged = read_merged_at(&operator, None, 0).expect("merged");
        assert!(merged.daemon_path.is_none());
        assert!(merged.daemon_note.is_none());
        assert_eq!(merged.records.len(), 1);
        assert_eq!(merged.records[0].origin, RecordOrigin::Operator);
    }

    /// A daemon history that exists but cannot be read must be SAID —
    /// the report notes it instead of silently narrowing to one store.
    #[test]
    fn merged_read_reports_unreadable_daemon_store() {
        let op_dir = tempfile::tempdir().expect("op dir");
        let dm_dir = tempfile::tempdir().expect("dm dir");
        let operator = HistoryStore::at_dir(op_dir.path().to_path_buf());
        let daemon = HistoryStore::at_dir(dm_dir.path().to_path_buf());
        operator
            .append(&stamped(
                1,
                100,
                route(Topology::Local, LocalRole::Source, Initiator::Cli, None),
            ))
            .expect("append");
        // A directory where the history FILE should be: exists() is
        // true, opening for read fails.
        fs::create_dir(daemon.history_path()).expect("dir in place of file");

        let merged = read_merged_at(&operator, Some(&daemon), 0).expect("merged");
        assert_eq!(merged.records.len(), 1, "operator rows still report");
        assert!(
            merged
                .daemon_note
                .as_deref()
                .is_some_and(|n| n.contains("could not be read")),
            "note: {:?}",
            merged.daemon_note
        );
    }

    /// ph-2 aggregates: origin, route identity, and peer key each split
    /// the group — and only `RunKind::Real` rows count as `real_runs`
    /// (R56-F1's lane rule carried into reporting).
    #[test]
    fn aggregates_stay_separate_per_key_origin_and_lane() {
        let key_a = || {
            route(
                Topology::Remote,
                LocalRole::Source,
                Initiator::Cli,
                Some("hostA:/data/"),
            )
        };
        let mut dry = stamped(5, 300, key_a());
        dry.run_kind = RunKind::DryRun;
        let rows = vec![
            MergedRecord {
                origin: RecordOrigin::Operator,
                record: stamped(10, 100, key_a()),
            },
            MergedRecord {
                origin: RecordOrigin::Operator,
                record: stamped(20, 200, key_a()),
            },
            MergedRecord {
                origin: RecordOrigin::Operator,
                record: dry,
            },
            // Same key, other store: separate row (a daemon-served run
            // and an operator run must never blend).
            MergedRecord {
                origin: RecordOrigin::Daemon,
                record: stamped(7, 400, key_a()),
            },
            // Other key, same store: separate row.
            MergedRecord {
                origin: RecordOrigin::Operator,
                record: stamped(
                    1,
                    500,
                    route(
                        Topology::Remote,
                        LocalRole::Source,
                        Initiator::Cli,
                        Some("hostB:/data/"),
                    ),
                ),
            },
        ];

        let aggs = aggregate_by_route(&rows);
        assert_eq!(aggs.len(), 3, "origin + peer key both split: {aggs:?}");

        let find = |origin: RecordOrigin, key: &str| {
            aggs.iter()
                .find(|a| a.origin == origin && a.peer_key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing {origin:?}/{key}: {aggs:?}"))
        };
        let op_a = find(RecordOrigin::Operator, "hostA:/data/");
        assert_eq!(op_a.runs, 3);
        assert_eq!(op_a.real_runs, 2, "dry-run counts in runs, never real_runs");
        assert_eq!(op_a.total_files, 35);
        let dm_a = find(RecordOrigin::Daemon, "hostA:/data/");
        assert_eq!((dm_a.runs, dm_a.real_runs, dm_a.total_files), (1, 1, 7));
        let op_b = find(RecordOrigin::Operator, "hostB:/data/");
        assert_eq!((op_b.runs, op_b.total_files), (1, 1));
    }
}
