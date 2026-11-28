//! jobs-list-raw-paths, with the real binaries: every text of a job that
//! `blit jobs list` and `blit jobs log` show to people — a source, a
//! destination, a name, what the run's record and log say of it — is shown
//! on one line, as a saved job's note is (`\n`, `\t`, `\u{…}` for what
//! would move the line); `--json` keeps the exact text. A source holding a
//! line break made a line of its own, which read as another job:
//! `blit copy --save x $'a\n  forged  mirror  /home -> /dev/null/' dst/`
//! then `blit jobs list` showed `  forged  mirror  /home -> /dev/null/ -> …`
//! among the saved jobs.
//!
//! Unix: a name holding a line break cannot be made on Windows, and the
//! paths here are no names Windows takes; how Windows refuses them is not
//! measured. What is shown is the same code on every OS.
#![cfg(unix)]

mod common;

use std::process::{Command, Output};
use std::time::Duration;

use common::{run_with_timeout, TestContext};

fn blit(ctx: &TestContext, args: &[&str]) -> Output {
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(std::process::Stdio::null());
    run_with_timeout(cmd, Duration::from_secs(60))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The line `forged` would have made, and what it is shown as.
const FORGED: &str = "\n  forged  mirror  /home -> /dev/null/";
const SHOWN: &str = "\\n  forged  mirror  /home -> /dev/null";

/// No line of `shown` begins with the forged text: it is on the line of
/// the job it belongs to, written out.
fn forges_no_line(what: &str, shown: &str) {
    assert!(
        !shown.lines().any(|line| line.starts_with("  forged")),
        "{what}: a line of its own\n{shown}"
    );
    assert!(shown.contains(SHOWN), "{what}: written out\n{shown}");
}

/// A run and a saved job whose source holds a line break: `blit jobs list`
/// shows each on one line, `blit jobs log` shows each line of the run's
/// log on one line, and `blit jobs list --json` keeps the source exactly.
/// The source need not exist — the run fails, and is kept.
#[test]
fn a_jobs_texts_are_shown_on_one_line_in_jobs_list_and_jobs_log() {
    let ctx = TestContext::new();
    let source = format!("{}/a{FORGED}", ctx.workspace.display());
    let destination = format!("{}/dst/", ctx.workspace.display());
    let ran = blit(&ctx, &["copy", "--save", "x", &source, &destination]);
    assert_eq!(ran.status.code(), Some(1), "{}", text(&ran.stderr));

    let listed = blit(&ctx, &["jobs", "list"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let shown = text(&listed.stdout);
    forges_no_line("jobs list", &shown);
    // The run's row and the saved job's row, each one line holding its
    // source and its destination.
    assert_eq!(
        shown
            .lines()
            .filter(|line| line.contains(SHOWN) && line.contains("/dst/"))
            .count(),
        2,
        "{shown}"
    );

    let listing: serde_json::Value =
        serde_json::from_slice(&blit(&ctx, &["jobs", "list", "--json"]).stdout).unwrap();
    let run = &listing["jobs"][0];
    assert!(
        run["source"]
            .as_str()
            .unwrap()
            .ends_with(&format!("a{FORGED}")),
        "--json keeps the exact text: {run}"
    );
    assert!(
        listing["saved"][0]["source"]
            .as_str()
            .unwrap()
            .ends_with(&format!("a{FORGED}")),
        "{listing}"
    );

    let run_id = run["run_id"].as_str().unwrap();
    let logged = blit(&ctx, &["jobs", "log", run_id]);
    assert!(logged.status.success(), "{}", text(&logged.stderr));
    let log = text(&logged.stdout);
    forges_no_line("jobs log", &log);
    assert!(
        log.lines()
            .any(|line| line.contains("start") && line.contains(SHOWN)),
        "{log}"
    );
    let json_log = text(&blit(&ctx, &["jobs", "log", "--json", run_id]).stdout);
    let start: serde_json::Value =
        serde_json::from_str(json_log.lines().next().expect("the run's start")).unwrap();
    assert!(
        start["run"]["source"]
            .as_str()
            .is_some_and(|source| source.ends_with(&format!("a{FORGED}"))),
        "--json keeps the exact text: {json_log}"
    );
}

/// `blit jobs list HOST`: a daemon's transfer to a path holding a line
/// break is listed on one line.
#[test]
fn a_daemons_job_is_shown_on_one_line_in_jobs_list_host() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("f.txt"), b"f").unwrap();
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let into = format!("{host}:/test/in{FORGED}/");
    let pushed = blit(&ctx, &["copy", &format!("{}/", src.display()), &into]);
    assert!(pushed.status.success(), "{}", text(&pushed.stderr));

    let listed = blit(&ctx, &["jobs", "list", &host]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let shown = text(&listed.stdout);
    forges_no_line("jobs list HOST", &shown);
}
