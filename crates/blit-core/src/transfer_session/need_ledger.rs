//! The DESTINATION's one ledger of granted needs (contract v7,
//! `docs/plan/SOURCE_SIDE_CONTAINMENT.md` D-A, ssc-1).
//!
//! Before v7 the destination tracked a granted need across three shared
//! sets — the outstanding completion set, the retained manifest headers,
//! and the resume-grant map — all removed at claim time, so a record's
//! terminator had nothing left to look up. This ledger keeps every
//! granted path for the whole session and moves it through explicit
//! states:
//!
//! ```text
//! grant ─▶ Granted ─┬─ skip ─────────────────────────▶ Failed
//!                   ├─ FileBegin / FILE tag ─▶ Active(lane) ─┬─ end ok ─▶ Completed
//!                   │                                        └─ end failed ▶ Failed
//!                   ├─ shard member ──────────────▶ Completed | Failed (per member)
//!                   └─ first block ──▶ Active(lane, Resume) ─┬─ complete ok ▶ Completed
//!                   │                                        └─ complete failed ▶ Failed
//!                   └─ zero-block complete ok|failed ──────▶ Completed | Failed
//! ```
//!
//! Every transition outside the table is a `PROTOCOL_VIOLATION`: a skip
//! for a path that is not `Granted`, a terminator on a lane with no
//! `Active` record for that path, a block for a record activated on
//! another socket. A lane is the in-stream control stream or one inbound
//! TCP connection (`epoch`, `socket_id`), and a lane processes records
//! sequentially, so "the active record on this lane" is unambiguous.
//!
//! `SourceDone` is valid only when nothing is `Granted` or `Active` any
//! more — the same completion rule the old `outstanding.is_empty()` gave,
//! now with the resume grants inside the same count.
//!
//! D-2026-11-27-1: the ledger is also the session's account of whether
//! the data plane is OWED bytes no record has begun to carry, published
//! to every receiving socket's stall guard ([`NeedLedger::owed_bytes`]).
//! A need is owed once it is asked for in full — an ordinary need once
//! the `NeedBatch` that asks for it has gone out, a resume need once its
//! hash list has gone out too (cr-r46-2: a grant is only a reservation
//! until then, made before the request leaves so a record answering it
//! always finds it here; the source cannot answer what it has not been
//! sent) — and the source's `ManifestComplete` has arrived (until then the source may
//! still be scanning and the contract lets it hold every payload: mirror
//! and complete-scan sessions must); it stops being owed by the session
//! when a record announces it, and is then the announcing socket's own
//! record in flight. From `SourceDone`, every socket owes its END.

use std::collections::HashMap;

use eyre::Result;
use tokio::sync::watch;

use crate::entry_name::{EntryName, Named};
use crate::generated::FileHeader;

use super::SessionFault;

/// Which ordered lane a record rides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    /// The in-stream control stream.
    Control,
    /// One inbound TCP data-plane connection.
    DataPlane { epoch: u32, socket_id: u32 },
}

impl std::fmt::Display for Lane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Lane::Control => write!(f, "control lane"),
            Lane::DataPlane { epoch, socket_id } => {
                write!(f, "data-plane socket {socket_id} (epoch {epoch})")
            }
        }
    }
}

/// What kind of record activated a need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordKind {
    File,
    Resume,
    /// cr-ssc1-3: a member reserved by a tar shard record on its lane,
    /// from reservation until the shard's outcome settles it.
    Shard,
}

#[derive(Clone, Debug)]
pub(super) enum NeedState {
    /// The need is granted; nothing has been announced for it. `asked`
    /// (D-2026-11-27-1): the destination has finished asking for it — once
    /// the `NeedBatch` carrying an ordinary need has gone out (cr-r46-2:
    /// until then the grant is a reservation), once its hash list has gone
    /// out for a resume need (the source holds that need until then).
    Granted {
        header: FileHeader,
        resume: bool,
        asked: bool,
    },
    /// A record for it is open on `lane`.
    Active {
        header: FileHeader,
        lane: Lane,
        kind: RecordKind,
    },
    Completed,
    Failed,
}

/// The ledger itself. Shared between the control loop and the data-plane
/// receive workers behind one mutex (`SharedNeedLedger`).
#[derive(Debug)]
pub(super) struct NeedLedger {
    /// manifest-key-display-text: each need by its entry's exact name —
    /// two names that show as one text are two needs.
    entries: HashMap<EntryName, NeedState>,
    /// `Granted` + `Active` — what `SourceDone` must find at zero.
    open: usize,
    /// The subset of `open` that is a resume grant (`Granted{resume}` or
    /// `Active{Resume}`), for the stronger SourceDone check.
    open_resume: usize,
    /// D-2026-11-27-1: `Granted { asked: true }` needs — asked for in
    /// full and announced by no record yet.
    unannounced: usize,
    /// The source's `ManifestComplete` has arrived.
    manifest_complete: bool,
    /// The source's `SourceDone` has arrived: every socket owes its END.
    source_done: bool,
    /// grpc-carrier-no-stall-limit: needs with a record open on the
    /// in-stream control lane (`Active { lane: Control }`).
    active_on_control: usize,
    /// Whether the data plane is owed bytes no record has begun to carry,
    /// as last published to the receiving sockets' stall guards.
    owed: watch::Sender<bool>,
    published: bool,
}

impl Default for NeedLedger {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            open: 0,
            open_resume: 0,
            unannounced: 0,
            manifest_complete: false,
            source_done: false,
            active_on_control: 0,
            owed: watch::channel(false).0,
            published: false,
        }
    }
}

pub(super) type SharedNeedLedger = std::sync::Arc<std::sync::Mutex<NeedLedger>>;

fn violation(name: &[u8], message: String) -> eyre::Report {
    eyre::Report::new(SessionFault::protocol_violation(message).with_path(shown(name)))
}

/// How an exact name is shown in a message: the text nearest its bytes.
fn shown(name: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(name)
}

/// A need the session is owed and no record has announced.
fn unannounced(state: Option<&NeedState>) -> bool {
    matches!(state, Some(NeedState::Granted { asked: true, .. }))
}

/// A need whose record is open on the in-stream control lane.
fn active_on_control(state: Option<&NeedState>) -> bool {
    matches!(
        state,
        Some(NeedState::Active {
            lane: Lane::Control,
            ..
        })
    )
}

impl NeedLedger {
    /// D-2026-11-27-1: the session's account of whether its data plane is
    /// owed bytes that no record has begun to carry — true from the
    /// source's `ManifestComplete` while a need asked for in full is
    /// announced by no record, and from `SourceDone` on (each socket owes
    /// its END). A record in flight is its own socket's account
    /// (`RecordInFlight`), not this one.
    pub(super) fn owed_bytes(&self) -> watch::Receiver<bool> {
        self.owed.subscribe()
    }

    /// The account [`Self::owed_bytes`] publishes, computed now.
    pub(super) fn owed(&self) -> bool {
        self.source_done || (self.manifest_complete && self.unannounced > 0)
    }

    /// grpc-carrier-no-stall-limit (D-2026-11-27-1): whether the in-stream
    /// carrier's control lane is owed bytes now — a record open on it, or
    /// (from the source's `ManifestComplete` until its `SourceDone`) a need
    /// asked for in full that no record has begun to carry. After
    /// `SourceDone` the lane owes nothing: the destination is the end
    /// working then (its delete pass, its summary), and a read it races
    /// against that work waits without a limit.
    pub(super) fn control_lane_owed(&self) -> bool {
        self.active_on_control > 0
            || (self.manifest_complete && !self.source_done && self.unannounced > 0)
    }

    /// The source's `ManifestComplete` has arrived: from now on it owes
    /// every need asked for in full.
    pub(super) fn manifest_complete(&mut self) {
        self.manifest_complete = true;
        self.publish();
    }

    /// The source's `SourceDone` has arrived: it has closed every data
    /// socket, so each one owes its END.
    pub(super) fn source_done(&mut self) {
        self.source_done = true;
        self.publish();
    }

    /// cr-r46-2: the `NeedBatch` asking for these needs has gone out, so
    /// the destination has finished asking for each ordinary one among
    /// them; from here (and the source's `ManifestComplete`) it is owed.
    /// A no-op for a path that is not an ordinary grant still waiting for
    /// its request: a resume grant is asked for by its hash list
    /// ([`Self::hashes_sent`]), and a need the source has already answered
    /// — its record announced, or a skip, while the send was finishing —
    /// is no longer the session's to be owed.
    pub(super) fn needs_sent<'a, N: Named + ?Sized + 'a>(
        &mut self,
        names: impl IntoIterator<Item = &'a N>,
    ) {
        for name in names {
            let name = name.exact_name();
            if let Some(NeedState::Granted {
                header,
                resume: false,
                asked: false,
            }) = self.entries.get(name)
            {
                let state = NeedState::Granted {
                    header: header.clone(),
                    resume: false,
                    asked: true,
                };
                self.replace(name, state);
            }
        }
    }

    /// A resume grant's hash list has gone out, so the destination has
    /// finished asking for it. A no-op for anything that is not a resume
    /// grant still waiting for its list.
    pub(super) fn hashes_sent(&mut self, name: &(impl Named + ?Sized)) {
        let path = name.exact_name();
        if let Some(NeedState::Granted {
            header,
            resume: true,
            asked: false,
        }) = self.entries.get(path)
        {
            let state = NeedState::Granted {
                header: header.clone(),
                resume: true,
                asked: true,
            };
            self.replace(path, state);
        }
    }

    /// Every state change goes through here, so the account of what is
    /// owed and unannounced follows the entries exactly.
    fn replace(&mut self, path: &[u8], state: NeedState) {
        let was = unannounced(self.entries.get(path));
        let is = unannounced(Some(&state));
        let was_on_control = active_on_control(self.entries.get(path));
        let is_on_control = active_on_control(Some(&state));
        match self.entries.get_mut(path) {
            Some(slot) => *slot = state,
            None => {
                let name = match &state {
                    NeedState::Granted { header, .. } | NeedState::Active { header, .. } => {
                        EntryName::of_header(header)
                    }
                    NeedState::Completed | NeedState::Failed => {
                        EntryName::from_exact(path.to_vec())
                    }
                };
                self.entries.insert(name, state);
            }
        }
        match (was, is) {
            (false, true) => self.unannounced += 1,
            (true, false) => self.unannounced = self.unannounced.saturating_sub(1),
            _ => {}
        }
        match (was_on_control, is_on_control) {
            (false, true) => self.active_on_control += 1,
            (true, false) => self.active_on_control = self.active_on_control.saturating_sub(1),
            _ => {}
        }
        self.publish();
    }

    fn publish(&mut self) {
        let owed = self.owed();
        if owed != self.published {
            self.published = owed;
            self.owed.send_replace(owed);
        }
    }

    /// Record a fresh grant. Returns `false` when the path was already
    /// granted in this session (the dedup the old insert-only `granted`
    /// set provided): a duplicate manifest path is granted at most once.
    ///
    /// cr-r46-2: a grant is a reservation, made before the request that
    /// asks for it leaves (so a record answering it always finds it here);
    /// it is not owed until that request has gone out ([`Self::needs_sent`],
    /// [`Self::hashes_sent`]).
    pub(super) fn grant(&mut self, header: FileHeader, resume: bool) -> bool {
        if self.entries.contains_key(header.exact_name()) {
            return false;
        }
        let name = EntryName::of_header(&header);
        self.entries.insert(
            name,
            NeedState::Granted {
                header,
                resume,
                asked: false,
            },
        );
        self.open += 1;
        if resume {
            self.open_resume += 1;
        }
        true
    }

    /// The retained manifest header of a `Granted` need and whether it
    /// was granted with `resume`. `None` for anything else.
    pub(super) fn granted(&self, name: &(impl Named + ?Sized)) -> Option<(&FileHeader, bool)> {
        let key = name.exact_name();
        match self.entries.get(key) {
            Some(NeedState::Granted { header, resume, .. }) => Some((header, *resume)),
            _ => None,
        }
    }

    /// `Granted` → `Failed`: the source will not deliver this need.
    pub(super) fn skip(&mut self, name: &(impl Named + ?Sized)) -> Result<()> {
        let key = name.exact_name();
        let path = shown(key);
        match self.entries.get(key) {
            Some(NeedState::Granted { resume, .. }) => {
                let resume = *resume;
                self.replace(key, NeedState::Failed);
                self.close(resume);
                Ok(())
            }
            other => Err(violation(
                key,
                format!(
                    "skip for '{path}' which is {} (a skip is valid only for a granted, \
                     unannounced need)",
                    describe(other)
                ),
            )),
        }
    }

    /// `Granted` (non-resume) → `Active(lane, File)`: a whole-file record
    /// was announced for it. Returns the retained manifest header for the
    /// caller's payload validation.
    pub(super) fn activate_file(
        &mut self,
        name: &(impl Named + ?Sized),
        lane: Lane,
    ) -> Result<FileHeader> {
        let key = name.exact_name();
        let path = shown(key);
        match self.entries.get(key) {
            Some(NeedState::Granted {
                header,
                resume: false,
                ..
            }) => {
                let header = header.clone();
                self.replace(
                    key,
                    NeedState::Active {
                        header: header.clone(),
                        lane,
                        kind: RecordKind::File,
                    },
                );
                Ok(header)
            }
            Some(NeedState::Granted { resume: true, .. }) => Err(violation(
                key,
                format!(
                    "file record for resume-flagged '{path}' — the contract requires its \
                     block record"
                ),
            )),
            other => Err(violation(
                key,
                format!(
                    "payload for '{path}' which is not on the need list ({})",
                    describe(other)
                ),
            )),
        }
    }

    /// The `Active(lane, kind)` header for `path`, or a violation naming
    /// what the ledger holds instead (wrong lane, wrong kind, not active).
    pub(super) fn active(
        &self,
        name: &(impl Named + ?Sized),
        lane: Lane,
        kind: RecordKind,
    ) -> Result<FileHeader> {
        let key = name.exact_name();
        let path = shown(key);
        match self.entries.get(key) {
            Some(NeedState::Active {
                header,
                lane: held,
                kind: held_kind,
            }) if *held == lane && *held_kind == kind => Ok(header.clone()),
            Some(NeedState::Active { lane: held, .. }) if *held != lane => Err(violation(
                key,
                format!("record for '{path}' on the {lane} while its record is open on the {held}"),
            )),
            other => Err(violation(
                key,
                format!(
                    "{} for '{path}' with no open record on the {lane} ({})",
                    match kind {
                        RecordKind::File => "file record terminator",
                        RecordKind::Resume => "block record",
                        RecordKind::Shard => "tar shard settlement",
                    },
                    describe(other)
                ),
            )),
        }
    }

    /// `Active(lane, File)` → `Completed` or `Failed`, from the sink's own
    /// outcome for the record: a writer that committed cleanly completes
    /// the need; one that reported the file failed (a contained
    /// destination failure, or an aborted record) fails it.
    pub(super) fn settle_file(
        &mut self,
        name: &(impl Named + ?Sized),
        lane: Lane,
        failed: bool,
    ) -> Result<()> {
        let key = name.exact_name();
        self.active(key, lane, RecordKind::File)?;
        self.replace(
            key,
            if failed {
                NeedState::Failed
            } else {
                NeedState::Completed
            },
        );
        self.close(false);
        Ok(())
    }

    /// cr-ssc1-3: reserve a tar shard's members atomically. Every listed
    /// path must be a distinct `Granted` (non-resume) need; validation of
    /// the members against their retained headers is the caller's,
    /// through [`Self::granted`], under the same lock and BEFORE this
    /// call. Nothing mutates unless every member passes; then every
    /// member moves `Granted` → `Active(lane, Shard)` in one step, so a
    /// second delivery of any member — on another socket, in another
    /// shard, or as a FILE/SKIP record — is a violation at the ledger,
    /// never a concurrent write to the same destination. An invalid later
    /// member still faults before any is reserved (ordered-failure
    /// behaviour kept).
    pub(super) fn reserve_shard_members(
        &mut self,
        headers: &[FileHeader],
        lane: Lane,
    ) -> Result<()> {
        let mut seen = std::collections::HashSet::with_capacity(headers.len());
        for header in headers {
            let key = header.exact_name();
            let path = shown(key);
            if !seen.insert(key) {
                return Err(violation(
                    key,
                    format!("tar shard lists '{path}' twice (a member is delivered once)"),
                ));
            }
            match self.entries.get(key) {
                Some(NeedState::Granted { resume: false, .. }) => {}
                Some(NeedState::Granted { resume: true, .. }) => {
                    return Err(violation(
                        key,
                        format!(
                            "tar shard entry for resume-flagged '{path}' — the contract \
                             requires its block record"
                        ),
                    ))
                }
                other => {
                    return Err(violation(
                        key,
                        format!(
                            "tar shard entry '{path}' which is not on the need list ({})",
                            describe(other)
                        ),
                    ))
                }
            }
        }
        for header in headers {
            let key = header.exact_name();
            let Some(NeedState::Granted {
                header: retained, ..
            }) = self.entries.get(key)
            else {
                unreachable!("every member was verified Granted above")
            };
            let retained = retained.clone();
            self.replace(
                key,
                NeedState::Active {
                    header: retained,
                    lane,
                    kind: RecordKind::Shard,
                },
            );
        }
        Ok(())
    }

    /// Settle a reserved shard's members from the sink's outcome: each
    /// must be `Active(lane, Shard)` on THIS lane (anything else is a
    /// violation — the reservation is the only way in) and goes to
    /// `Completed` or `Failed` per `failed(path)`.
    pub(super) fn settle_shard_members(
        &mut self,
        headers: &[FileHeader],
        lane: Lane,
        failed: impl Fn(&FileHeader) -> bool,
    ) -> Result<()> {
        for header in headers {
            self.active(header, lane, RecordKind::Shard)?;
        }
        for header in headers {
            let state = if failed(header) {
                NeedState::Failed
            } else {
                NeedState::Completed
            };
            self.replace(header.exact_name(), state);
            self.close(false);
        }
        Ok(())
    }

    /// A block record for a resume grant: `Granted{resume}` →
    /// `Active(lane, Resume)` on the first block, or the existing
    /// `Active(lane, Resume)` on the same lane for later blocks. Returns
    /// the retained header.
    pub(super) fn activate_resume(
        &mut self,
        name: &(impl Named + ?Sized),
        lane: Lane,
    ) -> Result<FileHeader> {
        let key = name.exact_name();
        let path = shown(key);
        match self.entries.get(key) {
            Some(NeedState::Granted {
                header,
                resume: true,
                ..
            }) => {
                let header = header.clone();
                self.replace(
                    key,
                    NeedState::Active {
                        header: header.clone(),
                        lane,
                        kind: RecordKind::Resume,
                    },
                );
                Ok(header)
            }
            Some(NeedState::Active { .. }) => self.active(key, lane, RecordKind::Resume),
            Some(NeedState::Granted { resume: false, .. }) => Err(violation(
                key,
                format!("block record for '{path}' which was not granted a resume-flagged need"),
            )),
            other => Err(violation(
                key,
                format!(
                    "block record for '{path}' which is not on the need list ({})",
                    describe(other)
                ),
            )),
        }
    }

    /// The header a `BlockTransferComplete` on `lane` closes: the resume
    /// grant straight from `Granted` (the zero-block record — every block
    /// matched) or the `Active(lane, Resume)` record on this lane.
    pub(super) fn resume_completing(
        &self,
        name: &(impl Named + ?Sized),
        lane: Lane,
    ) -> Result<FileHeader> {
        let key = name.exact_name();
        let path = shown(key);
        match self.entries.get(key) {
            Some(NeedState::Granted {
                header,
                resume: true,
                ..
            }) => Ok(header.clone()),
            Some(NeedState::Active { .. }) => self.active(key, lane, RecordKind::Resume),
            Some(NeedState::Granted { resume: false, .. }) => Err(violation(
                key,
                format!("block complete for '{path}' which was not granted a resume-flagged need"),
            )),
            other => Err(violation(
                key,
                format!(
                    "block complete for '{path}' which is not on the need list ({})",
                    describe(other)
                ),
            )),
        }
    }

    /// Close a resume grant (`Granted{resume}` or `Active(lane, Resume)`
    /// on this lane) as `Completed` or `Failed`.
    pub(super) fn settle_resume(
        &mut self,
        name: &(impl Named + ?Sized),
        lane: Lane,
        failed: bool,
    ) -> Result<()> {
        let key = name.exact_name();
        self.resume_completing(key, lane)?;
        self.replace(
            key,
            if failed {
                NeedState::Failed
            } else {
                NeedState::Completed
            },
        );
        self.close(true);
        Ok(())
    }

    /// Needs still `Granted` or `Active` — `SourceDone` requires zero.
    pub(super) fn open_count(&self) -> usize {
        self.open
    }

    /// The resume grants among [`Self::open_count`].
    pub(super) fn open_resume_count(&self) -> usize {
        self.open_resume
    }

    fn close(&mut self, resume: bool) {
        self.open = self.open.saturating_sub(1);
        if resume {
            self.open_resume = self.open_resume.saturating_sub(1);
        }
    }
}

fn describe(state: Option<&NeedState>) -> &'static str {
    match state {
        None => "never granted",
        Some(NeedState::Granted { resume: false, .. }) => "granted",
        Some(NeedState::Granted { resume: true, .. }) => "granted for resume",
        Some(NeedState::Active {
            kind: RecordKind::File,
            ..
        }) => "already announced as a file record",
        Some(NeedState::Active {
            kind: RecordKind::Resume,
            ..
        }) => "already open as a block record",
        Some(NeedState::Active {
            kind: RecordKind::Shard,
            ..
        }) => "already reserved by a tar shard record",
        Some(NeedState::Completed) => "already delivered",
        Some(NeedState::Failed) => "already failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(path: &str) -> FileHeader {
        FileHeader {
            relative_path: path.to_string(),
            size: 4,
            ..Default::default()
        }
    }

    const CONTROL: Lane = Lane::Control;
    const SOCK0: Lane = Lane::DataPlane {
        epoch: 0,
        socket_id: 0,
    };
    const SOCK1: Lane = Lane::DataPlane {
        epoch: 0,
        socket_id: 1,
    };

    /// cr-ssc1-3: a shard reserves its members atomically on its lane;
    /// a second delivery of any member — another socket's shard, or a
    /// duplicate inside one shard — is a violation, and the settlement
    /// must come from the reserving lane.
    #[test]
    fn shard_reservation_is_atomic_per_member_and_per_lane() {
        let mut ledger = NeedLedger::default();
        for p in ["a", "b", "c"] {
            assert!(ledger.grant(header(p), false));
        }
        // Duplicate inside one shard: rejected before anything moves.
        let dup = [header("a"), header("a")];
        let err = ledger.reserve_shard_members(&dup, SOCK0).unwrap_err();
        assert!(format!("{err:#}").contains("twice"), "{err:#}");
        assert!(
            matches!(
                ledger.entries.get("a".as_bytes()),
                Some(NeedState::Granted { .. })
            ),
            "a failed reservation reserves nothing"
        );
        // An invalid later member faults before any earlier one is reserved.
        let mixed = [header("a"), header("zzz")];
        assert!(ledger.reserve_shard_members(&mixed, SOCK0).is_err());
        assert!(matches!(
            ledger.entries.get("a".as_bytes()),
            Some(NeedState::Granted { .. })
        ));
        // A valid shard reserves every member on its lane.
        ledger
            .reserve_shard_members(&[header("a"), header("b")], SOCK0)
            .unwrap();
        assert!(matches!(
            ledger.entries.get("a".as_bytes()),
            Some(NeedState::Active {
                lane: SOCK0,
                kind: RecordKind::Shard,
                ..
            })
        ));
        // Another socket cannot deliver a reserved member again.
        let err = ledger
            .reserve_shard_members(&[header("a")], SOCK1)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("already reserved by a tar shard record"),
            "{err:#}"
        );
        // Nor can a FILE record or a skip claim it.
        assert!(ledger.activate_file("a", SOCK1).is_err());
        assert!(ledger.skip("b").is_err());
        // Settlement must come from the reserving lane.
        let err = ledger
            .settle_shard_members(&[header("a"), header("b")], SOCK1, |_| false)
            .unwrap_err();
        assert!(format!("{err:#}").contains("on the"), "{err:#}");
        assert!(
            matches!(
                ledger.entries.get("a".as_bytes()),
                Some(NeedState::Active { .. })
            ),
            "a rejected settlement settles nothing"
        );
        ledger
            .settle_shard_members(&[header("a"), header("b")], SOCK0, |p| {
                p.relative_path == "b"
            })
            .unwrap();
        assert!(matches!(
            ledger.entries.get("a".as_bytes()),
            Some(NeedState::Completed)
        ));
        assert!(matches!(
            ledger.entries.get("b".as_bytes()),
            Some(NeedState::Failed)
        ));
        assert_eq!(ledger.open_count(), 1, "only c is still open");
        // Settling twice is a violation, not a silent no-op.
        assert!(ledger
            .settle_shard_members(&[header("a")], SOCK0, |_| false)
            .is_err());
    }

    /// D-2026-11-27-1: the session's account of owed bytes. Nothing is
    /// owed before the source's ManifestComplete (it may still be
    /// scanning, and a mirror holds every payload until then); a need
    /// asked for in full is owed until a record announces it; a resume
    /// grant only once its hash list has gone out; and from SourceDone
    /// every socket owes its END. The watch the sockets read follows.
    #[test]
    fn owed_bytes_follow_what_is_asked_for_and_not_yet_announced() {
        let mut ledger = NeedLedger::default();
        let watch = ledger.owed_bytes();
        ledger.grant(header("a"), false);
        ledger.grant(header("r"), true);
        ledger.needs_sent(["a", "r"]);
        assert!(!ledger.owed(), "before ManifestComplete nothing is due");
        ledger.manifest_complete();
        assert!(
            ledger.owed(),
            "a need asked for is due once the manifest is complete"
        );
        assert!(*watch.borrow());
        ledger.activate_file("a", SOCK0).unwrap();
        assert!(
            !ledger.owed(),
            "an announced need is its socket's record in flight, and the resume \
             grant is not asked for until its hash list goes out"
        );
        assert!(!*watch.borrow());
        ledger.hashes_sent("r");
        assert!(
            ledger.owed(),
            "a resume grant is due once its hash list went out"
        );
        ledger.activate_resume("r", SOCK1).unwrap();
        assert!(!ledger.owed());
        ledger.settle_file("a", SOCK0, false).unwrap();
        ledger.settle_resume("r", SOCK1, false).unwrap();
        assert!(!ledger.owed());
        assert!(!*watch.borrow());
        ledger.source_done();
        assert!(ledger.owed(), "after SourceDone every socket owes its END");
        assert!(*watch.borrow());
    }

    /// grpc-carrier-no-stall-limit: the in-stream control lane is owed
    /// bytes while a record is open on it (a file, a resume, a shard), and
    /// — from `ManifestComplete` until `SourceDone` — while a need asked for
    /// is announced by no record (between files). Before the manifest is
    /// whole nothing is owed (the source may be scanning), nor after
    /// `SourceDone` (the destination is the end at work: its delete pass,
    /// its summary), nor for a record on a data-plane socket.
    #[test]
    fn the_control_lane_is_owed_while_a_record_is_open_on_it_or_a_need_waits() {
        let mut ledger = NeedLedger::default();
        for path in ["a", "b", "s1", "s2"] {
            ledger.grant(header(path), false);
        }
        ledger.grant(header("r"), true);
        ledger.needs_sent(["a", "b", "s1", "s2"]);
        assert!(!ledger.control_lane_owed(), "the source may be scanning");
        ledger.manifest_complete();
        assert!(ledger.control_lane_owed(), "between files: needs wait");
        ledger.activate_file("a", CONTROL).unwrap();
        assert!(ledger.control_lane_owed(), "a record open on the lane");
        ledger.settle_file("a", CONTROL, false).unwrap();
        ledger.activate_file("b", SOCK0).unwrap();
        ledger
            .reserve_shard_members(&[header("s1"), header("s2")], CONTROL)
            .unwrap();
        assert!(ledger.control_lane_owed(), "a shard open on the lane");
        ledger
            .settle_shard_members(&[header("s1"), header("s2")], CONTROL, |_| false)
            .unwrap();
        assert!(
            !ledger.control_lane_owed(),
            "the only open record rides a socket, and the resume grant is not \
             asked for until its hashes go out"
        );
        ledger.hashes_sent("r");
        assert!(ledger.control_lane_owed());
        ledger.activate_resume("r", CONTROL).unwrap();
        assert!(ledger.control_lane_owed(), "a resume record on the lane");
        ledger.settle_resume("r", CONTROL, false).unwrap();
        ledger.settle_file("b", SOCK0, false).unwrap();
        assert!(!ledger.control_lane_owed());
        // A need left waiting at SourceDone is the session's violation to
        // name; the lane itself owes nothing from SourceDone on.
        ledger.grant(header("late"), false);
        ledger.needs_sent(["late"]);
        assert!(ledger.control_lane_owed());
        ledger.source_done();
        assert!(!ledger.control_lane_owed(), "the destination is at work");
    }

    /// cr-r46-2: a grant is a reservation until the request asking for it
    /// has gone out. Nothing is owed for a granted need whose `NeedBatch`
    /// has not left (or whose send failed: it never leaves), however long
    /// that takes; it is owed from the send on. A need the source answered
    /// while the send was still finishing — its record announced, or a
    /// skip — is not made owed again by the late mark, and a resume grant
    /// is asked for by its hash list, not by its batch.
    #[test]
    fn a_grant_is_owed_only_once_its_request_has_gone_out() {
        let mut ledger = NeedLedger::default();
        let watch = ledger.owed_bytes();
        ledger.manifest_complete();
        ledger.grant(header("a"), false);
        ledger.grant(header("r"), true);
        assert!(
            !ledger.owed(),
            "a need whose request has not gone out is not owed"
        );
        assert!(!*watch.borrow());
        ledger.needs_sent(["a", "r"]);
        assert!(ledger.owed(), "owed once its NeedBatch has gone out");
        assert!(*watch.borrow());
        ledger.activate_file("a", SOCK0).unwrap();
        assert!(
            !ledger.owed(),
            "a resume grant is not asked for by its batch"
        );
        ledger.hashes_sent("r");
        assert!(ledger.owed());
        ledger.activate_resume("r", SOCK1).unwrap();
        assert!(!ledger.owed());

        // Answered before the send returned: the record came first, or
        // a skip did. The mark that follows leaves each as it is.
        ledger.grant(header("b"), false);
        ledger.grant(header("c"), false);
        ledger.activate_file("b", SOCK0).unwrap();
        ledger.skip("c").unwrap();
        ledger.needs_sent(["b", "c"]);
        assert!(!ledger.owed(), "an answered need is not owed again");
        assert!(matches!(
            ledger.entries.get("b".as_bytes()),
            Some(NeedState::Active { .. })
        ));
        assert!(matches!(
            ledger.entries.get("c".as_bytes()),
            Some(NeedState::Failed)
        ));

        // A second mark counts once.
        ledger.grant(header("d"), false);
        ledger.needs_sent(["d"]);
        ledger.needs_sent(["d"]);
        ledger.skip("d").unwrap();
        assert!(!ledger.owed(), "d was counted once and left once");
        assert!(!*watch.borrow());
    }

    /// Every way out of `Granted` takes the need off the account: a skip,
    /// a shard reservation, and a zero-block resume completion.
    #[test]
    fn every_way_out_of_granted_leaves_the_owed_account() {
        let mut ledger = NeedLedger::default();
        ledger.manifest_complete();
        assert!(!ledger.owed(), "nothing granted, nothing owed");
        ledger.grant(header("s"), false);
        ledger.needs_sent(["s"]);
        assert!(ledger.owed());
        ledger.skip("s").unwrap();
        assert!(!ledger.owed());
        ledger.grant(header("m1"), false);
        ledger.grant(header("m2"), false);
        ledger.needs_sent(["m1", "m2"]);
        assert!(ledger.owed());
        ledger
            .reserve_shard_members(&[header("m1"), header("m2")], SOCK0)
            .unwrap();
        assert!(!ledger.owed());
        ledger.grant(header("z"), true);
        assert!(!ledger.owed(), "its hash list has not gone out");
        ledger.hashes_sent("z");
        ledger.hashes_sent("z");
        assert!(ledger.owed(), "a second hash-list mark counts once");
        ledger.settle_resume("z", SOCK0, false).unwrap();
        assert!(!ledger.owed());
        ledger.hashes_sent("z");
        assert!(!ledger.owed(), "a settled need is never owed again");
    }

    #[test]
    fn grant_dedups_and_counts_open_needs() {
        let mut ledger = NeedLedger::default();
        assert!(ledger.grant(header("a"), false));
        assert!(
            !ledger.grant(header("a"), false),
            "duplicate grant is a no-op"
        );
        assert!(ledger.grant(header("r"), true));
        assert_eq!(ledger.open_count(), 2);
        assert_eq!(ledger.open_resume_count(), 1);
    }

    #[test]
    fn skip_is_valid_only_from_granted() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("a"), false);
        ledger.skip("a").expect("granted → failed");
        assert_eq!(ledger.open_count(), 0);
        let again = ledger.skip("a").expect_err("a second skip is a violation");
        assert!(again.to_string().contains("already failed"), "{again}");
        let never = ledger
            .skip("zzz")
            .expect_err("un-granted skip is a violation");
        assert!(never.to_string().contains("never granted"), "{never}");
    }

    #[test]
    fn file_record_activates_then_settles_on_its_own_lane() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("a"), false);
        let h = ledger
            .activate_file("a", CONTROL)
            .expect("granted → active");
        assert_eq!(h.relative_path, "a");
        let wrong_lane = ledger
            .settle_file("a", SOCK0, false)
            .expect_err("terminator on another lane is a violation");
        assert!(wrong_lane.to_string().contains("open on the control lane"));
        ledger
            .settle_file("a", CONTROL, false)
            .expect("active → completed");
        assert_eq!(ledger.open_count(), 0);
        let twice = ledger
            .activate_file("a", CONTROL)
            .expect_err("a delivered need cannot be announced again");
        assert!(twice.to_string().contains("already delivered"));
    }

    #[test]
    fn terminator_without_an_active_record_is_a_violation() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("a"), false);
        let err = ledger
            .settle_file("a", CONTROL, false)
            .expect_err("granted but never announced");
        assert!(err.to_string().contains("no open record"), "{err}");
    }

    #[test]
    fn resume_zero_block_completes_straight_from_the_grant() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("r"), true);
        ledger
            .resume_completing("r", SOCK0)
            .expect("zero-block complete from Granted");
        ledger.settle_resume("r", SOCK0, false).unwrap();
        assert_eq!(ledger.open_count(), 0);
        assert_eq!(ledger.open_resume_count(), 0);
    }

    #[test]
    fn resume_blocks_stay_on_their_socket() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("r"), true);
        ledger.activate_resume("r", SOCK0).expect("first block");
        ledger
            .activate_resume("r", SOCK0)
            .expect("later block, same socket");
        let cross = ledger
            .activate_resume("r", SOCK1)
            .expect_err("a block on another socket is a violation");
        assert!(cross.to_string().contains("socket 0"), "{cross}");
        let cross_complete = ledger
            .settle_resume("r", SOCK1, false)
            .expect_err("completion on another socket is a violation");
        assert!(cross_complete.to_string().contains("socket 0"));
        ledger.settle_resume("r", SOCK0, true).unwrap();
        assert_eq!(ledger.open_count(), 0);
    }

    #[test]
    fn file_record_for_a_resume_grant_is_refused() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("r"), true);
        let err = ledger.activate_file("r", CONTROL).unwrap_err();
        assert!(err.to_string().contains("resume-flagged"));
        let err = ledger
            .reserve_shard_members(&[header("r")], CONTROL)
            .unwrap_err();
        assert!(err.to_string().contains("resume-flagged"));
    }

    #[test]
    fn shard_members_settle_per_member() {
        let mut ledger = NeedLedger::default();
        ledger.grant(header("a"), false);
        ledger.grant(header("b"), false);
        ledger
            .reserve_shard_members(&[header("a"), header("b")], CONTROL)
            .unwrap();
        ledger
            .settle_shard_members(&[header("a"), header("b")], CONTROL, |p| {
                p.relative_path == "b"
            })
            .unwrap();
        assert_eq!(ledger.open_count(), 0);
        assert!(matches!(
            ledger.entries.get("a".as_bytes()),
            Some(NeedState::Completed)
        ));
        assert!(matches!(
            ledger.entries.get("b".as_bytes()),
            Some(NeedState::Failed)
        ));
    }
}
