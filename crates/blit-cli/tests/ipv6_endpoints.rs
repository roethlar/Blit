//! delegated-ipv6-source-uri: a daemon on an IPv6 address, through the real
//! binaries — it starts when told `--bind ::1`, and a push to it and a pull
//! from it, written `[::1]:PORT:/module/path`, land. (The daemon-to-daemon
//! route from an IPv6 source is guarded in the daemon's own delegated
//! session tests, which stand both daemons up in one process.) cr-r49-6:
//! and daemon to daemon from a source on a link-local address, named by its
//! interface, through the real binaries.
//!
//! Skipped, loudly, where this machine has no IPv6 loopback, or no
//! link-local address.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{
    cli_command, daemon_bin, ensure_daemon_built, run_with_timeout, spawn_daemon_with_config,
    DaemonConfig, DaemonSection, DelegationSection, ModuleSection,
};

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

/// A link-local IPv6 address of this machine that can be listened on, with
/// its interface's index as its zone, and the interface's name — or why
/// there is none. Read from Linux's table of addresses; elsewhere there is
/// none to read.
fn link_local_v6() -> Result<(std::net::SocketAddrV6, String), String> {
    let table = fs::read_to_string("/proc/net/if_inet6").map_err(|err| {
        format!("no /proc/net/if_inet6 to look in ({err}): this guard runs on Linux")
    })?;
    for line in table.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [addr, index, _prefix, scope, flags, name] = fields[..] else {
            continue;
        };
        let (Ok(addr), Ok(index), Ok(scope), Ok(flags)) = (
            u128::from_str_radix(addr, 16),
            u32::from_str_radix(index, 16),
            u32::from_str_radix(scope, 16),
            u32::from_str_radix(flags, 16),
        ) else {
            continue;
        };
        // Link scope; not tentative (0x40), not a failed duplicate (0x08).
        if scope != 0x20 || flags & (0x40 | 0x08) != 0 {
            continue;
        }
        let candidate = std::net::SocketAddrV6::new(addr.into(), 0, 0, index);
        if TcpListener::bind(candidate).is_ok() {
            return Ok((candidate, name.to_string()));
        }
    }
    Err("no link-local IPv6 address this machine can listen on".to_string())
}

/// cr-r49-6: daemon to daemon from a source daemon listening on a
/// link-local address of this machine, and named, as the command line
/// writes it, by that address and its interface's name. The destination
/// daemon's check of the source resolves it to the address with the
/// interface's index as its zone, and that address — zone and all — is the
/// one it dials, its data plane too: the file lands, over the data plane.
/// The check's answer lost the zone, and no link-local source could be
/// reached. Skipped, loudly, where this machine has no such address.
#[test]
fn a_daemon_to_daemon_transfer_reaches_a_link_local_source_by_its_interface() {
    let (link_local, interface) = match link_local_v6() {
        Ok(found) => found,
        Err(why) => {
            eprintln!("SKIPPED: {why}");
            return;
        }
    };
    let probe = TcpListener::bind(link_local).expect("listen on the link-local address");
    let src_port = probe.local_addr().unwrap().port();
    drop(probe);
    let src_addr =
        std::net::SocketAddrV6::new(*link_local.ip(), src_port, 0, link_local.scope_id());
    ensure_daemon_built();

    let work = tempfile::tempdir().unwrap();
    // The source daemon, listening on the link-local address alone — its
    // zone by number, as an address to listen on is written.
    let src_module = work.path().join("src-module");
    fs::create_dir_all(src_module.join("sub")).unwrap();
    fs::write(src_module.join("sub/f"), b"over the link").unwrap();
    let bind = format!("{}%{}", link_local.ip(), link_local.scope_id());
    let config = work.path().join("src.toml");
    fs::write(
        &config,
        format!(
            "[daemon]\nbind = \"{bind}\"\nport = {src_port}\nno_mdns = true\n\n\
             [[module]]\nname = \"test\"\npath = {:?}\nread_only = false\n",
            src_module.display().to_string()
        ),
    )
    .unwrap();
    let mut source = Daemon(
        Command::new(daemon_bin())
            .arg("--config")
            .arg(&config)
            .args(["--bind", &bind, "--port", &src_port.to_string()])
            .env("STATE_DIRECTORY", work.path().join("src-state"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the source daemon"),
    );
    let started = Instant::now();
    while TcpStream::connect(src_addr).is_err() {
        if let Some(status) = source.0.try_wait().unwrap() {
            let mut said = String::new();
            use std::io::Read as _;
            source
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut said)
                .ok();
            panic!("the source daemon did not start on {src_addr} ({status}):\n{said}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no daemon on {src_addr}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // The destination daemon, on the loopback, delegating from link-local
    // sources: an address of that range is allowed by an address entry.
    let dst_module = work.path().join("dst-module");
    let destination = spawn_daemon_with_config(work.path(), "dst", &dst_module, &[], |port| {
        toml::to_string(&DaemonConfig {
            daemon: DaemonSection {
                bind: "127.0.0.1".into(),
                port,
                no_mdns: true,
            },
            modules: vec![ModuleSection {
                name: "test".into(),
                path: dst_module.clone(),
                comment: None,
                read_only: false,
                delegation_allowed: true,
            }],
            delegation: Some(DelegationSection {
                allow_delegated_pull: true,
                allowed_source_hosts: vec!["fe80::/10".into()],
            }),
        })
        .expect("destination config")
    });

    let mut copy = cli_command();
    copy.args(["copy", "--retries", "0", "--json"])
        .arg(format!(
            "[{}%{interface}]:{src_port}:/test/",
            link_local.ip()
        ))
        .arg(format!("127.0.0.1:{}:/test/in/", destination.port));
    let output = run_with_timeout(copy, Duration::from_secs(60));
    assert!(
        output.status.success(),
        "from [{}%{interface}]: {output:?}",
        link_local.ip()
    );
    assert_eq!(
        fs::read(dst_module.join("in/sub/f")).unwrap(),
        b"over the link"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("the run's JSON report");
    assert_eq!(report["files_transferred"], 1, "{report}");
    assert_eq!(
        report["tcp_fallback"], false,
        "the transfer rode the data plane, dialled at the source's link-local address: {report}"
    );
}

/// A daemon of this test's, started with `--bind BIND --port PORT` and the
/// configuration `config` (written beside it), serving `module` as `test`;
/// waits until something answers at `reach`. Its standard error is kept,
/// to say why when it does not start.
fn start_daemon(
    work: &std::path::Path,
    name: &str,
    bind: &str,
    port: u16,
    config: &str,
    reach: std::net::SocketAddr,
) -> Daemon {
    ensure_daemon_built();
    let path = work.join(format!("{name}.toml"));
    fs::write(&path, config).unwrap();
    let mut daemon = Daemon(
        Command::new(daemon_bin())
            .arg("--config")
            .arg(&path)
            .args(["--bind", bind, "--port", &port.to_string()])
            .env("STATE_DIRECTORY", work.join(format!("{name}-state")))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the daemon"),
    );
    let started = Instant::now();
    while TcpStream::connect(reach).is_err() {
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
            panic!("the daemon did not start on {reach} ({status}):\n{said}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no daemon on {reach}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    daemon
}

/// A port nothing on `[::1]` listens on now — or `None`, said, where this
/// machine has no IPv6 loopback.
fn free_ipv6_loopback_port() -> Option<u16> {
    let Ok(probe) = TcpListener::bind("[::1]:0") else {
        eprintln!("SKIPPED: no IPv6 loopback here");
        return None;
    };
    Some(probe.local_addr().unwrap().port())
}

/// ipv6-unbracketed-misread: through the real binary, an IPv6 address
/// written without its brackets is refused before anything is dialled, in
/// words that say to write it in brackets — the forms that reached a daemon
/// by luck too, their last group read as the port: `::1:PORT` listed this
/// daemon's modules and `::1:PORT:/test/in/` wrote into it. Nothing lands.
/// Written in brackets, the same daemon answers.
#[test]
fn an_ipv6_address_without_brackets_is_refused_before_anything_is_dialled() {
    let Some(port) = free_ipv6_loopback_port() else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let module = work.path().join("module");
    fs::create_dir_all(&module).unwrap();
    let config = format!(
        "[daemon]\nno_mdns = true\n\n[[module]]\nname = \"test\"\npath = {:?}\n",
        module.display().to_string()
    );
    let _daemon = start_daemon(
        work.path(),
        "d",
        "::1",
        port,
        &config,
        (std::net::Ipv6Addr::LOCALHOST, port).into(),
    );
    let src = work.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("f"), b"by luck").unwrap();

    let refused = |words: &[String]| {
        let mut cmd = cli_command();
        cmd.args(words);
        let output = run_with_timeout(cmd, Duration::from_secs(60));
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{words:?} ran: {output:?}");
        assert!(
            said.contains("is written in brackets: [::1]:/module/path, [::1]:PORT:/module/path"),
            "{words:?}: {said}"
        );
        assert!(!said.contains("connecting to"), "{words:?} dialled: {said}");
    };
    let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    refused(&words(&["list-modules", &format!("::1:{port}")]));
    refused(&words(&["list-modules", "::1"]));
    refused(&words(&["jobs", "list", &format!("::1:{port}")]));
    refused(&words(&["ls", &format!("::1:{port}:/test/")]));
    refused(&words(&[
        "copy",
        "--retries",
        "0",
        &format!("{}/", src.display()),
        &format!("::1:{port}:/test/in/"),
    ]));
    refused(&words(&[
        "copy",
        "--retries",
        "0",
        &format!("{}/", src.display()),
        "::1:/test/in/",
    ]));
    assert!(!module.join("in").exists(), "something landed");

    // `HOST:PORT:` with nothing after it: refused for what is missing.
    let mut cmd = cli_command();
    cmd.args(["list-modules", &format!("[::1]:{port}:")]);
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        said.contains(&format!("'[::1]:{port}:' has nothing after its last ':'")),
        "{said}"
    );

    // In brackets, the same daemon answers.
    let mut cmd = cli_command();
    cmd.args(["list-modules", &format!("[::1]:{port}")]);
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    assert!(output.status.success(), "{output:?}");
}

/// ipv6-zone-three-readings, through the real binaries: one reading of an
/// address with a zone wherever an address is taken. `--bind` takes the
/// zone by the interface's name, as the client does — it took a number
/// alone — and prints what it listens on in a form the client takes back.
/// An `allowed_source_hosts` entry written with the zone stops the daemon
/// at start, in words that say to write the address alone: an entry is
/// matched whatever interface its address is reached through, and cannot
/// limit it to one. (It was kept as a host name, and allowed nothing.)
/// Given the address alone, a transfer from the source written with its
/// zone lands. A link-local `--bind` with no zone is refused for that, in
/// words, before the system answers "Invalid argument". Runs on Linux,
/// where the table of addresses can be read; skipped, loudly, elsewhere or
/// with no link-local address.
#[test]
fn an_address_with_a_zone_is_read_one_way_by_the_daemon_and_the_client() {
    let (link_local, interface) = match link_local_v6() {
        Ok(found) => found,
        Err(why) => {
            eprintln!("SKIPPED: {why}");
            return;
        }
    };
    let probe = TcpListener::bind(link_local).expect("listen on the link-local address");
    let src_port = probe.local_addr().unwrap().port();
    drop(probe);
    ensure_daemon_built();
    let work = tempfile::tempdir().unwrap();
    let src_module = work.path().join("src-module");
    fs::create_dir_all(&src_module).unwrap();
    fs::write(src_module.join("f"), b"by name").unwrap();
    let config = work.path().join("src.toml");
    fs::write(
        &config,
        format!(
            "[daemon]\nno_mdns = true\n\n[[module]]\nname = \"test\"\npath = {:?}\n",
            src_module.display().to_string()
        ),
    )
    .unwrap();
    let daemon = |bind: &str| {
        Command::new(daemon_bin())
            .arg("--config")
            .arg(&config)
            .args(["--bind", bind, "--port", &src_port.to_string()])
            .env("STATE_DIRECTORY", work.path().join("src-state"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the source daemon")
    };

    // No zone: refused, in words.
    let mut refused = daemon(&link_local.ip().to_string());
    let status = refused.wait().unwrap();
    let mut said = String::new();
    use std::io::{BufRead as _, Read as _};
    refused
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .ok();
    assert_eq!(status.code(), Some(1), "{said}");
    assert!(
        said.contains("a link-local address is reached through one interface, and none is named"),
        "{said}"
    );

    // The interface by its name.
    let named = format!("{}%{interface}", link_local.ip());
    let mut source = Daemon(daemon(&named));
    let mut listening = String::new();
    std::io::BufReader::new(source.0.stdout.take().unwrap())
        .read_line(&mut listening)
        .unwrap();
    let printed = listening
        .trim()
        .strip_prefix("blitd v2 listening on ")
        .unwrap_or_else(|| panic!("{listening:?}"))
        .to_string();
    assert_eq!(
        printed,
        format!("[{}%{}]:{src_port}", link_local.ip(), link_local.scope_id())
    );
    let mut list = cli_command();
    list.args(["list-modules", &printed]);
    let output = run_with_timeout(list, Duration::from_secs(60));
    assert!(output.status.success(), "{printed}: {output:?}");

    // An allowlist entry with the zone stops the daemon at start, saying
    // to write the address alone.
    let dst_module = work.path().join("dst-module");
    fs::create_dir_all(&dst_module).unwrap();
    let dst_config = |entry: &str, port: u16| {
        toml::to_string(&DaemonConfig {
            daemon: DaemonSection {
                bind: "127.0.0.1".into(),
                port,
                no_mdns: true,
            },
            modules: vec![ModuleSection {
                name: "test".into(),
                path: dst_module.clone(),
                comment: None,
                read_only: false,
                delegation_allowed: true,
            }],
            delegation: Some(DelegationSection {
                allow_delegated_pull: true,
                allowed_source_hosts: vec![entry.to_string()],
            }),
        })
        .expect("destination config")
    };
    let zoned_config = work.path().join("dst-zoned.toml");
    let alone = link_local.ip().to_string();
    for entry in [
        named.clone(),
        format!("[{named}]"),
        format!("{}%{}", link_local.ip(), link_local.scope_id()),
    ] {
        fs::write(&zoned_config, dst_config(&entry, src_port)).unwrap();
        let mut stopped = Command::new(daemon_bin());
        stopped
            .arg("--config")
            .arg(&zoned_config)
            .env("STATE_DIRECTORY", work.path().join("dst-zoned-state"))
            .stdin(Stdio::null());
        let output = run_with_timeout(stopped, Duration::from_secs(30));
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{entry}: {said}");
        let zone = entry.trim_end_matches(']').rsplit('%').next().unwrap();
        assert!(
            said.contains(&format!(
                "names the interface `{zone}`: an entry names an address, and is matched \
                 whatever interface the address is reached through — an entry cannot limit an \
                 address to one interface. Write the address without its zone: \"{alone}\""
            )),
            "{entry}: {said}"
        );
        assert!(!said.contains("listening on"), "{entry}: {said}");
    }

    // The address alone: a transfer from the source written with its zone
    // lands.
    let destination = spawn_daemon_with_config(work.path(), "dst", &dst_module, &[], |port| {
        dst_config(&alone, port)
    });
    let mut copy = cli_command();
    copy.args(["copy", "--retries", "0"])
        .arg(format!("[{named}]:{src_port}:/test/"))
        .arg(format!("127.0.0.1:{}:/test/in/", destination.port));
    let output = run_with_timeout(copy, Duration::from_secs(60));
    assert!(output.status.success(), "from [{named}]: {output:?}");
    assert_eq!(fs::read(dst_module.join("in/f")).unwrap(), b"by name");
}
