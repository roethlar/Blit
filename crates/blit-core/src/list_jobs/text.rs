//! LIST_JOBS rules 1 and 13: what a list's text is, and how its lines are
//! read — the same on every system, and nothing here touches a disk.
//!
//! A list is plain text: UTF-8, or UTF-16 or UTF-8 saved with a byte-order
//! mark (Windows PowerShell 5.1's `>` writes UTF-16 with one). Anything else
//! — bytes that are not text, a NUL — refuses the WHOLE list, and the
//! refusal says how to save it ([`ListRefusal`]). Its lines end at a line
//! feed, a carriage return before it belonging to the line end (`\r\n`). A
//! line that starts with `#` is a comment; an empty line is passed over;
//! every other line is a path exactly as written, spaces included.

use std::borrow::Cow;
use std::fmt;

/// Why a whole list was refused — a kind, never words to be read back
/// (D-2026-11-24-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRefusalKind {
    /// Bytes that are not UTF-8, with no byte-order mark to say otherwise.
    NotText,
    /// A byte-order mark says UTF-16, and what follows is not UTF-16: an odd
    /// number of bytes, or half of a character pair alone.
    NotUtf16,
    /// A NUL character: no path holds one, and a UTF-16 list saved without
    /// its byte-order mark reads as text full of them.
    HoldsNul,
}

/// A list refused whole (LIST_JOBS rule 13): nothing of it is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRefusal {
    pub kind: ListRefusalKind,
    /// The line where it was found, where there is one (1 is the first).
    pub line: Option<u64>,
}

impl fmt::Display for ListRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.kind {
            ListRefusalKind::NotText => "it holds bytes that are not text",
            ListRefusalKind::NotUtf16 => {
                "it begins with the mark of UTF-16 and what follows is not UTF-16"
            }
            ListRefusalKind::HoldsNul => {
                "it holds a NUL character (a UTF-16 list saved without its byte-order mark reads so)"
            }
        };
        match self.line {
            Some(line) => write!(f, "the list is not plain text: {what}, at line {line}")?,
            None => write!(f, "the list is not plain text: {what}")?,
        }
        f.write_str(
            ". Nothing of it was read. Save it as UTF-8 text, one path to a line (in \
             PowerShell: `... | Out-File -Encoding utf8 list.txt`), or as UTF-16 with a \
             byte-order mark, and give it again",
        )
    }
}

impl std::error::Error for ListRefusal {}

/// The list's text from its bytes, or why it is refused whole. A
/// byte-order mark is not part of the first line.
pub fn decode(bytes: &[u8]) -> Result<Cow<'_, str>, ListRefusal> {
    let text: Cow<'_, str> = if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        Cow::Borrowed(utf8(rest)?)
    } else if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        Cow::Owned(utf16(rest, u16::from_le_bytes)?)
    } else if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        Cow::Owned(utf16(rest, u16::from_be_bytes)?)
    } else {
        Cow::Borrowed(utf8(bytes)?)
    };
    if let Some(at) = text.find('\0') {
        return Err(ListRefusal {
            kind: ListRefusalKind::HoldsNul,
            line: Some(line_of(&text, at)),
        });
    }
    Ok(text)
}

fn utf8(bytes: &[u8]) -> Result<&str, ListRefusal> {
    std::str::from_utf8(bytes).map_err(|error| ListRefusal {
        kind: ListRefusalKind::NotText,
        line: Some(
            1 + bytes[..error.valid_up_to()]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count() as u64,
        ),
    })
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, ListRefusal> {
    let refused = || ListRefusal {
        kind: ListRefusalKind::NotUtf16,
        line: None,
    };
    let (pairs, odd) = bytes.as_chunks::<2>();
    if !odd.is_empty() {
        return Err(refused());
    }
    let units = pairs.iter().map(|pair| unit(*pair));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| refused())
}

/// The line (1 is the first) the byte at `at` of `text` lies on.
fn line_of(text: &str, at: usize) -> u64 {
    1 + text.as_bytes()[..at]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count() as u64
}

/// What one line of a list is (LIST_JOBS rule 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line<'a> {
    /// Nothing at all on it: passed over.
    Empty,
    /// It starts with `#`.
    Comment,
    /// A path, exactly as written — spaces included.
    Path(&'a str),
}

/// Each line of `text` with its number (1 is the first). A line ends at a
/// line feed; a carriage return just before it is the line end's, not the
/// path's. Text after the last line feed is a line; nothing after it is
/// none.
pub fn lines(text: &str) -> impl Iterator<Item = (u64, Line<'_>)> {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let pieces = (!text.is_empty()).then(|| body.split('\n'));
    pieces
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, piece)| {
            let piece = piece.strip_suffix('\r').unwrap_or(piece);
            let line = if piece.is_empty() {
                Line::Empty
            } else if piece.starts_with('#') {
                Line::Comment
            } else {
                Line::Path(piece)
            };
            (index as u64 + 1, line)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &[u8]) -> Vec<(u64, Line<'static>)> {
        let text = decode(bytes).expect("text").into_owned();
        let text: &'static str = Box::leak(text.into_boxed_str());
        lines(text).collect()
    }

    #[test]
    fn a_line_is_the_path_exactly_as_written() {
        assert_eq!(
            read(b"a.txt\n a.txt \n# note\n\nb c.txt\r\n#\n./#name\n"),
            vec![
                (1, Line::Path("a.txt")),
                (2, Line::Path(" a.txt ")),
                (3, Line::Comment),
                (4, Line::Empty),
                (5, Line::Path("b c.txt")),
                (6, Line::Comment),
                (7, Line::Path("./#name")),
            ]
        );
        // No line end at the last line; and none at all.
        assert_eq!(
            read(b"a\nb"),
            vec![(1, Line::Path("a")), (2, Line::Path("b"))]
        );
        assert_eq!(read(b""), vec![]);
        assert_eq!(read(b"\n"), vec![(1, Line::Empty)]);
        // A carriage return inside a line is the path's.
        assert_eq!(read(b"a\rb\n"), vec![(1, Line::Path("a\rb"))]);
    }

    #[test]
    fn utf8_with_or_without_its_mark_and_utf16_with_its_mark_are_read() {
        let lines_of = |bytes: &[u8]| read(bytes);
        let want = vec![(1, Line::Path("é a.txt")), (2, Line::Path("b"))];
        assert_eq!(lines_of("é a.txt\nb\n".as_bytes()), want);
        assert_eq!(lines_of(b"\xEF\xBB\xBF\xC3\xA9 a.txt\r\nb\r\n"), want);
        let mut le = vec![0xFF, 0xFE];
        let mut be = vec![0xFE, 0xFF];
        for unit in "é a.txt\r\nb\r\n".encode_utf16() {
            le.extend(unit.to_le_bytes());
            be.extend(unit.to_be_bytes());
        }
        assert_eq!(lines_of(&le), want);
        assert_eq!(lines_of(&be), want);
    }

    #[test]
    fn a_list_that_is_not_plain_text_is_refused_whole_and_says_how_to_save_it() {
        let refused = |bytes: &[u8]| decode(bytes).expect_err("refused");
        let not_text = refused(b"a.txt\nb\xFF.txt\n");
        assert_eq!(not_text.kind, ListRefusalKind::NotText);
        assert_eq!(not_text.line, Some(2));
        let nul = refused(b"a.txt\nb\0.txt\n");
        assert_eq!(nul.kind, ListRefusalKind::HoldsNul);
        assert_eq!(nul.line, Some(2));
        // UTF-16 without its mark: NULs.
        let mut unmarked = Vec::new();
        for unit in "a.txt\r\n".encode_utf16() {
            unmarked.extend(unit.to_le_bytes());
        }
        assert_eq!(refused(&unmarked).kind, ListRefusalKind::HoldsNul);
        // A mark, and then no UTF-16.
        assert_eq!(refused(b"\xFF\xFEa").kind, ListRefusalKind::NotUtf16);
        assert_eq!(
            refused(b"\xFF\xFE\x00\xD8a\x00").kind,
            ListRefusalKind::NotUtf16
        );
        // Every refusal says how to save the list.
        for refusal in [not_text, nul] {
            let said = refusal.to_string();
            assert!(said.contains("Nothing of it was read"), "{said}");
            assert!(said.contains("Save it as UTF-8"), "{said}");
        }
    }
}
