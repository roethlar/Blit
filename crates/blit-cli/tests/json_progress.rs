//! json-progress-not-json: under `--json -p` every line on standard error
//! is one JSON event, on every route — local, push, pull, daemon to daemon
//! — with the same events and the same fields, and each `file_complete`
//! carries the file's own size; standard output is the one document.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

mod common;
use common::{run_with_timeout, DaemonOptions, TestContext};

/// The name, not UTF-8, the fixture holds where the filesystem stores one
/// (Linux): its bytes.
const NOT_TEXT: &[u8] = b"not\xfftext.bin";

/// Whether this system's filesystem stores a name that is not UTF-8.
fn stores_names_that_are_not_text() -> bool {
    cfg!(all(unix, not(target_os = "macos")))
}

/// The files of the fixture and their sizes; one name holds a line break
/// on Unix, which a JSON string escapes, and one is not UTF-8 where that can
/// be stored.
fn fixture(dir: &Path) -> BTreeMap<String, u64> {
    fs::create_dir_all(dir.join("sub")).expect("mkdir");
    let mut files = BTreeMap::new();
    let mut names: Vec<String> = (1..=6).map(|n| format!("f{n}.bin")).collect();
    names.push("sub/deep.bin".into());
    if cfg!(unix) {
        names.push("nl\nname.bin".into());
    }
    for (n, name) in names.into_iter().enumerate() {
        let size = 1000 * (n as u64 + 1) + 7;
        fs::write(dir.join(&name), vec![b'x'; size as usize]).expect("a file");
        files.insert(name, size);
    }
    #[cfg(unix)]
    if stores_names_that_are_not_text() {
        use std::os::unix::ffi::OsStrExt;
        fs::write(
            dir.join(std::ffi::OsStr::from_bytes(NOT_TEXT)),
            vec![b'x'; 99],
        )
        .expect("a name that is not text");
        files.insert(String::from_utf8_lossy(NOT_TEXT).into_owned(), 99);
    }
    files
}

/// Every line of standard error, each a JSON object with an `event`.
fn events(route: &str, output: &Output) -> Vec<serde_json::Value> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{route}: {output:?}");
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_else(|error| {
        panic!("{route}: stdout is not one document ({error}): {output:?}")
    });
    stderr
        .lines()
        .map(|line| {
            let event: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|_| panic!("{route}: a line that is not JSON: {line:?}\n{stderr}"));
            assert!(event["event"].is_string(), "{route}: no event: {line}");
            event
        })
        .collect()
}

/// The fields each event has, by its name — the same on every route.
fn fields_of(event: &serde_json::Value) -> Vec<String> {
    let mut fields: Vec<String> = event
        .as_object()
        .expect("an object")
        .keys()
        .cloned()
        .collect();
    fields.sort();
    fields
}

fn assert_events(
    route: &str,
    events: &[serde_json::Value],
    files: Option<&BTreeMap<String, u64>>,
    counted: &str,
) {
    let shapes: [(&str, &[&str]); 4] = [
        ("manifest", &["event", "total_files"]),
        (
            "progress",
            &[
                "avg_bytes_sec",
                "bytes_copied",
                "counted",
                "current_bytes_sec",
                "event",
                "files",
                "total_files",
            ],
        ),
        ("file_complete", &["event", "path", "size"]),
        (
            "final",
            &[
                "avg_bytes_sec",
                "counted",
                "event",
                "files_transferred",
                "total_bytes",
            ],
        ),
    ];
    for event in events {
        let name = event["event"].as_str().expect("a name");
        let shape = shapes
            .iter()
            .find(|(known, _)| *known == name)
            .unwrap_or_else(|| panic!("{route}: an event of no known kind: {event}"));
        let mut fields = fields_of(event);
        // A name that is not text carries its bytes, an array, as the
        // summary's `failures` and `clashes` do — one fact, one form.
        if name == "file_complete" && event["bytes"].is_array() {
            assert_eq!(
                event["bytes"],
                serde_json::json!(NOT_TEXT),
                "{route}: {event}"
            );
            fields.retain(|field| field != "bytes");
        }
        assert_eq!(fields, shape.1, "{route}: {event}");
        // remote-progress-counts-sent: what the counts are of.
        if name == "progress" || name == "final" {
            assert_eq!(event["counted"], counted, "{route}: {event}");
        }
    }
    assert!(
        events.iter().any(|event| event["event"] == "final"),
        "{route}: no final event: {events:#?}"
    );
    if let Some(files) = files {
        let completed: BTreeMap<String, u64> = events
            .iter()
            .filter(|event| event["event"] == "file_complete")
            .map(|event| {
                (
                    event["path"].as_str().expect("path").to_string(),
                    event["size"].as_u64().expect("its size"),
                )
            })
            .collect();
        assert_eq!(&completed, files, "{route}: each file by its own size");
        if stores_names_that_are_not_text() {
            let not_text = String::from_utf8_lossy(NOT_TEXT);
            assert!(
                events.iter().any(|event| event["event"] == "file_complete"
                    && event["path"] == not_text.as_ref()
                    && event["bytes"] == serde_json::json!(NOT_TEXT)),
                "{route}: a name that is not text by its bytes: {events:#?}"
            );
        }
    }
}

fn json_copy(ctx: &TestContext, source: &str, destination: &str) -> Output {
    let mut cmd = ctx.cli();
    cmd.args(["copy", "--json", "-p", source, destination]);
    run_with_timeout(cmd, Duration::from_secs(120))
}

#[test]
fn json_progress_is_json_lines_on_every_route() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    let files = fixture(&src);

    let local = json_copy(
        &ctx,
        &format!("{}/", src.display()),
        &format!("{}/", ctx.workspace.join("local").display()),
    );
    assert_events("local", &events("local", &local), Some(&files), "landed");

    let push = json_copy(
        &ctx,
        &format!("{}/", src.display()),
        &format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port),
    );
    assert_events("push", &events("push", &push), Some(&files), "sent");

    let pull = json_copy(
        &ctx,
        &format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port),
        &format!("{}/", ctx.workspace.join("pulled").display()),
    );
    assert_events("pull", &events("pull", &pull), Some(&files), "landed");

    // Daemon to daemon: the same events — but no file_complete, for the
    // destination daemon tells this machine no file.
    let second = ctx.spawn_second_daemon(
        "json_b",
        &DaemonOptions {
            delegation: true,
            ..Default::default()
        },
    );
    let delegated = json_copy(
        &ctx,
        &format!("127.0.0.1:{}:/test/pushed/", ctx.daemon_port),
        &format!("127.0.0.1:{}:/test/d2d/", second.port),
    );
    let delegated = events("daemon to daemon", &delegated);
    assert_events("daemon to daemon", &delegated, None, "landed");
}
