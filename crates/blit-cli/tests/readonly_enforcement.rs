//! w9-4: read-only-module enforcement tests
//! (tests-readonly-module-enforcement-untested).
//!
//! The daemon refuses writes to `read_only: true` modules in three
//! places — push control stream (push/control.rs), purge
//! (core.rs::purge_inner), and delegated pull (delegated_pull.rs) —
//! and before this file no test in the workspace ever configured a
//! read-only module, so a dropped gate (mirror-deletion blast
//! radius) would have passed the full validation suite.
//!
//! The dual-daemon delegated case runs on the shared `common` spawn
//! primitives (consolidated by w9-3).

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod common;
use common::{
    cli_bin, daemon_bin, ensure_daemon_built, pick_unused_port, run_with_timeout,
    spawn_daemon_with_config, DaemonOptions, TestContext,
};

fn assert_read_only_rejection(output: &std::process::Output, what: &str) {
    assert!(
        !output.status.success(),
        "{what} against a read-only module must fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("read-only"),
        "{what} must surface the read-only rejection, got stderr:\n{stderr}"
    );
}

#[test]
fn push_to_read_only_module_is_rejected_and_module_untouched() {
    let ctx = TestContext::new_read_only();

    let src_dir = ctx.workspace.join("src");
    fs::create_dir_all(&src_dir).expect("src dir");
    fs::write(src_dir.join("payload.txt"), b"must-not-land").expect("write src");

    let dest = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let src_arg = format!("{}/", src_dir.display());
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg(&src_arg)
        .arg(&dest);
    let output = run_with_timeout(cmd, Duration::from_secs(60));

    assert_read_only_rejection(&output, "push");
    assert!(
        fs::read_dir(&ctx.module_dir)
            .expect("module dir readable")
            .next()
            .is_none(),
        "read-only module must stay untouched after a rejected push"
    );
}

/// design-5: with many files the client is mid-manifest-send when the
/// daemon's rejection lands, so the request-stream send fails before
/// the response is read — and pre-fix the user saw "failed to send
/// push request payload" instead of the read-only reason. This was the
/// first failure the w9-1/w9-4 ungating surfaced on CI (macOS and
/// Windows lost the race; local single-file runs won it). The client
/// now harvests the daemon's terminal status on send failure.
#[test]
fn push_rejection_reason_survives_midmanifest_send_failure() {
    let ctx = TestContext::new_read_only();

    let src_dir = ctx.workspace.join("src");
    fs::create_dir_all(&src_dir).expect("src dir");
    for i in 0..500 {
        fs::write(src_dir.join(format!("f{i}.txt")), b"x").expect("write src");
    }

    let dest = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let src_arg = format!("{}/", src_dir.display());
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg(&src_arg)
        .arg(&dest);
    let output = run_with_timeout(cmd, Duration::from_secs(60));

    assert_read_only_rejection(&output, "many-file push");
    assert!(
        fs::read_dir(&ctx.module_dir)
            .expect("module dir readable")
            .next()
            .is_none(),
        "read-only module must stay untouched after a rejected many-file push"
    );
}

#[test]
fn purge_on_read_only_module_is_rejected_and_file_survives() {
    let ctx = TestContext::new_read_only();

    // Seed the module on disk directly — the daemon serves it
    // read-only, but the filesystem itself is writable.
    let victim = ctx.module_dir.join("keep.txt");
    fs::write(&victim, b"survives").expect("seed module file");

    let target = format!("127.0.0.1:{}:/test/keep.txt", ctx.daemon_port);
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("rm")
        .arg(&target)
        .arg("-y");
    let output = run_with_timeout(cmd, Duration::from_secs(60));

    assert_read_only_rejection(&output, "rm (purge)");
    assert_eq!(
        fs::read(&victim).expect("file must still exist"),
        b"survives",
        "rejected purge must not delete anything"
    );
}

// ---------------------------------------------------------------
// Delegated pull: needs a delegation-enabled destination whose
// module is read-only. The gate fires before the destination ever
// contacts the source, but a real source daemon keeps the test
// honest about ordering.
// ---------------------------------------------------------------

#[test]
fn delegated_pull_to_read_only_destination_is_rejected() {
    // The context's own daemon is the plain source; the destination
    // has delegation enabled and a read-only module — the
    // delegated_pull read-only gate is what must fire.
    let ctx = TestContext::new();
    fs::write(ctx.module_dir.join("payload.txt"), b"must-not-land").expect("seed src");

    let dst = ctx.spawn_second_daemon(
        "daemon_dst",
        &DaemonOptions {
            read_only: true,
            delegation: true,
            ..Default::default()
        },
    );

    let src_remote = format!("127.0.0.1:{}:/test/", ctx.daemon_port);
    let dst_remote = format!("127.0.0.1:{}:/test/", dst.port);
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir")
        .arg(&ctx.config_dir)
        .arg("copy")
        .arg(&src_remote)
        .arg(&dst_remote);
    let output = run_with_timeout(cmd, Duration::from_secs(60));

    assert_read_only_rejection(&output, "delegated pull");
    assert!(
        fs::read_dir(&dst.module_dir)
            .expect("dst module readable")
            .next()
            .is_none(),
        "read-only destination module must stay untouched"
    );
}

// ---------------------------------------------------------------
// daemon-config-unknown-key: one letter wrong in `read_only` once left
// the module writable, and the daemon said nothing (measured: the push
// exited 0 and its file landed). Misspelt, the daemon must refuse the
// file and never listen; spelt right, the module refuses the push.
// ---------------------------------------------------------------

/// A hand-written config serving `module` as `test`, with
/// `<read_only_key> = true` — the one line the two tests differ in.
fn read_only_config(module: &Path, read_only_key: &str) -> String {
    let path = toml::Value::String(module.to_str().expect("utf-8 path").to_string());
    format!(
        "[daemon]\nno_mdns = true\n\n[[module]]\nname = \"test\"\npath = {path}\n\
         {read_only_key} = true\n"
    )
}

#[test]
fn a_misspelt_read_only_key_stops_the_daemon_before_it_listens() {
    let work = tempfile::tempdir().expect("tempdir");
    let module = work.path().join("module");
    fs::create_dir_all(&module).expect("module dir");
    let (config, stderr) = refused_at_startup(work.path(), &read_only_config(&module, "readonly"));
    for said in [
        config.display().to_string(),
        "unknown key `readonly` in [[module]] #1 (name = \"test\")".to_string(),
        "did you mean `read_only`?".to_string(),
        "a [[module]] takes: name, path, comment, read_only, delegation_allowed".to_string(),
    ] {
        assert!(stderr.contains(&said), "stderr says {said:?}:\n{stderr}");
    }
}

// cr-r47-4: `jobs = [7, { extra = true }]` started a daemon: the list was
// read for the table by position and its last element dropped.
#[test]
fn a_section_of_the_wrong_shape_stops_the_daemon_before_it_listens() {
    let work = tempfile::tempdir().expect("tempdir");
    let module = work.path().join("module");
    fs::create_dir_all(&module).expect("module dir");
    let text = format!(
        "jobs = [7, {{ extra = true }}]\n\n{}",
        read_only_config(&module, "read_only")
    );
    let (config, stderr) = refused_at_startup(work.path(), &text);
    for said in [
        config.display().to_string(),
        "has a section of the wrong shape".to_string(),
        "line 1: `jobs` is an array, and the daemon reads [jobs] as a table".to_string(),
        "[jobs] takes: keep".to_string(),
    ] {
        assert!(stderr.contains(&said), "stderr says {said:?}:\n{stderr}");
    }
}

/// Start the daemon on `config_text`, written to a file in `work`, and
/// require that it refuses the file: it exits 1, as its other startup
/// failures do, and never says it is listening. The file's path and what
/// the daemon wrote to stderr.
fn refused_at_startup(work: &Path, config_text: &str) -> (std::path::PathBuf, String) {
    ensure_daemon_built();
    let config = work.join("blitd.toml");
    fs::write(&config, config_text).expect("write config");
    let stdout_path = work.join("daemon.stdout");
    let stderr_path = work.join("daemon.stderr");
    let port = pick_unused_port();
    let mut daemon = Command::new(daemon_bin())
        .arg("--config")
        .arg(&config)
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .env("STATE_DIRECTORY", work.join("state"))
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout_path).expect("stdout file"))
        .stderr(fs::File::create(&stderr_path).expect("stderr file"))
        .spawn()
        .expect("spawn daemon");

    // A daemon that refuses its file exits at once; one that took it says
    // it is listening (stdout is line-buffered) and runs until stopped.
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = daemon.try_wait().expect("poll daemon") {
            break status;
        }
        let said = fs::read_to_string(&stdout_path).unwrap_or_default();
        if said.contains("listening") || Instant::now() > deadline {
            let _ = daemon.kill();
            let _ = daemon.wait();
            panic!(
                "the daemon started on this config:\n{config_text}\nstdout:\n{said}\n\
                 stderr:\n{}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = fs::read_to_string(&stdout_path).expect("daemon stdout");
    let stderr = fs::read_to_string(&stderr_path).expect("daemon stderr");
    assert_eq!(
        status.code(),
        Some(1),
        "exits as its other startup failures do\nstderr:\n{stderr}"
    );
    assert!(!stdout.contains("listening"), "never listens:\n{stdout}");
    (config, stderr)
}

#[test]
fn the_read_only_key_spelt_right_refuses_the_push() {
    let work = tempfile::tempdir().expect("tempdir");
    let module = work.path().join("module");
    let daemon = spawn_daemon_with_config(work.path(), "blitd", &module, &[], |_| {
        read_only_config(&module, "read_only")
    });

    let src_dir = work.path().join("src");
    fs::create_dir_all(&src_dir).expect("src dir");
    fs::write(src_dir.join("payload.txt"), b"must-not-land").expect("write src");
    let mut cmd = Command::new(cli_bin());
    cmd.arg("--config-dir")
        .arg(work.path().join("cli-config"))
        .arg("copy")
        .arg(format!("{}/", src_dir.display()))
        .arg(format!("127.0.0.1:{}:/test/in/", daemon.port));
    let output = run_with_timeout(cmd, Duration::from_secs(60));

    assert_read_only_rejection(&output, "push");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("READ_ONLY"),
        "refused as READ_ONLY:\n{stderr}"
    );
    assert!(
        fs::read_dir(&module)
            .expect("module dir readable")
            .next()
            .is_none(),
        "read-only module must stay untouched after a rejected push"
    );
}
