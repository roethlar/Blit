//! dest-link-out-ends-run: one destination name that is a link out of the
//! destination — or one that cannot be looked up — fails as that entry, and
//! every other entry is copied. Through the real binaries, on every route:
//! local, a push to a daemon, a pull from one, and daemon to daemon.
//!
//! Measured before the fix: `blit copy src/ dst/` with `dst/f.txt` a link
//! to a file outside `dst` exited 1, `session PROTOCOL_VIOLATION: manifest
//! path 'f.txt' escapes the destination root`, and `g.txt`, which has
//! nothing wrong with it, was not copied; with `dst/entry` a chain of 43
//! links, the same, and `other` was never copied.
//!
//! Nothing outside the destination is touched: the link stays a link, what
//! it leads to keeps its bytes, and nothing is written into a directory a
//! link leads to.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

mod common;
use common::{cli_command, run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

const EXIT_PARTIAL_FAILURE: i32 = 2;

/// The three ends a route can be made of: this machine's paths, daemon A's
/// module and daemon B's (B pulls from A for a daemon-to-daemon run).
struct Routes {
    ctx: TestContext,
    b: SpawnedDaemon,
}

impl Routes {
    fn new() -> Self {
        let ctx = TestContext::new();
        let b = ctx.spawn_second_daemon(
            "b",
            &DaemonOptions {
                delegation: true,
                ..Default::default()
            },
        );
        Self { ctx, b }
    }

    /// The source tree and destination of `route` for a case named `case`
    /// — where each is on disk, and how the command names it — and a
    /// directory outside every module and destination, for what a link
    /// leads to.
    fn ends(&self, route: &str, case: &str) -> (PathBuf, String, PathBuf, String, PathBuf) {
        let local = self.ctx.workspace.join("local");
        let a = &self.ctx.module_dir;
        let b = &self.b.module_dir;
        let at_a = |name: &str| format!("127.0.0.1:{}:/test/{name}/", self.ctx.daemon_port);
        let at_b = |name: &str| format!("127.0.0.1:{}:/test/{name}/", self.b.port);
        let slug = route.replace(' ', "-");
        let src = format!("{case}-{slug}-src");
        let dst = format!("{case}-{slug}-dst");
        let outside = self.ctx.workspace.join(format!("outside-{case}-{slug}"));
        fs::create_dir_all(&outside).unwrap();
        let on_disk =
            |root: &Path, name: &str| (root.join(name), format!("{}/", root.join(name).display()));
        let (s, sn, d, dn) = match route {
            "local" => {
                let (s, sn) = on_disk(&local, &src);
                let (d, dn) = on_disk(&local, &dst);
                (s, sn, d, dn)
            }
            "push" => {
                let (s, sn) = on_disk(&local, &src);
                (s, sn, a.join(&dst), at_a(&dst))
            }
            "pull" => {
                let (d, dn) = on_disk(&local, &dst);
                (a.join(&src), at_a(&src), d, dn)
            }
            "daemon to daemon" => (a.join(&src), at_a(&src), b.join(&dst), at_b(&dst)),
            other => panic!("no route {other}"),
        };
        fs::create_dir_all(&s).unwrap();
        fs::create_dir_all(&d).unwrap();
        (s, sn, d, dn, outside)
    }
}

const ROUTES: [&str; 4] = ["local", "push", "pull", "daemon to daemon"];

fn blit(args: &[&str]) -> Output {
    let mut cmd = cli_command();
    cmd.args(args);
    run_with_timeout(cmd, Duration::from_secs(120))
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json_of(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("no JSON summary ({err}):\n{}", said(output)))
}

/// The failed entries a `--json` summary names, by their paths, with what
/// each says.
fn failures(summary: &serde_json::Value) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = summary["failures"]
        .as_array()
        .expect("a failures list")
        .iter()
        .map(|failure| {
            (
                failure["relative_path"].as_str().unwrap().to_string(),
                failure["reason"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    found.sort();
    found
}

/// The source: `f.txt`, `g.txt`, `sub/h.txt` and `linked/i.txt`. The
/// destination: `f.txt` a link to a file outside it, `linked` a link to a
/// directory outside it. Returns what the links lead to.
fn plant_links_out(src: &Path, dst: &Path, outside: &Path) -> (PathBuf, PathBuf) {
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(src.join("linked")).unwrap();
    fs::write(src.join("f.txt"), b"from the source").unwrap();
    fs::write(src.join("g.txt"), b"nothing wrong with it").unwrap();
    fs::write(src.join("sub/h.txt"), b"h").unwrap();
    fs::write(src.join("linked/i.txt"), b"i").unwrap();
    let target = outside.join("target.txt");
    fs::write(&target, b"outside, untouched").unwrap();
    let dir = outside.join("dir");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("keep.txt"), b"keep").unwrap();
    symlink(&target, dst.join("f.txt")).unwrap();
    symlink(&dir, dst.join("linked")).unwrap();
    (target, dir)
}

/// What every run over [`plant_links_out`]'s trees must leave: exit 2, the
/// two entries the links stand in the way of failed by their names, in an
/// operator's words; every other entry copied; the links links still, and
/// nothing outside the destination touched.
fn assert_links_out_failed_alone(
    what: &str,
    output: &Output,
    dst: &Path,
    (target, dir): (&Path, &Path),
) -> serde_json::Value {
    assert_eq!(
        output.status.code(),
        Some(EXIT_PARTIAL_FAILURE),
        "{what}: {}",
        said(output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("PROTOCOL_VIOLATION"), "{what}: {stderr}");
    let summary = json_of(output);
    // TREE_FIDELITY slice 3: and the directory `linked` the source carries,
    // whose place the link out stands in too — three entries.
    assert_eq!(summary["files_failed"], 3, "{what}: {summary}");
    let failed = failures(&summary);
    assert_eq!(
        failed
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["f.txt", "linked", "linked/i.txt"],
        "{what}: {summary}"
    );
    assert!(
        failed[0]
            .1
            .contains("`f.txt` at the destination is a link that leads outside the destination"),
        "{what}: the words say what stands in the way: {summary}"
    );
    for at in [1, 2] {
        assert!(
            failed[at].1.contains(
                "`linked` at the destination is a link that leads outside the destination"
            ),
            "{what}: {summary}"
        );
    }
    assert_eq!(
        fs::read(dst.join("g.txt")).unwrap(),
        b"nothing wrong with it",
        "{what}: the rest is copied"
    );
    assert_eq!(fs::read(dst.join("sub/h.txt")).unwrap(), b"h", "{what}");
    for (name, leads_to) in [("f.txt", target), ("linked", dir)] {
        let link = dst.join(name);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{what}: {name} is a link still"
        );
        assert_eq!(fs::read_link(&link).unwrap(), leads_to, "{what}: {name}");
    }
    assert_eq!(
        fs::read(target).unwrap(),
        b"outside, untouched",
        "{what}: nothing is written through the link"
    );
    let mut in_dir: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    in_dir.sort();
    assert_eq!(
        in_dir,
        ["keep.txt"],
        "{what}: nothing is written where `linked` leads"
    );
    summary
}

#[test]
fn a_link_out_of_the_destination_fails_alone_on_every_route() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named, outside) = routes.ends(route, "copy");
        let (target, dir) = plant_links_out(&src, &dst, &outside);
        let output = blit(&["copy", "--json", "--retries", "0", &src_named, &dst_named]);
        assert_links_out_failed_alone(route, &output, &dst, (&target, &dir));
    }
}

#[test]
fn a_link_out_of_the_destination_fails_alone_under_resume_on_every_route() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named, outside) = routes.ends(route, "resume");
        let (target, dir) = plant_links_out(&src, &dst, &outside);
        // A partial at a healthy name, for the resume to have one to use.
        fs::write(dst.join("g.txt"), b"nothing wrong").unwrap();
        let output = blit(&[
            "copy",
            "--resume",
            "--json",
            "--retries",
            "0",
            &src_named,
            &dst_named,
        ]);
        assert_links_out_failed_alone(
            &format!("{route}, --resume"),
            &output,
            &dst,
            (&target, &dir),
        );
    }
}

/// `mirror`: the entries the links stand in the way of fail as themselves;
/// the links are kept — they stand at names the source has, and a failed
/// entry shields its place — and what they lead to is not touched; the
/// rest is mirrored, a destination entry the source does not have deleted.
#[test]
fn a_mirror_keeps_a_link_out_and_what_it_leads_to_and_mirrors_the_rest() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named, outside) = routes.ends(route, "mirror");
        let (target, dir) = plant_links_out(&src, &dst, &outside);
        fs::write(dst.join("stale.txt"), b"not in the source").unwrap();
        let output = blit(&[
            "mirror",
            "--yes",
            "--json",
            "--retries",
            "0",
            &src_named,
            &dst_named,
        ]);
        let what = format!("{route}, mirror");
        assert_links_out_failed_alone(&what, &output, &dst, (&target, &dir));
        assert!(
            !dst.join("stale.txt").exists(),
            "{what}: the mirror deletes what the source does not have: {}",
            said(&output)
        );
    }
}

/// A name at the destination that cannot be looked up — a chain of 43
/// links, more than the system follows — fails as itself: whether it stays
/// inside cannot be told. Nothing of the chain is touched.
#[test]
fn a_name_that_cannot_be_looked_up_fails_alone_on_every_route() {
    let routes = Routes::new();
    for route in ROUTES {
        let (src, src_named, dst, dst_named, outside) = routes.ends(route, "loop");
        fs::write(src.join("entry"), b"from the source").unwrap();
        fs::write(src.join("other"), b"other").unwrap();
        let chain = outside.join("chain");
        fs::create_dir_all(&chain).unwrap();
        let end = chain.join("end");
        fs::write(&end, b"the chain's end").unwrap();
        // entry -> l1 -> l2 -> ... -> l43 -> end
        symlink(&end, chain.join("l43")).unwrap();
        for link in (1..43).rev() {
            symlink(
                chain.join(format!("l{}", link + 1)),
                chain.join(format!("l{link}")),
            )
            .unwrap();
        }
        symlink(chain.join("l1"), dst.join("entry")).unwrap();

        let output = blit(&["copy", "--json", "--retries", "0", &src_named, &dst_named]);
        assert_eq!(
            output.status.code(),
            Some(EXIT_PARTIAL_FAILURE),
            "{route}: {}",
            said(&output)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("PROTOCOL_VIOLATION"), "{route}: {stderr}");
        let summary = json_of(&output);
        let failed = failures(&summary);
        assert_eq!(
            failed
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            ["entry"],
            "{route}: {summary}"
        );
        assert!(
            failed[0]
                .1
                .contains("`entry` at the destination cannot be looked up"),
            "{route}: {summary}"
        );
        assert_eq!(fs::read(dst.join("other")).unwrap(), b"other", "{route}");
        assert_eq!(
            fs::read_link(dst.join("entry")).unwrap(),
            chain.join("l1"),
            "{route}: the link is a link still"
        );
        assert_eq!(fs::read(&end).unwrap(), b"the chain's end", "{route}");
    }
}
