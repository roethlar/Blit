//! TREE_FIDELITY slice 4 (`tf-4d`): what did not land is said as what it
//! is — a directory's entry as a directory, a file's as a file — in the
//! failure block and in the destination's warning line, with the real
//! binaries on each of the four routes; `--json` keeps its shape.
//!
//! Before, since slice 3, "N file(s) did not land at the destination"
//! counted directories, and "file failed, session continues" was said of a
//! directory.

mod common;
mod rig;

use std::fs;

use rig::{Rig, Route, EXIT_PARTIAL_FAILURE, ROUTES};

/// A directory of the source's where the destination has a file, and a file
/// of the source's where it has a directory: each entry fails as what it
/// is, the rest is copied, exit 2.
#[test]
fn a_failed_directory_is_said_as_one_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("kinds");
        fs::create_dir_all(src.join("photos")).unwrap();
        fs::write(src.join("a.txt"), b"a").unwrap();
        fs::write(src.join("b.txt"), b"b").unwrap();
        fs::write(dst.join("photos"), b"a file in the way").unwrap();
        fs::create_dir_all(dst.join("a.txt")).unwrap();
        let output = rig.run("copy", &[], &src_arg, &dst_arg);
        let what = rig.said(&output);
        assert_eq!(output.status.code(), Some(EXIT_PARTIAL_FAILURE), "{what}");
        assert_eq!(fs::read(dst.join("b.txt")).unwrap(), b"b", "{what}");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            said.contains("1 file(s) and 1 directory did not land at the destination:"),
            "{what}"
        );
        assert!(said.contains("\n  photos (directory): "), "{what}");
        assert!(said.contains("\n  a.txt: "), "{what}");
        // Said by the end that wrote: this machine's, for a local copy and
        // a pull.
        if matches!(route, Route::Local | Route::Pull) {
            let warned = String::from_utf8_lossy(&output.stderr);
            assert!(
                warned.contains("directory failed, session continues: photos"),
                "{what}"
            );
            assert!(
                warned.contains("file failed, session continues: a.txt"),
                "{what}"
            );
        }
        // `--json` keeps its shape: the directory's failure says it is one.
        let output = rig.run("copy", &["--json"], &src_arg, &dst_arg);
        let what = rig.said(&output);
        let summary = rig.json(&output);
        let photos = summary["failures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|failure| failure["relative_path"] == "photos")
            .unwrap_or_else(|| panic!("{what}"))
            .clone();
        assert_eq!(photos["directory"], true, "{what}");
        assert_eq!(summary["files_failed"], 2, "{what}");
    }
}
