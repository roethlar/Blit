//! remote-progress-not-fitted: `-p` on a terminal is one row redrawn in
//! place and fitted to the terminal's width, on every route, and nothing of
//! it is left when the run ends; where the terminal cannot redraw
//! (`TERM=dumb`) it is plain lines.
//!
//! Each run is made on a pseudo-terminal of 40, 80 and 200 columns, and
//! what it wrote is fed, as bytes, to a small terminal: no line may run
//! past the last column (a wrap), and the screen at the end may hold no
//! row. Linux only: the pseudo-terminal is opened with `openpty`, and the
//! other systems' terminals are not run here.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::TestContext;

/// What a run wrote to its terminal, and how it ended.
struct OnTerminal {
    bytes: Vec<u8>,
    success: bool,
}

/// Run `cmd` with standard output and standard error on a new
/// pseudo-terminal of `cols` columns, standard input empty.
fn on_terminal(mut cmd: Command, cols: u16, term: &str) -> OnTerminal {
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize {
        ws_row: 50,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes two descriptors it opened; `size` outlives it.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    };
    assert_eq!(opened, 0, "openpty");
    // SAFETY: both descriptors were just opened for us and are owned here.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone().expect("slave")))
        .stderr(Stdio::from(slave))
        .env("TERM", term)
        .env_remove("NO_COLOR")
        .env_remove("COLUMNS");
    let mut child = cmd.spawn().expect("spawn on the terminal");
    drop(cmd);
    let mut master = fs::File::from(master);
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 65536];
        // EIO once the last writer is gone: the run is over.
        while let Ok(read @ 1..) = master.read(&mut buffer) {
            bytes.extend_from_slice(&buffer[..read]);
        }
        bytes
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(180),
            "the run did not end"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    OnTerminal {
        bytes: reader.join().expect("read the terminal"),
        success: status.success(),
    }
}

/// A terminal of `cols` columns, enough of one to see what a person would:
/// it writes text, moves on carriage returns, line feeds and backspaces,
/// erases lines (`ESC [ K`), moves the cursor up (`ESC [ A`), and skips
/// colours and modes. It keeps each line text ran past the last column of.
struct Screen {
    cols: usize,
    lines: Vec<Vec<char>>,
    row: usize,
    col: usize,
    pending_wrap: bool,
    wrapped: Vec<String>,
}

impl Screen {
    fn new(cols: usize) -> Self {
        Self {
            cols,
            lines: vec![Vec::new()],
            row: 0,
            col: 0,
            pending_wrap: false,
            wrapped: Vec::new(),
        }
    }

    fn line_feed(&mut self) {
        self.row += 1;
        if self.row == self.lines.len() {
            self.lines.push(Vec::new());
        }
    }

    fn put(&mut self, character: char) {
        let wide = console::measure_text_width(character.encode_utf8(&mut [0; 4]));
        if wide == 0 {
            return;
        }
        if self.pending_wrap || self.col + wide > self.cols {
            self.wrapped.push(self.lines[self.row].iter().collect());
            self.col = 0;
            self.pending_wrap = false;
            self.line_feed();
        }
        let line = &mut self.lines[self.row];
        while line.len() < self.col + wide {
            line.push(' ');
        }
        line[self.col] = character;
        for filler in 1..wide {
            line[self.col + filler] = '\0';
        }
        self.col += wide;
        if self.col >= self.cols {
            self.col = self.cols - 1;
            self.pending_wrap = true;
        }
    }

    fn feed(&mut self, text: &str) {
        let mut chars = text.chars().peekable();
        while let Some(character) = chars.next() {
            match character {
                '\r' => {
                    self.col = 0;
                    self.pending_wrap = false;
                }
                '\n' => {
                    self.pending_wrap = false;
                    self.line_feed();
                }
                '\u{8}' => {
                    self.col = self.col.saturating_sub(1);
                    self.pending_wrap = false;
                }
                '\u{1b}' => match chars.next() {
                    Some('[') => {
                        let mut params = String::new();
                        let mut last = ' ';
                        for next in chars.by_ref() {
                            if ('@'..='~').contains(&next) {
                                last = next;
                                break;
                            }
                            params.push(next);
                        }
                        let n = params.trim_start_matches('?').parse::<usize>().unwrap_or(0);
                        match last {
                            'K' => {
                                let line = &mut self.lines[self.row];
                                match n {
                                    0 => line.truncate(self.col),
                                    _ => line.clear(),
                                }
                                self.pending_wrap = false;
                            }
                            'A' => {
                                self.row = self.row.saturating_sub(n.max(1));
                                self.pending_wrap = false;
                            }
                            'J' => {
                                self.lines.truncate(self.row + 1);
                                self.lines[self.row].truncate(self.col);
                            }
                            'G' => self.col = n.saturating_sub(1),
                            _ => {}
                        }
                    }
                    Some(']') => {
                        for next in chars.by_ref() {
                            if next == '\u{7}' {
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                c if c.is_control() => {}
                c => self.put(c),
            }
        }
    }

    fn text(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|line| {
                line.iter()
                    .filter(|c| **c != '\0')
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }
}

/// A tree whose names are long and wide, so the row must cut them, each
/// file of `size` bytes.
fn long_names(root: &Path, files: usize, size: usize) {
    let deep = root.join("D".repeat(120)).join("中".repeat(30));
    fs::create_dir_all(&deep).expect("mkdir");
    for n in 0..files {
        fs::write(
            deep.join(format!("{}{n:05}.txt", "文".repeat(20))),
            vec![b'x'; size],
        )
        .expect("a file");
    }
}

/// A relay to the daemon on `port` that carries at most `rate` bytes a
/// second each way; its port.
fn slow_link(port: u16, rate: usize) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let relay = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(daemon) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
                continue;
            };
            for (mut from, mut to) in [
                (
                    client.try_clone().expect("clone"),
                    daemon.try_clone().expect("clone"),
                ),
                (daemon, client),
            ] {
                std::thread::spawn(move || {
                    use std::io::Write;
                    let mut buffer = vec![0u8; 16 * 1024];
                    while let Ok(read @ 1..) = from.read(&mut buffer) {
                        if to.write_all(&buffer[..read]).is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_secs_f64(read as f64 / rate as f64));
                    }
                    let _ = to.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
    relay
}

/// The words a row says, never left on the screen when the run is over.
const ROW_WORDS: [&str; 7] = [
    "enumerating •",
    "comparing •",
    "copying •",
    "sending •",
    "up to date •",
    "Copying ",
    "[progress]",
];

fn assert_fitted_and_gone(route: &str, cols: u16, run: &OnTerminal) {
    let text = String::from_utf8_lossy(&run.bytes);
    assert!(run.success, "{route} at {cols}: the run failed:\n{text}");
    let mut screen = Screen::new(usize::from(cols));
    screen.feed(&text);
    let shown = screen.text();
    // A message longer than the terminal wraps, as any does; the row never.
    let wrapped_rows: Vec<&String> = screen
        .wrapped
        .iter()
        .filter(|line| ROW_WORDS.iter().any(|words| line.contains(words)))
        .collect();
    assert!(
        wrapped_rows.is_empty(),
        "{route} at {cols} columns: the row ran past the last column: {wrapped_rows:#?}\n{text:?}"
    );
    for line in &shown {
        for words in ROW_WORDS {
            assert!(
                !line.contains(words),
                "{route} at {cols} columns: the row was left behind: {line:?}\n{shown:#?}"
            );
        }
    }
    // Each frame of the row as drawn: within the columns, and never cut
    // just after a separator (the stray "•" at 40 columns).
    let frames: Vec<String> = text
        .split("\r\u{1b}[2K")
        .skip(1)
        .map(|frame| {
            console::strip_ansi_codes(frame.split(['\r', '\n']).next().unwrap_or("")).into_owned()
        })
        .filter(|frame| ROW_WORDS.iter().any(|words| frame.contains(words)))
        .collect();
    assert!(
        !frames.is_empty(),
        "{route} at {cols}: no row was drawn\n{text:?}"
    );
    for frame in &frames {
        assert!(
            console::measure_text_width(frame.trim_end()) < usize::from(cols),
            "{route} at {cols}: a frame wider than the terminal: {frame:?}"
        );
        assert!(
            !frame.trim_end().ends_with('•'),
            "{route} at {cols}: a frame cut after a separator: {frame:?}"
        );
    }
}

#[test]
fn a_local_run_draws_one_fitted_row_and_leaves_nothing_behind() {
    let work = tempfile::tempdir().expect("tempdir");
    let src = work.path().join("src");
    long_names(&src, 3000, 2048);
    for cols in [40u16, 80, 200] {
        let dst = work.path().join(format!("dst{cols}"));
        let mut cmd = Command::new(common::cli_bin());
        cmd.arg("--config-dir")
            .arg(work.path().join("config"))
            .args(["copy", "-p"])
            .arg(format!("{}/", src.display()))
            .arg(format!("{}/", dst.display()));
        let run = on_terminal(cmd, cols, "xterm-256color");
        assert_fitted_and_gone("local", cols, &run);
    }
}

#[test]
fn a_push_and_a_pull_draw_the_same_fitted_row_and_leave_nothing_behind() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    // Through a link of 4 MB/s, so each run lasts past a second or two: a
    // display that wrote a line a second (as the remote routes did) writes
    // some. In-stream bytes (`--force-grpc`) take the one connection the
    // relay carries.
    long_names(&src, 2000, 2048);
    let port = slow_link(ctx.daemon_port, 4 << 20);
    for cols in [40u16, 80, 200] {
        let started = Instant::now();
        let mut cmd = ctx.cli();
        cmd.args(["copy", "-p", "--force-grpc"])
            .arg(format!("{}/", src.display()))
            .arg(format!("127.0.0.1:{port}:/test/push{cols}/"));
        let run = on_terminal(cmd, cols, "xterm-256color");
        assert_fitted_and_gone("push", cols, &run);
        eprintln!("push at {cols}: {:?}", started.elapsed());
        let started = Instant::now();

        let mut cmd = ctx.cli();
        cmd.args(["copy", "-p", "--force-grpc"])
            .arg(format!("127.0.0.1:{port}:/test/push{cols}/"))
            .arg(format!(
                "{}/",
                ctx.workspace.join(format!("pull{cols}")).display()
            ));
        let run = on_terminal(cmd, cols, "xterm-256color");
        assert_fitted_and_gone("pull", cols, &run);
        eprintln!("pull at {cols}: {:?}", started.elapsed());
    }
}

/// `TERM=dumb`: a terminal that cannot redraw gets plain lines — no
/// carriage return without its line, no escape — on every route.
#[test]
fn a_dumb_terminal_gets_plain_lines() {
    let ctx = TestContext::new();
    let src = ctx.workspace.join("src");
    long_names(&src, 500, 2048);
    let mut local = ctx.cli();
    local
        .args(["copy", "-p"])
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", ctx.workspace.join("dumb").display()));
    let mut push = ctx.cli();
    push.args(["copy", "-p"])
        .arg(format!("{}/", src.display()))
        .arg(format!("127.0.0.1:{}:/test/dumb/", ctx.daemon_port));
    for (route, cmd) in [("local", local), ("push", push)] {
        let run = on_terminal(cmd, 80, "dumb");
        let text = String::from_utf8_lossy(&run.bytes);
        assert!(run.success, "{route}: {text}");
        assert!(!text.contains('\u{1b}'), "{route}: an escape\n{text:?}");
        assert!(
            !text.replace("\r\n", "\n").contains('\r'),
            "{route}: a line redrawn\n{text:?}"
        );
        // remote-progress-counts-sent: a push says what it sent.
        let says = if route == "push" {
            "sending • "
        } else {
            "copying • "
        };
        assert!(
            text.contains(says),
            "{route}: the plain lines say the copy\n{text:?}"
        );
    }
}
