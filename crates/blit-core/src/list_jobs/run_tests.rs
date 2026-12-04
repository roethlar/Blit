//! LIST_JOBS "Running", through the local session: a list's entries are the
//! manifest — each reached beneath the source's root as what it was when the
//! list was resolved, only listed folders walked.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::selection::{RunEntry, RunSkip, Selection};
use super::{resolve, ResolveRequest};
use crate::transfer_session::local::{run_local_session, LocalMirrorOptions, LocalMirrorSummary};

struct Tree {
    _tmp: tempfile::TempDir,
    #[cfg_attr(not(unix), allow(dead_code))]
    root: PathBuf,
    src: PathBuf,
    dst: PathBuf,
}

fn tree() -> Tree {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (src, dst) = (root.join("src"), root.join("dst"));
    std::fs::create_dir_all(src.join("photos/trip")).unwrap();
    std::fs::create_dir_all(src.join("other")).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("a.txt"), b"a").unwrap();
    std::fs::write(src.join("b.txt"), b"b").unwrap();
    std::fs::write(src.join("photos/p1.jpg"), b"p1").unwrap();
    std::fs::write(src.join("photos/trip/p2.jpg"), b"p2").unwrap();
    std::fs::write(src.join("other/o.txt"), b"o").unwrap();
    Tree {
        _tmp: tmp,
        root,
        src,
        dst,
    }
}

fn entries_of(src: &Path, list: &str, within: Option<&Path>) -> Arc<Vec<RunEntry>> {
    let resolved = resolve(&ResolveRequest {
        list: list.as_bytes(),
        list_name: "list.txt",
        source: src,
        destination_within: within,
    })
    .unwrap();
    let selection = Selection::of(&resolved);
    selection.check().unwrap();
    Arc::new(selection.run_entries().unwrap())
}

async fn run(src: &Path, dst: &Path, entries: Arc<Vec<RunEntry>>) -> LocalMirrorSummary {
    run_with(src, dst, entries, crate::fs_enum::FileFilter::default()).await
}

async fn run_with(
    src: &Path,
    dst: &Path,
    entries: Arc<Vec<RunEntry>>,
    filter: crate::fs_enum::FileFilter,
) -> LocalMirrorSummary {
    run_local_session(
        src,
        dst,
        LocalMirrorOptions {
            perf_history: false,
            filter,
            selection: Some(entries),
            ..LocalMirrorOptions::default()
        },
    )
    .await
    .expect("the run goes on past what it skips")
}

fn landed(dst: &Path) -> Vec<String> {
    let mut found: Vec<String> = walkdir::WalkDir::new(dst)
        .min_depth(1)
        .into_iter()
        .map(|entry| {
            let entry = entry.unwrap();
            entry
                .path()
                .strip_prefix(dst)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    found.sort();
    found
}

fn skips(summary: &LocalMirrorSummary) -> Vec<(u64, RunSkip)> {
    let selection = summary.selection.as_ref().expect("a selection's run");
    selection
        .skipped_named
        .iter()
        .map(|skipped| (skipped.number, skipped.why))
        .collect()
}

#[tokio::test]
async fn the_entries_are_the_manifest_and_a_listed_folder_is_walked_as_it_stands() {
    let tree = tree();
    let entries = entries_of(&tree.src, "photos\na.txt\n", None);
    // Added to the listed folder after the list was resolved: copied.
    std::fs::write(tree.src.join("photos/added.jpg"), b"new").unwrap();
    let summary = run(&tree.src, &tree.dst, entries).await;
    assert_eq!(
        landed(&tree.dst),
        [
            "a.txt",
            "photos",
            "photos/added.jpg",
            "photos/p1.jpg",
            "photos/trip",
            "photos/trip/p2.jpg"
        ]
    );
    assert_eq!(summary.files_failed, 0, "{summary:?}");
    let selection = summary.selection.as_ref().unwrap();
    assert_eq!((selection.entries, selection.skipped), (2, 0));
}

/// A folder the list does not name is never entered: one that cannot be
/// listed fails nothing; and a file in a folder that can be entered and
/// not listed is copied (AC-7).
#[cfg(unix)]
#[tokio::test]
async fn a_folder_the_list_does_not_name_is_never_entered() {
    use std::os::unix::fs::PermissionsExt as _;
    let tree = tree();
    std::fs::create_dir_all(tree.src.join("locked")).unwrap();
    std::fs::write(tree.src.join("locked/l.txt"), b"l").unwrap();
    std::fs::create_dir_all(tree.src.join("search-only")).unwrap();
    std::fs::write(tree.src.join("search-only/s.txt"), b"s").unwrap();
    let entries = entries_of(&tree.src, "a.txt\nsearch-only/s.txt\n", None);
    std::fs::set_permissions(
        tree.src.join("locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::fs::set_permissions(
        tree.src.join("search-only"),
        std::fs::Permissions::from_mode(0o311),
    )
    .unwrap();
    let summary = run(&tree.src, &tree.dst, entries).await;
    for (dir, mode) in [("locked", 0o755), ("search-only", 0o755)] {
        std::fs::set_permissions(tree.src.join(dir), std::fs::Permissions::from_mode(mode))
            .unwrap();
    }
    assert_eq!(
        landed(&tree.dst),
        ["a.txt", "search-only", "search-only/s.txt"]
    );
    assert_eq!(summary.files_failed, 0, "{summary:?}");
    assert!(summary.unreadable_paths.is_empty(), "{summary:?}");
}

/// An entry gone since the list was resolved, and one that is no longer
/// what it was — a folder where a file was, a file where a folder was — is
/// skipped and said by its number; the rest is copied.
#[tokio::test]
async fn an_entry_gone_or_no_longer_what_it_was_is_skipped_and_the_rest_is_copied() {
    let tree = tree();
    let entries = entries_of(&tree.src, "a.txt\nb.txt\nphotos\nother/o.txt\n", None);
    std::fs::remove_file(tree.src.join("a.txt")).unwrap();
    std::fs::remove_file(tree.src.join("b.txt")).unwrap();
    std::fs::create_dir(tree.src.join("b.txt")).unwrap();
    std::fs::remove_dir_all(tree.src.join("photos")).unwrap();
    std::fs::write(tree.src.join("photos"), b"now a file").unwrap();
    let summary = run(&tree.src, &tree.dst, entries).await;
    assert_eq!(landed(&tree.dst), ["other", "other/o.txt"]);
    assert_eq!(
        skips(&summary),
        vec![
            (1, RunSkip::Gone),
            (2, RunSkip::NowA(super::NowIs::Folder)),
            (3, RunSkip::NowA(super::NowIs::File)),
        ]
    );
    assert_eq!(summary.selection.as_ref().unwrap().skipped, 3);
}

/// A listed file, and a folder above a listed file, exchanged for a link
/// since the list was resolved: skipped and said, and nothing is read
/// through the link — what lies outside has the same names and sizes.
#[cfg(unix)]
#[tokio::test]
async fn an_entry_or_a_folder_above_it_exchanged_for_a_link_is_not_read_through() {
    let tree = tree();
    let outside = tree.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("p1.jpg"), b"S1").unwrap();
    std::fs::write(outside.join("a.txt"), b"S").unwrap();
    let entries = entries_of(&tree.src, "photos/p1.jpg\na.txt\nb.txt\n", None);
    std::fs::rename(tree.src.join("photos"), tree.root.join("photos.saved")).unwrap();
    std::os::unix::fs::symlink(&outside, tree.src.join("photos")).unwrap();
    std::fs::remove_file(tree.src.join("a.txt")).unwrap();
    std::os::unix::fs::symlink(outside.join("a.txt"), tree.src.join("a.txt")).unwrap();
    let summary = run(&tree.src, &tree.dst, entries).await;
    assert_eq!(landed(&tree.dst), ["b.txt"]);
    assert_eq!(
        skips(&summary),
        vec![
            (1, RunSkip::ThroughALink),
            (2, RunSkip::NowA(super::NowIs::Link)),
        ]
    );
}

/// TREE_FIDELITY D2 on the selection's route: a folder above a listed file
/// exchanged for a link between the selection's look and the file's read is
/// not followed — the file fails as itself, and nothing outside is read.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_exchanged_for_a_link_before_a_listed_files_read_is_not_followed() {
    let tree = tree();
    let outside = tree.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("p1.jpg"), b"S1").unwrap();
    let entries = entries_of(&tree.src, "photos/p1.jpg\na.txt\n", None);
    let _seam = crate::rooted::exchange_for_a_link_before_its_read(&tree.src, "photos", &outside);
    let summary = run(&tree.src, &tree.dst, entries).await;
    assert!(
        std::fs::symlink_metadata(tree.src.join("photos")).is_ok_and(|d| d.is_symlink()),
        "the seam ran"
    );
    if let Ok(bytes) = std::fs::read(tree.dst.join("photos/p1.jpg")) {
        assert_ne!(bytes, b"S1", "what lies outside the source was copied");
    }
    assert_eq!(std::fs::read(tree.dst.join("a.txt")).unwrap(), b"a");
    assert_eq!(summary.files_failed, 1, "{summary:?}");
}

/// A destination inside a listed folder is not walked into, and an entry
/// inside the destination is skipped at the run as at resolving.
#[tokio::test]
async fn a_destination_inside_a_listed_folder_is_not_walked_into() {
    let tree = tree();
    let dst = tree.src.join("out");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join("old.txt"), b"x").unwrap();
    let entries = entries_of(&tree.src, ".\n", Some(Path::new("out")));
    let summary = run(&tree.src, &dst, entries).await;
    assert!(
        !dst.join("out").exists(),
        "the destination copied into itself"
    );
    assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"a");
    assert_eq!(summary.files_failed, 0, "{summary:?}");
    // An entry inside it, as a hand-edited job could hold one.
    let inside = Arc::new(vec![RunEntry {
        number: 1,
        names: vec![
            super::Name::Text("out".into()),
            super::Name::Text("old.txt".into()),
        ],
        was: super::Was::File,
    }]);
    let summary = run(&tree.src, &dst, inside).await;
    assert_eq!(skips(&summary), vec![(1, RunSkip::InsideTheDestination)]);
}

/// LIST_JOBS rule 2: the job's filter leaves out of a run what it leaves out
/// of any — a listed file too, and inside a listed folder — and that is no
/// skip.
#[tokio::test]
async fn the_jobs_filter_leaves_out_a_listed_entry_as_it_leaves_out_any() {
    let tree = tree();
    std::fs::write(tree.src.join("x.tmp"), b"t").unwrap();
    std::fs::write(tree.src.join("photos/y.tmp"), b"t").unwrap();
    let entries = entries_of(&tree.src, "x.tmp\nphotos\n", None);
    let mut filter = crate::fs_enum::FileFilter::default();
    filter.exclude_files = vec!["*.tmp".into()];
    let summary = run_with(&tree.src, &tree.dst, entries, filter).await;
    assert_eq!(
        landed(&tree.dst),
        [
            "photos",
            "photos/p1.jpg",
            "photos/trip",
            "photos/trip/p2.jpg"
        ]
    );
    assert_eq!(summary.selection.as_ref().unwrap().skipped, 0);
}

/// A job that holds no entry copies nothing and deletes nothing; the root
/// entry is the whole source.
#[tokio::test]
async fn a_job_of_no_entry_copies_nothing_and_the_root_entry_is_the_whole_source() {
    let tree = tree();
    let summary = run(&tree.src, &tree.dst, entries_of(&tree.src, "", None)).await;
    assert!(landed(&tree.dst).is_empty());
    assert_eq!(summary.selection.as_ref().unwrap().entries, 0);
    let summary = run(&tree.src, &tree.dst, entries_of(&tree.src, ".\n", None)).await;
    assert_eq!(
        landed(&tree.dst),
        [
            "a.txt",
            "b.txt",
            "other",
            "other/o.txt",
            "photos",
            "photos/p1.jpg",
            "photos/trip",
            "photos/trip/p2.jpg"
        ]
    );
    assert_eq!(summary.files_failed, 0);
}

/// A listed link is carried as the link itself (Linux); one exchanged for a
/// file since is skipped.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_listed_link_is_carried_as_the_link() {
    let tree = tree();
    std::os::unix::fs::symlink("photos/p1.jpg", tree.src.join("to-p1")).unwrap();
    std::os::unix::fs::symlink("nowhere", tree.src.join("dangling")).unwrap();
    let entries = entries_of(&tree.src, "to-p1\ndangling\n", None);
    std::fs::remove_file(tree.src.join("dangling")).unwrap();
    std::fs::write(tree.src.join("dangling"), b"a file now").unwrap();
    let summary = run(&tree.src, &tree.dst, entries).await;
    assert_eq!(
        std::fs::read_link(tree.dst.join("to-p1")).unwrap(),
        Path::new("photos/p1.jpg")
    );
    assert!(!tree.dst.join("dangling").exists());
    assert_eq!(
        skips(&summary),
        vec![(2, RunSkip::NowA(super::NowIs::File))]
    );
}

/// TREE_FIDELITY D3 (`tf-5e`): the job of a source typed `link`, nothing
/// after its name, carries the link itself, as the transfer holds it — what
/// it points to never looked at; typed `link/`, what it points to. A source
/// that was a file or a folder when its list was resolved and is a link by
/// the time the job runs is not read through: its root entry is now a link,
/// and an entry below it has a link on its way.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_job_of_a_source_typed_as_a_link_carries_the_link_itself() {
    let tree = tree();
    let link = tree.root.join("link");
    std::os::unix::fs::symlink("src", &link).unwrap();
    let entries = entries_of(&link, ".\n", None);
    assert_eq!(entries[0].was, super::Was::Link);
    let summary = run(&link, &tree.dst.join("link"), entries).await;
    assert_eq!(
        std::fs::read_link(tree.dst.join("link")).unwrap(),
        Path::new("src")
    );
    assert_eq!(landed(&tree.dst), ["link"]);
    assert_eq!((summary.links_made, summary.copied_files), (1, 0));
    assert!(skips(&summary).is_empty());

    let through = PathBuf::from(format!("{}/", link.display()));
    let dst = tree.root.join("through");
    std::fs::create_dir(&dst).unwrap();
    let entries = entries_of(&through, "a.txt\n", None);
    run(&through, &dst, entries).await;
    assert_eq!(landed(&dst), ["a.txt"]);

    // The link a file by the time its job runs: no longer what it was.
    let entries = entries_of(&link, ".\n", None);
    std::fs::remove_file(&link).unwrap();
    std::fs::write(&link, b"a file now").unwrap();
    let dst = tree.root.join("now-a-file");
    let summary = run(&link, &dst, entries).await;
    assert_eq!(
        skips(&summary),
        vec![(1, RunSkip::NowA(super::NowIs::File))]
    );
    assert!(std::fs::symlink_metadata(&dst).is_err(), "nothing made");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("src", &link).unwrap();

    let folder = tree.root.join("folder");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("f.txt"), b"f").unwrap();
    let one = tree.root.join("one.txt");
    std::fs::write(&one, b"one").unwrap();
    let (whole, below, file) = (
        entries_of(&folder, ".\n", None),
        entries_of(&folder, "f.txt\n", None),
        entries_of(&one, ".\n", None),
    );
    std::fs::rename(&folder, tree.root.join("folder.was")).unwrap();
    std::os::unix::fs::symlink("src", &folder).unwrap();
    std::fs::remove_file(&one).unwrap();
    std::os::unix::fs::symlink("src/a.txt", &one).unwrap();
    for (entries, dst, said) in [
        (whole, "w", RunSkip::NowA(super::NowIs::Link)),
        (below, "b", RunSkip::ThroughALink),
        (file, "f", RunSkip::NowA(super::NowIs::Link)),
    ] {
        let dst = tree.root.join(dst);
        std::fs::create_dir(&dst).unwrap();
        let source = if dst.ends_with("f") { &one } else { &folder };
        let summary = run(source, &dst, entries).await;
        assert_eq!(skips(&summary), vec![(1, said)], "{dst:?}");
        assert!(landed(&dst).is_empty(), "{dst:?}: {:?}", landed(&dst));
    }
}

/// Each entry is reached by descriptor: walked by path (as off Unix), the
/// same selection gives the same tree.
#[cfg(unix)]
#[tokio::test]
async fn the_selection_walked_by_path_gives_what_it_gives_by_descriptor() {
    let tree = tree();
    let entries = entries_of(&tree.src, "photos\na.txt\n", None);
    let by_descriptor = {
        let summary = run(&tree.src, &tree.dst, Arc::clone(&entries)).await;
        assert_eq!(summary.files_failed, 0);
        landed(&tree.dst)
    };
    let dst = tree.root.join("dst2");
    std::fs::create_dir_all(&dst).unwrap();
    let _by_path = crate::enumeration::walk_by_path_beneath(&tree.src);
    run(&tree.src, &dst, entries).await;
    assert_eq!(landed(&dst), by_descriptor);
}

/// A listed folder exchanged for another directory between the selection's
/// look at it and its hold on it is not walked: the hold is compared with
/// the look, and the entry is skipped as gone — nothing of the other
/// directory is copied.
#[cfg(unix)]
#[tokio::test]
async fn a_listed_folder_exchanged_between_its_look_and_its_hold_is_not_walked() {
    let tree = tree();
    let entries = entries_of(&tree.src, "photos\na.txt\n", None);
    let (at, aside) = (tree.src.join("photos"), tree.root.join("photos.aside"));
    let once = std::sync::Once::new();
    let under = at.clone();
    let _seam = crate::held::before_entering_under(&under, move |_| {
        once.call_once(|| {
            std::fs::rename(&at, &aside).unwrap();
            std::fs::create_dir(&at).unwrap();
            std::fs::write(at.join("other.jpg"), b"not the folder looked at").unwrap();
        });
    });
    let summary = run(&tree.src, &tree.dst, entries).await;
    assert!(!tree.dst.join("photos/other.jpg").exists(), "{summary:?}");
    assert!(!tree.dst.join("photos/p1.jpg").exists(), "{summary:?}");
    assert_eq!(std::fs::read(tree.dst.join("a.txt")).unwrap(), b"a");
    assert_eq!(skips(&summary), vec![(1, RunSkip::Gone)]);
}

/// A list's selection is a copy's: the local session refuses it under
/// `mirror` (which would delete what it does not name) and under `move`,
/// before anything is read, made or deleted.
#[tokio::test]
async fn a_selection_under_mirror_or_move_is_refused_by_the_session() {
    let tree = tree();
    std::fs::write(tree.dst.join("only.txt"), b"mine").unwrap();
    let entries = entries_of(&tree.src, "a.txt\n", None);
    for (mirror, moved) in [(true, false), (false, true)] {
        let refused = run_local_session(
            &tree.src,
            &tree.dst,
            LocalMirrorOptions {
                perf_history: false,
                mirror,
                source_removed_after: moved,
                selection: Some(Arc::clone(&entries)),
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect_err("refused");
        if mirror {
            assert!(
                refused
                    .downcast_ref::<crate::transfer_session::MirrorListRefusal>()
                    .is_some(),
                "{refused:#}"
            );
        }
        assert_eq!(landed(&tree.dst), ["only.txt"], "nothing changed");
        assert!(tree.src.join("a.txt").exists());
    }
}
