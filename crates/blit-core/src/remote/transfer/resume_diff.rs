//! otp-7b: the SOURCE-side resume block diff, single-sourced for both
//! byte carriers. The in-stream carrier (`transfer_session`'s
//! `send_resume_block_records`) emits a `BlockTransfer` frame per stale
//! block; the TCP data plane (`DataPlaneSink`) emits a binary `BLOCK`
//! record per stale block. Both drive this one diff, so the D1 semantics
//! — a block past what was compared is sent, a differing hash is stale,
//! and a MALFORMED hash (wrong length) counts as differing so garbage
//! degrades to sending the block, never to trusting it — live in exactly
//! one place (plan D1/D3, `docs/plan/OTP7_RESUME.md`).
//!
//! TRANSFER_RULINGS T3 (contract 37): comparing is bounded. The diff is
//! made in two parts. First the source COMPARES, a window of the
//! destination's hashes at a time ([`ResumeBlockDiff::compare_window`]),
//! and after each window its session chooses to go on or to stop
//! (`resume_window_goes_on`); nothing of the file is sent meanwhile. Then
//! it SENDS ([`ResumeBlockDiff::next_event`]): the blocks it compared and
//! found differing, read again where they stand, and then every block
//! after what it compared, as a fresh copy sends them — never hashed.
//! Every block that is reused has been compared.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use eyre::Result;
use tokio::io::AsyncReadExt;

use crate::generated::FileHeader;

use super::faulted_path::FaultedPath;
use super::source::{OpenedSourceFile, TransferSource};

/// D-2026-11-24-1: the reason a resume's source skips its file for — the
/// file's own failure, made where it is known (size drift, metadata) —
/// carried as a type, so [`ResumeBlockDiff::skip_reason`] finds it by its
/// type and never by its words: another message in the chain — a path, a
/// system error — may begin as such a reason does.
#[derive(Debug)]
pub struct SourceReason(pub String);

impl std::fmt::Display for SourceReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SourceReason {}

/// TRANSFER_RULINGS T3: the largest piece of a resumed file's rest one
/// data-plane `BLOCK` record carries, well under the wire's bound on a
/// block (`MAX_WIRE_BLOCK_BYTES`). Measured (a 2 GiB file sent whole as a
/// resume's rest, pushed to a local daemon, four runs each): 1 MiB pieces
/// 0.32-0.35 s, 4 MiB 0.28-0.34 s, 16 MiB 0.33-0.38 s.
pub const RESUME_REST_PIECE_DATA_PLANE: usize = 4 * 1024 * 1024;

/// One step of the resume block diff's sending.
#[derive(Debug)]
pub enum ResumeDiffEvent<'a> {
    /// A block that must be sent: `(offset, bytes)`. The slice borrows the
    /// diff's buffer and is valid until the next call.
    Stale { offset: u64, bytes: &'a [u8] },
}

/// What one window of the comparing showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowVerdict {
    /// Blocks of the source compared in it (fewer than the window's hashes
    /// where the source ends first).
    pub compared: u64,
    /// Of them, the blocks whose hash matched.
    pub matched: u64,
}

/// What a resumed file's comparing came to, for its record and its
/// counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResumeTally {
    /// Windows of hashes compared.
    pub windows: u64,
    /// Blocks of the source hashed.
    pub hashed: u64,
    /// Blocks compared with the destination's.
    pub compared: u64,
    /// Blocks reused: compared, and matched.
    pub reused: u64,
}

/// One resume-flagged source file, compared and then sent. The manifest
/// promised `header.size`, so hitting EOF short of it, or a read error,
/// ends the diff with a `source:`-prefixed error that the caller turns into
/// the file's failure — a skip while it compares (nothing of the file has
/// been sent), a FAILED `BlockComplete` while it sends (contract v7,
/// SOURCE_SIDE_CONTAINMENT ssc-3) — never pad, never silently truncate,
/// never end the session.
pub struct ResumeBlockDiff {
    reader: OpenedSourceFile,
    size: u64,
    block_size: usize,
    buf: Vec<u8>,
    /// Where `reader` stands.
    pos: u64,
    /// Every block before this offset was compared.
    compared: u64,
    /// The offsets of the compared blocks that differ, in order.
    stale: Vec<u64>,
    /// The hashes of the blocks from `compared` on, read before the
    /// destination's hashes of them came.
    ahead: VecDeque<[u8; blake3::OUT_LEN]>,
    /// A reader that cannot go back (a test's virtual one): every byte it
    /// has given, to send again from.
    kept: Option<Vec<u8>>,
    /// The destination's hashes no longer stand: every block is sent.
    withdrawn: bool,
    /// Sending: the next of `stale` to send.
    next_stale: usize,
    /// Sending: the offset of the next block after what was compared.
    rest: Option<u64>,
    /// Sending: how much of the rest one record carries.
    rest_chunk: usize,
    tally: ResumeTally,
    /// cr-ssc3-1: the post-diff re-stat runs exactly once.
    end_checked: bool,
}

impl ResumeBlockDiff {
    /// Open the source file for `header` and prepare the diff at
    /// `block_size` (the DESTINATION chose it — plan D5 — and the
    /// caller range-validated it at frame arrival).
    pub async fn open(
        source: &Arc<dyn TransferSource>,
        header: &FileHeader,
        block_size: usize,
    ) -> Result<Self> {
        // otp-7b-2 review G2: the open failure names its file too, on
        // both carriers.
        let mut reader = source
            .open_file(header)
            .await
            .map_err(|e| e.wrap_err(FaultedPath(header.relative_path.clone())))?;
        // cr-ssc3-1 (D-C, the whole-file rule applied to resume): the
        // opened handle must still be the manifest's size before any
        // block is compared. A grown or shrunk file is skipped here — never
        // resumed short and stamped as converged.
        let now = match reader.len().await {
            Ok(now) => now,
            Err(e) => {
                return Err(eyre::Report::new(SourceReason(format!(
                    "source: cannot read metadata: {e}"
                )))
                .wrap_err(FaultedPath(header.relative_path.clone())))
            }
        };
        if now != header.size {
            return Err(eyre::Report::new(SourceReason(format!(
                "source: changed size during transfer (manifest {} bytes, now {now})",
                header.size
            )))
            .wrap_err(FaultedPath(header.relative_path.clone())));
        }
        let kept = (!reader.can_seek()).then(Vec::new);
        Ok(Self {
            reader,
            size: header.size,
            block_size: block_size.max(1),
            buf: vec![0u8; block_size.max(1)],
            pos: 0,
            compared: 0,
            stale: Vec::new(),
            ahead: VecDeque::new(),
            kept,
            withdrawn: false,
            next_stale: 0,
            rest: None,
            rest_chunk: block_size.max(1),
            tally: ResumeTally::default(),
            end_checked: false,
        })
    }

    /// The `source:` skip reason for an `open` failure: the file's own
    /// [`SourceReason`] (size drift, metadata) when the failure is one,
    /// found by its type; else the open error itself.
    pub fn skip_reason(err: &eyre::Report) -> String {
        match err
            .chain()
            .find_map(|cause| cause.downcast_ref::<SourceReason>())
        {
            Some(reason) => reason.0.clone(),
            None => format!("source: cannot open: {err:#}"),
        }
    }

    /// The blocks compared so far: the index the next window's first hash
    /// must be of.
    pub fn compared_blocks(&self) -> u64 {
        self.compared.div_ceil(self.block_size as u64)
    }

    /// Whether the whole source has been compared.
    pub fn at_end(&self) -> bool {
        self.compared >= self.size
    }

    /// What the comparing has come to so far.
    pub fn tally(&self) -> ResumeTally {
        self.tally
    }

    /// TRANSFER_RULINGS T3: the rest — every block after what was compared —
    /// goes as a fresh copy sends it, in pieces of up to `bytes` (whole
    /// blocks, at least one) rather than one block a record: a carrier's own
    /// bound on one record, which a fresh copy's chunks are held to as well.
    pub fn send_rest_in(&mut self, bytes: usize) {
        let blocks = (bytes / self.block_size).max(1);
        self.rest_chunk = blocks * self.block_size;
    }

    /// The destination's hashes no longer stand (what stood there changed
    /// while they were made): nothing is reused, every block is sent.
    pub fn withdraw(&mut self) {
        self.withdrawn = true;
    }

    /// `len` bytes of the source at `offset` into the buffer: from where
    /// the reader stands, or — sending a block again — from where it is,
    /// by going back to it (or, for a reader that cannot, from what it
    /// gave). The manifest promised `size` bytes: a source that ends
    /// before them changed size.
    async fn read_block(&mut self, offset: u64, len: usize) -> Result<()> {
        let mut buf = std::mem::take(&mut self.buf);
        let read = self.read_at(offset, &mut buf[..len]).await;
        self.buf = buf;
        read
    }

    /// [`Self::read_block`] into `out`, of its length.
    async fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        let len = out.len();
        if let Some(kept) = &self.kept {
            if offset + len as u64 <= kept.len() as u64 {
                let at = offset as usize;
                out.copy_from_slice(&kept[at..at + len]);
                return Ok(());
            }
        }
        if offset != self.pos {
            if self.kept.is_some() {
                return Err(eyre::eyre!(
                    "source: read error: block {offset} cannot be read again"
                ));
            }
            self.reader
                .seek_to(offset)
                .await
                .map_err(|e| eyre::eyre!("source: read error: {e}"))?;
            self.pos = offset;
        }
        let mut filled = 0usize;
        while filled < len {
            let got = match self.reader.read(&mut out[filled..len]).await {
                Ok(got) => got,
                Err(e) => return Err(eyre::eyre!("source: read error: {e}")),
            };
            if got == 0 {
                // Shorter on disk than the manifest promised: the
                // record cannot complete at `size`. Report the size
                // the handle sees now (the bytes actually read when
                // the handle cannot say).
                let read_so_far = offset + filled as u64;
                let now = self.reader.len().await.unwrap_or(read_so_far);
                return Err(eyre::eyre!(
                    "source: changed size during transfer (manifest {} bytes, now {now})",
                    self.size
                ));
            }
            filled += got;
        }
        self.pos = offset + len as u64;
        if let Some(kept) = &mut self.kept {
            if offset == kept.len() as u64 {
                kept.extend_from_slice(out);
            }
        }
        Ok(())
    }

    /// The length of the block at `offset`.
    fn block_at(&self, offset: u64) -> usize {
        (self.size - offset).min(self.block_size as u64) as usize
    }

    /// The hash of the next block not yet hashed ahead.
    async fn hash_ahead_one(&mut self) -> Result<bool> {
        let offset = self.compared + self.ahead.len() as u64 * self.block_size as u64;
        if offset >= self.size {
            return Ok(false);
        }
        let len = self.block_at(offset);
        self.read_block(offset, len).await?;
        self.ahead
            .push_back(*blake3::hash(&self.buf[..len]).as_bytes());
        self.tally.hashed += 1;
        Ok(true)
    }

    /// Hash the source's next `blocks` blocks while the destination hashes
    /// its own: asked for once the comparing has chosen to go on, so no
    /// block is hashed past the window at which it stops.
    pub async fn read_ahead(&mut self, blocks: u64) -> Result<()> {
        for _ in 0..blocks {
            if !self.hash_ahead_one().await? {
                break;
            }
        }
        Ok(())
    }

    /// Compare the next window: `hashes` are the destination's, of the
    /// blocks from the one the comparing stands at. A hash past the
    /// source's end is not compared; a malformed one differs.
    pub async fn compare_window(&mut self, hashes: &[Vec<u8>]) -> Result<WindowVerdict> {
        self.tally.windows += 1;
        let mut verdict = WindowVerdict {
            compared: 0,
            matched: 0,
        };
        for expected in hashes {
            if self.compared >= self.size {
                break;
            }
            if self.ahead.is_empty() {
                self.hash_ahead_one().await?;
            }
            let Some(hash) = self.ahead.pop_front() else {
                break;
            };
            let offset = self.compared;
            self.compared += self.block_at(offset) as u64;
            verdict.compared += 1;
            if hash[..] == expected[..] {
                verdict.matched += 1;
            } else {
                self.stale.push(offset);
            }
        }
        self.tally.compared += verdict.compared;
        self.tally.reused += verdict.matched;
        Ok(verdict)
    }

    /// Where the next piece to send is, and how long it is — advancing the
    /// sending past it — or `None` once everything is sent: the compared
    /// blocks that differ, then every block after what was compared (in
    /// pieces of [`Self::send_rest_in`]) — or, the destination's hashes
    /// withdrawn, every block.
    fn next_span(&mut self) -> Option<(u64, usize)> {
        if !self.withdrawn && self.next_stale < self.stale.len() {
            let offset = self.stale[self.next_stale];
            let mut len = self.block_at(offset);
            self.next_stale += 1;
            // Blocks that differ one after another go as one piece, as the
            // rest does.
            while let Some(&next) = self.stale.get(self.next_stale) {
                let more = self.block_at(next);
                if next != offset + len as u64 || len + more > self.rest_chunk {
                    break;
                }
                len += more;
                self.next_stale += 1;
            }
            return Some((offset, len));
        }
        let from = if self.withdrawn { 0 } else { self.compared };
        let offset = *self.rest.get_or_insert(from);
        if offset >= self.size {
            return None;
        }
        let len = (self.size - offset).min(self.rest_chunk as u64) as usize;
        self.rest = Some(offset + len as u64);
        Some((offset, len))
    }

    /// cr-ssc3-1: the diff read exactly `size` bytes; before the record can
    /// close ok, the same handle must still report that size — a file that
    /// grew while being diffed would otherwise be finalised short (and,
    /// under `move --resume`, its tail deleted at the source). Exactly
    /// once.
    async fn check_end(&mut self) -> Result<()> {
        if !self.end_checked {
            self.end_checked = true;
            let now = match self.reader.len().await {
                Ok(now) => now,
                Err(e) => return Err(eyre::eyre!("source: cannot read metadata: {e}")),
            };
            if now != self.size {
                return Err(eyre::eyre!(
                    "source: changed size during transfer (manifest {} bytes, now {now})",
                    self.size
                ));
            }
        }
        Ok(())
    }

    /// The next piece to send ([`Self::next_span`]), read into the diff's
    /// own buffer, or `None` when the file has been sent.
    pub async fn next_event(&mut self) -> Result<Option<ResumeDiffEvent<'_>>> {
        let Some((offset, len)) = self.next_span() else {
            self.check_end().await?;
            return Ok(None);
        };
        if self.buf.len() < len {
            self.buf.resize(len, 0);
        }
        self.read_block(offset, len).await?;
        Ok(Some(ResumeDiffEvent::Stale {
            offset,
            bytes: &self.buf[..len],
        }))
    }

    /// [`Self::next_event`] into `buf`, handed back with its offset — so a
    /// caller can read the next piece while it sends this one.
    pub async fn next_into(&mut self, mut buf: Vec<u8>) -> Result<Option<(u64, Vec<u8>)>> {
        let Some((offset, len)) = self.next_span() else {
            self.check_end().await?;
            return Ok(None);
        };
        buf.resize(len, 0);
        self.read_at(offset, &mut buf).await?;
        Ok(Some((offset, buf)))
    }
}

/// TRANSFER_RULINGS T3: what one resumed file's comparing came to, handed
/// to the record that sends it — the diff, compared and holding the source
/// opened for it, or the source's reason for not sending the file. Shared
/// so the payload that carries it can be cloned; taken once, by the record.
#[derive(Clone)]
pub struct ResumePlan(Arc<Mutex<Option<ResumeSend>>>);

/// What a [`ResumePlan`] holds.
pub enum ResumeSend {
    /// Compared: send what it says.
    Compared(Box<ResumeBlockDiff>),
    /// The file is not sent: the source's own `source:` reason.
    Skipped(String),
}

impl ResumePlan {
    pub fn compared(diff: ResumeBlockDiff) -> Self {
        Self(Arc::new(Mutex::new(Some(ResumeSend::Compared(Box::new(
            diff,
        ))))))
    }

    pub fn skipped(reason: String) -> Self {
        Self(Arc::new(Mutex::new(Some(ResumeSend::Skipped(reason)))))
    }

    /// What it holds, once.
    pub fn take(&self) -> Option<ResumeSend> {
        self.0.lock().ok().and_then(|mut held| held.take())
    }
}

impl std::fmt::Debug for ResumePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResumePlan")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::transfer::source::FsTransferSource;

    /// D-2026-11-24-1: the skip reason is the diff's own typed reason,
    /// found by type — never the first message that begins "source:". An
    /// open refusal whose words begin so (a source root named `source:dir`
    /// puts it at the head of "… is not a regular file") is an open
    /// failure, reported as one.
    #[test]
    fn a_skip_reason_is_found_by_its_type_not_its_words() {
        let refusal =
            eyre::eyre!("source:dir/f is not a regular file").wrap_err(FaultedPath("f".into()));
        assert_eq!(
            ResumeBlockDiff::skip_reason(&refusal),
            "source: cannot open: while transferring 'f': source:dir/f is not a regular file"
        );
        let drift = eyre::Report::new(SourceReason(
            "source: changed size during transfer (manifest 4 bytes, now 9)".into(),
        ))
        .wrap_err(FaultedPath("f".into()));
        assert_eq!(
            ResumeBlockDiff::skip_reason(&drift),
            "source: changed size during transfer (manifest 4 bytes, now 9)"
        );
    }

    const BS: usize = 64 * 1024;

    fn content(blocks: usize) -> Vec<u8> {
        (0..blocks * BS + 100)
            .map(|i| (i * 31 % 251) as u8)
            .collect()
    }

    fn hashes_of(data: &[u8]) -> Vec<Vec<u8>> {
        data.chunks(BS)
            .map(|c| blake3::hash(c).as_bytes().to_vec())
            .collect()
    }

    async fn opened(dir: &std::path::Path, data: &[u8]) -> ResumeBlockDiff {
        std::fs::write(dir.join("f.bin"), data).unwrap();
        let header = FileHeader {
            relative_path: "f.bin".to_string(),
            size: data.len() as u64,
            ..Default::default()
        };
        let source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(dir.to_path_buf()));
        ResumeBlockDiff::open(&source, &header, BS).await.unwrap()
    }

    async fn sent(diff: &mut ResumeBlockDiff) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(ResumeDiffEvent::Stale { offset, bytes }) = diff.next_event().await.unwrap()
        {
            out.push((offset, bytes.to_vec()));
        }
        out
    }

    /// TRANSFER_RULINGS T3: the blocks compared and found differing are
    /// sent, read again where they stand, then every block after what was
    /// compared — and those are never hashed. Reassembled over what stood
    /// there, the sends make the source.
    #[tokio::test]
    async fn what_is_sent_is_what_differs_then_everything_after_what_was_compared() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(10);
        let mut theirs = hashes_of(&data);
        theirs[1] = vec![0; 32];
        theirs[3] = vec![1; 5]; // malformed: differs
        let mut diff = opened(dir.path(), &data).await;
        let first = diff.compare_window(&theirs[..4]).await.unwrap();
        assert_eq!(
            first,
            WindowVerdict {
                compared: 4,
                matched: 2
            }
        );
        diff.read_ahead(3).await.unwrap();
        // The destination had only two more: the third read ahead is sent.
        let second = diff.compare_window(&theirs[4..6]).await.unwrap();
        assert_eq!(
            second,
            WindowVerdict {
                compared: 2,
                matched: 2
            }
        );
        assert_eq!(diff.compared_blocks(), 6);
        assert_eq!(
            diff.tally(),
            ResumeTally {
                windows: 2,
                hashed: 7,
                compared: 6,
                reused: 4
            }
        );
        let sends = sent(&mut diff).await;
        let offsets: Vec<u64> = sends.iter().map(|(o, _)| *o).collect();
        let bs = BS as u64;
        assert_eq!(
            offsets,
            [bs, 3 * bs, 6 * bs, 7 * bs, 8 * bs, 9 * bs, 10 * bs]
        );
        assert_eq!(
            diff.tally().hashed,
            7,
            "nothing after what was compared is hashed"
        );
        let mut rebuilt = vec![0xEEu8; data.len()];
        for (i, block) in data.chunks(BS).enumerate() {
            if ![1, 3].contains(&i) && i < 6 {
                rebuilt[i * BS..i * BS + block.len()].copy_from_slice(block);
            }
        }
        for (offset, bytes) in sends {
            rebuilt[offset as usize..offset as usize + bytes.len()].copy_from_slice(&bytes);
        }
        assert_eq!(rebuilt, data);
    }

    /// Blocks compared and found differing one after another are sent as
    /// one piece, up to the piece the rest goes in.
    #[tokio::test]
    async fn differing_blocks_one_after_another_go_in_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(8);
        let mut theirs = hashes_of(&data);
        for hash in &mut theirs[..6] {
            *hash = vec![0; 32];
        }
        let mut diff = opened(dir.path(), &data).await;
        diff.send_rest_in(4 * BS);
        diff.compare_window(&theirs).await.unwrap();
        let sends = sent(&mut diff).await;
        let pieces: Vec<(u64, usize)> = sends.iter().map(|(o, b)| (*o, b.len())).collect();
        let bs = BS as u64;
        assert_eq!(pieces, [(0, 4 * BS), (4 * bs, 2 * BS)], "the rest matched");
        assert_eq!(&sends[0].1[..], &data[..4 * BS]);
        assert_eq!(&sends[1].1[..], &data[4 * BS..6 * BS]);
    }

    /// Withdrawn — what stood at the destination changed while it was
    /// hashed — every block is sent, those compared and matched too.
    #[tokio::test]
    async fn withdrawn_hashes_send_every_block() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(5);
        let mut diff = opened(dir.path(), &data).await;
        diff.compare_window(&hashes_of(&data)[..3]).await.unwrap();
        diff.withdraw();
        let sends = sent(&mut diff).await;
        assert_eq!(sends.len(), 6);
        assert_eq!(sends.concat_bytes(), data);
    }

    /// A comparison that matched everything sends nothing, and the record
    /// still closes.
    #[tokio::test]
    async fn an_all_matching_comparison_sends_no_block() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(3);
        let mut diff = opened(dir.path(), &data).await;
        let all = diff.compare_window(&hashes_of(&data)).await.unwrap();
        assert_eq!(
            all,
            WindowVerdict {
                compared: 4,
                matched: 4
            }
        );
        assert!(diff.at_end());
        assert!(diff.next_event().await.unwrap().is_none());
    }

    trait Concat {
        fn concat_bytes(&self) -> Vec<u8>;
    }

    impl Concat for Vec<(u64, Vec<u8>)> {
        fn concat_bytes(&self) -> Vec<u8> {
            self.iter().flat_map(|(_, b)| b.iter().copied()).collect()
        }
    }
}
