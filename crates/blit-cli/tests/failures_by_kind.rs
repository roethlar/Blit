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

/// TREE_FIDELITY slice 4, mend 4: a copy to a place whose directory cannot
/// be made — a file stands on the way — ends (exit 1, nothing written) and
/// says what happened: the destination's directory, which one, and why —
/// never "INTERNAL", never the writer's "writing payload" — for one file
/// and for a tree, on every route. (`tf-4e` moved the making into the
/// session; before, a local copy said "failed to create destination parent
/// …" and a pull "session INTERNAL: … creating directory …".)
#[test]
fn a_destination_whose_directory_cannot_be_made_is_said_as_such_on_every_route() {
    for route in ROUTES {
        let rig = Rig::new(route);
        let (src, dst, src_arg, dst_arg) = rig.case("unmade");
        fs::write(src.join("one.txt"), b"1").unwrap();
        // A one-file tree, written as one file; a tree of small files,
        // written as a shard of them.
        fs::create_dir_all(src.join("tree/sub")).unwrap();
        fs::write(src.join("tree/sub/f"), b"f").unwrap();
        fs::create_dir_all(src.join("small/sub")).unwrap();
        for name in ["f", "g", "h"] {
            fs::write(src.join("small/sub").join(name), name).unwrap();
        }
        fs::write(dst.join("afile"), b"a file on the way").unwrap();
        for (source, destination, directory) in [
            (
                format!("{src_arg}one.txt"),
                format!("{dst_arg}afile/x/one.txt"),
                dst.join("afile/x"),
            ),
            (
                format!("{src_arg}tree/"),
                format!("{dst_arg}afile/p/"),
                dst.join("afile/p/sub"),
            ),
            (
                format!("{src_arg}small/"),
                format!("{dst_arg}afile/s/"),
                dst.join("afile/s/sub"),
            ),
        ] {
            let output = rig.run("copy", &[], &source, &destination);
            let what = rig.said(&output);
            assert_eq!(output.status.code(), Some(1), "{what}");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                said_names(&said, &directory),
                "{}: {what}",
                directory.display()
            );
            assert!(
                !said.contains("INTERNAL")
                    && !said.contains("writing payload")
                    && !said.contains("session DESTINATION_NOT_MADE"),
                "the code is for a program, not a word for people: {what}"
            );
            assert_eq!(
                fs::read(dst.join("afile")).unwrap(),
                b"a file on the way",
                "{what}"
            );
        }
    }
    // The shard's other writer, the one its diagnostic probe times
    // (`BLIT_TRACE_SMALL_FILE_PROBE`, which a local copy never reads; a
    // pull's destination here does), says the same.
    let rig = Rig::new(Route::Pull);
    let (src, dst, src_arg, dst_arg) = rig.case("probed");
    fs::create_dir_all(src.join("sub")).unwrap();
    for name in ["f", "g", "h"] {
        fs::write(src.join("sub").join(name), name).unwrap();
    }
    fs::write(dst.join("afile"), b"a file on the way").unwrap();
    let mut cmd = std::process::Command::new(common::cli_bin());
    cmd.arg("--config-dir")
        .arg(&rig.config_dir)
        .args(["copy", "--yes", "--retries", "0", &src_arg])
        .arg(format!("{dst_arg}afile/s/"))
        .env("BLIT_TRACE_SMALL_FILE_PROBE", "1")
        .env("BLIT_TRACE_RUN_ID", "mend-4");
    let output = common::run_with_timeout(cmd, std::time::Duration::from_secs(120));
    let what = rig.said(&output);
    assert_eq!(output.status.code(), Some(1), "{what}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said_names(&said, &dst.join("afile/s/sub")) && !said.contains("INTERNAL"),
        "{what}"
    );
}

/// Whether `said` says `directory` cannot be made — its path compared with
/// either separator, as Windows may join the destination's path with both.
fn said_names(said: &str, directory: &std::path::Path) -> bool {
    said.replace('\\', "/").contains(&format!(
        "the destination's directory {} cannot be made: ",
        directory.display().to_string().replace('\\', "/")
    ))
}
