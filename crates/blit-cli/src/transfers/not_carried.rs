//! What a transfer did not carry, as every route says it (TREE_FIDELITY D9,
//! slice 4).
//!
//! A transfer carries files and directories. What else its source's walk
//! met — a link (until links are carried), a FIFO, a socket, a device — is
//! counted by its kind, said in one line after the summary on every route,
//! named one per line with `-v`, given in `--json`, and makes the exit status
//! 2. The counts are exact; the names a summary carries are a bounded sample,
//! and the destination's log of the run names every one.

use blit_core::not_carried::{NamedNotCarried, NotCarriedCounts};
use serde_json::{json, Value};

use crate::style::{Palette, Role};

/// What a run did not carry, as its summary gives it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NotCarried<'a> {
    pub counts: &'a NotCarriedCounts,
    pub named: &'a [NamedNotCarried],
    pub truncated: bool,
}

impl<'a> NotCarried<'a> {
    pub(crate) fn of(
        counts: &'a NotCarriedCounts,
        named: &'a [NamedNotCarried],
        truncated: bool,
    ) -> Self {
        Self {
            counts,
            named,
            truncated,
        }
    }
}

/// The block: `Not carried: 3 (1 link, 1 FIFO, 1 socket)`, and with
/// `verbose` each name the summary carries on a line of its own, then how
/// many more there were and where they are all named. `None` when
/// everything was carried.
pub(crate) fn not_carried_block(
    not_carried: NotCarried<'_>,
    verbose: bool,
    palette: Palette,
    log: Option<&str>,
) -> Option<String> {
    let total = not_carried.counts.total();
    if total == 0 {
        return None;
    }
    let mut block = palette.paint(
        Role::Failure,
        &format!("Not carried: {}", not_carried.counts.said()),
    );
    if !verbose {
        return Some(block);
    }
    for named in not_carried.named {
        let kind = named.kind.map_or("other", |kind| kind.said());
        block.push_str(&format!(
            "\n  {} ({kind})",
            blit_core::transfers::failures::failed_name(
                &named.name.text,
                named.name.raw.as_deref()
            )
        ));
    }
    let more = total.saturating_sub(not_carried.named.len() as u64);
    if more > 0 || not_carried.truncated {
        let line = match log {
            Some(command) => format!("\n  … and {more} more — `{command}` lists them all"),
            None => format!("\n  … and {more} more — see the destination's log of the run"),
        };
        block.push_str(&palette.paint(Role::Muted, &line));
    }
    Some(block)
}

/// Print the block, on standard output after the summary. No-op when
/// everything was carried.
pub(crate) fn print_not_carried(not_carried: NotCarried<'_>, verbose: bool, log: Option<&str>) {
    if let Some(block) = not_carried_block(not_carried, verbose, Palette::for_stdout(), log) {
        outln!("{block}");
    }
}

/// The `not_carried` object every route's `--json` document carries, in one
/// shape: the exact total, the count of each kind, and the names the summary
/// carries — each with its bytes where it is not text — and whether that
/// list was cut.
pub(crate) fn not_carried_json(not_carried: NotCarried<'_>) -> Value {
    let by_kind: serde_json::Map<String, Value> = not_carried
        .counts
        .by_kind()
        .map(|(kind, count)| (kind.word().to_string(), json!(count)))
        .collect();
    let entries: Vec<Value> = not_carried
        .named
        .iter()
        .map(|named| {
            let mut entry = json!({
                "relative_path": named.name.text,
                "kind": named.kind.map_or("other", |kind| kind.word()),
            });
            if let Some(raw) = &named.name.raw {
                entry["bytes"] = json!(raw);
            }
            entry
        })
        .collect();
    json!({
        "total": not_carried.counts.total(),
        "by_kind": by_kind,
        "entries": entries,
        "truncated": not_carried.truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use blit_core::not_carried::NotCarriedKind;

    fn named(text: &str, raw: Option<&[u8]>, kind: NotCarriedKind) -> NamedNotCarried {
        NamedNotCarried {
            name: blit_core::claims::EntryName::of(text, raw),
            kind: Some(kind),
        }
    }

    /// The count by kind, said plainly; with `-v` each name and its kind,
    /// a name that is not text by its bytes, and where the rest are named.
    #[test]
    fn the_block_says_the_count_by_kind_and_names_each_with_verbose() {
        let mut counts = NotCarriedCounts::default();
        for kind in [
            NotCarriedKind::Fifo,
            NotCarriedKind::Socket,
            NotCarriedKind::Link,
        ] {
            counts.add(kind);
        }
        let names = [
            named("pipe", None, NotCarriedKind::Fifo),
            named("x\u{fffd}", Some(b"x\xff"), NotCarriedKind::Socket),
        ];
        let said = NotCarried::of(&counts, &names, false);
        let plain = not_carried_block(said, false, Palette::disabled(), None).unwrap();
        assert_eq!(plain, "Not carried: 3 (1 link, 1 FIFO, 1 socket)");
        let verbose =
            not_carried_block(said, true, Palette::disabled(), Some("blit jobs log 01")).unwrap();
        assert_eq!(
            verbose,
            "Not carried: 3 (1 link, 1 FIFO, 1 socket)\n  pipe (FIFO)\n  x\\xff (socket)\n  \
             … and 1 more — `blit jobs log 01` lists them all"
        );
        assert!(not_carried_block(
            NotCarried::of(&NotCarriedCounts::default(), &[], false),
            true,
            Palette::disabled(),
            None
        )
        .is_none());
        let value = not_carried_json(said);
        assert_eq!(value["total"], 3);
        assert_eq!(value["by_kind"]["fifo"], 1);
        assert_eq!(value["by_kind"]["link"], 1);
        assert_eq!(value["entries"][0]["kind"], "fifo");
        assert_eq!(value["entries"][1]["bytes"], json!([b'x', 0xff]));
        assert_eq!(value["truncated"], false);
    }
}
