//! names-raw-on-terminal: how blit shows a name, and any text that is not
//! its own, to a person — the one rendering every message for people goes
//! through (a warning, a `-v` list, the live progress row, a failure block,
//! a summary, the question, an error, `blit jobs list` and `blit jobs log`).
//!
//! A name can hold anything but `/` and a zero byte: an escape sequence
//! that sets the window's title or moves the cursor, a carriage return or a
//! backspace that writes over what came before, a line break that makes a
//! line of its own, bytes that are not text at all. Written as they are,
//! such names changed the terminal. Shown here:
//!
//! - every character as itself, except those that move the cursor, change
//!   the screen or reorder the text around them: the control characters
//!   (U+0000–U+001F, DEL U+007F, U+0080–U+009F — a tab, a line break and a
//!   carriage return among them), the line and paragraph separators
//!   (U+2028, U+2029), the bidirectional marks, embeddings, overrides and
//!   isolates (U+061C, U+200E, U+200F, U+202A–U+202E, U+2066–U+2069) and
//!   U+FEFF. A line break is written `\n`, a carriage return `\r`, a tab
//!   `\t`, and each of the others `\u{…}`, its code point in lowercase hex
//!   (`\u{1b}` for an escape);
//! - a byte of a name that is not part of UTF-8 text — known only where
//!   the name's exact bytes are — as `\x..`, two lowercase hex digits
//!   (`bad\xff.txt`);
//! - in a name, a backslash as itself, unless it would then read as the
//!   start of one of those: a run of backslashes just before `n`, `r`, `t`,
//!   `u{`, or `x` and two hex digits, or before an escaped character or
//!   byte, is written with each backslash doubled (`a\new` shows as
//!   `a\\new`). Elsewhere — a path on this machine as typed ([`path`]), a
//!   text that is not a name ([`text`]) — a backslash is always itself, so
//!   `C:\temp\new` reads as typed.
//!
//! So no name can move the cursor or change the screen, and two names
//! never show as one text: [`name`] can be read back to the exact name
//! (its tests do). The bidirectional overrides are escaped although GNU
//! `ls`, `find` and `rsync` print them as they are: an override turns the
//! rest of a line around (`rtl\u{202e}gnp.exe` reads `rtlexe.png`), so it
//! shows a person another name than the file's — what `blit jobs list`
//! already escaped.
//!
//! What a script reads keeps every name exactly: `--json`, a run's record
//! and log as stored. This is for people only.

use std::path::Path;

/// A name as a person is shown it — a file's path, from its exact bytes
/// when they are known (`raw`: a name that is not valid UTF-8, whose `text`
/// is then the lossy one).
pub fn name(text: &str, raw: Option<&[u8]>) -> String {
    match raw {
        Some(bytes) => name_bytes(bytes),
        None => from_pieces(text.chars().map(Piece::Char)),
    }
}

/// A name given by its bytes, as [`name`] shows it.
pub fn name_bytes(bytes: &[u8]) -> String {
    let mut pieces = Vec::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        pieces.extend(chunk.valid().chars().map(Piece::Char));
        pieces.extend(chunk.invalid().iter().map(|byte| Piece::Byte(*byte)));
    }
    from_pieces(pieces.into_iter())
}

/// A path on this machine — one typed as a source or a destination — by
/// its exact bytes: what [`name`] escapes, escaped, and a backslash, a
/// Windows path's separator, as itself.
pub fn path(path: &Path) -> String {
    let mut shown = String::new();
    for chunk in path.as_os_str().as_encoded_bytes().utf8_chunks() {
        for character in chunk.valid().chars() {
            push_char(&mut shown, character);
        }
        for byte in chunk.invalid() {
            shown.push_str(&format!("\\x{byte:02x}"));
        }
    }
    shown
}

/// Any other text a message for people carries that blit did not write —
/// a reason a system or a peer gave, a log line, a note: the characters
/// [`name`] escapes, escaped the same way, and a backslash as itself.
/// Applied to what [`name`] made, it changes nothing.
pub fn text(text: &str) -> String {
    if !text.chars().any(escaped) {
        return text.to_string();
    }
    let mut shown = String::with_capacity(text.len() + 8);
    for character in text.chars() {
        push_char(&mut shown, character);
    }
    shown
}

/// Whether `character` is written as `\u{…}`.
fn escaped(character: char) -> bool {
    character.is_control() || moves_text(character)
}

/// The characters that are no control character and still break a line or
/// reorder the text around them: the line and paragraph separators, the
/// bidirectional marks, embeddings, overrides and isolates, and the zero
/// width no-break space.
fn moves_text(character: char) -> bool {
    matches!(
        character,
        '\u{2028}'
            | '\u{2029}'
            | '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

fn push_char(shown: &mut String, character: char) {
    match character {
        '\n' => shown.push_str("\\n"),
        '\r' => shown.push_str("\\r"),
        '\t' => shown.push_str("\\t"),
        c if escaped(c) => shown.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
        c => shown.push(c),
    }
}

#[derive(Clone, Copy)]
enum Piece {
    Char(char),
    Byte(u8),
}

fn from_pieces(pieces: impl Iterator<Item = Piece>) -> String {
    let pieces: Vec<Piece> = pieces.collect();
    let mut shown = String::with_capacity(pieces.len());
    let mut at = 0;
    while at < pieces.len() {
        match pieces[at] {
            Piece::Byte(byte) => {
                shown.push_str(&format!("\\x{byte:02x}"));
                at += 1;
            }
            Piece::Char('\\') => {
                let run = pieces[at..]
                    .iter()
                    .take_while(|piece| matches!(piece, Piece::Char('\\')))
                    .count();
                let doubled = if reads_as_escape(&pieces[at + run..]) {
                    2
                } else {
                    1
                };
                for _ in 0..run * doubled {
                    shown.push('\\');
                }
                at += run;
            }
            Piece::Char(character) => {
                push_char(&mut shown, character);
                at += 1;
            }
        }
    }
    shown
}

/// Whether what follows a run of backslashes would, written after one,
/// read as an escape: an escaped character or byte, `n`, `r`, `t`, `u{`,
/// or `x` and two hex digits.
fn reads_as_escape(after: &[Piece]) -> bool {
    let char_at = |index: usize| match after.get(index) {
        Some(Piece::Char(character)) => Some(*character),
        _ => None,
    };
    match after.first() {
        None => false,
        Some(Piece::Byte(_)) => true,
        Some(Piece::Char(character)) if escaped(*character) => true,
        Some(Piece::Char('n' | 'r' | 't')) => true,
        Some(Piece::Char('u')) => char_at(1) == Some('{'),
        Some(Piece::Char('x')) => {
            char_at(1).is_some_and(|c| c.is_ascii_hexdigit())
                && char_at(2).is_some_and(|c| c.is_ascii_hexdigit())
        }
        Some(Piece::Char(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What [`name`] showed, read back to the name's bytes: the proof that
    /// no two names show as one text. `\n`, `\r`, `\t`, `\u{…}` are those
    /// characters, `\x..` that byte; in a run of backslashes before `n`, `r`,
    /// `t`, `u{` or `x..` each pair is one backslash and an odd one left
    /// begins the escape; any other backslash is itself.
    fn read_back(shown: &str) -> Vec<u8> {
        let chars: Vec<char> = shown.chars().collect();
        let mut bytes = Vec::new();
        let mut at = 0;
        while at < chars.len() {
            if chars[at] != '\\' {
                let mut buffer = [0u8; 4];
                bytes.extend_from_slice(chars[at].encode_utf8(&mut buffer).as_bytes());
                at += 1;
                continue;
            }
            let run = chars[at..].iter().take_while(|c| **c == '\\').count();
            let after = &chars[at + run..];
            let escape = match after {
                ['n' | 'r' | 't', ..] => true,
                ['u', '{', ..] => true,
                ['x', a, b, ..] => a.is_ascii_hexdigit() && b.is_ascii_hexdigit(),
                _ => false,
            };
            if !escape {
                bytes.extend(std::iter::repeat_n(b'\\', run));
                at += run;
                continue;
            }
            bytes.extend(std::iter::repeat_n(b'\\', run / 2));
            at += run;
            if run % 2 == 0 {
                continue;
            }
            if let Some(byte) = match chars[at] {
                'n' => Some(b'\n'),
                'r' => Some(b'\r'),
                't' => Some(b'\t'),
                _ => None,
            } {
                bytes.push(byte);
                at += 1;
            } else if chars[at] == 'u' {
                let close = chars[at..].iter().position(|c| *c == '}').unwrap() + at;
                let hex: String = chars[at + 2..close].iter().collect();
                let character = char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap();
                let mut buffer = [0u8; 4];
                bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                at = close + 1;
            } else {
                let hex: String = chars[at + 1..at + 3].iter().collect();
                bytes.push(u8::from_str_radix(&hex, 16).unwrap());
                at += 3;
            }
        }
        bytes
    }

    fn hostile() -> Vec<Vec<u8>> {
        let mut names: Vec<Vec<u8>> = [
            &b"red\x1b[31mRED\x1b[0m.txt"[..],
            b"up\x1b[2A\x1b[2Kerased.txt",
            b"cr\rHIDDEN.txt",
            b"nl\nline2.txt",
            b"bell\x07.txt",
            b"bs\x08\x08\x08xx.txt",
            "rtl\u{202e}gnp.exe".as_bytes(),
            b"bad\xff\xfe.txt",
            b"tab\there.txt",
            b"title\x1b]0;PWNED\x07.txt",
            "wide\u{4e2d}\u{6587}.txt".as_bytes(),
            b"plain.txt",
            b"del\x7f.txt",
            b"csi\x9b31m.txt",
            "c1\u{9b}31m.txt".as_bytes(),
            "bad\u{fffd}.txt".as_bytes(),
            br"bad\xff.txt",
            br"red\u{1b}[31m",
            br"C:\Users\me\new\temp",
            br"\\server\share",
            b"\\\x1b",
            b"\\\\\xff",
            br"\\u{1b}",
            br"\\\u{1b}",
            br"\x6",
            br"end\",
            "sep\u{2028}para\u{2029}bom\u{feff}".as_bytes(),
        ]
        .iter()
        .map(|name| name.to_vec())
        .collect();
        // And a few thousand made from the bytes that matter most.
        let alphabet = b"\\ux{}0af\x1b\n\r\x07\xff\xc3\xa9";
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..4000 {
            let mut name = Vec::new();
            for _ in 0..(seed % 9) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                name.push(alphabet[(seed % alphabet.len() as u64) as usize]);
            }
            seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            names.push(name);
        }
        names
    }

    /// No name shows a byte that moves the cursor or changes the screen:
    /// no control character, no override — and two names never show as one
    /// text, for each reads back to itself.
    #[test]
    fn a_name_shows_nothing_a_terminal_obeys_and_reads_back_to_itself() {
        for raw in hostile() {
            let shown = name_bytes(&raw);
            assert!(
                !shown.chars().any(escaped),
                "{raw:?} showed a character a terminal obeys: {shown:?}"
            );
            assert_eq!(read_back(&shown), raw, "{raw:?} shown as {shown:?}");
            if let Ok(text) = std::str::from_utf8(&raw) {
                assert_eq!(name(text, None), shown, "{raw:?}: by its text");
            }
        }
    }

    /// The forms a person reads, exactly.
    #[test]
    fn the_forms_a_person_reads() {
        let shown = |bytes: &[u8]| name_bytes(bytes);
        assert_eq!(shown(b"red\x1b[31mRED"), r"red\u{1b}[31mRED");
        assert_eq!(shown(b"nl\nline2.txt"), r"nl\nline2.txt");
        assert_eq!(shown(b"cr\rx"), r"cr\rx");
        assert_eq!(shown(b"tab\tx"), r"tab\tx");
        assert_eq!(shown(b"bs\x08x"), r"bs\u{8}x");
        assert_eq!(shown(b"del\x7f"), r"del\u{7f}");
        assert_eq!(shown(b"bad\xff\xfe.txt"), r"bad\xff\xfe.txt");
        assert_eq!(shown(b"csi\x9b31m"), r"csi\x9b31m");
        assert_eq!(shown("c1\u{9b}".as_bytes()), r"c1\u{9b}");
        assert_eq!(
            shown("rtl\u{202e}gnp.exe".as_bytes()),
            r"rtl\u{202e}gnp.exe"
        );
        assert_eq!(shown("wide\u{4e2d}.txt".as_bytes()), "wide\u{4e2d}.txt");
        assert_eq!(shown(br"C:\Users\me\new"), r"C:\Users\me\\new");
        assert_eq!(shown(br"\\server\share"), r"\\server\share");
        assert_eq!(shown(br"bad\xff"), r"bad\\xff");
        assert_eq!(shown(br"a\u{1b}"), r"a\\u{1b}");
        assert_eq!(shown(b"a\\\x1b"), r"a\\\u{1b}");
        // A name that is not text, known only by its lossy text, shows the
        // replacement character its text holds.
        assert_eq!(name("bad\u{fffd}", None), "bad\u{fffd}");
        assert_eq!(name("bad\u{fffd}", Some(b"bad\xff")), r"bad\xff");
    }

    /// A text that is not a name escapes the same characters, leaves every
    /// backslash as it is, and leaves what [`name`] made as it was.
    #[test]
    fn a_text_escapes_the_same_characters_and_is_idempotent_over_names() {
        assert_eq!(text("plain"), "plain");
        assert_eq!(text("a\u{1b}]0;x\u{7}b\nc"), r"a\u{1b}]0;x\u{7}b\nc");
        assert_eq!(text(r"C:\temp\x41"), r"C:\temp\x41");
        for raw in hostile() {
            let shown = name_bytes(&raw);
            assert_eq!(text(&shown), shown);
        }
    }

    #[test]
    fn a_path_is_shown_by_its_bytes_and_its_backslashes_as_typed() {
        assert_eq!(path(Path::new("dir/a\nb\u{1b}")), r"dir/a\nb\u{1b}");
        assert_eq!(path(Path::new(r"C:\temp\new")), r"C:\temp\new");
    }
}
