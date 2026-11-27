//! A copy into a destination through an alias — a link within the
//! destination whose text names, through a link outside it, a place within
//! it — lands where the kernel puts it, by `copy` and by `copy --resume`,
//! through the real CLI (Linux: the held-root walk is Linux's).

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

mod common;
use common::{cli_command, run_with_timeout};

fn copy(src: &Path, dst: &Path, resume: bool) -> Output {
    let mut cmd = cli_command();
    cmd.arg("copy").arg("--retries").arg("0");
    if resume {
        cmd.arg("--resume");
    }
    cmd.arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    run_with_timeout(cmd, Duration::from_secs(120))
}

fn said(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// cr-alr1-2: an alias into a directory of the destination whose link names
/// two directories not there yet has them made beneath the root, and the
/// file copied there, by `copy` and by `copy --resume` — as before the
/// alias was resolved as the kernel resolves it. Since, only a last name
/// not there was taken as missing, and the file failed (`ENOENT`), exit 2.
#[test]
fn a_copy_makes_the_directories_an_alias_names() {
    for resume in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("source"), tmp.path().join("dest"));
        fs::create_dir_all(src.join("entry").join("child")).unwrap();
        fs::create_dir_all(dst.join("existing")).unwrap();
        fs::write(src.join("entry").join("child").join("file"), b"payload").unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::os::unix::fs::symlink(dst.join("existing"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("new").join("sub"), dst.join("entry")).unwrap();
        let output = copy(&src, &dst, resume);
        assert_eq!(
            output.status.code(),
            Some(0),
            "resume: {resume}: {}",
            said(&output)
        );
        let landed = dst.join("existing/new/sub/child/file");
        assert_eq!(
            fs::read(&landed).ok().as_deref(),
            Some(&b"payload"[..]),
            "resume: {resume}: made where the alias leads"
        );
        assert!(dst.join("entry").is_symlink(), "resume: {resume}");
    }
}
