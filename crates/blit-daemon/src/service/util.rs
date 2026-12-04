use crate::runtime::{ModuleConfig, RootExport};
use blit_core::path_posix::request_path_to_posix;
use std::collections::HashMap;
use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::Status;

/// Convert an internal error at the daemon boundary without flattening an
/// `eyre::Report` source chain. Alternate Display is ordinary Display for
/// simple error types and the complete `outer: source` chain for reports.
pub(crate) fn internal_err(context: impl Display, error: impl Display) -> Status {
    Status::internal(format!("{context}: {error:#}"))
}

/// Preserve actionable filesystem error kinds on the gRPC boundary.
pub(crate) fn io_to_status(context: impl Display, error: io::Error) -> Status {
    let kind = error.kind();
    let message = format!("{context}: {error}");
    match kind {
        io::ErrorKind::NotFound => Status::not_found(message),
        io::ErrorKind::PermissionDenied => Status::permission_denied(message),
        _ => Status::internal(message),
    }
}

/// A response sender closes when the RPC consumer has gone away. That is a
/// client cancellation boundary, not evidence of an internal daemon fault.
pub(crate) fn response_channel_closed(context: impl Display) -> Status {
    Status::cancelled(format!(
        "response channel closed (peer disconnected): {context}"
    ))
}

pub(crate) async fn resolve_module(
    modules: &Arc<Mutex<HashMap<String, ModuleConfig>>>,
    default_root: Option<&RootExport>,
    name: &str,
) -> Result<ModuleConfig, Status> {
    if name.trim().is_empty() {
        if let Some(root) = default_root {
            return Ok(ModuleConfig {
                name: "default".to_string(),
                path: root.path.clone(),
                canonical_root: root.canonical_root.clone(),
                read_only: root.read_only,
                _comment: None,
                // Synthesized "default" module follows the daemon-wide
                // delegation policy without further narrowing.
                delegation_allowed: true,
            });
        } else {
            return Err(Status::not_found(
                "default root is not configured on the remote daemon",
            ));
        }
    }

    let guard = modules.lock().await;
    guard
        .get(name)
        .cloned()
        .ok_or_else(|| Status::not_found(format!("module '{}' not found", name)))
}

/// Validate a wire-supplied directory-or-request relative path and
/// return its normalized form. Folds both empty and `"."` / `"./"`
/// inputs to `PathBuf::from(".")` (module root) — request paths for
/// list/find/du legitimately mean "the root" with these forms.
///
/// File-path contexts (per-file manifest entries, receive sink
/// targets) must NOT fold — the session's receive path validates
/// those itself, preserving empty as "the root is itself the file"
/// (R1-F3 of `docs/reviews/followup_review_2026-05-02.md` on why
/// conflating the two contexts leads to bugs).
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_relative_path(rel: &str) -> Result<PathBuf, Status> {
    // Request-path-context fold: directory references (".", "./", "")
    // all map to "module root." Done before strict file-path validation
    // so the strict validator can keep rejecting these forms in
    // file-path contexts.
    let trimmed = rel.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathBuf::from("."));
    }
    let normalized = blit_core::path_safety::validate_wire_path(rel)
        .map_err(|e| Status::invalid_argument(format!("path not allowed: {}: {e}", rel)))?;
    if normalized.as_os_str().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(normalized)
    }
}

/// Resolve a destination file path as `base.join(rel)`, but preserving
/// `base` verbatim when `rel` is empty. `PathBuf::join("")` appends a
/// trailing separator on Unix (e.g. `/a/b` + `""` → `/a/b/`), which
/// `File::create` then rejects with `ENOTDIR` when `base` is itself
/// the intended file path (single-file push flow).
pub(crate) fn resolve_dest_path(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    }
}

/// TREE_FIDELITY D12 (`tf-5i`): whether the way to `target` — a place a
/// request names in a module whose canonical root is `canonical_root`,
/// every link on it and at its last name followed — leaves the module,
/// judged by a walk beneath the module's root that never looks outside it
/// ([`blit_core::deletion::directory_beneath`], `rm`'s own): each link
/// followed by what it holds, beneath the root and never out of it. One
/// that leads out is refused there — before anything outside is looked at,
/// and so whatever lies where it points, or does not — naming the path as
/// the request named it below the module (`shown`), in the words `rm` says
/// it in ([`a_way_out`]). Anything else the walk meets — a name not there,
/// a ring of links, a part that is no directory, a root replaced — is no
/// way out, and left to the checks that follow, which say it as before.
///
/// It was judged by its path alone (`canonicalize`, [`resolve_contained_path`])
/// — through every link, out of the module too: a link out to a place that
/// is there was refused naming where it led and the module's own root, and
/// one to a place where nothing is was said not to be there. Any client that
/// may put a link in a module could ask whether a path on the daemon's
/// machine exists, and where a link there leads. Off Unix: nothing walked,
/// the checks by path as before.
#[allow(clippy::result_large_err)]
pub(crate) fn refuse_a_way_out(
    canonical_root: &Path,
    target: &Path,
    shown: &str,
) -> Result<(), Status> {
    #[cfg(unix)]
    {
        let Ok(below) = target.strip_prefix(canonical_root) else {
            return Ok(());
        };
        if let Err(error) = blit_core::deletion::directory_beneath(canonical_root, below) {
            if blit_core::deletion::leads_out_of_the_root(&error) {
                return Err(Status::permission_denied(a_way_out(shown)));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (canonical_root, target, shown);
    Ok(())
}

/// The words of the refusal of a way out of a module — one fact, said one
/// way by every request that meets it: the path as the request named it
/// below the module, and why, as `rm` says it. (Off Unix nothing is walked,
/// and the checks by path say what they say.)
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn a_way_out(shown: &str) -> String {
    format!("path containment: '{shown}': the path leaves the module")
}

/// Join `rel` under `module.path` and verify the resolved location
/// stays inside the module's canonical root after symlink expansion.
/// Closes F2 of `docs/reviews/codebase_review_2026-05-01.md`.
///
/// Containment is checked against `module.canonical_root`, not
/// `module.path`. The push handler may rewrite `module.path` to
/// include a destination subpath (rsync "copy into here" semantics),
/// so `module.path` isn't reliably the canonical root anymore.
/// `module.canonical_root` is set once at runtime load time and
/// never mutated.
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_contained_path(module: &ModuleConfig, rel: &Path) -> Result<PathBuf, Status> {
    // TREE_FIDELITY D12 (`tf-5i`): a way out refused first, by a walk that
    // looks at nothing outside the module.
    refuse_a_way_out(
        &module.canonical_root,
        &resolve_dest_path(&module.path, rel),
        &request_path_to_posix(rel),
    )?;
    let target = resolve_dest_path(&module.path, rel);
    blit_core::path_safety::verify_contained(&module.canonical_root, &target)
        .map_err(|e| Status::permission_denied(format!("path containment: {e:#}")))?;
    Ok(target)
}

#[cfg(all(test, unix))]
mod way_out_tests {
    use super::*;

    /// TREE_FIDELITY D12 (`tf-5i`): a way out of a module is refused
    /// alike whatever lies where it points — a directory that is there, a
    /// place where nothing is, through a link on the way or at the last
    /// name — in one set of words that names the path as asked and nothing
    /// of the daemon's machine; a way that stays inside, or comes back in
    /// by name, is no way out.
    #[test]
    fn a_way_out_is_refused_alike_whatever_lies_where_it_points() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (module, outside) = (base.join("module"), base.join("outside"));
        std::fs::create_dir_all(module.join("inner")).unwrap();
        std::fs::create_dir_all(outside.join("there")).unwrap();
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, module.join(name)).unwrap()
        };
        link(&outside.join("there"), "to-there");
        link(&outside.join("not-there"), "to-nothing");
        link(Path::new("../outside/there"), "up-there");
        link(Path::new("inner"), "in");
        link(Path::new("../module/inner"), "back-in");
        for name in [
            "to-there",
            "to-nothing",
            "up-there",
            "to-there/x",
            "to-nothing/x",
        ] {
            let refused = refuse_a_way_out(&module, &module.join(name), name)
                .expect_err("a way out is refused");
            assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{name}");
            assert_eq!(
                refused.message(),
                format!("path containment: '{name}': the path leaves the module")
            );
        }
        for name in ["in", "in/x", "back-in", "inner", "not-there", "."] {
            assert!(
                refuse_a_way_out(&module, &module.join(name), name).is_ok(),
                "{name} stays inside"
            );
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use tonic::Code;

    #[test]
    fn io_status_preserves_actionable_kinds() {
        let missing = io_to_status(
            "opening source",
            io::Error::new(io::ErrorKind::NotFound, "gone"),
        );
        assert_eq!(missing.code(), Code::NotFound);
        assert_eq!(missing.message(), "opening source: gone");

        let denied = io_to_status(
            "opening source",
            io::Error::new(io::ErrorKind::PermissionDenied, "blocked"),
        );
        assert_eq!(denied.code(), Code::PermissionDenied);

        let other = io_to_status("opening source", io::Error::other("broken"));
        assert_eq!(other.code(), Code::Internal);
    }

    #[test]
    fn internal_status_retains_report_chain() {
        let report = eyre::eyre!("leaf cause").wrap_err("middle context");
        let status = internal_err("outer context", &report);
        assert_eq!(status.code(), Code::Internal);
        assert_eq!(
            status.message(),
            "outer context: middle context: leaf cause"
        );
    }

    #[test]
    fn closed_response_channel_is_cancellation() {
        let status = response_channel_closed("sending result");
        assert_eq!(status.code(), Code::Cancelled);
        assert_eq!(
            status.message(),
            "response channel closed (peer disconnected): sending result"
        );
    }
}
