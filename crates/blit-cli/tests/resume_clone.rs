//! TRANSFER_RULINGS T3, the clone rule, with the real binary (Linux, which
//! clones into the file that is there): a local `--resume` onto an empty
//! name, and onto a partial, is a clone where the filesystem makes one,
//! and the diagnostics counter file names the primitive — `resume_clone`,
//! or `resume_clone_refused` where the system refused it; and a destination
//! with a second name is not cloned into: it is replaced, as a resume
//! replaces it (`resume-linked-dest-writers`), and the other name keeps its
//! bytes.
//!
//! Each guard that needs a clone says aloud where the temporary
//! directory's filesystem cannot make one (tmpfs) and is then not
//! evidence: the run with the temporary directory on Btrfs is.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

mod common;
use common::{cli_command, run_with_timeout};

/// Whether `dir`'s filesystem clones, asked of it with two files.
fn clones_in(dir: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let a = dir.join(".probe-a");
    let b = dir.join(".probe-b");
    fs::write(&a, vec![7u8; 64 * 1024]).unwrap();
    fs::write(&b, b"").unwrap();
    let src = fs::File::open(&a).unwrap();
    let dst = fs::OpenOptions::new().write(true).open(&b).unwrap();
    // SAFETY: both descriptors are open for the call.
    let rc = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) };
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    rc == 0
}

fn counted(counters: &Path, event: &str) -> Vec<u64> {
    fs::read_to_string(counters)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == event).then(|| value.parse().ok()).flatten()
        })
        .collect()
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Bytes no two blocks of which are alike, of a length that is no whole
/// number of the filesystem's blocks.
fn source_bytes() -> Vec<u8> {
    let len = 3 * 1024 * 1024 + 4096 * 5 + 7;
    (0..len)
        .map(|i: usize| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

/// `blit copy --resume <src>/ <dst>/`, with the counter file.
fn resume_copy(work: &Path, counters: &Path) -> Output {
    let mut cmd = cli_command();
    cmd.arg("--diagnostics-counter-file").arg(counters);
    cmd.args(["copy", "--yes", "--resume"]);
    cmd.arg(format!("{}/", work.join("src").display()));
    cmd.arg(work.join("dst"));
    run_with_timeout(cmd, Duration::from_secs(120))
}

/// The run's clone, as its counters name it: `Some(bytes cloned)`, or
/// `None` where the filesystem cannot clone and the system's refusal was
/// counted instead — the guard then says so aloud.
fn the_clone(work: &Path, counters: &Path, what: &str, output: &Output) -> Option<u64> {
    let clones = counted(counters, "resume_clone");
    if clones_in(work) {
        assert_eq!(clones.len(), 1, "{what}: one clone\n{}", said(output));
        Some(clones[0])
    } else {
        eprintln!("{what}: could not run: the temporary directory's filesystem does not clone");
        assert!(clones.is_empty(), "{what}: no clone where none can be made");
        assert!(
            !counted(counters, "resume_clone_refused").is_empty(),
            "{what}: the refusal is counted\n{}",
            said(output)
        );
        None
    }
}

#[test]
fn a_local_resume_onto_an_empty_name_is_a_clone() {
    let work = tempfile::tempdir().unwrap();
    let data = source_bytes();
    fs::create_dir_all(work.path().join("src")).unwrap();
    fs::write(work.path().join("src/f"), &data).unwrap();
    let counters = work.path().join("counters");
    let output = resume_copy(work.path(), &counters);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(fs::read(work.path().join("dst/f")).unwrap(), data);
    if let Some(cloned) = the_clone(work.path(), &counters, "an empty name", &output) {
        assert_eq!(
            cloned,
            data.len() as u64 / 4096 * 4096,
            "all but the short end"
        );
    }
}

#[test]
fn a_local_resume_onto_a_partial_is_a_clone() {
    let work = tempfile::tempdir().unwrap();
    let data = source_bytes();
    fs::create_dir_all(work.path().join("src")).unwrap();
    fs::create_dir_all(work.path().join("dst")).unwrap();
    fs::write(work.path().join("src/f"), &data).unwrap();
    // What an unfinished resume leaves: the source's beginning, one byte
    // longer than the source.
    let mut partial = data[..data.len() / 4].to_vec();
    partial.resize(data.len() + 1, 0);
    fs::write(work.path().join("dst/f"), &partial).unwrap();
    let counters = work.path().join("counters");
    let output = resume_copy(work.path(), &counters);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(
        fs::read(work.path().join("dst/f")).unwrap(),
        data,
        "the source's bytes, at its length"
    );
    the_clone(work.path(), &counters, "a partial", &output);
}

/// The destination's name is a hard link to a file with another name:
/// a clone into it would change that other name too. It is replaced by a
/// fresh partial, and that is cloned into; the other name keeps its bytes.
#[test]
fn a_local_resume_does_not_clone_into_a_file_with_a_second_name() {
    let work = tempfile::tempdir().unwrap();
    let data = source_bytes();
    fs::create_dir_all(work.path().join("src")).unwrap();
    fs::create_dir_all(work.path().join("dst")).unwrap();
    fs::write(work.path().join("src/f"), &data).unwrap();
    let theirs = b"another name's own bytes".repeat(1000);
    let other = work.path().join("other");
    fs::write(&other, &theirs).unwrap();
    fs::hard_link(&other, work.path().join("dst/f")).unwrap();
    let counters = work.path().join("counters");
    let output = resume_copy(work.path(), &counters);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(fs::read(work.path().join("dst/f")).unwrap(), data);
    assert_eq!(
        fs::read(&other).unwrap(),
        theirs,
        "the other name keeps its bytes\n{}",
        said(&output)
    );
    the_clone(work.path(), &counters, "a second name", &output);
}
