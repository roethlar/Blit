//! LIST_JOBS rules 8, 10, 11 ("What the user is shown", "Saving is not
//! running"): a command given a list resolves it on this machine, SAVES A JOB
//! of what it resolved to, and copies nothing — unless `--now`. What the user
//! is shown, always and in this order: what the list became; what happened
//! (`Saved as job NAME. Nothing has been copied yet.`, `… Running it now:`
//! and the transfer's own report, or `… Not run.`); what to do next (`Run
//! it: blit jobs run NAME`, `Saved jobs: blit jobs list`). `--json` carries
//! the same as fields.
//!
//! The run itself, with `--now`, is the saved job run as `blit jobs run NAME`
//! runs it (`main::run_list`).

use std::path::{Path, PathBuf};

use blit_core::endpoints::{parse_transfer_endpoint, Endpoint};
use blit_core::job_record::{self, JobFile, JobSpec, NoteChange, Saved, SavedJobs};
use blit_core::list_jobs::{
    resolve, Entry, Report, Resolution, ResolveError, ResolveRequest, SkipReason, Was,
};
use eyre::{Context, Result};

use crate::cli::TransferArgs;

/// The two local ends of a command with a list (the only route a list is
/// taken on, refused otherwise before this), and where the destination lies
/// below the source when it lies there.
pub(crate) fn local_ends(args: &TransferArgs) -> Result<(PathBuf, PathBuf, Option<PathBuf>)> {
    let source = parse_transfer_endpoint(&args.source)?;
    let raw_destination = parse_transfer_endpoint(&args.destination)?;
    let nested = args.destination_nested.unwrap_or_else(|| {
        blit_core::transfers::resolution::destination_nests(
            &args.source,
            &args.destination,
            &raw_destination,
        )
    });
    let destination =
        blit_core::transfers::resolution::resolve_destination_as(nested, &source, raw_destination);
    let (Endpoint::Local(src), Endpoint::Local(dst)) = (source, destination) else {
        return Err(eyre::Report::new(
            blit_core::transfer_session::ListLinesRefusal,
        ));
    };
    // TREE_FIDELITY D3 (`tf-5e`): there as typed — a link to nothing, typed
    // with nothing after its name, is there: it is the source.
    if !blit_core::rooted::RootLink::as_typed(&src).there(&src) {
        eyre::bail!("source path does not exist: {}", src.display());
    }
    let within =
        blit_core::transfers::resolution::validate_local_transfer_roots(&src, &dst, false)?;
    Ok((src, dst, within))
}

/// The list at `list`, read once, resolved beneath `src` (off the async
/// runtime's workers: it reads the disk).
pub(crate) async fn resolved(
    list: &Path,
    src: &Path,
    within: Option<PathBuf>,
) -> Result<Resolution> {
    let (list, src) = (list.to_path_buf(), src.to_path_buf());
    tokio::task::spawn_blocking(move || -> Result<Resolution> {
        let bytes = std::fs::read(&list)
            .with_context(|| format!("reading the list {}", blit_core::shown::path(&list)))?;
        let name = list.display().to_string();
        resolve(&ResolveRequest {
            list: &bytes,
            list_name: &name,
            source: &src,
            destination_within: within.as_deref(),
        })
        .map_err(|error| match error {
            ResolveError::List(refusal) => {
                eyre::eyre!("the list {}: {refusal}", blit_core::shown::path(&list))
            }
            ResolveError::Source(error) => eyre::eyre!(
                "the list {} cannot be resolved: the source {} could not be read: {error}",
                blit_core::shown::path(&list),
                blit_core::shown::path(&src)
            ),
        })
    })
    .await
    .context("resolving the list")?
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What the list became, for people (rule 11's first part): how many lines
/// were read and the entries made; every folder entry by its path; and what
/// was not made an entry — the skipped lines, each with its number and why
/// (a count only, when the question of rule 10 is to be asked), and how many
/// lines were duplicates or inside a listed folder (`-v` names those, and
/// each file entry). Each list it names is bounded, and says so when cut.
pub(crate) fn became(resolution: &Resolution, asking: bool, verbose: bool) -> Vec<String> {
    let report = &resolution.report;
    let count = |was: Was| {
        resolution
            .entries
            .iter()
            .filter(|entry| entry.was == was)
            .count() as u64
    };
    let (folders, files, links) = (count(Was::Folder), count(Was::File), count(Was::Link));
    let mut kinds = Vec::new();
    for (n, one, many) in [
        (folders, "folder", "folders"),
        (files, "file", "files"),
        (links, "link", "links"),
    ] {
        if n > 0 {
            kinds.push(plural(n, one, many));
        }
    }
    let mut parts = vec![format!(
        "{}{}",
        plural(resolution.entries.len() as u64, "entry", "entries"),
        if kinds.is_empty() {
            String::new()
        } else {
            format!(" ({})", kinds.join(", "))
        }
    )];
    parts.push(format!(
        "{} skipped",
        plural(report.skipped, "line", "lines")
    ));
    for (n, one, many) in [
        (report.duplicates, "duplicate", "duplicates"),
        (
            report.covered,
            "inside a listed folder",
            "inside a listed folder",
        ),
        (report.comments, "comment", "comments"),
        (report.empty, "empty", "empty"),
    ] {
        if n > 0 {
            parts.push(plural(n, one, many));
        }
    }
    let mut lines = vec![format!(
        "The list {} ({}): {}.",
        crate::jobs::shown_text(&report.list),
        plural(report.lines, "line", "lines"),
        parts.join("; ")
    )];
    match report.source_is_one {
        Some(Was::File) => lines.push(
            "  The source is one file: only a line naming it (its name, `.`, or its full path) \
             is an entry."
                .into(),
        ),
        Some(Was::Link) => lines.push(
            "  The source is one link, typed with nothing after its name: the link itself. \
             Only a line naming it (its name, `.`, or its full path) is an entry; typed with \
             a `/` after its name, the source is what the link points to."
                .into(),
        ),
        Some(Was::Folder) | None => {}
    }
    let mut shown = 0usize;
    for entry in &resolution.entries {
        let said = match entry.was {
            Was::Folder => format!(
                "  folder {} (and everything in it, as it stands when the job runs)",
                entry.shown()
            ),
            Was::File if verbose => format!("  file {}", entry.shown()),
            Was::Link if verbose => format!("  link {}", entry.shown()),
            _ => continue,
        };
        if shown == blit_core::list_jobs::resolve::KEPT {
            lines.push("  … and more entries (the saved job holds them all)".into());
            break;
        }
        shown += 1;
        lines.push(said);
    }
    if !asking {
        lines.extend(skipped(report));
    }
    if verbose {
        for (what, numbers, count) in [
            (
                "duplicate of an earlier line",
                &report.duplicate_lines,
                report.duplicates,
            ),
            (
                "inside a listed folder",
                &report.covered_lines,
                report.covered,
            ),
        ] {
            if numbers.is_empty() {
                continue;
            }
            let listed: Vec<String> = numbers.iter().map(u64::to_string).collect();
            let more = count - numbers.len() as u64;
            lines.push(format!(
                "  {what}: line{} {}{}",
                if numbers.len() == 1 { "" } else { "s" },
                listed.join(", "),
                if more > 0 {
                    format!(" … and {more} more")
                } else {
                    String::new()
                }
            ));
        }
    }
    lines
}

/// The skipped lines, each with its number and why — the first of them, and
/// how many more.
pub(crate) fn skipped(report: &Report) -> Vec<String> {
    let mut lines: Vec<String> = report
        .skipped_lines
        .iter()
        .map(|skipped| {
            format!(
                "  skipped: line {} `{}`: {}",
                skipped.line,
                crate::jobs::shown_text(&skipped.text),
                skipped.reason.said()
            )
        })
        .collect();
    if report.skipped_cut() > 0 {
        lines.push(format!(
            "  … and {} more skipped (counted, not listed)",
            report.skipped_cut()
        ));
    }
    lines
}

/// What happened to the job, for `--json` (rule 11): what the list became,
/// each skipped line with its number and the kind of its reason (the list
/// kept bounded, and said so when cut) — `list`; and the job: that it was
/// saved, its name, whether it ran and the commands that run and list it —
/// `job`. A command that runs it prints these two inside the run's own one
/// document ([`into_the_runs_document`]); one that does not, as a document
/// of their own. Either way standard output holds ONE JSON value.
pub(crate) fn document(
    resolution: &Resolution,
    name: &str,
    replaced: bool,
    ran: bool,
) -> serde_json::Value {
    serde_json::json!({
        "list": list_facts(resolution),
        "job": {
            "saved": true,
            "name": name,
            "replaced": replaced,
            "ran": ran,
            "run_it": format!("blit jobs run {name}"),
            "saved_jobs": "blit jobs list",
        },
    })
}

/// The list's and the job's fields ([`document`]) put into the run's own
/// `--json` document, beside what the run says of itself.
pub(crate) fn into_the_runs_document(
    run: &mut serde_json::Value,
    list_and_job: Option<&serde_json::Value>,
) {
    let (Some(run), Some(serde_json::Value::Object(given))) = (run.as_object_mut(), list_and_job)
    else {
        return;
    };
    for (field, value) in given {
        run.insert(field.clone(), value.clone());
    }
}

/// What the list became, as fields (`--json`): its counts, and each skipped
/// line with its number, its text and the kind of its reason — kept bounded,
/// and said so when cut.
pub(crate) fn list_facts(resolution: &Resolution) -> serde_json::Value {
    let report = &resolution.report;
    let count = |was: Was| {
        resolution
            .entries
            .iter()
            .filter(|entry: &&Entry| entry.was == was)
            .count()
    };
    serde_json::json!({
            "file": report.list,
            "lines": report.lines,
            "entries": resolution.entries.len(),
            "folders": count(Was::Folder),
            "files": count(Was::File),
            "links": count(Was::Link),
            "duplicates": report.duplicates,
            "inside_a_listed_folder": report.covered,
            "comments": report.comments,
            "empty": report.empty,
            "skipped": report.skipped,
            "skipped_lines": report.skipped_lines.iter().map(|skipped| {
                let mut line = serde_json::json!({
                    "line": skipped.line,
                    "text": skipped.text,
                    "reason": skipped.reason.word(),
                });
                match skipped.reason {
                    SkipReason::NotCarried(kind) => line["not_carried"] = kind.word().into(),
                    SkipReason::NotLookedAt(kind) => line["error"] = format!("{kind:?}").into(),
                    _ => {}
                }
                line
            }).collect::<Vec<_>>(),
            "skipped_cut": report.skipped_cut() > 0,
            "source_is_one": report.source_is_one.map(|was| was.word()),
    })
}

/// LIST_JOBS rules 8, 9: save `spec` — as `name` when one was given
/// (`--save NAME` replaces the job of that name, which stood until now), or
/// under the verb and the local time, reserved as it is saved — and say what
/// became of its note. The name it was saved under.
pub(crate) async fn save(
    config_dir: &Path,
    name: Option<&str>,
    verb: &str,
    spec: JobSpec,
    note: NoteChange,
) -> Result<(String, Saved)> {
    let saved = SavedJobs::new(crate::run_log::saved_dir(config_dir));
    let (name, verb) = (name.map(str::to_string), verb.to_string());
    tokio::task::spawn_blocking(move || match name {
        Some(name) => match saved.save(&name, &spec, note) {
            Ok(done) => Ok((name, done)),
            Err(error) => Err(eyre::eyre!("saving the job {name}: {error}")),
        },
        None => saved
            .save_new(
                &job_record::generated_name(&verb, chrono::Local::now()),
                &spec,
                note,
            )
            .map_err(|error| eyre::eyre!("saving the job: {error}")),
    })
    .await
    .context("saving the job")?
}

/// `--export FILE` with a list: the saved job, as its own file.
pub(crate) async fn export(config_dir: &Path, name: &str, file: &Path) -> Result<()> {
    let saved = SavedJobs::new(crate::run_log::saved_dir(config_dir));
    let (name, file) = (name.to_string(), file.to_path_buf());
    tokio::task::spawn_blocking(move || -> Result<()> {
        let job: JobFile = saved.load(&name)?;
        job_record::write_document(&file, &job)
            .map_err(|error| eyre::eyre!("writing {}: {error}", file.display()))
    })
    .await
    .context("exporting the job")?
}
