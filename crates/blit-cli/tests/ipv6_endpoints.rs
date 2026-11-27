//! delegated-ipv6-source-uri: a daemon on an IPv6 address, through the real
//! binaries — it starts when told `--bind ::1`, and a push to it and a pull
//! from it, written `[::1]:PORT:/module/path`, land. (The daemon-to-daemon
//! route from an IPv6 source is guarded in the daemon's own delegated
//! session tests, which stand both daemons up in one process.)
//!
//! Skipped, loudly, where this machine has no IPv6 loopback.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{cli_command, daemon_bin, ensure_daemon_built, run_with_timeout};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_daemon_on_an_ipv6_address_serves_a_push_and_a_pull() {
    let Ok(probe) = TcpListener::bind("[::1]:0") else {
        eprintln!("SKIPPED: no IPv6 loopback here");
        return;
    };
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    ensure_daemon_built();

    let work = tempfile::tempdir().unwrap();
    let module = work.path().join("module");
    fs::create_dir_all(&module).unwrap();
    let config = work.path().join("blitd.toml");
    fs::write(
        &config,
        format!(
            "[daemon]\nbind = \"::1\"\nport = {port}\nno_mdns = true\n\n\
             [[module]]\nname = \"test\"\npath = {:?}\nread_only = false\n",
            module.display().to_string()
        ),
    )
    .unwrap();
    let mut daemon = Daemon(
        Command::new(daemon_bin())
            .arg("--config")
            .arg(&config)
            .args(["--bind", "::1", "--port", &port.to_string()])
            .env("STATE_DIRECTORY", work.path().join("state"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the daemon"),
    );
    let started = Instant::now();
    while TcpStream::connect(("::1", port)).is_err() {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            let mut said = String::new();
            use std::io::Read as _;
            daemon
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut said)
                .ok();
            panic!("the daemon did not start on [::1]:{port} ({status}):\n{said}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no daemon on [::1]:{port}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let src = work.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/f"), b"over IPv6").unwrap();
    let mut push = cli_command();
    push.args(["copy", "--retries", "0"])
        .arg(format!("{}/", src.display()))
        .arg(format!("[::1]:{port}:/test/in/"));
    let output = run_with_timeout(push, Duration::from_secs(60));
    assert!(output.status.success(), "push: {output:?}");
    assert_eq!(fs::read(module.join("in/sub/f")).unwrap(), b"over IPv6");

    let back = work.path().join("back");
    let mut pull = cli_command();
    pull.args(["copy", "--retries", "0"])
        .arg(format!("[::1]:{port}:/test/in/"))
        .arg(format!("{}/", back.display()));
    let output = run_with_timeout(pull, Duration::from_secs(60));
    assert!(output.status.success(), "pull: {output:?}");
    assert_eq!(fs::read(back.join("sub/f")).unwrap(), b"over IPv6");
}
