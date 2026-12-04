//! UTILITY_VERBS_LOCAL_PARITY slice 3 (AC-4, AC-8, AC-11, AC-12): `blit
//! find` against a real daemon — the Unix command, walked on the daemon's
//! own disk.
//!
//! Where the system has the reference (`find` from GNU findutils, Linux),
//! the lines, what is reported and the exit status are compared with it,
//! expression by expression. The shape, the tests and the refusals are
//! checked on every OS.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

mod common;
use common::{run_with_timeout, TestContext};

struct Ran {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

impl Ran {
    fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = String::from_utf8_lossy(&self.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        lines.sort();
        lines
    }

    fn all(&self) -> String {
        format!(
            "exit {:?}\n{}{}",
            self.code,
            String::from_utf8_lossy(&self.stdout),
            self.stderr
        )
    }
}

fn blit(ctx: &TestContext, args: &[&str]) -> Ran {
    let mut cmd = Command::new(&ctx.cli_bin);
    cmd.arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(args)
        .stdin(Stdio::null());
    let output = run_with_timeout(cmd, Duration::from_secs(60));
    Ran {
        code: output.status.code(),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The module as an operand, with `below` after it.
fn remote(ctx: &TestContext, below: &str) -> String {
    format!("127.0.0.1:{}:/test/{below}", ctx.daemon_port)
}

fn write(root: &Path, rel: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"x").unwrap();
}

/// `t/` under `root`: files in two cases, a hidden one, folders two deep
/// and an empty one.
fn tree(root: &Path) {
    for rel in [
        "t/a.dat",
        "t/B.DAT",
        "t/.hidden",
        "t/sub/inner.dat",
        "t/sub/deep/er.dat",
    ] {
        write(root, rel);
    }
    fs::create_dir_all(root.join("t/empty")).unwrap();
}

/// AC-4, on every OS: one path per line and nothing else, each beginning
/// with the operand as typed; the operand itself is an entry and comes
/// first; every test given must hold; `-maxdepth` counts from the operand;
/// a separator after the operand is not doubled.
#[test]
fn find_prints_one_path_per_line_from_the_operand_as_typed() {
    let ctx = TestContext::new();
    tree(&ctx.module_dir);
    let t = remote(&ctx, "t");
    let under = |names: &[&str]| -> Vec<String> {
        let mut lines: Vec<String> = names
            .iter()
            .map(|name| {
                if name.is_empty() {
                    t.clone()
                } else {
                    format!("{t}/{name}")
                }
            })
            .collect();
        lines.sort();
        lines
    };
    let found = |expression: &[&str]| {
        let mut args = vec!["find", t.as_str()];
        args.extend(expression);
        let ran = blit(&ctx, &args);
        assert_eq!(
            (ran.code, ran.stderr.as_str()),
            (Some(0), ""),
            "{expression:?}"
        );
        ran
    };

    let everything = found(&[]);
    assert_eq!(
        everything.lines(),
        under(&[
            "",
            ".hidden",
            "B.DAT",
            "a.dat",
            "empty",
            "sub",
            "sub/deep",
            "sub/deep/er.dat",
            "sub/inner.dat"
        ])
    );
    let in_order = String::from_utf8_lossy(&everything.stdout).into_owned();
    assert_eq!(
        in_order.lines().next(),
        Some(t.as_str()),
        "the operand comes first"
    );

    assert_eq!(
        found(&["-name", "*.dat"]).lines(),
        under(&["a.dat", "sub/deep/er.dat", "sub/inner.dat"])
    );
    assert_eq!(
        found(&["-iname", "*.dat"]).lines(),
        under(&["B.DAT", "a.dat", "sub/deep/er.dat", "sub/inner.dat"])
    );
    assert_eq!(
        found(&["-name", "*"]).lines().len(),
        9,
        "a leading dot is matched too"
    );
    assert_eq!(
        found(&["-type", "d"]).lines(),
        under(&["", "empty", "sub", "sub/deep"])
    );
    assert_eq!(
        found(&["-type", "d", "-maxdepth", "1"]).lines(),
        under(&["", "empty", "sub"])
    );
    assert_eq!(found(&["-maxdepth", "0"]).lines(), under(&[""]));
    assert_eq!(
        found(&["-maxdepth", "1", "-type", "f", "-name", "*.dat"]).lines(),
        under(&["a.dat"])
    );
    assert_eq!(
        found(&["-name", "t"]).lines(),
        under(&[""]),
        "the operand's own name"
    );
    assert_eq!(
        found(&["-name", "nothing-is-called-this"]).lines(),
        Vec::<String>::new()
    );

    // A separator after the operand is kept as typed, and not doubled.
    let slashed = blit(
        &ctx,
        &["find", &format!("{t}/"), "-name", "*.dat", "-maxdepth", "1"],
    );
    assert_eq!(slashed.lines(), [format!("{t}/a.dat")], "{}", slashed.all());
    // A file as the operand is the one entry.
    let file = blit(&ctx, &["find", &remote(&ctx, "t/a.dat")]);
    assert_eq!(file.lines(), [remote(&ctx, "t/a.dat")]);
    // The module itself: its own line, and its name for the name tests.
    let module = blit(&ctx, &["find", &remote(&ctx, ""), "-maxdepth", "1"]);
    assert_eq!(
        module.lines(),
        [remote(&ctx, ""), remote(&ctx, "t")],
        "{}",
        module.all()
    );
    let named = blit(&ctx, &["find", &remote(&ctx, ""), "-name", "test"]);
    assert_eq!(named.lines(), [remote(&ctx, "")], "{}", named.all());

    // `--json`, before the path or after the tests.
    for args in [
        vec!["find", "--json", t.as_str(), "-name", "a.*"],
        vec!["find", t.as_str(), "-name", "a.*", "--json"],
    ] {
        let ran = blit(&ctx, &args);
        assert_eq!(ran.code, Some(0), "{}", ran.all());
        let answer: serde_json::Value = serde_json::from_slice(&ran.stdout).expect("JSON");
        assert_eq!(answer["paths"], serde_json::json!([format!("{t}/a.dat")]));
        assert_eq!(answer["failures"], serde_json::json!([]));
    }
}

/// AC-4 and AC-12, where the system command IS the reference: for the
/// same tree and the same expression, `blit find` prints the lines `find`
/// prints (as sets, each beginning with the operand as typed), reports
/// what `find` reports and ends with the same status. The names are the
/// ones the two readings of a pattern and the lowercase rule of `-iname`
/// turn on, a name that is not text, a link, and a start that is a file,
/// a link, a link with a separator after it, and not there at all.
#[cfg(target_os = "linux")]
#[test]
fn find_equals_the_system_find() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let ctx = TestContext::new();
    let system_root = ctx.workspace.join("system");
    let is_root = Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout == b"0\n")
        .unwrap_or(false);
    let names = [
        "a.dat",
        "ab.dat",
        "abc.dat",
        "é.dat",
        "éa.dat",
        "€.dat",
        ".hidden",
        "A.DAT",
        "x]y",
        "x-y",
        "x^y",
        "x!y",
        "x*y",
        "x?y",
        "x\\y",
        "[lit]",
        "ÜBUNG.txt",
        "übung.txt",
        "Σ.sig",
        "σ.sig",
        "ς.sig",
        "ǅ.x",
        "ǆ.x",
        "Ǆ.x",
        "İ.x",
        "i.x",
        "ı.x",
        "I.x",
        "ß.x",
        "ẞ.x",
        "K.x",
        "k.x",
        "\u{212a}.x",
        "0",
        "9",
        "b",
        "B",
        "sub.txt",
        "a.dat\\",
        "[a",
        // A name that ends in a space (cr-uv1-1).
        "sp ",
        // cr-uv1-7: an em space, a no-break space, a digit of another
        // script, a title-case letter.
        "em\u{2003}sp",
        "nb\u{a0}sp",
        "d٣",
        "ǅ.t",
    ];
    for root in [system_root.as_path(), ctx.module_dir.as_path()] {
        for name in names {
            write(root, &format!("t/{name}"));
        }
        fs::write(
            root.join("t")
                .join(std::ffi::OsStr::from_bytes(b"bad\xff.dat")),
            b"x",
        )
        .unwrap();
        write(root, "t/sub/inner.dat");
        write(root, "t/sub/deep/er.dat");
        std::os::unix::fs::symlink("sub", root.join("t/link")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("t/broken")).unwrap();
        write(root, "t/locked/inside.dat");
        fs::set_permissions(root.join("t/locked"), fs::Permissions::from_mode(0o000)).unwrap();
    }

    let expressions: Vec<Vec<&str>> = vec![
        vec![],
        vec!["-name", "?.dat"],
        vec!["-name", "??.dat"],
        vec!["-name", "???.dat"],
        vec!["-name", "*"],
        vec!["-name", ".*"],
        vec!["-name", "*.dat"],
        vec!["-name", "[ab]"],
        vec!["-name", "[!ab]"],
        vec!["-name", "[^ab]"],
        vec!["-name", "[a-c]"],
        vec!["-name", "[0-9]"],
        vec!["-name", "x[]]y"],
        vec!["-name", "x[!]]y"],
        vec!["-name", "x[*]y"],
        vec!["-name", "x\\*y"],
        vec!["-name", "x\\\\y"],
        vec!["-name", "x[\\\\]y"],
        vec!["-name", "[[]lit]"],
        vec!["-name", "\\[lit\\]"],
        vec!["-name", "[lit]"],
        vec!["-name", "x[-!^]y"],
        vec!["-name", "x[!-]y"],
        vec!["-name", "[[:upper:]]"],
        vec!["-name", "[[:digit:]]"],
        // cr-uv1-7: the reference locale's classes.
        vec!["-name", "*[[:blank:]]*"],
        vec!["-name", "*[[:space:]]*"],
        vec!["-name", "*[[:punct:]]*"],
        vec!["-name", "*[[:cntrl:]]*"],
        vec!["-name", "?[[:alpha:]]"],
        vec!["-name", "?[[:digit:]]"],
        vec!["-name", "[[:upper:]].t"],
        vec!["-name", "[[:lower:]].t"],
        vec!["-name", "*[![:print:]]*"],
        vec!["-name", "*[![:graph:]]*"],
        vec!["-iname", "*[[:blank:]]SP"],
        vec!["-name", "[é€].dat"],
        vec!["-name", "[a"],
        vec!["-name", "a.dat\\"],
        vec!["-name", "sub/inner.dat"],
        vec!["-name", "t"],
        vec!["-name", "sub"],
        vec!["-name", "bad*.dat"],
        vec!["-name", "bad?.dat"],
        vec!["-name", "bad??.dat"],
        vec!["-iname", "übung*"],
        vec!["-iname", "ÜBUNG*"],
        vec!["-iname", "σ.sig"],
        vec!["-iname", "Σ.sig"],
        vec!["-iname", "ς.sig"],
        vec!["-iname", "ǆ.x"],
        vec!["-iname", "ǅ.x"],
        vec!["-iname", "i.x"],
        vec!["-iname", "I.x"],
        vec!["-iname", "İ.x"],
        vec!["-iname", "ı.x"],
        vec!["-iname", "ß.x"],
        vec!["-iname", "ẞ.x"],
        vec!["-iname", "k.x"],
        vec!["-iname", "\u{212a}.x"],
        vec!["-iname", "[a-c]"],
        vec!["-iname", "[A-C]"],
        vec!["-iname", "a.DAT"],
        vec!["-iname", "[[:upper:]]"],
        vec!["-iname", "[[:lower:]]"],
        vec!["-type", "f"],
        vec!["-type", "d"],
        vec!["-type", "l"],
        vec!["-maxdepth", "0"],
        vec!["-maxdepth", "1", "-type", "d"],
        vec!["-type", "f", "-name", "*.dat", "-maxdepth", "1"],
        vec!["-name", "*.dat", "-name", "*a*"],
        vec!["-type", "f", "-type", "d"],
    ];
    let starts = [
        "t",
        "t/",
        "t//sub",
        "t/sub/",
        "t/link",
        "t/link/",
        "t/broken",
        "t/a.dat",
        "t/missing",
        // cr-uv1-1, the operand as typed: a `.` after a link names the
        // directory it points to, as a separator does; a `.` on the way
        // says nothing; a space at the end is part of the name; a file
        // or a broken link typed as a directory is none.
        "t/link/.",
        "t/sub/.",
        "t/./sub",
        "t/sp ",
        "t/a.dat/",
        "t/broken/",
        "t/missing/",
        // cr-uv1-4: every separator typed after the start is kept in what
        // is printed below it, as `find` keeps it.
        "t/sub//",
        "t//",
    ];
    let mut compared = 0;
    for (start, expression) in starts.iter().flat_map(|start| {
        let few: Vec<Vec<&str>> = vec![vec![], vec!["-name", "*i*"], vec!["-type", "d"]];
        let these = if *start == "t" {
            expressions.clone()
        } else {
            few
        };
        these
            .into_iter()
            .map(move |expression| (*start, expression))
    }) {
        let system = Command::new("find")
            .arg(start)
            .args(&expression)
            .current_dir(&system_root)
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::null())
            .output()
            .expect("the system find");
        let operand = remote(&ctx, start);
        let mut args = vec!["find", operand.as_str()];
        args.extend(expression.iter().copied());
        let ours = blit(&ctx, &args);

        // Lines as bytes: a name need not be text.
        let lines = |out: &[u8], prefix: &[u8]| -> Vec<Vec<u8>> {
            let mut lines: Vec<Vec<u8>> = out
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| line.strip_prefix(prefix).unwrap_or(line).to_vec())
                .collect();
            lines.sort();
            lines
        };
        let module = remote(&ctx, "");
        assert_eq!(
            lines(&ours.stdout, module.as_bytes())
                .iter()
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect::<Vec<_>>(),
            lines(&system.stdout, b"")
                .iter()
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect::<Vec<_>>(),
            "find {start} {expression:?}\n{}",
            ours.all()
        );
        assert_eq!(
            lines(&ours.stdout, module.as_bytes()),
            lines(&system.stdout, b""),
            "find {start} {expression:?}: the same bytes"
        );
        if is_root {
            continue;
        }
        let mut theirs: Vec<String> = String::from_utf8_lossy(&system.stderr)
            .lines()
            .map(str::to_string)
            .collect();
        let mut said: Vec<String> = ours
            .stderr
            .lines()
            .map(|line| {
                line.replacen("blit find: ", "find: ", 1)
                    .replace(&module, "")
            })
            .collect();
        theirs.sort();
        said.sort();
        assert_eq!(said, theirs, "find {start} {expression:?}");
        assert_eq!(
            ours.code,
            system.status.code(),
            "find {start} {expression:?}"
        );
        compared += 1;
    }
    for root in [system_root.as_path(), ctx.module_dir.as_path()] {
        fs::set_permissions(root.join("t/locked"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    if !is_root {
        assert!(compared > 100, "{compared} expressions were compared");
    }
}

/// cr-uv2-6, where the system command IS the reference. Two tests chose
/// otherwise than `find`:
///
/// - the module typed with a final `.` — `HOST:/module/.` — was given the
///   module's name, so `-name .` left the start out and `-name module`
///   took it; `find dir/.` names its start `.`;
/// - `[[:print:]]` matched a name that is a code point no character is
///   assigned to (U+0378), which is in no class of `find`'s.
#[cfg(target_os = "linux")]
#[test]
fn find_names_its_start_and_reads_a_class_as_the_system_find_does() {
    let ctx = TestContext::new();
    write(&ctx.module_dir, "sub/f");
    // The system's `find` sees the directory the module is served from,
    // by that directory's name; the module's name stands for it here.
    let served = ctx.module_dir.file_name().unwrap().to_str().unwrap();
    let printed = |out: &[u8]| !out.iter().all(u8::is_ascii_whitespace);
    for after in [
        "", ".", "./", ".//", "./.", "sub", "sub/.", "sub/./", "./sub",
    ] {
        for name in [".", "OWN", "sub", "*", ".*", "?", "./"] {
            let system = Command::new("find")
                .arg(format!("{served}/{after}"))
                .args(["-maxdepth", "0", "-name"])
                .arg(name.replace("OWN", served))
                .current_dir(ctx.module_dir.parent().unwrap())
                .env("LC_ALL", "C.UTF-8")
                .stdin(Stdio::null())
                .output()
                .expect("the system find");
            let ours = blit(
                &ctx,
                &[
                    "find",
                    &remote(&ctx, after),
                    "-maxdepth",
                    "0",
                    "-name",
                    &name.replace("OWN", "test"),
                ],
            );
            assert_eq!(
                printed(&ours.stdout),
                printed(&system.stdout),
                "start '{after}' -name '{name}'\n{}",
                ours.all()
            );
            assert_eq!(
                ours.code,
                system.status.code(),
                "start '{after}' -name '{name}'"
            );
        }
    }

    // One character each: unassigned, the letter before it, the greek
    // question mark after, a control, a space that is no `space`.
    for name in [
        "\u{378}",
        "\u{377}",
        "\u{37e}",
        "\u{85}",
        "\u{a0}",
        "a",
        "\u{e0080}",
    ] {
        write(&ctx.module_dir, &format!("classes/{name}"));
    }
    for class in [
        "alpha", "alnum", "upper", "lower", "space", "blank", "cntrl", "print", "graph", "punct",
    ] {
        for pattern in [format!("[[:{class}:]]"), format!("[![:{class}:]]")] {
            let system = Command::new("find")
                .args(["classes", "-name", &pattern])
                .current_dir(&ctx.module_dir)
                .env("LC_ALL", "C.UTF-8")
                .stdin(Stdio::null())
                .output()
                .expect("the system find");
            let ours = blit(&ctx, &["find", &remote(&ctx, "classes"), "-name", &pattern]);
            let mut theirs: Vec<String> = String::from_utf8_lossy(&system.stdout)
                .lines()
                .map(|line| format!("{:x?}", line.as_bytes()))
                .collect();
            theirs.sort();
            let module = remote(&ctx, "");
            let mut found: Vec<String> = String::from_utf8_lossy(&ours.stdout)
                .lines()
                .map(|line| {
                    format!(
                        "{:x?}",
                        line.strip_prefix(&module).unwrap_or(line).as_bytes()
                    )
                })
                .collect();
            found.sort();
            assert_eq!(found, theirs, "-name '{pattern}'\n{}", ours.all());
        }
    }
    // The reviewer's: a name that is U+0378 is not printable.
    let ours = blit(
        &ctx,
        &["find", &remote(&ctx, "classes"), "-name", "[[:print:]]"],
    );
    assert!(
        !ours.lines().iter().any(|line| line.ends_with('\u{378}')),
        "{}",
        ours.all()
    );
}

/// cr-uv1-4: what `find` prints can be given back. A name that is not
/// text is printed by its bytes; those bytes are a start `find` takes, a
/// literal `-name` pattern it matches, and an operand `rm` removes — each
/// was refused as "not valid text". Against the system `find` where it is
/// the reference.
#[cfg(unix)]
#[test]
fn a_name_that_is_not_text_goes_round() {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let ctx = TestContext::new();
    let system_root = ctx.workspace.join("system");
    for root in [system_root.as_path(), ctx.module_dir.as_path()] {
        write(root, "t/plain.dat");
        write(root, "t/sub/inner.dat");
        if fs::write(root.join("t").join(OsStr::from_bytes(b"bad\xff.dat")), b"x").is_err() {
            eprintln!("this filesystem refuses a name that is not text");
            return;
        }
        fs::write(root.join("t/sub").join(OsStr::from_bytes(b"in\xfe")), b"x").unwrap();
    }
    let ours = |args: &[&OsStr]| {
        let mut cmd = Command::new(&ctx.cli_bin);
        cmd.arg("--config-dir").arg(&ctx.config_dir).args(args);
        run_with_timeout(cmd, Duration::from_secs(60))
    };
    let operand = |below: &[u8]| -> OsString {
        let mut typed = remote(&ctx, "").into_bytes();
        typed.extend_from_slice(below);
        OsString::from_vec(typed)
    };
    let lines = |out: &[u8]| -> Vec<Vec<u8>> {
        let module = remote(&ctx, "").into_bytes();
        let mut lines: Vec<Vec<u8>> = out
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| line.strip_prefix(&module[..]).unwrap_or(line).to_vec())
            .collect();
        lines.sort();
        lines
    };

    // Printed by its bytes.
    let all = ours(&[OsStr::new("find"), &operand(b"t")]);
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    assert!(lines(&all.stdout).contains(&b"t/bad\xff.dat".to_vec()));

    // The same bytes as a start, as a pattern, and under `-iname`.
    for (start, expression) in [
        (&b"t/bad\xff.dat"[..], vec![]),
        (b"t", vec![&b"-name"[..], b"bad\xff.dat"]),
        (b"t", vec![b"-name", b"bad\xff*"]),
        (b"t", vec![b"-name", b"in\xfe"]),
        (b"t", vec![b"-iname", b"BAD\xff.DAT"]),
        (b"t/sub", vec![b"-name", b"*\xfe"]),
    ] {
        let typed = operand(start);
        let mut args: Vec<&OsStr> = vec![OsStr::new("find"), &typed];
        args.extend(expression.iter().map(|word| OsStr::from_bytes(word)));
        let found = ours(&args);
        assert!(
            found.status.success(),
            "find {:?}: {}",
            String::from_utf8_lossy(start),
            String::from_utf8_lossy(&found.stderr)
        );
        if cfg!(target_os = "linux") {
            let system = Command::new("find")
                .arg(OsStr::from_bytes(start))
                .args(expression.iter().map(|word| OsStr::from_bytes(word)))
                .current_dir(&system_root)
                .env("LC_ALL", "C.UTF-8")
                .stdin(Stdio::null())
                .output()
                .expect("the system find");
            assert_eq!(
                lines(&found.stdout),
                lines(&system.stdout),
                "find {:?} {:?}",
                String::from_utf8_lossy(start),
                expression
                    .iter()
                    .map(|word| String::from_utf8_lossy(word).into_owned())
                    .collect::<Vec<_>>()
            );
        }
        assert!(!found.stdout.is_empty(), "something is found");
    }

    // And each line `find` printed for it is an operand `rm` removes.
    let printed = ours(&[
        OsStr::new("find"),
        &operand(b"t"),
        OsStr::new("-name"),
        OsStr::from_bytes(b"*\xff*"),
    ]);
    let line = printed
        .stdout
        .strip_suffix(b"\n")
        .expect("one line")
        .to_vec();
    assert_eq!(
        line,
        operand(b"t/bad\xff.dat").into_vec(),
        "the line is the operand"
    );
    let removed = ours(&[OsStr::new("rm"), OsStr::new("-y"), OsStr::from_bytes(&line)]);
    assert!(
        removed.status.success() && removed.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!ctx
        .module_dir
        .join("t")
        .join(OsStr::from_bytes(b"bad\xff.dat"))
        .exists());
    assert!(ctx.module_dir.join("t/plain.dat").exists());
    // One that is not there is named in what `rm` says as `rm` writes a
    // name that is not text (cr-uv2-5): so that it reads back as that
    // name, and not as the one with U+FFFD in the byte's place.
    let missing = ours(&[OsStr::new("rm"), OsStr::new("-y"), OsStr::from_bytes(&line)]);
    assert_eq!(missing.status.code(), Some(1));
    let module = String::from_utf8(operand(b"").into_vec()).expect("the daemon's part is text");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        format!(
            "blit rm: cannot remove '{module}t/bad'$'\\377''.dat': No such file or directory\n"
        )
    );
}

/// AC-12, on every Unix: a directory that cannot be read is listed like
/// any entry, reported in `find`'s words with the path as typed, and the
/// rest is still printed — with exit status 1. A link is listed and not
/// entered. A name that is not text is printed as the bytes it is.
#[cfg(unix)]
#[test]
fn find_reports_what_it_cannot_read_and_goes_on() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let ctx = TestContext::new();
    tree(&ctx.module_dir);
    let t = ctx.module_dir.join("t");
    std::os::unix::fs::symlink("sub", t.join("link")).unwrap();
    let raw_kept = fs::write(t.join(std::ffi::OsStr::from_bytes(b"bad\xff.dat")), b"x").is_ok();
    write(&t, "locked/inside.dat");
    fs::set_permissions(t.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(t.join("locked")).is_ok();
    let operand = remote(&ctx, "t");
    let ran = blit(&ctx, &["find", &operand]);
    fs::set_permissions(t.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();

    let lines = ran.lines();
    assert!(lines.contains(&format!("{operand}/link")), "{}", ran.all());
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with(&format!("{operand}/link/"))),
        "{}",
        ran.all()
    );
    assert!(
        lines.contains(&format!("{operand}/sub/deep/er.dat")),
        "{}",
        ran.all()
    );
    if raw_kept {
        let mut wanted = format!("{operand}/").into_bytes();
        wanted.extend_from_slice(b"bad\xff.dat\n");
        assert!(
            ran.stdout
                .windows(wanted.len())
                .any(|window| window == wanted),
            "the name's own bytes are printed\n{}",
            ran.all()
        );
    }
    if readable {
        eprintln!("running as root: every directory can be read; nothing to report");
        return;
    }
    assert_eq!(ran.code, Some(1), "{}", ran.all());
    assert_eq!(
        ran.stderr.trim_end(),
        format!("blit find: \u{2018}{operand}/locked\u{2019}: Permission denied"),
        "{}",
        ran.all()
    );
    assert!(
        lines.contains(&format!("{operand}/locked")),
        "the directory itself is an entry"
    );
    assert!(!lines.contains(&format!("{operand}/locked/inside.dat")));

    // A path that is not there: reported the same way, nothing found.
    let missing = remote(&ctx, "t/missing");
    let ran = blit(&ctx, &["find", &missing, "-name", "*"]);
    assert_eq!(ran.code, Some(1), "{}", ran.all());
    assert!(ran.stdout.is_empty(), "{}", ran.all());
    assert!(
        ran.stderr
            .starts_with(&format!("blit find: \u{2018}{missing}\u{2019}: ")),
        "{}",
        ran.all()
    );
}

/// AC-8 and AC-4's refusals: a word of `find` that `blit find` does not
/// take, a test with no argument, an option it had before 1.0 — each is
/// refused by name before anything is asked of a daemon. The path here is
/// on a port nothing listens on: a command that asked would say it could
/// not connect.
#[test]
fn find_refuses_what_it_does_not_take_before_asking_anything() {
    let ctx = TestContext::new();
    let nowhere = "127.0.0.1:9:/test/t";
    for (words, said) in [
        (&["-newer", "x"][..], "-newer is not supported"),
        (&["-name", "x", "-o", "-name", "y"], "-o is not supported"),
        (&["!", "-name", "x"], "! is not supported"),
        (&["-delete", "-name", "x"], "-delete must be the last word"),
        (&["-exec", "rm", "{}", ";"], "-exec is not supported"),
        (&["-print"], "-print is not supported"),
        (&["-size", "+1b"], "`b' is not a unit blit find takes"),
        (&["-mtime", "1.5"], "-mtime 1.5: expected [+|-]N"),
        (&["-newer", "x"], "-newer is not supported"),
        (&["-type", "b"], "-type b is not supported"),
        (&["-name"], "missing argument to `-name'"),
        (&["-maxdepth", "x"], "-maxdepth x"),
        (
            &["--pattern", "*.csv"],
            "--pattern is gone: write -name '*.csv'",
        ),
        (
            &["--case-insensitive"],
            "--case-insensitive is gone: write -iname PATTERN",
        ),
        (&["--files"], "--files is gone: write -type f"),
        (&["--dirs"], "--dirs is gone: write -type d"),
        (&["--limit", "3"], "--limit is gone"),
        (&["other/path"], "`other/path` is not a test"),
    ] {
        let mut args = vec!["find", nowhere];
        args.extend(words.iter().copied());
        let ran = blit(&ctx, &args);
        assert_ne!(ran.code, Some(0), "{words:?}\n{}", ran.all());
        assert!(ran.stdout.is_empty(), "{words:?}\n{}", ran.all());
        assert!(ran.stderr.contains(said), "{words:?}\n{}", ran.all());
        assert!(
            !ran.stderr.to_lowercase().contains("connect"),
            "{words:?}: refused before anything was asked\n{}",
            ran.all()
        );
    }
    // And a path that is not on a daemon.
    let ran = blit(
        &ctx,
        &["find", ctx.workspace.to_str().unwrap(), "-name", "x"],
    );
    assert_ne!(ran.code, Some(0));
    assert!(
        ran.stderr.contains("requires a remote path"),
        "{}",
        ran.all()
    );
}

/// AC-11, an asker of another contract against this daemon: the walk is
/// refused before anything is read — an older asker and a newer one alike
/// — with both versions named. (A daemon too old to know the request at
/// all is `remote_remote.rs`'s fake.)
#[test]
fn a_daemon_refuses_find_from_another_contract() {
    use blit_core::generated::blit_client::BlitClient;
    use blit_core::generated::FindPathsRequest;
    use blit_core::transfer_session::CONTRACT_VERSION;

    let ctx = TestContext::new();
    tree(&ctx.module_dir);
    let request = |contract_version: u32| FindPathsRequest {
        contract_version,
        module: "test".into(),
        start_path: "t".into(),
        raw_start_path: None,
        ..Default::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut client = BlitClient::connect(format!("http://127.0.0.1:{}", ctx.daemon_port))
            .await
            .expect("connect");
        for version in [CONTRACT_VERSION - 1, CONTRACT_VERSION + 1] {
            let status = client
                .find_paths(request(version))
                .await
                .expect_err("find from another contract");
            assert_eq!(status.code(), tonic::Code::FailedPrecondition);
            assert!(
                status
                    .message()
                    .contains(&format!("daemon v{CONTRACT_VERSION}"))
                    && status.message().contains(&format!("client v{version}")),
                "{}",
                status.message()
            );
        }
        // The same request from this contract is answered.
        let mut replies = client
            .find_paths(request(CONTRACT_VERSION))
            .await
            .expect("find from this contract")
            .into_inner();
        assert!(replies.message().await.unwrap().is_some());
    });
}

/// `blit find … | head -1`: when whoever was reading has gone, the command
/// stops without a word, as a command the shell pipes does.
#[cfg(unix)]
#[test]
fn find_stops_quietly_when_its_reader_goes() {
    use std::io::{BufRead as _, BufReader, Read as _};
    let ctx = TestContext::new();
    for folder in 0..40 {
        for file in 0..250 {
            write(
                &ctx.module_dir,
                &format!("big/d{folder:02}/a-rather-long-file-name-{file:04}"),
            );
        }
    }
    let mut child = Command::new(&ctx.cli_bin)
        .arg("--config-dir")
        .arg(&ctx.config_dir)
        .args(["find", &remote(&ctx, "big")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blit find");
    let mut first = String::new();
    {
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        reader.read_line(&mut first).unwrap();
        // The reader goes, with most of the listing still to come.
    }
    let mut said = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(first.trim_end(), remote(&ctx, "big"));
    assert_eq!(said, "", "nothing is reported");
    assert_eq!(
        status.code(),
        Some(141),
        "as a command stopped by a closed pipe"
    );
}

/// The tree slice 4's guards walk: files of the sizes the units turn on,
/// files of ages either side of a day's end, a directory that is not
/// empty and a link, each named so that one pattern finds them all.
#[cfg(unix)]
fn sized_and_aged(root: &Path) {
    let t = root.join("t");
    fs::create_dir_all(t.join("sub/deep")).unwrap();
    fs::create_dir_all(t.join("gone.tmp/inner")).unwrap();
    for (name, bytes) in [
        ("a.tmp", 0),
        ("empty", 0),
        ("one", 1),
        ("b511", 511),
        ("b512", 512),
        ("b513", 513),
        ("k1", 1024),
        ("k1p", 1025),
        ("k2", 2048),
        ("m1", 1024 * 1024),
        ("m1m", 1024 * 1024 - 1),
        ("m1p", 1024 * 1024 + 1),
    ] {
        fs::write(t.join(name), vec![b'x'; bytes]).unwrap();
    }
    fs::write(t.join("gone.tmp/inner/f"), b"x").unwrap();
    // A name that is not text: found, matched and removed as the name it
    // is (AC-12). ci-macos-find-raw: where the filesystem takes one — APFS
    // refuses it (`Illegal byte sequence`), and the tree was never made.
    {
        use std::os::unix::ffi::OsStrExt;
        let _ = fs::write(t.join(std::ffi::OsStr::from_bytes(b"bad\xff.tmp")), b"x");
    }
    fs::write(t.join("sub/deep/x.tmp"), b"x").unwrap();
    fs::write(t.join("sub/deep/keep.txt"), b"x").unwrap();
    std::os::unix::fs::symlink("sub", t.join("link.tmp")).unwrap();
    let hour = 60 * 60;
    let now = blit_core::wire_metadata::unix_seconds(std::time::SystemTime::now());
    for (name, ago) in [
        ("now", 0),
        ("h23", 23 * hour),
        ("h25", 25 * hour),
        ("h47", 47 * hour),
        ("h49", 49 * hour),
        ("d10", 10 * 24 * hour + hour),
        ("future", -hour),
    ] {
        let path = t.join("sub").join(name);
        fs::write(&path, b"x").unwrap();
        std::fs::set_times(
            &path,
            std::fs::FileTimes::new()
                .set_modified(blit_core::wire_metadata::system_time_of(now - ago)),
        )
        .unwrap();
    }
}

/// Every entry below `root`, as a sorted list of its paths.
#[cfg(unix)]
fn listed(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            out.push(path.strip_prefix(root).unwrap().display().to_string());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                walk(&path, root, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// The system `find`, in the reference locale, from `root`.
#[cfg(target_os = "linux")]
fn system_find(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new("find")
        .args(args)
        .current_dir(root)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output()
        .expect("the system find")
}

/// Slice 4 (AC-5): `-size` and `-mtime` find what the system `find`
/// finds, for each way a number can be written — the rounding to units,
/// the whole days, a time still to come.
#[cfg(target_os = "linux")]
#[test]
fn find_tests_size_and_age_as_the_system_find_does() {
    let ctx = TestContext::new();
    let system_root = ctx.workspace.join("system");
    for root in [system_root.as_path(), ctx.module_dir.as_path()] {
        sized_and_aged(root);
    }
    let mut expressions: Vec<Vec<&str>> = Vec::new();
    for size in [
        "0", "1", "2", "+1", "-1", "-2", "1c", "512c", "+512c", "-512c", "1k", "2k", "+1k", "-1k",
        "-2k", "1M", "+1M", "-1M", "2M", "1G", "-1G", "0c", "+0",
    ] {
        expressions.push(vec!["-maxdepth", "1", "-type", "f", "-size", size]);
    }
    expressions.push(vec!["-size", "+0", "-type", "d"]);
    expressions.push(vec!["-size", "+1k", "-size", "-2M"]);
    expressions.push(vec!["-type", "l", "-size", "3c"]);
    for days in ["0", "1", "2", "+0", "+1", "-1", "-2", "+9", "10"] {
        expressions.push(vec!["-type", "f", "-name", "[dfhn]*", "-mtime", days]);
    }
    expressions.push(vec!["-mtime", "+0", "-size", "-2", "-type", "f"]);
    for expression in &expressions {
        let mut args = vec!["t"];
        args.extend(expression);
        let theirs = system_find(&system_root, &args);
        let mut ours_args = vec!["find".to_string(), remote(&ctx, "t")];
        ours_args.extend(expression.iter().map(|word| word.to_string()));
        let ours_args: Vec<&str> = ours_args.iter().map(String::as_str).collect();
        let ours = blit(&ctx, &ours_args);
        let mut expected: Vec<String> = String::from_utf8_lossy(&theirs.stdout)
            .lines()
            .map(|line| format!("{}{}", remote(&ctx, ""), line))
            .collect();
        expected.sort();
        assert_eq!(ours.lines(), expected, "{expression:?}\n{}", ours.all());
        assert_eq!(ours.code, theirs.status.code(), "{expression:?}");
    }
}

/// Slice 4 (AC-5, AC-12): `-delete` removes what the system `find`
/// removes — contents before their directory, a link as the link, a
/// directory that is not empty left with `find`'s own words and exit 1,
/// the walk going on past it — and prints nothing else. And what the same
/// expression lists without `-delete` is what `-delete` tries: the two
/// differ by exactly the entries that would not go.
#[cfg(target_os = "linux")]
#[test]
fn find_delete_removes_what_the_system_find_removes() {
    let expressions: Vec<Vec<&str>> = vec![
        vec!["-name", "*.tmp"],
        vec!["-name", "*.tmp", "-type", "f"],
        vec!["-maxdepth", "0"],
        vec!["-name", "nothing"],
        vec!["-name", "*.tmp", "-maxdepth", "1"],
        vec!["-type", "d", "-name", "sub"],
        vec!["-type", "d", "-name", "deep"],
        vec![],
        vec!["-size", "+1k"],
        vec!["-type", "f", "-mtime", "+1"],
        vec!["-type", "l"],
    ];
    for expression in &expressions {
        let ctx = TestContext::new();
        let system_root = ctx.workspace.join("system");
        for root in [system_root.as_path(), ctx.module_dir.as_path()] {
            sized_and_aged(root);
        }
        let mut words = vec!["find".to_string(), remote(&ctx, "t")];
        words.extend(expression.iter().map(|word| word.to_string()));
        let listing: Vec<&str> = words.iter().map(String::as_str).collect();
        let would_try = blit(&ctx, &listing).lines();
        let before = listed(&ctx.module_dir);

        let mut theirs_args = vec!["t"];
        theirs_args.extend(expression);
        theirs_args.push("-delete");
        let theirs = system_find(&system_root, &theirs_args);
        let mut deleting = listing.clone();
        deleting.extend(["-delete", "-y"]);
        let ours = blit(&ctx, &deleting);

        assert_eq!(
            listed(&ctx.module_dir),
            listed(&system_root),
            "what is left, {expression:?}\n{}",
            ours.all()
        );
        assert_eq!(
            ours.code,
            theirs.status.code(),
            "{expression:?}\n{}",
            ours.all()
        );
        assert!(ours.stdout.is_empty(), "nothing is printed: {}", ours.all());
        let said = |text: &str, ours: bool| -> Vec<String> {
            let mut lines: Vec<String> = text
                .lines()
                .map(|line| {
                    if ours {
                        line.replacen("blit find: ", "find: ", 1)
                            .replace(&remote(&ctx, ""), "")
                    } else {
                        line.to_string()
                    }
                })
                .collect();
            lines.sort();
            lines
        };
        assert_eq!(
            said(&ours.stderr, true),
            said(&String::from_utf8_lossy(&theirs.stderr), false),
            "{expression:?}"
        );
        // Listed, less what went, is what was said not to go.
        let after = listed(&ctx.module_dir);
        let went: Vec<String> = before
            .iter()
            .filter(|path| !after.contains(path))
            .map(|path| format!("{}{}", remote(&ctx, ""), path))
            .collect();
        let mut stayed: Vec<String> = would_try
            .iter()
            .filter(|path| !went.contains(path))
            .cloned()
            .collect();
        stayed.sort();
        let mut reported: Vec<String> = ours
            .stderr
            .lines()
            .filter_map(|line| {
                let line = line.strip_prefix("blit find: cannot delete \u{2018}")?;
                Some(line.split_once('\u{2019}')?.0.to_string())
            })
            .collect();
        reported.sort();
        assert_eq!(stayed, reported, "{expression:?}\n{}", ours.all());
    }
}

/// Slice 4 (AC-5, AC-10): `-delete` asks once, before anything is sent.
/// "No" stops it with nothing deleted and exit 0; nobody to answer stops
/// it with nothing deleted, exit 1 and the option that skips the
/// question; "yes" and `-y` go ahead.
#[cfg(unix)]
#[test]
fn find_delete_asks_before_anything_is_removed() {
    let ctx = TestContext::new();
    sized_and_aged(&ctx.module_dir);
    let target = remote(&ctx, "t");
    let answered = |answer: Option<&str>, args: &[&str]| {
        let mut cmd = Command::new(&ctx.cli_bin);
        cmd.arg("--config-dir").arg(&ctx.config_dir).args(args);
        match answer {
            Some(text) => {
                let path = ctx.workspace.join("answer.txt");
                fs::write(&path, text).unwrap();
                cmd.stdin(fs::File::open(&path).unwrap());
            }
            None => {
                cmd.stdin(Stdio::null());
            }
        }
        let output = run_with_timeout(cmd, Duration::from_secs(60));
        (
            output.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };
    let whole = listed(&ctx.module_dir);
    let args = [
        "find",
        target.as_str(),
        "-name",
        "*.tmp",
        "-type",
        "f",
        "-delete",
    ];

    let (code, said) = answered(None, &args);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("Delete every entry this finds under"),
        "{said}"
    );
    assert!(said.contains("pass -y"), "{said}");
    assert_eq!(
        listed(&ctx.module_dir),
        whole,
        "nothing was deleted\n{said}"
    );

    let (code, said) = answered(Some("n\n"), &args);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("Aborted."), "{said}");
    assert_eq!(listed(&ctx.module_dir), whole);

    let (code, said) = answered(Some("y\n"), &args);
    assert_eq!(code, Some(0), "{said}");
    let after_yes = listed(&ctx.module_dir);
    assert!(
        !after_yes.iter().any(|path| path.starts_with("t/bad")),
        "the name that is not text went: {after_yes:?}"
    );
    assert!(
        !after_yes.contains(&"t/a.tmp".to_string())
            && !after_yes.contains(&"t/sub/deep/x.tmp".to_string())
            && after_yes.contains(&"t/gone.tmp".to_string())
            && after_yes.contains(&"t/link.tmp".to_string()),
        "{after_yes:?}"
    );

    // `-y` as a word of the expression, and as the command's own option.
    for args in [
        vec!["find", target.as_str(), "-name", "k1", "-delete", "-y"],
        vec!["find", "-y", target.as_str(), "-name", "k2", "-delete"],
    ] {
        let (code, said) = answered(None, &args);
        assert_eq!(code, Some(0), "{args:?}: {said}");
        assert!(!said.contains("Delete every entry"), "{args:?}: {said}");
    }
    let end = listed(&ctx.module_dir);
    assert!(!end.contains(&"t/k1".to_string()) && !end.contains(&"t/k2".to_string()));
}

/// Slice 4 (AC-5): `-delete` is refused on a module nothing may change,
/// before anything is read; and it never removes a module itself — what
/// is in it goes, as `find . -delete` leaves `.`.
#[cfg(unix)]
#[test]
fn find_delete_changes_no_read_only_module_and_removes_no_module() {
    let read_only = TestContext::new_read_only();
    sized_and_aged(&read_only.module_dir);
    let whole = listed(&read_only.module_dir);
    let ran = blit(
        &read_only,
        &[
            "find",
            &remote(&read_only, "t"),
            "-name",
            "*.tmp",
            "-delete",
            "-y",
        ],
    );
    assert_ne!(ran.code, Some(0), "{}", ran.all());
    assert!(ran.stderr.contains("read-only"), "{}", ran.all());
    assert_eq!(listed(&read_only.module_dir), whole);
    // It still lists.
    let listing = blit(
        &read_only,
        &["find", &remote(&read_only, "t"), "-name", "a.tmp"],
    );
    assert_eq!(listing.code, Some(0), "{}", listing.all());

    let ctx = TestContext::new();
    sized_and_aged(&ctx.module_dir);
    let ran = blit(&ctx, &["find", &remote(&ctx, ""), "-delete", "-y"]);
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    assert!(ran.stderr.is_empty(), "{}", ran.all());
    assert!(ctx.module_dir.is_dir(), "the module stays");
    assert!(listed(&ctx.module_dir).is_empty(), "and nothing in it");
}

/// Slice 4 (AC-5): `-delete` does with its start what the system `find`
/// does, for each way a start is typed — measured with GNU find 4.11.0,
/// 2026-11-21. A start with a separator after it names the directory and
/// goes as a directory or not at all; one whose last name is `.` loses
/// what is in it and stays, `Invalid argument`; a link, a file and a
/// directory typed plainly go as what they are; one that is not there is
/// reported, and nothing is removed.
///
/// A link typed with a separator after it is gone through, as `find` goes
/// through it (D-2026-11-27-5; it was a deliberate difference): what is in
/// the directory it leads to goes, and then `find` says `Not a directory`
/// of the link — or `Invalid argument`, typed `link/.`.
#[cfg(target_os = "linux")]
#[test]
fn find_delete_starts_where_the_system_find_starts() {
    for (start, expression) in [
        ("t/", &[][..]),
        ("t/.", &[]),
        ("t/sub/.", &[]),
        ("t/sub/.", &["-name", "h*"]),
        ("t/link.tmp", &[]),
        ("t/link.tmp/", &[]),
        ("t/link.tmp/.", &[]),
        ("t/link.tmp//", &["-name", "h*"]),
        ("t/link.tmp/", &["-maxdepth", "0"]),
        ("t/link.tmp/", &["-type", "d"]),
        ("t/broken", &[]),
        ("t/broken/", &[]),
        ("t/a.tmp", &[]),
        ("t/a.tmp/", &[]),
        ("t/missing", &[]),
        ("t/sub/deep/", &[]),
        ("t//sub", &[]),
        ("t/gone.tmp", &["-maxdepth", "0"]),
        ("t/gone.tmp/", &["-type", "f"]),
    ] {
        let ctx = TestContext::new();
        let system_root = ctx.workspace.join("system");
        for root in [system_root.as_path(), ctx.module_dir.as_path()] {
            sized_and_aged(root);
            std::os::unix::fs::symlink("nowhere", root.join("t/broken")).unwrap();
        }
        let mut theirs_args = vec![start];
        theirs_args.extend(expression);
        theirs_args.push("-delete");
        let theirs = system_find(&system_root, &theirs_args);
        let target = remote(&ctx, start);
        let mut ours_args = vec!["find", target.as_str()];
        ours_args.extend(expression);
        ours_args.extend(["-delete", "-y"]);
        let ours = blit(&ctx, &ours_args);
        let what = format!("find {start} {expression:?} -delete\n{}", ours.all());
        assert_eq!(listed(&ctx.module_dir), listed(&system_root), "{what}");
        assert_eq!(ours.code, theirs.status.code(), "{what}");
        assert!(ours.stdout.is_empty(), "{what}");
        let mut said: Vec<String> = ours
            .stderr
            .lines()
            .map(|line| {
                line.replacen("blit find: ", "find: ", 1)
                    .replace(&remote(&ctx, ""), "")
            })
            .collect();
        said.sort();
        let mut they_said: Vec<String> = String::from_utf8_lossy(&theirs.stderr)
            .lines()
            .map(str::to_string)
            .collect();
        they_said.sort();
        assert_eq!(said, they_said, "{what}");
    }
}

/// Every directory below `dir`, never through a link, made writable again.
#[cfg(target_os = "linux")]
fn unlock_all(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if dir.is_symlink() || !dir.is_dir() {
        return;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        unlock_all(&entry.path());
    }
}

/// D-2026-11-27-5, where the system command IS the reference ("Exactly as
/// local … find"; it was cr-uv4-3's and slice 4's deliberate difference):
/// `-delete` treats a link as GNU `find` 4.11.0 treats it, on the same
/// tree, for the same start and tests — what is left on disk, the lines
/// it prints and its exit status (measured 2026-11-27).
///
/// 1. A link IN THE MIDDLE of the start's path is followed —
///    `t/alias/entry` removes `t/real/entry` — relative, absolute, in a
///    chain, with or without tests or a separator after it.
/// 2. A start that is a link typed WITH a separator after it is gone
///    through: what is in the directory it leads to is removed, and then
///    the link is tried as a directory — `Not a directory`, exit 1 (or
///    `Invalid argument`, typed `link/.`; nothing at all said when the
///    start is not among what the tests find). To a file, to nothing, or
///    round in a ring, the start is reported and nothing goes. One that
///    leads back to the directory holding it empties that.
/// 3. Typed WITHOUT one, the link is removed itself.
/// 4. A link met below the start goes as the link and is never entered.
/// 5. The links of one start's path are counted as one path's (cr-r47-2):
///    one past what the system follows is `Too many levels of symbolic
///    links`, and nothing goes.
#[cfg(target_os = "linux")]
#[test]
fn find_delete_follows_links_as_the_system_find_does() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let is_root = Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout == b"0\n")
        .unwrap_or(false);
    let build = |root: &Path| {
        let t = root.join("t");
        fs::create_dir_all(t.join("real/entry/inner")).unwrap();
        fs::create_dir_all(t.join("target/sub")).unwrap();
        fs::create_dir_all(t.join("locked-target/held")).unwrap();
        for file in [
            "real/entry/f.tmp",
            "real/entry/inner/g.tmp",
            "real/keep",
            "target/kept.txt",
            "target/sub/deep.txt",
            "file.txt",
            "locked-target/open.txt",
            "locked-target/held/x",
        ] {
            fs::write(t.join(file), b"x").unwrap();
        }
        symlink("real", t.join("alias")).unwrap();
        symlink("target", t.join("link")).unwrap();
        symlink("link", t.join("chain")).unwrap();
        symlink(
            fs::canonicalize(root).unwrap().join("t/target"),
            t.join("abs-in"),
        )
        .unwrap();
        symlink("file.txt", t.join("to-file")).unwrap();
        symlink("nowhere", t.join("to-nothing")).unwrap();
        symlink("loop2", t.join("loop1")).unwrap();
        symlink("loop1", t.join("loop2")).unwrap();
        symlink(".", t.join("real/self")).unwrap();
        symlink("../file.txt", t.join("target/inner-link")).unwrap();
        symlink("locked-target", t.join("to-locked")).unwrap();
        fs::set_permissions(
            t.join("locked-target/held"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        // A directory that can be written and searched, not read, and a
        // link to it.
        fs::create_dir_all(t.join("blind")).unwrap();
        fs::write(t.join("blind/f"), b"x").unwrap();
        fs::set_permissions(t.join("blind"), fs::Permissions::from_mode(0o300)).unwrap();
        symlink("blind", t.join("to-blind")).unwrap();
        // cr-r47-2's tree: links on the way to a directory, `w1` to
        // `w25`, and links at the last name, `far/l1` to `far/l16`.
        fs::create_dir_all(t.join("far/target/sub")).unwrap();
        fs::write(t.join("far/target/kept.txt"), b"x").unwrap();
        fs::write(t.join("far/target/sub/deep.txt"), b"x").unwrap();
        symlink("far", t.join("w1")).unwrap();
        for i in 2..=25 {
            symlink(format!("w{}", i - 1), t.join(format!("w{i}"))).unwrap();
        }
        symlink("target", t.join("far/l1")).unwrap();
        for i in 2..=16 {
            symlink(format!("l{}", i - 1), t.join(format!("far/l{i}"))).unwrap();
        }
    };
    let mut cases: Vec<(&str, &[&str])> = vec![
        // 1. A link in the middle of the start's path.
        ("t/alias/entry", &[]),
        ("t/alias/entry/", &[]),
        ("t/alias/entry", &["-name", "*.tmp"]),
        ("t/alias/entry/inner/g.tmp", &[]),
        ("t/alias/keep", &["-type", "f"]),
        ("t/chain/sub", &[]),
        ("t/abs-in/sub", &[]),
        ("t/link/kept.txt", &[]),
        ("t/loop1/x", &[]),
        // 2. A start that is a link typed with a separator after it.
        ("t/link/", &[]),
        ("t/link/.", &[]),
        ("t/link//", &[]),
        ("t/link/", &["-name", "*.txt"]),
        ("t/link/", &["-type", "d"]),
        ("t/link/", &["-maxdepth", "0"]),
        ("t/chain/", &[]),
        ("t/abs-in/", &[]),
        ("t/to-file/", &[]),
        ("t/to-nothing/", &[]),
        ("t/loop1/", &[]),
        ("t/real/self/", &[]),
        // 3. Typed without one.
        ("t/link", &[]),
        ("t/chain", &["-type", "l"]),
        // 4. A link met below the start.
        ("t/target", &[]),
        ("t/real", &[]),
        ("t", &["-type", "l"]),
        // 5. cr-r47-2: the links of one start's path are one count — 25
        //    on the way and 16 at the last name are one more than the
        //    system follows; 24 and 16, the most it follows.
        ("t/w25/l16/", &[]),
        ("t/w24/l16/", &[]),
        ("t/w25/l16", &[]),
        ("t/w25/l16/kept.txt", &[]),
    ];
    if is_root {
        eprintln!("running as root: a directory that cannot be written stops nothing; that case is skipped");
    } else {
        cases.push(("t/to-locked/", &[]));
        cases.push(("t/to-blind/", &[]));
    }
    for (start, expression) in cases {
        let ctx = TestContext::new();
        let system_root = ctx.workspace.join("system");
        for root in [system_root.as_path(), ctx.module_dir.as_path()] {
            build(root);
        }
        let mut theirs_args = vec![start];
        theirs_args.extend(expression);
        theirs_args.push("-delete");
        let theirs = system_find(&system_root, &theirs_args);
        let target = remote(&ctx, start);
        let mut ours_args = vec!["find", target.as_str()];
        ours_args.extend(expression);
        ours_args.extend(["-delete", "-y"]);
        let ours = blit(&ctx, &ours_args);
        let what = format!("find {start} {expression:?} -delete\n{}", ours.all());
        for root in [system_root.as_path(), ctx.module_dir.as_path()] {
            unlock_all(&root.join("t"));
        }
        assert_eq!(listed(&ctx.module_dir), listed(&system_root), "{what}");
        assert_eq!(ours.code, theirs.status.code(), "{what}");
        assert!(ours.stdout.is_empty(), "{what}");
        let mut said: Vec<String> = ours
            .stderr
            .lines()
            .map(|line| {
                line.replacen("blit find: ", "find: ", 1)
                    .replace(&remote(&ctx, ""), "")
            })
            .collect();
        said.sort();
        let mut they_said: Vec<String> = String::from_utf8_lossy(&theirs.stderr)
            .lines()
            .map(str::to_string)
            .collect();
        they_said.sort();
        assert_eq!(said, they_said, "{what}");
    }
}

/// What `find -delete` does with a start that is a link to the module's
/// root, typed with a separator after it (`up -> .`): find's rule for the
/// root is unchanged by D-2026-11-27-5 — `find HOST:/m/ -delete` removes
/// everything in the module and passes over the module itself, exit 0 —
/// and through the link the same goes, and the module stays; then the
/// link is tried as a directory, and it went with everything else, so it
/// is `No such file or directory`, exit 1, as GNU `find self/ -delete`
/// says (`find_delete_follows_links_as_the_system_find_does`).
#[cfg(unix)]
#[test]
fn find_delete_through_a_link_to_the_module_empties_it_as_find_of_the_module_does() {
    let build = |root: &Path| {
        let _ = fs::remove_dir_all(root.join("t"));
        fs::create_dir_all(root.join("t/sub")).unwrap();
        fs::write(root.join("t/sub/f"), b"x").unwrap();
        fs::write(root.join("top.txt"), b"x").unwrap();
        let _ = fs::remove_file(root.join("up"));
        std::os::unix::fs::symlink(".", root.join("up")).unwrap();
    };
    let ctx = TestContext::new();
    build(&ctx.module_dir);
    let module = remote(&ctx, "");
    let ran = blit(&ctx, &["find", &module, "-delete", "-y"]);
    assert_eq!(
        (ran.code, ran.stdout.as_slice(), ran.stderr.as_str()),
        (Some(0), &b""[..], ""),
        "{}",
        ran.all()
    );
    assert!(ctx.module_dir.is_dir() && listed(&ctx.module_dir).is_empty());

    build(&ctx.module_dir);
    let up = remote(&ctx, "up/");
    let ran = blit(&ctx, &["find", &up, "-delete", "-y"]);
    assert_eq!(
        (ran.code, ran.stdout.as_slice(), ran.stderr.as_str()),
        (
            Some(1),
            &b""[..],
            format!("blit find: cannot delete \u{2018}{up}\u{2019}: No such file or directory\n")
                .as_str()
        ),
        "{}",
        ran.all()
    );
    assert!(ctx.module_dir.is_dir(), "the module stays");
    assert!(listed(&ctx.module_dir).is_empty(), "and nothing in it");
}

/// D-2026-11-27-5's boundary, which "as local" does not lift: a start of
/// `find -delete` whose path leads out of the module — through a link in
/// the middle or a link typed with a separator after it, by its own text,
/// relative or absolute, or by a link it leads to — is refused before
/// anything is read, as such a start always was, and NOTHING outside is
/// touched, byte for byte. Typed plainly, such a link is an entry of the
/// module and goes as the link.
#[cfg(unix)]
#[test]
fn find_delete_never_leaves_the_module_through_a_link() {
    use std::os::unix::fs::symlink;
    fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = path.strip_prefix(base).unwrap().display().to_string();
                let kind = entry.file_type().unwrap();
                if kind.is_symlink() {
                    use std::os::unix::ffi::OsStrExt;
                    let text = fs::read_link(&path).unwrap();
                    out.push((name, text.as_os_str().as_bytes().to_vec()));
                } else if kind.is_dir() {
                    out.push((name, b"/".to_vec()));
                    walk(&path, base, out);
                } else {
                    out.push((name, fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }
    let ctx = TestContext::new();
    let outside = ctx.workspace.join("outside");
    fs::create_dir_all(outside.join("victim/sub/deeper")).unwrap();
    fs::write(outside.join("victim/v.tmp"), b"not yours").unwrap();
    fs::write(outside.join("victim/sub/w.tmp"), b"not yours").unwrap();
    fs::write(outside.join("victim/sub/deeper/x.tmp"), b"not yours").unwrap();
    let t = ctx.module_dir.join("t");
    fs::create_dir_all(&t).unwrap();
    fs::write(t.join("inside.tmp"), b"x").unwrap();
    symlink(
        fs::canonicalize(&outside).unwrap().join("victim"),
        t.join("out-abs"),
    )
    .unwrap();
    symlink("../../outside/victim", t.join("out-rel")).unwrap();
    symlink("out-abs", t.join("chain-out")).unwrap();
    let whole = snapshot(&outside);
    let links = ["out-abs", "out-rel", "chain-out"];

    for start in [
        "t/out-abs/",
        "t/out-rel/",
        "t/chain-out/",
        "t/out-abs/sub",
        "t/out-rel/sub/",
        "t/chain-out/sub/deeper",
        "t/out-abs/v.tmp",
    ] {
        for expression in [&[][..], &["-name", "*.tmp"]] {
            let target = remote(&ctx, start);
            let mut args = vec!["find", target.as_str()];
            args.extend(expression);
            args.extend(["-delete", "-y"]);
            let ran = blit(&ctx, &args);
            let what = format!("find {start} {expression:?} -delete\n{}", ran.all());
            assert_ne!(ran.code, Some(0), "{what}");
            assert!(ran.stdout.is_empty(), "{what}");
            assert!(
                ran.stderr.contains("path containment"),
                "refused for leaving the module: {what}"
            );
            assert_eq!(snapshot(&outside), whole, "{what}: outside, byte for byte");
            for link in links {
                assert!(t.join(link).is_symlink(), "{what}: {link} stands");
            }
        }
    }
    // cr-r47-3: typed plainly, a start that is such a link is an entry of
    // the module — the link itself, never looked through — found as `find`
    // finds it, and removed as the link, with nothing outside touched. It
    // was refused, as the start of every read that is a link out of the
    // module was. Without `-delete` it is listed; with a test it does not
    // pass, nothing goes.
    for link in links {
        let start = remote(&ctx, &format!("t/{link}"));
        let ran = blit(&ctx, &["find", &start]);
        assert_eq!(
            (ran.code, ran.stdout.as_slice(), ran.stderr.as_str()),
            (Some(0), format!("{start}\n").as_bytes(), ""),
            "{link}: {}",
            ran.all()
        );
        let ran = blit(&ctx, &["find", &start, "-type", "d", "-delete", "-y"]);
        assert_eq!(ran.code, Some(0), "{link}: {}", ran.all());
        assert!(t.join(link).is_symlink(), "{link}: no link is a directory");
        let ran = blit(&ctx, &["find", &start, "-delete", "-y"]);
        assert_eq!(
            (ran.code, ran.stdout.as_slice(), ran.stderr.as_str()),
            (Some(0), &b""[..], ""),
            "{link}: {}",
            ran.all()
        );
        assert!(!t.join(link).is_symlink(), "{link} went, as the link");
        assert_eq!(snapshot(&outside), whole, "{link}: outside, byte for byte");
    }
    symlink(
        fs::canonicalize(&outside).unwrap().join("victim"),
        t.join("out-abs"),
    )
    .unwrap();
    symlink("../../outside/victim", t.join("out-rel")).unwrap();
    symlink("out-abs", t.join("chain-out")).unwrap();
    // Below the start, such a link is an entry, and goes as the link.
    let ran = blit(
        &ctx,
        &["find", &remote(&ctx, "t"), "-type", "l", "-delete", "-y"],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.all());
    assert!(ran.stderr.is_empty(), "{}", ran.all());
    for link in links {
        assert!(!t.join(link).is_symlink(), "{link} went");
    }
    assert!(t.join("inside.tmp").exists());
    assert_eq!(snapshot(&outside), whole, "outside, byte for byte");
}
