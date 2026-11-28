//! What a manifest entry is (TREE_FIDELITY D1, slice 3).
//!
//! A manifest entry ([`FileHeader`]) says what it is by a field of its own
//! (`kind`, contract 39): a regular file — what an entry without the field
//! means, and what every entry was before — or a directory. A directory has
//! no payload: it is never asked for, never put in a tar shard, never
//! resumed and never hashed. What it is is read from this field alone,
//! never from the shape of its name or its size of 0 (D-2026-11-24-1).
//! Contract 41 (slice 5): or a link, which holds its target and has no
//! payload either ([`crate::link`]).

use crate::generated::{FileHeader, ManifestEntryKind};

/// Whether `header` is a directory's entry.
pub fn is_directory(header: &FileHeader) -> bool {
    header.kind == ManifestEntryKind::Directory as i32
}

/// TREE_FIDELITY D1 (slice 5): whether `header` is a link's entry.
pub fn is_link(header: &FileHeader) -> bool {
    header.kind == ManifestEntryKind::Link as i32
}

/// Whether `header` is a regular file's entry — the one kind that has a
/// payload: asked for, put in a tar shard, resumed, hashed.
pub fn has_payload(header: &FileHeader) -> bool {
    header.kind == ManifestEntryKind::File as i32
}

/// What `header` is, as a kind — a file for a kind this build does not know
/// (which intake refuses before anything reads it so).
pub fn kind_of(header: &FileHeader) -> ManifestEntryKind {
    ManifestEntryKind::try_from(header.kind).unwrap_or(ManifestEntryKind::File)
}

/// The word a person is told an entry of `kind` is.
pub fn said(kind: ManifestEntryKind) -> &'static str {
    match kind {
        ManifestEntryKind::File => "file",
        ManifestEntryKind::Directory => "directory",
        ManifestEntryKind::Link => "link",
    }
}

/// Whether `header` says a kind this build knows. A peer of the same
/// contract sends no other; one that does is in breach of it.
pub fn is_known(header: &FileHeader) -> bool {
    ManifestEntryKind::try_from(header.kind).is_ok()
}

/// The entry of the directory named `relative_path` below the source (the
/// empty path for the source itself), with its exact bytes `raw` where its
/// name is not text. It carries nothing else: no size, no time, no mode.
pub fn directory_header(relative_path: String, raw_relative_path: Option<Vec<u8>>) -> FileHeader {
    FileHeader {
        relative_path,
        raw_relative_path,
        kind: ManifestEntryKind::Directory as i32,
        ..FileHeader::default()
    }
}

/// TREE_FIDELITY D9 (slices 4, 5): of `total` failed entries, how many are
/// directories and how many links — from the exact failed-path set a
/// summary carries: `paths` of them named, `kinds` saying what each is
/// (`failed_paths_kind`: none where every one is a file, else one for each),
/// `truncated` where the set was cut. `None` where the set cannot say it of
/// every one.
pub fn failed_by_kind(
    total: u64,
    paths: usize,
    kinds: &[i32],
    truncated: bool,
) -> Option<(u64, u64)> {
    let whole = !truncated && paths as u64 == total && (kinds.is_empty() || kinds.len() == paths);
    let count = |kind: ManifestEntryKind| kinds.iter().filter(|mark| **mark == kind as i32).count();
    whole.then(|| {
        (
            count(ManifestEntryKind::Directory) as u64,
            count(ManifestEntryKind::Link) as u64,
        )
    })
}

/// TREE_FIDELITY D9 (slices 4, 5): `total` entries said by what they are —
/// "2 file(s)", "1 file(s) and 1 directory", "1 file(s), 2 directories and
/// 1 link" — where `by_kind` (directories, links) says it of every one;
/// "N entries" where it does not. Words for people; nothing reads them.
pub fn entries_said(total: u64, by_kind: Option<(u64, u64)>) -> String {
    let Some((directories, links)) = by_kind else {
        return if total == 1 {
            "1 entry".to_string()
        } else {
            format!("{total} entries")
        };
    };
    let files = total.saturating_sub(directories).saturating_sub(links);
    let mut parts = Vec::new();
    if files > 0 || (directories == 0 && links == 0) {
        parts.push(format!("{files} file(s)"));
    }
    match directories {
        0 => {}
        1 => parts.push("1 directory".to_string()),
        n => parts.push(format!("{n} directories")),
    }
    match links {
        0 => {}
        1 => parts.push("1 link".to_string()),
        n => parts.push(format!("{n} links")),
    }
    match parts.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => format!("{total} entries"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_entries_are_said_by_what_they_are_where_the_set_says_it() {
        let (dir, link) = (
            ManifestEntryKind::Directory as i32,
            ManifestEntryKind::Link as i32,
        );
        let file = ManifestEntryKind::File as i32;
        assert_eq!(
            entries_said(2, failed_by_kind(2, 2, &[], false)),
            "2 file(s)"
        );
        assert_eq!(
            entries_said(3, failed_by_kind(3, 3, &[dir, file, link], false)),
            "1 file(s), 1 directory and 1 link"
        );
        assert_eq!(
            entries_said(2, failed_by_kind(2, 2, &[link, link], false)),
            "2 links"
        );
        assert_eq!(
            entries_said(70, failed_by_kind(70, 64, &[], true)),
            "70 entries"
        );
    }

    /// An entry that says nothing of its kind is a file, whatever its name
    /// or size: what an entry of an older record means.
    #[test]
    fn an_entry_without_a_kind_is_a_file_whatever_its_name_or_size() {
        for (path, size) in [("dir/", 0), ("", 0), ("a", 0), ("a/b", 12)] {
            let header = FileHeader {
                relative_path: path.to_string(),
                size,
                ..FileHeader::default()
            };
            assert!(!is_directory(&header), "{path:?}");
            assert!(is_known(&header));
        }
        let directory = directory_header("a/b".into(), None);
        assert!(is_directory(&directory));
        assert_eq!(
            (
                directory.size,
                directory.mtime_seconds,
                directory.permissions
            ),
            (0, 0, 0)
        );
        let unknown = FileHeader {
            kind: 7,
            ..FileHeader::default()
        };
        assert!(!is_known(&unknown) && !is_directory(&unknown));
    }
}
