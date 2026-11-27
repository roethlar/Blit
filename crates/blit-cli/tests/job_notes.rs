//! LIST_JOBS rule 12 (slice 5, "Notes"): a saved job has a note — one piece
//! of text, the user's own description of the job — given with `--note` on
//! a command that saves a job (`--save NAME`, `blit jobs save`), set,
//! replaced or removed with `blit jobs note NAME "TEXT"`, shown by `blit
//! jobs list` under its job and as a field of its own in `--json`, and kept
//! in the job's file. Nothing reads it for a decision: a run, a retry and a
//! save that gives none leave it as it is; on a command that saves no job
//! it is refused before anything is done; and it is shown so that it can
//! never begin a line of what is shown.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use common::{cli_bin, run_with_timeout, TestContext};

const EXIT_PARTIAL_FAILURE: i32 = 2;

/// `blit <args>` in the workspace, with the test's own per-user folder.
fn blit(ctx: &TestContext, args: &[&str]) -> Output {
    let mut cmd = Command::new(cli_bin());
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args);
    run_with_timeout(cmd, Duration::from_secs(60))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn listing(ctx: &TestContext) -> serde_json::Value {
    let listed = blit(ctx, &["jobs", "list", "--json"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    serde_json::from_slice(&listed.stdout).unwrap()
}

/// The saved job `name`'s row in `blit jobs list --json`.
fn saved_row(ctx: &TestContext, name: &str) -> serde_json::Value {
    let listed = listing(ctx);
    listed["saved"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("no saved job {name}: {listed}"))
        .clone()
}

/// `blit jobs list`, as text.
fn human_list(ctx: &TestContext) -> String {
    let listed = blit(ctx, &["jobs", "list"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    text(&listed.stdout)
}

/// The line `blit jobs list` shows under saved job `name`, when it shows one.
fn line_under(list: &str, name: &str) -> Option<String> {
    let mut lines = list.lines();
    lines.find(|line| line.starts_with(&format!("  {name}  ")))?;
    lines
        .next()
        .filter(|line| line.starts_with("    "))
        .map(str::to_string)
}

fn saved_file(ctx: &TestContext, name: &str) -> PathBuf {
    ctx.config_dir
        .join("jobs")
        .join("saved")
        .join(format!("{name}.json"))
}

fn arg(path: &Path) -> String {
    format!("{}/", path.display())
}

/// A source of one file, at `workspace/<name>`.
fn source(ctx: &TestContext, name: &str) -> PathBuf {
    let src = ctx.workspace.join(name);
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    src
}

/// `--note` with `--save`, on each verb that saves a job: the save says the
/// note was set and on which job; `blit jobs list` shows it under that job
/// and its `--json` carries it exactly; `blit jobs export` writes it into
/// the job's file as a field of its own; and that file, note and all, runs.
#[test]
fn a_note_given_with_save_is_set_listed_and_exported_on_every_verb() {
    let ctx = TestContext::new();
    for (verb, confirm) in [("copy", None), ("mirror", Some("-y")), ("move", Some("-y"))] {
        let name = format!("job-{verb}");
        let note = format!("Photos to the NAS, by {verb}");
        let src = source(&ctx, &format!("src-{verb}"));
        let dst = ctx.workspace.join(format!("dst-{verb}"));
        let mut args = vec![verb];
        args.extend(confirm);
        let (src_arg, dst_arg) = (arg(&src), arg(&dst));
        args.extend(["--save", &name, "--note", &note, &src_arg, &dst_arg]);
        let saved = blit(&ctx, &args);
        let stderr = text(&saved.stderr);
        assert!(saved.status.success(), "{verb}: {stderr}");
        assert!(
            stderr.contains(&format!("blit: saved job {name};"))
                && stderr.contains(&format!("blit: set the note of saved job {name}: {note}\n")),
            "{verb}: {stderr}"
        );
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"alpha", "{verb}");

        assert_eq!(saved_row(&ctx, &name)["note"], note.as_str(), "{verb}");
        assert_eq!(
            line_under(&human_list(&ctx), &name),
            Some(format!("    note: {note}")),
            "{verb}"
        );

        let file = format!("{name}.json");
        let exported = blit(&ctx, &["jobs", "export", &name, &file]);
        assert!(exported.status.success(), "{}", text(&exported.stderr));
        let job: serde_json::Value =
            serde_json::from_slice(&fs::read(ctx.workspace.join(&file)).unwrap()).unwrap();
        assert_eq!(
            (&job["name"], &job["note"], &job["spec"]["verb"]),
            (
                &serde_json::json!(name),
                &serde_json::json!(note),
                &serde_json::json!(verb)
            ),
            "{job}"
        );
        if verb == "move" {
            source(&ctx, &format!("src-{verb}"));
        }
        let ran = blit(&ctx, &["jobs", "run", &format!("./{file}")]);
        assert!(
            ran.status.success(),
            "{verb}: the exported file runs: {}",
            text(&ran.stderr)
        );
    }
}

/// `blit jobs save RUN NAME --note TEXT` sets the note; saving again under
/// that name with no note — by `jobs save` or by `--save` — keeps it, and
/// says so; `--note ""` removes it, and says what it was.
#[test]
fn a_save_without_a_note_keeps_the_note_of_the_job_it_replaces() {
    let ctx = TestContext::new();
    let src = source(&ctx, "src");
    let dst = ctx.workspace.join("dst");
    let copied = blit(&ctx, &["copy", &arg(&src), &arg(&dst)]);
    assert!(copied.status.success(), "{}", text(&copied.stderr));
    let run_id = listing(&ctx)["jobs"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    let saved = blit(
        &ctx,
        &[
            "jobs",
            "save",
            &run_id,
            "backup",
            "--note",
            "The weekly backup",
        ],
    );
    assert!(saved.status.success(), "{}", text(&saved.stderr));
    assert_eq!(
        text(&saved.stdout),
        format!(
            "Saved job backup from run {run_id}; `blit jobs run backup` runs it again.\n\
             Set the note of saved job backup: The weekly backup\n"
        )
    );

    let again = blit(&ctx, &["jobs", "save", &run_id, "backup"]);
    assert!(again.status.success(), "{}", text(&again.stderr));
    assert!(
        text(&again.stdout).ends_with("Saved job backup keeps its note: The weekly backup\n"),
        "{}",
        text(&again.stdout)
    );
    let resaved = blit(&ctx, &["copy", "--save", "backup", &arg(&src), &arg(&dst)]);
    let stderr = text(&resaved.stderr);
    assert!(resaved.status.success(), "{stderr}");
    assert!(
        stderr.contains("(replacing the job saved under that name before)")
            && stderr.contains("blit: saved job backup keeps its note: The weekly backup\n"),
        "{stderr}"
    );
    assert_eq!(saved_row(&ctx, "backup")["note"], "The weekly backup");

    let removed = blit(
        &ctx,
        &[
            "copy",
            "--save",
            "backup",
            "--note",
            "",
            &arg(&src),
            &arg(&dst),
        ],
    );
    let stderr = text(&removed.stderr);
    assert!(removed.status.success(), "{stderr}");
    assert!(
        stderr.contains("blit: removed the note of saved job backup; it was: The weekly backup\n"),
        "{stderr}"
    );
    assert!(saved_row(&ctx, "backup")["note"].is_null());
    assert_eq!(line_under(&human_list(&ctx), "backup"), None);
}

/// A job saved over one this blit cannot read — damaged, or written by a
/// newer blit — replaces it, as it always has, and says that whatever note
/// that job had is not kept.
#[test]
fn a_save_over_a_job_that_cannot_be_read_says_its_note_is_not_kept() {
    let ctx = TestContext::new();
    let src = source(&ctx, "src");
    let path = saved_file(&ctx, "nightly");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        br#"{"format":"blit-job","version":99,"note":"From a newer blit"}"#,
    )
    .unwrap();
    let saved = blit(
        &ctx,
        &[
            "copy",
            "--save",
            "nightly",
            &arg(&src),
            &arg(&ctx.workspace.join("dst")),
        ],
    );
    let stderr = text(&saved.stderr);
    assert!(saved.status.success(), "{stderr}");
    assert!(
        stderr.contains("(replacing the job saved under that name before)")
            && stderr.contains(
                "blit: the job saved as nightly before could not be read, so any note it \
                 had is not kept: written by a newer blit (blit-job version 99"
            ),
        "{stderr}"
    );
    assert!(saved_row(&ctx, "nightly")["note"].is_null());
}

/// `blit jobs note NAME TEXT` sets the note, then replaces it — saying what
/// it was — and `""` removes it; with no TEXT the note is shown and nothing
/// changes. Each line names the job. The job's other fields are left as
/// they were. An unknown name is refused in the words, and with the exit
/// status, of `blit jobs delete` and `blit jobs run`.
#[test]
fn blit_jobs_note_shows_sets_replaces_and_removes_a_note() {
    let ctx = TestContext::new();
    let src = source(&ctx, "src");
    let saved = blit(
        &ctx,
        &[
            "copy",
            "--save",
            "nightly",
            &arg(&src),
            &arg(&ctx.workspace.join("dst")),
        ],
    );
    assert!(saved.status.success(), "{}", text(&saved.stderr));
    let spec_before: serde_json::Value =
        serde_json::from_slice(&fs::read(saved_file(&ctx, "nightly")).unwrap()).unwrap();

    let say = |args: &[&str]| -> String {
        let out = blit(&ctx, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        assert!(out.stderr.is_empty(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    assert_eq!(
        say(&["jobs", "note", "nightly"]),
        "Saved job nightly has no note.\n"
    );
    assert_eq!(
        say(&["jobs", "note", "nightly", "Photos to the NAS"]),
        "Set the note of saved job nightly: Photos to the NAS\n"
    );
    assert_eq!(
        say(&["jobs", "note", "nightly"]),
        "The note of saved job nightly: Photos to the NAS\n"
    );
    assert_eq!(
        say(&["jobs", "note", "nightly", "Every night at two"]),
        "Replaced the note of saved job nightly: Every night at two\n\
         Its note before: Photos to the NAS\n"
    );
    assert_eq!(
        say(&["jobs", "note", "nightly", "Every night at two"]),
        "Saved job nightly keeps its note: Every night at two\n"
    );
    assert_eq!(saved_row(&ctx, "nightly")["note"], "Every night at two");
    let noted: serde_json::Value =
        serde_json::from_slice(&fs::read(saved_file(&ctx, "nightly")).unwrap()).unwrap();
    assert_eq!(noted["spec"], spec_before["spec"], "the job is as it was");
    assert_eq!(noted["name"], "nightly");

    assert_eq!(
        say(&["jobs", "note", "nightly", ""]),
        "Removed the note of saved job nightly; it was: Every night at two\n"
    );
    assert_eq!(
        say(&["jobs", "note", "nightly", ""]),
        "Saved job nightly has no note.\n"
    );
    let removed: serde_json::Value =
        serde_json::from_slice(&fs::read(saved_file(&ctx, "nightly")).unwrap()).unwrap();
    assert_eq!(removed, spec_before, "no note field is left behind");

    // An unknown job: as `jobs delete` and `jobs run` say it.
    let delete = blit(&ctx, &["jobs", "delete", "weekly"]);
    for args in [
        &["jobs", "note", "weekly", "x"][..],
        &["jobs", "note", "weekly"],
    ] {
        let refused = blit(&ctx, args);
        assert_eq!(refused.status.code(), delete.status.code(), "{args:?}");
        assert_eq!(refused.status.code(), Some(1), "{args:?}");
        assert!(
            text(&refused.stderr).contains("no saved job named weekly")
                && text(&delete.stderr).contains("no saved job named weekly"),
            "{args:?}: {}",
            text(&refused.stderr)
        );
    }
    assert!(!saved_file(&ctx, "weekly").exists(), "nothing was made");
}

/// A run of a saved job and a retry of its run write nothing to the job:
/// its file — note and all — is byte for byte what it was.
#[test]
fn a_run_and_a_retry_of_a_saved_job_keep_its_note() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let dst = ctx.workspace.join("dst");
    fs::create_dir_all(&src).unwrap();
    // A folder where one file must land: that file fails, and is retried.
    fs::create_dir_all(dst.join("blocked.txt")).unwrap();
    fs::write(src.join("landed.txt"), b"alpha").unwrap();
    fs::write(src.join("blocked.txt"), b"lands on retry").unwrap();
    let first = blit(
        &ctx,
        &[
            "copy",
            "--retries",
            "0",
            "--save",
            "nightly",
            "--note",
            "Kept across runs",
            &arg(&src),
            &arg(&dst),
        ],
    );
    assert_eq!(
        first.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "{}",
        text(&first.stderr)
    );
    let file = fs::read(saved_file(&ctx, "nightly")).unwrap();
    let run_id = listing(&ctx)["jobs"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    fs::remove_dir_all(dst.join("blocked.txt")).unwrap();
    let retried = blit(&ctx, &["jobs", "retry", &run_id]);
    assert!(retried.status.success(), "{}", text(&retried.stderr));
    assert_eq!(
        fs::read(dst.join("blocked.txt")).unwrap(),
        b"lands on retry",
        "the retry ran"
    );
    assert_eq!(
        fs::read(saved_file(&ctx, "nightly")).unwrap(),
        file,
        "a retry leaves the job"
    );

    fs::remove_dir_all(&dst).unwrap();
    let ran = blit(&ctx, &["jobs", "run", "nightly"]);
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    assert_eq!(
        fs::read(dst.join("landed.txt")).unwrap(),
        b"alpha",
        "it ran"
    );
    assert_eq!(
        fs::read(saved_file(&ctx, "nightly")).unwrap(),
        file,
        "a run leaves the job"
    );
    assert_eq!(saved_row(&ctx, "nightly")["note"], "Kept across runs");
}

/// `--note` on a command that saves no job — and a note longer than a note
/// can be — is refused with why and what to do, before anything is read,
/// kept or transferred: no run is recorded, no job saved, nothing copied,
/// moved or deleted.
#[test]
fn a_note_on_a_command_that_saves_no_job_is_refused_before_anything_is_done() {
    let ctx = TestContext::new();
    let src = source(&ctx, "src");
    let dst = ctx.workspace.join("dst");
    fs::create_dir_all(&dst).unwrap();
    fs::write(dst.join("only-here.txt"), b"a mirror would delete this").unwrap();
    let too_long = "x".repeat(1001);
    let (src_arg, dst_arg) = (arg(&src), arg(&dst));

    for (command, words) in [
        (
            &["copy", "--note", "Photos", &src_arg, &dst_arg][..],
            "--note is the note of a saved job, and this command saves none: give it with \
             --save NAME, or set a saved job's note with `blit jobs note NAME \"TEXT\"`",
        ),
        (
            &["mirror", "-y", "--note", "Photos", &src_arg, &dst_arg],
            "this command saves none",
        ),
        (
            &["move", "-y", "--note", "Photos", &src_arg, &dst_arg],
            "this command saves none",
        ),
        (
            &[
                "copy", "--save", "nightly", "--note", &too_long, &src_arg, &dst_arg,
            ],
            "--note: a job's note is at most 1000 characters, and this one has 1001; shorten it",
        ),
    ] {
        let refused = blit(&ctx, command);
        let stderr = text(&refused.stderr);
        assert_eq!(
            refused.status.code(),
            Some(1),
            "{:?}: {stderr}",
            &command[..2]
        );
        assert!(stderr.contains(words), "{:?}: {stderr}", &command[..2]);
        assert!(
            src.join("a.txt").is_file(),
            "{:?}: nothing moved",
            &command[..2]
        );
        assert!(
            !dst.join("a.txt").exists() && dst.join("only-here.txt").is_file(),
            "{:?}: nothing copied or deleted",
            &command[..2]
        );
        let listed = listing(&ctx);
        assert_eq!(listed["jobs"], serde_json::json!([]), "no run: {listed}");
        assert_eq!(listed["saved"], serde_json::json!([]), "no job: {listed}");
    }

    // `blit jobs note` and `blit jobs save` refuse the same length, leaving
    // the note as it was.
    let saved = blit(
        &ctx,
        &[
            "copy", "--save", "nightly", "--note", "short", &src_arg, &dst_arg,
        ],
    );
    assert!(saved.status.success(), "{}", text(&saved.stderr));
    let run_id = listing(&ctx)["jobs"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    for command in [
        &["jobs", "note", "nightly", &too_long][..],
        &["jobs", "save", &run_id, "nightly", "--note", &too_long],
    ] {
        let refused = blit(&ctx, command);
        assert_eq!(refused.status.code(), Some(1), "{:?}", &command[..2]);
        assert!(
            text(&refused.stderr).contains("at most 1000 characters, and this one has 1001"),
            "{}",
            text(&refused.stderr)
        );
        assert_eq!(saved_row(&ctx, "nightly")["note"], "short");
    }
    let longest = "é".repeat(1000);
    let taken = blit(&ctx, &["jobs", "note", "nightly", &longest]);
    assert!(taken.status.success(), "{}", text(&taken.stderr));
    assert_eq!(saved_row(&ctx, "nightly")["note"], longest.as_str());
}

/// A note is the user's text, shown so that it cannot be read as anything
/// else: whatever it holds — line breaks, a carriage return, a tab, a
/// terminal's escape, the line separator, a mark that reverses the text —
/// it is one line, under its job, after its label, and no character of it
/// moves the terminal or the text. `--json` carries it exactly.
#[test]
fn a_note_cannot_forge_a_line_of_what_is_shown() {
    let ctx = TestContext::new();
    let src = source(&ctx, "src");
    let dst_arg = arg(&ctx.workspace.join("dst"));
    for name in ["nightly", "weekly"] {
        let saved = blit(&ctx, &["copy", "--save", name, &arg(&src), &dst_arg]);
        assert!(saved.status.success(), "{}", text(&saved.stderr));
    }
    let forged_job = "  weekly  mirror  /home -> /dev/null";
    let note =
        format!("evil\n{forged_job}\r\nSaved jobs (9):\tand\u{1b}[2Ka\u{2028}b\u{202e}c\u{85}d");
    let set = blit(&ctx, &["jobs", "note", "nightly", &note]);
    assert!(set.status.success(), "{}", text(&set.stderr));
    let shown = "evil\\n  weekly  mirror  /home -> /dev/null\\r\\nSaved jobs (9):\\tand\
                 \\u{1b}[2Ka\\u{2028}b\\u{202e}c\\u{85}d";
    assert_eq!(
        text(&set.stdout),
        format!("Set the note of saved job nightly: {shown}\n")
    );

    let listed = blit(&ctx, &["jobs", "list"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let list = text(&listed.stdout);
    for moving in ['\u{1b}', '\r', '\t', '\u{2028}', '\u{202e}', '\u{85}'] {
        assert!(
            !list.contains(moving),
            "{moving:?} reached the list:\n{list}"
        );
    }
    let lines: Vec<&str> = list.lines().collect();
    assert_eq!(
        lines.iter().filter(|line| line.contains("evil")).count(),
        1,
        "{list}"
    );
    assert_eq!(
        line_under(&list, "nightly"),
        Some(format!("    note: {shown}"))
    );
    assert!(!lines.contains(&forged_job), "{list}");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("Saved jobs ("))
            .count(),
        1,
        "{list}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("  weekly  "))
            .count(),
        1,
        "{list}"
    );

    let shown_alone = blit(&ctx, &["jobs", "note", "nightly"]);
    assert_eq!(
        text(&shown_alone.stdout),
        format!("The note of saved job nightly: {shown}\n")
    );
    assert_eq!(saved_row(&ctx, "nightly")["note"], note.as_str());
}

/// A job saved by a blit from before notes — its file holding exactly the
/// fields that blit wrote — reads, lists with no note, runs, and takes a
/// note; and a job saved here without a note is written with exactly those
/// fields, so such a blit reads it still.
#[test]
fn a_job_saved_before_notes_reads_runs_and_takes_a_note() {
    let ctx = TestContext::new();
    let src = source(&ctx, "src");
    let dst = ctx.workspace.join("dst");
    let saved = blit(&ctx, &["copy", "--save", "nightly", &arg(&src), &arg(&dst)]);
    assert!(saved.status.success(), "{}", text(&saved.stderr));
    let path = saved_file(&ctx, "nightly");
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut keys: Vec<&str> = written
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["format", "name", "spec", "version"],
        "the fields a blit from before notes wrote: {written}"
    );

    // Written as that blit wrote it: compact, in its own field order.
    let before_notes = format!(
        "{{\"format\":\"blit-job\",\"version\":1,\"name\":\"nightly\",\"spec\":{}}}\n",
        serde_json::to_string(&written["spec"]).unwrap()
    );
    fs::write(&path, &before_notes).unwrap();
    assert_eq!(line_under(&human_list(&ctx), "nightly"), None);
    assert!(saved_row(&ctx, "nightly")["note"].is_null());
    let none = blit(&ctx, &["jobs", "note", "nightly"]);
    assert_eq!(text(&none.stdout), "Saved job nightly has no note.\n");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        before_notes,
        "only read"
    );

    fs::remove_dir_all(&dst).unwrap();
    let ran = blit(&ctx, &["jobs", "run", "nightly"]);
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"alpha");

    let noted = blit(&ctx, &["jobs", "note", "nightly", "From before notes"]);
    assert!(noted.status.success(), "{}", text(&noted.stderr));
    let now: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        (&now["note"], &now["spec"]),
        (&serde_json::json!("From before notes"), &written["spec"])
    );
}

/// The help offers `--note` on each verb that saves a job, and on `blit
/// jobs save`; `blit jobs --help` lists `note`, which has help of its own.
#[test]
fn the_help_offers_a_note_wherever_a_job_is_saved() {
    let ctx = TestContext::new();
    for help in [
        &["copy", "--help"][..],
        &["copy", "-h"],
        &["mirror", "--help"],
        &["move", "--help"],
        &["move", "-h"],
        &["jobs", "save", "--help"],
    ] {
        let out = blit(&ctx, help);
        assert!(out.status.success(), "{help:?}: {}", text(&out.stderr));
        let stdout = text(&out.stdout);
        let line = stdout
            .lines()
            .find(|line| line.trim_start().starts_with("--note <TEXT>"))
            .unwrap_or_else(|| panic!("{help:?} offers no --note:\n{stdout}"));
        let said = if line.contains("Keep TEXT") {
            line.to_string()
        } else {
            stdout
                .lines()
                .skip_while(|l| *l != line)
                .nth(1)
                .unwrap_or_default()
                .to_string()
        };
        assert!(
            said.contains("Keep TEXT as the saved job's note: your own description of it"),
            "{help:?}: {said}"
        );
    }
    let jobs = blit(&ctx, &["jobs", "--help"]);
    let stdout = text(&jobs.stdout);
    assert!(
        stdout.lines().any(|line| line
            .trim_start()
            .starts_with("note    Show, set or replace a saved job's note")),
        "{stdout}"
    );
    let note = blit(&ctx, &["jobs", "note", "--help"]);
    assert!(note.status.success(), "{}", text(&note.stderr));
    let stdout = text(&note.stdout);
    assert!(
        stdout.contains("jobs note") && stdout.contains("<NAME> [TEXT]"),
        "{stdout}"
    );
    assert!(stdout.contains("\"\" removes it"), "{stdout}");
}
