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

pub mod resolve;
pub mod syntax;
pub mod text;

pub use resolve::{
    resolve, shown_names, Entry, Name, Report, Resolution, ResolveError, ResolveRequest,
    SkipReason, Skipped, Was,
};
pub use text::{ListRefusal, ListRefusalKind};
