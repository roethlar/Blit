//! LIST_JOBS (`docs/plan/LIST_JOBS.md`): a list of files compiled into a
//! job. A command given a list resolves it on the machine that holds the
//! source — each line looked up there, made an exact entry or skipped with
//! its reason — and the job holds the entries, never the lines.
//!
//! - [`text`]: what a list's text is, and its lines (rules 1, 13).
//! - [`syntax`]: a line read by a machine's path syntax, Unix's or
//!   Windows', on any system (rule 3).
//! - [`resolve`]: the lines looked up beneath the source and accounted for
//!   (rules 4, 5; "Resolving").
//! - [`selection`]: what the job holds, and what its run says of an entry
//!   it could not take (rules 7, 9, 14; "The saved selection", "Running").

pub mod resolve;
#[cfg(test)]
mod run_tests;
pub mod selection;
pub mod syntax;
pub mod text;

pub use resolve::{
    resolve, shown_names, Entry, Name, Report, Resolution, ResolveError, ResolveRequest,
    SkipReason, Skipped, Was,
};
pub use selection::{EntrySkipped, NowIs, RunEntry, RunSkip, Selection, SelectionSkips};
pub use text::{ListRefusal, ListRefusalKind};
