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

#[cfg(test)]
mod tests {
    use super::*;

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
