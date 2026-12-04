//! Role-parameterized session suite (otp-3).
//!
//! Every fixture runs under BOTH role assignments — the initiator as
//! SOURCE (push-shaped) and the initiator as DESTINATION (pull-shaped)
//! — over the in-process transport, and the outcomes must be
//! IDENTICAL: same need-list set, same summary counts, same bytes on
//! disk. This is the owner's invariance requirement
//! (docs/plan/ONE_TRANSFER_PATH.md, D-2026-07-05-1) in its first
//! executable form: there is no per-direction code to diverge, and
//! this suite pins that the one code path really is
//! initiator-indifferent.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use blit_core::dial::DIAL_DEFAULT_STREAM_LIMIT;
use blit_core::generated::transfer_frame::Frame;
use blit_core::generated::{
    session_error, BlockHashList, CapacityProfile, ComparisonMode, FileData, FileFailure,
    FileHeader, FilterSpec, ManifestComplete, MirrorMode, NeedBatch, NeedComplete, NeedEntry,
    ResumeSettings, ResumeWindowRequest, SessionError, SessionHello, SessionOpen, SourceDone,
    TransferFrame, TransferRole, TransferSummary,
};
use blit_core::remote::transfer::source::{
    FsTransferSource, OpenedSourceFile, SourceScan, TransferSource,
};
use blit_core::remote::transfer::{
    PreparedPayload, ProgressEvent, RemoteTransferProgress, SessionPhaseEvent, SessionPhaseRole,
    SessionPhaseTrace, SmallFileCarrier, SmallFileProbe, SmallFileProbeReport, TimingAggregate,
    TransferPayload,
};
use blit_core::transfer_plan::PlanOptions;
use blit_core::transfer_session::transport::{in_process_pair, FrameTransport};
use blit_core::transfer_session::{
    run_destination, run_source, DestinationInstruments, DestinationOutcome,
    DestinationSessionConfig, DestinationTarget, HelloConfig, SessionEndpoint, SessionFault,
    SourceInstruments, SourceSessionConfig, CONTRACT_VERSION,
};

const SUITE_TIMEOUT: Duration = Duration::from_secs(120);

/// (relative path, content, mtime seconds). Fixture mtimes are fixed
/// epochs so both role-assignment runs see byte-for-byte identical
/// trees.
type FileSpec = (&'static str, Vec<u8>, i64);

fn write_tree(root: &Path, files: &[FileSpec]) {
    for (rel, content, mtime) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        std::fs::set_times(
            &path,
            std::fs::FileTimes::new()
                .set_modified(blit_core::wire_metadata::system_time_of(*mtime)),
        )
        .unwrap();
    }
}

/// Every regular file under `root` as rel-path → bytes.
fn collect_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

fn assert_trees_identical(src: &Path, dst: &Path) {
    let src_tree = collect_tree(src);
    let dst_tree = collect_tree(dst);
    assert_eq!(
        src_tree.keys().collect::<Vec<_>>(),
        dst_tree.keys().collect::<Vec<_>>(),
        "path sets differ between {src:?} and {dst:?}"
    );
    for (rel, bytes) in &src_tree {
        assert_eq!(
            bytes, &dst_tree[rel],
            "content differs for '{rel}' between {src:?} and {dst:?}"
        );
    }
}

fn basic_open(initiator_role: TransferRole) -> SessionOpen {
    SessionOpen {
        initiator_role: initiator_role as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: true,
        ..Default::default()
    }
}

/// Drive one full session between `src_root` and `dst_root` with the
/// given end acting as initiator. Data direction is FIXED
/// (src_root → dst_root); the parameter only swaps which end opens
/// the session — the thing the owner's invariant says must not
/// matter.
async fn run_session(
    initiator_role: TransferRole,
    src_root: &Path,
    dst_root: &Path,
    plan_options: PlanOptions,
) -> (
    eyre::Result<TransferSummary>,
    eyre::Result<DestinationOutcome>,
) {
    run_session_with_open(basic_open(initiator_role), src_root, dst_root, plan_options).await
}

/// Like [`run_session`] but with a caller-supplied open, so a fixture
/// can exercise filter/mirror fields. The initiator role is read from
/// the open itself.
async fn run_session_with_open(
    open: SessionOpen,
    src_root: &Path,
    dst_root: &Path,
    plan_options: PlanOptions,
) -> (
    eyre::Result<TransferSummary>,
    eyre::Result<DestinationOutcome>,
) {
    let initiator_role = TransferRole::try_from(open.initiator_role)
        .unwrap_or_else(|_| panic!("open carries a valid initiator role"));
    let (source_endpoint, dest_endpoint) = match initiator_role {
        TransferRole::Source => (SessionEndpoint::initiator(open), SessionEndpoint::Responder),
        TransferRole::Destination => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
        TransferRole::Unspecified => panic!("fixture must pick a role"),
    };
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: source_endpoint,
        plan_options,
        data_plane_host: None,
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: dest_endpoint,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.to_path_buf()));
    tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, a, source),
            run_destination(
                dest_cfg,
                b,
                DestinationTarget::Fixed(dst_root.to_path_buf())
            ),
        )
    })
    .await
    .expect("session run timed out")
}

/// Run the same fixture under both role assignments (fresh trees per
/// run) and pin the invariance property: identical need sets,
/// identical summaries, byte-identical destinations.
async fn assert_invariant_across_roles(
    src_files: &[FileSpec],
    dst_files: &[FileSpec],
    plan_options: PlanOptions,
) -> (TransferSummary, Vec<String>) {
    let mut per_role: Vec<(TransferSummary, Vec<String>)> = Vec::new();
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(&src_root, src_files);
        write_tree(&dst_root, dst_files);

        let (source_result, dest_result) =
            run_session(initiator_role, &src_root, &dst_root, plan_options).await;
        let source_summary = source_result
            .unwrap_or_else(|e| panic!("source failed under initiator {initiator_role:?}: {e:#}"));
        let dest_outcome = dest_result.unwrap_or_else(|e| {
            panic!("destination failed under initiator {initiator_role:?}: {e:#}")
        });

        assert_eq!(
            source_summary, dest_outcome.summary,
            "both ends must hold the same summary (initiator {initiator_role:?})"
        );
        assert!(
            source_summary.in_stream_carrier_used,
            "otp-3 sessions ride the in-stream carrier"
        );
        assert_trees_identical(&src_root, &dst_root);

        let mut needed = dest_outcome.needed_paths.clone();
        needed.sort();
        per_role.push((dest_outcome.summary, needed));
    }

    let (summary_a, needed_a) = per_role.remove(0);
    let (summary_b, needed_b) = per_role.remove(0);
    assert_eq!(
        needed_a, needed_b,
        "need-list set must be identical whichever end initiates"
    );
    assert_eq!(
        summary_a, summary_b,
        "summary must be identical whichever end initiates"
    );
    (summary_a, needed_a)
}

fn fault_of(err: &eyre::Report) -> &SessionFault {
    err.downcast_ref::<SessionFault>()
        .unwrap_or_else(|| panic!("expected a SessionFault, got: {err:#}"))
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Mixed small tree: nested dirs, an empty file, a name with spaces,
/// and a file larger than the in-stream chunk so file records span
/// multiple FileData frames.
fn small_tree() -> Vec<FileSpec> {
    vec![
        ("a.txt", b"alpha".to_vec(), 1_600_000_001),
        ("empty.bin", Vec::new(), 1_600_000_002),
        ("dir one/b.log", vec![0xAB; 4096], 1_600_000_003),
        (
            "dir one/deeper/c.dat",
            b"gamma-content".to_vec(),
            1_600_000_004,
        ),
        // 3 MiB + 17 so the record needs 4 FileData frames and ends
        // on a partial chunk.
        (
            "big/blob.bin",
            make_patterned(3 * 1024 * 1024 + 17),
            1_600_000_005,
        ),
    ]
}

fn make_patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn small_tree_byte_identical_under_both_initiators() {
    let src = small_tree();
    let (summary, needed) = assert_invariant_across_roles(&src, &[], PlanOptions::default()).await;
    assert_eq!(summary.files_transferred, src.len() as u64);
    assert_eq!(
        summary.bytes_transferred,
        src.iter().map(|(_, c, _)| c.len() as u64).sum::<u64>()
    );
    assert_eq!(summary.entries_deleted, 0);
    assert_eq!(summary.files_resumed, 0);
    assert_eq!(
        needed.len(),
        src.len(),
        "empty destination needs everything"
    );
}

fn expect_session_success(
    source: eyre::Result<TransferSummary>,
    destination: eyre::Result<DestinationOutcome>,
    context: &str,
) -> (TransferSummary, DestinationOutcome) {
    match (source, destination) {
        (Ok(summary), Ok(outcome)) => (summary, outcome),
        (source, destination) => panic!(
            "{context} failed\nsource result:\n{source:#?}\ndestination result:\n{destination:#?}"
        ),
    }
}

#[tokio::test]
async fn tiny_file_tree_tar_shard_records_under_both_initiators() {
    // 200 tiny files under nested dirs; force_tar makes the planner's
    // tar-shard choice deterministic so the tar record grammar
    // (header + chunks + complete → tar-safety unpack) is exercised
    // under both role assignments.
    let mut src: Vec<FileSpec> = Vec::new();
    let names: Vec<String> = (0..200)
        .map(|i| format!("shards/d{}/f{:03}.txt", i % 7, i))
        .collect();
    let leaked: Vec<&'static str> = names
        .into_iter()
        .map(|n| Box::leak(n.into_boxed_str()) as &'static str)
        .collect();
    for (i, name) in leaked.iter().enumerate() {
        src.push((
            name,
            format!("tiny-{i}").into_bytes(),
            1_600_100_000 + i as i64,
        ));
    }
    let plan = PlanOptions {
        force_tar: true,
        ..PlanOptions::default()
    };
    let (summary, needed) = assert_invariant_across_roles(&src, &[], plan).await;
    assert_eq!(summary.files_transferred, 200);
    assert_eq!(needed.len(), 200);
}

#[tokio::test]
async fn incremental_transfer_needs_only_missing_and_changed() {
    let src: Vec<FileSpec> = vec![
        // Identical on both sides (same size, same mtime) → skipped.
        ("same.txt", b"unchanged-content".to_vec(), 1_600_000_100),
        // Same size, source newer → transferred.
        ("newer.txt", b"NEW-eight".to_vec(), 1_600_000_200),
        // Absent on destination → transferred.
        ("sub/missing.txt", b"fresh".to_vec(), 1_600_000_300),
    ];
    let dst: Vec<FileSpec> = vec![
        ("same.txt", b"unchanged-content".to_vec(), 1_600_000_100),
        ("newer.txt", b"old-eight".to_vec(), 1_600_000_100),
    ];
    let (summary, needed) = assert_invariant_across_roles(&src, &dst, PlanOptions::default()).await;
    assert_eq!(
        needed,
        vec!["newer.txt".to_string(), "sub/missing.txt".to_string()],
        "need list must be exactly the changed + missing files"
    );
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(summary.bytes_transferred, 9 + 5);
}

#[tokio::test]
async fn preexisting_identical_tree_yields_empty_need_list() {
    let files: Vec<FileSpec> = vec![
        ("one.txt", b"matching".to_vec(), 1_600_000_400),
        ("nested/two.txt", b"also matching".to_vec(), 1_600_000_500),
    ];
    let (summary, needed) =
        assert_invariant_across_roles(&files, &files, PlanOptions::default()).await;
    assert!(needed.is_empty(), "identical trees must need nothing");
    assert_eq!(summary.files_transferred, 0);
    assert_eq!(summary.bytes_transferred, 0);
}

// ---------------------------------------------------------------------------
// Resume block phase (otp-7a, docs/plan/OTP7_RESUME.md)
// ---------------------------------------------------------------------------

/// Block size for the resume fixtures: the session's floor (64 KiB,
/// `MIN_RESUME_BLOCK_SIZE`) so the open's value equals the effective
/// clamped value and byte-count expectations stay exact. Fixtures add
/// partial tail blocks deliberately.
const RESUME_BS: u32 = 64 * 1024;

fn resume_open(initiator_role: TransferRole, block_size: u32) -> SessionOpen {
    SessionOpen {
        resume: Some(ResumeSettings {
            enabled: true,
            block_size,
        }),
        ..basic_open(initiator_role)
    }
}

/// Run a resume-enabled fixture under both role assignments (fresh
/// trees per run) and pin the invariance property, exactly as
/// [`assert_invariant_across_roles`] does for plain sessions (plan D6:
/// resume runs identically whichever end initiated).
async fn assert_resume_invariant_across_roles(
    src_files: &[FileSpec],
    dst_files: &[FileSpec],
    block_size: u32,
) -> (TransferSummary, Vec<String>) {
    let mut per_role: Vec<(TransferSummary, Vec<String>)> = Vec::new();
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(&src_root, src_files);
        write_tree(&dst_root, dst_files);

        let (source_result, dest_result) = run_session_with_open(
            resume_open(initiator_role, block_size),
            &src_root,
            &dst_root,
            PlanOptions::default(),
        )
        .await;
        let source_summary = source_result
            .unwrap_or_else(|e| panic!("source failed under initiator {initiator_role:?}: {e:#}"));
        let dest_outcome = dest_result.unwrap_or_else(|e| {
            panic!("destination failed under initiator {initiator_role:?}: {e:#}")
        });

        assert_eq!(
            source_summary, dest_outcome.summary,
            "both ends must hold the same summary (initiator {initiator_role:?})"
        );
        assert!(
            source_summary.in_stream_carrier_used,
            "these fixtures request the in-stream carrier (otp-7a); the \
             data-plane variants are pinned separately (otp-7b)"
        );
        assert_trees_identical(&src_root, &dst_root);

        let mut needed = dest_outcome.needed_paths.clone();
        needed.sort();
        per_role.push((dest_outcome.summary, needed));
    }

    let (summary_a, needed_a) = per_role.remove(0);
    let (summary_b, needed_b) = per_role.remove(0);
    assert_eq!(
        needed_a, needed_b,
        "need-list set must be identical whichever end initiates"
    );
    assert_eq!(
        summary_a, summary_b,
        "summary must be identical whichever end initiates"
    );
    (summary_a, needed_a)
}

/// Run a resume-enabled fixture over the TCP DATA PLANE under both role
/// assignments (otp-7b) and pin the invariance property. Mirrors
/// [`assert_resume_invariant_across_roles`] (in-stream) with the data
/// plane wired per connection role, exactly as the plain data-plane
/// tests below wire it: the RESPONDER binds+accepts on loopback, the
/// INITIATOR dials 127.0.0.1.
async fn assert_resume_data_plane_invariant_across_roles(
    src_files: &[FileSpec],
    dst_files: &[FileSpec],
    block_size: u32,
) -> (TransferSummary, Vec<String>) {
    let mut per_role: Vec<(TransferSummary, Vec<String>)> = Vec::new();
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(&src_root, src_files);
        write_tree(&dst_root, dst_files);

        let open = SessionOpen {
            in_stream_bytes: false,
            ..resume_open(initiator_role, block_size)
        };
        // The initiator dials the responder's loopback grant; the
        // responder never dials.
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".to_string()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".to_string()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .expect("session run timed out");

        let source_summary = source_result
            .unwrap_or_else(|e| panic!("source failed under initiator {initiator_role:?}: {e:#}"));
        let dest_outcome = dest_result.unwrap_or_else(|e| {
            panic!("destination failed under initiator {initiator_role:?}: {e:#}")
        });

        assert_eq!(
            source_summary, dest_outcome.summary,
            "both ends must hold the same summary (initiator {initiator_role:?})"
        );
        assert!(
            !source_summary.in_stream_carrier_used,
            "otp-7b resume rides the TCP data plane (initiator {initiator_role:?})"
        );
        assert!(
            dest_outcome.data_plane_streams.is_some(),
            "the data plane must have run (initiator {initiator_role:?})"
        );
        assert_trees_identical(&src_root, &dst_root);

        let mut needed = dest_outcome.needed_paths.clone();
        needed.sort();
        per_role.push((dest_outcome.summary, needed));
    }

    let (summary_a, needed_a) = per_role.remove(0);
    let (summary_b, needed_b) = per_role.remove(0);
    assert_eq!(
        needed_a, needed_b,
        "need-list set must be identical whichever end initiates"
    );
    assert_eq!(
        summary_a, summary_b,
        "summary must be identical whichever end initiates"
    );
    (summary_a, needed_a)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_over_the_data_plane_moves_only_the_changed_blocks() {
    // otp-7b guard-proof 1 over the TCP data plane: the same partial
    // fixture as the in-stream pin, but block records ride the sockets
    // as binary BLOCK/BLOCK_COMPLETE records. Only the 2 missing blocks
    // may move (pinned through `bytes_transferred`, which on the data
    // plane counts exactly the block bytes the sink applied); a plain
    // absent file rides along so file records and block records coexist
    // on the sockets. Guard: neuter the shared block-diff (send every
    // block) and this fails at 6 blocks ≠ 2; revert the grant
    // un-suppression and the in_stream_carrier_used assertion fails.
    let bs = RESUME_BS as usize;
    let content = make_patterned(6 * bs);
    let partial = content[..4 * bs].to_vec();
    let src: Vec<FileSpec> = vec![
        ("big.bin", content, 1_600_000_700),
        ("fresh.txt", b"fresh".to_vec(), 1_600_000_701),
    ];
    let dst: Vec<FileSpec> = vec![("big.bin", partial, 1_600_000_600)];

    let (summary, needed) =
        assert_resume_data_plane_invariant_across_roles(&src, &dst, RESUME_BS).await;
    assert_eq!(needed, vec!["big.bin".to_string(), "fresh.txt".to_string()]);
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(summary.files_resumed, 1);
    assert_eq!(
        summary.bytes_transferred,
        (2 * bs + 5) as u64,
        "only the 2 stale blocks plus the plain file may move"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_data_plane_honors_block_sizes_above_the_in_stream_ceiling() {
    // review otp-7b-1 F6 / D-2026-07-10-2 pin: the data-plane carrier's
    // block-size ceiling (64 MiB) exceeds the in-stream carrier's
    // (2 MiB). Request 4 MiB blocks over a 4 MiB file whose LAST byte
    // is stale at the dest: honored, the single 4 MiB block covers the
    // whole file and the whole file moves; an implementation wrongly
    // clamping to the in-stream ceiling would hash two 2 MiB blocks,
    // find only the second stale, and move 2 MiB instead.
    const BS: usize = 4 * 1024 * 1024;
    let content = make_patterned(BS);
    let mut stale_tail = content.clone();
    *stale_tail.last_mut().unwrap() ^= 0xFF;
    let src: Vec<FileSpec> = vec![("one-block.bin", content, 1_600_001_600)];
    let dst: Vec<FileSpec> = vec![("one-block.bin", stale_tail, 1_600_001_500)];

    let (summary, _) = assert_resume_data_plane_invariant_across_roles(&src, &dst, BS as u32).await;
    assert_eq!(summary.files_resumed, 1);
    assert_eq!(
        summary.bytes_transferred, BS as u64,
        "a 4 MiB block size (over the in-stream ceiling) must be honored \
         on the data plane: one block covers the file, so the whole file moves"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_over_the_data_plane_stale_partial_falls_back_to_full_content() {
    // otp-7b: the D1 stale-partial fallback holds on the data-plane
    // carrier too — a dest partial sharing NO blocks with the source
    // degrades to full content of that file, never an abort, never
    // trusted hashes. A shrunk-to-empty source rides along: zero
    // blocks, truncate-to-0 at complete (a zero-block BLOCK_COMPLETE
    // record over the socket).
    let bs = RESUME_BS as usize;
    let content = make_patterned(3 * bs + 200);
    let stale = vec![0xFFu8; content.len()];
    let src: Vec<FileSpec> = vec![
        ("swapped.bin", content.clone(), 1_600_000_900),
        ("shrunk.bin", Vec::new(), 1_600_000_901),
    ];
    let dst: Vec<FileSpec> = vec![
        ("swapped.bin", stale, 1_600_000_810),
        ("shrunk.bin", vec![0xEE; 100], 1_600_000_811),
    ];

    let (summary, needed) =
        assert_resume_data_plane_invariant_across_roles(&src, &dst, RESUME_BS).await;
    assert_eq!(
        needed,
        vec!["shrunk.bin".to_string(), "swapped.bin".to_string()]
    );
    assert_eq!(summary.files_resumed, 2);
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(
        summary.bytes_transferred,
        content.len() as u64,
        "every block of the swapped file moves; the shrunk file moves none"
    );
}

#[tokio::test]
async fn resume_moves_only_the_changed_blocks() {
    // Plan guard-proof 1 (partial resume): a 6-block file whose first 4
    // blocks already landed at the dest. Only the 2 missing blocks may
    // move — pinned through `bytes_transferred`, which under the
    // in-stream carrier counts exactly the payload bytes written.
    // Guard: neuter the source block-diff (send every block) and this
    // fails at 6 blocks ≠ 2 blocks. A plain absent file rides along, so
    // block records and file records coexist in one session.
    let bs = RESUME_BS as usize;
    let content = make_patterned(6 * bs);
    let partial = content[..4 * bs].to_vec();
    let src: Vec<FileSpec> = vec![
        ("big.bin", content, 1_600_000_700),
        ("fresh.txt", b"fresh".to_vec(), 1_600_000_701),
    ];
    let dst: Vec<FileSpec> = vec![("big.bin", partial, 1_600_000_600)];

    let (summary, needed) = assert_resume_invariant_across_roles(&src, &dst, RESUME_BS).await;
    assert_eq!(needed, vec!["big.bin".to_string(), "fresh.txt".to_string()]);
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(summary.files_resumed, 1);
    assert_eq!(
        summary.bytes_transferred,
        (2 * bs + 5) as u64,
        "only the 2 stale blocks plus the plain file may move"
    );
}

#[tokio::test]
async fn resume_identical_content_moves_zero_blocks_and_stamps_mtime() {
    // Plan guard-proof 2 (identical file): same bytes, dest mtime older
    // (an mtime-only touch). SizeMtime says transfer; every block hash
    // matches, so ZERO payload bytes move — yet the file still counts
    // done and BlockTransferComplete stamps the source mtime, which is
    // what makes the next run skip it. Run per role so the mtime stamp
    // can be asserted on the live dest tree.
    let bs = RESUME_BS as usize;
    let content = make_patterned(2 * bs + 123);
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(
            &src_root,
            &[("touched.bin", content.clone(), 1_600_000_800)],
        );
        write_tree(
            &dst_root,
            &[("touched.bin", content.clone(), 1_600_000_700)],
        );

        let (source_result, dest_result) = run_session_with_open(
            resume_open(initiator_role, RESUME_BS),
            &src_root,
            &dst_root,
            PlanOptions::default(),
        )
        .await;
        let summary = source_result
            .unwrap_or_else(|e| panic!("source failed under initiator {initiator_role:?}: {e:#}"));
        let outcome = dest_result.unwrap_or_else(|e| {
            panic!("destination failed under initiator {initiator_role:?}: {e:#}")
        });
        assert_eq!(summary, outcome.summary);
        assert_eq!(summary.files_resumed, 1);
        assert_eq!(summary.files_transferred, 1);
        assert_eq!(
            summary.bytes_transferred, 0,
            "identical content must move zero block bytes (initiator {initiator_role:?})"
        );
        assert_trees_identical(&src_root, &dst_root);
        let stamped = std::fs::metadata(dst_root.join("touched.bin"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(
            stamped, 1_600_000_800,
            "BlockTransferComplete must stamp the source mtime (initiator {initiator_role:?})"
        );
    }
}

#[tokio::test]
async fn resume_stale_partial_falls_back_to_full_content() {
    // Plan guard-proof 3 (stale-partial fallback, D1/Q1): a dest partial
    // sharing NO blocks with the source degrades to a full-content
    // transfer of that file — never an abort, never trusted hashes.
    // Guard: force the source to trust the stale hashes and the
    // byte-identical assertion fails on corrupt output. A shrunk-to-empty
    // source rides along: zero blocks, truncate-to-0 at complete.
    let bs = RESUME_BS as usize;
    let content = make_patterned(3 * bs + 200);
    let stale = vec![0xFFu8; content.len()];
    let src: Vec<FileSpec> = vec![
        ("swapped.bin", content.clone(), 1_600_000_900),
        ("shrunk.bin", Vec::new(), 1_600_000_901),
    ];
    let dst: Vec<FileSpec> = vec![
        ("swapped.bin", stale, 1_600_000_810),
        ("shrunk.bin", vec![0xEE; 100], 1_600_000_811),
    ];

    let (summary, needed) = assert_resume_invariant_across_roles(&src, &dst, RESUME_BS).await;
    assert_eq!(
        needed,
        vec!["shrunk.bin".to_string(), "swapped.bin".to_string()]
    );
    assert_eq!(summary.files_resumed, 2);
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(
        summary.bytes_transferred,
        content.len() as u64,
        "every block of the swapped file moves; the shrunk file moves none"
    );
}

#[tokio::test]
async fn resume_ineligible_targets_are_plain_full_transfers() {
    // Plan D2: absent and empty dest files have no partial to hash — they
    // transfer as plain full records with no resume flag, and count in
    // files_transferred but never files_resumed.
    let bs = RESUME_BS as usize;
    let src: Vec<FileSpec> = vec![
        ("absent.bin", make_patterned(2 * bs), 1_600_001_000),
        ("empty-dest.bin", make_patterned(bs + 5), 1_600_001_001),
    ];
    let dst: Vec<FileSpec> = vec![("empty-dest.bin", Vec::new(), 1_600_000_910)];

    let (summary, needed) = assert_resume_invariant_across_roles(&src, &dst, RESUME_BS).await;
    assert_eq!(
        needed,
        vec!["absent.bin".to_string(), "empty-dest.bin".to_string()]
    );
    assert_eq!(summary.files_resumed, 0);
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(summary.bytes_transferred, (3 * bs + 5) as u64);
}

#[tokio::test]
async fn resume_block_size_floor_clamps_tiny_requests() {
    // review otp-7a F1: a block_size=1 open must not hash at 1-byte
    // granularity (a 32× hash-list amplification) — the destination
    // clamps to the 64 KiB floor. Behavioral pin: a 2-block file whose
    // second block is stale moves exactly one floor-sized block; an
    // unclamped run would move a different byte count (either the tiny
    // byte-granular diff, or the whole file via the cap-overflow
    // fallback a 1-byte list triggers).
    let bs = RESUME_BS as usize; // == MIN_RESUME_BLOCK_SIZE
    let content = make_patterned(2 * bs);
    let mut stale_tail = content.clone();
    for b in &mut stale_tail[bs..] {
        *b = 0xFE;
    }
    let src: Vec<FileSpec> = vec![("floor.bin", content, 1_600_001_300)];
    let dst: Vec<FileSpec> = vec![("floor.bin", stale_tail, 1_600_001_200)];

    let (summary, _) = assert_resume_invariant_across_roles(&src, &dst, 1).await;
    assert_eq!(summary.files_resumed, 1);
    assert_eq!(
        summary.bytes_transferred, bs as u64,
        "the floor clamp must yield exactly one 64 KiB stale block"
    );
}

#[tokio::test]
async fn resume_block_size_ceiling_clamps_oversized_requests() {
    // review otp-7a F1: a 64 MiB block_size would put a single
    // BlockTransfer frame far past tonic's 4 MiB decode limit on the
    // gRPC-served in-stream carrier — the destination clamps to the
    // 2 MiB in-stream ceiling. Behavioral pin: a 4 MiB file whose
    // second half is stale moves exactly one 2 MiB block; unclamped,
    // the whole file is one block and 4 MiB moves.
    const CEIL: usize = 2 * 1024 * 1024; // == MAX_IN_STREAM_RESUME_BLOCK_SIZE
    let content = make_patterned(2 * CEIL);
    let mut stale_tail = content.clone();
    for b in &mut stale_tail[CEIL..] {
        *b = 0xFD;
    }
    let src: Vec<FileSpec> = vec![("ceiling.bin", content, 1_600_001_400)];
    let dst: Vec<FileSpec> = vec![("ceiling.bin", stale_tail, 1_600_001_310)];

    let (summary, _) = assert_resume_invariant_across_roles(&src, &dst, 64 * 1024 * 1024).await;
    assert_eq!(summary.files_resumed, 1);
    assert_eq!(
        summary.bytes_transferred, CEIL as u64,
        "the ceiling clamp must yield exactly one 2 MiB stale block"
    );
}

#[tokio::test]
async fn file_record_for_resume_flagged_path_is_protocol_violation() {
    // review otp-7a F3: a resume-flagged grant may be satisfied ONLY by
    // its block record. A scripted source that answers the grant with a
    // whole-file record must fail the session fast — accepting it would
    // bypass the hash choreography and report a clean summary. Also
    // pins the wire BlockHashList.block_size == the open's (in-range)
    // value.
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();
    let bs = RESUME_BS as usize;
    let content = make_patterned(2 * bs);
    write_tree(
        &dst_root,
        &[("partial.bin", content[..bs].to_vec(), 1_600_001_500)],
    );

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root),
    ));

    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(resume_open(
        TransferRole::Source,
        RESUME_BS,
    )))))
    .await
    .unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    let header = FileHeader {
        relative_path: "partial.bin".into(),
        size: (2 * bs) as u64,
        mtime_seconds: 1_600_001_600,
        permissions: 0o644,
        checksum: vec![],
        windows_metadata: None,
        raw_relative_path: None,
        kind: Default::default(),
        link: None,
    };
    peer.send(wire(Frame::ManifestEntry(header.clone())))
        .await
        .unwrap();
    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: true,
        ..Default::default()
    })))
    .await
    .unwrap();

    // The grant must come back resume-flagged, with its hash list.
    let mut saw_resume_need = false;
    let mut saw_hashes = false;
    while !(saw_resume_need && saw_hashes) {
        match recv_or_panic(&mut peer).await {
            Frame::NeedBatch(batch) => {
                assert!(
                    batch
                        .entries
                        .iter()
                        .any(|e| e.relative_path == "partial.bin" && e.resume),
                    "the partial must be granted with resume=true"
                );
                saw_resume_need = true;
            }
            Frame::BlockHashes(list) => {
                assert_eq!(list.relative_path, "partial.bin");
                assert_eq!(
                    list.block_size, RESUME_BS,
                    "an in-range open block_size must ride the wire unclamped"
                );
                saw_hashes = true;
            }
            Frame::NeedComplete(_) => continue,
            other => panic!("expected need choreography, got {other:?}"),
        }
    }

    // The violation: a whole-file record for the resume-flagged path.
    peer.send(wire(Frame::FileBegin(header))).await.unwrap();

    // Bounded wait: a regression here (accepting the record) leaves the
    // destination blocked on FileData frames this peer never sends —
    // the pin must fail on the clock, not hang the suite.
    let refusal = tokio::time::timeout(SUITE_TIMEOUT, async {
        loop {
            match recv_or_panic(&mut peer).await {
                Frame::Error(e) => break e,
                Frame::NeedComplete(_) => continue,
                other => panic!("expected SessionError, got {other:?}"),
            }
        }
    })
    .await
    .expect("the violation must be answered promptly, not absorbed");
    assert_eq!(refusal.code, session_error::Code::ProtocolViolation as i32);
    let dest_err = dest.await.unwrap().unwrap_err();
    let fault = fault_of(&dest_err);
    assert_eq!(fault.code, session_error::Code::ProtocolViolation);
    assert!(
        fault.message.contains("resume-flagged"),
        "got: {}",
        fault.message
    );
}

/// TRANSFER_RULINGS T3: the five measured distributions of what stands at
/// a resumed file's destination, at the fixtures' block, on both carriers
/// and under both initiators: each ends byte for byte the source's, and
/// sends no more than a fresh copy — the partial that is the source's
/// beginning only its missing quarter, the one whose first block alone
/// differs only that block; where the first window is not the file's, the
/// rest goes whole.
#[tokio::test]
async fn a_resume_compares_a_window_at_a_time_and_sends_no_more_than_a_fresh_copy() {
    let bs = RESUME_BS as usize;
    let blocks = 64usize;
    let window = blit_core::copy::resume_first_window_blocks(bs) as usize;
    assert!(window < blocks / 2, "the fixture spans several windows");
    let source = make_patterned(blocks * bs);
    // Bytes that match no block of the source.
    let other: Vec<u8> = (0..blocks * bs).map(|i| (i % 241) as u8 ^ 0xA5).collect();
    let mut first_only = other.clone();
    first_only[..bs].copy_from_slice(&source[..bs]);
    let mut all_but_first = source.clone();
    all_but_first[..bs].copy_from_slice(&other[..bs]);
    let mut last_three_quarters = source.clone();
    last_three_quarters[..blocks / 4 * bs].copy_from_slice(&other[..blocks / 4 * bs]);
    let cases: Vec<(&str, Vec<u8>, u64)> = vec![
        // What an interrupted copy leaves: the source's beginning.
        (
            "beginning",
            source[..blocks * 3 / 4 * bs].to_vec(),
            (blocks / 4 * bs) as u64,
        ),
        ("first block only", first_only, ((blocks - 1) * bs) as u64),
        ("all but the first block", all_but_first, bs as u64),
        (
            "last three quarters",
            last_three_quarters,
            (blocks * bs) as u64,
        ),
        ("every block different", other, (blocks * bs) as u64),
    ];
    for (what, standing, sent) in cases {
        for data_plane in [false, true] {
            let src = vec![("f.bin", source.clone(), 1_600_002_000)];
            let dst = vec![("f.bin", standing.clone(), 1_600_001_000)];
            let (summary, _) = if data_plane {
                assert_resume_data_plane_invariant_across_roles(&src, &dst, RESUME_BS).await
            } else {
                assert_resume_invariant_across_roles(&src, &dst, RESUME_BS).await
            };
            assert_eq!(summary.files_resumed, 1, "{what}, data plane {data_plane}");
            assert_eq!(
                summary.bytes_transferred, sent,
                "{what}, data plane {data_plane}: what is sent"
            );
        }
    }
}

/// A scripted SOURCE against a real destination, in a resume session over
/// the in-stream carrier, one partial of `blocks` blocks of the source's
/// own bytes: the peer, after the HELLO, the open, the manifest, the need
/// and its first window.
async fn a_destination_with_one_window_sent(
    blocks: usize,
) -> (
    FrameTransport,
    tokio::task::JoinHandle<eyre::Result<DestinationOutcome>>,
    BlockHashList,
    tempfile::TempDir,
) {
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();
    let bs = RESUME_BS as usize;
    let content = make_patterned(blocks * bs);
    write_tree(
        &dst_root,
        &[("partial.bin", content.clone(), 1_600_001_500)],
    );
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root),
    ));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(resume_open(
        TransferRole::Source,
        RESUME_BS,
    )))))
    .await
    .unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));
    let header = FileHeader {
        relative_path: "partial.bin".into(),
        size: (blocks * bs) as u64 + 1,
        mtime_seconds: 1_600_001_600,
        permissions: 0o644,
        ..Default::default()
    };
    peer.send(wire(Frame::ManifestEntry(header))).await.unwrap();
    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: true,
        ..Default::default()
    })))
    .await
    .unwrap();
    let first = loop {
        match recv_or_panic(&mut peer).await {
            Frame::NeedBatch(_) | Frame::NeedComplete(_) => continue,
            Frame::BlockHashes(list) => break list,
            other => panic!("expected need choreography, got {other:?}"),
        }
    };
    (peer, dest, first, tmp)
}

/// TRANSFER_RULINGS T3: the destination's hashes come a window at a time.
/// The first comes with the need and says there is more; a window asked
/// for comes with the blocks asked for, from where the last ended, and no
/// more; once the source says it has stopped, nothing more of the file is
/// hashed or sent, and the session ends as any does.
#[tokio::test]
async fn a_destination_sends_the_windows_it_is_asked_for_and_no_more() {
    let blocks = 64usize;
    let (mut peer, dest, first, _tmp) = a_destination_with_one_window_sent(blocks).await;
    let window = blit_core::copy::resume_first_window_blocks(RESUME_BS as usize);
    assert_eq!(first.first_block, 0);
    assert_eq!(
        first.hashes.len() as u64,
        window,
        "the first window, no more"
    );
    assert!(first.more && !first.withdrawn);
    peer.send(wire(Frame::ResumeWindow(ResumeWindowRequest {
        relative_path: "partial.bin".into(),
        blocks: 5,
        raw_relative_path: None,
    })))
    .await
    .unwrap();
    let second = loop {
        match recv_or_panic(&mut peer).await {
            Frame::BlockHashes(list) => break list,
            Frame::NeedComplete(_) => continue,
            other => panic!("expected the window asked for, got {other:?}"),
        }
    };
    assert_eq!(second.first_block, window, "from where the last ended");
    assert_eq!(second.hashes.len(), 5, "the blocks asked for, no more");
    assert!(second.more && !second.withdrawn);
    let bs = RESUME_BS as usize;
    let content = make_patterned(blocks * bs);
    for (i, hash) in second.hashes.iter().enumerate() {
        let at = (window as usize + i) * bs;
        assert_eq!(&hash[..], blake3::hash(&content[at..at + bs]).as_bytes());
    }
    // Stopped: the file is skipped, and the session closes.
    peer.send(wire(Frame::ResumeWindow(ResumeWindowRequest {
        relative_path: "partial.bin".into(),
        blocks: 0,
        raw_relative_path: None,
    })))
    .await
    .unwrap();
    peer.send(wire(Frame::FileSkipped(FileFailure {
        relative_path: "partial.bin".into(),
        reason: "source: a test's".into(),
        ..Default::default()
    })))
    .await
    .unwrap();
    peer.send(wire(Frame::SourceDone(SourceDone {})))
        .await
        .unwrap();
    let summary = loop {
        match recv_or_panic(&mut peer).await {
            Frame::Summary(summary) => break *summary,
            Frame::NeedComplete(_) => continue,
            other => panic!("expected the summary, got {other:?}"),
        }
    };
    assert_eq!(summary.files_failed, 1);
    dest.await.unwrap().expect("the destination completes");
}

/// TRANSFER_RULINGS T3: every window is of the file as it was looked at
/// once, before the first was read. One changed between two windows — here
/// written to past where the hashing stands — has its hashes withdrawn:
/// the next list carries none, says there is no more, and that every block
/// is to be sent.
#[tokio::test]
async fn a_partial_changed_between_windows_withdraws_its_hashes() {
    let (mut peer, dest, first, tmp) = a_destination_with_one_window_sent(64).await;
    assert!(first.more);
    let partial = tmp.path().join("dst/partial.bin");
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .unwrap();
        file.seek(SeekFrom::Start(40 * RESUME_BS as u64)).unwrap();
        file.write_all(b"written meanwhile").unwrap();
        let later = blit_core::wire_metadata::system_time_of(1_600_009_000);
        file.set_modified(later).unwrap();
    }
    peer.send(wire(Frame::ResumeWindow(ResumeWindowRequest {
        relative_path: "partial.bin".into(),
        blocks: 5,
        raw_relative_path: None,
    })))
    .await
    .unwrap();
    let second = loop {
        match recv_or_panic(&mut peer).await {
            Frame::BlockHashes(list) => break list,
            Frame::NeedComplete(_) => continue,
            other => panic!("expected the window asked for, got {other:?}"),
        }
    };
    assert!(second.withdrawn, "{second:?}");
    assert!(second.hashes.is_empty() && !second.more, "{second:?}");
    assert_eq!(second.first_block, first.hashes.len() as u64);
    dest.abort();
}

/// TRANSFER_RULINGS T3, fail-fast: a window asked for of a file none is
/// awaited for, and a source done with a window it never answered, are
/// each the peer's violation.
#[tokio::test]
async fn a_window_asked_for_out_of_turn_or_never_answered_is_a_violation() {
    for never_answered in [false, true] {
        let (mut peer, dest, first, _tmp) = a_destination_with_one_window_sent(64).await;
        assert!(first.more);
        if never_answered {
            peer.send(wire(Frame::FileSkipped(FileFailure {
                relative_path: "partial.bin".into(),
                reason: "source: a test's".into(),
                ..Default::default()
            })))
            .await
            .unwrap();
            peer.send(wire(Frame::SourceDone(SourceDone {})))
                .await
                .unwrap();
        } else {
            for _ in 0..2 {
                peer.send(wire(Frame::ResumeWindow(ResumeWindowRequest {
                    relative_path: "partial.bin".into(),
                    blocks: 0,
                    raw_relative_path: None,
                })))
                .await
                .unwrap();
            }
        }
        let refusal = tokio::time::timeout(SUITE_TIMEOUT, async {
            loop {
                match recv_or_panic(&mut peer).await {
                    Frame::Error(e) => break e,
                    Frame::NeedComplete(_) => continue,
                    other => panic!("expected SessionError, got {other:?}"),
                }
            }
        })
        .await
        .expect("the violation is answered promptly");
        assert_eq!(
            refusal.code,
            session_error::Code::ProtocolViolation as i32,
            "never answered {never_answered}: {}",
            refusal.message
        );
        let dest_err = dest.await.unwrap().unwrap_err();
        assert_eq!(
            fault_of(&dest_err).code,
            session_error::Code::ProtocolViolation
        );
    }
}

/// otp-7a fault injection: a source whose reader for one path yields
/// only the first `limit` bytes and then EOF, provably short of the
/// manifested size — the session's mid-record fault (the same EOF-short
/// abort a whole-file record has).
struct TruncatedReadSource {
    inner: FsTransferSource,
    fail_path: &'static str,
    limit: u64,
}

#[async_trait::async_trait]
impl TransferSource for TruncatedReadSource {
    fn scan(
        &self,
        filter: Option<blit_core::fs_enum::FileFilter>,
        unreadable_paths: Arc<
            std::sync::Mutex<Vec<blit_core::remote::transfer::source::Unreadable>>,
        >,
    ) -> (tokio::sync::mpsc::Receiver<FileHeader>, SourceScan) {
        self.inner.scan(filter, unreadable_paths)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> eyre::Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
        use tokio::io::AsyncReadExt;
        let opened = self.inner.open_file(header).await?;
        if header.relative_path == self.fail_path {
            // The declared length stays the manifest's: the fault is a
            // mid-body short read, not a pre-announce size drift.
            Ok(OpenedSourceFile::virtual_reader(
                Box::new(opened.into_reader().take(self.limit)),
                header.size,
            ))
        } else {
            Ok(opened)
        }
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }
}

#[tokio::test]
async fn mid_resume_source_fault_is_contained_and_reported_at_both_ends() {
    // SOURCE_SIDE_CONTAINMENT ssc-3 (A10, D-2026-09-28-2) flips the
    // otp-7b guard-proof 4 meaning: the source's reader dies mid-block
    // phase — after at least one BlockTransfer landed — and the record
    // is closed FAILED instead of faulting the session. Both ends
    // COMPLETE, agree on one summary that names the file with the
    // source's reason, the partial stays partially patched in place
    // (in-place model) and is NOT stamped as converged. TRANSFER_RULINGS
    // T3: the source compares before it sends, so the fault is made to come
    // while it SENDS — what stands there is block 0 alone, compared and
    // stale, and blocks 1 and 2 are sent after it as a fresh copy sends
    // them (a fault while it compares skips the file, untouched:
    // `source_side_containment`'s resume guards).
    let bs = RESUME_BS as usize;
    let content = make_patterned(3 * bs);
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(
            &src_root,
            &[("partial.bin", content.clone(), 1_600_001_100)],
        );
        // The one dest block is stale, so the source's record sends it and
        // then the rest; its reader dies mid-block-2.
        write_tree(&dst_root, &[("partial.bin", vec![0x11; bs], 1_600_001_000)]);

        let open = resume_open(initiator_role, RESUME_BS);
        let (source_endpoint, dest_endpoint) = match initiator_role {
            TransferRole::Source => (SessionEndpoint::initiator(open), SessionEndpoint::Responder),
            TransferRole::Destination => {
                (SessionEndpoint::Responder, SessionEndpoint::initiator(open))
            }
            TransferRole::Unspecified => unreachable!(),
        };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source: Arc<dyn TransferSource> = Arc::new(TruncatedReadSource {
            inner: FsTransferSource::new(src_root.clone()),
            fail_path: "partial.bin",
            limit: (bs + bs / 2) as u64, // dies halfway through block 2
        });
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .expect("mid-resume fault must not deadlock");

        let summary = source_result.unwrap_or_else(|e| {
            panic!("source must complete (initiator {initiator_role:?}): {e:#}")
        });
        let dest = dest_result.unwrap_or_else(|e| {
            panic!("destination must complete (initiator {initiator_role:?}): {e:#}")
        });
        assert_eq!(summary, dest.summary, "both ends agree on the summary");
        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.files_resumed, 0, "a failed resume is not a resume");
        assert_eq!(summary.failures[0].relative_path, "partial.bin");
        assert!(
            summary.failures[0]
                .reason
                .starts_with("source: changed size during transfer"),
            "the source's reason names the fault: {}",
            summary.failures[0].reason
        );
        // Genuinely MID-record: block 0 landed in place before the reader
        // died in block 1 (the in-place model D4 documents), the
        // never-sent tail is untouched, and the partial is not stamped
        // with the source's mtime (the next run re-syncs it).
        let partial = dst_root.join("partial.bin");
        let patched = std::fs::read(&partial).unwrap();
        assert_eq!(
            &patched[..bs],
            &content[..bs],
            "the first stale block must have landed before the fault \
             (initiator {initiator_role:?})"
        );
        assert!(
            patched[bs..].iter().all(|&b| b == 0),
            "no byte past the faulted block may land (initiator {initiator_role:?})"
        );
        let stamped = std::fs::metadata(&partial)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_ne!(
            stamped, 1_600_001_100,
            "a failed resume must not stamp the partial as converged"
        );
    }
}

#[tokio::test]
async fn block_hashes_without_a_held_resume_need_fault_the_source() {
    // Choreography strictness: a BlockHashList must correlate with a
    // resume-flagged need the destination previously granted; an
    // uncorrelated list is a protocol violation, not a silent ignore.
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    std::fs::create_dir_all(&src_root).unwrap();
    write_tree(&src_root, &[("real.txt", b"real".to_vec(), 1_600_001_200)]);

    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(resume_open(TransferRole::Source, RESUME_BS)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let (source_transport, mut peer) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root));
    let source_task = tokio::spawn(run_source(source_cfg, source_transport, source));

    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
    peer.send(wire(Frame::Accept(Default::default())))
        .await
        .unwrap();
    loop {
        match recv_or_panic(&mut peer).await {
            Frame::ManifestEntry(_) => continue,
            Frame::ManifestComplete(_) => break,
            other => panic!("expected manifest stream, got {other:?}"),
        }
    }
    peer.send(wire(Frame::BlockHashes(BlockHashList {
        relative_path: "real.txt".into(),
        block_size: RESUME_BS,
        hashes: Vec::new(),
        ..Default::default()
    })))
    .await
    .unwrap();

    let source_err = source_task.await.unwrap().unwrap_err();
    let fault = fault_of(&source_err);
    assert_eq!(fault.code, session_error::Code::ProtocolViolation);
    assert!(
        fault.message.contains("without a held resume need"),
        "got: {}",
        fault.message
    );
}

/// Delegates file access to `FsTransferSource` but pauses manifest delivery
/// after one destination diff chunk. The inner enumerator may continue only
/// into its bounded channel; `ManifestComplete` cannot be sent until the test
/// releases this gate.
struct GatedManifestSource {
    inner: FsTransferSource,
    gate_after: usize,
    gate_reached: Arc<tokio::sync::Semaphore>,
    gate_release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl TransferSource for GatedManifestSource {
    fn scan(
        &self,
        filter: Option<blit_core::fs_enum::FileFilter>,
        unreadable_paths: Arc<
            std::sync::Mutex<Vec<blit_core::remote::transfer::source::Unreadable>>,
        >,
    ) -> (tokio::sync::mpsc::Receiver<FileHeader>, SourceScan) {
        let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let gate_after = self.gate_after;
        let gate_reached = Arc::clone(&self.gate_reached);
        let gate_release = Arc::clone(&self.gate_release);
        let forwarder = tokio::spawn(async move {
            let mut forwarded = 0usize;
            while let Some(header) = inner_rx.recv().await {
                if tx.send(header).await.is_err() {
                    return;
                }
                forwarded += 1;
                if forwarded == gate_after {
                    gate_reached.add_permits(1);
                    gate_release
                        .acquire()
                        .await
                        .expect("manifest overlap gate remains open")
                        .forget();
                }
            }
        });
        scan.add_auxiliary(forwarder);
        (rx, scan)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> eyre::Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_payload_overlaps_open_manifest_under_either_initiator() {
    // P2 regression guard: DESTINATION diffs and requests the first 128
    // entries while SOURCE enumeration is deliberately paused before entry
    // 129. A completed destination payload while that gate is still held is
    // direct proof that TCP no longer waits for ManifestComplete. This uses
    // 129 one-byte files and loopback only; it is a choreography test, not a
    // storage or throughput run.
    const DIFF_CHUNK: usize = 128;
    const FILE_COUNT: usize = DIFF_CHUNK + 1;
    const OVERLAP_TIMEOUT: Duration = Duration::from_secs(10);

    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        for i in 0..FILE_COUNT {
            std::fs::write(src_root.join(format!("f{i:03}.bin")), b"x").unwrap();
        }

        let open = SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: false,
            ..Default::default()
        };
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".into()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".into()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions {
                force_tar: true,
                small_count_target: Some(DIFF_CHUNK),
                ..Default::default()
            },
            data_plane_host: source_host,
            instruments: Default::default(),
        };
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: None,
            instruments: DestinationInstruments {
                progress: Some(RemoteTransferProgress::new(progress_tx)),
                ..Default::default()
            },
            local_apply: None,
        };

        let gate_reached = Arc::new(tokio::sync::Semaphore::new(0));
        let gate_release = Arc::new(tokio::sync::Semaphore::new(0));
        let source: Arc<dyn TransferSource> = Arc::new(GatedManifestSource {
            inner: FsTransferSource::new(src_root.clone()),
            gate_after: DIFF_CHUNK,
            gate_reached: Arc::clone(&gate_reached),
            gate_release: Arc::clone(&gate_release),
        });
        let (source_transport, dest_transport) = loopback_pair();
        let session = tokio::spawn({
            let dst_root = dst_root.clone();
            async move {
                tokio::join!(
                    run_source(source_cfg, source_transport, source),
                    run_destination(dest_cfg, dest_transport, DestinationTarget::Fixed(dst_root)),
                )
            }
        });

        tokio::time::timeout(OVERLAP_TIMEOUT, gate_reached.acquire())
            .await
            .expect("manifest reached the deterministic overlap gate")
            .expect("manifest overlap gate remains open")
            .forget();
        let payload_landed_while_manifest_open = tokio::time::timeout(OVERLAP_TIMEOUT, async {
            while let Some(event) = progress_rx.recv().await {
                if matches!(event, ProgressEvent::FileComplete { .. }) {
                    return;
                }
            }
        })
        .await
        .is_ok();
        gate_release.add_permits(1);

        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, session)
            .await
            .expect("overlap session timed out")
            .expect("overlap session task panicked");
        assert!(
            payload_landed_while_manifest_open,
            "TCP payload waited for ManifestComplete with {initiator_role:?} initiating"
        );
        let (summary, outcome) = expect_session_success(
            source_result,
            dest_result,
            &format!("manifest overlap with {initiator_role:?} initiating"),
        );
        assert_eq!(summary, outcome.summary);
        assert_eq!(summary.files_transferred, FILE_COUNT as u64);
        assert_trees_identical(&src_root, &dst_root);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tiny_files_transfer_with_live_workers_when_source_initiates() {
    // Workload shape no longer selects a worker target. Production telemetry
    // may adapt while this 10k-file transfer runs, so deterministic worker
    // sequences are pinned by the in-crate ldt-2 role guard instead.
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    const FILE_COUNT: usize = 10_000;
    for i in 0..FILE_COUNT {
        std::fs::write(src_root.join(format!("f{i:05}.bin")), b"x").unwrap();
    }

    // SOURCE initiator over the TCP data plane: the control lane rides the
    // in-process transport; the data-plane sockets ride loopback TCP (the
    // responder binds 127.0.0.1:0 and the source dials 127.0.0.1).
    let open = SessionOpen {
        initiator_role: TransferRole::Source as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: false,
        ..Default::default()
    };
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(open),
        plan_options: PlanOptions::default(),
        data_plane_host: Some("127.0.0.1".into()),
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.clone()));
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, a, source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        )
    })
    .await
    .expect("session run timed out");

    let (summary, outcome) = expect_session_success(
        source_result,
        dest_result,
        "10,000-file SOURCE-initiated session",
    );
    assert!(
        !summary.in_stream_carrier_used,
        "the adaptive guard must ride the TCP data plane"
    );
    assert_eq!(summary.files_transferred, FILE_COUNT as u64);
    let streams = outcome
        .data_plane_streams
        .expect("data plane ran, stream count recorded");
    assert!((1..=DIAL_DEFAULT_STREAM_LIMIT).contains(&streams));
    assert_trees_identical(&src_root, &dst_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn payload_completion_does_not_wait_for_a_tuner_decision_under_either_initiator() {
    // The retired shape ramp delayed SourceDone until a predetermined target
    // was reached. With live-only authority, useful work and completion need
    // no predetermined resize target at all.
    const FILE_COUNT: usize = 2_000;

    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        for i in 0..FILE_COUNT {
            std::fs::write(src_root.join(format!("f{i:05}.bin")), b"x").unwrap();
        }

        let open = SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: false,
            ..Default::default()
        };
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".into()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".into()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };

        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let source_cfg = SourceSessionConfig {
            instruments: SourceInstruments {
                progress: Some(RemoteTransferProgress::new(progress_tx)),
                ..Default::default()
            },
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };

        let (source_transport, dest_transport) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let session = tokio::spawn({
            let dst_root = dst_root.clone();
            async move {
                tokio::join!(
                    run_source(source_cfg, source_transport, source),
                    run_destination(dest_cfg, dest_transport, DestinationTarget::Fixed(dst_root)),
                )
            }
        });

        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, session)
            .await
            .expect("session run timed out")
            .expect("session task panicked");
        let (summary, outcome) = expect_session_success(
            source_result,
            dest_result,
            &format!("payload completion with {initiator_role:?} initiating"),
        );
        assert_eq!(summary, outcome.summary);
        assert_eq!(summary.files_transferred, FILE_COUNT as u64);
        let streams = outcome
            .data_plane_streams
            .expect("data plane ran, final logical count recorded");
        assert!((1..=DIAL_DEFAULT_STREAM_LIMIT).contains(&streams));
        let mut completed = 0usize;
        while let Ok(event) = progress_rx.try_recv() {
            if matches!(event, ProgressEvent::FileComplete { .. }) {
                completed += 1;
            }
        }
        assert_eq!(completed, FILE_COUNT, "every payload reported completion");
        assert_trees_identical(&src_root, &dst_root);
    }
}

struct PhaseTraceCase {
    summary: TransferSummary,
    needed_paths: Vec<String>,
    data_plane_streams: Option<usize>,
    tree: BTreeMap<String, Vec<u8>>,
    events: Vec<SessionPhaseEvent>,
}

async fn run_phase_trace_case(initiator_role: TransferRole, trace_enabled: bool) -> PhaseTraceCase {
    const FILE_COUNT: usize = 256;
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    for i in 0..FILE_COUNT {
        std::fs::write(src_root.join(format!("f{i:04}.bin")), b"x").unwrap();
    }

    let captured: Arc<Mutex<Vec<SessionPhaseEvent>>> = Arc::default();
    let phase_trace = if trace_enabled {
        let sink = Arc::clone(&captured);
        SessionPhaseTrace::capture("phase-guard", move |event| {
            sink.lock()
                .expect("phase capture lock poisoned")
                .push(event);
        })
    } else {
        SessionPhaseTrace::disabled()
    };

    let open = SessionOpen {
        initiator_role: initiator_role as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: false,
        ..Default::default()
    };
    let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
        TransferRole::Source => (
            SessionEndpoint::initiator(open),
            SessionEndpoint::Responder,
            Some("127.0.0.1".into()),
            None,
        ),
        TransferRole::Destination => (
            SessionEndpoint::Responder,
            SessionEndpoint::initiator(open),
            None,
            Some("127.0.0.1".into()),
        ),
        TransferRole::Unspecified => unreachable!(),
    };
    let source_cfg = SourceSessionConfig {
        hello: HelloConfig::default(),
        endpoint: source_endpoint,
        plan_options: PlanOptions::default(),
        data_plane_host: source_host,
        instruments: SourceInstruments {
            session_phase_trace: phase_trace.clone(),
            ..Default::default()
        },
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: dest_endpoint,
        data_plane_host: dest_host,
        receiver_capacity: None,
        instruments: DestinationInstruments {
            session_phase_trace: phase_trace,
            ..Default::default()
        },
        local_apply: None,
    };
    let (source_transport, dest_transport) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.clone()));
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, source_transport, source),
            run_destination(
                dest_cfg,
                dest_transport,
                DestinationTarget::Fixed(dst_root.clone()),
            ),
        )
    })
    .await
    .expect("phase trace session timed out");

    let (summary, mut outcome) = expect_session_success(
        source_result,
        dest_result,
        &format!("phase trace with {initiator_role:?} initiating"),
    );
    assert_eq!(summary, outcome.summary);
    assert_trees_identical(&src_root, &dst_root);
    outcome.needed_paths.sort();
    let events = captured
        .lock()
        .expect("phase capture lock poisoned")
        .clone();
    PhaseTraceCase {
        summary,
        needed_paths: outcome.needed_paths,
        data_plane_streams: outcome.data_plane_streams,
        tree: collect_tree(&dst_root),
        events,
    }
}

fn one_phase_event<'a>(
    events: &'a [SessionPhaseEvent],
    role: SessionPhaseRole,
    name: &str,
    epoch: Option<u32>,
) -> &'a SessionPhaseEvent {
    let found: Vec<_> = events
        .iter()
        .filter(|event| event.endpoint_role == role && event.event == name && event.epoch == epoch)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected one {role:?}/{name}/epoch={epoch:?}, got {}",
        found.len()
    );
    found[0]
}

fn one_phase_batch<'a>(
    events: &'a [SessionPhaseEvent],
    role: SessionPhaseRole,
    name: &str,
    batch: u64,
) -> &'a SessionPhaseEvent {
    let found: Vec<_> = events
        .iter()
        .filter(|event| {
            event.endpoint_role == role && event.event == name && event.batch == Some(batch)
        })
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected one {role:?}/{name}/batch={batch}, got {}",
        found.len()
    );
    found[0]
}

fn phase_position(
    events: &[SessionPhaseEvent],
    role: SessionPhaseRole,
    name: &str,
    epoch: Option<u32>,
    batch: Option<u64>,
) -> usize {
    events
        .iter()
        .position(|event| {
            event.endpoint_role == role
                && event.event == name
                && event.epoch == epoch
                && event.batch == batch
        })
        .unwrap_or_else(|| panic!("missing {role:?}/{name}/epoch={epoch:?}/batch={batch:?}"))
}

fn phase_socket_position(
    events: &[SessionPhaseEvent],
    role: SessionPhaseRole,
    name: &str,
    epoch: Option<u32>,
    socket: Option<u32>,
) -> usize {
    events
        .iter()
        .position(|event| {
            event.endpoint_role == role
                && event.event == name
                && event.epoch == epoch
                && event.socket == socket
        })
        .unwrap_or_else(|| panic!("missing {role:?}/{name}/epoch={epoch:?}/socket={socket:?}"))
}

fn assert_phase_trace_partial_order(events: &[SessionPhaseEvent], initiator: TransferRole) {
    let source = SessionPhaseRole::Source;
    let destination = SessionPhaseRole::Destination;

    let manifest_begin = one_phase_event(events, source, "manifest_complete_send_begin", None);
    let manifest = one_phase_event(events, source, "manifest_complete_sent", None);
    one_phase_event(events, destination, "manifest_complete_received", None);
    let queued = one_phase_event(events, source, "first_payload_queued", None);
    let first_need_received = one_phase_batch(events, source, "need_batch_received", 0);
    let first_write = events
        .iter()
        .filter(|event| event.endpoint_role == source && event.event == "first_socket_write")
        .min_by_key(|event| event.elapsed_ns)
        .expect("at least one source socket writes payload");
    assert!(manifest_begin.elapsed_ns <= manifest.elapsed_ns);
    assert!(first_need_received.elapsed_ns <= queued.elapsed_ns);
    assert!(queued.elapsed_ns <= first_write.elapsed_ns);
    assert!(
        phase_position(events, source, "need_batch_received", None, Some(0),)
            < phase_position(events, source, "first_payload_queued", None, None,)
    );
    assert!(
        phase_position(events, source, "manifest_complete_send_begin", None, None,)
            < phase_position(
                events,
                destination,
                "manifest_complete_received",
                None,
                None,
            )
    );

    let write_keys: Vec<_> = events
        .iter()
        .filter(|event| event.endpoint_role == source && event.event == "first_socket_write")
        .map(|event| (event.epoch, event.socket))
        .collect();
    let write_begin_keys: Vec<_> = events
        .iter()
        .filter(|event| event.endpoint_role == source && event.event == "socket_write_begin")
        .map(|event| (event.epoch, event.socket))
        .collect();
    let receive_keys: Vec<_> = events
        .iter()
        .filter(|event| {
            event.endpoint_role == destination && event.event == "first_payload_received"
        })
        .map(|event| (event.epoch, event.socket))
        .collect();
    for keys in [&write_keys, &write_begin_keys, &receive_keys] {
        assert!(
            keys.iter()
                .all(|(epoch, socket)| epoch.is_some() && socket.is_some()),
            "per-socket phase marker lost epoch/socket correlation"
        );
        assert_eq!(
            keys.len(),
            keys.iter().copied().collect::<BTreeSet<_>>().len(),
            "duplicate per-socket phase marker"
        );
    }
    let writes: BTreeSet<_> = write_keys.into_iter().collect();
    let write_begins: BTreeSet<_> = write_begin_keys.into_iter().collect();
    let receives: BTreeSet<_> = receive_keys.into_iter().collect();
    assert_eq!(write_begins, writes);
    assert_eq!(writes, receives);
    for (epoch, socket) in writes {
        assert!(
            phase_socket_position(events, source, "socket_write_begin", epoch, socket,)
                < phase_socket_position(
                    events,
                    destination,
                    "first_payload_received",
                    epoch,
                    socket,
                )
        );
    }

    let expected_attached = BTreeSet::from([
        (Some(0), Some(0)),
        (Some(0), Some(1)),
        (Some(0), Some(2)),
        (Some(0), Some(3)),
    ]);
    for role in [source, destination] {
        let attached_keys: Vec<_> = events
            .iter()
            .filter(|event| event.endpoint_role == role && event.event == "socket_trace_attached")
            .map(|event| (event.epoch, event.socket))
            .collect();
        assert!(attached_keys
            .iter()
            .all(|(epoch, socket)| epoch.is_some() && socket.is_some()));
        assert_eq!(
            attached_keys.len(),
            attached_keys.iter().copied().collect::<BTreeSet<_>>().len(),
            "duplicate {role:?} socket trace attachment"
        );
        assert_eq!(
            attached_keys.into_iter().collect::<BTreeSet<_>>(),
            expected_attached,
            "every acquired {role:?} socket must carry the phase trace"
        );
    }

    let need_begin = one_phase_batch(events, destination, "need_batch_send_begin", 0);
    let need_sent = one_phase_batch(events, destination, "need_batch_sent", 0);
    one_phase_batch(events, source, "need_batch_received", 0);
    assert!(need_begin.elapsed_ns <= need_sent.elapsed_ns);
    assert!(
        phase_position(events, destination, "need_batch_send_begin", None, Some(0),)
            < phase_position(events, source, "need_batch_received", None, Some(0),)
    );
    let planner_begin = one_phase_batch(events, source, "planner_begin", 0);
    let planner_end = one_phase_batch(events, source, "planner_end", 0);
    assert!(planner_begin.elapsed_ns <= planner_end.elapsed_ns);

    let (source_action, destination_action) = match initiator {
        TransferRole::Source => ("dial", "accept"),
        TransferRole::Destination => ("accept", "dial"),
        TransferRole::Unspecified => unreachable!(),
    };
    for (role, action) in [(source, source_action), (destination, destination_action)] {
        for socket in 0..4 {
            let begin = phase_socket_position(
                events,
                role,
                &format!("socket_{action}_begin"),
                Some(0),
                Some(socket),
            );
            let end = phase_socket_position(
                events,
                role,
                &format!("socket_{action}_end"),
                Some(0),
                Some(socket),
            );
            let attached =
                phase_socket_position(events, role, "socket_trace_attached", Some(0), Some(socket));
            assert!(begin < end && end < attached);
        }
    }
    let source_complete = one_phase_event(events, source, "data_plane_complete", None);
    let destination_complete = one_phase_event(events, destination, "data_plane_complete", None);
    let summary_begin = one_phase_event(events, destination, "summary_send_begin", None);
    let summary_sent = one_phase_event(events, destination, "summary_sent", None);
    one_phase_event(events, source, "summary_received", None);
    assert!(
        source_complete.elapsed_ns
            <= one_phase_event(events, source, "summary_received", None).elapsed_ns
    );
    assert!(destination_complete.elapsed_ns <= summary_begin.elapsed_ns);
    assert!(summary_begin.elapsed_ns <= summary_sent.elapsed_ns);
    assert!(
        phase_position(events, destination, "summary_send_begin", None, None)
            < phase_position(events, source, "summary_received", None, None)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_phase_trace_is_complete_and_inert_under_both_initiators() {
    let source_off = run_phase_trace_case(TransferRole::Source, false).await;
    let source_on = run_phase_trace_case(TransferRole::Source, true).await;
    let destination_off = run_phase_trace_case(TransferRole::Destination, false).await;
    let destination_on = run_phase_trace_case(TransferRole::Destination, true).await;

    assert!(source_off.events.is_empty());
    assert!(destination_off.events.is_empty());
    for (off, on) in [
        (&source_off, &source_on),
        (&destination_off, &destination_on),
    ] {
        assert_eq!(off.summary, on.summary);
        assert_eq!(off.needed_paths, on.needed_paths);
        assert!(off.data_plane_streams.is_some());
        assert_eq!(off.tree, on.tree);
        assert!(on.data_plane_streams.is_some());
    }
    assert_eq!(source_on.summary, destination_on.summary);
    assert_eq!(source_on.needed_paths, destination_on.needed_paths);
    assert_eq!(source_on.tree, destination_on.tree);

    let source_session_id = source_on.events[0].session_id.clone();
    let destination_session_id = destination_on.events[0].session_id.clone();
    assert_ne!(
        source_session_id, destination_session_id,
        "independent sessions need distinct correlation fingerprints"
    );

    for (case, initiator, initiator_phase_role) in [
        (&source_on, TransferRole::Source, SessionPhaseRole::Source),
        (
            &destination_on,
            TransferRole::Destination,
            SessionPhaseRole::Destination,
        ),
    ] {
        let session_ids: BTreeSet<_> = case
            .events
            .iter()
            .map(|event| event.session_id.as_str())
            .collect();
        assert_eq!(session_ids.len(), 1);
        let session_id = *session_ids.first().unwrap();
        assert_eq!(session_id.len(), 16);
        assert!(session_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
        assert!(case
            .events
            .iter()
            .all(|event| event.schema == 1 && event.run_id == "phase-guard"));
        assert!(case
            .events
            .iter()
            .all(|event| event.initiator_role == initiator_phase_role));
        assert_eq!(
            case.events
                .iter()
                .map(|event| event.endpoint_role)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([SessionPhaseRole::Source, SessionPhaseRole::Destination])
        );
        for role in [SessionPhaseRole::Source, SessionPhaseRole::Destination] {
            let mut sequences: Vec<_> = case
                .events
                .iter()
                .filter(|event| event.endpoint_role == role)
                .map(|event| event.producer_seq)
                .collect();
            let expected: Vec<_> = (0..sequences.len() as u64).collect();
            sequences.sort_unstable();
            assert_eq!(sequences, expected, "{role:?} sequence has gaps/duplicates");
        }
        assert_phase_trace_partial_order(&case.events, initiator);
    }
}

struct SmallFileProbeCase {
    summary: TransferSummary,
    needed_paths: Vec<String>,
    data_plane_streams: Option<usize>,
    tree: BTreeMap<String, Vec<u8>>,
    metadata: BTreeMap<String, FileMetadataSnapshot>,
    reports: Vec<SmallFileProbeReport>,
}

#[derive(Debug, Eq, PartialEq)]
struct FileMetadataSnapshot {
    len: u64,
    mtime_seconds: i64,
    readonly: bool,
    #[cfg(unix)]
    mode: u32,
}

fn collect_file_metadata(root: &Path) -> BTreeMap<String, FileMetadataSnapshot> {
    collect_tree(root)
        .into_keys()
        .map(|relative_path| {
            let metadata = std::fs::metadata(root.join(&relative_path)).unwrap();
            let snapshot = FileMetadataSnapshot {
                len: metadata.len(),
                mtime_seconds: blit_core::wire_metadata::unix_seconds(metadata.modified().unwrap()),
                readonly: metadata.permissions().readonly(),
                #[cfg(unix)]
                mode: {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.permissions().mode() & 0o777
                },
            };
            (relative_path, snapshot)
        })
        .collect()
}

async fn run_small_file_probe_case(
    initiator_role: TransferRole,
    carrier: SmallFileCarrier,
    probe_enabled: bool,
) -> SmallFileProbeCase {
    const FILE_COUNT: usize = 256;
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    for i in 0..FILE_COUNT {
        let path = src_root.join(format!("f{i:04}.bin"));
        std::fs::write(&path, vec![i as u8; 4 * 1024]).unwrap();
        std::fs::set_times(
            &path,
            std::fs::FileTimes::new().set_modified(blit_core::wire_metadata::system_time_of(
                1_650_000_000 + i as i64,
            )),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
    }

    let captured: Arc<Mutex<Vec<SmallFileProbeReport>>> = Arc::default();
    let probe = if probe_enabled {
        let sink = Arc::clone(&captured);
        SmallFileProbe::capture(
            format!("p2-guard-{initiator_role:?}-{carrier:?}"),
            move |report| sink.lock().unwrap().push(report),
        )
    } else {
        SmallFileProbe::disabled()
    };

    let tcp = carrier == SmallFileCarrier::Tcp;
    let open = SessionOpen {
        initiator_role: initiator_role as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: !tcp,
        ..Default::default()
    };
    let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
        TransferRole::Source => (
            SessionEndpoint::initiator(open),
            SessionEndpoint::Responder,
            tcp.then(|| "127.0.0.1".into()),
            None,
        ),
        TransferRole::Destination => (
            SessionEndpoint::Responder,
            SessionEndpoint::initiator(open),
            None,
            tcp.then(|| "127.0.0.1".into()),
        ),
        TransferRole::Unspecified => unreachable!(),
    };
    let source_cfg = SourceSessionConfig {
        hello: HelloConfig::default(),
        endpoint: source_endpoint,
        plan_options: PlanOptions {
            force_tar: true,
            small_count_target: Some(128),
            ..Default::default()
        },
        data_plane_host: source_host,
        instruments: SourceInstruments {
            small_file_probe: probe.clone(),
            ..Default::default()
        },
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: dest_endpoint,
        data_plane_host: dest_host,
        receiver_capacity: None,
        instruments: DestinationInstruments {
            small_file_probe: probe,
            ..Default::default()
        },
        local_apply: None,
    };
    let (source_transport, dest_transport) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.clone()));
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, source_transport, source),
            run_destination(
                dest_cfg,
                dest_transport,
                DestinationTarget::Fixed(dst_root.clone()),
            ),
        )
    })
    .await
    .expect("small-file probe session timed out");

    let (summary, mut outcome) = expect_session_success(
        source_result,
        dest_result,
        &format!("small-file probe with {initiator_role:?} initiating"),
    );
    assert_eq!(summary, outcome.summary);
    assert_trees_identical(&src_root, &dst_root);
    outcome.needed_paths.sort();
    let reports = captured.lock().unwrap().clone();
    SmallFileProbeCase {
        summary,
        needed_paths: outcome.needed_paths,
        data_plane_streams: outcome.data_plane_streams,
        tree: collect_tree(&dst_root),
        metadata: collect_file_metadata(&dst_root),
        reports,
    }
}

fn assert_timing_observed(timing: &TimingAggregate, samples: u64) {
    assert_eq!(timing.samples, samples);
    assert!(timing.total_ns > 0, "timing aggregate is vacuously zero");
    assert!(timing.max_ns > 0, "timing max is vacuously zero");
    assert!(timing.max_ns <= timing.total_ns);
}

fn assert_small_file_probe_inventory(
    case: &SmallFileProbeCase,
    initiator_role: TransferRole,
    carrier: SmallFileCarrier,
) {
    const FILE_COUNT: u64 = 256;
    assert_eq!(case.reports.len(), 2, "one summary per semantic endpoint");
    let source = case
        .reports
        .iter()
        .find(|report| report.endpoint_role == SessionPhaseRole::Source)
        .expect("source report");
    let destination = case
        .reports
        .iter()
        .find(|report| report.endpoint_role == SessionPhaseRole::Destination)
        .expect("destination report");
    let expected_initiator = match initiator_role {
        TransferRole::Source => SessionPhaseRole::Source,
        TransferRole::Destination => SessionPhaseRole::Destination,
        TransferRole::Unspecified => unreachable!(),
    };
    let expected_run_id = format!("p2-guard-{initiator_role:?}-{carrier:?}");
    for report in [&source, &destination] {
        assert_eq!(report.schema, 1);
        assert_eq!(report.run_id, expected_run_id);
        assert!(report.success);
        assert_eq!(report.event, "summary");
        assert_eq!(report.initiator_role, expected_initiator);
        assert_eq!(report.carrier, carrier);
        assert_eq!(report.shard_receive_dropped, 0);
        assert_eq!(report.shard_sink_dropped, 0);
        assert_eq!(report.correlation_id.len(), 16);
        assert!(report
            .correlation_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    }
    assert_eq!(source.correlation_id, destination.correlation_id);
    assert_eq!(destination.source_bookkeeping, Default::default());
    assert_eq!(source.tcp_claims, Default::default());
    assert_eq!(source.in_stream_claims, Default::default());
    assert!(source.shard_receive.is_empty());
    assert!(source.shard_sink.is_empty());
    assert_eq!(source.shard_receive_dropped, 0);
    assert_eq!(source.shard_sink_dropped, 0);

    let bookkeeping = &source.source_bookkeeping;
    assert_eq!(bookkeeping.manifest_entries_inserted, FILE_COUNT);
    assert_eq!(bookkeeping.manifest_insert_sync_wait.samples, FILE_COUNT);
    assert_eq!(bookkeeping.manifest_insert_map_op.samples, FILE_COUNT);
    assert_eq!(bookkeeping.need_entries_resolved, FILE_COUNT);
    assert_eq!(bookkeeping.need_resolve_sync_wait.samples, FILE_COUNT);
    assert_eq!(bookkeeping.need_resolve_map_op.samples, FILE_COUNT);
    assert_eq!(bookkeeping.need_event_send.samples, FILE_COUNT);
    assert_eq!(bookkeeping.need_event_hop.samples, FILE_COUNT);
    assert_eq!(bookkeeping.need_handler_work.samples, FILE_COUNT);
    for timing in [
        &bookkeeping.manifest_insert_sync_wait,
        &bookkeeping.manifest_insert_map_op,
        &bookkeeping.need_resolve_sync_wait,
        &bookkeeping.need_resolve_map_op,
        &bookkeeping.need_event_send,
        &bookkeeping.need_event_hop,
        &bookkeeping.need_handler_work,
    ] {
        assert_timing_observed(timing, FILE_COUNT);
    }
    assert_eq!(bookkeeping.planner_input_entries, FILE_COUNT);
    assert!(bookkeeping.planned_tar_shards > 0);
    assert_eq!(bookkeeping.planned_tar_members, FILE_COUNT);
    assert!(bookkeeping.planner.samples > 0);
    assert_timing_observed(&bookkeeping.planner, bookkeeping.planner.samples);
    let shard_count = destination.shard_receive.len() as u64;
    assert!(shard_count > 0);

    let (claims, absent_claims) = match carrier {
        SmallFileCarrier::Tcp => (&destination.tcp_claims, &destination.in_stream_claims),
        SmallFileCarrier::InStream => (&destination.in_stream_claims, &destination.tcp_claims),
    };
    assert_eq!(claims.members, FILE_COUNT);
    assert_eq!(claims.successful_removes, FILE_COUNT);
    assert_eq!(
        claims.lock_acquisitions, shard_count,
        "both carriers claim each tar shard under one need-list lock"
    );
    assert_eq!(claims.lock_wait.samples, claims.lock_acquisitions);
    assert_eq!(claims.lock_hold.samples, claims.lock_acquisitions);
    assert_timing_observed(&claims.lock_wait, claims.lock_acquisitions);
    assert_timing_observed(&claims.lock_hold, claims.lock_acquisitions);
    assert_eq!(absent_claims, &Default::default());

    assert_eq!(destination.shard_receive.len() as u64, shard_count);
    assert_eq!(
        destination
            .shard_receive
            .iter()
            .map(|shard| shard.members)
            .sum::<u64>(),
        FILE_COUNT
    );
    assert_eq!(destination.shard_sink.len() as u64, shard_count);
    assert_eq!(
        destination
            .shard_sink
            .iter()
            .map(|shard| shard.members)
            .sum::<u64>(),
        FILE_COUNT
    );
    let receive_shards: BTreeMap<_, _> = destination
        .shard_receive
        .iter()
        .map(|shard| {
            (
                shard.shard_id.as_str(),
                (shard.members, shard.archive_bytes),
            )
        })
        .collect();
    let sink_shards: BTreeMap<_, _> = destination
        .shard_sink
        .iter()
        .map(|shard| {
            (
                shard.shard_id.as_str(),
                (shard.members, shard.archive_bytes),
            )
        })
        .collect();
    assert_eq!(receive_shards.len() as u64, shard_count);
    assert_eq!(receive_shards, sink_shards);
    for (seq, shard) in destination.shard_receive.iter().enumerate() {
        assert_eq!(shard.seq, seq as u64);
        assert_eq!(shard.carrier, carrier);
        assert!(shard.start_elapsed_ns > 0);
        assert_eq!(shard.total_ns, shard.record_receive_ns + shard.sink_ns);
        assert!(shard.record_receive_ns > 0);
        assert!(shard.correlation_ns > 0);
        assert!(shard.sink_ns > 0);
        assert!(shard.total_ns > 0);
    }
    let mut blocking_pool_wait_total = 0u64;
    for (seq, shard) in destination.shard_sink.iter().enumerate() {
        assert_eq!(shard.seq, seq as u64);
        assert_eq!(shard.carrier, carrier);
        assert!(shard.start_elapsed_ns > 0);
        assert!(shard.parse_validate_ns > 0);
        assert!(shard.member_parallel_wall_ns > 0);
        assert!(shard.total_ns > 0);
        assert!(
            shard.total_ns
                >= shard
                    .blocking_pool_wait_ns
                    .saturating_add(shard.parse_validate_ns)
                    .saturating_add(shard.member_parallel_wall_ns)
        );
        blocking_pool_wait_total =
            blocking_pool_wait_total.saturating_add(shard.blocking_pool_wait_ns);
        for timing in [
            &shard.member.mkdir,
            &shard.member.open,
            &shard.member.write,
            &shard.member.close,
            &shard.member.metadata,
            &shard.member.total,
        ] {
            assert_timing_observed(timing, shard.members);
        }
        assert!(
            shard.member.total.total_ns
                >= shard
                    .member
                    .mkdir
                    .total_ns
                    .saturating_add(shard.member.open.total_ns)
                    .saturating_add(shard.member.write.total_ns)
                    .saturating_add(shard.member.close.total_ns)
                    .saturating_add(shard.member.metadata.total_ns)
        );
    }
    assert!(blocking_pool_wait_total > 0);
    let member_sample_totals =
        destination
            .shard_sink
            .iter()
            .fold([0u64; 6], |mut totals, shard| {
                totals[0] += shard.member.mkdir.samples;
                totals[1] += shard.member.open.samples;
                totals[2] += shard.member.write.samples;
                totals[3] += shard.member.close.samples;
                totals[4] += shard.member.metadata.samples;
                totals[5] += shard.member.total.samples;
                totals
            });
    for samples in member_sample_totals {
        assert_eq!(samples, FILE_COUNT);
    }

    match carrier {
        SmallFileCarrier::Tcp => {
            assert_eq!(bookkeeping.tar_shards_queued, shard_count);
            assert_eq!(bookkeeping.tar_members_queued, FILE_COUNT);
            assert_timing_observed(&bookkeeping.tar_queue, shard_count);
        }
        SmallFileCarrier::InStream => {
            assert_eq!(bookkeeping.tar_shards_queued, 0);
            assert_eq!(bookkeeping.tar_members_queued, 0);
            assert_eq!(bookkeeping.tar_queue, Default::default());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_file_probe_is_complete_and_inert_across_roles_and_carriers() {
    for carrier in [SmallFileCarrier::Tcp, SmallFileCarrier::InStream] {
        let source_off = run_small_file_probe_case(TransferRole::Source, carrier, false).await;
        let source_on = run_small_file_probe_case(TransferRole::Source, carrier, true).await;
        let destination_off =
            run_small_file_probe_case(TransferRole::Destination, carrier, false).await;
        let destination_on =
            run_small_file_probe_case(TransferRole::Destination, carrier, true).await;

        assert!(source_off.reports.is_empty());
        assert!(destination_off.reports.is_empty());
        for (off, on) in [
            (&source_off, &source_on),
            (&destination_off, &destination_on),
        ] {
            assert_eq!(off.summary, on.summary);
            assert_eq!(off.needed_paths, on.needed_paths);
            assert_eq!(
                off.data_plane_streams.is_some(),
                carrier == SmallFileCarrier::Tcp
            );
            assert_eq!(
                on.data_plane_streams.is_some(),
                carrier == SmallFileCarrier::Tcp
            );
            assert_eq!(off.tree, on.tree);
            assert_eq!(off.metadata, on.metadata);
        }
        assert_eq!(source_on.summary, destination_on.summary);
        assert_eq!(source_on.needed_paths, destination_on.needed_paths);
        assert_eq!(
            source_on.data_plane_streams.is_some(),
            destination_on.data_plane_streams.is_some()
        );
        assert_eq!(source_on.tree, destination_on.tree);
        assert_eq!(source_on.metadata, destination_on.metadata);
        assert_eq!(
            source_on.summary.in_stream_carrier_used,
            carrier == SmallFileCarrier::InStream
        );
        assert_small_file_probe_inventory(&source_on, TransferRole::Source, carrier);
        assert_small_file_probe_inventory(&destination_on, TransferRole::Destination, carrier);

        let source_report = source_on
            .reports
            .iter()
            .find(|report| report.endpoint_role == SessionPhaseRole::Destination)
            .unwrap();
        let destination_report = destination_on
            .reports
            .iter()
            .find(|report| report.endpoint_role == SessionPhaseRole::Destination)
            .unwrap();
        assert_ne!(
            source_report.correlation_id,
            destination_report.correlation_id
        );
        let source_ids: BTreeSet<_> = source_report
            .shard_receive
            .iter()
            .map(|shard| shard.shard_id.as_str())
            .collect();
        let destination_ids: BTreeSet<_> = destination_report
            .shard_receive
            .iter()
            .map(|shard| shard.shard_id.as_str())
            .collect();
        assert!(source_ids.is_disjoint(&destination_ids));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_data_plane_lands_bytes() {
    // otp-5b-1: the transport/role decoupling in the PULL direction — the
    // mirror of the push data-plane test above. Here the DESTINATION is the
    // *initiator* (dials + receives) and the SOURCE is the *responder*
    // (binds + accepts + sends). Control frames ride the in-process
    // transport; the data-plane socket rides loopback TCP (the SOURCE
    // responder binds 127.0.0.1:0, the DESTINATION initiator dials
    // 127.0.0.1). The deterministic ldt-2 role guard separately pins the
    // receiver-bounded epoch-0 floor.
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(
        &src_root,
        &[
            ("a.txt", b"alpha".to_vec(), 1_600_000_001),
            ("empty.bin", b"".to_vec(), 1_600_000_002),
            ("dir/b.log", b"beta beta beta".to_vec(), 1_600_000_003),
            ("dir/deep/c.dat", b"gamma-content".to_vec(), 1_600_000_004),
        ],
    );

    // DESTINATION initiator; SOURCE responder — the roles flipped from the
    // push data-plane test, the data plane following connection role.
    let open = SessionOpen {
        initiator_role: TransferRole::Destination as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: false,
        ..Default::default()
    };
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder, // binds + accepts + sends
        plan_options: PlanOptions::default(),
        data_plane_host: None, // a responder never dials
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(open), // dials + receives
        data_plane_host: Some("127.0.0.1".into()),
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.clone()));
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, a, source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        )
    })
    .await
    .expect("session run timed out");

    let summary = source_result.expect("source responder succeeds");
    let outcome = dest_result.expect("destination initiator succeeds");
    assert!(
        !summary.in_stream_carrier_used,
        "the pull data plane must ride TCP, not the in-stream carrier"
    );
    assert_eq!(
        summary, outcome.summary,
        "both ends must hold the same summary"
    );
    assert_eq!(outcome.summary.files_transferred, 4);
    assert!(outcome.data_plane_streams.is_some());
    assert_trees_identical(&src_root, &dst_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tiny_files_transfer_with_live_workers_when_destination_initiates() {
    // The mirror of the SOURCE-initiator guard: connection topology changes
    // which end opens sockets, never the worker policy. File count alone is
    // not a static worker target; live telemetry may still resize while the
    // fixture runs.
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    const FILE_COUNT: usize = 10_000;
    for i in 0..FILE_COUNT {
        std::fs::write(src_root.join(format!("f{i:05}.bin")), b"x").unwrap();
    }

    // DESTINATION initiator; SOURCE responder — roles flipped from the push
    // data-plane test, the data plane following connection role.
    let open = SessionOpen {
        initiator_role: TransferRole::Destination as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: false,
        // Wire contract: zero means unknown, not a one-stream cap. Pin it
        // on the destination-initiator orientation, where this end both
        // advertises and enforces the receiver ceiling.
        receiver_capacity: Some(CapacityProfile {
            max_streams: 0,
            ..Default::default()
        }),
        ..Default::default()
    };
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder, // binds + accepts + sends
        plan_options: PlanOptions::default(),
        data_plane_host: None, // a responder never dials
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(open), // dials + receives
        data_plane_host: Some("127.0.0.1".into()),
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.clone()));
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, a, source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        )
    })
    .await
    .expect("session run timed out");

    let summary = source_result.expect("source responder succeeds");
    let outcome = dest_result.expect("destination initiator succeeds");
    assert!(
        !summary.in_stream_carrier_used,
        "the adaptive guard must ride the TCP data plane"
    );
    assert_eq!(summary.files_transferred, FILE_COUNT as u64);
    let streams = outcome
        .data_plane_streams
        .expect("data plane ran, stream count recorded");
    assert!((1..=DIAL_DEFAULT_STREAM_LIMIT).contains(&streams));
    assert_trees_identical(&src_root, &dst_root);
}

#[tokio::test]
async fn preserves_mtime_on_streamed_files() {
    // Not part of the role matrix — pins that the file-record write
    // path applies the manifest mtime (parity with today's receive
    // paths, which the byte-identical asserts alone wouldn't catch).
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(
        &src_root,
        &[("stamped.txt", b"stamp me".to_vec(), 1_555_555_555)],
    );

    let (source_result, dest_result) = run_session(
        TransferRole::Source,
        &src_root,
        &dst_root,
        PlanOptions::default(),
    )
    .await;
    source_result.unwrap();
    dest_result.unwrap();

    let meta = std::fs::metadata(dst_root.join("stamped.txt")).unwrap();
    let mtime = meta.modified().unwrap();
    assert_eq!(blit_core::wire_metadata::unix_seconds(mtime), 1_555_555_555);
}

// ---------------------------------------------------------------------------
// Handshake refusals
// ---------------------------------------------------------------------------

/// D-2026-08-18-2: the build fingerprint stopped being a veto. Two
/// ends whose `build_id`s differ but whose `contract_version` agrees
/// open the session and move bytes, under either initiator role. Red
/// under the pre-cv-1 gate, which refused on either inequality.
#[tokio::test]
async fn differing_build_ids_open_when_contract_matches() {
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(
            &src_root,
            &[(
                "cross-build.txt",
                b"different builds, one contract".to_vec(),
                1_500_000_000,
            )],
        );

        let open = basic_open(initiator_role);
        let (source_endpoint, dest_endpoint) = match initiator_role {
            TransferRole::Source => (SessionEndpoint::initiator(open), SessionEndpoint::Responder),
            _ => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
        };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig {
                build_id: "0.1.0+aaaaaaaaaaaa".into(),
                contract_version: CONTRACT_VERSION,
            },
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig {
                build_id: "0.1.0+bbbbbbbbbbbb".into(),
                contract_version: CONTRACT_VERSION,
            },
            endpoint: dest_endpoint,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .unwrap();

        source_result.unwrap_or_else(|e| {
            panic!("differing build ids must not refuse (initiator {initiator_role:?}): {e:#}")
        });
        dest_result.unwrap_or_else(|e| {
            panic!("differing build ids must not refuse (initiator {initiator_role:?}): {e:#}")
        });
        assert_trees_identical(&src_root, &dst_root);
    }
}

/// A `contract_version` inequality still refuses, with both versions
/// named first and both build ids second (D-2026-08-18-2), under
/// either initiator role and at both ends.
#[tokio::test]
async fn contract_mismatch_refused_under_both_initiators() {
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();

        let open = basic_open(initiator_role);
        let (source_endpoint, dest_endpoint) = match initiator_role {
            TransferRole::Source => (SessionEndpoint::initiator(open), SessionEndpoint::Responder),
            _ => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
        };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig {
                build_id: "0.1.0+aaaaaaaaaaaa".into(),
                contract_version: CONTRACT_VERSION,
            },
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig {
                build_id: "0.1.0+bbbbbbbbbbbb".into(),
                contract_version: CONTRACT_VERSION + 1,
            },
            endpoint: dest_endpoint,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .unwrap();

        for (end, err) in [
            ("source", source_result.unwrap_err()),
            ("destination", dest_result.err().unwrap()),
        ] {
            let fault = fault_of(&err);
            assert_eq!(
                fault.code,
                session_error::Code::BuildMismatch,
                "{end} must refuse with BUILD_MISMATCH (initiator {initiator_role:?})"
            );
            let versions = fault
                .message
                .find(&format!("v{}", CONTRACT_VERSION + 1))
                .expect("message names the peer contract version");
            let builds = fault
                .message
                .find("aaaaaaaaaaaa")
                .min(fault.message.find("bbbbbbbbbbbb"))
                .expect("message names both build ids");
            assert!(
                versions < builds,
                "{end} must lead with the contract versions, fingerprints second, got: {}",
                fault.message
            );
        }
        assert!(
            collect_tree(&dst_root).is_empty(),
            "no bytes may move on a refused handshake"
        );
    }
}

#[tokio::test]
async fn contract_version_mismatch_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();

    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig {
            build_id: HelloConfig::default().build_id,
            contract_version: CONTRACT_VERSION + 1,
        },
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root));
    let (source_result, dest_result) = tokio::join!(
        run_source(source_cfg, a, source),
        run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root)),
    );
    assert_eq!(
        fault_of(&source_result.unwrap_err()).code,
        session_error::Code::BuildMismatch
    );
    assert_eq!(
        fault_of(&dest_result.err().unwrap()).code,
        session_error::Code::BuildMismatch
    );
}

/// TRANSFER_RULINGS T2: what counts as delivered changed at contract 36 —
/// one destination file is never accounted to two source names; the second
/// is a clash of its own kind. A peer of contract 35 would write the second
/// name over the first and report both copied, and could not read the clash.
/// At either end it is refused at HELLO, and nothing at the destination is
/// touched.
#[tokio::test]
async fn a_peer_that_writes_one_file_under_two_names_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 36,
        "one destination file has one source name since contract 36, not {contract}"
    );
    for older in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        write_tree(&src_root, &[("a.txt", b"source".to_vec(), 1_600_000_000)]);
        write_tree(&dst_root, &[("a.txt", b"theirs".to_vec(), 1_600_000_100)]);
        let version_of = |end: TransferRole| if end == older { 35 } else { contract };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Source),
            },
            endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Destination),
            },
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .unwrap();
        for (end, err) in [
            ("source", source_result.unwrap_err()),
            ("destination", dest_result.err().unwrap()),
        ] {
            let fault = fault_of(&err);
            assert_eq!(
                fault.code,
                session_error::Code::BuildMismatch,
                "{end} refuses a peer of contract 35 (older end {older:?})"
            );
            assert!(
                fault.message.contains("v35"),
                "{end} names the older contract: {}",
                fault.message
            );
        }
        assert_eq!(
            std::fs::read(dst_root.join("a.txt")).unwrap(),
            b"theirs",
            "nothing is written on a refused handshake"
        );
    }
}

/// TRANSFER_RULINGS T3: the resume exchange changed at contract 37 —
/// comparing is bounded, the destination's hashes coming a window at a
/// time, each later one only when the source asks for it. A peer of contract
/// 36 would hash a whole partial before the source sent anything, and could
/// neither send nor answer a window. At either end it is refused at HELLO,
/// and nothing at the destination is touched.
#[tokio::test]
async fn a_peer_that_hashes_a_whole_partial_first_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 37,
        "a resume's comparing is bounded since contract 37, not {contract}"
    );
    for older in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        write_tree(
            &src_root,
            &[("a.txt", b"source, whole".to_vec(), 1_600_000_000)],
        );
        write_tree(&dst_root, &[("a.txt", b"source".to_vec(), 1_600_000_100)]);
        let version_of = |end: TransferRole| if end == older { 36 } else { contract };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Source),
            },
            endpoint: SessionEndpoint::initiator(resume_open(TransferRole::Source, RESUME_BS)),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Destination),
            },
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .unwrap();
        for (end, err) in [
            ("source", source_result.unwrap_err()),
            ("destination", dest_result.err().unwrap()),
        ] {
            let fault = fault_of(&err);
            assert_eq!(
                fault.code,
                session_error::Code::BuildMismatch,
                "{end} refuses a peer of contract 36 (older end {older:?})"
            );
            assert!(
                fault.message.contains("v36"),
                "{end} names the older contract: {}",
                fault.message
            );
        }
        assert_eq!(
            std::fs::read(dst_root.join("a.txt")).unwrap(),
            b"source",
            "the partial is not touched on a refused handshake"
        );
    }
}

/// manifest-key-display-text: an entry is known by its exact name since
/// contract 38 — two names that show as one text are two entries, each
/// asked for and named on every record by its own bytes. A peer of contract
/// 37 would refuse the second of them, ask for an entry by its text alone
/// and read a record's name as text. At either end it is refused at HELLO,
/// and nothing at the destination is touched.
#[tokio::test]
async fn a_peer_that_knows_an_entry_by_its_text_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 38,
        "an entry is known by its exact name since contract 38, not {contract}"
    );
    for older in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        write_tree(
            &src_root,
            &[("a.txt", b"source, whole".to_vec(), 1_600_000_000)],
        );
        write_tree(&dst_root, &[("a.txt", b"source".to_vec(), 1_600_000_100)]);
        let version_of = |end: TransferRole| if end == older { 37 } else { contract };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Source),
            },
            endpoint: SessionEndpoint::initiator(resume_open(TransferRole::Source, RESUME_BS)),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Destination),
            },
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .unwrap();
        for (end, err) in [
            ("source", source_result.unwrap_err()),
            ("destination", dest_result.err().unwrap()),
        ] {
            let fault = fault_of(&err);
            assert_eq!(
                fault.code,
                session_error::Code::BuildMismatch,
                "{end} refuses a peer of contract 37 (older end {older:?})"
            );
            assert!(
                fault.message.contains("v37"),
                "{end} names the older contract: {}",
                fault.message
            );
        }
        assert_eq!(
            std::fs::read(dst_root.join("a.txt")).unwrap(),
            b"source",
            "the partial is not touched on a refused handshake"
        );
    }
}

/// TREE_FIDELITY D1 (slice 3): directories are carried since contract 39 —
/// an entry says what it is, and the empty directories are on the manifest.
/// A peer of contract 38 would take a directory's entry for a file of no
/// bytes and, on a mirror, remove the empty directories both sides have; a
/// peer of a contract after 39 (one that carries links) would send entries
/// this one cannot read. At either end, both ways, it is refused at HELLO,
/// naming both versions, and nothing at the destination is touched — no
/// directory made either.
#[tokio::test]
async fn a_peer_that_does_not_carry_directories_as_this_one_does_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 39,
        "directories are carried since contract 39, not {contract}"
    );
    for other in [38, contract + 1] {
        for older in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().unwrap();
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            write_tree(&src_root, &[("a.txt", b"source".to_vec(), 1_600_000_000)]);
            std::fs::create_dir_all(src_root.join("empty")).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            let version_of = |end: TransferRole| if end == older { other } else { contract };
            let source_cfg = SourceSessionConfig {
                instruments: Default::default(),
                hello: HelloConfig {
                    build_id: HelloConfig::default().build_id,
                    contract_version: version_of(TransferRole::Source),
                },
                endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
                plan_options: PlanOptions::default(),
                data_plane_host: None,
            };
            let dest_cfg = DestinationSessionConfig {
                hello: HelloConfig {
                    build_id: HelloConfig::default().build_id,
                    contract_version: version_of(TransferRole::Destination),
                },
                endpoint: SessionEndpoint::Responder,
                data_plane_host: None,
                receiver_capacity: None,
                instruments: Default::default(),
                local_apply: None,
            };
            let (a, b) = loopback_pair();
            let source = Arc::new(FsTransferSource::new(src_root.clone()));
            let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
                tokio::join!(
                    run_source(source_cfg, a, source),
                    run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
                )
            })
            .await
            .unwrap();
            for (end, err) in [
                ("source", source_result.unwrap_err()),
                ("destination", dest_result.err().unwrap()),
            ] {
                let fault = fault_of(&err);
                assert_eq!(
                    fault.code,
                    session_error::Code::BuildMismatch,
                    "{end} refuses a peer of contract {other} (that end {older:?})"
                );
                assert!(
                    fault.message.contains(&format!("v{other}"))
                        && fault.message.contains(&format!("v{contract}")),
                    "{end} names both contracts: {}",
                    fault.message
                );
            }
            assert_eq!(
                std::fs::read_dir(&dst_root).unwrap().count(),
                0,
                "nothing is made at the destination on a refused handshake"
            );
        }
    }
}

/// TREE_FIDELITY D9, D10 (slice 4): what the source does not carry is sent,
/// counted and protecting since contract 40 — every name not carried
/// travels to the destination (`ManifestNotCarried`), and a mirror keeps
/// what stands at each. A peer of contract 39 would read none of them, and
/// as the destination of a mirror delete what they protect; a peer of a
/// contract after 40 (one that carries links) would send what this one
/// cannot read. At either end, both ways, it is refused at HELLO, naming
/// both versions, and nothing at the destination is touched — the
/// directory standing at a FIFO's name keeps what is in it, on a mirror of
/// either delete scope.
#[tokio::test]
async fn a_peer_that_does_not_keep_what_is_not_carried_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 40,
        "what is not carried protects its name since contract 40, not {contract}"
    );
    for other in [39, contract + 1] {
        for older in [TransferRole::Source, TransferRole::Destination] {
            for scope in [MirrorMode::FilteredSubset, MirrorMode::All] {
                let tmp = tempfile::tempdir().unwrap();
                let src_root = tmp.path().join("src");
                let dst_root = tmp.path().join("dst");
                write_tree(&src_root, &[("a.txt", b"source".to_vec(), 1_600_000_000)]);
                #[cfg(unix)]
                {
                    let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(
                        src_root.join("pipe").as_os_str(),
                    ))
                    .unwrap();
                    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
                }
                std::fs::create_dir_all(dst_root.join("pipe")).unwrap();
                std::fs::write(dst_root.join("pipe/kept"), b"kept").unwrap();
                let version_of = |end: TransferRole| if end == older { other } else { contract };
                let mut open = basic_open(TransferRole::Source);
                open.mirror_enabled = true;
                open.mirror_kind = scope as i32;
                let source_cfg = SourceSessionConfig {
                    instruments: Default::default(),
                    hello: HelloConfig {
                        build_id: HelloConfig::default().build_id,
                        contract_version: version_of(TransferRole::Source),
                    },
                    endpoint: SessionEndpoint::initiator(open),
                    plan_options: PlanOptions::default(),
                    data_plane_host: None,
                };
                let dest_cfg = DestinationSessionConfig {
                    hello: HelloConfig {
                        build_id: HelloConfig::default().build_id,
                        contract_version: version_of(TransferRole::Destination),
                    },
                    endpoint: SessionEndpoint::Responder,
                    data_plane_host: None,
                    receiver_capacity: None,
                    instruments: Default::default(),
                    local_apply: None,
                };
                let (a, b) = loopback_pair();
                let source = Arc::new(FsTransferSource::new(src_root.clone()));
                let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
                    tokio::join!(
                        run_source(source_cfg, a, source),
                        run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
                    )
                })
                .await
                .unwrap();
                for (end, err) in [
                    ("source", source_result.unwrap_err()),
                    ("destination", dest_result.err().unwrap()),
                ] {
                    let fault = fault_of(&err);
                    assert_eq!(
                        fault.code,
                        session_error::Code::BuildMismatch,
                        "{end} refuses a peer of contract {other} (that end {older:?})"
                    );
                    assert!(
                        fault.message.contains(&format!("v{other}"))
                            && fault.message.contains(&format!("v{contract}")),
                        "{end} names both contracts: {}",
                        fault.message
                    );
                }
                assert_eq!(
                    std::fs::read(dst_root.join("pipe/kept")).unwrap(),
                    b"kept",
                    "nothing at the destination is touched on a refused handshake"
                );
                assert!(!dst_root.join("a.txt").exists(), "nothing is copied");
            }
        }
    }
}

/// TRANSFER_RULINGS T1: what the default comparison means changed at
/// contract 35 — a destination of the source's size and another time,
/// newer too, is copied, and every second is stamped, those at and before
/// 1970 too. A peer of contract 34 compares by the old rule, and would keep
/// the newer file below and call it up to date. At either end it is
/// refused at HELLO, and nothing at the destination is touched.
#[tokio::test]
async fn a_peer_of_the_comparison_before_contract_35_is_refused() {
    // Read at run time: the number is what a peer is told at HELLO.
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 35,
        "a newer destination of the source's size is copied since contract 35, not {contract}"
    );
    for older in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        write_tree(&src_root, &[("a.txt", b"source".to_vec(), 1_600_000_000)]);
        write_tree(&dst_root, &[("a.txt", b"theirs".to_vec(), 1_600_000_100)]);
        let version_of = |end: TransferRole| if end == older { 34 } else { contract };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Source),
            },
            endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig {
                build_id: HelloConfig::default().build_id,
                contract_version: version_of(TransferRole::Destination),
            },
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (a, b) = loopback_pair();
        let source = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
            tokio::join!(
                run_source(source_cfg, a, source),
                run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
            )
        })
        .await
        .unwrap();
        for (end, err) in [
            ("source", source_result.unwrap_err()),
            ("destination", dest_result.err().unwrap()),
        ] {
            let fault = fault_of(&err);
            assert_eq!(
                fault.code,
                session_error::Code::BuildMismatch,
                "{end} refuses a peer of contract 34 (older end {older:?})"
            );
            assert!(
                fault.message.contains("v34"),
                "{end} names the older contract: {}",
                fault.message
            );
        }
        assert_eq!(
            std::fs::read(dst_root.join("a.txt")).unwrap(),
            b"theirs",
            "nothing is written on a refused handshake"
        );
        assert_eq!(
            blit_core::wire_metadata::unix_seconds(
                std::fs::metadata(dst_root.join("a.txt"))
                    .unwrap()
                    .modified()
                    .unwrap()
            ),
            1_600_000_100,
            "nor stamped"
        );
    }
}

#[tokio::test]
async fn mirror_enabled_without_scope_is_refused() {
    // otp-6b: a mirror-enabled open with no concrete scope (kind defaults to
    // UNSPECIFIED) is a contradiction — refuse it at OPEN with a protocol
    // violation, from the destination (the end that executes deletions).
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();

    let mut open = basic_open(TransferRole::Source);
    open.mirror_enabled = true; // no mirror_kind set → UNSPECIFIED
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(open),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root));
    let (source_result, dest_result) = tokio::join!(
        run_source(source_cfg, a, source),
        run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root)),
    );
    assert_eq!(
        fault_of(&source_result.unwrap_err()).code,
        session_error::Code::ProtocolViolation
    );
    assert!(dest_result.is_err());
}

/// Drive one mirror session (fixed direction src→dst) with the given
/// initiator role, mirror kind, and optional include filter, over
/// pre-populated trees. Returns the source summary and dest outcome.
async fn run_mirror_session(
    initiator_role: TransferRole,
    src_root: &Path,
    dst_root: &Path,
    mirror_kind: MirrorMode,
    include: Option<&str>,
) -> (
    eyre::Result<TransferSummary>,
    eyre::Result<DestinationOutcome>,
) {
    let mut open = basic_open(initiator_role);
    open.mirror_enabled = true;
    open.mirror_kind = mirror_kind as i32;
    if let Some(pat) = include {
        open.filter = Some(FilterSpec {
            include: vec![pat.to_string()],
            ..Default::default()
        });
    }
    run_session_with_open(open, src_root, dst_root, PlanOptions::default()).await
}

#[tokio::test]
async fn mirror_all_purges_extraneous_under_both_initiators() {
    // otp-6b: MirrorMode::All deletes every dest entry absent from the
    // source set — files and the now-empty dirs that held them — whichever
    // end initiates. The delete count includes the pruned directory.
    let src = vec![
        ("keep.txt", b"new".to_vec(), 1_600_000_001),
        ("sub/keep2.txt", b"new".to_vec(), 1_600_000_002),
    ];
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(&src_root, &src);
        write_tree(
            &dst_root,
            &[
                ("keep.txt", b"old".to_vec(), 1_500_000_000),
                ("sub/keep2.txt", b"old".to_vec(), 1_500_000_000),
                ("stale.txt", b"gone".to_vec(), 1_500_000_000),
                ("dead/old.bin", b"gone".to_vec(), 1_500_000_000),
            ],
        );

        let (sr, dr) =
            run_mirror_session(initiator_role, &src_root, &dst_root, MirrorMode::All, None).await;
        let summary =
            sr.unwrap_or_else(|e| panic!("source failed (init {initiator_role:?}): {e:#}"));
        let dest =
            dr.unwrap_or_else(|e| panic!("destination failed (init {initiator_role:?}): {e:#}"));

        assert_eq!(
            summary, dest.summary,
            "both ends agree (init {initiator_role:?})"
        );
        // stale.txt + dead/old.bin + the dead/ dir = 3.
        assert_eq!(
            summary.entries_deleted, 3,
            "extraneous file + nested file + pruned dir (init {initiator_role:?})"
        );
        assert!(!dst_root.join("stale.txt").exists());
        assert!(!dst_root.join("dead").exists());
        assert!(dst_root.join("keep.txt").exists());
        // After an All mirror the dest tree equals the source tree exactly.
        assert_trees_identical(&src_root, &dst_root);
    }
}

#[tokio::test]
async fn mirror_filtered_subset_preserves_out_of_scope() {
    // otp-6b: FilteredSubset deletes only extraneous entries WITHIN the
    // filter's scope. An out-of-scope dest file (not matching the include
    // filter) is left alone — the scope contract.
    let src = vec![("keep.txt", b"new".to_vec(), 1_600_000_001)];
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(&src_root, &src);
    write_tree(
        &dst_root,
        &[
            ("keep.txt", b"old".to_vec(), 1_500_000_000),
            ("stale.txt", b"gone".to_vec(), 1_500_000_000), // in scope, extraneous → deleted
            ("keep.log", b"safe".to_vec(), 1_500_000_000),  // out of scope → kept
        ],
    );

    let (sr, dr) = run_mirror_session(
        TransferRole::Source,
        &src_root,
        &dst_root,
        MirrorMode::FilteredSubset,
        Some("*.txt"),
    )
    .await;
    let summary = sr.expect("source session");
    let _ = dr.expect("destination session");

    assert_eq!(summary.entries_deleted, 1, "only the in-scope stale.txt");
    assert!(!dst_root.join("stale.txt").exists());
    assert!(
        dst_root.join("keep.log").exists(),
        "out-of-scope file must be preserved"
    );
    assert!(dst_root.join("keep.txt").exists());
}

#[tokio::test]
async fn mirror_all_purges_out_of_scope_even_when_filtered() {
    // otp-6b: MirrorMode::All ignores the filter for the deletion scope
    // (the filter only shapes the source set). An out-of-scope dest file
    // absent from the filtered source set IS deleted.
    let src = vec![("keep.txt", b"new".to_vec(), 1_600_000_001)];
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(&src_root, &src);
    write_tree(
        &dst_root,
        &[
            ("keep.txt", b"old".to_vec(), 1_500_000_000),
            ("stale.txt", b"gone".to_vec(), 1_500_000_000),
            ("keep.log", b"gone".to_vec(), 1_500_000_000), // out of scope but All → deleted
        ],
    );

    let (sr, dr) = run_mirror_session(
        TransferRole::Source,
        &src_root,
        &dst_root,
        MirrorMode::All,
        Some("*.txt"),
    )
    .await;
    let summary = sr.expect("source session");
    let _ = dr.expect("destination session");

    assert_eq!(
        summary.entries_deleted, 2,
        "stale.txt and out-of-scope keep.log"
    );
    assert!(!dst_root.join("stale.txt").exists());
    assert!(!dst_root.join("keep.log").exists());
    assert!(dst_root.join("keep.txt").exists());
}

// ---------------------------------------------------------------------------
// pfc-4: the destination's per-file failure report on the wire
// ---------------------------------------------------------------------------

/// The blocked file: a directory sitting exactly where the destination
/// file belongs. Portable, attributable to that one path, and the same
/// stand-in the sink-level containment tests use.
const BLOCKED_FILE: &str = "blocked.txt";

fn contained_failure_tree() -> Vec<FileSpec> {
    vec![
        ("landed-a.txt", b"alpha".to_vec(), 1_600_000_001),
        (BLOCKED_FILE, b"never lands".to_vec(), 1_600_000_002),
        ("sub/landed-b.txt", b"bravo".to_vec(), 1_600_000_003),
    ]
}

/// Drive one MIRROR session over trees where exactly one destination
/// file cannot be written, with the given initiator role and byte
/// carrier. Mirror so the same session also exercises the delete phase
/// running under a contained failure (Q1(a)); since pfc-5 containment
/// applies to non-mirror sessions too, and Q1(b) is the caller's
/// source-delete gate.
async fn run_contained_failure_session(
    initiator_role: TransferRole,
    in_stream: bool,
    source_progress: Option<RemoteTransferProgress>,
) -> (
    eyre::Result<TransferSummary>,
    eyre::Result<DestinationOutcome>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(&src_root, &contained_failure_tree());
    std::fs::create_dir_all(dst_root.join(BLOCKED_FILE)).unwrap();

    let open = SessionOpen {
        initiator_role: initiator_role as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: in_stream,
        mirror_enabled: true,
        mirror_kind: MirrorMode::All as i32,
        ..Default::default()
    };
    // Only the INITIATOR dials the data plane (contract §Transport); the
    // responder binds. In-stream sessions dial nothing at all.
    let dial_host = (!in_stream).then(|| "127.0.0.1".to_string());
    let (source_endpoint, dest_endpoint) = match initiator_role {
        TransferRole::Source => (SessionEndpoint::initiator(open), SessionEndpoint::Responder),
        TransferRole::Destination => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
        TransferRole::Unspecified => panic!("fixture must pick a role"),
    };
    let source_cfg = SourceSessionConfig {
        instruments: SourceInstruments {
            progress: source_progress,
            ..Default::default()
        },
        hello: HelloConfig::default(),
        endpoint: source_endpoint,
        plan_options: PlanOptions::default(),
        data_plane_host: match initiator_role {
            TransferRole::Source => dial_host.clone(),
            _ => None,
        },
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: dest_endpoint,
        data_plane_host: match initiator_role {
            TransferRole::Destination => dial_host,
            _ => None,
        },
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root.clone()));
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, a, source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        )
    })
    .await
    .expect("session run timed out");

    if source_result.is_ok() && dest_result.is_ok() {
        // The siblings still land: containment is per file, not per
        // payload (the blocked member shares a tar shard with them).
        assert_eq!(
            std::fs::read(dst_root.join("landed-a.txt")).unwrap(),
            b"alpha"
        );
        assert_eq!(
            std::fs::read(dst_root.join("sub/landed-b.txt")).unwrap(),
            b"bravo"
        );
    }
    (source_result, dest_result)
}

/// pfc-4 wire parity: the destination's failure report survives the
/// round trip to the INITIATOR under both role assignments and both
/// byte carriers. The initiator-SOURCE case is the load-bearing one —
/// that end learns of a destination failure ONLY through this summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contained_failures_reach_the_initiator_in_both_carriers_and_roles() {
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        for in_stream in [true, false] {
            let (sr, dr) = run_contained_failure_session(initiator_role, in_stream, None).await;
            let context = format!("initiator {initiator_role:?}, in_stream {in_stream}");
            let (summary, outcome) =
                expect_session_success(sr, dr, &format!("contained-failure mirror ({context})"));

            assert_eq!(
                summary, outcome.summary,
                "the failure report must cross the wire intact ({context})"
            );
            assert_eq!(
                summary.files_failed, 1,
                "exactly one file could not be written ({context})"
            );
            assert_eq!(
                summary.failures.len(),
                1,
                "the report names the failed file ({context})"
            );
            assert_eq!(
                summary.failures[0].relative_path, BLOCKED_FILE,
                "the report carries the manifest-relative wire path ({context})"
            );
            assert!(
                !summary.failures[0].reason.is_empty(),
                "a carried failure names its reason ({context})"
            );
            assert_eq!(
                summary.files_transferred, 2,
                "a failed file is never a transferred file ({context})"
            );
            assert_eq!(
                summary.in_stream_carrier_used, in_stream,
                "fixture must exercise the carrier it asked for ({context})"
            );
        }
    }
}

/// cr-pfc2-2 plus the pfc-2 landing note's byte-accounting item: an
/// initiator-SOURCE end completes a file when it finishes SENDING it and
/// reports that file's PLANNED size, neither of which is destination
/// confirmation. Once the summary arrives, BOTH of its final lanes must
/// agree with the destination — no completion and no byte for the file
/// the destination could not write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initiator_source_totals_reconcile_against_the_destination_summary() {
    for in_stream in [true, false] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (sr, dr) = run_contained_failure_session(
            TransferRole::Source,
            in_stream,
            Some(RemoteTransferProgress::new(tx)),
        )
        .await;
        let context = format!("in_stream {in_stream}");
        let (summary, _outcome) = expect_session_success(
            sr,
            dr,
            &format!("initiator-SOURCE contained-failure mirror ({context})"),
        );

        let mut totals = blit_core::remote::transfer::ProgressTotals::default();
        let mut completed = 0u64;
        let mut reported_bytes = 0u64;
        while let Ok(event) = rx.try_recv() {
            match &event {
                ProgressEvent::FileComplete { .. } => completed += 1,
                ProgressEvent::Payload { bytes, .. } => reported_bytes += bytes,
                _ => {}
            }
            totals.apply(&event);
        }
        assert_eq!(
            completed, 3,
            "the send lane still completes every file it sent ({context})"
        );
        // The fixture's blocked file is the largest of the three, so the
        // optimistic byte lane is strictly bigger than what landed —
        // without the reconciliation the two lanes cannot agree.
        assert!(
            reported_bytes > summary.bytes_transferred,
            "fixture must make the send lane's planned bytes exceed the \
             landed bytes ({context}): reported {reported_bytes}, landed {}",
            summary.bytes_transferred
        );
        assert_eq!(
            totals.files, summary.files_transferred,
            "the reconciled completed count must equal what landed ({context})"
        );
        assert_eq!(
            totals.bytes, summary.bytes_transferred,
            "the reconciled byte count must equal what landed ({context})"
        );
        assert_eq!(
            totals.files_failed, summary.files_failed,
            "the retraction is recorded as the failure count ({context})"
        );
    }
}

#[tokio::test]
async fn mirror_over_an_incomplete_scan_deletes_nothing() {
    // otp-6b: mirroring on an incomplete source scan could delete files the
    // source still has (they were merely unreadable mid-scan). The
    // destination deletes nothing after ManifestComplete{scan_complete=false}.
    // unreadable-dir-exit-0 (D-2026-07-09-1): and completes, the entry the
    // source could not read one failure of the run — it refused the whole
    // session here, before any transfer. Scripted source peer so we
    // control the flag.
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(
        &dst_root,
        &[("victim.txt", b"keep".to_vec(), 1_500_000_000)],
    );

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root.clone()),
    ));

    let mut open = basic_open(TransferRole::Source);
    open.mirror_enabled = true;
    open.mirror_kind = MirrorMode::All as i32;
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(open)))).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    // An empty manifest — every destination file would be extraneous —
    // and the scan INCOMPLETE, the directory it could not read named.
    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: false,
        scan_failures: vec![blit_core::generated::FileFailure {
            relative_path: "locked".into(),
            reason: "source: cannot read this directory".into(),
            ..Default::default()
        }],
        ..Default::default()
    })))
    .await
    .unwrap();
    assert!(matches!(
        recv_or_panic(&mut peer).await,
        Frame::NeedComplete(_)
    ));
    peer.send(wire(Frame::SourceDone(SourceDone {})))
        .await
        .unwrap();
    let summary = match recv_or_panic(&mut peer).await {
        Frame::Summary(summary) => *summary,
        other => panic!("expected the summary, got {other:?}"),
    };
    assert_eq!(summary.entries_deleted, 0);
    assert_eq!(summary.files_failed, 1);
    assert_eq!(summary.failed_paths, ["locked"]);
    tokio::time::timeout(SUITE_TIMEOUT, dest)
        .await
        .expect("the destination ends")
        .unwrap()
        .expect("a mirror over an incomplete scan completes");
    assert!(
        dst_root.join("victim.txt").exists(),
        "nothing may be deleted after an incomplete scan"
    );
}

#[tokio::test]
async fn cancel_frame_during_mirror_purge_aborts_the_deletions() {
    // review otp-10b-2 F1: a peer fault (CancelJob on the serving
    // source) arriving while the DESTINATION runs its mirror delete
    // pass must abort the pass and surface the fault — not sit unread
    // on the control lane while deletions run to completion behind a
    // cancelled session. Scripted source peer: an EMPTY manifest makes
    // every destination file extraneous, and the CANCELLED frame is
    // queued right behind SourceDone — the purge race reads it (biased
    // frame-first) and flips the abort flag before the pass's next
    // filesystem op.
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();
    for i in 0..2000 {
        let path = dst_root.join(format!("victim_{i:04}.txt"));
        std::fs::write(&path, b"extraneous").unwrap();
    }

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root.clone()),
    ));

    let mut open = basic_open(TransferRole::Source);
    open.mirror_enabled = true;
    open.mirror_kind = MirrorMode::All as i32;
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(open)))).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    // Empty complete scan → empty need list → the purge would delete
    // all 2000 files. Queue the cancel right behind SourceDone.
    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: true,
        ..Default::default()
    })))
    .await
    .unwrap();
    assert!(matches!(
        recv_or_panic(&mut peer).await,
        Frame::NeedComplete(_)
    ));
    peer.send(wire(Frame::SourceDone(SourceDone {})))
        .await
        .unwrap();
    peer.send(wire(Frame::Error(SessionError {
        code: session_error::Code::Cancelled as i32,
        message: "job cancelled by operator".into(),
        ..Default::default()
    })))
    .await
    .unwrap();

    let dest_err = tokio::time::timeout(SUITE_TIMEOUT, dest)
        .await
        .expect("destination must not hang mid-purge")
        .unwrap()
        .expect_err("a cancelled session must not report success");
    assert_eq!(
        fault_of(&dest_err).code,
        session_error::Code::Cancelled,
        "the peer's CANCELLED must own the outcome, got: {dest_err:#}"
    );
    let survivors = std::fs::read_dir(&dst_root).unwrap().count();
    assert!(
        survivors > 0,
        "the purge must abort instead of deleting all 2000 entries \
         behind a cancelled session"
    );
}

#[tokio::test]
async fn cancel_mid_file_record_surfaces_the_peers_fault() {
    // otp-5b-3 (re-scoped, direction-agnostic): cancel while file DATA
    // is in flight. The scripted source opens a 3 MiB record, delivers
    // one partial FileData frame, then sends CANCELLED mid-record —
    // bytes still owed. The destination must surface the peer's fault
    // (code CANCELLED, message preserved), NOT a ProtocolViolation
    // about frame position, and must not finalize the partial file.
    // Direction-invariance (D-2026-07-05-1) makes this one scripted
    // shape stand for both user-facing directions: the in-stream
    // record receive is the same code under either initiator.
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root.clone()),
    ));

    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(basic_open(
        TransferRole::Source,
    )))))
    .await
    .unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    let size = 3 * 1024 * 1024 + 17;
    let header = FileHeader {
        relative_path: "big.bin".into(),
        size: size as u64,
        mtime_seconds: 1_600_000_000,
        permissions: 0o644,
        checksum: vec![],
        windows_metadata: None,
        raw_relative_path: None,
        kind: Default::default(),
        link: None,
    };
    peer.send(wire(Frame::ManifestEntry(header.clone())))
        .await
        .unwrap();
    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: true,
        ..Default::default()
    })))
    .await
    .unwrap();

    // Missing at the destination → must be granted.
    let mut granted = false;
    loop {
        match recv_or_panic(&mut peer).await {
            Frame::NeedBatch(batch) => {
                granted |= batch.entries.iter().any(|e| e.relative_path == "big.bin");
            }
            Frame::NeedComplete(_) => break,
            other => panic!("expected need choreography, got {other:?}"),
        }
    }
    assert!(granted, "'big.bin' must be on the need list");

    // Open the record, land ONE partial frame, cancel mid-record.
    peer.send(wire(Frame::FileBegin(header))).await.unwrap();
    peer.send(wire(Frame::FileData(FileData {
        content: make_patterned(64 * 1024),
    })))
    .await
    .unwrap();
    peer.send(wire(Frame::Error(SessionError {
        code: session_error::Code::Cancelled as i32,
        message: "job cancelled by operator".into(),
        ..Default::default()
    })))
    .await
    .unwrap();

    let dest_err = tokio::time::timeout(SUITE_TIMEOUT, dest)
        .await
        .expect("destination must not hang on a cancelled record")
        .unwrap()
        .expect_err("a session cancelled mid-record must not report success");
    let fault = fault_of(&dest_err);
    assert_eq!(
        fault.code,
        session_error::Code::Cancelled,
        "the peer's CANCELLED must own the outcome — not a violation \
         about frame position; got: {dest_err:#}"
    );
    assert!(
        fault.message.contains("cancelled by operator"),
        "the peer's message must survive the wire, got: {}",
        fault.message
    );
    // The 64 KiB partial must not be finalized as 'big.bin'.
    let final_path = dst_root.join("big.bin");
    if let Ok(meta) = std::fs::metadata(&final_path) {
        assert!(
            meta.len() < size as u64,
            "a cancelled record must never finalize at full size"
        );
    }
}

#[tokio::test]
async fn incomplete_scan_refused_when_completeness_required() {
    // review otp-9b F1 (R49-F2 on the session): an initiator that
    // declared require_complete_scan (`blit move` — the source is
    // deleted after success) must NOT get a success out of an
    // incomplete source scan; files the scan could not read would be
    // silently lost with the source. The destination refuses at
    // ManifestComplete{scan_complete=false} with SCAN_INCOMPLETE.
    // Scripted source peer so we control the flag.
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root.clone()),
    ));

    let mut open = basic_open(TransferRole::Source);
    open.require_complete_scan = true;
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(open)))).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    peer.send(wire(Frame::ManifestEntry(FileHeader {
        relative_path: "present.txt".into(),
        size: 1,
        mtime_seconds: 1_600_000_000,
        permissions: 0o644,
        checksum: vec![],
        windows_metadata: None,
        raw_relative_path: None,
        kind: Default::default(),
        link: None,
    })))
    .await
    .unwrap();
    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: false,
        ..Default::default()
    })))
    .await
    .unwrap();

    // Bounded wait: an implementation that fails to refuse proceeds to
    // the payload phase and would otherwise hang this scripted peer.
    let refusal = tokio::time::timeout(SUITE_TIMEOUT, async {
        loop {
            match recv_or_panic(&mut peer).await {
                Frame::Error(e) => break e,
                Frame::NeedBatch(_) | Frame::NeedComplete(_) => continue,
                other => panic!("expected SessionError, got {other:?}"),
            }
        }
    })
    .await
    .expect("destination must refuse the incomplete scan, not proceed");
    assert_eq!(refusal.code, session_error::Code::ScanIncomplete as i32);
    let dest_err = dest.await.unwrap().unwrap_err();
    assert_eq!(
        fault_of(&dest_err).code,
        session_error::Code::ScanIncomplete
    );
}

/// TREE_FIDELITY D2, D5 (slice 3): the directories a source carries are
/// made only once its whole manifest is in and its scan has passed — a
/// session refused at `ManifestComplete` (a move's incomplete scan) has
/// made none; one that passes has made each. And an entry of a kind this
/// contract does not carry, or a directory's entry that carries a file's
/// Windows metadata, is the peer's breach of it.
#[tokio::test]
async fn directories_are_made_once_the_manifest_passes_and_a_refused_session_made_none() {
    for scan_complete in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dst_root).unwrap();
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (mut peer, dest_transport) = loopback_pair();
        let dest = tokio::spawn(run_destination(
            dest_cfg,
            dest_transport,
            DestinationTarget::Fixed(dst_root.clone()),
        ));
        let mut open = basic_open(TransferRole::Source);
        open.require_complete_scan = true;
        peer.send(hello_frame()).await.unwrap();
        assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
        peer.send(wire(Frame::Open(Box::new(open)))).await.unwrap();
        assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));
        // More than one chunk of the diff, so that some are diffed while the
        // manifest is still coming.
        let mut names: Vec<String> = (0..200).map(|at| format!("many/d{at:03}")).collect();
        names.extend(["many", "made/later", "made", ""].map(String::from));
        for name in names {
            peer.send(wire(Frame::ManifestEntry(
                blit_core::entry_kind::directory_header(name, None),
            )))
            .await
            .unwrap();
        }
        // Nothing made while the manifest is still coming.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !dst_root.join("made").exists(),
            "made before the manifest ended"
        );
        peer.send(wire(Frame::ManifestComplete(ManifestComplete {
            scan_complete,
            ..Default::default()
        })))
        .await
        .unwrap();
        if scan_complete {
            loop {
                match recv_or_panic(&mut peer).await {
                    Frame::NeedComplete(_) => break,
                    Frame::NeedBatch(batch) => panic!("a directory is never asked for: {batch:?}"),
                    _ => continue,
                }
            }
            assert!(
                dst_root.join("made/later").is_dir(),
                "made once the scan passed"
            );
            assert!(dst_root.join("many/d199").is_dir());
            peer.send(wire(Frame::SourceDone(Default::default())))
                .await
                .unwrap();
            let summary = loop {
                match recv_or_panic(&mut peer).await {
                    Frame::Summary(summary) => break *summary,
                    _ => continue,
                }
            };
            assert_eq!(summary.directories_made, 203, "{summary:?}");
            assert_eq!(summary.files_failed, 0, "{summary:?}");
            assert!(
                !summary.source_empty,
                "two directories below the root: {summary:?}"
            );
            let _ = dest.await;
        } else {
            let refusal = tokio::time::timeout(SUITE_TIMEOUT, async {
                loop {
                    match recv_or_panic(&mut peer).await {
                        Frame::Error(e) => break e,
                        _ => continue,
                    }
                }
            })
            .await
            .expect("refused");
            assert_eq!(refusal.code, session_error::Code::ScanIncomplete as i32);
            let _ = dest.await;
            assert_eq!(
                std::fs::read_dir(&dst_root).unwrap().count(),
                0,
                "a session refused for its scan has made nothing"
            );
        }
    }

    // A kind this contract does not have, and a directory's entry that
    // carries a file's Windows metadata: each the peer's breach, refused
    // where it arrives — before anything of the manifest is made, and with
    // the rest of it sent. TREE_FIDELITY D1 (slice 5): 2 is a link since
    // contract 41, so the kind no contract has is 3; and a link's entry
    // that holds no target, one of a family no contract has, one that
    // carries a file's metadata, one whose target holds a NUL, and a file's
    // entry that carries a link's target, are each a breach of their own.
    let a_link = |target: &[u8]| {
        blit_core::link::header(
            "a-link".into(),
            None,
            target.to_vec(),
            blit_core::generated::LinkPointsTo::NotKnown,
        )
    };
    let mut no_target = a_link(b"x");
    no_target.link = None;
    let mut unknown_family = a_link(b"x");
    unknown_family.link.as_mut().unwrap().family =
        blit_core::generated::LinkFamily::Unspecified as i32;
    let mut a_file_with_a_target = a_link(b"x");
    a_file_with_a_target.kind = blit_core::generated::ManifestEntryKind::File as i32;
    let breaches = [
        (
            "a kind this contract does not have",
            FileHeader {
                relative_path: "a-kind".into(),
                kind: 3,
                ..Default::default()
            },
        ),
        (
            "a directory with a file's Windows metadata",
            FileHeader {
                windows_metadata: Some(blit_core::generated::WindowsFileMetadata::default()),
                ..blit_core::entry_kind::directory_header("attributed".into(), None)
            },
        ),
        ("a link that holds no target", no_target),
        ("a link of a family no contract has", unknown_family),
        (
            "a link that carries a file's size",
            FileHeader {
                size: 5,
                ..a_link(b"x")
            },
        ),
        ("a link whose target holds a NUL", a_link(b"a\0b")),
        ("a file that carries a link's target", a_file_with_a_target),
    ];
    for (breach, header) in breaches {
        let tmp = tempfile::tempdir().unwrap();
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dst_root).unwrap();
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (mut peer, dest_transport) = loopback_pair();
        let dest = tokio::spawn(run_destination(
            dest_cfg,
            dest_transport,
            DestinationTarget::Fixed(dst_root.clone()),
        ));
        peer.send(hello_frame()).await.unwrap();
        assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
        peer.send(wire(Frame::Open(Box::new(basic_open(
            TransferRole::Source,
        )))))
        .await
        .unwrap();
        assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));
        peer.send(wire(Frame::ManifestEntry(
            blit_core::entry_kind::directory_header("before".into(), None),
        )))
        .await
        .unwrap();
        peer.send(wire(Frame::ManifestEntry(header))).await.unwrap();
        // The rest of a manifest, as a peer that went on would send it: what
        // the destination is still reading, once it has refused, goes
        // nowhere.
        for frame in [
            Frame::ManifestEntry(blit_core::entry_kind::directory_header(String::new(), None)),
            Frame::ManifestComplete(ManifestComplete {
                scan_complete: true,
                ..Default::default()
            }),
            Frame::SourceDone(Default::default()),
        ] {
            let _ = peer.send(wire(frame)).await;
        }
        let dest_err = tokio::time::timeout(SUITE_TIMEOUT, dest)
            .await
            .expect("the destination refuses the entry, and does not go on")
            .unwrap()
            .unwrap_err();
        assert_eq!(
            fault_of(&dest_err).code,
            session_error::Code::ProtocolViolation,
            "{breach}: {dest_err:#}"
        );
        assert_eq!(
            std::fs::read_dir(&dst_root).unwrap().count(),
            0,
            "{breach}: nothing of the manifest is made"
        );
    }
}

/// TREE_FIDELITY D1 (slice 3): a directory has no payload — a need for one
/// is a need for no entry the source sent, and the source refuses it.
#[tokio::test]
async fn a_need_for_a_directory_faults_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    std::fs::create_dir_all(src_root.join("d")).unwrap();
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let (source_transport, mut peer) = loopback_pair();
    let source = tokio::spawn(run_source(
        source_cfg,
        source_transport,
        Arc::new(FsTransferSource::new(src_root)),
    ));
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
    peer.send(wire(Frame::Accept(Default::default())))
        .await
        .unwrap();
    let directory = loop {
        match recv_or_panic(&mut peer).await {
            Frame::ManifestEntry(header) => break header,
            _ => continue,
        }
    };
    assert!(blit_core::entry_kind::is_directory(&directory));
    peer.send(wire(Frame::NeedBatch(NeedBatch {
        entries: vec![NeedEntry {
            relative_path: directory.relative_path.clone(),
            resume: false,
            raw_relative_path: None,
        }],
    })))
    .await
    .unwrap();
    let err = tokio::time::timeout(SUITE_TIMEOUT, source)
        .await
        .expect("the source refuses the need, and does not go on")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        fault_of(&err).code,
        session_error::Code::ProtocolViolation,
        "{err:#}"
    );
}

/// TREE_FIDELITY D1 (slice 5): a link has no payload — a need for one is a
/// need for no entry the source sent, and the source refuses it.
#[cfg(unix)]
#[tokio::test]
async fn a_need_for_a_link_faults_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    std::fs::create_dir_all(&src_root).unwrap();
    std::os::unix::fs::symlink("anywhere", src_root.join("l")).unwrap();
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let (source_transport, mut peer) = loopback_pair();
    let source = tokio::spawn(run_source(
        source_cfg,
        source_transport,
        Arc::new(FsTransferSource::new(src_root)),
    ));
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
    peer.send(wire(Frame::Accept(Default::default())))
        .await
        .unwrap();
    let link = loop {
        match recv_or_panic(&mut peer).await {
            Frame::ManifestEntry(header) if blit_core::entry_kind::is_link(&header) => {
                break header
            }
            _ => continue,
        }
    };
    assert_eq!(
        blit_core::link::target_of(&link).map(|link| link.target.clone()),
        Some(b"anywhere".to_vec()),
        "the link's entry holds its target, as bytes"
    );
    peer.send(wire(Frame::NeedBatch(NeedBatch {
        entries: vec![NeedEntry {
            relative_path: link.relative_path.clone(),
            resume: false,
            raw_relative_path: None,
        }],
    })))
    .await
    .unwrap();
    let err = tokio::time::timeout(SUITE_TIMEOUT, source)
        .await
        .expect("the source refuses the need, and does not go on")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        fault_of(&err).code,
        session_error::Code::ProtocolViolation,
        "{err:#}"
    );
}

/// TREE_FIDELITY D1 (slice 5), AC-8: links are carried as links since
/// contract 41. A peer of contract 40 — one that carries directories and
/// counts links as not carried — would refuse a link's entry as of a kind it
/// does not carry, or, as the source, send a link as what is not carried;
/// a peer of a contract after 41 would send what this one cannot read. At
/// either end, both ways, it is refused at HELLO, naming both versions, and
/// nothing at the destination is touched: the directory standing at the
/// link's name keeps what is in it, on a mirror of either delete scope.
#[cfg(unix)]
#[tokio::test]
async fn a_peer_that_does_not_carry_links_as_this_one_does_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 41,
        "links are carried as links since contract 41, not {contract}"
    );
    for other in [40, contract + 1] {
        for older in [TransferRole::Source, TransferRole::Destination] {
            for scope in [MirrorMode::FilteredSubset, MirrorMode::All] {
                let tmp = tempfile::tempdir().unwrap();
                let src_root = tmp.path().join("src");
                let dst_root = tmp.path().join("dst");
                write_tree(&src_root, &[("a.txt", b"source".to_vec(), 1_600_000_000)]);
                std::os::unix::fs::symlink("a.txt", src_root.join("latest")).unwrap();
                std::fs::create_dir_all(dst_root.join("latest")).unwrap();
                std::fs::write(dst_root.join("latest/kept"), b"kept").unwrap();
                let version_of = |end: TransferRole| if end == older { other } else { contract };
                let mut open = basic_open(TransferRole::Source);
                open.mirror_enabled = true;
                open.mirror_kind = scope as i32;
                let source_cfg = SourceSessionConfig {
                    instruments: Default::default(),
                    hello: HelloConfig {
                        build_id: HelloConfig::default().build_id,
                        contract_version: version_of(TransferRole::Source),
                    },
                    endpoint: SessionEndpoint::initiator(open),
                    plan_options: PlanOptions::default(),
                    data_plane_host: None,
                };
                let dest_cfg = DestinationSessionConfig {
                    hello: HelloConfig {
                        build_id: HelloConfig::default().build_id,
                        contract_version: version_of(TransferRole::Destination),
                    },
                    endpoint: SessionEndpoint::Responder,
                    data_plane_host: None,
                    receiver_capacity: None,
                    instruments: Default::default(),
                    local_apply: None,
                };
                let (a, b) = loopback_pair();
                let source = Arc::new(FsTransferSource::new(src_root.clone()));
                let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
                    tokio::join!(
                        run_source(source_cfg, a, source),
                        run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
                    )
                })
                .await
                .unwrap();
                for (end, err) in [
                    ("source", source_result.unwrap_err()),
                    ("destination", dest_result.err().unwrap()),
                ] {
                    let fault = fault_of(&err);
                    assert_eq!(
                        fault.code,
                        session_error::Code::BuildMismatch,
                        "{end} refuses a peer of contract {other} (that end {older:?})"
                    );
                    assert!(
                        fault.message.contains(&format!("v{other}"))
                            && fault.message.contains(&format!("v{contract}")),
                        "{end} names both contracts: {}",
                        fault.message
                    );
                }
                assert_eq!(
                    std::fs::read(dst_root.join("latest/kept")).unwrap(),
                    b"kept",
                    "nothing at the destination is touched on a refused handshake"
                );
                assert!(!dst_root.join("a.txt").exists(), "nothing is copied");
            }
        }
    }
}

/// TREE_FIDELITY D3 (`tf-5e`), AC-8: since contract 42 a source typed as a
/// link with nothing after it is the link itself — the session's one entry,
/// made AS the destination's root. A peer of contract 41 follows that link
/// (and, as a destination, takes the root's link for a directory to hold
/// it); one of a contract after 42 sends what this one cannot read. At
/// either end, both ways, it is refused at HELLO, naming both versions, and
/// nothing at the destination is touched: the file standing at the link's
/// name keeps its bytes.
#[cfg(unix)]
#[tokio::test]
async fn a_peer_that_follows_a_link_typed_as_itself_is_refused() {
    let contract = std::hint::black_box(CONTRACT_VERSION);
    assert!(
        contract >= 42,
        "a link typed as the source is the link itself since contract 42, not {contract}"
    );
    for other in [41, contract + 1] {
        for older in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().unwrap();
            let src_dir = tmp.path().join("src");
            let dst_root = tmp.path().join("dst/latest");
            write_tree(&src_dir, &[("a.txt", b"source".to_vec(), 1_600_000_000)]);
            std::os::unix::fs::symlink("a.txt", src_dir.join("latest")).unwrap();
            std::fs::create_dir_all(tmp.path().join("dst")).unwrap();
            std::fs::write(&dst_root, b"standing").unwrap();
            let version_of = |end: TransferRole| if end == older { other } else { contract };
            let source_cfg = SourceSessionConfig {
                instruments: Default::default(),
                hello: HelloConfig {
                    build_id: HelloConfig::default().build_id,
                    contract_version: version_of(TransferRole::Source),
                },
                endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
                plan_options: PlanOptions::default(),
                data_plane_host: None,
            };
            let dest_cfg = DestinationSessionConfig {
                hello: HelloConfig {
                    build_id: HelloConfig::default().build_id,
                    contract_version: version_of(TransferRole::Destination),
                },
                endpoint: SessionEndpoint::Responder,
                data_plane_host: None,
                receiver_capacity: None,
                instruments: Default::default(),
                local_apply: None,
            };
            let (a, b) = loopback_pair();
            let source = Arc::new(FsTransferSource::of_operand(src_dir.join("latest")));
            let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
                tokio::join!(
                    run_source(source_cfg, a, source),
                    run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
                )
            })
            .await
            .unwrap();
            for (end, err) in [
                ("source", source_result.unwrap_err()),
                ("destination", dest_result.err().unwrap()),
            ] {
                let fault = fault_of(&err);
                assert_eq!(
                    fault.code,
                    session_error::Code::BuildMismatch,
                    "{end} refuses a peer of contract {other} (that end {older:?})"
                );
                assert!(
                    fault.message.contains(&format!("v{other}"))
                        && fault.message.contains(&format!("v{contract}")),
                    "{end} names both contracts: {}",
                    fault.message
                );
            }
            let standing = std::fs::symlink_metadata(&dst_root).unwrap();
            assert!(
                standing.is_file() && std::fs::read(&dst_root).unwrap() == b"standing",
                "nothing at the destination is touched on a refused handshake"
            );
        }
    }
}

#[tokio::test]
async fn source_filter_limits_manifest_under_both_initiators() {
    // otp-6a: an include filter on the open restricts the source scan to
    // matching files; non-matching files are neither manifested nor
    // transferred, whichever end initiates. `*.txt` matches by basename,
    // so the nested keep2.txt is included and the .log / .bin are not.
    let src = vec![
        ("keep.txt", b"a".to_vec(), 1_600_000_001),
        ("drop.log", b"b".to_vec(), 1_600_000_002),
        ("dir/keep2.txt", b"c".to_vec(), 1_600_000_003),
        ("dir/skip.bin", b"d".to_vec(), 1_600_000_004),
    ];
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(&src_root, &src);

        let mut open = basic_open(initiator_role);
        open.filter = Some(FilterSpec {
            include: vec!["*.txt".to_string()],
            ..Default::default()
        });
        let (source_result, dest_result) =
            run_session_with_open(open, &src_root, &dst_root, PlanOptions::default()).await;
        let summary = source_result
            .unwrap_or_else(|e| panic!("source failed under initiator {initiator_role:?}: {e:#}"));
        let dest = dest_result.unwrap_or_else(|e| {
            panic!("destination failed under initiator {initiator_role:?}: {e:#}")
        });

        assert_eq!(
            summary, dest.summary,
            "both ends agree (init {initiator_role:?})"
        );
        assert_eq!(
            summary.files_transferred, 2,
            "only the two .txt files (init {initiator_role:?})"
        );
        let mut needed = dest.needed_paths.clone();
        needed.sort();
        assert_eq!(
            needed,
            vec!["dir/keep2.txt".to_string(), "keep.txt".to_string()],
            "need list is the filtered set (init {initiator_role:?})"
        );
        assert!(dst_root.join("keep.txt").exists());
        assert!(dst_root.join("dir/keep2.txt").exists());
        assert!(
            !dst_root.join("drop.log").exists(),
            "filtered-out file must not transfer (init {initiator_role:?})"
        );
        assert!(!dst_root.join("dir/skip.bin").exists());
    }
}

/// A source that delegates everything to an inner `FsTransferSource` but
/// deliberately IGNORES the `scan` filter argument (calls `inner.scan(None)`)
/// — the `TransferSource` contract permits that, and the since-deleted relay
/// source (`RemoteTransferSource`, removed at otp-10c-1) really did it. Used
/// to prove the session applies filters via the universal `FilteredSource`
/// chokepoint, not via the per-impl `scan(filter)` arg (review otp-6a F1). If
/// the session ever reverts to threading the filter through `scan`, this
/// source drops it and every file transfers.
struct FilterIgnoringSource {
    inner: FsTransferSource,
}

#[async_trait::async_trait]
impl TransferSource for FilterIgnoringSource {
    fn scan(
        &self,
        _filter: Option<blit_core::fs_enum::FileFilter>,
        unreadable: Arc<std::sync::Mutex<Vec<blit_core::remote::transfer::source::Unreadable>>>,
    ) -> (tokio::sync::mpsc::Receiver<FileHeader>, SourceScan) {
        // The filter arg is discarded on purpose (models a source impl
        // that ignores it, as the deleted relay source did).
        self.inner.scan(None, unreadable)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> eyre::Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }
}

#[tokio::test]
async fn session_filters_via_chokepoint_not_scan_arg() {
    // otp-6a F1 (review): filtering must not depend on the inner source
    // honoring the scan(filter) argument — the contract lets an impl
    // ignore it (the deleted relay source did). Drive a push session
    // whose source ignores the scan arg; the filter must still apply
    // because the session wraps it in FilteredSource.
    let src = vec![
        ("keep.txt", b"a".to_vec(), 1_600_000_001),
        ("drop.log", b"b".to_vec(), 1_600_000_002),
    ];
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&src_root).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_tree(&src_root, &src);

    let mut open = basic_open(TransferRole::Source);
    open.filter = Some(FilterSpec {
        include: vec!["*.txt".to_string()],
        ..Default::default()
    });
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(open),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (a, b) = loopback_pair();
    let source = Arc::new(FilterIgnoringSource {
        inner: FsTransferSource::new(src_root.clone()),
    });
    let (source_result, dest_result) = tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, a, source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        )
    })
    .await
    .expect("session run timed out");

    let summary = source_result.expect("source session");
    let _ = dest_result.expect("destination session");
    assert_eq!(
        summary.files_transferred, 1,
        "filter must apply via the FilteredSource chokepoint even when the \
         inner source ignores the scan arg"
    );
    assert!(dst_root.join("keep.txt").exists());
    assert!(!dst_root.join("drop.log").exists());
}

// ---------------------------------------------------------------------------
// Protocol-violation fail-fast (scripted peer)
// ---------------------------------------------------------------------------

fn wire(frame: Frame) -> TransferFrame {
    TransferFrame { frame: Some(frame) }
}

async fn recv_or_panic(t: &mut FrameTransport) -> Frame {
    t.recv()
        .await
        .unwrap()
        .expect("peer closed unexpectedly")
        .frame
        .expect("empty frame")
}

fn hello_frame() -> TransferFrame {
    let hello = HelloConfig::default();
    wire(Frame::Hello(SessionHello {
        build_id: hello.build_id,
        contract_version: hello.contract_version,
    }))
}

#[tokio::test]
async fn in_stream_payload_before_manifest_complete_is_protocol_violation() {
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root),
    ));

    // Scripted in-stream source peer: valid handshake, then a payload record
    // while its manifest is still open. TCP payload uses a separate lane and
    // may overlap after NeedBatch; this control-lane record may not.
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(basic_open(
        TransferRole::Source,
    )))))
    .await
    .unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    let header = FileHeader {
        relative_path: "early.bin".into(),
        size: 4,
        mtime_seconds: 1_600_000_000,
        permissions: 0o644,
        checksum: vec![],
        windows_metadata: None,
        raw_relative_path: None,
        kind: Default::default(),
        link: None,
    };
    peer.send(wire(Frame::ManifestEntry(header.clone())))
        .await
        .unwrap();
    peer.send(wire(Frame::FileBegin(header))).await.unwrap();

    // The destination must answer with a SessionError frame naming
    // the violation...
    let refusal = loop {
        match recv_or_panic(&mut peer).await {
            Frame::Error(e) => break e,
            // need batches may legitimately arrive first
            Frame::NeedBatch(_) | Frame::NeedComplete(_) => continue,
            other => panic!("expected SessionError, got {other:?}"),
        }
    };
    assert_eq!(refusal.code, session_error::Code::ProtocolViolation as i32);

    // ...and its driver must fail with the same fault.
    let dest_err = dest.await.unwrap().unwrap_err();
    assert_eq!(
        fault_of(&dest_err).code,
        session_error::Code::ProtocolViolation
    );
    assert!(
        collect_tree(tmp.path()).is_empty(),
        "no bytes may land from a violating record"
    );
}

/// cr-ecm42-6: a source whose manifest is in an order of the test's own:
/// the header whose own name is `first` before every other, and the one
/// whose own name is `held` last, held back until the test releases it.
#[cfg(unix)]
struct ScriptedManifestSource {
    inner: FsTransferSource,
    first: Vec<u8>,
    held: Vec<u8>,
    release: Arc<tokio::sync::Semaphore>,
}

#[cfg(unix)]
fn own_name(header: &FileHeader) -> Vec<u8> {
    header
        .raw_relative_path
        .clone()
        .unwrap_or_else(|| header.relative_path.clone().into_bytes())
}

#[cfg(unix)]
#[async_trait::async_trait]
impl TransferSource for ScriptedManifestSource {
    fn scan(
        &self,
        filter: Option<blit_core::fs_enum::FileFilter>,
        unreadable_paths: Arc<
            std::sync::Mutex<Vec<blit_core::remote::transfer::source::Unreadable>>,
        >,
    ) -> (tokio::sync::mpsc::Receiver<FileHeader>, SourceScan) {
        let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let (first, held) = (self.first.clone(), self.held.clone());
        let release = Arc::clone(&self.release);
        let forwarder = tokio::spawn(async move {
            let mut headers = Vec::new();
            while let Some(header) = inner_rx.recv().await {
                headers.push(header);
            }
            headers.sort_by_key(|header| {
                let name = own_name(header);
                (name != first, name == held)
            });
            let last = headers.pop();
            for header in headers {
                if tx.send(header).await.is_err() {
                    return;
                }
            }
            if let Some(last) = last {
                release
                    .acquire()
                    .await
                    .expect("the held header's gate stays open")
                    .forget();
                let _ = tx.send(last).await;
            }
        });
        scan.add_auxiliary(forwarder);
        (rx, scan)
    }

    async fn prepare_payload(&self, payload: TransferPayload) -> eyre::Result<PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }
}

/// cr-ecm41-3, manifest-key-display-text: a sender resolves each need to
/// the header the destination asks for, by its exact name. A scripted
/// destination asks for the first of a spelling — `dup` + U+FFFD — before
/// its sibling, `dup` + byte `FF`, is listed, then for the sibling, and for a
/// name only its bytes spell: each need is counted at the size of the very
/// file it names (the three are of three sizes). cr-ecm42-6: the order is the test's own (`ScriptedManifestSource`)
/// — the text spelling first, its sibling held back until the first is
/// asked for — whatever order the files were made or are listed in; made in
/// both orders here. Left to the filesystem's listing, the guard failed
/// before it checked anything where both siblings came bytes-first.
#[cfg(unix)]
#[tokio::test]
async fn a_sender_names_a_file_by_the_header_asked_for() {
    use blit_core::remote::transfer::progress::audit_lane;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    let raw_of = |n: &str| OsString::from_vec(n.bytes().chain([0xff]).collect());
    for bytes_first in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        std::fs::create_dir_all(&src_root).unwrap();
        if std::fs::write(src_root.join(raw_of("probe")), b"probe").is_err() {
            eprintln!("this filesystem refuses a name that is not text");
            return;
        }
        std::fs::remove_file(src_root.join(raw_of("probe"))).unwrap();
        let by_text = || std::fs::write(src_root.join("dup\u{fffd}"), b"by its text").unwrap();
        let by_bytes = || std::fs::write(src_root.join(raw_of("dup")), b"by its bytes").unwrap();
        if bytes_first {
            by_bytes();
            by_text();
        } else {
            by_text();
            by_bytes();
        }
        std::fs::write(src_root.join(raw_of("solo")), b"only by its bytes").unwrap();
        std::fs::write(src_root.join("plain.txt"), b"plain").unwrap();

        let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
        let (audit, _audited) = audit_lane(1_000);
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let source_cfg = SourceSessionConfig {
            instruments: SourceInstruments {
                progress: Some(RemoteTransferProgress::new(ui_tx).with_audit(audit)),
                ..Default::default()
            },
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let (source_transport, mut peer) = loopback_pair();
        let source = Arc::new(ScriptedManifestSource {
            inner: FsTransferSource::new(src_root),
            first: "dup\u{fffd}".as_bytes().to_vec(),
            held: b"dup\xff".to_vec(),
            release: Arc::clone(&release),
        });
        let source_task = tokio::spawn(run_source(source_cfg, source_transport, source));

        assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
        peer.send(hello_frame()).await.unwrap();
        assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
        peer.send(wire(Frame::Accept(Default::default())))
            .await
            .unwrap();
        let mut listed = Vec::new();
        loop {
            let header = match recv_or_panic(&mut peer).await {
                Frame::ManifestEntry(header) => header,
                Frame::ManifestComplete(_) => break,
                _ => continue,
            };
            // TREE_FIDELITY slice 3: the source's root, a directory, is no
            // file to ask for.
            if blit_core::entry_kind::is_directory(&header) {
                continue;
            }
            listed.push(own_name(&header));
            if header.relative_path == "plain.txt" {
                continue;
            }
            peer.send(wire(Frame::NeedBatch(NeedBatch {
                entries: vec![NeedEntry {
                    relative_path: header.relative_path.clone(),
                    resume: false,
                    raw_relative_path: header.raw_relative_path.clone(),
                }],
            })))
            .await
            .unwrap();
            // The sender has taken the header out once it counts the need —
            // at the size of the file the need names, and no other.
            loop {
                match ui_rx.recv().await {
                    Some(ProgressEvent::ManifestBatch { files: 1, bytes }) => {
                        assert_eq!(
                            bytes,
                            header.size,
                            "made bytes-first: {bytes_first}: {:?} is counted as itself",
                            own_name(&header)
                        );
                        break;
                    }
                    Some(_) => continue,
                    None => panic!("the sender's progress ended"),
                }
            }
            if header.raw_relative_path.is_none() {
                release.add_permits(1);
            }
        }
        assert_eq!(
            listed.first(),
            Some(&"dup\u{fffd}".as_bytes().to_vec()),
            "{listed:?}"
        );
        assert_eq!(listed.last(), Some(&b"dup\xff".to_vec()), "{listed:?}");
        source_task.abort();
        let _ = source_task.await;
    }
}

#[tokio::test]
async fn need_for_unknown_path_faults_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    std::fs::create_dir_all(&src_root).unwrap();
    write_tree(&src_root, &[("real.txt", b"real".to_vec(), 1_600_000_000)]);

    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let (source_transport, mut peer) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root));
    let source_task = tokio::spawn(run_source(source_cfg, source_transport, source));

    // Scripted destination peer: valid handshake, then a need for a
    // path that was never manifested.
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
    peer.send(wire(Frame::Accept(Default::default())))
        .await
        .unwrap();
    loop {
        match recv_or_panic(&mut peer).await {
            Frame::ManifestEntry(_) => continue,
            Frame::ManifestComplete(_) => break,
            other => panic!("expected manifest stream, got {other:?}"),
        }
    }
    peer.send(wire(Frame::NeedBatch(NeedBatch {
        entries: vec![NeedEntry {
            relative_path: "never-manifested.txt".into(),
            resume: false,
            raw_relative_path: None,
        }],
    })))
    .await
    .unwrap();

    let source_err = source_task.await.unwrap().unwrap_err();
    let fault = fault_of(&source_err);
    assert_eq!(fault.code, session_error::Code::ProtocolViolation);
    assert!(fault.message.contains("never-manifested.txt"));

    // The source must have told the peer why before aborting.
    let refusal = match recv_or_panic(&mut peer).await {
        Frame::Error(e) => e,
        other => panic!("expected SessionError, got {other:?}"),
    };
    assert_eq!(refusal.code, session_error::Code::ProtocolViolation as i32);
}

#[tokio::test]
async fn resume_flagged_need_is_refused_in_non_resume_session() {
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    std::fs::create_dir_all(&src_root).unwrap();
    write_tree(&src_root, &[("real.txt", b"real".to_vec(), 1_600_000_000)]);

    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let (source_transport, mut peer) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root));
    let source_task = tokio::spawn(run_source(source_cfg, source_transport, source));

    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
    peer.send(wire(Frame::Accept(Default::default())))
        .await
        .unwrap();
    loop {
        match recv_or_panic(&mut peer).await {
            Frame::ManifestEntry(_) => continue,
            Frame::ManifestComplete(_) => break,
            other => panic!("expected manifest stream, got {other:?}"),
        }
    }
    peer.send(wire(Frame::NeedBatch(NeedBatch {
        entries: vec![NeedEntry {
            relative_path: "real.txt".into(),
            resume: true,
            raw_relative_path: None,
        }],
    })))
    .await
    .unwrap();

    let source_err = source_task.await.unwrap().unwrap_err();
    assert_eq!(
        fault_of(&source_err).code,
        session_error::Code::ProtocolViolation
    );
}

#[tokio::test]
async fn need_complete_before_manifest_complete_faults_the_source() {
    // review otp-3 F2: NeedComplete is only legal after the source's
    // ManifestComplete has been received (contract §Phase state
    // machine). A peer promising "nothing further needed" before it
    // could have seen the full manifest must fail the session fast,
    // not end it as an empty transfer. The 500-entry manifest plus a
    // peer that reads nothing until after its early NeedComplete
    // keeps the source provably mid-manifest (64-frame transport
    // cap) when the violation is processed.
    let tmp = tempfile::tempdir().unwrap();
    let src_root = tmp.path().join("src");
    std::fs::create_dir_all(&src_root).unwrap();
    let mut files: Vec<FileSpec> = Vec::new();
    for i in 0..500 {
        let name: &'static str = Box::leak(format!("f{i:03}.txt").into_boxed_str());
        files.push((name, b"x".to_vec(), 1_600_000_000 + i as i64));
    }
    write_tree(&src_root, &files);

    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(basic_open(TransferRole::Source)),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
    };
    let (source_transport, mut peer) = loopback_pair();
    let source = Arc::new(FsTransferSource::new(src_root));
    let mut source_task = tokio::spawn(run_source(source_cfg, source_transport, source));

    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Open(_)));
    peer.send(wire(Frame::Accept(Default::default())))
        .await
        .unwrap();
    // The violation: promise need-completion before reading a single
    // manifest frame.
    peer.send(wire(Frame::NeedComplete(NeedComplete {})))
        .await
        .unwrap();

    // The source must abort with a SessionError before its manifest
    // completes — never treat the early promise as a clean empty
    // transfer.
    let refusal = match tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match recv_or_panic(&mut peer).await {
                Frame::ManifestEntry(_) => continue,
                Frame::Error(e) => break e,
                Frame::ManifestComplete(_) => {
                    panic!("source completed its manifest instead of failing fast")
                }
                Frame::SourceDone(_) => panic!("source treated early NeedComplete as legitimate"),
                other => panic!("expected SessionError, got {other:?}"),
            }
        }
    })
    .await
    {
        Ok(refusal) => refusal,
        Err(_) => {
            source_task.abort();
            let _ = source_task.await;
            panic!("source did not reap its blocked manifest scan and report the ordering fault");
        }
    };
    assert_eq!(refusal.code, session_error::Code::ProtocolViolation as i32);

    let source_err = match tokio::time::timeout(Duration::from_secs(5), &mut source_task).await {
        Ok(joined) => joined.unwrap().unwrap_err(),
        Err(_) => {
            source_task.abort();
            let _ = source_task.await;
            panic!("source task did not finish after reporting the ordering fault");
        }
    };
    let fault = fault_of(&source_err);
    assert_eq!(fault.code, session_error::Code::ProtocolViolation);
    assert!(
        fault.message.contains("ManifestComplete"),
        "fault must name the ordering rule, got: {}",
        fault.message
    );
}

#[tokio::test]
async fn manifest_entry_after_manifest_complete_is_protocol_violation() {
    let tmp = tempfile::tempdir().unwrap();
    let dst_root = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_root).unwrap();

    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (mut peer, dest_transport) = loopback_pair();
    let dest = tokio::spawn(run_destination(
        dest_cfg,
        dest_transport,
        DestinationTarget::Fixed(dst_root),
    ));

    peer.send(hello_frame()).await.unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Hello(_)));
    peer.send(wire(Frame::Open(Box::new(basic_open(
        TransferRole::Source,
    )))))
    .await
    .unwrap();
    assert!(matches!(recv_or_panic(&mut peer).await, Frame::Accept(_)));

    peer.send(wire(Frame::ManifestComplete(ManifestComplete {
        scan_complete: true,
        ..Default::default()
    })))
    .await
    .unwrap();
    peer.send(wire(Frame::ManifestEntry(FileHeader {
        relative_path: "late.txt".into(),
        size: 1,
        mtime_seconds: 1,
        permissions: 0o644,
        checksum: vec![],
        windows_metadata: None,
        raw_relative_path: None,
        kind: Default::default(),
        link: None,
    })))
    .await
    .unwrap();

    let dest_err = dest.await.unwrap().unwrap_err();
    assert_eq!(
        fault_of(&dest_err).code,
        session_error::Code::ProtocolViolation
    );
}

/// otp-10b-1: a Checksum session is a CONTENT compare — a file whose
/// bytes are identical but whose mtime differs must SKIP (the old
/// pull's `--checksum` behavior, now role-agnostic), under both
/// initiator layouts. Control: the same fixture under SizeMtime
/// transfers (source mtime is newer), proving the skip is the
/// checksum's doing and the pin is not vacuous.
#[tokio::test]
async fn checksum_compare_skips_content_equal_files_regardless_of_mtime() {
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        for (mode, expected) in [
            (ComparisonMode::SizeMtime, 1u64), // control: mtime differs
            (ComparisonMode::Checksum, 0u64),  // content-equal skips
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            write_tree(&src_root, &[("same.bin", vec![7u8; 4096], 2_000)]);
            write_tree(&dst_root, &[("same.bin", vec![7u8; 4096], 1_000)]);

            let open = SessionOpen {
                compare_mode: mode as i32,
                ..basic_open(initiator_role)
            };
            let (source_result, dest_result) =
                run_session_with_open(open, &src_root, &dst_root, PlanOptions::default()).await;
            let summary = source_result.unwrap_or_else(|e| {
                panic!("source failed ({mode:?}, initiator {initiator_role:?}): {e:#}")
            });
            dest_result.unwrap_or_else(|e| {
                panic!("destination failed ({mode:?}, initiator {initiator_role:?}): {e:#}")
            });
            assert_eq!(
                summary.files_transferred, expected,
                "{mode:?} under initiator {initiator_role:?}"
            );
        }
    }
}

/// otp-10b-1: the cell SizeMtime provably misses — same size, same
/// mtime, DIFFERENT content — must transfer under Checksum, both
/// initiator layouts. Control first: SizeMtime skips it (that is the
/// documented weakness `--checksum` exists for).
#[tokio::test]
async fn checksum_compare_transfers_content_change_size_mtime_misses() {
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        for (mode, expected) in [
            (ComparisonMode::SizeMtime, 0u64), // control: looks up to date
            (ComparisonMode::Checksum, 1u64),  // content differs
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            write_tree(&src_root, &[("stealth.bin", vec![1u8; 4096], 1_000)]);
            write_tree(&dst_root, &[("stealth.bin", vec![2u8; 4096], 1_000)]);

            let open = SessionOpen {
                compare_mode: mode as i32,
                ..basic_open(initiator_role)
            };
            let (source_result, dest_result) =
                run_session_with_open(open, &src_root, &dst_root, PlanOptions::default()).await;
            let summary = source_result.unwrap_or_else(|e| {
                panic!("source failed ({mode:?}, initiator {initiator_role:?}): {e:#}")
            });
            dest_result.unwrap_or_else(|e| {
                panic!("destination failed ({mode:?}, initiator {initiator_role:?}): {e:#}")
            });
            assert_eq!(
                summary.files_transferred, expected,
                "{mode:?} under initiator {initiator_role:?}"
            );
            if mode == ComparisonMode::Checksum {
                assert_trees_identical(&src_root, &dst_root);
            }
        }
    }
}

/// pfc-6 THE BINDING GUARD, on the carrier that really moves bytes: a
/// destination file whose size, mtime and content match and whose
/// ATTRIBUTES diverge is repaired in place by the destination, so the
/// source is never granted its need and not one payload byte crosses the
/// wire. A genuinely MODIFIED file in the same tree still transfers in
/// full, and `bytes_transferred` is asserted EXACTLY — revert the repair
/// verdict and the repairable files' bodies reappear in that total.
///
/// ls-6 (D-2026-08-01-4) rides the same fixture on this carrier:
/// `streamy.exe`'s stream divergence is INVISIBLE to the default compare,
/// so it repairs its attributes in place, sends nothing, and its stale
/// destination stream survives — the wire twin of the local pin in
/// `local_session.rs`.
///
/// Both initiator layouts, because the DESTINATION owns its filesystem in
/// every topology: which end opened the session cannot matter.
#[cfg(windows)]
#[tokio::test]
async fn attributes_only_divergence_repairs_without_sending_bytes_under_both_initiators() {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetFileAttributesW, SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES, INVALID_FILE_ATTRIBUTES,
    };

    const ARCHIVE: u32 = 0x20;
    const NORMAL: u32 = 0x80;
    const PRESERVED: u32 = 0x27;
    const BODY_LEN: usize = 64 * 1024;
    const STREAM: &[u8] = b"source stream";

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    fn set_attributes(path: &Path, attributes: u32) {
        let wide = wide(path);
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attributes)) }
            .unwrap_or_else(|e| panic!("setting attributes on {}: {e}", path.display()));
    }
    fn durable_attributes(path: &Path) -> u32 {
        let wide = wide(path);
        let attributes = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
        assert_ne!(attributes, INVALID_FILE_ATTRIBUTES, "reading attributes");
        attributes & PRESERVED
    }
    fn stream_path(path: &Path, name: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_owned();
        value.push(":");
        value.push(name);
        value.into()
    }

    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        let body = make_patterned(BODY_LEN);
        // Identical bodies and mtimes on both sides: metadata is the only
        // thing left for the diff to disagree about. Streams are written
        // before `write_tree` pins the mtimes — a stream write bumps the
        // file's last-write time.
        for root in [&src_root, &dst_root] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("streamy.exe"), &body).unwrap();
        }
        std::fs::write(stream_path(&src_root.join("streamy.exe"), "meta"), STREAM).unwrap();
        std::fs::write(
            stream_path(&dst_root.join("streamy.exe"), "meta"),
            b"stale stream",
        )
        .unwrap();
        // `modified.exe` is the one genuine need: same length, different
        // bytes, different mtime — the only divergence the default compare
        // is CONTRACTED to see beyond attributes (D-2026-08-01-4).
        let stale_body = vec![0xABu8; BODY_LEN];
        let src_tree: Vec<FileSpec> = vec![
            ("repairable.exe", body.clone(), 1_600_000_100),
            ("streamy.exe", body.clone(), 1_600_000_101),
            ("modified.exe", body.clone(), 1_600_000_102),
        ];
        let dst_tree: Vec<FileSpec> = vec![
            ("repairable.exe", body.clone(), 1_600_000_100),
            ("streamy.exe", body.clone(), 1_600_000_101),
            ("modified.exe", stale_body, 1_600_000_042),
        ];
        write_tree(&src_root, &src_tree);
        write_tree(&dst_root, &dst_tree);

        // The field-evidence shape: the destination's backup region reads
        // Normal (0x00) against the source's Archive (0x20).
        for name in ["repairable.exe", "streamy.exe", "modified.exe"] {
            set_attributes(&src_root.join(name), ARCHIVE);
            set_attributes(&dst_root.join(name), NORMAL);
        }

        let (source_result, dest_result) =
            run_session(initiator_role, &src_root, &dst_root, PlanOptions::default()).await;
        let (summary, outcome) = expect_session_success(
            source_result,
            dest_result,
            &format!("pfc-6 repair session (initiator {initiator_role:?})"),
        );

        // BYTES FIRST: this is the assertion the guard turns on. Convergence
        // alone proves nothing — the pre-pfc-6 path also converged, by
        // re-sending every byte of the repairable file.
        assert_eq!(
            summary.bytes_transferred, BODY_LEN as u64,
            "exactly one file's bytes crossed: the repaired files must send none \
             (initiator {initiator_role:?})"
        );
        assert_eq!(
            outcome.needed_paths,
            vec!["modified.exe".to_string()],
            "only the content divergence needs the payload (initiator {initiator_role:?})"
        );
        assert_eq!(summary.files_transferred, 1);
        assert_eq!(
            outcome.files_repaired, 2,
            "the destination repaired both attributes-only divergences in place \
             — streamy.exe's stream divergence is invisible to the default \
             compare by contract"
        );
        assert_eq!(summary.files_failed, 0);
        for name in ["repairable.exe", "streamy.exe", "modified.exe"] {
            assert_eq!(
                durable_attributes(&dst_root.join(name)),
                ARCHIVE,
                "'{name}' converged on the source attributes (initiator {initiator_role:?})"
            );
        }
        // The wire-side ls-6 pin: the skipped file was never touched, its
        // stale destination stream included.
        assert_eq!(
            std::fs::read(stream_path(&dst_root.join("streamy.exe"), "meta")).unwrap(),
            b"stale stream",
            "the default compare must not interrogate (or replace) streams on \
             a size/mtime-matched file (initiator {initiator_role:?})"
        );
        assert_trees_identical(&src_root, &dst_root);
    }
}

/// An in-process pair standing for a connection on the loopback: a
/// responder over either end opens its data plane there, as a daemon
/// reached on the loopback does (cr-r47-5: a bare pair has no address,
/// and a responder over it grants none).
fn loopback_pair() -> (
    blit_core::transfer_session::transport::FrameTransport,
    blit_core::transfer_session::transport::FrameTransport,
) {
    let loopback = Some(std::net::SocketAddr::from((
        std::net::Ipv4Addr::LOCALHOST,
        0,
    )));
    let (a, b) = in_process_pair();
    (a.with_local_addr(loopback), b.with_local_addr(loopback))
}
// ---------------------------------------------------------------------------
// cr-r47-5: a direct responder (an embedder serving a peer over its own
// connection) bound the loopback whatever its peer was, and granted a port a
// remote peer could not reach. It opens its data plane where its transport's
// connection arrived, and grants none where its transport knows no address.
// ---------------------------------------------------------------------------

/// A non-loopback IPv4 address of this machine: the one the system would
/// send from toward TEST-NET-1 (RFC 5737). A UDP connect sends nothing.
fn non_loopback_v4() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect((std::net::Ipv4Addr::new(192, 0, 2, 1), 9))
        .ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// One session over a bare in-process pair whose RESPONDER end says its
/// connection arrived on `responder_local` (`None`: it knows no address),
/// the initiator of `initiator_role` dialing a granted data plane at
/// `dial_host`. Data direction is fixed, `src_root` → `dst_root`.
async fn run_direct_responder_session(
    initiator_role: TransferRole,
    responder_local: Option<std::net::SocketAddr>,
    dial_host: &str,
    src_root: &Path,
    dst_root: &Path,
) -> (
    eyre::Result<TransferSummary>,
    eyre::Result<DestinationOutcome>,
) {
    let open = SessionOpen {
        initiator_role: initiator_role as i32,
        compare_mode: ComparisonMode::SizeMtime as i32,
        in_stream_bytes: false,
        ..Default::default()
    };
    let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
        TransferRole::Source => (
            SessionEndpoint::initiator(open),
            SessionEndpoint::Responder,
            Some(dial_host.to_string()),
            None,
        ),
        TransferRole::Destination => (
            SessionEndpoint::Responder,
            SessionEndpoint::initiator(open),
            None,
            Some(dial_host.to_string()),
        ),
        TransferRole::Unspecified => panic!("fixture must pick a role"),
    };
    let source_cfg = SourceSessionConfig {
        instruments: Default::default(),
        hello: HelloConfig::default(),
        endpoint: source_endpoint,
        plan_options: PlanOptions::default(),
        data_plane_host: source_host,
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: dest_endpoint,
        data_plane_host: dest_host,
        receiver_capacity: None,
        instruments: Default::default(),
        local_apply: None,
    };
    let (source_transport, dest_transport) = in_process_pair();
    let (source_transport, dest_transport) = match initiator_role {
        TransferRole::Source => (
            source_transport,
            dest_transport.with_local_addr(responder_local),
        ),
        _ => (
            source_transport.with_local_addr(responder_local),
            dest_transport,
        ),
    };
    let source = Arc::new(FsTransferSource::new(src_root.to_path_buf()));
    tokio::time::timeout(SUITE_TIMEOUT, async {
        tokio::join!(
            run_source(source_cfg, source_transport, source),
            run_destination(
                dest_cfg,
                dest_transport,
                DestinationTarget::Fixed(dst_root.to_path_buf())
            ),
        )
    })
    .await
    .expect("session run timed out")
}

fn direct_responder_tree() -> Vec<FileSpec> {
    vec![
        ("a.txt", b"alpha".to_vec(), 1_600_000_001),
        ("dir/b.log", b"beta beta beta".to_vec(), 1_600_000_002),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_responder_whose_transport_has_no_address_grants_no_data_plane() {
    for initiator_role in [TransferRole::Source, TransferRole::Destination] {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        write_tree(&src_root, &direct_responder_tree());
        let (source, destination) =
            run_direct_responder_session(initiator_role, None, "127.0.0.1", &src_root, &dst_root)
                .await;
        let (summary, outcome) =
            expect_session_success(source, destination, &format!("{initiator_role:?}"));
        assert!(
            summary.in_stream_carrier_used,
            "initiator {initiator_role:?}: a responder that knows no address of its \
             connection grants no data plane; the bytes ride the control stream"
        );
        assert_eq!(outcome.summary.files_transferred, 2);
        assert_trees_identical(&src_root, &dst_root);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_responder_opens_its_data_plane_where_its_transport_arrived() {
    let mut arrivals: Vec<std::net::IpAddr> = Vec::new();
    match non_loopback_v4() {
        Some(ip) => arrivals.push(ip),
        None => eprintln!(
            "SKIPPED (non-loopback case only): this machine has no non-loopback IPv4 \
             address with a route out"
        ),
    }
    if std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_ok() {
        arrivals.push(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST));
    } else {
        eprintln!("SKIPPED (IPv6 case only): this machine cannot bind ::1");
    }
    if arrivals.is_empty() {
        eprintln!("SKIPPED: no address but the IPv4 loopback to arrive on");
    }
    for ip in arrivals {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().unwrap();
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            write_tree(&src_root, &direct_responder_tree());
            // The peer reached this end at `ip` and dials it there; a data
            // plane on the loopback would refuse it.
            let (source, destination) = run_direct_responder_session(
                initiator_role,
                Some(std::net::SocketAddr::new(ip, 9031)),
                &ip.to_string(),
                &src_root,
                &dst_root,
            )
            .await;
            let (summary, outcome) = expect_session_success(
                source,
                destination,
                &format!("{ip}, initiator {initiator_role:?}"),
            );
            assert!(
                !summary.in_stream_carrier_used,
                "{ip}, initiator {initiator_role:?}: the data plane is granted and reached"
            );
            assert!(outcome.data_plane_streams.is_some(), "{ip}");
            assert_trees_identical(&src_root, &dst_root);
        }
    }
}
