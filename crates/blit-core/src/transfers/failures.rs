//! The per-file failure report's surface-neutral half: how a failed
//! file is named, how a peer's carried report is read back, and the
//! source-deletion gate every move route shares (pfc-5,
//! D-2026-07-30-1).
//!
//! This lives in the shared library, not in a single front end, so
//! every surface that deletes a move's source (today `blit-cli`'s
//! four `run_move` routes) shares one gate, one
//! refusal wording, no second copy to keep in step. Rendering (the
//! operator block, the JSON shape, the process exit status) stays in
//! the consuming crate, per this crate's no-presentation charter.

use crate::remote::transfer::FileFailure;
use eyre::Result;

/// How one failed file is named. `""` is the single-file destination
/// convention (the destination root IS the file), named as such rather
/// than left blank — the same rule `SessionFault`'s end-of-operation
/// summary applies. Shared so the refusal and the operator block never
/// disagree about what a file is called.
pub fn shown_path(relative_path: &str) -> &str {
    if relative_path.is_empty() {
        "<the transfer root file>"
    } else {
        relative_path
    }
}

/// names-raw-on-terminal: how one failed file is named to a person — the
/// root by [`shown_path`]'s convention, every other name as every message
/// for people shows it ([`crate::shown::name`]), by its exact bytes when it
/// is not text. For people only: what a script reads keeps the name.
pub fn failed_name(relative_path: &str, raw: Option<&[u8]>) -> String {
    if relative_path.is_empty() && raw.is_none() {
        shown_path(relative_path).to_string()
    } else {
        crate::shown::name(relative_path, raw)
    }
}

/// A peer's carried report read back into the in-memory shape the
/// gate and the renderers take, so push / pull / delegated share the
/// local carrier's code path instead of each handling the wire type.
pub fn failures_from_wire(wire: &[crate::generated::FileFailure]) -> Vec<FileFailure> {
    wire.iter().map(FileFailure::from_wire).collect()
}

/// cr-ecm37-5: a summary's report read back, each failure named by its exact
/// entry in the summary's failed-path list where the report links it to one
/// — a path shortened for the wire is the name it is again.
pub fn failures_of(summary: &crate::generated::TransferSummary) -> Vec<FileFailure> {
    crate::remote::transfer::sink::failures_from_report(
        &summary.failures,
        &summary.failed_paths,
        &summary.failed_paths_raw,
    )
}

/// Number of failed files a refusal names inline before deferring to
/// the report/log. The refusal is one error line, not the report.
const REFUSAL_NAMED_FAILURES: usize = 3;

/// D-2026-07-30-1 Q1(b): every source-deleting route refuses to delete
/// while any file failed to land. A failed file's source copy is its
/// only copy, so the destination has to converge first — re-run, then
/// move.
///
/// This is the real gate that replaced pfc-2's interim in-session
/// `!mirror_enabled` refusal: the session now contains per-file
/// failures under every declaration and reports them, and the decision
/// that used to be guessed from `mirror_enabled` is taken here, where
/// the caller knows whether it is about to delete the source. Because
/// the interlock is gone, a route that skips this call deletes the
/// source of a file that never landed.
///
/// And it is the whole gate, on every route: what the SOURCE could not
/// read is a failure of the run too (unreadable-dir-exit-0, TRANSFER_RULINGS
/// T1), in the same count as what the destination could not write — a
/// scan not read whole closes it by what no pass read. A route asks it
/// with the count left once its retries are done (cr-r50-6: the local
/// route asked a scan gate of its own beside it, of its first pass).
///
/// TRANSFER_RULINGS T2: and every clash — a name not copied because its
/// destination file is one the run vouched for under another — is named in
/// full, both names, however many there are. A refusal with a clash is a
/// [`SourceKept`], by which the front end exits 2, read by its type.
pub fn refuse_source_delete_on_failures(
    source: &str,
    files_failed: u64,
    failures: &[FileFailure],
    clashes: &[crate::claims::SameFile],
) -> Result<()> {
    if files_failed == 0 && clashes.is_empty() {
        return Ok(());
    }
    let named = failures
        .iter()
        .filter(|failure| failure.same_file_as.is_none())
        .take(REFUSAL_NAMED_FAILURES)
        .map(|failure| {
            format!(
                "{}: {}",
                failed_name(&failure.relative_path, failure.raw_relative_path.as_deref()),
                crate::shown::text(&failure.reason)
            )
        })
        .collect::<Vec<_>>();
    // TREE_FIDELITY D9 (slice 5): said by what each entry is, from the kind
    // each failure carries, where the failures given are every one.
    let total = files_failed.max(clashes.len() as u64);
    let by_kind = (failures.len() as u64 == total).then(|| {
        let count = |kind: crate::generated::ManifestEntryKind| {
            failures
                .iter()
                .filter(|failure| failure.entry_kind == kind)
                .count() as u64
        };
        (
            count(crate::generated::ManifestEntryKind::Directory),
            count(crate::generated::ManifestEntryKind::Link),
        )
    });
    let mut said = format!(
        "refusing to remove source {source}: {} did not land at the destination — \
         deleting the source now would destroy their only copy",
        crate::entry_kind::entries_said(total, by_kind),
    );
    if !named.is_empty() {
        said.push_str(&format!("; first {}: {}", named.len(), named.join("; ")));
    }
    if !clashes.is_empty() {
        let every = clashes
            .iter()
            .map(|clash| {
                format!(
                    "{} (the same file as {})",
                    failed_name(&clash.name.text, clash.name.raw.as_deref()),
                    failed_name(&clash.other.text, clash.other.raw.as_deref())
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        said.push_str(&format!(
            "; not copied, each the same file at the destination as another source name, {}: {every}",
            clashes.len()
        ));
    }
    said.push_str(". Re-run to converge, then move.");
    // The plan rules exit 2 for a move kept by a clash; a move kept by any
    // other failure exits as it did (1) until the owner rules otherwise.
    if clashes.is_empty() {
        return Err(eyre::eyre!(said));
    }
    Err(eyre::Report::new(SourceKept(said)))
}

/// TRANSFER_RULINGS T2: a move's refusal to remove its source because a
/// name was not copied as the same file as another — carried as its type,
/// by which the front end exits 2; its words are for people.
#[derive(Debug)]
pub struct SourceKept(pub String);

impl std::fmt::Display for SourceKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SourceKept {}

/// Whether `error` is a move's [`SourceKept`] refusal.
pub fn source_kept(error: &eyre::Report) -> bool {
    error.chain().any(|cause| cause.is::<SourceKept>())
}

/// cancelled-record-zero-counts: what the destination had done when the
/// transfer `error` ended it before its end, as that end said it — in its
/// `SessionError` or its `DelegatedPullError` — and `None` where it said
/// nothing (a connection lost, a peer of a build before it).
pub fn account_so_far(error: &eyre::Report) -> Option<crate::generated::AccountSoFar> {
    use crate::remote::transfer::lifecycle_trace::TransferLifecycleFailure;
    use crate::transfer_session::SessionFault;
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<SessionFault>()
            .and_then(|fault| fault.so_far)
            .or_else(|| {
                cause
                    .downcast_ref::<TransferLifecycleFailure>()
                    .and_then(TransferLifecycleFailure::so_far)
            })
    })
}

/// cancel-has-no-kind: whether `error` ended a transfer because it was
/// cancelled — the session's `CANCELLED`, or a delegated transfer's
/// `cancelled` — by its kind, never its words.
pub fn cancelled(error: &eyre::Report) -> bool {
    use crate::generated::session_error::Code;
    use crate::remote::transfer::lifecycle_trace::TransferLifecycleFailure;
    use crate::transfer_session::SessionFault;
    error.chain().any(|cause| {
        cause
            .downcast_ref::<SessionFault>()
            .is_some_and(|fault| fault.code == Code::Cancelled)
            || cause
                .downcast_ref::<TransferLifecycleFailure>()
                .is_some_and(TransferLifecycleFailure::cancelled)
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
            link_failure: crate::generated::LinkFailure::None,
        }
    }

    /// Q1(b): the gate passes a clean run through and refuses a run
    /// with any failure, naming what did not land.
    #[test]
    fn the_source_delete_gate_refuses_only_when_a_file_failed() {
        refuse_source_delete_on_failures("/src", 0, &[], &[])
            .expect("a clean run may delete its source");

        let err = refuse_source_delete_on_failures(
            "/src",
            1,
            &[failure("blocked.bin", "Is a directory (os error 21)")],
            &[],
        )
        .expect_err("a failed file must block the source delete");
        let message = format!("{err:#}");
        assert!(
            message.contains("refusing to remove source /src"),
            "{message}"
        );
        assert!(message.contains("blocked.bin"), "{message}");
        assert!(
            message.contains("Re-run to converge, then move."),
            "{message}"
        );
    }

    /// The count is exact even when the carried detail is capped, and
    /// the refusal names only its inline budget — it must not print 64
    /// paths into one error line.
    #[test]
    fn a_capped_report_still_refuses_and_names_only_its_budget() {
        let failures = (0..10)
            .map(|i| failure(&format!("f{i}.bin"), "boom"))
            .collect::<Vec<_>>();
        let err = refuse_source_delete_on_failures("/src", 70, &failures, &[])
            .expect_err("a capped report still refuses");
        let message = format!("{err:#}");
        // TREE_FIDELITY D9 (slice 5): 64 of 70 named, the kinds of all are
        // not known: said as entries (it said "70 file(s)").
        assert!(message.contains("70 entries did not land"), "{message}");
        assert!(message.contains("f0.bin"), "{message}");
        assert!(
            !message.contains("f3.bin"),
            "only the first {REFUSAL_NAMED_FAILURES} are named inline: {message}"
        );
    }

    /// The single-file destination convention: an empty relative path
    /// is the transfer root, not an unnamed file.
    /// TRANSFER_RULINGS T2: a move with clashes removes nothing, and its
    /// refusal names every clash in full — both names, past the three
    /// failures it names — as the type the front end exits 2 by.
    #[test]
    fn a_moves_refusal_names_every_clash_in_full() {
        let name = |text: &str| crate::claims::EntryName::of(text, None);
        let clashes: Vec<crate::claims::SameFile> = (0..5)
            .map(|i| crate::claims::SameFile {
                name: name(&format!("a{i}.txt")),
                other: name(&format!("A{i}.txt")),
            })
            .collect();
        let err = refuse_source_delete_on_failures("/src", 5, &[], &clashes)
            .expect_err("a clash keeps the source");
        assert!(source_kept(&err));
        let message = format!("{err:#}");
        for i in 0..5 {
            assert!(
                message.contains(&format!("a{i}.txt (the same file as A{i}.txt)")),
                "{message}"
            );
        }
        assert!(
            !source_kept(&eyre::eyre!("{message}")),
            "never by its words"
        );
        // A refusal with no clash is not the typed one: a move kept by
        // another failure exits as it did.
        let other = refuse_source_delete_on_failures(
            "/src",
            1,
            &[failure("blocked.bin", "Is a directory (os error 21)")],
            &[],
        )
        .expect_err("a failed file keeps the source");
        assert!(!source_kept(&other), "only a clash is a SourceKept");
    }

    #[test]
    fn the_transfer_root_file_is_named_not_blank() {
        assert_eq!(shown_path(""), "<the transfer root file>");
        assert_eq!(shown_path("sub/x.bin"), "sub/x.bin");
    }

    /// A peer's wire entries arrive as the same in-memory records the
    /// local carrier produces.
    #[test]
    fn wire_entries_read_back_as_in_memory_records() {
        let wire = vec![crate::generated::FileFailure {
            relative_path: "sub/blocked.bin".to_string(),
            reason: "Access is denied. (os error 5)".to_string(),
            raw_relative_path: Vec::new(),
            left_in_place: false,
            path_shortened: false,
            left_unknown: false,
            failed_path_at: 0,
            unread: false,
            same_file: false,
            same_file_as: String::new(),
            same_file_as_raw: Vec::new(),
            entry_kind: Default::default(),
            link_failure: crate::generated::LinkFailure::None as i32,
        }];
        let read_back = failures_from_wire(&wire);
        assert_eq!(read_back.len(), 1);
        assert_eq!(read_back[0].relative_path, "sub/blocked.bin");
        assert_eq!(read_back[0].reason, "Access is denied. (os error 5)");
        assert!(failures_from_wire(&[]).is_empty());
    }
}
