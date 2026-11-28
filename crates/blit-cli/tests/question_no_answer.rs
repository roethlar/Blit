//! question-eof-words: the question that gets no answer — Ctrl-D at a
//! terminal, or a standard input that is closed — is answered in plain
//! words: nothing was done, and the option that skips the question; no
//! source location, no backtrace hint; the status 1.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

mod common;
use common::run_with_timeout;

fn mirror(work: &Path) -> Command {
    let src = work.join("src");
    let dst = work.join("dst");
    fs::create_dir_all(&src).expect("src");
    fs::create_dir_all(&dst).expect("dst");
    fs::write(src.join("a.txt"), b"a").expect("a file");
    fs::write(dst.join("extra.txt"), b"to delete").expect("an extra file");
    let mut cmd = Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(work.join("config"))
        .arg("mirror")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    cmd
}

fn assert_said_plainly(how: &str, said: &str, status: Option<i32>, work: &Path) {
    assert_eq!(status, Some(1), "{how}: {said}");
    assert!(
        said.contains(
            "blit: nothing was done: the question got no answer (its input ended); pass -y to \
             go ahead without being asked"
        ),
        "{how}: {said:?}"
    );
    for noise in ["Location:", "Backtrace", "RUST_BACKTRACE", ".rs:"] {
        assert!(!said.contains(noise), "{how}: {noise:?} said:\n{said}");
    }
    assert!(
        work.join("dst/extra.txt").exists(),
        "{how}: nothing is done"
    );
}

#[test]
fn a_closed_input_at_the_question_is_said_in_plain_words() {
    let work = tempfile::tempdir().expect("tempdir");
    let mut cmd = mirror(work.path());
    cmd.stdin(Stdio::null());
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    assert_said_plainly(
        "closed input",
        &String::from_utf8_lossy(&output.stderr),
        output.status.code(),
        work.path(),
    );
}

/// Ctrl-D typed at the question on a terminal. Linux only: the terminal
/// is a pseudo-terminal opened with `openpty`.
#[cfg(target_os = "linux")]
#[test]
fn ctrl_d_at_the_question_is_said_in_plain_words() {
    let work = tempfile::tempdir().expect("tempdir");
    let run = common::on_terminal(
        mirror(work.path()),
        120,
        "xterm-256color",
        &[(Duration::from_millis(300), b"\x04")],
    );
    assert_said_plainly(
        "Ctrl-D",
        &String::from_utf8_lossy(&run.bytes),
        run.status.code(),
        work.path(),
    );
}
