//! Filter assembly for transfer + check verbs.
//!
//! Moved from `crates/blit-cli/src/transfers/mod.rs` in A.0.
//! Pre-A.0 the struct had a `from_transfer(&TransferArgs)`
//! constructor — that's now in the CLI as inline field-by-field
//! construction (orphan rule prevents the impl living here:
//! the library can't `impl FilterInputs` for `&TransferArgs` because
//! `TransferArgs` lives in blit-cli). Callers explicitly fill the
//! struct, which is also the shape any front-end's transfer-options
//! modal will use.

use crate::fs_enum::{
    bracket_class_len, exclude_rule, normalize_separators, parse_duration, parse_size,
    typed_exclude_dialect, FileFilter,
};
use eyre::{eyre, Context, Result};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Common shape of the filter inputs across commands. Both
/// `TransferArgs` (copy/mirror/move) and `CheckArgs` (check)
/// populate this with their respective field aliases. The single
/// [`build`] helper consumes it so all commands route through
/// identical filter semantics.
pub struct FilterInputs<'a> {
    pub include: &'a [String],
    pub exclude: &'a [String],
    pub files_from: Option<&'a PathBuf>,
    /// cr-ecm6-4: the list's content, when the caller has read the file
    /// already — `Ok` the text, `Err` why it could not be read. Then THAT
    /// is the list, and `files_from` is not opened again: a front end
    /// reads the list once, before it asks anything, for the job's record
    /// (review cr-jl5-1), and the run must use what the record holds. Read
    /// again when the filter was built, after the question, a list changed
    /// meanwhile from `first.txt` to `second.txt` made the mirror copy
    /// `second.txt` while its saved job replayed `first.txt`. `None`: the
    /// file named by `files_from` is read here.
    pub files_from_read: Option<std::result::Result<&'a str, &'a str>>,
    /// ssc-6: an in-memory exact-path set (the previous pass's failed
    /// files) that overrides `files_from` for a retry pass. Never set by
    /// a CLI flag — the orchestrator threads it between passes.
    pub retry_only: Option<&'a std::collections::HashSet<PathBuf>>,
    /// JOB_LOGS review cr-jl4fix1-2: retry entries named by their exact
    /// bytes (`/`-separated) — names that are not UTF-8 — kept as bytes so
    /// any host can send them; only a host that holds such names turns them
    /// into its own paths.
    pub retry_only_raw: Option<&'a std::collections::HashSet<Vec<u8>>>,
    /// cr-r49-1: the entries of `retry_only` (by text) and `retry_only_raw`
    /// (by bytes) that are an entry the run's scan could not read — read
    /// again by the run's own rules (`FileFilter.files_from_unread`), every
    /// other the exact path it is. Never set by a CLI flag.
    pub retry_unread: Option<&'a std::collections::HashSet<PathBuf>>,
    pub retry_unread_raw: Option<&'a std::collections::HashSet<Vec<u8>>>,
    /// TREE_FIDELITY D7 (slice 3): the entries of `retry_only` (by text)
    /// and `retry_only_raw` (by bytes) that are a directory's entry the run
    /// could not make — asked for as the directory it is
    /// (`FileFilter.files_from_directories`). Never set by a CLI flag.
    pub retry_directories: Option<&'a std::collections::HashSet<PathBuf>>,
    pub retry_directories_raw: Option<&'a std::collections::HashSet<Vec<u8>>>,
    /// cr-ecm12-2: the retry's paths are those at which this run left its
    /// own incomplete copy (`FileFilter.files_from_left`).
    pub retry_left: bool,
    /// audit-19: the source root when the source is local. An absolute
    /// `--exclude` under it is made source-relative before use (see
    /// [`resolve_excludes`]); `None` for a remote source, where no
    /// absolute pattern can match.
    pub source_root: Option<&'a Path>,
    /// EXCLUDE_CASE_MATCHING (D-2026-11-20-1): `--ignore-case` — every
    /// `include` and `exclude` pattern ignores case, on the source walk and
    /// in a mirror's deletion scope alike. Never the `files_from` list.
    pub ignore_case: bool,
    pub min_size: Option<&'a str>,
    pub max_size: Option<&'a str>,
    pub min_age: Option<&'a str>,
    pub max_age: Option<&'a str>,
    /// cr-ecm5-3: what `exclude` resolved to, when the caller has resolved
    /// it already ([`resolve_excludes`]) — then THAT is the filter, and
    /// nothing here reads the disk for it again. `None`: resolved on the
    /// spot, from `exclude` and `source_root`.
    ///
    /// A front end resolves once, before it warns or asks anything, and
    /// hands the same result to every use: resolving again at dispatch,
    /// after the question, could give another answer than the one shown.
    /// An absolute exclude through a source alias was displayed as
    /// `first/Keep`; the alias changed while the question was open, and
    /// the confirmed mirror copied `first/Keep`.
    pub resolved: Option<&'a ResolvedExcludes>,
}

/// The names of `inputs`' `--files-from` list, `None` when there is no
/// list: from the content the caller read already when it gave it
/// (cr-ecm6-4), else from the file. A list the caller could not read is
/// the same error the file would give, and the file is not tried again.
fn listed_names(inputs: &FilterInputs<'_>) -> Result<Option<std::collections::HashSet<PathBuf>>> {
    match (inputs.files_from_read, inputs.files_from) {
        (Some(Ok(text)), _) => Ok(Some(FileFilter::files_from_text(text))),
        (Some(Err(why)), _) => Err(eyre!("opening files-from list {why}")),
        (None, Some(path)) => Ok(Some(FileFilter::load_files_from(path)?)),
        (None, None) => Ok(None),
    }
}

/// cr-ecm7-1: the lines of a list of names, told apart — the ones that
/// ARE a relative path of names, and the ones that are not (`/abs`,
/// `../x`, `./x`), as written and in order.
///
/// A name reaches a peer by its COMPONENTS, joined with `/`
/// ([`crate::path_posix::relative_path_to_posix`]). It went as the text
/// this host writes a path in: a Windows `sub\name.txt`, a file in a
/// folder there, reached a Linux peer as ONE name. That is a name a Linux
/// file can have, and under a name list its deletion planner took the
/// unrelated destination file called exactly that for the one listed.
///
/// A line of the other kind names no entry on any host — a walk gives no
/// such path. It is kept APART from the names, here and on the wire, so
/// that no host's path parser reads it as one; and it is kept at all
/// because the source reports each as a listed name it did not find, as
/// it does a name whose file is gone — on every route alike.
///
/// cr-ecm8-3: a line holding a NUL is of that kind too. No entry's name
/// holds one, and a receiver refuses a NAME that does — the whole list
/// with it. Sent among the names, one such line turned a run that
/// reports the line and copies the rest (between two local folders) into
/// one that copies nothing (through a daemon).
fn split_listed(listed: &std::collections::HashSet<PathBuf>) -> (Vec<&PathBuf>, Vec<String>) {
    let (mut names, mut unnamed) = (Vec::new(), Vec::new());
    for line in listed {
        let mut components = line.components().peekable();
        // cr-ecm11-1: the empty path is no line of a list — a blank line
        // is skipped where a list is read — and is a retry's mark for the
        // source itself. It stays with the names: it is asked for.
        let names_an_entry = line.as_os_str().is_empty()
            || (components.peek().is_some()
                && components.all(|c| matches!(c, std::path::Component::Normal(_)))
                && !crate::fs_enum::match_bytes(line.as_os_str()).contains(&0));
        if names_an_entry {
            names.push(line);
        } else {
            unnamed.push(line.to_string_lossy().into_owned());
        }
    }
    unnamed.sort();
    unnamed.dedup();
    (names, unnamed)
}

/// The exclude patterns `inputs` describe — the ones a filter applies, and
/// apart from them the ones that cannot match anything
/// ([`ResolvedExcludes::unmatchable`]), which no filter holds: the
/// caller's own resolution when it gave one (cr-ecm5-3), else resolved
/// here.
fn resolved_patterns(inputs: &FilterInputs<'_>) -> (Vec<String>, Vec<String>) {
    match inputs.resolved {
        Some(resolved) => (resolved.patterns.clone(), resolved.unmatchable.clone()),
        None => {
            let resolved = resolve_excludes(inputs.exclude, inputs.source_root);
            (resolved.patterns, resolved.unmatchable)
        }
    }
}

/// cr-ecm8-1: an exclude that cannot match anything is in no filter, and
/// is still held to what every pattern is — text that can be read as a
/// glob. One that cannot refuses the command, as it did while such a
/// pattern sat among the others.
fn refuse_unreadable(unmatchable: Vec<String>, ignore_case: bool) -> Result<()> {
    if unmatchable.is_empty() {
        return Ok(());
    }
    let mut probe = FileFilter::default();
    probe.exclude_files = unmatchable;
    probe.ignore_case = ignore_case;
    probe
        .validate_globs()
        .map_err(|msg| eyre!("invalid filter pattern: {msg}"))
}

/// Build a `FileFilter` from filter inputs. Used by every command
/// (copy/mirror/move/check) so filter behavior is identical
/// regardless of which CLI verb invoked it. The transfer-side
/// helper — not the leaf code — is what calculates the filter.
///
/// Validates glob patterns at construction time and surfaces
/// malformed globs with a `--include`/`--exclude` pointer (R58-F12).
pub fn build(inputs: &FilterInputs<'_>) -> Result<FileFilter> {
    let mut filter = FileFilter::default();
    // cr-ecm6-1: in the one form an include has — the form a peer is
    // sent — so that this filter and the peer's read the same pattern.
    filter.include_files = wire_includes(inputs.include, cfg!(windows));
    let (patterns, unmatchable) = resolved_patterns(inputs);
    filter.exclude_files = patterns;
    filter.ignore_case = inputs.ignore_case;
    refuse_unreadable(unmatchable, inputs.ignore_case)?;
    if let Some(s) = inputs.min_size {
        filter.min_size = Some(parse_size(s).with_context(|| format!("--min-size {s}"))?);
    }
    if let Some(s) = inputs.max_size {
        filter.max_size = Some(parse_size(s).with_context(|| format!("--max-size {s}"))?);
    }
    if let Some(s) = inputs.min_age {
        filter.min_age = Some(parse_duration(s).with_context(|| format!("--min-age {s}"))?);
    }
    if let Some(s) = inputs.max_age {
        filter.max_age = Some(parse_duration(s).with_context(|| format!("--max-age {s}"))?);
    }
    if filter.min_age.is_some() || filter.max_age.is_some() {
        // Captured once per command invocation — calculated by transfer-side
        // helper, not by leaf code each time `allows_entry` is called.
        filter.reference_time = Some(SystemTime::now());
    }
    // cr-ecm7-1: in the one form a list has — the names, and apart from
    // them the lines that name nothing — here as at a peer.
    for listed in [listed_names(inputs)?.as_ref(), inputs.retry_only]
        .into_iter()
        .flatten()
    {
        let (names, unnamed) = split_listed(listed);
        filter.files_from = Some(names.into_iter().cloned().collect());
        filter.files_from_unnamed = unnamed;
    }
    // cr-ecm12-1: a retry's list is of exact paths.
    filter.files_from_exact = inputs.retry_only.is_some() || inputs.retry_only_raw.is_some();
    // cr-ecm12-2: and of what.
    filter.files_from_left = inputs.retry_left;
    if let Some(raw) = inputs.retry_only_raw {
        let listed = filter.files_from.get_or_insert_with(Default::default);
        listed.extend(raw.iter().filter_map(|raw| {
            crate::raw_name::path_from_received_raw(
                raw,
                crate::raw_name::destination_can_store_raw_names(),
            )
        }));
    }
    // cr-r49-1: and which of them the run's scan could not read — each
    // listed too, whatever list held it.
    if filter.files_from_exact {
        let unread: std::collections::HashSet<PathBuf> = inputs
            .retry_unread
            .into_iter()
            .flatten()
            .cloned()
            .chain(
                inputs
                    .retry_unread_raw
                    .into_iter()
                    .flatten()
                    .filter_map(|raw| {
                        crate::raw_name::path_from_received_raw(
                            raw,
                            crate::raw_name::destination_can_store_raw_names(),
                        )
                    }),
            )
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if !unread.is_empty() {
            filter
                .files_from
                .get_or_insert_with(Default::default)
                .extend(unread.iter().cloned());
        }
        filter.files_from_unread = unread;
        // TREE_FIDELITY D7 (slice 3): and which of them are a directory's
        // entry that failed — each listed too.
        let directories: std::collections::HashSet<PathBuf> = inputs
            .retry_directories
            .into_iter()
            .flatten()
            .cloned()
            .chain(
                inputs
                    .retry_directories_raw
                    .into_iter()
                    .flatten()
                    .filter_map(|raw| {
                        crate::raw_name::path_from_received_raw(
                            raw,
                            crate::raw_name::destination_can_store_raw_names(),
                        )
                    }),
            )
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if !directories.is_empty() {
            filter
                .files_from
                .get_or_insert_with(Default::default)
                .extend(directories.iter().cloned());
        }
        filter.files_from_directories = (!directories.is_empty()).then(|| Box::new(directories));
    }
    // R58-F12: validate glob patterns at filter-construction
    // time. The runtime build_globset silently drops invalid
    // patterns (which is OK as a defense-in-depth fallback for
    // corrupted profiles), but at this layer we want to reject
    // malformed globs up front with a pointer to the bad
    // pattern. Operation-spec normalization already validates on
    // the remote-pull path; this closes the symmetry gap for
    // local / push paths.
    filter
        .validate_globs()
        .map_err(|msg| eyre!("invalid filter pattern: {msg}"))?;
    Ok(filter)
}

/// EXCLUDE_CASE_MATCHING (AC-3, AC-5, AC-9): the note a front end shows
/// when a run's patterns are read exactly as typed and nobody said so —
/// one fixed sentence, the plain rule and nothing else (owner ruling
/// 2026-11-27, "fixed sentence only"):
///
/// `patterns match exactly as typed; capital letters matter (--ignore-case ignores them)`
///
/// `Some` when at least one pattern the run's filter applies holds a letter
/// that has another case ([`crate::case_fold::holds_a_cased_letter`]):
/// an exclude as `resolved` holds it — so one that can match nothing is in
/// no filter and does not count, and an absolute one counts by what it
/// names below the source, never by the source's own path — or an
/// `include`. `None` otherwise. Read off the patterns' text alone: no
/// filter is asked about any name.
///
/// WHEN to show it is the front end's: not with a case mode stated, not
/// when a list of names overrides the patterns, and not when the operator
/// has waived the question.
pub fn case_note(resolved: &ResolvedExcludes, include: &[String]) -> Option<&'static str> {
    resolved
        .patterns
        .iter()
        .chain(include)
        .any(|pattern| crate::case_fold::holds_a_cased_letter(pattern))
        .then_some(CASE_NOTE)
}

/// What [`case_note`] says.
const CASE_NOTE: &str =
    "patterns match exactly as typed; capital letters matter (--ignore-case ignores them)";

/// Everything about a filter that can be refused from the command's own
/// words, checked without building it: the patterns, exactly as [`build`]
/// and [`build_spec`] validate them (the same resolved excludes, the same
/// case mode), and the sizes and ages. It reads no list file.
///
/// EXCLUDE_CASE_MATCHING slice 1b (AC-10): a front end calls this BEFORE
/// it warns, asks or announces anything. The filter itself is built when
/// the route is dispatched, which is after a mirror's question — so a
/// pattern that could not be used was refused only once the operator had
/// agreed to the deletion, or, with nobody to answer, never: the run said
/// "Aborted." and exited 0.
pub fn validate(inputs: &FilterInputs<'_>) -> Result<()> {
    let mut probe = FileFilter::default();
    probe.include_files = wire_includes(inputs.include, cfg!(windows));
    let (patterns, unmatchable) = resolved_patterns(inputs);
    probe.exclude_files = patterns;
    probe.ignore_case = inputs.ignore_case;
    probe
        .validate_globs()
        .map_err(|msg| eyre!("invalid filter pattern: {msg}"))?;
    refuse_unreadable(unmatchable, inputs.ignore_case)?;
    for (flag, size) in [
        ("--min-size", inputs.min_size),
        ("--max-size", inputs.max_size),
    ] {
        if let Some(s) = size {
            parse_size(s).with_context(|| format!("{flag} {s}"))?;
        }
    }
    for (flag, age) in [("--min-age", inputs.min_age), ("--max-age", inputs.max_age)] {
        if let Some(s) = age {
            parse_duration(s).with_context(|| format!("{flag} {s}"))?;
        }
    }
    Ok(())
}

/// Build the wire-side `FilterSpec` proto message from the same
/// filter inputs. Used by the remote push path so the daemon
/// enforces the same filter the CLI would have applied locally.
/// `--files-from` is read here and shipped expanded so the daemon
/// doesn't have to reach back into the client's filesystem.
pub fn build_spec(inputs: &FilterInputs<'_>) -> Result<crate::generated::FilterSpec> {
    use crate::generated::FilterSpec;
    let (patterns, unmatchable) = resolved_patterns(inputs);
    refuse_unreadable(unmatchable, inputs.ignore_case)?;
    let mut spec = FilterSpec {
        // cr-ecm3-3: in the dialect every peer reads alike, as the
        // excludes below already are.
        include: wire_includes(inputs.include, cfg!(windows)),
        // audit-19: relativized HERE, before the spec leaves this host —
        // the peer that applies it never knows this side's source root.
        // cr-ecm8-1: and never a pattern that cannot match anything here.
        exclude: patterns,
        min_size: None,
        max_size: None,
        min_age_secs: None,
        max_age_secs: None,
        files_from: Vec::new(),
        files_from_raw: Vec::new(),
        files_from_unnamed: Vec::new(),
        files_from_root: false,
        // cr-ecm12-1: a retry's list is of exact paths.
        files_from_exact: inputs.retry_only.is_some() || inputs.retry_only_raw.is_some(),
        // cr-ecm12-2: and of what.
        files_from_left: inputs.retry_left,
        // EXCLUDE_CASE_MATCHING slice 3 (contract 9): the case mode goes
        // with the patterns, so the peer reads them as this side does.
        ignore_case: inputs.ignore_case,
        // cr-ecm4-2: a list is in force even when it holds no name.
        files_from_set: inputs.files_from.is_some()
            || inputs.files_from_read.is_some()
            || inputs.retry_only.is_some()
            || inputs.retry_only_raw.is_some(),
        files_from_unread: Vec::new(),
        files_from_unread_raw: Vec::new(),
        files_from_directories: Vec::new(),
        files_from_directories_raw: Vec::new(),
        retry_places: Vec::new(),
    };
    // cr-r49-1: which of a retry's entries its run's scan could not read,
    // named as the list names them (each is in the list too).
    if spec.files_from_exact {
        let mut unread: Vec<String> = inputs
            .retry_unread
            .into_iter()
            .flatten()
            .filter(|path| {
                !path.as_os_str().is_empty() && crate::raw_name::raw_relative_bytes(path).is_none()
            })
            .map(|path| crate::path_posix::relative_path_to_posix(path))
            .collect();
        unread.sort();
        unread.dedup();
        spec.files_from_unread = unread;
        let mut unread_raw: Vec<Vec<u8>> = inputs
            .retry_unread
            .into_iter()
            .flatten()
            .filter_map(|path| crate::raw_name::raw_relative_bytes(path))
            .chain(inputs.retry_unread_raw.into_iter().flatten().cloned())
            .collect();
        unread_raw.sort();
        unread_raw.dedup();
        spec.files_from_unread_raw = unread_raw;
        // TREE_FIDELITY D7 (slice 3): and which are a directory's entry
        // that failed, named the same way.
        let mut directories: Vec<String> = inputs
            .retry_directories
            .into_iter()
            .flatten()
            .filter(|path| {
                !path.as_os_str().is_empty() && crate::raw_name::raw_relative_bytes(path).is_none()
            })
            .map(|path| crate::path_posix::relative_path_to_posix(path))
            .collect();
        directories.sort();
        directories.dedup();
        spec.files_from_directories = directories;
        let mut directories_raw: Vec<Vec<u8>> = inputs
            .retry_directories
            .into_iter()
            .flatten()
            .filter_map(|path| crate::raw_name::raw_relative_bytes(path))
            .chain(inputs.retry_directories_raw.into_iter().flatten().cloned())
            .collect();
        directories_raw.sort();
        directories_raw.dedup();
        spec.files_from_directories_raw = directories_raw;
    }
    if let Some(s) = inputs.min_size {
        spec.min_size = Some(parse_size(s).with_context(|| format!("--min-size {s}"))?);
    }
    if let Some(s) = inputs.max_size {
        spec.max_size = Some(parse_size(s).with_context(|| format!("--max-size {s}"))?);
    }
    if let Some(s) = inputs.min_age {
        spec.min_age_secs = Some(
            parse_duration(s)
                .with_context(|| format!("--min-age {s}"))?
                .as_secs(),
        );
    }
    if let Some(s) = inputs.max_age {
        spec.max_age_secs = Some(
            parse_duration(s)
                .with_context(|| format!("--max-age {s}"))?
                .as_secs(),
        );
    }
    // cr-ecm7-1: a retry's list replaces the list it retries from.
    for listed in [listed_names(inputs)?.as_ref(), inputs.retry_only]
        .into_iter()
        .flatten()
    {
        let (names, unnamed) = split_listed(listed);
        // JOB_LOGS review cr-jl4-2: a name that is not UTF-8 travels as its
        // exact bytes; its lossy text would name no file at the origin.
        let mut entries: Vec<String> = Vec::new();
        let mut raw_entries: Vec<Vec<u8>> = Vec::new();
        for path in names {
            // cr-ecm11-1: the mark for the source itself has a field of
            // its own; among the names it would be an empty one, which a
            // receiver refuses.
            if path.as_os_str().is_empty() {
                spec.files_from_root = true;
                continue;
            }
            match crate::raw_name::raw_relative_bytes(path) {
                Some(raw) => raw_entries.push(raw),
                None => entries.push(crate::path_posix::relative_path_to_posix(path)),
            }
        }
        entries.sort();
        entries.dedup();
        spec.files_from = entries;
        spec.files_from_raw = raw_entries;
        spec.files_from_unnamed = unnamed;
    }
    if let Some(raw) = inputs.retry_only_raw {
        spec.files_from_raw.extend(raw.iter().cloned());
    }
    spec.files_from_raw.sort();
    spec.files_from_raw.dedup();
    // review otp-10a F8: validate the globs at construction time, like
    // `build` does (R58-F12) — a malformed `--include`/`--exclude`
    // must fail before any connection is opened, not when the session
    // end validates the spec at OPEN.
    let mut probe = FileFilter::default();
    probe.include_files = spec.include.clone();
    probe.exclude_files = spec.exclude.clone();
    probe.ignore_case = spec.ignore_case;
    probe
        .validate_globs()
        .map_err(|msg| eyre!("invalid filter pattern: {msg}"))?;
    Ok(spec)
}

/// audit-19: the `--exclude` patterns once the source root is known.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResolvedExcludes {
    /// The patterns the filter applies: each absolute pattern under the
    /// source root rewritten source-relative (`/src/a/.java` under `/src`
    /// is `a/.java`; a single remaining name is anchored as `./name`, so
    /// it still names only that top-level path), every other pattern as
    /// typed — on Windows with `\` written `/` outside a bracket class
    /// (cr-g3fix-3, cr-g3fix3-3), and off Windows with each escape `\c`
    /// written in the class dialect (`./a\b` as `./ab`, `x\*y` as `x[*]y`;
    /// cr-g3fix4-3), so the wire form holds no bare `\` and reads the same
    /// on any peer ([`typed_exclude_dialect`]). In a rewritten pattern a
    /// name read from the disk is escaped, so it matches only itself
    /// (cr-g3fix2-2). An unmatchable pattern is not among them.
    pub patterns: Vec<String>,
    /// The absolute patterns that cannot match anything: outside the
    /// source root, naming the root itself, or any absolute pattern when
    /// the source is not local. The caller warns about each one, and that
    /// is all that is done with them: cr-ecm8-1 — they are in NO filter,
    /// here or at a peer. Kept in `patterns` as typed, one was sent to the
    /// peer, which reads the text by its own rule: a Windows `\keep`,
    /// outside the source there, is the glob `keep` to a Linux daemon,
    /// and a mirror with `--ignore-case` and `--delete-scope all` then
    /// deleted the destination's `KEEP` though the source had it.
    pub unmatchable: Vec<String>,
    /// cr-g3fix4-1: the absolute patterns that name an entry stored here
    /// under several names (one entry hard-linked under each, none spelled
    /// as typed), each with the patterns it became — one per name, all in
    /// `patterns`: the filesystem matched one of them and nothing names
    /// which, so all are excluded. The caller notes each one.
    pub expanded: Vec<(String, Vec<String>)>,
}

/// cr-g3fix4-1: the one-line note for an absolute `--exclude` that names
/// an entry stored under several names ([`ResolvedExcludes::expanded`]):
/// every name is excluded, and the operator learns which.
pub fn shared_entry_note(pattern: &str, patterns: &[String]) -> String {
    format!(
        "blit: --exclude '{pattern}': {} names share this entry here; excluding {}",
        patterns.len(),
        patterns.join(", ")
    )
}

/// cr-ecm3-3: `--include` patterns as they go to a peer, typed under one
/// platform's rule (`windows`): in the dialect every platform reads alike
/// ([`typed_exclude_dialect`]), as `--exclude` patterns have gone since
/// cr-g3fix4-3. They used to go as typed. A Windows `docs\report.txt` —
/// a file in a folder, there — reached a Unix peer with its `\`, which
/// that peer reads as an escape: the pattern named `docsreport.txt`, the
/// nested file fell out of the transfer, and under `mirror` an unrelated
/// destination-only file was in the deletion scope. A Unix escape
/// (`a\*b`) met a Windows peer the other way round. An include is never
/// made relative to the source, so the dialect is the whole of it.
// cr-ecm6-1: this is also the form a filter built for this machine's own
// use holds ([`build`], [`validate`]) — one representation, so the two
// ends cannot read an include differently. They did: a local filter kept
// the include as typed, and the glob library reads typed text by its raw
// characters. In `{a\,**/x,b}` it takes the `**` after the escaped comma
// for the start of a new alternative and drops the comma, so the local
// filter admitted `a/x` and refused `a,/x`, while the peer — handed
// `{a[,]**/x,b}`, in which the comma is plainly part of the name — did
// the reverse. A mirror through a daemon could delete a destination-only
// `a,/x` that the same mirror between two local folders kept.
fn wire_includes(include: &[String], windows: bool) -> Vec<String> {
    include
        .iter()
        .map(|pattern| typed_exclude_dialect(pattern, windows).into_owned())
        .collect()
}

/// audit-19: make each absolute `--exclude` under `source_root` relative
/// to it, and name the absolute ones that cannot match. Paths compare the
/// way the platform compares them (case-insensitively on Windows); a root
/// or pattern reached through a symlink is also compared in its resolved
/// form, so `/tmp/x/.java` and `/private/tmp/x/.java` name one path on
/// macOS (`through_resolved_root` says how a pattern is resolved).
/// Relative patterns pass through untouched but for their separators and
/// escapes: on Windows `\` is written `/` outside a bracket class
/// (cr-g3fix-3, cr-g3fix3-3); off Windows an escape `\c` outside a class
/// is written in the class dialect (cr-g3fix4-3). `--include` patterns
/// are written the same way where they go to a peer ([`wire_includes`]).
pub fn resolve_excludes(exclude: &[String], source_root: Option<&Path>) -> ResolvedExcludes {
    resolve_excludes_on(exclude, source_root, cfg!(windows))
}

/// [`resolve_excludes`] under one platform's path rule (`windows`), so
/// either rule's string handling is testable on every OS.
fn resolve_excludes_on(
    exclude: &[String],
    source_root: Option<&Path>,
    windows: bool,
) -> ResolvedExcludes {
    let mut resolved = ResolvedExcludes::default();
    if !exclude
        .iter()
        .any(|pattern| is_absolute_pattern(pattern, windows))
    {
        resolved.patterns = exclude
            .iter()
            .map(|pattern| typed_exclude_dialect(pattern, windows).into_owned())
            .collect();
        return resolved;
    }
    let resolved_root = source_root.and_then(|root| std::fs::canonicalize(root).ok());
    let mut roots: Vec<String> = Vec::new();
    if let Some(absolute) = source_root.and_then(|root| std::path::absolute(root).ok()) {
        roots.push(absolute.to_string_lossy().into_owned());
    }
    if let Some(canonical) = &resolved_root {
        roots.push(canonical.to_string_lossy().into_owned());
    }
    for pattern in exclude {
        if !is_absolute_pattern(pattern, windows) {
            resolved
                .patterns
                .push(typed_exclude_dialect(pattern, windows).into_owned());
            continue;
        }
        // The pattern as typed, else through the resolved root: its
        // resolved prefix (read from the disk, a literal path) and the
        // typed rest kept apart (cr-g3fix5-4).
        let relative = roots
            .iter()
            .find_map(|root| relative_to_root(pattern, root, windows))
            .map(|rest| rest.into_iter().map(Part::Typed).collect())
            .or_else(|| {
                let (prefix, rest) =
                    through_resolved_root(pattern, resolved_root.as_deref()?, windows)?;
                roots
                    .iter()
                    .find_map(|root| resolved_parts(&prefix, rest, root, windows))
            });
        match (relative, source_root) {
            (Some(rest), Some(root)) => {
                // cr-g3fix4-3: the typed parts in the dialect every peer
                // reads alike (a literal part is classes already).
                // cr-g3fix4-1: one pattern per name a tie forks into.
                let spelled: Vec<String> = stored_spelling(root, rest, windows, stored_name)
                    .iter()
                    .map(|parts| {
                        typed_exclude_dialect(&written(parts, windows), windows).into_owned()
                    })
                    .collect();
                if spelled.len() > 1 {
                    resolved.expanded.push((pattern.clone(), spelled.clone()));
                }
                resolved.patterns.extend(spelled);
            }
            // cr-ecm8-1: reported, and in no filter. It was also kept
            // among the patterns "as typed, where it matches nothing" —
            // true of the text on THIS host, where it is an absolute
            // path, and not of the same text read by another: `\keep`
            // is a path on Windows and the glob `keep` to a Linux peer.
            _ => resolved.unmatchable.push(pattern.clone()),
        }
    }
    resolved
}

/// cr-g3fix-2: `pattern` through the resolved source root when its
/// leading literal part reaches the source through a symlink
/// (`/alias/*.txt` with `alias` naming the source, or a directory inside
/// it; macOS `/tmp` for `/private/tmp`). The pattern's leading ancestors
/// up to its first component holding glob syntax are resolved, shortest
/// first; the first that exists and lands at or below `resolved_root` is
/// returned resolved, with the text that follows it as typed — a glob
/// unchanged, a path that does not exist yet as it was written, and a
/// symlink inside the source unresolved (the walk does not follow one, so
/// resolving it would name its target instead). The resolved part is the
/// disk's own names, never glob text (cr-g3fix2-2), so it is kept apart
/// from the typed rest. cr-g3fix5-4: the ancestors are the pattern's
/// leading text read as a literal path, split at every separator the
/// platform has ([`literal_components_at`]), as the platform resolves
/// them, and a component stops the walk only when it holds glob syntax
/// on its own ([`holds_glob_syntax`]: a `[` that never closes inside it,
/// as in a directory `data[1` beside `test]`, is its own character).
/// `None` when no ancestor lands there.
fn through_resolved_root<'a>(
    pattern: &'a str,
    resolved_root: &Path,
    windows: bool,
) -> Option<(PathBuf, &'a str)> {
    for (component, end) in literal_components_at(pattern, windows) {
        if component == "//" {
            continue;
        }
        if holds_glob_syntax(&component, windows) {
            break;
        }
        // A bare drive is resolved with its separator (`C:\`), never as
        // that drive's current directory.
        let end = if windows && is_drive(&component) {
            (end + 1).min(pattern.len())
        } else {
            end
        };
        let Ok(resolved) = std::fs::canonicalize(&pattern[..end]) else {
            continue;
        };
        if !resolved.starts_with(resolved_root) {
            continue;
        }
        let rest = &pattern[end..];
        // A `..` after the landing point could climb back out; a longer
        // ancestor folds it in its resolved form instead.
        if rest
            .split(|c| c == '/' || (windows && c == '\\'))
            .any(|component| component == "..")
        {
            continue;
        }
        return Some((resolved, rest));
    }
    None
}

/// `C:` — a drive, the first component of a Windows drive path.
fn is_drive(component: &str) -> bool {
    let bytes = component.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// cr-g3fix5-4: whether one component of an absolute pattern's literal
/// reading holds glob syntax on its own: a wildcard, an alternation, a
/// bracket class that closes inside it, or, off Windows, `\` (the escape;
/// on Windows a separator, never part of a component). A `[` that never
/// closes inside the component opens no class there.
fn holds_glob_syntax(component: &str, windows: bool) -> bool {
    component.contains(['*', '?', '{'])
        || (!windows && component.contains('\\'))
        || component
            .char_indices()
            .any(|(at, c)| c == '[' && bracket_class_len(&component[at..]).is_some())
}

/// A component `globset` reads as glob syntax: it opens a wildcard, a
/// class or an alternation — or, off Windows, holds `\`, the escape (on
/// Windows `\` is a separator and never reaches a component).
fn has_glob_meta(component: &str, windows: bool) -> bool {
    component.contains(['*', '?', '[', '{']) || (!windows && component.contains('\\'))
}

/// An absolute path on the platform's terms: rooted on Unix; a drive
/// (`C:\`), UNC (`\\server`) or rooted path on Windows, either slash.
fn is_absolute_pattern(pattern: &str, windows: bool) -> bool {
    if !windows {
        return pattern.starts_with('/');
    }
    let bytes = pattern.as_bytes();
    let is_sep = |b: u8| b == b'/' || b == b'\\';
    bytes.first().is_some_and(|b| is_sep(*b))
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && is_sep(bytes[2]))
}

/// cr-g3fix5-4: the components of an absolute path read as a literal
/// path — a source root, a resolved root or prefix, or the leading part of
/// a pattern compared with one — each with the byte offset where it ends.
/// Every separator the platform has splits it (on Windows `\` and `/`
/// alike: a literal path holds no bracket class, so a root
/// `C:\data[1\test]\src` names `data[1` and `test]`); a verbatim prefix
/// (`\\?\`) is dropped, and a UNC path keeps a leading marker `//` so it
/// never equals a rooted one.
fn literal_components_at(path: &str, windows: bool) -> Vec<(String, usize)> {
    let plain: std::borrow::Cow<'_, str> = if windows {
        path.replace('\\', "/").into()
    } else {
        path.into()
    };
    let (unc, start) = if !windows {
        (false, 0)
    } else if plain.starts_with("//?/UNC/") {
        (true, "//?/UNC/".len())
    } else if plain.starts_with("//?/") {
        (false, "//?/".len())
    } else if plain.starts_with("//") {
        (true, "//".len())
    } else {
        (false, 0)
    };
    let mut components = Vec::new();
    if unc {
        components.push(("//".to_string(), start));
    }
    let mut offset = start;
    for component in plain[start..].split('/') {
        let end = offset + component.len();
        if !component.is_empty() && component != "." {
            components.push((component.to_string(), end));
        }
        offset = end + 1;
    }
    components
}

/// [`literal_components_at`] without the offsets.
fn literal_components(path: &str, windows: bool) -> Vec<String> {
    literal_components_at(path, windows)
        .into_iter()
        .map(|(component, _)| component)
        .collect()
}

/// The components of typed pattern text, `/`-split. On Windows `\` is a
/// separator too, outside a bracket class ([`normalize_separators`]:
/// cr-g3fix4-4 — `back[s\]lash` names one component, a class holding `s`
/// and `\`, not `back[s` and `]lash`).
fn typed_components(text: &str, windows: bool) -> Vec<String> {
    normalize_separators(text, windows)
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .map(str::to_string)
        .collect()
}

/// Two path components the platform names alike: case-insensitively on
/// Windows.
fn same_component(a: &str, b: &str, windows: bool) -> bool {
    if windows {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// The components of `pattern` below `root` when it lies strictly beneath
/// it; `None` otherwise (the root itself names nothing a walk visits).
/// cr-g3fix5-4: the root is a literal path and the pattern's leading part
/// is compared with it as one ([`literal_components_at`]), so
/// `C:/data[1/test]/src/cache` and `C:\data[1\test]\src\cache` both lie
/// below `C:\data[1\test]\src`; only the typed text below the root is
/// split as pattern text ([`typed_components`]).
fn relative_to_root(pattern: &str, root: &str, windows: bool) -> Option<Vec<String>> {
    let root = literal_components(root, windows);
    let leading = literal_components_at(pattern, windows);
    if leading.len() < root.len()
        || !root
            .iter()
            .zip(&leading)
            .all(|(r, (p, _))| same_component(r, p, windows))
    {
        return None;
    }
    let below = root.len().checked_sub(1).map_or(0, |last| leading[last].1);
    let rest = typed_components(&pattern[below..], windows);
    // `..` would climb back out: such a form names nothing reliably.
    if rest.is_empty() || rest.iter().any(|component| component == "..") {
        return None;
    }
    Some(rest)
}

/// cr-g3fix2-2: one component of a pattern made source-relative.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    /// A name read from the disk — a component of a resolved prefix, or
    /// the stored spelling of a typed one: literal text, escaped when
    /// written so it matches only itself.
    Literal(String),
    /// As the user typed it: glob syntax, written unchanged.
    Typed(String),
}

/// The pattern through the resolved root — `prefix`, read from the disk,
/// and the `rest` of the pattern as typed — made relative to `root` as
/// [`Part`]s: the prefix's components below the root are literal, the
/// rest's as typed. cr-g3fix5-4: the prefix is a literal path
/// ([`literal_components`]), only the rest is pattern text
/// ([`typed_components`]). `None` as for [`relative_to_root`].
fn resolved_parts(prefix: &Path, rest: &str, root: &str, windows: bool) -> Option<Vec<Part>> {
    let root = literal_components(root, windows);
    let prefix = literal_components(&prefix.to_string_lossy(), windows);
    if prefix.len() < root.len()
        || !root
            .iter()
            .zip(&prefix)
            .all(|(r, p)| same_component(r, p, windows))
    {
        return None;
    }
    let parts: Vec<Part> = prefix[root.len()..]
        .iter()
        .cloned()
        .map(Part::Literal)
        .chain(typed_components(rest, windows).into_iter().map(Part::Typed))
        .collect();
    let climbs = parts.iter().any(|part| match part {
        Part::Literal(component) | Part::Typed(component) => component == "..",
    });
    (!parts.is_empty() && !climbs).then_some(parts)
}

/// A relative pattern from its parts, `/`-joined: a literal part escaped
/// ([`literal_glob`]), a typed one unchanged. A single name is written
/// `./name` so it stays anchored to the root instead of matching that
/// name at every depth.
fn written(rest: &[Part], windows: bool) -> String {
    let text: Vec<std::borrow::Cow<'_, str>> = rest
        .iter()
        .map(|part| match part {
            Part::Literal(name) => literal_glob(name, windows).into(),
            Part::Typed(component) => component.as_str().into(),
        })
        .collect();
    if text.len() == 1 {
        format!("./{}", text[0])
    } else {
        text.join("/")
    }
}

/// cr-g3fix2-2: `name` as glob text that matches exactly that name
/// ([`crate::fs_enum::literal_pattern`], the one encoder).
fn literal_glob(name: &str, windows: bool) -> String {
    crate::fs_enum::literal_pattern(name, windows)
}

/// cr-g3fix-1: `rest` — a pattern's parts below `root` — with each typed
/// component the filesystem holds spelled the way it stores it. Every
/// rule compares case-sensitively, so on a case-insensitive filesystem
/// `/src/CACHE` for an on-disk `src/cache` must become `./cache` — locally
/// and in the wire form a push sends — or it names nothing the walk sees.
/// A stored name is read from the disk, so it becomes a literal part
/// (cr-g3fix2-2). The spelling stops at the first typed component that
/// holds a glob metacharacter or that `stored` cannot name (see
/// [`stored_name`]); that one and the rest stay as typed. A literal part
/// is the disk's name already and never stops it, whatever characters it
/// holds. cr-g3fix4-1: a component `stored` names under several names (one
/// entry hard-linked under each, none spelled as typed) forks the
/// spelling, one result per name, each continued below it; otherwise
/// there is exactly one result.
fn stored_spelling(
    root: &Path,
    rest: Vec<Part>,
    windows: bool,
    stored: impl Fn(&Path) -> Vec<String>,
) -> Vec<Vec<Part>> {
    spelled_below(root, &rest, windows, &stored)
}

/// [`stored_spelling`] of `rest` below `at`.
fn spelled_below(
    at: &Path,
    rest: &[Part],
    windows: bool,
    stored: &impl Fn(&Path) -> Vec<String>,
) -> Vec<Vec<Part>> {
    let Some((part, below)) = rest.split_first() else {
        return vec![Vec::new()];
    };
    let names = match part {
        Part::Literal(name) => vec![name.clone()],
        Part::Typed(component) if has_glob_meta(component, windows) => {
            return vec![rest.to_vec()];
        }
        Part::Typed(component) => {
            let names = stored(&at.join(component));
            if names.is_empty() {
                return vec![rest.to_vec()];
            }
            names
        }
    };
    let mut spelled = Vec::new();
    for name in names {
        for tail in spelled_below(&at.join(&name), below, windows, stored) {
            let mut parts = Vec::with_capacity(rest.len());
            parts.push(Part::Literal(name.clone()));
            parts.extend(tail);
            spelled.push(parts);
        }
    }
    spelled
}

/// The names the filesystem stores for `path`'s last component (its own
/// case and Unicode normalization, and on Windows its long name), read
/// without following it: a symlink is named as the link the walk sees,
/// never as its target (cr-g3fix2-1 — resolving the link would name
/// another entry, and leaving it unnamed kept a differently spelled
/// exclude as typed, matching nothing, so a mirror could delete the
/// destination's entry of that name). The names come from the parent
/// directory's listing ([`listed_name`]): one, or every name of the entry
/// when it is hard-linked under several and none is spelled as typed
/// (cr-g3fix4-1). A non-symlink the listing cannot pair (an unreadable
/// listing or identity) falls back to the last component of
/// `canonicalize`. Empty when the path does not exist, or is a symlink the
/// listing cannot pair. `pub(crate)`: the mirror's deletion scope spells
/// its patterns against the destination with it too.
pub(crate) fn stored_name(path: &Path) -> Vec<String> {
    stored_name_on(&DestinationDisk::ByPath, path)
}

/// [`stored_name`], read on `disk`: by path, or beneath the root a `mirror`
/// pass holds, by name ([`DestinationDisk`]).
fn stored_name_on(disk: &DestinationDisk, path: &Path) -> Vec<String> {
    let Some(found) = disk.look(path) else {
        return Vec::new();
    };
    let listed = listed_name(disk, path, found.is_dir);
    if !listed.is_empty() || found.is_symlink {
        return listed;
    }
    disk.canonical_name(path).into_iter().collect()
}

/// cr-g3fix2-1, cr-g3fix3-1, cr-g3fix4-1: the names `path`'s parent
/// directory lists for the entry `path` denotes — `is_dir` from its own
/// look — or none when the listing or the identity cannot be read, or
/// nothing pairs. The filesystem's rule made the typed path resolve, so
/// the filesystem decides the pairing, through the entry's identity
/// ([`entry_identity`]) on every platform; no text rule reproduces every
/// filesystem's table (APFS pairs final sigma `ς` with `σ` and NFC with
/// NFD, NTFS upcases both sigmas alike). Runs once per typed component of
/// an absolute exclude, when the filter is built.
fn listed_name(disk: &DestinationDisk, path: &Path, is_dir: bool) -> Vec<String> {
    let Some(typed) = path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Some(names) = disk.names(parent) else {
        return Vec::new();
    };
    if names.iter().any(|name| name == typed) {
        return vec![typed.to_string()];
    }
    let Some((identity, links)) = disk.identity(path) else {
        return Vec::new();
    };
    // A directory has one name; anything else may be hard-linked under
    // several in this listing.
    let shared = !is_dir && links > 1;
    paired_name(typed, &names, shared, |name| {
        disk.identity(&parent.join(name))
            .is_some_and(|(entry, _)| entry == identity)
    })
}

/// TREE_FIDELITY D10 (slice 2): where a `mirror` pass's deletion scope reads
/// the destination's own spellings of its excluded and pruned names. By
/// their paths, as it always did — the filter's own respelling of a source
/// pattern, every caller with no hold, and off Unix. Or, where the pass
/// holds its root (`mirror_delete_pass_keeping`), beneath THAT directory,
/// by name a directory at a time, never through a link, whatever the
/// root's path names now: what decides what may be deleted is read in the
/// destination the deletions are made in.
#[derive(Clone)]
pub(crate) enum DestinationDisk {
    ByPath,
    #[cfg(unix)]
    Held {
        /// The root's path, as the pass names it: what every path asked
        /// about lies beneath.
        named: PathBuf,
        held: std::sync::Arc<crate::rooted::SourceRoot>,
        looks: std::sync::Arc<
            parking_lot::Mutex<
                crate::rooted::LooksBeneath<std::sync::Arc<crate::rooted::SourceRoot>>,
            >,
        >,
    },
}

/// What a look at an entry of the destination says of it — the entry
/// itself, a link being a link.
struct OnDisk {
    is_dir: bool,
    is_symlink: bool,
}

impl DestinationDisk {
    /// Where a pass with the root `held` (if any), named `named`, reads:
    /// beneath it where there is one on Unix, by path otherwise.
    pub(crate) fn of(
        named: &Path,
        held: Option<&std::sync::Arc<crate::rooted::SourceRoot>>,
    ) -> Self {
        #[cfg(unix)]
        if let Some(held) = held {
            return Self::beneath(named, std::sync::Arc::clone(held));
        }
        let _ = (named, held);
        Self::ByPath
    }

    /// Reads beneath `held`, the root the pass holds, named `named`.
    #[cfg(unix)]
    pub(crate) fn beneath(named: &Path, held: std::sync::Arc<crate::rooted::SourceRoot>) -> Self {
        Self::Held {
            named: named.to_path_buf(),
            looks: std::sync::Arc::new(parking_lot::Mutex::new(crate::rooted::LooksBeneath::of(
                std::sync::Arc::clone(&held),
            ))),
            held,
        }
    }

    /// The entry at `path`, itself (`symlink_metadata`).
    fn look(&self, path: &Path) -> Option<OnDisk> {
        match self {
            Self::ByPath => std::fs::symlink_metadata(path).ok().map(|found| OnDisk {
                is_dir: found.is_dir(),
                is_symlink: found.file_type().is_symlink(),
            }),
            #[cfg(unix)]
            Self::Held { named, looks, .. } => {
                let found = looks.lock().look(path.strip_prefix(named).ok()?).ok()?;
                Some(OnDisk {
                    is_dir: found.is_dir(),
                    is_symlink: found.is_symlink(),
                })
            }
        }
    }

    /// Which entry `path` is, and how many names it has
    /// ([`entry_identity`]).
    fn identity(&self, path: &Path) -> Option<((u64, u64), u64)> {
        match self {
            Self::ByPath => entry_identity(path),
            #[cfg(unix)]
            Self::Held { named, looks, .. } => {
                let found = looks.lock().look(path.strip_prefix(named).ok()?).ok()?;
                Some(((found.dev(), found.ino()), found.nlink()))
            }
        }
    }

    /// The names the directory `dir` lists that are text.
    fn names(&self, dir: &Path) -> Option<Vec<String>> {
        match self {
            Self::ByPath => std::fs::read_dir(dir).ok().map(|listing| {
                listing
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect()
            }),
            #[cfg(unix)]
            Self::Held { named, held, .. } => {
                let relative = if dir == Path::new(".") {
                    Path::new("")
                } else {
                    dir.strip_prefix(named).ok()?
                };
                held.list_beneath(relative).ok().map(|listed| {
                    listed
                        .into_iter()
                        .filter_map(|(name, _)| name.into_string().ok())
                        .collect()
                })
            }
        }
    }

    /// The last name of `path` as the system resolves it
    /// (`canonicalize`): asked by path only. Beneath a hold nothing names
    /// an entry but its directory's listing, which was asked first.
    fn canonical_name(&self, path: &Path) -> Option<String> {
        match self {
            Self::ByPath => std::fs::canonicalize(path)
                .ok()
                .and_then(|resolved| resolved.file_name()?.to_str().map(str::to_string)),
            #[cfg(unix)]
            Self::Held { .. } => {
                let _ = path;
                None
            }
        }
    }
}

/// cr-g3fix4-1: the identity of the entry `path` names — the entry itself,
/// never a symlink's target — and how many names it has. On Unix
/// `(dev, ino)` and `nlink` from `symlink_metadata`.
#[cfg(unix)]
pub(crate) fn entry_identity(path: &Path) -> Option<((u64, u64), u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some(((metadata.dev(), metadata.ino()), metadata.nlink()))
}

/// cr-g3fix4-1: the identity of the entry `path` names — the entry itself,
/// never a reparse point's target — and how many names it has. On Windows
/// the volume serial number and the file index, and `nNumberOfLinks`, from
/// `GetFileInformationByHandle`, on a handle `CreateFileW` opens (through
/// std's `OpenOptions`) with `FILE_FLAG_OPEN_REPARSE_POINT` (the entry, not
/// its target) and `FILE_FLAG_BACKUP_SEMANTICS` (a directory opens too),
/// asking no access rights — std's own `symlink_metadata` opens it the same
/// way. std offers no stable identity there (`MetadataExt::file_index` is
/// unstable).
#[cfg(windows)]
pub(crate) fn entry_identity(path: &Path) -> Option<((u64, u64), u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)
        .ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` keeps the handle open for the call, and `info` is a
    // valid, writable BY_HANDLE_FILE_INFORMATION.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((
        (u64::from(info.dwVolumeSerialNumber), index),
        u64::from(info.nNumberOfLinks),
    ))
}

/// No file identity on this platform: nothing pairs, and a non-symlink
/// takes its stored name from `canonicalize`.
#[cfg(not(any(unix, windows)))]
pub(crate) fn entry_identity(_path: &Path) -> Option<((u64, u64), u64)> {
    None
}

/// cr-g3fix3-1, cr-g3fix4-1: the names in `names` (a directory's listing)
/// for the entry a typed name denotes: the one spelled exactly as typed,
/// with no further lookup; else the first `same` says is that entry (the
/// same identity — the link itself, never its target), the walk stopping
/// there. When the identity may have several names (`shared`: a
/// hard-linked entry), the whole listing is walked and every match is
/// returned, sorted: the filesystem matched one of them and no API names
/// which, so a tie pairs them all (excluding each is over-exclusion, the
/// safe direction). No text folding: none pairs nothing.
fn paired_name(
    typed: &str,
    names: &[String],
    shared: bool,
    mut same: impl FnMut(&str) -> bool,
) -> Vec<String> {
    if let Some(exact) = names.iter().find(|name| *name == typed) {
        return vec![exact.clone()];
    }
    let mut matches = Vec::new();
    for name in names {
        if same(name) {
            if !shared {
                return vec![name.clone()];
            }
            matches.push(name.clone());
        }
    }
    matches.sort();
    matches
}

/// The deletion scope at `dst_root`, read by its paths (the guards'
/// way to [`destination_scope_on`]).
#[cfg(test)]
pub(crate) fn destination_scope(
    filter: &FileFilter,
    dst_root: &Path,
    pruned: &[String],
) -> FileFilter {
    destination_scope_on(filter, dst_root, pruned, &DestinationDisk::ByPath)
}

/// cr-g3fix4-2: the mirror's deletion scope at a destination — `filter`,
/// read where the destination is walked, with each exclude also read in
/// the names the destination stores. The patterns came from the source
/// side (spelled as the source stores its names, or as typed), and every
/// rule compares as written, so on a case- or normalization-insensitive
/// destination an excluded entry stored in another spelling (`dst/Cache`
/// for an excluded `src/cache`, `dst/x/ς` for an excluded `σ`) was not
/// named, stayed in the deletion scope, and was deleted. cr-g3fix5-1,
/// cr-g3fix5-2: each exclude is read per directory the walk visits
/// ([`DestinationNames`]) — a literal name, alone or as a component of a
/// path rule before or after a glob component, through the destination
/// filesystem itself ([`stored_name`]). This replaces cr-g3fix4-2's
/// respelling of a path rule's leading literal components from the root,
/// which stopped at the first glob component. cr-g3fix6-1: glob text is
/// matched as written, never under a fold of its text — a fold changed a
/// class's members (`[A-z]` folded to `[A-Z]` lost `_`) and so named less
/// than the exclude did.
///
/// cr-g3fix6-2: `pruned` is every entry the source's walk pruned because an
/// exclude named it, as the source spells it (`ManifestPruned`). Each is
/// resolved at the destination through its filesystem's own names
/// ([`resolve_pruned`]) and the entry found, with everything below it, is
/// out of the scope too — `aSS` for an excluded `aß`, `s` for `ſ`, NFC `É`
/// for an NFD `é`, wherever the filesystem pairs them, which no reading of
/// a glob's text under an equivalence can reproduce (`?` counts bytes,
/// `ß` is two letters in uppercase).
///
/// Runs where the destination's deletion pass runs — the session's own
/// destination walk, on the local carrier and on a destination daemon
/// alike. Nothing changes when `files_from` is set (it bypasses the
/// excludes) or neither an exclude nor a pruned path is given.
///
/// TREE_FIDELITY D10 (slice 2): each spelling is read on `disk` — beneath
/// the root a `mirror` pass holds, by name and never through a link, where
/// it holds one ([`DestinationDisk`]); by path where it holds none.
pub(crate) fn destination_scope_on(
    filter: &FileFilter,
    dst_root: &Path,
    pruned: &[String],
    disk: &DestinationDisk,
) -> FileFilter {
    let mut scoped = filter.clone_without_cache();
    if filter.files_from.is_some() || (filter.exclude_files.is_empty() && pruned.is_empty()) {
        return scoped;
    }
    let pruned = resolve_pruned_on(disk, dst_root, pruned, cfg!(windows));
    let stored = disk.clone();
    scoped.destination = DestinationNames::new(
        dst_root,
        &filter.exclude_files,
        cfg!(windows),
        filter.ignore_case,
        || case_insensitive_on(disk, dst_root),
        Box::new(move |path| stored_name_on(&stored, path)),
        pruned,
    )
    .map(std::sync::Arc::new);
    scoped
}

/// cr-g3fix6-2: the paths under `root` of the destination's own entries for
/// `pruned` (paths the source's walk pruned, POSIX form, as the source
/// spells them), each read component by component: `names_in(dir, name)`
/// gives the names `dir` lists for the entry the destination pairs with
/// `name` — [`stored_name`]'s pairing: the exact name, else the entry of
/// the same identity (the link itself, never its target), every name of a
/// tie. A path with no counterpart there, or holding a component that names
/// no single entry (empty, `.`, `..`, a root or a drive, or a separator of
/// the destination's platform: `windows`), resolves to nothing.
fn resolve_pruned(
    root: &Path,
    pruned: &[String],
    windows: bool,
    names_in: &mut dyn FnMut(&Path, &str) -> Vec<String>,
) -> std::collections::HashSet<PathBuf> {
    let mut resolved = std::collections::HashSet::new();
    for path in pruned {
        let components: Vec<&str> = path.split('/').collect();
        if !components
            .iter()
            .all(|component| one_name(component, windows))
        {
            continue;
        }
        let mut found = vec![root.to_path_buf()];
        for component in components {
            found = found
                .iter()
                .flat_map(|dir| {
                    names_in(dir, component)
                        .into_iter()
                        .map(move |name| dir.join(name))
                })
                .collect();
            if found.is_empty() {
                break;
            }
        }
        resolved.extend(found);
    }
    resolved
}

/// Whether `component` (of a wire path) names exactly one entry in a
/// directory: one normal path component, holding no separator.
fn one_name(component: &str, windows: bool) -> bool {
    if component.is_empty() || (windows && component.contains(['\\', ':'])) {
        return false;
    }
    let mut parts = Path::new(component).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// cr-g3fix6-2: [`resolve_pruned`] against the destination filesystem. A
/// path that does not resolve as the source spells it (one `lstat`) has no
/// counterpart and costs nothing more; the others are paired through
/// [`Listings`], so each directory involved is listed once, however many
/// pruned entries it holds.
#[cfg(test)]
fn resolve_pruned_on_disk(
    root: &Path,
    pruned: &[String],
    windows: bool,
) -> std::collections::HashSet<PathBuf> {
    resolve_pruned_on(&DestinationDisk::ByPath, root, pruned, windows)
}

/// TREE_FIDELITY D10 (slice 4): the paths below `root`, POSIX form, of the
/// destination's own entries for `names` (paths as the source spells them),
/// read on `disk` — beneath the root a `mirror` pass holds, by name and never
/// through a link, where it holds one — by the pairing the excluded and
/// pruned names are read with ([`resolve_pruned`]): the exact name, else the
/// entry of the same identity, every name of a tie. On a disk that folds case
/// the counterpart of a source's `Fifo` is the `fifo` stored there. A name
/// with no counterpart gives nothing; one with a component that names no
/// single entry here gives nothing.
pub(crate) fn destination_spellings_on(
    disk: &DestinationDisk,
    root: &Path,
    names: &[String],
) -> Vec<String> {
    resolve_pruned_on(disk, root, names, cfg!(windows))
        .into_iter()
        .filter_map(|found| {
            found
                .strip_prefix(root)
                .ok()
                .filter(|rel| !rel.as_os_str().is_empty())
                .map(crate::path_posix::relative_path_to_posix)
        })
        .collect()
}

/// [`resolve_pruned_on_disk`], read on `disk`.
fn resolve_pruned_on(
    disk: &DestinationDisk,
    root: &Path,
    pruned: &[String],
    windows: bool,
) -> std::collections::HashSet<PathBuf> {
    let present: Vec<String> = pruned
        .iter()
        .filter(|path| disk.look(&root.join(path)).is_some())
        .cloned()
        .collect();
    if present.is_empty() {
        return std::collections::HashSet::new();
    }
    let mut listings = Listings::on(disk);
    resolve_pruned(root, &present, windows, &mut |dir, name| {
        listings.names_in(dir, name)
    })
}

/// cr-g3fix6-2: [`stored_name`]'s pairing for many names, each directory
/// listed — and its entries' identities read — at most once, so resolving
/// every pruned entry of a large directory costs one listing, not one per
/// entry. Kept for one resolution, then dropped.
struct Listings<'a> {
    disk: &'a DestinationDisk,
    dirs: std::collections::HashMap<PathBuf, Listing>,
}

/// One directory's names, and (read when first needed) its entries' names
/// by identity, in listing order.
struct Listing {
    names: Vec<String>,
    exact: std::collections::HashSet<String>,
    by_identity: Option<std::collections::HashMap<(u64, u64), Vec<String>>>,
}

impl<'a> Listings<'a> {
    fn on(disk: &'a DestinationDisk) -> Self {
        Self {
            disk,
            dirs: std::collections::HashMap::new(),
        }
    }

    /// The names `dir` lists for the entry the destination pairs with
    /// `name`, as [`stored_name`] gives them for `dir/name`.
    fn names_in(&mut self, dir: &Path, name: &str) -> Vec<String> {
        let disk = self.disk;
        let path = dir.join(name);
        let Some(found) = disk.look(&path) else {
            return Vec::new();
        };
        let listing = self.dirs.entry(dir.to_path_buf()).or_insert_with(|| {
            let names: Vec<String> = disk.names(dir).unwrap_or_default();
            Listing {
                exact: names.iter().cloned().collect(),
                names,
                by_identity: None,
            }
        });
        if listing.exact.contains(name) {
            return vec![name.to_string()];
        }
        let mut paired = Vec::new();
        if let Some((identity, links)) = disk.identity(&path) {
            let names = &listing.names;
            let by_identity = listing.by_identity.get_or_insert_with(|| {
                let mut by_identity: std::collections::HashMap<(u64, u64), Vec<String>> =
                    std::collections::HashMap::new();
                for listed in names {
                    if let Some((entry, _)) = disk.identity(&dir.join(listed)) {
                        by_identity.entry(entry).or_default().push(listed.clone());
                    }
                }
                by_identity
            });
            if let Some(same) = by_identity.get(&identity) {
                // A directory has one name; anything else may be
                // hard-linked under several in this listing.
                if !found.is_dir && links > 1 {
                    paired = same.clone();
                    paired.sort();
                } else {
                    paired.push(same[0].clone());
                }
            }
        }
        if !paired.is_empty() || found.is_symlink {
            return paired;
        }
        disk.canonical_name(&path).into_iter().collect()
    }
}

/// cr-g3fix5-1, cr-g3fix5-2: the destination's own names for a mirror's
/// excludes, read as the deletion walk visits the destination — so an
/// entry it stores in another spelling of an excluded name (another case,
/// another Unicode normalization, final sigma `ς` for `σ`, or another name
/// of the same hard-linked entry) is out of the deletion scope, as the
/// excluded spelling itself is:
/// - a literal name (`σ`, `cache`, `data[[]1[]]` — no glob syntax but
///   one-member classes, [`plain_name`]), an any-depth name rule or a
///   component of a path rule, before or after a glob component, is
///   resolved in each directory the walk visits by the destination
///   filesystem itself: [`stored_name`] of `dir/name` gives the names that
///   directory lists for the entry the filesystem pairs with that spelling
///   (the link itself, never its target; every name of a tie), and each of
///   them, like the spelling itself, matches. One lookup per name per
///   visited directory, never per entry; a lookup that finds nothing costs
///   one failed `lstat`. On a destination that compares case, an ASCII
///   name pairs with nothing but its own spelling (no normalization
///   applies to ASCII), so it is not looked up at all.
/// - a path rule holding a literal component is read component by
///   component from the root, as the subtree rule reads it ([`Step`]): a
///   name as above, `**` as any number of components (at least one when
///   last, as globset reads a trailing `/**`), and any other glob component
///   as written (cr-g3fix6-1) — globset text matched against one component,
///   or, holding `*` or `?`, which match `/` in this filter, several joined
///   with `/`.
/// - a glob rule with no literal component (or one whose `/` lies inside
///   a class or an alternation) is not read here: the filter matches it as
///   written, and what it excluded at the source is out of scope through
///   the pruned paths below (cr-g3fix6-1).
/// - cr-g3fix6-2: an entry the source's walk pruned, resolved here through
///   the destination's own names ([`resolve_pruned`]), is out of scope with
///   everything below it.
///
/// The walk is depth first, so the lookups and each path rule's progress
/// are kept for the chain of directories above the entry asked about only
/// ([`Level`]), not for the whole destination.
pub(crate) struct DestinationNames {
    root: PathBuf,
    /// Every literal name the rules hold, looked up by index.
    literals: Vec<String>,
    /// EXCLUDE_CASE_MATCHING: under `--ignore-case`, each literal as a glob
    /// that names it in any case (the literal widened, the entry's name
    /// untouched — `crate::case_fold`), by the same index; empty otherwise,
    /// and a literal then names its own spelling only.
    any_case: Vec<globset::GlobMatcher>,
    /// The literal any-depth names, as indexes into `literals`.
    names: Vec<usize>,
    /// The path rules holding a literal component, as steps.
    paths: Vec<Vec<Step>>,
    /// Whether the destination ignores case.
    case_insensitive: bool,
    /// [`stored_name`] on the destination (a stand-in in tests).
    stored: Box<StoredNames>,
    /// cr-g3fix6-2: the destination's own entries for what the source's
    /// walk pruned, as paths under `root`.
    pruned: std::collections::HashSet<PathBuf>,
    /// The directories from the root down to the last entry asked about.
    chain: parking_lot::Mutex<Vec<Level>>,
}

/// How [`DestinationNames`] asks the destination for its names.
type StoredNames = dyn Fn(&Path) -> Vec<String> + Send + Sync;

/// cr-g3fix5-2: one component of a path rule, as [`DestinationNames`]
/// reads it.
enum Step {
    /// A literal name (an index into `literals`): its own spelling, or one
    /// the destination pairs with it in that directory.
    Name(usize),
    /// Glob text as written (cr-g3fix6-1), matched against one component —
    /// or, when it `crosses` (holds `*` or `?`, which match `/` in this
    /// filter as in globset), against several joined with `/`.
    Glob {
        glob: globset::GlobMatcher,
        crosses: bool,
        /// A streaming form of the same glob regex. Equal DFA states have
        /// identical possible futures, so suffixes can be merged without
        /// losing a match. Keep the glob matcher as a fallback if the DFA
        /// cannot be built for a particular pattern.
        automaton: Option<Box<regex_automata::dfa::dense::DFA<Vec<u32>>>>,
    },
    /// `**` before another component: any number of components, none
    /// included. When the next component's glob can cross `/`, match the
    /// two together from the first possible start. A later start cannot
    /// add a match: `**/` can consume the intervening components.
    AnyDepth {
        crossing: Option<globset::GlobMatcher>,
    },
    /// `**` last: one or more components.
    Rest,
}

/// A user glob can make DFA determinization much larger than its text.
/// Falling back to the original matcher preserves deletion-scope semantics.
const MAX_CROSSING_GLOB_DFA_BYTES: usize = 1 << 20;

/// How far a path rule has read: the next [`Step`], and where a crossing
/// glob or a combined `**/` + crossing glob began (the index of its first
/// component).
type State = (usize, Option<OpenState>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenState {
    /// Start of a combined `**/glob`, or of a crossing glob whose DFA
    /// could not be built.
    Start(usize),
    /// DFA state after reading the open glob through the parent entry.
    Automaton(regex_automata::util::primitives::StateID),
}

/// One directory of [`DestinationNames`]' chain.
struct Level {
    /// Its own name in its parent (empty for the root).
    name: std::ffi::OsString,
    /// Where it is.
    path: PathBuf,
    /// It, or a directory above it, is out of the deletion scope.
    protected: bool,
    /// How far each path rule has read on the way down to it.
    states: Vec<Vec<State>>,
    /// What each literal's lookup found here, by index, filled as the walk
    /// asks.
    found: std::collections::HashMap<usize, Vec<String>>,
}

impl Level {
    fn new(
        name: std::ffi::OsString,
        path: PathBuf,
        protected: bool,
        states: Vec<Vec<State>>,
    ) -> Self {
        Self {
            name,
            path,
            protected,
            states,
            found: std::collections::HashMap::new(),
        }
    }
}

impl std::fmt::Debug for DestinationNames {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DestinationNames")
            .field("root", &self.root)
            .field("literals", &self.literals)
            .field("names", &self.names)
            .field("paths", &self.paths.len())
            .field("case_insensitive", &self.case_insensitive)
            .field("pruned", &self.pruned.len())
            .finish_non_exhaustive()
    }
}

impl DestinationNames {
    /// The destination names for `patterns` (`--exclude` patterns, read
    /// under one platform's path rule) at `root`: `ignore_case` reads every
    /// pattern ignoring case, as the filter that carries these names does;
    /// `case_insensitive` is asked once, only when a rule is read here;
    /// `stored` names an entry as the destination lists it; `pruned` holds
    /// the destination's entries, under `root`, for what the source's walk
    /// pruned ([`resolve_pruned`]). `None` when nothing is read here.
    pub(crate) fn new(
        root: &Path,
        patterns: &[String],
        windows: bool,
        ignore_case: bool,
        case_insensitive: impl FnOnce() -> bool,
        stored: Box<StoredNames>,
        pruned: std::collections::HashSet<PathBuf>,
    ) -> Option<Self> {
        let mut literals: Vec<String> = Vec::new();
        let mut index_of = |name: String| match literals.iter().position(|known| *known == name) {
            Some(index) => index,
            None => {
                literals.push(name);
                literals.len() - 1
            }
        };
        let mut names = Vec::new();
        let mut paths = Vec::new();
        // cr-g3fix6-1: a glob name, and a path rule with no literal
        // component (or read whole), have nothing for the destination to
        // resolve: the filter matches them as written.
        for rule in patterns
            .iter()
            .filter_map(|pattern| exclude_rule(pattern, windows))
        {
            if !rule.path {
                if let Some(name) = plain_name_in(&rule.body, windows, ignore_case) {
                    let index = index_of(name);
                    if !names.contains(&index) {
                        names.push(index);
                    }
                }
                continue;
            }
            if let Some(parts) = path_components(&rule.body, windows) {
                if parts
                    .iter()
                    .any(|part| plain_name_in(part, windows, ignore_case).is_some())
                {
                    if let Some(steps) = path_steps(&parts, windows, ignore_case, &mut index_of) {
                        paths.push(steps);
                    }
                }
            }
        }
        if names.is_empty() && paths.is_empty() && pruned.is_empty() {
            return None;
        }
        // A literal that cannot be written as a glob in every case (none is
        // known: it is escaped syntax and letters) names nothing in another
        // case — its own spelling still matches, as without the option.
        let any_case = if ignore_case {
            literals
                .iter()
                .map(|name| {
                    let widened =
                        crate::case_fold::widen_case(&literal_glob(name, windows), windows);
                    globset::Glob::new(&widened)
                        .unwrap_or_else(|_| globset::Glob::new("").expect("an empty glob"))
                        .compile_matcher()
                })
                .collect()
        } else {
            Vec::new()
        };
        let case_insensitive = case_insensitive();
        let states = paths
            .iter()
            .map(|steps| {
                let mut states = vec![(0, None)];
                closure(steps, &mut states);
                states
            })
            .collect();
        Some(Self {
            root: root.to_path_buf(),
            literals,
            any_case,
            names,
            paths,
            case_insensitive,
            stored,
            pruned,
            chain: parking_lot::Mutex::new(vec![Level::new(
                Default::default(),
                root.to_path_buf(),
                false,
                states,
            )]),
        })
    }

    /// How many literal names are read ignoring case — every one of them
    /// under `--ignore-case`, none otherwise.
    #[cfg(test)]
    fn literals_read_in_any_case(&self) -> usize {
        self.any_case.len()
    }

    /// Whether `rel` — an entry's path below the root — or a directory
    /// above it is out of the deletion scope in the destination's own
    /// names.
    pub(crate) fn protects(&self, rel: &Path) -> bool {
        let components: Vec<&std::ffi::OsStr> = rel
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        if components.is_empty() {
            return false;
        }
        // cr-ecm2-2: each component's own bytes, never a lossy copy.
        let texts: Vec<std::borrow::Cow<'_, [u8]>> = components
            .iter()
            .map(|name| crate::fs_enum::match_bytes(name))
            .collect();
        if self.names.is_empty() && self.paths.is_empty() && self.pruned.is_empty() {
            return false;
        }
        let last = components.len() - 1;
        let mut chain = self.chain.lock();
        // Keep the directories of the chain that lie above `rel`.
        let mut kept = 1;
        while kept < chain.len()
            && kept <= last
            && chain[kept].name.as_os_str() == components[kept - 1]
        {
            kept += 1;
        }
        chain.truncate(kept);
        for (at, name) in components.iter().enumerate().take(last).skip(kept - 1) {
            let parent = chain.last_mut().expect("the root stays in the chain");
            let path = parent.path.join(name);
            let (protected, states) = if parent.protected || self.pruned.contains(&path) {
                (true, Vec::new())
            } else {
                self.step(parent, &texts, at)
            };
            chain.push(Level::new(name.to_os_string(), path, protected, states));
        }
        let parent = chain.last_mut().expect("the root stays in the chain");
        parent.protected
            || (!self.pruned.is_empty()
                && self.pruned.contains(&parent.path.join(components[last])))
            || self.step(parent, &texts, last).0
    }

    /// The component `texts[at]`, an entry of the directory `parent`:
    /// whether it is out of the deletion scope, and how far each path rule
    /// has read once it is taken.
    fn step(
        &self,
        parent: &mut Level,
        texts: &[std::borrow::Cow<'_, [u8]>],
        at: usize,
    ) -> (bool, Vec<Vec<State>>) {
        let Level {
            path,
            states,
            found,
            ..
        } = parent;
        let entry: &[u8] = &texts[at];
        let mut matches = |index: usize| {
            let name = &self.literals[index];
            entry == name.as_bytes()
                || self.any_case.get(index).is_some_and(|any_case| {
                    any_case.is_match_candidate(&globset::Candidate::from_bytes(entry))
                })
                || found
                    .entry(index)
                    .or_insert_with(|| self.lookup(path, name))
                    .iter()
                    .any(|stored| stored.as_bytes() == entry)
        };
        let mut protected = self.names.iter().any(|&index| matches(index));
        let next = self
            .paths
            .iter()
            .zip(states.iter())
            .map(|(steps, from)| {
                let (next, accepted) = advance(steps, from, texts, at, &mut matches);
                protected |= accepted;
                next
            })
            .collect();
        (protected, next)
    }

    /// The names the directory `dir` lists for the entry the destination
    /// pairs with `name` — none looked up for an ASCII name where the
    /// destination compares case.
    fn lookup(&self, dir: &Path, name: &str) -> Vec<String> {
        if !self.case_insensitive && name.is_ascii() {
            return Vec::new();
        }
        (self.stored)(&dir.join(name))
    }
}

/// cr-g3fix5-2: a path rule's body split into its components at each `/`
/// that separates components — not one inside a class or an alternation,
/// nor an escaped one (`None` then: the rule is read whole), and no empty
/// component.
fn path_components(body: &str, windows: bool) -> Option<Vec<String>> {
    let mut components = vec![String::new()];
    let mut depth = 0usize;
    let mut rest = body;
    while let Some(c) = rest.chars().next() {
        let len = match c {
            '[' => bracket_class_len(rest).unwrap_or(1),
            '\\' if !windows => 1 + rest[1..].chars().next().map_or(0, char::len_utf8),
            c => c.len_utf8(),
        };
        let text = &rest[..len];
        match c {
            '/' if depth == 0 => {
                components.push(String::new());
                rest = &rest[1..];
                continue;
            }
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if text.contains('/') {
            return None;
        }
        components
            .last_mut()
            .expect("one component at least")
            .push_str(text);
        rest = &rest[len..];
    }
    components
        .iter()
        .all(|component| !component.is_empty())
        .then_some(components)
}

/// cr-g3fix5-2: the [`Step`]s of a path rule's components; a literal's
/// index from `index_of`. A glob component is compiled from its text as
/// written (cr-g3fix6-1) — widened first under `ignore_case`
/// (EXCLUDE_CASE_MATCHING: the pattern ignores case, the names it is
/// matched against are untouched, so what a component is — a name, a glob,
/// one that crosses `/` — is read from its text as typed). `None` when
/// globset refuses a glob component on its own (the rule is then left to
/// the filter as written).
fn path_steps(
    components: &[String],
    windows: bool,
    ignore_case: bool,
    index_of: &mut impl FnMut(String) -> usize,
) -> Option<Vec<Step>> {
    let last = components.len() - 1;
    let read = |component: &str| -> String {
        if ignore_case {
            crate::case_fold::widen_case(component, windows)
        } else {
            component.to_string()
        }
    };
    components
        .iter()
        .enumerate()
        .map(|(at, component)| {
            if component == "**" {
                return Some(if at == last {
                    Step::Rest
                } else {
                    let next = &components[at + 1];
                    let crossing = (next != "**"
                        && plain_name_in(next, windows, ignore_case).is_none()
                        && next.contains(['*', '?']))
                    .then(|| globset::Glob::new(&format!("**/{}", read(next))))
                    .transpose()
                    .ok()?
                    .map(|glob| glob.compile_matcher());
                    Step::AnyDepth { crossing }
                });
            }
            if let Some(name) = plain_name_in(component, windows, ignore_case) {
                return Some(Step::Name(index_of(name)));
            }
            let glob = globset::Glob::new(&read(component)).ok()?;
            let crosses = component.contains(['*', '?']);
            let automaton = crosses
                .then(|| {
                    let syntax = regex_automata::util::syntax::Config::new()
                        .utf8(false)
                        .dot_matches_new_line(true);
                    regex_automata::dfa::dense::Builder::new()
                        .syntax(syntax)
                        .configure(
                            regex_automata::dfa::dense::Config::new()
                                .dfa_size_limit(Some(MAX_CROSSING_GLOB_DFA_BYTES))
                                .determinize_size_limit(Some(MAX_CROSSING_GLOB_DFA_BYTES)),
                        )
                        .build(glob.regex())
                        .ok()
                        .map(Box::new)
                })
                .flatten();
            Some(Step::Glob {
                glob: glob.compile_matcher(),
                crosses,
                automaton,
            })
        })
        .collect()
}

/// cr-g3fix5-2: `states` with every `**` that may match no component
/// passed over.
fn closure(steps: &[Step], states: &mut Vec<State>) {
    let mut at = 0;
    while at < states.len() {
        let (step, open) = states[at];
        if open.is_none() && matches!(steps.get(step), Some(Step::AnyDepth { crossing: None })) {
            push_state(steps, states, (step + 1, None));
        }
        at += 1;
    }
}

/// The earliest start of `**/glob` includes every later start. Keep one
/// state for that pair even when another path through the rule reaches it.
fn push_state(steps: &[Step], states: &mut Vec<State>, state: State) {
    if matches!(
        steps.get(state.0),
        Some(Step::AnyDepth { crossing: Some(_) })
    ) {
        if let Some(known) = states.iter_mut().find(|known| known.0 == state.0) {
            known.1 = match (known.1, state.1) {
                (Some(OpenState::Start(left)), Some(OpenState::Start(right))) => {
                    Some(OpenState::Start(left.min(right)))
                }
                (Some(left), None) => Some(left),
                (None, Some(right)) => Some(right),
                (None, None) => None,
                _ => unreachable!("a combined recursive step has only start states"),
            };
            return;
        }
    }
    if !states.contains(&state) {
        states.push(state);
    }
}

/// cr-g3fix5-2: one path rule's `steps` read on from `from` (its states at
/// the parent directory) through the component `texts[at]`: the states
/// after it, and whether the rule now names it. `matches` says whether the
/// component is a literal's own spelling or one the destination pairs with
/// it there; a glob is matched as written.
fn advance(
    steps: &[Step],
    from: &[State],
    texts: &[std::borrow::Cow<'_, [u8]>],
    at: usize,
    matches: &mut impl FnMut(usize) -> bool,
) -> (Vec<State>, bool) {
    let mut next: Vec<State> = Vec::new();
    let push = |state: State, next: &mut Vec<State>| push_state(steps, next, state);
    for &(step, open) in from {
        match steps.get(step) {
            None => {}
            Some(Step::Name(index)) => {
                if open.is_none() && matches(*index) {
                    push((step + 1, None), &mut next);
                }
            }
            Some(Step::Glob {
                glob,
                crosses,
                automaton,
            }) => {
                if let Some(dfa) = automaton {
                    use regex_automata::dfa::Automaton;
                    let mut state = match open {
                        Some(OpenState::Automaton(state)) => dfa.next_state(state, b'/'),
                        None => dfa
                            .start_state_forward(&regex_automata::Input::new(""))
                            .expect("a glob DFA has a start state"),
                        _ => unreachable!("a streamed glob has only DFA states"),
                    };
                    for &byte in texts[at].iter() {
                        state = dfa.next_state(state, byte);
                    }
                    if dfa.is_match_state(dfa.next_eoi_state(state)) {
                        push((step + 1, None), &mut next);
                    }
                    if !dfa.is_dead_state(state) {
                        push((step, Some(OpenState::Automaton(state))), &mut next);
                    }
                } else {
                    let start = match open {
                        Some(OpenState::Start(start)) => start,
                        None => at,
                        _ => unreachable!("an unstreamed glob has only start states"),
                    };
                    let text = texts[start..=at].join(&b'/');
                    if glob.is_match_candidate(&globset::Candidate::from_bytes(&text)) {
                        push((step + 1, None), &mut next);
                    }
                    if *crosses {
                        push((step, Some(OpenState::Start(start))), &mut next);
                    }
                }
            }
            Some(Step::AnyDepth {
                crossing: Some(glob),
            }) => {
                let start = match open {
                    Some(OpenState::Start(start)) => start,
                    None => at,
                    _ => unreachable!("a combined recursive step has only start states"),
                };
                let text = texts[start..=at].join(&b'/');
                if glob.is_match_candidate(&globset::Candidate::from_bytes(&text)) {
                    push((step + 2, None), &mut next);
                }
                push((step, Some(OpenState::Start(start))), &mut next);
            }
            Some(Step::AnyDepth { crossing: None }) => push((step, None), &mut next),
            Some(Step::Rest) => {
                push((step + 1, None), &mut next);
                push((step, None), &mut next);
            }
        }
    }
    closure(steps, &mut next);
    let accepted = next.iter().any(|&(step, _)| step == steps.len());
    (next, accepted)
}

/// cr-g3fix4-2: the name a pattern component spells when it holds no glob
/// syntax but one-member classes — the escapes `literal_glob` and the
/// typed-escape rewrite write (`[*]`, `[?]`, `[[]`, `[]]`, `[{]`, `[}]`,
/// `[,]`, `[\]`, or any `[c]`) — each read as its character; `None` for a
/// component with real glob syntax (a wildcard, a class of several
/// members or negated, an alternation, a bare `\`), or naming no entry
/// (empty, `.`, `..`).
fn plain_name(component: &str, windows: bool) -> Option<String> {
    let mut name = String::with_capacity(component.len());
    let mut rest = component;
    while let Some(c) = rest.chars().next() {
        match c {
            '[' => {
                let mut chars = rest[1..].chars();
                let member = chars.next()?;
                if matches!(member, '!' | '^') || chars.next()? != ']' {
                    return None;
                }
                // No Windows name holds `\`, the separator there.
                if windows && member == '\\' {
                    return None;
                }
                name.push(member);
                rest = &rest[1 + member.len_utf8() + 1..];
            }
            '*' | '?' | '{' | '}' | '\\' => return None,
            c => {
                name.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    (!name.is_empty() && name != "." && name != "..").then_some(name)
}

/// cr-ecm2-1: [`plain_name`] for a rule read under one case mode. A
/// one-member class is how escaped SYNTAX is written (`[*]`, `[[]`), and
/// `plain_name` reads `[c]` as `c` whatever `c` is. Read ignoring case,
/// that loses something for a LETTER: a class matches one byte, so `[s]`
/// takes `s` and `S`, while the bare letter `s` also takes `ſ`, which is
/// two. A component that puts an ASCII letter in a class is therefore a
/// glob under `ignore_case` — matched as written, by the same class-aware
/// widening the filter uses on the source walk — and not a name to
/// resolve here, where it would be widened as a bare letter and the two
/// ends would read one pattern two ways.
fn plain_name_in(component: &str, windows: bool, ignore_case: bool) -> Option<String> {
    if ignore_case && class_holds_a_letter(component) {
        return None;
    }
    plain_name(component, windows)
}

/// Whether a bracket class of `component` holds an ASCII letter.
fn class_holds_a_letter(component: &str) -> bool {
    let mut rest = component;
    while let Some(c) = rest.chars().next() {
        let len = match c {
            '[' => match bracket_class_len(rest) {
                Some(len)
                    if rest[..len]
                        .chars()
                        .any(|member| member.is_ascii_alphabetic()) =>
                {
                    return true
                }
                Some(len) => len,
                None => 1,
            },
            c => c.len_utf8(),
        };
        rest = &rest[len..];
    }
    false
}

/// cr-g3fix4-2: whether the filesystem holding `root`'s entries ignores
/// case, read without writing anything: an entry `root` lists (else
/// `root` itself, or its nearest ancestor) whose name holds an ASCII
/// letter, looked up with every ASCII letter's case swapped, resolves to
/// that same entry ([`entry_identity`]). An entry of the root is asked
/// first because its lookup is the destination filesystem's own, even
/// when `root` is a mount point on a parent of another kind. No name to
/// swap: false (assumed case-sensitive).
#[cfg(test)]
fn case_insensitive_at(root: &Path) -> bool {
    case_insensitive_on(&DestinationDisk::ByPath, root)
}

/// [`case_insensitive_at`], the root's own entries read on `disk` — beneath
/// the root a `mirror` pass holds, where it holds one. The directories
/// ABOVE the root, asked last when none of its entries answers, are asked
/// by their paths in every case: they are no part of the destination, and
/// what they answer is whether the filesystem that holds the root's name
/// folds.
fn case_insensitive_on(disk: &DestinationDisk, root: &Path) -> bool {
    let swapped_case = |name: &str| -> String {
        name.chars()
            .map(|c| {
                if c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect()
    };
    let probe = |path: &Path| -> Option<bool> {
        let name = path.file_name()?.to_str()?;
        let swapped = swapped_case(name);
        if swapped == name {
            return None;
        }
        let (identity, _) = entry_identity(path)?;
        Some(
            entry_identity(&path.with_file_name(swapped))
                .is_some_and(|(other, _)| other == identity),
        )
    };
    match disk {
        DestinationDisk::ByPath => {
            if let Ok(listing) = std::fs::read_dir(root) {
                if let Some(answer) = listing
                    .flatten()
                    .take(64)
                    .find_map(|entry| probe(&entry.path()))
                {
                    return answer;
                }
            }
        }
        #[cfg(unix)]
        DestinationDisk::Held { .. } => {
            let probe_beneath = |path: &Path| -> Option<bool> {
                let name = path.file_name()?.to_str()?;
                let swapped = swapped_case(name);
                if swapped == name {
                    return None;
                }
                let (identity, _) = disk.identity(path)?;
                Some(
                    disk.identity(&path.with_file_name(swapped))
                        .is_some_and(|(other, _)| other == identity),
                )
            };
            if let Some(names) = disk.names(root) {
                if let Some(answer) = names
                    .iter()
                    .take(64)
                    .find_map(|name| probe_beneath(&root.join(name)))
                {
                    return answer;
                }
            }
        }
    }
    root.ancestors().find_map(probe).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    //! audit-6 item 1: transfer orchestration glue. `build` / `build_spec`
    //! are pure filter-assembly helpers every transfer/check verb routes
    //! through, so their semantics (glob propagation, size/age parsing,
    //! reference-time capture, malformed-input rejection) are worth
    //! pinning directly.
    use super::*;

    /// JOB_LOGS review cr-jl4fix1-2: a retry's raw names reach a local
    /// source's filter as its own paths where it can hold such names
    /// (Linux: runs in CI).
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_retry_raw_name_reaches_a_local_filter() {
        use std::os::unix::ffi::OsStrExt;
        let names: std::collections::HashSet<PathBuf> = [PathBuf::from("plain.txt")].into();
        let raw: std::collections::HashSet<Vec<u8>> = [b"bad\xff.txt".to_vec()].into();
        let filter = build(&FilterInputs {
            include: &[],
            exclude: &[],
            files_from: None,
            files_from_read: None,
            retry_only: Some(&names),
            retry_left: false,
            retry_only_raw: Some(&raw),
            source_root: None,
            ignore_case: false,
            min_size: None,
            max_size: None,
            min_age: None,
            max_age: None,
            resolved: None,
            retry_unread: None,
            retry_unread_raw: None,
            retry_directories: None,
            retry_directories_raw: None,
        })
        .unwrap();
        let listed = filter.files_from.expect("a list");
        assert!(listed.contains(&PathBuf::from("plain.txt")));
        assert!(listed
            .iter()
            .any(|path| path.as_os_str().as_bytes() == b"bad\xff.txt"));
    }

    /// cr-ecm11-1: a retry's list holds the source ITSELF as the empty
    /// path. It is no name and no line that names nothing: it stays in
    /// the list here, crosses the wire in a field of its own, and is in
    /// the list again at the peer. A list read from a file cannot hold it.
    #[test]
    fn a_retry_lists_the_source_itself_by_a_mark_of_its_own() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let retry: std::collections::HashSet<PathBuf> =
            [PathBuf::new(), PathBuf::from("sub/b.txt")].into();
        let mut retried = inputs(&[], &[]);
        retried.retry_only = Some(&retry);

        let local = build(&retried).unwrap();
        assert_eq!(local.files_from.as_ref(), Some(&retry));
        assert!(
            local.files_from_unnamed.is_empty(),
            "no line that names nothing"
        );
        assert!(local.lists_the_source_itself());

        let spec = build_spec(&retried).unwrap();
        assert!(spec.files_from_root && spec.files_from_set);
        assert_eq!(spec.files_from, ["sub/b.txt"], "never an empty name");
        assert!(spec.files_from_unnamed.is_empty());
        let received = filter_from_spec(spec).unwrap();
        assert_eq!(received.files_from.as_ref(), Some(&retry));
        assert!(received.files_from_unnamed.is_empty());

        // The mark alone is a list in force.
        let alone: std::collections::HashSet<PathBuf> = [PathBuf::new()].into();
        retried.retry_only = Some(&alone);
        let received = filter_from_spec(build_spec(&retried).unwrap()).unwrap();
        assert_eq!(received.files_from.as_ref(), Some(&alone));
        // What it lets pass: the source itself, and no entry by any name.
        let root = Path::new("/srv/Report.txt");
        assert!(received.allows_root_file(Some(Path::new("Report.txt")), root, 1, None));
        assert!(!received.allows_entry(Some(Path::new("Report.txt")), root, 1, None));
        // cr-ecm12-1: and a retry's list is of EXACT paths, here and at
        // the peer: a source that is one file called `sub` or `b.txt`
        // answers to none of them — only to the mark.
        for filter in [&local, &received] {
            assert!(filter.files_from_exact);
            let root = Path::new("/srv/b.txt");
            assert!(filter.allows_root_file(Some(Path::new("b.txt")), root, 1, None));
        }
        let child_only: std::collections::HashSet<PathBuf> = [PathBuf::from("Report.txt")].into();
        retried.retry_only = Some(&child_only);
        let root = Path::new("/srv/Report.txt");
        for filter in [
            build(&retried).unwrap(),
            filter_from_spec(build_spec(&retried).unwrap()).unwrap(),
        ] {
            assert!(filter.files_from_exact);
            assert!(
                !filter.allows_root_file(Some(Path::new("Report.txt")), root, 1, None),
                "a child's name is not the source's"
            );
            assert!(filter.allows_entry(Some(Path::new("Report.txt")), root, 1, None));
        }
        // cr-ecm12-2: and whether its paths are those of this run's own
        // incomplete copies is said with it, here and at the peer.
        for left in [false, true] {
            retried.retry_left = left;
            assert_eq!(build(&retried).unwrap().files_from_left, left);
            assert_eq!(
                filter_from_spec(build_spec(&retried).unwrap())
                    .unwrap()
                    .files_from_left,
                left
            );
        }
        retried.retry_left = false;
        // A list a person wrote names a single-file source by its name.
        let mut listed = inputs(&[], &[]);
        listed.files_from_read = Some(Ok("Report.txt\n"));
        for filter in [
            build(&listed).unwrap(),
            filter_from_spec(build_spec(&listed).unwrap()).unwrap(),
        ] {
            assert!(!filter.files_from_exact);
            assert!(filter.allows_root_file(Some(Path::new("Report.txt")), root, 1, None));
        }
        retried.retry_only = Some(&alone);
        // A list of names holds no such mark: a blank line is no line.
        assert!(FileFilter::files_from_text("\n   \n\nname.txt\n")
            .iter()
            .all(|name| !name.as_os_str().is_empty()));
        let named: std::collections::HashSet<PathBuf> = [PathBuf::from("Report.txt")].into();
        retried.retry_only = Some(&named);
        let spec = build_spec(&retried).unwrap();
        assert!(!spec.files_from_root);
        assert!(!filter_from_spec(spec).unwrap().lists_the_source_itself());
    }

    fn inputs<'a>(include: &'a [String], exclude: &'a [String]) -> FilterInputs<'a> {
        FilterInputs {
            include,
            exclude,
            files_from: None,
            files_from_read: None,
            retry_only: None,
            retry_left: false,
            retry_only_raw: None,
            source_root: None,
            ignore_case: false,
            min_size: None,
            max_size: None,
            min_age: None,
            max_age: None,
            resolved: None,
            retry_unread: None,
            retry_unread_raw: None,
            retry_directories: None,
            retry_directories_raw: None,
        }
    }

    #[test]
    fn build_empty_inputs_yields_unconstrained_filter() {
        let f = build(&inputs(&[], &[])).unwrap();
        assert!(f.include_files.is_empty());
        assert!(f.exclude_files.is_empty());
        assert_eq!(f.min_size, None);
        assert_eq!(f.max_size, None);
        assert_eq!(f.min_age, None);
        assert_eq!(f.max_age, None);
        assert!(
            f.reference_time.is_none(),
            "no age constraint ⇒ no reference_time captured"
        );
    }

    #[test]
    fn build_propagates_globs_and_sizes() {
        let inc = vec!["*.rs".to_string()];
        let exc = vec!["*.tmp".to_string()];
        let mut i = inputs(&inc, &exc);
        i.min_size = Some("10M");
        i.max_size = Some("1G");
        let f = build(&i).unwrap();
        assert_eq!(f.include_files, inc);
        assert_eq!(f.exclude_files, exc);
        // Routes through blit-core's parse_size — cross-check the wiring.
        assert_eq!(f.min_size, Some(parse_size("10M").unwrap()));
        assert_eq!(f.max_size, Some(parse_size("1G").unwrap()));
    }

    #[test]
    fn build_age_constraint_captures_reference_time() {
        let mut i = inputs(&[], &[]);
        i.max_age = Some("7d");
        let f = build(&i).unwrap();
        assert_eq!(f.max_age, Some(parse_duration("7d").unwrap()));
        assert!(
            f.reference_time.is_some(),
            "an age constraint must capture reference_time once at build time"
        );
    }

    #[test]
    fn build_rejects_malformed_glob_with_pointer() {
        let inc = vec!["a[".to_string()]; // unclosed character class
        let err = build(&inputs(&inc, &[])).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid filter pattern"),
            "expected a glob-pattern pointer, got: {err:#}"
        );
    }

    /// EXCLUDE_CASE_MATCHING slice 1b: `validate` refuses, from the
    /// command's words alone, everything `build` refuses about patterns,
    /// sizes and ages — in `build`'s own words — and reads no list file
    /// (the list named here does not exist; `build` fails on it, `validate`
    /// does not look).
    #[test]
    fn validate_refuses_what_build_refuses_without_reading_a_list() {
        let missing = PathBuf::from("no-such-list-for-validate.txt");
        let (include, exclude) = (["*.txt".to_string()], ["{a,é}.tmp".to_string()]);
        let mut good = inputs(&include, &exclude);
        good.files_from = Some(&missing);
        good.ignore_case = true;
        good.min_size = Some("1K");
        good.max_age = Some("7d");
        validate(&good).expect("nothing to refuse, and the list is not read");
        assert!(build(&good).is_err(), "build does read the list");

        let class = ["[aé].txt".to_string()];
        let unclosed = ["[abc".to_string()];
        let mut cases: Vec<(FilterInputs<'_>, &str)> = vec![
            (inputs(&[], &class), "cannot work"),
            (inputs(&class, &[]), "cannot work"),
            (inputs(&[], &unclosed), "is not a valid glob"),
            (inputs(&unclosed, &[]), "is not a valid glob"),
        ];
        let mut any_case = inputs(&[], &class);
        any_case.ignore_case = true;
        cases.push((any_case, "cannot work"));
        // cr-ecm1-2: the case mode is part of what is validated. A pattern
        // nested as deep as the compiler takes as typed is one level too
        // deep once widened.
        let nested = |depth: usize| vec![format!("{}s{}", "{".repeat(depth), "}".repeat(depth))];
        let deepest = (1..2000)
            .take_while(|&depth| validate(&inputs(&[], &nested(depth))).is_ok())
            .last()
            .expect("one level compiles");
        let deep = nested(deepest);
        validate(&inputs(&[], &deep)).expect("as typed, it compiles");
        let mut widened = inputs(&[], &deep);
        widened.ignore_case = true;
        cases.push((widened, "cannot be compiled with --ignore-case"));
        for (flag, words) in [
            ("min_size", "--min-size bogus"),
            ("max_size", "--max-size bogus"),
            ("min_age", "--min-age bogus"),
            ("max_age", "--max-age bogus"),
        ] {
            let mut bad = inputs(&[], &[]);
            match flag {
                "min_size" => bad.min_size = Some("bogus"),
                "max_size" => bad.max_size = Some("bogus"),
                "min_age" => bad.min_age = Some("bogus"),
                _ => bad.max_age = Some("bogus"),
            }
            cases.push((bad, words));
        }
        for (inputs, words) in cases {
            let early = format!("{:#}", validate(&inputs).expect_err(words));
            let late = match build(&inputs) {
                Ok(_) => panic!("build refuses {words} too"),
                Err(error) => format!("{error:#}"),
            };
            assert!(early.contains(words), "{early}");
            assert_eq!(early, late, "one refusal, wherever it is raised");
        }
    }

    #[test]
    fn build_rejects_bad_size_with_flag_context() {
        let mut i = inputs(&[], &[]);
        i.min_size = Some("not-a-size");
        let err = build(&i).unwrap_err();
        assert!(
            format!("{err:#}").contains("--min-size"),
            "expected the --min-size flag in the error, got: {err:#}"
        );
    }

    #[test]
    fn build_spec_maps_age_to_seconds_and_propagates_globs() {
        let inc = vec!["*.log".to_string()];
        let mut i = inputs(&inc, &[]);
        i.min_age = Some("1h");
        let spec = build_spec(&i).unwrap();
        assert_eq!(spec.include, inc);
        assert_eq!(
            spec.min_age_secs,
            Some(parse_duration("1h").unwrap().as_secs())
        );
        assert_eq!(spec.max_age_secs, None);
    }

    /// audit-19: an absolute exclude under the source root is made
    /// source-relative by BOTH builders — `build_spec` before the spec
    /// leaves this host, since the peer never knows this side's root.
    #[test]
    fn an_absolute_exclude_under_the_source_root_becomes_relative_in_build_and_build_spec() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let exc = vec![
            format!("{}", root.join(".java").display()),
            format!("{}/", root.join("a").join(".java").display()),
            "*.tmp".to_string(),
        ];
        let expected = vec![
            "./.java".to_string(),
            "a/.java".to_string(),
            "*.tmp".to_string(),
        ];
        let mut i = inputs(&[], &exc);
        i.source_root = Some(root);
        assert_eq!(build(&i).unwrap().exclude_files, expected, "build");
        assert_eq!(build_spec(&i).unwrap().exclude, expected, "build_spec");
        assert!(resolve_excludes(&exc, Some(root)).unmatchable.is_empty());
    }

    /// audit-19: an absolute exclude that names nothing under the source
    /// root — outside it, the root itself, or any absolute pattern when the
    /// source is remote — is reported unmatchable (the CLI warns).
    /// cr-ecm8-1: and it is in no filter and goes to no peer; it was kept
    /// among the patterns as typed.
    #[test]
    fn an_absolute_exclude_outside_the_source_root_is_unmatchable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = "/nowhere/.java".to_string();
        let the_root = format!("{}", root.display());
        let exc = vec![outside.clone(), the_root.clone(), ".java".to_string()];

        let resolved = resolve_excludes(&exc, Some(root));
        assert_eq!(resolved.unmatchable, vec![outside.clone(), the_root]);
        assert_eq!(
            resolved.patterns,
            [".java"],
            "what cannot match is in no filter"
        );

        let remote = resolve_excludes(&exc, None);
        assert_eq!(
            remote.unmatchable,
            vec![outside, format!("{}", root.display())],
            "no local root: every absolute pattern is unmatchable"
        );
        assert_eq!(remote.patterns, [".java"]);
        let mut i = inputs(&[], &exc);
        i.source_root = Some(root);
        assert_eq!(build_spec(&i).unwrap().exclude, [".java"]);
        assert_eq!(build(&i).unwrap().exclude_files, [".java"]);
    }

    /// A root reached through a symlink still relativizes a pattern
    /// written through the resolved path (macOS `/tmp` is
    /// `/private/tmp`).
    #[cfg(unix)]
    #[test]
    fn an_absolute_exclude_through_a_symlinked_root_becomes_relative() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = std::fs::canonicalize(&real).unwrap();
        let exc = vec![format!("{}", canonical.join(".java").display())];
        let resolved = resolve_excludes(&exc, Some(&link));
        assert_eq!(resolved.patterns, vec!["./.java".to_string()]);
        assert!(resolved.unmatchable.is_empty());
    }

    /// cr-g3fix-2: an absolute glob written through a symlink to the
    /// source, or to a directory inside it, is made relative — the glob
    /// path itself never exists, so only its literal leading part is
    /// resolved and the rest is kept as typed. A path not there yet stays
    /// as written, and a symlink inside the source is not resolved: the walk
    /// does not follow it, so the pattern still names the link, not its
    /// target.
    #[cfg(unix)]
    #[test]
    fn an_absolute_glob_through_a_symlink_becomes_relative() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("keep.txt"), "k").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&src, &alias).unwrap();
        let into_sub = dir.path().join("into_sub");
        std::os::unix::fs::symlink(src.join("sub"), &into_sub).unwrap();
        std::os::unix::fs::symlink(src.join("sub"), src.join("link")).unwrap();
        let exc = vec![
            format!("{}", alias.join("*.txt").display()),
            format!("{}", into_sub.join("*.log").display()),
            format!("{}", alias.join("new").join("*.tmp").display()),
            format!("{}", alias.join("link").display()),
        ];
        let resolved = resolve_excludes(&exc, Some(&src));
        assert_eq!(
            resolved.patterns,
            vec!["./*.txt", "sub/*.log", "new/*.tmp", "./link"]
        );
        assert!(
            resolved.unmatchable.is_empty(),
            "{:?}",
            resolved.unmatchable
        );
    }

    /// Makes each `/`-separated `rel` under `root` as a file (its
    /// directories too).
    fn files(root: &Path, rels: &[&str]) {
        for rel in rels {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
    }

    /// cr-g3fix2-2: the resolved part of a pattern is the disk's own names,
    /// so both builders write it escaped and it matches only itself. Through
    /// an alias into `data[1]`, `*.txt` leaves out `data[1]/private.txt`,
    /// not the unrelated `data1/private.txt` (as glob text `[1]` is a class
    /// naming `data1`), and the typed `*.txt` stays a glob; through an alias
    /// into `set[2]` the anchored rule `./set[[]2[]]` leaves out that
    /// subtree only. cr-g3fix3-2: nor does an escape match an entry spelled
    /// like it — `data[[]1[]]`, `set[[]2[]]` are other names, which the
    /// matcher's text comparison used to leave out too.
    #[cfg(unix)]
    #[test]
    fn a_name_read_from_the_disk_is_matched_literally() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        files(
            &src,
            &[
                "data[1]/private.txt",
                "data[1]/keep.dat",
                "data[1]/notes/n",
                "data1/private.txt",
                "data[[]1[]]/private.txt",
                "data[[]1[]]/notes/n",
                "set[2]/x",
                "set2/x",
                "set[[]2[]]/x",
            ],
        );
        let into_class = dir.path().join("into_class");
        std::os::unix::fs::symlink(src.join("data[1]"), &into_class).unwrap();
        let into_set = dir.path().join("into_set");
        std::os::unix::fs::symlink(src.join("set[2]"), &into_set).unwrap();
        let exc = vec![
            format!("{}", into_class.join("*.txt").display()),
            format!("{}", into_set.display()),
            format!("{}", into_class.join("notes").display()),
        ];
        let mut i = inputs(&[], &exc);
        i.source_root = Some(&src);

        let filter = build(&i).unwrap();
        let allows = |rel: &str| filter.allows_entry(Some(Path::new(rel)), &src.join(rel), 1, None);
        assert!(!allows("data[1]/private.txt"), "the file the exclude names");
        assert!(allows("data[1]/keep.dat"), "the typed glob is still a glob");
        assert!(
            allows("data1/private.txt"),
            "a name the exclude never named"
        );
        assert!(
            !allows("set[2]") && !allows("set[2]/x"),
            "the named subtree"
        );
        assert!(allows("set2/x"), "a name the exclude never named");
        assert!(
            !allows("data[1]/notes") && !allows("data[1]/notes/n"),
            "the named subtree"
        );
        for encoded in [
            "data[[]1[]]/private.txt",
            "set[[]2[]]",
            "set[[]2[]]/x",
            "data[[]1[]]/notes",
            "data[[]1[]]/notes/n",
        ] {
            assert!(
                allows(encoded),
                "{encoded}: spelled like the escape, never named"
            );
        }

        let expected = vec!["data[[]1[]]/*.txt", "./set[[]2[]]", "data[[]1[]]/notes"];
        assert_eq!(filter.exclude_files, expected, "build");
        assert_eq!(build_spec(&i).unwrap().exclude, expected, "build_spec");
        assert!(resolve_excludes(&exc, Some(&src)).unmatchable.is_empty());
    }

    /// cr-g3fix2-2: an alias into a directory named with an unmatched `[`
    /// neither fails nor warns — as glob text `open[x` does not compile, so
    /// a pattern the user wrote correctly failed the run — and it leaves
    /// out that directory.
    #[cfg(unix)]
    #[test]
    fn a_resolved_name_with_an_unmatched_bracket_neither_fails_nor_warns() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        files(&src, &["open[x/private.txt", "open/private.txt"]);
        let into_open = dir.path().join("into_open");
        std::os::unix::fs::symlink(src.join("open[x"), &into_open).unwrap();
        let exc = vec![format!("{}", into_open.display())];
        let mut i = inputs(&[], &exc);
        i.source_root = Some(&src);

        let filter = build(&i).map_err(|e| format!("{e:#}"));
        let spec = build_spec(&i).map_err(|e| format!("{e:#}"));
        assert_eq!(
            filter.as_ref().map(|f| f.exclude_files.clone()),
            Ok(vec!["./open[[]x".to_string()]),
            "build"
        );
        assert_eq!(
            spec.map(|s| s.exclude),
            Ok(vec!["./open[[]x".to_string()]),
            "build_spec"
        );
        assert!(resolve_excludes(&exc, Some(&src)).unmatchable.is_empty());
        let filter = filter.unwrap();
        let allows = |rel: &str| filter.allows_entry(Some(Path::new(rel)), &src.join(rel), 1, None);
        assert!(!allows("open[x") && !allows("open[x/private.txt"));
        assert!(allows("open/private.txt"));
    }

    /// cr-g3fix2-2: off Windows `\` is an ordinary character in a name and
    /// globset's escape in a pattern, so a resolved name holding one must
    /// be escaped to match itself — written as typed, `back\slash` reads
    /// as `backslash`.
    #[cfg(unix)]
    #[test]
    fn a_resolved_name_holding_a_backslash_matches_itself() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        files(&src, &[r"back\slash/private.txt", "backslash/private.txt"]);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(src.join(r"back\slash"), &alias).unwrap();
        let exc = vec![format!("{}", alias.join("*.txt").display())];
        let mut i = inputs(&[], &exc);
        i.source_root = Some(&src);
        let expected = vec![r"back[\]slash/*.txt"];
        assert_eq!(build(&i).unwrap().exclude_files, expected, "build");
        assert_eq!(build_spec(&i).unwrap().exclude, expected, "build_spec");

        let filter = build(&i).unwrap();
        let allows = |rel: &str| filter.allows_entry(Some(Path::new(rel)), &src.join(rel), 1, None);
        assert!(
            !allows(r"back\slash/private.txt"),
            "the file the exclude names"
        );
        assert!(
            allows("backslash/private.txt"),
            "a name the exclude never named"
        );
    }

    /// True when `dir`'s filesystem ignores case: a file made as
    /// `case-probe` opens as `CASE-PROBE`.
    fn case_insensitive(dir: &Path) -> bool {
        let probe = dir.join("case-probe");
        std::fs::write(&probe, b"").unwrap();
        let insensitive = std::fs::File::open(dir.join("CASE-PROBE")).is_ok();
        std::fs::remove_file(&probe).unwrap();
        insensitive
    }

    /// cr-g3fix3-1: spellings only a filesystem's own rule pairs — not
    /// per-character lowercase: final sigma `ς` for a stored `σ`, and NFC
    /// `CAFÉ` for a stored NFD `café` (both on APFS case-insensitive).
    #[cfg(unix)]
    const FILESYSTEM_PAIRS: [(&str, &str); 2] = [("σ", "ς"), ("cafe\u{301}", "CAF\u{c9}")];

    /// True when `dir`'s filesystem resolves `typed` to an entry made as
    /// `stored` (probed with a file of that name, removed again).
    fn pairs(dir: &Path, stored: &str, typed: &str) -> bool {
        let probe = dir.join(stored);
        std::fs::write(&probe, b"").unwrap();
        let paired = std::fs::symlink_metadata(dir.join(typed)).is_ok();
        std::fs::remove_file(&probe).unwrap();
        paired
    }

    /// The one spelling of a walk that forked nowhere.
    fn only(mut spelled: Vec<Vec<Part>>) -> Vec<Part> {
        assert_eq!(spelled.len(), 1, "one spelling expected: {spelled:?}");
        spelled.remove(0)
    }

    /// cr-g3fix4-1: hard-links `dst` to the entry `src` itself — a symlink
    /// stays a symlink (`linkat` without `AT_SYMLINK_FOLLOW`; macOS `link`
    /// and `ln` follow it). False when the filesystem refuses, or followed
    /// the link anyway.
    #[cfg(unix)]
    fn hard_link_entry(src: &Path, dst: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let (from, to) = (c(src), c(dst));
        // SAFETY: both arguments are valid NUL-terminated paths for the call.
        let linked = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                0,
            )
        };
        linked == 0
            && std::fs::symlink_metadata(dst).is_ok_and(|entry| {
                entry.file_type()
                    == std::fs::symlink_metadata(src)
                        .expect("the source entry")
                        .file_type()
            })
    }

    /// cr-g3fix-1: on a case-insensitive filesystem an absolute exclude in
    /// another case names the entry on disk, and both builders — the local
    /// rule and the wire form — spell it the way the disk stores it (every
    /// rule compares case-sensitively). A path that does not exist keeps
    /// its typed case. Skipped where the filesystem is case-sensitive.
    #[test]
    fn an_absolute_exclude_in_another_case_takes_the_stored_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("cache").join("Sub")).unwrap();
        if !case_insensitive(root) {
            eprintln!("skipping: {} is case-sensitive", root.display());
            return;
        }
        let mut exc = vec![
            format!("{}", root.join("CACHE").display()),
            format!("{}", root.join("CACHE").join("SUB").join("*.tmp").display()),
            format!("{}", root.join("Missing").join("X").display()),
        ];
        let mut expected: Vec<String> = ["./cache", "cache/Sub/*.tmp", "Missing/X"]
            .map(String::from)
            .to_vec();
        // cr-g3fix2-1: a symlink to a directory outside the source is
        // spelled as stored too — named as the link, never through its
        // target. Unix only: making a symlink on Windows needs privilege.
        #[cfg(unix)]
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        if cfg!(unix) {
            exc.push(format!("{}", root.join("LINK").display()));
            expected.push("./link".to_string());
        }
        // cr-g3fix3-1: so is a symlink named in a spelling only the
        // filesystem pairs (`ς` for `σ`, NFC `CAFÉ` for NFD `café`), each
        // where the filesystem pairs it.
        #[cfg(unix)]
        for (stored, typed) in FILESYSTEM_PAIRS {
            if !pairs(root, stored, typed) {
                eprintln!(
                    "skipping {typed:?}: {} does not pair it with {stored:?}",
                    root.display()
                );
                continue;
            }
            std::os::unix::fs::symlink(outside.path(), root.join(stored)).unwrap();
            exc.push(format!("{}", root.join(typed).display()));
            expected.push(format!("./{stored}"));
        }
        let mut i = inputs(&[], &exc);
        i.source_root = Some(root);
        assert_eq!(build(&i).unwrap().exclude_files, expected, "build");
        assert_eq!(build_spec(&i).unwrap().exclude, expected, "build_spec");
        assert!(resolve_excludes(&exc, Some(root)).unmatchable.is_empty());
    }

    /// cr-g3fix-1: the spelling walk on any OS, against a stand-in
    /// case-insensitive disk holding `root/cache/Sub/x.txt`: each component
    /// takes the stored name until one holds a glob metacharacter or cannot
    /// be named, and that one and the rest stay as typed.
    #[test]
    fn the_stored_spelling_runs_until_a_component_cannot_be_named() {
        let disk = |path: &Path| {
            let key = path.to_string_lossy().replace('\\', "/").to_lowercase();
            [
                ("root/cache", "cache"),
                ("root/cache/sub", "Sub"),
                ("root/cache/sub/x.txt", "x.txt"),
            ]
            .iter()
            .filter(|(stored, _)| *stored == key)
            .map(|(_, name)| name.to_string())
            .collect::<Vec<_>>()
        };
        let spell = |rest: &[&str]| {
            let rest = rest.iter().map(|c| Part::Typed(c.to_string())).collect();
            written(
                &only(stored_spelling(Path::new("root"), rest, false, disk)),
                false,
            )
        };
        assert_eq!(spell(&["CACHE", "SUB", "X.TXT"]), "cache/Sub/x.txt");
        assert_eq!(
            spell(&["CACHE", "*.TMP", "SUB"]),
            "cache/*.TMP/SUB",
            "a glob component and everything after it stay as typed"
        );
        assert_eq!(
            spell(&["CACHE", "Missing", "SUB"]),
            "cache/Missing/SUB",
            "a component the disk cannot name ends the spelling"
        );
    }

    /// cr-g3fix2-2: the spelling walk on any OS, against a stand-in disk
    /// whose names hold glob syntax. A stored name is read from the disk,
    /// so it is written escaped — `DATA~1`, a Windows short name whose
    /// long name is `data[1]`, must not become the class `data[1]` — and a
    /// literal part, which holds the disk's name already, never ends the
    /// walk the way a typed glob component does. Off Windows a literal `\`
    /// is escaped as well; under the Windows rule it is a separator and
    /// never reaches a name.
    #[test]
    fn a_name_read_from_the_disk_is_escaped_and_never_ends_the_spelling() {
        let disk = |path: &Path| {
            let key = path.to_string_lossy().replace('\\', "/").to_lowercase();
            [("root/data~1", "data[1]"), ("root/data[1]/sub", "Sub")]
                .iter()
                .filter(|(stored, _)| *stored == key)
                .map(|(_, name)| name.to_string())
                .collect::<Vec<_>>()
        };
        let spell = |rest: Vec<Part>, windows: bool| {
            written(
                &only(stored_spelling(Path::new("root"), rest, windows, disk)),
                windows,
            )
        };
        let typed = |c: &str| Part::Typed(c.to_string());
        let literal = |c: &str| Part::Literal(c.to_string());
        for windows in [false, true] {
            assert_eq!(
                spell(vec![typed("DATA~1"), typed("SUB"), typed("*.txt")], windows),
                "data[[]1[]]/Sub/*.txt",
                "a stored name is escaped (windows rule: {windows})"
            );
            assert_eq!(
                spell(
                    vec![literal("data[1]"), typed("SUB"), typed("*.txt")],
                    windows
                ),
                "data[[]1[]]/Sub/*.txt",
                "a literal part holding `[` does not end the walk (windows rule: {windows})"
            );
        }
        assert_eq!(
            written(&[literal(r"back\slash"), typed("*.txt")], false),
            r"back[\]slash/*.txt"
        );
        assert_eq!(
            written(&[literal("a{b}*?"), typed("[!x]")], false),
            "a[{]b[}][*][?]/[!x]",
            "only the literal part is escaped"
        );
    }

    /// cr-g3fix-1, cr-g3fix2-1: the stored name is the entry's own, read
    /// without following it. A symlink reports its own name — never its
    /// target's, which would name another entry than the link the walk
    /// sees, and never none, which kept a differently cased exclude as
    /// typed — a dangling one included; a missing path has none. On a
    /// case-insensitive filesystem a name typed in another case reports
    /// the stored spelling, for the link as for the directory (skipped
    /// with a message where the filesystem is case-sensitive), and so
    /// does a link typed in a spelling only the filesystem pairs
    /// (cr-g3fix3-1; each skipped with a message where it is not paired).
    #[cfg(unix)]
    #[test]
    fn the_stored_name_is_the_entrys_own_even_for_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("dangling")).unwrap();
        let name = |rel: &str| stored_name(&dir.path().join(rel));
        assert_eq!(name("real"), ["real"]);
        assert_eq!(name("link"), ["link"], "the link's own name");
        assert_eq!(name("dangling"), ["dangling"]);
        assert!(name("missing").is_empty());
        // cr-g3fix3-1: a spelling only the filesystem pairs names the link
        // as stored — the pairing is the entry's identity, not a text rule.
        for (stored, typed) in FILESYSTEM_PAIRS {
            if !pairs(dir.path(), stored, typed) {
                eprintln!(
                    "skipping {typed:?}: {} does not pair it with {stored:?}",
                    dir.path().display()
                );
                continue;
            }
            std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join(stored)).unwrap();
            assert_eq!(
                name(typed),
                [stored],
                "the link's stored spelling for {typed:?}"
            );
        }
        if !case_insensitive(dir.path()) {
            eprintln!(
                "skipping the case checks: {} is case-sensitive",
                dir.path().display()
            );
            return;
        }
        assert_eq!(name("REAL"), ["real"]);
        assert_eq!(name("LINK"), ["link"], "the link's stored spelling");
    }

    /// cr-g3fix4-1: a symlink hard-linked under a second name (`σ` and
    /// `alias`, one entry) and typed in a spelling only the filesystem
    /// pairs (`ς`) names both: the filesystem matched one of them and no
    /// API names which (macOS reports the vnode's cached name for either),
    /// so both are excluded — locally and in the wire form, with a note
    /// naming them. Spelled exactly, each still names itself alone. Before,
    /// the pairing fell back to case folding, paired neither, and the
    /// exclude stayed `./ς`, matching nothing, so a mirror deleted the
    /// destination's `σ/`. The same tie for a hard-linked file typed in
    /// another case, where the filesystem ignores case; a second name in
    /// another directory is no tie. Unix (a symlink); skipped with a
    /// message where the link cannot be made or the spellings are not
    /// paired.
    #[cfg(unix)]
    #[test]
    fn a_hard_linked_entry_typed_in_a_paired_spelling_names_every_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir(&root).unwrap();
        let outside = tempfile::tempdir().unwrap();
        if !pairs(&root, "σ", "ς") {
            eprintln!("skipping: {} does not pair ς with σ", root.display());
            return;
        }
        std::os::unix::fs::symlink(outside.path(), root.join("σ")).unwrap();
        if !hard_link_entry(&root.join("σ"), &root.join("alias")) {
            eprintln!("skipping: {} cannot hard-link a symlink", root.display());
            return;
        }
        let name = |rel: &str| stored_name(&root.join(rel));
        assert_eq!(name("ς"), ["alias", "σ"], "a tie names every name");
        assert_eq!(name("σ"), ["σ"], "the exact spelling names itself");
        assert_eq!(name("alias"), ["alias"], "the exact spelling names itself");

        let exc = vec![format!("{}", root.join("ς").display())];
        let mut i = inputs(&[], &exc);
        i.source_root = Some(&root);
        assert_eq!(
            build(&i).unwrap().exclude_files,
            ["./alias", "./σ"],
            "build"
        );
        assert_eq!(
            build_spec(&i).unwrap().exclude,
            ["./alias", "./σ"],
            "build_spec"
        );
        let resolved = resolve_excludes(&exc, Some(&root));
        assert!(resolved.unmatchable.is_empty());
        assert_eq!(
            resolved.expanded,
            [(
                exc[0].clone(),
                vec!["./alias".to_string(), "./σ".to_string()]
            )]
        );
        let exact = vec![format!("{}", root.join("σ").display())];
        let resolved = resolve_excludes(&exact, Some(&root));
        assert_eq!(resolved.patterns, ["./σ"]);
        assert!(resolved.expanded.is_empty(), "no tie when spelled exactly");

        if !case_insensitive(&root) {
            eprintln!(
                "skipping the case checks: {} is case-sensitive",
                root.display()
            );
            return;
        }
        std::fs::write(root.join("hard"), b"h").unwrap();
        std::fs::hard_link(root.join("hard"), root.join("other")).unwrap();
        assert_eq!(name("HARD"), ["hard", "other"], "a hard-linked file's tie");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(root.join("single"), b"s").unwrap();
        std::fs::hard_link(root.join("single"), elsewhere.join("single")).unwrap();
        assert_eq!(
            name("SINGLE"),
            ["single"],
            "one name of the entry in this listing"
        );
    }

    /// cr-g3fix3-1, cr-g3fix4-1: a listing pairs the typed name by the
    /// entry's identity on every platform, tested here against a stand-in
    /// listing on every OS. The name spelled exactly as typed wins with no
    /// lookup; else the first entry that is the typed path's own (the walk
    /// stops there); an identity several names share (a hard-linked entry)
    /// pairs every one of them, sorted — no text folding picks one; and no
    /// such entry pairs nothing.
    #[test]
    fn the_listing_pairs_the_exact_name_else_the_same_entry() {
        let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let mut looked = Vec::new();
        let exact = paired_name("cache", &list(&["Cache", "cache"]), true, |name| {
            looked.push(name.to_string());
            true
        });
        assert_eq!(exact, ["cache"]);
        assert!(
            looked.is_empty(),
            "the exact name needs no lookup: {looked:?}"
        );

        let mut looked = Vec::new();
        let same = paired_name("ς", &list(&["a", "σ", "b"]), false, |name| {
            looked.push(name.to_string());
            name == "σ"
        });
        assert_eq!(same, ["σ"], "the filesystem's pairing");
        assert_eq!(looked, ["a", "σ"], "the walk stops at the first match");
        let nfd = "cafe\u{301}";
        assert_eq!(
            paired_name("CAF\u{c9}", &list(&["x", nfd]), false, |name| name == nfd),
            [nfd]
        );

        let all = |_: &str| true;
        assert_eq!(
            paired_name("ς", &list(&["σ", "alias"]), true, all),
            ["alias", "σ"],
            "several names of one identity: every one, sorted"
        );
        assert_eq!(
            paired_name("HARD", &list(&["other", "hard"]), true, all),
            ["hard", "other"],
            "no case fold picks one"
        );
        let mut looked = Vec::new();
        assert_eq!(
            paired_name("ς", &list(&["x", "σ", "y"]), true, |name| {
                looked.push(name.to_string());
                name == "σ"
            }),
            ["σ"],
            "a shared identity with one name in this listing"
        );
        assert_eq!(looked, ["x", "σ", "y"], "a shared identity walks it all");
        assert!(paired_name("ς", &list(&["σ", "x"]), false, |_| false).is_empty());
    }

    /// cr-g3fix4-1: a walk that meets a tie forks — one spelling per name,
    /// each continued below it — and both builders write one pattern per
    /// spelling. Against a stand-in disk on every OS, under both rules.
    #[test]
    fn a_tie_forks_the_spelling_into_one_pattern_per_name() {
        let disk = |path: &Path| -> Vec<String> {
            match path.to_string_lossy().replace('\\', "/").as_str() {
                "root/ς" => vec!["alias".into(), "σ".into()],
                "root/alias/X" | "root/σ/X" => vec!["x".into()],
                "root/cache" => vec!["cache".into()],
                _ => Vec::new(),
            }
        };
        let spell = |rest: &[&str], windows: bool| -> Vec<String> {
            let rest = rest.iter().map(|c| Part::Typed(c.to_string())).collect();
            stored_spelling(Path::new("root"), rest, windows, disk)
                .iter()
                .map(|parts| written(parts, windows))
                .collect()
        };
        for windows in [false, true] {
            assert_eq!(spell(&["ς"], windows), ["./alias", "./σ"]);
            assert_eq!(
                spell(&["ς", "X", "*.tmp"], windows),
                ["alias/x/*.tmp", "σ/x/*.tmp"],
                "each fork continues below its name"
            );
            assert_eq!(spell(&["cache", "Y"], windows), ["cache/Y"]);
            assert_eq!(spell(&["Missing"], windows), ["./Missing"]);
        }
    }

    /// cr-g3fix4-1: on Windows a listing pairs the typed name by the
    /// entry's identity too — volume serial number and file index, read
    /// without following a reparse point — never by case folding: `CACHE`
    /// names a file `cache`; hard-linked as `alias` beside it, both; with
    /// its second name in another directory, `cache` alone; and `ς` names
    /// `σ` where NTFS pairs them (skipped with a message where it does
    /// not). Runs on CI's Windows leg (std's hard links need no privilege
    /// there).
    #[cfg(windows)]
    #[test]
    fn a_windows_listing_pairs_by_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("a");
        let elsewhere = dir.path().join("b");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(root.join("cache"), b"c").unwrap();
        std::fs::create_dir(root.join("Dir")).unwrap();
        let name = |rel: &str| stored_name(&root.join(rel));
        assert_eq!(name("CACHE"), ["cache"]);
        assert_eq!(name("DIR"), ["Dir"]);
        std::fs::hard_link(root.join("cache"), elsewhere.join("cache")).unwrap();
        assert_eq!(name("CACHE"), ["cache"], "the other name is elsewhere");
        std::fs::hard_link(root.join("cache"), root.join("alias")).unwrap();
        assert_eq!(name("CACHE"), ["alias", "cache"], "a tie names both");
        assert_eq!(name("cache"), ["cache"], "the exact spelling names itself");
        if pairs(&root, "σ", "ς") {
            std::fs::write(root.join("σ"), b"s").unwrap();
            assert_eq!(name("ς"), ["σ"], "NTFS's pairing, by identity");
        } else {
            eprintln!("skipping: {} does not pair ς with σ", root.display());
        }
    }

    /// Windows forms: either slash, any case, verbatim and UNC prefixes.
    /// Pure string logic, so it runs (and can fail) on every OS.
    #[test]
    fn windows_absolute_excludes_compare_case_insensitively_with_either_slash() {
        let relative = |pattern: &str, root: &str, windows: bool| {
            relative_to_root(pattern, root, windows).map(|rest| {
                written(
                    &rest.into_iter().map(Part::Typed).collect::<Vec<_>>(),
                    windows,
                )
            })
        };
        assert!(is_absolute_pattern(r"C:\Users\me\.java", true));
        assert!(is_absolute_pattern("c:/Users/me", true));
        assert!(is_absolute_pattern(r"\\server\share\x", true));
        assert!(!is_absolute_pattern(r"C:\Users\me", false));
        assert!(!is_absolute_pattern(".java", true));
        assert_eq!(
            relative(r"C:\Users\Me\.java", r"c:\users\me", true).as_deref(),
            Some("./.java")
        );
        assert_eq!(
            relative(r"C:\Users\me\a\.java", r"\\?\C:\Users\me", true).as_deref(),
            Some("a/.java")
        );
        assert_eq!(
            relative(r"\\srv\share\d\x", r"\\?\UNC\srv\share\d", true).as_deref(),
            Some("./x")
        );
        assert_eq!(relative(r"D:\Users\me\.java", r"C:\Users\me", true), None);
        assert_eq!(relative(r"\srv\share\d\x", r"\\srv\share\d", true), None);
        assert_eq!(
            relative("/Users/Me/.java", "/Users/me", false),
            None,
            "case matters off Windows"
        );
    }

    /// cr-g3fix4-4: under the Windows rule an absolute exclude keeps a
    /// bracket class's `\` — `back[s\]lash` is one component, a class
    /// holding `s` and `\`, as globset reads it there. Before, every `\`
    /// of an absolute pattern was a separator, so it became
    /// `back[s/]lash`, whose class matches a real separator: the filter
    /// left out the unrelated `back/lash` too. The prefixes still read as
    /// before. String handling and a filter over the output, so it runs on
    /// every OS (the `build`/`build_spec` part under this host's rule).
    #[test]
    fn a_windows_absolute_exclude_keeps_a_bracket_class_backslash() {
        let relative = |pattern: &str, root: &str| {
            relative_to_root(pattern, root, true)
                .map(|rest| written(&rest.into_iter().map(Part::Typed).collect::<Vec<_>>(), true))
        };
        assert_eq!(
            relative(r"C:\src\back[s\]lash", r"C:\src").as_deref(),
            Some(r"./back[s\]lash")
        );
        assert_eq!(
            relative(r"C:\src\a\back[s\]lash\x", r"\\?\C:\src").as_deref(),
            Some(r"a/back[s\]lash/x")
        );
        assert_eq!(
            relative(r"\\srv\share\d\[\]x", r"\\?\UNC\srv\share\d").as_deref(),
            Some(r"./[\]x")
        );

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let exc = vec![format!(r"{}/back[s\]lash", root.display())];
        let resolved = resolve_excludes_on(&exc, Some(root), true);
        assert_eq!(resolved.patterns, [r"./back[s\]lash"]);
        assert!(resolved.unmatchable.is_empty());
        let mut filter = FileFilter::default();
        filter.exclude_files = resolved.patterns;
        let allows = |rel: &str| filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None);
        assert!(!allows("backslash/saved.txt"), "the class names `s`");
        assert!(
            allows("back/lash/saved.txt"),
            "a separator is no member of the class"
        );

        let mut i = inputs(&[], &exc);
        i.source_root = Some(root);
        assert_eq!(build(&i).unwrap().exclude_files, [r"./back[s\]lash"]);
        assert_eq!(build_spec(&i).unwrap().exclude, [r"./back[s\]lash"]);
    }

    /// cr-g3fix5-4: under the Windows rule a source root, a resolved root
    /// and a verbatim or UNC prefix are literal paths, split at every `\`
    /// and `/` — the root `C:\data[1\test]\src` names the directories
    /// `data[1` and `test]` — and so is the leading part of a pattern
    /// compared with one, typed with either slash; only the typed text
    /// below the root keeps a bracket class's `\` (cr-g3fix4-4). Before, a
    /// root was split bracket-aware too, its `[1\test]` read as one class,
    /// and a pattern spelling the root with `/` relativized to nothing (the
    /// exclude reported unmatchable and dropped). Pure string logic, so it
    /// runs (and can fail) on every OS.
    #[test]
    fn a_windows_literal_root_is_split_at_every_separator() {
        let relative = |pattern: &str, root: &str| {
            relative_to_root(pattern, root, true)
                .map(|rest| written(&rest.into_iter().map(Part::Typed).collect::<Vec<_>>(), true))
        };
        let root = r"C:\data[1\test]\src";
        for pattern in [
            r"C:/data[1/test]/src/cache",
            r"C:\data[1\test]\src\cache",
            r"c:\DATA[1/Test]\src/cache",
        ] {
            assert_eq!(
                relative(pattern, root).as_deref(),
                Some("./cache"),
                "{pattern}"
            );
            assert_eq!(
                relative(pattern, r"\\?\C:\data[1\test]\src").as_deref(),
                Some("./cache"),
                "{pattern} under the verbatim root"
            );
        }
        assert_eq!(
            relative(r"C:/data[1/test]/src/a/back[s\]lash", root).as_deref(),
            Some(r"a/back[s\]lash"),
            "below the root a class keeps its `\\`"
        );
        assert_eq!(
            relative(r"\\srv\share\d[1\x]\y\z", r"\\?\UNC\srv\share\d[1\x]").as_deref(),
            Some("y/z")
        );
        assert_eq!(relative(r"C:\data[1\test]\other\x", root), None);
        assert_eq!(relative(root, root), None, "the root itself names nothing");

        // Through the resolved root: the resolved prefix is a literal path,
        // the rest typed pattern text.
        assert_eq!(
            resolved_parts(
                Path::new(r"\\?\C:\data[1\test]\src\sub"),
                r"\back[s\]lash",
                root,
                true
            ),
            Some(vec![
                Part::Literal("sub".into()),
                Part::Typed(r"back[s\]lash".into())
            ])
        );
        assert_eq!(
            resolved_parts(Path::new(root), "/cache", r"\\?\C:\data[1\test]\src", true),
            Some(vec![Part::Typed("cache".into())])
        );
        assert_eq!(resolved_parts(Path::new(root), "", root, true), None);

        // One component of the literal reading holds glob syntax only on
        // its own: a `[` that never closes inside it is a name's character.
        for (component, windows, glob) in [
            ("data[1", true, false),
            ("test]", true, false),
            ("data[1", false, false),
            ("data[1]", true, true),
            ("a*", true, true),
            ("{a,b}", true, true),
            (r"a\b", false, true),
        ] {
            assert_eq!(
                holds_glob_syntax(component, windows),
                glob,
                "{component} (windows rule: {windows})"
            );
        }
    }

    /// cr-g3fix5-4: a pattern that reaches the source through a symlink
    /// whose path holds a directory named with an unclosed `[` (`a[1`,
    /// with `b]` inside it) is resolved through it: such a `[` opens no
    /// class in its component, so the walk of the pattern's leading
    /// ancestors goes on past it. Before, the walk stopped at `a[1` and
    /// the exclude was reported unmatchable. Unix: making a symlink on
    /// Windows needs privilege.
    #[cfg(unix)]
    #[test]
    fn a_pattern_through_an_alias_named_with_an_unclosed_bracket_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("cache")).unwrap();
        let alias = dir.path().join("a[1").join("b]");
        std::fs::create_dir_all(&alias).unwrap();
        std::os::unix::fs::symlink(&root, alias.join("link")).unwrap();
        let exc = vec![format!("{}/link/cache", alias.display())];
        let resolved = resolve_excludes_on(&exc, Some(&root), false);
        assert_eq!(resolved.patterns, ["./cache"]);
        assert!(resolved.unmatchable.is_empty());
    }

    /// cr-g3fix-3: relative patterns reach both builders — and so the wire
    /// form — with `\` written `/` under the Windows rule. Under the Unix
    /// rule `\` is no separator but globset's escape, and each escape is
    /// written in the class dialect with the same meaning (cr-g3fix4-3:
    /// `.\cache` is the name `.cache` there, so it is written `.cache`); a
    /// trailing lone `\` stays for validation to refuse. An absolute pattern
    /// that cannot match stays as typed either way. Pure string logic, so
    /// both rules run on every OS.
    #[test]
    fn relative_excludes_take_forward_slashes_under_the_windows_rule() {
        let exc: Vec<String> = [r".\cache", r"cache\", r"a\.java", "*.tmp"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            resolve_excludes_on(&exc, None, true).patterns,
            ["./cache", "cache/", "a/.java", "*.tmp"]
        );
        assert_eq!(
            resolve_excludes_on(&exc, None, false).patterns,
            [".cache", r"cache\", "a.java", "*.tmp"]
        );

        let mut mixed = exc.clone();
        mixed.push(r"C:\elsewhere\x".to_string());
        let windows = resolve_excludes_on(&mixed, None, true);
        assert_eq!(
            windows.patterns,
            ["./cache", "cache/", "a/.java", "*.tmp"],
            "and the drive path, which cannot match, is in no filter (cr-ecm8-1)"
        );
        assert_eq!(windows.unmatchable, [r"C:\elsewhere\x"]);
        let unix = resolve_excludes_on(&mixed, None, false);
        assert_eq!(
            unix.patterns,
            [".cache", r"cache\", "a.java", "*.tmp", "C:elsewherex"],
            "no absolute pattern off Windows"
        );
        assert!(unix.unmatchable.is_empty());

        // cr-g3fix3-3: normalized where it is typed, `.\cache` reaches the
        // filter (and the wire) as `./cache` and still anchors; a bracket
        // class keeps its `\` there too, as globset reads it.
        let typed: Vec<String> = [r".\cache", r"data[\]x\y"].map(String::from).to_vec();
        let written = resolve_excludes_on(&typed, None, true).patterns;
        assert_eq!(written, ["./cache", r"data[\]x/y"]);
        let mut filter = FileFilter::default();
        filter.exclude_files = written;
        let allows = |rel: &str| filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None);
        assert!(!allows("cache/x"), "anchored to the root");
        assert!(allows("a/cache/x"), "a nested cache is not named");
    }

    /// cr-g3fix4-3: a Unix user's typed escape never leaves this host as a
    /// bare `\`, which a Windows peer reads as a separator: `./a\b` (the
    /// name `ab` here) is written `./ab`, so a Windows peer's deletion
    /// scope leaves out `ab` — not `a/b` — exactly as this side's walk
    /// does. A class keeps its `\`; an absolute pattern's typed parts are
    /// written the same way. Both rules run on every OS (the absolute part
    /// on Unix, where a tempdir is an absolute path under the Unix rule).
    #[test]
    fn a_typed_unix_escape_names_the_same_path_under_either_rule() {
        let exc: Vec<String> = [r"./a\b", r"x\*y", r"[\]z", r"p\\q", "./cache"]
            .map(String::from)
            .to_vec();
        let written = resolve_excludes_on(&exc, None, false).patterns;
        assert_eq!(written, ["./ab", "x[*]y", r"[\]z", r"p[\]q", "./cache"]);
        for windows in [false, true] {
            let excluded =
                |rel: &str| crate::fs_enum::excluded_under_rule(&written, windows, Path::new(rel));
            assert!(
                excluded("ab/saved.txt"),
                "the name typed as a\\b (windows rule: {windows})"
            );
            assert!(
                !excluded("a/b/saved.txt"),
                "a/b was never named (windows rule: {windows})"
            );
            assert!(excluded("x*y"), "x*y (windows rule: {windows})");
            assert!(!excluded("x/zy"), "x/zy (windows rule: {windows})");
        }
        let host = resolve_excludes_on(&exc, None, cfg!(windows)).patterns;
        assert_eq!(build(&inputs(&[], &exc)).unwrap().exclude_files, host);
        assert_eq!(build_spec(&inputs(&[], &exc)).unwrap().exclude, host);
        // cr-ecm3-3: an include goes to a peer in the same dialect. (It was
        // "passed as typed" — cr-g3fix4-3's known gap, on the belief that
        // an include takes no part in a deletion scope. It defines one.)
        let include = [r"a\*b".to_string()];
        assert_eq!(
            build_spec(&inputs(&include, &[])).unwrap().include,
            wire_includes(&include, cfg!(windows)),
            "--include is written for the peer as --exclude is"
        );

        if cfg!(unix) {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let absolute = vec![
                format!(r"{}/a\b", root.display()),
                format!(r"{}/sub/x\*y", root.display()),
            ];
            assert_eq!(
                resolve_excludes_on(&absolute, Some(root), false).patterns,
                ["./ab", "sub/x[*]y"]
            );
        }
    }

    /// cr-g3fix4-2, cr-g3fix5-2: a path rule of the mirror's deletion
    /// scope is read component by component at the destination — tested
    /// against a stand-in destination on every OS that ignores case. A
    /// literal component (a one-member class read as its character) matches
    /// its own spelling and each name the destination pairs with it in that
    /// directory (a tie: every name), before or after a glob component;
    /// `**` spans any number of components (at least one when last); any
    /// other glob component is matched as written (cr-g3fix6-1), across `/`
    /// when it holds `*` or `?` (as globset reads it in this filter); the
    /// anchor is kept. cr-g3fix4-2's respelling stopped at the first glob
    /// component, so `**/cache`, `*/cache`, `cache/s*b/x` and `*/ς` named
    /// none of the destination's own spellings past it. A path rule with
    /// no literal component is not read here (the filter matches it as
    /// written).
    #[test]
    fn a_deletion_scope_path_rule_is_read_component_by_component() {
        let disk = |path: &Path| -> Vec<String> {
            match path.to_string_lossy().replace('\\', "/").as_str() {
                "dst/cache" => vec!["Cache".into()],
                "dst/Cache/sub" => vec!["SUB".into()],
                "dst/Cache/s1b/x" => vec!["X".into()],
                "dst/data[1]" => vec!["DATA[1]".into()],
                "dst/ς" => vec!["alias".into(), "σ".into()],
                "dst/q/ς" => vec!["alias".into()],
                "dst/x/cache" | "dst/xa/cache" | "dst/Xa/cache" => vec!["Cache".into()],
                "dst/a/b/cache" => vec!["CACHE".into()],
                _ => Vec::new(),
            }
        };
        let reads = |pattern: &str, windows: bool| {
            DestinationNames::new(
                Path::new("dst"),
                &[pattern.to_string()],
                windows,
                false,
                || true,
                Box::new(disk),
                Default::default(),
            )
            .unwrap_or_else(|| panic!("{pattern} is read at the destination"))
        };
        let cases: [(&str, &[&str], &[&str]); 12] = [
            (
                "./cache",
                &["Cache", "Cache/saved.txt"],
                &["x/Cache", "Cachex"],
            ),
            ("./cache/", &["Cache/saved.txt"], &["x/Cache"]),
            (
                "cache/sub/*.tmp",
                &["Cache/SUB/a.tmp"],
                &["Cache/SUB/A.TMP", "Cache/SUB/a.txt", "Cache/a.tmp"],
            ),
            (
                "cache/s*b/x",
                &["Cache/s1b/X/saved.txt", "Cache/sub/x", "Cache/s/b/x"],
                &["Cache/s1b/y"],
            ),
            (
                "./cache/missing/x",
                &["Cache/missing/x"],
                &["Cache/Missing/x"],
            ),
            ("./data[[]1[]]", &["DATA[1]/f"], &["data1/f"]),
            ("./ς", &["alias", "σ/f"], &["other"]),
            (
                "**/cache",
                &["Cache/f", "x/Cache/saved.txt", "a/b/CACHE/saved.txt"],
                &["x/other", "a/b/other/cache2"],
            ),
            (
                "*/cache",
                &["x/Cache/saved.txt", "a/b/CACHE"],
                &["Cache/f", "x/other"],
            ),
            (
                "X*/cache",
                &["Xa/Cache/saved.txt"],
                &["xa/Cache", "ya/Cache"],
            ),
            ("*/ς", &["q/alias/f"], &["q/other", "alias"]),
            ("./cache/**", &["Cache/f", "Cache/d/f"], &["Cache"]),
        ];
        for (pattern, out, kept) in cases {
            let names = reads(pattern, false);
            for rel in out {
                assert!(
                    names.protects(Path::new(rel)),
                    "{pattern}: {rel} is out of the deletion scope"
                );
            }
            for rel in kept {
                assert!(
                    !names.protects(Path::new(rel)),
                    "{pattern}: {rel} stays in the deletion scope"
                );
            }
        }
        assert!(
            reads(r".\cache", true).protects(Path::new("Cache")),
            "the Windows rule reads `\\` as a separator"
        );
        assert!(
            DestinationNames::new(
                Path::new("dst"),
                &["*/*.TMP".to_string()],
                false,
                false,
                || true,
                Box::new(disk),
                Default::default(),
            )
            .is_none(),
            "a path rule with no literal component is not read at the destination"
        );
        for (component, name) in [
            ("[*]x[?]", Some("*x?")),
            ("a[]]b[[]", Some("a]b[")),
            (r"[\]", Some(r"\")),
            ("a,b-!^]", Some("a,b-!^]")),
            ("[ab]", None),
            ("[!a]", None),
            ("[^]", None),
            ("a*", None),
            ("{a,b}", None),
            (r"a\b", None),
            ("[x", None),
            (".", None),
            ("..", None),
            ("", None),
        ] {
            assert_eq!(plain_name(component, false).as_deref(), name, "{component}");
        }
        assert_eq!(plain_name(r"[\]", true), None, "no Windows name holds `\\`");
        for (body, components) in [
            ("a/b*/c", Some(vec!["a", "b*", "c"])),
            ("{a/b,c}/d", None),
            ("a[/]b/c", None),
            (r"a\/b/c", None),
            ("a//b", None),
        ] {
            assert_eq!(
                path_components(body, false),
                components.map(|parts| parts.into_iter().map(String::from).collect::<Vec<_>>()),
                "{body}"
            );
        }
    }

    /// cr-g3fix4-2: at a real destination the deletion scope also names the
    /// destination's own spelling of an excluded entry — `./cache` names
    /// `Cache`, `a/b` names `A/B`, and the any-depth name `name` names
    /// `NAME` when the destination ignores case. The filter as the source
    /// spelled it named none of them (the reported deletion). cr-g3fix5-2:
    /// the destination is read as the walk visits it, so the patterns
    /// themselves stay as given. Skipped with a message where the
    /// filesystem is case-sensitive.
    #[test]
    fn the_deletion_scope_names_the_destinations_own_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        for rel in [
            "Cache/saved.txt",
            "A/B/saved.txt",
            "x/NAME/saved.txt",
            "other/x",
        ] {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        if !case_insensitive(dst) {
            eprintln!("skipping: {} is case-sensitive", dst.display());
            return;
        }
        let mut filter = FileFilter::default();
        filter.exclude_files = ["./cache", "a/b", "name"].map(String::from).to_vec();
        let allows = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), &dst.join(rel), 1, None)
        };
        assert!(
            allows(&filter, "Cache/saved.txt"),
            "as the source spelled it, the filter names none of them"
        );
        let scoped = destination_scope(&filter, dst, &[]);
        assert_eq!(scoped.exclude_files, ["./cache", "a/b", "name"]);
        for rel in ["Cache/saved.txt", "A/B/saved.txt", "x/NAME/saved.txt"] {
            assert!(!allows(&scoped, rel), "{rel}: out of the deletion scope");
        }
        assert!(allows(&scoped, "other/x"), "other/x is still in scope");
        assert!(
            allows(&scoped, "A/keep.txt"),
            "A/keep.txt is still in scope"
        );
    }

    /// cr-g3fix5-2: at a real destination that ignores case, an exclude
    /// with a glob component also names the destination's own spelling of
    /// the literal components after it — `**/cache` names `x/Cache`,
    /// `a/b/CACHE` and a top-level `Cache`; `*/cache` names the first two
    /// (a component before `cache` required) — while the filter as the
    /// source spelled it names none of them (the reported deletion).
    /// Skipped with a message where the filesystem is case-sensitive.
    #[test]
    fn the_deletion_scope_names_the_destinations_spelling_after_a_glob_component() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        for rel in [
            "x/Cache/saved.txt",
            "a/b/CACHE/saved.txt",
            "Cache/top.txt",
            "x/other.txt",
        ] {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        if !case_insensitive(dst) {
            eprintln!("skipping: {} is case-sensitive", dst.display());
            return;
        }
        let allows = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), &dst.join(rel), 1, None)
        };
        let cases: [(&str, &[&str], &[&str]); 2] = [
            (
                "**/cache",
                &["x/Cache/saved.txt", "a/b/CACHE/saved.txt", "Cache/top.txt"],
                &["x/other.txt"],
            ),
            (
                "*/cache",
                &["x/Cache/saved.txt", "a/b/CACHE/saved.txt"],
                &["Cache/top.txt", "x/other.txt"],
            ),
        ];
        for (pattern, out, kept) in cases {
            let mut filter = FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            let scoped = destination_scope(&filter, dst, &[]);
            for rel in out {
                assert!(
                    allows(&filter, rel),
                    "{pattern}: {rel}: as the source spelled it, the filter names it not"
                );
                assert!(
                    !allows(&scoped, rel),
                    "{pattern}: {rel}: out of the deletion scope"
                );
            }
            for rel in kept {
                assert!(allows(&scoped, rel), "{pattern}: {rel}: still in scope");
            }
        }
    }

    /// cr-g3fix5-1: a literal any-depth name is read in each directory the
    /// walk visits through the destination's own lookup — tested against a
    /// stand-in destination on every OS that pairs `σ` with a stored `ς`
    /// under `x`, and with two names of one hard-linked entry under `t` (a
    /// tie: both are out of scope). The entry the destination pairs, and
    /// everything below it, is out of the deletion scope; other entries
    /// are not. Asked in walk order (depth first), each name is looked up
    /// once per directory, never per entry; an ASCII name is not looked up
    /// at a destination that compares case (nothing but its own spelling,
    /// which the filter names already, can pair with it), and is at one
    /// that ignores case.
    #[test]
    fn the_deletion_scope_reads_a_literal_name_once_per_visited_directory() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let stand_in = |lookups: Arc<AtomicUsize>| -> Box<StoredNames> {
            Box::new(move |path: &Path| {
                lookups.fetch_add(1, Ordering::SeqCst);
                match path.to_string_lossy().replace('\\', "/").as_str() {
                    "dst/σ" => vec!["σ".into()],
                    "dst/x/σ" => vec!["ς".into()],
                    "dst/t/σ" => vec!["alias".into(), "Σ".into()],
                    "dst/x/cache" => vec!["Cache".into()],
                    _ => Vec::new(),
                }
            })
        };
        let patterns = ["σ", "cache", "./a/b"].map(String::from).to_vec();
        let lookups = Arc::new(AtomicUsize::new(0));
        let names = DestinationNames::new(
            Path::new("dst"),
            &patterns,
            false,
            false,
            || false,
            stand_in(lookups.clone()),
            Default::default(),
        )
        .expect("a literal name is read at the destination");
        for (rel, protected) in [
            ("σ", true),
            ("x", false),
            ("x/a.txt", false),
            ("x/ς", true),
            ("x/ς/deep/file.txt", true),
            ("x/σx", false),
            ("x/Cache/saved.txt", false),
            ("x/zz", false),
            ("t", false),
            ("t/alias", true),
            ("t/Σ/saved.txt", true),
            ("t/keep", false),
            ("ς", false),
        ] {
            assert_eq!(names.protects(Path::new(rel)), protected, "{rel}");
        }
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            4,
            "σ once in each visited directory (dst, dst/x, dst/x/Cache, dst/t); cache never"
        );

        let lookups = Arc::new(AtomicUsize::new(0));
        let names = DestinationNames::new(
            Path::new("dst"),
            &patterns,
            false,
            false,
            || true,
            stand_in(lookups.clone()),
            Default::default(),
        )
        .expect("names to read");
        assert!(names.protects(Path::new("x/Cache/saved.txt")));
        assert!(names.protects(Path::new("x/ς")));
        assert!(!names.protects(Path::new("x/other")));
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            5,
            "σ and cache once in each of dst and dst/x; the path rule's `a` once, in dst"
        );
        assert!(
            DestinationNames::new(
                Path::new("dst"),
                &[],
                false,
                false,
                || panic!("no rule: the case rule is not asked"),
                stand_in(Arc::default()),
                Default::default(),
            )
            .is_none(),
            "no exclude, nothing read"
        );
    }

    /// cr-g3fix6-1: glob text is read at the destination exactly as written
    /// — a class keeps every member typed — never under a fold of its text,
    /// which changed a class's membership: `[A-z]` folded to `[A-Z]` lost
    /// `_` and the other punctuation between `Z` and `a`, and NFC composed
    /// the two members of an NFD class `[é]` into one. Tested against a
    /// stand-in destination that ignores case and pairs `cache` with a
    /// stored `Cache` under `_y`, `ex`, `Xa` and `xa`: `[A-z]*/cache` names
    /// `_y/Cache` (not `0y/Cache`: `0` is below `A`), the NFD class
    /// `[é]*/cache` names `ex/Cache` (its `e` is a member), `X*/cache`
    /// names `Xa/Cache` but not `xa/Cache`. A glob component is compiled
    /// from its typed text. A glob name and a glob rule with no literal
    /// component are not read here at all: the filter matches them as
    /// written. Pure, so it runs (and can fail) on every OS.
    #[test]
    fn a_glob_is_matched_as_written_at_the_destination() {
        let disk = |path: &Path| -> Vec<String> {
            match path.to_string_lossy().replace('\\', "/").as_str() {
                "dst/_y/cache" | "dst/0y/cache" | "dst/ex/cache" | "dst/Xa/cache"
                | "dst/xa/cache" => vec!["Cache".into()],
                _ => Vec::new(),
            }
        };
        let reads = |pattern: &str| {
            DestinationNames::new(
                Path::new("dst"),
                &[pattern.to_string()],
                false,
                false,
                || true,
                Box::new(disk),
                Default::default(),
            )
        };
        let cases: [(&str, &str, &[&str], &[&str]); 3] = [
            (
                "[A-z]*/cache",
                "[A-z]*",
                &["_y/Cache/saved.txt"],
                &["0y/Cache/saved.txt"],
            ),
            (
                "[e\u{301}]*/cache",
                "[e\u{301}]*",
                &["ex/Cache/saved.txt"],
                &[],
            ),
            (
                "X*/cache",
                "X*",
                &["Xa/Cache/saved.txt"],
                &["xa/Cache/saved.txt"],
            ),
        ];
        for (pattern, typed, out, kept) in cases {
            let names = reads(pattern).unwrap_or_else(|| panic!("{pattern} is read"));
            match names.paths.as_slice() {
                [steps] => match steps.first() {
                    Some(Step::Glob { glob, .. }) => assert_eq!(
                        glob.glob().glob(),
                        typed,
                        "{pattern}: the glob component is compiled from its typed text"
                    ),
                    _ => panic!("{pattern}: a glob component first"),
                },
                _ => panic!("{pattern}: one path rule"),
            }
            for rel in out {
                assert!(
                    names.protects(Path::new(rel)),
                    "{pattern}: {rel} is out of the deletion scope"
                );
            }
            for rel in kept {
                assert!(
                    !names.protects(Path::new(rel)),
                    "{pattern}: {rel} stays in the deletion scope"
                );
            }
        }
        for pattern in ["c?ch\u{e9}", "*\u{3c3}", "[a-z]*.tmp", "*/*.TMP"] {
            assert!(
                reads(pattern).is_none(),
                "{pattern}: no literal component, matched as written by the filter"
            );
        }
    }

    /// cr-g3fix6-3: `**/*/missing` used to retain a crossing-glob start
    /// at every depth. Each destination entry then rejoined and matched
    /// every suffix. The combined `**/` matcher has at most one open start
    /// and one state after the glob, so work for each entry grows with its
    /// depth. The prefix case exercises a `**` reached after a literal.
    #[test]
    fn recursive_prefix_before_a_crossing_glob_keeps_bounded_states() {
        for (pattern, prefix) in [("**/*/missing", ""), ("prefix/**/a*b/missing", "prefix/")] {
            let names = DestinationNames::new(
                Path::new("dst"),
                &[pattern.to_string()],
                false,
                false,
                || false,
                Box::new(|_| Vec::new()),
                Default::default(),
            )
            .expect("a literal after the crossing glob");
            for depth in [1, 20, 160] {
                let branch = format!("{prefix}{}", vec!["ab"; depth].join("/"));
                assert!(
                    !names.protects(Path::new(&format!("{branch}/other"))),
                    "{pattern}: an unrelated entry remains in scope"
                );
                let chain = names.chain.lock();
                let states = &chain.last().expect("parent of other").states[0];
                assert!(
                    states.len() <= 2,
                    "{pattern}: {depth} levels retained {} states",
                    states.len()
                );
                drop(chain);
                assert!(
                    names.protects(Path::new(&format!("{branch}/missing"))),
                    "{pattern}: the literal after the glob is still protected"
                );
            }
            if pattern.starts_with("prefix/") {
                assert!(
                    names.protects(Path::new("prefix/a/long/b/missing")),
                    "a crossing glob still spans separators after the recursive prefix"
                );
                assert!(!names.protects(Path::new("prefix/a/long/b/other")));
            }
        }
    }

    /// G3b O2: a crossing glob after a combined `**/glob` must not keep
    /// one open suffix for every ancestor. `*y` can absorb separators,
    /// `a*y` has a fixed prefix, and `??y` has a bounded width. All three
    /// used to retain a state per level although no `missing` entry exists.
    #[test]
    fn crossing_glob_after_recursive_prefix_keeps_bounded_states() {
        for pattern in ["**/*x/*y/missing", "**/*x/a*y/missing", "**/*x/??y/missing"] {
            let names = DestinationNames::new(
                Path::new("dst"),
                &[pattern.to_string()],
                false,
                false,
                || false,
                Box::new(|_| Vec::new()),
                Default::default(),
            )
            .expect("a literal after the crossing globs");
            for depth in [20, 80, 160] {
                let branch = vec!["ax"; depth].join("/");
                assert!(!names.protects(Path::new(&format!("{branch}/other"))));
                let chain = names.chain.lock();
                let states = &chain.last().expect("parent of other").states[0];
                assert!(
                    states.len() <= 8,
                    "{pattern}: {depth} levels retained {} states",
                    states.len()
                );
            }
            assert!(names.protects(Path::new("ax/aby/missing")), "{pattern}");
            assert!(!names.protects(Path::new("ax/aby/other")), "{pattern}");
            if pattern == "**/*x/*y/missing" {
                assert!(names.protects(Path::new("ax/foo/aby/missing")));
            }
        }
    }

    /// The streamed crossing-glob states must make the same accept/reject
    /// decision as globset's complete path matcher when no spelling lookup
    /// is involved. Exercise competing starts, separators and wildcard
    /// forms; a merged DFA state must never lose a possible later match.
    #[test]
    fn crossing_glob_states_agree_with_the_complete_glob() {
        for pattern in [
            "**/*x/*y/missing",
            "**/*x/a*y/missing",
            "**/*x/??y/missing",
            "**/*x/[a-z]*y/missing",
            "**/*x/{a,b}*y/missing",
        ] {
            let names = DestinationNames::new(
                Path::new("dst"),
                &[pattern.to_string()],
                false,
                false,
                || false,
                Box::new(|_| Vec::new()),
                Default::default(),
            )
            .expect("a literal after the crossing globs");
            let complete = globset::Glob::new(pattern).unwrap().compile_matcher();
            let mut paths = vec![String::new()];
            for _ in 0..4 {
                paths = paths
                    .into_iter()
                    .flat_map(|prefix| {
                        ["ax", "ay", "aby", "foo", "éx", "a\ny"]
                            .map(|component| {
                                if prefix.is_empty() {
                                    component.to_string()
                                } else {
                                    format!("{prefix}/{component}")
                                }
                            })
                            .into_iter()
                    })
                    .collect();
                for prefix in &paths {
                    let rel = format!("{prefix}/missing");
                    assert_eq!(
                        names.protects(Path::new(&rel)),
                        complete.is_match(&rel),
                        "{pattern}: {rel}"
                    );
                    assert!(!names.protects(Path::new(&format!("{prefix}/other"))));
                }
            }
        }
    }

    /// cr-g3fix5-1: at a real destination an excluded any-depth name also
    /// leaves out the entry the destination stores in a spelling only its
    /// filesystem pairs with it — final sigma `ς` for `σ`, NFD `café` for
    /// an NFC `café`, `É` for `é` — with everything below it, while the
    /// filter as the source spelled it names none of them (the reported
    /// deletion). Each pair is skipped with a message where the filesystem
    /// does not pair it (Linux ext4 pairs none; APFS pairs all three).
    #[test]
    fn the_deletion_scope_names_a_spelling_only_the_destination_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        let mut excludes = Vec::new();
        let mut saved = Vec::new();
        for (typed, stored) in [
            ("σ", "ς"),
            ("caf\u{e9}", "cafe\u{301}"),
            ("\u{e9}", "\u{c9}"),
        ] {
            if !pairs(dst, stored, typed) {
                eprintln!(
                    "skipping {typed:?}: {} does not pair it with {stored:?}",
                    dst.display()
                );
                continue;
            }
            excludes.push(typed.to_string());
            saved.push(format!("x/{stored}/saved.txt"));
        }
        if saved.is_empty() {
            return;
        }
        for rel in saved.iter().map(String::as_str).chain(["x/keep.txt"]) {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        let mut filter = FileFilter::default();
        filter.exclude_files = excludes;
        let allows = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), &dst.join(rel), 1, None)
        };
        let scoped = destination_scope(&filter, dst, &[]);
        for rel in &saved {
            assert!(
                allows(&filter, rel),
                "{rel}: as the source spelled it, the filter names it not"
            );
            assert!(!allows(&scoped, rel), "{rel}: out of the deletion scope");
        }
        assert!(allows(&scoped, "x/keep.txt"), "x/keep.txt is in scope");
    }

    /// cr-g3fix6-2: each path the source's walk pruned is resolved at the
    /// destination component by component through the destination's own
    /// names — tested against a stand-in on every OS that stores `x/aß` as
    /// `x/aSS`, `t` as `T` and `T/σ` under the two names of one hard-linked
    /// entry (a tie: both). The entries found, and everything below them,
    /// are out of the deletion scope with no exclude pattern at all; their
    /// directories, the source's own spelling and other entries are not.
    /// A path with no counterpart stops at its first missing component; a
    /// path holding an empty, `.` or `..` component is never looked up.
    #[test]
    fn a_pruned_path_is_resolved_through_the_destinations_own_names() {
        let mut asked: Vec<String> = Vec::new();
        let mut names_in = |dir: &Path, name: &str| -> Vec<String> {
            let key = format!("{}/{name}", dir.to_string_lossy().replace('\\', "/"));
            asked.push(key.clone());
            match key.as_str() {
                "dst/x" => vec!["x".into()],
                "dst/x/a\u{df}" => vec!["aSS".into()],
                "dst/t" => vec!["T".into()],
                "dst/T/\u{3c3}" => vec!["alias".into(), "\u{3a3}".into()],
                _ => Vec::new(),
            }
        };
        let pruned = [
            "x/a\u{df}",
            "t/\u{3c3}",
            "gone/f",
            "../up",
            "a//b",
            "./a",
            "a/..",
            "",
        ]
        .map(String::from);
        let resolved = resolve_pruned(Path::new("dst"), &pruned, false, &mut names_in);
        let expected: std::collections::HashSet<PathBuf> = [
            Path::new("dst").join("x").join("aSS"),
            Path::new("dst").join("T").join("alias"),
            Path::new("dst").join("T").join("\u{3a3}"),
        ]
        .into_iter()
        .collect();
        assert_eq!(resolved, expected);
        assert_eq!(
            asked,
            [
                "dst/x",
                "dst/x/a\u{df}",
                "dst/t",
                "dst/T/\u{3c3}",
                "dst/gone"
            ],
            "one lookup per component, stopping where nothing pairs"
        );
        assert!(!one_name("a\\b", true), "`\\` separates names on Windows");
        assert!(!one_name("c:", true), "a drive names no entry");
        if !cfg!(windows) {
            assert!(one_name("a\\b", false), "a Unix name may hold `\\`");
        }

        let none: Box<StoredNames> = Box::new(|_: &Path| Vec::new());
        let names = DestinationNames::new(
            Path::new("dst"),
            &[],
            false,
            false,
            || false,
            none,
            resolved,
        )
        .expect("pruned paths are read at the destination");
        for (rel, protected) in [
            ("x/aSS", true),
            ("x/aSS/deep/saved.txt", true),
            ("T/alias", true),
            ("T/\u{3a3}/saved.txt", true),
            ("x", false),
            ("x/a\u{df}", false),
            ("x/other", false),
            ("T", false),
            ("T/keep", false),
            ("gone/f", false),
        ] {
            assert_eq!(names.protects(Path::new(rel)), protected, "{rel}");
        }
    }

    /// cr-g3fix6-2: at a real destination a pruned path is paired as
    /// [`stored_name`] pairs each component — its exact name, else the entry
    /// of the same identity (the link itself; every name of a tie) — with
    /// each directory listed once ([`Listings`]): the two agree on an exact
    /// name, a missing one, a name in another case, a hard-linked tie and a
    /// symlink. Then `cache/saved.txt`, `ties/ONE` and `missing/x`, pruned
    /// at the source, resolve to `Cache/saved.txt` and both names of the
    /// tie where the filesystem ignores case, and to nothing where it does
    /// not (the source spelling is not there). The case-dependent results
    /// can go red only where the filesystem ignores case (APFS, NTFS); the
    /// tie and the symlink are made on Unix only.
    #[test]
    fn the_pruned_paths_resolve_as_stored_name_pairs_each_component() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        for rel in ["Cache/saved.txt", "plain/f.txt", "ties/one"] {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        #[cfg(unix)]
        let tied = {
            std::os::unix::fs::symlink("../plain", dst.join("ties").join("link")).unwrap();
            hard_link_entry(&dst.join("ties").join("one"), &dst.join("ties").join("two"))
        };
        #[cfg(not(unix))]
        let tied = false;
        let insensitive = case_insensitive(dst);
        let mut listings = Listings::on(&DestinationDisk::ByPath);
        for (parent, name) in [
            ("", "Cache"),
            ("", "cache"),
            ("", "missing"),
            ("Cache", "SAVED.TXT"),
            ("plain", "f.txt"),
            ("ties", "one"),
            ("ties", "ONE"),
            ("ties", "LINK"),
        ] {
            let at = dst.join(parent);
            assert_eq!(
                listings.names_in(&at, name),
                stored_name(&at.join(name)),
                "{parent}/{name}"
            );
        }
        let pruned = ["cache/saved.txt", "ties/ONE", "missing/x"].map(String::from);
        let resolved = resolve_pruned_on_disk(dst, &pruned, cfg!(windows));
        let mut expected = std::collections::HashSet::new();
        if insensitive {
            expected.insert(dst.join("Cache").join("saved.txt"));
            expected.insert(dst.join("ties").join("one"));
            if tied {
                expected.insert(dst.join("ties").join("two"));
            }
        } else {
            eprintln!("skipping the pairing: {} is case-sensitive", dst.display());
        }
        assert_eq!(resolved, expected);
    }

    /// cr-g3fix4-2: the destination's case rule is read without writing
    /// anything — an entry of the root looked up with its ASCII letters'
    /// case swapped, else the root's own name — and agrees with a probe
    /// that writes a file. Runs on every OS.
    #[test]
    fn the_destinations_case_rule_is_read_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let listing = |path: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let empty = case_insensitive_at(&root);
        assert!(listing(&root).is_empty(), "nothing written");
        std::fs::write(root.join("123"), b"n").unwrap();
        let numeric = case_insensitive_at(&root);
        std::fs::write(root.join("Entry.txt"), b"e").unwrap();
        let before = listing(&root);
        let lettered = case_insensitive_at(&root);
        assert_eq!(listing(&root), before, "nothing written");
        let written = case_insensitive(&root);
        assert_eq!(lettered, written, "an entry of the root");
        assert_eq!(empty, written, "the root's own name");
        assert_eq!(numeric, written, "past an entry with no letter");
    }

    /// review otp-10a F8: the wire-spec builder rejects malformed globs
    /// up front, exactly like `build` — a bad `--exclude` on a push
    /// verb must fail before any connection is opened.
    #[test]
    fn build_spec_rejects_malformed_glob_before_any_connection() {
        let exc = vec!["a[".to_string()]; // unclosed character class
        let err = build_spec(&inputs(&[], &exc)).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid filter pattern"),
            "expected a glob-pattern pointer, got: {err:#}"
        );
    }

    // ----- EXCLUDE_CASE_MATCHING slice 1 (D-2026-11-20-1, -4) -----

    /// `build` carries `--ignore-case` onto the filter every local verb
    /// (and `check`) matches with, and `build_spec` carries it onto the
    /// wire (contract 9, slice 3): a spec that dropped it would have the
    /// peer read every pattern exactly, and a mirror would delete there
    /// what this side was told to keep. What the peer builds from the spec
    /// reads the pattern as this side's filter does, and the spec is
    /// validated in the mode it carries.
    #[test]
    fn ignore_case_reaches_the_filter_and_the_wire() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let exclude = vec!["*cache".to_string()];
        let named = |filter: &FileFilter| {
            !filter.allows_entry(Some(Path::new("aCache")), Path::new("aCache"), 1, None)
        };
        let mut given = inputs(&[], &exclude);
        let typed = build(&given).unwrap();
        assert!(!typed.ignore_case && !named(&typed));
        let typed_spec = build_spec(&given).unwrap();
        assert!(!typed_spec.ignore_case);
        let received = filter_from_spec(typed_spec).unwrap();
        assert!(!received.ignore_case && !named(&received));

        given.ignore_case = true;
        let filter = build(&given).unwrap();
        assert!(filter.ignore_case && named(&filter));
        let spec = build_spec(&given).unwrap();
        assert!(spec.ignore_case, "the mode goes with the patterns");
        assert_eq!(
            spec.exclude, exclude,
            "the patterns go as typed, not widened"
        );
        let received = filter_from_spec(spec).unwrap();
        assert!(received.ignore_case && named(&received));

        // Validated in the mode it carries: a pattern nested as deep as
        // the compiler takes as typed is one level too deep once widened.
        let nested = |depth: usize| vec![format!("{}s{}", "{".repeat(depth), "}".repeat(depth))];
        let deepest = (1..2000)
            .take_while(|&depth| build_spec(&inputs(&[], &nested(depth))).is_ok())
            .last()
            .expect("one level compiles");
        let deep = nested(deepest);
        let mut wide = inputs(&[], &deep);
        wide.ignore_case = true;
        let error = build_spec(&wide).expect_err("refused before any connection");
        assert!(
            format!("{error:#}").contains("cannot be compiled with --ignore-case"),
            "{error:#}"
        );
    }

    /// The deletion scope reads a rule as the filter does: a rule holding a
    /// literal component is read here step by step (`DestinationNames`),
    /// and under `--ignore-case` its literal components and its glob
    /// components alike ignore case — as typed, neither does. The stand-in
    /// destination pairs nothing, so only the reading of the pattern can
    /// name these entries.
    #[test]
    fn the_destination_names_ignore_case_with_the_filter() {
        let names = |pattern: &str, ignore_case: bool| {
            DestinationNames::new(
                Path::new("dst"),
                &[pattern.to_string()],
                false,
                ignore_case,
                || false,
                Box::new(|_| Vec::new()),
                Default::default(),
            )
            .unwrap_or_else(|| panic!("{pattern} is read at the destination"))
        };
        for (pattern, rel) in [
            ("cache", "x/Cache"),
            ("photos/*.tmp", "PHOTOS/a.TMP"),
            ("*/keep/saved", "x/Keep/SAVED"),
            ("**/cache/*.db", "a/b/CACHE/x.DB"),
            ("stra\u{df}e/x", "STRA\u{1e9e}E/X"),
            ("data[[]1[]]/x", "DATA[1]/X"),
        ] {
            assert!(
                names(pattern, true).protects(Path::new(rel)),
                "--ignore-case: {pattern} names {rel}"
            );
            assert!(
                !names(pattern, false).protects(Path::new(rel)),
                "as typed: {pattern} does not name {rel}"
            );
        }
        for (pattern, rel) in [
            ("stra\u{df}e/x", "STRASSE/x"),
            ("cache", "x/cachet"),
            ("photos/*.tmp", "photos/a.tmpx"),
        ] {
            assert!(
                !names(pattern, true).protects(Path::new(rel)),
                "--ignore-case: {pattern} does not name {rel}"
            );
        }
    }

    /// AC-2 at the deletion scope, on a real destination of whatever kind
    /// (no skip: the reading does not depend on the disk): under
    /// `--ignore-case` a destination-only entry spelled in another case is
    /// out of the deletion scope with everything below it; as typed it is
    /// in scope; an entry no pattern names stays in scope either way.
    #[test]
    fn the_deletion_scope_ignores_case_on_any_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        files(dst, &["aCache/deep/saved.txt", "Media/a.TMP", "other/x"]);
        let allows = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), &dst.join(rel), 1, None)
        };
        let mut filter = FileFilter::default();
        filter.exclude_files = ["*cache", "media/*.tmp"].map(String::from).to_vec();
        let typed = destination_scope(&filter, dst, &[]);
        for rel in ["aCache/deep/saved.txt", "Media/a.TMP", "other/x"] {
            assert!(
                allows(&typed, rel),
                "as typed, {rel} is in the deletion scope"
            );
        }
        filter.ignore_case = true;
        let scoped = destination_scope(&filter, dst, &[]);
        assert!(scoped.ignore_case);
        for rel in ["aCache/deep/saved.txt", "aCache", "Media/a.TMP"] {
            assert!(
                !allows(&scoped, rel),
                "--ignore-case: {rel} is out of the deletion scope"
            );
        }
        assert!(allows(&scoped, "other/x"), "other/x is still in scope");
        assert!(
            allows(&scoped, "Media/keep.txt"),
            "Media/keep.txt is still in scope"
        );
    }

    /// The deletion scope hands its case mode on to the destination's names
    /// (`destination_scope` to `DestinationNames`): a scope that ignored
    /// case in the filter and not in the names would read one rule two
    /// ways. Observable on every OS, whatever the disk pairs.
    #[test]
    fn the_deletion_scope_hands_its_case_mode_to_the_destination_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut filter = FileFilter::default();
        filter.exclude_files = ["cache", "media/*.tmp"].map(String::from).to_vec();
        let read = |filter: &FileFilter| {
            destination_scope(filter, dir.path(), &[])
                .destination
                .expect("rules with a literal are read at the destination")
                .literals_read_in_any_case()
        };
        assert_eq!(read(&filter), 0, "as typed");
        filter.ignore_case = true;
        assert_eq!(read(&filter), 2, "--ignore-case: cache and media");
    }

    /// Where the difference shows on a real disk: a destination that pairs
    /// two normalizations of a name (APFS) resolves the literal component
    /// `caf\u{e9}` to an entry stored decomposed, which no reading of the
    /// pattern's text names; the component after it is then matched by the
    /// names, and under `--ignore-case` it must ignore case there too.
    /// Skipped with a message where the filesystem pairs no such spelling
    /// (it cannot go red there).
    #[test]
    fn the_deletion_scope_ignores_case_after_a_component_the_disk_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        let (stored, typed) = ("cafe\u{301}", "caf\u{e9}");
        if !pairs(dst, stored, typed) {
            eprintln!("skipping: {} pairs no normalization", dst.display());
            return;
        }
        files(dst, &[&format!("{stored}/a.TMP"), "other/x"]);
        let allows = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), &dst.join(rel), 1, None)
        };
        let mut filter = FileFilter::default();
        filter.exclude_files = vec![format!("{typed}/*.tmp")];
        let rel = format!("{stored}/a.TMP");
        assert!(
            allows(&destination_scope(&filter, dst, &[]), &rel),
            "as typed, *.tmp does not name a.TMP"
        );
        filter.ignore_case = true;
        let scoped = destination_scope(&filter, dst, &[]);
        assert!(
            !allows(&scoped, &rel),
            "--ignore-case: out of the deletion scope"
        );
        assert!(allows(&scoped, "other/x"));
    }

    /// cr-ecm2-1: the deletion scope reads a class as the source walk does
    /// — one byte — when case is ignored. `[s]aved` is how a class spells
    /// `saved`/`Saved`; it never names `ſaved`, whose first letter is two
    /// bytes, at either end. The bare `saved` does. Before, the scope read
    /// the one-member class as the bare letter and widened that, so the
    /// destination kept an entry the source walk would have copied.
    #[test]
    fn the_deletion_scope_reads_a_letter_class_as_one_byte() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path();
        files(dst, &["one/x", "two/x"]);
        let allows = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), &dst.join(rel), 1, None)
        };
        let scope = |patterns: &[&str], ignore_case: bool| {
            let mut filter = FileFilter::default();
            filter.exclude_files = patterns.iter().map(|p| p.to_string()).collect();
            filter.ignore_case = ignore_case;
            destination_scope(&filter, dst, &[])
        };
        // A name rule and a path rule, each with the letter in a class.
        for patterns in [&["[s]aved"][..], &["one/[s]aved"], &["one/[s]av[e]d"]] {
            let source = {
                let mut filter = FileFilter::default();
                filter.exclude_files = patterns.iter().map(|p| p.to_string()).collect();
                filter.ignore_case = true;
                filter
            };
            let scoped = scope(patterns, true);
            for (rel, named) in [
                ("one/saved", true),
                ("one/Saved", true),
                ("one/SAVED", true),
                ("one/ſaved", false),
                ("one/\u{212a}eep", false),
            ] {
                assert_eq!(
                    !allows(&scoped, rel),
                    named,
                    "{patterns:?} at the destination, {rel}"
                );
                assert_eq!(
                    !allows(&source, rel),
                    named,
                    "{patterns:?} on the source walk, {rel}"
                );
            }
            // As typed, only the typed spelling.
            let typed = scope(patterns, false);
            assert!(!allows(&typed, "one/saved") && allows(&typed, "one/Saved"));
            assert!(allows(&typed, "one/ſaved"));
        }
        // The bare letter does name its fold-mate at both ends.
        let bare = scope(&["saved"], true);
        assert!(!allows(&bare, "one/ſaved") && !allows(&bare, "one/SAVED"));
        // Escaped SYNTAX in a one-member class is still a plain name.
        assert_eq!(plain_name_in("a[*]b", false, true).as_deref(), Some("a*b"));
        assert_eq!(
            plain_name_in("[s]aved", false, false).as_deref(),
            Some("saved")
        );
        assert_eq!(plain_name_in("[s]aved", false, true), None);
        assert_eq!(
            plain_name_in("saved", false, true).as_deref(),
            Some("saved")
        );
    }

    /// cr-ecm2-2: the deletion scope's own steps read a name's own bytes
    /// too — the bounded automaton of a component that crosses (`?.txt`),
    /// a glob component without one (`[!a].txt`), and the glob after a
    /// recursive `**`. Each once read a lossy copy in which one bad byte
    /// is three, so three wildcards named the entry and one did not.
    #[cfg(unix)]
    #[test]
    fn the_deletion_scope_matches_a_name_that_is_not_utf8_by_its_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let named = |pattern: &str, entry: &[u8]| {
            let mut filter = FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            destination_scope(&filter, dir.path(), &[])
                .destination
                .expect("a rule with a literal component is read at the destination")
                .protects(Path::new(std::ffi::OsStr::from_bytes(entry)))
        };
        for (pattern, entry, names) in [
            ("one/?.txt", &b"one/\xff.txt"[..], true),
            ("one/???.txt", b"one/\xff.txt", false),
            ("one/[!a].txt", b"one/\xff.txt", true),
            ("one/[!a][!a][!a].txt", b"one/\xff.txt", false),
            ("one/**/?.txt", b"one/deep/\xff.txt", true),
            ("one/**/???.txt", b"one/deep/\xff.txt", false),
            ("one/?/x", b"one/\xff/x", true),
            ("one/???/x", b"one/\xff/x", false),
        ] {
            assert_eq!(
                named(pattern, entry),
                names,
                "{pattern} against {}",
                String::from_utf8_lossy(entry)
            );
        }
    }

    /// cr-ecm3-3: an include goes to a peer in the dialect every platform
    /// reads alike. Typed on Windows, `docs\report.txt` is a file in a
    /// folder and goes as `docs/report.txt`; sent as typed, a Unix peer
    /// read the `\` as an escape and the pattern named `docsreport.txt` —
    /// an unrelated file, which a mirror then had in its deletion scope.
    /// Typed elsewhere, an escape goes in the class dialect. What a peer
    /// builds from it names the nested file, in either case mode.
    #[test]
    fn an_include_goes_to_a_peer_in_the_dialect_every_platform_reads() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let wire = |typed: &str, windows: bool| wire_includes(&[typed.to_string()], windows);
        assert_eq!(wire(r"docs\report.txt", true), ["docs/report.txt"]);
        assert_eq!(wire(r"a\b\*.txt", true), ["a/b/*.txt"]);
        assert_eq!(
            wire(r"a[\]b", true),
            [r"a[\]b"],
            "a class keeps its backslash"
        );
        assert_eq!(wire(r"a\*b", false), ["a[*]b"]);
        assert_eq!(wire("docs/*.txt", false), ["docs/*.txt"]);
        assert_eq!(wire("docs/*.txt", true), ["docs/*.txt"]);

        for ignore_case in [false, true] {
            let received = filter_from_spec(crate::generated::FilterSpec {
                include: wire(r"docs\report.txt", true),
                ignore_case,
                ..Default::default()
            })
            .unwrap();
            let included =
                |rel: &str| received.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None);
            assert!(included("docs/report.txt"), "ignore_case {ignore_case}");
            assert!(!included("docsreport.txt"), "ignore_case {ignore_case}");
            assert_eq!(included("DOCS/REPORT.TXT"), ignore_case);
            assert!(!included("DOCSREPORT.TXT"), "ignore_case {ignore_case}");
        }

        // `build_spec` is where it happens, under this host's own rule.
        let (typed, sent) = if cfg!(windows) {
            (r"docs\report.txt", "docs/report.txt")
        } else {
            (r"a\*b", "a[*]b")
        };
        let include = [typed.to_string()];
        assert_eq!(build_spec(&inputs(&include, &[])).unwrap().include, [sent]);
        // cr-ecm6-1: and a filter built for this machine's own use holds
        // the same form — one representation at both ends.
        assert_eq!(build(&inputs(&include, &[])).unwrap().include_files, [sent]);
    }

    /// cr-ecm6-1: an include means the same here and at a peer. The filter
    /// this machine builds for itself and the filter a peer builds from
    /// what it is sent give one answer for every path, in both case modes.
    /// They are built from one representation now; the local one used to
    /// hold the include as typed, which the glob library reads by its raw
    /// characters — in `{a\,**/x,b}` it took the `**` after the escaped
    /// comma for a new alternative and dropped the comma. The local filter
    /// admitted `a/x` and refused `a,/x`; the peer's did the reverse.
    #[test]
    fn an_include_means_the_same_here_and_at_a_peer() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let paths = [
            "a/x", "a,/x", "a,q/x", "a,x", "a,b", "a", "b", "c", "x*y", "xzy", "x}", "y", "a{b",
            "a]x", "ax", "{a", "b}", "{a,b}", "d/a,/x", "x", "q/x", "{/x", "{q/x", "A,/X", "B",
        ];
        let patterns = [
            r"{a\,**/x,b}",
            r"{\{**/x,b}",
            r"{a\,*,c}",
            r"a\,b",
            r"{a\,b,c}",
            r"x\*y",
            r"{x\},y}",
            r"a\{b",
            r"[a\]]x",
            r"{a,b}",
            r"\{a,b\}",
            "{a,**/x}",
            "**/x",
            "*,/x",
            // Text that is refused, or might be: the early check and the
            // filter that is built must agree about each of these too.
            r"a\",
            r"\",
            r"{a\,",
            "a[",
            r"a[\]",
            r"{a\}",
            r"\{a}",
        ];
        for pattern in patterns {
            let include = [pattern.to_string()];
            for ignore_case in [false, true] {
                let mut given = inputs(&include, &[]);
                given.ignore_case = ignore_case;
                // What is checked before anything is asked is what is built.
                assert_eq!(
                    validate(&given).is_ok(),
                    build(&given).is_ok(),
                    "{pattern} (ignore_case {ignore_case}): the early check and the filter"
                );
                let (Ok(local), Ok(spec)) = (build(&given), build_spec(&given)) else {
                    // Refused here is refused before anything is sent.
                    assert!(
                        build(&given).is_err() && build_spec(&given).is_err(),
                        "{pattern}"
                    );
                    continue;
                };
                assert_eq!(local.include_files, spec.include, "{pattern}: one form");
                let peer = filter_from_spec(spec).unwrap();
                for rel in paths {
                    let passes = |filter: &FileFilter| {
                        filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None)
                    };
                    assert_eq!(
                        passes(&local),
                        passes(&peer),
                        "{pattern} (ignore_case {ignore_case}): {rel} here and at a peer"
                    );
                }
            }
        }

        // And the meaning is the one typed, under the rule a `\` escapes
        // by: the comma is part of the name.
        if !cfg!(windows) {
            let include = [r"{a\,**/x,b}".to_string()];
            let local = build(&inputs(&include, &[])).unwrap();
            let passes =
                |rel: &str| local.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None);
            assert!(passes("a,/x") && passes("b"));
            assert!(!passes("a/x") && !passes("q/x"));
        }
    }

    /// cr-ecm4-2: a list of names that was GIVEN is in force on the wire
    /// too, even when it holds no name. A `--files-from` file of comments
    /// lets nothing pass here; sent to a peer it once read as "no list",
    /// the peer applied the include it overrides, selected `new.JPG` and
    /// put a destination-only `only.JPG` in the deletion plan.
    #[test]
    fn a_list_that_holds_no_name_is_still_a_list_on_the_wire() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list.txt");
        std::fs::write(&list, "# nothing is listed\n\n").unwrap();
        let include = ["*.jpg".to_string()];
        let mut given = inputs(&include, &[]);
        given.ignore_case = true;
        let passes = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None)
        };

        // No list: the include decides, here and at a peer.
        let spec = build_spec(&given).unwrap();
        assert!(!spec.files_from_set);
        let received = filter_from_spec(spec).unwrap();
        assert!(received.files_from.is_none());
        assert!(passes(&build(&given).unwrap(), "new.JPG") && passes(&received, "new.JPG"));

        // The empty list: nothing passes, here and at a peer.
        given.files_from = Some(&list);
        let local = build(&given).unwrap();
        assert_eq!(
            local.files_from.as_ref().map(|listed| listed.len()),
            Some(0)
        );
        let spec = build_spec(&given).unwrap();
        assert!(spec.files_from_set, "the list goes with the spec");
        assert!(spec.files_from.is_empty() && spec.files_from_raw.is_empty());
        let received = filter_from_spec(spec).unwrap();
        assert_eq!(
            received.files_from.as_ref().map(|listed| listed.len()),
            Some(0)
        );
        for rel in ["new.JPG", "only.JPG", "a.jpg", "other.txt"] {
            assert!(!passes(&local, rel), "here, {rel}");
            assert!(!passes(&received, rel), "at the peer, {rel}");
        }
        assert!(
            !received.is_empty(),
            "a filter that lets nothing pass is a filter"
        );

        // A retry's list is a list too, and a list of names still names them.
        let retry: std::collections::HashSet<PathBuf> = [PathBuf::from("a.jpg")].into();
        let mut retried = inputs(&include, &[]);
        retried.retry_only = Some(&retry);
        let spec = build_spec(&retried).unwrap();
        assert!(spec.files_from_set);
        let received = filter_from_spec(spec).unwrap();
        assert!(passes(&received, "a.jpg") && !passes(&received, "b.jpg"));
    }

    /// The note, to the letter (owner ruling 2026-11-27, "fixed sentence
    /// only").
    const SENTENCE: &str =
        "patterns match exactly as typed; capital letters matter (--ignore-case ignores them)";

    /// Owner ruling 2026-11-27: the note is one fixed sentence, whatever
    /// the patterns hold — no pattern echoed, no spelling, no example, no
    /// `may`, no count — and nothing is asked of a filter to compose it.
    /// The shapes that each had an example of their own, or a reading the
    /// line had to settle, get the same sentence; so do a pattern whose two
    /// readings are the same (`{a,A}`), one whose classes take both cases
    /// already, one the option cannot widen beside one it can (cr-ecm13-6),
    /// and a thousand patterns past every bound the line had.
    #[test]
    fn the_case_note_is_one_sentence_whatever_the_patterns_hold() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let note = |exclude: &[String], include: &[String]| {
            case_note(&resolve_excludes(exclude, Some(&root)), include)
        };
        let owned = |patterns: &[&str]| -> Vec<String> {
            patterns.iter().map(|pattern| pattern.to_string()).collect()
        };
        // One the option cannot widen: as deep as the glob library takes
        // as typed, and widened one level deeper. ci-pattern-depth: found
        // from the library linked — the depth once written here stopped
        // parsing even as typed in globset 0.4.22.
        let nested = |depth: usize| format!("{}s{}", "{".repeat(depth), "}".repeat(depth));
        let deepest = (1..2000)
            .take_while(|&depth| validate(&inputs(&[], &[nested(depth)])).is_ok())
            .last()
            .expect("one level compiles");
        let deep = nested(deepest);
        let mut widened = inputs(&[], std::slice::from_ref(&deep));
        widened.ignore_case = true;
        let refusal = format!(
            "{:#}",
            validate(&widened).expect_err("the option cannot widen it")
        );
        assert!(
            refusal.contains("cannot be compiled with --ignore-case"),
            "{refusal}"
        );
        let thousand: Vec<String> = (0..1000).map(|n| format!("name{n:04}.Dat")).collect();
        for (exclude, include) in [
            (owned(&["*Cache"]), vec![]),
            (owned(&["{a,A}"]), vec![]),
            (owned(&["*.[Jj][Pp][Gg]"]), vec![]),
            (owned(&["photo[!x].jpg"]), vec![]),
            (owned(&["[!a]*.txt", "Ax.txt", "Keep"]), vec![]),
            (
                owned(&["{Σ,σ}", "**//Cache", "*/Cache", "Cache/**"]),
                vec![],
            ),
            (owned(&["??", "*.1", "Thumbs.db"]), owned(&["*.TXT"])),
            (owned(&["[Aa]"]), owned(&["*a", "{a?,?b}", "1*a*2"])),
            (vec![deep.clone(), "*Cache".to_string()], vec![]),
            (thousand.clone(), vec![]),
            (vec![], thousand.clone()),
        ] {
            assert_eq!(
                note(&exclude, &include),
                Some(SENTENCE),
                "{:?} / {include:?}",
                exclude.first()
            );
        }
    }

    /// The note is due when a pattern the run's filter APPLIES holds a
    /// letter that has another case. An exclude that can match nothing is
    /// in no filter and does not count (cr-ecm4-3, cr-ecm8-1); an absolute
    /// exclude counts by what it names below the source, never by the
    /// source's own path; an include counts as typed. No letter, no note.
    #[test]
    fn the_case_note_is_due_only_for_a_pattern_the_filter_applies() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("Data")).unwrap();
        std::fs::create_dir_all(root.join("123")).unwrap();
        let inside = format!("{}/Data", root.display());
        let no_letter_inside = format!("{}/123", root.display());
        let outside = "/nowhere-under-the-source/Thing".to_string();
        let note = |exclude: &[&String], include: &[&str], root: Option<&Path>| {
            let exclude: Vec<String> = exclude.iter().map(|pattern| pattern.to_string()).collect();
            let include: Vec<String> = include.iter().map(|pattern| pattern.to_string()).collect();
            case_note(&resolve_excludes(&exclude, root), &include)
        };
        let (tmp, digits) = ("*.tmp".to_string(), "??.1".to_string());

        // What the excludes become, as the filter holds them.
        let resolved = resolve_excludes(&[outside.clone(), no_letter_inside.clone()], Some(&root));
        assert_eq!(resolved.unmatchable, std::slice::from_ref(&outside));
        assert_eq!(resolved.patterns, ["./123"]);

        // Due.
        assert_eq!(note(&[&inside], &[], Some(&root)), Some(SENTENCE));
        assert_eq!(note(&[&outside, &tmp], &[], Some(&root)), Some(SENTENCE));
        assert_eq!(note(&[&outside], &["*.Jpg"], Some(&root)), Some(SENTENCE));
        assert_eq!(note(&[&inside, &tmp], &[], None), Some(SENTENCE));
        // Not due.
        assert_eq!(note(&[], &[], Some(&root)), None);
        assert_eq!(note(&[&digits], &["*.1", "??"], Some(&root)), None);
        assert_eq!(note(&[&outside], &[], Some(&root)), None);
        assert!(
            root.to_str().unwrap().chars().any(char::is_alphabetic),
            "the source's own path holds letters: {}",
            root.display()
        );
        assert_eq!(note(&[&no_letter_inside], &[], Some(&root)), None);
        // A source that is not local: every absolute exclude is
        // unmatchable there, and none counts.
        assert_eq!(note(&[&inside, &outside], &[], None), None);
    }

    /// cr-ecm5-3: a filter is built from the resolution its caller hands
    /// it, and reads no disk for the excludes again. The front end resolves
    /// once, before it warns or asks anything; the filter that then runs
    /// must be that one. Resolved a second time, an absolute exclude
    /// through an alias that had moved meanwhile named another entry, and
    /// the confirmed mirror copied what was excluded when it asked.
    #[test]
    fn a_filter_is_built_from_the_resolution_it_is_handed() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        // As typed, this exclude is outside the source: resolved here and
        // now it could match nothing. The caller's resolution says what it
        // was when the operator was asked.
        let typed = vec!["/an-alias-that-has-moved/Keep".to_string()];
        let shown = ResolvedExcludes {
            patterns: vec!["./first/Keep".to_string()],
            ..ResolvedExcludes::default()
        };
        let mut given = inputs(&[], &typed);
        given.source_root = Some(&root);

        // Without a resolution: resolved on the spot, to nothing — and what
        // can match nothing is in no filter (cr-ecm8-1).
        assert_eq!(build(&given).unwrap().exclude_files, Vec::<String>::new());
        assert_eq!(build_spec(&given).unwrap().exclude, Vec::<String>::new());

        given.resolved = Some(&shown);
        let filter = build(&given).unwrap();
        assert_eq!(filter.exclude_files, shown.patterns);
        let passes = |rel: &str| filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None);
        assert!(
            !passes("first/Keep"),
            "what was resolved when the question was asked is excluded"
        );
        assert!(passes("second/Keep"));
        assert_eq!(build_spec(&given).unwrap().exclude, shown.patterns);

        // And validation judges those patterns, not the typed text.
        let unusable = ResolvedExcludes {
            patterns: vec!["./first/[".to_string()],
            ..ResolvedExcludes::default()
        };
        validate(&given).expect("the resolution handed in is usable");
        given.resolved = Some(&unusable);
        assert!(validate(&given).is_err());
    }

    /// cr-ecm6-4: the list a filter is built from is the one its caller
    /// read, when it read one — the file is not opened again. The front
    /// end reads the list once, before it asks anything, for the job's
    /// record; read again after the question, a list that had changed
    /// meanwhile gave a run that did one thing and a saved job that
    /// replays another.
    #[test]
    fn a_list_is_built_from_what_its_caller_read() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list.txt");
        // The file as it is NOW; the caller read it when it said `first`.
        std::fs::write(&list, "second.txt\n").unwrap();
        let read = "# picked\n first.txt \n\n";
        let mut given = inputs(&[], &[]);
        given.files_from = Some(&list);
        let names = |listed: std::collections::HashSet<PathBuf>| {
            let mut names: Vec<PathBuf> = listed.into_iter().collect();
            names.sort();
            names
        };

        // Nothing read by the caller: the file, as before.
        assert_eq!(
            names(build(&given).unwrap().files_from.unwrap()),
            [PathBuf::from("second.txt")]
        );
        assert_eq!(build_spec(&given).unwrap().files_from, ["second.txt"]);

        given.files_from_read = Some(Ok(read));
        assert_eq!(
            names(build(&given).unwrap().files_from.unwrap()),
            [PathBuf::from("first.txt")],
            "the list as read, by the list's own line rule"
        );
        let spec = build_spec(&given).unwrap();
        assert_eq!(spec.files_from, ["first.txt"]);
        assert!(spec.files_from_set);

        // A list the caller could not read is not tried again.
        given.files_from_read = Some(Err("list.txt: it was not there"));
        for error in [
            format!("{:#}", build(&given).unwrap_err()),
            format!("{:#}", build_spec(&given).unwrap_err()),
        ] {
            assert!(
                error.contains("opening files-from list list.txt: it was not there"),
                "{error}"
            );
        }
        // What was read stands on its own: a list that names nothing is a
        // list, with no file named at all.
        given.files_from = None;
        given.files_from_read = Some(Ok("# nothing\n"));
        assert_eq!(build(&given).unwrap().files_from.map(|l| l.len()), Some(0));
        assert!(build_spec(&given).unwrap().files_from_set);
    }

    /// cr-ecm7-1: a listed name reaches a peer by its components, and
    /// names there what it names here. It went as this host writes a
    /// path: a Windows `sub\name.txt` reached a Linux peer as one name,
    /// and that peer's deletion planner took the unrelated file called
    /// exactly that for the one listed.
    #[test]
    fn a_listed_name_travels_by_its_components() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list.txt");
        // Each of the first four names one entry however its separators
        // are written; the last three are no relative path of names.
        std::fs::write(
            &list,
            "sub//a.txt\nsub/./b.txt\ndir/c.txt/\ntop.txt\n./dot.txt\n../up.txt\n/abs.txt\n",
        )
        .unwrap();
        let mut given = inputs(&[], &[]);
        given.files_from = Some(&list);
        let spec = build_spec(&given).unwrap();
        assert_eq!(
            spec.files_from,
            ["dir/c.txt", "sub/a.txt", "sub/b.txt", "top.txt"],
            "each name's components, joined by `/`, in order"
        );
        assert_eq!(
            spec.files_from_unnamed,
            ["../up.txt", "./dot.txt", "/abs.txt"],
            "the lines that name nothing, apart from the names, as written"
        );
        let passes = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None)
        };
        let (local, received) = (build(&given).unwrap(), filter_from_spec(spec).unwrap());
        for (rel, listed) in [
            ("sub/a.txt", true),
            ("sub/b.txt", true),
            ("dir/c.txt", true),
            ("top.txt", true),
            // A line kept apart names nothing, here or there.
            ("dot.txt", false),
            ("up.txt", false),
            ("abs.txt", false),
            ("a.txt", false),
        ] {
            assert_eq!(passes(&local, rel), listed, "here, {rel}");
            assert_eq!(passes(&received, rel), listed, "at the peer, {rel}");
        }
        // One form, here and at the peer: four names, three lines apart —
        // which the source reports as listed and not found.
        for (place, filter) in [("here", &local), ("at the peer", &received)] {
            assert_eq!(
                filter.files_from.as_ref().map(|names| names.len()),
                Some(4),
                "{place}"
            );
            assert_eq!(
                filter.files_from_unnamed,
                ["../up.txt", "./dot.txt", "/abs.txt"],
                "{place}"
            );
        }
        // A retry's list is told apart the same way.
        let retry: std::collections::HashSet<PathBuf> =
            [PathBuf::from("sub/a.txt"), PathBuf::from("./dot.txt")].into();
        let mut retried = inputs(&[], &[]);
        retried.retry_only = Some(&retry);
        let spec = build_spec(&retried).unwrap();
        assert_eq!(spec.files_from, ["sub/a.txt"]);
        assert_eq!(spec.files_from_unnamed, ["./dot.txt"]);
        assert_eq!(build(&retried).unwrap().files_from_unnamed, ["./dot.txt"]);

        // What a separator is goes by the host that read the list. Where
        // `\` is a character of a name, it stays one, in one component;
        // where it separates, the name is sent as the two it is.
        let typed: std::collections::HashSet<PathBuf> = [PathBuf::from(r"sub\name.txt")].into();
        let mut one = inputs(&[], &[]);
        one.retry_only = Some(&typed);
        let sent = build_spec(&one).unwrap().files_from;
        if cfg!(windows) {
            assert_eq!(sent, ["sub/name.txt"]);
        } else {
            assert_eq!(sent, [r"sub\name.txt"]);
        }
    }

    /// cr-ecm8-3: a list line holding a NUL names no entry — no name holds
    /// one — so it travels apart from the names, like a line that is no
    /// relative path, and the list beside it still runs. It went among the
    /// names; the receiver, which refuses a name holding a NUL, refused the
    /// whole request, and a list that copied `ok.txt` between two local
    /// folders copied nothing through a daemon.
    #[test]
    fn a_list_line_holding_a_nul_travels_apart_from_the_names() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        let mut given = inputs(&[], &[]);
        given.files_from_read = Some(Ok("bad\0name.txt\nsub/also\0bad.txt\nok.txt\n"));
        let spec = build_spec(&given).unwrap();
        assert_eq!(spec.files_from, ["ok.txt"]);
        assert_eq!(
            spec.files_from_unnamed,
            ["bad\0name.txt", "sub/also\0bad.txt"]
        );
        let passes = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None)
        };
        let received = filter_from_spec(spec).expect("a receiver takes what a sender writes");
        let local = build(&given).unwrap();
        for (place, filter) in [("here", &local), ("at the peer", &received)] {
            assert!(passes(filter, "ok.txt"), "{place}");
            assert_eq!(
                filter.files_from.as_ref().map(|names| names.len()),
                Some(1),
                "{place}"
            );
            assert_eq!(
                filter.files_from_unnamed,
                ["bad\0name.txt", "sub/also\0bad.txt"],
                "{place}"
            );
        }
        // A retry's list too.
        let retry: std::collections::HashSet<PathBuf> = [PathBuf::from("bad\0name.txt")].into();
        let mut retried = inputs(&[], &[]);
        retried.retry_only = Some(&retry);
        let spec = build_spec(&retried).unwrap();
        assert!(spec.files_from.is_empty() && spec.files_from_raw.is_empty());
        assert_eq!(spec.files_from_unnamed, ["bad\0name.txt"]);
        filter_from_spec(spec).expect("and its retry");
    }

    /// cr-ecm8-1: an exclude reported as unable to match anything is in no
    /// filter — not this host's, and not the one a peer is sent. Under the
    /// Windows path rule `\keep` is a path at the root of a drive: outside
    /// any source, so unmatchable, and it was kept among the patterns "as
    /// typed, where it matches nothing". A Linux daemon reads that text by
    /// its own rule, as the glob `keep`; with `--ignore-case` its source
    /// walk left `KEEP` out, and a mirror with `--delete-scope all` deleted
    /// the destination's `KEEP` though the source had it.
    #[test]
    fn an_exclude_that_cannot_match_is_in_no_filter() {
        use crate::remote::transfer::operation_spec::filter_from_spec;
        // The reviewer's case, under the Windows rule on any host: a
        // source that is not local, so every absolute exclude is
        // unmatchable.
        let typed: Vec<String> = [r"\keep", "*.tmp", r"C:\data\Cache"]
            .map(String::from)
            .to_vec();
        let windows = resolve_excludes_on(&typed, None, true);
        assert_eq!(windows.unmatchable, [r"\keep", r"C:\data\Cache"]);
        assert_eq!(windows.patterns, ["*.tmp"]);

        // What a command builds from that resolution: the filter here and
        // the spec for the peer hold the one pattern that can match.
        let mut given = inputs(&[], &typed);
        given.ignore_case = true;
        given.resolved = Some(&windows);
        assert_eq!(build(&given).unwrap().exclude_files, ["*.tmp"]);
        let spec = build_spec(&given).unwrap();
        assert_eq!(spec.exclude, ["*.tmp"]);
        validate(&given).expect("a pattern that cannot match is no refusal");
        let peer = filter_from_spec(spec).unwrap();
        let passes = |filter: &FileFilter, rel: &str| {
            filter.allows_entry(Some(Path::new(rel)), Path::new(rel), 1, None)
        };
        for kept in ["keep", "KEEP", "data/Cache"] {
            assert!(passes(&peer, kept), "{kept} is not excluded at the peer");
        }
        assert!(!passes(&peer, "x.TMP"));
        if !cfg!(windows) {
            // What went before, read where it arrived: the same text is a
            // pattern there, and with the case mode it names `KEEP`.
            let as_it_went = filter_from_spec(crate::generated::FilterSpec {
                exclude: vec![r"\keep".to_string()],
                ignore_case: true,
                ..crate::generated::FilterSpec::default()
            })
            .unwrap();
            assert!(!passes(&as_it_went, "KEEP") && !passes(&as_it_went, "keep"));
        }

        // Under this host's own rule, with a local source: outside it, and
        // the source itself.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let here: Vec<String> = vec![
            "/nowhere/Keep".to_string(),
            root.display().to_string(),
            "Keep".to_string(),
        ];
        let mut given = inputs(&[], &here);
        given.source_root = Some(root);
        assert_eq!(build(&given).unwrap().exclude_files, ["Keep"]);
        assert_eq!(build_spec(&given).unwrap().exclude, ["Keep"]);

        // In no filter, and still text that must read as a glob: one that
        // does not refuses the command, as it did among the patterns.
        let unreadable: Vec<String> = vec!["/nowhere/[z-a]".to_string()];
        let mut given = inputs(&[], &unreadable);
        given.source_root = Some(root);
        for (step, refused) in [
            ("build", build(&given).map(|_| ())),
            ("build_spec", build_spec(&given).map(|_| ())),
            ("validate", validate(&given)),
        ] {
            let error = refused.expect_err(step);
            assert!(
                format!("{error:#}").contains("invalid filter pattern"),
                "{step}: {error:#}"
            );
        }
    }
}
