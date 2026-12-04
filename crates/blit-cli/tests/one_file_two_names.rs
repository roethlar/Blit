//! One destination file under two names, with the real binaries on each of
//! the four routes — local, a push to a daemon, a pull from one, and daemon
//! to daemon.
//!
//! `resume-linked-dest-writers` (D-2026-11-23-1): under `--resume` a
//! destination that has a second name — a hard link — is not written
//! through: it is replaced by a fresh file and the other name keeps its
//! bytes. That holds for every writer: the small files written together from
//! one batch, and a destination of no length, as for the resumed one. A plain
//! copy writes through such a name (D-2026-11-27-4 (4): kept, and documented).

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonToDaemon,
}

const ROUTES: [Route; 4] = [
    Route::Local,
    Route::Push,
    Route::Pull,
    Route::DaemonToDaemon,
];

/// One route's two ends: where the source and the destination trees are
/// on this machine, how the command names them, and what keeps the
/// daemons alive.
struct Rig {
    route: Route,
    config_dir: PathBuf,
    src_dir: PathBuf,
    dst_dir: PathBuf,
    src_arg: String,
    dst_arg: String,
    _ctx: Option<TestContext>,
    _second: Option<SpawnedDaemon>,
    _tmp: Option<tempfile::TempDir>,
    // Daemons first: fields go in the order they are declared.
    _daemons: Vec<SpawnedDaemon>,
    _keep: Vec<tempfile::TempDir>,
}

/// A directory beside this test binary's own files, under the target
/// directory — never under `TMPDIR`, which `scripts/linux/fold-run.sh`
/// points at a filesystem that folds case.
fn beside_the_target() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir beside the target")
}

impl Rig {
    /// TRANSFER_RULINGS T2 (AC-2): `route`'s two ends with the SOURCE on the
    /// filesystem the target directory is on, and the DESTINATION under
    /// `TMPDIR` — in the folding run, a filesystem that folds case. Whether
    /// either is so is for the test to find out, at run time.
    fn with_the_source_beside_the_target(route: Route) -> Self {
        let with_slash = |path: &Path| format!("{}/", path.display());
        let near = beside_the_target();
        let config_dir = near.path().join("cli-config");
        fs::create_dir_all(&config_dir).unwrap();
        match route {
            Route::Local | Route::Push => {
                let src_dir = near.path().join("src");
                fs::create_dir_all(&src_dir).unwrap();
                let (dst_dir, dst_arg, ctx, tmp) = if route == Route::Local {
                    let tmp = tempfile::tempdir().expect("tempdir");
                    let dst_dir = tmp.path().join("dst");
                    fs::create_dir_all(&dst_dir).unwrap();
                    (dst_dir.clone(), with_slash(&dst_dir), None, Some(tmp))
                } else {
                    let ctx = TestContext::new();
                    let arg = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
                    (ctx.module_dir.clone(), arg, Some(ctx), None)
                };
                Rig {
                    route,
                    config_dir,
                    src_arg: with_slash(&src_dir),
                    dst_arg,
                    src_dir,
                    dst_dir,
                    _ctx: ctx,
                    _second: None,
                    _tmp: tmp,
                    _keep: vec![near],
                    _daemons: Vec::new(),
                }
            }
            Route::Pull | Route::DaemonToDaemon => {
                let src_dir = near.path().join("module");
                let source = common::spawn_daemon(
                    near.path(),
                    "source",
                    &src_dir,
                    &DaemonOptions::default(),
                );
                let far = tempfile::tempdir().expect("tempdir");
                let (dst_dir, dst_arg, daemons) = if route == Route::Pull {
                    let dst_dir = far.path().join("dst");
                    fs::create_dir_all(&dst_dir).unwrap();
                    (dst_dir.clone(), with_slash(&dst_dir), vec![source])
                } else {
                    let dst_dir = far.path().join("module");
                    let destination = common::spawn_daemon(
                        far.path(),
                        "destination",
                        &dst_dir,
                        &DaemonOptions {
                            delegation: true,
                            ..Default::default()
                        },
                    );
                    let arg = format!("127.0.0.1:{}:/test/", destination.port);
                    (dst_dir, arg, vec![source, destination])
                };
                Rig {
                    route,
                    config_dir,
                    src_arg: format!("127.0.0.1:{}:/test/", daemons[0].port),
                    dst_arg,
                    src_dir,
                    dst_dir,
                    _ctx: None,
                    _second: None,
                    _tmp: None,
                    _keep: vec![near, far],
                    _daemons: daemons,
                }
            }
        }
    }

    fn new(route: Route) -> Self {
        let with_slash = |path: &Path| format!("{}/", path.display());
        match route {
            Route::Local => {
                let tmp = tempfile::tempdir().expect("tempdir");
                let workspace = tmp.path().to_path_buf();
                let (src_dir, dst_dir) = (workspace.join("src"), workspace.join("dst"));
                fs::create_dir_all(&src_dir).unwrap();
                fs::create_dir_all(&dst_dir).unwrap();
                let config_dir = workspace.join("cli-config");
                fs::create_dir_all(&config_dir).unwrap();
                Rig {
                    route,
                    config_dir,
                    src_arg: with_slash(&src_dir),
                    dst_arg: with_slash(&dst_dir),
                    src_dir,
                    dst_dir,
                    _ctx: None,
                    _second: None,
                    _tmp: Some(tmp),
                    _keep: Vec::new(),
                    _daemons: Vec::new(),
                }
            }
            Route::Push => {
                let ctx = TestContext::new();
                let src_dir = ctx.workspace.join("src");
                fs::create_dir_all(&src_dir).unwrap();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: with_slash(&src_dir),
                    dst_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    src_dir,
                    dst_dir: ctx.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                    _keep: Vec::new(),
                    _daemons: Vec::new(),
                }
            }
            Route::Pull => {
                let ctx = TestContext::new();
                let dst_dir = ctx.workspace.join("dst");
                fs::create_dir_all(&dst_dir).unwrap();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: with_slash(&dst_dir),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir,
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                    _keep: Vec::new(),
                    _daemons: Vec::new(),
                }
            }
            Route::DaemonToDaemon => {
                let ctx = TestContext::new();
                // The destination daemon pulls from the source daemon.
                let second = ctx.spawn_second_daemon(
                    "daemon_b",
                    &DaemonOptions {
                        delegation: true,
                        ..Default::default()
                    },
                );
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: format!("127.0.0.1:{}:/test/", second.port),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir: second.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: Some(second),
                    _tmp: None,
                    _keep: Vec::new(),
                    _daemons: Vec::new(),
                }
            }
        }
    }

    fn blit(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
    }

    /// `blit copy --yes [extra] SRC DST`.
    fn copy(&self, extra: &[&str]) -> std::process::Output {
        let mut args = vec!["copy", "--yes"];
        args.extend_from_slice(extra);
        args.push(&self.src_arg);
        args.push(&self.dst_arg);
        self.blit(&args)
    }

    fn said(&self, output: &std::process::Output) -> String {
        format!(
            "{:?}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            self.route,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

/// A source file of `bytes`, dated long after the destination's files so
/// every comparison copies it.
fn source(rig: &Rig, name: &str, bytes: &[u8]) {
    let path = rig.src_dir.join(name);
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    std::fs::set_times(
        &path,
        std::fs::FileTimes::new()
            .set_modified(blit_core::wire_metadata::system_time_of(1_700_000_000)),
    )
    .unwrap();
}

/// A destination name `name` that is a hard link to `other`, which holds
/// `bytes`, dated before the source.
fn linked(rig: &Rig, name: &str, other: &str, bytes: &[u8]) {
    let other = rig.dst_dir.join(other);
    fs::write(&other, bytes).unwrap();
    std::fs::set_times(
        &other,
        std::fs::FileTimes::new()
            .set_modified(blit_core::wire_metadata::system_time_of(1_600_000_000)),
    )
    .unwrap();
    fs::hard_link(&other, rig.dst_dir.join(name)).unwrap();
}

/// resume-linked-dest-writers: under `--resume` the other name keeps its
/// bytes — for a small file written with others from one batch, and for a
/// destination of no length — and the name written holds the source's bytes
/// and mode, alone.
fn resume_leaves_the_other_name_alone_on(route: Route) {
    let rig = Rig::new(route);
    for name in ["b.txt", "c.txt", "d.txt", "e.txt"] {
        source(&rig, name, format!("small {name} of the source").as_bytes());
    }
    source(&rig, "small.txt", b"the source's small file");
    source(&rig, "empty.txt", b"the source's bytes for the empty one");
    linked(&rig, "small.txt", "small.other", b"the other name's bytes");
    linked(&rig, "empty.txt", "empty.other", b"");

    let output = rig.copy(&["--resume"]);
    assert!(output.status.success(), "{}", rig.said(&output));

    for (name, other, kept, wanted) in [
        (
            "small.txt",
            "small.other",
            &b"the other name's bytes"[..],
            &b"the source's small file"[..],
        ),
        (
            "empty.txt",
            "empty.other",
            &b""[..],
            &b"the source's bytes for the empty one"[..],
        ),
    ] {
        assert_eq!(
            fs::read(rig.dst_dir.join(other)).unwrap(),
            kept,
            "{route:?}: {other} keeps its bytes under --resume\n{}",
            rig.said(&output)
        );
        let written = rig.dst_dir.join(name);
        assert_eq!(fs::read(&written).unwrap(), wanted, "{route:?}: {name}");
        let meta = fs::metadata(&written).unwrap();
        assert_eq!(meta.nlink(), 1, "{route:?}: {name} is a file of its own");
        assert_eq!(
            meta.mode() & 0o777,
            0o644,
            "{route:?}: {name} has its source's mode"
        );
    }
}

#[test]
fn resume_leaves_the_other_name_alone_on_every_route() {
    for route in ROUTES {
        resume_leaves_the_other_name_alone_on(route);
    }
}

/// D-2026-11-27-4 (4), kept: without `--resume` a destination name that is a
/// hard link to another file is written through, so the other name changes
/// too.
#[test]
fn a_plain_copy_writes_through_a_linked_destination() {
    let rig = Rig::new(Route::Local);
    source(&rig, "small.txt", b"the source's small file");
    source(&rig, "empty.txt", b"the source's bytes for the empty one");
    linked(&rig, "small.txt", "small.other", b"the other name's bytes");
    linked(&rig, "empty.txt", "empty.other", b"");
    let output = rig.copy(&[]);
    assert!(output.status.success(), "{}", rig.said(&output));
    assert_eq!(
        fs::read(rig.dst_dir.join("small.other")).unwrap(),
        b"the source's small file"
    );
    assert_eq!(
        fs::read(rig.dst_dir.join("empty.other")).unwrap(),
        b"the source's bytes for the empty one"
    );
}

// ---------------------------------------------------------------------
// TRANSFER_RULINGS T2 (AC-2, D-2026-11-27-4 (2)): one run never accounts one
// destination file to two source names — "fail the second, exit 2".
// ---------------------------------------------------------------------

/// One clash as a run's `--json` outcome carries it: (the name not copied,
/// the name it is the same file as).
fn clashes_of(doc: &serde_json::Value) -> Vec<(String, String)> {
    doc["clashes"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("a clash list in {doc}"))
        .iter()
        .map(|entry| {
            (
                entry["relative_path"]["path"].as_str().unwrap().to_string(),
                entry["same_file_as"]["path"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// `blit copy --json --yes [extra]`: exit 2 and one JSON document.
fn copy_with_clashes(rig: &Rig, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["--json"];
    args.extend_from_slice(extra);
    let output = rig.copy(&args);
    assert_eq!(output.status.code(), Some(2), "{}", rig.said(&output));
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("one JSON document ({e}): {}", rig.said(&output)))
}

/// The pair's clash, said with both names in T2's words: one name of the
/// pair written, the other reported. Returns (written, reported).
fn one_written_one_reported(
    rig: &Rig,
    doc: &serde_json::Value,
    pair: (&str, &str),
) -> (String, String) {
    let clashes = clashes_of(doc);
    let ours: Vec<&(String, String)> = clashes
        .iter()
        .filter(|(name, other)| {
            (name == pair.0 && other == pair.1) || (name == pair.1 && other == pair.0)
        })
        .collect();
    assert_eq!(
        ours.len(),
        1,
        "{:?}: one clash for {pair:?} in {doc}",
        rig.route
    );
    let (reported, written) = ours[0].clone();
    let words = format!("not copied: {reported} is the same file as {written} at the destination");
    assert!(
        doc["failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|failure| failure["relative_path"] == reported.as_str()
                && failure["reason"] == words.as_str()),
        "{:?}: the report says {words:?}: {doc}",
        rig.route
    );
    (written, reported)
}

/// Two destination names that are hard links to one file; the source's two
/// files differ. One is written — the file holds its bytes — and the other
/// is reported, exit 2. Runs on any Unix filesystem.
fn two_links_to_one_file_on(route: Route, resume: bool) {
    let rig = Rig::new(route);
    source(&rig, "x.txt", b"the source's x, the larger of the two");
    source(&rig, "y.txt", b"the source's y");
    linked(&rig, "x.txt", "y.txt", b"what the destination held");
    let extra: &[&str] = if resume { &["--resume"] } else { &[] };
    let doc = copy_with_clashes(&rig, extra);
    let (written, reported) = one_written_one_reported(&rig, &doc, ("x.txt", "y.txt"));
    assert_eq!(doc["files_failed"], 1, "{route:?}: {doc}");
    let wanted = fs::read(rig.src_dir.join(&written)).unwrap();
    assert_eq!(
        fs::read(rig.dst_dir.join(&written)).unwrap(),
        wanted,
        "{route:?}: {written} holds its source's bytes"
    );
    if resume {
        // D-2026-11-23-1: the first name's file is replaced; the other name
        // keeps what the destination held.
        assert_eq!(
            fs::read(rig.dst_dir.join(&reported)).unwrap(),
            b"what the destination held",
            "{route:?}: under --resume {reported} keeps its bytes"
        );
    } else {
        assert_eq!(
            fs::read(rig.dst_dir.join(&reported)).unwrap(),
            wanted,
            "{route:?}: {reported} is the same file, written once"
        );
    }
}

#[test]
fn two_links_to_one_file_are_one_written_and_one_reported_on_every_route() {
    for route in ROUTES {
        two_links_to_one_file_on(route, false);
    }
}

#[test]
fn two_links_to_one_file_under_resume_leave_the_other_name_its_bytes() {
    for route in ROUTES {
        two_links_to_one_file_on(route, true);
    }
}

/// An entry accepted as up to date by `--checksum` and another name for the
/// same file: the second fails, and the first's bytes stand.
#[test]
fn a_file_accepted_as_up_to_date_is_not_written_under_another_name() {
    for route in ROUTES {
        let rig = Rig::new(route);
        source(&rig, "kept.txt", b"the same bytes as the destination's");
        source(&rig, "other.txt", b"other bytes entirely");
        linked(
            &rig,
            "kept.txt",
            "other.txt",
            b"the same bytes as the destination's",
        );
        let doc = copy_with_clashes(&rig, &["--checksum"]);
        let (written, reported) = one_written_one_reported(&rig, &doc, ("kept.txt", "other.txt"));
        assert_eq!(
            (written.as_str(), reported.as_str()),
            ("kept.txt", "other.txt"),
            "{route:?}"
        );
        assert_eq!(
            fs::read(rig.dst_dir.join("other.txt")).unwrap(),
            b"the same bytes as the destination's",
            "{route:?}: the first's bytes stand"
        );
    }
}

/// With `--ignore-existing` both names find a file there; the second is the
/// clash, not a file passed over.
#[test]
fn under_ignore_existing_the_second_name_is_the_clash() {
    for route in ROUTES {
        let rig = Rig::new(route);
        source(&rig, "x.txt", b"x of the source");
        source(&rig, "y.txt", b"y of the source");
        linked(&rig, "x.txt", "y.txt", b"kept as it is");
        let doc = copy_with_clashes(&rig, &["--ignore-existing"]);
        one_written_one_reported(&rig, &doc, ("x.txt", "y.txt"));
        assert_eq!(
            fs::read(rig.dst_dir.join("x.txt")).unwrap(),
            b"kept as it is",
            "{route:?}"
        );
    }
}

/// The two names in different manifest batches (the destination compares
/// 128 entries at a time): the same.
#[test]
fn two_names_in_different_batches_are_one_written_and_one_reported() {
    for route in ROUTES {
        let rig = Rig::new(route);
        source(&rig, "a-first.txt", b"the first name's bytes");
        for i in 0..300 {
            source(&rig, &format!("m{i:03}.txt"), b"between");
        }
        source(&rig, "z-last.txt", b"the last name's bytes");
        linked(&rig, "a-first.txt", "z-last.txt", b"old");
        let doc = copy_with_clashes(&rig, &[]);
        let (written, _) = one_written_one_reported(&rig, &doc, ("a-first.txt", "z-last.txt"));
        assert_eq!(
            fs::read(rig.dst_dir.join(&written)).unwrap(),
            fs::read(rig.src_dir.join(&written)).unwrap(),
            "{route:?}"
        );
        assert_eq!(doc["files_failed"], 1, "{route:?}: {doc}");
    }
}

/// Many writers: 200 pairs of names, each pair one file at the destination.
/// Every pair has exactly one written and one reported, and all 200 are in
/// the structured outcome — past the 64 failures the report samples.
#[test]
fn two_hundred_pairs_are_each_one_written_and_one_reported() {
    const PAIRS: usize = 200;
    for route in ROUTES {
        let rig = Rig::new(route);
        for i in 0..PAIRS {
            source(
                &rig,
                &format!("p{i:03}-a.txt"),
                format!("pair {i}, a").as_bytes(),
            );
            source(
                &rig,
                &format!("p{i:03}-b.txt"),
                format!("pair {i}, b, longer").as_bytes(),
            );
            linked(
                &rig,
                &format!("p{i:03}-a.txt"),
                &format!("p{i:03}-b.txt"),
                b"old",
            );
        }
        let doc = copy_with_clashes(&rig, &[]);
        assert_eq!(doc["files_failed"], PAIRS as u64, "{route:?}: {doc}");
        assert_eq!(
            clashes_of(&doc).len(),
            PAIRS,
            "{route:?}: every clash carried"
        );
        assert_eq!(doc["clashes"]["truncated"], false, "{route:?}");
        for i in 0..PAIRS {
            let pair = (format!("p{i:03}-a.txt"), format!("p{i:03}-b.txt"));
            let clashes = clashes_of(&doc);
            let mine: Vec<&(String, String)> = clashes
                .iter()
                .filter(|(name, other)| {
                    (*name == pair.0 && *other == pair.1) || (*name == pair.1 && *other == pair.0)
                })
                .collect();
            assert_eq!(mine.len(), 1, "{route:?}: pair {i}");
            let written = &mine[0].1;
            assert_eq!(
                fs::read(rig.dst_dir.join(written)).unwrap(),
                fs::read(rig.src_dir.join(written)).unwrap(),
                "{route:?}: pair {i} holds the bytes of {written}"
            );
        }
    }
}

/// Where this run's case guards record whether they could run.
fn record_guard(name: &str, ran: Result<(), String>) {
    use std::io::Write as _;
    let line = match ran {
        Ok(()) => format!("ran {name}\n"),
        Err(why) => format!("could not run {name}: {why}\n"),
    };
    eprint!("{line}");
    if let Ok(mut log) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(env!("CARGO_TARGET_TMPDIR")).join("t2-case-guards.log"))
    {
        let _ = log.write_all(line.as_bytes());
    }
}

/// Whether `dir` keeps `Case` and `case` apart, as two files.
fn keeps_case_apart(dir: &Path) -> bool {
    let probe = dir.join(".t2-probe");
    let _ = fs::create_dir_all(&probe);
    let kept = fs::write(probe.join("Case"), b"1").is_ok()
        && fs::write(probe.join("case"), b"2").is_ok()
        && fs::read_dir(&probe)
            .map(|entries| entries.count())
            .unwrap_or(0)
            == 2;
    let _ = fs::remove_dir_all(&probe);
    kept
}

/// `A` and `a` — a source that demonstrably holds both — to a destination
/// that folds case: one written, the other reported in T2's words with both
/// names, exit 2, the file holding the bytes of the one reported written.
/// The source sits beside the target directory and the destination under
/// `TMPDIR`; the guard runs only where the first keeps case apart and the
/// second folds it (`scripts/linux/fold-run.sh`), and says so otherwise.
fn the_case_pair_on(route: Route) {
    let name = format!("the_case_pair_on({route:?})");
    let rig = Rig::with_the_source_beside_the_target(route);
    source(&rig, "Report.txt", b"the capital one's bytes");
    source(&rig, "report.txt", b"the small one's, not the same");
    let names: Vec<String> = fs::read_dir(&rig.src_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.eq_ignore_ascii_case("report.txt"))
        .collect();
    if names.len() != 2 {
        record_guard(&name, Err("the source does not hold both names".into()));
        return;
    }
    if keeps_case_apart(&rig.dst_dir) {
        record_guard(&name, Err("the destination keeps case apart".into()));
        return;
    }
    let doc = copy_with_clashes(&rig, &[]);
    let (written, reported) = one_written_one_reported(&rig, &doc, ("Report.txt", "report.txt"));
    let kept = fs::read(rig.dst_dir.join("report.txt")).unwrap();
    assert_eq!(
        kept,
        fs::read(rig.src_dir.join(&written)).unwrap(),
        "{route:?}: the file holds {written}'s bytes, not {reported}'s"
    );
    record_guard(&name, Ok(()));
}

#[test]
fn the_case_pair_to_a_folding_destination_locally() {
    the_case_pair_on(Route::Local);
}

#[test]
fn the_case_pair_to_a_folding_destination_pushed() {
    the_case_pair_on(Route::Push);
}

#[test]
fn the_case_pair_to_a_folding_destination_pulled() {
    the_case_pair_on(Route::Pull);
}

#[test]
fn the_case_pair_to_a_folding_destination_daemon_to_daemon() {
    the_case_pair_on(Route::DaemonToDaemon);
}

// ---------------------------------------------------------------------
// TRANSFER_RULINGS T2 (AC-3): the claims are the run's, not the session's.
// ---------------------------------------------------------------------

/// `win` lands; `lose` fails on the main pass for a reason of its own (a
/// directory stands where it goes). While the run waits to retry, `lose` is
/// made a hard link to `win`'s file. The run's own retry pass opens a new
/// session under the same run and meets the claim `win` made: `lose` is not
/// written through it — the winner's bytes stand, `lose` is reported, exit 2.
fn a_retry_meets_the_runs_claims_on(route: Route) {
    let rig = Rig::new(route);
    source(&rig, "win.txt", b"the winner's bytes");
    source(
        &rig,
        "lose.txt",
        b"the other name's bytes, which must not land",
    );
    fs::create_dir_all(rig.dst_dir.join("lose.txt/inside")).unwrap();
    let counters = rig.config_dir.join("counters.txt");
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(&rig.config_dir)
        .arg("--diagnostics-counter-file")
        .arg(&counters)
        .args([
            "copy",
            "--yes",
            "--json",
            "--retries",
            "1",
            "--retry-wait",
            "4",
        ])
        .arg(&rig.src_arg)
        .arg(&rig.dst_arg)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd.spawn().expect("spawn blit");
    let started = std::time::Instant::now();
    while !fs::read_to_string(&counters)
        .unwrap_or_default()
        .lines()
        .any(|line| line.starts_with("retry_wait_seconds "))
    {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{route:?}: no retry wait"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    fs::remove_dir_all(rig.dst_dir.join("lose.txt")).unwrap();
    fs::hard_link(rig.dst_dir.join("win.txt"), rig.dst_dir.join("lose.txt")).unwrap();
    let output = child.wait_with_output().expect("wait for blit");
    assert_eq!(output.status.code(), Some(2), "{}", rig.said(&output));
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        clashes_of(&doc),
        vec![("lose.txt".to_string(), "win.txt".to_string())],
        "{route:?}: {doc}"
    );
    assert_eq!(
        fs::read(rig.dst_dir.join("win.txt")).unwrap(),
        b"the winner's bytes",
        "{route:?}: the winner's bytes stand"
    );
}

#[test]
fn a_retry_pass_meets_the_claims_of_its_run_locally() {
    a_retry_meets_the_runs_claims_on(Route::Local);
}

#[test]
fn a_retry_pass_meets_the_claims_of_its_run_pushed() {
    a_retry_meets_the_runs_claims_on(Route::Push);
}

#[test]
fn a_retry_pass_meets_the_claims_of_its_run_pulled() {
    a_retry_meets_the_runs_claims_on(Route::Pull);
}
/// `move` with a clash: nothing is removed from the source, exit 2, and every
/// clash is named in full — both names.
#[test]
fn a_move_with_clashes_removes_nothing_and_names_every_clash() {
    for route in [
        Route::Local,
        Route::Push,
        Route::Pull,
        Route::DaemonToDaemon,
    ] {
        let rig = Rig::new(route);
        for i in 0..5 {
            source(
                &rig,
                &format!("p{i}-a.txt"),
                format!("pair {i}, a").as_bytes(),
            );
            source(
                &rig,
                &format!("p{i}-b.txt"),
                format!("pair {i}, b").as_bytes(),
            );
            linked(&rig, &format!("p{i}-a.txt"), &format!("p{i}-b.txt"), b"old");
        }
        let mut args = vec!["move", "--yes", "--retries", "0"];
        args.push(&rig.src_arg);
        args.push(&rig.dst_arg);
        let output = rig.blit(&args);
        assert_eq!(output.status.code(), Some(2), "{}", rig.said(&output));
        let said = String::from_utf8_lossy(&output.stderr);
        for i in 0..5 {
            let (a, b) = (format!("p{i}-a.txt"), format!("p{i}-b.txt"));
            assert!(
                said.contains(&format!("{a} (the same file as {b})"))
                    || said.contains(&format!("{b} (the same file as {a})")),
                "{route:?}: pair {i} named in full:\n{said}"
            );
            assert!(
                rig.src_dir.join(&a).exists() && rig.src_dir.join(&b).exists(),
                "{route:?}"
            );
        }
    }
}
/// A `mirror` that wrote `report` through a destination link `report ->
/// backing` deletes nothing the run claimed: `backing` stays, holding what
/// was written, and the run says it kept it. A dry run claims by looking,
/// and says the same of what it would keep.
#[test]
fn a_mirror_keeps_the_file_it_wrote_through_a_link() {
    for route in [Route::Local, Route::Push] {
        let rig = Rig::new(route);
        source(&rig, "report", b"this month's report");
        fs::write(rig.dst_dir.join("backing"), b"last month's").unwrap();
        std::os::unix::fs::symlink("backing", rig.dst_dir.join("report")).unwrap();
        if route == Route::Local {
            let output = rig.blit(&["mirror", "--yes", "--dry-run", &rig.src_arg, &rig.dst_arg]);
            assert!(output.status.success(), "{}", rig.said(&output));
            // TRANSFER_RULINGS T2 (a dry run): said as what a run would do.
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("backing would be kept"),
                "{route:?}: the dry run says it would keep backing\n{}",
                rig.said(&output)
            );
        }
        let output = rig.blit(&["mirror", "--yes", &rig.src_arg, &rig.dst_arg]);
        assert!(output.status.success(), "{}", rig.said(&output));
        assert_eq!(
            fs::read(rig.dst_dir.join("backing")).unwrap(),
            b"this month's report",
            "{route:?}: backing stays, with what was written through report\n{}",
            rig.said(&output)
        );
    }
}

// ---------------------------------------------------------------------
// TRANSFER_RULINGS T2 (AC-3): a later retry (`blit jobs retry`) has no claims
// of the run it retries to meet; that run leaves it the evidence — what stood
// at each failed name's place as it ended — and the retry obeys it.
// ---------------------------------------------------------------------

/// The newest run this rig's machine recorded.
fn last_run(rig: &Rig) -> String {
    let listed = rig.blit(&["jobs", "list", "--json"]);
    assert!(listed.status.success(), "{}", rig.said(&listed));
    let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    listing["jobs"][0]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a run in {listing}"))
        .to_string()
}

/// A source file the source end cannot read: it fails there, for a reason
/// of its own, before its bytes reach the destination.
fn unreadable(rig: &Rig, name: &str) {
    fs::set_permissions(
        rig.src_dir.join(name),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
}

fn readable(rig: &Rig, name: &str) {
    fs::set_permissions(
        rig.src_dir.join(name),
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
}

/// Whether this process can read a file whose mode grants nothing — as
/// root can, where the guards that rely on such a file cannot fail it.
fn reads_what_is_denied(dir: &Path) -> bool {
    let probe = dir.join(".t2-denied-probe");
    fs::write(&probe, b"x").unwrap();
    fs::set_permissions(&probe, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let read = fs::read(&probe).is_ok();
    let _ = fs::remove_file(&probe);
    read
}

/// `blit jobs retry` of the rig's newest run.
fn retry_last(rig: &Rig) -> std::process::Output {
    let run = last_run(rig);
    rig.blit(&["jobs", "retry", &run])
}

/// `winner` lands and `loser` fails at the source for a reason of its own;
/// at the destination the two names are one file. `blit jobs retry` of that
/// run does not send `loser` — sent, it would be written over the file that
/// won — and reports it as the clash, exit 2; the winner's bytes stand. With
/// `retries`, the first run's own retry pass tried `loser` again first.
fn a_later_retry_leaves_the_winner_on(rig: &Rig, winner: &str, loser: &str, retries: &str) {
    readable(rig, loser);
    unreadable(rig, loser);
    let first = rig.copy(&["--retries", retries, "--retry-wait", "0"]);
    assert_eq!(first.status.code(), Some(2), "{}", rig.said(&first));
    let won = fs::read(rig.src_dir.join(winner)).unwrap();
    assert_eq!(
        fs::read(rig.dst_dir.join(winner)).unwrap(),
        won,
        "{:?}: {winner} landed\n{}",
        rig.route,
        rig.said(&first)
    );
    readable(rig, loser);
    let retried = retry_last(rig);
    assert_eq!(retried.status.code(), Some(2), "{}", rig.said(&retried));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&retried.stdout),
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(
        said.contains(&format!(
            "not copied: {loser} is the same file as {winner} at the destination"
        )),
        "{:?}: the retry names the clash\n{}",
        rig.route,
        rig.said(&retried)
    );
    assert_eq!(
        fs::read(rig.dst_dir.join(winner)).unwrap(),
        won,
        "{:?}: the winner's bytes stand after the retry\n{}",
        rig.route,
        rig.said(&retried)
    );
    // It sent nothing, and says why — never that the source is empty — and
    // its record says the same: nothing copied, one name failed.
    assert!(
        said.contains(
            "Nothing sent: every file left to retry (1) is the same file at the destination \
             as another source name"
        ) && !said.contains("Source is empty"),
        "{:?}: the retry says why it sent nothing\n{}",
        rig.route,
        rig.said(&retried)
    );
    let listed = rig.blit(&["jobs", "list", "--json"]);
    let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let record = &listing["jobs"][0];
    assert_eq!(
        (&record["files_copied"], &record["files_failed"]),
        (&serde_json::json!(0), &serde_json::json!(1)),
        "{:?}: {record}",
        rig.route
    );
}

/// Two destination names that are hard links to one file. Runs on any Unix
/// filesystem.
fn a_later_retry_meets_a_linked_winner_on(route: Route, retries: &str) {
    let rig = Rig::new(route);
    if reads_what_is_denied(&rig.src_dir) {
        eprintln!("could not run: this process reads a file whose mode grants nothing");
        return;
    }
    source(&rig, "x.txt", b"the winner's bytes");
    source(
        &rig,
        "y.txt",
        b"the other name's bytes, which must not land",
    );
    linked(&rig, "x.txt", "y.txt", b"what the destination held");
    a_later_retry_leaves_the_winner_on(&rig, "x.txt", "y.txt", retries);
}

#[test]
fn a_later_retry_does_not_write_a_clash_over_the_winner_on_every_route() {
    for route in ROUTES {
        a_later_retry_meets_a_linked_winner_on(route, "0");
    }
}

#[test]
fn a_later_retry_after_a_retry_pass_does_not_write_a_clash_over_the_winner() {
    for route in ROUTES {
        a_later_retry_meets_a_linked_winner_on(route, "1");
    }
}

/// A failed name that was absent when the run closed, and is a hard link to
/// the winner when the retry starts, is not written through: the retry makes
/// a name it found empty only where nothing has come since.
#[test]
fn a_later_retry_does_not_write_through_a_link_made_since() {
    for route in ROUTES {
        let rig = Rig::new(route);
        if reads_what_is_denied(&rig.src_dir) {
            eprintln!("could not run: this process reads a file whose mode grants nothing");
            return;
        }
        source(&rig, "win.txt", b"the winner's bytes");
        source(
            &rig,
            "lose.txt",
            b"the other name's bytes, which must not land",
        );
        unreadable(&rig, "lose.txt");
        let first = rig.copy(&["--retries", "0"]);
        assert_eq!(first.status.code(), Some(2), "{}", rig.said(&first));
        assert!(!rig.dst_dir.join("lose.txt").exists(), "{route:?}");
        readable(&rig, "lose.txt");
        fs::hard_link(rig.dst_dir.join("win.txt"), rig.dst_dir.join("lose.txt")).unwrap();
        let retried = retry_last(&rig);
        assert_eq!(retried.status.code(), Some(2), "{}", rig.said(&retried));
        assert_eq!(
            fs::read(rig.dst_dir.join("win.txt")).unwrap(),
            b"the winner's bytes",
            "{route:?}: not written through the link\n{}",
            rig.said(&retried)
        );
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&retried.stdout),
            String::from_utf8_lossy(&retried.stderr)
        );
        assert!(
            said.contains("lose.txt") && said.contains("a retry does not write over it"),
            "{route:?}: lose.txt is reported\n{}",
            rig.said(&retried)
        );
    }
}

/// `jobs retry` of a `move` whose clash is unsettled removes nothing from
/// the source: the move's retry reads the whole source again, and the name
/// recorded as another name's file is not written while that file stands.
/// (The winner was taken out of the source after the first run, so nothing
/// of this retry claims it: only the record can keep the loser off it.)
#[test]
fn a_later_retry_of_a_move_keeps_the_source_while_its_clash_stands() {
    for route in ROUTES {
        let rig = Rig::new(route);
        if reads_what_is_denied(&rig.src_dir) {
            eprintln!("could not run: this process reads a file whose mode grants nothing");
            return;
        }
        source(&rig, "x.txt", b"the winner's bytes");
        source(
            &rig,
            "y.txt",
            b"the other name's bytes, which must not land",
        );
        linked(&rig, "x.txt", "y.txt", b"what the destination held");
        unreadable(&rig, "y.txt");
        let first = rig.blit(&[
            "move",
            "--yes",
            "--retries",
            "0",
            &rig.src_arg,
            &rig.dst_arg,
        ]);
        assert!(!first.status.success(), "{}", rig.said(&first));
        assert!(rig.src_dir.join("y.txt").exists(), "{route:?}");
        readable(&rig, "y.txt");
        fs::remove_file(rig.src_dir.join("x.txt")).unwrap();
        let retried = retry_last(&rig);
        assert_eq!(retried.status.code(), Some(2), "{}", rig.said(&retried));
        assert!(
            rig.src_dir.join("y.txt").exists(),
            "{route:?}: the source keeps y.txt\n{}",
            rig.said(&retried)
        );
        assert_eq!(
            fs::read(rig.dst_dir.join("x.txt")).unwrap(),
            b"the winner's bytes",
            "{route:?}: the winner's bytes stand\n{}",
            rig.said(&retried)
        );
    }
}

/// The case pair: `Report.txt` lands and `report.txt` fails at the source,
/// to a destination that folds case; `jobs retry` of that run does not write
/// `report.txt` over `Report.txt`'s file. Runs only where the source keeps
/// case apart and the destination folds it, and says so otherwise.
fn a_later_retry_of_the_case_pair_on(route: Route) {
    let name = format!("a_later_retry_of_the_case_pair_on({route:?})");
    let rig = Rig::with_the_source_beside_the_target(route);
    if reads_what_is_denied(&rig.src_dir) {
        record_guard(&name, Err("this process reads what is denied".into()));
        return;
    }
    source(&rig, "Report.txt", b"the capital one's bytes");
    source(&rig, "report.txt", b"the small one's, not the same");
    let names: Vec<String> = fs::read_dir(&rig.src_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.eq_ignore_ascii_case("report.txt"))
        .collect();
    if names.len() != 2 {
        record_guard(&name, Err("the source does not hold both names".into()));
        return;
    }
    if keeps_case_apart(&rig.dst_dir) {
        record_guard(&name, Err("the destination keeps case apart".into()));
        return;
    }
    a_later_retry_leaves_the_winner_on(&rig, "Report.txt", "report.txt", "0");
    record_guard(&name, Ok(()));
}

#[test]
fn a_later_retry_of_the_case_pair_to_a_folding_destination_locally() {
    a_later_retry_of_the_case_pair_on(Route::Local);
}

#[test]
fn a_later_retry_of_the_case_pair_to_a_folding_destination_pushed() {
    a_later_retry_of_the_case_pair_on(Route::Push);
}

#[test]
fn a_later_retry_of_the_case_pair_to_a_folding_destination_pulled() {
    a_later_retry_of_the_case_pair_on(Route::Pull);
}

#[test]
fn a_later_retry_of_the_case_pair_to_a_folding_destination_daemon_to_daemon() {
    a_later_retry_of_the_case_pair_on(Route::DaemonToDaemon);
}

// ---------------------------------------------------------------------
// TRANSFER_RULINGS T2 (AC-3): a dry run claims by looking, not writing.
// ---------------------------------------------------------------------

/// Where something stands at a name, a dry run takes the entry's identity
/// from it and reports the clash as a run would — in what a run would do,
/// never that anything landed — and changes nothing.
#[test]
fn a_dry_run_reports_the_clash_it_can_see() {
    let rig = Rig::new(Route::Local);
    source(&rig, "x.txt", b"the source's x, the larger of the two");
    source(&rig, "y.txt", b"the source's y");
    linked(&rig, "x.txt", "y.txt", b"what the destination held");
    let output = rig.copy(&["--dry-run"]);
    assert_eq!(output.status.code(), Some(2), "{}", rig.said(&output));
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        said.contains("1 file(s) would not be copied:")
            && (said.contains("not copied: x.txt is the same file as y.txt at the destination")
                || said.contains("not copied: y.txt is the same file as x.txt at the destination"))
            && said.contains("Everything else in the manifest would be copied.")
            && !said.contains("landed"),
        "{}",
        rig.said(&output)
    );
    for name in ["x.txt", "y.txt"] {
        assert_eq!(
            fs::read(rig.dst_dir.join(name)).unwrap(),
            b"what the destination held",
            "{name}: a dry run changes nothing"
        );
    }
}

/// `A` and `a` to an empty destination — one that folds case, in the
/// folding run: where nothing stands a dry run cannot know that two names
/// will be one file there, and says, once, that such a clash is found only
/// by a run. Two names that do not differ only in case draw no word of it.
#[test]
fn a_dry_run_says_a_clash_where_nothing_stands_is_found_only_by_a_run() {
    let rig = Rig::with_the_source_beside_the_target(Route::Local);
    source(&rig, "Report.txt", b"the capital one's bytes");
    source(&rig, "report.txt", b"the small one's, not the same");
    let held: Vec<String> = fs::read_dir(&rig.src_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.eq_ignore_ascii_case("report.txt"))
        .collect();
    let name = format!(
        "a_dry_run_says_a_clash_where_nothing_stands_is_found_only_by_a_run (the destination {})",
        if keeps_case_apart(&rig.dst_dir) {
            "keeps case apart"
        } else {
            "folds case"
        }
    );
    if held.len() != 2 {
        record_guard(&name, Err("the source does not hold both names".into()));
        return;
    }
    let output = rig.copy(&["--dry-run"]);
    assert!(output.status.success(), "{}", rig.said(&output));
    let said = String::from_utf8_lossy(&output.stderr);
    let notes: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("differ only in case"))
        .collect();
    assert_eq!(notes.len(), 1, "said once:\n{}", rig.said(&output));
    assert!(
        notes[0].contains("Report.txt and report.txt") && notes[0].contains("only a run finds it"),
        "{}",
        rig.said(&output)
    );
    assert_eq!(
        fs::read_dir(&rig.dst_dir).unwrap().count(),
        0,
        "a dry run writes nothing"
    );

    let other = Rig::new(Route::Local);
    source(&other, "Report.txt", b"one");
    source(&other, "report-2.txt", b"two");
    let output = other.copy(&["--dry-run"]);
    assert!(output.status.success(), "{}", other.said(&output));
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("differ only in case"),
        "{}",
        other.said(&output)
    );
    record_guard(&name, Ok(()));
}

/// Ledger F104 (`tf-5k`): a file `report.txt` and a link `Report.txt`, to an
/// empty destination — where it folds case, one entry: a dry run says the
/// two, once, as it says two files (above), where it said nothing of a
/// link. Links are made on Linux destinations only.
#[cfg(target_os = "linux")]
#[test]
fn a_dry_run_says_a_file_and_a_link_that_differ_only_in_case() {
    // Local, where a dry run is had.
    for route in [Route::Local] {
        let rig = Rig::with_the_source_beside_the_target(route);
        source(&rig, "report.txt", b"the file's bytes");
        let name = format!("a_dry_run_says_a_file_and_a_link_that_differ_only_in_case ({route:?})");
        if std::os::unix::fs::symlink("elsewhere", rig.src_dir.join("Report.txt")).is_err()
            || fs::read_dir(&rig.src_dir).unwrap().count() != 2
        {
            record_guard(&name, Err("the source does not hold both names".into()));
            continue;
        }
        let output = rig.copy(&["--dry-run"]);
        assert!(output.status.success(), "{}", rig.said(&output));
        let said = String::from_utf8_lossy(&output.stderr);
        let notes: Vec<&str> = said
            .lines()
            .filter(|line| line.contains("differ only in case"))
            .collect();
        assert_eq!(notes.len(), 1, "said once:\n{}", rig.said(&output));
        assert!(
            notes[0].contains("Report.txt and report.txt")
                && notes[0].contains("only a run finds it"),
            "{}",
            rig.said(&output)
        );
        assert_eq!(
            fs::read_dir(&rig.dst_dir).unwrap().count(),
            0,
            "a dry run writes nothing"
        );
        record_guard(&name, Ok(()));
    }
}

// ---------------------------------------------------------------------
// TRANSFER_RULINGS T2: a clash is not said to be settled by running again.
// ---------------------------------------------------------------------

/// A run whose only failure is a clash says what settles it — renaming one
/// of the two at the source — and never that running again converges; one
/// with another failure too says running again settles the rest.
#[test]
fn a_clash_is_not_said_to_be_settled_by_running_again() {
    for route in ROUTES {
        let rig = Rig::new(route);
        source(&rig, "x.txt", b"the source's x, the larger of the two");
        source(&rig, "y.txt", b"the source's y");
        linked(&rig, "x.txt", "y.txt", b"what the destination held");
        let output = rig.copy(&["--retries", "0"]);
        assert_eq!(output.status.code(), Some(2), "{}", rig.said(&output));
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            said.contains(
                "Everything else in the manifest landed. A name that is the same file as \
                 another at the destination is not copied however often the command runs: \
                 rename one of the two at the source."
            ) && !said.contains("re-run the same command"),
            "{}",
            rig.said(&output)
        );

        // And a second failure of another kind: a folder where a file goes.
        source(&rig, "z.txt", b"blocked");
        fs::create_dir_all(rig.dst_dir.join("z.txt/inside")).unwrap();
        let output = rig.copy(&["--retries", "0"]);
        assert_eq!(output.status.code(), Some(2), "{}", rig.said(&output));
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            said.contains(
                "Everything else in the manifest landed; re-run the same command to converge \
                 the rest. A name that is the same file as another at the destination is not \
                 copied however often the command runs: rename one of the two at the source."
            ),
            "{}",
            rig.said(&output)
        );
    }
}
