//! write-failure-ends-pull: a write that fails for one file — here a limit
//! on one file's size refuses it — fails that file, and the rest of the
//! manifest lands: on both carriers (the TCP data plane and the control
//! connection), pulled to this machine and pushed to a daemon. Through the
//! real binaries. The pull (and the push to a daemon) used to end the whole
//! run over it, exit 1, with a source location under the error.
//!
//! Unix only: the limit is `RLIMIT_FSIZE`.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

mod common;
use common::{limit_file_size, run_with_timeout, TestContext};

/// `transfers::failures::EXIT_PARTIAL_FAILURE`, as an operator's shell sees
/// it.
const EXIT_PARTIAL_FAILURE: i32 = 2;

/// No file may grow past this: `big.bin` cannot be written, `small.txt`
/// can.
const LIMIT: u64 = 128 * 1024;

/// The carriers a transfer can ride: the TCP data plane, and the control
/// connection (`--force-grpc`).
const CARRIERS: [&[&str]; 2] = [&[], &["--force-grpc"]];

/// `big.bin` (1 MiB, a streamed record of its own) and `small.txt` in `dir`.
fn fixture(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let big: Vec<u8> = (0..1024 * 1024).map(|at| (at % 251) as u8).collect();
    fs::write(dir.join("big.bin"), big).unwrap();
    fs::write(dir.join("small.txt"), b"small\n").unwrap();
}

fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The one file failed, the run went on: exit 2, `small.txt` at `landed`,
/// nothing at `big.bin`'s name (the failed write's target is removed, as
/// every failed write's is), the file named among those that did not land,
/// and an operator's error — no source location.
fn assert_one_file_failed(output: &Output, landed: &Path, what: &str) {
    let said = said(output);
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "{what}: the run goes on past the one file\n{said}"
    );
    assert_eq!(
        fs::read(landed.join("small.txt")).ok().as_deref(),
        Some(&b"small\n"[..]),
        "{what}: the rest of the manifest lands\n{said}"
    );
    assert!(
        fs::symlink_metadata(landed.join("big.bin")).is_err(),
        "{what}: nothing that looks like a copy is left at big.bin's name\n{said}"
    );
    assert!(
        said.contains("big.bin"),
        "{what}: the file is named\n{said}"
    );
    assert!(
        !said.contains("Location:"),
        "{what}: an operator's error, no source location\n{said}"
    );
}

fn blit(ctx: &TestContext, args: &[&str], limit: Option<u64>) -> Output {
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.current_dir(&ctx.workspace)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args);
    if let Some(limit) = limit {
        limit_file_size(&mut cmd, limit);
    }
    run_with_timeout(cmd, Duration::from_secs(120))
}

/// A pull whose one file cannot be written here: the rest lands, exit 2 —
/// on both carriers.
#[test]
fn a_pull_whose_one_file_cannot_be_written_lands_the_rest_on_both_carriers() {
    let ctx = TestContext::new();
    fixture(&ctx.module_dir.join("src"));
    let source = format!("127.0.0.1:{}:/test/src/", ctx.daemon_port);
    for carrier in CARRIERS {
        let dst = ctx.workspace.join(format!("dst{}", carrier.len()));
        let mut args = vec!["copy"];
        args.extend_from_slice(carrier);
        let typed = format!("{}/", dst.display());
        args.extend_from_slice(&["--retries", "0", &source, &typed]);
        let output = blit(&ctx, &args, Some(LIMIT));
        assert_one_file_failed(&output, &dst, &format!("pull {carrier:?}"));
    }
}

/// A push to a daemon that cannot write its one file: the daemon fails
/// that file, the rest lands, exit 2 — on both carriers.
#[test]
fn a_push_whose_one_file_the_daemon_cannot_write_lands_the_rest_on_both_carriers() {
    let ctx = TestContext::builder().file_size_limit(LIMIT).build();
    let src = ctx.workspace.join("src");
    fixture(&src);
    let typed_src = format!("{}/", src.display());
    for carrier in CARRIERS {
        let into = format!("pushed{}", carrier.len());
        let destination = format!("127.0.0.1:{}:/test/{into}/", ctx.daemon_port);
        let mut args = vec!["copy"];
        args.extend_from_slice(carrier);
        args.extend_from_slice(&["--retries", "0", &typed_src, &destination]);
        let output = blit(&ctx, &args, None);
        assert_one_file_failed(
            &output,
            &ctx.module_dir.join(&into),
            &format!("push {carrier:?}"),
        );
    }
}

/// The file that could not be written is a failure like any other: the
/// retry pass takes it up.
#[test]
fn a_file_that_could_not_be_written_is_retried() {
    let ctx = TestContext::new();
    fixture(&ctx.module_dir.join("src"));
    let source = format!("127.0.0.1:{}:/test/src/", ctx.daemon_port);
    let dst = ctx.workspace.join("dst");
    let typed = format!("{}/", dst.display());
    let output = blit(
        &ctx,
        &[
            "copy",
            "--retries",
            "1",
            "--retry-wait",
            "0",
            &source,
            &typed,
        ],
        Some(LIMIT),
    );
    assert_one_file_failed(&output, &dst, "pull with a retry");
    assert!(
        said(&output).contains("retrying 1 file(s)"),
        "the retry pass took the file up\n{}",
        said(&output)
    );
}
