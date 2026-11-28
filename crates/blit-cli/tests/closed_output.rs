//! closed-output-endings, with the real binaries: a command whose output
//! nobody reads any more ends one way — quietly, with status 141, as the
//! system's own tools end there (a shell reports a command the broken-pipe
//! signal ended as 128 + 13) — and a transfer loses nothing of its run to
//! it: its work is done, its record is written, and the record is written
//! before its summary.
//!
//! The commands used to end five ways there: a crash report and exit 101
//! (`copy`, `copy --json`, `find --json`, `list-modules`, `check`,
//! `completions`, `profile`, `diagnostics dump`), `Error: Broken pipe` and
//! exit 1 (`jobs list`, `du`, `df`, `jobs log`), exit 141 (`find`) and
//! exit 0 (`ls`, `--help`); and a local transfer that crashed so was
//! missing from `blit jobs list`, though its files had landed.
//!
//! Unix: the reader is a pipe whose reading end is closed before the
//! command starts, so its first write finds nobody — no race. Windows has
//! no broken-pipe signal; there a write to such a pipe fails with the error
//! the standard library also names `BrokenPipe`, and the program's rule is
//! the same, but this file is not run there (the shape of that failure is
//! read, not measured).
#![cfg(unix)]

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wait_timeout::ChildExt as _;

mod common;
use common::TestContext;

fn write(root: &Path, rel: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("{rel}\n")).unwrap();
}

fn slashed(path: &Path) -> String {
    format!("{}/", path.display())
}

/// `blit <args>`, its standard output a pipe nobody will read: the status
/// it ends with and what it said on standard error.
fn unread(ctx: &TestContext, args: &[&str]) -> (Option<i32>, String) {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let mut command = Command::new(&ctx.cli_bin);
    command
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn blit");
    drop(command);
    let mut stderr = child.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let status = match child.wait_timeout(Duration::from_secs(120)).unwrap() {
        Some(status) => status,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("blit {args:?} did not end\n{}", said.join().unwrap());
        }
    };
    (status.code(), said.join().unwrap())
}

/// `blit <args>`, read as usual.
fn read(ctx: &TestContext, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(&ctx.cli_bin);
    command
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(Stdio::null());
    common::run_with_timeout(command, Duration::from_secs(120))
}

/// The runs `blit jobs list --json` lists.
fn runs(ctx: &TestContext) -> Vec<serde_json::Value> {
    let listed = read(ctx, &["jobs", "list", "--json"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let listing: serde_json::Value =
        serde_json::from_slice(&listed.stdout).expect("jobs list --json is one document");
    listing["jobs"].as_array().expect("jobs").clone()
}

/// The run whose source is `source`, as `blit jobs list --json` lists it.
fn run_of(ctx: &TestContext, source: &str) -> Option<serde_json::Value> {
    runs(ctx)
        .into_iter()
        .find(|run| run["source"].as_str().is_some_and(|s| s.contains(source)))
}

/// Every command ends the same quiet way when nobody reads its output:
/// status 141, no crash report, no error text — whatever it is.
#[test]
fn every_command_ends_quietly_with_141_when_nobody_reads_it() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    write(&src, "a.txt");
    write(&src, "sub/b.txt");
    write(&ctx.module_dir, "tree/a.txt");
    write(&ctx.module_dir, "tree/sub/b.txt");
    let host = format!("127.0.0.1:{}", ctx.daemon_port);
    let tree = format!("{host}:/test/tree");
    let (dst, json_dst) = (ctx.workspace.join("dst"), ctx.workspace.join("json-dst"));
    let pushed = format!("{host}:/test/pushed/");

    let mut cases: Vec<(&str, Vec<String>)> = vec![
        ("copy", vec!["copy".into(), slashed(&src), slashed(&dst)]),
        (
            "copy --json",
            vec![
                "copy".into(),
                "--json".into(),
                slashed(&src),
                slashed(&json_dst),
            ],
        ),
        (
            "copy, a push",
            vec!["copy".into(), slashed(&src), pushed.clone()],
        ),
        ("check", vec!["check".into(), slashed(&src), slashed(&dst)]),
        ("find", vec!["find".into(), tree.clone()]),
        (
            "find --json",
            vec!["find".into(), "--json".into(), tree.clone()],
        ),
        ("ls", vec!["ls".into(), format!("{tree}/")]),
        ("ls -l", vec!["ls".into(), "-l".into(), format!("{tree}/")]),
        ("du", vec!["du".into(), tree.clone()]),
        ("df", vec!["df".into(), tree.clone()]),
        ("list-modules", vec!["list-modules".into(), host.clone()]),
        (
            "completions shell bash",
            vec!["completions".into(), "shell".into(), "bash".into()],
        ),
        (
            "completions remote",
            vec![
                "completions".into(),
                "remote".into(),
                format!("{host}:/test/"),
            ],
        ),
        ("profile", vec!["profile".into()]),
        (
            "diagnostics dump",
            vec![
                "diagnostics".into(),
                "dump".into(),
                slashed(&src),
                slashed(&dst),
            ],
        ),
        ("jobs list", vec!["jobs".into(), "list".into()]),
        (
            "jobs list --json",
            vec!["jobs".into(), "list".into(), "--json".into()],
        ),
        (
            "jobs list HOST",
            vec!["jobs".into(), "list".into(), host.clone()],
        ),
        ("--help", vec!["--help".into()]),
        ("--version", vec!["--version".into()]),
    ];
    // And a job's log, once a run has been kept.
    let mut ran = Vec::new();
    for (what, args) in cases.drain(..) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ran.push((what.to_string(), unread(&ctx, &args)));
    }
    let run_id = run_of(&ctx, &src.display().to_string()).expect("the copy's run is listed")
        ["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    ran.push((
        "jobs log".to_string(),
        unread(&ctx, &["jobs", "log", &run_id]),
    ));

    let mut wrong = Vec::new();
    for (what, (code, said)) in &ran {
        let loud = ["panicked", "Broken pipe", "Error", "error"]
            .iter()
            .any(|word| said.contains(word));
        if *code != Some(141) || loud {
            wrong.push(format!("{what}: exit {code:?}\n{said}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n---\n"));

    // The transfers did their work all the same.
    for landed in [&dst, &json_dst, &ctx.module_dir.join("pushed")] {
        assert!(
            landed.join("a.txt").exists() && landed.join("sub/b.txt").exists(),
            "{}",
            landed.display()
        );
    }
}

/// A transfer whose output closes while it goes finishes its work and its
/// record: here a push whose `-v` names the files as they land, into a
/// reader that has gone. It used to crash at its first name, and a local
/// run that crashed so was missing from `blit jobs list` — no record, and
/// `blit jobs retry` said there was no such job.
#[test]
fn a_transfer_unread_finishes_its_work_and_its_record() {
    let ctx = TestContext::new();
    for (what, src, destination) in [
        (
            "local",
            ctx.workspace.join("local-src"),
            slashed(&ctx.workspace.join("local-dst")),
        ),
        (
            "push",
            ctx.workspace.join("push-src"),
            format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port),
        ),
    ] {
        for n in 0..40 {
            write(&src, &format!("d{}/f{n:02}.txt", n % 4));
        }
        let (code, said) = unread(&ctx, &["copy", "-v", &slashed(&src), &destination]);
        assert_eq!(code, Some(141), "{what}\n{said}");
        assert!(!said.contains("panicked"), "{what}\n{said}");
        let run = run_of(&ctx, &src.display().to_string())
            .unwrap_or_else(|| panic!("{what}: the run is listed\n{said}"));
        assert_eq!(run["state"], "finished", "{what}: {run}");
        assert_eq!(run["outcome"], "ok", "{what}: {run}");
        assert_eq!(run["files_copied"], 40, "{what}: {run}");
        // And it is a job that can be retried: one that failed no files
        // says so, and does nothing.
        let retried = read(&ctx, &["jobs", "retry", run["run_id"].as_str().unwrap()]);
        assert!(
            retried.status.success()
                && String::from_utf8_lossy(&retried.stdout).contains("failed no files"),
            "{what}: {}{}",
            String::from_utf8_lossy(&retried.stdout),
            String::from_utf8_lossy(&retried.stderr)
        );
    }
    let landed =
        |root: &Path| (0..40).all(|n| root.join(format!("d{}/f{n:02}.txt", n % 4)).exists());
    assert!(landed(&ctx.workspace.join("local-dst")));
    assert!(landed(&ctx.module_dir.join("pushed")));
}

/// A pipe already as full as it holds: the next write to it waits until
/// something is read.
fn full_pipe() -> (std::io::PipeReader, std::io::PipeWriter) {
    let (reader, mut writer) = std::io::pipe().expect("a pipe");
    let fd = writer.as_raw_fd();
    // SAFETY: fcntl on a descriptor this function owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0);
    // SAFETY: as above.
    assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0);
    for chunk in [&[b'.'; 4096][..], &b"."[..]] {
        loop {
            match writer.write(chunk) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("filling the pipe: {error}"),
            }
        }
    }
    // SAFETY: as above; the command is given the pipe blocking, as a
    // reader that is slow to read gives it.
    assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } >= 0);
    (reader, writer)
}

/// The run's record is written before its summary: once the summary can
/// be seen, the run is listed, finished. The command's output here is a
/// pipe that is full, so its first write waits — and its first write is
/// its summary. The record was written after the summary: a summary seen
/// before then told of a run `blit jobs list` did not show finished, and
/// one that could not be written lost the record with it.
#[test]
fn the_runs_record_is_written_before_its_summary() {
    let ctx = TestContext::new();
    let (src, dst) = (ctx.workspace.join("src"), ctx.workspace.join("dst"));
    write(&src, "a.txt");
    write(&src, "sub/b.txt");
    let (mut reader, writer) = full_pipe();
    let mut command = Command::new(&ctx.cli_bin);
    command
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(["copy", &slashed(&src), &slashed(&dst)])
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn blit copy");
    drop(command);
    let mut stderr = child.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    // While its summary waits to be written, its run is finished.
    let asked = Instant::now();
    let finished = loop {
        match run_of(&ctx, &src.display().to_string()) {
            Some(run) if run["state"] == "finished" => break Some(run),
            _ if asked.elapsed() > Duration::from_secs(20) => break None,
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    };

    // Then the reader reads.
    let mut shown = Vec::new();
    reader.read_to_end(&mut shown).unwrap();
    let status = child.wait().unwrap();
    let said = said.join().unwrap();
    let shown = String::from_utf8_lossy(&shown);
    assert!(status.success(), "{said}");
    assert!(shown.contains("Copy complete"), "{shown}");
    let finished = finished.unwrap_or_else(|| {
        panic!("the run was not finished while its summary waited to be written\n{said}")
    });
    assert_eq!(finished["outcome"], "ok", "{finished}");
}
