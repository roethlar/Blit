//! Regression tests for the "single-file source silent no-op" bug.
//!
//! See `docs/bugs/single-file-source-silent-noop.md`. Any local-to-local
//! copy with a file source must actually copy the file, not silently
//! report "0 files" with success.

use std::fs;
use std::time::Duration;

mod common;
use common::{cli_command, run_with_timeout};

fn run_copy(args: &[&str]) -> std::process::Output {
    let mut cmd = cli_command();
    cmd.arg("copy").arg("--yes");
    for a in args {
        cmd.arg(a);
    }
    run_with_timeout(cmd, Duration::from_secs(30))
}

#[test]
fn single_file_to_dir_with_trailing_slash() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("file.txt");
    let dst = tmp.path().join("dst");
    fs::write(&src, b"hello world").unwrap();
    fs::create_dir_all(&dst).unwrap();

    let dst_arg = format!("{}/", dst.display());
    let output = run_copy(&[&src.to_string_lossy(), &dst_arg]);
    assert!(
        output.status.success(),
        "blit copy failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(dst.join("file.txt")).unwrap(), b"hello world");
}

#[test]
fn single_file_to_existing_dir_no_slash() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("file.txt");
    let dst = tmp.path().join("dst");
    fs::write(&src, b"hello world").unwrap();
    fs::create_dir_all(&dst).unwrap();

    let output = run_copy(&[&src.to_string_lossy(), &dst.to_string_lossy()]);
    assert!(output.status.success());
    assert_eq!(fs::read(dst.join("file.txt")).unwrap(), b"hello world");
}

#[test]
fn single_file_rename_to_exact_path() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("file.txt");
    let dst_dir = tmp.path().join("dst");
    let renamed = dst_dir.join("renamed.txt");
    fs::write(&src, b"hello world").unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let output = run_copy(&[&src.to_string_lossy(), &renamed.to_string_lossy()]);
    assert!(output.status.success());
    assert_eq!(fs::read(&renamed).unwrap(), b"hello world");
}

#[test]
fn single_file_copy_reports_nonzero_files() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("file.txt");
    let dst = tmp.path().join("dst");
    fs::write(&src, b"hello world").unwrap();
    fs::create_dir_all(&dst).unwrap();

    let dst_arg = format!("{}/", dst.display());
    let output = run_copy(&[&src.to_string_lossy(), &dst_arg]);
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Must report one copied file, not zero — the original bug silently
    // reported 0 while not copying anything. ls-0 moved the count onto its
    // own labelled line; the property under guard is unchanged.
    assert!(
        stdout.contains("• Copied: 1 file(s)"),
        "expected one copied file in summary, got:\n{}",
        stdout
    );
    assert!(
        !stdout.contains("• Copied: 0 file(s)"),
        "the zero-file regression must not return, got:\n{}",
        stdout
    );
}

#[test]
fn single_file_copy_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("file.txt");
    let dst = tmp.path().join("dst");
    fs::write(&src, b"hello world").unwrap();
    fs::create_dir_all(&dst).unwrap();

    let dst_arg = format!("{}/", dst.display());
    // First copy: transfers. ls-0 moved the count off the header onto its
    // own "• Copied:" line, so the Transferred outcome now shows as a
    // header plus a copied line rather than "Copy complete: 1 files".
    let out1 = run_copy(&[&src.to_string_lossy(), &dst_arg]);
    assert!(out1.status.success());
    assert_eq!(fs::read(dst.join("file.txt")).unwrap(), b"hello world");
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        stdout1.contains("Copy complete in"),
        "first run should report the Transferred header, got:\n{}",
        stdout1
    );
    assert!(
        stdout1.contains("• Copied: 1 file(s)"),
        "first run should report one copied file, got:\n{}",
        stdout1
    );

    // Second copy: skip_unchanged should detect the match and emit a
    // distinct "Up to date" summary — NOT a zero-file copy report, which
    // is the regression this test guards against.
    let out2 = run_copy(&[&src.to_string_lossy(), &dst_arg]);
    assert!(out2.status.success());
    assert_eq!(fs::read(dst.join("file.txt")).unwrap(), b"hello world");
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("Up to date"),
        "second run should report 'Up to date', got:\n{}",
        stdout2
    );
    assert!(
        !stdout2.contains("• Copied: 0 file(s)"),
        "second run must not print a misleading zero-file copy line, got:\n{}",
        stdout2
    );
}

/// ls-0: the end-of-run summary must not read as self-contradictory.
///
/// The owner's field run printed `Mirror complete: 9578 files, 393.01 MiB in
/// 355.23s` immediately above `Repaired metadata on 5445 file(s) — no bytes
/// re-sent` and read it as incoherent: a byte total next to "no bytes
/// re-sent". The two counts describe DISJOINT sets and always did, but
/// nothing on screen said so. This pins the shape that fixes it, against the
/// real binary's real stdout.
#[test]
fn the_summary_separates_copied_files_from_the_byte_rate() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    // Two files so the throughput/workers block is not suppressed as
    // small-transfer noise.
    fs::write(src.join("a.bin"), vec![b'a'; 4096]).unwrap();
    fs::write(src.join("b.bin"), vec![b'b'; 4096]).unwrap();

    let out = run_copy(&[
        &format!("{}/", src.display()),
        &format!("{}/", dst.display()),
    ]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);

    // The header commits to no count, so it can never sit in tension with a
    // separate repaired-file line beneath it.
    assert!(
        stdout.contains("Copy complete in"),
        "header should carry the duration only, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("complete: 2 files"),
        "the header must not carry a file count again, got:\n{stdout}"
    );
    // Copied files are their own labelled line.
    assert!(
        stdout.contains("• Copied: 2 file(s)"),
        "copied files need their own line, got:\n{stdout}"
    );
    // The rate says what it averages over. Unlabelled, it reads as a copy
    // rate, which is what made 1.11 MiB/s look like a transfer speed when
    // most of the wall clock was scanning.
    assert!(
        stdout.contains("• Average:") && stdout.contains("includes scan and compare"),
        "the rate must state its interval, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("• Throughput:"),
        "the unqualified 'Throughput' label is what misled, got:\n{stdout}"
    );
    // The worker count stays visible. ls-0 pinned the literal `1` because
    // that WAS the effective count and the defect worth seeing; ls-4 raised
    // the default after measuring 2.7× on a local destination, so the
    // assertion moves to the property — the line is present and reports a
    // concurrent count — rather than to a number that encoded the bug.
    let workers_line = stdout
        .lines()
        .find(|line| line.starts_with("• Workers used: "))
        .unwrap_or_else(|| panic!("the effective worker count must stay on screen:\n{stdout}"));
    let reported: usize = workers_line
        .trim_start_matches("• Workers used: ")
        .trim()
        .parse()
        .unwrap_or_else(|err| panic!("unparseable worker count {workers_line:?}: {err}"));
    assert!(
        reported > 1,
        "a normal run must apply concurrently; got {workers_line:?}"
    );
}

#[test]
fn single_file_missing_source_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist.txt");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).unwrap();

    let output = run_copy(&[&missing.to_string_lossy(), &dst.to_string_lossy()]);
    assert!(
        !output.status.success(),
        "blit copy should fail when source is missing"
    );
}

/// cr-ecm9-3: a source that is ONE FILE is filtered under one name — the
/// file's own — by `copy`, by `check`, and by the account of what a list
/// asked for. It was asked about under the empty path in one place and
/// under its name in another:
/// - `--ignore-case --exclude './report.txt'` over `Report.txt`: `copy`
///   left the file out, and `check` with the same options compared it
///   and reported a difference;
/// - `Report.txt` in a `--files-from` list: `check` compared no file and
///   reported success over an unequal pair, and `copy` wrote the file and
///   then ended with exit 2, reporting it missing.
#[test]
fn a_single_file_source_is_one_name_to_copy_and_to_check() {
    let run = |verb: &str, options: &[&str], src: &std::path::Path, dst: &std::path::Path| {
        let mut cmd = cli_command();
        cmd.arg(verb)
            .args(options)
            .arg(src)
            .arg(dst)
            .stdin(std::process::Stdio::null());
        let output = run_with_timeout(cmd, Duration::from_secs(30));
        (
            output.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst) = (
        tmp.path().join("src/Report.txt"),
        tmp.path().join("out/Report.txt"),
    );
    let list = tmp.path().join("list.txt");
    fs::write(&list, "Report.txt\n").unwrap();
    let other = tmp.path().join("other.txt");
    fs::write(&other, "other.txt\n").unwrap();
    let reset = || {
        for (path, body) in [(&src, "the new one, longer"), (&dst, "old")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
    };
    let (differs, same) = ("1 difference(s) found", "no differences found");

    // An exclude that names the file only when case is ignored.
    let skipping = ["--ignore-case", "--exclude", "./report.txt"];
    reset();
    let (code, said) = run("check", &skipping, &src, &dst);
    assert_eq!(
        code,
        Some(0),
        "the one file is left out: nothing to compare\n{said}"
    );
    assert!(said.contains(same), "{said}");
    let (code, said) = run("copy", &skipping, &src, &dst);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(
        fs::read_to_string(&dst).unwrap(),
        "old",
        "and nothing to copy\n{said}"
    );
    // As typed it does not name the file: both see it.
    let exact = ["--exclude", "./report.txt"];
    let (code, said) = run("check", &exact, &src, &dst);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(differs), "{said}");
    let (code, said) = run("copy", &exact, &src, &dst);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(fs::read_to_string(&dst).unwrap(), "the new one, longer");

    // A list that names the file: both see it, and it is not missing.
    let listed = ["--files-from", list.to_str().unwrap()];
    reset();
    let (code, said) = run("check", &listed, &src, &dst);
    assert_eq!(code, Some(1), "an unequal pair is a difference\n{said}");
    assert!(said.contains(differs), "{said}");
    // LIST_JOBS slice 2: a list's job, run at once.
    let now_listed = ["--now", listed[0], listed[1]];
    let (code, said) = run("copy", &now_listed, &src, &dst);
    assert_eq!(code, Some(0), "copied, and not reported missing\n{said}");
    assert!(!said.contains("did not land"), "{said}");
    assert_eq!(fs::read_to_string(&dst).unwrap(), "the new one, longer");
    // A list that names another file: neither does.
    let unlisted = ["--retries", "0", "--files-from", other.to_str().unwrap()];
    reset();
    // LIST_JOBS (`check` with a list): the line is skipped as the list is
    // resolved, said, and the check ends with exit 2 (it was 0).
    let (code, said) = run("check", &unlisted[2..], &src, &dst);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains(same), "{said}");
    assert!(
        said.contains("skipped: line 1 `other.txt`: it names nothing in the source"),
        "{said}"
    );
    // LIST_JOBS rule 5: the line is skipped as the list is resolved — it
    // names nothing of a source that is one file — and the job, run at once
    // (`-y`: without the question of rule 10), copies nothing.
    let now_unlisted = ["--now", "-y", unlisted[2], unlisted[3]];
    let (code, said) = run("copy", &now_unlisted, &src, &dst);
    assert_eq!(fs::read_to_string(&dst).unwrap(), "old", "{said}");
    assert_eq!(code, Some(2), "the name it lists was not found\n{said}");
    assert!(
        said.contains("skipped: line 1 `other.txt`: it names nothing in the source"),
        "{said}"
    );
}

/// cr-ecm10-4: a file copied under another name is still the one entry
/// the source's name stands for. A listed copy `Report.txt` → `Saved.bin`
/// exits 0; `check --checksum` with the same list reported "Missing on
/// destination", exit 1, having looked for `Saved.bin` in a list that
/// names `Report.txt`. With no list it found one match. `check` now asks
/// about both files under the source's name: what a copy with those
/// options writes, a check with them passes.
#[test]
fn a_file_copied_under_another_name_checks_under_the_sources() {
    let run = |verb: &str, options: &[&str], src: &std::path::Path, dst: &std::path::Path| {
        let mut cmd = cli_command();
        cmd.arg(verb)
            .args(options)
            .arg(src)
            .arg(dst)
            .stdin(std::process::Stdio::null());
        let output = run_with_timeout(cmd, Duration::from_secs(30));
        (
            output.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst) = (tmp.path().join("Report.txt"), tmp.path().join("Saved.bin"));
    fs::write(&src, "what the report says").unwrap();
    let list = tmp.path().join("list.txt");
    fs::write(&list, "Report.txt\n").unwrap();
    let listed = ["--files-from", list.to_str().unwrap()];

    // LIST_JOBS slice 2: a list's job, run at once — the root entry,
    // delivered under the name the destination gives it.
    let (code, said) = run("copy", &["--now", listed[0], listed[1]], &src, &dst);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(fs::read_to_string(&dst).unwrap(), "what the report says");

    for options in [&["--checksum"][..], &["--checksum", listed[0], listed[1]]] {
        let (code, said) = run("check", options, &src, &dst);
        assert_eq!(code, Some(0), "check {options:?}\n{said}");
        assert!(
            said.contains("1 files match") && !said.contains("Missing"),
            "check {options:?}\n{said}"
        );
    }
    // And a difference is a difference, not a missing file.
    fs::write(&dst, "what it said before!").unwrap();
    let (code, said) = run("check", &["--checksum", listed[0], listed[1]], &src, &dst);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("1 difference(s) found") && !said.contains("Missing"),
        "{said}"
    );
    // A pattern is read against the source's name on both sides too: one
    // that names the destination's own name names nothing.
    let (code, said) = run("check", &["--checksum", "--exclude", "*.bin"], &src, &dst);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("Differing (1)") && !said.contains("Missing"),
        "the two are compared, and differ\n{said}"
    );
    let (code, said) = run("check", &["--checksum", "--exclude", "*.txt"], &src, &dst);
    assert_eq!(code, Some(0), "left out, as a copy leaves it out\n{said}");
}

/// check-file-dir-empty-name: `check FILE DIR` compares the file with the
/// file of its name in DIR — where `copy FILE DIR` puts it, with a slash
/// after DIR or none — and every list names it; `check FILE FILE` names
/// the file it compared; `check DIR FILE`, which no copy makes, is refused
/// before anything is compared, saying what to give. `check FILE DIR` read
/// DIR as a tree and listed the file as missing under no name (`+ ` and
/// nothing after it, `"missing_on_dest": [""]`), and a difference between
/// two files was `*  (size …)`.
#[test]
fn check_names_the_file_it_compares_and_refuses_a_directory_against_a_file() {
    let run = |args: &[&std::ffi::OsStr]| {
        let mut cmd = cli_command();
        cmd.args(args).stdin(std::process::Stdio::null());
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    let said = |output: &std::process::Output| {
        format!(
            "status {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    // (exit status, matching, differing as path and reason, missing on the
    // source, missing on the destination) of `check --json SRC DST`.
    let checked = |src: &std::ffi::OsStr, dst: &std::ffi::OsStr| {
        let output = run(&["check".as_ref(), "--json".as_ref(), src, dst]);
        let summary: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("no JSON ({err}): {}", said(&output)));
        let texts = |key: &str| -> Vec<String> {
            summary[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|text| text.as_str().unwrap().to_string())
                .collect()
        };
        let differing: Vec<(String, String)> = summary["differing"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["path"].as_str().unwrap().to_string(),
                    entry["reason"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            summary["errors"],
            serde_json::json!([]),
            "{}",
            said(&output)
        );
        (
            output.status.code(),
            summary["matching"].as_u64().unwrap(),
            differing,
            texts("missing_on_src"),
            texts("missing_on_dest"),
        )
    };
    let text_of = |src: &std::ffi::OsStr, dst: &std::ffi::OsStr| {
        let output = run(&["check".as_ref(), src, dst]);
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("Report.txt");
    let out = tmp.path().join("out");
    fs::write(&src, "what the report says").unwrap();
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("unrelated.txt"), "not the copy's").unwrap();
    let copied = run(&["copy".as_ref(), src.as_os_str(), out.as_os_str()]);
    assert_eq!(copied.status.code(), Some(0), "{}", said(&copied));
    let slashed = std::ffi::OsString::from(format!("{}/", out.display()));
    let (src, copy) = (src.as_os_str(), out.join("Report.txt"));
    let none = Vec::<String>::new;
    let named = |reason: &str| vec![("Report.txt".to_string(), reason.to_string())];

    // The copy, with a slash after the directory and without: the one file
    // matches, and what else the directory holds is not asked about.
    for dir in [slashed.as_os_str(), out.as_os_str()] {
        assert_eq!(
            checked(src, dir),
            (Some(0), 1, vec![], none(), none()),
            "{dir:?}"
        );
        assert!(text_of(src, dir).contains("1 files match"), "{dir:?}");
    }
    // Another copy there: a difference, by the file's name.
    fs::write(&copy, "what the report said before!").unwrap();
    let size = "size (20 B vs 28 B)";
    assert_eq!(
        checked(src, &slashed),
        (Some(1), 0, named(size), none(), none())
    );
    assert!(
        text_of(src, &slashed).contains(&format!("  * Report.txt ({size})")),
        "{}",
        text_of(src, &slashed)
    );
    // Two files: the difference by the source's name, whatever the other
    // is called.
    let saved = tmp.path().join("Saved.bin");
    fs::write(&saved, "what the report said before!").unwrap();
    assert_eq!(
        checked(src, saved.as_os_str()),
        (Some(1), 0, named(size), none(), none())
    );
    // Not there: missing on the destination, by its name.
    fs::remove_file(&copy).unwrap();
    assert_eq!(
        checked(src, &slashed),
        (Some(1), 0, vec![], none(), vec!["Report.txt".to_string()])
    );
    assert!(
        text_of(src, &slashed).contains("  + Report.txt"),
        "{}",
        text_of(src, &slashed)
    );
    // A directory of its name there: a file where the destination has a
    // directory.
    fs::create_dir_all(copy.join("inside")).unwrap();
    fs::write(copy.join("inside/x"), "x").unwrap();
    assert_eq!(
        checked(src, &slashed),
        (Some(1), 0, named("type mismatch"), none(), none())
    );
    // A directory against a file: refused, nothing compared, and the words
    // say what to give.
    for json in [false, true] {
        let mut args = vec!["check".as_ref()];
        if json {
            args.push("--json".as_ref());
        }
        args.extend([slashed.as_os_str(), saved.as_os_str()]);
        let output = run(&args);
        assert_eq!(output.status.code(), Some(1), "{}", said(&output));
        assert!(output.stdout.is_empty(), "{}", said(&output));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("is a directory and the destination")
                && String::from_utf8_lossy(&output.stderr).contains("give a directory"),
            "{}",
            said(&output)
        );
    }
}

/// check-dir-vs-file-missed: with the real binary, a path that is a
/// directory on one side and a file on the other is a difference by its
/// name — "type mismatch" — whichever side has which, in the text and in
/// `--json`, exit 1, and with `--one-way` too: the destination holds that
/// path differently. What the directory holds is missing on the other side
/// file by file, as any file is. `mkdir -p s/x d; echo f > d/x; blit check
/// s/ d/` said "no differences found", exit 0.
#[test]
fn check_reports_a_directory_against_a_file_whichever_side_has_which() {
    let run = |args: &[&std::ffi::OsStr]| {
        let mut cmd = cli_command();
        cmd.args(args).stdin(std::process::Stdio::null());
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    let said = |output: &std::process::Output| {
        format!(
            "status {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let named = |rel: &[&str]| -> String {
        rel.iter()
            .collect::<std::path::PathBuf>()
            .to_string_lossy()
            .into_owned()
    };
    // (exit status, differing as path and reason, missing on the source,
    // missing on the destination) of `check --json`, and the text of the
    // same check.
    let checked = |options: &[&str], src: &std::path::Path, dst: &std::path::Path| {
        let mut args: Vec<&std::ffi::OsStr> = vec!["check".as_ref(), "--json".as_ref()];
        args.extend(options.iter().map(std::ffi::OsStr::new));
        args.extend([src.as_os_str(), dst.as_os_str()]);
        let output = run(&args);
        let summary: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("no JSON ({err}): {}", said(&output)));
        assert_eq!(
            summary["errors"],
            serde_json::json!([]),
            "{}",
            said(&output)
        );
        let texts = |key: &str| -> Vec<String> {
            summary[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|text| text.as_str().unwrap().to_string())
                .collect()
        };
        let differing: Vec<(String, String)> = summary["differing"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["path"].as_str().unwrap().to_string(),
                    entry["reason"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let mut args: Vec<&std::ffi::OsStr> = vec!["check".as_ref()];
        args.extend(options.iter().map(std::ffi::OsStr::new));
        args.extend([src.as_os_str(), dst.as_os_str()]);
        let text = run(&args);
        assert_eq!(
            text.status.code(),
            output.status.code(),
            "the text and the JSON agree\n{}",
            said(&text)
        );
        (
            (
                output.status.code(),
                differing,
                texts("missing_on_src"),
                texts("missing_on_dest"),
            ),
            String::from_utf8_lossy(&text.stdout).into_owned(),
        )
    };
    let mismatch = || vec![(named(&["x"]), "type mismatch".to_string())];
    let none = Vec::<String>::new;
    for holds_more in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (dirs, files) = (tmp.path().join("s2"), tmp.path().join("d2"));
        fs::create_dir_all(dirs.join("x")).unwrap();
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("x"), "f\n").unwrap();
        if holds_more {
            fs::write(dirs.join("x").join("a"), "below").unwrap();
        }
        let below = || {
            if holds_more {
                vec![named(&["x", "a"])]
            } else {
                Vec::new()
            }
        };
        let found = 1 + usize::from(holds_more);
        for options in [&[][..], &["--one-way"][..]] {
            let case = format!("holds more {holds_more}, {options:?}");
            // The source has the directory, the destination the file —
            // the case the manual's own example names.
            let (summary, text) = checked(options, &dirs, &files);
            assert_eq!(
                summary,
                (Some(1), mismatch(), none(), below()),
                "directory to file: {case}\n{text}"
            );
            assert!(
                text.contains(&format!("{found} difference(s) found"))
                    && text.contains("  * x (type mismatch)"),
                "directory to file: {case}\n{text}"
            );
            // The source has the file, the destination the directory: what
            // the directory holds is the destination's own, not asked about
            // with `--one-way`.
            let one_way = !options.is_empty();
            let (summary, text) = checked(options, &files, &dirs);
            assert_eq!(
                summary,
                (
                    Some(1),
                    mismatch(),
                    if one_way { none() } else { below() },
                    none()
                ),
                "file to directory: {case}\n{text}"
            );
            let found = if one_way { 1 } else { found };
            assert!(
                text.contains(&format!("{found} difference(s) found"))
                    && text.contains("  * x (type mismatch)"),
                "file to directory: {case}\n{text}"
            );
        }
    }
}
