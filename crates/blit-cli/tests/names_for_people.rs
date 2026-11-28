//! names-raw-on-terminal: what blit says for people never passes a byte a
//! terminal obeys, whatever the files are called — on every route, in every
//! message a name reaches: a `-v` list, a warning, a failure block, a
//! summary, `blit jobs log`. And what a script reads — `--json` — keeps each
//! name exactly.
//!
//! The names hold an escape sequence, a window-title sequence ended by a
//! bell, a carriage return, backspaces, a line break, DEL, a C1 control, a
//! right-to-left override and — where the filesystem takes one — bytes that
//! are not UTF-8. Unix only: Windows names cannot hold control characters.
#![cfg(unix)]

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

mod common;
use common::{run_with_timeout, DaemonOptions, TestContext};

/// Each kind of hostile name, and how every message for people shows it.
fn kinds() -> Vec<(&'static [u8], &'static str)> {
    let mut kinds: Vec<(&[u8], &str)> = vec![
        (b"red\x1b[31mRED", r"red\u{1b}[31mRED"),
        (b"ttl\x1b]0;PWNED\x07", r"ttl\u{1b}]0;PWNED\u{7}"),
        (b"cr\rHIDE", r"cr\rHIDE"),
        (b"bs\x08\x08xx", r"bs\u{8}\u{8}xx"),
        (b"nl\nNL", r"nl\nNL"),
        (b"del\x7f", r"del\u{7f}"),
        ("csi\u{9b}31m".as_bytes(), r"csi\u{9b}31m"),
        ("rtl\u{202e}gnp".as_bytes(), r"rtl\u{202e}gnp"),
    ];
    if takes_raw_names() {
        kinds.push((b"bad\xff\xfe", r"bad\xff\xfe"));
    }
    kinds
}

/// Whether this filesystem keeps a name that is not UTF-8 (APFS refuses).
fn takes_raw_names() -> bool {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join(std::ffi::OsStr::from_bytes(b"x\xff")), b"").is_ok()
}

fn named(dir: &Path, stem: &[u8], variant: &str) -> PathBuf {
    let mut name = stem.to_vec();
    name.extend_from_slice(format!("-{variant}.txt").as_bytes());
    dir.join(std::ffi::OsStr::from_bytes(&name))
}

/// A source with, for each kind, a file that lands and a file that cannot
/// be written at the destination (a directory stands at its name there).
fn fixture(src: &Path, dst: &Path) {
    fs::create_dir_all(src).expect("src");
    fs::create_dir_all(dst).expect("dst");
    for (stem, _) in kinds() {
        fs::write(named(src, stem, "ok"), b"lands").expect("a file that lands");
        fs::write(named(src, stem, "blocked"), b"never lands").expect("a blocked file");
        fs::create_dir_all(named(dst, stem, "blocked")).expect("block it");
    }
}

/// A source file each kind that cannot be read: what the SENDING end says.
fn unreadable(src: &Path) -> Vec<PathBuf> {
    kinds()
        .into_iter()
        .map(|(stem, _)| {
            let path = named(src, stem, "unread");
            fs::write(&path, b"secret").expect("an unreadable file");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod");
            path
        })
        .collect()
}

/// No byte a terminal obeys, from any name: no escape, bell, carriage
/// return, backspace, DEL, C1 control or override, and no name's own line
/// break — and every name that is said at all said as `shown`.
fn assert_said_for_people(route: &str, stream: &str, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    for forbidden in [0x1b_u8, 0x07, 0x08, b'\r', 0x7f] {
        assert!(
            !bytes.contains(&forbidden),
            "{route}: {stream} holds byte {forbidden:#04x}:\n{text}"
        );
    }
    for (name, _) in kinds() {
        assert!(
            !bytes.windows(name.len()).any(|window| window == name),
            "{route}: {stream} holds the name {name:?} as it is:\n{text}"
        );
    }
    assert!(
        !text.contains('\u{9b}') && !text.contains('\u{202e}'),
        "{route}: {stream} holds a C1 control or an override:\n{text}"
    );
}

/// Each kind's name, said as `shown`, at least once in `bytes`, for files
/// of `variant` — a name that is not text by its bytes, in every message,
/// the receiving end's per-file warning among them (each write site records
/// a failure by the exact name it holds).
fn assert_each_named(route: &str, stream: &str, bytes: &[u8], variant: &str) {
    let text = String::from_utf8_lossy(bytes);
    for (_, shown) in kinds() {
        let name = format!("{shown}-{variant}.txt");
        assert!(
            text.contains(&name),
            "{route}: {stream} does not name {name}:\n{text}"
        );
    }
}

fn run(mut cmd: std::process::Command) -> Output {
    cmd.env("NO_COLOR", "1");
    run_with_timeout(cmd, Duration::from_secs(120))
}

#[test]
fn a_local_run_says_every_name_for_people_and_its_json_keeps_them() {
    let work = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (work.path().join("src"), work.path().join("dst"));
    fixture(&src, &dst);
    let _unread = unreadable(&src);
    let config = work.path().join("config");
    let mut cmd = std::process::Command::new(common::cli_bin());
    cmd.arg("--config-dir").arg(&config);
    cmd.args(["copy", "-v", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run(cmd);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_said_for_people("local", "stdout", &output.stdout);
    assert_said_for_people("local", "stderr", &output.stderr);
    assert_each_named("local", "the failure block", &output.stdout, "blocked");

    // `blit jobs log` says the run's log for people too; `-v` named the run.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let run_id = stderr
        .split(|c: char| !c.is_ascii_hexdigit())
        .find(|word| word.len() == 32)
        .expect("-v names the run")
        .to_string();
    let mut log = std::process::Command::new(common::cli_bin());
    log.arg("--config-dir")
        .arg(&config)
        .args(["jobs", "log", &run_id]);
    let logged = run(log);
    assert!(logged.status.success(), "{logged:?}");
    assert_said_for_people("jobs log", "stdout", &logged.stdout);
    assert_each_named("jobs log", "stdout", &logged.stdout, "blocked");

    // `--json` keeps each name exactly.
    let mut cmd = std::process::Command::new(common::cli_bin());
    cmd.arg("--config-dir").arg(&config);
    cmd.args(["copy", "--json", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run(cmd);
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json");
    let failed: Vec<&str> = document["failures"]
        .as_array()
        .expect("failures")
        .iter()
        .filter_map(|failure| failure["relative_path"].as_str())
        .collect();
    assert!(
        failed.contains(&"red\u{1b}[31mRED-blocked.txt") && failed.contains(&"nl\nNL-blocked.txt"),
        "--json keeps the names exactly: {failed:?}"
    );
}

#[test]
fn a_push_and_a_pull_say_every_name_for_people() {
    let ctx = TestContext::new();
    let work = tempfile::tempdir().expect("tempdir");

    // Push: the -v list, the sending end's warnings, the failure block.
    let src = work.path().join("src");
    let dest_dir = ctx.module_dir.join("pushed");
    fixture(&src, &dest_dir);
    let _unread = unreadable(&src);
    let mut cmd = ctx.cli();
    cmd.args(["copy", "-v", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port));
    let output = run(cmd);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_said_for_people("push", "stdout", &output.stdout);
    assert_said_for_people("push", "stderr", &output.stderr);
    assert_each_named("push", "the -v list", &output.stderr, "ok");
    assert_each_named("push", "the failure block", &output.stdout, "blocked");
    assert_each_named("push", "the warnings", &output.stderr, "unread");

    // Pull: the -v list, the receiving end's warnings, the failure block.
    let module_src = ctx.module_dir.join("pullsrc");
    let local_dst = work.path().join("pulled");
    fixture(&module_src, &local_dst);
    let mut cmd = ctx.cli();
    cmd.args(["copy", "-v", "--retries", "0"])
        .arg(format!("127.0.0.1:{}:/test/pullsrc/", ctx.daemon_port))
        .arg(format!("{}/", local_dst.display()));
    let output = run(cmd);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_said_for_people("pull", "stdout", &output.stdout);
    assert_said_for_people("pull", "stderr", &output.stderr);
    assert_each_named("pull", "the -v list", &output.stderr, "ok");
    assert_each_named("pull", "the failure block", &output.stdout, "blocked");
    assert_each_named("pull", "the warnings", &output.stderr, "blocked");
}

#[test]
fn daemon_to_daemon_says_every_name_for_people() {
    let ctx = TestContext::new();
    let second = ctx.spawn_second_daemon(
        "names_b",
        &DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    let src = ctx.module_dir.join("d2dsrc");
    let dst = second.module_dir.join("d2d");
    fixture(&src, &dst);
    let mut cmd = ctx.cli();
    cmd.args(["copy", "-v", "--retries", "0"])
        .arg(format!("127.0.0.1:{}:/test/d2dsrc/", ctx.daemon_port))
        .arg(format!("127.0.0.1:{}:/test/d2d/", second.port));
    let output = run(cmd);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_said_for_people("daemon to daemon", "stdout", &output.stdout);
    assert_said_for_people("daemon to daemon", "stderr", &output.stderr);
    assert_each_named(
        "daemon to daemon",
        "the failure block",
        &output.stdout,
        "blocked",
    );
}
