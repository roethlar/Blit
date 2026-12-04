//! Canonical POSIX-form rendering of relative paths for the wire /
//! manifest layer.
//!
//! Every place blit converts a local `Path` (the OS filesystem walker's
//! native representation) into the wire/manifest's forward-slash string
//! form must route through [`relative_path_to_posix`].
//!
//! ## Why a helper, not a string `replace('\\', "/")`?
//!
//! Earlier code did `path.to_string_lossy().replace('\\', "/")` to
//! convert Windows-native `\` separators to `/` for the wire. That works
//! "by accident" on Windows but is **destructive on POSIX**, where `\`
//! is a legal filename character (e.g. macOS apps like Logic Pro ship
//! plug-in presets named `1\4 Single.pst`, with a literal backslash). A
//! blanket string-`replace` rewrites that filename character to `/`,
//! creating a phantom path component that doesn't exist on disk; the
//! manifest lookup then misses and the transfer fails (`tar shard
//! produced unexpected entry … (not in manifest)`).
//!
//! Walking [`Path::components`] is the right primitive: on Windows it
//! splits on the native `\` (or `/`), on POSIX it splits on `/` only.
//! Joining the resulting components with `/` produces the canonical
//! POSIX form on every platform, and any literal `\` (or `:`, or other
//! non-separator byte) inside a single component survives untouched.

use std::path::Path;

/// Render a relative `Path` as a forward-slash-joined POSIX-form string
/// for the wire / manifest. Components are joined via
/// [`Path::components`], so the result is correct on both POSIX (where
/// `\` is a legal filename character) and Windows (where `\` is the
/// native separator).
///
/// Empty paths and bare `.` produce an empty string — the convention
/// the daemon wire format uses for "the module root".
pub fn relative_path_to_posix(path: &Path) -> String {
    if path.as_os_str().is_empty() || path == Path::new(".") {
        return String::new();
    }
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Render a relative path for request fields whose module-root identity is
/// `"."` rather than the manifest convention's empty string.
pub fn request_path_to_posix(path: &Path) -> String {
    let path = relative_path_to_posix(path);
    if path.is_empty() {
        ".".to_string()
    } else {
        path
    }
}

/// Render a relative path expressed as a string (e.g. user input or a
/// wire-supplied value of unknown provenance) as canonical POSIX form,
/// applying the same component-aware semantics as
/// [`relative_path_to_posix`]. On Windows, a user-typed `Folder\file` is
/// split on the native separator; on POSIX, `Folder\file` is a single
/// filename component and is preserved verbatim.
///
/// **Trailing-separator semantics are preserved** because for user
/// input the trailing separator is a meaningful UX signal — "this
/// prefix names a directory; complete *inside* it" (the rsync /
/// shell-completion convention). `Path::components()` strips trailing
/// separators, so we detect them on the raw input and re-attach a
/// canonical `/` after the canonicalization. On POSIX a trailing
/// backslash is **not** a separator (it's a literal filename byte) and
/// stays as part of the last component; on Windows a trailing native
/// `\` IS a separator and round-trips as `/`. Round-1 reopen
/// (review) — `sub/` was canonicalizing to `sub`, which broke
/// `split_completion_prefix`'s "list inside sub/" path.
pub fn relative_str_to_posix(s: &str) -> String {
    let trailing_sep = s
        .chars()
        .next_back()
        .map(std::path::is_separator)
        .unwrap_or(false);
    let canonical = relative_path_to_posix(Path::new(s));
    if trailing_sep && !canonical.is_empty() && !canonical.ends_with('/') {
        let mut out = canonical;
        out.push('/');
        out
    } else {
        canonical
    }
}

/// Whether a path is written so that it names a directory and nothing
/// else: with a separator after it, or with `.` as its last name. The
/// system resolves a link standing there and refuses anything that is no
/// directory (`Not a directory`). [`Path::components`] drops both marks.
pub fn typed_as_directory(path: &Path) -> bool {
    let typed = path.as_os_str().as_encoded_bytes();
    let is_separator = |byte: &u8| *byte == b'/' || (cfg!(windows) && *byte == b'\\');
    match typed.last() {
        None => false,
        Some(last) if is_separator(last) => true,
        Some(_) => typed.rsplit(is_separator).next() == Some(b".".as_slice()),
    }
}

/// ci-win-trailing-separator: the entry a path typed on this machine names —
/// the path with what [`typed_as_directory`] reads set aside: the
/// separators after its last name, and a `.` typed as its last name with
/// the separators before it. A root keeps its own separator (`/`, `C:\`),
/// and a path that is `.` alone stays `.`; nothing is resolved.
///
/// What stands at a path typed as a directory is looked at by this: the
/// path as typed is not always the same path without its separator. Asked
/// of `src\` where `src` is a file, Windows refuses the look itself (`The
/// directory name is invalid`, os error 267), where Unix, asked of `src/`,
/// says what it is not; whether it was typed as a directory is read from
/// [`typed_as_directory`].
pub fn entry_itself(path: &Path) -> &Path {
    let typed = path.as_os_str().as_encoded_bytes();
    let kept = entry_itself_len(typed, cfg!(windows));
    // SAFETY: `typed` is this path's own encoding, and `kept` is its length
    // or the place of a separator or a `.` in it — an ASCII byte, before
    // which the encoding may be split (`OsStr::from_encoded_bytes_unchecked`).
    Path::new(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(&typed[..kept]) })
}

/// [`entry_itself`]'s rule, on a path's bytes: how many of them name the
/// entry itself. `windows`: `\` separates as `/` does, a name ending in `:`
/// is a drive whose separator is its root, and a verbatim path (`\\?\`)
/// keeps a `.` as the name it is there.
fn entry_itself_len(typed: &[u8], windows: bool) -> usize {
    let is_separator = |byte: u8| byte == b'/' || (windows && byte == b'\\');
    let verbatim = windows && typed.starts_with(br"\\?\");
    let mut end = typed.len();
    loop {
        // The separators after the last name; a path of separators alone is
        // a root, and so is a drive's own separator.
        let named = typed[..end]
            .iter()
            .rposition(|&byte| !is_separator(byte))
            .map_or(0, |last| last + 1);
        if named == 0 {
            return end;
        }
        if windows && typed[named - 1] == b':' {
            return (named + 1).min(end);
        }
        end = named;
        // A `.` typed as the last name, with something before it.
        let start = typed[..end]
            .iter()
            .rposition(|&byte| is_separator(byte))
            .map_or(0, |separator| separator + 1);
        if verbatim || start == 0 || &typed[start..end] != b"." {
            return end;
        }
        end = start;
    }
}

/// A transfer's SOURCE path for the wire (cr-uv2-1):
/// [`relative_path_to_posix`], with a `/` after it when the path was typed
/// as a directory. The end that holds the source then knows what was
/// asked for — `single.txt/` is a directory or it is nothing, as it is to
/// `cp`, `mv` and `rsync` — where it was told `single.txt` and copied the
/// file.
///
/// The module's ROOT is the empty path, and says nothing: the `/` after a
/// module's name is the grammar's (`HOST:/module/`), not a claim. A `.`
/// typed after it is one — `HOST:/module/.` — and goes as `./`
/// (cr-uv3-5): a module can itself be one file, and typed so it was
/// copied, the two forms reaching the daemon as the same empty path.
pub fn source_path_to_posix(path: &Path) -> String {
    let mut posix = relative_path_to_posix(path);
    if posix.is_empty() || posix == "." {
        let typed = path.as_os_str().as_encoded_bytes();
        let is_separator = |byte: &u8| *byte == b'/' || (cfg!(windows) && *byte == b'\\');
        let last_name = typed
            .split(is_separator)
            .rfind(|name| !name.is_empty())
            .unwrap_or_default();
        return if last_name == b"." {
            "./".to_string()
        } else {
            String::new()
        };
    }
    if typed_as_directory(path) {
        posix.push('/');
    }
    posix
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// cr-uv2-1: what was typed after a source's last name reaches the
    /// wire as one `/`, and nothing else about the path changes.
    #[test]
    fn a_source_keeps_the_mark_that_it_was_typed_as_a_directory() {
        for (typed, wire) in [
            ("single.txt", "single.txt"),
            ("single.txt/", "single.txt/"),
            ("single.txt//", "single.txt/"),
            ("single.txt/.", "single.txt/"),
            ("a/b/", "a/b/"),
            ("a/./b", "a/b"),
            ("dir/.x", "dir/.x"),
            ("dir/x.", "dir/x."),
            // The root: nothing said of it, or said to be a directory by
            // a `.` typed after it (cr-uv3-5).
            ("", ""),
            (".", "./"),
            ("./", "./"),
            (".//", "./"),
            ("./.", "./"),
        ] {
            assert_eq!(source_path_to_posix(Path::new(typed)), wire, "{typed:?}");
        }
        // A `\` is a separator where the system says so, and a letter of
        // the name everywhere else.
        assert_eq!(typed_as_directory(Path::new("dir\\")), cfg!(windows));
        assert_eq!(
            source_path_to_posix(Path::new("dir\\")),
            if cfg!(windows) { "dir/" } else { "dir\\" }
        );
    }

    /// ci-win-trailing-separator: the entry a typed path names, by the rule
    /// of each system — run here for both, so that Windows' is proved where
    /// it cannot be run.
    #[test]
    fn the_entry_a_typed_path_names_is_the_path_without_its_directory_marks() {
        fn named(typed: &str, windows: bool) -> &str {
            &typed[..entry_itself_len(typed.as_bytes(), windows)]
        }
        // Both systems.
        for windows in [false, true] {
            for (typed, entry) in [
                ("src", "src"),
                ("src/", "src"),
                ("src//", "src"),
                ("src/.", "src"),
                ("src/./", "src"),
                ("src/./.", "src"),
                ("a/b/", "a/b"),
                ("/abs/src/", "/abs/src"),
                ("dir/..", "dir/.."),
                ("dir/../", "dir/.."),
                ("x.", "x."),
                ("dir/.x/", "dir/.x"),
                (".", "."),
                ("./", "."),
                ("./.", "."),
                ("/", "/"),
                ("//", "//"),
                ("/.", "/"),
                ("", ""),
            ] {
                assert_eq!(
                    named(typed, windows),
                    entry,
                    "{typed:?}, windows: {windows}"
                );
            }
        }
        // Unix: a `\` is a letter of a name, and `:` nothing.
        for (typed, entry) in [("src\\", "src\\"), ("src\\.", "src\\."), ("C:/", "C:")] {
            assert_eq!(named(typed, false), entry, "{typed:?}");
        }
        // Windows: a `\` separates, a drive's separator is its root, and a
        // verbatim path keeps `.` as a name.
        for (typed, entry) in [
            (r"C:\Users\me\src\", r"C:\Users\me\src"),
            (r"C:\Users\me\src\\", r"C:\Users\me\src"),
            (r"C:\Users\me\src\.", r"C:\Users\me\src"),
            (r"C:\Users\me\src/", r"C:\Users\me\src"),
            (r"src\", "src"),
            (r".\", "."),
            (r".\.\", "."),
            (r"C:\", r"C:\"),
            (r"C:\\", r"C:\"),
            (r"C:\.", r"C:\"),
            ("C:", "C:"),
            ("C:.", "C:."),
            (r"C:src\", "C:src"),
            (r"\", r"\"),
            (r"\\server\share\dir\", r"\\server\share\dir"),
            (r"\\?\C:\dir\", r"\\?\C:\dir"),
            (r"\\?\C:\", r"\\?\C:\"),
            (r"\\?\C:\dir\.", r"\\?\C:\dir\."),
        ] {
            assert_eq!(named(typed, true), entry, "{typed:?}");
        }
        // On this machine, by its own rule.
        assert_eq!(entry_itself(Path::new("a/b/./")), Path::new("a/b"));
        assert_eq!(
            entry_itself(Path::new("dir\\")).as_os_str(),
            if cfg!(windows) { "dir" } else { "dir\\" }
        );
    }

    #[test]
    fn empty_and_dot_produce_empty_string() {
        assert_eq!(relative_path_to_posix(Path::new("")), "");
        assert_eq!(relative_path_to_posix(Path::new(".")), "");
    }

    #[test]
    fn simple_posix_path_is_unchanged() {
        assert_eq!(relative_path_to_posix(Path::new("a/b/c.txt")), "a/b/c.txt");
    }

    #[test]
    fn nested_relative_path_via_pathbuf() {
        let p: PathBuf = ["foo", "bar", "baz.txt"].iter().collect();
        assert_eq!(relative_path_to_posix(&p), "foo/bar/baz.txt");
    }

    #[test]
    fn request_path_uses_dot_for_module_root() {
        assert_eq!(request_path_to_posix(Path::new("")), ".");
        assert_eq!(request_path_to_posix(Path::new(".")), ".");
        assert_eq!(request_path_to_posix(Path::new("a/b")), "a/b");
    }

    #[cfg(not(windows))]
    #[test]
    fn request_path_preserves_posix_literal_backslash() {
        assert_eq!(request_path_to_posix(Path::new("a/1\\4.pst")), "a/1\\4.pst");
    }

    /// **Regression**: the user-reported `blit mirror` failure on macOS
    /// where a Logic Pro plug-in preset named `1\4 Single.pst` (literal
    /// backslash) tripped the tar-shard safety check because a blanket
    /// `replace('\\', "/")` was destroying the filename character.
    ///
    /// On POSIX, `\` is a legal filename byte and a single-component
    /// path containing `\` must round-trip unchanged.
    #[cfg(not(windows))]
    #[test]
    fn posix_literal_backslash_in_filename_is_preserved() {
        let p = Path::new("Echo/1\\4 Single.pst");
        // One component is "Echo", the next is "1\4 Single.pst" — the
        // literal backslash stays as a filename character.
        assert_eq!(relative_path_to_posix(p), "Echo/1\\4 Single.pst");
    }

    /// On POSIX, a literal `:` is a legal filename byte too. (macOS HFS+
    /// / APFS expose `:` to userland under the same rules as any other
    /// byte; the `:` ↔ `/` Finder swap is presentation-layer only.)
    #[cfg(not(windows))]
    #[test]
    fn posix_literal_colon_in_filename_is_preserved() {
        let p = Path::new("Themes/Dark:Variant.toml");
        assert_eq!(relative_path_to_posix(p), "Themes/Dark:Variant.toml");
    }

    /// On Windows, `Path::components` splits on the native `\` separator
    /// (and also accepts `/`). The join with `/` converts the path to
    /// canonical POSIX form for the wire.
    #[cfg(windows)]
    #[test]
    fn windows_native_separators_become_forward_slashes() {
        let p = Path::new("Folder\\sub\\file.txt");
        assert_eq!(relative_path_to_posix(p), "Folder/sub/file.txt");
    }

    #[test]
    fn already_posix_input_via_relative_str() {
        assert_eq!(relative_str_to_posix("a/b/c"), "a/b/c");
    }

    /// **Round-1 reopen regression (review)**: shell completions like
    /// `sub/` MUST preserve the trailing `/` — it's the UX signal
    /// "complete inside `sub/`". Earlier the str helper went through
    /// `Path::components()` which drops trailing separators, turning
    /// `sub/` into `sub` and routing `split_completion_prefix` to look
    /// for module-root entries starting with `sub` instead of listing
    /// inside the directory.
    #[test]
    fn relative_str_preserves_trailing_slash() {
        assert_eq!(relative_str_to_posix("sub/"), "sub/");
        assert_eq!(relative_str_to_posix("Folder/sub/"), "Folder/sub/");
    }

    /// No trailing slash means no trailing slash — the helper must not
    /// invent one. This is the "complete things STARTING WITH `sub`"
    /// path (vs "complete inside `sub/`").
    #[test]
    fn relative_str_does_not_invent_trailing_slash() {
        assert_eq!(relative_str_to_posix("sub"), "sub");
        assert_eq!(relative_str_to_posix("Folder/file"), "Folder/file");
    }

    /// On POSIX, a literal `\` byte at the end of a filename is a
    /// legitimate filename character (NOT a separator) and must stay
    /// where it is — neither moved nor converted to `/`. (`is_separator`
    /// on POSIX returns false for `\`.)
    #[cfg(not(windows))]
    #[test]
    fn relative_str_preserves_trailing_literal_backslash_on_posix() {
        assert_eq!(relative_str_to_posix("sub\\"), "sub\\");
        assert_eq!(
            relative_str_to_posix("Echo/1\\4 Single.pst"),
            "Echo/1\\4 Single.pst"
        );
    }

    /// On Windows, a trailing native `\` IS a separator and must
    /// canonicalize to a trailing `/`, mirroring `sub/` semantics.
    #[cfg(windows)]
    #[test]
    fn relative_str_converts_trailing_native_separator_on_windows() {
        assert_eq!(relative_str_to_posix("Folder\\"), "Folder/");
        assert_eq!(relative_str_to_posix("Folder\\sub\\"), "Folder/sub/");
    }

    /// Idempotent: running the canonical helper on its own output is a
    /// no-op (no further normalization happens). This is the property
    /// that lets callers safely apply it at boundaries without worrying
    /// about double-conversion.
    #[test]
    fn idempotent() {
        let once = relative_path_to_posix(Path::new("a/b/c.txt"));
        let twice = relative_path_to_posix(Path::new(&once));
        assert_eq!(once, twice);
    }
}
