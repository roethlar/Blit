//! move-leftover-no-report: what a move left at its source, said after the
//! summary of the transfer it made — one rule on every route.
//!
//! A move that left anything behind printed no summary of what it moved
//! and, under `--json`, nothing on standard output, though it had copied
//! files and removed them from the source. Now it reports the transfer as
//! a copy does (the summary, the failure block, the one document), and
//! then what it left and why: under `--json` as the document's
//! `left_at_source` list, each entry's path and a kind for why; on every
//! front the error that ends the command names each entry, as before, and
//! the exit status is what it was.
//!
//! Each kind is read from a field, never from words (D-2026-11-24-1). A
//! removal made on this machine (a local move, a push) knows each entry's
//! kind; a daemon's removal (a pull, daemon to daemon) answers in words
//! alone — `RmFailure.reason` — and its entries carry no kind.

use std::process::ExitCode;

use blit_core::admin::rm::{LeftAtSource, LeftEntry, LeftWhy};
use blit_core::moved::Stays;
use serde_json::{json, Map, Value};

/// How a move's source came out of the move.
pub(crate) enum SourceOutcome {
    /// Removed: everything the move carried, which was all of it.
    Removed,
    /// Kept whole: an entry's delivery failed after the retries
    /// (D-2026-07-30-1); the gate's refusal.
    Kept(eyre::Report),
    /// The removal ran and left entries where they were, or could not be
    /// made.
    Left(eyre::Report),
}

impl SourceOutcome {
    /// The fields a move adds to its summary's document: `left_at_source`,
    /// each entry left with a `path`, a `kind` and a `reason`, and
    /// `left_at_source_not_named`, the count of entries left past the
    /// named ones. `source` is the source as the move names it.
    pub(crate) fn fields(&self, source: &str) -> Map<String, Value> {
        let whole = |kind: &str, why: &eyre::Report| json!([{ "path": source, "kind": kind, "reason": format!("{why:#}") }]);
        let (left, not_named) = match self {
            Self::Removed => (json!([]), 0),
            Self::Kept(why) => (whole("deliveries_failed", why), 0),
            Self::Left(error) => match error.downcast_ref::<LeftAtSource>() {
                Some(left) => (
                    Value::Array(left.left.iter().map(entry).collect()),
                    left.more,
                ),
                None => (whole("removal_failed", error), 0),
            },
        };
        let mut fields = Map::new();
        fields.insert("left_at_source".into(), left);
        fields.insert("left_at_source_not_named".into(), not_named.into());
        fields
    }

    /// How the command ends: well when the source went, and with the
    /// error that says what stayed otherwise — the status it had.
    pub(crate) fn finish(self) -> eyre::Result<ExitCode> {
        match self {
            Self::Removed => Ok(ExitCode::SUCCESS),
            Self::Kept(error) | Self::Left(error) => Err(error),
        }
    }
}

/// One entry left, for the document.
fn entry(left: &LeftEntry) -> Value {
    let mut entry = json!({
        "path": left.path,
        "kind": left.why.map(kind),
        "reason": left.reason,
    });
    if let Some(LeftWhy::Os(os)) = left.why {
        entry["os_error_kind"] = format!("{os:?}").into();
    }
    entry
}

/// The kind of why, as the document names it.
fn kind(why: LeftWhy) -> &'static str {
    match why {
        LeftWhy::Stays(Stays::Link) => "link",
        LeftWhy::Stays(Stays::NotAFile) => "not_a_file",
        LeftWhy::Stays(Stays::NotSent) => "not_sent",
        LeftWhy::Stays(Stays::NotRead) => "not_read",
        LeftWhy::Stays(Stays::NotCarried) => "not_carried",
        LeftWhy::Stays(Stays::Replaced) => "replaced",
        LeftWhy::Os(_) => "os_error",
    }
}

/// `document` with a move's own fields added, when there are any.
pub(crate) fn with_move_fields(mut document: Value, fields: Option<&Map<String, Value>>) -> Value {
    if let (Some(fields), Some(object)) = (fields, document.as_object_mut()) {
        object.extend(fields.clone());
    }
    document
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each entry is told by its kind, and an entry from a daemon by its
    /// words alone; the count past the named ones is kept.
    #[test]
    fn what_a_removal_left_is_listed_by_kind() {
        let left = LeftAtSource {
            left: vec![
                LeftEntry {
                    path: "/s/link".into(),
                    why: Some(LeftWhy::Stays(Stays::Link)),
                    reason: "a link".into(),
                },
                LeftEntry {
                    path: "/s/ro".into(),
                    why: Some(LeftWhy::Os(std::io::ErrorKind::PermissionDenied)),
                    reason: "Permission denied".into(),
                },
                LeftEntry {
                    path: "s/far".into(),
                    why: None,
                    reason: "words".into(),
                },
            ],
            more: 4,
            removed: Ok(2),
        };
        let fields = SourceOutcome::Left(eyre::Report::new(left)).fields("/s");
        let listed = &fields["left_at_source"];
        assert_eq!(listed[0]["kind"], "link");
        assert_eq!(listed[1]["kind"], "os_error");
        assert_eq!(listed[1]["os_error_kind"], "PermissionDenied");
        assert_eq!(listed[2]["kind"], Value::Null);
        assert_eq!(listed[2]["reason"], "words");
        assert_eq!(fields["left_at_source_not_named"], 4);
    }

    /// The whole source kept, a removal that could not be made, and a
    /// source removed: one entry naming the source, or none.
    #[test]
    fn a_source_kept_whole_is_one_entry() {
        let kept = SourceOutcome::Kept(eyre::eyre!("refusing")).fields("/s");
        assert_eq!(kept["left_at_source"][0]["path"], "/s");
        assert_eq!(kept["left_at_source"][0]["kind"], "deliveries_failed");
        let failed = SourceOutcome::Left(eyre::eyre!("no account")).fields("/s");
        assert_eq!(failed["left_at_source"][0]["kind"], "removal_failed");
        let removed = SourceOutcome::Removed.fields("/s");
        assert_eq!(removed["left_at_source"], json!([]));
        assert!(SourceOutcome::Removed.finish().is_ok());
    }
}
