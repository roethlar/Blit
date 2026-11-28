//! daemon-listening-then-fails, with the real daemon: a daemon started on
//! an address another has taken says so in one plain line — the address
//! and why — and exits 1, and never says it is listening. It used to print
//! `blitd v2 listening on 127.0.0.1:47311` and then `Error: transport error
//! … Address already in use (os error 98)`.

use std::process::{Command, Stdio};
use std::time::Duration;

mod common;
use common::{daemon_bin, ensure_daemon_built, run_with_timeout, TestContext};

#[test]
fn a_daemon_whose_address_is_taken_says_so_in_one_line_and_never_that_it_listens() {
    // A daemon listening on 127.0.0.1 at `port`, and a second one started
    // on the same address with the same file.
    let ctx = TestContext::new();
    ensure_daemon_built();
    let port = ctx.daemon_port;
    let mut second = Command::new(daemon_bin());
    second
        .arg("--config")
        .arg(ctx.workspace.join("blitd.toml"))
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--no-mdns",
        ])
        .env("STATE_DIRECTORY", ctx.workspace.join("second-state"))
        .stdin(Stdio::null());
    let ran = run_with_timeout(second, Duration::from_secs(30));
    let (stdout, stderr) = (
        String::from_utf8_lossy(&ran.stdout).into_owned(),
        String::from_utf8_lossy(&ran.stderr).into_owned(),
    );
    assert_eq!(ran.status.code(), Some(1), "{stdout}{stderr}");
    assert_eq!(stdout, "", "nothing announced, listening least of all");
    // What its file draws a warning for is said first, as at any start;
    // then the failure, in one line.
    let said: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.starts_with("blitd: warn: "))
        .collect();
    assert_eq!(said.len(), 1, "one line:\n{stderr}");
    let line = said[0];
    let named = format!("blitd: cannot listen on 127.0.0.1:{port}: ");
    assert!(
        line.starts_with(&named) && line.len() > named.len(),
        "the address, and why:\n{stderr}"
    );
    assert!(
        !line.contains("Error") && !line.contains("transport error"),
        "plain words:\n{stderr}"
    );
    // And the first daemon is still the one there.
    let listed = {
        let mut cmd = Command::new(&ctx.cli_bin);
        cmd.arg("--config-dir")
            .arg(&ctx.config_dir)
            .args(["list-modules", &format!("127.0.0.1:{port}")]);
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
}
