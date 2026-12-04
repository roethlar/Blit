//! LIST_JOBS rule 3: a line names a path on the machine that holds the
//! source, in THAT machine's own syntax — relative to the source, or a full
//! path that lies inside it.
//!
//! Everything here is text alone, for either syntax on any system, so that
//! what a Windows list means is tested where the tests run (AC-1's parser):
//! drive roots, `\` and `/` between names, a full path inside the source, a
//! UNC path, the verbatim `\\?\` forms. What a Windows RUN then does with a
//! path is the resolver's, and is said by reading only.

/// A path syntax: the source's machine's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    /// `/` between names; a full path begins with `/`.
    Unix,
    /// `\` or `/` between names; a full path begins with a drive (`C:\`), a
    /// server's share (`\\server\share\`), or one of those in the verbatim
    /// form (`\\?\C:\`, `\\?\UNC\server\share\`). Names are compared as the
    /// system compares them: without regard to case.
    Windows,
}

impl Syntax {
    /// This machine's.
    pub fn here() -> Self {
        if cfg!(windows) {
            Syntax::Windows
        } else {
            Syntax::Unix
        }
    }

    fn is_separator(self, c: char) -> bool {
        match self {
            Syntax::Unix => c == '/',
            Syntax::Windows => c == '/' || c == '\\',
        }
    }

    /// Whether two names are one name under this syntax: byte for byte on
    /// Unix, regardless of case on Windows (each character as its simple
    /// upper case — NTFS's own table is nearly that, and the disk, not
    /// this, has the last word on what a name it holds is called).
    pub fn same_name(self, a: &str, b: &str) -> bool {
        match self {
            Syntax::Unix => a == b,
            Syntax::Windows => a
                .chars()
                .flat_map(char::to_uppercase)
                .eq(b.chars().flat_map(char::to_uppercase)),
        }
    }
}

/// Where a full path begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Root {
    /// `/`.
    Unix,
    /// A drive, by its letter in upper case.
    Drive(char),
    /// A server's share.
    Unc { server: String, share: String },
}

impl Root {
    fn same(&self, other: &Root, syntax: Syntax) -> bool {
        match (self, other) {
            (Root::Unix, Root::Unix) => true,
            (Root::Drive(a), Root::Drive(b)) => a == b,
            (
                Root::Unc { server, share },
                Root::Unc {
                    server: other_server,
                    share: other_share,
                },
            ) => syntax.same_name(server, other_server) && syntax.same_name(share, other_share),
            _ => false,
        }
    }
}

/// One step of a path after its root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<'a> {
    /// A name.
    Name(&'a str),
    /// `..`: the directory above.
    Up,
}

/// What a line says, read by a syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written<'a> {
    /// A path relative to the source: its steps, `.` passed over.
    Relative {
        steps: Vec<Step<'a>>,
        directory: bool,
    },
    /// A full path: where it begins, and its steps after that.
    Full {
        root: Root,
        steps: Vec<Step<'a>>,
        directory: bool,
    },
    /// A Windows path that names a place only by what a process holds — a
    /// drive's current folder (`C:notes.txt`), the current drive's root
    /// (`\notes.txt`), a device (`\\.\`): neither relative to the source
    /// nor a full path.
    NoPlace,
}

/// `line` read by `syntax`. `directory` says the line ends with a
/// separator (or with `.` after one): the OS reads such a path only as a
/// directory.
pub fn read(line: &str, syntax: Syntax) -> Written<'_> {
    match syntax {
        Syntax::Unix => match line.strip_prefix('/') {
            Some(rest) => {
                let (steps, directory) = steps_of(rest, syntax, true);
                Written::Full {
                    root: Root::Unix,
                    steps,
                    directory,
                }
            }
            None => {
                let (steps, directory) = steps_of(line, syntax, false);
                Written::Relative { steps, directory }
            }
        },
        Syntax::Windows => read_windows(line),
    }
}

fn read_windows(line: &str) -> Written<'_> {
    let syntax = Syntax::Windows;
    let sep = |c: char| syntax.is_separator(c);
    let mut chars = line.char_indices();
    let first = chars.next().map(|(_, c)| c);
    let second = chars.next().map(|(_, c)| c);
    // `\\…`: a share, the verbatim forms, a device.
    if first.is_some_and(sep) && second.is_some_and(sep) {
        let rest = &line[2..];
        if let Some(verbatim) = rest.strip_prefix("?\\").or_else(|| rest.strip_prefix("?/")) {
            if let Some(share) = strip_prefix_ignore_case(verbatim, "UNC\\")
                .or_else(|| strip_prefix_ignore_case(verbatim, "UNC/"))
            {
                return share_path(share);
            }
            return drive_path(verbatim).unwrap_or(Written::NoPlace);
        }
        if rest.starts_with(".\\") || rest.starts_with("./") || rest == "." {
            return Written::NoPlace;
        }
        return share_path(rest);
    }
    if let Some(full) = drive_path(line) {
        return full;
    }
    // `C:x`, `C:`: a drive's current folder.
    if second == Some(':') && first.is_some_and(|c| c.is_ascii_alphabetic()) {
        return Written::NoPlace;
    }
    // `\x`: the current drive's root.
    if first.is_some_and(sep) {
        return Written::NoPlace;
    }
    let (steps, directory) = steps_of(line, syntax, false);
    Written::Relative { steps, directory }
}

/// `C:\rest` or `C:/rest`.
fn drive_path(text: &str) -> Option<Written<'_>> {
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let (steps, directory) = steps_of(&text[3..], Syntax::Windows, true);
        return Some(Written::Full {
            root: Root::Drive(char::from(bytes[0].to_ascii_uppercase())),
            steps,
            directory,
        });
    }
    None
}

/// `server\share\rest`, after the two separators.
fn share_path(text: &str) -> Written<'_> {
    let syntax = Syntax::Windows;
    let mut parts = text.splitn(3, |c| syntax.is_separator(c));
    let (Some(server), Some(share)) = (parts.next(), parts.next()) else {
        return Written::NoPlace;
    };
    if server.is_empty() || share.is_empty() {
        return Written::NoPlace;
    }
    let rest = parts.next().unwrap_or("");
    let (steps, directory) = steps_of(rest, syntax, true);
    Written::Full {
        root: Root::Unc {
            server: server.to_string(),
            share: share.to_string(),
        },
        steps,
        directory,
    }
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// The steps of `text` — empty names (two separators together) and `.`
/// passed over, `..` a step up — and whether it ends as a directory's path
/// does. `at_root`: the text follows a root, so an empty text is the root
/// itself.
fn steps_of(text: &str, syntax: Syntax, at_root: bool) -> (Vec<Step<'_>>, bool) {
    let mut steps = Vec::new();
    let mut last = "";
    for name in text.split(|c| syntax.is_separator(c)) {
        last = name;
        match name {
            "" | "." => {}
            ".." => steps.push(Step::Up),
            name => steps.push(Step::Name(name)),
        }
    }
    let directory = (at_root && text.is_empty()) || matches!(last, "" | "." | "..");
    (steps, directory)
}

/// Where a full path's steps go below a root it begins with — the number of
/// its steps the root's own names take — when it begins with `root` and its
/// `root_names`, names compared as `syntax` compares them; `None` when it
/// does not (the line lies outside, or reaches the source by a way this
/// text does not show, which the resolver asks the disk about).
pub fn below(
    line_root: &Root,
    line_steps: &[Step<'_>],
    root: &Root,
    root_names: &[&str],
    syntax: Syntax,
) -> Option<usize> {
    if !line_root.same(root, syntax) || line_steps.len() < root_names.len() {
        return None;
    }
    line_steps
        .iter()
        .zip(root_names)
        .all(|(step, name)| matches!(step, Step::Name(written) if syntax.same_name(written, name)))
        .then_some(root_names.len())
}

/// A source root's full path, read by `syntax` as a [`Root`] and its names
/// — `None` where it is no full path, or climbs (`..` is resolved by the
/// disk, never by this text).
pub fn full_path(text: &str, syntax: Syntax) -> Option<(Root, Vec<&str>)> {
    match read(text, syntax) {
        Written::Full { root, steps, .. } => {
            let names = steps
                .into_iter()
                .map(|step| match step {
                    Step::Name(name) => Some(name),
                    Step::Up => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some((root, names))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Step::{Name, Up};

    fn relative(line: &str, syntax: Syntax) -> (Vec<Step<'_>>, bool) {
        match read(line, syntax) {
            Written::Relative { steps, directory } => (steps, directory),
            other => panic!("{line:?} under {syntax:?} is not relative: {other:?}"),
        }
    }

    fn full(line: &str, syntax: Syntax) -> (Root, Vec<Step<'_>>, bool) {
        match read(line, syntax) {
            Written::Full {
                root,
                steps,
                directory,
            } => (root, steps, directory),
            other => panic!("{line:?} under {syntax:?} is not a full path: {other:?}"),
        }
    }

    #[test]
    fn a_unix_line_is_relative_or_full_and_keeps_its_spaces() {
        let unix = Syntax::Unix;
        assert_eq!(relative("a.txt ", unix), (vec![Name("a.txt ")], false));
        assert_eq!(
            relative("./a/./b", unix),
            (vec![Name("a"), Name("b")], false)
        );
        assert_eq!(relative(".", unix), (vec![], true));
        assert_eq!(relative("photos/", unix), (vec![Name("photos")], true));
        assert_eq!(
            relative("a/../b", unix),
            (vec![Name("a"), Up, Name("b")], false)
        );
        assert_eq!(relative("../x", unix), (vec![Up, Name("x")], false));
        // A `\` is a name's own on Unix.
        assert_eq!(relative("a\\b", unix), (vec![Name("a\\b")], false));
        assert_eq!(
            full("/home/me/src/a.txt", unix),
            (
                Root::Unix,
                vec![Name("home"), Name("me"), Name("src"), Name("a.txt")],
                false
            )
        );
        assert_eq!(full("/", unix), (Root::Unix, vec![], true));
        assert_eq!(
            full("//srv//x", unix),
            (Root::Unix, vec![Name("srv"), Name("x")], false)
        );
    }

    #[test]
    fn a_windows_line_reads_drives_shares_both_separators_and_the_verbatim_forms() {
        let win = Syntax::Windows;
        assert_eq!(
            full(r"D:\Photos\pic.jpg", win),
            (
                Root::Drive('D'),
                vec![Name("Photos"), Name("pic.jpg")],
                false
            )
        );
        assert_eq!(
            full("d:/Photos/", win),
            (Root::Drive('D'), vec![Name("Photos")], true)
        );
        assert_eq!(full(r"D:\", win), (Root::Drive('D'), vec![], true));
        assert_eq!(
            full(r"\\nas\share\Photos\a.jpg", win),
            (
                Root::Unc {
                    server: "nas".into(),
                    share: "share".into()
                },
                vec![Name("Photos"), Name("a.jpg")],
                false
            )
        );
        assert_eq!(
            full(r"\\?\C:\data\a", win),
            (Root::Drive('C'), vec![Name("data"), Name("a")], false)
        );
        assert_eq!(
            full(r"\\?\UNC\nas\share\a", win),
            (
                Root::Unc {
                    server: "nas".into(),
                    share: "share".into()
                },
                vec![Name("a")],
                false
            )
        );
        assert_eq!(
            relative(r"Photos\2024/a.jpg", win),
            (vec![Name("Photos"), Name("2024"), Name("a.jpg")], false)
        );
        assert_eq!(relative(r".\#name", win), (vec![Name("#name")], false));
        // Places only a process's own state names.
        for line in [
            r"C:notes.txt",
            "C:",
            r"\notes.txt",
            r"\\.\pipe\x",
            r"\\nas",
            r"\\nas\",
        ] {
            assert_eq!(read(line, win), Written::NoPlace, "{line:?}");
        }
    }

    #[test]
    fn a_full_path_lies_below_its_root_by_the_syntaxs_own_comparison() {
        let (root, names) = full_path(r"D:\Data\Src", Syntax::Windows).expect("full");
        let (line_root, steps, _) = full(r"d:\data\SRC\Photos\a.jpg", Syntax::Windows);
        assert_eq!(
            below(&line_root, &steps, &root, &names, Syntax::Windows),
            Some(2)
        );
        let (other_drive, steps, _) = full(r"E:\Data\Src\a.jpg", Syntax::Windows);
        assert_eq!(
            below(&other_drive, &steps, &root, &names, Syntax::Windows),
            None
        );
        let (share, share_names) = full_path(r"\\NAS\Share\Src", Syntax::Windows).expect("full");
        let (line_root, steps, _) = full(r"\\nas\share\src\a", Syntax::Windows);
        assert_eq!(
            below(&line_root, &steps, &share, &share_names, Syntax::Windows),
            Some(1)
        );
        // On Unix a name is its bytes: `SRC` is not `src`.
        let (root, names) = full_path("/data/src", Syntax::Unix).expect("full");
        let (line_root, steps, _) = full("/data/SRC/a", Syntax::Unix);
        assert_eq!(below(&line_root, &steps, &root, &names, Syntax::Unix), None);
        let (line_root, steps, _) = full("/data/src", Syntax::Unix);
        assert_eq!(
            below(&line_root, &steps, &root, &names, Syntax::Unix),
            Some(2)
        );
        // A step up on the way is the disk's to resolve, never this text's.
        let (line_root, steps, _) = full("/data/x/../src/a", Syntax::Unix);
        assert_eq!(below(&line_root, &steps, &root, &names, Syntax::Unix), None);
        assert_eq!(full_path("/data/../src", Syntax::Unix), None);
        assert_eq!(full_path("data", Syntax::Unix), None);
    }
}
