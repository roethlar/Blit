use std::fs;
use std::process::Command;
use std::time::Duration;

mod common;
use common::{entry_below, finding_tree, run_with_timeout, symlink, TestContext};

#[test]
fn test_remote_move_local_to_remote() {
    let ctx = TestContext::new();
    let src_dir = ctx.workspace.join("src");
    fs::create_dir_all(&src_dir).expect("src dir");
    let src_file = src_dir.join("move_me.txt");
    fs::write(&src_file, "move content").expect("write file");

    // Source has trailing slash -> rsync "merge contents" semantics:
    // files under src/ land directly in the module root.
    let src_arg = format!("{}/", src_dir.display());
    let dest_remote = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("move")
        .arg("--yes")
        .arg(&src_arg)
        .arg(&dest_remote);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit move failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify destination file exists at module root (merged).
    let dest_file = ctx.module_dir.join("move_me.txt");
    assert!(dest_file.exists(), "remote file missing");
    let bytes = fs::read(&dest_file).expect("read remote file");
    assert_eq!(bytes, b"move content");

    // Verify source is deleted after the move.
    assert!(!src_file.exists(), "source file should have been deleted");
    assert!(
        !src_dir.exists(),
        "source directory should have been deleted"
    );
}

/// review otp-10a F1: `blit move` to a remote destination must land the
/// source bytes even when the destination already holds a SAME-SIZE,
/// NEWER file — the copy-shaped SizeMtime compare would skip that cell,
/// and move's source-delete would then destroy the only copy of the
/// source content. The move verb pushes with IgnoreTimes (transfer
/// unconditionally), so the destination ends with the source bytes and
/// deleting the source is safe.
#[test]
fn move_lands_source_bytes_over_same_size_newer_destination() {
    let ctx = TestContext::new();
    let src_dir = ctx.workspace.join("src");
    fs::create_dir_all(&src_dir).expect("src dir");
    let src_file = src_dir.join("clash.txt");
    fs::write(&src_file, "source-bytes").expect("write source");

    // Same size, different content, newer mtime at the destination.
    let dest_file = ctx.module_dir.join("clash.txt");
    fs::write(&dest_file, "dest---bytes").expect("seed dest");
    let newer = blit_core::wire_metadata::system_time_of(
        blit_core::wire_metadata::unix_seconds(
            fs::metadata(&src_file)
                .expect("src meta")
                .modified()
                .unwrap(),
        ) + 60,
    );
    std::fs::set_times(&dest_file, std::fs::FileTimes::new().set_modified(newer))
        .expect("bump dest mtime");

    let src_arg = format!("{}/", src_dir.display());
    let dest_remote = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("move")
        .arg("--yes")
        .arg(&src_arg)
        .arg(&dest_remote);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit move failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        fs::read(&dest_file).expect("read dest"),
        b"source-bytes",
        "move must overwrite the same-size-newer destination with the source bytes"
    );
    assert!(
        !src_file.exists(),
        "source deleted only after its bytes landed"
    );
}

/// otp-10b-2 (review otp-10a F1 mirrored on pull): a remote→local move
/// through the actual binary must land the REMOTE source's bytes over
/// a same-size-newer LOCAL destination before deleting the remote
/// source — the pull twin of the push-move pin above. Pre-cutover the
/// old pull's SizeMtime compare would skip the file and the
/// source-delete would destroy the only copy of its content.
#[test]
fn pull_move_lands_source_bytes_over_same_size_newer_destination() {
    let ctx = TestContext::new();

    let remote_file = ctx.module_dir.join("clash.txt");
    fs::write(&remote_file, "source-bytes").expect("write remote source");

    // Same size, different content, newer mtime at the LOCAL destination.
    let dest_dir = ctx.workspace.join("dest");
    fs::create_dir_all(&dest_dir).expect("dest dir");
    let dest_file = dest_dir.join("clash.txt");
    fs::write(&dest_file, "dest---bytes").expect("seed dest");
    let newer = blit_core::wire_metadata::system_time_of(
        blit_core::wire_metadata::unix_seconds(
            fs::metadata(&remote_file)
                .expect("remote meta")
                .modified()
                .unwrap(),
        ) + 60,
    );
    std::fs::set_times(&dest_file, std::fs::FileTimes::new().set_modified(newer))
        .expect("bump dest mtime");

    // A single-file remote source (a module-root move cannot delete
    // the module root itself); the rsync rule drops it into dest_dir.
    let src_remote = format!("127.0.0.1:{}:/test/clash.txt", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("move")
        .arg("--yes")
        .arg(&src_remote)
        .arg(&dest_dir);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit move failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        fs::read(&dest_file).expect("read dest"),
        b"source-bytes",
        "pull-move must overwrite the same-size-newer destination with the remote bytes"
    );
    assert!(
        !remote_file.exists(),
        "remote source deleted only after its bytes landed"
    );
}

#[test]
fn test_remote_move_remote_to_local() {
    let ctx = TestContext::new();
    let dest_dir = ctx.workspace.join("dest");
    // Pre-create dest as a directory so the rsync resolver treats it as
    // a container (places `remote_move.txt` inside it) rather than an
    // exact rename target.
    fs::create_dir_all(&dest_dir).expect("create dest dir");

    // Setup remote file
    let remote_file = ctx.module_dir.join("remote_move.txt");
    fs::write(&remote_file, "remote move content").expect("write file");

    let src_remote = format!("127.0.0.1:{}:/test/remote_move.txt", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("move")
        .arg("--yes")
        .arg(&src_remote)
        .arg(&dest_dir);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(output.status.success(), "blit move failed");

    // Verify local file exists
    let dest_file = dest_dir.join("remote_move.txt");
    assert!(dest_file.exists(), "local file missing");
    let bytes = fs::read(&dest_file).expect("read local file");
    assert_eq!(bytes, b"remote move content");

    // Verify remote file is deleted
    assert!(
        !remote_file.exists(),
        "remote file should have been deleted"
    );
}

// audit-6e: the single-file move tests above cover both remote directions,
// but a move of a multi-file *directory tree* exercises the recursive
// copy-then-delete-source path — the real partial-deletion data-loss
// surface. These assert every file lands at the destination AND the entire
// source side is removed (source deleted only after the verified copy).

// The former Windows ignore is deliberately gone. Retained CI stderr showed
// the old push protocol stalled on the native `nested\c.txt` need-list echo,
// before source deletion. Commit 48c5a11 canonicalized that echo; the unified
// session now preserves the source's POSIX wire path directly. Keep this exact
// nested push-move active on every supported OS so that Windows guards the
// original end-to-end failure rather than only lower-level nested pushes.
#[test]
fn test_remote_move_local_to_remote_directory_tree() {
    let ctx = TestContext::new();
    let src_dir = ctx.workspace.join("tree_src");
    fs::create_dir_all(src_dir.join("nested")).expect("src dirs");
    fs::write(src_dir.join("a.txt"), "alpha").expect("write a");
    fs::write(src_dir.join("b.txt"), "bravo").expect("write b");
    fs::write(src_dir.join("nested/c.txt"), "charlie").expect("write c");

    // Trailing slash -> merge contents into the module root.
    let src_arg = format!("{}/", src_dir.display());
    let dest_remote = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("move")
        .arg("--yes")
        .arg(&src_arg)
        .arg(&dest_remote);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit move (push dir) failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Every file landed at the module root (merged), nested tree preserved.
    assert_eq!(fs::read(ctx.module_dir.join("a.txt")).expect("a"), b"alpha");
    assert_eq!(fs::read(ctx.module_dir.join("b.txt")).expect("b"), b"bravo");
    assert_eq!(
        fs::read(ctx.module_dir.join("nested/c.txt")).expect("c"),
        b"charlie"
    );

    // Entire source tree removed only after the verified copy.
    assert!(!src_dir.join("a.txt").exists(), "src a.txt not deleted");
    assert!(
        !src_dir.join("nested/c.txt").exists(),
        "src nested/c.txt not deleted"
    );
    assert!(!src_dir.exists(), "source tree should be fully removed");
}

#[test]
fn test_remote_move_remote_to_local_directory_tree() {
    let ctx = TestContext::new();
    // Remote subdir with a nested tree.
    let remote_sub = ctx.module_dir.join("tree");
    fs::create_dir_all(remote_sub.join("inner")).expect("remote dirs");
    fs::write(remote_sub.join("x.txt"), "x-data").expect("write x");
    fs::write(remote_sub.join("inner/y.txt"), "y-data").expect("write y");

    let dest_dir = ctx.workspace.join("pulled");
    fs::create_dir_all(&dest_dir).expect("dest dir");

    // Trailing slash -> merge contents into dest_dir.
    let src_remote = format!("127.0.0.1:{}:/test/tree/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("move")
        .arg("--yes")
        .arg(&src_remote)
        .arg(&dest_dir);

    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "blit move (pull dir) failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Files arrived locally, nested tree preserved.
    assert_eq!(fs::read(dest_dir.join("x.txt")).expect("x"), b"x-data");
    assert_eq!(
        fs::read(dest_dir.join("inner/y.txt")).expect("y"),
        b"y-data"
    );

    // Remote source files removed after the verified copy.
    assert!(
        !remote_sub.join("x.txt").exists(),
        "remote source x.txt should be deleted"
    );
    assert!(
        !remote_sub.join("inner/y.txt").exists(),
        "remote source inner/y.txt should be deleted"
    );
    // Symmetric to the push direction: the recursive move must remove the
    // source directory tree, not just unlink the files.
    assert!(
        !remote_sub.join("inner").exists(),
        "remote source nested dir inner/ should be removed"
    );
    assert!(
        !remote_sub.exists(),
        "remote source tree/ should be fully removed after the move"
    );
}

/// `blit <args>` against the context's daemon: its exit status and
/// everything it said.
fn blit(ctx: &TestContext, args: &[&str]) -> (Option<i32>, String) {
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir").arg(&ctx.config_dir).args(args);
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    (
        output.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

/// cr-uv2-1: a source typed as a directory is one, or nothing is copied.
/// `single.txt/` was tidied to `single.txt` before it reached the daemon
/// and the file was copied — where `cp`, `mv` and `rsync` say `Not a
/// directory` — and a move then asked for the removal of `single.txt/`,
/// which under `-f` is no failure: exit 0, both files in place. The
/// daemon is now told what was typed and refuses before anything is
/// copied, for a copy, a move, and a move between two daemons.
#[test]
fn a_file_typed_as_a_directory_is_neither_copied_nor_moved() {
    let ctx = TestContext::builder().delegation(true).build();
    let source = ctx.module_dir.join("single.txt");
    fs::write(&source, "one file").expect("source");
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    let local = ctx.workspace.join("landed.txt");
    let there = ctx.module_dir.join("landed.txt");
    for typed in ["single.txt/", "single.txt/.", "single.txt//"] {
        for (verb, to, lands) in [
            ("copy", local.display().to_string(), &local),
            ("move", local.display().to_string(), &local),
            ("move", format!("{host}/landed.txt"), &there),
        ] {
            let (code, said) = blit(&ctx, &[verb, "-y", &format!("{host}/{typed}"), &to]);
            let what = format!("{verb} {typed} -> {to}\nexit {code:?}\n{said}");
            assert_ne!(code, Some(0), "refused\n{what}");
            assert!(
                said.contains("source 'single.txt/': Not a directory"),
                "in the system's words\n{what}"
            );
            assert!(!lands.exists(), "nothing was copied\n{what}");
            assert_eq!(
                fs::read_to_string(&source).expect("the source stays"),
                "one file",
                "{what}"
            );
        }
    }
    // Typed as what it is, it is copied.
    let (code, said) = blit(
        &ctx,
        &[
            "copy",
            "-y",
            &format!("{host}/single.txt"),
            &local.display().to_string(),
        ],
    );
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(fs::read_to_string(&local).expect("copied"), "one file");
}

/// cr-uv2-1: a move removes the path its session read. The two were read
/// off the endpoint separately: `dir/.` was copied as the directory's
/// contents, and the removal was asked for `dir/.`, which `rm` refuses —
/// everything copied, nothing removed. Both now go by one path.
#[test]
fn a_move_removes_the_path_its_session_read() {
    let ctx = TestContext::builder().delegation(true).build();
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    for (case, typed) in ["dir/", "dir/.", "dir//", "dir"].into_iter().enumerate() {
        let source = ctx.module_dir.join("dir");
        fs::create_dir_all(source.join("sub")).expect("source");
        fs::write(source.join("inner.txt"), "inner").expect("file");
        fs::write(source.join("sub/deep.txt"), "deep").expect("file");
        let to = ctx.workspace.join(format!("to-{case}"));
        let (code, said) = blit(
            &ctx,
            &[
                "move",
                "-y",
                &format!("{host}/{typed}"),
                &format!("{}/", to.display()),
            ],
        );
        let what = format!("move {typed}\nexit {code:?}\n{said}");
        assert_eq!(code, Some(0), "{what}");
        // With a separator after it the contents land; without, the
        // directory does.
        let landed = if typed == "dir" {
            to.join("dir")
        } else {
            to.clone()
        };
        assert_eq!(
            fs::read_to_string(landed.join("sub/deep.txt")).expect("copied"),
            "deep",
            "{what}"
        );
        assert!(!source.exists(), "the source is gone\n{what}");
    }
}

/// cr-uv2-1: `link/` on a link to a directory is that directory to the
/// transfer, and to the removal it is a link that is never gone through.
/// A move of it copied everything, removed nothing and exited 0. `mv`
/// refuses the operand; so does a move, before anything is copied. A copy
/// removes nothing, and goes through the link as it did.
#[cfg(unix)]
#[test]
fn a_move_through_a_link_typed_as_a_directory_is_refused_before_copying() {
    let ctx = TestContext::builder().delegation(true).build();
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    let real = ctx.module_dir.join("real");
    fs::create_dir_all(&real).expect("directory");
    fs::write(real.join("inner.txt"), "inner").expect("file");
    std::os::unix::fs::symlink("real", ctx.module_dir.join("link")).expect("link");

    let local = ctx.workspace.join("moved");
    let there = ctx.module_dir.join("landing");
    fs::write(ctx.module_dir.join("file.txt"), "a file").expect("file");
    std::os::unix::fs::symlink("file.txt", ctx.module_dir.join("flink")).expect("link");
    // cr-r46-6: and the link typed without the `/` — to a directory, and
    // to a file — was refused first too, while no transfer carried a link.
    // TREE_FIDELITY D3 (`tf-5e`): typed so, it is the link a move carries
    // and removes (`links_operand.rs`); typed through it — to a directory
    // and to a file alike — it is refused, in one refusal's words ("is a
    // symbolic link to a directory" for `link/`, "Not a directory" for
    // `flink/`, before).
    for (typed, why) in [
        ("link/", "is a symbolic link typed with a '/' after it"),
        ("flink/", "is a symbolic link typed with a '/' after it"),
    ] {
        for (to, lands) in [
            (format!("{}/", local.display()), &local),
            (format!("{host}/landing/"), &there),
        ] {
            let (code, said) = blit(&ctx, &["move", "-y", &format!("{host}/{typed}"), &to]);
            let what = format!("move {typed} -> {to}\nexit {code:?}\n{said}");
            assert_ne!(code, Some(0), "refused\n{what}");
            assert!(
                said.contains(&format!("source '{typed}' {why}")),
                "and says why\n{what}"
            );
            assert!(
                fs::read_dir(lands).map_or(true, |mut entries| entries.next().is_none()),
                "nothing was copied\n{what}"
            );
            assert!(
                real.join("inner.txt").exists()
                    && ctx.module_dir.join("link").is_symlink()
                    && ctx.module_dir.join("flink").is_symlink(),
                "the source stays whole\n{what}"
            );
        }
    }
    fs::remove_file(ctx.module_dir.join("flink")).expect("for what follows");
    fs::remove_file(ctx.module_dir.join("file.txt")).expect("for what follows");

    let copied = ctx.workspace.join("copied");
    let (code, said) = blit(
        &ctx,
        &[
            "copy",
            "-y",
            &format!("{host}/link/"),
            &format!("{}/", copied.display()),
        ],
    );
    assert_eq!(code, Some(0), "a copy goes through the link\n{said}");
    assert_eq!(
        fs::read_to_string(copied.join("inner.txt")).expect("copied"),
        "inner"
    );

    // The directory itself, typed as one, is moved whole.
    let (code, said) = blit(
        &ctx,
        &[
            "move",
            "-y",
            &format!("{host}/real/"),
            &format!("{}/", local.display()),
        ],
    );
    assert_eq!(code, Some(0), "{said}");
    assert!(local.join("inner.txt").exists() && !real.exists(), "{said}");
}

/// cr-uv3-1: the removal that ends a move takes what the move SENT. It was
/// a recursive removal of whatever stood at the source: `move incoming/.`,
/// holding a file and a link to it, exited 0 with the tree gone and the
/// file alone at the destination — the link, which no transfer carries,
/// removed with it. The daemon keeps an account of what each session sent
/// and removes that: the files, and the directories they leave empty. The
/// link stayed where it was, the command said so, and it did not end well.
/// TREE_FIDELITY D11 (slice 5): the move carries the link, and the account
/// holds it with its target: it goes, as itself, and the move ends well.
/// To this machine and between two daemons.
///
/// cr-r46-1 left an empty directory, `sub/empty`, which nothing was
/// carried into, with `sub` above it, named: it went once nothing was in
/// it, at neither end. TREE_FIDELITY D11 (slice 3): the move carries it, and
/// it is at the destination and gone from the source. A source of files
/// alone goes whole.
#[cfg(unix)]
#[test]
fn a_move_removes_what_it_sent_and_leaves_what_it_did_not() {
    let ctx = TestContext::builder().delegation(true).build();
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    let local = ctx.workspace.join("moved");
    let there = ctx.module_dir.join("landing");
    for (typed, to, lands) in [
        ("incoming/.", format!("{}/", local.display()), &local),
        ("incoming/", format!("{host}/landing/"), &there),
    ] {
        let incoming = ctx.module_dir.join("incoming");
        fs::create_dir_all(incoming.join("sub/empty")).expect("tree");
        fs::write(incoming.join("file.txt"), "carried").expect("file");
        fs::write(incoming.join("sub/inner.txt"), "carried too").expect("file");
        std::os::unix::fs::symlink("file.txt", incoming.join("link")).expect("link");

        let (code, said) = blit(&ctx, &["move", "-y", &format!("{host}/{typed}"), &to]);
        let what = format!("move {typed} -> {to}\nexit {code:?}\n{said}");
        // TREE_FIDELITY D0, D12 (slice 5): a macOS destination makes no link
        // yet — the link's delivery fails — and nothing is removed while any
        // delivery has failed.
        if cfg!(target_os = "macos") {
            assert_ne!(code, Some(0), "{what}");
            assert!(
                incoming.join("file.txt").exists(),
                "nothing removed\n{what}"
            );
            assert!(incoming.join("link").is_symlink(), "{what}");
            fs::remove_dir_all(&incoming).expect("for the next");
            let _ = fs::remove_dir_all(lands);
            continue;
        }
        // TREE_FIDELITY D11 (slice 5): the move carries the link, and its
        // account holds it with its target — it goes with the rest, as
        // itself, and the move is complete.
        assert_eq!(code, Some(0), "the move is complete\n{what}");
        assert!(!said.contains(LINK_STAYS), "{what}");
        // What was sent is at the destination, and gone from the source
        // with the directories it left empty.
        assert_eq!(
            fs::read_to_string(lands.join("file.txt")).expect("moved"),
            "carried",
            "{what}"
        );
        assert_eq!(
            fs::read_to_string(lands.join("sub/inner.txt")).expect("moved"),
            "carried too",
            "{what}"
        );
        assert!(
            !incoming.join("file.txt").exists() && !incoming.join("sub/inner.txt").exists(),
            "what was sent is gone\n{what}"
        );
        assert!(
            fs::symlink_metadata(incoming.join("link")).is_err(),
            "the link it carried is gone from the source\n{what}"
        );
        assert_eq!(
            fs::read_link(lands.join("link")).expect("carried"),
            std::path::Path::new("file.txt"),
            "carried as a link\n{what}"
        );
        assert!(
            !incoming.join("sub").exists() && lands.join("sub/empty").is_dir(),
            "the empty directory it carried is at the destination, and gone\n{what}"
        );
        assert!(!said.contains(NOT_CARRIED), "{what}");
        let _ = fs::remove_dir_all(&incoming);
    }

    // With nothing in it that a move does not carry, the source goes whole.
    let incoming = ctx.module_dir.join("incoming");
    fs::create_dir_all(incoming.join("sub/deeper")).expect("tree");
    fs::write(incoming.join("sub/inner.txt"), "carried").expect("file");
    fs::write(incoming.join("sub/deeper/last.txt"), "carried").expect("file");
    let whole = ctx.workspace.join("whole");
    let (code, said) = blit(
        &ctx,
        &[
            "move",
            "-y",
            &format!("{host}/incoming/"),
            &format!("{}/", whole.display()),
        ],
    );
    assert_eq!(code, Some(0), "{said}");
    assert!(
        whole.join("sub/inner.txt").exists()
            && whole.join("sub/deeper/last.txt").exists()
            && !incoming.exists(),
        "{said}"
    );
}

/// cr-r46-6: a move of what can never be removed — the current directory
/// here, a module's root there — moves what is in it, and leaves it. On a
/// push, `move -y . HOST:/m/pushed/` copied what was in `.` and then
/// refused `.`; from a daemon, `move HOST:/m/` and `HOST:/m/.` copied the
/// module and then refused its root, to this machine and between two
/// daemons. Every file landed, each was then at both ends, exit 1.
///
/// And a source on this machine that is a link is refused before
/// anything is pushed.
#[test]
fn a_move_of_what_is_never_removed_moves_what_is_in_it() {
    let ctx = TestContext::new();
    let second = ctx.spawn_second_daemon(
        "second",
        &common::DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    let tree = |at: &std::path::Path| {
        fs::create_dir_all(at.join("sub")).expect("tree");
        fs::write(at.join("a.txt"), "alpha").expect("file");
        fs::write(at.join("sub/b.txt"), "bravo").expect("file");
    };
    let emptied = |at: &std::path::Path, what: &str| {
        assert!(at.is_dir(), "it stays\n{what}");
        assert_eq!(
            fs::read_dir(at).unwrap().count(),
            0,
            "and what was in it went\n{what}"
        );
    };
    let landed = |at: &std::path::Path, what: &str| {
        assert_eq!(
            fs::read_to_string(at.join("a.txt")).unwrap(),
            "alpha",
            "{what}"
        );
        assert_eq!(
            fs::read_to_string(at.join("sub/b.txt")).unwrap(),
            "bravo",
            "{what}"
        );
    };

    // A push of `.`.
    let here = ctx.workspace.join("here");
    tree(&here);
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.current_dir(&here)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(["move", "-y", ".", &format!("{host}/pushed/")]);
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    let what = format!(
        "push .\nexit {:?}\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "{what}");
    landed(&ctx.module_dir.join("pushed"), &what);
    emptied(&here, &what);
    fs::remove_dir_all(ctx.module_dir.join("pushed")).expect("for the next");

    // The module's root, to this machine and to another daemon.
    let local = ctx.workspace.join("pulled");
    for (typed, to, lands) in [
        (
            format!("{host}/"),
            format!("{}/", local.display()),
            local.clone(),
        ),
        (
            format!("{host}/."),
            format!("{}/", local.display()),
            local.clone(),
        ),
        (
            format!("{host}/"),
            format!("127.0.0.1:{}:/test/landing/", second.port),
            second.module_dir.join("landing"),
        ),
    ] {
        tree(&ctx.module_dir);
        let (code, said) = blit(&ctx, &["move", "-y", &typed, &to]);
        let what = format!("move {typed} -> {to}\nexit {code:?}\n{said}");
        assert_eq!(code, Some(0), "{what}");
        landed(&lands, &what);
        emptied(&ctx.module_dir, &what);
        fs::remove_dir_all(&lands).expect("for the next");
    }

    // A source on this machine that is a link typed through it: refused
    // before anything is pushed. TREE_FIDELITY D3 (`tf-5e`): it was the link
    // typed as itself, refused as a link a move did not carry; typed so, it
    // is now the link a move carries (`links_operand.rs`).
    let real = ctx.workspace.join("real");
    tree(&real);
    let alias = ctx.workspace.join("alias");
    if symlink("real", &alias, true) {
        let typed = format!("{}/", alias.display());
        let (code, said) = blit(&ctx, &["move", "-y", &typed, &format!("{host}/pushed/")]);
        let what = format!("push {typed}\nexit {code:?}\n{said}");
        assert_ne!(code, Some(0), "{what}");
        assert!(
            said.contains(&format!(
                "source '{typed}' is a symbolic link typed with a '/' after it"
            )),
            "{what}"
        );
        assert!(!ctx.module_dir.join("pushed").exists(), "{what}");
        landed(&real, &what);
    }
}

/// cr-r46-6: a module that is one file (cr-uv5-5) has nothing in it to
/// move, and its root is never removed: a move of it is refused before
/// anything is copied. It copied the file and then refused the module's
/// root — the file at both ends, exit 1.
#[cfg(unix)]
#[test]
fn a_move_of_a_module_that_is_one_file_is_refused_before_copying() {
    let ctx = TestContext::new();
    fs::write(ctx.workspace.join("module_one"), b"the whole module\n").unwrap();
    let one = ctx.spawn_second_daemon("one", &common::DaemonOptions::default());
    let local = ctx.workspace.join("pulled");
    let typed = format!("127.0.0.1:{}:/test/", one.port);
    let (code, said) = blit(
        &ctx,
        &["move", "-y", &typed, &format!("{}/", local.display())],
    );
    let what = format!("move {typed}\nexit {code:?}\n{said}");
    assert_ne!(code, Some(0), "{what}");
    assert!(said.contains("is a module that is one file"), "{what}");
    assert!(
        fs::read_dir(&local).map_or(true, |mut entries| entries.next().is_none()),
        "nothing was copied\n{what}"
    );
    assert_eq!(
        fs::read(ctx.workspace.join("module_one")).unwrap(),
        b"the whole module\n",
        "{what}"
    );
}

/// cr-r50-3: a move from a module that is read-only is refused when its
/// session opens, before anything is copied: a move removes its source,
/// and nothing may be removed from such a module. The reviewer's case, a
/// pull: the move copied the file over the one at the destination, and
/// then exited 1 when the daemon refused to remove the source. To this
/// machine and between two daemons. A copy from it is not refused.
#[test]
fn a_move_from_a_read_only_module_is_refused_before_copying() {
    let ctx = TestContext::builder().read_only(true).build();
    let second = ctx.spawn_second_daemon(
        "second",
        &common::DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    let src = ctx.module_dir.join("src");
    fs::create_dir_all(&src).expect("source");
    fs::write(src.join("f.txt"), "the source's").expect("file");
    let local = ctx.workspace.join("pulled");
    for (to, lands) in [
        (format!("{}/", local.display()), local.clone()),
        (
            format!("127.0.0.1:{}:/test/landing/", second.port),
            second.module_dir.join("landing"),
        ),
    ] {
        // What stands at the destination already, under the same name.
        fs::create_dir_all(&lands).expect("destination");
        fs::write(lands.join("f.txt"), "the destination's").expect("file");
        let (code, said) = blit(&ctx, &["move", "-y", &format!("{host}/src/"), &to]);
        let what = format!("move -> {to}\nexit {code:?}\n{said}");
        assert_eq!(code, Some(1), "refused\n{what}");
        assert!(
            said.contains(
                "module 'test' is read-only, and a move removes its source once it is copied: \
                 nothing was copied"
            ),
            "in words that say why\n{what}"
        );
        assert_eq!(
            fs::read_to_string(lands.join("f.txt")).expect("kept"),
            "the destination's",
            "nothing was copied\n{what}"
        );
        assert_eq!(
            fs::read_to_string(src.join("f.txt")).expect("kept"),
            "the source's",
            "{what}"
        );
    }
    let copied = ctx.workspace.join("copied");
    let (code, said) = blit(
        &ctx,
        &[
            "copy",
            &format!("{host}/src/"),
            &format!("{}/", copied.display()),
        ],
    );
    assert_eq!(code, Some(0), "a copy reads it\n{said}");
    assert_eq!(
        fs::read_to_string(copied.join("f.txt")).expect("copied"),
        "the source's"
    );
}

/// cr-r46-1, TREE_FIDELITY D11: what a move says of a directory it leaves
/// because it did not carry it (`blit_core::moved::NOT_CARRIED_DIRECTORY_STAYS`).
const NOT_CARRIED: &str = "it is a directory the move did not carry";

/// What a move says of a link it leaves (`blit_core::moved::A_LINK_STAYS`).
const LINK_STAYS: &str = blit_core::moved::A_LINK_STAYS;

/// cr-r46-1, on every route with a daemon in it: from a daemon to this
/// machine, between two daemons, and from this machine to a daemon. The
/// reviewer's tree — a file and an empty directory, `old/empty/` — with a
/// file three directories down and an empty sibling beside it. It went:
/// the file landed, `old/empty/` was at neither end, exit 0; cr-r46-1 left
/// each empty directory, named, exit 1. TREE_FIDELITY D11 (slice 3): every
/// directory is carried, the empty ones too — each is at the destination,
/// and gone from the source — and the move ends well.
#[test]
fn a_move_carries_and_removes_every_directory_on_every_route() {
    let ctx = TestContext::builder().delegation(true).build();
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    let tree = |at: &std::path::Path| {
        for dir in ["empty", "deep/a/b", "deep/a/side"] {
            fs::create_dir_all(at.join(dir)).expect("tree");
        }
        fs::write(at.join("f.txt"), "landed").expect("file");
        fs::write(at.join("deep/a/b/c.txt"), "deep").expect("file");
    };
    let pulled = ctx.workspace.join("pulled");
    let on_this_machine = ctx.workspace.join("old");
    for (route, source, from, to, lands) in [
        (
            "pull",
            ctx.module_dir.join("old"),
            format!("{host}/old"),
            format!("{}/", pulled.display()),
            pulled.join("old"),
        ),
        (
            "daemon to daemon",
            ctx.module_dir.join("old"),
            format!("{host}/old"),
            format!("{host}/between/"),
            ctx.module_dir.join("between/old"),
        ),
        (
            "push",
            on_this_machine.clone(),
            on_this_machine.display().to_string(),
            format!("{host}/pushed/"),
            ctx.module_dir.join("pushed/old"),
        ),
    ] {
        tree(&source);
        let (code, said) = blit(&ctx, &["move", "-y", &from, &to]);
        let what = format!("{route}: move {from} -> {to}\nexit {code:?}\n{said}");
        assert_eq!(
            fs::read_to_string(lands.join("f.txt")).unwrap(),
            "landed",
            "{what}"
        );
        assert_eq!(
            fs::read_to_string(lands.join("deep/a/b/c.txt")).unwrap(),
            "deep",
            "{what}"
        );
        assert_eq!(code, Some(0), "the move is complete\n{what}");
        for carried in ["empty", "deep/a/side"] {
            assert!(lands.join(carried).is_dir(), "{carried} is carried\n{what}");
        }
        assert!(!source.exists(), "the source went whole\n{what}");
        assert!(!said.contains(NOT_CARRIED), "{what}");
    }
}

/// move-leftover-no-report: a move that leaves something at its source —
/// here an empty directory beside a directory of one file — reports the
/// transfer it made as a copy does, and then what it left and why, on
/// every route: the summary on standard output and the entry named on
/// standard error; under `--json` the one document, with what was left in
/// `left_at_source`, by its path and a kind for why — the kind where this
/// machine removed (a local move, a push), the daemon's words alone where
/// a daemon did (a pull, daemon to daemon). The exit status is as it was
/// (1). It printed no summary, and under `--json` nothing on standard
/// output, though it had copied the file and removed it.
#[test]
fn a_move_that_leaves_an_entry_reports_what_it_moved_on_every_route() {
    let ctx = TestContext::builder().delegation(true).build();
    let host = format!("127.0.0.1:{}:/test", ctx.daemon_port);
    for json in [false, true] {
        let case = if json { "json" } else { "text" };
        let here = ctx.workspace.join(format!("here-{case}"));
        let routes = [
            (
                "local",
                here.join("local-src"),
                format!("{}/", here.join("local-src").display()),
                format!("{}/", here.join("local-dst").display()),
                here.join("local-dst"),
                true,
            ),
            (
                "push",
                here.join("push-src"),
                format!("{}/", here.join("push-src").display()),
                format!("{host}/{case}-pushed/"),
                ctx.module_dir.join(format!("{case}-pushed")),
                true,
            ),
            (
                "pull",
                ctx.module_dir.join(format!("{case}-pull-src")),
                format!("{host}/{case}-pull-src/"),
                format!("{}/", here.join("pulled").display()),
                here.join("pulled"),
                false,
            ),
            (
                "daemon to daemon",
                ctx.module_dir.join(format!("{case}-d2d-src")),
                format!("{host}/{case}-d2d-src/"),
                format!("{host}/{case}-between/"),
                ctx.module_dir.join(format!("{case}-between")),
                false,
            ),
        ];
        for (route, source, from, to, lands, kinds_known) in routes {
            // TREE_FIDELITY D11 (slice 3): an empty directory is carried now,
            // and goes. Slice 5: so is a link from a Unix source — what a
            // move leaves there is a FIFO, which no transfer carries; from a
            // Windows source, which carries no link yet, a link (where none
            // can be made, there is nothing to leave).
            fs::create_dir_all(source.join("full")).expect("tree");
            fs::write(source.join("full/f.txt"), "f").expect("file");
            #[cfg(unix)]
            let (left_name, left_words, left_kind) = {
                let name =
                    std::ffi::CString::new(source.join("pipe").as_os_str().as_encoded_bytes())
                        .unwrap();
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0, "mkfifo");
                ("pipe", blit_core::moved::NOT_A_FILE_STAYS, "not_a_file")
            };
            #[cfg(not(unix))]
            let (left_name, left_words, left_kind) = {
                if !symlink("full", &source.join("linkd"), true) {
                    continue;
                }
                ("linkd", LINK_STAYS, "link")
            };
            let mut args = vec!["move", "-y"];
            if json {
                args.push("--json");
            }
            args.extend([from.as_str(), to.as_str()]);
            let mut cmd = Command::new(&ctx.cli_bin);
            cmd.arg("--config-dir").arg(&ctx.config_dir).args(&args);
            let output = run_with_timeout(cmd, Duration::from_secs(60));
            let (stdout, stderr) = (
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            );
            let what = format!(
                "{route} ({case}): move {from} -> {to}\nexit {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status.code()
            );
            assert_eq!(output.status.code(), Some(1), "as it was\n{what}");
            assert_eq!(
                fs::read_to_string(lands.join("full/f.txt")).unwrap(),
                "f",
                "{what}"
            );
            assert!(
                !source.join("full").exists(),
                "what it carried went\n{what}"
            );
            assert!(
                fs::symlink_metadata(source.join(left_name)).is_ok(),
                "what no transfer carries stays\n{what}"
            );
            assert!(
                stderr.contains(&format!("{left_name}': {left_words}")),
                "what stayed is named, after the summary\n{what}"
            );
            if json {
                let document: serde_json::Value = serde_json::from_str(&stdout)
                    .unwrap_or_else(|error| panic!("one document ({error})\n{what}"));
                assert_eq!(document["files_transferred"], 1, "{what}");
                assert_eq!(document["files_failed"], 0, "{what}");
                let left = document["left_at_source"]
                    .as_array()
                    .unwrap_or_else(|| panic!("a list of what was left\n{what}"));
                assert_eq!(left.len(), 1, "{what}");
                assert!(
                    left[0]["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with(left_name)),
                    "{what}"
                );
                assert_eq!(left[0]["reason"], left_words, "{what}");
                let kind = if kinds_known {
                    serde_json::json!(left_kind)
                } else {
                    serde_json::Value::Null
                };
                assert_eq!(left[0]["kind"], kind, "{what}");
                assert_eq!(document["left_at_source_not_named"], 0, "{what}");
            } else {
                assert!(
                    stdout.contains("1 file(s)"),
                    "the summary of what it moved\n{what}"
                );
            }
        }
    }
}

/// local-move-loses-uncarried: a move FROM this machine to a daemon is
/// held to the rule a move from a daemon follows. Its source end is this
/// process, and it removed the source whole (`remove_dir_all`) once the
/// copy ended well: the finding's tree — one file; links to it, to a
/// directory, out of the tree and to nothing; an empty directory; a
/// directory holding only a link — went whole, every link with it, and
/// the move exited 0. It now removes what its sessions sent; every link
/// stays where it was, holding what it held, the command names each in
/// the same words, and it does not end well. cr-r46-1 left the empty
/// directory, which nothing was carried into, named; TREE_FIDELITY D11
/// (slice 3) carries it, and it goes. Slice 5: from a Unix source every link
/// is carried, and goes as itself while it holds the target that was sent —
/// the move ends well; a Windows source carries none yet, as before.
///
/// Ungated: where no link can be made (Windows without the privilege)
/// the tree is a file and directories alone.
#[test]
fn a_move_to_a_daemon_removes_what_it_sent_and_leaves_what_it_did_not() {
    let ctx = TestContext::new();
    let (src, links) = finding_tree(&ctx.workspace);
    let typed = format!("{}/", src.display());
    let to = format!("127.0.0.1:{}:/test/landing/", ctx.daemon_port);

    let (code, said) = blit(&ctx, &["move", "-y", &typed, &to]);
    let what = format!("move {typed} -> {to}\nexit {code:?}\n{said}");
    let lands = ctx.module_dir.join("landing");
    assert_eq!(
        fs::read_to_string(lands.join("a.txt")).expect("moved"),
        "hello",
        "{what}"
    );
    // TREE_FIDELITY D0, D12 (slice 5): a macOS destination makes no link yet
    // — each link's delivery fails — and nothing is removed while any
    // delivery has failed.
    if cfg!(target_os = "macos") && !links.is_empty() {
        assert_ne!(code, Some(0), "{what}");
        assert!(src.join("a.txt").exists(), "nothing removed\n{what}");
        return;
    }
    assert!(!src.join("a.txt").exists(), "what was sent is gone\n{what}");
    // TREE_FIDELITY D11 (slice 5): from a Unix source the move carries every
    // link, and removes each as itself while it holds the target that was
    // sent: the move is complete. A Windows source carries none yet.
    let carried = cfg!(unix) && !links.is_empty();
    assert_eq!(
        code,
        Some(if carried || links.is_empty() { 0 } else { 1 }),
        "the move is complete where its links are carried\n{what}"
    );
    // TREE_FIDELITY D11 (slice 3): the empty directory is carried, and
    // gone from the source with `sub`, which held nothing else.
    assert!(
        !src.join("sub").exists() && lands.join("sub/empty").is_dir(),
        "the empty directory it carried is at the destination, and gone\n{what}"
    );
    assert!(!said.contains(NOT_CARRIED), "{what}");
    for (name, target) in &links {
        if carried {
            assert!(
                fs::symlink_metadata(src.join(name)).is_err(),
                "{name} is gone from the source\n{what}"
            );
            assert_eq!(
                fs::read_link(lands.join(name)).expect("carried"),
                std::path::Path::new(target),
                "{name} is carried as a link\n{what}"
            );
            continue;
        }
        assert!(
            said.contains(&format!(
                "cannot remove '{}': {LINK_STAYS}",
                entry_below(&typed, name).display()
            )),
            "{name} is named, and why it stays\n{what}"
        );
        assert_eq!(
            fs::read_link(src.join(name)).expect("the link stays"),
            std::path::Path::new(target),
            "{name} holds what it held\n{what}"
        );
        // TREE_FIDELITY slice 5: the move carries it, as the link it is —
        // from a Unix source; a Windows one carries none yet.
        if cfg!(unix) {
            assert_eq!(
                fs::read_link(lands.join(name)).expect("carried"),
                std::path::Path::new(target),
                "{name} is carried as a link\n{what}"
            );
        } else {
            assert!(
                fs::symlink_metadata(lands.join(name)).is_err(),
                "no transfer carried {name}\n{what}"
            );
        }
    }
    assert_eq!(
        src.join("onlylinks").is_dir(),
        !carried && !links.is_empty(),
        "a directory holding only a link goes with it where it is carried\n{what}"
    );
    assert_eq!(
        fs::read_to_string(ctx.workspace.join("elsewhere/target.txt")).unwrap(),
        "out of the tree",
        "nothing is removed through a link\n{what}"
    );
}

/// A move to a daemon whose delivery of one file fails removes nothing
/// at all (pfc-5 / Q1(b), every route's gate): the file that failed, the
/// file that landed, and what no transfer carries all stay where they
/// were, and the move says why and does not end well. Re-run to converge,
/// then move.
#[test]
fn a_move_to_a_daemon_with_a_failed_delivery_removes_nothing() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("outgoing");
    fs::create_dir_all(src.join("deep")).expect("tree");
    fs::write(src.join("landed.txt"), "lands").expect("file");
    fs::write(src.join("deep/blocked.txt"), "never lands").expect("file");
    let linked = symlink("landed.txt", &src.join("link"), false);
    // A directory where the one file is to land: its write fails.
    fs::create_dir_all(ctx.module_dir.join("landing/deep/blocked.txt/in-the-way")).unwrap();
    let typed = format!("{}/", src.display());
    let to = format!("127.0.0.1:{}:/test/landing/", ctx.daemon_port);

    let (code, said) = blit(&ctx, &["move", "-y", &typed, &to]);
    let what = format!("move {typed} -> {to}\nexit {code:?}\n{said}");
    assert_ne!(code, Some(0), "{what}");
    assert!(said.contains("refusing to remove source"), "{what}");
    assert!(said.contains("blocked.txt"), "{what}");
    assert_eq!(
        fs::read_to_string(src.join("deep/blocked.txt")).unwrap(),
        "never lands",
        "{what}"
    );
    assert_eq!(
        fs::read_to_string(src.join("landed.txt")).unwrap(),
        "lands",
        "the whole source stays while anything failed\n{what}"
    );
    assert_eq!(
        fs::read_to_string(ctx.module_dir.join("landing/landed.txt")).unwrap(),
        "lands",
        "{what}"
    );
    if linked {
        assert_eq!(
            fs::read_link(src.join("link")).unwrap(),
            std::path::Path::new("landed.txt"),
            "{what}"
        );
    }
}

/// A move from a daemon removes EVERY file it delivered, however many.
/// The daemon's account of what a move sent was written, when the
/// manifest was complete, from what was left of the map of the manifest —
/// and a need takes its entry out of that map, and needs arrive while the
/// manifest is still going. Past the first batch of needs (128 files) a
/// move delivered everything, left at its source whatever had been asked
/// for early, said `it is not a file the move sent` of each, and exited
/// 1. Found measuring a move of 20,000 files, 2026-11-21: 3,840 left.
#[test]
fn a_move_of_many_files_removes_every_one_it_delivered() {
    let ctx = TestContext::new();
    let tree = ctx.module_dir.join("tree");
    let (dirs, files) = (10, 100);
    for d in 0..dirs {
        let dir = tree.join(format!("d{d:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..files {
            fs::write(dir.join(format!("f{f:03}")), format!("{d}/{f}")).unwrap();
        }
    }
    let landed = ctx.workspace.join("landed");
    let source = format!("127.0.0.1:{}:/test/tree/", ctx.daemon_port);
    let (code, said) = blit(
        &ctx,
        &["move", "-y", &source, &format!("{}/", landed.display())],
    );
    assert_eq!(code, Some(0), "{said}");
    let count = |root: &std::path::Path| -> usize {
        fn walk(dir: &std::path::Path, count: &mut usize) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    walk(&entry.path(), count);
                } else {
                    *count += 1;
                }
            }
        }
        let mut count = 0;
        walk(root, &mut count);
        count
    };
    assert_eq!(count(&landed), dirs * files, "everything landed\n{said}");
    assert_eq!(
        fs::read(landed.join("d09/f099")).unwrap(),
        b"9/99",
        "{said}"
    );
    assert_eq!(
        count(&tree),
        0,
        "and nothing delivered stays at the source\n{said}"
    );
    assert!(
        !tree.join("d00").exists(),
        "nor the directories it emptied\n{said}"
    );
}

/// cr-uv5-4: a move of two names of one text removes both once both have
/// landed. A source holding `dup` and the byte `FF`, and `dup` and
/// U+FFFD: the end that writes takes the first and refuses the second,
/// and the retry lands it. The first session's account struck what was
/// refused by its text AND its bytes — the file that had LANDED bears
/// that text as its name, was struck with it, and stayed at the source:
/// the reviewer saw `dup` and U+FFFD left behind, and exit 1.
#[cfg(unix)]
#[test]
fn a_move_of_two_names_of_one_text_removes_both() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let ctx = TestContext::new();
    let tree = ctx.module_dir.join("tree");
    fs::create_dir_all(&tree).unwrap();
    let raw = OsStr::from_bytes(b"dup\xff");
    if fs::write(tree.join(raw), b"named by a byte").is_err() {
        eprintln!("this filesystem refuses a name that is not text: nothing to tell apart");
        return;
    }
    fs::write(tree.join("dup\u{fffd}"), b"named by the character").unwrap();
    fs::write(tree.join("plain.txt"), b"beside them").unwrap();
    let landed = ctx.workspace.join("landed");
    let source = format!("127.0.0.1:{}:/test/tree/", ctx.daemon_port);
    let (code, said) = blit(
        &ctx,
        &[
            "move",
            "-y",
            "--retries",
            "1",
            "--diagnostics-no-retry-wait",
            &source,
            &format!("{}/", landed.display()),
        ],
    );
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(
        fs::read(landed.join(raw)).unwrap(),
        b"named by a byte",
        "{said}"
    );
    assert_eq!(
        fs::read(landed.join("dup\u{fffd}")).unwrap(),
        b"named by the character",
        "{said}"
    );
    let left: Vec<_> = fs::read_dir(&tree)
        .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "left at the source: {left:?}\n{said}");
}

/// cr-uv5-3: a move takes every name of a file that has several. Both
/// names of one file arrived, and the removal — which takes a file only
/// while it is the file that was sent — refused the second: taking the
/// first name had changed the file, as taking a name does. The reviewer
/// saw one name left at the source, and exit 1.
#[cfg(unix)]
#[test]
fn a_move_takes_every_name_of_a_file_with_several() {
    let ctx = TestContext::new();
    let tree = ctx.module_dir.join("tree");
    fs::create_dir_all(tree.join("sub")).unwrap();
    fs::write(tree.join("first.txt"), b"one file, three names").unwrap();
    fs::hard_link(tree.join("first.txt"), tree.join("second.txt")).unwrap();
    fs::hard_link(tree.join("first.txt"), tree.join("sub/third.txt")).unwrap();
    fs::write(tree.join("alone.txt"), b"another").unwrap();
    let landed = ctx.workspace.join("landed");
    let source = format!("127.0.0.1:{}:/test/tree/", ctx.daemon_port);
    let (code, said) = blit(
        &ctx,
        &["move", "-y", &source, &format!("{}/", landed.display())],
    );
    assert_eq!(code, Some(0), "{said}");
    for name in ["first.txt", "second.txt", "sub/third.txt"] {
        assert_eq!(
            fs::read(landed.join(name)).unwrap(),
            b"one file, three names",
            "{name}\n{said}"
        );
    }
    assert_eq!(fs::read(landed.join("alone.txt")).unwrap(), b"another");
    let left: Vec<_> = fs::read_dir(&tree)
        .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "left at the source: {left:?}\n{said}");
}

/// cr-uv5-2: a move never removes bytes nobody was sent. A file is
/// rewritten by another hand — as many bytes, its time put back — while
/// the move is still writing its manifest: after the file was read (here,
/// hashed: the destination already holds its first bytes under another
/// time, so by `--checksum` nothing of it is sent) and before the
/// manifest's end, which files that take a while to hash put off.
///
/// The account of what a move may remove was written at the manifest's
/// end, from a second look at each file, and that look took the rewritten
/// file for the one that had been hashed: it went from the source with
/// exit 0, and its bytes were nowhere. The account now holds each file as
/// the walk first saw it, so a file changed after that look stays.
///
/// What is asserted holds whenever the rewrite lands: the rewritten bytes
/// are at the source still, or at the destination. Against the code
/// before this fix it fails when the rewrite lands between the hash and
/// the manifest's end — which the sizes here make most of a second wide.
#[cfg(unix)]
#[test]
fn a_move_never_removes_bytes_nobody_was_sent() {
    let ctx = TestContext::new();
    let tree = ctx.module_dir.join("tree");
    let landed = ctx.workspace.join("landed");
    for at in [&tree, &landed] {
        fs::create_dir_all(at).unwrap();
        // A while to hash, and nothing to store: all holes.
        for n in 0..6 {
            fs::File::create(at.join(format!("big{n}.bin")))
                .and_then(|big| big.set_len(512 * 1024 * 1024))
                .unwrap();
        }
        // Made last, and first by name: a walk that reads a directory
        // newest first meets it first, and so does one that reads by name.
        fs::write(at.join("a-small.txt"), b"1234").unwrap();
    }
    // Another time at the destination: only the checksum says the two are
    // one file.
    std::fs::set_times(
        landed.join("a-small.txt"),
        std::fs::FileTimes::new()
            .set_modified(blit_core::wire_metadata::system_time_of(1_000_000_000)),
    )
    .unwrap();
    let small = tree.join("a-small.txt");
    let written = fs::metadata(&small).unwrap().modified().unwrap();

    let mover = {
        let (cli, config) = (ctx.cli_bin.clone(), ctx.config_dir.clone());
        let source = format!("127.0.0.1:{}:/test/tree/", ctx.daemon_port);
        let destination = format!("{}/", landed.display());
        std::thread::spawn(move || {
            let mut cmd = Command::new(cli);
            cmd.arg("--config-dir")
                .arg(config)
                .args(["move", "-y", "--checksum"])
                .arg(source)
                .arg(destination);
            run_with_timeout(cmd, Duration::from_secs(180))
        })
    };
    std::thread::sleep(Duration::from_millis(250));
    // Another hand: as many bytes, and the time put back.
    fs::write(&small, b"4321").unwrap();
    std::fs::set_times(&small, std::fs::FileTimes::new().set_modified(written)).unwrap();
    let output = mover.join().expect("the move");
    let said = format!(
        "exit {:?}\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let at_source = fs::read(&small).ok();
    let at_destination = fs::read(landed.join("a-small.txt")).unwrap();
    assert!(
        at_source.as_deref() == Some(&b"4321"[..]) || at_destination == b"4321",
        "the rewritten bytes are nowhere: gone from the source, and the destination holds \
         {:?}\n{said}",
        String::from_utf8_lossy(&at_destination)
    );
    match at_source {
        // Left where it was: said, and the move did not end well.
        Some(_) => {
            assert_eq!(output.status.code(), Some(1), "{said}");
            assert!(said.contains("a-small.txt"), "{said}");
        }
        None => assert_eq!(output.status.code(), Some(0), "{said}"),
    }
    // What was not touched went, either way.
    for n in 0..6 {
        assert!(!tree.join(format!("big{n}.bin")).exists(), "big{n}\n{said}");
    }
}
