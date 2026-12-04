//! LIST_JOBS (`docs/plan/LIST_JOBS.md`) slice 2, by the real binary: a
//! list's job between two local paths — its selection run as the manifest.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use common::{cli_bin, run_with_timeout, TestContext};

/// `blit <args>` in `cwd`, with the test's own per-user folder and nothing
/// to read on its standard input.
fn blit_in(ctx: &TestContext, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(cli_bin());
    cmd.current_dir(cwd)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(std::process::Stdio::null());
    run_with_timeout(cmd, Duration::from_secs(60))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\n--- stdout\n{}--- stderr\n{}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    )
}

/// Every path below `dir`, sorted.
fn landed(dir: &Path) -> Vec<String> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut found: Vec<String> = walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    found.sort();
    found
}

/// `src/` with `a.txt`, `b.txt`, `photos/p1.jpg`, `photos/trip/p2.jpg` and
/// `other/o.txt`, in the test's workspace.
fn tree(ctx: &TestContext) -> PathBuf {
    let src = ctx.workspace.join("src");
    fs::create_dir_all(src.join("photos/trip")).unwrap();
    fs::create_dir_all(src.join("other")).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    fs::write(src.join("photos/p1.jpg"), b"p1").unwrap();
    fs::write(src.join("photos/trip/p2.jpg"), b"p2").unwrap();
    fs::write(src.join("other/o.txt"), b"o").unwrap();
    src
}

fn saved_file(ctx: &TestContext, name: &str) -> PathBuf {
    ctx.config_dir
        .join("jobs")
        .join("saved")
        .join(format!("{name}.json"))
}

/// A saved job `name` of `copy src/ dst/` whose spec holds `entries` as its
/// selection — made as the slice's own save makes one, by hand, from a job
/// saved without a list on this machine.
fn job_with_selection(ctx: &TestContext, name: &str, entries: serde_json::Value) {
    let made = blit_in(
        ctx,
        &ctx.workspace,
        &["copy", "--save", name, "--dry-run", "src/", "dst/"],
    );
    assert!(made.status.success(), "{}", said(&made));
    let path = saved_file(ctx, name);
    let mut job: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    job["spec"]["options"]["dry_run"] = false.into();
    job["spec"]["selection"] = serde_json::json!({
        "format": "blit-selection",
        "version": 1,
        "list": "list.txt",
        "lines": 3,
        "skipped": 0,
        "entries": entries,
    });
    fs::write(&path, serde_json::to_vec_pretty(&job).unwrap()).unwrap();
}

/// LIST_JOBS "Running": a job's selection is its manifest — a listed folder
/// as it stands when the job runs, a listed file — and nothing else of the
/// source is copied.
#[test]
fn a_saved_selection_runs_its_entries_and_nothing_else() {
    let ctx = TestContext::new();
    tree(&ctx);
    job_with_selection(
        &ctx,
        "picked",
        serde_json::json!([
            { "number": 1, "line": 1, "was": "folder", "names": ["photos"] },
            { "number": 2, "line": 2, "was": "file", "names": ["a.txt"] },
        ]),
    );
    fs::write(ctx.workspace.join("src/photos/added.jpg"), b"new").unwrap();
    let ran = blit_in(&ctx, &ctx.workspace, &["jobs", "run", "picked"]);
    assert!(ran.status.success(), "{}", said(&ran));
    assert_eq!(
        landed(&ctx.workspace.join("dst")),
        [
            "a.txt",
            "photos",
            "photos/added.jpg",
            "photos/p1.jpg",
            "photos/trip",
            "photos/trip/p2.jpg"
        ]
    );
}

/// LIST_JOBS "Running": an entry gone since resolving, and one no longer
/// what it was, are skipped and said by their numbers; the rest is copied;
/// exit 2; the run's record says it did not succeed, and how many.
#[test]
fn an_entry_gone_or_changed_since_resolving_is_skipped_said_and_exits_2() {
    let ctx = TestContext::new();
    let src = tree(&ctx);
    job_with_selection(
        &ctx,
        "picked",
        serde_json::json!([
            { "number": 1, "line": 1, "was": "file", "names": ["gone.txt"] },
            { "number": 2, "line": 2, "was": "file", "names": ["photos"] },
            { "number": 3, "line": 3, "was": "file", "names": ["b.txt"] },
        ]),
    );
    let ran = blit_in(&ctx, &ctx.workspace, &["jobs", "run", "picked"]);
    assert_eq!(ran.status.code(), Some(2), "{}", said(&ran));
    assert_eq!(landed(&ctx.workspace.join("dst")), ["b.txt"]);
    let out = text(&ran.stdout);
    assert!(
        out.contains("2 of the job's 3 listed entries skipped"),
        "{}",
        said(&ran)
    );
    assert!(
        out.contains("entry 1 `gone.txt` (a file when the list was resolved): it is gone"),
        "{}",
        said(&ran)
    );
    assert!(
        out.contains(
            "entry 2 `photos` (a file when the list was resolved): a folder stands there now"
        ),
        "{}",
        said(&ran)
    );
    let listed = blit_in(&ctx, &ctx.workspace, &["jobs", "list", "--json"]);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["jobs"][0]["outcome"], "failed", "{listed}");
    assert_eq!(listed["jobs"][0]["entries_skipped"], 2, "{listed}");
    // Nothing of the source the selection does not name was copied.
    assert!(src.join("a.txt").exists());
}

/// LIST_JOBS "The saved selection": a job file whose selection holds a name
/// that is no plain name is refused as it is read — nothing is run.
#[test]
fn a_job_file_whose_selection_is_not_plain_names_is_refused_as_it_is_read() {
    let ctx = TestContext::new();
    tree(&ctx);
    for bad in [
        serde_json::json!([{ "number": 1, "line": 1, "was": "file", "names": [".."] }]),
        serde_json::json!([{ "number": 1, "line": 1, "was": "file", "names": ["a/b"] }]),
        serde_json::json!([
            { "number": 1, "line": 1, "was": "folder", "names": ["photos"] },
            { "number": 2, "line": 2, "was": "file", "names": ["photos", "p1.jpg"] },
        ]),
    ] {
        job_with_selection(&ctx, "edited", bad.clone());
        let ran = blit_in(&ctx, &ctx.workspace, &["jobs", "run", "edited"]);
        assert_eq!(ran.status.code(), Some(1), "{bad}: {}", said(&ran));
        assert!(
            text(&ran.stderr).contains("its list's selection is refused"),
            "{bad}: {}",
            said(&ran)
        );
        assert!(landed(&ctx.workspace.join("dst")).is_empty(), "{bad}");
    }
}
