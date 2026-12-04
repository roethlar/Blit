//! mirror-list-deletes-unlisted (`.review/findings/mirror-list-deletes-unlisted.md`,
//! `docs/plan/LIST_JOBS.md` slice 1): `mirror` with `--files-from` is
//! refused — under every delete scope, with or without `-y`, with or
//! without `--dry-run` — before anything is read, copied or deleted, on
//! every route: between two local folders, pushed to a daemon, pulled from
//! one, and daemon to daemon.
//!
//! Measured (release `ebc9d81c`, Linux): `blit mirror -y --delete-scope all
//! --files-from list src/ dst/` deleted every destination file the list
//! did not name, exit 0; with the list's lines written `./a.txt` nothing
//! matched, nothing was copied, and the WHOLE destination was deleted.
//!
//! What is not refused: a mirror's retry. It sends the files that failed,
//! as a copy of exactly those, and deletes nothing — in the run (its retry
//! passes) and afterwards (`blit jobs retry`), through a daemon as between
//! two local folders (the local route is pinned by
//! `job_retry::a_mirrors_retry_deletes_nothing` and
//! `retry_pass::mirror_with_retries_still_deletes_and_still_shields`).

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

/// The refusal's words, as the command prints them.
const REFUSAL: &str = "mirror does not take --files-from: a list chooses files, and a mirror \
                       would delete what it does not name. Use copy --files-from to copy the \
                       listed files.";
/// The exit status of every option refusal (`move --null`, `mirror --null`).
const EXIT_REFUSED: i32 = 1;
const EXIT_PARTIAL_FAILURE: i32 = 2;

fn blit(ctx: &TestContext, args: &[&str]) -> Output {
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(Stdio::null());
    run_with_timeout(cmd, Duration::from_secs(120))
}

fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Every entry under `root` — a file by its bytes, a directory as `None`.
fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                out.insert(rel, None);
                walk(root, &path, out);
            } else {
                out.insert(rel, Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Empty `dir` and give it `files` (`rel`, body) and the empty folders
/// `dirs`.
fn refill(dir: &Path, files: &[(&str, &str)], dirs: &[&str]) {
    fs::create_dir_all(dir).unwrap();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
    }
    for (rel, body) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    for rel in dirs {
        fs::create_dir_all(dir.join(rel)).unwrap();
    }
}

fn local_arg(path: &Path) -> String {
    format!("{}/", path.display())
}

fn remote_arg(port: u16) -> String {
    format!("127.0.0.1:{port}:/test/")
}

/// One route's two ends: the arguments that name them and the folders
/// that hold them.
struct Route {
    name: &'static str,
    from: String,
    to: String,
    source: PathBuf,
    destination: PathBuf,
    /// The second daemon of a daemon-to-daemon route, held for the test.
    _second: Option<SpawnedDaemon>,
}

fn route(ctx: &TestContext, name: &'static str) -> Route {
    let (src, dst) = (ctx.workspace.join("src"), ctx.workspace.join("dst"));
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    let daemon = remote_arg(ctx.daemon_port);
    match name {
        "local" => Route {
            name,
            from: local_arg(&src),
            to: local_arg(&dst),
            source: src,
            destination: dst,
            _second: None,
        },
        "push" => Route {
            name,
            from: local_arg(&src),
            to: daemon,
            source: src,
            destination: ctx.module_dir.clone(),
            _second: None,
        },
        "pull" => Route {
            name,
            from: daemon,
            to: local_arg(&dst),
            source: ctx.module_dir.clone(),
            destination: dst,
            _second: None,
        },
        "daemon to daemon" => {
            let second = ctx.spawn_second_daemon(
                "daemon_dst",
                &DaemonOptions {
                    delegation: true,
                    ..Default::default()
                },
            );
            Route {
                name,
                from: daemon,
                to: remote_arg(second.port),
                source: ctx.module_dir.clone(),
                destination: second.module_dir.clone(),
                _second: Some(second),
            }
        }
        other => panic!("no route {other}"),
    }
}

/// The finding's command, refused on `route`: for each delete scope and
/// each list — one that names a file the source holds, and one whose lines
/// are written `./a.txt`, the measured wipe — with `-y`, without it (nobody
/// to answer), and as a dry run. Each is refused in the refusal's words,
/// with the exit status of the other option refusals, before anything is
/// announced, asked or done; both trees are byte for byte as they were.
fn the_measured_command_is_refused(route_name: &'static str) {
    let ctx = TestContext::new();
    let route = route(&ctx, route_name);
    let plain = ctx.workspace.join("plain.txt");
    fs::write(&plain, "a.txt\n").unwrap();
    let dotted = ctx.workspace.join("dotted.txt");
    fs::write(&dotted, "./a.txt\n./b.txt\n").unwrap();
    let (plain, dotted) = (plain.to_str().unwrap(), dotted.to_str().unwrap());

    refill(
        &route.source,
        &[("a.txt", "alpha"), ("b.txt", "beta"), ("sub/c.txt", "deep")],
        &[],
    );
    refill(
        &route.destination,
        &[
            ("a.txt", "the destination's own a"),
            ("only.txt", "only at the destination"),
            ("keep/precious.txt", "precious"),
            ("sub/c.txt", "the destination's own c"),
        ],
        &["empty"],
    );
    let (source_before, destination_before) = (tree(&route.source), tree(&route.destination));

    let cases: [&[&str]; 8] = [
        // The measured wipe first: with the refusal gone, this one empties
        // the destination.
        &["-y", "--delete-scope", "all", "--files-from", dotted],
        &["-y", "--delete-scope", "all", "--files-from", plain],
        &["-y", "--delete-scope", "subset", "--files-from", dotted],
        &["-y", "--delete-scope", "subset", "--files-from", plain],
        &["-y", "--files-from", dotted],
        &["-y", "--files-from", plain],
        &["--delete-scope", "all", "--files-from", plain],
        &[
            "--dry-run",
            "-y",
            "--delete-scope",
            "all",
            "--files-from",
            dotted,
        ],
    ];
    for options in cases {
        let mut args = vec!["mirror"];
        args.extend(options);
        args.extend([route.from.as_str(), route.to.as_str()]);
        let ran = blit(&ctx, &args);
        let case = format!("{}: blit {}", route.name, args.join(" "));
        assert_eq!(
            tree(&route.destination),
            destination_before,
            "{case}: the destination must be as it was\n{}",
            said(&ran)
        );
        assert_eq!(
            tree(&route.source),
            source_before,
            "{case}: the source must be as it was\n{}",
            said(&ran)
        );
        assert_eq!(
            ran.status.code(),
            Some(EXIT_REFUSED),
            "{case}: refused like the other option refusals\n{}",
            said(&ran)
        );
        let words = said(&ran);
        assert!(words.contains(REFUSAL), "{case}: says why\n{words}");
        for never in ["starting mirror", "Continue?", "Mirror complete", "Deleted"] {
            assert!(
                !words.contains(never),
                "{case}: refused before {never:?}\n{words}"
            );
        }
    }
}

#[test]
fn a_mirror_given_a_list_is_refused_between_two_local_folders() {
    the_measured_command_is_refused("local");
}

#[test]
fn a_mirror_given_a_list_is_refused_pushed_to_a_daemon() {
    the_measured_command_is_refused("push");
}

#[test]
fn a_mirror_given_a_list_is_refused_pulled_from_a_daemon() {
    the_measured_command_is_refused("pull");
}

#[test]
fn a_mirror_given_a_list_is_refused_daemon_to_daemon() {
    the_measured_command_is_refused("daemon to daemon");
}

fn listing(ctx: &TestContext) -> serde_json::Value {
    let listed = blit(ctx, &["jobs", "list", "--json"]);
    assert!(listed.status.success(), "{}", said(&listed));
    serde_json::from_slice(&listed.stdout).unwrap()
}

/// cr-ecm4-4, for this refusal: a `mirror --files-from` given `--save` and
/// `--export` keeps nothing of itself — the job saved under that name
/// before is still the one saved, no job file is written, and no run is
/// recorded. Saving came first once: a refused command replaced a working
/// job with one that can never run.
#[test]
fn a_refused_mirror_saves_no_job_and_replaces_none() {
    let ctx = TestContext::new();
    let (src, dst) = (ctx.workspace.join("src"), ctx.workspace.join("dst"));
    refill(&src, &[("a.txt", "alpha")], &[]);
    refill(&dst, &[("only.txt", "kept")], &[]);
    let list = ctx.workspace.join("list.txt");
    fs::write(&list, "a.txt\n").unwrap();

    let saved = blit(
        &ctx,
        &[
            "copy",
            "--dry-run",
            "--save",
            "nightly",
            &local_arg(&src),
            &local_arg(&dst),
        ],
    );
    assert!(saved.status.success(), "{}", said(&saved));
    let runs_before = listing(&ctx)["jobs"].as_array().unwrap().len();

    let refused = blit(
        &ctx,
        &[
            "mirror",
            "-y",
            "--delete-scope",
            "all",
            "--save",
            "nightly",
            "--export",
            "job.json",
            "--files-from",
            list.to_str().unwrap(),
            &local_arg(&src),
            &local_arg(&dst),
        ],
    );
    assert_eq!(
        refused.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        said(&refused)
    );
    assert!(said(&refused).contains(REFUSAL), "{}", said(&refused));
    let listed = listing(&ctx);
    assert_eq!(listed["saved"][0]["name"], "nightly", "{listed}");
    assert_eq!(
        listed["saved"][0]["verb"], "copy",
        "the job saved before is still the one saved: {listed}"
    );
    assert_eq!(
        listed["jobs"].as_array().unwrap().len(),
        runs_before,
        "no run is recorded: {listed}"
    );
    assert!(!ctx.workspace.join("job.json").exists(), "no job file");
    assert_eq!(
        tree(&dst),
        BTreeMap::from([("only.txt".into(), Some(b"kept".to_vec()))])
    );
}

/// A job that holds `mirror` and a list — saved by an earlier build, or a
/// job file edited by hand — is refused when it is run, and nothing
/// changes: locally, and pushed to a daemon. LIST_JOBS slice 2: an earlier
/// build's job kept the list's lines, and is refused as such (rule 14) —
/// it was refused in the mirror's words; a job of this build's form, its
/// selection edited into a mirror, is refused as it is read: a list's job
/// is a copy. (This build saves no such job: each is made here from a job
/// saved with no list, and written as the earlier build, or a hand, would.)
#[test]
fn a_mirror_job_that_holds_a_list_is_refused_when_run() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let dst = ctx.workspace.join("dst");
    for (name, to, destination) in [
        ("local", local_arg(&dst), dst.clone()),
        (
            "pushed",
            remote_arg(ctx.daemon_port),
            ctx.module_dir.clone(),
        ),
    ] {
        refill(&src, &[("a.txt", "alpha")], &[]);
        for (form, words) in [
            (
                "earlier",
                "saved with a --files-from list by an earlier blit",
            ),
            ("edited", "its list's selection is refused"),
        ] {
            let job = format!("{form}-{name}");
            let saved = blit(&ctx, &["copy", "--save", &job, &local_arg(&src), &to]);
            assert!(saved.status.success(), "{name}: {}", said(&saved));
            refill(
                &destination,
                &[("a.txt", "old"), ("only.txt", "not listed")],
                &["empty"],
            );
            let before = (tree(&src), tree(&destination));
            let path = ctx
                .config_dir
                .join("jobs")
                .join("saved")
                .join(format!("{job}.json"));
            let mut file: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            if form == "earlier" {
                // As an earlier build saved `mirror -y --delete-scope all
                // --files-from list.txt`, the list's line written `./a.txt`:
                // the measured wipe.
                file["spec"]["files_from"] = serde_json::json!(["./a.txt"]);
            } else {
                file["spec"]["selection"] = serde_json::json!({
                    "format": "blit-selection",
                    "version": 1,
                    "list": "list.txt",
                    "lines": 1,
                    "skipped": 0,
                    "entries": [{ "number": 1, "line": 1, "was": "file", "names": ["a.txt"] }],
                });
            }
            file["spec"]["verb"] = "mirror".into();
            file["spec"]["options"]["dry_run"] = false.into();
            file["spec"]["options"]["delete_scope"] = "all".into();
            file["spec"]["options"]["yes"] = true.into();
            let edited = serde_json::to_vec_pretty(&file).unwrap();
            fs::write(&path, &edited).unwrap();
            let by_hand = ctx.workspace.join(format!("{job}.json"));
            fs::write(&by_hand, &edited).unwrap();

            for target in [job.clone(), format!("./{job}.json")] {
                let ran = blit(&ctx, &["jobs", "run", &target]);
                let case = format!("{name}, {form}: blit jobs run {target}");
                assert_eq!(
                    (tree(&src), tree(&destination)),
                    before,
                    "{case}: nothing changes\n{}",
                    said(&ran)
                );
                assert_eq!(
                    ran.status.code(),
                    Some(EXIT_REFUSED),
                    "{case}\n{}",
                    said(&ran)
                );
                assert!(said(&ran).contains(words), "{case}\n{}", said(&ran));
            }
        }
    }
}

/// `mirror --help` does not offer `--files-from`, which it refuses; `copy
/// --help` still does.
#[test]
fn mirror_help_does_not_offer_files_from() {
    let help = |verb: &str| {
        let mut cmd = common::cli_command();
        cmd.args([verb, "--help"]).stdin(Stdio::null());
        let output = run_with_timeout(cmd, Duration::from_secs(60));
        assert!(output.status.success(), "{verb}: {}", said(&output));
        said(&output)
    };
    let mirror = help("mirror");
    assert!(!mirror.contains("--files-from"), "{mirror}");
    let copy = help("copy");
    assert!(copy.contains("--files-from"), "{copy}");
}

fn counter_lines(counters: &Path, event: &str) -> Vec<u64> {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == event).then(|| value.parse::<u64>().ok()).flatten()
        })
        .collect()
}

fn wait_for_counter(counters: &Path, event: &str, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if !counter_lines(counters, event).is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("no `{event}` counter within {timeout:?}");
}

fn spawn(ctx: &TestContext, args: &[&str]) -> Child {
    Command::new(&ctx.cli_bin)
        .current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit")
}

/// Two source files; at the destination a folder stands where one of them
/// goes, so it cannot land, and a file the source lacks.
fn blocked(route: &Route) {
    refill(
        &route.source,
        &[("landed.txt", "alpha"), ("blocked.txt", "lands on retry")],
        &[],
    );
    refill(
        &route.destination,
        &[("stale.txt", "extraneous")],
        &["blocked.txt"],
    );
}

/// A mirror's retry is not a mirror given a list. On `route`, a mirror
/// under `--delete-scope all` whose one file cannot land: its retry pass,
/// with the file freed during the wait, sends the file and deletes nothing
/// it had not already; and `blit jobs retry` of the run sends the file and
/// deletes nothing, a file put at the destination since included. Neither
/// is refused, though each sends a list of the files that failed.
fn a_mirrors_retry_sends_its_failed_file_and_deletes_nothing(route_name: &'static str) {
    let ctx = TestContext::new();
    let route = route(&ctx, route_name);

    // In the run: the retry pass.
    blocked(&route);
    let counters = ctx.workspace.join("counters.txt");
    let child = spawn(
        &ctx,
        &[
            "--diagnostics-counter-file",
            counters.to_str().unwrap(),
            "mirror",
            "--yes",
            "--delete-scope",
            "all",
            "--retries",
            "1",
            "--retry-wait",
            "4",
            &route.from,
            &route.to,
        ],
    );
    wait_for_counter(&counters, "retry_wait_seconds", Duration::from_secs(60));
    fs::remove_dir_all(route.destination.join("blocked.txt")).unwrap();
    fs::write(
        route.destination.join("late.txt"),
        "put there during the wait",
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    let case = format!("{}: the retry pass", route.name);
    assert_eq!(output.status.code(), Some(0), "{case}\n{}", said(&output));
    assert!(
        !said(&output).contains(REFUSAL),
        "{case}\n{}",
        said(&output)
    );
    assert_eq!(counter_lines(&counters, "retry_pass"), vec![1], "{case}");
    assert_eq!(
        tree(&route.destination),
        BTreeMap::from([
            ("blocked.txt".into(), Some(b"lands on retry".to_vec())),
            ("landed.txt".into(), Some(b"alpha".to_vec())),
            (
                "late.txt".into(),
                Some(b"put there during the wait".to_vec())
            ),
        ]),
        "{case}: the main pass deleted stale.txt; the retry pass sent its file and deleted \
         nothing\n{}",
        said(&output)
    );

    // Afterwards: `blit jobs retry`.
    blocked(&route);
    let first = blit(
        &ctx,
        &[
            "mirror",
            "--yes",
            "--delete-scope",
            "all",
            "--retries",
            "0",
            &route.from,
            &route.to,
        ],
    );
    let case = format!("{}: blit jobs retry", route.name);
    assert_eq!(
        first.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "{case}\n{}",
        said(&first)
    );
    assert!(!route.destination.join("stale.txt").exists(), "{case}");
    let run_id = listing(&ctx)["jobs"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    fs::remove_dir_all(route.destination.join("blocked.txt")).unwrap();
    fs::write(route.destination.join("late.txt"), "put there since").unwrap();
    let retried = blit(&ctx, &["jobs", "retry", &run_id]);
    assert!(retried.status.success(), "{case}\n{}", said(&retried));
    assert!(
        !said(&retried).contains(REFUSAL),
        "{case}\n{}",
        said(&retried)
    );
    assert_eq!(
        tree(&route.destination),
        BTreeMap::from([
            ("blocked.txt".into(), Some(b"lands on retry".to_vec())),
            ("landed.txt".into(), Some(b"alpha".to_vec())),
            ("late.txt".into(), Some(b"put there since".to_vec())),
        ]),
        "{case}: the failed file sent, nothing deleted\n{}",
        said(&retried)
    );
}

#[test]
fn a_mirrors_retry_pushed_to_a_daemon_sends_its_failed_file_and_deletes_nothing() {
    a_mirrors_retry_sends_its_failed_file_and_deletes_nothing("push");
}

#[test]
fn a_mirrors_retry_pulled_from_a_daemon_sends_its_failed_file_and_deletes_nothing() {
    a_mirrors_retry_sends_its_failed_file_and_deletes_nothing("pull");
}

#[test]
fn a_mirrors_retry_daemon_to_daemon_sends_its_failed_file_and_deletes_nothing() {
    a_mirrors_retry_sends_its_failed_file_and_deletes_nothing("daemon to daemon");
}
