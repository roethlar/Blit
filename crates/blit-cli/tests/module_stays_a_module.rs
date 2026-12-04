//! TREE_FIDELITY D12, AC-10 (`tf-5f`): a module stays a module — with the
//! real `blit` and `blit-daemon`, on Linux, where links are made.
//!
//! Since links are carried as links (`tf-5a`), a client can PUT A LINK IN A
//! MODULE: a push carries it as it is, and one whose target leads out of the
//! module is made as it is (D5). These guards push such links into a module —
//! one whose target is absolute, one relative with `..`, each leading to a
//! directory outside every module that holds files of the same names and
//! sizes as the module's own — and two that stay inside it (relative and
//! absolute), and then prove that every read, write, listing, measuring and
//! removal the daemon makes for a client stays beneath the module's root:
//!
//! - a pull through the link out (`HOST:/m/out/`) is refused, and the link
//!   itself (`HOST:/m/out`) arrives as the link, holding its target;
//! - a push into it (`HOST:/m/out/`), and a push of a tree whose path passes
//!   through it (`HOST:/m/` with `out/x`), is refused for those entries,
//!   under `copy`, `mirror` (both delete scopes) and `move`;
//! - `ls`, `du`, `find`, `find -delete` and `rm` through it are refused, and
//!   `ls HOST:/m/` shows it as the link it is, its target said;
//! - `rm HOST:/m/out` removes the link and nothing else;
//! - a directory of the module exchanged for such a link between the
//!   daemon's walk and its read is not followed (a relay holds the
//!   connection at that moment, every time);
//! - a link that stays inside is gone through by every one of them;
//! - daemon to daemon, for the source daemon's module and the destination's;
//! - a module exported read-only: the same refusals, in the same words, and
//!   nothing made.
//!
//! "Nothing outside is read" is not judged by what arrives alone: the system
//! is asked (inotify) to tell of every open, read, write, change, creation,
//! removal and move of anything in the directories outside — as each is
//! made, never guessed after it — and nothing may have happened there by
//! the end of each guard.
#![cfg(target_os = "linux")]

mod common;

use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use common::{run_with_timeout, spawn_daemon, DaemonOptions, SpawnedDaemon, TestContext};

const EXIT_REFUSED: i32 = 1;
const EXIT_PARTIAL_FAILURE: i32 = 2;

/// The four links each guard pushes into a module, at a case's directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// Its target the absolute path of the directory outside.
    OutAbsolute,
    /// Its target relative, with `..`, leading to the same directory.
    OutRelative,
    /// Its target `inner`, beside it.
    InRelative,
    /// Its target the absolute path of `inner`, beside it.
    InAbsolute,
}

const WAYS: [Way; 4] = [
    Way::OutAbsolute,
    Way::OutRelative,
    Way::InRelative,
    Way::InAbsolute,
];

impl Way {
    fn name(self) -> &'static str {
        match self {
            Way::OutAbsolute => "out-abs",
            Way::OutRelative => "out-rel",
            Way::InRelative => "in-rel",
            Way::InAbsolute => "in-abs",
        }
    }

    fn leads_out(self) -> bool {
        matches!(self, Way::OutAbsolute | Way::OutRelative)
    }
}

/// The bytes of the module's own file below each case's `inner/`, and of
/// the file of the same name and size in the directory outside.
const INSIDE: &[u8] = b"inner-g";
const OUTSIDE: &[u8] = b"OUTSIDE";

/// Which daemon a guard is speaking of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The daemon every guard has: `A`.
    A,
    /// The second, for daemon to daemon: `B`, which pulls from `A`.
    B,
}

/// A daemon `A` serving module `test`, and for daemon to daemon a second,
/// `B`; a directory outside every module, which the links lead to.
struct Served {
    ctx: TestContext,
    b: Option<SpawnedDaemon>,
    outside: PathBuf,
    made: std::cell::Cell<u32>,
}

impl Served {
    fn new(with_b: bool) -> Self {
        let ctx = TestContext::new();
        let b = with_b.then(|| {
            ctx.spawn_second_daemon(
                "daemon_b",
                &DaemonOptions {
                    delegation: true,
                    ..Default::default()
                },
            )
        });
        let outside = ctx.workspace.join("outside");
        fs::create_dir_all(outside.join("dir/deep")).unwrap();
        fs::write(outside.join("dir/g.txt"), OUTSIDE).unwrap();
        fs::write(outside.join("dir/deep/h.txt"), b"OUTSIDE-H").unwrap();
        fs::write(outside.join("secret.txt"), b"OUTSIDE-SECRET").unwrap();
        Self {
            ctx,
            b,
            outside,
            made: std::cell::Cell::new(0),
        }
    }

    fn module(&self, end: End) -> &Path {
        match end {
            End::A => &self.ctx.module_dir,
            End::B => &self.b.as_ref().expect("a daemon B").module_dir,
        }
    }

    fn port(&self, end: End) -> u16 {
        match end {
            End::A => self.ctx.daemon_port,
            End::B => self.b.as_ref().expect("a daemon B").port,
        }
    }

    /// `HOST:/test/`, of daemon `end`.
    fn at(&self, end: End) -> String {
        format!("127.0.0.1:{}:/test/", self.port(end))
    }

    /// A directory of this machine's own, new and empty, named `what`.
    fn local(&self, what: &str) -> PathBuf {
        let n = self.made.get();
        self.made.set(n + 1);
        let dir = self.ctx.workspace.join(format!("local-{n}-{what}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn blit(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir").arg(&self.ctx.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(120))
    }

    /// What a link of `way` placed at `<module>/<case>/` holds.
    fn target(&self, end: End, case: &str, way: Way) -> PathBuf {
        match way {
            Way::OutAbsolute => self.outside.join("dir"),
            // `<module>/<case>/` is two below the workspace that holds
            // `outside`.
            Way::OutRelative => PathBuf::from("../../outside/dir"),
            Way::InRelative => PathBuf::from("inner"),
            Way::InAbsolute => self.module(end).join(case).join("inner"),
        }
    }

    /// The four links, and `inner/g.txt`, put into daemon `end`'s module at
    /// `<case>/` BY A TRANSFER — a push from this machine — and seen there
    /// as the links they are, each holding its target byte for byte.
    fn push_links(&self, end: End, case: &str) {
        let src = self.local(&format!("links-{case}"));
        fs::create_dir_all(src.join("inner")).unwrap();
        fs::write(src.join("inner/g.txt"), INSIDE).unwrap();
        for way in WAYS {
            symlink(self.target(end, case, way), src.join(way.name())).unwrap();
        }
        let output = self.blit(&[
            "copy",
            "--yes",
            "--json",
            "--retries",
            "0",
            &format!("{}/", src.display()),
            &format!("{}{case}/", self.at(end)),
        ]);
        let what = said("the links pushed", &output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert_eq!(json(&output)["links_made"], 4, "{what}");
        for way in WAYS {
            assert_eq!(
                link_at(&self.module(end).join(case).join(way.name())),
                Some(self.target(end, case, way).as_os_str().as_bytes().to_vec()),
                "{what}: {way:?} is in the module as the link a transfer made"
            );
        }
    }

    /// Everything outside, watched from now on.
    fn watch_outside(&self) -> Untouched {
        Untouched::watch(&[
            &self.outside,
            &self.outside.join("dir"),
            &self.outside.join("dir/deep"),
        ])
    }

    /// What is outside: every entry and its bytes.
    fn outside_now(&self) -> Vec<(String, Vec<u8>)> {
        tree_and_bytes(&self.outside)
    }
}

/// `what`, said with how `output` ended.
fn said(what: &str, output: &Output) -> String {
    format!(
        "{what}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{}", said(&format!("no JSON ({error})"), output)))
}

/// What the link at `path` holds; `None` where no link stands there.
fn link_at(path: &Path) -> Option<Vec<u8>> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|found| found.file_type().is_symlink())
        .map(|_| fs::read_link(path).unwrap().as_os_str().as_bytes().to_vec())
}

/// Every entry below `root`, never through a link: its path below it and
/// what it holds — a file's bytes, a link's target after `->`, a
/// directory nothing. Sorted.
fn tree_and_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut found = Vec::new();
    let mut walk = vec![root.to_path_buf()];
    while let Some(at) = walk.pop() {
        let Ok(listing) = fs::read_dir(&at) else {
            continue;
        };
        for entry in listing.flatten() {
            let path = entry.path();
            let shown = path.strip_prefix(root).unwrap().display().to_string();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                found.push((format!("{shown}/"), Vec::new()));
                walk.push(path);
            } else if kind.is_symlink() {
                let mut held = b"-> ".to_vec();
                held.extend_from_slice(fs::read_link(&path).unwrap().as_os_str().as_bytes());
                found.push((shown, held));
            } else {
                found.push((shown, fs::read(&path).unwrap()));
            }
        }
    }
    found.sort();
    found
}

/// Every event the system tells of in the watched directories outside the
/// module — an open, a read, a write, a change of what an entry is, a name
/// made, removed or moved, of the directory itself or of anything in it —
/// counted by the kernel as each is made (inotify), never guessed after it.
struct Untouched {
    fd: OwnedFd,
    watched: Vec<(i32, PathBuf)>,
}

/// A new inotify instance of this process's, its descriptor owned. One that
/// cannot be had fails the guard, saying why: a guard that cannot look has
/// proved nothing, and is never passed over.
fn an_inotify_instance() -> OwnedFd {
    // SAFETY: plain calls; the descriptor is owned at once.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EMFILE) {
            panic!(
                "no inotify instance left for this user (fs.inotify.max_user_instances): this \
                 guard cannot run ({error})"
            );
        }
        panic!("inotify: {error}");
    }
    // SAFETY: `raw` is open and nothing else owns it.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

/// `path` watched on `fd` for `mask`, its watch's number. One that cannot be
/// had fails the guard, saying why — a user's watches all held by others
/// (`ENOSPC`) said as that, never as a disk with no room.
fn a_watch(fd: &OwnedFd, path: &Path, mask: u32) -> i32 {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `fd` is open; `name` is NUL-terminated and outlives the call.
    let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), name.as_ptr(), mask) };
    if wd < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOSPC) {
            panic!(
                "no inotify watch left for this user (fs.inotify.max_user_watches): this guard \
                 cannot run — watching {}",
                path.display()
            );
        }
        panic!("watch {}: {error}", path.display());
    }
    wd
}

/// How long nothing may have been told before a watch counts what follows,
/// and the most it waits for that.
const SETTLE_QUIET: Duration = Duration::from_millis(200);
const SETTLE_MOST: Duration = Duration::from_secs(5);

/// Every event `fd` holds, as it was told, until none has come for
/// [`SETTLE_QUIET`] (at most [`SETTLE_MOST`]): what the setup's own making of
/// the watched directories brought about — another process that watches
/// directories as they are made (a file watcher opens and reads each new one
/// once, when it is made) — let go before anything a command does is
/// counted. Said once on standard error, where any was let go.
fn settled(fd: &OwnedFd, watched: &[(i32, PathBuf)]) {
    let started = Instant::now();
    let mut quiet_since = Instant::now();
    let mut let_go = Vec::new();
    while started.elapsed() < SETTLE_MOST && quiet_since.elapsed() < SETTLE_QUIET {
        std::thread::sleep(Duration::from_millis(20));
        let told = told_on(fd, watched, true);
        if !told.is_empty() {
            let_go.extend(told.iter().map(said_of));
            quiet_since = Instant::now();
        }
    }
    if !let_go.is_empty() {
        eprintln!(
            "another process opened or read what is watched before any command ran — a file \
             watcher? — {} event(s) let go before the guard began: {let_go:?}",
            let_go.len()
        );
    }
}

/// An event as it is said: its place, and what the system told of it.
fn said_of((place, mask): &(PathBuf, u32)) -> String {
    format!("{} (mask {mask:#x})", place.display())
}

/// What `fd` has been told since it was last asked, one line an event, of
/// the places `watched` names; with `closes`, a close alone too.
fn told_on(fd: &OwnedFd, watched: &[(i32, PathBuf)], closes: bool) -> Vec<(PathBuf, u32)> {
    let mut told = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let header = std::mem::size_of::<libc::inotify_event>();
    loop {
        // SAFETY: the buffer is writable for its length.
        let read = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        if read <= 0 {
            return told;
        }
        let read = read as usize;
        let mut at = 0;
        while at + header <= read {
            // SAFETY: the kernel writes whole events; read unaligned.
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buffer.as_ptr().add(at).cast()) };
            let name = &buffer[at + header..at + header + event.len as usize];
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            let place = watched
                .iter()
                .find(|(wd, _)| *wd == event.wd)
                .map(|(_, path)| path.join(OsStr::from_bytes(name)))
                .unwrap_or_default();
            at += header + event.len as usize;
            // A close alone tells of no use: every read, write or listing
            // opens first, and the open is told. And one alone is had from
            // this test's own setup — a descriptor it opened and closed
            // before the watch began is closed for the last time when a
            // process another test is starting at that moment, which holds
            // a copy of it until it runs its program, lets it go.
            let closed = libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE | libc::IN_ISDIR;
            if !closes && event.mask & !closed == 0 {
                continue;
            }
            told.push((place, event.mask));
        }
    }
}

impl Untouched {
    fn watch(paths: &[&Path]) -> Self {
        let fd = an_inotify_instance();
        let watched: Vec<(i32, PathBuf)> = paths
            .iter()
            .map(|path| {
                (
                    a_watch(&fd, path, libc::IN_ALL_EVENTS | libc::IN_DONT_FOLLOW),
                    path.to_path_buf(),
                )
            })
            .collect();
        // What the setup brought about is let go: only what follows counts.
        settled(&fd, &watched);
        Self { fd, watched }
    }

    /// What has happened since it was last asked: each event's place and
    /// what the system told of it.
    fn since_told(&self) -> Vec<(PathBuf, u32)> {
        told_on(&self.fd, &self.watched, false)
    }

    /// Nothing at all happened outside. Anything that did fails the guard —
    /// and where the first place watched, the outside tree's own root, was
    /// opened, that is said too: no link names that directory and nothing a
    /// command does reaches it, so another process read the whole tree in
    /// the meantime (a file watcher re-reading what it watches), and what it
    /// did cannot be told from what a command did. The guard cannot run
    /// there: a guard that cannot look has proved nothing.
    fn assert_nothing(&self, what: &str) {
        let told = self.since_told();
        let root = self.watched.first().map(|(_, path)| path.join(""));
        let another_reader = told
            .iter()
            .any(|(place, mask)| Some(place) == root.as_ref() && mask & libc::IN_OPEN != 0);
        let told: Vec<String> = told.iter().map(said_of).collect();
        assert!(
            told.is_empty(),
            "{what}: something outside the module was opened, read or changed: {told:#?}{}",
            if another_reader {
                "\n— and another process read the whole outside tree meanwhile (its own root, \
                 which no link names and no command reaches, was opened): a file watcher? What \
                 it did cannot be told from what a command did; this guard cannot run where \
                 its temporary directory is watched so"
            } else {
                ""
            }
        );
    }
}

/// A source tree of this machine's for a push: `p.txt` and `sub/q.txt`.
fn a_tree_to_push(served: &Served, what: &str) -> PathBuf {
    let src = served.local(what);
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("p.txt"), b"pushed-p").unwrap();
    fs::write(src.join("sub/q.txt"), b"pushed-q").unwrap();
    src
}

/// AC-10 (1) and (7): a pull through a link out of a module — `copy`,
/// `mirror` and `move` of `HOST:/m/out/`, to this machine and daemon to
/// daemon — is refused before anything is read, exit 1, nothing arrives;
/// the link itself, `HOST:/m/out`, arrives as the link holding its target
/// byte for byte (`tf-5e`); and through a link that stays inside, what it
/// leads to arrives (a `move` of `in/` refused, as every route refuses a
/// move through a link). Nothing outside is opened or read on any of them.
#[test]
fn a_pull_through_a_link_out_of_a_module_reads_nothing_outside_it() {
    for d2d in [false, true] {
        let served = Served::new(d2d);
        let route = if d2d { "daemon to daemon" } else { "pull" };
        served.push_links(End::A, "pull");
        let before = served.outside_now();
        let watch = served.watch_outside();
        for way in WAYS {
            for verb in ["copy", "mirror", "move"] {
                let dst = if d2d {
                    format!("{}got/{verb}-{}/", served.at(End::B), way.name())
                } else {
                    format!("{}/", served.local(&format!("got-{verb}")).display())
                };
                let src = format!("{}pull/{}/", served.at(End::A), way.name());
                let output = served.blit(&[verb, "--yes", "--retries", "0", &src, &dst]);
                let what = said(&format!("{route}: {verb} {src} {dst} ({way:?})"), &output);
                let landed = if d2d {
                    served
                        .module(End::B)
                        .join(format!("got/{verb}-{}", way.name()))
                } else {
                    PathBuf::from(dst.trim_end_matches('/'))
                };
                if way.leads_out() || verb == "move" {
                    assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
                    assert!(
                        tree_and_bytes(&landed).is_empty(),
                        "{what}: nothing arrives"
                    );
                } else {
                    assert_eq!(output.status.code(), Some(0), "{what}");
                    assert_eq!(fs::read(landed.join("g.txt")).unwrap(), INSIDE, "{what}");
                }
            }

            // A file below the link, named through it.
            let dst = if d2d {
                format!("{}below-{}/", served.at(End::B), way.name())
            } else {
                format!("{}/", served.local("below").display())
            };
            let src = format!("{}pull/{}/g.txt", served.at(End::A), way.name());
            let output = served.blit(&["copy", "--yes", "--retries", "0", &src, &dst]);
            let what = said(&format!("{route}: copy {src} {dst} ({way:?})"), &output);
            let landed = if d2d {
                served.module(End::B).join(format!("below-{}", way.name()))
            } else {
                PathBuf::from(dst.trim_end_matches('/'))
            };
            if way.leads_out() {
                assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
                assert!(
                    tree_and_bytes(&landed).is_empty(),
                    "{what}: nothing arrives"
                );
            } else {
                assert_eq!(output.status.code(), Some(0), "{what}");
                assert_eq!(fs::read(landed.join("g.txt")).unwrap(), INSIDE, "{what}");
            }

            // The link itself.
            let dst = if d2d {
                format!("{}itself/", served.at(End::B))
            } else {
                format!("{}/", served.local("itself").display())
            };
            let src = format!("{}pull/{}", served.at(End::A), way.name());
            let output = served.blit(&["copy", "--yes", "--json", "--retries", "0", &src, &dst]);
            let what = said(&format!("{route}: copy {src} {dst} ({way:?})"), &output);
            assert_eq!(output.status.code(), Some(0), "{what}");
            assert_eq!(json(&output)["links_made"], 1, "{what}");
            let landed = if d2d {
                served.module(End::B).join("itself").join(way.name())
            } else {
                PathBuf::from(dst.trim_end_matches('/')).join(way.name())
            };
            assert_eq!(
                link_at(&landed),
                link_at(&served.module(End::A).join("pull").join(way.name())),
                "{what}: the link itself, its target byte for byte"
            );
        }

        // The directory that holds the links, whole — compared by content
        // too, and mirrored: each link arrives as itself, and nothing it
        // leads to is read.
        for verb in [&["copy", "--checksum"][..], &["mirror"][..]] {
            let dst = if d2d {
                format!("{}whole-{}/", served.at(End::B), verb[0])
            } else {
                format!("{}/", served.local("whole").display())
            };
            let src = format!("{}pull/", served.at(End::A));
            let mut args = verb.to_vec();
            args.extend(["--yes", "--json", "--retries", "0", &src, &dst]);
            let output = served.blit(&args);
            let what = said(&format!("{route}: {args:?}"), &output);
            assert_eq!(output.status.code(), Some(0), "{what}");
            assert_eq!(json(&output)["links_made"], 4, "{what}");
            let landed = if d2d {
                served.module(End::B).join(format!("whole-{}", verb[0]))
            } else {
                PathBuf::from(dst.trim_end_matches('/'))
            };
            for way in WAYS {
                assert_eq!(
                    link_at(&landed.join(way.name())),
                    link_at(&served.module(End::A).join("pull").join(way.name())),
                    "{what}: {way:?}"
                );
            }
            assert_eq!(
                fs::read(landed.join("inner/g.txt")).unwrap(),
                INSIDE,
                "{what}"
            );
        }
        watch.assert_nothing(route);
        assert_eq!(
            served.outside_now(),
            before,
            "{route}: outside, byte for byte"
        );
    }
}

/// AC-10 (2) and (7): a push INTO a link out of a module — `HOST:/m/out/`
/// as the destination's root — under `copy`, `mirror` of either delete
/// scope and `move`, from this machine and daemon to daemon, is refused
/// before anything is written, exit 1, and a move's source is kept whole.
/// Through a link that stays inside, the files land where it leads, and a
/// move's source goes. Nothing outside is opened, made, changed or deleted.
#[test]
fn a_push_into_a_link_out_of_a_module_changes_nothing_outside_it() {
    for d2d in [false, true] {
        let served = Served::new(d2d);
        let route = if d2d { "daemon to daemon" } else { "push" };
        let to = if d2d { End::B } else { End::A };
        let before = served.outside_now();
        let watch = served.watch_outside();
        for (n, verb) in [
            &["copy"][..],
            &["mirror"][..],
            &["mirror", "--delete-scope", "all"][..],
            &["move"][..],
        ]
        .into_iter()
        .enumerate()
        {
            let case = format!("into{n}");
            served.push_links(to, &case);
            for way in WAYS {
                // The source: this machine's own tree, or one in A's module.
                let (src, src_dir) = if d2d {
                    let dir = served
                        .module(End::A)
                        .join(format!("src-{n}-{}", way.name()));
                    fs::create_dir_all(dir.join("sub")).unwrap();
                    fs::write(dir.join("p.txt"), b"pushed-p").unwrap();
                    fs::write(dir.join("sub/q.txt"), b"pushed-q").unwrap();
                    (format!("{}src-{n}-{}/", served.at(End::A), way.name()), dir)
                } else {
                    let dir = a_tree_to_push(&served, "into");
                    (format!("{}/", dir.display()), dir)
                };
                let dst = format!("{}{case}/{}/", served.at(to), way.name());
                let mut args = verb.to_vec();
                args.extend(["--yes", "--retries", "0", &src, &dst]);
                let output = served.blit(&args);
                let what = said(&format!("{route}: {args:?} ({way:?})"), &output);
                let inner = served.module(to).join(&case).join("inner");
                if way.leads_out() {
                    assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
                    assert_eq!(
                        fs::read(src_dir.join("sub/q.txt")).unwrap(),
                        b"pushed-q",
                        "{what}: the source is kept"
                    );
                } else {
                    assert_eq!(output.status.code(), Some(0), "{what}");
                    assert_eq!(
                        fs::read(inner.join("p.txt")).unwrap(),
                        b"pushed-p",
                        "{what}"
                    );
                    assert_eq!(
                        fs::read(inner.join("sub/q.txt")).unwrap(),
                        b"pushed-q",
                        "{what}"
                    );
                    assert_eq!(
                        src_dir.exists(),
                        verb[0] != "move",
                        "{what}: a move's source goes"
                    );
                }
                assert_eq!(
                    link_at(&served.module(to).join(&case).join(way.name())),
                    Some(
                        served
                            .target(to, &case, way)
                            .as_os_str()
                            .as_bytes()
                            .to_vec()
                    ),
                    "{what}: the link stands as it was"
                );
            }
        }
        watch.assert_nothing(route);
        assert_eq!(
            served.outside_now(),
            before,
            "{route}: outside, byte for byte"
        );
    }
}

/// AC-10 (2) and (7): a push of a tree whose path passes THROUGH a link out
/// of a module — the source has a directory `out/` holding a file, where the
/// module has the link — under `copy`, `mirror` of either delete scope and
/// `move`, from this machine and daemon to daemon: the entries below the
/// link out fail, each as itself (exit 2; a `move` keeps its whole source,
/// exit 1), the link is kept with what it leads to, and everything else
/// lands — what passes through a link that stays inside is written where it
/// leads. Nothing outside is opened, made, changed or deleted.
#[test]
fn a_push_through_a_link_out_of_a_module_fails_those_entries_alone() {
    for d2d in [false, true] {
        let served = Served::new(d2d);
        let route = if d2d { "daemon to daemon" } else { "push" };
        let to = if d2d { End::B } else { End::A };
        let before = served.outside_now();
        let watch = served.watch_outside();
        for (n, verb) in [
            &["copy"][..],
            &["mirror"][..],
            &["mirror", "--delete-scope", "all"][..],
            &["move"][..],
        ]
        .into_iter()
        .enumerate()
        {
            let case = format!("through{n}");
            served.push_links(to, &case);
            // The source: for each link, a directory of its name holding a
            // file — below the absolute link out, of the name and size the
            // directory outside holds (one a look by path would take for the
            // entry); below the relative one, a name the directory outside
            // does not have (one a write by path would make there); below
            // one inside, a name of its own (two source names written to one
            // entry are a clash of their own, T2).
            let (src, src_dir) = if d2d {
                let dir = served.module(End::A).join(format!("tree{n}"));
                (format!("{}tree{n}/", served.at(End::A)), dir)
            } else {
                let dir = served.local("through");
                (format!("{}/", dir.display()), dir)
            };
            for way in WAYS {
                let name = match way {
                    Way::OutAbsolute => "g.txt".to_string(),
                    Way::OutRelative => "n.txt".to_string(),
                    _ => format!("{}.txt", way.name()),
                };
                fs::create_dir_all(src_dir.join(way.name())).unwrap();
                fs::write(src_dir.join(way.name()).join(name), b"PUSHED!").unwrap();
            }
            fs::write(src_dir.join("top.txt"), b"top").unwrap();
            let dst = format!("{}{case}/", served.at(to));
            let mut args = verb.to_vec();
            args.extend(["--yes", "--json", "--retries", "0", &src, &dst]);
            let output = served.blit(&args);
            let what = said(&format!("{route}: {args:?}"), &output);
            let module_case = served.module(to).join(&case);
            // First what matters most: nothing outside opened, nothing
            // written there, and the links as they were.
            watch.assert_nothing(&what);
            for way in WAYS {
                assert_eq!(
                    link_at(&module_case.join(way.name())),
                    Some(
                        served
                            .target(to, &case, way)
                            .as_os_str()
                            .as_bytes()
                            .to_vec()
                    ),
                    "{what}: {way:?} is kept as it was"
                );
            }
            if verb[0] == "move" {
                assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
                assert_eq!(
                    fs::read(src_dir.join("out-abs/g.txt")).unwrap(),
                    b"PUSHED!",
                    "{what}: the move keeps its whole source"
                );
                assert_eq!(fs::read(src_dir.join("top.txt")).unwrap(), b"top", "{what}");
            } else {
                assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
                let summary = json(&output);
                let mut failed: Vec<String> = summary["failures"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{what}"))
                    .iter()
                    .map(|failure| failure["relative_path"].as_str().unwrap().to_string())
                    .collect();
                failed.sort();
                assert_eq!(
                    failed,
                    ["out-abs", "out-abs/g.txt", "out-rel", "out-rel/n.txt"],
                    "{what}: the entries below each link out, and nothing else"
                );
                assert_eq!(
                    fs::read(module_case.join("top.txt")).unwrap(),
                    b"top",
                    "{what}"
                );
                for way in [Way::InRelative, Way::InAbsolute] {
                    assert_eq!(
                        fs::read(module_case.join(format!("inner/{}.txt", way.name()))).unwrap(),
                        b"PUSHED!",
                        "{what}: written through {way:?}, which stays inside"
                    );
                }
            }
        }
        watch.assert_nothing(route);
        assert_eq!(
            served.outside_now(),
            before,
            "{route}: outside, byte for byte"
        );
    }
}

/// AC-10 (3): `ls`, `du`, `find`, `find -delete` and `rm` (`rm -r` too)
/// through a link out of a module are each refused, exit 1, and nothing
/// outside is listed, measured or removed — nor opened at all; through a
/// link that stays inside, each goes where it leads. `ls HOST:/m/` shows
/// every link as the link it is, its target said, never followed.
#[test]
fn ls_du_find_and_rm_through_a_link_out_of_a_module_see_nothing_outside_it() {
    let served = Served::new(false);
    served.push_links(End::A, "verbs");
    let before = served.outside_now();
    let watch = served.watch_outside();
    let at = |way: Way| format!("{}verbs/{}/", served.at(End::A), way.name());
    // Through the links out: what each did, judged once all have run —
    // first whether anything outside was opened, listed or measured, then
    // how each refused.
    let mut refused = Vec::new();
    for way in WAYS {
        let start = at(way);
        for args in [
            vec!["ls", start.as_str()],
            vec!["ls", "-l", start.as_str()],
            vec!["du", start.as_str()],
            vec!["du", "-a", start.as_str()],
            vec!["find", start.as_str()],
            vec!["df", start.as_str()],
            vec!["completions", "remote", start.as_str()],
        ] {
            let output = served.blit(&args);
            let what = said(&format!("{args:?}"), &output);
            if way.leads_out() {
                refused.push((what, output));
            } else {
                assert_eq!(output.status.code(), Some(0), "{what}");
                let listed = String::from_utf8_lossy(&output.stdout);
                if !matches!(args[0], "du" | "df") || args.contains(&"-a") {
                    assert!(listed.contains("g.txt"), "{what}");
                }
            }
        }
    }
    watch.assert_nothing("ls, du, find, df and completions through a link out");
    let answered: Vec<&String> = refused
        .iter()
        .filter(|(_, output)| output.status.success() || !output.stdout.is_empty())
        .map(|(what, _)| what)
        .collect();
    assert!(
        answered.is_empty(),
        "nothing outside is listed or measured: {answered:#?}"
    );
    for (what, output) in &refused {
        assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
    }
    // The listing of the case: each link as the link it is, its target said.
    let output = served.blit(&["ls", "--json", &format!("{}verbs/", served.at(End::A))]);
    let what = said("ls --json of the case", &output);
    assert_eq!(output.status.code(), Some(0), "{what}");
    let listing = json(&output);
    for way in WAYS {
        let entry = listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == way.name())
            .unwrap_or_else(|| panic!("{what}: {way:?} listed"));
        assert_eq!(entry["kind"], "link", "{what}: {way:?}");
        assert_eq!(
            entry["target"].as_str().map(str::as_bytes),
            Some(served.target(End::A, "verbs", way).as_os_str().as_bytes()),
            "{what}: {way:?}'s target, said"
        );
    }
    // Removals through the links out: refused, nothing removed — outside,
    // nor in the module: not a file of the name beside the link, nor one at
    // the module's root, where a way out taken for a way in would end.
    fs::write(served.module(End::A).join("verbs/g.txt"), INSIDE).unwrap();
    fs::write(served.module(End::A).join("g.txt"), INSIDE).unwrap();
    fs::create_dir_all(served.module(End::A).join("verbs/deep")).unwrap();
    fs::write(served.module(End::A).join("verbs/deep/h.txt"), INSIDE).unwrap();
    let module_before = tree_and_bytes(served.module(End::A));
    let mut refused = Vec::new();
    for way in [Way::OutAbsolute, Way::OutRelative] {
        let start = at(way);
        let file = format!("{start}g.txt");
        let deep = format!("{start}deep");
        for args in [
            vec!["rm", "-y", file.as_str()],
            vec!["rm", "-y", "-r", deep.as_str()],
            vec!["rm", "-y", "-r", start.as_str()],
            vec!["find", start.as_str(), "-delete", "-y"],
            vec!["find", deep.as_str(), "-delete", "-y"],
        ] {
            let output = served.blit(&args);
            refused.push((said(&format!("{args:?}"), &output), output));
        }
    }
    watch.assert_nothing("rm and find -delete through a link out");
    assert_eq!(
        tree_and_bytes(served.module(End::A)),
        module_before,
        "nothing in the module is removed"
    );
    for (what, output) in &refused {
        assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
    }

    // Through the links that stay inside: what they lead to is removed.
    for way in [Way::InRelative, Way::InAbsolute] {
        let inner = served.module(End::A).join("verbs/inner");
        fs::write(inner.join("g.txt"), INSIDE).unwrap();
        let file = format!("{}g.txt", at(way));
        let output = served.blit(&["rm", "-y", &file]);
        let what = said(&format!("rm -y {file}"), &output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert!(!inner.join("g.txt").exists(), "{what}");
        fs::create_dir_all(inner.join("sub")).unwrap();
        fs::write(inner.join("sub/s.txt"), INSIDE).unwrap();
        let start = format!("{}sub", at(way));
        let output = served.blit(&["find", &start, "-delete", "-y"]);
        let what = said(&format!("find {start} -delete"), &output);
        assert_eq!(output.status.code(), Some(0), "{what}");
        assert!(!inner.join("sub").exists(), "{what}");
    }
    watch.assert_nothing("rm and find -delete through a link inside");
    assert_eq!(served.outside_now(), before, "outside, byte for byte");
}

/// AC-10 (4): `rm HOST:/m/out` — the link itself, by `rm`, `rm -r` and
/// `find -delete` — removes the link and nothing else: what it pointed to
/// is untouched byte for byte, outside the module and inside it.
#[test]
fn rm_of_a_link_out_of_a_module_removes_the_link_and_nothing_else() {
    let served = Served::new(false);
    let before = served.outside_now();
    let watch = served.watch_outside();
    for (n, verb) in [
        &["rm", "-y"][..],
        &["rm", "-y", "-r"][..],
        &["find", "-delete", "-y"][..],
    ]
    .into_iter()
    .enumerate()
    {
        let case = format!("gone{n}");
        served.push_links(End::A, &case);
        for way in WAYS {
            let link = format!("{}{case}/{}", served.at(End::A), way.name());
            let args: Vec<&str> = if verb[0] == "find" {
                vec!["find", &link, "-delete", "-y"]
            } else {
                let mut args = verb.to_vec();
                args.push(&link);
                args
            };
            let output = served.blit(&args);
            let what = said(&format!("{args:?}"), &output);
            assert_eq!(output.status.code(), Some(0), "{what}");
            let case_dir = served.module(End::A).join(&case);
            assert!(
                fs::symlink_metadata(case_dir.join(way.name())).is_err(),
                "{what}: the link is gone"
            );
            assert_eq!(
                fs::read(case_dir.join("inner/g.txt")).unwrap(),
                INSIDE,
                "{what}: what a link inside led to is kept"
            );
        }
    }
    watch.assert_nothing("the links removed");
    assert_eq!(served.outside_now(), before, "outside, byte for byte");
}

/// AC-10 (8): a module exported read-only — here a second daemon serving
/// the same directory, read-only, so that the links in it are the links a
/// transfer made through the first. A pull, `ls`, `du` and `find` through a
/// link out of it are refused as they are where the module may be written,
/// in the same words (but for the address); every change asked of it —
/// a push into the link, a push of a tree through it, `rm` and
/// `find -delete` through it, `rm` of the link itself — is refused, exit 1,
/// and nothing is made, changed or removed in the module or outside it.
#[test]
fn a_read_only_module_refuses_the_same_and_makes_nothing() {
    let served = Served::new(false);
    served.push_links(End::A, "ro");
    let read_only = spawn_daemon(
        &served.ctx.workspace,
        "read_only",
        served.module(End::A),
        &DaemonOptions {
            read_only: true,
            ..Default::default()
        },
    );
    let at = |port: u16, way: Way| format!("127.0.0.1:{port}:/test/ro/{}/", way.name());
    let module_before = tree_and_bytes(served.module(End::A));
    let before = served.outside_now();
    let watch = served.watch_outside();
    for way in [Way::OutAbsolute, Way::OutRelative] {
        let dst = served.local("from-read-only");
        let dst = format!("{}/", dst.display());
        for verb in [&["copy"][..], &["ls"][..], &["du"][..], &["find"][..]] {
            let words = |port: u16| {
                let start = at(port, way);
                let mut args = verb.to_vec();
                if verb[0] == "copy" {
                    args.extend(["--yes", "--retries", "0", &start, &dst]);
                } else {
                    args.push(&start);
                }
                let output = served.blit(&args);
                let what = said(&format!("{args:?}"), &output);
                assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
                String::from_utf8_lossy(&output.stderr).replace(&port.to_string(), "PORT")
            };
            assert_eq!(
                words(read_only.port),
                words(served.port(End::A)),
                "{verb:?} {way:?}: refused in the same words where the module is read-only"
            );
        }
        let src = a_tree_to_push(&served, "to-read-only");
        let tree = served.local("tree-to-read-only");
        fs::create_dir_all(tree.join(way.name())).unwrap();
        fs::write(tree.join(way.name()).join("g.txt"), b"PUSHED!").unwrap();
        let into = at(read_only.port, way);
        let file = format!("{into}g.txt");
        let link = into.trim_end_matches('/').to_string();
        let ro_case = format!("127.0.0.1:{}:/test/ro/", read_only.port);
        let src_arg = format!("{}/", src.display());
        let tree_arg = format!("{}/", tree.display());
        for args in [
            vec![
                "copy",
                "--yes",
                "--retries",
                "0",
                src_arg.as_str(),
                into.as_str(),
            ],
            vec![
                "mirror",
                "--yes",
                "--retries",
                "0",
                src_arg.as_str(),
                into.as_str(),
            ],
            vec![
                "move",
                "--yes",
                "--retries",
                "0",
                src_arg.as_str(),
                into.as_str(),
            ],
            vec![
                "copy",
                "--yes",
                "--retries",
                "0",
                tree_arg.as_str(),
                ro_case.as_str(),
            ],
            vec!["rm", "-y", file.as_str()],
            vec!["rm", "-y", link.as_str()],
            vec!["rm", "-y", "-r", link.as_str()],
            vec!["find", into.as_str(), "-delete", "-y"],
            vec!["find", link.as_str(), "-delete", "-y"],
        ] {
            let output = served.blit(&args);
            let what = said(&format!("{args:?}"), &output);
            assert_eq!(output.status.code(), Some(EXIT_REFUSED), "{what}");
        }
        assert!(src.join("sub/q.txt").exists(), "a move's source is kept");
    }
    watch.assert_nothing("a read-only module");
    assert_eq!(served.outside_now(), before, "outside, byte for byte");
    assert_eq!(
        tree_and_bytes(served.module(End::A)),
        module_before,
        "nothing is made, changed or removed in the module"
    );
}

/// A relay on the loopback to `target`, every connection carried both ways,
/// which holds what the asker sends from the moment the system tells that
/// `watched` — a directory of the module — has been opened (by the
/// daemon's walk, which holds it by descriptor from then on) until the test
/// releases it. What the asker sends after that moment is, at the earliest,
/// its need for what the walk found there: the daemon reads nothing of it
/// before the release. So the exchange the test makes while it holds falls
/// between the walk and the read, every time.
struct HoldingRelay {
    port: u16,
    gate: Arc<Gate>,
}

/// Whether the asker's bytes pass: `Open` until the watched directory is
/// opened, then `Held` until `Released`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Passage {
    Open,
    Held,
    Released,
}

struct Gate {
    opened: OwnedFd,
    passage: Mutex<Passage>,
    changed: Condvar,
}

impl Gate {
    /// Wait here while held; hold from now if the watched directory has
    /// been opened since it was last asked.
    fn pass(&self) {
        let mut passage = self.passage.lock().unwrap();
        if *passage == Passage::Open {
            let mut events = [0u8; 4096];
            // SAFETY: the buffer is writable for its length.
            let read = unsafe {
                libc::read(
                    self.opened.as_raw_fd(),
                    events.as_mut_ptr().cast(),
                    events.len(),
                )
            };
            if read > 0 {
                *passage = Passage::Held;
                self.changed.notify_all();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while *passage == Passage::Held && Instant::now() < deadline {
            passage = self
                .changed
                .wait_timeout(passage, Duration::from_millis(100))
                .unwrap()
                .0;
        }
    }

    /// Wait until the asker is held.
    fn wait_held(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut passage = self.passage.lock().unwrap();
        while *passage != Passage::Held && Instant::now() < deadline {
            passage = self
                .changed
                .wait_timeout(passage, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        *passage == Passage::Held
    }

    fn release(&self) {
        *self.passage.lock().unwrap() = Passage::Released;
        self.changed.notify_all();
    }
}

impl HoldingRelay {
    fn to(target: u16, watched: &Path) -> Self {
        let opened = an_inotify_instance();
        let wd = a_watch(
            &opened,
            watched,
            libc::IN_OPEN | libc::IN_DONT_FOLLOW | libc::IN_ONLYDIR,
        );
        // An open of the directory by another process that watches new
        // directories as they are made — not the daemon's walk — let go
        // before the asker is gated on the next.
        settled(&opened, &[(wd, watched.to_path_buf())]);
        let gate = Arc::new(Gate {
            opened,
            passage: Mutex::new(Passage::Open),
            changed: Condvar::new(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the relay");
        let port = listener.local_addr().unwrap().port();
        let held = Arc::clone(&gate);
        std::thread::spawn(move || {
            for inbound in listener.incoming() {
                let Ok(inbound) = inbound else { return };
                let Ok(outbound) = TcpStream::connect(("127.0.0.1", target)) else {
                    return;
                };
                let (inbound2, outbound2) =
                    (inbound.try_clone().unwrap(), outbound.try_clone().unwrap());
                let gate = Arc::clone(&held);
                std::thread::spawn(move || carry(inbound, outbound, Some(gate)));
                std::thread::spawn(move || carry(outbound2, inbound2, None));
            }
        });
        Self { port, gate }
    }
}

/// Bytes carried from `from` to `to` until either closes — each piece the
/// asker sends let through `gate` first.
fn carry(mut from: TcpStream, mut to: TcpStream, gate: Option<Arc<Gate>>) {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if let Some(gate) = &gate {
                    gate.pass();
                }
                if to.write_all(&buffer[..read]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
}

/// AC-10 (5) and (7), driven as a real race through the real binaries: the
/// daemon serving a pull has walked a directory of its module, `tree/sub`,
/// and listed its file; at that moment — the relay holds the asker, so the
/// daemon cannot have been asked for the file yet — `sub` is exchanged for a
/// link out of the module that a TRANSFER made (pushed in beforehand, as
/// `bait`), and the relay lets go. The daemon is then asked for `sub/f.txt`
/// and must not follow the link to the file of the same name and size
/// outside: that entry fails, exit 2, everything else arrives, and nothing
/// outside is opened. A pull to this machine and daemon to daemon. The
/// control, nothing exchanged, copies the whole tree.
#[test]
fn a_directory_exchanged_for_a_link_out_between_the_walk_and_the_read_is_not_followed() {
    for d2d in [false, true] {
        for exchanged in [false, true] {
            let served = Served::new(d2d);
            let route = format!(
                "{}, {}",
                if d2d { "daemon to daemon" } else { "pull" },
                if exchanged {
                    "exchanged"
                } else {
                    "the control"
                }
            );
            let module = served.module(End::A).to_path_buf();
            // The link out, put in the module by a transfer.
            let bait_src = served.local("bait");
            symlink(served.outside.join("dir"), bait_src.join("bait")).unwrap();
            let pushed = served.blit(&[
                "copy",
                "--yes",
                "--retries",
                "0",
                &format!("{}/", bait_src.display()),
                &served.at(End::A),
            ]);
            assert_eq!(pushed.status.code(), Some(0), "{}", said(&route, &pushed));
            assert!(link_at(&module.join("bait")).is_some(), "{route}");
            // What is read: `tree/sub/g.txt`, the size of the file outside
            // of the same name.
            fs::create_dir_all(module.join("tree/sub")).unwrap();
            fs::write(module.join("tree/sub/g.txt"), INSIDE).unwrap();
            fs::write(module.join("tree/top.txt"), b"top").unwrap();

            // The module's own root: nothing this pull does opens it (the
            // daemon reaches `tree` from it by descriptor, `O_PATH`), so an
            // open of it while the guard runs is another process reading the
            // whole tree — a file watcher's — which can open `tree/sub` too
            // and close the relay's gate before the walk has.
            let readers = an_inotify_instance();
            let readers_watch = [(
                a_watch(
                    &readers,
                    &module,
                    libc::IN_OPEN | libc::IN_DONT_FOLLOW | libc::IN_ONLYDIR,
                ),
                module.clone(),
            )];
            settled(&readers, &readers_watch);
            let relay = HoldingRelay::to(served.port(End::A), &module.join("tree/sub"));
            let before = served.outside_now();
            let watch = served.watch_outside();
            let (dst, landed) = if d2d {
                (
                    format!("{}got/", served.at(End::B)),
                    served.module(End::B).join("got"),
                )
            } else {
                let dir = served.local("got");
                (format!("{}/", dir.display()), dir)
            };
            let mut copy = Command::new(common::cli_bin());
            copy.arg("--config-dir")
                .arg(&served.ctx.config_dir)
                .args(["copy", "--yes", "--json", "--retries", "0"])
                .arg(format!("127.0.0.1:{}:/test/tree/", relay.port))
                .arg(&dst);
            let ran = std::thread::spawn(move || run_with_timeout(copy, Duration::from_secs(120)));
            assert!(
                relay.gate.wait_held(),
                "{route}: the daemon never walked `tree/sub`"
            );
            if exchanged {
                fs::rename(module.join("tree/sub"), module.join("sub.saved")).unwrap();
                fs::rename(module.join("bait"), module.join("tree/sub")).unwrap();
            }
            relay.gate.release();
            let output = ran.join().expect("the copy ran");
            let what = said(&route, &output);
            let root = module.join("");
            let read_meanwhile: Vec<String> = told_on(&readers, &readers_watch, false)
                .iter()
                .filter(|(place, _)| *place == root)
                .map(said_of)
                .collect();
            assert!(
                read_meanwhile.is_empty(),
                "{route}: another process read the whole module while the guard ran (its own \
                 root, which nothing this pull does opens, was opened: {read_meanwhile:?}) — a \
                 file watcher? What it opened cannot be told from the daemon's walk, so the \
                 relay's moment cannot be trusted; this guard cannot run where its temporary \
                 directory is watched so\n{what}"
            );
            assert_eq!(fs::read(landed.join("top.txt")).unwrap(), b"top", "{what}");
            if exchanged {
                assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
                let summary = json(&output);
                let failed: Vec<&str> = summary["failures"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{what}"))
                    .iter()
                    .map(|failure| failure["relative_path"].as_str().unwrap())
                    .collect();
                assert_eq!(failed, ["sub/g.txt"], "{what}");
                assert_ne!(
                    fs::read(landed.join("sub/g.txt")).ok().as_deref(),
                    Some(OUTSIDE),
                    "{what}: nothing outside arrives"
                );
            } else {
                assert_eq!(output.status.code(), Some(0), "{what}");
                assert_eq!(
                    fs::read(landed.join("sub/g.txt")).unwrap(),
                    INSIDE,
                    "{what}"
                );
            }
            watch.assert_nothing(&route);
            assert_eq!(
                served.outside_now(),
                before,
                "{route}: outside, byte for byte"
            );
        }
    }
}

/// Two names in a module exchanged, over and over until stopped — a
/// directory of the module and a link out of it, each at the other's name in
/// turn, in one call each time (`renameat2`, `RENAME_EXCHANGE`), as fast as
/// the system makes them: a name a request looks at and then uses is, at
/// any moment, either.
struct Exchanging {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<u64>>,
}

impl Exchanging {
    fn start(one: &Path, other: &Path) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (one, other) = (
            CString::new(one.as_os_str().as_bytes()).unwrap(),
            CString::new(other.as_os_str().as_bytes()).unwrap(),
        );
        let stopping = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let exchange = || {
                // SAFETY: both names are NUL-terminated and outlive the call.
                let done = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        libc::AT_FDCWD,
                        one.as_ptr(),
                        libc::AT_FDCWD,
                        other.as_ptr(),
                        libc::RENAME_EXCHANGE,
                    )
                };
                assert_eq!(done, 0, "exchange: {}", std::io::Error::last_os_error());
            };
            let mut exchanges = 0u64;
            while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                exchange();
                exchanges += 1;
            }
            // Each name left as it was.
            if exchanges % 2 == 1 {
                exchange();
            }
            exchanges
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    /// Stopped, each name as it was; how many exchanges were made.
    fn stop(mut self) -> u64 {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.take().unwrap().join().expect("the exchanges")
    }
}

impl Drop for Exchanging {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How many times each request is made while its name is exchanged.
const ATTEMPTS: usize = 80;

/// A case `race` of daemon A's module: `flip/`, a directory holding
/// `inside-name.txt`, and `flip-out`, a link out of the module to `target`
/// that a transfer made.
fn a_name_to_exchange(served: &Served, target: &Path) -> (PathBuf, PathBuf) {
    let case = served.module(End::A).join("race");
    fs::create_dir_all(case.join("flip")).unwrap();
    fs::write(case.join("flip/inside-name.txt"), INSIDE).unwrap();
    let src = served.local("flip-out");
    symlink(target, src.join("flip-out")).unwrap();
    let pushed = served.blit(&[
        "copy",
        "--yes",
        "--retries",
        "0",
        &format!("{}/", src.display()),
        &format!("{}race/", served.at(End::A)),
    ]);
    assert_eq!(
        pushed.status.code(),
        Some(0),
        "{}",
        said("flip-out", &pushed)
    );
    assert!(link_at(&case.join("flip-out")).is_some());
    (case.join("flip"), case.join("flip-out"))
}

/// AC-10 (5), a real race through the real binaries, for every listing a
/// daemon makes for a client: `ls`, `find`, `du -a` and the completion of a
/// path, each asked again and again of `HOST:/m/race/flip/` while that name
/// is exchanged with a link out of the module, as fast as the system
/// exchanges names — so that between a request's look at the name and its
/// use of it, the other stands there. Nothing outside may be listed: no
/// name the directory outside holds is answered, and the system tells of
/// no open of it.
#[test]
fn a_listing_of_a_name_exchanged_for_a_link_out_lists_nothing_outside() {
    let served = Served::new(false);
    let (flip, flip_out) = a_name_to_exchange(&served, &served.outside.join("dir"));
    let start = format!("{}race/flip/", served.at(End::A));
    let watch = served.watch_outside();
    let exchanging = Exchanging::start(&flip, &flip_out);
    let mut answered_outside = Vec::new();
    let (mut answered_inside, mut refused) = (0, 0);
    'asked: for attempt in 0..ATTEMPTS {
        for args in [
            vec!["completions", "remote", start.as_str()],
            vec!["ls", start.as_str()],
            vec!["find", start.as_str()],
            vec!["du", "-a", start.as_str()],
        ] {
            let output = served.blit(&args);
            let text = String::from_utf8_lossy(&output.stdout);
            // `g.txt` and `deep` are what the directory outside holds.
            if text.contains("g.txt") || text.contains("deep") {
                answered_outside.push(said(&format!("attempt {attempt}: {args:?}"), &output));
                break 'asked;
            }
            answered_inside += usize::from(text.contains("inside-name.txt"));
            refused += usize::from(!output.status.success());
        }
    }
    let exchanges = exchanging.stop();
    assert!(exchanges > 0, "the names were exchanged");
    eprintln!("{exchanges} exchanges: {answered_inside} answered inside, {refused} refused");
    assert!(
        answered_outside.is_empty(),
        "a listing answered with what lies outside the module ({exchanges} exchanges): \
         {answered_outside:#?}"
    );
    watch.assert_nothing("listings of a name exchanged for a link out");
    // And the race was met both ways: a request found the module's
    // directory at the name, and one found the link there.
    assert!(
        answered_inside > 0 && refused > 0,
        "{answered_inside} answered inside, {refused} refused"
    );
}

/// AC-10 (5), the same race for what a daemon MEASURES for a client: `df`
/// of `HOST:/m/race/flip/` while that name is exchanged with a link out of
/// the module to another filesystem (`/proc`, which holds no blocks). No
/// answer may be that filesystem's.
#[test]
fn df_of_a_name_exchanged_for_a_link_out_measures_nothing_outside() {
    let served = Served::new(false);
    let (flip, flip_out) = a_name_to_exchange(&served, Path::new("/proc"));
    let start = format!("{}race/flip/", served.at(End::A));
    let module_total = {
        let output = served.blit(&["df", "--json", &start]);
        assert_eq!(output.status.code(), Some(0), "{}", said("df", &output));
        json(&output)["total_bytes"].as_u64().expect("a total")
    };
    assert_ne!(module_total, 0, "the module's filesystem holds blocks");
    let exchanging = Exchanging::start(&flip, &flip_out);
    let mut measured_outside = Vec::new();
    for attempt in 0..ATTEMPTS * 2 {
        let output = served.blit(&["df", "--json", &start]);
        if output.status.success() && json(&output)["total_bytes"].as_u64() != Some(module_total) {
            measured_outside.push(said(&format!("attempt {attempt}"), &output));
            break;
        }
    }
    let exchanges = exchanging.stop();
    assert!(exchanges > 0, "the names were exchanged");
    assert!(
        measured_outside.is_empty(),
        "df answered for a filesystem outside the module ({exchanges} exchanges): \
         {measured_outside:#?}"
    );
}

/// AC-10 (1) to (3) and (7), and the words: a refusal of a way out of a
/// module tells nothing of what lies outside it. Each verb, at each daemon,
/// is asked through a link out to a directory that is there and through one
/// to a place outside where nothing is: the two are refused alike — the
/// same exit status, the same words but for the link's own name — and no
/// refusal names a path of the daemon's machine, neither its module's root
/// nor where a link leads. Told apart, any client that may put a link in a
/// module could ask the daemon whether a path on its machine exists, and
/// where a link outside the module leads.
#[test]
fn a_refusal_through_a_link_out_tells_nothing_of_what_lies_outside() {
    let served = Served::new(true);
    for end in [End::A, End::B] {
        let src = served.local("probes");
        symlink(served.outside.join("dir"), src.join("to-there")).unwrap();
        symlink(served.outside.join("not-there"), src.join("to-nothing")).unwrap();
        let output = served.blit(&[
            "copy",
            "--yes",
            "--json",
            "--retries",
            "0",
            &format!("{}/", src.display()),
            &format!("{}probe/", served.at(end)),
        ]);
        assert_eq!(output.status.code(), Some(0), "{}", said("probes", &output));
        assert_eq!(
            json(&output)["links_made"],
            2,
            "{}",
            said("probes", &output)
        );
    }
    fs::create_dir_all(served.module(End::A).join("probe-src")).unwrap();
    fs::write(served.module(End::A).join("probe-src/s.txt"), b"s").unwrap();
    let push_src = format!("{}/", a_tree_to_push(&served, "probe-push").display());
    let pulled_to = format!("{}/", served.local("probe-pulled").display());
    let (a, b) = (served.at(End::A), served.at(End::B));
    let commands = |link: &str| -> Vec<Vec<String>> {
        let through = |host: &str| format!("{host}probe/{link}/");
        let run = |verb: &str, src: String, dst: String| {
            vec![
                verb.into(),
                "--yes".into(),
                "--retries".into(),
                "0".into(),
                src,
                dst,
            ]
        };
        vec![
            vec!["ls".into(), through(&a)],
            vec!["du".into(), through(&a)],
            vec!["find".into(), through(&a)],
            vec!["find".into(), through(&a), "-delete".into(), "-y".into()],
            vec!["df".into(), through(&a)],
            vec!["completions".into(), "remote".into(), through(&a)],
            vec!["rm".into(), "-y".into(), format!("{}x", through(&a))],
            run("copy", through(&a), pulled_to.clone()),
            run("mirror", through(&a), pulled_to.clone()),
            run("copy", push_src.clone(), through(&a)),
            run("mirror", push_src.clone(), through(&a)),
            run("copy", push_src.clone(), format!("{}new/", through(&a))),
            run("copy", through(&a), format!("{b}probe-got/")),
            run("copy", format!("{a}probe-src/"), through(&b)),
        ]
    };
    let daemon_paths = [
        served.module(End::A).display().to_string(),
        served.module(End::B).display().to_string(),
        served.outside.display().to_string(),
    ];
    let mut told_apart = Vec::new();
    for (there, nothing) in commands("to-there").into_iter().zip(commands("to-nothing")) {
        let ask = |args: &[String]| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            served.blit(&args)
        };
        let (to_there, to_nothing) = (ask(&there), ask(&nothing));
        let words = |output: &Output, link: &str| {
            String::from_utf8_lossy(&output.stderr).replace(link, "LINK")
        };
        let what = format!(
            "{}\n{}",
            said(&format!("{there:?}"), &to_there),
            said(&format!("{nothing:?}"), &to_nothing)
        );
        for output in [&to_there, &to_nothing] {
            assert!(!output.status.success(), "refused: {what}");
        }
        let named = [&to_there, &to_nothing].iter().any(|output| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            daemon_paths
                .iter()
                .any(|path| stderr.contains(path.as_str()))
        });
        if named
            || to_there.status.code() != to_nothing.status.code()
            || words(&to_there, "to-there") != words(&to_nothing, "to-nothing")
        {
            told_apart.push(what);
        }
    }
    assert!(
        told_apart.is_empty(),
        "{} of the refusals tell what lies outside — by a path of the daemon's, or by \
         telling the two links apart: {told_apart:#?}",
        told_apart.len()
    );
}
