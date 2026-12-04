//! EXCLUDE_CASE_MATCHING slice 2 (AC-3, AC-4, AC-5, AC-9): the line about
//! capital letters, through the real binary — in `mirror`'s question, and
//! as a note on stderr from a run that asks nothing.
//!
//! Owner ruling 2026-11-27, "fixed sentence only": the line is ALWAYS the
//! plain rule and nothing else — no pattern echoed, no spelling shown, no
//! "would also match", no "may", no count of patterns — and it is due when
//! a pattern the run's filter applies holds a letter that has another case.
//!
//! Every case runs on every OS with no skip: the line is decided from the
//! command's words alone, never from a disk.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tempfile::tempdir;

mod common;
use common::{cli_bin, run_with_timeout};

/// The line, to the letter: one fixed sentence, the same for every pattern.
const SENTENCE: &str =
    "patterns match exactly as typed; capital letters matter (--ignore-case ignores them)";
const QUESTION: &str = "Mirror will delete extraneous files at destination '";
const MARK: &str = "capital letters matter";
/// Words only the example the line used to make held; none may appear.
const EXAMPLE_WORDS: [&str; 6] = [
    "would also match",
    "would stop matching",
    "may stop matching",
    "changes what",
    "only as typed",
    "more pattern",
];

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

/// `blit <args>` with `answer` on standard input; `None` is nobody there.
/// The settings folder is the test's own, under `scratch` (cr-ecm3-6): a
/// folder shared by every test is first used by several at once.
fn blit(scratch: &Path, args: &[&str], answer: Option<&str>) -> Ran {
    let mut cmd = std::process::Command::new(cli_bin());
    cmd.arg("--config-dir")
        .arg(scratch.join("settings"))
        .args(args);
    match answer {
        Some(text) => {
            let path = scratch.join("answer.txt");
            fs::write(&path, text).unwrap();
            cmd.stdin(fs::File::open(&path).unwrap());
        }
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn with_slash(path: &Path) -> String {
    format!("{}/", path.display())
}

fn write(root: &Path, rel: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, rel).unwrap();
}

/// A source with one file, and a destination holding three things the
/// source lacks: `bCache/` (named by `*Cache` as typed), `cCACHE/` (named
/// only when case is ignored) and `extra.txt` (named by nothing).
fn trees(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let (src, dst) = (root.join("src"), root.join("dst"));
    write(&src, "keep.txt");
    write(&dst, "bCache/saved.txt");
    write(&dst, "cCACHE/saved.txt");
    write(&dst, "extra.txt");
    (src, dst)
}

fn untouched(dst: &Path) -> bool {
    dst.join("bCache/saved.txt").exists()
        && dst.join("cCACHE/saved.txt").exists()
        && dst.join("extra.txt").exists()
        && !dst.join("keep.txt").exists()
}

/// The lines of `text` that speak of capital letters.
fn speaking_of_case(text: &str) -> Vec<&str> {
    text.lines().filter(|line| line.contains(MARK)).collect()
}

/// No word of the example the line used to make, anywhere in the run.
fn no_example(ran: &Ran, what: &str) {
    for words in EXAMPLE_WORDS {
        assert!(
            !ran.all().contains(words),
            "{what}: {words:?} in\n{}",
            ran.all()
        );
    }
}

/// `mirror` asked its question with the sentence on the line just before
/// it, and said nothing else of capital letters.
fn asked_with_the_sentence(ran: &Ran, what: &str) {
    assert!(
        ran.stderr.contains(&format!("{SENTENCE}\n{QUESTION}")),
        "{what}: the sentence, then the question:\n{}",
        ran.all()
    );
    assert_eq!(
        speaking_of_case(&ran.all()),
        [SENTENCE],
        "{what}: once, alone on its line:\n{}",
        ran.all()
    );
    no_example(ran, what);
}

/// A run that asks nothing printed the sentence once, as a note on stderr,
/// and nothing of it on stdout.
fn noted_with_the_sentence(ran: &Ran, what: &str) {
    assert_eq!(
        speaking_of_case(&ran.stderr),
        [format!("blit: {SENTENCE}")],
        "{what}: once, alone on its line:\n{}",
        ran.all()
    );
    assert!(
        speaking_of_case(&ran.stdout).is_empty(),
        "{what}: stdout is the summary alone:\n{}",
        ran.all()
    );
    no_example(ran, what);
}

/// Nothing was said of capital letters.
fn silent(ran: &Ran, what: &str) {
    assert!(
        speaking_of_case(&ran.all()).is_empty(),
        "{what}:\n{}",
        ran.all()
    );
    no_example(ran, what);
}

/// AC-3: `mirror --exclude '*Cache'` without `-y` shows the line once, as
/// part of its question and just before it — the one sentence, with no
/// pattern echoed and no example. "no" — and nobody answering — deletes
/// nothing; "yes" goes on, and the pattern names only what it names as
/// typed: `bCache` is kept, `cCACHE` deleted.
///
/// UTILITY_VERBS_LOCAL_PARITY AC-10: "no" ends the command with exit
/// status 0; with nobody to answer it ends with 1 and names the option
/// that skips the question. It used to print "Aborted." and exit 0 there,
/// and an unattended job that did nothing looked like one that had run.
#[test]
fn mirror_shows_the_line_in_its_question_before_any_delete() {
    for answer in [Some("n\n"), None] {
        let tmp = tempdir().unwrap();
        let (src, dst) = trees(tmp.path());
        let ran = blit(
            tmp.path(),
            &[
                "mirror",
                "--exclude",
                "*Cache",
                &with_slash(&src),
                &with_slash(&dst),
            ],
            answer,
        );
        asked_with_the_sentence(&ran, &format!("{answer:?}"));
        assert!(!ran.all().contains("*Cache"), "not echoed: {}", ran.all());
        assert!(untouched(&dst), "{answer:?}: nothing copied or deleted");
        if answer.is_some() {
            assert!(ran.stderr.contains("Aborted."), "{}", ran.all());
            assert_eq!(ran.code, Some(0), "{}", ran.all());
        } else {
            assert!(!ran.stderr.contains("Aborted."), "{}", ran.all());
            assert!(
                ran.stderr.contains("the question got no answer") && ran.stderr.contains("-y"),
                "{}",
                ran.all()
            );
            assert_eq!(ran.code, Some(1), "{}", ran.all());
        }
    }

    let tmp = tempdir().unwrap();
    let (src, dst) = trees(tmp.path());
    let ran = blit(
        tmp.path(),
        &[
            "mirror",
            "--exclude",
            "*Cache",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        Some("y\n"),
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    asked_with_the_sentence(&ran, "answered yes");
    assert!(dst.join("keep.txt").exists());
    assert!(dst.join("bCache/saved.txt").exists(), "named as typed");
    assert!(
        !dst.join("cCACHE").exists(),
        "not named as typed: capital letters matter"
    );
    assert!(!dst.join("extra.txt").exists());
}

/// AC-4 (Q9): with the mode stated — `--ignore-case`, or a typed
/// `--match-case` — the question is the normal delete warning alone.
#[test]
fn mirror_with_a_case_mode_typed_asks_its_question_alone() {
    for mode in ["--ignore-case", "--match-case"] {
        let tmp = tempdir().unwrap();
        let (src, dst) = trees(tmp.path());
        let ran = blit(
            tmp.path(),
            &[
                "mirror",
                mode,
                "--exclude",
                "*Cache",
                &with_slash(&src),
                &with_slash(&dst),
            ],
            Some("n\n"),
        );
        assert_eq!(ran.code, Some(0), "{mode}: {}", ran.all());
        assert!(ran.stderr.contains(QUESTION), "{mode}: {}", ran.all());
        assert!(!ran.all().contains(MARK), "{mode}: {}", ran.all());
        assert!(untouched(&dst), "{mode}");
    }
}

/// AC-5: one line however many patterns — the same sentence, no pattern
/// named and none counted; no line when no pattern holds a letter; no
/// question and no line with `-y`.
#[test]
fn the_line_is_one_line_or_none() {
    let tmp = tempdir().unwrap();
    let (src, dst) = trees(tmp.path());
    let ran = blit(
        tmp.path(),
        &[
            "mirror",
            "--include",
            "*.TXT",
            "--exclude",
            "??",
            "--exclude",
            "*.1",
            "--exclude",
            "Thumbs.db",
            "--exclude",
            "*Cache",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        Some("n\n"),
    );
    asked_with_the_sentence(&ran, "several patterns");
    for typed in ["*.TXT", "Thumbs.db", "*Cache"] {
        assert!(!ran.all().contains(typed), "{typed} echoed: {}", ran.all());
    }
    assert!(untouched(&dst));

    // No pattern holds a letter: the question alone.
    let ran = blit(
        tmp.path(),
        &[
            "mirror",
            "--exclude",
            "??",
            "--exclude",
            "*.1",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        Some("n\n"),
    );
    assert!(ran.stderr.contains(QUESTION), "{}", ran.all());
    silent(&ran, "no letter");
    assert!(untouched(&dst));

    // `-y`: no question, no line, and the mirror runs.
    let ran = blit(
        tmp.path(),
        &[
            "mirror",
            "-y",
            "--exclude",
            "*Cache",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    silent(&ran, "-y");
    assert!(!ran.all().contains("Continue?"), "{}", ran.all());
    assert!(dst.join("keep.txt").exists() && !dst.join("extra.txt").exists());
}

/// AC-9 (Q3): `copy` asks nothing, so it prints the line as a note on
/// stderr, once, before the transfer — and copies as it always has, with
/// nobody at the terminal. No note with a case mode typed or with `-y`.
/// A `mirror --dry-run` asks nothing either and notes the same way.
#[test]
fn copy_prints_the_line_as_a_note_and_asks_nothing() {
    let note = format!("blit: {SENTENCE}");
    let fixture = || {
        let tmp = tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        for name in ["keep.txt", "a.cfg", "B.CFG"] {
            write(&src, name);
        }
        fs::create_dir_all(&dst).unwrap();
        (tmp, src, dst)
    };

    let (tmp, src, dst) = fixture();
    let noted = blit(
        tmp.path(),
        &[
            "copy",
            "--exclude",
            "*.cfg",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        None,
    );
    assert_eq!(noted.code, Some(0), "{}", noted.all());
    noted_with_the_sentence(&noted, "copy");
    assert!(!noted.all().contains("Continue?"), "{}", noted.all());
    assert!(dst.join("keep.txt").exists() && !dst.join("a.cfg").exists());
    assert!(
        dst.join("B.CFG").exists(),
        "not named as typed: capital letters matter"
    );
    let before_start = noted.stderr.find(&note) < noted.stderr.find("starting copy");
    assert!(
        before_start,
        "the note comes before the transfer: {}",
        noted.stderr
    );

    for quiet in ["--match-case", "--ignore-case", "-y"] {
        let (tmp, src, dst) = fixture();
        let ran = blit(
            tmp.path(),
            &[
                "copy",
                quiet,
                "--exclude",
                "*.cfg",
                &with_slash(&src),
                &with_slash(&dst),
            ],
            None,
        );
        assert_eq!(ran.code, noted.code, "{quiet}: {}", ran.all());
        silent(&ran, quiet);
        // The note changes nothing else: a run that reads the pattern the
        // same way (every mode here but `--ignore-case`, which also leaves
        // `B.CFG` out) copies the same files and prints the same summary.
        if quiet != "--ignore-case" {
            assert_eq!(
                ran.stdout.lines().count(),
                noted.stdout.lines().count(),
                "{quiet}: the same summary on stdout"
            );
            assert!(dst.join("B.CFG").exists(), "{quiet}");
        }
        assert!(dst.join("keep.txt").exists(), "{quiet}");
    }

    // No letter, no note.
    let (tmp, src, dst) = fixture();
    let ran = blit(
        tmp.path(),
        &[
            "copy",
            "--exclude",
            "*.1",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        None,
    );
    assert_eq!(ran.code, Some(0));
    silent(&ran, "no letter");

    // A dry-run mirror asks nothing: the same note, no question.
    let tmp = tempdir().unwrap();
    let (src, dst) = trees(tmp.path());
    let ran = blit(
        tmp.path(),
        &[
            "mirror",
            "--dry-run",
            "--exclude",
            "*Cache",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    noted_with_the_sentence(&ran, "mirror --dry-run");
    assert!(!ran.all().contains("Continue?"), "{}", ran.all());
    assert!(untouched(&dst));
}

/// Records (Q9): a job run again shows or omits the line exactly as the
/// command it was made from did — the record keeps the mode as typed.
#[test]
fn a_job_run_again_shows_the_line_as_its_first_run_did() {
    let note = format!("blit: {SENTENCE}");
    for (mode, noted) in [(None, true), (Some("--match-case"), false)] {
        let tmp = tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        write(&src, "keep.txt");
        fs::create_dir_all(&dst).unwrap();
        let job = tmp.path().join("job.json");
        let mut args = vec!["copy"];
        args.extend(mode);
        args.extend(["--exclude", "*.cfg", "--export", job.to_str().unwrap()]);
        let (from, to) = (with_slash(&src), with_slash(&dst));
        args.extend([from.as_str(), to.as_str()]);
        let first = blit(tmp.path(), &args, None);
        assert_eq!(first.code, Some(0), "{}", first.all());
        assert_eq!(
            first.stderr.matches(&note).count(),
            usize::from(noted),
            "{mode:?}: {}",
            first.all()
        );

        let again = blit(tmp.path(), &["jobs", "run", job.to_str().unwrap()], None);
        assert_eq!(again.code, Some(0), "{}", again.all());
        assert_eq!(
            again.stderr.matches(&note).count(),
            usize::from(noted),
            "{mode:?}: {}",
            again.all()
        );
        no_example(&again, "a job run again");
    }
}

/// cr-ecm3-5: a pattern whose only letters sit in a class (`*[a-z]`), and
/// one whose letter has no single upper form in the standard tables
/// (`*ß`), bring the line like any other — as typed, this mirror deletes
/// `TEST` and `CAPẞ`, which `--ignore-case` would keep.
#[test]
fn the_line_is_due_for_a_letter_in_a_class_or_without_a_single_upper_form() {
    for (pattern, kept_only_ignoring_case) in [("*[a-z]", "TEST"), ("*ß", "CAPẞ")] {
        let tmp = tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        write(&src, "keep.1");
        write(&dst, kept_only_ignoring_case);
        let (from, to) = (with_slash(&src), with_slash(&dst));
        let asked = blit(
            tmp.path(),
            &["mirror", "--exclude", pattern, &from, &to],
            Some("y\n"),
        );
        assert_eq!(asked.code, Some(0), "{}", asked.all());
        asked_with_the_sentence(&asked, pattern);
        assert!(
            !dst.join(kept_only_ignoring_case).exists(),
            "{pattern}: as typed it is not named"
        );

        write(&dst, kept_only_ignoring_case);
        let ignoring = blit(
            tmp.path(),
            &[
                "mirror",
                "-y",
                "--ignore-case",
                "--exclude",
                pattern,
                &from,
                &to,
            ],
            None,
        );
        assert_eq!(ignoring.code, Some(0), "{}", ignoring.all());
        assert!(
            dst.join(kept_only_ignoring_case).exists(),
            "{pattern}: with --ignore-case it is named and kept"
        );
    }
}

/// Owner ruling 2026-11-27: whether the line is due is read off the
/// patterns' text — a letter that has another case, anywhere in a pattern
/// — and nothing is asked of a filter. So a pattern that already takes
/// both cases (`{a,A}`, `[Aa]`, `*.[Jj][Pp][Gg]`) brings it, as any pattern
/// with a letter does; the line used to stay silent for these once a
/// filter had shown that the option changed nothing. And a class range
/// that spans capitals with no letter written in it (`[@-[]`) does not,
/// where the line used to state the rule.
#[test]
fn the_line_is_due_for_any_letter_and_for_nothing_else() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.txt");
    fs::create_dir_all(&dst).unwrap();
    let (from, to) = (with_slash(&src), with_slash(&dst));
    for (option, pattern, due) in [
        ("--exclude", "{a,A}", true),
        ("--exclude", "{ab,AB,aB,Ab}", true),
        ("--exclude", "[Aa]", true),
        ("--exclude", "*.[Jj][Pp][Gg]", true),
        ("--include", "{x,X}", true),
        ("--exclude", "[@-[]*", false),
        ("--exclude", "[`-{]*", false),
        ("--exclude", "[0-9]?.1", false),
    ] {
        let ran = blit(
            tmp.path(),
            &["copy", "--dry-run", option, pattern, &from, &to],
            None,
        );
        assert_eq!(ran.code, Some(0), "{pattern}: {}", ran.all());
        let what = format!("{option} {pattern}");
        if due {
            noted_with_the_sentence(&ran, &what);
        } else {
            silent(&ran, &what);
        }
    }
}

/// One letter inside as many alternations as the binary takes as typed,
/// found by asking it (bisection), and checked to be one the option cannot
/// widen: widened, the letter is one alternation deeper, and the binary
/// refuses it. ci-pattern-depth: found, never written down — the depth is
/// the glob library's, and the one once written here stopped parsing even
/// as typed in globset 0.4.22.
fn nested_as_deep_as_taken(scratch: &Path, from: &str, to: &str) -> String {
    let nested = |depth: usize| format!("{}s{}", "{".repeat(depth), "}".repeat(depth));
    let taken = |pattern: &str, ignore_case: bool| {
        let mut args = vec!["copy", "--dry-run"];
        if ignore_case {
            args.push("--ignore-case");
        }
        args.extend(["--exclude", pattern, from, to]);
        blit(scratch, &args, None).code == Some(0)
    };
    let (mut takes, mut refuses) = (1usize, 4096usize);
    assert!(taken(&nested(takes), false) && !taken(&nested(refuses), false));
    while refuses - takes > 1 {
        let middle = takes + (refuses - takes) / 2;
        if taken(&nested(middle), false) {
            takes = middle;
        } else {
            refuses = middle;
        }
    }
    let deep = nested(takes);
    assert!(!taken(&deep, true), "the option cannot widen {deep}");
    deep
}

/// No pattern brings an example: every shape that once had one of its own
/// — a spelling, a name checked against the filter, a class that "would"
/// or "may" stop matching a letter, a count of the others — and one the
/// option cannot widen at all get the same sentence, once.
#[test]
fn no_pattern_brings_an_example() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.txt");
    fs::create_dir_all(&dst).unwrap();
    let (from, to) = (with_slash(&src), with_slash(&dst));
    let deep = nested_as_deep_as_taken(tmp.path(), &from, &to);
    let mut shapes: Vec<(&str, &str)> = [
        "*Cache",
        "photo[!x].jpg",
        "{Σ,σ}",
        "{[a-c],A,B}",
        "{[!a].1,A.1,[!b].2}",
        "[!a]*.txt",
        "IMG_*.jpg",
        "**//Cache",
        "*/Cache",
        "Cache/**",
        "**/Cache/**",
        "{{{{{{{{s}}}}}}}}",
        "q[b-~]",
        "*ß",
        "Straße",
    ]
    .into_iter()
    .map(|pattern| ("--exclude", pattern))
    .collect();
    shapes.extend(["*a", "{a?,?b}", "1*a*2", "a?b", "*.Jpg"].map(|pattern| ("--include", pattern)));
    shapes.push(("--exclude", &deep));
    for (option, pattern) in shapes {
        let ran = blit(
            tmp.path(),
            &["copy", "--dry-run", option, pattern, &from, &to],
            None,
        );
        assert_eq!(ran.code, Some(0), "{pattern}: {}", ran.all());
        noted_with_the_sentence(&ran, &format!("{option} {pattern}"));
    }

    // Beside one another, and beside a pattern with no letter: once.
    let ran = blit(
        tmp.path(),
        &[
            "copy",
            "--dry-run",
            "--exclude",
            "Keep",
            "--exclude",
            "[!a].dat",
            "--exclude",
            "??",
            "--include",
            "*a",
            &from,
            &to,
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    noted_with_the_sentence(&ran, "several shapes");
}

/// One sentence however many patterns: a thousand from a pattern file and
/// one typed, past every bound the line used to have (16 asked about, 64
/// widened, 1,000 checked), still give the sentence once — and a thousand
/// with no letter give nothing.
#[test]
fn one_sentence_however_many_patterns() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.txt");
    fs::create_dir_all(&dst).unwrap();
    let (from, to) = (with_slash(&src), with_slash(&dst));
    let lettered = tmp.path().join("lettered.txt");
    let thousand: String = (0..1000).map(|n| format!("name{n:04}.Dat\n")).collect();
    fs::write(&lettered, thousand).unwrap();
    let ran = blit(
        tmp.path(),
        &[
            "copy",
            "--dry-run",
            "--exclude",
            "*Cache",
            "--exclude-from",
            lettered.to_str().unwrap(),
            &from,
            &to,
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    noted_with_the_sentence(&ran, "a thousand and one");

    let digits = tmp.path().join("digits.txt");
    let thousand: String = (0..1000).map(|n| format!("{n:04}.1\n")).collect();
    fs::write(&digits, thousand).unwrap();
    let ran = blit(
        tmp.path(),
        &[
            "copy",
            "--dry-run",
            "--exclude-from",
            digits.to_str().unwrap(),
            &from,
            &to,
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    silent(&ran, "a thousand with no letter");
}

/// cr-ecm4-3: the line is due for the filter the run uses.
///
/// A negated class gets the sentence like any pattern with a letter, and
/// what happens is what the pattern says as typed: `photoX.jpg` is named
/// and kept; with the option it is not, and is deleted.
///
/// An exclude the run has just reported as unable to match anything is in
/// no filter and brings no line; an absolute exclude under the source
/// counts by what it names there — `Data` brings the line, `123` does not,
/// though the source's own path holds letters.
#[test]
fn the_line_is_said_of_the_filter_the_run_uses() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.1");
    let (from, to) = (with_slash(&src), with_slash(&dst));
    let fill = || {
        write(&dst, "photoX.jpg");
        write(&dst, "PHOTOY.JPG");
    };

    fill();
    let asked = blit(
        tmp.path(),
        &["mirror", "--exclude", "photo[!x].jpg", &from, &to],
        Some("y\n"),
    );
    assert_eq!(asked.code, Some(0), "{}", asked.all());
    asked_with_the_sentence(&asked, "photo[!x].jpg");
    assert!(dst.join("photoX.jpg").exists(), "as typed, [!x] takes X");
    assert!(
        !dst.join("PHOTOY.JPG").exists(),
        "as typed, capitals matter"
    );

    fill();
    let ignoring = blit(
        tmp.path(),
        &[
            "mirror",
            "-y",
            "--ignore-case",
            "--exclude",
            "photo[!x].jpg",
            &from,
            &to,
        ],
        None,
    );
    assert_eq!(ignoring.code, Some(0), "{}", ignoring.all());
    assert!(
        !dst.join("photoX.jpg").exists(),
        "with the option [!x] stops matching X"
    );
    assert!(dst.join("PHOTOY.JPG").exists(), "and other capitals match");

    // An exclude that cannot match anything: said once, and no line about
    // capital letters comes of it.
    let outside = tmp.path().join("elsewhere").join("Thing");
    let outside = outside.to_str().unwrap();
    let alone = blit(
        tmp.path(),
        &["mirror", "--exclude", outside, &from, &to],
        Some("n\n"),
    );
    assert!(
        alone.stderr.contains(&format!(
            "--exclude '{outside}' cannot match anything under"
        )),
        "{}",
        alone.all()
    );
    silent(&alone, "unmatchable alone");
    assert!(alone.stderr.contains(QUESTION), "{}", alone.all());
    let beside = blit(
        tmp.path(),
        &[
            "mirror",
            "--exclude",
            outside,
            "--exclude",
            "*Cache",
            &from,
            &to,
        ],
        Some("n\n"),
    );
    asked_with_the_sentence(&beside, "unmatchable beside *Cache");

    // An absolute exclude under the source: by what it names there.
    write(&src, "Data/in.txt");
    write(&src, "123/in.txt");
    let inside = src.join("Data");
    let absolute = blit(
        tmp.path(),
        &["mirror", "--exclude", inside.to_str().unwrap(), &from, &to],
        Some("n\n"),
    );
    asked_with_the_sentence(&absolute, "absolute, naming Data");
    let digits = src.join("123");
    let digits = digits.to_str().unwrap();
    assert!(
        digits.chars().any(char::is_alphabetic),
        "the source's own path holds letters: {digits}"
    );
    let no_letter = blit(
        tmp.path(),
        &["mirror", "--exclude", digits, &from, &to],
        Some("n\n"),
    );
    assert!(no_letter.stderr.contains(QUESTION), "{}", no_letter.all());
    silent(&no_letter, "absolute, naming 123");
}

/// cr-ecm5-6: under `--delete-scope all` a filter chooses what is copied
/// and protects nothing at the destination, and the question says so in
/// place of the line about capital letters. That line appeared as usual
/// with `--exclude '*Cache'` and the mirror then deleted the destination's
/// own `bCache`, which the pattern names.
#[test]
fn delete_scope_all_says_a_filter_protects_nothing_at_the_destination() {
    const SCOPE_LINE: &str = "--delete-scope all: the filter chooses what is copied, not what \
                              is kept; destination entries it leaves out are deleted too.";
    let tmp = tempdir().unwrap();
    let (src, dst) = trees(tmp.path());
    let (from, to) = (with_slash(&src), with_slash(&dst));
    let all = ["mirror", "--delete-scope", "all", "--exclude", "*Cache"];

    let asked = blit(tmp.path(), &[&all[..], &[&from, &to]].concat(), Some("n\n"));
    assert!(
        asked.stderr.contains(&format!("{SCOPE_LINE}\n{QUESTION}")),
        "the line, then the question:\n{}",
        asked.all()
    );
    assert!(!asked.all().contains(MARK), "{}", asked.all());
    assert!(untouched(&dst), "answered no: nothing copied or deleted");

    // And it is what happens: the entry the exclude names is deleted.
    let agreed = blit(tmp.path(), &[&all[..], &[&from, &to]].concat(), Some("y\n"));
    assert_eq!(agreed.code, Some(0), "{}", agreed.all());
    assert!(!dst.join("bCache").exists(), "{}", agreed.all());
    assert!(!dst.join("cCACHE").exists() && !dst.join("extra.txt").exists());
    assert!(dst.join("keep.txt").exists());

    // A filter of any kind brings the line; no filter, no line; and the
    // default scope keeps the line about capital letters.
    let sized = blit(
        tmp.path(),
        &[
            "mirror",
            "--delete-scope",
            "all",
            "--min-size",
            "1",
            &from,
            &to,
        ],
        Some("n\n"),
    );
    assert!(sized.stderr.contains(SCOPE_LINE), "{}", sized.all());
    let unfiltered = blit(
        tmp.path(),
        &["mirror", "--delete-scope", "all", &from, &to],
        Some("n\n"),
    );
    assert!(
        !unfiltered.all().contains("--delete-scope all:"),
        "{}",
        unfiltered.all()
    );
    assert!(unfiltered.stderr.contains(QUESTION), "{}", unfiltered.all());
    let subset = blit(
        tmp.path(),
        &["mirror", "--exclude", "*Cache", &from, &to],
        Some("n\n"),
    );
    asked_with_the_sentence(&subset, "the default scope");
    assert!(
        !subset.all().contains("--delete-scope all:"),
        "{}",
        subset.all()
    );

    // With `-y` nothing is asked and nothing is said; a dry run asks
    // nothing and says it as a note; `copy` deletes nothing, so its note
    // is still the one about capital letters.
    let waived = blit(
        tmp.path(),
        &[&all[..], &["--dry-run", "-y", &from, &to]].concat(),
        None,
    );
    assert!(
        !waived.all().contains("--delete-scope all:"),
        "{}",
        waived.all()
    );
    let dry = blit(
        tmp.path(),
        &[&all[..], &["--dry-run", &from, &to]].concat(),
        None,
    );
    assert!(
        dry.stderr.contains(&format!("blit: {SCOPE_LINE}")),
        "{}",
        dry.all()
    );
    let copy = blit(
        tmp.path(),
        &[
            "copy",
            "--delete-scope",
            "all",
            "--exclude",
            "*Cache",
            "--dry-run",
            &from,
            &to,
        ],
        None,
    );
    noted_with_the_sentence(&copy, "copy --delete-scope all");
}

/// cr-ecm5-4: a star that is a whole directory level the pattern requires.
/// `*/Cache` names `Cache` one level down, never at the top. The line used
/// to drop the `*/` and say `--ignore-case` would also match `cache`; the
/// mirror run that way deleted the top-level `cache` and kept `sub/cache`.
/// The line is now the one sentence, and that is still what the option
/// does.
#[test]
fn a_directory_level_the_pattern_requires_is_read_as_before() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.1");
    let (from, to) = (with_slash(&src), with_slash(&dst));
    write(&dst, "cache");
    write(&dst, "sub/cache");

    let asked = blit(
        tmp.path(),
        &["mirror", "--exclude", "*/Cache", &from, &to],
        Some("n\n"),
    );
    asked_with_the_sentence(&asked, "*/Cache");

    let ignoring = blit(
        tmp.path(),
        &[
            "mirror",
            "-y",
            "--ignore-case",
            "--exclude",
            "*/Cache",
            &from,
            &to,
        ],
        None,
    );
    assert_eq!(ignoring.code, Some(0), "{}", ignoring.all());
    assert!(dst.join("sub/cache").exists(), "one level down it is named");
    assert!(!dst.join("cache").exists(), "at the top it is not");
}

/// cr-ecm6-2: `**/Cache/**` names what is UNDER a folder `Cache`, never a
/// file of that name. The line used to trim the `/**` and say
/// `--ignore-case` would also match `cache`; the mirror run that way
/// deleted the destination's own FILE `cache`. The line is now the one
/// sentence; with the option the file is deleted as before (the pattern
/// never named it) while what is under a folder `CACHE` is kept.
#[test]
fn what_is_under_a_folder_is_read_apart_from_the_folder_as_before() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.1");
    let (from, to) = (with_slash(&src), with_slash(&dst));
    write(&dst, "cache");
    write(&dst, "sub/CACHE/inside.txt");

    let asked = blit(
        tmp.path(),
        &["mirror", "--exclude", "**/Cache/**", &from, &to],
        Some("n\n"),
    );
    asked_with_the_sentence(&asked, "**/Cache/**");

    let ignoring = blit(
        tmp.path(),
        &[
            "mirror",
            "-y",
            "--ignore-case",
            "--exclude",
            "**/Cache/**",
            &from,
            &to,
        ],
        None,
    );
    assert_eq!(ignoring.code, Some(0), "{}", ignoring.all());
    assert!(
        dst.join("sub/CACHE/inside.txt").exists(),
        "what is under a folder of that name is named"
    );
    assert!(!dst.join("cache").exists(), "a file of that name is not");
}

/// Patterns whose readings were each once the subject of a line that
/// claimed something the mirror then contradicted (cr-ecm7-2, cr-ecm7-3,
/// cr-ecm7-4, cr-ecm8-2, cr-ecm9-2, cr-ecm10-1, cr-ecm10-2, cr-ecm10-5,
/// cr-ecm11-3, cr-ecm11-5, cr-ecm12-4, cr-ecm13-7, cr-ecm14-5) — and two
/// whose readings the option does not change. Each
/// now gets the one sentence, claiming nothing about any name, and each is
/// run both ways to pin what the mirror keeps.
#[test]
fn every_pattern_shape_gets_the_one_sentence_and_mirrors_as_before() {
    struct Case {
        excludes: &'static [&'static str],
        includes: &'static [&'static str],
        /// Destination-only entries, with whether each is kept as typed
        /// and whether it is kept with `--ignore-case`.
        entries: &'static [(&'static str, bool, bool)],
    }
    for case in [
        // The second `/` is the pattern's own: it names no entry at all.
        Case {
            excludes: &["**//Cache"],
            includes: &[],
            entries: &[("cache", false, false), ("Cache", false, false)],
        },
        // A pattern the option NARROWS: as typed `[!a]` takes `A`.
        Case {
            excludes: &["Keep", "[!a].dat"],
            includes: &[],
            entries: &[
                ("A.dat", true, false),
                ("b.dat", true, true),
                ("keep", false, true),
            ],
        },
        // A letter that is neither the lower nor the upper case of the
        // ones written: the option keeps `ς` too.
        Case {
            excludes: &["{Σ,σ}"],
            includes: &[],
            entries: &[("ς", false, true), ("σ", true, true)],
        },
        // A class beside the letters.
        Case {
            excludes: &["{[a-c],A,B}"],
            includes: &[],
            entries: &[("C", false, true), ("B", true, true), ("c", true, true)],
        },
        // `A.1` stays kept by the alternative beside the class; `B.2` is
        // what the option stops keeping.
        Case {
            excludes: &["{[!a].1,A.1,[!b].2}"],
            includes: &[],
            entries: &[
                ("A.1", true, true),
                ("B.2", true, false),
                ("x.1", true, true),
            ],
        },
        Case {
            excludes: &["Keep", "{[!ab].txt,A.txt}"],
            includes: &[],
            entries: &[
                ("A.txt", true, true),
                ("B.txt", true, false),
                ("keep", false, true),
            ],
        },
        Case {
            excludes: &["a", "A", "*.Doc"],
            includes: &[],
            entries: &[("A", true, true), ("a", true, true), ("x.doc", false, true)],
        },
        // `./A` keeps `A` at the root only; `sub/A` the option keeps.
        Case {
            excludes: &["a", "./A"],
            includes: &[],
            entries: &[("sub/A", false, true), ("A", true, true), ("a", true, true)],
        },
        Case {
            excludes: &["Keep", "[!a]*.txt", "Ax.txt"],
            includes: &[],
            entries: &[
                ("Ay.txt", true, false),
                ("Ax.txt", true, true),
                ("keep", false, true),
            ],
        },
        // Includes and excludes together.
        Case {
            excludes: &["[!a].bin", "[!b].txt"],
            includes: &["*.txt"],
            entries: &[("A.bin", true, true), ("B.txt", true, false)],
        },
        Case {
            excludes: &["[Aa]"],
            includes: &["*a"],
            entries: &[("xA", true, false), ("A", true, true), ("a", true, true)],
        },
        Case {
            excludes: &["[Aa]"],
            includes: &["{a,b}"],
            entries: &[("B", true, false), ("A", true, true), ("b", false, false)],
        },
        Case {
            excludes: &["?1?"],
            includes: &["a?b"],
            entries: &[
                ("AxB", true, false),
                ("A1B", true, true),
                ("axb", false, false),
            ],
        },
        Case {
            excludes: &["[Aa]"],
            includes: &["*[a]"],
            entries: &[("xA", true, false), ("A", true, true), ("a", true, true)],
        },
        Case {
            excludes: &["q[b-~]", "Q[b-~]"],
            includes: &[],
            entries: &[("QB", false, true), ("Qb", true, true), ("qb", true, true)],
        },
        Case {
            excludes: &["{a,A}", "*.Doc"],
            includes: &[],
            entries: &[
                ("x.doc", false, true),
                ("x.Doc", true, true),
                ("a", true, true),
            ],
        },
        // Two the option reads no differently: the sentence all the same.
        Case {
            excludes: &["{a,A}"],
            includes: &[],
            entries: &[("a", true, true), ("A", true, true), ("b", false, false)],
        },
        Case {
            excludes: &["*.[Jj][Pp][Gg]"],
            includes: &[],
            entries: &[
                ("x.jpg", true, true),
                ("X.JPG", true, true),
                ("x.png", false, false),
            ],
        },
    ] {
        let tmp = tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        write(&src, "keep.1");
        let (from, to) = (with_slash(&src), with_slash(&dst));
        let mut args = vec!["mirror"];
        for exclude in case.excludes {
            args.extend(["--exclude", exclude]);
        }
        for include in case.includes {
            args.extend(["--include", include]);
        }
        let fill = || {
            for (entry, _, _) in case.entries {
                // On a filesystem that folds case, two spellings are one
                // entry; the first written stands for both.
                if !dst.join(entry).exists() {
                    write(&dst, entry);
                }
            }
        };

        fill();
        let asked = blit(
            tmp.path(),
            &[&args[..], &[&from, &to]].concat(),
            Some("y\n"),
        );
        assert_eq!(asked.code, Some(0), "{:?}: {}", case.excludes, asked.all());
        asked_with_the_sentence(&asked, &format!("{:?}", case.excludes));
        // ci-macos-case-mirror: whether the filesystem folds case, asked of
        // it. Told by `KEEP.1`, a mirror whose includes leave `keep.1` out
        // never made it, and on a filesystem that folds — `b` and `B` one
        // entry — the guard expected the one kept and the other gone.
        std::fs::write(tmp.path().join("fold-probe"), b"").unwrap();
        let folds = tmp.path().join("FOLD-PROBE").exists();
        for (entry, kept_as_typed, _) in case.entries {
            if !folds {
                assert_eq!(
                    dst.join(entry).exists(),
                    *kept_as_typed,
                    "{:?}, as typed: {entry}",
                    case.excludes
                );
            }
        }

        fill();
        let ignoring = blit(
            tmp.path(),
            &[&args[..], &["-y", "--ignore-case", &from, &to]].concat(),
            None,
        );
        assert_eq!(ignoring.code, Some(0), "{}", ignoring.all());
        for (entry, _, kept_ignoring_case) in case.entries {
            if !folds {
                assert_eq!(
                    dst.join(entry).exists(),
                    *kept_ignoring_case,
                    "{:?}, with --ignore-case: {entry}",
                    case.excludes
                );
            }
        }
        // cr-ecm42-7: and each entry on its own, in a destination of its own.
        // On a filesystem that folds case two spellings are one entry, and
        // the run with all of them checks none; alone, each is itself. Run
        // with all of them only, a wrong removal of `xA` passed there.
        for (n, (entry, kept_as_typed, kept_ignoring_case)) in case.entries.iter().enumerate() {
            let alone = tmp.path().join(format!("alone{n}"));
            let to = with_slash(&alone);
            // ci-case-alone-pairing: an exclude written as a plain name keeps
            // the entry the destination's filesystem pairs with it, in either
            // mode (cr-g3fix5-1): where the filesystem folds case, `Keep` is
            // the file `keep`. Asked of the filesystem, with the entry alone
            // there: a name it does not pair is not found. Where nothing
            // folds, a plain name pairs only with itself, which the table
            // already keeps.
            write(&alone, entry);
            let at = Path::new(entry);
            let dir = alone.join(at.parent().unwrap_or(Path::new("")));
            let paired = case.excludes.iter().any(|exclude| {
                let (anchored, name) = match exclude.strip_prefix("./") {
                    Some(name) => (true, name),
                    None => (false, *exclude),
                };
                !name.contains(['*', '?', '[', ']', '{', '}', '\\', '/'])
                    && !(anchored && at.parent().is_some_and(|p| !p.as_os_str().is_empty()))
                    && dir.join(name).exists()
            });
            for (mode, kept) in [
                (None, *kept_as_typed || paired),
                (Some("--ignore-case"), *kept_ignoring_case || paired),
            ] {
                write(&alone, entry);
                let mut run = args.clone();
                run.push("-y");
                run.extend(mode);
                let ran = blit(tmp.path(), &[&run[..], &[&from, &to]].concat(), None);
                assert_eq!(
                    ran.code,
                    Some(0),
                    "{:?}, {entry} alone: {}",
                    case.excludes,
                    ran.all()
                );
                assert_eq!(
                    alone.join(entry).exists(),
                    kept,
                    "{:?}, {entry} alone, {mode:?}",
                    case.excludes
                );
            }
        }
    }
}

/// cr-ecm9-1: an exclude whose RULE cannot be compiled is refused before
/// the question, like any pattern that is no glob. `keep\/` is one as
/// typed; the rule read from it, without its trailing `/`, is `keep\`,
/// which the compiler refuses — and which was then compared as text, in
/// the typed case only. The question offered `KEEP\/` as a spelling
/// `--ignore-case` would also match; that mirror deleted `KEEP\`.
#[cfg(unix)]
#[test]
fn an_exclude_whose_rule_does_not_compile_is_refused_before_the_question() {
    for case_mode in [None, Some("--ignore-case"), Some("--match-case")] {
        let tmp = tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        write(&src, "new.txt");
        for mine in [r"keep\", r"KEEP\", "extra.txt"] {
            write(&dst, mine);
        }
        let (from, to) = (with_slash(&src), with_slash(&dst));
        let mut args = vec!["mirror", "--exclude", r"keep\/"];
        args.extend(case_mode);
        args.extend([from.as_str(), to.as_str()]);
        let ran = blit(tmp.path(), &args, Some("y\n"));
        assert_ne!(ran.code, Some(0), "{case_mode:?}\n{}", ran.all());
        assert!(
            ran.stderr
                .contains(r#"--exclude pattern "keep\\/" cannot be used"#)
                && ran.stderr.contains("the rule read from it"),
            "{case_mode:?}\n{}",
            ran.all()
        );
        assert!(
            !ran.stderr.contains(QUESTION),
            "refused before it asks\n{}",
            ran.all()
        );
        assert!(
            dst.join(r"keep\").exists()
                && dst.join(r"KEEP\").exists()
                && dst.join("extra.txt").exists()
                && !dst.join("new.txt").exists(),
            "{case_mode:?}: nothing copied or deleted\n{}",
            ran.all()
        );
    }
}

/// cr-ecm6-4 pinned here that the list a mirror's question was asked about
/// is the list that runs. Since mirror-list-deletes-unlisted a mirror asks
/// no question about a list: it takes none. `mirror --files-from` is
/// refused before the list is read (a list that is not there is not
/// reported missing), before the question (the `y` waiting on standard
/// input is never read) and before a job is saved (`--save picked` keeps
/// nothing). That a list is read once and the job keeps what ran is
/// `copy`'s now, and stays pinned where it is decided:
/// `blit_core::transfers::filter::tests::a_list_is_built_from_what_its_caller_read`,
/// `run_log::tests::the_spec_keeps_the_list_the_run_started_with` and
/// `saved_jobs::a_saved_job_runs_again_exactly_from_anywhere`.
#[test]
fn a_mirror_given_a_list_asks_nothing_reads_nothing_and_saves_nothing() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "first.txt");
    write(&src, "second.txt");
    write(&dst, "extra.txt");
    // Never written: a list that was read would be reported missing.
    let list = tmp.path().join("list.txt");
    let (from, to) = (with_slash(&src), with_slash(&dst));

    let ran = blit(
        tmp.path(),
        &[
            "mirror",
            "--save",
            "picked",
            "--files-from",
            list.to_str().unwrap(),
            &from,
            &to,
        ],
        Some("y\n"),
    );
    assert_eq!(ran.code, Some(1), "{}", ran.all());
    assert!(
        ran.all().contains("mirror does not take --files-from"),
        "{}",
        ran.all()
    );
    assert!(
        !ran.all().contains("files-from list"),
        "the list is not read\n{}",
        ran.all()
    );
    assert!(
        !ran.all().contains(QUESTION),
        "nothing asked\n{}",
        ran.all()
    );
    assert!(dst.join("extra.txt").exists() && !dst.join("first.txt").exists());

    // Nothing was saved: there is no job to run.
    let again = blit(tmp.path(), &["jobs", "run", "picked"], Some("y\n"));
    assert_ne!(again.code, Some(0), "{}", again.all());
    assert!(
        again.all().contains("no saved job named picked"),
        "{}",
        again.all()
    );
}

/// cr-ecm5-3: the filter resolved before the question is the filter that
/// runs. An absolute exclude through an alias of a folder in the source
/// names `first/Keep` when the command begins, and the question is asked
/// with the line about capital letters. While it waits, the alias is
/// pointed at another folder; the operator says yes — and `first/Keep` is
/// what is left out. The excludes used to be resolved again once the
/// answer was in, to `second/Keep` by then, and the confirmed mirror
/// copied `first/Keep`.
///
/// Unix: an alias is a symbolic link, which Windows does not let every
/// account make. The rule itself — a filter is built from the resolution
/// it is handed — is guarded on every OS in
/// `blit_core::transfers::filter`.
#[cfg(unix)]
#[test]
fn the_filter_resolved_before_the_question_is_the_filter_that_runs() {
    use std::io::{Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "first/Keep/f.txt");
    write(&src, "second/Keep/g.txt");
    write(&src, "other.txt");
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(src.join("first"), &alias).unwrap();
    let exclude = format!("{}/Keep", alias.display());

    let mut child = std::process::Command::new(cli_bin())
        .arg("--config-dir")
        .arg(tmp.path().join("settings"))
        .args(["mirror", "--exclude", &exclude])
        .arg(with_slash(&src))
        .arg(with_slash(&dst))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit mirror");
    // question-on-stdout: the question is asked where messages go.
    let shown = Arc::new(Mutex::new(Vec::new()));
    let reader = {
        let (mut stderr, shown) = (child.stderr.take().unwrap(), Arc::clone(&shown));
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(read) = stderr.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                shown.lock().unwrap().extend_from_slice(&chunk[..read]);
            }
        })
    };
    let mut stdout = child.stdout.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let text_shown = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();

    // The question is on the screen, with the line before it.
    let asked = std::time::Instant::now();
    while !text_shown().contains("Continue?") {
        assert!(
            asked.elapsed() < Duration::from_secs(60),
            "no question: {}",
            text_shown()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        text_shown().contains(&format!("{SENTENCE}\n{QUESTION}")),
        "{}",
        text_shown()
    );

    // The alias moves; then the operator answers.
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(src.join("second"), &alias).unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let status = child.wait().expect("wait for blit mirror");
    reader.join().unwrap();
    let said = said.join().unwrap();

    assert!(status.success(), "{}{said}", text_shown());
    assert!(dst.join("other.txt").exists(), "{said}");
    assert!(
        !dst.join("first/Keep").exists(),
        "what was excluded when the question was asked is left out\n{said}"
    );
    assert!(
        dst.join("second/Keep/g.txt").exists(),
        "and nothing else is\n{said}"
    );
}

/// cr-ecm3-5, changed by LIST_JOBS rule 2: a list no longer overrides the
/// patterns — the job's filter leaves out of its run what it leaves out of
/// any, a listed file too — so the line about capital letters is said of a
/// list's job run with `--now`, as of any run: the listed `picked.cfg` is
/// left out by `*.cfg`, and `other.txt` is not listed. (It was: no line,
/// and the listed file copied whatever the pattern said.)
#[test]
fn the_line_is_said_of_a_lists_job_whose_patterns_apply_to_its_entries() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "picked.cfg");
    write(&src, "other.txt");
    fs::create_dir_all(&dst).unwrap();
    let list = tmp.path().join("list.txt");
    fs::write(&list, "picked.cfg\n").unwrap();
    let ran = blit(
        tmp.path(),
        &[
            "copy",
            "--now",
            "--exclude",
            "*.cfg",
            "--files-from",
            list.to_str().unwrap(),
            &with_slash(&src),
            &with_slash(&dst),
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    assert!(
        !dst.join("picked.cfg").exists(),
        "the job's filter applies to its entries: {}",
        ran.all()
    );
    assert!(!dst.join("other.txt").exists());
    assert!(ran.all().contains(MARK), "{}", ran.all());
}

/// cr-ecm3-5: one line, whatever is typed. A pattern holding a line break
/// brings the sentence alone on its line; nothing of the pattern is echoed,
/// so nothing spills onto another.
#[test]
fn a_pattern_holding_a_line_break_still_makes_one_line() {
    let tmp = tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    write(&src, "keep.txt");
    fs::create_dir_all(&dst).unwrap();
    let ran = blit(
        tmp.path(),
        &[
            "copy",
            "--exclude",
            "first\nSecond",
            &with_slash(&src),
            &with_slash(&dst),
        ],
        None,
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    noted_with_the_sentence(&ran, "a line break");
    assert!(
        !ran.stderr.contains("first") && !ran.stderr.contains("Second"),
        "nothing of the pattern is echoed: {}",
        ran.stderr
    );
}
