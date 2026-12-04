//! The question a command asks before it deletes.
//!
//! One rule for every verb that asks — `mirror`, `move`, `rm` and `find
//! -delete` (D-2026-11-20-3, D-2026-11-20-4;
//! `docs/plan/UTILITY_VERBS_LOCAL_PARITY.md` AC-10): "yes" goes ahead;
//! anything else typed is "no", which stops the command with nothing done,
//! `Aborted.` and exit status 0; and when NO answer can be read — standard
//! input is closed, as under a scheduler or in a script that forgot the
//! option — the command stops with nothing done and exit status 1, naming
//! the option that skips the question. That last case used to read as
//! "no": the command printed "Aborted." and exited 0, and an unattended job
//! that deleted nothing looked like one that had run.
//!
//! question-on-stdout: the question, the note said with it and `Aborted.`
//! are written where messages go — standard error — and never on standard
//! output, which carries the command's answer alone. On standard output
//! the question was the first thing in a `--json` document, which could
//! then not be read, and it went with the answer into a file or a pipe.

use eyre::Result;
use std::fmt;
use std::io;

/// question-eof-words: the question got no answer — its input ended: Ctrl-D
/// at a terminal, or a standard input that is closed (a scheduler, a script
/// without the option). Nothing was done. Known by its type, it is said in
/// these words alone, with no source location: the person who pressed the
/// key has no use for one. The status is 1.
#[derive(Debug)]
pub(crate) struct NoAnswer {
    /// The option that skips the question.
    how_to_skip: String,
    /// What had been done when the question was asked: nothing, or
    /// (LIST_JOBS rule 10) the job saved and not run.
    done: &'static str,
}

impl fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: the question got no answer (its input ended); pass {} to go \
             ahead without being asked",
            self.done, self.how_to_skip
        )
    }
}

impl std::error::Error for NoAnswer {}

/// The question's own words for a chain that ended at it, if `error` is one.
pub(crate) fn no_answer(error: &eyre::Report) -> Option<&NoAnswer> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<NoAnswer>())
}

/// Ask `message` and read the answer. `Ok(true)` to go ahead, `Ok(false)`
/// when the answer is no — `Aborted.` said; an error when there is nobody
/// to answer. Always `Ok(true)` when `skip` (the operator passed the
/// option that waives the question). `note` is said on its own line just
/// before the question; `how_to_skip` names that option for the error.
/// Everything here is said on standard error.
pub(crate) fn confirm(
    note: Option<&str>,
    message: &str,
    skip: bool,
    how_to_skip: &str,
) -> Result<bool> {
    if skip {
        return Ok(true);
    }
    // names-raw-on-terminal: the question names what it deletes, and a
    // name holding a control byte must not change what the person reads.
    if let Some(note) = note {
        eprintln!("{}", blit_core::shown::text(note));
    }
    // Standard error is not buffered: the question is there before the
    // answer is waited for.
    eprint!("{} [y/N]: ", blit_core::shown::text(message));
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        // The question is left without its line end; give it one.
        eprintln!();
        return Err(eyre::Report::new(NoAnswer {
            how_to_skip: how_to_skip.to_string(),
            done: "nothing was done",
        }));
    }
    let decision = input.trim().to_ascii_lowercase();
    let go_ahead = decision == "y" || decision == "yes";
    if !go_ahead {
        eprintln!("Aborted.");
    }
    Ok(go_ahead)
}

/// LIST_JOBS rule 10: the question a command with a list and `--now` asks
/// when lines of its list were skipped — `23 lines did not match. Show list
/// (l), Abort (A), or Continue (y)` — by the rule of [`confirm`]: `l` shows
/// the skipped lines (`show`) and asks again; `y` (or `yes`) runs what
/// resolved, `Ok(true)`; anything else is no, `Ok(false)` — the job stays
/// saved and is not run; and with nobody to answer, an error that names
/// `-y` and says the job was saved and not run. Always `Ok(true)` when
/// `skip` (`-y`). Said on standard error.
pub(crate) fn ask_skipped(skipped: u64, mut show: impl FnMut(), skip: bool) -> Result<bool> {
    if skip {
        return Ok(true);
    }
    let lines = if skipped == 1 { "line" } else { "lines" };
    loop {
        eprint!("{skipped} {lines} did not match. Show list (l), Abort (A), or Continue (y): ");
        let mut input = String::new();
        if io::stdin().read_line(&mut input)? == 0 {
            eprintln!();
            return Err(eyre::Report::new(NoAnswer {
                how_to_skip: "-y".to_string(),
                done: "the job was saved and not run",
            }));
        }
        match input.trim().to_ascii_lowercase().as_str() {
            "l" => show(),
            "y" | "yes" => return Ok(true),
            _ => return Ok(false),
        }
    }
}
