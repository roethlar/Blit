//! R46-F1 regression: `blit move` between two local paths must NOT
//! purge unrelated entries from the destination.
//!
//! Pre-fix `crates/blit-cli/src/transfers/mod.rs:458` passed
//! `mirror=true` into the local-to-local move arm, so any file/dir
//! that existed at the destination but not at the source got
//! silently deleted along with the move. The other three move arms
//! (remote→local, local→remote, remote→remote) all correctly used
//! `mirror=false` — this was a bare-local outlier and a real
//! data-loss bug.

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use tempfile::tempdir;

mod common;
use common::{cli_command, entry_below, finding_tree, run_with_timeout, symlink};

/// cr-r46-1, TREE_FIDELITY D11: what a move says of a directory it leaves
/// because it did not carry it (`blit_core::moved::NOT_CARRIED_DIRECTORY_STAYS`).
const NOT_CARRIED: &str = "it is a directory the move did not carry";

/// `blit move -y <source> <destination>`, as typed, with `extra` options
/// first.
fn run_move(extra: &[&str], source: &str, destination: &str) -> Output {
    let mut cmd = cli_command();
    cmd.arg("move").arg("--yes").args(extra);
    cmd.arg(source).arg(destination);
    run_with_timeout(cmd, Duration::from_secs(60))
}

/// [`run_move`], run in `dir`: a source typed relative to it.
fn run_move_in(dir: &Path, source: &str, destination: &str) -> Output {
    let mut cmd = cli_command();
    cmd.current_dir(dir).arg("move").arg("--yes");
    cmd.arg(source).arg(destination);
    run_with_timeout(cmd, Duration::from_secs(60))
}

/// Its exit status and everything it said, for an assertion's message.
fn said(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// local-move-loses-uncarried: a local move removes what it carried and
/// nothing else. The finding's tree — one file, four links of every kind,
/// an empty directory and a directory holding only a link — was moved
/// whole: `Copied: 1 file(s)`, exit 0, the one file at the destination
/// and the source gone, every link with it. A link is data (the text it
/// holds), and no transfer carries one.
///
/// Now the file goes, as it does from a daemon; every link stays where it
/// was, holding what it held, and so does the directory that holds one;
/// each is named, in the words a move from a daemon uses, and the move
/// does not end well.
///
/// cr-r46-1 left the empty directory, `sub/empty`, with `sub` above it,
/// named: no transfer carried a directory by itself. TREE_FIDELITY D11
/// (slice 3): the move carries it — it is at the destination, and gone from
/// the source with `sub`, which held nothing else. It went once nothing was
/// in it — at neither end — before either.
///
/// Ungated: where no link can be made (Windows without the privilege)
/// the tree is a file and directories alone.
///
/// TREE_FIDELITY slice 5 (D11): the move carries the links — each is at the
/// destination, holding what the source's holds — and its account holds
/// each with its target: each goes from the source as itself, and the move
/// is complete, exit 0. A Windows source carries none yet (each is what it
/// was: not carried, named, exit 1). A macOS destination makes no link yet,
/// and each is a failed delivery — so nothing at all is removed
/// ([`a_local_move_to_macos_whose_links_are_not_made_removes_nothing`]).
#[cfg(not(target_os = "macos"))]
#[test]
fn a_local_move_removes_what_it_carried_and_leaves_what_it_did_not() {
    let tmp = tempdir().expect("tempdir");
    let (src, links) = finding_tree(tmp.path());
    let dst = tmp.path().join("dst");
    let typed = format!("{}/", src.display());
    let output = run_move(&[], &typed, &format!("{}/", dst.display()));
    let what = said(&output);

    // What was carried is at the destination and gone from the source.
    assert_eq!(
        fs::read(dst.join("a.txt")).expect("moved"),
        b"hello",
        "{what}"
    );
    assert!(!src.join("a.txt").exists(), "the file it carried\n{what}");
    // TREE_FIDELITY D11 (slice 5): from a Unix source the move carries every
    // link and removes each, as itself, while it holds the target that was
    // sent: the move is complete. A Windows source carries none yet, and
    // each stays, named, as before.
    let carried = cfg!(unix);
    assert_eq!(
        output.status.code(),
        Some(if carried { 0 } else { 1 }),
        "the move is complete only where the links are carried\n{what}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !src.join("sub").exists() && dst.join("sub/empty").is_dir(),
        "the empty directory it carried is at the destination and gone from the source\n{what}"
    );
    assert!(!stderr.contains(NOT_CARRIED), "{what}");
    for (name, target) in &links {
        let link = src.join(name);
        if carried {
            assert!(
                fs::symlink_metadata(&link).is_err(),
                "{name} is gone from the source\n{what}"
            );
            assert_eq!(
                fs::read_link(dst.join(name)).expect("carried"),
                Path::new(target),
                "{name} is carried as a link\n{what}"
            );
            continue;
        }
        assert!(
            fs::symlink_metadata(&link).is_ok_and(|entry| entry.file_type().is_symlink()),
            "{name} stays where it was\n{what}"
        );
        assert_eq!(
            fs::read_link(&link).expect("a link"),
            Path::new(target),
            "{name} holds what it held\n{what}"
        );
        let entry = entry_below(&typed, name);
        assert!(
            stderr.contains(&format!(
                "cannot remove '{}': {}",
                entry.display(),
                blit_core::moved::A_LINK_STAYS
            )),
            "{name} is named, and why it stays\n{what}"
        );
        assert!(
            fs::symlink_metadata(dst.join(name)).is_err(),
            "no transfer carried {name}\n{what}"
        );
    }
    assert_eq!(
        src.join("onlylinks").is_dir(),
        !carried,
        "a directory that holds only a link goes with it where it is carried\n{what}"
    );
    assert_eq!(
        fs::read(tmp.path().join("elsewhere/target.txt")).unwrap(),
        b"out of the tree",
        "nothing is removed through a link\n{what}"
    );
    // move-leftover-no-report: the summary of what it moved comes first,
    // and the entries left are named after it. It printed none.
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Copied: 1 file(s)"),
        "{what}"
    );
}

/// TREE_FIDELITY D0, D12 (slice 5): a macOS destination makes no link yet —
/// each link's delivery fails, in a kind of its own — and while any entry's
/// delivery has failed the whole source is kept (D-2026-07-30-1): nothing is
/// removed, the file it copied included.
#[cfg(target_os = "macos")]
#[test]
fn a_local_move_to_macos_whose_links_are_not_made_removes_nothing() {
    let tmp = tempdir().expect("tempdir");
    let (src, links) = finding_tree(tmp.path());
    let dst = tmp.path().join("dst");
    let typed = format!("{}/", src.display());
    let output = run_move(&[], &typed, &format!("{}/", dst.display()));
    let what = said(&output);
    assert_ne!(output.status.code(), Some(0), "{what}");
    assert!(src.join("a.txt").exists(), "nothing is removed\n{what}");
    for (name, target) in &links {
        assert_eq!(
            fs::read_link(src.join(name)).expect("the link stays"),
            Path::new(target),
            "{what}"
        );
        assert!(fs::symlink_metadata(dst.join(name)).is_err(), "{what}");
    }
}

/// A tree of files and directories alone still moves whole: everything
/// lands, the source is gone, and the move ends well — typed as its
/// contents (`src/`) or as itself (`src`).
#[test]
fn a_local_move_of_files_alone_removes_the_whole_source() {
    for contents in [true, false] {
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(src.join("nested/deeper")).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.txt"), b"alpha").unwrap();
        fs::write(src.join("nested/b.txt"), b"bravo").unwrap();
        fs::write(src.join("nested/deeper/c.txt"), b"charlie").unwrap();
        fs::write(src.join("empty.bin"), b"").unwrap();
        let typed = if contents {
            format!("{}/", src.display())
        } else {
            src.display().to_string()
        };
        let output = run_move(&[], &typed, &format!("{}/", dst.display()));
        let what = format!("move {typed}\n{}", said(&output));
        assert_eq!(output.status.code(), Some(0), "{what}");
        let landed = if contents {
            dst.clone()
        } else {
            dst.join("src")
        };
        for (name, body) in [
            ("a.txt", &b"alpha"[..]),
            ("nested/b.txt", b"bravo"),
            ("nested/deeper/c.txt", b"charlie"),
            ("empty.bin", b""),
        ] {
            assert_eq!(fs::read(landed.join(name)).expect(name), body, "{what}");
        }
        assert!(!src.exists(), "the source is gone\n{what}");
    }
}

/// cr-r46-1: a move removes a directory only where the destination is
/// known to have its counterpart. The reviewer moved a file and
/// `old/empty/`: the file landed, `old/empty/` was at neither end, and the
/// move exited 0; cr-r46-1 then left every directory nothing was carried
/// into, named, exit 1. TREE_FIDELITY D11 (slice 3): a move carries every
/// directory, the empty ones too, and removes each — emptied, by a removal
/// of itself alone — once the destination has it.
///
/// Here, typed as itself (`old`) and as its contents (`old/`): every
/// directory goes, the empty siblings too, and the move ends well, each at
/// the destination. A source that is an empty directory is moved: the
/// destination is made, and the source goes (D3). A source whose files the
/// destination already held — none of them sent (`--checksum`) — goes
/// whole: those files are there, and so are the directories they are in.
#[test]
fn a_local_move_carries_and_removes_every_directory_the_empty_ones_too() {
    for contents in [false, true] {
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("old");
        let dst = tmp.path().join("dst");
        for dir in ["empty", "deep/a/b", "deep/a/side", "deep/sibling"] {
            fs::create_dir_all(src.join(dir)).unwrap();
        }
        fs::write(src.join("f.txt"), b"landed").unwrap();
        fs::write(src.join("deep/a/b/c.txt"), b"deep").unwrap();
        let typed = if contents {
            format!("{}/", src.display())
        } else {
            src.display().to_string()
        };
        let output = run_move(&[], &typed, &format!("{}/", dst.display()));
        let what = format!("move {typed}\n{}", said(&output));
        let landed = if contents {
            dst.clone()
        } else {
            dst.join("old")
        };
        assert_eq!(fs::read(landed.join("f.txt")).unwrap(), b"landed", "{what}");
        assert_eq!(
            fs::read(landed.join("deep/a/b/c.txt")).unwrap(),
            b"deep",
            "{what}"
        );
        assert_eq!(output.status.code(), Some(0), "{what}");
        for carried in ["empty", "deep/a/side", "deep/sibling"] {
            assert!(
                landed.join(carried).is_dir(),
                "{carried} is carried\n{what}"
            );
        }
        assert!(!src.exists(), "the source went whole\n{what}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(NOT_CARRIED),
            "{what}"
        );
    }

    // A source that is an empty directory: carried — the destination is
    // made — and gone.
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("nothing");
    fs::create_dir_all(&src).unwrap();
    let typed = src.display().to_string();
    let output = run_move(
        &[],
        &typed,
        &format!("{}/", tmp.path().join("dst").display()),
    );
    let what = said(&output);
    assert_eq!(output.status.code(), Some(0), "{what}");
    assert!(!src.exists(), "{what}");
    assert!(tmp.path().join("dst/nothing").is_dir(), "{what}");

    // Every file already at the destination, as it is at the source: none
    // is sent, all count as landed, and the directories they are in are at
    // the destination — so the source goes whole.
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    for at in [&src, &dst] {
        fs::create_dir_all(at.join("sub/deeper")).unwrap();
        fs::write(at.join("sub/deeper/same.txt"), b"already there").unwrap();
    }
    let output = run_move(
        &["--checksum"],
        &format!("{}/", src.display()),
        &format!("{}/", dst.display()),
    );
    let what = said(&output);
    assert_eq!(output.status.code(), Some(0), "{what}");
    assert!(!src.exists(), "{what}");
    assert_eq!(
        fs::read(dst.join("sub/deeper/same.txt")).unwrap(),
        b"already there",
        "{what}"
    );
}

/// `move --dry-run` removes nothing: it is refused before anything is
/// read, copied or removed.
#[test]
fn a_local_move_dry_run_removes_nothing() {
    let tmp = tempdir().expect("tempdir");
    let (src, links) = finding_tree(tmp.path());
    let dst = tmp.path().join("dst");
    let output = run_move(
        &["--dry-run"],
        &format!("{}/", src.display()),
        &format!("{}/", dst.display()),
    );
    let what = said(&output);
    assert_ne!(output.status.code(), Some(0), "{what}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("move does not support --dry-run"),
        "{what}"
    );
    assert_eq!(fs::read(src.join("a.txt")).unwrap(), b"hello", "{what}");
    assert!(src.join("sub/empty").is_dir(), "{what}");
    for (name, _) in links {
        assert!(
            fs::symlink_metadata(src.join(name)).is_ok(),
            "{name}\n{what}"
        );
    }
    assert!(!dst.exists(), "nothing was copied\n{what}");
}

/// A source that is one file: it is moved, and nothing beside it is
/// touched. A source that is a link to a file is not carried — the walk
/// keeps regular files only — and the removal took it all the same
/// (`remove_file` of what `is_file` said, through the link, was a file).
/// Now it stays with the file it points to, as from a daemon, and the
/// move says so and does not end well — refused before anything is
/// copied (cr-r46-6), as every source that is a link was. TREE_FIDELITY D3
/// (`tf-5e`): where a source carries links (Unix) the link typed as itself
/// is what is moved — the link arrives, holding its target, and goes from
/// the source; the file it points to stays. Windows' source carries none:
/// refused there, as before.
#[test]
fn a_local_move_of_one_file_takes_that_file_and_nothing_else() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("a.txt"), b"one file").unwrap();
    fs::write(src.join("beside.txt"), b"not moved").unwrap();
    let output = run_move(
        &[],
        &src.join("a.txt").display().to_string(),
        &format!("{}/", dst.display()),
    );
    let what = said(&output);
    assert_eq!(output.status.code(), Some(0), "{what}");
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"one file", "{what}");
    assert!(!src.join("a.txt").exists(), "the file was moved\n{what}");
    assert_eq!(fs::read(src.join("beside.txt")).unwrap(), b"not moved");

    if !symlink("beside.txt", &src.join("link.txt"), false) {
        return;
    }
    let link = src.join("link.txt");
    let output = run_move(
        &[],
        &link.display().to_string(),
        &format!("{}/", dst.display()),
    );
    let what = said(&output);
    if cfg!(unix) {
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(
            fs::read_link(dst.join("link.txt")).unwrap(),
            Path::new("beside.txt"),
            "the link itself arrives\n{what}"
        );
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "and goes from the source\n{what}"
        );
        assert_eq!(fs::read(src.join("beside.txt")).unwrap(), b"not moved");
        return;
    }
    assert_eq!(output.status.code(), Some(1), "{what}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!(
            "source '{}' is a symbolic link, which a move does not carry",
            link.display()
        )),
        "{what}"
    );
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("beside.txt"),
        "{what}"
    );
    assert_eq!(fs::read(src.join("beside.txt")).unwrap(), b"not moved");
    assert!(
        fs::symlink_metadata(dst.join("link.txt")).is_err(),
        "no transfer from Windows carries a link, at the root or below it\n{what}"
    );
}

/// cr-uv2-1, on this machine as from a daemon: a source typed as a
/// directory (`link/`) that is a link to one is refused before anything
/// is copied. To the transfer it is the directory, and to the removal a
/// link that is never gone through — everything would be copied and
/// nothing removed.
#[test]
fn a_local_move_through_a_link_typed_as_a_directory_is_refused_before_copying() {
    let tmp = tempdir().expect("tempdir");
    let real = tmp.path().join("real");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("inner.txt"), b"inner").unwrap();
    let link = tmp.path().join("link");
    if !symlink("real", &link, true) {
        return;
    }
    let dst = tmp.path().join("dst");
    let typed = format!("{}/", link.display());
    let output = run_move(&[], &typed, &format!("{}/", dst.display()));
    let what = said(&output);
    assert_ne!(output.status.code(), Some(0), "{what}");
    // TREE_FIDELITY D3 (`tf-5e`): one refusal's words, whatever the link
    // points to ("is a symbolic link to a directory" before).
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!(
            "source '{typed}' is a symbolic link typed with a '/' after it"
        )),
        "{what}"
    );
    assert!(
        !dst.join("inner.txt").exists(),
        "nothing was copied\n{what}"
    );
    assert!(
        real.join("inner.txt").exists()
            && fs::symlink_metadata(&link).is_ok_and(|entry| entry.file_type().is_symlink()),
        "the source stays whole\n{what}"
    );
}

/// cr-r46-6: what a move cannot remove is refused before anything is
/// copied. The reviewer's `move -y ./alias ./dst/` — the source a link to
/// a directory, no `/` after it — copied what the link points to and then
/// refused to remove the link; a link to a file copied nothing and was
/// refused after the transfer. Now a source that is itself a link is
/// refused first, by every spelling this system's separators allow (with
/// `\` on Windows too), and so is `..`, which no removal takes by its
/// name: nothing is copied, and the source stands as it was.
///
/// Ungated: the link fixtures are made where this system lets them be.
#[test]
fn a_local_move_of_a_source_it_cannot_remove_is_refused_before_copying() {
    let tmp = tempdir().expect("tempdir");
    let real = tmp.path().join("real");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("inner.txt"), b"inner").unwrap();
    fs::write(tmp.path().join("file.txt"), b"a file").unwrap();
    let elsewhere = tempdir().expect("tempdir");
    let dst = elsewhere.path().join("dst");
    let to = format!("{}/", dst.display());
    let refused = |typed: &str, output: &Output, why: &str| {
        let what = format!("move {typed}\n{}", said(output));
        assert_ne!(output.status.code(), Some(0), "{what}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&format!("source '{typed}' {why}")),
            "{what}"
        );
        assert!(!dst.exists(), "nothing was copied\n{what}");
        assert_eq!(
            fs::read(real.join("inner.txt")).unwrap(),
            b"inner",
            "{what}"
        );
    };

    if symlink("real", &tmp.path().join("alias"), true) {
        let absolute = tmp.path().join("alias").display().to_string();
        let mut typed = vec![absolute.clone(), "./alias".to_string()];
        let mut as_a_directory = vec![
            format!("{absolute}/"),
            "./alias/".to_string(),
            "./alias/.".to_string(),
        ];
        if cfg!(windows) {
            typed.push(".\\alias".to_string());
            as_a_directory.extend([".\\alias\\".to_string(), ".\\alias\\.".to_string()]);
        }
        // TREE_FIDELITY D3 (`tf-5e`): typed as itself, the link is what a
        // move carries where a source carries links (Unix: the guards of
        // `links_operand.rs`); refused only where it carries none (Windows).
        if !cfg!(unix) {
            for typed in &typed {
                let output = run_move_in(tmp.path(), typed, &to);
                refused(
                    typed,
                    &output,
                    "is a symbolic link, which a move does not carry",
                );
            }
        }
        // Typed through it: one refusal, in these words, on every system
        // ("is a symbolic link to a directory" before).
        for typed in &as_a_directory {
            let output = run_move_in(tmp.path(), typed, &to);
            refused(
                typed,
                &output,
                "is a symbolic link typed with a '/' after it",
            );
        }
        assert!(fs::symlink_metadata(tmp.path().join("alias"))
            .is_ok_and(|entry| entry.file_type().is_symlink()));
    }
    if symlink("file.txt", &tmp.path().join("flink"), false) {
        // TREE_FIDELITY D3 (`tf-5e`): a link to a file typed through it is
        // refused in the same words as one to a directory (it was refused as
        // a link a move does not carry); typed as itself, as `alias` above.
        let output = run_move_in(tmp.path(), "./flink/", &to);
        refused(
            "./flink/",
            &output,
            "is a symbolic link typed with a '/' after it",
        );
        if !cfg!(unix) {
            let output = run_move_in(tmp.path(), "./flink", &to);
            refused(
                "./flink",
                &output,
                "is a symbolic link, which a move does not carry",
            );
        }
        assert_eq!(fs::read(tmp.path().join("file.txt")).unwrap(), b"a file");
    }

    // `..`: no removal takes it by its name.
    let below = tmp.path().join("below");
    fs::create_dir_all(&below).unwrap();
    let output = run_move_in(&below, "..", &to);
    refused("..", &output, "cannot be removed once it is copied");
    assert_eq!(fs::read(tmp.path().join("file.txt")).unwrap(), b"a file");
}

/// cr-r46-6: `.` moves what is in the current directory, and leaves the
/// directory itself. `move -y . ../dst/` copied the file and then refused
/// `.`, the file left at both ends.
#[test]
fn a_local_move_of_dot_moves_what_is_in_it_and_leaves_it() {
    let mut forms = vec![".", "./"];
    if cfg!(windows) {
        forms.push(".\\");
    }
    for typed in forms {
        let tmp = tempdir().expect("tempdir");
        let here = tmp.path().join("here");
        fs::create_dir_all(here.join("sub")).unwrap();
        fs::write(here.join("a.txt"), b"alpha").unwrap();
        fs::write(here.join("sub/b.txt"), b"bravo").unwrap();
        let output = run_move_in(&here, typed, "../dst/");
        let what = format!("move {typed}\n{}", said(&output));
        assert_eq!(output.status.code(), Some(0), "{what}");
        let dst = tmp.path().join("dst");
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"alpha", "{what}");
        assert_eq!(fs::read(dst.join("sub/b.txt")).unwrap(), b"bravo", "{what}");
        assert!(here.is_dir(), "the directory itself stays\n{what}");
        assert_eq!(
            fs::read_dir(&here).unwrap().count(),
            0,
            "and what was in it went\n{what}"
        );
    }
}

/// What is neither a file, a directory nor a link — a FIFO here — is not
/// carried, and stays, said in a daemon's words. Unix: `mkfifo`.
#[cfg(unix)]
#[test]
fn a_local_move_leaves_a_special_file_where_it_was() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"carried").unwrap();
    let pipe = src.join("pipe");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .is_ok_and(|status| status.success());
    if !made {
        eprintln!("no mkfifo here: nothing to leave");
        return;
    }
    let typed = format!("{}/", src.display());
    let output = run_move(&[], &typed, &format!("{}/", dst.display()));
    let what = said(&output);
    assert_eq!(output.status.code(), Some(1), "{what}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!(
            "cannot remove '{}': {}",
            entry_below(&typed, "pipe").display(),
            blit_core::moved::NOT_A_FILE_STAYS
        )),
        "{what}"
    );
    assert!(
        fs::symlink_metadata(&pipe).is_ok_and(|entry| {
            use std::os::unix::fs::FileTypeExt as _;
            entry.file_type().is_fifo()
        }),
        "the FIFO stays\n{what}"
    );
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"carried", "{what}");
    assert!(!src.join("a.txt").exists(), "{what}");
}

#[test]
fn local_move_preserves_unrelated_destination_entries() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();

    // Source has one file the move will transfer.
    fs::write(src.join("moved.txt"), b"moved-payload").unwrap();

    // Destination has a pre-existing unrelated file the user wants
    // kept. Pre-fix the move would delete this because the planner
    // saw it as "extra" relative to the source.
    fs::write(dst.join("keep_me.txt"), b"this must survive").unwrap();
    // Also a sibling subdirectory with a file inside, to prove
    // recursive deletion would have hit it too.
    fs::create_dir_all(dst.join("keep_dir")).unwrap();
    fs::write(dst.join("keep_dir/inner.txt"), b"inner survivor").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        output.status.success(),
        "move failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Source contents transferred and source removed.
    assert!(
        !src.join("moved.txt").exists(),
        "source file should be gone"
    );
    assert_eq!(
        fs::read(dst.join("moved.txt")).unwrap(),
        b"moved-payload",
        "moved file landed at destination"
    );

    // Pre-existing unrelated destination entries must survive — this
    // is the load-bearing assertion for R46-F1.
    assert!(
        dst.join("keep_me.txt").exists(),
        "unrelated destination file was deleted (R46-F1 mirror-on-move regression)"
    );
    assert_eq!(
        fs::read(dst.join("keep_me.txt")).unwrap(),
        b"this must survive"
    );
    assert!(
        dst.join("keep_dir/inner.txt").exists(),
        "unrelated destination subdirectory was deleted (R46-F1)"
    );
}

/// review otp-10b-2 F3 (regression pin for otp-11): a same-size
/// SAME-mtime destination file whose content differs must land the
/// source bytes before move deletes the source. Today the non-mirror
/// local path copies unconditionally, so this holds already; local
/// move now also maps its compare through the move rule explicitly
/// (IgnoreTimes / Checksum) so that when otp-11 puts local transfers
/// on the session — whose diff WOULD skip this cell under SizeMtime —
/// the move data-safety invariant survives the cutover. A skip here
/// plus the source-delete is the otp-10a F1 data loss.
#[test]
fn local_move_lands_source_bytes_over_same_size_same_mtime_destination() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();

    fs::write(src.join("clash.txt"), b"source-bytes").unwrap();
    // Same size, different content, IDENTICAL mtime.
    fs::write(dst.join("clash.txt"), b"dest---bytes").unwrap();
    let src_mtime = fs::metadata(src.join("clash.txt"))
        .unwrap()
        .modified()
        .unwrap();
    std::fs::set_times(
        dst.join("clash.txt"),
        std::fs::FileTimes::new().set_modified(src_mtime),
    )
    .unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        output.status.success(),
        "move failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        fs::read(dst.join("clash.txt")).unwrap(),
        b"source-bytes",
        "move must land the source bytes before the source is deleted"
    );
    assert!(
        !src.join("clash.txt").exists(),
        "source deleted only after its bytes landed"
    );
}

/// R47-F4 regression: `blit move SRC DST/` between two local paths
/// must refuse to delete the source if the scan was incomplete.
/// Pre-fix, the R46-F2 gate inside the orchestrator only fired
/// for `mirror=true`. Move passes `false`, so an unreadable
/// source subdirectory would be silently skipped during the copy,
/// then `fs::remove_dir_all(src)` would delete the source —
/// including the contents we couldn't read. Net effect: data
/// loss on files that never made it to dest.
///
/// unix-only because the test relies on `chmod 000` to make the
/// subdirectory unreadable to the scanner.
#[cfg(unix)]
#[test]
fn local_move_refuses_when_source_scan_incomplete() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();

    // Source has a readable file and an unreadable subdirectory.
    fs::write(src.join("readable.txt"), b"keep").unwrap();
    let blocked = src.join("blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("inner.txt"), b"unscannable").unwrap();

    // Make src/blocked unreadable so the walkdir can't enter it.
    let mut perms = fs::metadata(&blocked).unwrap().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&blocked, perms).unwrap();
    struct PermGuard(std::path::PathBuf);
    impl Drop for PermGuard {
        fn drop(&mut self) {
            if let Ok(meta) = std::fs::metadata(&self.0) {
                let mut p = meta.permissions();
                p.set_mode(0o755);
                let _ = std::fs::set_permissions(&self.0, p);
            }
        }
    }
    let _guard = PermGuard(blocked.clone());

    // unreadable-dir-exit-0: the directory is a failure of the run now,
    // and a failure is retried after `--retry-wait`; this test is about
    // the refusal, not the wait.
    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .args(["--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        !output.status.success(),
        "move with unreadable source must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    // cr-r50-6: refused by what did not land, each named with why — the
    // one gate every route reads, once its retries are done. It was a gate
    // of its own, "scan was incomplete", whatever the entry was.
    assert!(
        stderr.contains("refusing to remove source")
            && stderr.contains("blocked: source: cannot read this directory"),
        "expected the refusal to name what could not be read, and why, got stderr: {}",
        stderr
    );
    assert!(!stderr.contains("scan was incomplete"), "{stderr}");

    // The unreadable subdir's contents must still be on disk —
    // either as the unreadable file inside src/blocked (if perms
    // permit verifying), or at minimum the src tree itself must
    // not have been removed.
    assert!(
        src.exists(),
        "src must not have been removed when scan was incomplete"
    );
    assert!(
        src.join("blocked").exists(),
        "src/blocked must still exist when move refused"
    );
}

/// R49-F1 regression: `blit move --exclude '*.log'` must refuse,
/// because the source-delete step would silently remove
/// secret.log even though it wasn't transferred. Reviewer
/// reproduced: pre-fix exited 0, kept secret.log on src deleted,
/// kept secret.log on dst absent — real data loss.
#[test]
fn local_move_rejects_filter_args() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("keep.txt"), b"keep").unwrap();
    fs::write(src.join("secret.log"), b"sensitive - do not lose").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg("--exclude")
        .arg("*.log")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        !output.status.success(),
        "move with --exclude must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("move does not support filters"),
        "expected R49-F1 filter rejection, got stderr: {}",
        stderr
    );

    // Source intact, including the file that would have been
    // filtered out.
    assert!(
        src.join("secret.log").exists(),
        "secret.log must survive — move rejected before any transfer"
    );
    assert!(src.join("keep.txt").exists());
}

/// R49-F3 regression: `blit move --json` must NOT emit a
/// successful-looking JSON document on stdout when the source-
/// delete refusal will follow. Pre-fix run_local_transfer printed
/// the summary inline before returning to run_move, so a partial
/// scan caused exit 1 while stdout contained an `"operation":
/// "copy"` success document.
///
/// move-leftover-no-report: and it prints one document, which says what
/// did not land and that the source was left, kept whole because a
/// delivery failed — no document at all said nothing of what it moved.
/// (It was `local_move_json_no_premature_success_output_on_refusal`, and
/// asserted that standard output held no document.)
#[cfg(unix)]
#[test]
fn local_move_json_on_refusal_is_one_document_that_says_the_source_stayed() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();

    fs::write(src.join("readable.txt"), b"keep").unwrap();
    let blocked = src.join("blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("inner.txt"), b"unscannable").unwrap();
    let mut perms = fs::metadata(&blocked).unwrap().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&blocked, perms).unwrap();
    struct PermGuard(std::path::PathBuf);
    impl Drop for PermGuard {
        fn drop(&mut self) {
            if let Ok(meta) = std::fs::metadata(&self.0) {
                let mut p = meta.permissions();
                p.set_mode(0o755);
                let _ = std::fs::set_permissions(&self.0, p);
            }
        }
    }
    let _g = PermGuard(blocked.clone());

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg("--json")
        .args(["--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        !output.status.success(),
        "move with --json + unreadable src must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let document: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("one document ({error}); stdout:\n{stdout}"));
    assert_eq!(document["files_failed"], 1, "{document}");
    assert_eq!(
        document["failures"][0]["relative_path"], "blocked",
        "{document}"
    );
    assert_eq!(
        document["left_at_source"][0]["kind"], "deliveries_failed",
        "the source stayed, and the document says so: {document}"
    );
    assert!(src.join("readable.txt").exists(), "the source stayed whole");
}

/// R51-F1 regression: `blit move --ignore-existing` must refuse.
/// The planner drops any source file whose destination already
/// exists, then run_move deletes the whole source tree — net
/// effect, source files that happen to look pre-existing on the
/// destination get silently deleted from the source.
#[test]
fn local_move_rejects_ignore_existing() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("file.txt"), b"new content").unwrap();
    fs::write(dst.join("file.txt"), b"stale dst content").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg("--ignore-existing")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        !output.status.success(),
        "move with --ignore-existing must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("move does not support --ignore-existing"),
        "expected R51-F1 ignore-existing rejection, got stderr: {}",
        stderr
    );
    assert!(
        src.join("file.txt").exists(),
        "src/file.txt must survive — move rejected before any work"
    );
}

/// R52-F1 regression: `blit move --null` must refuse. --null
/// routes the transfer into a sink that writes nothing, and
/// move would then delete the source — net effect, source
/// erased with no destination contents. Reviewer-flagged
/// command: `blit move --null --yes src/ dst/`.
#[test]
fn local_move_rejects_null_sink() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("file.txt"), b"would have been erased").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--null")
        .arg("--yes")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        !output.status.success(),
        "move --null must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("move does not support --null"),
        "expected R52-F1 --null rejection, got stderr: {}",
        stderr
    );
    // Source must be intact — the rejection fires before any work.
    assert!(
        src.join("file.txt").exists(),
        "src/file.txt must survive — move rejected before any work"
    );
}

/// `blit [--config-dir CONFIG] move ARGS` in `dir`, answering `y` to any
/// question on its standard input.
fn move_answering_yes(dir: &Path, config: Option<&Path>, args: &[&str]) -> Output {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut cmd = match config {
        Some(config) => {
            let mut cmd = std::process::Command::new(common::cli_bin());
            cmd.arg("--config-dir").arg(config);
            cmd
        }
        None => cli_command(),
    };
    cmd.current_dir(dir).arg("move").args(args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn blit");
    let mut stdin = child.stdin.take().expect("stdin");
    let _ = stdin.write_all(b"y\n");
    drop(stdin);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().expect("wait").is_some() {
            return child.wait_with_output().expect("output");
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("blit move did not end");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// move-refusal-late: a source in a directory this user may not write can
/// never be removed, and a move of it is refused before it asks anything
/// or copies anything — on this machine and to a daemon. It asked, copied
/// the file, removed `src/a.txt`, and then refused to remove `src` itself:
/// `cannot remove './ro/src': Permission denied; 1 entries were removed`,
/// exit 1.
///
/// Linux only: the question is asked of the system there alone, and a
/// privileged run writes the directory anyway — the test skips itself
/// then, saying so.
#[cfg(target_os = "linux")]
#[test]
fn a_move_from_a_directory_it_may_not_write_is_refused_before_the_question() {
    use std::os::unix::fs::PermissionsExt as _;
    let ctx = common::TestContext::new();
    let tmp = tempdir().expect("tempdir");
    let ro = tmp.path().join("ro");
    fs::create_dir_all(ro.join("src/sub")).unwrap();
    fs::write(ro.join("src/a.txt"), b"a").unwrap();
    fs::write(ro.join("src/sub/b.txt"), b"b").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    struct Writable(std::path::PathBuf);
    impl Drop for Writable {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let _writable = Writable(ro.clone());
    if fs::write(ro.join("probe"), b"").is_ok() {
        eprintln!("skipping: running privileged, mode 555 does not stop a removal");
        return;
    }
    let remote = format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port);
    for (route, destination, landed) in [
        ("local", "./dst/".to_string(), tmp.path().join("dst")),
        ("push", remote, ctx.module_dir.join("pushed")),
    ] {
        for source in ["./ro/src", "./ro/src/"] {
            let output = move_answering_yes(tmp.path(), None, &[source, &destination]);
            let what = format!("{route}, move {source}\n{}", said(&output));
            assert_eq!(output.status.code(), Some(1), "{what}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!(
                    "source '{source}' cannot be removed once it is copied: it is in './ro', \
                     which you may not write"
                )),
                "{what}"
            );
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("Continue?"),
                "refused before the question\n{what}"
            );
            assert!(!landed.exists(), "nothing was copied\n{what}");
            for kept in ["src/a.txt", "src/sub/b.txt"] {
                assert!(ro.join(kept).exists(), "{kept} stays\n{what}");
            }
        }
    }
}

/// move-refusal-late: a source a move refuses for what it is — a link —
/// is refused before a job is saved, before a run is recorded and before
/// the question: `move -y --save NAME LINK DST` printed `saved job NAME`
/// and then refused, and the job it saved could never run. TREE_FIDELITY D3
/// (`tf-5e`): the link typed through it (`./alias/`) — typed as itself, it
/// is the link a move carries (it was `./alias` here, in the words for a
/// link a move did not carry).
#[test]
fn a_move_of_a_source_it_cannot_remove_saves_no_job_and_asks_nothing() {
    let tmp = tempdir().expect("tempdir");
    let config = tmp.path().join("config");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(tmp.path().join("real")).unwrap();
    fs::write(tmp.path().join("real/inner.txt"), b"inner").unwrap();
    if !symlink("real", &tmp.path().join("alias"), true) {
        return;
    }
    let listing = || {
        let mut cmd = std::process::Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&config);
        cmd.args(["jobs", "list", "--json"]);
        let listed = run_with_timeout(cmd, Duration::from_secs(60));
        assert!(listed.status.success(), "{}", said(&listed));
        serde_json::from_slice::<serde_json::Value>(&listed.stdout).unwrap()
    };
    let rows = |listing: &serde_json::Value, key: &str| {
        listing[key].as_array().map(Vec::len).unwrap_or_default()
    };
    let before = listing();
    for args in [
        &["-y", "--save", "f21job", "./alias/", "./dst/"][..],
        &["--save", "f21job", "./alias/", "./dst/"],
    ] {
        let output = move_answering_yes(tmp.path(), Some(&config), args);
        let what = format!("move {args:?}\n{}", said(&output));
        assert_ne!(output.status.code(), Some(0), "{what}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("source './alias/' is a symbolic link typed with a '/' after it"),
            "{what}"
        );
        assert!(!stderr.contains("saved job"), "no job is saved\n{what}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("Continue?"),
            "refused before the question\n{what}"
        );
        assert!(
            !tmp.path().join("dst").exists(),
            "nothing was copied\n{what}"
        );
    }
    let after = listing();
    assert_eq!(rows(&after, "saved"), 0, "no job saved: {after}");
    assert_eq!(
        rows(&after, "jobs"),
        rows(&before, "jobs"),
        "no run recorded: {after}"
    );
}
