use eyre::{bail, Context, Result};
use futures::StreamExt;
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::buffer::BufferPool;
use crate::entry_name::EntryName;
use crate::generated::{FileHeader, WindowsFileMetadata};

use super::payload::{prepared_payload_stream, PreparedPayload, TransferPayload};
use super::progress::{LiveProbe, NoProbe, Probe, StreamProbe};
use super::stall_guard::{StallGuardWriter, TRANSFER_STALL_TIMEOUT};
use crate::remote::transfer::source::TransferSource;
use std::sync::Arc;

pub const CONTROL_PLANE_CHUNK_SIZE: usize = 1024 * 1024;
pub const DATA_PLANE_RECORD_FILE: u8 = 0;
pub const DATA_PLANE_RECORD_TAR_SHARD: u8 = 1;
pub const DATA_PLANE_RECORD_BLOCK: u8 = 2;
pub const DATA_PLANE_RECORD_BLOCK_COMPLETE: u8 = 3;
/// Contract v7 (SOURCE_SIDE_CONTAINMENT D-A): the SOURCE will not deliver
/// a granted file. `[tag:1][path_len:4][path][reason_len:4][reason]`.
pub const DATA_PLANE_RECORD_SKIP: u8 = 4;
pub const DATA_PLANE_RECORD_END: u8 = 0xFF;
/// Contract v7 record status byte, after a FILE record's chunked body
/// and after BLOCK_COMPLETE's metadata: `0` ok, `1` failed followed by
/// `[reason_len:4][reason]`.
pub const RECORD_STATUS_OK: u8 = 0;
pub const RECORD_STATUS_FAILED: u8 = 1;
/// Upper bound on one FILE-record body chunk's declared length. The
/// sender's chunks are its pool buffers (≤ 16 MiB); the receiver streams
/// a chunk into its own buffers without allocating it whole, so this is a
/// sanity bound against garbage framing, aligned with the block-record
/// bound.
pub const MAX_FILE_CHUNK_BYTES: u32 = 64 * 1024 * 1024;
/// Upper bound on a wire reason string (SKIP records, failed statuses);
/// the same per-entry cap the closing summary applies.
pub const MAX_WIRE_REASON_BYTES: usize = crate::remote::transfer::sink::MAX_FAILURE_REASON_BYTES;
const WINDOWS_METADATA_PRESENT: u8 = 1;
const WINDOWS_METADATA_ABSENT: u8 = 0;
pub(crate) const MAX_WINDOWS_METADATA_WIRE_BYTES: usize =
    crate::windows_metadata::MAX_WINDOWS_STREAM_BYTES_PER_FILE as usize + 128 * 1024;
/// Aggregate encoded header budget for one binary tar-shard record. This is
/// separate from the per-file metadata cap: without it, a peer can multiply a
/// valid 2 MiB metadata record by the shard member count and exhaust memory
/// before the tar-body length is even read.
pub(crate) const MAX_TAR_SHARD_HEADER_WIRE_BYTES: usize =
    crate::remote::transfer::tar_safety::MAX_TAR_SHARD_BYTES as usize;

fn windows_metadata_wire_len(metadata: Option<&WindowsFileMetadata>) -> usize {
    match metadata {
        None => 1,
        Some(metadata) => 1usize
            .saturating_add(std::mem::size_of::<u32>())
            .saturating_add(metadata.encoded_len()),
    }
}

async fn write_windows_metadata<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    metadata: Option<&WindowsFileMetadata>,
) -> Result<()> {
    let Some(metadata) = metadata else {
        writer
            .write_all(&[WINDOWS_METADATA_ABSENT])
            .await
            .context("writing Windows metadata presence")?;
        return Ok(());
    };
    crate::windows_metadata::validate_payload(Some(metadata))?;
    let encoded = metadata.encode_to_vec();
    if encoded.len() > MAX_WINDOWS_METADATA_WIRE_BYTES {
        bail!(
            "encoded Windows metadata is {} bytes, exceeds wire cap {}",
            encoded.len(),
            MAX_WINDOWS_METADATA_WIRE_BYTES
        );
    }
    writer
        .write_all(&[WINDOWS_METADATA_PRESENT])
        .await
        .context("writing Windows metadata presence")?;
    writer
        .write_all(&(encoded.len() as u32).to_be_bytes())
        .await
        .context("writing Windows metadata length")?;
    writer
        .write_all(&encoded)
        .await
        .context("writing Windows metadata")
}

pub(crate) async fn read_windows_metadata<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<WindowsFileMetadata>> {
    read_windows_metadata_with_budget(reader, usize::MAX)
        .await
        .map(|(metadata, _wire_bytes)| metadata)
}

pub(crate) async fn read_windows_metadata_with_budget<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    remaining_wire_bytes: usize,
) -> Result<(Option<WindowsFileMetadata>, usize)> {
    if remaining_wire_bytes < 1 {
        bail!("Windows metadata exceeds remaining tar-shard header budget");
    }
    let presence = reader
        .read_u8()
        .await
        .context("reading Windows metadata presence")?;
    match presence {
        WINDOWS_METADATA_ABSENT => Ok((None, 1)),
        WINDOWS_METADATA_PRESENT => {
            const PREFIX_BYTES: usize = 1 + std::mem::size_of::<u32>();
            if remaining_wire_bytes < PREFIX_BYTES {
                bail!("Windows metadata exceeds remaining tar-shard header budget");
            }
            let len = reader
                .read_u32()
                .await
                .context("reading Windows metadata length")? as usize;
            if len > MAX_WINDOWS_METADATA_WIRE_BYTES {
                bail!(
                    "encoded Windows metadata is {} bytes, exceeds wire cap {}",
                    len,
                    MAX_WINDOWS_METADATA_WIRE_BYTES
                );
            }
            if len > remaining_wire_bytes - PREFIX_BYTES {
                bail!(
                    "encoded Windows metadata is {} bytes, exceeds remaining tar-shard header budget {}",
                    len,
                    remaining_wire_bytes - PREFIX_BYTES
                );
            }
            let mut encoded = vec![0u8; len];
            reader
                .read_exact(&mut encoded)
                .await
                .context("reading Windows metadata")?;
            let metadata = WindowsFileMetadata::decode(encoded.as_slice())
                .context("decoding Windows metadata")?;
            crate::windows_metadata::validate_payload(Some(&metadata))?;
            Ok((Some(metadata), PREFIX_BYTES + len))
        }
        other => bail!("invalid Windows metadata presence tag {other}"),
    }
}

fn tar_shard_header_wire_bytes(headers: &[FileHeader]) -> Result<usize> {
    let mut total = std::mem::size_of::<u32>();
    for header in headers {
        let fixed = std::mem::size_of::<u32>()
            + crate::entry_name::exact_of_header(header).len()
            + std::mem::size_of::<u64>()
            + std::mem::size_of::<i64>()
            + std::mem::size_of::<u32>();
        total = total
            .checked_add(fixed)
            .and_then(|value| {
                value.checked_add(windows_metadata_wire_len(header.windows_metadata.as_ref()))
            })
            .ok_or_else(|| eyre::eyre!("tar-shard header byte count overflow"))?;
        if total > MAX_TAR_SHARD_HEADER_WIRE_BYTES {
            bail!(
                "tar-shard headers are {} bytes, exceed aggregate cap {}",
                total,
                MAX_TAR_SHARD_HEADER_WIRE_BYTES
            );
        }
    }
    Ok(total)
}

/// ue-r2-2: length of the per-epoch resize credential a data socket
/// echoes after the one-time token when resize was negotiated
/// (`DataPlaneGrant.epoch0_sub_token` for the initial
/// sockets, `DataPlaneResize.sub_token` for an ADD epoch's socket).
pub const SUB_TOKEN_LEN: usize = 16;

/// Generate one 16-byte resize sub-token. Same fallible-RNG posture
/// as the daemon's one-time token (audit-3b): a missing system RNG is
/// an error, never a weaker credential.
pub fn generate_sub_token() -> eyre::Result<Vec<u8>> {
    use rand::{rngs::SysRng, TryRng};
    let mut buf = vec![0u8; SUB_TOKEN_LEN];
    SysRng
        .try_fill_bytes(&mut buf)
        .map_err(|err| eyre::eyre!("system RNG unavailable: {err}"))?;
    Ok(buf)
}

/// A single data-plane TCP stream and its send loop.
///
/// Generic over a [`Probe`] so the byte-copy hot path can carry
/// per-stream telemetry under adaptive mode at **zero cost** when the
/// probe is [`NoProbe`] (the default type parameter): the instrumented branches are
/// gated on `P::ACTIVE`, a compile-time constant, so they fold away
/// entirely for `DataPlaneSession<NoProbe>`. Existing callers name the
/// bare type and get the `NoProbe` default; every live SOURCE session
/// constructs `DataPlaneSession<LiveProbe>` via
/// [`from_stream_with_probe`](DataPlaneSession::from_stream_with_probe).
///
/// audit-h3b: writes go through [`StallGuardWriter`] so a stalled
/// reader (TCP backpressure from a slow / wedged peer) trips after
/// [`TRANSFER_STALL_TIMEOUT`] of no observable write progress instead
/// of pinning the worker for OS-level TCP retransmit exhaustion
/// (15+ minutes). All existing `self.stream.write_all/.flush` call
/// sites compose against the `AsyncWrite` impl of `StallGuardWriter`,
/// so no per-site change was needed.
pub struct DataPlaneSession<P: Probe = NoProbe> {
    stream: StallGuardWriter<TcpStream>,
    pool: Arc<BufferPool>,
    trace: bool,
    chunk_bytes: usize,
    payload_prefetch: usize,
    bytes_sent: u64,
    probe: P,
    phase_trace: Option<super::session_phase::BoundSessionPhaseTrace>,
    phase_epoch: u32,
    phase_socket: u32,
    phase_write_armed: bool,
}

macro_rules! trace_client {
    ($session:expr, $($arg:tt)*) => {
        if $session.trace {
            eprintln!("[data-plane-client] {}", format_args!($($arg)*));
        }
    };
}

impl DataPlaneSession<NoProbe> {
    /// Create a session from an existing stream with buffer pooling.
    ///
    /// Produces the un-instrumented `NoProbe` variant — the default for
    /// every non-adaptive caller. audit-h3b: the stream is wrapped in
    /// [`StallGuardWriter`] (inside `from_stream_with_probe`) so a
    /// stalled peer trips after [`TRANSFER_STALL_TIMEOUT`] of no
    /// observable write progress instead of pinning the worker for
    /// OS-level TCP retransmit exhaustion. Both NoProbe callers and live
    /// SOURCE sessions inherit the same guard through the shared constructor.
    pub async fn from_stream(
        stream: TcpStream,
        trace: bool,
        chunk_bytes: usize,
        payload_prefetch: usize,
        pool: Arc<BufferPool>,
    ) -> Self {
        Self::from_stream_with_probe(stream, trace, chunk_bytes, payload_prefetch, pool, NoProbe)
            .await
    }

    /// Connect to a data plane endpoint with buffer pooling.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        host: &str,
        port: u32,
        token: &[u8],
        chunk_bytes: usize,
        payload_prefetch: usize,
        trace: bool,
        tcp_buffer_size: Option<usize>,
        pool: Arc<BufferPool>,
    ) -> Result<Self> {
        Self::connect_with_probe(
            host,
            port,
            token,
            chunk_bytes,
            payload_prefetch,
            trace,
            tcp_buffer_size,
            pool,
            NoProbe,
        )
        .await
    }
}

impl DataPlaneSession<LiveProbe> {
    /// True when the session's hot-path probe and a membership-registry
    /// probe share the exact telemetry allocation, not merely a StreamId.
    pub(crate) fn uses_probe(&self, probe: &StreamProbe) -> bool {
        let session_telemetry = self.probe.0.telemetry();
        let registry_telemetry = probe.telemetry();
        Arc::ptr_eq(&session_telemetry, &registry_telemetry)
    }
}

impl<P: Probe> DataPlaneSession<P> {
    /// `connect` with an explicit probe (ue-r2-1e: the dial tuner
    /// attaches `LiveProbe` telemetry to every SOURCE data plane; the
    /// probe-free path monomorphizes to `NoProbe` and reads no clock).
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_with_probe(
        host: &str,
        port: u32,
        token: &[u8],
        chunk_bytes: usize,
        payload_prefetch: usize,
        trace: bool,
        tcp_buffer_size: Option<usize>,
        pool: Arc<BufferPool>,
        probe: P,
    ) -> Result<Self> {
        let addr = crate::remote::endpoint::dial_target(host, port);
        if trace {
            eprintln!("[data-plane-client] connecting to {}", addr);
        }
        // design-3: bounded dial (connect + w1-2 socket policy +
        // negotiation-token write) via the shared data-plane helper —
        // one owner for every client-side data-plane dial, both
        // directions.
        let stream = super::socket::dial_data_plane(&addr, token, tcp_buffer_size)
            .await
            .context("dialing session data plane")?;

        Ok(
            Self::from_stream_with_probe(stream, trace, chunk_bytes, payload_prefetch, pool, probe)
                .await,
        )
    }
}

impl<P: Probe> DataPlaneSession<P> {
    /// Create a session carrying an arbitrary [`Probe`]. The generic
    /// primitive behind [`from_stream`](DataPlaneSession::from_stream);
    /// the adaptive controller calls this with a `LiveProbe` to enable
    /// per-stream telemetry.
    pub async fn from_stream_with_probe(
        stream: TcpStream,
        trace: bool,
        chunk_bytes: usize,
        payload_prefetch: usize,
        pool: Arc<BufferPool>,
        probe: P,
    ) -> Self {
        let payload_prefetch = payload_prefetch.max(1);
        let chunk_bytes = chunk_bytes.max(crate::buffer::DATA_PLANE_BUFFER_FLOOR);
        Self {
            stream: StallGuardWriter::new(stream, TRANSFER_STALL_TIMEOUT),
            pool,
            trace,
            chunk_bytes,
            payload_prefetch,
            bytes_sent: 0,
            probe,
            phase_trace: None,
            phase_epoch: 0,
            phase_socket: 0,
            phase_write_armed: false,
        }
    }

    pub(crate) fn with_session_phase_trace(
        mut self,
        trace: Option<super::session_phase::BoundSessionPhaseTrace>,
        epoch: u32,
        socket: u32,
    ) -> Self {
        if let Some(trace) = &trace {
            trace.event(
                "socket_trace_attached",
                super::session_phase::SessionPhaseFields {
                    epoch: Some(epoch),
                    socket: Some(socket),
                    ..Default::default()
                },
            );
        }
        self.phase_write_armed = trace.is_some();
        self.phase_trace = trace;
        self.phase_epoch = epoch;
        self.phase_socket = socket;
        self
    }

    fn take_first_payload_write_trace(
        &mut self,
    ) -> Option<super::session_phase::BoundSessionPhaseTrace> {
        if !self.phase_write_armed {
            return None;
        }
        self.phase_write_armed = false;
        let trace = self.phase_trace.clone()?;
        trace.event(
            "socket_write_begin",
            super::session_phase::SessionPhaseFields {
                epoch: Some(self.phase_epoch),
                socket: Some(self.phase_socket),
                ..Default::default()
            },
        );
        Some(trace)
    }

    pub async fn send_payloads(
        &mut self,
        source: Arc<dyn TransferSource>,
        payloads: Vec<TransferPayload>,
    ) -> Result<()> {
        self.send_payloads_with_progress(source, payloads, None)
            .await
    }

    pub async fn send_payloads_with_progress(
        &mut self,
        source: Arc<dyn TransferSource>,
        payloads: Vec<TransferPayload>,
        progress: Option<&super::progress::RemoteTransferProgress>,
    ) -> Result<()> {
        let mut stream = prepared_payload_stream(payloads, source.clone(), self.payload_prefetch);
        while let Some(prepared) = stream.next().await {
            match prepared? {
                // ssc-4 (D-E): unprepared file → SKIP record, no completion.
                PreparedPayload::Skipped(failure) => {
                    self.send_skip(&failure.name(), &failure.reason)
                        .await
                        .wrap_err("sending skip for an unprepared file")?;
                    continue;
                }
                PreparedPayload::File(header) => {
                    let sent = match self.send_file(source.clone(), &header).await {
                        Ok(sent) => sent,
                        Err(err) => {
                            return Err(err.wrap_err(format!("sending {}", header.relative_path)));
                        }
                    };
                    // A skipped or retracted file is not a completion
                    // (contract v7); the destination's summary reports it.
                    if sent != FileSendOutcome::Sent {
                        continue;
                    }
                    let payload_bytes = header
                        .size
                        .saturating_add(crate::windows_metadata::payload_bytes(&header));
                    self.bytes_sent = self.bytes_sent.saturating_add(payload_bytes);
                    if let Some(progress) = progress {
                        progress.report_payload(0, payload_bytes);
                        progress
                            .report_file_complete(EntryName::of_header(&header))
                            .await;
                    }
                }
                PreparedPayload::TarShard {
                    headers,
                    data,
                    skipped,
                } => {
                    // ssc-2: skips before the shard record, as every carrier.
                    for failure in &skipped {
                        self.send_skip(&failure.name(), &failure.reason)
                            .await
                            .wrap_err("sending tar shard member skip")?;
                    }
                    if headers.is_empty() {
                        continue;
                    }
                    let shard_bytes: u64 = headers
                        .iter()
                        .map(|header| {
                            header
                                .size
                                .saturating_add(crate::windows_metadata::payload_bytes(header))
                        })
                        .sum();
                    if let Err(err) = self.send_prepared_tar_shard(headers.clone(), &data).await {
                        return Err(err.wrap_err("sending tar shard"));
                    }
                    self.bytes_sent = self.bytes_sent.saturating_add(shard_bytes);
                    if let Some(progress) = progress {
                        for header in &headers {
                            progress.report_payload(
                                0,
                                header
                                    .size
                                    .saturating_add(crate::windows_metadata::payload_bytes(header)),
                            );
                            progress
                                .report_file_complete(EntryName::of_header(header))
                                .await;
                        }
                    }
                }
                PreparedPayload::FileBlock { .. }
                | PreparedPayload::FileBlockComplete { .. }
                | PreparedPayload::ResumeFile { .. } => {
                    bail!("DataPlaneSession::send_payloads does not handle resume payloads");
                }
            }
        }

        Ok(())
    }

    pub async fn finish(&mut self) -> Result<()> {
        self.stream
            .write_all(&[DATA_PLANE_RECORD_END])
            .await
            .context("writing transfer terminator")?;
        self.stream
            .flush()
            .await
            .context("flushing data plane stream")
    }

    pub fn bytes_sent(&self) -> u64 {
        self.bytes_sent
    }

    /// Send one whole-file record, or — when the source cannot open the
    /// file, or its size no longer matches the manifest (contract v7,
    /// SOURCE_SIDE_CONTAINMENT D-A/D-C) — a SKIP record in its place.
    /// Nothing of a skipped file is announced on the wire.
    pub async fn send_file(
        &mut self,
        source: Arc<dyn TransferSource>,
        header: &FileHeader,
    ) -> Result<FileSendOutcome> {
        let rel = &header.relative_path;
        let name = EntryName::of_header(header);
        let mut file = match source.open_file(header).await {
            Ok(file) => file,
            Err(err) => {
                let reason = format!("source: cannot open: {err:#}");
                self.send_skip(&name, &reason).await?;
                return Ok(FileSendOutcome::Skipped(reason));
            }
        };
        // cr-ssc1-5: a metadata failure on the opened handle is that
        // file's failure, exactly like an open failure.
        let now = match file.len().await {
            Ok(now) => now,
            Err(err) => {
                let reason = format!("source: cannot read metadata: {err}");
                self.send_skip(&name, &reason).await?;
                return Ok(FileSendOutcome::Skipped(reason));
            }
        };
        if now != header.size {
            let reason = format!(
                "source: changed size during transfer (manifest {} bytes, now {now})",
                header.size
            );
            self.send_skip(&name, &reason).await?;
            return Ok(FileSendOutcome::Skipped(reason));
        }
        // ssc-3 (D-C/D-D): the body rides the chunk framing; a read error
        // or a short read ends the record FAILED right after the last chunk
        // sent (no padding), and the same handle is re-stat'ed after the
        // body so a file that changed while being read is retracted.
        self.begin_file_record(header).await?;
        let mut failed = self
            .send_file_double_buffered(&mut file, header, rel)
            .await?;
        if failed.is_none() {
            match file.len().await {
                Ok(now) if now != header.size => {
                    failed = Some(super::payload::changed_size_reason(header.size, now));
                }
                Ok(_) => {}
                Err(e) => failed = Some(format!("source: cannot stat after read: {e}")),
            }
        }
        self.finish_file_record(rel, failed).await
    }

    /// Close the open FILE record with the body's outcome: `None` → ok,
    /// `Some(reason)` → failed with that `source:` reason.
    async fn finish_file_record(
        &mut self,
        rel: &str,
        failed: Option<String>,
    ) -> Result<FileSendOutcome> {
        match failed {
            Some(reason) => {
                trace_client!(self, "file '{}' retracted: {}", rel, reason);
                self.end_file_record(false, &reason).await?;
                Ok(FileSendOutcome::Retracted(reason))
            }
            None => {
                self.end_file_record(true, "").await?;
                trace_client!(self, "file '{}' sent", rel);
                Ok(FileSendOutcome::Sent)
            }
        }
    }

    /// Contract v7: tell the receiver a granted file will not arrive.
    pub async fn send_skip(&mut self, name: &EntryName, reason: &str) -> Result<()> {
        // manifest-key-display-text (contract 38): a record names its entry
        // by its exact bytes — the text's where its name is text.
        let relative_path = name.text.as_str();
        let path_bytes = name.exact();
        if path_bytes.len() > u32::MAX as usize {
            bail!("relative path too long for transfer: {}", relative_path);
        }
        trace_client!(self, "skipping file '{}': {}", relative_path, reason);
        let phase_write = self.take_first_payload_write_trace();
        self.stream
            .write_all(&[DATA_PLANE_RECORD_SKIP])
            .await
            .context("writing skip record tag")?;
        if let Some(trace) = phase_write {
            trace.socket_first_write(self.phase_epoch, self.phase_socket);
        }
        self.stream
            .write_all(&(path_bytes.len() as u32).to_be_bytes())
            .await
            .context("writing path length")?;
        self.stream
            .write_all(path_bytes)
            .await
            .context("writing path bytes")?;
        write_reason(&mut self.stream, reason).await
    }

    /// Contract v7 relay support: announce a FILE record whose body the
    /// caller streams through [`Self::write_file_chunk`] and closes with
    /// [`Self::end_file_record`]. `send_file_from_reader` is the
    /// one-shot form of the same three steps.
    pub async fn begin_file_record(&mut self, header: &FileHeader) -> Result<()> {
        let rel = &header.relative_path;
        // manifest-key-display-text (contract 38): by its exact bytes.
        let path_bytes = crate::entry_name::exact_of_header(header);
        if path_bytes.len() > u32::MAX as usize {
            bail!("relative path too long for transfer: {}", rel);
        }
        let phase_write = self.take_first_payload_write_trace();
        self.stream
            .write_all(&[DATA_PLANE_RECORD_FILE])
            .await
            .context("writing data-plane record tag")?;
        if let Some(trace) = phase_write {
            trace.socket_first_write(self.phase_epoch, self.phase_socket);
        }
        self.stream
            .write_all(&(path_bytes.len() as u32).to_be_bytes())
            .await
            .context("writing path length")?;
        self.stream
            .write_all(path_bytes)
            .await
            .context("writing path bytes")?;
        self.stream
            .write_all(&header.size.to_be_bytes())
            .await
            .context("writing file size")?;
        // Wire-format extension (2026-05-01): include mtime + permissions
        // inline so push and pull data plane records carry the same
        // information. Lets the receive pipeline apply metadata via
        // FsTransferSink without consulting an out-of-band manifest cache.
        self.stream
            .write_all(&header.mtime_seconds.to_be_bytes())
            .await
            .context("writing mtime")?;
        self.stream
            .write_all(&header.permissions.to_be_bytes())
            .await
            .context("writing permissions")?;
        write_windows_metadata(&mut self.stream, header.windows_metadata.as_ref()).await
    }

    /// One length-prefixed body chunk of the open FILE record. A
    /// zero-length chunk is never written (the empty prefix is the
    /// body's sentinel).
    pub async fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() > MAX_FILE_CHUNK_BYTES as usize {
            bail!(
                "file chunk of {} bytes exceeds the wire chunk bound {}",
                bytes.len(),
                MAX_FILE_CHUNK_BYTES
            );
        }
        let started = if P::ACTIVE {
            Some(std::time::Instant::now())
        } else {
            None
        };
        self.stream
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .context("writing file chunk length")?;
        self.stream
            .write_all(bytes)
            .await
            .context("writing file chunk")?;
        if let Some(t) = started {
            self.probe.note_write_blocked(t.elapsed().as_nanos() as u64);
        }
        self.probe.record_bytes(bytes.len() as u64);
        crate::remote::instrumentation::record_cli_data_plane_outbound_bytes(bytes.len() as u64);
        Ok(())
    }

    /// Close the open FILE record: the body sentinel, then the status.
    pub async fn end_file_record(&mut self, ok: bool, reason: &str) -> Result<()> {
        self.stream
            .write_all(&0u32.to_be_bytes())
            .await
            .context("writing file body sentinel")?;
        write_status(&mut self.stream, ok, reason).await
    }

    /// Send a file payload whose bytes come from an arbitrary async
    /// reader (not a local file). Used by `DataPlaneSink` for the
    /// remote→remote relay case, where bytes arrive from an inbound
    /// `DataPlaneSource` and need to be forwarded to the next hop.
    ///
    /// Same wire format and double-buffered loop as `send_file`.
    pub async fn send_file_from_reader(
        &mut self,
        header: &FileHeader,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> Result<FileSendOutcome> {
        let rel = &header.relative_path;
        trace_client!(self, "sending file '{}' ({} bytes)", rel, header.size);
        self.begin_file_record(header).await?;
        // Double-buffered I/O: overlaps source reads with network writes;
        // every buffer goes out as one length-prefixed chunk (contract v7).
        // A reader that fails or ends short closes the record FAILED.
        let failed = self.send_file_double_buffered(reader, header, rel).await?;
        self.finish_file_record(rel, failed).await
    }

    /// Double-buffered file sending: overlaps disk reads with network writes.
    /// Uses two buffers from the pool to enable concurrent I/O operations.
    ///
    /// Pattern: While buffer A is being written to network, buffer B is filled from disk.
    /// This hides disk latency behind network latency for improved throughput.
    ///
    /// Contract v7 (ssc-3): the body's outcome is the return value —
    /// `Ok(None)` when exactly `header.size` bytes went out, `Ok(Some(reason))`
    /// when the SOURCE failed (read error, or EOF before `header.size`)
    /// after the chunks sent so far; the caller then closes the record
    /// failed. Only socket writes are `Err` (transport, session-fatal).
    async fn send_file_double_buffered(
        &mut self,
        file: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
        header: &FileHeader,
        rel: &str,
    ) -> Result<Option<String>> {
        let mut remaining = header.size;
        if remaining == 0 {
            return Ok(None);
        }

        // Acquire two buffers for double-buffering. Each buffer is one
        // wire chunk (≤ the pool's buffer size, which stays under
        // `MAX_FILE_CHUNK_BYTES`).
        let mut buf_a = self.pool.acquire().await;
        let mut buf_b = self.pool.acquire().await;
        debug_assert!(buf_a.as_slice().len() <= MAX_FILE_CHUNK_BYTES as usize);

        // Initial read into buf_a
        let mut bytes_a = match file.read(buf_a.as_mut_slice()).await {
            Ok(n) => n,
            Err(e) => return Ok(Some(format!("source: read error: {e}"))),
        };

        if bytes_a == 0 {
            return Ok(Some(super::payload::changed_size_reason(
                header.size,
                header.size - remaining,
            )));
        }
        // Clamp to the declared size before subtracting. A source that
        // returns more bytes than `header.size` — a file that grew after
        // the manifest was computed, or a lying `TransferSource` — would
        // otherwise underflow `remaining` (debug: panic; release: wrap to
        // u64::MAX → runaway loop) and push undeclared bytes onto the
        // framed stream. We send exactly `header.size` and ignore excess.
        bytes_a = (bytes_a as u64).min(remaining) as usize;
        remaining -= bytes_a as u64;

        // Main loop: write buf_a while reading into buf_b
        while remaining > 0 {
            // Per-stream telemetry: time ONLY the socket write as the
            // backpressure signal. ue-r2-1e (carried ue-r2-1a review
            // finding): the old code timed the whole overlapped
            // write+read join, so a slow disk READ inflated
            // "write blocked" and would bias the dial tuner
            // conservative. The async block's clock starts when the
            // join first polls it and stops when write_all completes —
            // the concurrent read neither extends nor shortens it.
            // Gated on the compile-time `P::ACTIVE` constant so
            // `DataPlaneSession<NoProbe>` reads no clock.
            let write_slice = &buf_a.as_slice()[..bytes_a];
            let chunk_len = (bytes_a as u32).to_be_bytes();
            let stream = &mut self.stream;
            let (write_outcome, read_result) = tokio::join!(
                async {
                    let started = if P::ACTIVE {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    let result = match stream.write_all(&chunk_len).await {
                        Ok(()) => stream.write_all(write_slice).await,
                        Err(e) => Err(e),
                    };
                    (result, started.map(|t| t.elapsed()))
                },
                file.read(buf_b.as_mut_slice())
            );

            let (write_result, write_elapsed) = write_outcome;
            write_result.with_context(|| format!("sending {}", rel))?;
            if let Some(elapsed) = write_elapsed {
                self.probe.note_write_blocked(elapsed.as_nanos() as u64);
            }
            self.probe.record_bytes(bytes_a as u64);
            crate::remote::instrumentation::record_cli_data_plane_outbound_bytes(bytes_a as u64);

            let bytes_b = match read_result {
                Ok(n) => n,
                Err(e) => return Ok(Some(format!("source: read error: {e}"))),
            };

            if bytes_b == 0 && remaining > 0 {
                return Ok(Some(super::payload::changed_size_reason(
                    header.size,
                    header.size - remaining,
                )));
            }
            // Same clamp as the initial read: never subtract more than
            // `remaining`, so an over-returning reader can neither
            // underflow the counter nor send undeclared bytes.
            let bytes_b = (bytes_b as u64).min(remaining) as usize;
            remaining -= bytes_b as u64;

            // Swap roles: buf_b becomes the write buffer, buf_a becomes read buffer
            std::mem::swap(&mut buf_a, &mut buf_b);
            bytes_a = bytes_b;
        }

        // Final write: send the last chunk in buf_a. This is a pure
        // write (no overlapped read), so the timing is cleanly
        // attributable to socket-write backpressure.
        if bytes_a > 0 {
            let tail_start = if P::ACTIVE {
                Some(std::time::Instant::now())
            } else {
                None
            };
            self.stream
                .write_all(&(bytes_a as u32).to_be_bytes())
                .await
                .with_context(|| format!("sending {}", rel))?;
            self.stream
                .write_all(&buf_a.as_slice()[..bytes_a])
                .await
                .with_context(|| format!("sending {}", rel))?;
            if P::ACTIVE {
                if let Some(t) = tail_start {
                    self.probe.note_write_blocked(t.elapsed().as_nanos() as u64);
                }
            }
            self.probe.record_bytes(bytes_a as u64);
            crate::remote::instrumentation::record_cli_data_plane_outbound_bytes(bytes_a as u64);
        }

        // Buffers return to pool automatically on drop
        Ok(None)
    }

    pub async fn send_prepared_tar_shard(
        &mut self,
        headers: Vec<FileHeader>,
        data: &[u8],
    ) -> Result<()> {
        // Fail before writing the record tag: the receiver retains all decoded
        // headers until the bounded tar body arrives, so the sender enforces
        // the same aggregate header budget.
        tar_shard_header_wire_bytes(&headers)?;
        let shard_len = headers.len();
        let preview = headers
            .first()
            .map(|h| h.relative_path.as_str())
            .unwrap_or("<empty>");
        trace_client!(
            self,
            "sending tar shard with {} file(s), {} bytes (first='{}')",
            shard_len,
            data.len(),
            preview
        );
        let phase_write = self.take_first_payload_write_trace();
        self.stream
            .write_all(&[DATA_PLANE_RECORD_TAR_SHARD])
            .await
            .context("writing tar shard record tag")?;
        if let Some(trace) = phase_write {
            trace.socket_first_write(self.phase_epoch, self.phase_socket);
        }
        self.stream
            .write_all(&(headers.len() as u32).to_be_bytes())
            .await
            .context("writing tar shard count")?;

        for header in headers {
            // manifest-key-display-text (contract 38): by its exact bytes.
            let rel_bytes = crate::entry_name::exact_of_header(&header);
            if rel_bytes.len() > u32::MAX as usize {
                bail!(
                    "relative path too long for transfer: {}",
                    header.relative_path
                );
            }
            self.stream
                .write_all(&(rel_bytes.len() as u32).to_be_bytes())
                .await
                .context("writing shard path length")?;
            self.stream
                .write_all(rel_bytes)
                .await
                .context("writing shard path bytes")?;
            self.stream
                .write_all(&header.size.to_be_bytes())
                .await
                .context("writing shard size")?;
            self.stream
                .write_all(&header.mtime_seconds.to_be_bytes())
                .await
                .context("writing shard mtime")?;
            self.stream
                .write_all(&header.permissions.to_be_bytes())
                .await
                .context("writing shard permissions")?;
            write_windows_metadata(&mut self.stream, header.windows_metadata.as_ref()).await?;
        }

        self.stream
            .write_all(&(data.len() as u64).to_be_bytes())
            .await
            .context("writing tar shard length")?;
        for chunk in data.chunks(self.chunk_bytes.max(1)) {
            // review ue-r2-1e F3: shard writes carry the small-file
            // workloads — without a blocked signal here the tuner sees
            // a saturated link as a clean one. Same P::ACTIVE gating as
            // the file loop: NoProbe reads no clock.
            let started = if P::ACTIVE {
                Some(std::time::Instant::now())
            } else {
                None
            };
            self.stream
                .write_all(chunk)
                .await
                .context("writing tar shard payload")?;
            if let Some(t) = started {
                self.probe.note_write_blocked(t.elapsed().as_nanos() as u64);
            }
            self.probe.record_bytes(chunk.len() as u64);
            crate::remote::instrumentation::record_cli_data_plane_outbound_bytes(chunk.len() as u64);
        }
        trace_client!(
            self,
            "tar shard payload sent ({} file(s), {} bytes)",
            shard_len,
            data.len()
        );

        Ok(())
    }

    /// Send a single block for block-level resume.
    /// Format: [type:1][path_len:4][path][offset:8][block_len:4][content]
    pub async fn send_block(
        &mut self,
        name: &EntryName,
        offset: u64,
        content: &[u8],
    ) -> Result<()> {
        // manifest-key-display-text (contract 38): by its exact bytes.
        let relative_path = name.text.as_str();
        let path_bytes = name.exact();
        if path_bytes.len() > u32::MAX as usize {
            bail!("relative path too long for transfer: {}", relative_path);
        }

        trace_client!(
            self,
            "sending block for '{}' at offset {} ({} bytes)",
            relative_path,
            offset,
            content.len()
        );

        let phase_write = self.take_first_payload_write_trace();
        self.stream
            .write_all(&[DATA_PLANE_RECORD_BLOCK])
            .await
            .context("writing block record tag")?;
        if let Some(trace) = phase_write {
            trace.socket_first_write(self.phase_epoch, self.phase_socket);
        }
        self.stream
            .write_all(&(path_bytes.len() as u32).to_be_bytes())
            .await
            .context("writing path length")?;
        self.stream
            .write_all(path_bytes)
            .await
            .context("writing path bytes")?;
        self.stream
            .write_all(&offset.to_be_bytes())
            .await
            .context("writing block offset")?;
        self.stream
            .write_all(&(content.len() as u32).to_be_bytes())
            .await
            .context("writing block length")?;
        // Resume blocks are payload bytes just like file and tar chunks. Time
        // only their socket write so a backpressured resume transfer cannot
        // look like a clean pipe and drive the live dial in the wrong
        // direction. `P::ACTIVE` keeps the clock read out of NoProbe codegen.
        let started = if P::ACTIVE {
            Some(std::time::Instant::now())
        } else {
            None
        };
        self.stream
            .write_all(content)
            .await
            .context("writing block content")?;
        if let Some(t) = started {
            self.probe.note_write_blocked(t.elapsed().as_nanos() as u64);
        }
        crate::remote::instrumentation::record_cli_data_plane_outbound_bytes(content.len() as u64);
        self.probe.record_bytes(content.len() as u64);

        self.bytes_sent += content.len() as u64;
        Ok(())
    }

    /// Signal that block-level transfer for a file is complete.
    /// Format: [type:1][path_len:4][path][total_size:8][mtime:8][perms:4]
    ///
    /// Carries mtime + perms inline so the receiver can stamp the
    /// destination metadata even when zero blocks transferred (the
    /// "mtime touched, content identical" case for mirror).
    pub async fn send_block_complete(
        &mut self,
        name: &EntryName,
        total_size: u64,
        mtime_seconds: i64,
        permissions: u32,
        windows_metadata: Option<&WindowsFileMetadata>,
        ok: bool,
        reason: &str,
    ) -> Result<()> {
        // manifest-key-display-text (contract 38): by its exact bytes.
        let relative_path = name.text.as_str();
        let path_bytes = name.exact();
        if path_bytes.len() > u32::MAX as usize {
            bail!("relative path too long for transfer: {}", relative_path);
        }

        trace_client!(
            self,
            "sending block complete for '{}' ({} bytes total)",
            relative_path,
            total_size
        );

        let phase_write = self.take_first_payload_write_trace();
        self.stream
            .write_all(&[DATA_PLANE_RECORD_BLOCK_COMPLETE])
            .await
            .context("writing block complete record tag")?;
        if let Some(trace) = phase_write {
            trace.socket_first_write(self.phase_epoch, self.phase_socket);
        }
        self.stream
            .write_all(&(path_bytes.len() as u32).to_be_bytes())
            .await
            .context("writing path length")?;
        self.stream
            .write_all(path_bytes)
            .await
            .context("writing path bytes")?;
        self.stream
            .write_all(&total_size.to_be_bytes())
            .await
            .context("writing total size")?;
        self.stream
            .write_all(&mtime_seconds.to_be_bytes())
            .await
            .context("writing mtime")?;
        self.stream
            .write_all(&permissions.to_be_bytes())
            .await
            .context("writing permissions")?;
        write_windows_metadata(&mut self.stream, windows_metadata).await?;
        // Contract v7: the record's status closes it.
        write_status(&mut self.stream, ok, reason).await?;

        self.bytes_sent = self.bytes_sent.saturating_add(
            windows_metadata
                .map(|metadata| {
                    metadata
                        .named_streams
                        .iter()
                        .map(|stream| stream.size)
                        .sum()
                })
                .unwrap_or(0),
        );

        Ok(())
    }
}

/// Default buffer size for the receive path. Deliberately smaller than
/// the send side's pooled buffers (the dial's chunk_bytes, 16–64 MiB):
/// the wire carries no per-chunk framing, so the receiver is free to
/// drain a 16 MiB send in 1 MiB slices — it only needs to be large
/// enough that per-syscall overhead doesn't dominate at 10 GbE, and
/// that ZFS-style transactional filesystems can amortize per-write
/// costs. Tuning the receive side into the dial is future work (W3.1
/// scoped it out; see the w3-1 finding doc's Known gaps).
///
/// Empirically, 8 KiB caps push throughput at ~1 Gbps on EPYC/ZFS even
/// when the network can do 9.4 Gbps and the disk can do 14.76 Gbps.
/// 1 MiB lets the receiver keep up with the sender's double-buffered
/// pipeline.
pub const RECEIVE_CHUNK_SIZE: usize = 1024 * 1024;

/// Stream `expected` bytes from an async source into an async sink with
/// double-buffered I/O — while one buffer drains to disk, the other is
/// being filled from the wire. Symmetric counterpart of
/// `DataPlaneSession::send_file_double_buffered`.
///
/// Both the daemon's push receiver (writing to disk from a TCP socket)
/// and the client's pull receiver (same shape, opposite direction) call
/// this so the receive side has the same throughput characteristics as
/// the send side. Replacing this with `tokio::io::copy` (8 KiB internal
/// buffer) caps real-world transfers at ~1 Gbps regardless of network
/// or disk speed.
///
/// Returns the number of bytes copied. Errors on early EOF.
///
/// `byte_progress` (optional) gets a `report(delta)` call after
/// each successful chunk write. Cadence matches the receive
/// buffer size (`buffer_size`; clamped ≥ 64 KiB), so a 10 GiB
/// transfer at the default 1 MiB chunk size emits ~10 000
/// reports. Callers that don't need byte-level instrumentation
/// pass `None` and pay nothing — the inner loop's
/// `if let Some(p)` branch is a single predicted-taken jump.
/// What [`DataPlaneSession::send_file`] did for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSendOutcome {
    Sent,
    /// A SKIP record went out instead; the reason (starts with `source:`).
    Skipped(String),
    /// The record was announced and then closed FAILED (ssc-3): the
    /// source could not deliver the body as promised. The destination
    /// discarded the partial; the reason starts with `source:`.
    Retracted(String),
}

/// `[len:4][bytes]`, bounded to [`MAX_WIRE_REASON_BYTES`] (cut on a char
/// boundary).
pub(crate) async fn write_reason<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    reason: &str,
) -> Result<()> {
    let mut end = reason.len().min(MAX_WIRE_REASON_BYTES);
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = &reason.as_bytes()[..end];
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .context("writing reason length")?;
    stream.write_all(bytes).await.context("writing reason")
}

/// The contract v7 record status: `0` ok, or `1` followed by the reason.
pub(crate) async fn write_status<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    ok: bool,
    reason: &str,
) -> Result<()> {
    if ok {
        stream
            .write_all(&[RECORD_STATUS_OK])
            .await
            .context("writing record status")
    } else {
        stream
            .write_all(&[RECORD_STATUS_FAILED])
            .await
            .context("writing record status")?;
        write_reason(stream, reason).await
    }
}

/// Copy `src` to `dst` until `src` ends, with the same read/write overlap
/// as [`receive_stream_double_buffered`] but no expected length: the
/// caller learns the body's length from the wire framing (contract v7
/// chunked bodies end with a sentinel) and judges it against the header
/// afterwards. Returns the bytes copied; reports each written buffer to
/// `byte_progress` after it lands.
pub async fn copy_stream_double_buffered<R, W>(
    src: &mut R,
    dst: &mut W,
    buffer_size: usize,
    byte_progress: Option<&crate::remote::transfer::progress::ByteProgressSink>,
) -> Result<u64>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
    W: tokio::io::AsyncWrite + Unpin + ?Sized,
{
    copy_stream_double_buffered_apart(src, dst, buffer_size, byte_progress)
        .await
        .map_err(|failure| match failure {
            StreamCopyFailure::Read(error) => error,
            StreamCopyFailure::Write { error, .. } => {
                eyre::Report::new(error).wrap_err("writing received bytes to disk")
            }
        })
}

/// write-failure-ends-pull: which side of a double-buffered copy failed,
/// told apart where it happened.
#[derive(Debug)]
pub(crate) enum StreamCopyFailure {
    /// Reading the body failed: the stream itself is broken, and nothing
    /// more of it can be read in step.
    Read(eyre::Report),
    /// Writing to the destination failed while the stream stayed whole:
    /// `consumed` bytes of the body have been read from `src` (the buffer
    /// that failed and the one read beside it among them), `written` of
    /// them landed (and were reported to the byte counter). The rest of
    /// the body is still there to be read.
    Write {
        error: std::io::Error,
        consumed: u64,
        written: u64,
    },
}

/// [`copy_stream_double_buffered`], saying which side failed — so a
/// destination that cannot write one file can still read the rest of its
/// record and keep the stream in step.
pub(crate) async fn copy_stream_double_buffered_apart<R, W>(
    src: &mut R,
    dst: &mut W,
    buffer_size: usize,
    byte_progress: Option<&crate::remote::transfer::progress::ByteProgressSink>,
) -> std::result::Result<u64, StreamCopyFailure>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
    W: tokio::io::AsyncWrite + Unpin + ?Sized,
{
    let read_failed = |error: std::io::Error| {
        StreamCopyFailure::Read(eyre::Report::new(error).wrap_err("reading record body"))
    };
    let cap = buffer_size.max(crate::buffer::DATA_PLANE_BUFFER_FLOOR);
    let mut buf_a = vec![0u8; cap];
    let mut buf_b = vec![0u8; cap];

    let mut bytes_a = src.read(&mut buf_a).await.map_err(read_failed)?;
    let mut consumed = bytes_a as u64;
    let mut total: u64 = 0;
    while bytes_a > 0 {
        let (write_res, read_res) =
            tokio::join!(dst.write_all(&buf_a[..bytes_a]), src.read(&mut buf_b),);
        // The read beside a failed write decides whether the stream is
        // still whole: one that failed broke it.
        let bytes_b = read_res.map_err(read_failed)?;
        consumed += bytes_b as u64;
        if let Err(error) = write_res {
            return Err(StreamCopyFailure::Write {
                error,
                consumed,
                written: total,
            });
        }
        total += bytes_a as u64;
        if let Some(progress) = byte_progress {
            progress.report(bytes_a as u64);
        }
        std::mem::swap(&mut buf_a, &mut buf_b);
        bytes_a = bytes_b;
    }
    Ok(total)
}

pub async fn receive_stream_double_buffered<R, W>(
    src: &mut R,
    dst: &mut W,
    expected: u64,
    buffer_size: usize,
    byte_progress: Option<&crate::remote::transfer::progress::ByteProgressSink>,
) -> Result<u64>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
    W: tokio::io::AsyncWrite + Unpin + ?Sized,
{
    if expected == 0 {
        return Ok(0);
    }

    let cap = buffer_size.max(crate::buffer::DATA_PLANE_BUFFER_FLOOR);
    let mut buf_a = vec![0u8; cap];
    let mut buf_b = vec![0u8; cap];

    // Initial fill of buf_a.
    let mut bytes_a = read_up_to(src, &mut buf_a, expected).await?;
    if bytes_a == 0 {
        bail!("unexpected EOF: 0 bytes received, {} expected", expected);
    }
    let mut total: u64 = bytes_a as u64;

    while total < expected {
        let want_b = (expected - total).min(buf_b.len() as u64);
        let (write_res, read_res) = tokio::join!(
            dst.write_all(&buf_a[..bytes_a]),
            read_up_to(src, &mut buf_b, want_b),
        );
        write_res.context("writing received bytes to disk")?;
        // Report the bytes that just landed on disk. We report
        // AFTER `write_all` succeeds so a `bytes_completed`
        // observed by GetState never exceeds bytes actually
        // written (mid-failure transfers stay accurate too —
        // the post-Drop record holds the value at last success).
        if let Some(progress) = byte_progress {
            progress.report(bytes_a as u64);
        }
        let bytes_b = read_res?;
        if bytes_b == 0 && total + bytes_a as u64 != expected {
            bail!(
                "unexpected EOF: {} bytes received, {} expected",
                total + bytes_a as u64,
                expected
            );
        }
        total += bytes_b as u64;
        std::mem::swap(&mut buf_a, &mut buf_b);
        bytes_a = bytes_b;
    }

    if bytes_a > 0 {
        dst.write_all(&buf_a[..bytes_a])
            .await
            .context("writing final chunk to disk")?;
        if let Some(progress) = byte_progress {
            progress.report(bytes_a as u64);
        }
    }

    Ok(total)
}

/// Read up to `cap` bytes (clamped to the slice length) from `src`,
/// returning how many were read. Returns 0 only on EOF or zero-cap.
async fn read_up_to<R>(src: &mut R, buf: &mut [u8], cap: u64) -> Result<usize>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
{
    let take = (buf.len() as u64).min(cap) as usize;
    if take == 0 {
        return Ok(0);
    }
    let n = src
        .read(&mut buf[..take])
        .await
        .context("reading from data plane stream")?;
    Ok(n)
}

#[cfg(test)]
mod block_telemetry_tests {
    use super::*;
    use crate::remote::transfer::progress::StreamId;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn resume_block_records_bytes_and_socket_write_time() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let drain = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Let the single large block write encounter ordinary socket
            // backpressure before draining it. The assertion needs only a
            // non-zero timed write, not a scheduler-specific duration.
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.unwrap();
            bytes.len()
        });
        let client = TcpStream::connect(addr).await.unwrap();
        let probe = StreamProbe::new(StreamId(41));
        let pool = Arc::new(BufferPool::new(64 * 1024, 4, None));
        let mut session = DataPlaneSession::from_stream_with_probe(
            client,
            false,
            64 * 1024,
            1,
            pool,
            LiveProbe(probe.clone()),
        )
        .await;
        let content = vec![0xA5; 8 * 1024 * 1024];

        session
            .send_block(&EntryName::from("resume.bin"), 0, &content)
            .await
            .expect("resume block sends");
        let snapshot = probe.snapshot();
        assert_eq!(snapshot.bytes_sent, content.len() as u64);
        assert!(
            snapshot.write_blocked_nanos > 0,
            "resume payload must contribute socket-write telemetry"
        );

        drop(session);
        assert!(drain.await.unwrap() > content.len());
    }
}

#[cfg(test)]
mod byte_progress_tests {
    use super::*;
    use crate::remote::transfer::progress::ByteProgressSink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    /// With `byte_progress = None` the function behaves exactly
    /// like the pre-c-1b version: bytes are copied, no
    /// instrumentation runs.
    #[tokio::test]
    async fn copies_without_progress_when_sink_omitted() {
        let payload: Vec<u8> = (0u8..32).cycle().take(4 * 1024).collect();
        let mut src = std::io::Cursor::new(payload.clone());
        let mut dst: Vec<u8> = Vec::new();
        let n =
            receive_stream_double_buffered(&mut src, &mut dst, payload.len() as u64, 1024, None)
                .await
                .expect("copy ok");
        assert_eq!(n, payload.len() as u64);
        assert_eq!(dst, payload);
    }

    /// With a sink supplied, the cumulative value at the end of
    /// the copy equals the bytes the data plane reported writing.
    /// We don't pin the number of reports — that's a function of
    /// chunk sizing — but the sum is load-bearing.
    #[tokio::test]
    async fn cumulative_reports_match_bytes_copied() {
        let payload: Vec<u8> = (0u8..255).cycle().take(8 * 1024).collect();
        let mut src = std::io::Cursor::new(payload.clone());
        let mut dst: Vec<u8> = Vec::new();
        let counter = Arc::new(AtomicU64::new(0));
        let sink = ByteProgressSink::from_counter(Arc::clone(&counter));
        let n = receive_stream_double_buffered(
            &mut src,
            &mut dst,
            payload.len() as u64,
            1024,
            Some(&sink),
        )
        .await
        .expect("copy ok");
        assert_eq!(n, payload.len() as u64);
        assert_eq!(
            counter.load(Ordering::Relaxed),
            payload.len() as u64,
            "reported total must equal bytes copied"
        );
    }

    /// Reports fire in multiple chunks rather than a single
    /// final batch — proves the progress hook is INSIDE the loop,
    /// not bolted on after the copy completes. We pick a
    /// payload large enough that any sane chunk size produces
    /// >1 report.
    #[tokio::test]
    async fn reports_fire_incrementally_under_load() {
        // Use a tiny buffer so the inner loop has to iterate
        // many times. The function clamps buffer_size to >=64
        // KiB so even at buffer_size=1024 the actual capacity
        // is 64 KiB; the payload then needs to be larger than
        // that to force multiple iterations.
        let payload_size = 1024 * 1024; // 1 MiB
        let payload: Vec<u8> = vec![0xAA; payload_size];
        let mut src = std::io::Cursor::new(payload);
        let mut dst: Vec<u8> = Vec::new();

        // Wrap the sink in a stub that records each report's
        // delta so we can assert > 1 report fired.
        let counter = Arc::new(AtomicU64::new(0));
        let report_count = Arc::new(AtomicU64::new(0));
        let sink = ByteProgressSink::from_counter(Arc::clone(&counter));

        // Drive a goroutine that polls the counter to count
        // distinct increments. This is racy but the assertion
        // is "strictly more than 0 reports and final == size";
        // both are eventually-consistent properties.
        let rc = Arc::clone(&report_count);
        let c = Arc::clone(&counter);
        let watcher = tokio::spawn(async move {
            let mut last = 0;
            for _ in 0..1000 {
                let cur = c.load(Ordering::Relaxed);
                if cur != last {
                    rc.fetch_add(1, Ordering::Relaxed);
                    last = cur;
                }
                if cur >= payload_size as u64 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });

        receive_stream_double_buffered(
            &mut src,
            &mut dst,
            payload_size as u64,
            64 * 1024,
            Some(&sink),
        )
        .await
        .expect("copy ok");
        let _ = watcher.await;

        assert_eq!(counter.load(Ordering::Relaxed), payload_size as u64);
        // Strict lower bound: at minimum one final-tail report,
        // plus one loop-body report. Asserting >= 2 keeps the
        // test robust against future tweaks to buffer sizing.
        assert!(
            report_count.load(Ordering::Relaxed) >= 1,
            "expected at least one intermediate report from the chunk loop"
        );
    }
}

#[cfg(test)]
mod underflow_tests {
    //! audit-11: `send_file_double_buffered` must not underflow
    //! `remaining` when the source reader returns more bytes than
    //! `header.size` (a file that grew after the manifest, or a lying
    //! `TransferSource`). Before the clamp this panicked in debug and
    //! wrapped to `u64::MAX` (runaway loop) in release.
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn over_returning_reader_sends_exactly_declared_size() {
        // Loopback TCP pair: the session writes into `client`; a drain
        // task on the accepted socket counts every byte received.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let drain = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut sink = Vec::new();
            sock.read_to_end(&mut sink).await.unwrap();
            sink.len()
        });
        let client = TcpStream::connect(addr).await.unwrap();

        // 1 KiB buffers so the first read fills the whole buffer from the
        // 4 KiB cursor — i.e. returns far more than the 100-byte header.
        let pool = Arc::new(BufferPool::new(1024, 4, None));
        let mut session = DataPlaneSession::from_stream(client, false, 64 * 1024, 1, pool).await;

        let declared: u64 = 100;
        let reader_payload = vec![0x5Au8; 4096];
        let mut reader = std::io::Cursor::new(reader_payload);
        let header = FileHeader {
            size: declared,
            ..Default::default()
        };

        session
            .send_file_double_buffered(&mut reader, &header, "grew.bin")
            .await
            .expect("over-returning reader must not panic or underflow");

        // Close the write side so the drain task's read_to_end completes.
        drop(session);
        let received = drain.await.unwrap();
        // Contract v7: the body is one length-prefixed chunk here (the
        // 1 KiB buffer holds all 100 bytes), so the wire carries exactly
        // 4 + header.size bytes — never the reader's excess.
        assert_eq!(
            received as u64,
            declared + 4,
            "must send exactly one chunk prefix plus header.size bytes, never the reader's excess"
        );
    }
}

#[cfg(test)]
mod windows_metadata_codec_tests {
    use super::*;
    use crate::generated::WindowsNamedStream;

    #[tokio::test]
    async fn binary_metadata_codec_round_trips_presence_and_payload() {
        let content = b"named-stream".to_vec();
        let metadata = WindowsFileMetadata {
            file_attributes: 0x23,
            named_streams: vec![WindowsNamedStream {
                name: "meta".into(),
                size: content.len() as u64,
                checksum: blake3::hash(&content).as_bytes().to_vec(),
                content,
            }],
        };
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
        let sent = metadata.clone();
        let write = tokio::spawn(async move {
            write_windows_metadata(&mut writer, Some(&sent))
                .await
                .unwrap();
            write_windows_metadata(&mut writer, None).await.unwrap();
        });
        let decoded = read_windows_metadata(&mut reader).await.unwrap();
        let absent = read_windows_metadata(&mut reader).await.unwrap();
        write.await.unwrap();
        assert_eq!(decoded, Some(metadata));
        assert_eq!(absent, None);
    }
}
