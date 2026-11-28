//! The end-of-operation per-file failure report, shared by every
//! transfer route (pfc-5, D-2026-07-30-1).
//!
//! One renderer, one exit status, one JSON shape. All four topologies
//! reach the same destination-attested report — `LocalMirrorSummary` for
//! the local carrier, `TransferSummary` for push/pull,
//! `DelegatedPullSummary` for the delegated re-encode — so an operator
//! reading the block cannot tell which route produced it.
//!
//! The surface-neutral half — the failed-file naming rule, the wire
//! read-back, and the source-deletion gate — lives in
//! `blit_core::transfers::failures` so any front end that deletes
//! move sources shares it; only rendering and the process exit
//! status are this crate's.

use std::process::ExitCode;

use blit_core::remote::transfer::FileFailure;
use serde_json::{json, Value};

use blit_core::transfers::failures::failed_name;
pub(crate) use blit_core::transfers::failures::{failures_of, refuse_source_delete_on_failures};

use crate::style::{Palette, Role};

/// Exit status for an operation that COMPLETED while some files did not
/// land. `0` still means every file landed, and a session that aborted
/// keeps whatever non-zero status its error already produced. In `--json`
/// mode a machine consumer gets both signals: this status and the
/// summary's `files_failed` field.
pub(crate) const EXIT_PARTIAL_FAILURE: u8 = 2;

/// Process exit status for a completed operation, from the
/// destination-attested count of files that did not land.
#[cfg(test)]
pub(crate) fn exit_for_failures(files_failed: u64) -> ExitCode {
    exit_for_outcome(files_failed, 0)
}

/// TREE_FIDELITY D9 (slice 4): the exit status of a completed `copy` or
/// `mirror` — [`EXIT_PARTIAL_FAILURE`] when a file did not land, and when the
/// source held anything that was `not_carried`, on every route; `0` only when
/// everything was carried and landed.
pub(crate) fn exit_for_outcome(files_failed: u64, not_carried: u64) -> ExitCode {
    if files_failed == 0 && not_carried == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_PARTIAL_FAILURE)
    }
}

/// The end-of-operation failure block (otp-7 D4 rider pattern,
/// D-2026-07-09-1): the count, one line per named file, the elision note
/// when the carried list is shorter than the count, and the
/// re-run-to-converge hint. `None` when nothing failed.
///
/// Returns the text rather than printing it so the format is pinned
/// without a terminal. Callers print it after the summary, which already
/// runs after the live row finished.
///
/// Entries render exactly as carried: an over-long path or reason was
/// already bounded and marked by the wire bound (cr-pfc4-2), so marking
/// it again here would double the annotation.
/// Production always goes through [`failure_block_of`] — with a disabled
/// palette when colour is unwanted — so this plain form exists only as the
/// reference the clp-3 guards and the format pins compare against.
#[cfg(test)]
pub(crate) fn failure_block(files_failed: u64, failures: &[FileFailure]) -> Option<String> {
    failure_block_styled(files_failed, failures, 0, Palette::disabled())
}

/// TREE_FIDELITY slice 4 (`tf-4d`): how many entries did not land, and how
/// many of them are directories — from the exact failed-path set and its
/// marks, never from a failure's words. `directories` is `None` where that
/// set cannot say it of every one (cut short, or a failure it does not
/// name): the block then says entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Failed {
    pub total: u64,
    pub directories: Option<u64>,
    /// TREE_FIDELITY D9 (slice 5): and how many are links — `None` where
    /// the set cannot say it of every one, as `directories`.
    pub links: Option<u64>,
}

impl Failed {
    /// `total` failures, none of them a directory or a link.
    #[cfg(test)]
    pub(crate) fn files(total: u64) -> Self {
        Self {
            total,
            directories: Some(0),
            links: Some(0),
        }
    }

    /// `total` failures, as a summary's exact failed-path set gives them:
    /// `paths` of them named, `kinds` saying what each is the entry of
    /// (`TransferSummary.failed_paths_kind`: none, or one for each),
    /// `truncated` where the set was cut.
    pub(crate) fn of(total: u64, paths: usize, kinds: &[i32], truncated: bool) -> Self {
        use blit_core::generated::ManifestEntryKind;
        let whole = !truncated && paths as u64 == total;
        let count = |kind: ManifestEntryKind| {
            whole.then(|| kinds.iter().filter(|mark| **mark == kind as i32).count() as u64)
        };
        Self {
            total,
            directories: count(ManifestEntryKind::Directory),
            links: count(ManifestEntryKind::Link),
        }
    }

    /// The block's first line: what did not land, by what each entry is.
    fn header(self, dry_run: bool) -> String {
        let directories = |count: u64| {
            if count == 1 {
                "1 directory".to_string()
            } else {
                format!("{count} directories")
            }
        };
        let links = |count: u64| {
            if count == 1 {
                "1 link".to_string()
            } else {
                format!("{count} links")
            }
        };
        let what = match (self.directories, self.links) {
            (Some(dirs), Some(made)) => {
                let files = self.total.saturating_sub(dirs).saturating_sub(made);
                let mut parts = Vec::new();
                if files > 0 || (dirs == 0 && made == 0) {
                    parts.push(format!("{files} file(s)"));
                }
                if dirs > 0 {
                    parts.push(directories(dirs));
                }
                if made > 0 {
                    parts.push(links(made));
                }
                match parts.split_last() {
                    Some((last, rest)) if !rest.is_empty() => {
                        format!("{} and {last}", rest.join(", "))
                    }
                    Some((last, _)) => last.clone(),
                    None => format!("{} entries", self.total),
                }
            }
            _ => format!("{} entries", self.total),
        };
        if dry_run {
            format!("{what} would not be copied:")
        } else {
            format!("{what} did not land at the destination:")
        }
    }
}

/// clp-3: the same block, coloured — as a run that writes says it
/// ([`failure_block_of`]). A [`Palette::disabled`] palette returns the input
/// unchanged at every call, so `failure_block` above is the plain form by
/// construction rather than by a parallel implementation that could drift
/// from it.
///
/// Only the header, the per-file reason and the hint are painted. The failed
/// PATH stays default-foreground: it is the thing the operator copies out of
/// the terminal, and colouring it makes it harder to read against an
/// arbitrary background, not easier.
///
/// `unretried` (cr-ssc6-1) counts the failures no retry pass was given; the
/// block says so in a line of its own, made here from the count
/// (cr-ecm34-7) — never a failure entry, whose name a real file can have.
#[cfg(test)]
pub(crate) fn failure_block_styled(
    files_failed: u64,
    failures: &[FileFailure],
    unretried: u64,
    palette: Palette,
) -> Option<String> {
    failure_block_of(
        false,
        Failed::files(files_failed),
        failures,
        unretried,
        Clashes::default(),
        palette,
        None,
    )
}

/// TRANSFER_RULINGS T2: how many of a block's failures are clashes, by the
/// structured clash list a summary carries — the ones it lists, and whether
/// it was cut short (`clashes_truncated`) — never by a failure's words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Clashes {
    pub listed: usize,
    pub cut: bool,
}

impl Clashes {
    pub(crate) fn of(listed: usize, cut: bool) -> Self {
        Self { listed, cut }
    }

    fn any(self) -> bool {
        self.listed > 0 || self.cut
    }
}

/// What settles a clash: running again never does.
pub(crate) const A_CLASH_IS_SETTLED_BY: &str = "A name that is the same file as another at the \
     destination is not copied however often the command runs: rename one of the two at the \
     source.";

/// TRANSFER_RULINGS T2 (a dry run): the block as a run says it, or — a dry
/// run, which writes nothing — as what a run would do: the files it would
/// not copy, the clashes it can see among them, and everything else that
/// it would copy. And where the block holds a clash (`clashes`), what
/// settles it — not running again, which settles the other failures only.
///
/// failure-block-names-no-log-command: `log` is the command that lists every
/// file the run failed — this machine's log of the run, or the destination
/// daemon's ([`super::failed_files_log`]) — which the block names when it
/// names fewer than failed.
fn failure_block_of(
    dry_run: bool,
    failed: Failed,
    failures: &[FileFailure],
    unretried: u64,
    clashes: Clashes,
    palette: Palette,
    log: Option<&str>,
) -> Option<String> {
    let files_failed = failed.total;
    if files_failed == 0 {
        return None;
    }
    // tf-4d: by what each entry is — a directory is not said as a file.
    let header = failed.header(dry_run);
    let mut block = palette.paint(Role::Failure, &header);
    for failure in failures {
        // slice 5: and a link said as a link, from its kind.
        let directory = match failure.entry_kind {
            blit_core::generated::ManifestEntryKind::Directory => " (directory)",
            blit_core::generated::ManifestEntryKind::Link => " (link)",
            blit_core::generated::ManifestEntryKind::File => "",
        };
        block.push_str(&format!(
            "\n  {}{directory}: {}",
            failed_name(&failure.relative_path, failure.raw_relative_path.as_deref()),
            palette.paint(Role::Failure, &blit_core::shown::text(&failure.reason))
        ));
    }
    if unretried > 0 {
        block.push_str(&format!(
            "\n  {}",
            palette.paint(Role::Failure, &not_retried(unretried))
        ));
    }
    // The carried list is bounded (entry count and encoded bytes); the
    // count is exact. A shorter list therefore means "elided here", never
    // "forgotten" — and the destination logged every one of them.
    let elided = files_failed
        .saturating_sub(failures.len() as u64)
        .saturating_sub(unretried);
    if elided > 0 {
        let more = match log {
            Some(command) => format!("\n  … and {elided} more — `{command}` lists them all"),
            None => format!("\n  … and {elided} more — see the destination's log of the run"),
        };
        block.push_str(&palette.paint(Role::Muted, &more));
    }
    // TRANSFER_RULINGS T2: running again converges every failure but a
    // clash. Failures past the clash list's cut may be either: those are
    // taken as others, which running again may settle.
    let others = clashes.cut || files_failed > clashes.listed as u64;
    let ending = match (dry_run, clashes.any(), others) {
        (true, false, _) => "\nEverything else in the manifest would be copied.".to_string(),
        (true, true, _) => {
            format!("\nEverything else in the manifest would be copied. {A_CLASH_IS_SETTLED_BY}")
        }
        (false, false, _) => {
            "\nEverything else in the manifest landed; re-run the same command to converge."
                .to_string()
        }
        (false, true, false) => {
            format!("\nEverything else in the manifest landed. {A_CLASH_IS_SETTLED_BY}")
        }
        (false, true, true) => format!(
            "\nEverything else in the manifest landed; re-run the same command to converge \
             the rest. {A_CLASH_IS_SETTLED_BY}"
        ),
    };
    block.push_str(&palette.paint(Role::Muted, &ending));
    Some(block)
}

/// The line for failures no retry pass was given (cr-ssc6-1).
fn not_retried(unretried: u64) -> String {
    format!("{unretried} file(s) were not retried: the retry set could not name them all")
}

/// Print the block after a human-readable summary. No-op on a clean run.
///
/// clp-3: the block goes to STDOUT, so the palette is resolved against
/// stdout's own terminal state — not the live row's, which owns stderr.
pub(crate) fn print_failure_block(
    failed: Failed,
    failures: &[FileFailure],
    unretried: u64,
    clashes: Clashes,
    log: Option<&str>,
) {
    print_failure_block_of(false, failed, failures, unretried, clashes, log);
}

/// [`print_failure_block`] for a run that writes, or for a dry run
/// (`dry_run`), which says what a run would do.
pub(crate) fn print_failure_block_of(
    dry_run: bool,
    failed: Failed,
    failures: &[FileFailure],
    unretried: u64,
    clashes: Clashes,
    log: Option<&str>,
) {
    let palette = Palette::for_stdout();
    if let Some(block) =
        failure_block_of(dry_run, failed, failures, unretried, clashes, palette, log)
    {
        outln!("{block}");
    }
}

/// TRANSFER_RULINGS T2 (a dry run): what a dry run says, once, of names it
/// would make where nothing stands that differ only in case — that at a
/// destination that folds case they are one file, which only a run finds.
pub(crate) fn unseen_clash_note(clash: &blit_core::transfer_session::UnseenClash) -> String {
    let more = match clash.more {
        0 => String::new(),
        n => format!(" (and {n} more name(s) differ only in case from another)"),
    };
    format!(
        "note: {} and {} differ only in case{more}; where the destination ignores case they \
         are one file, which a dry run cannot see: only a run finds it, copies one, and reports \
         the other as not copied",
        failed_name(&clash.first.text, clash.first.raw.as_deref()),
        failed_name(&clash.second.text, clash.second.raw.as_deref())
    )
}

/// The `failures` array every route's summary JSON carries, so one shape
/// serves every topology. Paired with the exit status, never instead of
/// it.
pub(crate) fn failures_json(failures: &[FileFailure]) -> Value {
    Value::Array(
        failures
            .iter()
            .map(|failure| {
                // cr-ecm37-5: a path the report could not link to its exact
                // name is shortened, and says so. manifest-key-display-text:
                // and a name that is not text carries its bytes, as a clash's
                // names do — two such names can show as one text.
                let mut entry = json!({
                    "relative_path": failure.relative_path,
                    "reason": failure.reason,
                    "path_shortened": failure.path_shortened,
                });
                if let Some(raw) = &failure.raw_relative_path {
                    entry["bytes"] = json!(raw);
                }
                // TREE_FIDELITY D7 (slice 3): a directory's failure says it
                // is one, from the kind it carries.
                if failure.entry_kind == blit_core::generated::ManifestEntryKind::Directory {
                    entry["directory"] = json!(true);
                }
                // TREE_FIDELITY D5, D9 (slice 5): and a link's says it is one,
                // and, where the reason is the link's own, what kind it is.
                if failure.entry_kind == blit_core::generated::ManifestEntryKind::Link {
                    entry["link"] = json!(true);
                    if let Some(word) = blit_core::link::failure_word(failure.link_failure) {
                        entry["link_failure"] = json!(word);
                    }
                }
                entry
            })
            .collect(),
    )
}

/// TRANSFER_RULINGS T2: the `clashes` array every route's summary JSON
/// carries — every name not copied because its destination file is one the
/// run vouched for under another name, both names exact (their bytes as an
/// array where a name is not text), past the 64 `failures` sample.
pub(crate) fn clashes_json(clashes: &[blit_core::claims::SameFile], truncated: bool) -> Value {
    let name = |name: &blit_core::claims::EntryName| match &name.raw {
        Some(raw) => json!({ "path": name.text, "bytes": raw }),
        None => json!({ "path": name.text }),
    };
    json!({
        "entries": clashes
            .iter()
            .map(|clash| json!({
                "relative_path": name(&clash.name),
                "same_file_as": name(&clash.other),
            }))
            .collect::<Vec<_>>(),
        "truncated": truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(relative_path: &str, reason: &str) -> FileFailure {
        FileFailure {
            relative_path: relative_path.to_string(),
            reason: reason.to_string(),
            raw_relative_path: None,
            left_in_place: false,
            path_shortened: false,
            left_unknown: false,
            unread: false,
            same_file_as: None,
            entry_kind: Default::default(),
            link_failure: blit_core::generated::LinkFailure::None,
        }
    }

    /// clp-3: colour is purely additive here too — strip the SGR sequences
    /// and the coloured block must equal the plain one byte for byte. This
    /// is what lets `failure_block` above stay the plain form and keeps
    /// every pre-clp-3 assertion in this file honest.
    /// cr-ecm34-7: the failures no retry pass was given are a count, said in
    /// a line of their own, and not elided again; a real file named as the
    /// old synthesized entry was is a file like any other.
    #[test]
    fn the_unretried_count_is_its_own_line() {
        let block = failure_block_styled(
            4,
            &[failure("(not retried)", "boom")],
            2,
            Palette::disabled(),
        )
        .expect("block");
        assert!(block.contains("\n  (not retried): boom"), "{block}");
        assert!(
            block.contains("\n  2 file(s) were not retried: the retry set could not name them all"),
            "{block}"
        );
        assert!(block.contains("… and 1 more"), "{block}");
    }

    /// TRANSFER_RULINGS T2 (a dry run): a dry run writes nothing, and its
    /// block says what a run would do — the files it would not copy, the
    /// clash among them in a run's own words, and that the rest would be
    /// copied — never that anything landed. The note on names that differ
    /// only in case names both and says only a run finds such a clash.
    #[test]
    fn a_dry_run_says_what_a_run_would_do() {
        let clash = FileFailure {
            relative_path: "y.txt".into(),
            reason: "not copied: y.txt is the same file as x.txt at the destination".into(),
            ..FileFailure::default()
        };
        let block = failure_block_of(
            true,
            Failed::files(1),
            &[clash],
            0,
            Clashes::of(1, false),
            Palette::disabled(),
            None,
        )
        .expect("block");
        assert!(
            block.starts_with("1 file(s) would not be copied:"),
            "{block}"
        );
        assert!(block.contains("y.txt is the same file as x.txt"), "{block}");
        assert!(
            block.ends_with(&format!(
                "Everything else in the manifest would be copied. {A_CLASH_IS_SETTLED_BY}"
            )),
            "{block}"
        );
        assert!(!block.contains("land"), "{block}");
        let note = unseen_clash_note(&blit_core::transfer_session::UnseenClash {
            first: blit_core::claims::EntryName::of("Report.txt", None),
            second: blit_core::claims::EntryName::of("report.txt", None),
            more: 0,
        });
        assert!(
            note.contains("Report.txt and report.txt differ only in case")
                && note.contains("only a run finds it"),
            "{note}"
        );
        let more = unseen_clash_note(&blit_core::transfer_session::UnseenClash {
            first: blit_core::claims::EntryName::of("A", None),
            second: blit_core::claims::EntryName::of("a", None),
            more: 2,
        });
        assert!(more.contains("and 2 more"), "{more}");
    }

    /// TRANSFER_RULINGS T2: running again never settles a clash, so a block
    /// that holds one — by the clash list, never by a reason's words — says
    /// what does; one with other failures too says running again settles
    /// the rest; one with no clash keeps its ending, whatever its reasons say.
    #[test]
    fn a_clash_is_not_said_to_be_settled_by_running_again() {
        let block = |failed: u64, clashes: Clashes| {
            failure_block_of(
                false,
                Failed::files(failed),
                &[failure(
                    "y.txt",
                    "not copied: y.txt is the same file as x.txt at the destination",
                )],
                0,
                clashes,
                Palette::disabled(),
                None,
            )
            .expect("block")
        };
        let only = block(1, Clashes::of(1, false));
        assert!(
            only.ends_with(&format!(
                "\nEverything else in the manifest landed. {A_CLASH_IS_SETTLED_BY}"
            )),
            "{only}"
        );
        assert!(!only.contains("re-run"), "{only}");
        let both = block(3, Clashes::of(1, false));
        assert!(
            both.ends_with(&format!(
                "\nEverything else in the manifest landed; re-run the same command to converge \
                 the rest. {A_CLASH_IS_SETTLED_BY}"
            )),
            "{both}"
        );
        let cut = block(1, Clashes::of(0, true));
        assert!(cut.contains("converge the rest") && cut.contains(A_CLASH_IS_SETTLED_BY));
        let none = block(1, Clashes::default());
        assert!(
            none.ends_with(
                "\nEverything else in the manifest landed; re-run the same command to converge."
            ),
            "by the list, not the words: {none}"
        );
        assert!(A_CLASH_IS_SETTLED_BY.contains("rename one of the two at the source"));
    }

    #[test]
    fn colour_never_changes_the_block_text() {
        use crate::style::ColorDepth;

        let strip = |text: &str| -> String {
            let mut out = String::new();
            let mut chars = text.chars();
            while let Some(ch) = chars.next() {
                if ch != '\u{1b}' {
                    out.push(ch);
                    continue;
                }
                for next in chars.by_ref() {
                    if next == 'm' {
                        break;
                    }
                }
            }
            out
        };

        let cases: [(u64, Vec<FileFailure>); 3] = [
            (1, vec![failure("a.bin", "Access is denied. (os error 5)")]),
            (
                2,
                vec![
                    failure("sub/one.bin", "Is a directory (os error 21)"),
                    failure("two.bin", "Access is denied. (os error 5)"),
                ],
            ),
            // Elided case, so the muted "and N more" line is covered too.
            (70, vec![failure("one.bin", "boom")]),
        ];
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            let palette = Palette::with_depth(depth);
            for (count, failures) in &cases {
                let plain = failure_block(*count, failures).expect("a block");
                let styled = failure_block_styled(*count, failures, 0, palette).expect("a block");
                assert_ne!(plain, styled, "{depth:?}: nothing was coloured at all");
                assert_eq!(
                    strip(&styled),
                    plain,
                    "{depth:?}: colour changed the block's text"
                );
            }
        }
    }

    /// The header and the reason are RED, and the failed path is not.
    #[test]
    fn the_header_and_reason_are_red_and_the_path_is_not() {
        use crate::style::ColorDepth;

        let block = failure_block_styled(
            1,
            &[failure(
                "keep/this/path.bin",
                "Access is denied. (os error 5)",
            )],
            0,
            Palette::with_depth(ColorDepth::TrueColor),
        )
        .expect("a block");

        assert!(
            block.starts_with("\u{1b}[38;2;255;85;85m1 file(s) did not land at the destination:"),
            "the header must be Dracula red: {block:?}"
        );
        assert!(
            block.contains("\u{1b}[38;2;255;85;85mAccess is denied. (os error 5)\u{1b}[0m"),
            "the reason must be Dracula red: {block:?}"
        );
        // The path an operator copies out of the terminal stays plain.
        assert!(
            block.contains("\n  keep/this/path.bin: "),
            "the failed path must be unstyled: {block:?}"
        );
    }

    /// A clean run has no block and exits 0 — the whole feature is
    /// invisible when every file landed.
    #[test]
    fn a_clean_run_renders_no_block_and_exits_zero() {
        assert!(failure_block(0, &[]).is_none());
        assert_eq!(
            format!("{:?}", exit_for_failures(0)),
            format!("{:?}", ExitCode::SUCCESS)
        );
    }

    /// The block's contract: the count, one `path: reason` line per named
    /// file, and the re-run hint.
    #[test]
    fn the_block_names_every_carried_file_with_its_reason() {
        let block = failure_block(
            2,
            &[
                failure("sub/blocked.bin", "Is a directory (os error 21)"),
                failure("other.bin", "Access is denied. (os error 5)"),
            ],
        )
        .expect("failures render a block");
        assert!(
            block.starts_with("2 file(s) did not land at the destination:"),
            "{block}"
        );
        assert!(
            block.contains("\n  sub/blocked.bin: Is a directory (os error 21)"),
            "{block}"
        );
        assert!(
            block.contains("\n  other.bin: Access is denied. (os error 5)"),
            "{block}"
        );
        assert!(
            block.contains("re-run the same command to converge"),
            "{block}"
        );
        assert!(
            !block.contains("more — "),
            "an uncapped list has nothing to elide: {block}"
        );
    }

    /// Past the carried cap the count stays exact and the block says so,
    /// naming the command that lists every entry
    /// (failure-block-names-no-log-command).
    #[test]
    fn a_capped_list_reports_the_elided_remainder() {
        let named = [failure("named.bin", "boom")];
        let block = failure_block_of(
            false,
            Failed::files(70),
            &named,
            0,
            Clashes::default(),
            Palette::disabled(),
            Some("blit jobs log 0123"),
        )
        .expect("block");
        assert!(
            block.contains("\n  … and 69 more — `blit jobs log 0123` lists them all\n"),
            "{block}"
        );
        let block = failure_block(70, &named).expect("block");
        assert!(
            block.contains("  … and 69 more — see the destination's log of the run"),
            "{block}"
        );
    }

    /// TREE_FIDELITY slice 4 (`tf-4d`): entries are said as what they are —
    /// the header counts files and directories apart where the exact failed
    /// set says which is which, and says entries where it cannot; each
    /// directory's line says it is one, from the failure's kind; a dry run
    /// alike.
    #[test]
    fn entries_are_said_as_what_they_are() {
        const FILE: i32 = blit_core::generated::ManifestEntryKind::File as i32;
        const DIR: i32 = blit_core::generated::ManifestEntryKind::Directory as i32;
        const LINK: i32 = blit_core::generated::ManifestEntryKind::Link as i32;
        let directory = FileFailure {
            entry_kind: blit_core::generated::ManifestEntryKind::Directory,
            ..failure("photos", "a file stands in its place")
        };
        let block = |failed: Failed, dry_run: bool| {
            failure_block_of(
                dry_run,
                failed,
                &[directory.clone(), failure("a.txt", "denied")],
                0,
                Clashes::default(),
                Palette::disabled(),
                None,
            )
            .expect("block")
        };
        let both = block(Failed::of(2, 2, &[DIR, FILE], false), false);
        assert!(
            both.starts_with("1 file(s) and 1 directory did not land at the destination:"),
            "{both}"
        );
        assert!(
            both.contains("\n  photos (directory): a file stands in its place"),
            "{both}"
        );
        assert!(both.contains("\n  a.txt: denied"), "{both}");
        let dirs = block(Failed::of(2, 2, &[DIR, DIR], false), false);
        assert!(
            dirs.starts_with("2 directories did not land at the destination:"),
            "{dirs}"
        );
        let files = block(Failed::of(2, 2, &[], false), false);
        assert!(
            files.starts_with("2 file(s) did not land at the destination:"),
            "{files}"
        );
        let cut = block(Failed::of(70, 40, &[DIR], true), false);
        assert!(
            cut.starts_with("70 entries did not land at the destination:"),
            "{cut}"
        );
        let unnamed = block(Failed::of(3, 2, &[DIR, FILE], false), false);
        assert!(unnamed.starts_with("3 entries did not land"), "{unnamed}");
        let dry = block(Failed::of(2, 2, &[DIR, FILE], false), true);
        assert!(
            dry.starts_with("1 file(s) and 1 directory would not be copied:"),
            "{dry}"
        );
        // TREE_FIDELITY D9 (slice 5): a link is said as a link, by its kind.
        let link = FileFailure {
            entry_kind: blit_core::generated::ManifestEntryKind::Link,
            ..failure("latest", "the link is not made")
        };
        let kinds = failure_block_of(
            false,
            Failed::of(3, 3, &[DIR, FILE, LINK], false),
            &[directory.clone(), failure("a.txt", "denied"), link.clone()],
            0,
            Clashes::default(),
            Palette::disabled(),
            None,
        )
        .expect("block");
        assert!(
            kinds.starts_with("1 file(s), 1 directory and 1 link did not land at the destination:"),
            "{kinds}"
        );
        assert!(
            kinds.contains("\n  latest (link): the link is not made"),
            "{kinds}"
        );
        let links = block(Failed::of(2, 2, &[LINK, LINK], false), false);
        assert!(
            links.starts_with("2 links did not land at the destination:"),
            "{links}"
        );
    }

    /// The single-file destination convention: an empty relative path is
    /// the transfer root, not an unnamed file.
    #[test]
    fn the_transfer_root_file_is_named_not_blank() {
        let block = failure_block(1, &[failure("", "boom")]).expect("block");
        assert!(block.contains("<the transfer root file>: boom"), "{block}");
    }

    /// A control byte in a path must not break the one-entry-per-line
    /// shape (a newline-bearing filename is valid on unix), nor reach the
    /// terminal (names-raw-on-terminal): the name and the reason are shown
    /// as every message shows them, and a name that is not text by its
    /// bytes.
    #[test]
    fn control_bytes_never_add_lines_to_the_block() {
        let mut not_text = failure("bad\u{fffd}.bin", "denied");
        not_text.raw_relative_path = Some(b"bad\xff.bin".to_vec());
        let block = failure_block(2, &[failure("two\nlines.bin", "b\u{1b}[2Joom"), not_text])
            .expect("block");
        assert_eq!(
            block.lines().count(),
            4,
            "header + two entries + hint: {block}"
        );
        assert!(block.contains(r"two\nlines.bin: b\u{1b}[2Joom"), "{block}");
        assert!(block.contains(r"bad\xff.bin: denied"), "{block}");
        assert!(
            !block.chars().any(|c| c.is_control() && c != '\n'),
            "{block:?}"
        );
    }

    /// A completed run with failures exits with the named partial-failure
    /// code, not success.
    #[test]
    fn a_contained_failure_exits_with_the_partial_failure_code() {
        assert_eq!(EXIT_PARTIAL_FAILURE, 2);
        assert_eq!(
            format!("{:?}", exit_for_failures(1)),
            format!("{:?}", ExitCode::from(EXIT_PARTIAL_FAILURE))
        );
    }

    /// cr-ecm37-5: a path the report could not link to its exact name is
    /// shortened, and the JSON says so.
    #[test]
    fn the_json_says_when_a_path_is_shortened() {
        let shortened = FileFailure {
            path_shortened: true,
            ..failure("[truncated]…name.bin", "missing")
        };
        let value = failures_json(&[shortened, failure("whole.bin", "missing")]);
        assert_eq!(value[0]["path_shortened"], true);
        assert_eq!(value[1]["path_shortened"], false);
    }

    /// The JSON shape every route carries: one object per named failure,
    /// same field names as the wire message.
    #[test]
    fn the_json_array_carries_path_and_reason_per_entry() {
        let value = failures_json(&[failure("blocked.bin", "Is a directory")]);
        assert_eq!(value[0]["relative_path"], "blocked.bin");
        assert_eq!(value[0]["reason"], "Is a directory");
        assert_eq!(failures_json(&[]), json!([]));
    }
}
