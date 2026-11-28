//! failure-block-names-no-log-command: a failure block that names fewer
//! files than failed names the command that lists them all — this
//! machine's log of the run, or the destination daemon's — and that
//! command does; and the summary said after Ctrl-C in the retry wait starts
//! on a line of its own.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

mod common;
use common::{run_with_timeout, TestContext};

/// More files that cannot be written at the destination than a summary
/// names (64), each blocked by a directory of its name there.
const BLOCKED: usize = 70;

fn fixture(src: &Path, dst: &Path) {
    fs::create_dir_all(src).expect("src");
    fs::create_dir_all(dst).expect("dst");
    fs::write(src.join("ok.txt"), b"lands").expect("a file");
    for n in 0..BLOCKED {
        let name = format!("blocked{n:03}.txt");
        fs::write(src.join(&name), b"never").expect("a file");
        fs::create_dir_all(dst.join(&name)).expect("block it");
    }
}

/// The command the block names, run with the same configuration folder;
/// it must list every blocked file.
fn assert_named_command_lists_all(route: &str, config: &Path, output: &Output, daemon: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(2), "{route}: {output:?}");
    let line = stdout
        .lines()
        .find(|line| line.contains(" more — "))
        .unwrap_or_else(|| panic!("{route}: no elision line:\n{stdout}"));
    let elided = BLOCKED - 64;
    let command = line
        .strip_prefix(&format!("  … and {elided} more — `"))
        .and_then(|rest| rest.strip_suffix("` lists them all"))
        .unwrap_or_else(|| panic!("{route}: the line names no command: {line:?}"));
    let words: Vec<&str> = command.split(' ').collect();
    assert_eq!(&words[..3], ["blit", "jobs", "log"], "{route}: {command}");
    if daemon.is_empty() {
        assert_eq!(words.len(), 4, "{route}: this machine's log: {command}");
    } else {
        assert_eq!(words[3], daemon, "{route}: the daemon's log: {command}");
    }
    let mut log = Command::new(common::cli_bin());
    log.arg("--config-dir").arg(config).args(&words[1..]);
    let listed = run_with_timeout(log, Duration::from_secs(60));
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.status.success(), "{route}: {listed:?}");
    for n in 0..BLOCKED {
        assert!(
            text.contains(&format!("FAILED   blocked{n:03}.txt")),
            "{route}: `{command}` does not list blocked{n:03}.txt:\n{text}"
        );
    }
}

#[test]
fn a_long_failure_block_names_the_command_that_lists_every_file() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let local_dst = ctx.workspace.join("dst");
    fixture(&src, &local_dst);

    let mut local = ctx.cli();
    local
        .args(["copy", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", local_dst.display()));
    let output = run_with_timeout(local, Duration::from_secs(120));
    assert_named_command_lists_all("local", &ctx.config_dir, &output, "");

    fixture(&src, &ctx.module_dir.join("pushed"));
    let mut push = ctx.cli();
    push.args(["copy", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port));
    let output = run_with_timeout(push, Duration::from_secs(120));
    assert_named_command_lists_all(
        "push",
        &ctx.config_dir,
        &output,
        &format!("127.0.0.1:{}", ctx.daemon_port),
    );
}

/// Ctrl-C typed in the retry wait: the terminal echoes `^C`, and what the
/// command says next starts on the next line. Linux only: the terminal is
/// a pseudo-terminal opened with `openpty`.
#[cfg(target_os = "linux")]
#[test]
fn the_summary_after_ctrl_c_starts_on_a_line_of_its_own() {
    let work = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (work.path().join("src"), work.path().join("dst"));
    fs::create_dir_all(&src).expect("src");
    fs::create_dir_all(dst.join("blocked.txt")).expect("block it");
    fs::write(src.join("ok.txt"), b"lands").expect("a file");
    fs::write(src.join("blocked.txt"), b"never").expect("a file");
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(work.path().join("config"))
        .args(["copy", "--retries", "1", "--retry-wait", "30"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let run = common::on_terminal(
        cmd,
        120,
        "xterm-256color",
        &[(Duration::from_millis(1500), b"\x03")],
    );
    let text = String::from_utf8_lossy(&run.bytes);
    assert_eq!(run.status.code(), Some(130), "{text:?}");
    let after = text
        .split_once("^C")
        .unwrap_or_else(|| panic!("no ^C echoed: {text:?}"))
        .1;
    assert!(
        after.starts_with("\r\n"),
        "said after ^C on its line: {text:?}"
    );
    assert!(after.contains("Copy complete"), "{text:?}");
}
