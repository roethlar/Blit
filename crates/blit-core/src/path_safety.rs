//! Wire-supplied path validation and safe joining.
//!
//! Every place blit accepts a path string from the wire (push manifest
//! entries, pull file headers, tar shard inner paths, resume block
//! identifiers, purge requests) must route through one of the helpers
//! here. The shared chokepoint replaces a half-dozen ad-hoc validators
//! that drifted apart and missed escape forms.
//!
//! A buggy or malicious peer should not be able to write outside the
//! destination root by sending:
//!   - absolute paths (`/etc/passwd`)
//!   - parent-dir traversal (`../../etc/passwd`, `foo/../../etc/passwd`)
//!   - Windows drive prefixes (`C:\evil`), UNC paths
//!     (`\\?\C:\evil`, `\\server\share\evil`), or single-leading-
//!     backslash Windows-root forms (`\Windows\System32`)
//!   - embedded NUL bytes
//!   - `"."` / `"./"` / `"./."` (these normalize to empty but are not
//!     the legitimate single-file empty-path case)
//!
//! Per F1 of `docs/reviews/codebase_review_2026-05-01.md`. Path safety is
//! sequenced first in `docs/plan/PIPELINE_UNIFICATION.md` because every
//! receive sink — current `pull_sync.rs` custom path AND the unified
//! pipeline — needs it.
//!
//! ─── Contract: two layers of safety ──────────────────────────────
//!
//! `safe_join(root, wire)` performs a *lexical* containment check.
//! It rejects path strings that escape via syntax (above), but does
//! NOT canonicalize the result or resolve symlinks.
//!
//! `contained_join(canonical_root, wire)` adds the canonicalize-
//! and-check pass on top of `safe_join`'s lexical layer. It walks
//! to the deepest existing ancestor of the target, canonicalizes,
//! and confirms the resolution stays under `canonical_root`. Use it
//! at every daemon site that touches a path under a module root
//! (F2 of `docs/reviews/codebase_review_2026-05-01.md`).
//!
//! Both layers are needed:
//!
//!   - `safe_join` alone fails on `module/link/file` where `link` is
//!     a symlink to `/etc`. Lexically the wire path is fine; the
//!     filesystem write follows the symlink outside the module.
//!     `contained_join` rejects this case via canonicalize.
//!
//!   - `contained_join` alone is more permissive about wire syntax
//!     than `safe_join` would be. Always run the wire input through
//!     `validate_wire_path` (which `contained_join` does internally
//!     via `safe_join`) so absolute / Windows-shaped / NUL inputs
//!     are rejected before any filesystem call.
//!
//! TOCTOU note: `contained_join` is check-then-use, so a symlink
//! could in principle be swapped between the canonicalize call and
//! the actual fs op. For the trust model (authenticated peers,
//! operator-controlled module roots) this matches rsync's chroot
//! module behavior. A fully race-proof alternative would use
//! `openat` + `O_NOFOLLOW` per-component descent.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use eyre::{bail, Context, Result};

/// Validate a wire-supplied relative path. Returns the normalized
/// relative form (with `.` components stripped) or an error describing
/// why the path is unsafe.
///
/// Empty input returns an empty `PathBuf`. The caller decides what
/// empty means (e.g. "use the root unchanged" for single-file
/// transfers, or "treat as `.`" for directory enumeration). Most
/// receive-side callers want `safe_join` instead, which encodes the
/// "empty means use root unchanged" rule directly.
pub fn validate_wire_path(wire_path: &str) -> Result<PathBuf> {
    if wire_path.is_empty() {
        return Ok(PathBuf::new());
    }

    if wire_path.contains('\0') {
        bail!("path contains NUL byte: {:?}", wire_path);
    }

    // Catch Windows-shaped absolutes early. `Path::components` on Unix
    // does not classify `C:` as a `Prefix`, and a wire path that looks
    // like a Windows absolute should be rejected uniformly regardless
    // of which platform the daemon is running on — receive sinks may
    // serve cross-platform clients.
    if looks_like_windows_absolute(wire_path) {
        bail!("path uses Windows-absolute form: {:?}", wire_path);
    }

    normalize_relative_components(Path::new(wire_path), wire_path)
}

/// A utility verb's path AS TYPED, read into this system's path
/// (cr-uv3-3): its components are what stands between `/`, and each is
/// ONE name — whatever bytes it holds. Empty components and `.` say
/// nothing and are passed over; `..` and a NUL are refused.
///
/// The path used to be handed to this system's own path reader, and to a
/// check for "Windows-looking" paths made for transfers between unlike
/// systems. On Unix that refused names Unix allows — `\notes`,
/// `C:receipt`, which `find` had just printed; on Windows it split
/// `quarter\notes.pst`, one name where it was typed, into two, so `rm`
/// could remove `quarter/notes.pst`, another entry.
///
/// Under the Windows rule (`windows`: this system's own, outside tests) a
/// component that is not one name there — it holds a `\` or a `:`, is
/// not text, or reads as a drive, a device or more than one name — is
/// refused before the filesystem is asked anything.
pub fn typed_components(typed: &[u8], windows: bool) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for component in typed.split(|&byte| byte == b'/') {
        if component.is_empty() || component == b"." {
            continue;
        }
        let shown = || crate::raw_name::escape_raw(component);
        if component == b".." {
            bail!(
                "parent directory components not allowed: {}",
                crate::raw_name::escape_raw(typed)
            );
        }
        if component.contains(&0) {
            bail!("a name cannot hold a NUL byte: {}", shown());
        }
        if windows {
            let one_name = std::str::from_utf8(component).is_ok_and(|text| {
                !text.contains(['\\', ':'])
                    && (!cfg!(windows) || {
                        let mut parts = Path::new(text).components();
                        matches!(
                            (parts.next(), parts.next()),
                            (Some(Component::Normal(name)), None) if name == std::ffi::OsStr::new(text)
                        )
                    })
            });
            if !one_name {
                bail!("{} cannot be the name of an entry on this system", shown());
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            path.push(std::ffi::OsStr::from_bytes(component));
        }
        #[cfg(not(unix))]
        match std::str::from_utf8(component) {
            Ok(text) => path.push(text),
            Err(_) => bail!("{} cannot be the name of an entry on this system", shown()),
        }
    }
    Ok(path)
}

/// Validate a wire-supplied relative path carried as raw name bytes
/// (contract v7 `FileHeader.raw_relative_path`, `/`-separated exact source
/// bytes — `docs/plan/SOURCE_SIDE_CONTAINMENT.md` D-F). The bytes are
/// held to exactly the rules the text form is held to: no NUL, no
/// absolute or Windows-absolute form, no prefix, no `..`; `.` components
/// are stripped. A host that cannot create names from raw bytes
/// ([`crate::raw_name::destination_can_store_raw_names`]) rejects every
/// raw path with the intake reason, so nothing is ever created by the
/// lossy text in its place.
pub fn validate_wire_path_bytes(raw: &[u8]) -> Result<PathBuf> {
    if !crate::raw_name::destination_can_store_raw_names() {
        bail!("{}", crate::raw_name::DESTINATION_CANNOT_STORE_REASON);
    }
    let display = crate::raw_name::escape_raw(raw);
    if raw.is_empty() {
        bail!("raw path is empty");
    }
    if raw.contains(&0) {
        bail!("raw path contains NUL byte: {display}");
    }
    let lossy = String::from_utf8_lossy(raw);
    if looks_like_windows_absolute(&lossy) {
        bail!("raw path uses Windows-absolute form: {display}");
    }
    let path = crate::raw_name::path_from_raw(raw);
    normalize_relative_components(&path, &display)
}

/// The component walk shared by the text and raw-byte validators:
/// rejects prefix, root and `..` components, strips `.`, and refuses a
/// non-empty input that normalizes to nothing.
fn normalize_relative_components(path: &Path, display: &str) -> Result<PathBuf> {
    if path.is_absolute() {
        bail!("absolute path not allowed: {:?}", display);
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => {
                bail!(
                    "path has prefix component (Windows drive/UNC): {:?}",
                    display
                );
            }
            Component::RootDir => {
                bail!("path has root component: {:?}", display);
            }
            Component::ParentDir => {
                bail!("path has `..` component: {:?}", display);
            }
            Component::CurDir => {
                // Strip `.` components silently. `./foo/bar` → `foo/bar`.
            }
            Component::Normal(part) => {
                normalized.push(part);
            }
        }
    }

    // R1-F3 (followup_review_2026-05-02): empty input is the legitimate
    // single-file destination case (`""` → use root verbatim). A non-
    // empty input that normalizes to nothing — `"."`, `"./"`, `"./."` —
    // is a directory hint, not a file path. Receivers expecting a file
    // path should reject these to avoid conflating them with the
    // single-file empty case.
    if normalized.as_os_str().is_empty() && !display.is_empty() {
        bail!(
            "path normalizes to empty (only `.` components): {:?}",
            display
        );
    }

    Ok(normalized)
}

/// Validate a wire name — the text, or the raw bytes when the header
/// carries them (contract v7). The raw bytes win: they are the only form
/// that names the file on disk.
pub fn validate_wire_name(wire_path: &str, raw: Option<&[u8]>) -> Result<PathBuf> {
    match raw {
        Some(raw) => validate_wire_path_bytes(raw),
        None => validate_wire_path(wire_path),
    }
}

/// Safely join a wire-supplied relative path under a destination root.
///
/// Validates the path with `validate_wire_path`, then joins. An empty
/// wire path returns `root` unchanged — this is the load-bearing
/// single-file-destination case where `root` is itself the final file
/// path; `PathBuf::join("")` would otherwise append a trailing
/// separator that `File::create` rejects with `ENOTDIR`.
pub fn safe_join(root: &Path, wire_path: &str) -> Result<PathBuf> {
    let validated = validate_wire_path(wire_path)?;
    if validated.as_os_str().is_empty() {
        Ok(root.to_path_buf())
    } else {
        Ok(root.join(validated))
    }
}

/// Resolve a wire-supplied relative path under a daemon module root
/// AND verify the resolved location stays inside that root after
/// symlink resolution. Returns the lexical target path (not the
/// canonicalized one) so callers write to the path they expect.
///
/// This is the F2 chokepoint from
/// `docs/reviews/codebase_review_2026-05-01.md`. `safe_join` is
/// lexical — it rejects `../`, absolute paths, etc. — but does not
/// follow symlinks. A module that contains `module_root/link`
/// pointing at `/etc` would let a wire request for `link/passwd`
/// pass `safe_join` and then have the daemon read `/etc/passwd`.
/// `contained_join` closes that gap by canonicalizing the deepest
/// existing ancestor of the target and confirming it stays under
/// `canonical_module_root`.
///
/// `canonical_module_root` MUST already be the canonicalized form
/// (the daemon canonicalizes module paths at load time). The check
/// fails closed if either canonicalize call fails for a reason
/// other than NotFound.
///
/// Note: this is a check-then-use API with a TOCTOU window. Between
/// the canonicalize call and the actual filesystem operation, a
/// symlink within the parent could in principle be replaced. The
/// fully race-proof alternative would be openat(2) + O_NOFOLLOW
/// per-component descent, which is significantly more code. For
/// the threat model — authenticated peers and operator-trusted
/// module roots — the canonicalize-and-check approach matches
/// rsync's chroot module behavior and forecloses the practical
/// attack vector (a module containing pre-existing escape symlinks).
pub fn contained_join(canonical_module_root: &Path, wire_path: &str) -> Result<PathBuf> {
    let target = safe_join(canonical_module_root, wire_path)?;

    // Walk to the deepest existing ancestor and canonicalize. For a
    // read of an existing file, that's the file itself; for a write
    // creating a new file or directory tree, it's the deepest dir
    // that already exists.
    let mut probe: PathBuf = target.clone();
    let canonical_ancestor = loop {
        match std::fs::canonicalize(&probe) {
            Ok(c) => break c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !probe.pop() {
                    bail!(
                        "path '{}' has no canonicalizable ancestor (root '{}' missing?)",
                        target.display(),
                        canonical_module_root.display()
                    );
                }
            }
            Err(e) => {
                bail!(
                    "canonicalize '{}' for containment check: {}",
                    probe.display(),
                    e
                );
            }
        }
    };

    if !canonical_ancestor.starts_with(canonical_module_root) {
        bail!(
            "path '{}' resolves to '{}' which escapes module root '{}'",
            target.display(),
            canonical_ancestor.display(),
            canonical_module_root.display()
        );
    }

    Ok(target)
}

/// Verify that an already-built absolute path stays inside
/// `canonical_module_root` after symlink resolution. Used by call
/// sites that received their path from `safe_join` upstream and
/// want the F2 containment check without redoing the wire-path
/// validation. Same semantics as `contained_join` but takes the
/// already-resolved `target` directly.
///
/// af-4: a `..` component the walk has to pop — one beyond the deepest
/// existing ancestor — is refused. `canonicalize` cannot resolve it (its
/// prefix does not exist), the walk would drop it and judge the ancestor
/// alone, and at write time the OS would honour it: a target
/// `root/nonexistent/../../outside` passed as `root` and wrote above it.
/// A `..` inside the existing prefix is resolved by `canonicalize`
/// against the filesystem exactly as the OS will resolve it, and stays
/// accepted — a destination root typed as `../dst` reaches here on every
/// file.
///
/// A relative `target` is taken against the current directory, as the OS
/// will take it. Before af-4 a relative destination root never reached
/// this check at all: `canonical_dest_root` failed on it, the sink kept
/// no canonical root, and containment was silently skipped; now that the
/// root is captured, the target has to resolve the same way.
///
/// dest-link-out-ends-run: a refusal for what the destination HOLDS — the
/// target, or a part of it, resolves outside the root (a link there that
/// leads out), or a part of it cannot be looked up (a chain of links too
/// long, a directory that may not be searched) — is an [`Uncontained`],
/// carried as that type with its [`UncontainedKind`], so a caller tells it
/// from every other refusal by the type and never by the words. Every
/// other refusal (a `..` beyond the existing prefix, a root that is not
/// there) stays a plain error.
pub fn verify_contained(canonical_module_root: &Path, target: &Path) -> Result<()> {
    /// What the deepest part of the target there is was found to be.
    enum Judged {
        /// Its canonical path.
        Canonical(PathBuf),
        /// cr-alr1-1: whether it lies within the root, found as the opener
        /// finds it.
        #[cfg(target_os = "linux")]
        Within(bool),
    }
    let mut probe: PathBuf = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .with_context(|| format!("resolve current_dir for '{}'", target.display()))?
            .join(target)
    };
    let judged = loop {
        let looked = std::fs::canonicalize(&probe).map(Judged::Canonical);
        // cr-alr1-1 (Linux): a place whose path is longer than `PATH_MAX`
        // (`ENAMETOOLONG`) — which the kernel reaches a name at a time, as a
        // short link to a place deep beneath the root does — is judged as
        // the opener judges it: walked by descriptors from `/`, the root
        // known by its identity among the directories on the way. Built
        // from `/` as a path, it was taken for an escape and ended the whole
        // run (`PROTOCOL_VIOLATION`) where the opener opens the file.
        #[cfg(target_os = "linux")]
        let looked = match looked {
            Err(error) if error.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                crate::copy::lies_within(canonical_module_root, &probe).map(Judged::Within)
            }
            looked => looked,
        };
        match looked {
            Ok(judged) => break judged,
            // `NotADirectory` means a component partway down the path is a
            // regular file, so the target does not exist — exactly what
            // `NotFound` means for this walk, and NOT evidence of an escape.
            // Unix reports ENOTDIR here where Windows reports not-found, and
            // treating that difference as a containment violation made a
            // per-file mkdir failure session-FATAL on Unix only: a tar-shard
            // member whose parent is an existing file aborted the whole
            // shard instead of being contained (pfc-3's promise, and the
            // exact shape of the audit-17 field failure).
            //
            // Escape detection is unaffected. The loop still stops at the
            // deepest EXISTING ancestor and still requires it to canonicalize
            // under the root, so a symlinked component pointing outside is
            // caught when that component itself is canonicalized.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                if matches!(probe.components().next_back(), Some(Component::ParentDir)) {
                    bail!(
                        "path '{}' has a '..' component beyond its deepest existing \
                         ancestor; it cannot be resolved for containment",
                        target.display()
                    );
                }
                if !probe.pop() {
                    bail!(
                        "path '{}' has no canonicalizable ancestor (root '{}' missing?)",
                        target.display(),
                        canonical_module_root.display()
                    );
                }
            }
            // dest-link-out-ends-run: a part of the target that cannot be
            // looked up — a chain of links too long, a directory that may
            // not be searched — cannot be shown to stay inside. It is
            // refused, as before; it is the destination's state, not the
            // path asked for.
            Err(error) => {
                return Err(Uncontained {
                    target: target.to_path_buf(),
                    root: canonical_module_root.to_path_buf(),
                    at: probe,
                    kind: UncontainedKind::CannotBeLookedUp,
                    resolved: None,
                    error: Some(error),
                }
                .into());
            }
        }
    };
    match judged {
        Judged::Canonical(canonical_ancestor) => {
            if !canonical_ancestor.starts_with(canonical_module_root) {
                return Err(Uncontained {
                    target: target.to_path_buf(),
                    root: canonical_module_root.to_path_buf(),
                    at: where_it_leads_out(canonical_module_root, &probe),
                    kind: UncontainedKind::LeadsOutside,
                    resolved: Some(canonical_ancestor),
                    error: None,
                }
                .into());
            }
        }
        #[cfg(target_os = "linux")]
        Judged::Within(true) => {}
        #[cfg(target_os = "linux")]
        Judged::Within(false) => {
            return Err(Uncontained {
                target: target.to_path_buf(),
                root: canonical_module_root.to_path_buf(),
                at: probe,
                kind: UncontainedKind::LeadsOutside,
                resolved: None,
                error: None,
            }
            .into())
        }
    }
    Ok(())
}

/// What a destination path was found to be when it could not be shown to
/// stay inside its root (dest-link-out-ends-run).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UncontainedKind {
    /// The path, or a part of it, resolves outside the root: a link there
    /// leads out of it.
    LeadsOutside,
    /// A part of the path could not be looked up — a chain of links too
    /// long, a directory that may not be searched — so whether it stays
    /// inside cannot be told.
    CannotBeLookedUp,
}

/// [`verify_contained`]'s refusal of a path for what the destination holds
/// there (dest-link-out-ends-run) — never for the path asked for, which the
/// wire validators refuse before anything is looked up. A fact about one
/// entry's place: a caller that writes many entries fails that one and
/// goes on. Its words are the check's, as they were; what an operator is
/// told is [`Uncontained::for_the_operator`].
#[derive(Debug)]
pub struct Uncontained {
    /// The path that was checked.
    pub target: PathBuf,
    root: PathBuf,
    /// The part of `target` found to stand in the way: the link that leads
    /// out (the first part of the path that resolves outside, where it can
    /// be told), or what could not be looked up.
    pub at: PathBuf,
    pub kind: UncontainedKind,
    /// Where `at` resolves to, when that is known.
    resolved: Option<PathBuf>,
    /// The system's answer to the lookup that failed.
    error: Option<std::io::Error>,
}

impl Uncontained {
    /// The system's error for the lookup that could not be made, if that is
    /// the refusal.
    pub fn io_error(&self) -> Option<&std::io::Error> {
        self.error.as_ref()
    }

    /// What an operator is told of this refusal of `entry`, the name of the
    /// entry it refuses below `dest_root` (the destination as the run names
    /// it): what at the destination stands in the way, by its name below
    /// the destination, and what to do — never a path outside it.
    pub fn for_the_operator(&self, dest_root: &Path, entry: &str) -> String {
        let below = |path: &Path| -> Option<String> {
            path.strip_prefix(dest_root)
                .ok()
                .filter(|rel| !rel.as_os_str().is_empty())
                .map(|rel| rel.display().to_string())
        };
        let culprit = below(&self.at).unwrap_or_else(|| entry.to_string());
        let entry_too = if culprit != entry && !entry.is_empty() {
            format!(" `{entry}` is not written there.")
        } else {
            String::new()
        };
        match self.kind {
            UncontainedKind::LeadsOutside => format!(
                "`{culprit}` at the destination is a link that leads outside the destination; \
                 nothing is written through it.{entry_too} Remove the link, or copy to the \
                 place it leads to, and copy again"
            ),
            UncontainedKind::CannotBeLookedUp => {
                let error = self
                    .error
                    .as_ref()
                    .map(|error| format!(" ({error})"))
                    .unwrap_or_default();
                format!(
                    "`{culprit}` at the destination cannot be looked up{error}, so it cannot be \
                     told whether it stays inside the destination; nothing is written there.\
                     {entry_too} Remove or repair `{culprit}`, and copy again"
                )
            }
        }
    }
}

impl std::fmt::Display for Uncontained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.kind, &self.resolved, &self.error) {
            (UncontainedKind::CannotBeLookedUp, _, Some(error)) => write!(
                f,
                "canonicalize '{}' for containment check: {error}",
                self.at.display()
            ),
            (UncontainedKind::CannotBeLookedUp, _, None) => write!(
                f,
                "canonicalize '{}' for containment check failed",
                self.at.display()
            ),
            (UncontainedKind::LeadsOutside, Some(resolved), _) => write!(
                f,
                "path '{}' resolves to '{}' which escapes module root '{}'",
                self.target.display(),
                resolved.display(),
                self.root.display()
            ),
            (UncontainedKind::LeadsOutside, None, _) => write!(
                f,
                "path '{}' resolves to a place which escapes module root '{}'",
                self.target.display(),
                self.root.display()
            ),
        }
    }
}

// The system's error is in the words above and kept in the value; it is
// deliberately no `source`: the refusal is the destination's state, never
// an I/O condition a retry of the connection could read in the chain.
impl std::error::Error for Uncontained {}

/// TREE_FIDELITY D12 (slice 2): the refusal of a way that leads out of the
/// root a walk by descriptor is made beneath — a link, or a `..`, that would
/// take the walk out of it — as a type of its own (D-2026-11-24-1), so that
/// a caller tells it from any other error by what it is, never by its
/// words: a listing gives its own refusal for the copy's walk's
/// ([`crate::held`]), and `rm` and `find -delete` know theirs
/// ([`crate::deletion::leads_out_of_the_root`]). Its words are each walk's
/// own, as each has always said it; its kind, each walk's own too.
#[derive(Debug)]
pub struct LeadsOutOfTheRoot {
    said: std::borrow::Cow<'static, str>,
}

impl LeadsOutOfTheRoot {
    /// The refusal, an error of `kind` that says `said`.
    pub(crate) fn error(
        kind: std::io::ErrorKind,
        said: impl Into<std::borrow::Cow<'static, str>>,
    ) -> std::io::Error {
        std::io::Error::new(kind, Self { said: said.into() })
    }
}

impl std::fmt::Display for LeadsOutOfTheRoot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.said)
    }
}

impl std::error::Error for LeadsOutOfTheRoot {}

/// Whether `error` is the refusal of a way out of the root a walk is made
/// beneath ([`LeadsOutOfTheRoot`]) — told by its type alone.
pub fn leads_out_of_the_root(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<LeadsOutOfTheRoot>())
}

/// The first part of `deepest` — the deepest part of a target there is,
/// which resolves outside `root` — that resolves outside it: the link that
/// leads out, for the operator's words. `deepest` itself where that cannot
/// be told.
fn where_it_leads_out(root: &Path, deepest: &Path) -> PathBuf {
    let mut leads_out = deepest.to_path_buf();
    for ancestor in deepest.ancestors().skip(1) {
        match std::fs::canonicalize(ancestor) {
            Ok(resolved) if resolved.starts_with(root) => return leads_out,
            Ok(_) => leads_out = ancestor.to_path_buf(),
            Err(_) => break,
        }
    }
    deepest.to_path_buf()
}

/// Compute the canonical form of `dest_root` for use in
/// `verify_contained` calls. If `dest_root` exists, this is just
/// `canonicalize(dest_root)`. If it doesn't yet (e.g. the receive
/// operation will create it), we walk to the deepest existing
/// ancestor and canonicalize that — that's the only frame of
/// reference symlinks could escape from at write time, since
/// new directories created under it inherit its canonical
/// identity.
///
/// R46-F3: every receive site that joins a wire-supplied
/// relative path under a destination root must pair `safe_join`
/// (lexical) with `verify_contained` (canonical), and the
/// canonical root needs to be computed once at the entry point
/// of the operation rather than per-entry. This helper is the
/// single chokepoint that gives all five sites the same
/// "deepest-existing-ancestor canonicalize" semantics.
///
/// Returns Err if the deepest-existing-ancestor walk hits the
/// filesystem root without finding a canonicalizable path
/// (extremely unusual — typically means the entire path was
/// invalid or the FS is in a weird state).
pub(crate) fn canonical_ancestor_and_tail(
    path: &Path,
) -> Result<(PathBuf, Vec<std::ffi::OsString>)> {
    if path.as_os_str().is_empty() {
        bail!("path is empty");
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .with_context(|| format!("resolve current_dir for '{}'", path.display()))?
            .join(path)
    };

    let mut resolved = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(name) => resolved.push(name),
            Component::ParentDir => {
                let canon_prefix = std::fs::canonicalize(&resolved).map_err(|e| {
                    eyre::eyre!(
                        "path '{}' contains '..' component over non-canonicalizable prefix '{}': {}",
                        path.display(),
                        resolved.display(),
                        e
                    )
                })?;
                resolved = canon_prefix;
                if !resolved.pop() {
                    bail!(
                        "path '{}' traverses above filesystem root via '..'",
                        path.display()
                    );
                }
            }
        }
    }

    let mut probe = resolved;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let canonical_ancestor = loop {
        match std::fs::canonicalize(&probe) {
            Ok(c) => break c,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                let Some(Component::Normal(name)) = probe.components().next_back() else {
                    bail!(
                        "destination root '{}' has no canonicalizable \
                         ancestor — filesystem root unreachable",
                        path.display()
                    );
                };
                tail.push(name.to_os_string());
                if !probe.pop() {
                    bail!(
                        "destination root '{}' has no canonicalizable \
                         ancestor — filesystem root unreachable",
                        path.display()
                    );
                }
            }
            Err(e) => {
                bail!(
                    "canonicalize '{}' for destination-root capture: {}",
                    probe.display(),
                    e
                );
            }
        }
    };
    tail.reverse();
    Ok((canonical_ancestor, tail))
}

/// Resolve `path` to its canonical deepest-existing ancestor plus any
/// non-existent trailing components, resolving `.` and `..` over existing
/// prefixes and rejecting `..` over non-existent prefixes.
pub fn canonical_target_path(path: &Path) -> Result<PathBuf> {
    let (mut out, tail) = canonical_ancestor_and_tail(path)?;
    for comp in tail {
        out.push(comp);
    }
    Ok(out)
}

/// The canonical deepest-existing ancestor of `dest_root` (see
/// `canonical_ancestor_and_tail`). af-4: a `..` over a non-existent
/// prefix (`dest/nonexistent/../../outside`) is refused rather than
/// popped past — the old lexical pop made the ancestor ABOVE `dest` the
/// containment frame on Windows, where `canonicalize` collapses `..`
/// before touching the filesystem.
pub fn canonical_dest_root(dest_root: &Path) -> Result<PathBuf> {
    let (canonical_ancestor, _tail) = canonical_ancestor_and_tail(dest_root)?;
    Ok(canonical_ancestor)
}

/// One-stop "lexically resolve a wire path against a destination
/// root, then verify the result stays inside the canonical root."
/// R46-F3: this is the local-receive analogue of `contained_join`
/// (which is the daemon-module-root chokepoint). Pairs with
/// `canonical_dest_root` for the canonical root capture.
///
/// Returns the lexical target path (NOT the canonicalized form)
/// so the caller writes to the path they expect; the returned
/// path is guaranteed to resolve under `canonical_root` post-
/// symlink-following, so it's safe to write/read/delete. There
/// remains a TOCTOU window between this check and the actual
/// filesystem op — the threat model accepts that, the same as
/// `contained_join` does on the daemon side.
pub fn safe_join_contained(
    canonical_root: &Path,
    dest_root: &Path,
    wire_path: &str,
) -> Result<PathBuf> {
    let target = safe_join(dest_root, wire_path)?;
    verify_contained(canonical_root, &target)?;
    Ok(target)
}

/// [`safe_join`] for a wire name that may carry raw bytes (contract v7):
/// the bytes, validated by [`validate_wire_path_bytes`], name the target;
/// otherwise the text does. Empty text with no bytes is the single-file
/// root case, as in [`safe_join`].
pub fn safe_join_named(root: &Path, wire_path: &str, raw: Option<&[u8]>) -> Result<PathBuf> {
    match raw {
        Some(raw) => Ok(root.join(validate_wire_path_bytes(raw)?)),
        None => safe_join(root, wire_path),
    }
}

/// [`safe_join_contained`] for a wire name that may carry raw bytes.
pub fn safe_join_contained_named(
    canonical_root: &Path,
    dest_root: &Path,
    wire_path: &str,
    raw: Option<&[u8]>,
) -> Result<PathBuf> {
    let target = safe_join_named(dest_root, wire_path, raw)?;
    verify_contained(canonical_root, &target)?;
    Ok(target)
}

// ─── Session amortization of the containment walk (sf-3d) ─────────

/// One part of a destination path as it looked, WITHOUT following it,
/// when a containment walk proved the path it begins contained.
#[derive(Clone, PartialEq, Eq, Debug)]
enum ComponentShape {
    /// A real directory. Resolution cannot leave the root through it.
    Directory,
    /// A symlink pointing at exactly this target. Repointing it changes
    /// the shape, so a cached verdict stops answering for it.
    Symlink(PathBuf),
    /// diff-resolve-uncached: nothing stands at this name — a place not
    /// made yet. Nothing below it is looked at: nothing can stand there.
    /// Made since, the shape changes, and the verdict is proven again.
    Missing,
}

/// A proof: the verdict of one full [`verify_contained`] walk — of the
/// anchor where the root is held, of one parent directory where nothing is
/// ([`ContainedPathCache`]) — that it resolves within `canonical_root`, and
/// the no-follow signature it was proven against.
#[derive(Debug)]
struct AnchorProof {
    canonical_root: PathBuf,
    shape: Vec<ComponentShape>,
}

/// How many anchors a cache keeps at most. Past it the map starts again:
/// a proof is only ever a walk saved, never a verdict lost.
const MAX_CACHED_ANCHORS: usize = 4096;

/// Amortizes the [`verify_contained`] canonicalization walk across the
/// entries of one session — the comparison's and the writers' alike.
///
/// `std::fs::canonicalize` resolves from the filesystem root, so a
/// per-entry containment check re-reads every part of the absolute
/// destination prefix — sf-3a measured 27–35 failed `readlink` calls per
/// received file, 2.71 M and 3.55 M over a 100,000-file fixture
/// (`docs/bench/sf3a-per-file-cost-2026-08-13/README.md`, candidate 3);
/// and, for a place not there yet, once more for each missing part, as
/// the walk climbs to the deepest part that stands
/// (diff-resolve-uncached: ~18 µs an entry, most of a fresh push of
/// 20,000 directories holding a file each).
///
/// ─── Two modes, told at construction, never guessed ────────────────
///
/// What a cached verdict may believe depends on what stands behind it, so
/// the cache is told — by the sink, which knows — whether the session's
/// writes are made beneath a root it holds ([`Self::beneath_a_held_root`])
/// or not ([`Self::new`], the default).
///
/// NOTHING HELD (sf-3d, unchanged) — on Windows, where every write is made
/// by its path, and on any sink whose root holds no directory: the path
/// check is the whole containment line, so a proof is of ONE PARENT
/// DIRECTORY — the full walk of that parent, from the filesystem's root,
/// which re-resolves the destination root's own ancestors and the whole
/// chain behind every symlink on the way — with the no-follow signature of
/// the chain below the root it was proven against (each part a real
/// directory, or a symlink and its exact target). A parent not proven yet
/// is walked; a chain that cannot be signed (a part missing, or a file)
/// takes the full walk of the entry. Nothing is believed past the parent
/// a proof was made for.
///
/// HELD (diff-resolve-uncached) — on Linux and macOS, where the sink holds
/// its root and makes every write beneath it, refusing a way out there
/// (TREE_FIDELITY slice 2): a proof is of the ANCHOR — the destination path
/// down to the deepest symlink on the entry's way, or the destination root
/// itself where there is none — the full walk of the anchor, with the
/// canonical root it was made for and the no-follow shape it was made
/// against (the root's own, then each part to the anchor). Every part below
/// an anchor is a real directory, or the first that is not there, so
/// whatever lies below a contained anchor is contained: a real directory
/// resolves to its parent's place and its own name, and the walk of a place
/// not there climbs to the deepest part that is. So a whole tree of real
/// directories is proven by one walk of its root. Held for the session,
/// such a proof believes two things about the past: the parts ABOVE the
/// destination root (its ancestors), and that a symlink whose text is
/// unchanged leads where it led (what its target's own parts became is not
/// looked at). Every write is made beneath the root the session holds, so a
/// change after a proof fails the one entry it meets, and nothing is
/// written outside — the root held is the line, as it is for every write.
///
/// ─── What every entry re-proves, in either mode ────────────────────
///
///   - the lexical wire validation ([`validate_wire_name`]);
///   - the no-follow signature of every part below the root on the entry's
///     way (and, held, of the root itself) — a part replaced by a symlink,
///     a symlink repointed, a part made since or gone, mismatches, evicts
///     that generation, and takes the walk again;
///   - the leaf: a destination that already exists as a symlink never
///     answers from its parents, it takes the full walk, so an escaping
///     symlink at the final component is refused unchanged.
///
/// Refusals are never cached: where a proof's walk refuses, the entry
/// takes the full walk of its own target, and that verdict — the very
/// error [`safe_join_contained`] gives — is the answer. So on a destination
/// nothing changes under, every verdict is the uncached one, error for
/// error, in either mode.
///
/// Reuse costs one `symlink_metadata` for each part below the root on the
/// entry's way (held, and the root's) with a `read_link` for a symlink, and
/// the leaf's, instead of a canonicalize walk of the whole absolute path.
/// Bounded: at most [`MAX_CACHED_ANCHORS`] proofs.
///
/// Concurrency mirrors the sf-3b parent-readiness cache: the map lock
/// only guards lookup (read) and insertion (write), each proof carries its
/// own async once-cell so distinct ones still prove concurrently, and no
/// lock is ever held across an await. The blocking form
/// ([`Self::safe_join_contained_named_blocking`], the comparison's, on
/// the blocking pool) shares the same cells.
#[derive(Default)]
pub struct ContainedPathCache {
    /// Whether the session's writes are beneath a root it holds — the
    /// anchored, session-long proofs — or not (sf-3d's, of one parent).
    held: bool,
    anchors: std::sync::RwLock<
        std::collections::HashMap<PathBuf, Arc<tokio::sync::OnceCell<AnchorProof>>>,
    >,
    /// Test-only proxy for the containment syscall cost. Incremented
    /// immediately before each full canonicalization walk, so the sf-3d
    /// guard can pin one walk per shared anchor without depending on an
    /// OS-specific syscall tracer in CI.
    #[cfg(test)]
    walks: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for ContainedPathCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let anchors = self.anchors.read().map_or(0, |anchors| anchors.len());
        f.debug_struct("ContainedPathCache")
            .field("anchors", &anchors)
            .finish_non_exhaustive()
    }
}

impl ContainedPathCache {
    /// A cache for a session whose writes are made by their paths — nothing
    /// held (Windows; a sink whose root holds no directory): sf-3d's proofs,
    /// of one parent directory each.
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache for a session that makes every write beneath a root it holds
    /// (TREE_FIDELITY slice 2): proofs of the anchor, held for the session.
    pub fn beneath_a_held_root() -> Self {
        Self {
            held: true,
            ..Self::default()
        }
    }

    /// Whether this cache was told its session's writes are beneath a root
    /// it holds.
    pub fn is_beneath_a_held_root(&self) -> bool {
        self.held
    }

    /// The amortized form of [`safe_join_contained`]: same inputs, same
    /// returned lexical target, same refusals.
    pub async fn safe_join_contained(
        &self,
        canonical_root: &Path,
        dest_root: &Path,
        wire_path: &str,
    ) -> Result<PathBuf> {
        self.safe_join_contained_named(canonical_root, dest_root, wire_path, None)
            .await
    }

    /// [`Self::safe_join_contained`] for a wire name that may carry raw
    /// bytes (contract v7): the bytes name the target when present.
    pub async fn safe_join_contained_named(
        &self,
        canonical_root: &Path,
        dest_root: &Path,
        wire_path: &str,
        raw: Option<&[u8]>,
    ) -> Result<PathBuf> {
        let (target, anchored) = match self.prepare(canonical_root, dest_root, wire_path, raw)? {
            Prepared::Walk(target) => {
                self.walk(canonical_root, &target)?;
                return Ok(target);
            }
            Prepared::Proven(target) => return Ok(target),
            Prepared::Anchored(target, anchored) => (target, anchored),
        };
        let Anchored { anchor, shape } = anchored;
        let cell = self.anchor_cell(&anchor);
        if let Some(proof) = cell.get() {
            if proof.canonical_root == canonical_root && proof.shape == shape {
                // Proven by another since `prepare` looked.
                return Ok(target);
            }
            // Proven for another shape: a stale generation, which goes.
            self.invalidate(&anchor, &cell);
        }
        let cell = self.anchor_cell(&anchor);
        let outcome = cell
            .get_or_try_init(|| async {
                self.walk(canonical_root, &anchor)?;
                Ok::<AnchorProof, eyre::Report>(AnchorProof {
                    canonical_root: canonical_root.to_path_buf(),
                    shape: shape.clone(),
                })
            })
            .await;
        match outcome {
            Ok(proof) if proof.canonical_root == canonical_root && proof.shape == shape => {
                Ok(target)
            }
            // Proven by another for another shape since this one was read:
            // not this entry's proof.
            Ok(_) => {
                self.walk(canonical_root, &target)?;
                Ok(target)
            }
            // A refusal is never cached: the entry's own walk answers.
            Err(_) => {
                self.invalidate(&anchor, &cell);
                self.walk(canonical_root, &target)?;
                Ok(target)
            }
        }
    }

    /// diff-resolve-uncached: [`Self::safe_join_contained_named`] for a
    /// caller on a blocking thread — the wire carrier's comparison, which
    /// runs on the blocking pool. The same cells, the same verdicts; where an
    /// anchor is not proven yet it is walked here, and two threads that meet
    /// one unproven anchor may each walk it once.
    pub fn safe_join_contained_named_blocking(
        &self,
        canonical_root: &Path,
        dest_root: &Path,
        wire_path: &str,
        raw: Option<&[u8]>,
    ) -> Result<PathBuf> {
        let (target, anchored) = match self.prepare(canonical_root, dest_root, wire_path, raw)? {
            Prepared::Walk(target) => {
                self.walk(canonical_root, &target)?;
                return Ok(target);
            }
            Prepared::Proven(target) => return Ok(target),
            Prepared::Anchored(target, anchored) => (target, anchored),
        };
        let Anchored { anchor, shape } = anchored;
        let cell = self.anchor_cell(&anchor);
        if let Some(proof) = cell.get() {
            if proof.canonical_root == canonical_root && proof.shape == shape {
                // Proven by another since `prepare` looked: taken away as
                // stale, a checker that had just proven it was walked again.
                return Ok(target);
            }
            // Proven for another shape: a stale generation, which goes.
            self.invalidate(&anchor, &cell);
        }
        match self.walk(canonical_root, &anchor) {
            Ok(()) => {
                // Taken by another meanwhile, it stays theirs.
                let _ = self.anchor_cell(&anchor).set(AnchorProof {
                    canonical_root: canonical_root.to_path_buf(),
                    shape,
                });
                Ok(target)
            }
            // A refusal is never cached: the entry's own walk answers.
            Err(_) => {
                self.walk(canonical_root, &target)?;
                Ok(target)
            }
        }
    }

    /// What one entry needs: the lexical target, and either the anchor its
    /// verdict hangs on — answered already when its proof stands — or the
    /// full walk.
    fn prepare(
        &self,
        canonical_root: &Path,
        dest_root: &Path,
        wire_path: &str,
        raw: Option<&[u8]>,
    ) -> Result<Prepared> {
        let validated = validate_wire_name(wire_path, raw)?;
        if validated.as_os_str().is_empty() {
            // The single-file destination case: `dest_root` IS the target,
            // so there is nothing below the root to amortize against.
            return Ok(Prepared::Walk(dest_root.to_path_buf()));
        }
        let target = dest_root.join(&validated);
        let mut chain: Vec<&OsStr> = validated.components().map(Component::as_os_str).collect();
        chain.pop();
        if !leaf_answers_from_parent(&target) {
            return Ok(Prepared::Walk(target));
        }
        let proven_for = if self.held {
            anchor_of(dest_root, &chain)
        } else {
            // sf-3d: the parent itself, signed by its chain below the root.
            target
                .parent()
                .zip(read_chain_shape(dest_root, &chain))
                .map(|(parent, shape)| (parent.to_path_buf(), shape))
        };
        let Some((anchor, shape)) = proven_for else {
            return Ok(Prepared::Walk(target));
        };
        // Read, and the proof compared outside the lock: the comparison asks
        // from every checker at once.
        let cell = self
            .anchors
            .read()
            .expect("contained-path cache lock poisoned")
            .get(&anchor)
            .cloned();
        let proven = cell
            .as_ref()
            .and_then(|cell| cell.get())
            .is_some_and(|proof| proof.canonical_root == canonical_root && proof.shape == shape);
        if proven {
            return Ok(Prepared::Proven(target));
        }
        Ok(Prepared::Anchored(target, Anchored { anchor, shape }))
    }

    fn anchor_cell(&self, anchor: &Path) -> Arc<tokio::sync::OnceCell<AnchorProof>> {
        let mut anchors = self
            .anchors
            .write()
            .expect("contained-path cache lock poisoned");
        if anchors.len() >= MAX_CACHED_ANCHORS && !anchors.contains_key(anchor) {
            anchors.clear();
        }
        Arc::clone(
            anchors
                .entry(anchor.to_path_buf())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
        )
    }

    fn invalidate(&self, anchor: &Path, observed: &Arc<tokio::sync::OnceCell<AnchorProof>>) {
        let mut anchors = self
            .anchors
            .write()
            .expect("contained-path cache lock poisoned");
        if anchors
            .get(anchor)
            .is_some_and(|current| Arc::ptr_eq(current, observed))
        {
            anchors.remove(anchor);
        }
    }

    fn walk(&self, canonical_root: &Path, target: &Path) -> Result<()> {
        #[cfg(test)]
        self.walks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        verify_contained(canonical_root, target)
    }

    #[cfg(test)]
    pub(crate) fn walks(&self) -> usize {
        self.walks.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn kept_keys(&self) -> Vec<PathBuf> {
        self.anchors
            .read()
            .expect("contained-path cache lock poisoned")
            .iter()
            .filter(|(_, cell)| cell.get().is_some())
            .map(|(key, _)| key.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn anchors_kept(&self) -> usize {
        self.anchors
            .read()
            .expect("contained-path cache lock poisoned")
            .len()
    }
}

/// [`ContainedPathCache::prepare`]'s answer.
enum Prepared {
    /// The full walk of the target answers.
    Walk(PathBuf),
    /// The anchor's standing proof answers: contained.
    Proven(PathBuf),
    /// The anchor is to be proven (or its proof is of another shape).
    Anchored(PathBuf, Anchored),
}

/// The anchor an entry's verdict hangs on, and the shape it is proven for.
struct Anchored {
    anchor: PathBuf,
    shape: Vec<ComponentShape>,
}

/// May the parent's containment verdict answer for this target?
///
/// Only when the final component is not itself a symlink. An existing
/// symlink leaf can resolve anywhere, so it always takes the full walk —
/// the same walk that refused it before this cache existed. A target that
/// does not exist resolves to its parent, which is exactly what
/// [`verify_contained`]'s walk-up does, including the `NotADirectory`
/// spelling Unix uses for a path blocked by a file component.
fn leaf_answers_from_parent(target: &Path) -> bool {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) => !metadata.file_type().is_symlink(),
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

/// sf-3d: the no-follow signature of the wire components below
/// `dest_root`, deepest last — a proof's, where nothing is held. `None`
/// means the chain cannot be signed right now — a component is missing or
/// is not a directory — which forbids caching a verdict against it.
fn read_chain_shape(dest_root: &Path, chain: &[&OsStr]) -> Option<Vec<ComponentShape>> {
    let mut probe = dest_root.to_path_buf();
    let mut shape = Vec::with_capacity(chain.len());
    for component in chain {
        probe.push(component);
        let file_type = std::fs::symlink_metadata(&probe).ok()?.file_type();
        if file_type.is_symlink() {
            shape.push(ComponentShape::Symlink(std::fs::read_link(&probe).ok()?));
        } else if file_type.is_dir() {
            shape.push(ComponentShape::Directory);
        } else {
            return None;
        }
    }
    Some(shape)
}

/// diff-resolve-uncached: the anchor of the parents `chain` below
/// `dest_root` — the path down to the deepest symlink among them, or
/// `dest_root` itself where there is none — with the no-follow shape it is
/// proven for: the root's own shape, then each part to and including the
/// anchor. `None` where the way cannot be signed: a part that is neither a
/// directory, a symlink nor missing (a file stands there), or one that
/// cannot be looked at — the full walk answers those. Everything below
/// the anchor on the way is a real directory, or missing, and nothing
/// below a missing part is looked at.
fn anchor_of(dest_root: &Path, chain: &[&OsStr]) -> Option<(PathBuf, Vec<ComponentShape>)> {
    let shape_at = |probe: &Path| -> Option<ComponentShape> {
        match std::fs::symlink_metadata(probe) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Some(ComponentShape::Symlink(std::fs::read_link(probe).ok()?))
            }
            Ok(metadata) if metadata.file_type().is_dir() => Some(ComponentShape::Directory),
            Ok(_) => None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Some(ComponentShape::Missing)
            }
            Err(_) => None,
        }
    };
    let mut shape = Vec::with_capacity(chain.len() + 1);
    shape.push(shape_at(dest_root)?);
    let mut probe = dest_root.to_path_buf();
    for component in chain {
        if shape.last() == Some(&ComponentShape::Missing) {
            break;
        }
        probe.push(component);
        shape.push(shape_at(&probe)?);
    }
    let deepest = shape
        .iter()
        .rposition(|part| matches!(part, ComponentShape::Symlink(_)))
        .unwrap_or(0);
    shape.truncate(deepest + 1);
    let mut anchor = dest_root.to_path_buf();
    for component in &chain[..deepest] {
        anchor.push(component);
    }
    Some((anchor, shape))
}

/// Detect strings that represent Windows-absolute paths regardless of
/// the host platform. This catches forms that `Path::components` on
/// Unix does not flag (because `C:` and `\` are normal characters
/// there, and `\foo` parses as a single path component).
///
/// Recognized:
///   - `\\?\...` and `\\.\...` (NT and DOS device paths)
///   - `\\server\share\...` (UNC paths)
///   - `\foo`, `\foo\bar`, bare `\` (Windows-root-shaped — caught
///     here so receivers running Unix don't accept them as relative
///     filenames; R1-F1 of `docs/reviews/followup_review_2026-05-02.md`)
///   - `//server/share/...` (UNC-shaped with forward slashes)
///   - `C:\...`, `C:/...`, or just `C:` for any letter (drive-relative)
fn looks_like_windows_absolute(s: &str) -> bool {
    // UNC and NT/DOS device paths.
    if s.starts_with("\\\\") || s.starts_with("//") {
        return true;
    }
    // Single leading backslash. On Unix this is a normal char as far as
    // Path::components is concerned, but in the protocol context this
    // is a Windows-shaped root path (e.g. `\Windows\System32`) and
    // should be rejected uniformly across hosts.
    if s.starts_with('\\') {
        return true;
    }
    // Drive-letter forms: at least 2 chars where chars[0] is ASCII alpha
    // and chars[1] is ':'.
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

#[cfg(test)]
mod raw_byte_tests {
    //! Contract v7 (D-F): raw name bytes are held to exactly the text
    //! rules — no `..`, no absolute or Windows-absolute form, no NUL —
    //! and only a host that can create names from bytes accepts them.
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    mod byte_capable {
        use super::*;
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        #[test]
        fn a_non_utf8_name_validates_to_its_exact_bytes() {
            let validated = validate_wire_path_bytes(b"sub/caf\xe9.txt").unwrap();
            assert_eq!(
                validated,
                PathBuf::from(OsStr::from_bytes(b"sub/caf\xe9.txt"))
            );
            let joined = safe_join_named(
                Path::new("/root"),
                "sub/caf\u{fffd}.txt",
                Some(b"sub/caf\xe9.txt"),
            )
            .unwrap();
            assert_eq!(
                joined,
                PathBuf::from(OsStr::from_bytes(b"/root/sub/caf\xe9.txt"))
            );
        }

        #[test]
        fn raw_bytes_are_refused_for_every_escape_the_text_form_refuses() {
            for (raw, why) in [
                (&b"../caf\xe9.txt"[..], "parent"),
                (&b"/etc/caf\xe9"[..], "absolute"),
                (&b"caf\xe9/../../x"[..], "parent inside"),
                (&b"caf\0\xe9"[..], "NUL"),
                (&b"C:\\caf\xe9"[..], "windows absolute"),
                (&b"."[..], "normalizes to empty"),
            ] {
                assert!(
                    validate_wire_path_bytes(raw).is_err(),
                    "{why} must be refused"
                );
                assert!(
                    safe_join_contained_named(
                        Path::new("/root"),
                        Path::new("/root"),
                        "x",
                        Some(raw)
                    )
                    .is_err(),
                    "{why} must be refused by the contained join"
                );
            }
        }

        #[test]
        fn dot_components_in_raw_bytes_are_stripped_like_text() {
            let validated = validate_wire_path_bytes(b"./sub/./caf\xe9.txt").unwrap();
            assert_eq!(
                validated,
                PathBuf::from(OsStr::from_bytes(b"sub/caf\xe9.txt"))
            );
        }
    }

    #[cfg(not(all(unix, not(target_os = "macos"))))]
    #[test]
    fn a_host_that_cannot_store_raw_names_refuses_every_raw_path_with_the_intake_reason() {
        let err = validate_wire_path_bytes(b"caf\xe9.txt").unwrap_err();
        assert_eq!(
            format!("{err}"),
            crate::raw_name::DESTINATION_CANNOT_STORE_REASON
        );
        assert!(
            safe_join_named(Path::new("/root"), "caf\u{fffd}.txt", Some(b"caf\xe9.txt")).is_err()
        );
        // The text form is unaffected.
        assert_eq!(
            safe_join_named(Path::new("/root"), "caf\u{fffd}.txt", None).unwrap(),
            PathBuf::from("/root/caf\u{fffd}.txt")
        );
    }
}

#[cfg(test)]
mod typed_components_tests {
    use super::*;

    /// cr-uv3-3: a typed path is its components between `/`, each one
    /// name. What Unix allows in a name is a name; what Windows cannot
    /// hold as one name is refused there, never read as two.
    #[test]
    fn a_typed_path_is_its_components_between_slashes() {
        let unix =
            |typed: &[u8]| typed_components(typed, false).map(|path| path.components().count());
        for (typed, names) in [
            (&b"a/b"[..], 2),
            (b"a//b/./c/", 3),
            (b"", 0),
            (b"./", 0),
            (b"\\notes", 1),
            (b"C:receipt", 1),
            (b"quarter\\notes.pst", 1),
            (b"t/quarter\\notes.pst", 2),
            (b"t/bad\xff.dat", 2),
            (b" lead/trail ", 2),
            (b"~x/C:\\y", 2),
        ] {
            #[cfg(unix)]
            assert_eq!(
                unix(typed).ok(),
                Some(names),
                "{}",
                String::from_utf8_lossy(typed)
            );
            #[cfg(not(unix))]
            let _ = (unix, typed, names);
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            // Each name is the bytes typed, and nothing else.
            let path = typed_components(b"t/quarter\\notes.pst", false).unwrap();
            assert_eq!(
                path.file_name().map(|name| name.as_bytes()),
                Some(&b"quarter\\notes.pst"[..])
            );
            assert_eq!(path, Path::new("t").join("quarter\\notes.pst"));
        }
        for refused in [&b".."[..], b"a/../b", b"a/..", b"a\0b"] {
            assert!(typed_components(refused, false).is_err());
            assert!(typed_components(refused, true).is_err());
        }
        // Under the Windows rule: one name, or refused — before any disk
        // is asked.
        for (typed, one_name) in [
            (&b"plain.txt"[..], true),
            (b"dir/sub/plain.txt", true),
            (b"quarter\\notes.pst", false),
            (b"\\notes", false),
            (b"C:receipt", false),
            (b"dir/C:receipt", false),
            (b"bad\xff.dat", false),
        ] {
            let read = typed_components(typed, true);
            assert_eq!(read.is_ok(), one_name, "{}", String::from_utf8_lossy(typed));
            if let Err(refusal) = read {
                assert!(
                    refusal
                        .to_string()
                        .contains("cannot be the name of an entry"),
                    "{refusal}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// af-4 (AC-4): `root/nonexistent/../../outside` never passes
    /// `verify_contained`, on any platform. On Unix `canonicalize` stops
    /// at the missing component, so the walk meets the `..` it would
    /// otherwise drop and refuses it; on Windows the OS collapses `..`
    /// lexically before touching the filesystem, so the walk sees the
    /// ancestor above `root` and refuses the escape. A `..` that stays
    /// inside the root is refused on Unix (unresolvable) and resolves on
    /// Windows (lexical, to `root/escape`) — both contained. A target
    /// under a not-yet-created directory, and a `..` the filesystem
    /// resolves over an existing prefix, are accepted everywhere.
    #[test]
    fn verify_contained_refuses_parent_dir_beyond_deepest_existing_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();

        let err = verify_contained(&root, &root.join("nonexistent/../../outside")).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("'..'") || text.contains("escapes module root"),
            "refused, for its '..' or as an escape: {err:#}"
        );

        let inside = verify_contained(&root, &root.join("nonexistent/../escape"));
        if cfg!(windows) {
            inside.expect("Windows collapses the '..' lexically to root/escape");
        } else {
            let err = inside.expect_err("Unix cannot resolve the '..' past a missing component");
            assert!(err.to_string().contains("'..'"), "{err:#}");
        }

        verify_contained(&root, &root.join("nonexistent/new.txt"))
            .expect("a new file under a new directory is contained");
        verify_contained(&root, &root.join("sub/../ok.txt"))
            .expect("a '..' over an existing prefix resolves through the filesystem");
    }

    /// af-4: a RELATIVE destination root (`blit copy src/ dst/`, typed in
    /// the folder) now has a canonical root — the current directory's —
    /// so its relative targets must verify under it, not fail for lacking
    /// a canonicalizable ancestor. Pins the `saved_jobs` integration
    /// failures the first af-4 cut caused. Reads the current directory
    /// without changing it.
    #[test]
    fn relative_targets_verify_under_the_current_directorys_canonical_root() {
        let cwd = std::env::current_dir().unwrap();
        let canonical_cwd = std::fs::canonicalize(&cwd).unwrap();
        let fresh = format!("af4-relative-{}", std::process::id());
        let root = Path::new(&fresh).join("dst");
        assert!(
            !cwd.join(&root).exists(),
            "the relative root must not exist yet"
        );

        assert_eq!(canonical_dest_root(&root).unwrap(), canonical_cwd);
        verify_contained(&canonical_cwd, &root.join("a.txt"))
            .expect("a relative target under a not-yet-created relative root is contained");
        let err = verify_contained(&canonical_cwd, &root.join("../../../escape")).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("'..'") || text.contains("escapes module root"),
            "{err:#}"
        );
    }

    /// af-4 (AC-4): `canonical_dest_root` refuses a `..` over a
    /// non-existent prefix instead of popping past it into an ancestor
    /// above the destination, and still resolves a `..` over an existing
    /// prefix and a not-yet-created tail to the right frame.
    #[test]
    fn canonical_dest_root_refuses_parent_dir_over_nonexistent_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical_tmp = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(tmp.path().join("existing")).unwrap();

        let err = canonical_dest_root(&tmp.path().join("nonexistent/../../outside")).unwrap_err();
        assert!(err.to_string().contains("'..'"), "{err:#}");

        assert_eq!(
            canonical_dest_root(&tmp.path().join("existing/../new_root")).unwrap(),
            canonical_tmp,
            "a '..' over an existing prefix resolves; the new tail is not yet a frame"
        );
        assert_eq!(
            canonical_dest_root(&tmp.path().join("existing")).unwrap(),
            canonical_tmp.join("existing")
        );
    }

    #[test]
    fn empty_passes_as_empty() {
        assert_eq!(validate_wire_path("").unwrap(), PathBuf::new());
    }

    #[test]
    fn safe_join_empty_returns_root() {
        let root = Path::new("/dest/file.txt");
        assert_eq!(
            safe_join(root, "").unwrap(),
            PathBuf::from("/dest/file.txt")
        );
    }

    #[test]
    fn simple_relative_passes() {
        assert_eq!(
            validate_wire_path("foo/bar.txt").unwrap(),
            PathBuf::from("foo/bar.txt")
        );
    }

    #[test]
    fn safe_join_simple() {
        let root = Path::new("/dest");
        assert_eq!(
            safe_join(root, "foo/bar.txt").unwrap(),
            PathBuf::from("/dest/foo/bar.txt")
        );
    }

    #[test]
    fn dot_components_stripped() {
        assert_eq!(
            validate_wire_path("./foo/./bar").unwrap(),
            PathBuf::from("foo/bar")
        );
    }

    #[test]
    fn parent_dir_rejected() {
        assert!(validate_wire_path("../etc/passwd").is_err());
        assert!(validate_wire_path("foo/../etc/passwd").is_err());
        assert!(validate_wire_path("foo/bar/..").is_err());
    }

    #[test]
    fn parent_dir_inside_filename_allowed() {
        // `foo..bar.txt` is a legitimate filename; only a `..` *component*
        // is dangerous. The component split on `/` keeps these intact.
        assert_eq!(
            validate_wire_path("foo..bar.txt").unwrap(),
            PathBuf::from("foo..bar.txt")
        );
        assert_eq!(
            validate_wire_path("dir/foo..bar/baz").unwrap(),
            PathBuf::from("dir/foo..bar/baz")
        );
    }

    #[test]
    fn unix_absolute_rejected() {
        assert!(validate_wire_path("/etc/passwd").is_err());
        assert!(validate_wire_path("/").is_err());
    }

    #[test]
    fn windows_drive_letter_rejected() {
        assert!(validate_wire_path("C:\\evil").is_err());
        assert!(validate_wire_path("C:/evil").is_err());
        assert!(validate_wire_path("c:foo").is_err()); // drive-relative
        assert!(validate_wire_path("Z:\\").is_err());
    }

    #[test]
    fn windows_unc_rejected() {
        assert!(validate_wire_path("\\\\server\\share\\file").is_err());
        assert!(validate_wire_path("\\\\?\\C:\\evil").is_err());
        assert!(validate_wire_path("\\\\.\\pipe\\evil").is_err());
        // `//server/share` is also UNC-shaped on Windows.
        assert!(validate_wire_path("//server/share/file").is_err());
    }

    /// R1-F1 (followup_review_2026-05-02): single leading backslash is
    /// Windows-root-shaped and must be rejected on Unix hosts where
    /// `Path::components` would otherwise treat it as a normal
    /// component.
    #[test]
    fn single_leading_backslash_rejected() {
        assert!(validate_wire_path("\\Windows\\System32").is_err());
        assert!(validate_wire_path("\\tmp\\file").is_err());
        assert!(validate_wire_path("\\foo").is_err());
        assert!(validate_wire_path("\\").is_err());
    }

    #[test]
    fn nul_byte_rejected() {
        assert!(validate_wire_path("foo\0bar").is_err());
        assert!(validate_wire_path("\0").is_err());
    }

    #[test]
    fn safe_join_rejects_traversal() {
        let root = Path::new("/dest");
        assert!(safe_join(root, "../escape").is_err());
        assert!(safe_join(root, "/etc/passwd").is_err());
        assert!(safe_join(root, "C:\\evil").is_err());
    }

    #[test]
    fn deep_relative_passes() {
        let root = Path::new("/dest");
        assert_eq!(
            safe_join(root, "a/b/c/d/e.txt").unwrap(),
            PathBuf::from("/dest/a/b/c/d/e.txt")
        );
    }

    #[test]
    fn unicode_filename_passes() {
        let root = Path::new("/dest");
        assert_eq!(
            safe_join(root, "résumé/日本語/file.txt").unwrap(),
            PathBuf::from("/dest/résumé/日本語/file.txt")
        );
    }

    #[test]
    fn trailing_slash_normalizes() {
        // `foo/bar/` is a directory hint — Path::components yields
        // ["foo", "bar"] without a trailing CurDir, so this is just
        // foo/bar after normalization.
        assert_eq!(
            validate_wire_path("foo/bar/").unwrap(),
            PathBuf::from("foo/bar")
        );
    }

    /// R1-F3 (followup_review_2026-05-02): `"."` and `"./"` are
    /// directory-hint forms, not file paths. They must not be conflated
    /// with the legitimate empty single-file destination case (`""`),
    /// so a non-empty input that normalizes to zero normal components
    /// is rejected.
    #[test]
    fn just_dot_rejected() {
        assert!(validate_wire_path(".").is_err());
        assert!(validate_wire_path("./").is_err());
        assert!(validate_wire_path("./.").is_err());
    }
}

#[cfg(test)]
mod unicode_edge_cases {
    //! audit-6 item 4: exotic-but-valid Unicode in wire paths. The
    //! path-safety boundary is defined purely by ASCII structural
    //! markers — `/` (0x2F) separators, the `..` / `.` / root / prefix
    //! component shapes, and NUL. These tests lock in that Unicode
    //! normalization forms, bidirectional-override marks, zero-width
    //! joiners, and Unicode separator/dot lookalikes are all treated as
    //! opaque bytes inside a single `Normal` component: preserved
    //! verbatim, never folded, and never able to smuggle a traversal.
    //!
    //! Non-UTF-8 byte sequences cannot reach these helpers — the `&str`
    //! signature excludes them by construction, and proto `string`
    //! decode rejects invalid UTF-8 upstream before any wire path
    //! arrives here. So there is no raw-bytes case to assert on.

    use super::*;

    #[test]
    fn nfc_and_nfd_are_preserved_verbatim_and_distinct() {
        // "café": NFC = single U+00E9; NFD = 'e' + U+0301 combining acute.
        let nfc = "caf\u{00E9}/file.txt";
        let nfd = "cafe\u{0301}/file.txt";
        let nfc_out = validate_wire_path(nfc).unwrap();
        let nfd_out = validate_wire_path(nfd).unwrap();
        // Preserved byte-for-byte — the layer performs no normalization.
        assert_eq!(nfc_out, PathBuf::from(nfc));
        assert_eq!(nfd_out, PathBuf::from(nfd));
        // And the two forms stay distinct (no NFD→NFC folding).
        assert_ne!(nfc_out, nfd_out);
    }

    #[test]
    fn bidi_override_is_an_opaque_component() {
        // U+202E RIGHT-TO-LEFT OVERRIDE — a display-spoofing mark, but
        // not a path separator. Passes as a normal component, preserved
        // verbatim; the spoofing risk is a UI concern, not containment.
        let wire = "inv\u{202E}cod.exe";
        assert_eq!(validate_wire_path(wire).unwrap(), PathBuf::from(wire));
    }

    #[test]
    fn zero_width_joiner_and_space_are_opaque_components() {
        let wire = "a\u{200D}b/c\u{200B}d.txt"; // ZWJ + zero-width space
        assert_eq!(validate_wire_path(wire).unwrap(), PathBuf::from(wire));
    }

    #[test]
    fn unicode_separator_lookalikes_do_not_split_components() {
        // Fullwidth solidus (U+FF0F) and fraction slash (U+2044) are NOT
        // ASCII `/` (0x2F), so they stay inside a single component and
        // cannot create a nested path or traversal.
        let wire = "a\u{FF0F}b\u{2044}c";
        let out = validate_wire_path(wire).unwrap();
        assert_eq!(out, PathBuf::from(wire));
        assert_eq!(out.components().count(), 1);
    }

    #[test]
    fn unicode_dot_lookalikes_are_not_parent_dir() {
        // Fullwidth full stop (U+FF0E) is not ASCII `.` (0x2E), so the
        // lookalike "．．" is a normal filename, never a `..` component.
        let wire = "\u{FF0E}\u{FF0E}/file"; // visually "../file"
        let out = validate_wire_path(wire).unwrap();
        assert_eq!(out, PathBuf::from(wire));
        let first = out.components().next().unwrap();
        assert!(matches!(first, Component::Normal(_)));
    }

    #[test]
    fn ascii_dotdot_with_combining_mark_is_normal_not_traversal() {
        // A real `..` is exactly two 0x2E bytes as a whole component.
        // Appending a combining mark yields a 3-codepoint normal
        // filename — it must NOT be rejected as traversal, NOR collapse
        // to a parent-dir component.
        let wire = "..\u{0301}/file"; // ".." + combining acute, then /file
        let out = validate_wire_path(wire).unwrap();
        assert_eq!(out, PathBuf::from(wire));
        let first = out.components().next().unwrap();
        assert!(matches!(first, Component::Normal(_)));
    }

    #[test]
    fn unicode_components_join_safely_under_root() {
        let root = Path::new("/dest");
        let wire = "caf\u{0301}/\u{65E5}\u{672C}\u{8A9E}/\u{202E}x.txt";
        let joined = safe_join(root, wire).unwrap();
        assert!(joined.starts_with("/dest"));
    }
}

/// Containment behaviour that must be IDENTICAL on every platform.
///
/// Separate from `containment_tests` below, which is Unix-only because it
/// needs real symlinks. The bug this module was created for was precisely a
/// platform DISAGREEMENT — Unix reported `ENOTDIR` where Windows reported
/// not-found, and only Unix escalated a per-file failure to session-fatal —
/// so a guard living in a Unix-gated module could not have caught it.
#[cfg(test)]
mod containment_cross_platform_tests {
    use super::*;
    use tempfile::tempdir;

    fn module_root(tmp: &std::path::Path) -> PathBuf {
        let root = tmp.join("module");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::canonicalize(&root).unwrap()
    }

    /// A path whose MIDDLE COMPONENT is a regular file is not an escape — it
    /// is a path that does not exist. Treating the Unix spelling of that
    /// (`ENOTDIR`) as a containment violation made a tar-shard member whose
    /// parent is an existing file abort the ENTIRE shard on Unix, instead of
    /// being contained as that member's own failure — breaking pfc-3's
    /// promise on exactly the shape of the audit-17 field failure.
    ///
    /// NOTE ON ITS OWN GUARD VALUE: on Windows this test passes with or
    /// without the fix, because Windows reports not-found where Unix reports
    /// ENOTDIR — so it can only go red on Unix. That is stated here rather
    /// than left to be discovered, because a Windows-only run of this test
    /// proves nothing about the bug it guards.
    ///
    /// PROVEN on real Linux (2026-08-01, `michael@gabrielle`, x86_64, rustc
    /// 1.97.1): removing the `NotADirectory` arm reds both this test and
    /// `tar_shard_member_with_an_unmakeable_parent_fails_alone`; restoring it
    /// returns 516/516 green in `blit-core --lib`.
    #[test]
    fn a_path_blocked_by_a_file_component_is_contained_not_an_escape() {
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        // A regular file sits where a directory would need to be.
        std::fs::write(root.join("cache"), b"not a directory").unwrap();

        verify_contained(&root, &root.join("cache/blocked.txt")).expect(
            "a member blocked by a file component is a per-file failure, not a \
             containment violation",
        );
        // Deeper than one level, so the walk-up loop runs more than once.
        verify_contained(&root, &root.join("cache/a/b/c.txt"))
            .expect("the walk-up must keep climbing past non-existent components");
    }

    /// The relaxation above must not weaken escape detection: a path that
    /// genuinely resolves outside the root is still rejected.
    #[test]
    fn an_absolute_path_outside_the_root_is_still_rejected() {
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside = std::fs::canonicalize(&outside).unwrap();

        let err = verify_contained(&root, &outside.join("target.txt"))
            .expect_err("a path resolving outside the root must still be refused");
        assert!(err.to_string().contains("escapes module root"), "{err}");
    }
}

/// sf-3d: the cached resolver must return the SAME verdict as the
/// per-file walk for every shape the containment contract names.
///
/// Cross-platform on purpose. The escape cases that need real symlinks
/// live in `contained_path_cache_symlink_tests` below; these hold on
/// every host, so a Windows-only run still exercises the cache's
/// lexical, missing-path and blocked-component behaviour.
#[cfg(test)]
mod contained_path_cache_tests {
    use super::*;
    use tempfile::tempdir;

    fn dest(tmp: &Path) -> (PathBuf, PathBuf) {
        let root = tmp.join("dst");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = canonical_dest_root(&root).unwrap();
        (root, canonical)
    }

    #[tokio::test]
    async fn cached_resolution_matches_the_uncached_one() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/existing.txt"), b"x").unwrap();
        // A regular file where a directory would have to be: contained
        // per-file failure, not an escape (the `NotADirectory` arm).
        std::fs::write(root.join("blocker"), b"not a directory").unwrap();

        let cache = ContainedPathCache::new();
        for wire in [
            "",
            "top.txt",
            "sub/existing.txt",
            "sub/new.txt",
            "fresh/deep/new.txt",
            "blocker/blocked.txt",
        ] {
            let uncached = safe_join_contained(&canonical, &root, wire);
            let cached = cache.safe_join_contained(&canonical, &root, wire).await;
            assert_eq!(
                uncached.is_ok(),
                cached.is_ok(),
                "verdict differs for {wire:?}: {uncached:?} vs {cached:?}"
            );
            if let (Ok(uncached), Ok(cached)) = (uncached, cached) {
                assert_eq!(uncached, cached, "target differs for {wire:?}");
            }
        }
    }

    #[tokio::test]
    async fn lexical_refusals_are_never_cached_away() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        let cache = ContainedPathCache::new();
        // Warm the cache on a legitimate sibling first.
        cache
            .safe_join_contained(&canonical, &root, "sub/ok.txt")
            .await
            .unwrap();

        for wire in ["../escape", "/etc/passwd", "C:\\evil", "sub/../../escape"] {
            assert!(
                cache
                    .safe_join_contained(&canonical, &root, wire)
                    .await
                    .is_err(),
                "wire path {wire:?} must still be refused"
            );
        }
    }

    /// Nothing held (sf-3d): siblings share one walk, and a new directory
    /// earns its own — each proof is of one parent.
    #[tokio::test]
    async fn siblings_share_one_walk_and_a_new_directory_earns_its_own() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        let cache = ContainedPathCache::new();
        assert!(!cache.is_beneath_a_held_root());

        for index in 0..8 {
            cache
                .safe_join_contained(&canonical, &root, &format!("a/file-{index}.txt"))
                .await
                .unwrap();
        }
        assert_eq!(cache.walks(), 1);

        cache
            .safe_join_contained(&canonical, &root, "b/file.txt")
            .await
            .unwrap();
        assert_eq!(cache.walks(), 2, "a distinct parent proves itself");
    }

    /// diff-resolve-uncached, the root held: siblings share the walk that
    /// proves their way, and so do cousins — a tree of real directories is
    /// proven by one walk of its root, whatever stands in it or is not there
    /// yet. Each distinct parent walked once (sf-3d, nothing held), a tree
    /// of 20,000 directories holding a file each walked 20,000 times.
    #[tokio::test]
    async fn siblings_and_cousins_share_the_one_walk_of_their_root() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        let cache = ContainedPathCache::beneath_a_held_root();

        for index in 0..8 {
            cache
                .safe_join_contained(&canonical, &root, &format!("a/file-{index}.txt"))
                .await
                .unwrap();
        }
        assert_eq!(cache.walks(), 1);

        cache
            .safe_join_contained(&canonical, &root, "b/file.txt")
            .await
            .unwrap();
        for wire in ["b/new/deeper/file.txt", "not-yet/file.txt", "a/b/c/d"] {
            cache
                .safe_join_contained(&canonical, &root, wire)
                .await
                .unwrap();
        }
        assert_eq!(
            cache.walks(),
            1,
            "a distinct parent of real directories is proven by its root's walk"
        );
        // The blocking form, the comparison's, answers from the same proof.
        cache
            .safe_join_contained_named_blocking(&canonical, &root, "b/other.txt", None)
            .unwrap();
        assert_eq!(cache.walks(), 1);
        assert_eq!(cache.anchors_kept(), 1, "one anchor: the root");
    }

    /// diff-resolve-uncached, the root held: a destination root not there
    /// yet is proven as it is, and proven again once it is made — its own
    /// shape is part of the proof.
    #[test]
    fn a_root_not_there_yet_is_proven_again_once_it_is_made() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("not").join("yet");
        let canonical = canonical_dest_root(&root).unwrap();
        let cache = ContainedPathCache::beneath_a_held_root();
        for wire in ["f", "d/f"] {
            assert_eq!(
                cache
                    .safe_join_contained_named_blocking(&canonical, &root, wire, None)
                    .unwrap(),
                root.join(wire)
            );
        }
        assert_eq!(cache.walks(), 1);
        std::fs::create_dir_all(&root).unwrap();
        cache
            .safe_join_contained_named_blocking(&canonical, &root, "d/f", None)
            .unwrap();
        assert_eq!(cache.walks(), 2, "the root made since is proven again");
    }
}

/// sf-3d escape cases that need real symlinks. Unix-only for the same
/// reason `containment_tests` is: `std::os::unix::fs::symlink`.
#[cfg(unix)]
#[cfg(test)]
mod contained_path_cache_symlink_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn dest(tmp: &Path) -> (PathBuf, PathBuf) {
        let root = tmp.join("dst");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = canonical_dest_root(&root).unwrap();
        (root, canonical)
    }

    /// What a verdict is, to compare two: the target, or the refusal — its
    /// kind (a place that leads out, one that cannot be looked up, a name
    /// refused as it reads) and its words.
    fn verdict(result: Result<PathBuf>) -> std::result::Result<PathBuf, (String, String)> {
        result.map_err(|error| {
            let kind = match error.downcast_ref::<Uncontained>() {
                Some(uncontained) => format!("{:?}", uncontained.kind),
                None => "refused as it reads".to_string(),
            };
            (kind, format!("{error:#}"))
        })
    }

    /// diff-resolve-uncached, the differential guard: over a destination
    /// holding every case the uncached walk's own tests have — a link out at
    /// the place, on the way to it, a dangling one inside and out, one that
    /// leads out and back in, one inside, a loop, `..` and absolute names, a
    /// place not there yet, a file on the way, a directory that may not be
    /// searched, a name that is not text, the root itself, and a root not
    /// there yet — the cache's verdict is the uncached one for every entry,
    /// target for target and refusal for refusal, kind and words: cold and
    /// warm, in either order, blocking and async, where nothing is held and
    /// where the root is; and for a canonical root other than the one a
    /// proof was made for.
    #[tokio::test]
    async fn the_cached_verdict_is_the_uncached_one_for_every_case() {
        let tmp = tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (root, canonical) = dest(&base);
        let outside = base.join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("victim"), b"v").unwrap();
        std::fs::create_dir_all(root.join("ok")).unwrap();
        std::fs::write(root.join("ok/f"), b"f").unwrap();
        std::fs::create_dir_all(root.join("deep/a/b")).unwrap();
        std::fs::write(root.join("blocker"), b"a file").unwrap();
        symlink(outside.join("victim"), root.join("leafout")).unwrap();
        symlink(&outside, root.join("wayout")).unwrap();
        symlink(root.join("nowhere"), root.join("dangle")).unwrap();
        symlink(base.join("nowhere"), root.join("dangleout")).unwrap();
        symlink("ok", root.join("inlink")).unwrap();
        symlink(&base, root.join("back")).unwrap();
        symlink("loop2", root.join("loop1")).unwrap();
        symlink("loop1", root.join("loop2")).unwrap();
        let locked = root.join("locked");
        std::fs::create_dir_all(locked.join("sub")).unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            std::fs::create_dir_all(root.join(OsStr::from_bytes(b"raw\xff"))).unwrap();
        }
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        struct Unlock(PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _unlock = Unlock(locked.clone());

        let mut entries: Vec<(&str, Option<&[u8]>)> = [
            "",
            "ok",
            "ok/f",
            "ok/new",
            "ok/new/deeper/f",
            "deep/a/b",
            "deep/a/b/f",
            "fresh/deep/f",
            "leafout",
            "leafout/x",
            "wayout",
            "wayout/f",
            "wayout/sub/f",
            "dangle",
            "dangle/f",
            "dangleout",
            "dangleout/f",
            "inlink/f",
            "inlink/new/f",
            "back/dst/ok/f",
            "back/outside/f",
            "blocker",
            "blocker/f",
            "loop1",
            "loop1/f",
            "locked/f",
            "locked/sub/f",
            "../escape",
            "ok/../../escape",
            "/etc/passwd",
            "C:\\evil",
        ]
        .into_iter()
        .map(|wire| (wire, None))
        .collect();
        // Names that are not text: where a name can be other than text.
        if cfg!(target_os = "linux") {
            entries.push(("raw\u{FFFD}", Some(&b"raw\xff"[..])));
            entries.push(("raw\u{FFFD}/f", Some(&b"raw\xff/f"[..])));
            entries.push(("raw\u{FFFD}/new/f", Some(&b"raw\xff/new/f"[..])));
        }
        let uncached = |root: &Path, canonical: &Path, wire: &str, raw: Option<&[u8]>| {
            verdict(safe_join_contained_named(canonical, root, wire, raw))
        };
        let refused_somewhere = entries
            .iter()
            .filter(|(wire, raw)| uncached(&root, &canonical, wire, *raw).is_err())
            .count();
        assert!(
            refused_somewhere >= 10,
            "the cases refuse: {refused_somewhere}"
        );

        for (order, held) in [
            ("forward", false),
            ("reverse", false),
            ("forward", true),
            ("reverse", true),
        ] {
            let mut order_entries = entries.clone();
            if order == "reverse" {
                order_entries.reverse();
            }
            let cache = if held {
                ContainedPathCache::beneath_a_held_root()
            } else {
                ContainedPathCache::new()
            };
            let order = format!("{order}, held {held}");
            for round in ["cold", "warm"] {
                for (wire, raw) in &order_entries {
                    let expected = uncached(&root, &canonical, wire, *raw);
                    let blocking = verdict(
                        cache.safe_join_contained_named_blocking(&canonical, &root, wire, *raw),
                    );
                    assert_eq!(blocking, expected, "{order}, {round}, blocking: {wire:?}");
                    let asynchronous = verdict(
                        cache
                            .safe_join_contained_named(&canonical, &root, wire, *raw)
                            .await,
                    );
                    assert_eq!(asynchronous, expected, "{order}, {round}, async: {wire:?}");
                }
            }
            // Proven for one canonical root, asked for another: the other's.
            let other = base.join("outside");
            for (wire, raw) in &order_entries {
                let expected = uncached(&root, &other, wire, *raw);
                let cached =
                    verdict(cache.safe_join_contained_named_blocking(&other, &root, wire, *raw));
                assert_eq!(cached, expected, "{order}, another root: {wire:?}");
            }
        }

        // And a root not there yet, cold and warm, in either mode.
        let unmade = base.join("unmade").join("deeper");
        let unmade_canonical = canonical_dest_root(&unmade).unwrap();
        for (round, cache) in [
            ("cold", ContainedPathCache::new()),
            ("warm", ContainedPathCache::new()),
            ("cold, held", ContainedPathCache::beneath_a_held_root()),
            ("warm, held", ContainedPathCache::beneath_a_held_root()),
        ] {
            if round.starts_with("warm") {
                let _ =
                    cache.safe_join_contained_named_blocking(&unmade_canonical, &unmade, "f", None);
            }
            for wire in ["", "f", "d/f", "../escape"] {
                assert_eq!(
                    verdict(cache.safe_join_contained_named_blocking(
                        &unmade_canonical,
                        &unmade,
                        wire,
                        None
                    )),
                    uncached(&unmade, &unmade_canonical, wire, None),
                    "a root not there yet, {round}: {wire:?}"
                );
            }
        }
    }

    /// diff-resolve-uncached, what each mode believes — the destination
    /// root's path given to another directory (an ancestor exchanged for a
    /// link out) after a first proof, then an entry in a parent not proven
    /// yet: where nothing is held, refused, as before the anchors — the
    /// parent's walk re-resolves the root's ancestors; where the root is
    /// held, the root's proof answers (the write beneath the hold lands in
    /// the directory held: `sink.rs`, "the root's path given away").
    #[test]
    fn the_roots_path_given_away_is_refused_where_nothing_is_held() {
        for held in [false, true] {
            let tmp = tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let root = base.join("area").join("dst");
            for dir in ["sub", "newdir"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
                std::fs::create_dir_all(base.join("outside/dst").join(dir)).unwrap();
            }
            let canonical = canonical_dest_root(&root).unwrap();
            let cache = if held {
                ContainedPathCache::beneath_a_held_root()
            } else {
                ContainedPathCache::new()
            };
            cache
                .safe_join_contained_named_blocking(&canonical, &root, "sub/f", None)
                .unwrap();
            std::fs::rename(base.join("area"), base.join("area.old")).unwrap();
            symlink(base.join("outside"), base.join("area")).unwrap();
            let after =
                cache.safe_join_contained_named_blocking(&canonical, &root, "newdir/f", None);
            if held {
                assert_eq!(
                    after.unwrap(),
                    root.join("newdir/f"),
                    "believed, the root held"
                );
            } else {
                let refused = after.expect_err("the parent's walk sees the root's path given away");
                assert_eq!(
                    refused.downcast_ref::<Uncontained>().map(|u| u.kind),
                    Some(UncontainedKind::LeadsOutside),
                    "{refused:#}"
                );
            }
        }
    }

    /// diff-resolve-uncached, what each mode believes — the directory a
    /// symlink inside the root points to exchanged for a link out, the
    /// symlink's own text unchanged, then an entry in a new parent beneath
    /// it: where nothing is held, the new parent's walk refuses it; where
    /// the root is held, the symlink's proof answers (and the write beneath
    /// the hold refuses: `transfer_session`'s "a place changed after the
    /// comparison proved it").
    #[test]
    fn a_symlinks_target_exchanged_is_refused_in_a_new_parent_where_nothing_is_held() {
        for held in [false, true] {
            let tmp = tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let (root, canonical) = dest(&base);
            std::fs::create_dir_all(root.join("v1/newdir")).unwrap();
            std::fs::create_dir_all(base.join("outside/newdir")).unwrap();
            symlink("v1", root.join("latest")).unwrap();
            let cache = if held {
                ContainedPathCache::beneath_a_held_root()
            } else {
                ContainedPathCache::new()
            };
            cache
                .safe_join_contained_named_blocking(&canonical, &root, "latest/a", None)
                .unwrap();
            std::fs::rename(root.join("v1"), root.join("v1.saved")).unwrap();
            symlink(base.join("outside"), root.join("v1")).unwrap();
            let after = cache.safe_join_contained_named_blocking(
                &canonical,
                &root,
                "latest/newdir/f",
                None,
            );
            if held {
                assert!(after.is_ok(), "believed, the root held: {after:?}");
            } else {
                let refused = after.expect_err("the new parent's walk follows the link out");
                assert_eq!(
                    refused.downcast_ref::<Uncontained>().map(|u| u.kind),
                    Some(UncontainedKind::LeadsOutside),
                    "{refused:#}"
                );
            }
        }
    }

    /// batch-member-walk-uncached (mend 1): where nothing is held, a place
    /// not there yet cannot be signed, and each entry below it takes its own
    /// walk — every time, as sf-3d's did: what re-resolves the destination
    /// root's own path for it. The root held, its anchor answers.
    #[test]
    fn a_place_not_there_yet_takes_its_own_walk_where_nothing_is_held() {
        for held in [false, true] {
            let tmp = tempdir().unwrap();
            let (root, canonical) = dest(tmp.path());
            let cache = if held {
                ContainedPathCache::beneath_a_held_root()
            } else {
                ContainedPathCache::new()
            };
            for _ in 0..2 {
                for wire in ["fresh/x/f", "fresh/y/f", "made/x/f"] {
                    cache
                        .safe_join_contained_named_blocking(&canonical, &root, wire, None)
                        .unwrap();
                }
            }
            let expected = if held { 1 } else { 6 };
            assert_eq!(cache.walks(), expected, "held {held}");
        }
    }

    /// batch-member-walk-uncached (mend 1), the comparison's form: the root
    /// proven, then the destination root's path given to another directory —
    /// its ancestor exchanged for a link to an empty one elsewhere — and an
    /// entry whose first directory is not there. Nothing held (Windows, every
    /// write by its path), its own walk re-resolves the root's path and
    /// refuses it; answered by the root's proof, it was believed and written
    /// there. The root held, the root's proof answers (and the write beneath
    /// the hold lands in the directory held: `sink.rs`).
    #[test]
    fn the_roots_path_given_away_is_seen_below_a_part_not_there_where_nothing_is_held() {
        for held in [false, true] {
            let tmp = tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let root = base.join("area").join("dst");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(base.join("elsewhere/dst")).unwrap();
            let canonical = canonical_dest_root(&root).unwrap();
            let cache = if held {
                ContainedPathCache::beneath_a_held_root()
            } else {
                ContainedPathCache::new()
            };
            // The root's proof: a file directly in it.
            cache
                .safe_join_contained_named_blocking(&canonical, &root, "first.txt", None)
                .unwrap();
            std::fs::rename(base.join("area"), base.join("area.old")).unwrap();
            symlink(base.join("elsewhere"), base.join("area")).unwrap();
            let after = cache.safe_join_contained_named_blocking(&canonical, &root, "a/b/f", None);
            if held {
                assert_eq!(
                    after.unwrap(),
                    root.join("a/b/f"),
                    "believed, the root held"
                );
            } else {
                let refused = after.expect_err("its own walk re-resolves the root's path");
                assert_eq!(
                    refused.downcast_ref::<Uncontained>().map(|u| u.kind),
                    Some(UncontainedKind::LeadsOutside),
                    "{refused:#}"
                );
            }
        }
    }

    /// diff-resolve-uncached: a cache told nothing is held keeps no anchored
    /// proof — only its parents', each by its own walk — whatever it is
    /// asked: real directories, a symlink on the way, a place not there yet.
    #[test]
    fn a_cache_told_nothing_is_held_keeps_no_anchored_proof() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("a/deep")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::create_dir_all(root.join("v1/c")).unwrap();
        symlink("v1", root.join("latest")).unwrap();
        let cache = ContainedPathCache::new();
        for wire in [
            "a/f",
            "a/g",
            "a/deep/f",
            "b/f",
            "latest/f",
            "latest/c/f",
            "fresh/x/f",
        ] {
            cache
                .safe_join_contained_named_blocking(&canonical, &root, wire, None)
                .unwrap();
        }
        let mut kept = cache.kept_keys();
        kept.sort();
        let expected: Vec<PathBuf> = ["a", "a/deep", "b", "latest", "latest/c"]
            .iter()
            .map(|part| root.join(part))
            .collect();
        assert_eq!(
            kept, expected,
            "one proof for each parent, none for the root"
        );
        // Each parent its own walk, and the place not there yet its entry's.
        assert_eq!(cache.walks(), 6);
    }

    /// diff-resolve-uncached: an anchor is the deepest symlink on the way —
    /// a symlink inside the root is proven once for everything beneath it,
    /// each its own; and what a cache keeps is bounded.
    #[test]
    fn a_symlink_on_the_way_is_its_own_anchor_and_the_anchors_are_bounded() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("v1/deep")).unwrap();
        symlink("v1", root.join("latest")).unwrap();
        let cache = ContainedPathCache::beneath_a_held_root();
        for wire in [
            "top.txt",
            "latest/a",
            "latest/b",
            "latest/deep/c",
            "latest/new/d",
        ] {
            cache
                .safe_join_contained_named_blocking(&canonical, &root, wire, None)
                .unwrap();
        }
        assert_eq!(cache.walks(), 2, "the root, and the symlink on the way");
        assert_eq!(cache.anchors_kept(), 2);

        for at in 0..MAX_CACHED_ANCHORS + 8 {
            let link = root.join(format!("l{at}"));
            symlink("v1", &link).unwrap();
        }
        // Bounded in either mode: anchors where the root is held, parents
        // where nothing is.
        for cache in [cache, ContainedPathCache::new()] {
            for at in 0..MAX_CACHED_ANCHORS + 8 {
                cache
                    .safe_join_contained_named_blocking(
                        &canonical,
                        &root,
                        &format!("l{at}/f"),
                        None,
                    )
                    .unwrap();
            }
            assert!(
                cache.anchors_kept() <= MAX_CACHED_ANCHORS,
                "held {}: bounded: {}",
                cache.is_beneath_a_held_root(),
                cache.anchors_kept()
            );
        }
    }

    /// The whole point of the guard: a parent proved contained, then
    /// replaced by a symlink out of the root, must not be admitted by the
    /// cached verdict.
    #[tokio::test]
    async fn a_parent_swapped_for_an_escape_symlink_is_refused() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let cache = ContainedPathCache::new();

        cache
            .safe_join_contained(&canonical, &root, "sub/first.txt")
            .await
            .unwrap();
        std::fs::remove_dir_all(root.join("sub")).unwrap();
        symlink(&outside, root.join("sub")).unwrap();

        let error = cache
            .safe_join_contained(&canonical, &root, "sub/second.txt")
            .await
            .expect_err("the swapped parent must be refused");
        assert!(error.to_string().contains("escapes module root"), "{error}");
    }

    /// A symlink that stays inside the root is legitimate and must keep
    /// working; repointing it OUT of the root mid-session must be caught,
    /// because the cached shape records the exact link target.
    #[tokio::test]
    async fn an_intra_root_symlink_parent_works_and_repointing_it_is_refused() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("v1")).unwrap();
        symlink(root.join("v1"), root.join("latest")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let cache = ContainedPathCache::new();

        let target = cache
            .safe_join_contained(&canonical, &root, "latest/file.txt")
            .await
            .unwrap();
        assert_eq!(target, root.join("latest/file.txt"));

        std::fs::remove_file(root.join("latest")).unwrap();
        symlink(&outside, root.join("latest")).unwrap();
        let error = cache
            .safe_join_contained(&canonical, &root, "latest/other.txt")
            .await
            .expect_err("a repointed symlink parent must be refused");
        assert!(error.to_string().contains("escapes module root"), "{error}");
    }

    /// A destination that already exists as a symlink pointing outside is
    /// refused even when its parent is legitimately cached: the leaf never
    /// answers from the parent's verdict.
    #[tokio::test]
    async fn an_escaping_symlink_leaf_under_a_cached_parent_is_refused() {
        let tmp = tempdir().unwrap();
        let (root, canonical) = dest(tmp.path());
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), b"sensitive").unwrap();
        let cache = ContainedPathCache::new();

        cache
            .safe_join_contained(&canonical, &root, "sub/first.txt")
            .await
            .unwrap();
        symlink(outside.join("victim.txt"), root.join("sub/victim.txt")).unwrap();

        let error = cache
            .safe_join_contained(&canonical, &root, "sub/victim.txt")
            .await
            .expect_err("an escaping symlink leaf must be refused");
        assert!(error.to_string().contains("escapes module root"), "{error}");
    }
}

#[cfg(unix)]
#[cfg(test)]
mod containment_tests {
    //! F2 / `contained_join` regression tests. These exercise the
    //! canonicalize-and-check layer that sits on top of `safe_join`,
    //! using real symlinks. Unix-only — the tests use
    //! `std::os::unix::fs::symlink`, and the Windows daemon path
    //! semantics warrant their own test pass.

    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    /// Helper: build a canonicalized module root inside a tempdir.
    fn module_root(tmp: &std::path::Path) -> PathBuf {
        let root = tmp.join("module");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::canonicalize(&root).unwrap()
    }

    #[test]
    fn contained_join_accepts_simple_relative() {
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/file.txt"), b"x").unwrap();

        let target = contained_join(&root, "sub/file.txt").unwrap();
        assert_eq!(target, root.join("sub/file.txt"));
    }

    #[test]
    fn contained_join_accepts_nonexistent_target_inside_root() {
        // Writes need to work for paths that don't exist yet — the
        // helper walks up to the deepest existing ancestor (which is
        // `root` itself for a fresh module).
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let target = contained_join(&root, "newfile.txt").unwrap();
        assert_eq!(target, root.join("newfile.txt"));
    }

    #[test]
    fn contained_join_rejects_symlink_escaping_root() {
        // The classic F2 attack: a symlink inside the module points
        // outside, and a wire request for `link/passwd` would have
        // had the lexical safe_join layer happily return the join.
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), b"secret").unwrap();
        symlink(&outside, root.join("escape")).unwrap();

        let err = contained_join(&root, "escape/victim.txt").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("escapes module root"),
            "expected escape rejection, got: {msg}"
        );
    }

    #[test]
    fn contained_join_rejects_top_level_symlink_to_outside() {
        // Direct symlink at the module root pointing outside.
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();

        let err = contained_join(&root, "escape").unwrap_err();
        assert!(err.to_string().contains("escapes module root"));
    }

    #[test]
    fn contained_join_accepts_intra_root_symlink() {
        // Symlinks INSIDE the module root that don't escape should
        // still work — operators legitimately use intra-module
        // symlinks (e.g., `latest -> v1.2.3`).
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        std::fs::create_dir_all(root.join("v1")).unwrap();
        std::fs::write(root.join("v1/file.txt"), b"hi").unwrap();
        symlink(root.join("v1"), root.join("latest")).unwrap();

        let target = contained_join(&root, "latest/file.txt").unwrap();
        // Returns the lexical target so the caller writes/reads
        // through the symlink as expected.
        assert_eq!(target, root.join("latest/file.txt"));
    }

    #[test]
    fn contained_join_rejects_nonexistent_symlink_parent_escape() {
        // Write path: target file doesn't exist yet, but its parent
        // is a symlink pointing outside the root. The deepest
        // existing ancestor walk lands on the symlink, which
        // canonicalizes outside the root.
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();

        // Attempt to "create" escape/newfile.txt — the parent
        // (escape) canonicalizes outside.
        let err = contained_join(&root, "escape/newfile.txt").unwrap_err();
        assert!(err.to_string().contains("escapes module root"));
    }

    #[test]
    fn contained_join_rejects_lexical_traversal() {
        // The lexical layer (validate_wire_path) catches `..`
        // before we even reach the canonicalize step.
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        assert!(contained_join(&root, "../escape").is_err());
    }

    #[test]
    fn contained_join_accepts_empty_wire_path() {
        // The empty wire path is the legitimate single-file source
        // case; safe_join returns root unchanged, and root is by
        // definition contained.
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let target = contained_join(&root, "").unwrap();
        assert_eq!(target, root);
    }

    #[test]
    fn verify_contained_passes_for_inside_path() {
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        std::fs::write(root.join("ok.txt"), b"x").unwrap();
        verify_contained(&root, &root.join("ok.txt")).unwrap();
    }

    #[test]
    fn verify_contained_rejects_escape() {
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        let err = verify_contained(&root, &root.join("escape/anything")).unwrap_err();
        assert!(err.to_string().contains("escapes module root"));
    }

    /// cr-alr1-1 (Linux): a target reached through a short alias to a place
    /// more than `PATH_MAX` bytes beneath the root — eleven names of 200
    /// bytes beneath it, then, through a link outside to that folder, eleven
    /// more — lies within it, to a file there, to one not yet made, and to
    /// one under directories not yet made; through such an alias to a place
    /// as deep outside it, it does not. The kernel opens the file through the
    /// alias. Built from `/` by `canonicalize`, the place could not be said
    /// (`ENAMETOOLONG`), was taken for an escape, and the whole run ended.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_target_deeper_than_a_path_can_say_is_judged_as_the_kernel_reaches_it() {
        let tmp = tempdir().unwrap();
        let root = module_root(tmp.path());
        let half: PathBuf = (0..11).map(|_| "d".repeat(200)).collect();
        let deep_under = |base: &Path, name: &str| {
            std::fs::create_dir_all(base.join(&half)).unwrap();
            let short = tmp.path().join(name);
            symlink(base.join(&half), &short).unwrap();
            let deep = short.join(&half);
            std::fs::create_dir_all(&deep).unwrap();
            std::fs::write(deep.join("leaf"), b"x").unwrap();
            deep
        };
        let deep = deep_under(&root, "short");
        let away = deep_under(&tmp.path().join("outside"), "shortout");
        symlink(deep.join("leaf"), root.join("entry")).unwrap();
        symlink(deep.join("new"), root.join("made")).unwrap();
        symlink(deep.join("a").join("b"), root.join("tree")).unwrap();
        symlink(away.join("leaf"), root.join("escape")).unwrap();
        drop(
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.join("entry"))
                .expect("the kernel's own open"),
        );
        assert_eq!(
            std::fs::canonicalize(root.join("entry"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENAMETOOLONG),
            "deeper than a path can say"
        );
        verify_contained(&root, &root.join("entry")).unwrap();
        verify_contained(&root, &root.join("made")).unwrap();
        verify_contained(&root, &root.join("tree").join("leaf")).unwrap();
        let err = verify_contained(&root, &root.join("escape")).unwrap_err();
        assert!(err.to_string().contains("escapes module root"), "{err:#}");
    }

    /// R46-F3: `canonical_dest_root` walks deepest-existing
    /// ancestor when the dest_root itself doesn't exist yet, so
    /// receive operations that will create their dest dir get a
    /// stable canonical root from the start.
    #[test]
    fn canonical_dest_root_handles_nonexistent_dest() {
        let tmp = tempdir().unwrap();
        let nonexistent_dest = tmp.path().join("does_not_exist_yet/nested");
        let canonical = canonical_dest_root(&nonexistent_dest).unwrap();
        let tmp_canonical = std::fs::canonicalize(tmp.path()).unwrap();
        assert!(
            canonical.starts_with(&tmp_canonical),
            "canonical dest root {:?} should be under tmp {:?}",
            canonical,
            tmp_canonical
        );
    }

    /// R46-F3: `safe_join_contained` is the all-in-one helper for
    /// receive sites — accepts the lexical traversal cases
    /// `safe_join` rejects, AND rejects pre-existing escape
    /// symlinks under the canonical root the same way
    /// `verify_contained` does.
    #[cfg(unix)]
    #[test]
    fn safe_join_contained_rejects_symlink_escape() {
        let tmp = tempdir().unwrap();
        let dest_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dest_root).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), b"sensitive").unwrap();

        // Pre-existing escape symlink inside dest_root.
        symlink(&outside, dest_root.join("link")).unwrap();

        let canonical = canonical_dest_root(&dest_root).unwrap();
        let err = safe_join_contained(&canonical, &dest_root, "link/victim.txt").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("escapes module root") || msg.contains("escape"),
            "expected canonical-escape rejection, got: {msg}"
        );
    }

    #[test]
    fn safe_join_contained_passes_for_clean_path() {
        let tmp = tempdir().unwrap();
        let dest_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dest_root).unwrap();
        let canonical = canonical_dest_root(&dest_root).unwrap();
        let target = safe_join_contained(&canonical, &dest_root, "subdir/file.txt").unwrap();
        assert_eq!(target, dest_root.join("subdir/file.txt"));
    }

    /// Lexical traversal still rejected (defense in depth — the
    /// lexical check fires before the canonical one).
    #[test]
    fn safe_join_contained_still_rejects_parent_traversal() {
        let tmp = tempdir().unwrap();
        let dest_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dest_root).unwrap();
        let canonical = canonical_dest_root(&dest_root).unwrap();
        let err = safe_join_contained(&canonical, &dest_root, "../escape").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("traversal") || msg.contains("..") || msg.contains("escape"),
            "expected traversal rejection, got: {msg}"
        );
    }
}

#[cfg(unix)]
#[cfg(test)]
mod uncontained_tests {
    //! dest-link-out-ends-run: a refusal for what the destination holds is
    //! an [`Uncontained`] with its kind — told by its type, never by its
    //! words — and a refusal of the path asked for is not.
    use super::*;
    use std::os::unix::fs::symlink;

    fn refusal(root: &Path, target: &Path) -> Uncontained {
        verify_contained(root, target)
            .expect_err("refused")
            .downcast::<Uncontained>()
            .unwrap_or_else(|other| panic!("not an Uncontained: {other:#}"))
    }

    #[test]
    fn a_link_out_is_refused_as_leading_outside_naming_the_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(outside.join("dir")).unwrap();
        std::fs::write(outside.join("target.txt"), b"outside").unwrap();
        symlink(outside.join("target.txt"), root.join("f.txt")).unwrap();
        symlink(outside.join("dir"), root.join("linked")).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();

        // The link itself, a file below a link to a directory, a file not
        // there yet below it: each refused as leading outside, at the link.
        for (target, entry, at) in [
            (root.join("f.txt"), "f.txt", root.join("f.txt")),
            (
                root.join("linked/i.txt"),
                "linked/i.txt",
                root.join("linked"),
            ),
            (
                root.join("linked/new/deeper.txt"),
                "linked/new/deeper.txt",
                root.join("linked"),
            ),
        ] {
            let refused = refusal(&canonical, &target);
            assert_eq!(refused.kind, UncontainedKind::LeadsOutside, "{target:?}");
            assert_eq!(refused.at, at, "{target:?}");
            assert!(refused.io_error().is_none());
            // The check's own words, as they were.
            assert!(
                refused.to_string().contains("escapes module root"),
                "{refused}"
            );
            let words = refused.for_the_operator(&root, entry);
            let link = at.file_name().unwrap().to_str().unwrap();
            assert!(
                words.starts_with(&format!(
                    "`{link}` at the destination is a link that leads outside the destination"
                )),
                "{words}"
            );
            assert!(!words.contains("outside/"), "never a path outside: {words}");
            assert_eq!(
                words.contains(&format!("`{entry}` is not written there")),
                link != entry,
                "{words}"
            );
        }

        // A link that leads inside is no refusal.
        std::fs::create_dir_all(root.join("real")).unwrap();
        symlink(root.join("real"), root.join("inside")).unwrap();
        verify_contained(&canonical, &root.join("inside/x.txt")).expect("contained");
    }

    #[test]
    fn a_name_that_cannot_be_looked_up_is_refused_as_such() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dst");
        let chain = tmp.path().join("chain");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&chain).unwrap();
        std::fs::write(chain.join("end"), b"end").unwrap();
        symlink(chain.join("end"), chain.join("l43")).unwrap();
        for link in (1..43).rev() {
            symlink(
                chain.join(format!("l{}", link + 1)),
                chain.join(format!("l{link}")),
            )
            .unwrap();
        }
        symlink(chain.join("l1"), root.join("entry")).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();

        let refused = refusal(&canonical, &root.join("entry"));
        assert_eq!(refused.kind, UncontainedKind::CannotBeLookedUp);
        assert_eq!(refused.at, root.join("entry"));
        assert_eq!(
            refused.io_error().and_then(std::io::Error::raw_os_error),
            Some(libc::ELOOP)
        );
        let words = refused.for_the_operator(&root, "entry");
        assert!(
            words.starts_with("`entry` at the destination cannot be looked up ("),
            "{words}"
        );
    }

    #[test]
    fn a_path_asked_for_that_escapes_is_no_uncontained() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for wire in ["../outside", "/etc/passwd", "a/../../b"] {
            let error = safe_join_contained(&root, &root, wire).expect_err(wire);
            assert!(
                error.downcast_ref::<Uncontained>().is_none(),
                "{wire}: the peer's path, not the destination's state: {error:#}"
            );
        }
        // A `..` past the existing prefix stays a plain refusal too.
        let error = verify_contained(&root, &root.join("nonexistent/../../outside")).unwrap_err();
        assert!(error.downcast_ref::<Uncontained>().is_none(), "{error:#}");
    }
}
