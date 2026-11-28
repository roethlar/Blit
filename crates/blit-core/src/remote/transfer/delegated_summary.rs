//! The delegated topology's summary re-encode (cr-pfc4-1).
//!
//! Every transfer ends in exactly one authoritative summary: the
//! session's [`TransferSummary`], computed by the end that wrote the
//! bytes (`transfer_session::run_session`'s single construction site).
//! The delegated remote→remote route is the one topology where that
//! summary does NOT reach the initiator directly — the destination
//! daemon terminates the session and re-encodes its outcome into the
//! `DelegatedPull` RPC's own [`DelegatedPullSummary`] progress message.
//!
//! That second encoding is why pfc-4's per-file failure report went
//! missing on this route: extending the session summary is not enough
//! when a second message re-states it. The re-encode therefore lives
//! HERE, beside the contract it copies, rather than inline at the
//! daemon's send site — one function to extend when the summary grows
//! again, and one place to read to see what the delegated initiator can
//! observe.
//!
//! The failure report is copied, never recomputed: the sender-side
//! bounds — the 64-entry cap
//! ([`crate::remote::transfer::MAX_REPORTED_FILE_FAILURES`]), the
//! per-entry string bounds, and the aggregate encoded-byte budget
//! ([`crate::remote::transfer::sink::MAX_WIRE_FAILURES_ENCODED_BYTES`],
//! cr-pfc4-2) — are all applied by `SinkOutcome::wire_failures` at the
//! summary's construction site, and `files_failed` is the exact total
//! behind the bounded list. Copying is therefore what makes this
//! message's own frame bounded too, with no second bounding path that
//! could disagree with the authoritative one.

use crate::generated::{DelegatedPullSummary, TransferSummary};
use crate::remote::transfer::sink::FileFailure;

/// Re-encode the session summary this delegated destination computed
/// into the `DelegatedPull` RPC's summary message.
///
/// `source_peer_observed` is the delegation-specific diagnostic the
/// session summary has no field for (the data-plane peer this
/// destination observed while pulling from the source).
///
/// Field mapping notes:
///   * `bytes_zero_copy` has no session-summary counterpart and stays 0
///     — it predates the unified session and no lane reports it.
///   * `tcp_fallback_used` is wire-compat for the old "the gRPC byte
///     fallback carried the payload" bit, which on the session is
///     `in_stream_carrier_used`.
///   * `files_failed` / `failures` are the destination's contained
///     per-file failure report, carried through verbatim.
pub fn delegated_summary_from_session(
    summary: &TransferSummary,
    source_peer_observed: String,
) -> DelegatedPullSummary {
    DelegatedPullSummary {
        files_transferred: summary.files_transferred,
        bytes_transferred: summary.bytes_transferred,
        bytes_zero_copy: 0,
        tcp_fallback_used: summary.in_stream_carrier_used,
        entries_deleted: summary.entries_deleted,
        source_peer_observed,
        files_failed: summary.files_failed,
        failures: summary.failures.clone(),
        failed_paths: summary.failed_paths.clone(),
        failed_paths_truncated: summary.failed_paths_truncated,
        left_in_place: summary.left_in_place.clone(),
        left_in_place_truncated: summary.left_in_place_truncated,
        left_in_place_raw: summary.left_in_place_raw.clone(),
        removed_incomplete: summary.removed_incomplete.clone(),
        removed_incomplete_truncated: summary.removed_incomplete_truncated,
        // manifest-key-display-text: and those whose names are not text.
        removed_incomplete_raw: summary.removed_incomplete_raw.clone(),
        // cr-uv3-1: the source daemon's ticket, for the CLI to present.
        source_ticket: summary.source_ticket.clone(),
        // cr-ecm13-3: the bytes of the failed names that are not text.
        failed_paths_raw: summary.failed_paths_raw.clone(),
        // cr-r49-1: and which of them the source's scan could not read.
        failed_paths_unread: summary.failed_paths_unread.clone(),
        // TREE_FIDELITY D7 (slice 3): and which of them are a directory's.
        failed_paths_kind: summary.failed_paths_kind.clone(),
        // TRANSFER_RULINGS T2: every clash, as the destination carried it.
        clashes: summary.clashes.clone(),
        clashes_truncated: summary.clashes_truncated,
        // TRANSFER_RULINGS T2 (a later retry): and what stood at each failed
        // entry's place, as the destination looked.
        failed_paths_place: summary.failed_paths_place.clone(),
        // TREE_FIDELITY D9, D3 (slice 3): the directories the destination
        // made, and whether the source named nothing but its root.
        directories_made: summary.directories_made,
        source_empty: summary.source_empty,
        // TREE_FIDELITY D9 (slice 4): what the source did not carry, by
        // kind, and the sample of it by name.
        not_carried: summary.not_carried.clone(),
        not_carried_named: summary.not_carried_named.clone(),
        not_carried_named_truncated: summary.not_carried_named_truncated,
        // TREE_FIDELITY D9 (slice 5): the links it made.
        links_made: summary.links_made,
    }
}

/// The delegated summary's failure report in the in-memory shape the
/// local surface carries (`LocalMirrorSummary::failures`), so an
/// initiator renders one shape whatever topology produced the run.
///
/// The count stays on the message as the exact
/// [`DelegatedPullSummary::files_failed`]: a returned list shorter than
/// that count means the sender capped its detail, not that failures
/// were lost.
///
/// cr-ecm37-5: each failure named by its exact entry in the summary's
/// failed-path list where the report links it to one.
pub fn delegated_summary_failures(summary: &DelegatedPullSummary) -> Vec<FileFailure> {
    crate::remote::transfer::sink::failures_from_report(
        &summary.failures,
        &summary.failed_paths,
        &summary.failed_paths_raw,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::transfer::sink::{SinkOutcome, MAX_REPORTED_FILE_FAILURES};

    /// Build the authoritative summary exactly as the session's single
    /// construction site does: the count is `SinkOutcome`'s exact total,
    /// the list is its already-capped wire form.
    fn session_summary(contained: &SinkOutcome) -> TransferSummary {
        TransferSummary {
            failed_paths_raw: Vec::new(),
            source_ticket: Vec::new(),
            files_transferred: 7,
            bytes_transferred: 4096,
            entries_deleted: 2,
            in_stream_carrier_used: true,
            files_resumed: 1,
            files_failed: contained.files_failed_total,
            failures: contained.wire_failures(),
            failed_paths: Vec::new(),
            failed_paths_truncated: false,
            left_in_place: Vec::new(),
            left_in_place_truncated: false,
            left_in_place_raw: Vec::new(),
            removed_incomplete: Vec::new(),
            removed_incomplete_truncated: false,
            removed_incomplete_raw: Vec::new(),
            failed_paths_unread: Vec::new(),
            clashes: Vec::new(),
            clashes_truncated: false,
            failed_paths_place: Vec::new(),
            directories_made: 0,
            source_empty: false,
            failed_paths_kind: Vec::new(),
            not_carried: Vec::new(),
            not_carried_named: Vec::new(),
            not_carried_named_truncated: false,
            links_made: 0,
        }
    }

    /// cr-pfc4-1: a destination that contained more failures than the
    /// report cap must reach the delegated initiator with the EXACT
    /// count and every carried entry intact — the count is what tells an
    /// operator files are missing, and the entries are what name them.
    /// Before the copy-through the re-encode dropped both, so a
    /// delegated remote→remote mirror reported clean success.
    #[test]
    fn delegated_summary_round_trips_the_capped_failure_report() {
        let mut contained = SinkOutcome::written(7, 4096);
        for index in 0..(MAX_REPORTED_FILE_FAILURES + 6) {
            contained.record_failure(format!("dir/f{index}.bin"), format!("synthetic {index}"));
        }
        let summary = session_summary(&contained);
        assert_eq!(summary.files_failed, 70);
        assert_eq!(summary.failures.len(), MAX_REPORTED_FILE_FAILURES);

        let delegated = delegated_summary_from_session(&summary, "127.0.0.1:9031".to_string());

        // The rest of the re-encode still holds (a copy-through must not
        // cost the fields that already worked).
        assert_eq!(delegated.files_transferred, 7);
        assert_eq!(delegated.bytes_transferred, 4096);
        assert_eq!(delegated.entries_deleted, 2);
        assert!(delegated.tcp_fallback_used);
        assert_eq!(delegated.source_peer_observed, "127.0.0.1:9031");

        // Exact count behind a bounded list — never the list's length.
        assert_eq!(delegated.files_failed, 70);
        assert_eq!(delegated.failures.len(), MAX_REPORTED_FILE_FAILURES);

        // …and back onto the consumer surface, entries intact and in
        // order.
        let report = delegated_summary_failures(&delegated);
        assert_eq!(report.len(), MAX_REPORTED_FILE_FAILURES);
        assert_eq!(report[0].relative_path, "dir/f0.bin");
        assert_eq!(report[0].reason, "synthetic 0");
        assert_eq!(
            report[MAX_REPORTED_FILE_FAILURES - 1].relative_path,
            format!("dir/f{}.bin", MAX_REPORTED_FILE_FAILURES - 1)
        );
        assert_eq!(
            report[MAX_REPORTED_FILE_FAILURES - 1].reason,
            format!("synthetic {}", MAX_REPORTED_FILE_FAILURES - 1)
        );
        assert_eq!(
            report,
            contained.failures[..MAX_REPORTED_FILE_FAILURES].to_vec(),
            "the initiator's report is the destination's own records"
        );
    }

    /// cr-pfc4-2: the delegated re-encode is a second frame carrying the
    /// same report, so it inherits the byte bound by copying instead of
    /// re-deriving. A destination whose failures carry near-maximum
    /// paths and reasons must therefore produce a `DelegatedPullSummary`
    /// that clears the same 4 MiB decode limit the session summary does,
    /// with the exact count intact.
    #[test]
    fn the_delegated_re_encode_inherits_the_summary_byte_bound() {
        use prost::Message as _;

        const TONIC_DECODE_LIMIT_BYTES: usize = 4 * 1024 * 1024;

        let deep_dir = "d".repeat(32_767);
        let long_chain = "x".repeat(64 * 1024);
        let mut contained = SinkOutcome::written(3, 4096);
        for index in 0..(MAX_REPORTED_FILE_FAILURES + 6) {
            contained.record_failure(
                format!("{deep_dir}/f{index}.bin"),
                format!("synthetic {index}: {long_chain}"),
            );
        }
        let summary = session_summary(&contained);
        assert!(summary.encoded_len() < TONIC_DECODE_LIMIT_BYTES);

        let delegated = delegated_summary_from_session(&summary, "127.0.0.1:9031".to_string());

        assert!(
            delegated.encoded_len() < TONIC_DECODE_LIMIT_BYTES,
            "the delegated frame must clear the decode limit too (got {})",
            delegated.encoded_len()
        );
        assert_eq!(
            delegated.failures, summary.failures,
            "the bound is inherited by copying, never re-derived"
        );
        assert!(!delegated.failures.is_empty(), "a report still names files");
        assert_eq!(
            delegated.files_failed,
            (MAX_REPORTED_FILE_FAILURES + 6) as u64,
            "the exact count survives the re-encode"
        );
    }

    /// TRANSFER_RULINGS T2 (a later retry): a summary rides ONE frame under
    /// tonic's 4 MiB decode limit, and one that does not decode ends the
    /// whole run at its last message. So with EVERY list that grows with a
    /// run at its ceiling at once — the report, the failed paths with their
    /// raw twins, unread marks and (TREE_FIDELITY D7) directory marks, both
    /// left-in-place lists, the removed
    /// list, the clashes and the places — each entry as large as its own
    /// bound allows, built by the producers the session builds them with,
    /// both the session's frame and the delegated re-encode's must leave at
    /// least [`HEADROOM`] of the limit free, for fields still to come.
    ///
    /// The summary is written out field by field (no `..Default`): a field
    /// added to `TransferSummary` does not compile here until this test
    /// says how large it can grow.
    #[test]
    fn a_summary_with_every_list_full_fits_its_frame_with_room_to_spare() {
        use crate::claims::{EntryName, Place, SameFile};
        use crate::generated::{
            delegated_pull_progress, transfer_frame, DelegatedPullProgress, TransferFrame,
        };
        use crate::remote::transfer::sink::{places_to_wire, MAX_FAILURE_PATH_BYTES};
        use prost::Message as _;

        const TONIC_DECODE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
        const HEADROOM: usize = 512 * 1024;

        // A name's bytes at the report's path bound, not text — one byte
        // that is no UTF-8 — so its text (the lossy form) is longer still
        // and every list that carries a name carries both, each whole.
        let raw_name = |tag: &str, at: usize| -> Vec<u8> {
            let mut bytes = format!("{tag}{at:05}-").into_bytes();
            bytes.resize(MAX_FAILURE_PATH_BYTES - 1, b'n');
            bytes.push(0xff);
            bytes
        };
        let text_of = |raw: &[u8]| String::from_utf8_lossy(raw).into_owned();
        let text_name = |tag: &str, at: usize| {
            let mut name = format!("{tag}{at:05}-");
            name.extend(std::iter::repeat_n(
                'n',
                MAX_FAILURE_PATH_BYTES - name.len(),
            ));
            name
        };
        let reason = "r".repeat(64 * 1024);
        let mut contained = SinkOutcome::written(0, 0);
        // Entries the scan could not read, first in the report and so in the
        // list: every path then carries its mark.
        for at in 0..8 {
            let raw = raw_name("u", at);
            contained.record_scan_failure(text_of(&raw), Some(raw), reason.clone(), true);
        }
        // TREE_FIDELITY D7 (slice 3): directories' entries the destination
        // could not make, early in the list too: every path then carries
        // their mark as well.
        for at in 0..8 {
            let raw = raw_name("d", at);
            contained.record_directory_failure(
                EntryName::owned(text_of(&raw), Some(raw)),
                reason.clone(),
            );
        }
        // Failed paths, each with its raw twin, more than the list holds.
        for at in 0..400 {
            let raw = raw_name("f", at);
            contained.record_named_failure(text_of(&raw), Some(raw), reason.clone());
        }
        // Both left-in-place lists, by text and by bytes, past their bounds.
        for at in 0..100 {
            contained.record_failure_leaving(text_name("l", at), None, reason.clone(), true);
            let raw = raw_name("k", at);
            contained.record_failure_leaving(text_of(&raw), Some(raw), reason.clone(), true);
            contained.mark_removed_incomplete(text_name("m", at));
            // manifest-key-display-text: and the removed list's raw twin.
            let raw = raw_name("q", at);
            contained.mark_removed_incomplete(EntryName::owned(text_of(&raw), Some(raw)));
        }
        // Clashes, both names whole with their bytes.
        for at in 0..100 {
            let name = |tag: &str| {
                let raw = raw_name(tag, at);
                EntryName {
                    text: text_of(&raw),
                    raw: Some(raw),
                }
            };
            contained.record_clash(&SameFile {
                name: name("c"),
                other: name("o"),
            });
        }
        // As the session's construction site does.
        let (failed_paths, failed_paths_raw, failed_paths_truncated) =
            contained.wire_failed_identities();
        let failed_paths_unread = contained.wire_failed_unread(&failed_paths, &failed_paths_raw);
        let failed_paths_kind = contained.wire_failed_kinds(&failed_paths, &failed_paths_raw);
        let failures = contained.wire_failures_linked(&failed_paths, &failed_paths_raw);
        let (left_in_place, left_in_place_raw, left_in_place_truncated) =
            contained.wire_left_account(&failures);
        let (removed_incomplete, removed_incomplete_raw, removed_incomplete_truncated) =
            contained.wire_removed_incomplete();
        let (clashes, clashes_truncated) = contained.wire_clashes();
        // Every failed entry's place another name's, both of its names whole.
        let places: Vec<Option<Place>> = (0..failed_paths.len())
            .map(|at| {
                let raw = raw_name("p", at);
                Some(Place::OtherName(EntryName {
                    text: text_of(&raw),
                    raw: Some(raw),
                }))
            })
            .collect();
        let failed_paths_place = places_to_wire(&places);
        // TREE_FIDELITY D9 (slice 4): what was not carried — every kind at
        // its largest count, and the sample of names at its own bound, as
        // the destination's intake fills it: each name not text, at the
        // report's path bound, its text the longer lossy form.
        let mut not_carried = crate::not_carried::NotCarriedAtDestination::default();
        let entries = (0..crate::not_carried::MAX_NOT_CARRIED_NAMED * 4)
            .map(|at| {
                let raw = raw_name("z", at);
                crate::generated::NotCarriedEntry {
                    relative_path: text_of(&raw),
                    raw_relative_path: Some(raw),
                    kind: crate::not_carried::NotCarriedKind::ALL
                        [at % crate::not_carried::NotCarriedKind::ALL.len()]
                    .to_wire() as i32,
                }
            })
            .chain(
                (0..crate::not_carried::MAX_NOT_CARRIED_NAMED * 4).map(|at| {
                    crate::generated::NotCarriedEntry {
                        relative_path: format!("s{at:05}"),
                        raw_relative_path: None,
                        kind: crate::not_carried::NotCarriedKind::Fifo.to_wire() as i32,
                    }
                }),
            )
            .collect();
        not_carried
            .take(
                crate::generated::ManifestNotCarried {
                    entries,
                    kept_directories: Vec::new(),
                },
                false,
                |_, _| {},
            )
            .expect("a frame the source sends");
        let (not_carried_named, not_carried_named_truncated) = not_carried.named();
        let mut every_kind = crate::not_carried::NotCarriedCounts::default();
        for kind in crate::not_carried::NotCarriedKind::ALL {
            every_kind.add(kind);
        }
        let not_carried_counts: Vec<crate::generated::NotCarriedCount> = every_kind
            .to_wire()
            .into_iter()
            .map(|count| crate::generated::NotCarriedCount {
                count: u64::MAX,
                ..count
            })
            .collect();
        let summary = TransferSummary {
            files_transferred: u64::MAX,
            bytes_transferred: u64::MAX,
            entries_deleted: u64::MAX,
            in_stream_carrier_used: true,
            files_resumed: u64::MAX,
            files_failed: contained.files_failed_total,
            failures,
            failed_paths,
            failed_paths_truncated,
            failed_paths_raw,
            failed_paths_unread,
            left_in_place,
            left_in_place_truncated,
            left_in_place_raw,
            removed_incomplete,
            removed_incomplete_truncated,
            source_ticket: vec![0xff; crate::moved::TICKET_BYTES],
            clashes,
            clashes_truncated,
            failed_paths_place,
            removed_incomplete_raw,
            directories_made: u64::MAX,
            source_empty: true,
            failed_paths_kind,
            not_carried: not_carried_counts,
            not_carried_named,
            not_carried_named_truncated,
            links_made: 0,
        };
        // Each list really is at its ceiling: cut by its own bound.
        assert!(summary.failed_paths_truncated, "the failed paths are cut");
        assert_eq!(summary.failed_paths_raw.len(), summary.failed_paths.len());
        assert_eq!(
            summary.failed_paths_unread.len(),
            summary.failed_paths.len()
        );
        assert_eq!(summary.failed_paths_kind.len(), summary.failed_paths.len());
        assert!(
            summary.failures.len() < crate::remote::transfer::MAX_REPORTED_FILE_FAILURES,
            "the report is cut by its bytes"
        );
        assert!(
            summary.left_in_place_truncated,
            "the left-in-place lists are cut"
        );
        assert!(summary.left_in_place.len() < 100 && summary.left_in_place_raw.len() < 100);
        assert!(
            summary.removed_incomplete_truncated,
            "the removed list is cut"
        );
        assert!(summary.clashes_truncated, "the clash list is cut");
        assert!(
            summary.not_carried_named_truncated && !summary.not_carried_named.is_empty(),
            "the sample of what was not carried is cut"
        );
        assert!(
            !summary.failed_paths_place.is_empty()
                && summary.failed_paths_place.len() < summary.failed_paths.len(),
            "the place list is cut"
        );

        let frame = TransferFrame {
            frame: Some(transfer_frame::Frame::Summary(Box::new(summary.clone()))),
        };
        // The delegated re-encode, with the longest diagnostic it says.
        let delegated = delegated_summary_from_session(
            &summary,
            "tcp:[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff]:65535".to_string(),
        );
        let progress = DelegatedPullProgress {
            payload: Some(delegated_pull_progress::Payload::Summary(Box::new(
                delegated,
            ))),
        };
        let (frame_len, progress_len) = (frame.encoded_len(), progress.encoded_len());
        let part = |each: TransferSummary| each.encoded_len();
        eprintln!(
            "worst-case lists: failures {}, failed paths {} + raw {} + unread {} + directory {}, \
             left in place {} + raw {}, removed (with raw) {}, clashes {}, places {}, \
             not carried {}",
            part(TransferSummary {
                failures: summary.failures.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                failed_paths: summary.failed_paths.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                failed_paths_raw: summary.failed_paths_raw.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                failed_paths_unread: summary.failed_paths_unread.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                failed_paths_kind: summary.failed_paths_kind.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                left_in_place: summary.left_in_place.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                left_in_place_raw: summary.left_in_place_raw.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                removed_incomplete: summary.removed_incomplete.clone(),
                removed_incomplete_raw: summary.removed_incomplete_raw.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                clashes: summary.clashes.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                failed_paths_place: summary.failed_paths_place.clone(),
                ..TransferSummary::default()
            }),
            part(TransferSummary {
                not_carried: summary.not_carried.clone(),
                not_carried_named: summary.not_carried_named.clone(),
                not_carried_named_truncated: true,
                ..TransferSummary::default()
            }),
        );
        eprintln!(
            "worst-case summary frame: {frame_len} bytes; delegated summary message: \
             {progress_len} bytes; limit {TONIC_DECODE_LIMIT_BYTES}"
        );
        for (what, len) in [
            ("the session's summary frame", frame_len),
            ("the delegated summary message", progress_len),
        ] {
            assert!(
                len + HEADROOM <= TONIC_DECODE_LIMIT_BYTES,
                "{what} encodes to {len} bytes with every list full: less than {HEADROOM} \
                 bytes below the {TONIC_DECODE_LIMIT_BYTES}-byte decode limit"
            );
        }
    }

    /// A clean run carries no report at all — the delegated initiator
    /// must be able to tell "nothing failed" from "the report was
    /// dropped in transit".
    #[test]
    fn a_clean_session_summary_re_encodes_with_an_empty_report() {
        let summary = session_summary(&SinkOutcome::written(3, 30));
        let delegated = delegated_summary_from_session(&summary, String::new());

        assert_eq!(delegated.files_failed, 0);
        assert!(delegated.failures.is_empty());
        assert!(delegated_summary_failures(&delegated).is_empty());
    }

    /// cr-rework-1: the exact left-in-place set rides the re-encode
    /// verbatim, truncation flag included, so a delegated initiator's
    /// retry reads the same set a direct one does.
    #[test]
    fn the_left_in_place_set_is_re_encoded_verbatim() {
        let summary = TransferSummary {
            files_failed: 2,
            failed_paths: vec!["a".into(), "b".into()],
            left_in_place: vec!["a".into()],
            left_in_place_truncated: true,
            left_in_place_raw: vec![b"a\xff".to_vec()],
            removed_incomplete: vec!["b".into()],
            removed_incomplete_truncated: true,
            ..TransferSummary::default()
        };
        let delegated = delegated_summary_from_session(&summary, String::new());
        assert_eq!(delegated.left_in_place, vec!["a".to_string()]);
        assert_eq!(delegated.left_in_place_raw, vec![b"a\xff".to_vec()]);
        assert!(delegated.left_in_place_truncated);
        assert_eq!(delegated.removed_incomplete, vec!["b".to_string()]);
        assert!(delegated.removed_incomplete_truncated);
    }
}
