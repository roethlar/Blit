//! `blit check` — read-only tree comparison.
//!
//! The comparison algorithm + result types live in
//! `blit_core::check`. This module owns clap-arg handling,
//! filter construction (via `crate::transfers`), the
//! `spawn_blocking` lift, the JSON / text presenters, and the
//! exit-code policy:
//!   - 0 = identical
//!   - 1 = differences found
//!   - 2 = errors: something could not be compared — a file, or an entry
//!     either walk could not read (check-unread-dir-silent)

use std::path::PathBuf;
use std::process::ExitCode;

use blit_core::check::{compare_trees, CheckResult};
use blit_core::transfers::filter::{self, FilterInputs};
use eyre::{bail, Context, Result};

use crate::cli::CheckArgs;

pub async fn run_check(args: &CheckArgs) -> Result<ExitCode> {
    let src = PathBuf::from(&args.source);
    let dst = PathBuf::from(&args.destination);
    // TREE_FIDELITY D3 (`tf-5m`, ledger F107): each operand is there as it
    // was typed, as `copy` reads it — a link typed as itself is there,
    // wherever it leads, to nothing too; typed with a `/` after it, what it
    // points to. The source refused in the words every route refuses it in
    // (`tf-5j`).
    crate::transfers::refuse_a_source_not_as_typed(&src)?;
    if blit_core::rooted::RootLink::as_typed(&dst)
        .not_there(&dst)
        .is_some()
    {
        bail!("destination path does not exist: {}", dst.display());
    }

    // EXCLUDE_CASE_MATCHING slice 3b (AC-12): pattern files, read as the
    // transfer verbs read them, into the same lists as the typed patterns.
    let mut exclude = args.exclude.clone();
    let mut include = args.include.clone();
    exclude.extend(crate::transfers::read_pattern_files(&args.exclude_from).await?);
    include.extend(crate::transfers::read_pattern_files(&args.include_from).await?);

    // audit-19: an absolute `--exclude` under the source is made
    // relative; one that cannot match anything is named, once.
    // cr-g3fix4-1: so is one naming an entry stored under several names.
    let resolved = filter::resolve_excludes(&exclude, Some(&src));
    for pattern in &resolved.unmatchable {
        eprintln!(
            "blit: --exclude '{pattern}' cannot match anything under {}",
            src.display()
        );
    }
    for (pattern, patterns) in &resolved.expanded {
        eprintln!("{}", filter::shared_entry_note(pattern, patterns));
    }

    // Build filter via the same chokepoint that copy/mirror/move use, so
    // `blit check --exclude '*.tmp'` matches `blit copy --exclude '*.tmp'`.
    let filter = filter::build(&FilterInputs {
        include: &include,
        exclude: &exclude,
        files_from: args.files_from.as_ref(),
        files_from_read: None,
        retry_only: None,
        retry_left: false,
        retry_only_raw: None,
        source_root: Some(&src),
        ignore_case: args.ignore_case,
        min_size: args.min_size.as_deref(),
        max_size: args.max_size.as_deref(),
        min_age: args.min_age.as_deref(),
        max_age: args.max_age.as_deref(),
        // cr-ecm5-3: the resolution just reported on, not another one.
        resolved: Some(&resolved),
        retry_unread: None,
        retry_unread_raw: None,
        retry_directories: None,
        retry_directories_raw: None,
    })?;

    let use_checksum = args.checksum;
    let one_way = args.one_way;
    let json = args.json;

    let result = tokio::task::spawn_blocking(move || {
        compare_trees(&src, &dst, use_checksum, one_way, filter)
    })
    .await
    .context("check task panicked")??;

    if json {
        outln!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        print_result(&result, one_way);
    }

    if !result.errors.is_empty() {
        Ok(ExitCode::from(2))
    } else if !result.differing.is_empty()
        || !result.missing_on_dest.is_empty()
        || (!one_way && !result.missing_on_src.is_empty())
    {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn print_result(result: &CheckResult, one_way: bool) {
    let total_diffs = result.differing.len()
        + result.missing_on_dest.len()
        + if one_way {
            0
        } else {
            result.missing_on_src.len()
        };

    if total_diffs == 0 && result.errors.is_empty() {
        outln!(
            "Check complete: {} files match, no differences found.",
            result.matching
        );
        return;
    }

    // check-unread-dir-silent: a check that could not compare something
    // says so first — never that it found no differences.
    if result.errors.is_empty() {
        outln!(
            "Check complete: {} matching, {} difference(s) found.",
            result.matching,
            total_diffs
        );
    } else {
        outln!(
            "Check incomplete: {} matching, {} difference(s) found, {} could not be compared.",
            result.matching,
            total_diffs,
            result.errors.len()
        );
    }

    if !result.differing.is_empty() {
        outln!("\nDiffering ({}):", result.differing.len());
        for entry in &result.differing {
            outln!("  * {} ({})", entry.path, entry.reason);
        }
    }
    if !result.missing_on_dest.is_empty() {
        outln!(
            "\nMissing on destination ({}):",
            result.missing_on_dest.len()
        );
        for path in &result.missing_on_dest {
            outln!("  + {path}");
        }
    }
    if !one_way && !result.missing_on_src.is_empty() {
        outln!("\nMissing on source ({}):", result.missing_on_src.len());
        for path in &result.missing_on_src {
            outln!("  - {path}");
        }
    }
    if !result.errors.is_empty() {
        outln!("\nErrors ({}):", result.errors.len());
        for (path, err) in &result.errors {
            outln!("  ! {path}: {err}");
        }
    }
}
