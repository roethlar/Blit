//! TRANSFER_RULINGS T1 (AC-1, D-2026-11-27-4): a destination file of the
//! source's size is up to date only when its time — whole seconds,
//! compared exactly — is the source's too; newer or older, it is copied.
//! Held with the real binaries on each of the four routes — local, a push
//! to a daemon, a pull from one, and daemon to daemon — with `blit check`
//! asked before and after each copy, and agreeing with it.
//!
//! The rule itself is tested as a rule in one place only
//! (`blit_core::manifest`'s own guard); these tests hold what each route
//! does with it: the bytes and the time that end at the destination, the
//! count a run reports, and that a second run copies nothing — times at
//! and before 1970 among them, which arrived unstamped over the wire.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use blit_core::wire_metadata::{system_time_of, unix_seconds};
use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

const B: i64 = 1_700_000_000;
const YEAR: i64 = 365 * 86_400;
const BIG: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonToDaemon,
}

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
}

impl Rig {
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
                }
            }
        }
    }

    fn blit(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
    }

    /// `blit <verb> --yes [extra] SRC DST`, which must succeed.
    fn transfer(&self, verb: &str, extra: &[&str]) -> std::process::Output {
        let mut args = vec![verb, "--yes"];
        args.extend_from_slice(extra);
        args.push(&self.src_arg);
        args.push(&self.dst_arg);
        let output = self.blit(&args);
        assert!(
            output.status.success(),
            "{:?}: blit {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            self.route,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// The count of files a `--json` run reports transferred.
    fn copied(&self, verb: &str, extra: &[&str]) -> u64 {
        let mut with_json = vec!["--json"];
        with_json.extend_from_slice(extra);
        let output = self.transfer(verb, &with_json);
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "{:?}: one JSON document ({e}):\n{}",
                self.route,
                String::from_utf8_lossy(&output.stdout)
            )
        });
        doc["files_transferred"]
            .as_u64()
            .unwrap_or_else(|| panic!("{:?}: files_transferred in {doc}", self.route))
    }

    /// `blit check SRC DST --json` over the two trees as this machine
    /// holds them: (matching, differing, missing on the destination).
    fn check(&self) -> (u64, BTreeSet<String>, BTreeSet<String>) {
        let output = self.blit(&[
            "check",
            "--json",
            self.src_dir.to_str().unwrap(),
            self.dst_dir.to_str().unwrap(),
        ]);
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "{:?}: check --json ({e}):\n{}\n{}",
                self.route,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert!(
            doc["errors"].as_array().is_some_and(Vec::is_empty),
            "{:?}: check errors: {doc}",
            self.route
        );
        let names = |key: &str| -> BTreeSet<String> {
            doc[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| match entry {
                    serde_json::Value::String(name) => name.clone(),
                    entry => entry["path"].as_str().unwrap().to_string(),
                })
                .collect()
        };
        (
            doc["matching"].as_u64().unwrap(),
            names("differing"),
            names("missing_on_dest"),
        )
    }
}

/// The time `seconds` since 1970 and `nanos` past it: the nanoseconds
/// count forward, before 1970 as after.
fn time_at(seconds: i64, nanos: u32) -> SystemTime {
    system_time_of(seconds) + Duration::from_nanos(u64::from(nanos))
}

fn write_at(path: &Path, bytes: &[u8], (seconds, nanos): (i64, u32)) {
    fs::write(path, bytes).unwrap();
    fs::set_times(
        path,
        fs::FileTimes::new().set_modified(time_at(seconds, nanos)),
    )
    .unwrap();
}

fn time_of(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

/// The second a file time falls in — the floor, before 1970 as after.
fn second_of(time: SystemTime) -> i64 {
    unix_seconds(time)
}

/// One entry of the fixture: its name, the source's bytes and time, and
/// what stands at the destination first (bytes and time), if anything.
struct Entry {
    name: &'static str,
    src: (Vec<u8>, (i64, u32)),
    dst: Option<(Vec<u8>, (i64, u32))>,
}

fn small(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(16, b'.');
    bytes
}

fn big(fill: u8) -> Vec<u8> {
    vec![fill; BIG]
}

/// Every case of AC-1 on one tree. All of a pair are of one size; a time
/// is (seconds, nanoseconds), the source's mostly a quarter second into
/// its second so that a destination in the same second but at another
/// fraction is the same second and no more.
fn fixture() -> Vec<Entry> {
    let src_at = (B, 250_000_000);
    vec![
        Entry {
            name: "newer.txt",
            src: (small("source newer"), src_at),
            dst: Some((small("dest newer"), (B + 3600, 0))),
        },
        Entry {
            name: "older.txt",
            src: (small("source older"), src_at),
            dst: Some((small("dest older"), (B - 3600, 0))),
        },
        Entry {
            name: "plus_one.txt",
            src: (small("source plus"), src_at),
            dst: Some((small("dest plus"), (B + 1, 250_000_000))),
        },
        Entry {
            name: "minus_one.txt",
            src: (small("source minus"), src_at),
            dst: Some((small("dest minus"), (B - 1, 250_000_000))),
        },
        Entry {
            name: "same_second.txt",
            src: (small("source same"), src_at),
            dst: Some((small("dest same"), (B, 900_000_000))),
        },
        Entry {
            name: "epoch.txt",
            src: (small("source epoch"), (0, 0)),
            dst: None,
        },
        Entry {
            name: "year_before.txt",
            src: (small("source year"), (-YEAR, 0)),
            dst: None,
        },
        Entry {
            name: "half_before.txt",
            src: (small("source half"), (-1, 500_000_000)),
            dst: None,
        },
        Entry {
            name: "fraction.txt",
            src: (small("source fraction"), (B, 123_456_700)),
            dst: None,
        },
        // Large enough to go as a file of its own, not in a batch.
        Entry {
            name: "big_newer.bin",
            src: (big(b's'), src_at),
            dst: Some((big(b'd'), (B + 7200, 0))),
        },
        Entry {
            name: "big_half_before.bin",
            src: (big(b'h'), (-2, 500_000_000)),
            dst: None,
        },
    ]
}

/// What the default comparison leaves alone: the source's size and second.
const LEFT_ALONE: &[&str] = &["same_second.txt"];

fn plant(rig: &Rig, entries: &[Entry]) {
    for entry in entries {
        write_at(&rig.src_dir.join(entry.name), &entry.src.0, entry.src.1);
        if let Some((bytes, at)) = &entry.dst {
            write_at(&rig.dst_dir.join(entry.name), bytes, *at);
        }
    }
}

/// Every case of AC-1 on one route.
fn the_default_comparison_on(route: Route) {
    let rig = Rig::new(route);
    let entries = fixture();
    plant(&rig, &entries);
    let all: BTreeSet<String> = entries.iter().map(|e| e.name.to_string()).collect();
    let expected_copied: BTreeSet<String> = all
        .iter()
        .filter(|name| !LEFT_ALONE.contains(&name.as_str()))
        .cloned()
        .collect();

    // `check` first: what it calls differing or missing is what `copy`
    // will copy — one second apart either way included.
    let (matching, differing, missing) = rig.check();
    let check_says: BTreeSet<String> = differing.union(&missing).cloned().collect();
    assert_eq!(
        check_says, expected_copied,
        "{route:?}: check before the copy"
    );
    assert_eq!(
        matching,
        LEFT_ALONE.len() as u64,
        "{route:?}: check matching"
    );
    assert!(
        differing.contains("plus_one.txt") && differing.contains("minus_one.txt"),
        "{route:?}: a same-size file one second apart differs: {differing:?}"
    );

    // The copy: exactly those, newer destinations among them.
    let copied = rig.copied("copy", &[]);
    assert_eq!(
        copied,
        expected_copied.len() as u64,
        "{route:?}: files transferred"
    );
    for entry in &entries {
        let dst = rig.dst_dir.join(entry.name);
        let landed = time_of(&dst);
        let (src_s, src_ns) = entry.src.1;
        let src_time = time_at(src_s, src_ns);
        if LEFT_ALONE.contains(&entry.name) {
            let (bytes, (s, ns)) = entry.dst.as_ref().unwrap();
            assert!(
                &fs::read(&dst).unwrap() == bytes,
                "{route:?}: {} untouched",
                entry.name
            );
            assert_eq!(
                landed,
                time_at(*s, *ns),
                "{route:?}: {} keeps its time",
                entry.name
            );
            continue;
        }
        assert!(
            fs::read(&dst).unwrap() == entry.src.0,
            "{route:?}: {} holds the source's bytes",
            entry.name
        );
        assert_eq!(
            second_of(landed),
            second_of(src_time),
            "{route:?}: {} has the source's second ({landed:?} for {src_time:?})",
            entry.name
        );
        if route == Route::Local {
            // A copy between two local paths keeps the fraction.
            assert_eq!(
                landed, src_time,
                "{route:?}: {} keeps the source's time to the fraction",
                entry.name
            );
        }
    }

    // `check` after: everything matches — what `copy` left alone too.
    let (matching, differing, missing) = rig.check();
    assert!(
        differing.is_empty() && missing.is_empty(),
        "{route:?}: check after the copy: differing {differing:?}, missing {missing:?}"
    );
    assert_eq!(
        matching,
        all.len() as u64,
        "{route:?}: check matching after"
    );

    // A second run copies nothing: the times at and before 1970 were
    // stamped, and the newer destination is the source's now.
    assert_eq!(rig.copied("copy", &[]), 0, "{route:?}: the second run");
    let words = String::from_utf8_lossy(&rig.transfer("copy", &[]).stdout).into_owned();
    match route {
        Route::Local => assert!(words.contains("Up to date"), "{route:?}: {words}"),
        Route::Push => assert!(
            words.contains("Remote already up to date"),
            "{route:?}: {words}"
        ),
        Route::Pull | Route::DaemonToDaemon => {}
    }

    // `--size-only` leaves a newer destination of the source's size; the
    // default then copies it.
    let newer = rig.dst_dir.join("newer.txt");
    write_at(&newer, &small("dest newer"), (B + 3600, 0));
    assert_eq!(
        rig.copied("copy", &["--size-only"]),
        0,
        "{route:?}: --size-only"
    );
    assert_eq!(fs::read(&newer).unwrap(), small("dest newer"), "{route:?}");
    assert_eq!(
        rig.copied("copy", &[]),
        1,
        "{route:?}: the default copies it"
    );
    assert_eq!(
        fs::read(&newer).unwrap(),
        small("source newer"),
        "{route:?}"
    );

    // `mirror` compares as `copy` does: a newer destination is copied, one
    // at the source's second is not, and what the source lacks goes.
    write_at(&newer, &small("dest newer"), (B + 3600, 0));
    let extra = rig.dst_dir.join("extraneous.txt");
    fs::write(&extra, b"not in the source").unwrap();
    assert_eq!(rig.copied("mirror", &[]), 1, "{route:?}: mirror");
    assert_eq!(
        fs::read(&newer).unwrap(),
        small("source newer"),
        "{route:?}"
    );
    assert_eq!(
        fs::read(rig.dst_dir.join("same_second.txt")).unwrap(),
        small("dest same"),
        "{route:?}: mirror leaves the source's second alone"
    );
    assert!(
        !extra.exists(),
        "{route:?}: mirror removes the extraneous file"
    );

    // `--resume`: a destination of the source's size and another time is
    // copied as by any run — compared block by block, the blocks that
    // differ written — and ends with the source's bytes and second, before
    // 1970 too; a second run copies nothing.
    let resumed = [
        (
            "year_before.txt",
            small("dest year"),
            small("source year"),
            -YEAR,
        ),
        (
            "big_half_before.bin",
            big(b'x'),
            big(b'h'),
            second_of(time_at(-2, 500_000_000)),
        ),
    ];
    for (name, theirs, _, _) in &resumed {
        write_at(&rig.dst_dir.join(name), theirs, (B, 0));
    }
    assert_eq!(rig.copied("copy", &["--resume"]), 2, "{route:?}: --resume");
    for (name, _, ours, second) in &resumed {
        let dst = rig.dst_dir.join(name);
        assert!(
            fs::read(&dst).unwrap() == *ours,
            "{route:?}: {name} resumed to the source's bytes"
        );
        assert_eq!(
            second_of(time_of(&dst)),
            *second,
            "{route:?}: {name} resumed to the source's second"
        );
    }
    assert_eq!(
        rig.copied("copy", &["--resume"]),
        0,
        "{route:?}: --resume again"
    );
}

/// "Up to date" says every file is of the source's size and second. A run
/// whose only change failed — a directory stands where the file goes — is
/// not that: it exits 2 and never says it.
fn a_failed_run_is_never_up_to_date_on(route: Route) {
    let rig = Rig::new(route);
    write_at(&rig.src_dir.join("kept.txt"), b"kept", (B, 0));
    write_at(&rig.dst_dir.join("kept.txt"), b"kept", (B, 0));
    write_at(&rig.src_dir.join("blocked.txt"), b"blocked", (B, 0));
    fs::create_dir_all(rig.dst_dir.join("blocked.txt")).unwrap();
    fs::write(rig.dst_dir.join("blocked.txt/inside"), b"x").unwrap();
    let output = rig.blit(&[
        "copy",
        "--yes",
        "--retries",
        "0",
        &rig.src_arg,
        &rig.dst_arg,
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(2), "{route:?}: {stdout}");
    assert!(
        !stdout.to_lowercase().contains("up to date"),
        "{route:?}: a run with a failure is not up to date:\n{stdout}"
    );
}

#[test]
fn a_failed_local_run_is_never_up_to_date() {
    a_failed_run_is_never_up_to_date_on(Route::Local);
}

#[test]
fn a_failed_push_is_never_up_to_date() {
    a_failed_run_is_never_up_to_date_on(Route::Push);
}

#[test]
fn local_copy_compares_size_and_second_exactly() {
    the_default_comparison_on(Route::Local);
}

#[test]
fn push_compares_size_and_second_exactly() {
    the_default_comparison_on(Route::Push);
}

#[test]
fn pull_compares_size_and_second_exactly() {
    the_default_comparison_on(Route::Pull);
}

#[test]
fn daemon_to_daemon_compares_size_and_second_exactly() {
    the_default_comparison_on(Route::DaemonToDaemon);
}

/// json-transferred-zero: a local copy with nothing to do is up to date
/// whatever the comparison — in its words and in `--json`. Under
/// `--checksum` or `--size-only` it said "Copy complete", "Copied: 0
/// file(s)" and `"outcome": "transferred"`; by default, `up_to_date`.
#[test]
fn a_local_copy_with_nothing_to_do_is_up_to_date_whatever_the_comparison() {
    let rig = Rig::new(Route::Local);
    write_at(&rig.src_dir.join("a.txt"), b"one", (B, 0));
    write_at(&rig.src_dir.join("b.txt"), b"two", (B, 0));
    assert_eq!(rig.copied("copy", &[]), 2);
    for extra in [
        &[][..],
        &["--checksum"][..],
        &["--size-only"][..],
        &["--checksum", "--ignore-existing"][..],
    ] {
        let words = String::from_utf8_lossy(&rig.transfer("copy", extra).stdout).into_owned();
        assert!(
            words.starts_with("Up to date: 2 files examined, 0 changed"),
            "{extra:?}: {words}"
        );
        let mut with_json = vec!["--json"];
        with_json.extend_from_slice(extra);
        let doc: serde_json::Value =
            serde_json::from_slice(&rig.transfer("copy", &with_json).stdout).expect("JSON");
        assert_eq!(
            (&doc["outcome"], &doc["files_transferred"]),
            (&serde_json::json!("up_to_date"), &serde_json::json!(0)),
            "{extra:?}: {doc}"
        );
    }
}
