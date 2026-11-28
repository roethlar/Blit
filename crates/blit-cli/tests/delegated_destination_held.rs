//! TREE_FIDELITY D12 (slice 2), through the real binaries: a daemon pulling
//! from another daemon holds its destination where its check judged it, and
//! writes beneath that hold.
//!
//! The destination daemon judges the destination against its module and
//! then connects to the source. Here the source is reached through a relay
//! that holds that connection until the destination's path has been given
//! to something else — a link out of the module, or another directory — so
//! the exchange falls between the destination's check and its first write,
//! every time. Measured before the hold: the whole tree was written through
//! the link, outside the module, or into the other directory, and the copy
//! said it had succeeded.
#![cfg(unix)]

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

mod common;
use common::{run_with_timeout, DaemonOptions, TestContext};

/// A relay on the loopback to `target`: its first connection waits, once
/// accepted, until `release` is sent — `accepted` is told when it arrives —
/// and every connection is then carried both ways.
fn holding_relay(target: u16) -> (u16, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the relay");
    let port = listener.local_addr().expect("relay address").port();
    let (accepted_tx, accepted) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut first = true;
        for inbound in listener.incoming() {
            let Ok(inbound) = inbound else { return };
            if first {
                first = false;
                let _ = accepted_tx.send(());
                if released.recv_timeout(Duration::from_secs(60)).is_err() {
                    return;
                }
            }
            let Ok(outbound) = TcpStream::connect(("127.0.0.1", target)) else {
                return;
            };
            carry(inbound, outbound);
        }
    });
    (port, accepted, release)
}

/// Bytes carried each way between `a` and `b` until either closes.
fn carry(a: TcpStream, b: TcpStream) {
    let pump = |mut from: TcpStream, mut to: TcpStream| {
        std::thread::spawn(move || {
            let mut buffer = [0u8; 64 * 1024];
            loop {
                match from.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if to.write_all(&buffer[..read]).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
    };
    let (a2, b2) = (a.try_clone().expect("clone"), b.try_clone().expect("clone"));
    pump(a, b2);
    pump(b, a2);
}

/// Every entry below `root`, links not followed.
fn entries(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).expect("read a directory") {
            let path = entry.expect("an entry").path();
            if fs::symlink_metadata(&path).is_ok_and(|found| found.is_dir()) {
                pending.push(path.clone());
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

/// `blit copy A:/test/src/ B:/test/<dst>/` — B pulling from A through the
/// holding relay — and, once B has judged its destination and dialled the
/// source, that destination's path given a link to `outside`, or another
/// directory: nothing is written outside B's module, nothing into what took
/// the path, and nothing anywhere in B's module but beneath the directory B
/// held.
#[test]
fn a_daemon_pulling_from_another_writes_beneath_the_destination_it_held() {
    let ctx = TestContext::new();
    let b = ctx.spawn_second_daemon(
        "b",
        &DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    let src = ctx.module_dir.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("f.txt"), b"inside").unwrap();
    fs::write(src.join("sub/g.txt"), b"below").unwrap();
    for a_link in [false, true] {
        let case = if a_link {
            "a link out"
        } else {
            "another directory"
        };
        let name = if a_link { "dst-link" } else { "dst-dir" };
        let at = b.module_dir.join(name);
        let saved = b.module_dir.join(format!("{name}.saved"));
        fs::create_dir_all(&at).unwrap();
        let outside = ctx.workspace.join(format!("outside-{name}"));
        fs::create_dir_all(&outside).unwrap();

        let (relay, accepted, release) = holding_relay(ctx.daemon_port);
        let mut copy = ctx.cli();
        // One pass: a retry is a run of its own, judged afresh — into a
        // directory put at the path, it rightly writes there.
        copy.arg("copy")
            .arg("--yes")
            .arg("--retries")
            .arg("0")
            .arg(format!("127.0.0.1:{relay}:/test/src/"))
            .arg(format!("127.0.0.1:{}:/test/{name}/", b.port));
        let ran = std::thread::spawn(move || run_with_timeout(copy, Duration::from_secs(90)));

        // B has judged its destination and is reaching for the source: the
        // destination's path is given to something else.
        accepted
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("{case}: the destination never reached for the source"));
        fs::rename(&at, &saved).unwrap();
        if a_link {
            std::os::unix::fs::symlink(&outside, &at).unwrap();
        } else {
            fs::create_dir(&at).unwrap();
        }
        release.send(()).expect("release the relay");
        let output = ran.join().expect("the copy ran");
        let said = format!(
            "{case}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing is written outside the module: {said}"
        );
        if !a_link {
            assert_eq!(
                fs::read_dir(&at).unwrap().count(),
                0,
                "nothing in the directory put at its path: {said}"
            );
        }
        // Every file in B's module lies beneath a directory B held.
        let strays: Vec<PathBuf> = entries(&b.module_dir)
            .into_iter()
            .filter(|entry| fs::symlink_metadata(entry).is_ok_and(|found| found.is_file()))
            .filter(|entry| {
                !entry
                    .strip_prefix(&b.module_dir)
                    .ok()
                    .and_then(|below| below.components().next())
                    .is_some_and(|top| top.as_os_str().to_string_lossy().ends_with(".saved"))
            })
            .collect();
        assert!(
            strays.is_empty(),
            "nothing in the module but beneath the directory held: {strays:?}\n{said}"
        );
    }
}
