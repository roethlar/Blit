//! TREE_FIDELITY D10 (slice 2): what decides what a `mirror` pass may delete
//! is read in the destination the deletions are made in — beneath the root
//! the pass holds, by name, never through a link — whatever the root's path
//! names once the pass has found it to be the root held.
//!
//! The spellings a destination stores its entries under (`Cache` for an
//! excluded `cache`, `aSS` for a source's `aß`) are a filesystem's that
//! folds case: each guard that needs one ASKS the filesystem its temporary
//! directory is on whether it folds, runs its whole case where it does, and
//! where it does not, runs what is true anywhere and says on standard error
//! that the folding case was not run. `scripts/linux/fold-run.sh` runs the
//! suite on one that folds.

use super::*;
use std::os::unix::fs::symlink;

/// Whether the filesystem `dir` is on folds case: `Probe` made, `PROBE`
/// looked for.
fn folds(dir: &Path) -> bool {
    let probe = dir.join("Probe");
    std::fs::write(&probe, b"").expect("a probe");
    let folds = dir.join("PROBE").exists();
    std::fs::remove_file(&probe).expect("the probe removed");
    folds
}

/// Said where a guard could not run its folding case — never a silent
/// pass. Written to standard error itself, past the test harness's capture.
fn folding_case_not_run(guard: &str) {
    use std::io::Write as _;
    // One write, so that no other test's line is put in the middle of it.
    let notice = format!(
        "{guard}: the folding case was NOT run — the temporary directory's filesystem does \
         not fold case (run it under scripts/linux/fold-run.sh); only what is true anywhere \
         was checked\n"
    );
    let _ = std::io::stderr().write_all(notice.as_bytes());
}

/// A directory that does not fold, on a filesystem that does: made empty,
/// its casefold flag cleared (`chattr -F`). `None` where the flag cannot be
/// cleared.
#[cfg(target_os = "linux")]
fn a_directory_that_does_not_fold(at: &Path) -> Option<()> {
    use std::os::unix::io::AsRawFd as _;
    const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
    const FS_IOC_SETFLAGS: libc::c_ulong = 0x4008_6602;
    const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;
    std::fs::create_dir(at).ok()?;
    let directory = std::fs::File::open(at).ok()?;
    let mut flags: libc::c_int = 0;
    // SAFETY: the descriptor is open; `flags` is an int the call fills.
    if unsafe { libc::ioctl(directory.as_raw_fd(), FS_IOC_GETFLAGS as _, &mut flags) } != 0 {
        return None;
    }
    flags &= !FS_CASEFOLD_FL;
    // SAFETY: as above; the call reads `flags`.
    if unsafe { libc::ioctl(directory.as_raw_fd(), FS_IOC_SETFLAGS as _, &flags) } != 0 {
        return None;
    }
    std::fs::write(at.join("Abc"), b"").ok()?;
    (!at.join("ABC").exists()).then_some(())
}

#[cfg(not(target_os = "linux"))]
fn a_directory_that_does_not_fold(_at: &Path) -> Option<()> {
    None
}

/// How a root's path is given away after the check before the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Away {
    /// Nothing exchanged: the control.
    Nothing,
    /// Another directory, on the same filesystem.
    AnotherDirectory,
    /// A link out of the destination.
    ALinkOut,
    /// Another directory that does not fold, on a filesystem that does.
    ADirectoryThatDoesNotFold,
}

/// A destination `dst` the pass holds, and beside it `outside/` (with its
/// own `outside.txt`); `build` fills the root held.
struct Tree {
    _tmp: tempfile::TempDir,
    dst: PathBuf,
    held: PathBuf,
    outside: PathBuf,
    folds: bool,
}

fn tree(build: impl FnOnce(&Path)) -> Tree {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical tempdir");
    let folds = folds(&base);
    let (dst, outside) = (base.join("dst"), base.join("outside"));
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("outside.txt"), b"outside").unwrap();
    build(&dst);
    Tree {
        held: base.join("dst.held"),
        _tmp: tmp,
        dst,
        outside,
        folds,
    }
}

impl Tree {
    /// After the check before the plan, `away` done to the root's path:
    /// the root held moved aside to `dst.held`, and in its place another
    /// directory — built by `other` — or a link to `outside/`, built by
    /// `other` too.
    fn give_away(&self, away: Away, other: impl Fn(&Path) + Send + 'static) -> Option<impl Drop> {
        if away == Away::Nothing {
            return None;
        }
        let (dst, held, outside) = (self.dst.clone(), self.held.clone(), self.outside.clone());
        Some(once_before_a_plan_is_walked(&self.dst, move || {
            std::fs::rename(&dst, &held).expect("move the root aside");
            match away {
                Away::ALinkOut => {
                    other(&outside);
                    symlink(&outside, &dst).expect("a link in its place");
                }
                Away::AnotherDirectory => {
                    std::fs::create_dir(&dst).expect("another directory");
                    other(&dst);
                }
                Away::ADirectoryThatDoesNotFold => {
                    a_directory_that_does_not_fold(&dst).expect("a directory that does not fold");
                    other(&dst);
                }
                Away::Nothing => unreachable!(),
            }
        }))
    }

    /// The root held, wherever it now is.
    fn root_held(&self, away: Away) -> PathBuf {
        if away == Away::Nothing {
            self.dst.clone()
        } else {
            self.held.clone()
        }
    }

    /// The ways a path is given away this filesystem can make.
    fn ways(&self) -> Vec<Away> {
        let mut ways = vec![Away::Nothing, Away::AnotherDirectory, Away::ALinkOut];
        if self.folds {
            ways.push(Away::ADirectoryThatDoesNotFold);
        }
        ways
    }
}

/// A `mirror` pass of `dst` beneath the root held, deleting within the
/// filter's scope (`--delete-scope` filtered): what it deleted.
fn pass(
    dst: &Path,
    source_files: &[&str],
    filter: &crate::fs_enum::FileFilter,
    pruned: &[String],
    within: &crate::copy::Within,
    canonical: &Path,
) -> (u64, u64) {
    mirror_delete_pass_keeping(
        dst,
        &source_files.iter().map(|name| name.to_string()).collect(),
        &[],
        &HashSet::new(),
        &[],
        filter,
        pruned,
        &crate::not_carried::Protection::default(),
        true,
        Some(canonical),
        Some(within),
        &AtomicBool::new(false),
        true,
        &mut |_, _| {},
        &crate::claims::DestinationClaims::new(),
    )
    .expect("the pass runs")
}

/// [`pass`], keeping what the source did not carry (`protecting`) — under
/// either delete scope (`tolerate_nonempty` is a filtered mirror's).
fn pass_protecting(
    dst: &Path,
    protecting: &crate::not_carried::Protection,
    within: &crate::copy::Within,
    canonical: &Path,
) -> (u64, u64) {
    mirror_delete_pass_keeping(
        dst,
        &HashSet::new(),
        &[],
        &HashSet::new(),
        &[],
        &crate::fs_enum::FileFilter::default(),
        &[],
        protecting,
        false,
        Some(canonical),
        Some(within),
        &AtomicBool::new(false),
        true,
        &mut |_, _| {},
        &crate::claims::DestinationClaims::new(),
    )
    .expect("the pass runs")
}

/// TREE_FIDELITY D10 (slice 4): what stands at the name of an entry the
/// source does not carry is kept in the spelling the destination stores it
/// under — the source's FIFO `Fifo`, the destination's `fifo/` on a
/// filesystem that folds case — that spelling read beneath the root held,
/// whatever the root's path names after the check. The root held's
/// extraneous file goes; nothing at the path or outside is touched. Read by
/// the path, the spelling was not found there and `fifo/` was deleted.
#[test]
fn a_name_not_carried_stored_in_another_spelling_is_kept_whatever_the_roots_path_names() {
    let guard =
        "a_name_not_carried_stored_in_another_spelling_is_kept_whatever_the_roots_path_names";
    let mut folded = false;
    for away in tree(|_| {}).ways() {
        let tree = tree(|dst| {
            std::fs::create_dir_all(dst.join("fifo")).unwrap();
            std::fs::write(dst.join("fifo/kept.bin"), b"kept").unwrap();
            std::fs::write(dst.join("extra.txt"), b"extraneous").unwrap();
        });
        folded = tree.folds;
        let (canonical, within) = held_root(&tree.dst);
        let _away = tree.give_away(away, |other| {
            std::fs::write(other.join("intruder.txt"), b"other").unwrap();
        });
        let protecting = crate::not_carried::Protection {
            names: vec!["Fifo".to_string()],
            ..Default::default()
        };
        let deleted = pass_protecting(&tree.dst, &protecting, &within, &canonical);
        let case = format!("{away:?}");
        let held = tree.root_held(away);
        assert!(
            !held.join("extra.txt").exists(),
            "{case}: the extraneous file goes"
        );
        if tree.folds {
            assert_eq!(
                std::fs::read(held.join("fifo/kept.bin")).ok().as_deref(),
                Some(&b"kept"[..]),
                "{case}: what stands at the name not carried, stored as `fifo`, is kept"
            );
            assert_eq!(deleted, (1, 0), "{case}");
        }
        nothing_else_touched(&tree, away, &case);
    }
    if !folded {
        folding_case_not_run(guard);
    }
}

/// TREE_FIDELITY D10 (slice 4, `tf-4c`): a directory the source has and does
/// not carry keeps its counterpart in the spelling the destination stores it
/// under — the source's `Photos`, the destination's empty `photos/` on a
/// filesystem that folds case — read beneath the root held, whatever the
/// root's path names after the check; what is in it is judged as ever: its
/// `old.jpg` goes, as does the root held's extraneous file. Where case is
/// kept, `photos/` is another name, and goes with what is in it.
#[test]
fn a_directory_kept_stored_in_another_spelling_is_kept_whatever_the_roots_path_names() {
    let guard = "a_directory_kept_stored_in_another_spelling_is_kept_whatever_the_roots_path_names";
    let mut folded = false;
    for away in tree(|_| {}).ways() {
        let tree = tree(|dst| {
            std::fs::create_dir_all(dst.join("photos")).unwrap();
            std::fs::write(dst.join("photos/old.jpg"), b"goes").unwrap();
            std::fs::write(dst.join("extra.txt"), b"extraneous").unwrap();
        });
        folded = tree.folds;
        let (canonical, within) = held_root(&tree.dst);
        let _away = tree.give_away(away, |other| {
            std::fs::write(other.join("intruder.txt"), b"other").unwrap();
        });
        let protecting = crate::not_carried::Protection {
            kept_directories: vec!["Photos".to_string()],
            ..Default::default()
        };
        let deleted = pass_protecting(&tree.dst, &protecting, &within, &canonical);
        let case = format!("{away:?}");
        let held = tree.root_held(away);
        assert!(!held.join("extra.txt").exists(), "{case}");
        assert!(
            !held.join("photos/old.jpg").exists(),
            "{case}: judged as ever"
        );
        if tree.folds {
            assert!(
                held.join("photos").is_dir(),
                "{case}: `photos` is `Photos`'s"
            );
            assert_eq!(deleted, (2, 0), "{case}");
        } else {
            assert!(!held.join("photos").exists(), "{case}: another name");
            assert_eq!(deleted, (2, 1), "{case}");
        }
        nothing_else_touched(&tree, away, &case);
    }
    if !folded {
        folding_case_not_run(guard);
    }
}

/// Nothing in what took the root's path, nor outside, was touched.
fn nothing_else_touched(tree: &Tree, away: Away, case: &str) {
    assert_eq!(
        std::fs::read(tree.outside.join("outside.txt"))
            .ok()
            .as_deref(),
        Some(&b"outside"[..]),
        "{case}: nothing outside the destination is deleted"
    );
    if matches!(
        away,
        Away::AnotherDirectory | Away::ADirectoryThatDoesNotFold
    ) {
        assert_eq!(
            std::fs::read(tree.dst.join("intruder.txt")).ok().as_deref(),
            Some(&b"other"[..]),
            "{case}: nothing in the directory put at the path is touched"
        );
    }
}

/// The root held, and what the pass is given of it.
fn held_root(dst: &Path) -> (PathBuf, crate::copy::Within) {
    let canonical = crate::path_safety::canonical_dest_root(dst).unwrap();
    let within = crate::copy::Within::hold(canonical.clone());
    (canonical, within)
}

/// An `--exclude cache` keeps the destination's `Cache/`, the spelling a
/// folding filesystem stores it under, from a `mirror` that deletes within
/// its filter's scope — the spelling read beneath the root held, whatever
/// the root's path names after the check: another directory, a link out,
/// or another directory that does not fold (then its own answer to "does
/// this fold" would skip the lookup). The root held's other extraneous file
/// goes; nothing at the path or outside is touched. Read by the path, the
/// spelling was not found there and `Cache/` was deleted.
#[test]
fn an_excluded_entry_stored_in_another_spelling_is_kept_whatever_the_roots_path_names() {
    let guard =
        "an_excluded_entry_stored_in_another_spelling_is_kept_whatever_the_roots_path_names";
    let mut folded = false;
    for away in tree(|_| {}).ways() {
        let tree = tree(|dst| {
            std::fs::create_dir_all(dst.join("Cache")).unwrap();
            std::fs::write(dst.join("Cache/kept.bin"), b"kept").unwrap();
            std::fs::write(dst.join("extra.txt"), b"extraneous").unwrap();
        });
        folded = tree.folds;
        let (canonical, within) = held_root(&tree.dst);
        let _away = tree.give_away(away, |other| {
            std::fs::write(other.join("intruder.txt"), b"other").unwrap();
        });
        let mut filter = crate::fs_enum::FileFilter::default();
        filter.exclude_files = vec!["cache".into()];
        let deleted = pass(&tree.dst, &[], &filter, &[], &within, &canonical);
        let case = format!("{away:?}");
        let held = tree.root_held(away);
        assert!(
            !held.join("extra.txt").exists(),
            "{case}: the extraneous file goes"
        );
        if tree.folds {
            assert_eq!(
                std::fs::read(held.join("Cache/kept.bin")).ok().as_deref(),
                Some(&b"kept"[..]),
                "{case}: the excluded entry, stored as `Cache`, is kept"
            );
            assert_eq!(deleted, (1, 0), "{case}");
        }
        nothing_else_touched(&tree, away, &case);
    }
    if !folded {
        folding_case_not_run(guard);
    }
}

/// What the source's walk pruned (`cache`, by a glob that names no literal,
/// `ca?he`) keeps the destination's `Cache/` — resolved beneath the root
/// held through the destination's own names, whatever the root's path
/// names after the check. Resolved by the path, nothing was found there and
/// `Cache/` was deleted.
#[test]
fn a_pruned_entry_stored_in_another_spelling_is_kept_whatever_the_roots_path_names() {
    let guard = "a_pruned_entry_stored_in_another_spelling_is_kept_whatever_the_roots_path_names";
    let mut folded = false;
    for away in tree(|_| {}).ways() {
        let tree = tree(|dst| {
            std::fs::create_dir_all(dst.join("Cache")).unwrap();
            std::fs::write(dst.join("Cache/kept.bin"), b"kept").unwrap();
            std::fs::write(dst.join("extra.txt"), b"extraneous").unwrap();
        });
        folded = tree.folds;
        let (canonical, within) = held_root(&tree.dst);
        let _away = tree.give_away(away, |other| {
            std::fs::write(other.join("intruder.txt"), b"other").unwrap();
        });
        let mut filter = crate::fs_enum::FileFilter::default();
        filter.exclude_files = vec!["ca?he".into()];
        let deleted = pass(
            &tree.dst,
            &[],
            &filter,
            &["cache".to_string()],
            &within,
            &canonical,
        );
        let case = format!("{away:?}");
        let held = tree.root_held(away);
        assert!(
            !held.join("extra.txt").exists(),
            "{case}: the extraneous file goes"
        );
        if tree.folds {
            assert_eq!(
                std::fs::read(held.join("Cache/kept.bin")).ok().as_deref(),
                Some(&b"kept"[..]),
                "{case}: the pruned entry, stored as `Cache`, is kept"
            );
            assert_eq!(deleted, (1, 0), "{case}");
        }
        nothing_else_touched(&tree, away, &case);
    }
    if !folded {
        folding_case_not_run(guard);
    }
}

/// A planned directory is kept only for what IT holds that the filter
/// leaves out — its listing read beneath the root held: the root held's
/// empty `empty/` goes, and its `logs/`, holding only an excluded
/// `x.log`, stays — whatever the root's path names after the check, there
/// an `empty/` that holds an excluded file and a `logs/` that is empty. On
/// every filesystem. Read by the path, the root held's `empty/` was kept for
/// what the other directory's held.
#[test]
fn a_planned_directory_is_kept_only_for_what_it_holds_beneath_the_root_held() {
    for away in [Away::Nothing, Away::AnotherDirectory, Away::ALinkOut] {
        let tree = tree(|dst| {
            std::fs::create_dir_all(dst.join("empty")).unwrap();
            std::fs::create_dir_all(dst.join("logs")).unwrap();
            std::fs::write(dst.join("logs/x.log"), b"left out").unwrap();
            std::fs::write(dst.join("extra.txt"), b"extraneous").unwrap();
        });
        let (canonical, within) = held_root(&tree.dst);
        let _away = tree.give_away(away, |other| {
            std::fs::write(other.join("intruder.txt"), b"other").unwrap();
            std::fs::create_dir_all(other.join("empty")).unwrap();
            std::fs::write(other.join("empty/y.log"), b"other").unwrap();
            std::fs::create_dir_all(other.join("logs")).unwrap();
        });
        let mut filter = crate::fs_enum::FileFilter::default();
        filter.exclude_files = vec!["*.log".into()];
        let deleted = pass(&tree.dst, &[], &filter, &[], &within, &canonical);
        let case = format!("{away:?}");
        let held = tree.root_held(away);
        assert!(
            !held.join("empty").exists(),
            "{case}: the empty directory goes — it holds nothing the filter leaves out"
        );
        assert!(
            held.join("logs/x.log").exists(),
            "{case}: the directory holding what the filter leaves out stays"
        );
        assert!(!held.join("extra.txt").exists(), "{case}");
        assert_eq!(deleted, (1, 1), "{case}: extra.txt and empty/");
        nothing_else_touched(&tree, away, &case);
        let other = if away == Away::ALinkOut {
            &tree.outside
        } else {
            &tree.dst
        };
        if away != Away::Nothing {
            assert!(other.join("empty/y.log").exists(), "{case}");
        }
    }
}

/// The pairing a folding filesystem makes of a source's name with the
/// destination's spelling of it — the source keeps `dir/aß`, the
/// destination stores it as `dir/aSS` — is asked beneath the root held:
/// `dir/aSS` is kept, and the root held's extraneous `dir/extra.txt` goes,
/// whatever the root's path names after the check. Asked of the path,
/// nothing there paired with `dir/aß`, and the source's own file was
/// deleted beneath the root held.
#[test]
fn a_source_name_the_destination_stores_in_another_spelling_is_kept_whatever_the_roots_path_names()
{
    let guard = "a_source_name_the_destination_stores_in_another_spelling_is_kept_whatever_the_roots_path_names";
    let mut folded = false;
    for away in tree(|_| {}).ways() {
        let tree = tree(|dst| {
            std::fs::create_dir_all(dst.join("dir")).unwrap();
            std::fs::write(dst.join("dir/aSS"), b"the source's").unwrap();
            std::fs::write(dst.join("dir/extra.txt"), b"extraneous").unwrap();
        });
        folded = tree.folds;
        let (canonical, within) = held_root(&tree.dst);
        let _away = tree.give_away(away, |other| {
            std::fs::write(other.join("intruder.txt"), b"other").unwrap();
            std::fs::create_dir_all(other.join("dir")).unwrap();
        });
        let filter = crate::fs_enum::FileFilter::default();
        let deleted = pass(
            &tree.dst,
            &["dir/a\u{df}"],
            &filter,
            &[],
            &within,
            &canonical,
        );
        let case = format!("{away:?}");
        let held = tree.root_held(away);
        assert!(
            !held.join("dir/extra.txt").exists(),
            "{case}: the extraneous file goes"
        );
        if tree.folds {
            assert_eq!(
                std::fs::read(held.join("dir/aSS")).ok().as_deref(),
                Some(&b"the source's"[..]),
                "{case}: the source's file, stored as `aSS`, is kept"
            );
            assert_eq!(deleted, (1, 0), "{case}");
        }
        nothing_else_touched(&tree, away, &case);
    }
    if !folded {
        folding_case_not_run(guard);
    }
}
