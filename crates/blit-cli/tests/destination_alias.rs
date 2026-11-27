//! A copy into a destination through an alias — a link within the
//! destination whose text names, through a link outside it, a place within
//! it — lands where the kernel puts it, by `copy` and by `copy --resume`,
//! through the real CLI (Linux: the held-root walk is Linux's).

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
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

/// Two megabytes and a little: the resume's blocks, its first half the
/// half a destination already holds.
fn payload() -> Vec<u8> {
    let mut data = vec![b'A'; 1 << 20];
    data.extend(std::iter::repeat_n(b'B', 1 << 20));
    data.extend_from_slice(b"finish");
    data
}

/// cr-alr1-1: an alias to a file there, more than `PATH_MAX` bytes below the
/// root — eleven names of 200 bytes beneath the root, then, through a short
/// link outside to that folder, eleven more — is written, by `copy` and by
/// `copy --resume`, as the kernel opens it. Its containment checked by
/// `canonicalize`, which cannot say so long a path (`ENAMETOOLONG`), it was
/// taken for an escape: `PROTOCOL_VIOLATION`, exit 1, the whole run ended
/// and the file left as it was.
#[test]
fn a_copy_writes_through_an_alias_deeper_than_a_path_can_say() {
    let data = payload();
    for resume in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("source"), tmp.path().join("dest"));
        fs::create_dir_all(&src).unwrap();
        let half: std::path::PathBuf = (0..11).map(|_| "d".repeat(200)).collect();
        let middle = dst.join(&half);
        fs::create_dir_all(&middle).unwrap();
        let short = tmp.path().join("short");
        std::os::unix::fs::symlink(&middle, &short).unwrap();
        let deep = short.join(&half);
        fs::create_dir_all(&deep).unwrap();
        let leaf = deep.join("result");
        fs::write(&leaf, &data[..1 << 20]).unwrap();
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&leaf, dst.join("entry")).unwrap();
        assert!(
            dst.join(&half).join(&half).as_os_str().len() > libc::PATH_MAX as usize,
            "deeper than a path can say"
        );
        // The kernel opens it.
        drop(
            fs::OpenOptions::new()
                .write(true)
                .open(dst.join("entry"))
                .expect("the kernel's own open"),
        );
        fs::write(src.join("entry"), &data).unwrap();
        let output = copy(&src, &dst, resume);
        assert_eq!(
            output.status.code(),
            Some(0),
            "resume: {resume}: {}",
            said(&output)
        );
        assert!(
            fs::read(&leaf).unwrap() == data,
            "resume: {resume}: written through the alias"
        );
        assert!(dst.join("entry").is_symlink(), "resume: {resume}");
    }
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
