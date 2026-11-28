//! End-to-end regression tests for F2 (canonical containment).
//!
//! The lexical `safe_join` chokepoint catches `../`, absolute paths,
//! Windows-shaped roots, etc. — but it doesn't follow symlinks. F2
//! adds canonical-containment so a symlink inside a module that
//! points outside the module root cannot be followed by daemon
//! read/write operations.
//!
//! These tests spin up a real daemon, place a symlink inside the
//! exposed module pointing at a sibling directory outside, and
//! attempt to read/list/find through the symlink. The daemon must
//! reject every such request with a permission-denied containment
//! error.

// Every test in this file is unix-gated (the escape vector needs unix
// symlinks), so on Windows these imports would be flagged as unused.
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

mod common;
#[cfg(unix)]
use common::{run_with_timeout, TestContext};

#[cfg(unix)]
fn place_escape_symlink(ctx: &TestContext) -> std::path::PathBuf {
    use std::os::unix::fs::symlink;
    // Create a sibling directory outside the module containing
    // sensitive content.
    let outside = ctx.workspace.join("outside");
    fs::create_dir_all(&outside).expect("outside dir");
    fs::write(outside.join("victim.txt"), b"SENSITIVE").expect("victim");

    // Place a symlink inside the module that points at it.
    let escape = ctx.module_dir.join("escape");
    symlink(&outside, &escape).expect("place escape symlink");
    outside
}

/// TREE_FIDELITY D3, D12 (`tf-5e`): the escape vector is the link typed to
/// be gone through — `escape/` — and that is refused. It was `escape`, which
/// is now the link itself: carried as the link, holding where it points, and
/// nothing it points to read (below). Before, `escape` was followed, and
/// refused for leading out.
#[cfg(unix)]
#[test]
fn f2_pull_through_symlink_rejected() {
    let ctx = TestContext::new();
    let outside = place_escape_symlink(&ctx);

    let dest_dir = ctx.workspace.join("dest");
    fs::create_dir_all(&dest_dir).expect("dest dir");

    let remote_src = format!("127.0.0.1:{}:/test/escape/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg("--yes")
        .arg(&remote_src)
        .arg(&dest_dir);
    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));

    assert!(
        !output.status.success(),
        "daemon should have refused symlink-escape pull, but it succeeded"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The PRIMARY security checks are non-zero exit (above) + the
    // file-leak/victim-content asserts (below). The stderr message
    // check here is a sanity check that the operator saw *some*
    // failure indication; the exact wording races the daemon's
    // close-on-detection behavior. On a fast daemon close, the CLI
    // only sees the transport-level "failed to send push request
    // payload" (its half of the stream got cut before the daemon's
    // specific containment-error message could arrive). On a slower
    // close the daemon's reason text reaches the CLI's stderr.
    // Both code paths are equally valid evidence of the refusal —
    // the file-leak assertions below pin down which one matters.
    let stderr_lower = stderr.to_lowercase();
    assert!(
        stderr_lower.contains("containment")
            || stderr_lower.contains("escapes module root")
            || stderr_lower.contains("failed to send push request payload"),
        "expected a refusal indication in stderr (containment / escapes-module-root / \
         transport-closed), got stderr:\n{stderr}"
    );

    // The sensitive file outside the module must not have been
    // copied to the destination — neither at the top level nor
    // under any subdir.
    let leaked = dest_dir.join("victim.txt");
    assert!(
        !leaked.exists(),
        "victim.txt must not have been copied via the symlink escape"
    );
    // And of course the original outside file is untouched.
    assert!(outside.join("victim.txt").exists());
}

/// TREE_FIDELITY D3, D12 (`tf-5e`): the module's link named as itself —
/// `escape` — is the link: it arrives holding where it points, and nothing
/// outside the module is read — no byte of what it points to lands anywhere
/// at the destination.
#[cfg(target_os = "linux")]
#[test]
fn f2_pull_of_the_link_itself_reads_nothing_outside() {
    let ctx = TestContext::new();
    let outside = place_escape_symlink(&ctx);
    let dest_dir = ctx.workspace.join("dest");
    fs::create_dir_all(&dest_dir).expect("dest dir");
    let remote_src = format!("127.0.0.1:{}:/test/escape", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg("--yes")
        .arg(&remote_src)
        .arg(format!("{}/", dest_dir.display()));
    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "the link itself is carried: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_link(dest_dir.join("escape")).expect("the link arrives"),
        outside,
        "holding where it points"
    );
    let mut found = vec![dest_dir.clone()];
    while let Some(at) = found.pop() {
        for entry in fs::read_dir(&at).expect("listed").flatten() {
            let kind = entry.file_type().expect("its kind");
            if kind.is_dir() {
                found.push(entry.path());
            } else if kind.is_file() {
                assert_ne!(
                    fs::read(entry.path()).expect("read"),
                    b"SENSITIVE",
                    "nothing outside the module is read"
                );
            }
        }
    }
    assert!(outside.join("victim.txt").exists());
}

#[cfg(unix)]
#[test]
fn f2_push_destination_path_symlink_rejected() {
    // R13-F1 regression: a push whose destination_path traverses
    // an in-module symlink pointing outside the module root must
    // be refused at the push handshake — not just at per-file
    // write time. Mirror purge in particular enumerates the
    // (post-mutation) module path before any per-entry check fires,
    // so the handshake-level rejection is load-bearing.
    let ctx = TestContext::new();
    let _outside = place_escape_symlink(&ctx);

    // Source has a single file we'd be pushing.
    let src_dir = ctx.workspace.join("src");
    fs::create_dir_all(&src_dir).expect("src dir");
    fs::write(src_dir.join("payload.txt"), b"would-overwrite").expect("payload");

    // Destination URL targets *through* the in-module symlink.
    // The daemon should refuse the push before any write.
    let dest_remote = format!("127.0.0.1:{}:/test/escape/", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("mirror")
        .arg("--yes")
        .arg(format!("{}/", src_dir.display()))
        .arg(&dest_remote);
    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));

    assert!(
        !output.status.success(),
        "daemon should have refused push through escape symlink, but it succeeded"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The PRIMARY security checks are non-zero exit (above) + the
    // file-leak/victim-content asserts (below). The stderr message
    // check here is a sanity check that the operator saw *some*
    // failure indication; the exact wording races the daemon's
    // close-on-detection behavior. On a fast daemon close, the CLI
    // only sees the transport-level "failed to send push request
    // payload" (its half of the stream got cut before the daemon's
    // specific containment-error message could arrive). On a slower
    // close the daemon's reason text reaches the CLI's stderr.
    // Both code paths are equally valid evidence of the refusal —
    // the file-leak assertions below pin down which one matters.
    let stderr_lower = stderr.to_lowercase();
    assert!(
        stderr_lower.contains("containment")
            || stderr_lower.contains("escapes module root")
            || stderr_lower.contains("failed to send push request payload"),
        "expected a refusal indication in stderr (containment / escapes-module-root / \
         transport-closed), got stderr:\n{stderr}"
    );

    // The outside directory must not have been touched — neither
    // a payload.txt copied through, nor the victim.txt overwritten.
    let leaked = ctx.workspace.join("outside").join("payload.txt");
    assert!(!leaked.exists(), "payload must not leak through symlink");
    let victim_bytes =
        fs::read(ctx.workspace.join("outside").join("victim.txt")).expect("read victim");
    assert_eq!(victim_bytes, b"SENSITIVE", "victim.txt must be untouched");
}

#[cfg(unix)]
#[test]
fn f2_legitimate_intra_module_symlink_works() {
    // Sanity: an intra-module symlink (e.g., latest -> v1) is a
    // legitimate use case and must NOT be rejected.
    use std::os::unix::fs::symlink;
    let ctx = TestContext::new();

    let v1_dir = ctx.module_dir.join("v1");
    fs::create_dir_all(&v1_dir).expect("v1 dir");
    fs::write(v1_dir.join("hello.txt"), b"v1 content").expect("v1/hello");
    symlink(&v1_dir, ctx.module_dir.join("latest")).expect("latest symlink");

    let dest_dir = ctx.workspace.join("dest");
    fs::create_dir_all(&dest_dir).expect("dest dir");

    let remote_src = format!("127.0.0.1:{}:/test/latest/hello.txt", ctx.daemon_port);
    let mut cli_cmd = Command::new(&ctx.cli_bin);
    cli_cmd
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg("--yes")
        .arg(&remote_src)
        .arg(&dest_dir);
    let output = run_with_timeout(cli_cmd, Duration::from_secs(60));

    if !output.status.success() {
        panic!(
            "intra-module symlink pull should succeed, got:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let copied = dest_dir.join("hello.txt");
    assert!(copied.exists(), "expected file copied through symlink");
    assert_eq!(fs::read(&copied).unwrap(), b"v1 content");
}
