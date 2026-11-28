//! color-rules-two: one rule for every colour blit prints — the summary,
//! the failure block, the live row and the error report: on a terminal
//! only; off when `NO_COLOR` is present and not an empty string, and under
//! `TERM=dumb`. Each run is made on a pseudo-terminal and its bytes read
//! for colour sequences (`ESC [ … m`); off a terminal, through pipes.
//! Linux only: the pseudo-terminal is opened with `openpty`.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

mod common;
use common::{on_terminal, run_with_timeout};

/// How many colour sequences `bytes` holds.
fn colours(bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let mut count = 0;
    let mut rest = text.as_ref();
    while let Some(at) = rest.find("\u{1b}[") {
        let after = &rest[at + 2..];
        let end = after
            .find(|c: char| !(c.is_ascii_digit() || c == ';'))
            .unwrap_or(after.len());
        if after[end..].starts_with('m') {
            count += 1;
        }
        rest = &after[end..];
    }
    count
}

/// A copy that fails one file — a summary and a failure block — and a
/// copy refused for a source that is not there — an error report.
fn commands(work: &Path, case: &str) -> [(&'static str, Command); 2] {
    let src = work.join("src");
    let dst = work.join(format!("dst-{case}"));
    fs::create_dir_all(&src).expect("src");
    fs::write(src.join("ok.txt"), b"lands").expect("a file");
    fs::write(src.join("blocked.txt"), b"never").expect("a file");
    fs::create_dir_all(dst.join("blocked.txt")).expect("block it");
    let mut failed = Command::new(common::cli_bin());
    failed
        .arg("--config-dir")
        .arg(work.join("config"))
        .args(["copy", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let mut refused = Command::new(common::cli_bin());
    refused
        .arg("--config-dir")
        .arg(work.join("config"))
        .args(["copy"])
        .arg(format!("{}/", work.join("nope").display()))
        .arg(format!("{}/", dst.display()));
    [("a failure block", failed), ("an error report", refused)]
}

#[test]
fn every_colour_follows_the_one_rule() {
    let work = tempfile::tempdir().expect("tempdir");
    // (case, TERM, NO_COLOR, coloured?)
    let cases: [(&str, &str, Option<&str>, bool); 4] = [
        ("plain", "xterm-256color", None, true),
        ("no-color", "xterm-256color", Some("1"), false),
        ("no-color-empty", "xterm-256color", Some(""), true),
        ("dumb", "dumb", None, false),
    ];
    for (case, term, no_color, coloured) in cases {
        for (what, mut cmd) in commands(work.path(), case) {
            cmd.env_remove("NO_COLOR").env_remove("COLORTERM");
            if let Some(value) = no_color {
                cmd.env("NO_COLOR", value);
            }
            let run = on_terminal(cmd, 120, term, &[]);
            let seen = colours(&run.bytes);
            assert_eq!(
                seen > 0,
                coloured,
                "{case}: {what}: {seen} colour sequence(s)\n{:?}",
                String::from_utf8_lossy(&run.bytes)
            );
        }
    }
    // Off a terminal: no colour, whatever the terminal says it is.
    for (what, mut cmd) in commands(work.path(), "piped") {
        cmd.env_remove("NO_COLOR").env("TERM", "xterm-256color");
        let output = run_with_timeout(cmd, Duration::from_secs(60));
        assert_eq!(colours(&output.stdout), 0, "piped: {what}: {output:?}");
        assert_eq!(colours(&output.stderr), 0, "piped: {what}: {output:?}");
    }
}
