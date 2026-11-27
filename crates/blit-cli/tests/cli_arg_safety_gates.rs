//! CLI-level safety-gate regression tests.
//!
//! Pins the "we accept this flag in clap but reject it before any
//! work happens" contracts for data-loss / silent-bug
//! combinations. Each test invokes the real binary against
//! tempdir paths and asserts (a) non-zero exit, (b) the
//! specific rejection message, (c) no side effects on the
//! source tree.
//!
//! Covers:
//!   - R54-F1: `--null` gated to local copy only
//!   - R54-F2: `--force` / `--ignore-times` rejected on move

use std::fs;
use std::time::Duration;

use tempfile::tempdir;

mod common;
use common::{cli_command, run_with_timeout};

fn assert_rejected(args: &[&str], expect_in_stderr: &str) {
    let mut cmd = cli_command();
    for a in args {
        cmd.arg(a);
    }
    let output = run_with_timeout(cmd, Duration::from_secs(15));
    assert!(
        !output.status.success(),
        "command must fail: {:?}\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(expect_in_stderr),
        "expected stderr to contain {:?}, got:\n{}",
        expect_in_stderr,
        stderr
    );
}

// ── R54-F1: --null is local copy only ───────────────────────────────

/// `blit mirror --null` would still run apply_mirror_deletions
/// and physically delete destination-only files even though the
/// null sink discards writes. Refuse it.
#[test]
fn mirror_rejects_null_sink() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("keep.txt"), b"src").unwrap();
    // Pre-existing destination-only file mirror would normally delete.
    fs::write(dst.join("stale.txt"), b"would have been purged").unwrap();

    assert_rejected(
        &[
            "mirror",
            "--null",
            "--yes",
            &format!("{}/", src.display()),
            &format!("{}/", dst.display()),
        ],
        "--null is not supported with `blit mirror`",
    );

    // The destination-only file must still be on disk — the
    // rejection fires before any work.
    assert!(
        dst.join("stale.txt").exists(),
        "dst/stale.txt must survive; mirror --null was rejected"
    );
}

/// `blit copy --null SRC remote:/dst/` silently ignored the
/// null flag on the remote-push path. Refuse it.
#[test]
fn copy_rejects_null_with_remote_destination() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("file.txt"), b"payload").unwrap();

    assert_rejected(
        &[
            "copy",
            "--null",
            &format!("{}/", src.display()),
            "127.0.0.1:12349:/mod/",
        ],
        "--null is not supported with remote endpoints",
    );
}

/// `blit copy --null remote:/src/ /tmp/dst/` — same on pull.
#[test]
fn copy_rejects_null_with_remote_source() {
    let tmp = tempdir().expect("tempdir");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).unwrap();

    assert_rejected(
        &[
            "copy",
            "--null",
            "127.0.0.1:12349:/mod/",
            &format!("{}/", dst.display()),
        ],
        "--null is not supported with remote endpoints",
    );
}

/// Sanity: local copy --null still works (this is the documented
/// supported case). Source file remains, destination unchanged
/// because writes are discarded.
#[test]
fn local_copy_null_still_accepted() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("file.txt"), b"payload").unwrap();

    let mut cmd = cli_command();
    cmd.arg("copy")
        .arg("--null")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(15));
    assert!(
        output.status.success(),
        "local copy --null must succeed; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // Source intact.
    assert_eq!(fs::read(src.join("file.txt")).unwrap(), b"payload");
    // Destination has nothing (null sink discarded the write).
    assert!(!dst.join("file.txt").exists());
}

// ── R54-F2: --force / --ignore-times rejected on move ──────────────

#[test]
fn local_move_rejects_force_flag() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("file.txt"), b"src content").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg("--force")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(15));
    assert!(
        !output.status.success(),
        "move --force must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("move does not support --force"),
        "expected R54-F2 --force rejection, got stderr: {}",
        stderr
    );
    // R55: the remediation must NOT recommend `blit copy --force`
    // or `blit copy --ignore-times` — those flags aren't plumbed
    // through the local or push paths either, so the recommended
    // workaround would have the same data-loss class as the move
    // we just rejected.
    assert!(
        !stderr.contains("blit copy --force") && !stderr.contains("blit copy --ignore-times"),
        "R55: error must not recommend `blit copy --force` / \
         `--ignore-times` — those copy flags aren't plumbed end-to-end \
         and reusing them would have the same skip-then-delete bug. \
         Got stderr:\n{}",
        stderr
    );
    assert!(
        src.join("file.txt").exists(),
        "src/file.txt must survive — move --force rejected before any work"
    );
}

#[test]
fn local_move_rejects_ignore_times_flag() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("file.txt"), b"src content").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg("--ignore-times")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(15));
    assert!(
        !output.status.success(),
        "move --ignore-times must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("move does not support --ignore-times"),
        "expected R54-F2 --ignore-times rejection, got stderr: {}",
        stderr
    );
    assert!(
        !stderr.contains("blit copy --force") && !stderr.contains("blit copy --ignore-times"),
        "R55: error must not recommend `blit copy --force` / \
         `--ignore-times` as the workaround. Got stderr:\n{}",
        stderr
    );
    assert!(
        src.join("file.txt").exists(),
        "src/file.txt must survive — move --ignore-times rejected before any work"
    );
}

/// otp-10b-2: `--size-only` joins the R54-F2 move rejections. A
/// size-only skip of a same-size changed file followed by move's
/// source-delete destroys the only copy — the old pull driver honored
/// the flag on move (a live data-loss hazard this gate closes).
#[test]
fn local_move_rejects_size_only_flag() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("file.txt"), b"src content").unwrap();

    let mut cmd = cli_command();
    cmd.arg("move")
        .arg("--yes")
        .arg("--size-only")
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()));
    let output = run_with_timeout(cmd, Duration::from_secs(15));
    assert!(
        !output.status.success(),
        "move --size-only must fail; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("move does not support --size-only"),
        "expected the --size-only rejection, got stderr: {}",
        stderr
    );
    assert!(
        src.join("file.txt").exists(),
        "src/file.txt must survive — move --size-only rejected before any work"
    );
}

// ── TRANSFER_RULINGS T4: hidden from `move --help`, still refused ───

/// What `move` says of any filter option.
const MOVE_FILTER_REFUSAL: &str = "move does not support filters (--exclude / --include / \
     --exclude-from / --include-from / --min-size / --max-size / --min-age / --max-age / \
     --files-from): the source-delete step would silently remove files that were filtered \
     out of the transfer. Run `blit copy` with filters first, then `blit rm` the remaining \
     source manually if needed.";

/// TRANSFER_RULINGS T4 (AC-5): every option `move` refuses — none of which
/// `blit move --help` offers — typed with `move` alone, is refused with
/// exactly these words as the error's line and exit status 1, and nothing
/// is moved. Written out here, not read from the code that says them.
#[test]
fn move_refuses_every_option_its_help_hides_in_its_own_words() {
    let compare = "move already transfers every file unconditionally (a compare-mode \
         skip before the source-delete could lose data), so the flag adds nothing. Use \
         `blit move --checksum` to skip only files whose content is proven identical.";
    let case = "it takes no --exclude or --include pattern for the option to act on";
    let cases: Vec<(Vec<&str>, String)> = vec![
        (vec!["--dry-run"], "move does not support --dry-run".into()),
        (
            vec!["--detach"],
            "move does not support --detach: the source-delete step needs the CLI to \
             await transfer completion, so detaching would silently turn a move into a \
             copy. Use `blit copy --detach SRC DST` and `blit rm SRC` once you've \
             confirmed the transfer completed via `blit jobs list`."
                .into(),
        ),
        (vec!["--exclude", "*.log"], MOVE_FILTER_REFUSAL.into()),
        (vec!["--include", "*.txt"], MOVE_FILTER_REFUSAL.into()),
        (
            vec!["--exclude-from", "never-read"],
            MOVE_FILTER_REFUSAL.into(),
        ),
        (
            vec!["--include-from", "never-read"],
            MOVE_FILTER_REFUSAL.into(),
        ),
        (
            vec!["--files-from", "never-read"],
            MOVE_FILTER_REFUSAL.into(),
        ),
        (vec!["--min-size", "1"], MOVE_FILTER_REFUSAL.into()),
        (vec!["--max-size", "1G"], MOVE_FILTER_REFUSAL.into()),
        (vec!["--min-age", "1h"], MOVE_FILTER_REFUSAL.into()),
        (vec!["--max-age", "7d"], MOVE_FILTER_REFUSAL.into()),
        (
            vec!["--match-case"],
            format!("move does not support --match-case: {case}"),
        ),
        (
            vec!["--ignore-case"],
            format!("move does not support --ignore-case: {case}"),
        ),
        (
            vec!["--ignore-existing"],
            "move does not support --ignore-existing: the source file would be skipped \
             during the transfer and then permanently removed by the source-delete step. \
             Run `blit copy --ignore-existing` first, then `blit rm` the source manually \
             if you really want that semantic."
                .into(),
        ),
        (
            vec!["--null"],
            "move does not support --null: --null writes nothing to the destination, but \
             move would still delete the source afterward, which would erase data with no \
             copy. Use --null only with `blit copy SRC DST` between two local paths for \
             read-path benchmarking."
                .into(),
        ),
        (
            vec!["--force"],
            format!("move does not support --force: {compare}"),
        ),
        (
            vec!["--ignore-times"],
            format!("move does not support --ignore-times: {compare}"),
        ),
        (
            vec!["--size-only"],
            "move does not support --size-only: a same-size file whose content changed \
             would be skipped during the transfer and then permanently removed by the \
             source-delete step. Use `blit move --checksum` for a content-verified move, \
             or plain `blit move` (which transfers every file unconditionally)."
                .into(),
        ),
    ];
    assert_eq!(cases.len(), 18, "every option move refuses");
    for (option, refusal) in &cases {
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("file.txt"), b"src content").unwrap();

        let mut cmd = cli_command();
        cmd.current_dir(tmp.path()).arg("move").arg("--yes");
        cmd.args(option);
        cmd.arg(format!("{}/", src.display()))
            .arg(format!("{}/", dst.display()));
        let output = run_with_timeout(cmd, Duration::from_secs(15));
        let stderr = without_colour(&String::from_utf8_lossy(&output.stderr));
        let what = format!(
            "{option:?}\nstdout: {}\nstderr: {stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(output.status.code(), Some(1), "{what}");
        // The report's line `   0: <the error>`, whole: a word added at
        // the end is a change too.
        let line = format!("0: {refusal}");
        assert!(
            stderr.lines().any(|said| said.trim() == line),
            "expected the refusal {refusal:?}\n{what}"
        );
        assert_eq!(
            fs::read(src.join("file.txt")).unwrap(),
            b"src content",
            "{what}"
        );
        assert!(
            fs::read_dir(&dst).unwrap().next().is_none(),
            "nothing was moved\n{what}"
        );
    }
}

/// The report's text without its terminal colours.
fn without_colour(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI: ESC [ parameters… final letter.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[test]
fn windows_metadata_downgrade_warns_and_copies_primary_bytes() {
    let tmp = tempdir().expect("tempdir");
    let src = tmp.path().join("source.bin");
    let dst = tmp.path().join("destination.bin");
    fs::write(&src, b"primary bytes").unwrap();

    let mut cmd = cli_command();
    cmd.arg("copy")
        .arg("--drop-windows-metadata")
        .arg(&src)
        .arg(&dst);
    let output = run_with_timeout(cmd, Duration::from_secs(15));
    assert!(
        output.status.success(),
        "explicit metadata downgrade must copy the primary file; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "warning: --drop-windows-metadata permanently discards Windows file attributes and named data streams"
        ),
        "the lossy choice must be warned on stderr; got:\n{stderr}"
    );
    assert_eq!(fs::read(dst).unwrap(), b"primary bytes");
}
