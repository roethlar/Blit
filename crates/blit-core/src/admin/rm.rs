//! `rm` — remove paths on a remote daemon, as the Unix command does
//! (`docs/plan/UTILITY_VERBS_LOCAL_PARITY.md` slice 2).
//!
//! One request per daemon and module carries every operand; the daemon —
//! the side that knows what each path is — answers with each entry it
//! could not remove, as it meets it, and says when it is done. The
//! question before deleting, the messages and the exit status are the
//! front end's. The CLI's `move` verb uses
//! [`delete_remote_path`] for its source-side removal step, and
//! [`delete_local_path`] — the same rule, on this machine — when its
//! source is here.

use crate::admin::du::EntryPath;
use crate::generated::{rm_reply, RmRequest};
use crate::remote::endpoint::{RemoteEndpoint, RemotePath};
use eyre::{bail, Result};
use std::path::{Path, PathBuf};

pub use crate::deletion::RmOptions;

/// One entry the daemon could not remove.
#[derive(Debug, Clone)]
pub struct RmFailure {
    /// Which operand it belongs to: its place in the list sent.
    pub operand: usize,
    /// The entry below that operand; the operand itself when
    /// [`EntryPath::is_start`].
    pub path: EntryPath,
    /// Why, in the operating system's own words.
    pub reason: String,
}

/// Why a removal has no complete answer.
#[derive(Debug)]
pub enum RmError {
    /// The daemon could not be asked, or refused the request, before
    /// anything was read or removed (a read-only module, another build):
    /// none of the operands went.
    Refused(eyre::Report),
    /// The answer ended before the daemon said it was done — or never
    /// began, the request sent and nothing heard (cr-uv2-3). What it had
    /// reported until then stands; what else was removed is not known.
    Interrupted(eyre::Report),
}

impl std::fmt::Display for RmError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => write!(formatter, "{error:#}"),
            Self::Interrupted(error) => {
                write!(formatter, "the removal did not finish: {error:#}")
            }
        }
    }
}

impl std::error::Error for RmError {}

/// Ask `remote` to remove `paths` (each below `module`, exactly as typed),
/// as `rm` treats its operands under `options`. `on_failure` is told of
/// each entry the daemon could not remove as the daemon reports it
/// (cr-uv1-5): every one, in the order met. `Ok` is the count of entries
/// removed, and is returned only when the daemon said it had finished.
/// The daemon answers only an asker of its own contract
/// ([`super::same_build`]).
pub async fn remove<F>(
    remote: &RemoteEndpoint,
    module: String,
    paths: Vec<EntryPath>,
    options: RmOptions,
    // cr-uv3-1: the tickets of the sessions that copied what is to be
    // removed — a move's removal. None for `rm`.
    sent_tickets: Vec<Vec<u8>>,
    mut on_failure: F,
) -> std::result::Result<u64, RmError>
where
    F: FnMut(RmFailure),
{
    let uri = remote.control_plane_uri();
    let mut client = crate::client::connect_with_timeout(uri.clone())
        .await
        .map_err(RmError::Refused)?;
    let mut answer = client
        .rm(RmRequest {
            contract_version: crate::transfer_session::CONTRACT_VERSION,
            module,
            // Beside the text, the bytes of each path that is not text
            // (cr-uv1-4) — or none at all when every one is.
            raw_paths: if paths.iter().any(|path| path.raw.is_some()) {
                paths
                    .iter()
                    .map(|path| path.raw.clone().unwrap_or_default())
                    .collect()
            } else {
                Vec::new()
            },
            paths: paths.into_iter().map(|path| path.text).collect(),
            recursive: options.recursive,
            force: options.force,
            sent_tickets,
        })
        .await
        .map_err(|status| {
            if refused_before_acting(status.code()) {
                RmError::Refused(super::same_build::refusal("rm", status))
            } else {
                RmError::Interrupted(eyre::eyre!(
                    "the request was sent and no answer came ({})",
                    status.message()
                ))
            }
        })?
        .into_inner();
    loop {
        let reply = answer
            .message()
            .await
            .map_err(|status| RmError::Interrupted(eyre::eyre!("{}", status.message())))?;
        match reply.and_then(|reply| reply.reply) {
            Some(rm_reply::Reply::Failures(batch)) => {
                for failure in batch.failures {
                    on_failure(RmFailure {
                        operand: failure.operand as usize,
                        path: EntryPath {
                            text: failure.relative_path,
                            raw: failure.raw_relative_path,
                        },
                        reason: failure.reason,
                    });
                }
            }
            Some(rm_reply::Reply::Done(done)) => return Ok(done.entries_removed),
            None => {
                return Err(RmError::Interrupted(eyre::eyre!(
                    "the daemon's answer ended before it said it was done"
                )))
            }
        }
    }
}

/// Whether a request that ended with `code` in place of an answer was
/// REFUSED: turned down by the daemon before it removed anything
/// (cr-uv2-3). These are what it answers a request it will not serve — a
/// path it does not allow, a module it does not have or may not write,
/// another build's contract, a request it does not know. Anything else —
/// the connection gone, a timeout, an error with no name — says the
/// request went out and not what became of it, and was reported as
/// "none of these was removed" all the same.
fn refused_before_acting(code: tonic::Code) -> bool {
    use tonic::Code;
    matches!(
        code,
        Code::InvalidArgument
            | Code::NotFound
            | Code::PermissionDenied
            | Code::FailedPrecondition
            | Code::Unimplemented
            | Code::Unauthenticated
    )
}

/// Remove one path and everything under it, for `blit move`'s source-side
/// removal step: asked for explicitly as a recursive removal (AC-11 — the
/// old request removed a tree without being told to), and a source that
/// is already gone is no failure. `Ok` with the count removed ONLY when
/// the daemon reports no entry left behind; otherwise the error names the
/// first one, and the source is not reported removed.
///
/// What is removed is the path the session that copied it was opened
/// with (cr-uv2-1), from the one function that says what that is. The two
/// were read off the endpoint separately, and differed: the transfer
/// tidied `single.txt/` to `single.txt` and copied the file, this asked
/// for `single.txt/`, a directory that is not there and under `-f` no
/// failure, and the move ended well with nothing removed.
///
/// And what is removed is what the move's sessions SENT (cr-uv3-1):
/// `sent_tickets` are theirs, one a session. It was whatever stood at the
/// source by then — a link, which no transfer carries, and a file that
/// arrived after the source had been read, went with the files that were
/// copied. The daemon now removes a file only if one of those sessions
/// sent it as it still is, and a directory when that leaves it empty;
/// every other entry stays, is named here ([`LeftBehind`]), and the
/// source is not reported removed. With no ticket nothing is asked for at
/// all.
pub async fn delete_remote_path(
    remote: &RemoteEndpoint,
    sent_tickets: Vec<Vec<u8>>,
) -> Result<u64> {
    if sent_tickets.is_empty() || sent_tickets.iter().any(Vec::is_empty) {
        bail!(no_account("the daemon"));
    }
    let (module, source) = crate::remote::transfer::session_client::source_module_path(remote)?;
    let rel_path = source.as_str();
    let mut left = LeftBehind::default();
    let removed = remove(
        remote,
        module,
        vec![EntryPath::typed(rel_path.as_bytes())],
        RmOptions {
            recursive: true,
            force: true,
        },
        sent_tickets,
        |failure| {
            let entry = if failure.path.is_start() {
                rel_path.to_string()
            } else {
                let below = String::from_utf8_lossy(failure.path.bytes());
                format!("{}/{below}", rel_path.trim_end_matches('/'))
            };
            // move-leftover-no-report: a daemon says why in words alone
            // (`RmFailure.reason`); no kind crosses the wire.
            left.add(entry, None, failure.reason);
        },
    )
    .await;
    if !left.is_empty() {
        return Err(left.refusal(removed.map_err(|error| error.to_string())));
    }
    Ok(removed?)
}

/// local-move-loses-uncarried: [`delete_remote_path`] for a move whose
/// source is on THIS machine — to this machine, or to a daemon. The
/// source end of each of the move's sessions was this process, and kept
/// the account of what it sent; `sent_tickets` are theirs, one a session,
/// and what is removed is what those accounts hold: a file only if one of
/// them holds it as it still stands, and a directory when that leaves it
/// empty — by the rule, and in the words, a daemon's removal uses
/// ([`crate::moved::why_it_stays`]). Nothing is removed through a link:
/// a link at the source or below it is never followed and stays, as
/// does every other entry no account holds. Each is named, and `Err`
/// says the source was not removed whole.
///
/// It was `remove_dir_all` of the source: every symbolic link in it (the
/// text a link holds is its data), every FIFO, socket and device, and
/// every directory that held only those or nothing went with the files
/// that were copied, and the move ended well.
///
/// cr-r46-6: a source that is the current directory (`.`) is emptied of
/// what may go, and stays itself.
///
/// The removal is the system's work, done here and now: call it off the
/// runtime's own threads.
pub fn delete_local_path(source: &Path, sent_tickets: &[Vec<u8>]) -> Result<u64> {
    if sent_tickets.is_empty() || sent_tickets.iter().any(Vec::is_empty) {
        bail!(no_account("the transfer"));
    }
    let Some(accounts) = crate::moved::held(sent_tickets) else {
        bail!(
            "the source was not removed: the transfer gave no account of what it sent that may \
             be acted on (the transfer did not end well, or it is more than a day old); nothing \
             was removed"
        );
    };
    // cr-uv4-1: an account is of the path its session read, and answers
    // for that path alone.
    let here: Vec<&crate::moved::Closed> = accounts
        .iter()
        .map(std::sync::Arc::as_ref)
        .filter(|account| account.is_of(source))
        .collect();
    if here.is_empty() {
        bail!(
            "cannot remove '{}': {}",
            source.display(),
            crate::moved::NOT_THE_PATH_THAT_WAS_SENT
        );
    }
    let keep = |relative_path: &Path, met: &crate::deletion::Met| {
        crate::moved::why_it_stays(&here, relative_path, met)
    };
    let mut left = LeftBehind::default();
    let mut failed = |failure: crate::deletion::RemovalFailure| {
        let entry = if failure.relative_path.as_os_str().is_empty() {
            source.display().to_string()
        } else {
            source.join(&failure.relative_path).display().to_string()
        };
        // move-leftover-no-report: and why, as a kind — the removal's own
        // reason (`Stays`), or the system's error.
        let why = match crate::moved::Stays::of(&failure.error) {
            Some(stays) => LeftWhy::Stays(stays),
            None => LeftWhy::Os(failure.error.kind()),
        };
        left.add(
            entry,
            Some(why),
            crate::disk_usage::os_reason(&failure.error),
        );
        Ok(())
    };
    let removed = if crate::moved::is_the_current_directory(source) {
        // cr-r46-6: `.` — what is in it goes, and it stays. It was copied,
        // and then refused: `.` names no entry a removal can take.
        crate::deletion::empty_what_may_go(source, None, None, &keep, &mut failed)
    } else {
        crate::deletion::remove_what_may_go(
            source,
            // cr-r46-6: typed as a directory by the system's own
            // separators — on Windows `\` and `\.` too.
            crate::path_posix::typed_as_directory(source),
            None,
            RmOptions {
                recursive: true,
                force: true,
            },
            None,
            Some(&keep),
            &mut failed,
        )
    };
    if !left.is_empty() {
        return Err(left.refusal(removed.map_err(|error| error.to_string())));
    }
    Ok(removed?)
}

/// Why a move's removal asked for nothing: no account of what was sent,
/// from `who` kept it — the daemon, or this machine's transfer.
fn no_account(who: &str) -> String {
    format!(
        "the source was not removed: {who} gave no account of what it sent, so there is nothing \
         to say what may be removed"
    )
}

/// The most entries a move's removal names of those it left; the rest
/// are counted. The bound the per-file failure report names.
const NAMED_LEFT: usize = crate::remote::transfer::MAX_REPORTED_FILE_FAILURES;

/// What a move's removal left where it was, as it is told — one rule for
/// every route: each entry, by the path the source was named by and its
/// place below it, with why it stayed, in `rm`'s words (`cannot remove
/// 'ENTRY': REASON`), one to a line; past [`NAMED_LEFT`] the rest are
/// counted. It named the first and counted the rest.
#[derive(Debug, Default)]
struct LeftBehind {
    named: Vec<LeftEntry>,
    more: u64,
}

impl LeftBehind {
    fn add(&mut self, path: String, why: Option<LeftWhy>, reason: String) {
        if self.named.len() < NAMED_LEFT {
            self.named.push(LeftEntry { path, why, reason });
        } else {
            self.more += 1;
        }
    }

    fn is_empty(&self) -> bool {
        self.named.is_empty()
    }

    /// The source was not removed whole: every entry named, the count of
    /// those past the bound, and what was removed — or why that is not
    /// known. move-leftover-no-report: as a [`LeftAtSource`], so that a
    /// front end reads what was left by its fields; the words are its
    /// `Display`, as they were.
    fn refusal(self, removed: std::result::Result<u64, String>) -> eyre::Report {
        eyre::Report::new(LeftAtSource {
            left: self.named,
            more: self.more,
            removed,
        })
    }
}

/// move-leftover-no-report: one entry a move's removal left where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftEntry {
    /// The entry, by the path the source was named by and its place below
    /// it.
    pub path: String,
    /// Why it stays, as a kind, where the removal was made on this machine.
    /// `None` for a daemon's removal, which says why in words alone
    /// (`RmFailure.reason`).
    pub why: Option<LeftWhy>,
    /// Why, in words: for people, never read for a decision.
    pub reason: String,
}

/// Why a move's removal left an entry, as a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftWhy {
    /// The removal's own reason for keeping it.
    Stays(crate::moved::Stays),
    /// The system refused to remove it.
    Os(std::io::ErrorKind),
}

/// move-leftover-no-report: what a move's removal left where it was — the
/// error [`delete_local_path`] and [`delete_remote_path`] end with when
/// the source was not removed whole: each entry named (up to the bound
/// the per-file failure report names), the count of those past it, and
/// how many entries were removed — or why that is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftAtSource {
    pub left: Vec<LeftEntry>,
    /// Entries left past the named ones.
    pub more: u64,
    pub removed: std::result::Result<u64, String>,
}

impl std::fmt::Display for LeftAtSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut lines: Vec<String> = self
            .left
            .iter()
            .map(|entry| format!("cannot remove '{}': {}", entry.path, entry.reason))
            .collect();
        let more = match self.more {
            0 => String::new(),
            n => format!(" (and {n} more)"),
        };
        let removed = match &self.removed {
            Ok(removed) => format!("{removed} entries were removed"),
            Err(error) => error.clone(),
        };
        let last = lines.pop().unwrap_or_default();
        lines.push(format!("{last}{more}; {removed}"));
        formatter.write_str(&lines.join("\n"))
    }
}

impl std::error::Error for LeftAtSource {}

/// Pull the (module, rel_path) pair out of a `RemoteEndpoint`,
/// rejecting bare-host (`Discovery`) variants with an rm-specific
/// error message. Pub so the CLI's interactive `rm` handler can
/// share the same validation.
pub fn extract_module_and_path(remote: &RemoteEndpoint) -> Result<(String, PathBuf)> {
    match &remote.path {
        RemotePath::Module { module, rel_path } => Ok((module.clone(), rel_path.clone())),
        RemotePath::Root { rel_path } => Ok((String::new(), rel_path.clone())),
        RemotePath::Discovery => {
            bail!("remote removal requires module syntax (e.g., server:/module/path)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cr-uv3-1: with no account of what was sent there is nothing to say
    /// what may be removed, and nothing is asked for — a daemon is not
    /// even reached. A removal without one took whatever stood there.
    #[tokio::test]
    async fn a_moves_removal_asks_for_nothing_without_a_ticket() {
        let remote = RemoteEndpoint {
            // Nothing listens here: reaching for it would be another error.
            host: "127.0.0.1".into(),
            port: 1,
            path: RemotePath::Module {
                module: "m".into(),
                rel_path: PathBuf::from("incoming"),
            },
        };
        for tickets in [
            Vec::new(),
            vec![Vec::new()],
            vec![vec![1u8; 16], Vec::new()],
        ] {
            let error = delete_remote_path(&remote, tickets)
                .await
                .expect_err("nothing to go by");
            assert!(
                error
                    .to_string()
                    .contains("the daemon gave no account of what it sent"),
                "{error:#}"
            );
        }
    }

    /// local-move-loses-uncarried: a move's removal on this machine takes
    /// what its account holds — a file sent and landed, a directory the
    /// walk read once nothing is left in it — and nothing else, on a tree
    /// prepared as a walk would have seen it and then changed:
    ///
    /// - (a) a file the receiving end said did not land stays, and so does
    ///   every directory above it;
    /// - (b) a link — carried by nothing — stays, retargeted since or not,
    ///   holding what it holds now;
    /// - (c) an empty directory put at the source after the walk stays, and
    ///   so does one put in place of a directory the walk read;
    /// - a file that came after the walk, or was written to since, stays;
    /// - (e, cr-r46-1) a directory the walk read that nothing landed in —
    ///   empty, beside a deep file that landed — stays, told as one nothing
    ///   was carried into; every directory on the way down to that file
    ///   goes.
    ///
    /// Each is named in a daemon's words, and the removal does not end
    /// well. Without an account, or with one of another path, nothing at
    /// all is removed.
    #[test]
    fn a_local_moves_removal_takes_what_was_sent_and_nothing_else() {
        use crate::moved::{confirm, keep, Account, Version};
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs_tree(&src);
        #[cfg(unix)]
        std::os::unix::fs::symlink("sent.txt", src.join("link")).unwrap();
        let seen = |name: &str| Version::of(&std::fs::symlink_metadata(src.join(name)).unwrap());
        // As the walk records them: every file it listed, every directory
        // it read, the source itself among them.
        // TREE_FIDELITY D11 (slice 3): every directory the session carried,
        // as it carries them — all but `far/down/side`, which this run did
        // not select.
        let mut account = Account::of(&src);
        for name in FILES {
            account.record(name.as_bytes(), &seen(name));
        }
        account.record_directory(b"", &seen("."), true);
        for name in DIRECTORIES {
            account.record_directory(name.as_bytes(), &seen(name), name != "far/down/side");
        }
        let ticket = keep(account);
        // Without the word that the session ended well, nothing.
        let early = delete_local_path(&src, std::slice::from_ref(&ticket))
            .expect_err("an account that answers nothing yet");
        assert!(
            early.to_string().contains("nothing was removed"),
            "{early:#}"
        );
        assert!(src.join("sent.txt").exists());
        // (a) Two deliveries failed: one at the top, one two directories down.
        confirm(
            &ticket,
            &[b"failed.txt".to_vec(), b"deep/er/failed.txt".to_vec()],
        );
        // After the walk: a file came, one was written to, (b) the link was
        // pointed elsewhere, (c) an empty directory came and another was
        // put in place of one the walk read (made before that one goes, so
        // that it is another directory whatever number a new one gets).
        std::fs::write(src.join("late.txt"), b"after the walk").unwrap();
        std::fs::write(src.join("grown.txt"), b"written to since it was seen").unwrap();
        #[cfg(unix)]
        {
            std::fs::remove_file(src.join("link")).unwrap();
            std::os::unix::fs::symlink("sub/inner.txt", src.join("link")).unwrap();
        }
        std::fs::create_dir(src.join("arrived")).unwrap();
        std::fs::create_dir(tmp.path().join("replacement")).unwrap();
        std::fs::remove_dir(src.join("other/empty")).unwrap();
        std::fs::rename(tmp.path().join("replacement"), src.join("other/empty")).unwrap();

        // No ticket, an empty one, or an account of another path.
        for tickets in [Vec::new(), vec![Vec::new()]] {
            let error = delete_local_path(&src, &tickets).expect_err("nothing to go by");
            assert!(
                error
                    .to_string()
                    .contains("gave no account of what it sent"),
                "{error:#}"
            );
        }
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let error = delete_local_path(&elsewhere, std::slice::from_ref(&ticket))
            .expect_err("of another path");
        assert!(
            error
                .to_string()
                .contains(crate::moved::NOT_THE_PATH_THAT_WAS_SENT),
            "{error:#}"
        );
        assert!(src.join("sent.txt").exists(), "nothing went");

        let error = delete_local_path(&src, &[ticket]).expect_err("not all of it went");
        let message = error.to_string();
        let named =
            |name: &str, why: &str| format!("cannot remove '{}': {why}", src.join(name).display());
        for name in ["failed.txt", "deep/er/failed.txt", "late.txt", "grown.txt"] {
            let name = &native(name);
            assert!(
                message.contains(&named(name, crate::moved::NOT_SENT_STAYS)),
                "{name}: {message}"
            );
            assert!(src.join(name).is_file(), "{name} stays");
        }
        // (a) What is above a file that stayed stays, untold.
        assert!(src.join("deep/er").is_dir() && src.join("deep").is_dir());
        assert!(!message.contains(&format!("'{}'", src.join("deep").display())));
        // (c)
        for name in ["arrived", "other/empty"] {
            let name = &native(name);
            assert!(
                message.contains(&named(name, crate::moved::NOT_READ_DIRECTORY_STAYS)),
                "{name}: {message}"
            );
            assert!(src.join(name).is_dir(), "{name} stays");
        }
        // (b)
        #[cfg(unix)]
        {
            assert!(
                message.contains(&named("link", crate::moved::A_LINK_STAYS)),
                "{message}"
            );
            assert_eq!(
                std::fs::read_link(src.join("link")).unwrap(),
                Path::new("sub/inner.txt"),
                "it holds what it holds now"
            );
        }
        // (e) TREE_FIDELITY D11: the move did not carry this one — it stays,
        // and says so; above it, what holds it stays untold. One it carried,
        // empty, goes — and so does the one that held it once it is empty.
        let name = &native("far/down/side");
        assert!(
            message.contains(&named(name, crate::moved::NOT_CARRIED_DIRECTORY_STAYS)),
            "{name}: {message}"
        );
        assert!(src.join(name).is_dir(), "{name} stays");
        assert!(src.join("far/down").is_dir());
        // sent.txt, sub/inner.txt, deep/er/sent.txt and far/down/to/it.txt;
        // far/down/to, sub/empty and sub.
        assert!(message.ends_with("; 7 entries were removed"), "{message}");
        for gone in [
            "sent.txt",
            "sub/inner.txt",
            "deep/er/sent.txt",
            "far/down/to",
            "sub/empty",
            "sub",
        ] {
            assert!(!src.join(gone).exists(), "{gone}");
        }
    }

    /// local-move-loses-uncarried (d): the same, through the sessions
    /// themselves — a first one whose delivery of one file fails, then a
    /// retry that lands it, each opened as a move's — with the source
    /// changed only once both have ended: after every walk. The removal
    /// presents both tickets, as a move does, and takes what the two of
    /// them sent and the directories their walks read, emptied, on the way
    /// to what landed — `deep/er` by the retry's file alone (cr-r46-1); a
    /// link retargeted, an empty directory and a file put there since, all
    /// stay; the empty directory the first session carried goes
    /// (TREE_FIDELITY D11). Between
    /// the two, presenting only the first ticket, the file that did not
    /// land stays with every directory above it.
    #[tokio::test]
    async fn a_local_moves_removal_after_a_retry_takes_only_what_its_sessions_sent() {
        use crate::transfer_session::local::run_local_session;
        use crate::transfer_session::{LocalCompareMode, LocalMirrorOptions};
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(src.join("sub/empty")).unwrap();
        std::fs::create_dir_all(src.join("deep/er")).unwrap();
        for name in ["a.txt", "sub/b.txt", "deep/er/blocked.txt"] {
            std::fs::write(src.join(name), name.as_bytes()).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
        // A directory where one file is to land: its delivery fails.
        std::fs::create_dir_all(dst.join("deep/er/blocked.txt/in-the-way")).unwrap();
        let moving = |filter: crate::fs_enum::FileFilter| LocalMirrorOptions {
            source_removed_after: true,
            compare_mode: LocalCompareMode::IgnoreTimes,
            perf_history: false,
            filter,
            ..LocalMirrorOptions::default()
        };

        let first = run_local_session(&src, &dst, moving(Default::default()))
            .await
            .expect("the first session");
        assert_eq!(first.files_failed, 1, "{:?}", first.failures);
        assert!(
            !first.source_ticket.is_empty(),
            "a move's session keeps an account"
        );

        // The retry: the way cleared, the one file asked for again.
        std::fs::remove_dir_all(dst.join("deep/er/blocked.txt")).unwrap();
        let mut retry_filter = crate::fs_enum::FileFilter::default();
        retry_filter.files_from =
            Some([PathBuf::from("deep/er/blocked.txt")].into_iter().collect());
        retry_filter.files_from_exact = true;
        let retry = run_local_session(&src, &dst, moving(retry_filter))
            .await
            .expect("the retry");
        assert_eq!(retry.files_failed, 0, "{:?}", retry.failures);
        assert_eq!(retry.copied_files, 1);
        assert_eq!(
            std::fs::read(dst.join("deep/er/blocked.txt")).unwrap(),
            b"deep/er/blocked.txt"
        );

        // After every walk: (b) the link pointed elsewhere, (c) an empty
        // directory put there, and a file.
        #[cfg(unix)]
        {
            std::fs::remove_file(src.join("link")).unwrap();
            std::os::unix::fs::symlink("sub/b.txt", src.join("link")).unwrap();
        }
        std::fs::create_dir(src.join("sub/arrived")).unwrap();
        std::fs::write(src.join("late.txt"), b"after every walk").unwrap();

        // (a) The first account alone: the file it did not land stays, and
        // every directory above it.
        let error = delete_local_path(&src, std::slice::from_ref(&first.source_ticket))
            .expect_err("not all of it went");
        let message = error.to_string();
        let named =
            |name: &str, why: &str| format!("cannot remove '{}': {why}", src.join(name).display());
        assert!(
            message.contains(&named(
                &native("deep/er/blocked.txt"),
                crate::moved::NOT_SENT_STAYS
            )),
            "{message}"
        );
        assert!(src.join("deep/er/blocked.txt").is_file() && src.join("deep/er").is_dir());
        assert!(!src.join("a.txt").exists(), "what landed went: {message}");

        // (d) Both accounts: what the retry landed goes too, with the
        // directories its going leaves empty; nothing uncarried goes.
        let error = delete_local_path(&src, &[first.source_ticket, retry.source_ticket])
            .expect_err("what was not carried stays");
        let message = error.to_string();
        assert!(!src.join("deep").exists(), "{message}");
        assert!(
            message.contains(&named(
                &native("sub/arrived"),
                crate::moved::NOT_READ_DIRECTORY_STAYS
            )),
            "{message}"
        );
        assert!(src.join("sub/arrived").is_dir(), "{message}");
        assert!(
            message.contains(&named("late.txt", crate::moved::NOT_SENT_STAYS)),
            "{message}"
        );
        assert!(src.join("late.txt").is_file(), "{message}");
        #[cfg(unix)]
        {
            assert!(
                message.contains(&named("link", crate::moved::A_LINK_STAYS)),
                "{message}"
            );
            assert_eq!(
                std::fs::read_link(src.join("link")).unwrap(),
                Path::new("sub/b.txt"),
                "{message}"
            );
        }
        assert!(!src.join("sub/b.txt").exists());
        // cr-r46-1 left `sub/empty`, into which nothing landed. TREE_FIDELITY
        // D11 (slice 3): the first session carried it, and it goes; `sub`
        // stays, for the directory that arrived in it.
        assert!(!src.join("sub/empty").exists(), "{message}");
        assert!(
            !message.contains(&format!("'{}'", src.join(native("sub/empty")).display())),
            "{message}"
        );
        assert!(src.join("sub").is_dir(), "{message}");
    }

    /// cr-r46-7: a source that is no longer what the move read is a
    /// failure of the removal — said, in a kind of its own, and the move
    /// does not end well; only a source that is gone is nothing to remove.
    /// The reviewer's case: a scanned `src/` replaced by an ordinary file
    /// before the removal. The file was rightly left, and the removal
    /// answered `Ok(0)` — which the command records as the source removed,
    /// and the move as one that ended well. Here too without the `/`, and
    /// (Unix) with a link put in its place to the very directory read,
    /// moved aside: nothing is removed through it.
    #[test]
    fn a_source_put_in_place_of_the_one_read_is_a_failure_of_the_removal() {
        use crate::moved::{confirm, keep, Account, Version, REPLACED_SOURCE_STAYS};
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        // As a walk records it: the source, its directory, and the file
        // in it, which landed.
        let read = || {
            std::fs::create_dir_all(src.join("sub")).unwrap();
            std::fs::write(src.join("sub/f.txt"), b"sent").unwrap();
            let seen = |at: &Path| Version::of(&std::fs::symlink_metadata(at).unwrap());
            let mut account = Account::of(&src);
            account.record_directory(b"", &seen(&src), true);
            account.record_directory(b"sub", &seen(&src.join("sub")), true);
            account.record(b"sub/f.txt", &seen(&src.join("sub/f.txt")));
            let ticket = keep(account);
            confirm(&ticket, &[]);
            ticket
        };
        let typed = |as_directory: bool| {
            if as_directory {
                PathBuf::from(format!("{}{}", src.display(), std::path::MAIN_SEPARATOR))
            } else {
                src.clone()
            }
        };
        for as_directory in [true, false] {
            let ticket = read();
            std::fs::remove_dir_all(&src).unwrap();
            std::fs::write(&src, b"another file").unwrap();
            let error = delete_local_path(&typed(as_directory), &[ticket])
                .expect_err("not the source that was read");
            assert!(
                error.to_string().contains(REPLACED_SOURCE_STAYS),
                "typed as a directory: {as_directory}: {error:#}"
            );
            assert_eq!(std::fs::read(&src).unwrap(), b"another file");
            std::fs::remove_file(&src).unwrap();
        }
        #[cfg(unix)]
        for as_directory in [true, false] {
            let ticket = read();
            let aside = tmp.path().join("aside");
            std::fs::rename(&src, &aside).unwrap();
            std::os::unix::fs::symlink("aside", &src).unwrap();
            let error = delete_local_path(&typed(as_directory), &[ticket])
                .expect_err("not the source that was read");
            assert!(
                error.to_string().contains(REPLACED_SOURCE_STAYS),
                "typed as a directory: {as_directory}: {error:#}"
            );
            assert!(
                aside.join("sub/f.txt").is_file(),
                "nothing is removed through it: {error:#}"
            );
            assert!(std::fs::symlink_metadata(&src).unwrap().is_symlink());
            std::fs::remove_file(&src).unwrap();
            std::fs::remove_dir_all(&aside).unwrap();
        }
        // Gone: nothing to remove.
        let ticket = read();
        std::fs::remove_dir_all(&src).unwrap();
        assert_eq!(delete_local_path(&typed(true), &[ticket]).unwrap(), 0);
    }

    /// cr-r50-2: a move's removal shows the source it opened to be the one
    /// it read BEFORE it looks below it — for a named source and for one
    /// that is emptied and left (a module's root, `.`) alike. The source
    /// is looked at by its own name, a link standing there never followed.
    ///
    /// - A named `src`, read, then put aside and another directory made in
    ///   its place holding the very `sub` that was read: nothing goes, and
    ///   the source is the removal's failure. `sub/f.txt` was taken — it was
    ///   the file sent — before the source itself was asked about.
    /// - A directory emptied and left, read, then put in a link's place —
    ///   dangling, or to the very directory read, moved aside: the removal's
    ///   failure, and nothing is removed through the link. The dangling one
    ///   was "not there", `Ok(0)`, the move ended well; the other was
    ///   emptied through the link.
    /// - Gone, with nothing at its name: nothing to remove.
    ///
    /// Unix: elsewhere a directory is told by its path alone (cr-r46-4),
    /// and another directory at it is not seen.
    #[cfg(unix)]
    #[test]
    fn a_moves_removal_shows_its_source_is_the_one_read_before_it_looks_below() {
        use crate::moved::{confirm, held, keep, Account, Stays, Version};
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let seen = |at: &Path| Version::of(&std::fs::symlink_metadata(at).unwrap());
        // As a walk records it: the source, `sub` and the file in it, which
        // landed.
        let read = |src: &Path| {
            std::fs::create_dir_all(src.join("sub")).unwrap();
            std::fs::write(src.join("sub/f.txt"), b"sent").unwrap();
            let mut account = Account::of(src);
            account.record_directory(b"", &seen(src), true);
            account.record_directory(b"sub", &seen(&src.join("sub")), true);
            account.record(b"sub/f.txt", &seen(&src.join("sub/f.txt")));
            let ticket = keep(account);
            confirm(&ticket, &[]);
            ticket
        };

        // A named source.
        let src = top.join("src");
        let aside = top.join("aside");
        for typed in [src.clone(), PathBuf::from(format!("{}/", src.display()))] {
            let ticket = read(&src);
            std::fs::rename(&src, &aside).unwrap();
            std::fs::create_dir(&src).unwrap();
            std::fs::rename(aside.join("sub"), src.join("sub")).unwrap();
            let error = delete_local_path(&typed, &[ticket]).expect_err("not the source read");
            assert!(
                error
                    .to_string()
                    .contains(crate::moved::REPLACED_SOURCE_STAYS),
                "{}: {error:#}",
                typed.display()
            );
            assert!(
                error.to_string().ends_with("; 0 entries were removed"),
                "{}: {error:#}",
                typed.display()
            );
            assert_eq!(
                std::fs::read(src.join("sub/f.txt")).unwrap(),
                b"sent",
                "nothing below it was taken: {}",
                typed.display()
            );
            std::fs::remove_dir_all(&src).unwrap();
            std::fs::remove_dir_all(&aside).unwrap();
        }

        // Emptied and left (`deletion::empty_what_may_go`), the root it is
        // removed in being itself: a daemon's module root.
        let root = top.join("module");
        let empty = |ticket: Vec<u8>| {
            let accounts = held(&[ticket]).expect("kept");
            let here: Vec<&crate::moved::Closed> = accounts.iter().map(AsRef::as_ref).collect();
            let keep = |relative_path: &Path, met: &crate::deletion::Met| {
                crate::moved::why_it_stays(&here, relative_path, met)
            };
            let mut failures = Vec::new();
            let removed = crate::deletion::empty_what_may_go(
                &root,
                Some(&root),
                None,
                &keep,
                &mut |failure| {
                    failures.push((
                        failure.relative_path,
                        crate::moved::Stays::of(&failure.error),
                    ));
                    Ok(())
                },
            )
            .expect("an answer");
            (removed, failures)
        };
        let replaced = vec![(PathBuf::new(), Some(Stays::Replaced))];
        // A link to nothing in its place.
        let ticket = read(&root);
        std::fs::rename(&root, &aside).unwrap();
        std::os::unix::fs::symlink("nowhere", &root).unwrap();
        assert_eq!(empty(ticket), (0, replaced.clone()), "a dangling link");
        std::fs::remove_file(&root).unwrap();
        // A link to the very directory read, moved aside.
        std::fs::rename(&aside, &root).unwrap();
        let ticket = read(&root);
        std::fs::rename(&root, &aside).unwrap();
        std::os::unix::fs::symlink("aside", &root).unwrap();
        assert_eq!(empty(ticket), (0, replaced), "a link to what was read");
        assert_eq!(
            std::fs::read(aside.join("sub/f.txt")).unwrap(),
            b"sent",
            "nothing is removed through it"
        );
        std::fs::remove_file(&root).unwrap();
        // Gone, nothing at its name: nothing to remove.
        std::fs::rename(&aside, &root).unwrap();
        let ticket = read(&root);
        std::fs::rename(&root, &aside).unwrap();
        assert_eq!(empty(ticket), (0, Vec::new()), "gone");
        // As it was read: what is in it goes, and it stays.
        std::fs::rename(&aside, &root).unwrap();
        let ticket = read(&root);
        assert_eq!(empty(ticket), (2, Vec::new()), "as read");
        assert!(root.is_dir() && !root.join("sub").exists());
    }

    /// A relative path written with `/`, as this system writes it.
    fn native(name: &str) -> String {
        name.split('/')
            .collect::<PathBuf>()
            .to_string_lossy()
            .into_owned()
    }

    const FILES: [&str; 7] = [
        "sent.txt",
        "failed.txt",
        "grown.txt",
        "sub/inner.txt",
        "deep/er/failed.txt",
        "deep/er/sent.txt",
        "far/down/to/it.txt",
    ];
    const DIRECTORIES: [&str; 10] = [
        "sub",
        "sub/empty",
        "deep",
        "deep/er",
        "other",
        "other/empty",
        "far",
        "far/down",
        "far/down/to",
        "far/down/side",
    ];

    /// [`FILES`] and [`DIRECTORIES`] below `src`.
    fn fs_tree(src: &Path) {
        for name in DIRECTORIES {
            std::fs::create_dir_all(src.join(name)).unwrap();
        }
        for name in FILES {
            std::fs::write(src.join(name), name.as_bytes()).unwrap();
        }
    }

    /// cr-uv2-3: a refusal is an answer. A request that got none — the
    /// connection gone, a timeout — may have been acted on.
    #[test]
    fn only_an_answer_is_a_refusal() {
        use tonic::Code;
        for code in [
            Code::InvalidArgument,
            Code::NotFound,
            Code::PermissionDenied,
            Code::FailedPrecondition,
            Code::Unimplemented,
            Code::Unauthenticated,
        ] {
            assert!(refused_before_acting(code), "{code:?}");
        }
        for code in [
            Code::Unavailable,
            Code::Unknown,
            Code::Internal,
            Code::Cancelled,
            Code::DeadlineExceeded,
            Code::Aborted,
            Code::DataLoss,
            Code::ResourceExhausted,
            Code::Ok,
        ] {
            assert!(!refused_before_acting(code), "{code:?}");
        }
    }
}
