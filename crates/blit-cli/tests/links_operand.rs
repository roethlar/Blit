//! TREE_FIDELITY D3, AC-2 (`tf-5e`): the source operand that is itself a
//! symbolic link, with the real binaries on each of the four routes — local,
//! a push to a daemon, a pull from one, daemon to daemon.
//!
//! `copy link dst/` — the operand a link with nothing after it — makes the
//! link itself at the destination, holding the source's target byte for
//! byte, dangling or not, wherever it points; the destination is named as a
//! single file's is (`dst/` → `dst/link`; a name not there is the link).
//! `copy link/ dst/` copies what it points to, as `cp` and `rsync` read it.
//! `move link dst/` moves the link itself; `move link/ dst/` is refused on
//! every route before anything is copied, whatever the link points to.
//!
//! Before, `copy link dst/` copied what the link pointed to (a directory's
//! contents as `dst/link/…`; a link to a file said "Source is empty"; a
//! dangling one failed, exit 1), and `move link dst/` was refused.
//!
//! Links are made on Linux destinations only (D12), so these guards run
//! there.
#![cfg(target_os = "linux")]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use common::{run_with_timeout, DaemonOptions, SpawnedDaemon, TestContext};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonToDaemon,
}

const ROUTES: [Route; 4] = [
    Route::Local,
    Route::Push,
    Route::Pull,
    Route::DaemonToDaemon,
];

/// One route's two ends.
struct Rig {
    route: Route,
    config_dir: PathBuf,
    src_dir: PathBuf,
    dst_dir: PathBuf,
    src_arg: String,
    dst_arg: String,
    _ctx: Option<TestContext>,
    _second: Option<SpawnedDaemon>,
    _tmp: Option<tempfile::TempDir>,
}

impl Rig {
    fn new(route: Route) -> Self {
        let with_slash = |path: &Path| format!("{}/", path.display());
        match route {
            Route::Local => {
                let tmp = tempfile::tempdir().expect("tempdir");
                let config_dir = tmp.path().join("cli-config");
                fs::create_dir_all(&config_dir).unwrap();
                Rig {
                    route,
                    config_dir,
                    src_arg: with_slash(&tmp.path().join("src")),
                    dst_arg: with_slash(&tmp.path().join("dst")),
                    src_dir: tmp.path().join("src"),
                    dst_dir: tmp.path().join("dst"),
                    _ctx: None,
                    _second: None,
                    _tmp: Some(tmp),
                }
            }
            Route::Push => {
                let ctx = TestContext::new();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: with_slash(&ctx.workspace.join("src")),
                    dst_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    src_dir: ctx.workspace.join("src"),
                    dst_dir: ctx.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                }
            }
            Route::Pull => {
                let ctx = TestContext::new();
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: with_slash(&ctx.workspace.join("dst")),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir: ctx.workspace.join("dst"),
                    _ctx: Some(ctx),
                    _second: None,
                    _tmp: None,
                }
            }
            Route::DaemonToDaemon => {
                let ctx = TestContext::new();
                let second = ctx.spawn_second_daemon(
                    "daemon_b",
                    &DaemonOptions {
                        delegation: true,
                        ..Default::default()
                    },
                );
                Rig {
                    route,
                    config_dir: ctx.config_dir.clone(),
                    src_arg: format!("127.0.0.1:{}:/test/", ctx.daemon_port),
                    dst_arg: format!("127.0.0.1:{}:/test/", second.port),
                    src_dir: ctx.module_dir.clone(),
                    dst_dir: second.module_dir.clone(),
                    _ctx: Some(ctx),
                    _second: Some(second),
                    _tmp: None,
                }
            }
        }
    }

    /// The case `name`'s two directories, made empty, and how a command
    /// names what is in each (`{src}link`, `{dst}`).
    fn case(&self, name: &str) -> (PathBuf, PathBuf, String, String) {
        let (src, dst) = (self.src_dir.join(name), self.dst_dir.join(name));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        (
            src,
            dst,
            format!("{}{name}/", self.src_arg),
            format!("{}{name}/", self.dst_arg),
        )
    }

    fn blit(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
    }

    /// `blit VERB --yes --retries 0 [extra] SRC DST`.
    fn run(&self, verb: &str, extra: &[&str], src: &str, dst: &str) -> Output {
        let mut args = vec![verb, "--yes", "--retries", "0"];
        args.extend_from_slice(extra);
        args.push(src);
        args.push(dst);
        self.blit(&args)
    }

    fn said(&self, output: &Output) -> String {
        format!(
            "{:?}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            self.route,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn json(&self, output: &Output) -> serde_json::Value {
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("no JSON summary ({error}): {}", self.said(output)))
    }

    /// The run this machine recorded last, by its ID.
    fn last_run(&self) -> String {
        let listed = self.blit(&["jobs", "list", "--json"]);
        let listing: serde_json::Value = serde_json::from_slice(&listed.stdout)
            .unwrap_or_else(|error| panic!("jobs list ({error}): {}", self.said(&listed)));
        listing["jobs"][0]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("a recorded run: {listing}"))
            .to_string()
    }
}

/// What the link at `path` holds, as bytes; `None` where no link stands.
fn link_at(path: &Path) -> Option<Vec<u8>> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|found| found.file_type().is_symlink())
        .map(|_| fs::read_link(path).unwrap().as_os_str().as_bytes().to_vec())
}

/// Every name below `root`, each with what it is (`d`, `f`, `l`), sorted.
fn tree(root: &Path) -> Vec<(String, char)> {
    let mut found = Vec::new();
    let mut walk = vec![root.to_path_buf()];
    while let Some(at) = walk.pop() {
        let Ok(listing) = fs::read_dir(&at) else {
            continue;
        };
        for entry in listing.flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let shown = path.strip_prefix(root).unwrap().display().to_string();
            if kind.is_dir() {
                found.push((shown, 'd'));
                walk.push(path);
            } else if kind.is_symlink() {
                found.push((shown, 'l'));
            } else {
                found.push((shown, 'f'));
            }
        }
    }
    found.sort();
    found
}

/// Every regular file's bytes below `root`.
fn contents_below(root: &Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    let mut walk = vec![root.to_path_buf()];
    while let Some(at) = walk.pop() {
        let Ok(listing) = fs::read_dir(&at) else {
            continue;
        };
        for entry in listing.flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk.push(entry.path());
            } else if kind.is_file() {
                found.push(fs::read(entry.path()).unwrap());
            }
        }
    }
    found
}

/// The source case: a file, a directory holding a file, and links to the
/// file, to the directory, out of the tree (to `outside`) and to nothing.
fn links_of_every_kind(src: &Path, outside: &Path) {
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("sub/b.txt"), b"b").unwrap();
    symlink("a.txt", src.join("to-file")).unwrap();
    symlink("sub", src.join("to-dir")).unwrap();
    symlink(outside, src.join("out")).unwrap();
    symlink("nothing/here", src.join("dangling")).unwrap();
}

/// A directory outside every tree: a file of its own bytes, which must
/// appear nowhere a transfer writes.
fn outside_of(rig: &Rig) -> (tempfile::TempDir, PathBuf) {
    let _ = rig;
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), b"OUTSIDE-SECRET-BYTES").unwrap();
    (tmp, outside)
}

/// AC-2: `copy link dst/` makes the link itself — to a file, to a directory,
/// out of the tree, to nothing — holding the source's target byte for byte,
/// counted as a link made, nothing else copied; `copy link/ dst/` copies what
/// it points to; copied again there is nothing to do; to a name not there,
/// that name is the link.
#[test]
fn a_link_typed_as_the_source_is_carried_as_the_link_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (_keep, outside) = outside_of(&rig);
        let (src, dst, src_arg, dst_arg) = rig.case("itself");
        links_of_every_kind(&src, &outside);
        for link in ["to-file", "to-dir", "out", "dangling"] {
            let output = rig.run("copy", &["--json"], &format!("{src_arg}{link}"), &dst_arg);
            let what = format!("{link}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(0), "{what}");
            let summary = rig.json(&output);
            assert_eq!(summary["links_made"], 1, "{what}");
            assert_eq!(summary["files_transferred"], 0, "{what}");
            assert_eq!(
                link_at(&dst.join(link)),
                link_at(&src.join(link)),
                "{what}: the link itself, its target byte for byte"
            );
        }
        assert_eq!(
            tree(&dst),
            [
                ("dangling".to_string(), 'l'),
                ("out".to_string(), 'l'),
                ("to-dir".to_string(), 'l'),
                ("to-file".to_string(), 'l'),
            ],
            "{route:?}: the links and nothing they point to"
        );
        assert!(
            !contents_below(&dst).contains(&b"OUTSIDE-SECRET-BYTES".to_vec()),
            "{route:?}: nothing outside is read"
        );

        // Copied again: nothing to do, and the link is the one made.
        let made = fs::symlink_metadata(dst.join("to-dir")).unwrap();
        let again = rig.run("copy", &["--json"], &format!("{src_arg}to-dir"), &dst_arg);
        let what = rig.said(&again);
        assert_eq!(again.status.code(), Some(0), "{what}");
        assert_eq!(rig.json(&again)["links_made"], 0, "{what}");
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(
            fs::symlink_metadata(dst.join("to-dir")).unwrap().ino(),
            made.ino(),
            "{what}: nothing replaced"
        );

        // To a name not there: that name is the link, as a file's is.
        let renamed = rig.run(
            "copy",
            &[],
            &format!("{src_arg}to-file"),
            &format!("{dst_arg}renamed"),
        );
        assert_eq!(renamed.status.code(), Some(0), "{}", rig.said(&renamed));
        assert_eq!(link_at(&dst.join("renamed")), Some(b"a.txt".to_vec()));

        // `link/`: what it points to, as cp and rsync read it.
        let through = rig.run(
            "copy",
            &[],
            &format!("{src_arg}to-dir/"),
            &format!("{dst_arg}contents/"),
        );
        let what = rig.said(&through);
        assert_eq!(through.status.code(), Some(0), "{what}");
        assert_eq!(
            fs::read(dst.join("contents/b.txt")).unwrap(),
            b"b",
            "{what}"
        );
        assert!(link_at(&dst.join("contents")).is_none(), "{what}");
    }
}

/// D7 for the link made AS the destination's root: a link standing there
/// that holds another target is replaced — also one that leads, at the
/// destination, to a directory holding files, which are untouched; a file
/// standing there is replaced by the link; a directory standing there is not
/// — the entry fails, exit 2, and the directory is kept with what it holds.
#[test]
fn what_stands_at_the_links_name_at_the_destination_is_replaced_or_kept() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (_keep, outside) = outside_of(&rig);
        let (src, dst, src_arg, dst_arg) = rig.case("standing");
        links_of_every_kind(&src, &outside);
        // A link of another target, dangling there.
        symlink("elsewhere", dst.join("to-file")).unwrap();
        // A link of another target leading to a directory that holds a file.
        fs::create_dir_all(dst.join("real")).unwrap();
        fs::write(dst.join("real/keep.txt"), b"kept").unwrap();
        symlink("real", dst.join("to-dir")).unwrap();
        // A file.
        fs::write(dst.join("out"), b"a file in the way").unwrap();
        // A directory holding a file.
        fs::create_dir_all(dst.join("dangling")).unwrap();
        fs::write(dst.join("dangling/inside.txt"), b"inside").unwrap();

        for (link, exit, made) in [
            ("to-file", 0, 1),
            ("to-dir", 0, 1),
            ("out", 0, 1),
            ("dangling", 2, 0),
        ] {
            let output = rig.run("copy", &["--json"], &format!("{src_arg}{link}"), &dst_arg);
            let what = format!("{link}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(exit), "{what}");
            assert_eq!(rig.json(&output)["links_made"], made, "{what}");
            if exit == 0 {
                assert_eq!(link_at(&dst.join(link)), link_at(&src.join(link)), "{what}");
            }
        }
        assert_eq!(
            fs::read(dst.join("real/keep.txt")).unwrap(),
            b"kept",
            "{route:?}: what the replaced link led to is untouched"
        );
        assert_eq!(
            fs::read(dst.join("dangling/inside.txt")).unwrap(),
            b"inside",
            "{route:?}: the directory in the way is kept with what it holds"
        );
    }
}

/// D10 for the link made AS the root: a `mirror` of it plans and removes
/// nothing through it — the destination's link leading to a directory that
/// holds files: copied again, nothing to do and those files kept; of another
/// target, the link replaced and those files kept. Planned beneath the link,
/// every file the directory held was the source's to remove.
#[test]
fn a_mirror_of_a_link_typed_as_the_source_removes_nothing_through_it() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("mirrored");
        symlink("real", src.join("album")).unwrap();
        symlink("other", src.join("retargeted")).unwrap();
        fs::create_dir_all(dst.join("real/deep")).unwrap();
        fs::write(dst.join("real/keep.txt"), b"kept").unwrap();
        fs::write(dst.join("real/deep/also.txt"), b"also").unwrap();
        symlink("real", dst.join("album")).unwrap();
        symlink("real", dst.join("retargeted")).unwrap();
        for (link, made) in [("album", 0), ("retargeted", 1)] {
            let output = rig.run("mirror", &["--json"], &format!("{src_arg}{link}"), &dst_arg);
            let what = format!("{link}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(0), "{what}");
            let summary = rig.json(&output);
            assert_eq!(summary["links_made"], made, "{what}");
            assert_eq!(link_at(&dst.join(link)), link_at(&src.join(link)), "{what}");
            assert_eq!(
                fs::read(dst.join("real/keep.txt")).unwrap(),
                b"kept",
                "{what}"
            );
            assert_eq!(
                fs::read(dst.join("real/deep/also.txt")).unwrap(),
                b"also",
                "{what}"
            );
        }
    }
}

/// AC-2: `move link dst/` leaves no link at the source and the link at the
/// destination — what it pointed to untouched; `move link/ dst/` is refused
/// on every route before anything is copied, in one refusal's words,
/// whatever the link points to: nothing copied, nothing removed.
#[test]
fn a_move_of_a_link_typed_as_itself_moves_it_and_one_typed_through_it_is_refused() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (_keep, outside) = outside_of(&rig);
        let (src, dst, src_arg, dst_arg) = rig.case("moved");
        links_of_every_kind(&src, &outside);
        for link in ["to-dir", "to-file", "dangling"] {
            let refused = rig.run("move", &[], &format!("{src_arg}{link}/"), &dst_arg);
            let what = format!("{link}/: {}", rig.said(&refused));
            assert_eq!(refused.status.code(), Some(1), "{what}");
            assert!(
                String::from_utf8_lossy(&refused.stderr)
                    .contains("is a symbolic link typed with a '/' after it"),
                "{what}"
            );
            assert!(
                link_at(&src.join(link)).is_some(),
                "{what}: nothing removed"
            );
            assert!(tree(&dst).is_empty(), "{what}: nothing copied");
        }
        for link in ["to-dir", "to-file", "dangling", "out"] {
            let target = link_at(&src.join(link)).expect("a link at the source");
            let moved = rig.run("move", &[], &format!("{src_arg}{link}"), &dst_arg);
            let what = format!("{link}: {}", rig.said(&moved));
            assert_eq!(moved.status.code(), Some(0), "{what}");
            assert_eq!(link_at(&dst.join(link)), Some(target), "{what}");
            assert!(
                fs::symlink_metadata(src.join(link)).is_err(),
                "{what}: no link at the source"
            );
        }
        assert_eq!(fs::read(src.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(src.join("sub/b.txt")).unwrap(), b"b");
        assert_eq!(
            fs::read(outside.join("secret.txt")).unwrap(),
            b"OUTSIDE-SECRET-BYTES"
        );
    }
}

/// AC-2, on this machine: a link typed as itself is moved as the link where
/// it points above the place it is moved into — the move's place is the
/// link's own name, never where it leads. Followed, it was a move into a
/// subdirectory of itself, and refused.
#[test]
fn a_move_of_a_link_to_an_ancestor_of_its_destination_moves_the_link() {
    let rig = Rig::new(Route::Local);
    let (src, dst, src_arg, dst_arg) = rig.case("ancestor");
    symlink("../..", src.join("up")).unwrap();
    let moved = rig.run("move", &[], &format!("{src_arg}up"), &dst_arg);
    let what = rig.said(&moved);
    assert_eq!(moved.status.code(), Some(0), "{what}");
    assert_eq!(link_at(&dst.join("up")), Some(b"../..".to_vec()), "{what}");
    assert!(fs::symlink_metadata(src.join("up")).is_err(), "{what}");
}

/// The fact that the operand was typed with nothing after it travels with
/// the run: a job saved from `copy link dst/`, run again, makes the link
/// again — not what it points to; and `blit jobs retry` of a run whose link
/// failed makes the link, once what stood in its way is gone.
#[test]
fn a_saved_job_and_a_retry_of_a_link_typed_as_itself_carry_the_link() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (_keep, outside) = outside_of(&rig);
        let (src, dst, src_arg, dst_arg) = rig.case("again");
        links_of_every_kind(&src, &outside);
        let job = format!("link-{route:?}");
        let saved = rig.blit(&[
            "copy",
            "--yes",
            "--retries",
            "0",
            "--save",
            &job,
            &format!("{src_arg}to-dir"),
            &dst_arg,
        ]);
        assert_eq!(saved.status.code(), Some(0), "{}", rig.said(&saved));
        assert_eq!(link_at(&dst.join("to-dir")), Some(b"sub".to_vec()));
        fs::remove_file(dst.join("to-dir")).unwrap();
        let ran = rig.blit(&["jobs", "run", &job]);
        let what = rig.said(&ran);
        assert_eq!(ran.status.code(), Some(0), "{what}");
        assert_eq!(
            link_at(&dst.join("to-dir")),
            Some(b"sub".to_vec()),
            "{what}: the saved job makes the link again"
        );

        fs::create_dir_all(dst.join("to-file")).unwrap();
        let failed = rig.run("copy", &["--json"], &format!("{src_arg}to-file"), &dst_arg);
        assert_eq!(failed.status.code(), Some(2), "{}", rig.said(&failed));
        let run_id = rig.last_run();
        fs::remove_dir(dst.join("to-file")).unwrap();
        let retried = rig.blit(&["jobs", "retry", &run_id]);
        let what = rig.said(&retried);
        assert_eq!(retried.status.code(), Some(0), "{what}");
        assert_eq!(
            link_at(&dst.join("to-file")),
            Some(b"a.txt".to_vec()),
            "{what}: the retry makes the link, not the file it points to"
        );
    }
}

/// D12: a module's link named as the source — `HOST:/m/link` — is read by
/// its name in the directory that holds it and never followed, also where
/// it leads out of the module: the link arrives, and nothing outside the
/// module is read — not the file it points to (whose bytes appear nowhere
/// at the destination) nor the listing of the directory it points to (one
/// that cannot be listed: a listing taken would fail the run). Typed
/// `HOST:/m/link/`, it is refused, as it was.
#[test]
fn a_modules_link_named_as_the_source_is_never_followed_out_of_it() {
    for route in [Route::Pull, Route::DaemonToDaemon] {
        let rig = Rig::new(route);
        let (_keep, outside) = outside_of(&rig);
        let (src, dst, src_arg, dst_arg) = rig.case("module");
        fs::create_dir_all(outside.join("listing")).unwrap();
        fs::write(outside.join("listing/hidden.txt"), b"OUTSIDE-SECRET-BYTES").unwrap();
        symlink(outside.join("listing"), src.join("away")).unwrap();
        symlink(outside.join("secret.txt"), src.join("away-file")).unwrap();
        // The directory it points to cannot be listed.
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(outside.join("listing"), fs::Permissions::from_mode(0o300)).unwrap();
        for link in ["away", "away-file"] {
            let output = rig.run("copy", &["--json"], &format!("{src_arg}{link}"), &dst_arg);
            let what = format!("{link}: {}", rig.said(&output));
            assert_eq!(output.status.code(), Some(0), "{what}");
            assert_eq!(rig.json(&output)["links_made"], 1, "{what}");
            assert_eq!(link_at(&dst.join(link)), link_at(&src.join(link)), "{what}");
            let through = rig.run(
                "copy",
                &[],
                &format!("{src_arg}{link}/"),
                &format!("{dst_arg}t/"),
            );
            let what = format!("{link}/: {}", rig.said(&through));
            assert_eq!(through.status.code(), Some(1), "{what}");
        }
        fs::set_permissions(outside.join("listing"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            !contents_below(&dst).contains(&b"OUTSIDE-SECRET-BYTES".to_vec()),
            "{route:?}: nothing outside the module is read"
        );
        assert_eq!(
            tree(&dst),
            [("away".to_string(), 'l'), ("away-file".to_string(), 'l')],
            "{route:?}"
        );
    }
}

/// `tf-5j` (ledger F106): an operand that is not there as it was typed — a
/// link to a file typed through (`to-file/`), a link to nothing typed
/// through (`dangling/`), nothing at all — is refused on every route in one
/// set of words, the system's own after the operand (`source '…to-file/':
/// Not a directory`, `… No such file or directory`), exit 1, nothing
/// copied, and never as an internal error. They were "source path does not
/// exist" here (of the link to a file too), "Not a directory" from a daemon,
/// and from a daemon `session INTERNAL … enumeration root does not exist`
/// with the daemon's own path.
#[test]
fn an_operand_not_there_as_it_was_typed_is_refused_alike_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("not-as-typed");
        fs::write(src.join("a.txt"), b"a").unwrap();
        symlink("a.txt", src.join("to-file")).unwrap();
        symlink("nothing/here", src.join("dangling")).unwrap();
        for (operand, why) in [
            ("to-file/", "Not a directory"),
            ("dangling/", "No such file or directory"),
            ("missing/", "No such file or directory"),
            ("missing", "No such file or directory"),
        ] {
            for verb in ["copy", "mirror"] {
                let output = rig.run(verb, &[], &format!("{src_arg}{operand}"), &dst_arg);
                let what = format!("{verb} {operand}: {}", rig.said(&output));
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(1), "{what}");
                assert!(
                    stderr.contains("source '") && stderr.contains(&format!("{operand}': {why}")),
                    "{what}"
                );
                assert!(!stderr.contains("INTERNAL"), "{what}");
                assert!(tree(&dst).is_empty(), "{what}: nothing copied");
            }
        }
    }
}

/// `tf-5m` (ledger F107): `check` reads its operands as `copy` does — `link`
/// the link itself, compared by the target it holds with what stands where
/// `copy link other` would make it (`other` itself, a link or no directory;
/// the entry of its name in `other`, a directory), a link to nothing among
/// them; `link/` what it points to. `check` followed them: a dangling one
/// "did not exist", exit 1, and a link to a file checked against that very
/// file was "Missing on source".
#[test]
fn check_takes_a_link_operand_as_the_link_itself() {
    let rig = Rig::new(Route::Local);
    let (src, _dst, _, _) = rig.case("check-operands");
    fs::write(src.join("file.txt"), b"file").unwrap();
    symlink("file.txt", src.join("to-file")).unwrap();
    symlink("nothing", src.join("dangling")).unwrap();
    symlink("nothing", src.join("dangling-too")).unwrap();
    symlink("elsewhere", src.join("other-target")).unwrap();
    fs::create_dir_all(src.join("holder")).unwrap();
    symlink("file.txt", src.join("holder/to-file")).unwrap();
    let at = |name: &str| src.join(name).display().to_string();
    for (source, destination, exit, said) in [
        ("to-file", "file.txt", 1, "type mismatch"),
        ("dangling", "dangling-too", 0, ""),
        ("dangling", "other-target", 1, "link target differs"),
        ("to-file", "holder", 0, ""),
        ("to-file", "holder/", 0, ""),
        ("dangling", "holder", 1, "dangling"),
    ] {
        let output = rig.blit(&["check", &at(source), &at(destination)]);
        let what = format!("check {source} {destination}: {}", rig.said(&output));
        assert_eq!(output.status.code(), Some(exit), "{what}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(said), "{what}");
        assert!(!stdout.contains("Missing on source"), "{what}");
    }
    // Typed through: what it points to, as `copy link/` takes it.
    let output = rig.blit(&["check", &format!("{}/", at("to-file")), &at("file.txt")]);
    let what = rig.said(&output);
    assert_eq!(output.status.code(), Some(1), "{what}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("to-file/': Not a directory"),
        "{what}"
    );
}

/// D3 under a dry run (local, where a dry run is had): the link it would
/// make is said and counted, and nothing is made.
#[test]
fn a_dry_run_of_a_link_typed_as_the_source_counts_it_and_makes_nothing() {
    let rig = Rig::new(Route::Local);
    let (src, dst, src_arg, dst_arg) = rig.case("dry");
    symlink("anywhere", src.join("l")).unwrap();
    let output = rig.run(
        "copy",
        &["--dry-run", "--json"],
        &format!("{src_arg}l"),
        &dst_arg,
    );
    let what = rig.said(&output);
    assert_eq!(output.status.code(), Some(0), "{what}");
    assert_eq!(rig.json(&output)["links_made"], 1, "{what}");
    assert!(tree(&dst).is_empty(), "{what}");
    let said = rig.run("copy", &["--dry-run"], &format!("{src_arg}l"), &dst_arg);
    assert!(
        String::from_utf8_lossy(&said.stdout).contains("Links made: 1"),
        "{}",
        rig.said(&said)
    );
    let _ = OsStr::new("");
}
