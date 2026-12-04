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

/// `blit <args>` in `cwd` with `input` on its standard input (closed when
/// `None`).
fn blit_answering(ctx: &TestContext, cwd: &Path, args: &[&str], input: Option<&str>) -> Output {
    use std::io::Write as _;
    let mut cmd = Command::new(cli_bin());
    cmd.current_dir(cwd)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn blit");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        if let Some(input) = input {
            let _ = stdin.write_all(input.as_bytes());
        }
    }
    child.wait_with_output().expect("blit ends")
}

/// The saved jobs' names, sorted.
fn saved_names(ctx: &TestContext) -> Vec<String> {
    let dir = ctx.config_dir.join("jobs").join("saved");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    entry
                        .file_name()
                        .to_str()?
                        .strip_suffix(".json")
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// How many runs this machine recorded.
fn runs(ctx: &TestContext) -> usize {
    let listed = blit_in(ctx, &ctx.workspace, &["jobs", "list", "--json"]);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    listed["jobs"].as_array().map_or(0, Vec::len)
}

/// The name in `Saved as job NAME.`
fn saved_as(output: &Output) -> String {
    let out = text(&output.stdout);
    let at = out
        .find("Saved as job ")
        .unwrap_or_else(|| panic!("no job saved: {}", said(output)));
    out[at + "Saved as job ".len()..]
        .split(". ")
        .next()
        .unwrap()
        .to_string()
}

/// LIST_JOBS rule 8, AC-5: a command with a list resolves it, saves a job
/// and copies nothing — no run is recorded, the job is listed — and says so
/// in rule 11's words and order; `blit jobs run NAME` then copies it, after
/// the list file is gone, and a file added to a listed folder since is
/// copied (AC-3).
#[test]
fn a_command_with_a_list_saves_a_job_copies_nothing_and_its_run_copies_it() {
    let ctx = TestContext::new();
    tree(&ctx);
    let list = ctx.workspace.join("list.txt");
    fs::write(&list, "# my picks\nphotos\n\na.txt \na.txt\n").unwrap();
    fs::write(ctx.workspace.join("src/a.txt "), b"a with a space").unwrap();
    let saved = blit_in(
        &ctx,
        &ctx.workspace,
        &["copy", "--files-from", "list.txt", "src/", "dst/"],
    );
    assert_eq!(saved.status.code(), Some(0), "{}", said(&saved));
    let out = text(&saved.stdout);
    let name = saved_as(&saved);
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("The list list.txt (5 lines): 3 entries (1 folder, 2 files); 0 lines skipped; 1 comment; 1 empty."),
        "{}",
        said(&saved)
    );
    assert!(
        out.contains("  folder photos (and everything in it"),
        "{out}"
    );
    let at = lines
        .iter()
        .position(|line| line.starts_with("Saved as job "))
        .unwrap();
    assert_eq!(
        lines[at],
        format!("Saved as job {name}. Nothing has been copied yet.")
    );
    assert_eq!(lines[at + 1], format!("Run it: blit jobs run {name}"));
    assert_eq!(lines[at + 2], "Saved jobs: blit jobs list");
    // Rule 9: the verb and the local time.
    assert!(
        name.starts_with("copy_20") && name.len() == "copy_2026-11-27_15-22-08".len(),
        "{name}"
    );
    assert!(
        landed(&ctx.workspace.join("dst")).is_empty(),
        "nothing copied"
    );
    assert_eq!(runs(&ctx), 0, "saving is not running");
    assert_eq!(saved_names(&ctx), std::slice::from_ref(&name));

    fs::remove_file(&list).unwrap();
    fs::write(ctx.workspace.join("src/photos/added.jpg"), b"new").unwrap();
    let ran = blit_in(&ctx, &ctx.workspace, &["jobs", "run", &name]);
    assert_eq!(ran.status.code(), Some(0), "{}", said(&ran));
    assert_eq!(
        landed(&ctx.workspace.join("dst")),
        [
            "a.txt",
            "a.txt ",
            "photos",
            "photos/added.jpg",
            "photos/p1.jpg",
            "photos/trip",
            "photos/trip/p2.jpg"
        ]
    );
    assert_eq!(
        fs::read(ctx.workspace.join("dst/a.txt ")).unwrap(),
        b"a with a space",
        "the line is the path exactly as written"
    );
    assert_eq!(runs(&ctx), 1);
}

/// AC-2 (Unix): `find . > list` and `find "$PWD/src" > list`, resolved and
/// run: the tree is copied, exit 0.
#[cfg(unix)]
#[test]
fn a_find_list_relative_or_full_copies_the_tree() {
    let ctx = TestContext::new();
    let src = tree(&ctx);
    for (case, from, shown) in [
        ("relative", src.clone(), "find ."),
        ("full", ctx.workspace.clone(), "find \"$PWD/src\""),
    ] {
        let target = if case == "relative" { "." } else { "src" };
        let target = if case == "full" {
            ctx.workspace.join(target).display().to_string()
        } else {
            target.to_string()
        };
        let found = Command::new("find")
            .arg(&target)
            .current_dir(&from)
            .output()
            .expect("find");
        let list = ctx.workspace.join(format!("{case}.txt"));
        fs::write(&list, &found.stdout).unwrap();
        let dst = ctx.workspace.join(format!("dst-{case}"));
        let ran = blit_in(
            &ctx,
            &ctx.workspace,
            &[
                "copy",
                "--now",
                "--files-from",
                list.to_str().unwrap(),
                "src/",
                &format!("{}/", dst.display()),
            ],
        );
        assert_eq!(ran.status.code(), Some(0), "{shown}: {}", said(&ran));
        assert_eq!(landed(&dst), landed(&src), "{shown}: the tree");
        assert!(
            text(&ran.stdout).contains("1 entry (1 folder)"),
            "{shown}: the root, every other line inside it: {}",
            said(&ran)
        );
    }
}

/// AC-3: a line outside the source, one that names nothing, and one that
/// climbs above it are each skipped with their line number and why, the
/// rest saved, exit 2; `--json` carries each skipped line's number and the
/// kind of its reason, and the job's facts (AC-5).
#[test]
fn a_line_that_cannot_be_acted_on_is_skipped_with_its_number_and_exits_2() {
    let ctx = TestContext::new();
    tree(&ctx);
    fs::write(ctx.workspace.join("outside.txt"), b"o").unwrap();
    let list = ctx.workspace.join("list.txt");
    fs::write(
        &list,
        format!(
            "a.txt\nnope.txt\n../outside.txt\n{}\n",
            ctx.workspace.join("outside.txt").display()
        ),
    )
    .unwrap();
    let saved = blit_in(
        &ctx,
        &ctx.workspace,
        &["copy", "--files-from", "list.txt", "src/", "dst/"],
    );
    assert_eq!(saved.status.code(), Some(2), "{}", said(&saved));
    let out = text(&saved.stdout);
    for line in [
        "  skipped: line 2 `nope.txt`: it names nothing in the source",
        "  skipped: line 3 `../outside.txt`: it climbs above the source with `..`",
        "  skipped: line 4 `",
    ] {
        assert!(out.contains(line), "{line}: {out}");
    }
    assert!(out.contains("it lies outside the source"), "{out}");
    assert!(landed(&ctx.workspace.join("dst")).is_empty());
    let json = blit_in(
        &ctx,
        &ctx.workspace,
        &["copy", "--json", "--files-from", "list.txt", "src/", "dst/"],
    );
    assert_eq!(json.status.code(), Some(2), "{}", said(&json));
    let document: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(document["job"]["saved"], true, "{document}");
    assert_eq!(document["job"]["ran"], false, "{document}");
    assert_eq!(document["list"]["entries"], 1, "{document}");
    assert_eq!(document["list"]["skipped"], 3, "{document}");
    let reasons: Vec<(u64, String)> = document["list"]["skipped_lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| {
            (
                line["line"].as_u64().unwrap(),
                line["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        [
            (2, "names_nothing".to_string()),
            (3, "climbs_above_the_source".into()),
            (4, "outside_the_source".into())
        ]
    );
    let name = document["job"]["name"].as_str().unwrap();
    assert!(saved_names(&ctx).contains(&name.to_string()));
}

/// AC-3, rule 13: a list holding a NUL, and one that is not text, are
/// refused whole — nothing saved, an earlier job of the name kept — and
/// say how to save the list; a UTF-16 list with its mark (Windows
/// PowerShell 5.1's `>`) is read.
#[test]
fn a_list_that_is_not_plain_text_is_refused_whole_and_saves_nothing() {
    let ctx = TestContext::new();
    tree(&ctx);
    let list = ctx.workspace.join("list.txt");
    fs::write(&list, "a.txt\n").unwrap();
    let first = blit_in(
        &ctx,
        &ctx.workspace,
        &[
            "copy",
            "--save",
            "kept",
            "--files-from",
            "list.txt",
            "src/",
            "dst/",
        ],
    );
    assert!(first.status.success(), "{}", said(&first));
    let before = fs::read(saved_file(&ctx, "kept")).unwrap();
    for bad in [&b"a.txt\nb\0.txt\n"[..], b"a.txt\n\xff\xfe\xfdb\n"] {
        fs::write(&list, bad).unwrap();
        let refused = blit_in(
            &ctx,
            &ctx.workspace,
            &[
                "copy",
                "--save",
                "kept",
                "--files-from",
                "list.txt",
                "src/",
                "dst/",
            ],
        );
        assert_eq!(refused.status.code(), Some(1), "{}", said(&refused));
        assert!(
            text(&refused.stderr).contains("the list is not plain text")
                && text(&refused.stderr).contains("Save it as UTF-8"),
            "{}",
            said(&refused)
        );
        assert_eq!(
            fs::read(saved_file(&ctx, "kept")).unwrap(),
            before,
            "kept as it was"
        );
        assert_eq!(saved_names(&ctx), ["kept"]);
    }
    let mut utf16 = vec![0xFF, 0xFE];
    for unit in "a.txt\r\nphotos\r\n".encode_utf16() {
        utf16.extend(unit.to_le_bytes());
    }
    fs::write(&list, utf16).unwrap();
    let read = blit_in(
        &ctx,
        &ctx.workspace,
        &["copy", "--now", "--files-from", "list.txt", "src/", "dst/"],
    );
    assert_eq!(read.status.code(), Some(0), "{}", said(&read));
    assert!(
        ctx.workspace.join("dst/a.txt").exists()
            && ctx.workspace.join("dst/photos/p1.jpg").exists()
    );
}

/// AC-6, rule 10: with a line skipped, `--now` asks; `l` shows the skipped
/// lines and asks again; `y` runs what resolved, exit 2; any other answer
/// leaves the job saved and not run, exit 2; `-y` runs without asking; with
/// nobody to answer, saved, not run, exit 1, naming `-y`.
#[test]
fn now_with_a_skipped_line_asks_and_runs_only_on_yes() {
    let ctx = TestContext::new();
    tree(&ctx);
    let list = ctx.workspace.join("list.txt");
    fs::write(&list, "a.txt\nnope.txt\n").unwrap();
    let args = ["copy", "--now", "--files-from", "list.txt", "src/", "dst/"];
    let dst = ctx.workspace.join("dst");
    for (input, code, ran) in [
        (Some("l\ny\n"), Some(2), true),
        (Some("n\n"), Some(2), false),
        (Some("\n"), Some(2), false),
        (None, Some(1), false),
    ] {
        let _ = fs::remove_dir_all(&dst);
        let output = blit_answering(&ctx, &ctx.workspace, &args, input);
        let case = format!("{input:?}");
        assert_eq!(output.status.code(), code, "{case}: {}", said(&output));
        let err = text(&output.stderr);
        assert!(
            err.contains("1 line did not match. Show list (l), Abort (A), or Continue (y): "),
            "{case}: {}",
            said(&output)
        );
        assert_eq!(dst.join("a.txt").exists(), ran, "{case}: {}", said(&output));
        let out = text(&output.stdout);
        let name = saved_as(&output);
        if ran {
            assert!(
                err.contains("  skipped: line 2 `nope.txt`: it names nothing in the source"),
                "{case}: `l` shows the list: {}",
                said(&output)
            );
            assert_eq!(
                err.matches("did not match").count(),
                2,
                "asked again: {err}"
            );
            assert!(
                out.contains(&format!("Saved as job {name}. Running it now:")),
                "{out}"
            );
        } else {
            assert!(
                out.contains(&format!("Saved as job {name}. Not run.")),
                "{case}: {out}"
            );
        }
        assert!(
            out.contains(&format!("Run it: blit jobs run {name}")),
            "{case}: {out}"
        );
        if input.is_none() {
            assert!(err.contains("pass -y"), "{case}: {err}");
            assert!(
                err.contains("the job was saved and not run"),
                "{case}: {err}"
            );
        }
        // The skipped lines are a count until `l` is typed.
        assert!(!out.contains("skipped: line 2"), "{case}: {out}");
    }
    let _ = fs::remove_dir_all(&dst);
    let yes = blit_in(
        &ctx,
        &ctx.workspace,
        &[
            "copy",
            "--now",
            "-y",
            "--files-from",
            "list.txt",
            "src/",
            "dst/",
        ],
    );
    assert_eq!(yes.status.code(), Some(2), "{}", said(&yes));
    assert!(
        !text(&yes.stderr).contains("did not match"),
        "{}",
        said(&yes)
    );
    assert!(dst.join("a.txt").exists());
    assert!(
        text(&yes.stdout).contains("skipped: line 2 `nope.txt`"),
        "{}",
        said(&yes)
    );
}

/// AC-10, rule 9: three commands at one moment save three jobs, each under
/// its own name (the time, `_2`, `_3`), each running its own selection; a
/// `--note` with a list is the job's note.
#[test]
fn three_jobs_saved_at_one_moment_have_three_names_and_a_note_is_kept() {
    let ctx = TestContext::new();
    tree(&ctx);
    for (n, line) in ["a.txt", "b.txt", "other"].iter().enumerate() {
        fs::write(
            ctx.workspace.join(format!("list{n}.txt")),
            format!("{line}\n"),
        )
        .unwrap();
    }
    let children: Vec<_> = (0..3)
        .map(|n| {
            let mut cmd = Command::new(cli_bin());
            cmd.current_dir(&ctx.workspace)
                .arg("--config-dir")
                .arg(&ctx.config_dir)
                .args([
                    "copy",
                    "--note",
                    &format!("job {n}"),
                    "--files-from",
                    &format!("list{n}.txt"),
                    "src/",
                    &format!("dst{n}/"),
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            cmd.spawn().expect("spawn")
        })
        .collect();
    let outputs: Vec<Output> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    let mut names: Vec<String> = outputs.iter().map(saved_as).collect();
    let all = names.clone();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 3, "three names: {all:?}");
    for (n, name) in all.iter().enumerate() {
        let job: serde_json::Value =
            serde_json::from_slice(&fs::read(saved_file(&ctx, name)).unwrap()).unwrap();
        assert_eq!(job["note"], format!("job {n}"), "{job}");
        let ran = blit_in(&ctx, &ctx.workspace, &["jobs", "run", name]);
        assert!(ran.status.success(), "{}", said(&ran));
        let dst = ctx.workspace.join(format!("dst{n}"));
        let want: Vec<String> = match n {
            0 => vec!["a.txt".into()],
            1 => vec!["b.txt".into()],
            _ => vec!["other".into(), "other/o.txt".into()],
        };
        assert_eq!(landed(&dst), want, "{name} runs its own selection");
    }
    let listed = text(&blit_in(&ctx, &ctx.workspace, &["jobs", "list"]).stdout);
    assert!(listed.contains("    note: job 1"), "{listed}");
    assert!(
        listed.contains("    list: list1.txt (1 line: 1 entry, 0 skipped)"),
        "{listed}"
    );
}

/// AC-11, rule 14: a job saved with a list by an earlier blit — which kept
/// the list's lines — is refused when it is run, nothing changed, with the
/// command to give instead; by its name and as a job file.
#[test]
fn a_job_an_earlier_blit_saved_with_a_list_is_refused_when_run() {
    let ctx = TestContext::new();
    tree(&ctx);
    let made = blit_in(
        &ctx,
        &ctx.workspace,
        &["copy", "--save", "old", "src/", "dst/"],
    );
    assert!(made.status.success(), "{}", said(&made));
    fs::remove_dir_all(ctx.workspace.join("dst")).unwrap();
    let path = saved_file(&ctx, "old");
    let mut job: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    job["spec"]["files_from"] = serde_json::json!(["a.txt", "# a comment"]);
    let edited = serde_json::to_vec_pretty(&job).unwrap();
    fs::write(&path, &edited).unwrap();
    fs::write(ctx.workspace.join("old.json"), &edited).unwrap();
    for target in ["old", "./old.json"] {
        let ran = blit_in(&ctx, &ctx.workspace, &["jobs", "run", target]);
        assert_eq!(ran.status.code(), Some(1), "{target}: {}", said(&ran));
        let err = text(&ran.stderr);
        assert!(
            err.contains("saved with a --files-from list by an earlier blit")
                && err.contains("Give the list to the command again")
                && err.contains("blit copy --files-from LIST SOURCE DESTINATION"),
            "{target}: {err}"
        );
        assert!(
            !ctx.workspace.join("dst").exists(),
            "{target}: nothing changed"
        );
    }
}

/// Rule 8: `--now` is a list's; on a command that gives none it is refused
/// before anything is done.
#[test]
fn now_without_a_list_is_refused() {
    let ctx = TestContext::new();
    tree(&ctx);
    let refused = blit_in(&ctx, &ctx.workspace, &["copy", "--now", "src/", "dst/"]);
    assert_eq!(refused.status.code(), Some(1), "{}", said(&refused));
    assert!(text(&refused.stderr).contains("--now runs at once the job a list is saved as"));
    assert!(!ctx.workspace.join("dst").exists());
}

/// Slice 2's routes not built: `copy --files-from` with either end on a
/// daemon is refused — at the command, before anything is read or saved —
/// and never read by the old rule.
#[test]
fn a_list_with_a_daemon_at_either_end_is_refused_and_saves_nothing() {
    let ctx = TestContext::new();
    tree(&ctx);
    fs::write(ctx.workspace.join("list.txt"), "a.txt\n").unwrap();
    fs::write(ctx.module_dir.join("a.txt"), b"there").unwrap();
    let remote = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    for (from, to) in [
        ("src/".to_string(), remote.clone()),
        (remote.clone(), "dst/".to_string()),
        (
            remote.clone(),
            format!("127.0.0.1:{}:/test/copy/", ctx.daemon_port),
        ),
    ] {
        let refused = blit_in(
            &ctx,
            &ctx.workspace,
            &[
                "copy",
                "--now",
                "-y",
                "--files-from",
                "list.txt",
                &from,
                &to,
            ],
        );
        assert_eq!(
            refused.status.code(),
            Some(1),
            "{from} -> {to}: {}",
            said(&refused)
        );
        assert!(
            text(&refused.stderr).contains("--files-from is taken between two local paths only"),
            "{}",
            said(&refused)
        );
        assert!(saved_names(&ctx).is_empty(), "nothing saved");
        assert!(!ctx.workspace.join("dst").exists());
        assert!(!ctx.module_dir.join("copy").exists());
    }
}

/// AC-13: the help says what a list is and does, and offers `--now` where a
/// list is taken.
#[test]
fn the_help_says_a_list_saves_a_job_and_offers_now_on_copy_only() {
    let help = |verb: &str| {
        let mut cmd = common::cli_command();
        cmd.args([verb, "--help"])
            .stdin(std::process::Stdio::null());
        text(&run_with_timeout(cmd, Duration::from_secs(30)).stdout)
    };
    let copy = help("copy");
    for said in [
        "A list saves a job and copies nothing until it is run - with --now, at once.",
        "--now",
        "A line starting with # is a comment",
        "anything else is refused whole",
    ] {
        assert!(copy.contains(said), "{said}: {copy}");
    }
    for verb in ["mirror", "move"] {
        assert!(!help(verb).contains("--now"), "{verb}");
    }
}

/// The newest run's record, from `blit jobs list --json`.
fn newest_run(ctx: &TestContext) -> serde_json::Value {
    let listed = blit_in(ctx, &ctx.workspace, &["jobs", "list", "--json"]);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    listed["jobs"][0].clone()
}

/// AC-8, "Running": a folder entry of three files, one failing — `blit jobs
/// retry` sends that one file, not the folder, and deletes nothing; a file
/// added to the folder since is not sent by the retry, and is by a later
/// fresh run. A failed file that has crossed the job's age bound since is
/// still retried: a retry sends what failed whatever a filter says by then.
#[cfg(unix)]
#[test]
fn a_retry_of_a_lists_job_sends_exactly_the_files_that_failed() {
    let ctx = TestContext::new();
    let src = tree(&ctx);
    fs::write(src.join("photos/p3.jpg"), b"p3").unwrap();
    let dst = ctx.workspace.join("dst");
    // What stands in p1's way fails that file alone.
    fs::create_dir_all(dst.join("photos/p1.jpg")).unwrap();
    fs::write(dst.join("keep.txt"), b"mine").unwrap();
    fs::write(ctx.workspace.join("list.txt"), "photos\nb.txt\n").unwrap();
    let ran = blit_in(
        &ctx,
        &ctx.workspace,
        &[
            "copy",
            "--now",
            "--save",
            "pics",
            "--retries",
            "0",
            "--max-age",
            "1h",
            "--files-from",
            "list.txt",
            "src/",
            "dst/",
        ],
    );
    assert_eq!(ran.status.code(), Some(2), "{}", said(&ran));
    assert!(dst.join("photos/p3.jpg").exists() && dst.join("photos/trip/p2.jpg").exists());
    let run = newest_run(&ctx);
    assert_eq!(run["saved_job"], "pics", "{run}");
    assert_eq!(run["files_failed"], 1, "{run}");
    let run_id = run["run_id"].as_str().unwrap().to_string();

    fs::remove_dir(dst.join("photos/p1.jpg")).unwrap();
    fs::write(src.join("photos/added.jpg"), b"new").unwrap();
    // An entry that landed, gone from the source since: the retry asks for
    // what failed and nothing else — it is not taken again, nor said.
    fs::remove_file(src.join("b.txt")).unwrap();
    // p1 crosses the job's age bound: the retry sends it all the same.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    fs::File::options()
        .write(true)
        .open(src.join("photos/p1.jpg"))
        .and_then(|file| file.set_modified(old))
        .unwrap();
    let retried = blit_in(&ctx, &ctx.workspace, &["jobs", "retry", &run_id]);
    assert_eq!(retried.status.code(), Some(0), "{}", said(&retried));
    assert!(
        !text(&retried.stdout).contains("b.txt"),
        "{}",
        said(&retried)
    );
    assert_eq!(fs::read(dst.join("photos/p1.jpg")).unwrap(), b"p1");
    assert!(
        !dst.join("photos/added.jpg").exists(),
        "a retry sends what failed, not the folder: {}",
        said(&retried)
    );
    assert!(dst.join("keep.txt").exists(), "a retry deletes nothing");
    let retry = newest_run(&ctx);
    assert_eq!(retry["files_copied"], 1, "{retry}");
    assert_eq!(retry["parent"], run_id.as_str(), "{retry}");

    // A fresh run walks the folder again, as it stands — and says the
    // entry gone since (exit 2).
    let fresh = blit_in(&ctx, &ctx.workspace, &["jobs", "run", "pics"]);
    assert_eq!(fresh.status.code(), Some(2), "{}", said(&fresh));
    assert!(
        text(&fresh.stdout).contains("entry 2 `b.txt`"),
        "{}",
        said(&fresh)
    );
    assert!(dst.join("photos/added.jpg").exists(), "{}", said(&fresh));
}

/// AC-12, "`check` with a list": `blit check --files-from` resolves the
/// list by the same rules and compares the entries it resolved to — a
/// listed folder with everything in it, nothing the list does not name —
/// says its skipped lines the same way, exit 2 where any was skipped; it
/// saves no job and asks nothing.
#[test]
fn check_with_a_list_compares_its_entries_and_says_what_it_skipped() {
    let ctx = TestContext::new();
    let src = tree(&ctx);
    let dst = ctx.workspace.join("dst");
    let copied = blit_in(&ctx, &ctx.workspace, &["copy", "src/", "dst/"]);
    assert!(copied.status.success(), "{}", said(&copied));
    // Unlisted, and different: not compared.
    fs::write(dst.join("b.txt"), b"other bytes").unwrap();
    fs::write(ctx.workspace.join("list.txt"), "photos\na.txt\n").unwrap();
    let check = |args: &[&str]| {
        let mut all = vec!["check"];
        all.extend(args);
        blit_in(&ctx, &ctx.workspace, &all)
    };
    let same = check(&["--files-from", "list.txt", "src/", "dst/"]);
    assert_eq!(same.status.code(), Some(0), "{}", said(&same));
    assert!(
        text(&same.stdout).contains("The list list.txt (2 lines): 2 entries (1 folder, 1 file)"),
        "{}",
        said(&same)
    );
    assert!(
        text(&same.stdout).contains("no differences found"),
        "{}",
        said(&same)
    );
    // Inside the listed folder, a difference is one.
    fs::write(dst.join("photos/trip/p2.jpg"), b"changed!").unwrap();
    let differs = check(&["--files-from", "list.txt", "src/", "dst/"]);
    assert_eq!(differs.status.code(), Some(1), "{}", said(&differs));
    assert!(
        text(&differs.stdout).contains("photos/trip/p2.jpg"),
        "{}",
        said(&differs)
    );
    fs::write(dst.join("photos/trip/p2.jpg"), b"p2").unwrap();
    // A skipped line: said with its number and why, exit 2, nothing asked.
    fs::write(ctx.workspace.join("list.txt"), "a.txt\nnope.txt\n").unwrap();
    let skipped = check(&["--files-from", "list.txt", "src/", "dst/"]);
    assert_eq!(skipped.status.code(), Some(2), "{}", said(&skipped));
    assert!(
        text(&skipped.stdout)
            .contains("  skipped: line 2 `nope.txt`: it names nothing in the source"),
        "{}",
        said(&skipped)
    );
    assert!(
        !text(&skipped.stderr).contains("did not match"),
        "{}",
        said(&skipped)
    );
    let json = check(&["--json", "--files-from", "list.txt", "src/", "dst/"]);
    assert_eq!(json.status.code(), Some(2), "{}", said(&json));
    let document: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(document["list"]["skipped"], 1, "{document}");
    assert_eq!(
        document["list"]["skipped_lines"][0]["reason"],
        "names_nothing"
    );
    assert_eq!(document["matching"], 1, "{document}");
    assert!(saved_names(&ctx).is_empty(), "check saves no job");
    let _ = src;
}

/// TREE_FIDELITY D3 (`tf-5e`), by the real binary: a list given with a
/// source typed `link`, nothing after its name, is resolved as the transfer
/// holds that source — one entry, the link itself: the line naming it is the
/// root, any other line is skipped (exit 2), and the job's run makes the
/// link at the destination; `check` with the list compares it as a link.
/// Typed `link/`, the list's lines are looked up in what it points to.
#[cfg(target_os = "linux")]
#[test]
fn a_list_given_with_a_source_typed_as_a_link_is_of_the_link_itself() {
    let ctx = TestContext::new();
    tree(&ctx);
    let ws = &ctx.workspace;
    std::os::unix::fs::symlink("src", ws.join("link")).unwrap();
    fs::create_dir_all(ws.join("dst")).unwrap();
    fs::write(ws.join("list.txt"), ".\na.txt\n").unwrap();
    let copied = blit_in(
        &ctx,
        ws,
        &[
            "copy",
            "--files-from",
            "list.txt",
            "./link",
            "dst/",
            "--now",
            "-y",
        ],
    );
    assert_eq!(copied.status.code(), Some(2), "{}", said(&copied));
    let stdout = text(&copied.stdout);
    assert!(
        stdout.contains("The source is one link"),
        "{}",
        said(&copied)
    );
    assert!(
        stdout.contains("  skipped: line 2 `a.txt`: it names nothing in the source"),
        "{}",
        said(&copied)
    );
    assert_eq!(
        fs::read_link(ws.join("dst/link")).unwrap(),
        Path::new("src")
    );
    assert_eq!(landed(&ws.join("dst")), ["link"]);

    fs::write(ws.join("own.txt"), "link\n").unwrap();
    let check = |dst: &str| {
        blit_in(
            &ctx,
            ws,
            &["check", "--files-from", "own.txt", "./link", dst],
        )
    };
    let same = check("dst/");
    assert_eq!(same.status.code(), Some(0), "{}", said(&same));
    fs::remove_file(ws.join("dst/link")).unwrap();
    std::os::unix::fs::symlink("elsewhere", ws.join("dst/link")).unwrap();
    let differs = check("dst/");
    assert_eq!(differs.status.code(), Some(1), "{}", said(&differs));

    fs::write(ws.join("through.txt"), "a.txt\n").unwrap();
    let through = blit_in(
        &ctx,
        ws,
        &[
            "copy",
            "--files-from",
            "through.txt",
            "./link/",
            "dst2/",
            "--now",
        ],
    );
    assert_eq!(through.status.code(), Some(0), "{}", said(&through));
    assert_eq!(landed(&ws.join("dst2")), ["a.txt"]);

    // A link to nothing is there as itself: the link, carried.
    std::os::unix::fs::symlink("nowhere", ws.join("dangling")).unwrap();
    let dangling = blit_in(
        &ctx,
        ws,
        &[
            "copy",
            "--files-from",
            "own.txt",
            "./dangling",
            "dst3/",
            "--now",
            "-y",
        ],
    );
    assert_eq!(dangling.status.code(), Some(2), "{}", said(&dangling));
    fs::write(ws.join("dangling.txt"), "dangling\n").unwrap();
    let dangling = blit_in(
        &ctx,
        ws,
        &[
            "copy",
            "--files-from",
            "dangling.txt",
            "./dangling",
            "dst3/",
            "--now",
        ],
    );
    assert_eq!(dangling.status.code(), Some(0), "{}", said(&dangling));
    assert_eq!(
        fs::read_link(ws.join("dst3/dangling")).unwrap(),
        Path::new("nowhere")
    );
}

/// Standard output as exactly ONE JSON value — a script that reads one must
/// never meet a second.
fn one_document(output: &Output) -> serde_json::Value {
    let documents: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| panic!("JSON ({error}): {}", said(output)));
    assert_eq!(documents.len(), 1, "one document: {}", said(output));
    documents.into_iter().next().unwrap()
}

/// Rule 11, `--json`: ONE document on standard output, as every transfer
/// prints. Run by `--now`, it is the run's own, with what the list became
/// (`list`) and the job it was saved as (`job`: its name, that it was saved,
/// that it ran) inside it; not run — no `--now`, an answer that is not `y`,
/// nobody to answer — the list's and the job's.
#[test]
fn json_is_one_document_whether_the_job_runs_or_not() {
    let ctx = TestContext::new();
    tree(&ctx);
    let ws = &ctx.workspace;
    fs::write(ws.join("list.txt"), "a.txt\nnope.txt\n").unwrap();
    let list = ["--json", "--files-from", "list.txt", "src/"];
    let with = |extra: &[&'static str], dst: &'static str| -> Vec<&'static str> {
        let mut all = vec!["copy"];
        all.extend(list);
        all.extend(extra);
        all.push(dst);
        all
    };

    let ran = blit_answering(&ctx, ws, &with(&["--now", "-y"], "ran/"), None);
    assert_eq!(ran.status.code(), Some(2), "{}", said(&ran));
    let document = one_document(&ran);
    assert_eq!(document["job"]["ran"], true, "{document}");
    assert_eq!(document["job"]["saved"], true, "{document}");
    assert!(document["job"]["name"].is_string(), "{document}");
    assert_eq!(document["list"]["skipped"], 1, "{document}");
    assert_eq!(document["files_transferred"], 1, "{document}");
    assert_eq!(document["selection"]["entries"], 1, "{document}");
    assert_eq!(landed(&ws.join("ran")), ["a.txt"]);

    let declined = blit_answering(&ctx, ws, &with(&["--now"], "declined/"), Some("n\n"));
    assert_eq!(declined.status.code(), Some(2), "{}", said(&declined));
    let document = one_document(&declined);
    assert_eq!(document["job"]["ran"], false, "{document}");
    assert!(document.get("files_transferred").is_none(), "{document}");
    assert!(landed(&ws.join("declined")).is_empty());

    let unanswered = blit_answering(&ctx, ws, &with(&["--now"], "unanswered/"), None);
    assert_eq!(unanswered.status.code(), Some(1), "{}", said(&unanswered));
    assert_eq!(one_document(&unanswered)["job"]["ran"], false);

    let saved = blit_answering(&ctx, ws, &with(&[], "saved/"), None);
    assert_eq!(saved.status.code(), Some(2), "{}", said(&saved));
    let document = one_document(&saved);
    assert_eq!(document["job"]["ran"], false, "{document}");
    assert_eq!(document["list"]["entries"], 1, "{document}");
}

/// A bare word that names a local file or folder (`src`, parsed as a
/// daemon's name, as the owner ruled on 2026-07-12) meets the same refusal
/// with a list as without one — the words that say `did you mean ./src?` —
/// never the list's refusal of a daemon; nothing is saved, nothing copied.
#[test]
fn a_bare_word_source_meets_did_you_mean_with_a_list_as_without() {
    let ctx = TestContext::new();
    tree(&ctx);
    let ws = &ctx.workspace;
    fs::write(ws.join("a-file"), b"f").unwrap();
    fs::write(ws.join("list.txt"), "a.txt\n").unwrap();
    for (word, kind) in [("src", "folder"), ("a-file", "file")] {
        let hint = format!("'{word}' exists here as a {kind} — did you mean ./{word}?");
        let plain = blit_in(&ctx, ws, &["copy", word, "dst/"]);
        assert_eq!(plain.status.code(), Some(1), "{}", said(&plain));
        assert!(text(&plain.stderr).contains(&hint), "{}", said(&plain));
        let listed = blit_in(
            &ctx,
            ws,
            &["copy", "--files-from", "list.txt", word, "dst/"],
        );
        assert_eq!(listed.status.code(), Some(1), "{}", said(&listed));
        assert!(text(&listed.stderr).contains(&hint), "{}", said(&listed));
        assert!(
            !text(&listed.stderr).contains("a daemon does not resolve one yet"),
            "{}",
            said(&listed)
        );
    }
    assert!(saved_names(&ctx).is_empty(), "nothing saved");
    assert!(landed(&ws.join("dst")).is_empty());
}

/// AC-7 (TRANSFER_RULINGS T2), with a list: a list naming `Report.txt` and
/// `report.txt` — a source that holds both — to a destination that folds
/// case. The job's run writes one and reports the other in T2's words with
/// both names, exit 2, the file holding the written one's bytes; `blit jobs
/// retry` of that run writes nothing over it, says why, exit 2, and the
/// winner's bytes stand. The source sits beside the target directory and
/// the destination under `TMPDIR`: the guard runs only where the first keeps
/// case apart and the second folds it (`scripts/linux/fold-run.sh`), and
/// says on standard error when its folding case was NOT run.
#[test]
fn a_list_of_a_case_pair_to_a_folding_destination_writes_one_and_reports_the_other() {
    let ctx = TestContext::new();
    let near = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("beside the target");
    let src = near.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("Report.txt"), b"the capital one's bytes").unwrap();
    fs::write(src.join("report.txt"), b"the small one's, not the same").unwrap();
    let held = fs::read_dir(&src).unwrap().count();
    let dst = ctx.workspace.join("dst");
    fs::create_dir_all(&dst).unwrap();
    let folds = fs::write(dst.join("Probe"), b"1").is_ok() && dst.join("PROBE").exists();
    let _ = fs::remove_file(dst.join("Probe"));
    if held != 2 || !folds {
        eprintln!(
            "a_list_of_a_case_pair_to_a_folding_destination_writes_one_and_reports_the_other: \
             the source holds {held} of the two names and the destination {} case; the \
             folding case was NOT run here (run it under scripts/linux/fold-run.sh)",
            if folds { "folds" } else { "keeps" }
        );
        return;
    }
    fs::write(ctx.workspace.join("pair.txt"), "Report.txt\nreport.txt\n").unwrap();
    let src_arg = format!("{}/", src.display());
    let ran = blit_in(
        &ctx,
        &ctx.workspace,
        &[
            "copy",
            "--json",
            "--now",
            "--files-from",
            "pair.txt",
            &src_arg,
            "dst/",
        ],
    );
    assert_eq!(ran.status.code(), Some(2), "{}", said(&ran));
    let document = one_document(&ran);
    assert_eq!(document["list"]["entries"], 2, "{document}");
    let clashes: Vec<(String, String)> = document["clashes"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("a clash list in {document}"))
        .iter()
        .map(|entry| {
            (
                entry["relative_path"]["path"].as_str().unwrap().to_string(),
                entry["same_file_as"]["path"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(clashes.len(), 1, "{document}");
    let (reported, written) = clashes[0].clone();
    let words = format!("not copied: {reported} is the same file as {written} at the destination");
    assert!(
        document["failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|failure| failure["relative_path"] == reported.as_str()
                && failure["reason"] == words.as_str()),
        "{words}: {document}"
    );
    let won = fs::read(src.join(&written)).unwrap();
    assert_eq!(fs::read(dst.join("report.txt")).unwrap(), won, "{document}");

    let run = newest_run(&ctx);
    let run_id = run["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a run in {run}"));
    let retried = blit_in(&ctx, &ctx.workspace, &["jobs", "retry", run_id]);
    assert_eq!(retried.status.code(), Some(2), "{}", said(&retried));
    let all = format!("{}{}", text(&retried.stdout), text(&retried.stderr));
    assert!(all.contains(&words), "{}", said(&retried));
    assert_eq!(
        fs::read(dst.join("report.txt")).unwrap(),
        won,
        "the winner's bytes stand: {}",
        said(&retried)
    );
}
