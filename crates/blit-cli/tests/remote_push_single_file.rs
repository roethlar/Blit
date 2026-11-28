//! Regression tests for the "single-file remote push crash" bug.
//!
//! See `docs/bugs/single-file-remote-push-crash.md`. A `blit copy FILE
//! server:/mod/` invocation must actually push the file, not fail with
//! "opening FILE/ during payload planning: Not a directory".

use std::fs;
use std::process::Command;
use std::time::Duration;

mod common;
use common::{run_with_timeout, TestContext};

#[test]
fn push_single_file_to_container_dir() {
    let ctx = TestContext::new();
    let src_file = ctx.workspace.join("hello.txt");
    fs::write(&src_file, b"hello world").expect("write source file");

    let dest_remote = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg("--yes")
        .arg(src_file.to_string_lossy().to_string())
        .arg(&dest_remote);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let dest_file = ctx.module_dir.join("hello.txt");
    assert!(
        dest_file.exists(),
        "expected {} to exist on remote after single-file push",
        dest_file.display()
    );
    let bytes = fs::read(&dest_file).expect("read remote file");
    assert_eq!(bytes, b"hello world");
}

#[test]
fn push_single_file_rename() {
    // `blit copy FILE server:/mod/new.txt` (no trailing slash on dest)
    // — rsync semantics say rename.
    let ctx = TestContext::new();
    let src_file = ctx.workspace.join("orig.txt");
    fs::write(&src_file, b"rename-me").expect("write source");

    let dest_remote = format!("127.0.0.1:{}:/test/renamed.txt", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg("--yes")
        .arg(src_file.to_string_lossy().to_string())
        .arg(&dest_remote);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let dest_file = ctx.module_dir.join("renamed.txt");
    assert!(
        dest_file.exists(),
        "expected {} to exist on remote after rename",
        dest_file.display()
    );
    let bytes = fs::read(&dest_file).expect("read remote file");
    assert_eq!(bytes, b"rename-me");
}

/// pull-v-single-file-empty-name: `-v` lists a file that landed by its
/// name. A source that is one file is recorded under no name — below the
/// source, its path is empty — and `-v` printed an empty line where its
/// name goes, on a push and on a pull alike (a directory's files were
/// listed). It lists the file's own name, whatever the destination calls it
/// — on standard error, where the one progress display lists what `-v` lists
/// (remote-progress-not-fitted).
#[test]
fn verbose_lists_a_single_file_by_its_own_name_on_a_push_and_a_pull() {
    let ctx = TestContext::new();
    let src_file = ctx.workspace.join("one.txt");
    fs::write(&src_file, b"by its name").expect("write source file");
    let listed = |words: Vec<String>| {
        let mut cmd = ctx.cli();
        cmd.args(&words);
        let output = run_with_timeout(cmd, Duration::from_secs(60));
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "{words:?}\nstdout:\n{}\nstderr:\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        // No empty line where the name goes.
        assert!(!stderr.lines().any(str::is_empty), "{words:?}:\n{stderr}");
        stderr
    };
    let push = listed(vec![
        "copy".into(),
        "-v".into(),
        src_file.to_string_lossy().into_owned(),
        format!("127.0.0.1:{}:/test/in/", ctx.daemon_port),
    ]);
    assert!(push.lines().any(|line| line == "one.txt"), "push:\n{push}");
    assert_eq!(
        fs::read(ctx.module_dir.join("in/one.txt")).unwrap(),
        b"by its name"
    );

    let back = ctx.workspace.join("back");
    for (destination, landed) in [
        (format!("{}/", back.display()), back.join("one.txt")),
        (
            back.join("renamed.txt").display().to_string(),
            back.join("renamed.txt"),
        ),
    ] {
        let pull = listed(vec![
            "copy".into(),
            "-v".into(),
            format!("127.0.0.1:{}:/test/in/one.txt", ctx.daemon_port),
            destination,
        ]);
        assert!(pull.lines().any(|line| line == "one.txt"), "pull:\n{pull}");
        assert_eq!(fs::read(&landed).unwrap(), b"by its name");
    }
}
