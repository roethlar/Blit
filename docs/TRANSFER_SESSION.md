# TransferSession wire + session contract (otp-1)

**Status**: Active (contract; the session is the ONLY remote transfer
path since cutover, otp-10c-2)
**Contract version**: 42 (v42 = a source typed as a link is the link itself:
no new field — `SessionOpen.path` naming a link with no `/` after it is the
link, the session's one entry under the empty name, read by its name in the
directory that holds it and never followed, and the destination makes it as
its root; a peer of 41 would follow it;
v41 = links are carried as links: a link below a
Unix source is a manifest entry of kind `MANIFEST_ENTRY_KIND_LINK` that
holds its target's bytes (`FileHeader.link`) and has no payload; the
destination makes each once every payload has landed, in the directory
that holds it beneath the root it holds, never following it, fails one it
does not make in a kind of its own (`FileFailure.link_failure`), says each
failed path's kind (`TransferSummary.failed_paths_kind`, which replaces
`failed_paths_directory`) and counts what it made (`links_made`);
v40 = what is not carried is counted, said and
protecting: after its last manifest entry and before `ManifestComplete`, on
every session, the source sends every entry its walk met below its root and
did not carry that the run selects by name — a link, a FIFO, a socket, a
device — by its exact name and kind (`ManifestNotCarried`, frame 24), in as
many frames as it takes, each bounded, and on a mirror every directory it
has and did not carry (`kept_directories`); the destination counts them by
kind (`TransferSummary.not_carried`, with a bounded sample of names) and a
mirror deletes nothing standing at such a name, nor a directory the source
has for being empty; v39 = directories are carried: `FileHeader.kind`
says what an entry is — a file, what an entry without it means, or a
directory, which has no payload — and the source's manifest names every
directory it carries, each after what is beneath it, the source's own root
last as the directory of the empty path; the destination makes each beneath
the root it holds once the whole manifest is in, fails one where something
else stands (`FileFailure.entry_kind`) and says which failed paths are a
directory's (`TransferSummary.failed_paths_directory`), for a retry to ask
for them again as directories (`FilterSpec.files_from_directories`), and
counts what it made (`TransferSummary.directories_made`; `source_empty` says
the manifest named nothing but the root); v38 = an entry is known by its
exact name — its
text, and its bytes where its name is not text — from manifest to summary:
two names that show as one text are two entries; `NeedEntry`, `BlockHashList`,
`ResumeWindowRequest`, `BlockTransfer` and `BlockTransferComplete` carry
`raw_relative_path`, every data-plane record names its entry by its exact
bytes, and the summaries carry `removed_incomplete_raw`; v37 = a resume's comparing is bounded: the
destination's hashes of what stands at a resumed file's name come a window
at a time — the first with the need, each later one only when the source
asks (`ResumeWindowRequest`) — and the source stops where a window shows the
partial is not the file's and sends the rest whole; and the same raise marks
what changed after 36 was set — a failed entry's place recorded as a session
ends and a retry held to it (`failed_paths_place`, `FilterSpec.retry_places`),
the summary's budgets, the rooted read and the writers' refusals — named
where the number is defined; v36 = one destination file is never accounted to
two source names: a second name that meets a file the run has vouched for
fails in a kind of its own that carries both names (`FileFailure.same_file`
and the summaries' `clashes`); and the same raise marks what changed after
35 was set — the retry's unread targets and the daemon-to-daemon failure's
kind as fields, and the rules of `rm`, `find -delete`, `move` and `mirror`
named where the number is defined; v35 = what the default comparison means: a
destination file is up to date only at the source's size and whole second,
and one of another time, newer as well as older, is copied; a time before
1970 travels and is stamped as itself; and beside it a move's removal takes
a directory only where the destination has it, and a scan reports every
entry it could not read — no message changed; v34 = `Rm` and `FindPaths` follow links within the
module as the local commands do, and a move removes a directory only if it
read it — no message changed; v30 to v33 are told where the number is
defined; v29 = a move's account holds each file as the file it
was, is of the path its session read, and answers a removal only once the
destination's summary has reached the source — no message changed; v28 =
`Ls` replaces `List`: a listing that says what its path is; v27 = `FindPaths` carries `-size`, `-mtime` and
`-delete`; v16 to v26 are told one by one where the number is defined,
`CONTRACT_VERSION` in `crates/blit-core/src/transfer_session/mod.rs`, and
this header had stopped at 15; v15 = the search request `FindPaths`, which carries
`find`'s tests and compares the contract itself; v14 = the removal request
`Rm`, which names a recursive removal, likewise; v13 = the utility
requests `Du` and `Df`, likewise; v12 = a listed name travels as its components joined
by `/`; the lines of a list that name nothing travel apart,
`FilterSpec.files_from_unnamed`; v11 = under a list of exact names a
mirror deletes no directory the list does not name — a rule, no field;
v10 = a list of
exact names in force though it holds no name,
`FilterSpec.files_from_set`; v9 = the case mode in the
open's filter, `FilterSpec.ignore_case`; v8 = `ManifestPruned`, the paths a filtered
mirror's source pruned; v7 = source-side per-file containment, run identity,
exact failure and leftover sets, raw name bytes; v6 = `TransferSummary`
per-file failure report, v5 = cross-platform Windows metadata policy,
v4 = Windows file attributes + named `$DATA` streams)
**Created**: 2026-07-05
**Plan**: `docs/plan/ONE_TRANSFER_PATH.md` (Active, D-2026-07-05-4)
**Decision refs**: D-2026-07-05-1 (one path), D-2026-08-18-2
(contract version is the gate; supersedes D-2026-07-05-2's same-build
rule), D-2026-06-20-1/-2 (bounded-unilateral dial)

This document is the authoritative contract for the single `Transfer`
RPC — the only byte-moving RPC since cutover (`Push` and `PullSync`
were deleted whole at otp-10c-2). Proto truth lives in
`crates/blit-core/proto/blit.proto` under "ONE_TRANSFER_PATH unified session"; this
doc explains the state machine the proto cannot.

## Invariants

1. **One vocabulary, role-tagged.** Both wire directions carry the
   same frame type (`TransferFrame`). Which frames an end may send is
   determined by its ROLE (SOURCE or DESTINATION), never by whether
   it is the gRPC client or server. This is the structural form of
   the owner's invariant: there is no push-shaped or pull-shaped
   message set to diverge.
2. **Same contract version only (D-2026-08-18-2, superseding
   D-2026-07-05-2's same-build rule).** The first frame each way is
   `SessionHello{build_id, contract_version}`. Both ends compare
   `contract_version` for EXACT equality; a mismatch →
   `SessionError{BUILD_MISMATCH}` naming both versions and both build
   ids, then stream close. The fault keeps the `BUILD_MISMATCH` wire
   tag (tags are on the wire; enum names are not). `build_id` differences
   alone do NOT refuse: two builds speaking the same protocol version
   cooperate. No negotiate-down, no advisory fields, no
   feature-capability bits — a matched contract version implies the
   same wire features, which makes the corollary load-bearing: any
   wire-shape or wire-behavior change bumps `contract_version` in the
   same commit — once that contract has shipped in a release. An
   unreleased contract may take further wire changes without a bump,
   since no shipped peer can hold the earlier shape (contract 7 gained
   `SessionOpen.run_id`/`attempt`, `FileFailure.raw_relative_path` and
   `TransferSummary` fields 10–14 after its first commit; no release
   carried an earlier 7). `build_id` = `<crate version>+<git commit hash>`
   composed at compile time, carried for diagnosis only: it labels the
   two ends in faults and diagnostics. A dirty tree composes
   `<sha>.dirty.<content hash>` and a build without git identity
   composes `unknown.<per-compilation entropy>`, so the label stays
   specific even though it no longer gates.
3. **Roles.** The initiator (the end that opened the RPC — a CLI
   client, or a daemon acting as delegated initiator) declares in
   `SessionOpen` whether it is SOURCE or DESTINATION; the responder
   (always a daemon) takes the other role. All four
   initiator/role combinations run the identical state machine.
4. **Diff owner = DESTINATION, always.** SOURCE streams its manifest
   from live enumeration (immediate start — no buffered-enumeration
   phase in any direction). DESTINATION diffs incrementally against
   its own filesystem and streams need batches back. DESTINATION is
   authoritative for what it has; SOURCE is authoritative for what
   exists to send.
5. **Dial contract carries (D-2026-06-20-1/-2).** The byte RECEIVER
   (whichever end holds DESTINATION) advertises its
   `CapacityProfile` at session open — in `SessionOpen` when the
   initiator is DESTINATION, in `SessionAccept` when the responder
   is. The byte SENDER (SOURCE) owns the live dial bounded by that
   profile. Absent/0 profile fields mean "unknown hardware value" —
   conservative defaults, never unlimited, and NEVER "old peer"
   (there are no old peers).
6. **One live stream policy.** The data plane opens at a conservative
   receiver-bounded floor. SOURCE is the sole resize controller in every
   session and adjusts stream count upward or downward from measured
   per-stream send telemetry. Workload file/byte totals do not select a
   terminal worker count. The DESTINATION's advertised capacity is a
   safety ceiling, not a target.
7. **Carrier-independent Windows metadata (introduced in contract v4).** A Windows SOURCE
   describes the settable file attributes and every named `$DATA` stream in
   `FileHeader.windows_metadata`; it does so for every regular file, including
   a file with no named streams. The manifest carries stream descriptors and
   hashes but no stream content. A granted file, tar-shard, or resume payload
   carries the same descriptors plus the complete named-stream content. The
   DESTINATION validates payload metadata against the retained manifest header
   and applies it only after the unnamed file data has landed. Local and remote
   carriers use the same representation and validation; planner choice cannot
   change fidelity.

`docs/plan/LIVE_DIAL_TUNING.md` is the implementation and evidence record for
invariant 6. Its ldt-2 cutover removed sf-2's static shape target and made the
same SOURCE-owned ADD/REMOVE controller operational in both socket layouts.

## Phase state machine

```
INITIATOR                                RESPONDER
  |-- SessionHello ----------------------->|   (phase: HELLO)
  |<------------------------ SessionHello--|
  |     both verify contract_version exact match; mismatch => SessionError + close
  |-- SessionOpen ------------------------>|   (phase: OPEN)
  |<---------------------- SessionAccept --|
  |     responder validates module/path/read-only/gate here;
  |     refusal is a SessionError, never a silent close
  |                                        |
  |==== from here the lanes are ROLES, not initiator/responder ====|
  |  (whichever end holds SOURCE sends source-lane frames,          |
  |   regardless of which end opened the RPC)                       |
  |                                                                 |
  |  SOURCE streams:  ManifestEntry* ManifestPruned*               |
  |                   ManifestNotCarried* ManifestComplete         |
  |  DEST streams:    NeedBatch* ... NeedComplete                  |
  |  SOURCE TCP data-plane payload may overlap the still-open      |
  |  manifest after its matching NeedBatch; in-stream payload      |
  |  starts only after ManifestComplete.                           |
  |  SOURCE resize:   ResizeRequest -> DEST ResizeAck (per epoch)  |
  |                                                                 |
  |  resume exception (RELIABLE): a NeedBatch entry flagged         |
  |  `resume=true` is followed by the FIRST WINDOW of DEST's        |
  |  BlockHashList for that file BEFORE SOURCE may send any byte    |
  |  of it; each later window only on SOURCE's                      |
  |  ResumeWindowRequest (blocks 0: stop, the rest goes whole).     |
  |  A partial that changed between windows withdraws its           |
  |  hashes and is sent whole (contract v37).                       |
  |                                                                 |
  |  mirror: DEST computes deletions LOCALLY from the completed     |
  |  source manifest (filter-scoped, scan-complete-guarded) and     |
  |  executes them itself. No delete list crosses the wire.         |
  |                                                                 |
  |  CLOSING (role-directed, both initiator layouts):               |
  |    SOURCE -> DEST:  SourceDone (all requested payloads flushed) |
  |    DEST -> SOURCE:  TransferSummary (DEST is the scorer)        |
  |  then the INITIATOR closes the RPC stream.                      |
```

- Phase violations (a frame arriving in a phase where its role may
  not send it) are `SessionError{PROTOCOL_VIOLATION}` + close —
  fail-fast, no tolerant parsing.
- `NeedComplete` is DESTINATION's promise that no further need
  batches follow (SOURCE may finish after flushing what was asked).
  It may be sent only after BOTH: the source's `ManifestComplete`
  has been received AND the destination has finished diffing every
  received manifest entry. Mirror deletions additionally require the
  scan-complete guard, as above.
- **TCP scan/transfer overlap:** for an ordinary copy that does not require a
  complete scan, SOURCE may queue a need-authorized TCP payload while later
  manifest entries are still being enumerated. The data sockets are a separate
  authenticated lane, and DESTINATION inserts every requested path into its
  outstanding set before sending the corresponding `NeedBatch`, so the same
  strict need-list claim still gates every early payload. Mirror and
  `require_complete_scan` operations retain the stronger pre-write refusal:
  they do not queue payload until `ManifestComplete{scan_complete=true}` has
  passed. `NeedComplete`, `SourceDone`, final outstanding-set validation, and
  mirror deletion ordering are unchanged. This is an ordering correction, not
  a new frame or a mixed-contract compatibility surface; exact
  contract-version matching is still mandatory.
- **Flow control is the transport's, deliberately:** manifest, need,
  and in-stream payload frames ride gRPC/HTTP-2 stream flow control;
  each end holds only bounded internal queues (the engine's existing
  batching — 128-entry manifest check chunks, need-list batcher).
  Nothing in the contract requires unbounded buffering of the peer's
  stream, and implementations must not introduce it.
- `TransferSummary` always travels DESTINATION → SOURCE (the end
  that wrote bytes and executed deletes is the end that can attest
  to them), then the initiator surfaces it to the operator. Contract
  v6 adds the per-file failure report to it (below): the destination
  is the scorer for what did NOT land, too.

`ManifestComplete` also carries `scan_failures` (v7, cr-ssc6-1): for a
`files_from`-scoped scan — a retry pass — every requested path the walk did
not enumerate, as a `FileFailure` (`source: missing at retry …` or
`source: unreadable at retry: …`), bounded like the summary's failed-path
list with `scan_failures_dropped` counting the overflow. The DESTINATION
records each through `record_failure` before the diff, so a retry pass can
never silently drop a file it was asked to re-land.

In contract v8, a SOURCE mirroring a filtered subset sends
`ManifestPruned` frames after enumeration and before `ManifestComplete`.
Each frame carries paths its excludes pruned, batched below 1 MiB per
frame. The DESTINATION resolves each path through its own filesystem
names and keeps that entry, its subtree and its ancestors out of mirror
deletions. A frame after `ManifestComplete`, or in a session other than a
filtered-subset mirror, is a protocol violation. No delete list crosses
the wire; these paths identify entries to keep.

In contract v9, the open's `FilterSpec` carries the run's case mode,
`ignore_case`. Unset, every `include` and `exclude` pattern matches
exactly as written. Set, each literal letter of a pattern matches the
letters that share its Unicode simple case fold, on the SOURCE's walk and
in the DESTINATION's deletion scope alike; `?` and a bracket class match
one byte in both modes, and the `files_from` list is never read this way.
The patterns travel as typed; each end widens them itself. Both ends
validate the filter at OPEN in the mode it carries — a pattern that
cannot be compiled so, or a bracket class holding a character beyond
ASCII, is a protocol violation there, before a file is read or a name
deleted. The bump is what keeps an older peer out: it would ignore the
field, read the patterns exactly and, on a mirror, delete what the
initiator was told to keep.

A session whose filter holds a list of NAMES — a `FilterSpec` holding a list
with `files_from_exact` false — is refused at OPEN, on either role, as a
`PROTOCOL_VIOLATION`; so is a delegated request holding one, before either
daemon is contacted, and a client's push and pull refuse one before they
connect. A retry's exact paths (`files_from_exact` true) are the only list a
session takes: a list is resolved into a saved job's entries between two
local paths, and a daemon does not resolve one yet. No version was raised.

In contract v10, `FilterSpec.files_from_set` says a list of exact names is
in force whatever it holds. `files_from` and `files_from_raw` cannot say so
for a list with no name in it — empty and absent are one encoding — and a
peer that read "no list" applied the patterns the list overrides. With the
field set and both lists empty, nothing passes. The field has a contract
of its own because a contract-9 peer discards it: the request that names a
daemon-to-daemon transfer carries it under spec version 5 for the same
reason.

Contract v11 changes a rule and no field: with a list of exact names in
force (`files_from_set`), the DESTINATION's delete pass takes a directory
for a candidate only when the list names it. Before, every directory its
walk admitted was one, and an empty directory nobody listed was removed.
The rule has a contract (and spec version 6) of its own because the end
that plans the deletions depends on the route: two builds that plan them
differently would give one command two results.

Contract v12 changes what a `FilterSpec.files_from` entry is, and adds
`files_from_unnamed`. An entry is a name's components joined by `/`, read
component by component: the receiver refuses one with an empty component,
`.` or `..`, and one whose component cannot be a single name on its host
(one holding `\` on Windows) names no entry there. Before, an entry was
the text the sending host writes a path in, read as the text of a path on
the receiving one — a Windows list's `sub\name.txt` was one name to a
Linux peer. A line of the list that is no relative path of names (`./x`,
`../x`, `/abs`) travels in `files_from_unnamed`, as written: it is matched
against nothing on any host, and the source reports it as a listed name it
did not find, as it always has. Spec version 7 carries the same change to
a daemon-to-daemon request.

## Frame set and field numbers

`rpc Transfer(stream TransferFrame) returns (stream TransferFrame)`

`TransferFrame.frame` oneof (field numbers frozen by this doc):

| # | frame | sender | phase |
|---|-------|--------|-------|
| 1 | `SessionHello` | both, first frame | HELLO |
| 2 | `SessionOpen` | initiator | OPEN |
| 3 | `SessionAccept` | responder | OPEN |
| 4 | `FileHeader manifest_entry` | SOURCE | streaming |
| 5 | `ManifestComplete manifest_complete` | SOURCE | streaming |
| 6 | `NeedBatch need_batch` | DESTINATION | streaming |
| 7 | `NeedComplete need_complete` | DESTINATION | streaming |
| 8 | `BlockHashList block_hashes` | DESTINATION | resume, per flagged file: one window of hashes (`first_block`, `more`, `withdrawn`, `blocks_held`; contract v37), its file by `raw_relative_path` where its name is not text (contract v38) |
| 9 | `FileHeader file_begin` | SOURCE | in-stream carrier |
| 10 | `FileData file_data` | SOURCE | in-stream carrier |
| 11 | `TarShardHeader tar_shard_header` | SOURCE | in-stream carrier |
| 12 | `TarShardChunk tar_shard_chunk` | SOURCE | in-stream carrier |
| 13 | `TarShardComplete tar_shard_complete` | SOURCE | in-stream carrier |
| 14 | `BlockTransfer block` | SOURCE | resume |
| 15 | `BlockTransferComplete block_complete` | SOURCE | resume |
| 16 | `DataPlaneResize resize` | SOURCE | any (post-accept) |
| 17 | `DataPlaneResizeAck resize_ack` | DESTINATION | any (post-accept) |
| 18 | `SourceDone source_done` | SOURCE | closing |
| 19 | `TransferSummary summary` | DESTINATION | closing |
| 20 | `SessionError error` | both | any |
| 21 | `FileFailure file_skipped` | SOURCE | payload phase (contract v7) |
| 22 | `RecordEnd file_end` | SOURCE | in-stream carrier, closes every file record (contract v7) |
| 23 | `ManifestPruned manifest_pruned` | SOURCE | streaming, before `ManifestComplete`; filtered-subset mirror only (contract v8) |
| 24 | `ManifestNotCarried manifest_not_carried` | SOURCE | streaming, before `ManifestComplete`; every session (contract v40) |
| 27 | `ResumeWindowRequest resume_window` | SOURCE | resume, after a `BlockHashList` that says `more`: the next window's blocks, or 0 to stop (contract v37; 25 and 26 are unused) |

Shared messages (`FileHeader`, `FileData`, `TarShard*`,
`BlockTransfer*`, `BlockHashList`, `ManifestComplete`,
`DataPlaneResize`/`Ack`, `FilterSpec`, `ComparisonMode`,
`MirrorMode`, `ResumeSettings`, `CapacityProfile`) are the engine's payload
vocabulary. Contract v4 extends `FileHeader` as specified below. New session
messages (`SessionHello`, `SessionOpen`,
`SessionAccept`, `DataPlaneGrant`, `NeedBatch`/`NeedEntry`,
`NeedComplete`, `SourceDone`, `RecordEnd`, `ManifestPruned`,
`TransferSummary`, `FileFailure`,
`SessionError`) are defined in the proto with their field numbers.

### Source-side per-file containment (contract v7)

Contract v7 (`docs/plan/SOURCE_SIDE_CONTAINMENT.md`, ssc-1,
D-2026-09-29-4) makes a file the SOURCE cannot deliver one file's
failure instead of a session abort, and makes every single-file record
end explicitly. A record is never inferred complete from a byte count
alone.

- **Skip record.** `TransferFrame.file_skipped` (21, a `FileFailure`)
  on the in-stream carrier; on the TCP data plane the `SKIP` record tag
  (`4`): `[tag:1][path_len:4][path][reason_len:4][reason]`. (Since contract
  v38 the `path` of every data-plane record — FILE, SKIP, each member of a
  tar shard, BLOCK, BLOCK_COMPLETE — is the entry's exact name bytes: its
  text's where that is valid UTF-8, its own otherwise.) The SOURCE
  sends one instead of a record when it cannot open a granted file, or
  when the opened handle's size no longer matches the manifest (the
  reason starts with `source:`, e.g. `source: cannot open: …`,
  `source: changed size during transfer (manifest N bytes, now M)`).
  Nothing else about that file goes on the wire. A skip is valid only
  for a need the DESTINATION still holds as Granted; any other state is
  a `PROTOCOL_VIOLATION`.
- **Record terminator.** Every in-stream file record ends with
  `file_end` (22, `RecordEnd{bool ok; string reason}`): `ok` requires
  the record's cumulative `file_data` bytes to equal `FileHeader.size`
  (else violation); `ok = false` is accepted at any byte count, the
  DESTINATION discards what it wrote and reports the file with the
  reason. On the data plane the FILE record body is chunked —
  `repeat{[len:4][bytes]}` ended by `len = 0` — and followed by a status
  byte (`0` ok; `1` failed then `[reason_len:4][reason]`); the receiver
  sums the chunks and applies the same ok-requires-size rule. Chunks
  are bounded (`MAX_FILE_CHUNK_BYTES`, 64 MiB); reasons by the summary's
  per-entry cap (1 KiB).
- **Resume status.** `BlockTransferComplete` gains `ok` (4) and
  `reason` (5); `BLOCK_COMPLETE` on the data plane carries the same
  status byte after its metadata. A failed close leaves the partial
  unstamped (D-2026-07-09-1's re-run resumes it) and reports the file.
  Every v7 sender sets `ok`; the proto3 default is not ok.
- **Need ledger.** The DESTINATION keeps every granted need for the
  whole session in one ledger — `Granted → Active(lane) → Completed |
  Failed` — where a lane is the control stream or one inbound
  data-plane connection (`epoch`, `socket_id`). A skip moves Granted →
  Failed; a `file_begin` / FILE tag moves Granted → Active on its lane;
  the terminator settles the Active record on that same lane from the
  sink's outcome; a resume grant opens on its first block and closes
  from Granted (zero-block record) or from Active on the same lane. A
  block or completion for a record open on another socket, a terminator
  with no open record on its lane, a skip for a non-Granted need, and a
  `SourceDone` with anything still Granted or Active are all
  `PROTOCOL_VIOLATION`s.
- **`FileHeader.raw_relative_path`** (7, `optional bytes`) carries the
  exact source bytes, `/`-separated, of a name with a component that is
  not valid UTF-8 — present only then; `relative_path` is the text shown
  for it. Since contract v38 an entry's IDENTITY everywhere — every map,
  need, record, skip and terminator — is its exact name: `relative_path`
  where `raw_relative_path` is absent, those bytes where it is present;
  two names whose text is one are two entries (D-2026-11-29-1, which
  supersedes D-2026-09-29-3's lossy-text identity). The SOURCE opens
  such a file by the bytes, never by the text. The DESTINATION decides
  once per session whether it can create names from bytes (Linux and the
  other byte-keyed Unix filesystems can; macOS and Windows cannot): a
  capable destination resolves the bytes through the same path-safety
  rules as the text (no `..`, no absolute form, no NUL) and creates the
  real name, so the file converges on re-run; an incapable one records
  the entry at manifest intake as `source: filename is not valid UTF-8;
  the destination cannot store it (rename it to transfer)`, whatever the
  diff would have said, never grants it, and keeps it in the mirror's
  kept set. The manifest is authoritative for the bytes: the DESTINATION
  takes them from the retained grant (each record names its entry by its
  exact bytes, and the destination holds it to the grant of that name). A
  second manifest entry of an exact name already seen is recorded as
  `source: duplicate manifest path (the source named this entry twice)`
  and never granted; the first header wins.
- **Sink lifecycle.** A DESTINATION sink opens one `RecordWriter` per
  single-file record (`begin_record`), appends the body, and finalises it
  only through `commit` (ok terminator) or `abort` (failed terminator or
  drop on cancellation — the partial is removed in place, D-2026-09-29-2:
  no staging files). A contained destination-open failure yields a
  discarding writer (the record's bytes are consumed, the file reported);
  a dry run yields a non-writing one.
- **Retry passes** are the CLI's, not the session's: after a run whose
  main pass recorded failures, the CLI re-scans exactly the failed paths
  and runs further sessions over them (`--retries`, `--retry-wait`;
  `TransferSummary.failed_paths` carries the exact set,
  `failed_paths_truncated` when it did not fit).
- **Exact leftover sets (contract v7, the cr-win-1 rework):**
  `TransferSummary.left_in_place` (10) / `left_in_place_truncated` (11)
  name the failed paths whose failure left this run's own incomplete copy
  at the destination; `removed_incomplete` (12) /
  `removed_incomplete_truncated` (13) those whose incomplete copy the
  session positively removed; `left_in_place_raw` (14) carries
  left-in-place names that are not UTF-8 by their exact bytes, and
  `removed_incomplete_raw` (21, contract v38) the removed ones, in
  `removed_incomplete`'s own budget. Under
  `--ignore-existing` the initiator's retry passes re-send exactly the
  left-in-place set with that flag off, and retry none of the paths they
  cannot classify.
- **Run identity (contract v7, JOB_LOGS jl-2):** `SessionOpen.run_id` (14)
  carries the job ID made where the command was typed, so every machine
  involved logs the run under one ID; `attempt` (15) numbers the session
  within the run from 1 (the main pass, then each retry session). Empty
  and 0 when the initiator made none.
- Source-side failures reach the summary through the same
  `record_failure` chokepoint as destination-side ones: the same cap,
  the same `files_failed`, the same exit-2 semantics. A skipped or
  retracted file is in the manifest, so a mirror never treats its
  destination counterpart as extraneous.

### Directories (contract v39)

`FileHeader.kind` (8, `ManifestEntryKind`): `FILE` (0, and what an entry
without the field means) or `DIRECTORY` (1); 2 is kept for a link. Any other
value — and a directory carrying `windows_metadata` — is a
`PROTOCOL_VIOLATION` at manifest intake. A directory's `size`,
`mtime_seconds` and `permissions` are 0 and mean nothing (no directory's
time or mode is carried); nothing about it is read from its name or its
size.

- The SOURCE puts on its manifest each directory its walk carries, decided
  as the walk leaves it: one something carried lies beneath; one physically
  empty that no exclude took; one a retry's exact list asks for again as a
  directory's entry that failed (`FilterSpec.files_from_directories`, 18, and
  `files_from_directories_raw`, 19, each name also in `files_from` or
  `files_from_raw`; never the empty path, a retry's mark for a source that is
  one file). A list's other names carry no directory: a `--files-from` line
  naming a folder carries none, and the source reports it not found. One that
  could not be read whole is the scan's reported failure and no entry. A
  directory comes after everything beneath it, by its exact name
  (`raw_relative_path` where it is not text); the source's own root, when it
  is a directory and carried, is the directory of the empty path, last. A
  source that is one file has no directory entry.
- A directory is never asked for: the SOURCE keeps it out of what a need may
  name, so a `NeedEntry` for one is a need for no entry it sent — a
  `PROTOCOL_VIOLATION`. It is never in a tar shard, never resumed, never
  hashed under `COMPARISON_MODE_CHECKSUM`.
- The DESTINATION judges a directory's entry by what stands at its name,
  resolved within the root as every entry is: a directory (or a link to one
  within the destination) is up to date; nothing there, it is to be made;
  anything else stands in the way, and the entry fails as itself —
  `FileFailure.entry_kind = DIRECTORY` — and is never replaced. A directory's
  entry refused at the diff (a link out of the destination at or above it)
  fails as a directory's too. The directories to make are made only after
  `ManifestComplete` has passed its scan checks (so a session refused there
  has made none), beneath the root the destination holds, as a parent is made;
  one that cannot be made fails as itself and the rest are made.
- `TransferSummary.directories_made` (22) counts every directory the session
  made — those carried, and parents made for files — or, in a run that writes
  nothing, would make; `source_empty` (23) says the manifest named nothing but
  the source's root; `failed_paths_directory` (24; since v41
  `failed_paths_kind`, below) says, at the place of each
  of `failed_paths`, whether it is a directory's entry — from the exact set,
  not the sampled `failures`; no list at all when none is.
  `DelegatedPullSummary` carries the three (23, 24, 25).
- A mirror's kept set holds the directories the source carries: a
  destination directory the source does not carry — it has nothing at its
  path, or a directory the filter leaves nothing of — is deleted when nothing
  in it is kept. A move's account knows the directories its session carried,
  and its removal takes one only when it was carried and landed.
- Spec version 19 carries the same to a daemon-to-daemon request, and the
  `FilterSpec` pair above rides that raise. The session's opening and its
  summary ride boxed in `TransferFrame` — a matter of the generated types, not
  of the wire.

### What is not carried (contract v40)

- The SOURCE's walk records each entry below its root that is neither a file,
  a directory nor a link it carries — a link on a Windows source (which
  carries none yet), a FIFO, a socket, a
  character or block device, what the system has no name for — where the
  run's selection takes it by its name (includes, excludes, a list; size and
  age limits take none of them), by the kind its listing gave or, where the
  listing types no entry, its look's mode: no call is made for it. A
  directory exchanged for a link while the walk reaches it is a link. The
  root operand is not such an entry, whatever it is.
- After its last manifest entry (and after `ManifestPruned`) and before
  `ManifestComplete`, on EVERY session, it sends them: `ManifestNotCarried {
  entries: [NotCarriedEntry { relative_path, raw_relative_path, kind }] }`,
  each name exact (its bytes where it is not text), in frames of at most 1
  MiB of names each, as many as it takes; none is dropped.
- The DESTINATION refuses, as a `PROTOCOL_VIOLATION`, a frame after
  `ManifestComplete`, an entry of `NOT_CARRIED_KIND_UNSPECIFIED` or a kind
  it does not have, and a name that is no relative path below the root — by
  the rules every manifest name is held to, for its text and its bytes, and
  never the root's own.
- It counts every entry by kind: `TransferSummary.not_carried` (25,
  `NotCarriedCount { kind, count }`, each kind at most once, none of 0),
  exact; `not_carried_named` (26) a sample for people of at most 64 names in
  16 KiB, `not_carried_named_truncated` (27) when it could not hold them
  all. `DelegatedPullSummary` carries the three (26, 27, 28),
  `TransferRecord.not_carried` (21) the counts. Each entry is told to the
  destination's log of the run. `source_empty` is false where anything was
  not carried.
- On a mirror, under either delete scope, each name not carried protects
  what stands at it — an entry, everything in it, every directory on the way
  to it — as a failed entry's name does. Each name is paired with the
  destination's own spelling of it (the pairing `ManifestPruned`'s paths are
  read by), read beneath the root the pass holds; a name that is not text,
  by its bytes where the destination stores bytes, by its text where it does
  not.
- On a mirror the same frames carry `kept_directories` (`KeptDirectory {
  relative_path, raw_relative_path }`): every directory the source read
  whole and did not carry, save under a list of names. The destination keeps
  each as a directory the source carries is kept — what is in it is judged
  by the scope — and refuses, as a `PROTOCOL_VIOLATION`, `kept_directories`
  on a session that does not mirror.
- A daemon's `TransferComplete` event carries `not_carried` (7), as
  `TransferRecord` does (21); a job that ran to its end (`ok`) with any not
  carried did not succeed, as one whose files failed did not.
- A name a list asks for (`--files-from`, or a retry pass's own list) that
  the SOURCE's walk met there and did not carry is accounted for as not
  carried: it is not among the requested names reported as not found
  (`ManifestComplete`'s scan failures), so it is no failed path and no retry
  asks for it again. What a retry pass's walk did not carry is the run's:
  the initiator adds it to the run's counts.
- Spec version 20 carries the same to a daemon-to-daemon request.

### Links (contract v41)

- A link below a Linux or macOS source is a manifest entry of kind
  `MANIFEST_ENTRY_KIND_LINK` (2). Its `FileHeader.link` (9) is a `LinkTarget
  { target, family, points_to }`: `target` the bytes `readlinkat` gave in
  the directory the walk holds; `family` the family of system that stored it
  (`LINK_FAMILY_UNIX`, `LINK_FAMILY_WINDOWS`); `points_to` `DIRECTORY` or
  `NOT_A_DIRECTORY` only where the target resolves beneath the source's root
  (`RESOLVE_BENEATH`), `NOT_KNOWN` otherwise, never guessed. It has no
  payload: no need, no tar shard, no resume, no hash; its size, time,
  permissions, checksum and Windows metadata are empty. It is taken or left
  by its name as a file is; size and age limits take none. A directory
  holding only a link is carried. A Windows source sends none: its links
  stay not carried (v40).
- The DESTINATION refuses, as a `PROTOCOL_VIOLATION`, before anything is
  made: a link's entry without a target, with an empty one or one holding
  NUL, of a family or a `points_to` it does not have, or carrying a file's
  metadata; and an entry of another kind that carries `link`.
- A link is compared by what stands at its own name, never followed; only
  the directory that holds it is resolved within the destination. Nothing
  there: it is made. A link holding the same bytes: up to date. Each is made
  at `SourceDone`, once every payload has landed — nothing of the run is
  written through a link the run carries — in the directory that holds it,
  held beneath the root (`symlinkat`), never looking at where it leads.
- A link's entry at a Windows or macOS destination, one whose target the
  other family stored (D6's translation waits for a Windows host), and one a
  filesystem does not make (asked once a run of each filesystem, by the device
  of the directory that holds the link) fail in a kind of their own —
  `FileFailure.link_failure` (13): `NOT_ON_THIS_SYSTEM`, `OTHER_FAMILY`,
  `NOT_ON_THIS_FILESYSTEM` — and nothing at the name is touched.
- `TransferSummary.failed_paths_kind` (24; `DelegatedPullSummary` 25)
  replaces `failed_paths_directory`: each failed path's `ManifestEntryKind`,
  in the same encoding (a directory is 1 as `true` was; a link 2), for a
  retry to ask for each again as what it is. `links_made`: `TransferSummary`
  28, `DelegatedPullSummary` 29, `TransferRecord` 22, `TransferComplete` 8 —
  in a run that writes nothing, what it would make.
- What stands at a link's name (D7): a link holding another target, or a
  file, is replaced at `SourceDone` — in place, no staging: looked at again
  in the held directory, removed there (`unlinkat`) only while it is still
  what the comparison found and no other source name of the run holds it,
  then the link made at the empty name (`symlinkat`); a cut between the two
  leaves the name empty and is said. One session's links are made in this
  order: those with nothing at their name, those that replace a link, those
  that replace a file; and before each FILE is removed the filesystem of the
  held directory is asked what it is (`fstatfs`) — one known to make no
  links (FAT, exFAT) fails that entry as `NOT_ON_THIS_FILESYSTEM`, nothing
  removed, and the next is asked of its own directory. A file removed whose
  link the filesystem then refuses stops the session's later replacements,
  and the run's retry passes, on that filesystem; links elsewhere in the
  destination are made. A directory there fails the entry as a link's
  and is protected, with all it holds, from a mirror's deletion;
  `ignore_existing` keeps anything else. Every link a run makes, replaces,
  accepts or passes over is claimed by what it is under its exact name (D8):
  a second source name meeting it is that clash, said as a link's.
- A mirror's destination walk (Linux) lists the destination's links as
  entries — never followed, never entered — and removes, as itself in its
  held directory, each the source has nothing at. It keeps every link,
  directory and entry on the way from a destination link at a name the
  source has as a file or a directory, followed beneath the root held a name
  at a time; a link the run claimed as the source's own is data, and where
  it leads is not kept for it.
- A move's account holds each link the session sent with a digest of its
  path and target; the removal reads what the link holds in its held
  directory (`readlinkat`) and takes it, as itself, only while it holds that
  target. `TransferRecord.failed_by_kind` (23) is `FailedByKind {
  directories, links }`, from the summary's exact failed-path set; absent
  where that set was cut.
- Spec version 21 carries the same to a daemon-to-daemon request.

### The source that is one link (contract v42)

- No new field. `SessionOpen.path` of a SOURCE responder, and a
  daemon-to-daemon request's source path, say by their `/` how the operand
  was typed (cr-uv2-1): with nothing after its last name it is the entry
  itself — where a link stands there, the session's one manifest entry is
  that link, of kind `MANIFEST_ENTRY_KIND_LINK` under the empty name,
  `points_to` `NOT_KNOWN`; with a `/` after it, what it points to, as
  before. The module's own root (the empty path, `./`) is the daemon's,
  followed as configured. The end that holds the source reads the fact once
  (`rooted::RootLink`) and holds the operand by the directory that holds its
  last name: that name is opened as a directory never through a link
  (`O_NOFOLLOW`); anything else there is looked at (`fstatat`,
  `AT_SYMLINK_NOFOLLOW`) and read (`readlinkat`; a file opened `O_NOFOLLOW`)
  in that held directory. On a daemon the directory that holds the last name
  must lie in the module (checked by the resolver and by the hold); the name
  itself is never followed, so a link there that leads out of the module is
  carried as the link.
- The DESTINATION makes a link's entry under the empty name AS its root: by
  the root's own name in the directory that holds it — the root's place held
  when the session began; where a link stood at the root's name then, the
  directory that held that name, held then (a destination typed as a link to
  a directory is still written through, for every other kind of source).
  What stands there is compared and replaced as at any link's name (v41).
- A mirror whose source is one entry — its manifest names the empty name as
  a file or a link — runs no delete pass: nothing lies below a file or a
  link.
- A source to be removed that was typed with a `/` after it and is a link is
  refused at the open, whatever the link points to (`PROTOCOL_VIOLATION`);
  typed with nothing after it, it is the link a move carries (refused only
  by a Windows daemon, whose source carries no links).
- A SOURCE responder refuses at the open, as `PROTOCOL_VIOLATION`, an operand
  not there as it was typed — nothing at the name of one typed as itself;
  nothing, or no directory, where one typed with a `/` after it leads — in
  the words every route says it in (`source '<path>': <the system's words>`).
  It was left to the scan (`INTERNAL: enumeration root does not exist`).
- A peer of contract 41 follows `link` and sends what it points to (or
  refuses it as a move's source), and as a destination takes the root link's
  entry for a directory to hold it: the two are refused each other at HELLO.
  Spec version 22 says the same of a daemon-to-daemon request.

### `TransferSummary` per-file failure report (contract v6)

`TransferSummary` adds field 6, `uint64 files_failed`, and field 7,
`repeated FileFailure failures`, where
`FileFailure{string relative_path = 1; string reason = 2; bytes
raw_relative_path = 3}`; field 3 (contract v7) carries the entry's exact
name bytes when they are not `relative_path`'s, so an entry whose lossy
text collides with another's names its own file.

- The DESTINATION records a per-file failure when a file it could not
  materialize is attributable to exactly that one file; the session
  continues and the rest of the manifest lands (D-2026-07-30-1). Since
  contract v7 the SOURCE's own per-file failures (a file it cannot open,
  or whose size drifted since the scan) arrive here too, via the skip
  record and the failed terminator above.
  Failures that are not attributable to one file — containment or
  path-safety violations, tar-shard structural parse errors,
  destination-root unavailability, transport death — remain
  session-fatal `SessionError`s and never appear here.
- `files_failed` is the exact count. `failures` is a bounded sample of
  it: the SENDER caps the list at 64 entries, so a catastrophic run
  cannot produce an unbounded frame while the count stays exact. A
  `failures` list shorter than `files_failed` therefore means "capped",
  never "some failures were forgotten".
- The sender's bound is a BYTE bound as well as an entry-count one
  (cr-pfc4-2): each entry's `reason` is capped at 1 KiB and its
  `relative_path` at 4 KiB (cut on a char boundary and marked;
  head-preserving for the reason, tail-preserving for the path), and the
  whole encoded list is capped at 256 KiB, so this frame clears the
  4 MiB decode limit whatever the paths and error chains look like.
- `relative_path` is the manifest-relative wire path (POSIX
  separators), empty for the single-file destination convention (the
  destination root IS the file — the same rule `FileHeader` uses).
- The report rides the one existing summary frame, so it reaches the
  initiator identically in both roles and on both byte carriers.
- A file counted in `files_failed` is never counted in
  `files_transferred` or `files_resumed`. `bytes_transferred` is the
  byte lane's own measure — bytes the destination applied — and is
  deliberately NOT filtered by file outcome: a whole-file write that
  failed contributes nothing (its outcome carries zero bytes), but a
  resume-block record that fails at its closing `BlockTransferComplete`
  keeps the stale blocks it had already patched in place. The file
  counters answer "which files converged"; the byte counter answers
  "how much the destination wrote".
- A SOURCE end reports optimistically on both lanes: it completes a
  file when it finishes SENDING it, and reports that file's PLANNED
  size, neither of which is destination confirmation. On receiving a
  summary with `files_failed != 0` it reconciles both lanes against
  this summary — it retracts exactly `files_failed` completions and
  ADOPTS `bytes_transferred` as its byte total. Adoption, not
  subtraction: the wire carries no per-failure byte attribution
  (`failures` is a capped sample), so the exact byte delta is not
  derivable from this report — only the authoritative total is.
- The DESTINATION's live byte counter (the daemon's
  `GetState.active[].bytes_completed`) is fed chunk-by-chunk DURING a
  streamed write, before the flush and metadata tail that can still
  fail that one file. When a failure there is contained, the
  destination withdraws that file's streamed bytes from the live
  counter, so the live lane converges on the total this summary reports
  instead of claiming bytes the summary denies.

### `FileHeader` Windows metadata (contract v4)

`FileHeader` adds field 6, `optional WindowsFileMetadata windows_metadata`.
The nested shapes are:

```
message WindowsFileMetadata {
  uint32 file_attributes = 1;
  repeated WindowsNamedStream named_streams = 2;
}
message WindowsNamedStream {
  string name = 1;
  uint64 size = 2;
  bytes checksum = 3; // Blake3, exactly 32 bytes
  bytes content = 4;  // empty in a manifest; exact `size` bytes in a payload
}
```

- `file_attributes` contains only the durable attributes that ordinary files
  can be required to retain across supported Windows filesystems: READONLY,
  HIDDEN, SYSTEM, and ARCHIVE (mask `0x00000027`). Volatile or storage-policy
  bits such as TEMPORARY, OFFLINE, and NOT_CONTENT_INDEXED, plus structural or
  separately-managed bits such as DIRECTORY, REPARSE_POINT, SPARSE_FILE,
  COMPRESSED, and ENCRYPTED, are never represented by this field. Zero means
  the destination applies `FILE_ATTRIBUTE_NORMAL`. After
  `SetFileAttributesW` succeeds, the destination reads the durable mask back;
  a mismatch fails the file instead of reporting success and retransferring it
  on every later run.
- Named streams are data only: enumeration accepts the default `::$DATA` but
  does not serialize it, accepts `:name:$DATA` as a named stream, and rejects
  every other stream type. The serialized `name` is only `name`, never either
  colon or the `$DATA` suffix. A name must be non-empty valid Unicode, at most
  1,024 UTF-8 bytes, contain no NUL, control character, `:`, `/`, or `\`, and
  not be `.` or `..`. Names must be unique under Unicode lowercase comparison.
- One file may carry at most 64 named streams and at most 2 MiB of named-stream
  content in aggregate. Each descriptor's `size` must fit that aggregate cap,
  its checksum must be exactly 32 bytes, and payload content must be exactly
  `size` bytes and match the checksum. Enumeration, hydration, framing, and
  receipt enforce the same constants before allocation or filesystem writes.
  A source outside these bounds is recorded as unreadable and omitted with its
  affected path while unrelated files continue; the shared incomplete-scan
  gate still refuses mirror/move deletion. It is never copied with metadata
  silently omitted. An existing destination stream set outside these bounds is
  a metadata mismatch: bounded replacement removes stale names without reading
  their content instead of making comparison unusable.
- A manifest header has `content == empty` for every descriptor, including a
  non-empty stream. Before a payload is queued, SOURCE reopens each stream,
  reads exactly its declared size, rejects growth/truncation/hash drift from
  the manifest descriptor, and fills `content`. A payload with missing,
  duplicate, extra, incomplete, or changed stream data is a protocol failure.
  The DESTINATION retains the granted manifest header and compares the payload
  attributes plus ordered-by-name descriptors before claiming the need.
- On Windows, destination comparison judges metadata by compare mode
  (D-2026-08-01-4, 2026-08-01). The DEFAULT (size+mtime) compare judges
  ATTRIBUTES only — from the attribute word its own stat/sweep already
  holds, with no additional destination I/O — and repairs attribute-only
  divergence in place; it does not interrogate a size/mtime-matched
  destination file's named streams, so a destination-only stream
  divergence on an otherwise-unchanged file is invisible to it by design.
  CHECKSUM compare retains the exhaustive verdict: a stream mismatch is a
  need even when content matches. Explicit `ignore_existing` still means
  no change to an existing destination. Applying metadata (on any
  transfer, whatever detected the need) replaces the named-stream set:
  stale destination streams are deleted, declared streams are written
  completely, then the declared attributes are applied. Any failure fails
  the file — a per-file failure in the failure report, the session
  continuing (D-2026-09-28-2) — never silently; metadata errors are not
  best-effort warnings. On a
  non-Windows DESTINATION, a present `windows_metadata` is refused rather
  than silently discarded.
- `FileHeader.size` remains the unnamed stream's size. File and byte completion
  is published only after named streams and attributes have been applied.
  Cancellation or a metadata failure therefore cannot produce a successful
  per-file completion; a metadata failure is that file's failure and the
  final summary reports it. Named-stream bytes count as
  transferred payload bytes; manifest descriptor bytes do not.

### Cross-platform Windows metadata policy (contract v5)

Strict preservation is the default. If a manifest entry contains
`windows_metadata` and the DESTINATION platform cannot represent it, the
destination refuses the whole session during manifest comparison — after
safe path resolution, but before filesystem comparison, `NeedBatch`,
`BlockHashList`, or any payload grant — with a fault naming the remedy:
`this destination cannot preserve Windows file attributes and named data
streams; rerun with --drop-windows-metadata to discard them explicitly`
(`windows_metadata::validate_destination_support`; the diff's earliest
error wins). Nothing has been written, so an existing partial file is
unchanged, including when resume was requested. This is a precondition
refusal of an unrepresentable request, not a per-file failure (see "What
is allowed to end a session").

The only downgrade is the explicit CLI flag `--drop-windows-metadata`, which
prints a warning that Windows attributes and named data streams are permanently
discarded. It travels as `SessionOpen.drop_windows_metadata = 13`; delegated
remote-to-remote requests carry the same bit in `TransferOperationSpec` v3.
When set, the SOURCE omits Windows metadata before manifest emission. The
filesystem source also skips metadata enumeration and named-stream hashing, so
an unrepresentable stream set cannot prevent the unnamed file from being
copied under the user's explicit lossy choice. Payload preparation consequently
does not hydrate or send named-stream bytes. The policy is role- and
carrier-independent: local, push, pull, and delegated transfers all enter the
same SOURCE scan and DESTINATION diff chokepoints. Session contract v5 exact
matching prevents a peer from silently ignoring the policy.

Deliberately absent: `PeerCapabilities` (same contract version = same
features), `spec_version` negotiation (the hello's exact match
replaces it), any delete list (mirror is destination-local), any
push/pull-specific message.

## Transport selection

- **TCP data plane (default):** the RESPONDER binds the listener and
  issues `DataPlaneGrant{tcp_port, session_token, initial_streams,
  epoch0_sub_token}` inside `SessionAccept`; the INITIATOR always
  dials (NAT/firewall reality — connection topology, not
  choreography). Byte direction on the sockets is set by role:
  SOURCE writes, DESTINATION reads.
  **`initial_streams` is the exact epoch-0 logical membership:**
  `min(DIAL_FLOOR_INITIAL_STREAMS, receiver_stream_ceiling)`. The
  responder arms exactly that many accepts and the initiator opens exactly
  that many sockets. A zero/absent receiver maximum resolves to the documented
  default safety limit; it is not a one-stream cap. Later membership changes
  only through SOURCE-initiated live resize. Each target is absolute and must
  be exactly the current settled count plus one for ADD or minus one for
  REMOVE. REMOVE opens no socket: SOURCE retires one worker at a payload
  boundary and its normal `END` closes the matching receive worker.
  **Socket auth, exact:** every epoch-0 socket opens with
  `session_token` (16 bytes) immediately followed by
  `epoch0_sub_token` (16 bytes); every resize-ADD socket opens with
  `session_token` followed by that epoch's `sub_token` from the
  `DataPlaneResize` frame. Every ADD epoch uses a fresh 16-byte token;
  REMOVE's token is empty. Tokens are single-session: the shared epoch-0
  credential authenticates each of the exact `initial_streams` sockets, while
  each fresh ADD credential admits exactly one socket. A socket presenting
  anything else is closed without response. The DESTINATION validates the next monotonic epoch,
  one-step target, token shape, floor/ceiling, and current settled count
  before ACKing. An exact duplicate request replays the prior ACK without a
  second membership change; changed, stale, or future frames are protocol
  violations. A matching `DataPlaneResizeAck{accepted:false}` consumes that
  epoch and is terminal for further resize proposals; settled workers
  continue. An accepted ADD/REMOVE settles only after SOURCE membership
  actually joins/retires; a post-accept live-membership failure faults the
  session rather than publishing a false effective count. At terminal
  `NeedComplete`, a proposal the peer never accepted settles unchanged. An
  accepted ADD still completes admission/authentication and then reaches its
  normal `END`, even when the payload queue has already closed; an accepted
  REMOVE settles only after the exact member retires or is confirmed already
  ended. Terminal cleanup cannot rewrite an accepted operation as refused.
  **Resume on the data plane (otp-7b):** in a resume session, block
  records ride the sockets as the binary `BLOCK`/`BLOCK_COMPLETE`
  record shapes (the receive pipeline's existing tags), while the
  `BlockHashList` stays a control-lane frame. All records of one
  resumed file travel one socket, in order, ending with its
  `BLOCK_COMPLETE` (which carries mtime+perms so zero-block resumes
  still stamp metadata). The DESTINATION-chosen block size clamps to
  the CARRIER's ceiling — 2 MiB in-stream (tonic frame limit,
  D-2026-07-10-1), 64 MiB data plane (the wire block record bound,
  D-2026-07-10-2) — with a shared 64 KiB floor and 65_536-hash list
  cap; both ends read the carrier from grant presence. Since contract v37
  the hashes come a window at a time: of what was compared, the blocks
  that differ travel first, adjoining ones as one piece; then everything
  after what was compared, unhashed, in pieces of 4 MiB (2 MiB in-stream).
  No keep-alive block is sent. What a resume wrote is flushed to disk
  before its `BLOCK_COMPLETE` brings the file to its length.
  **Windows metadata records (contract v4):** every binary FILE and each
  TAR_SHARD member carries the payload form of `WindowsFileMetadata` after its
  existing path/size/mtime/permissions fields. BLOCK_COMPLETE carries the
  payload metadata for the resumed file. Length/count fields use the same caps
  above; the receiver validates them before allocation and validates the whole
  payload against the retained manifest header before claiming the need.
- **In-stream carrier:** requested via `SessionOpen.in_stream_bytes`
  (operator `--force-grpc` diagnostics) or granted by the responder
  when it cannot bind a data plane (`SessionAccept` with no grant).
  Payload frames 9-15 ride the RPC itself. Same choreography, same
  planner decisions, different byte carrier.
  **Record grammar (fail-fast):** payload records on the
  source-lane are STRICTLY SERIALIZED — after `file_begin(header)`,
  only `file_data` frames for that file may follow on the lane until
  its `file_end` (contract v7) closes it; `file_end{ok}` requires
  exactly `header.size` cumulative bytes (a `file_begin`/
  `tar_shard_header`/`block` arriving early, bytes overrunning `size`,
  or an ok end short of it, is `PROTOCOL_VIOLATION`; `file_end{!ok}`
  is a contained retraction). Tar-shard records run
  `tar_shard_header … tar_shard_chunk* … tar_shard_complete`; block
  records complete with `block_complete`. Payload records may begin
  only AFTER the source's `ManifestComplete` — this per-transport
  ordering rule applies identically to both roles and mirrors the
  design-4-proven fallback ordering, so in-stream manifest frames and payload
  records never interleave. TCP data-plane payload is governed separately by
  the need-authorized overlap rule above. DESTINATION-lane frames (need batches,
  acks, summary) are unaffected — they travel the other direction.
  Contract v5 applies the manifest/payload distinction above to both
  `file_begin` and every `TarShardHeader.files` member. Header-size splitting
  includes the encoded Windows metadata, so no metadata-heavy shard can cross
  the existing in-stream protobuf-frame ceiling.
- **Local (in-process, otp-11):** both roles run in one process over
  the in-process frame channel — no RPC, no sockets — with the LOCAL
  byte-carrier: a process-local destination extension (`LocalApply`,
  crate-private, NO wire representation — a peer structurally cannot
  select it) under which the need-grant/payload phase collapses into
  the destination, which plans the needed headers
  (`plan_transfer_payloads`) and applies them in-process through the
  filesystem sink (clonefile / block-clone / copy_file_range), so no
  payload byte rides any lane. Everything else is the shared state
  machine verbatim: hello (exact-match contract version), open
  validation/refusals, manifest streaming + `ManifestComplete
  {scan_complete}`, the destination-owned diff (`DEST_DIFF_CHUNK`
  batching, both carriers), `NeedComplete`, the mirror guards + the
  one delete pass at SourceDone, the destination-computed summary. No
  NeedBatch is sent and nothing enters the outstanding set — a
  payload record arriving anyway is `PROTOCOL_VIOLATION`. Resume on
  this carrier is the sink-level block phase (`resume_copy_file`: a
  clone first where Linux's filesystem makes one; else the bytes compared
  a window at a time, differing blocks rewritten, the rest copied) —
  the same resume semantic without serializing block records the
  same process would immediately deserialize. Strategy selection
  (tar-shard vs file vs block) stays planner-owned and reads workload
  shape + capability, never role/initiator/transport.
  Contract v5 is not bypassed by this optimization: local payload preparation
  hydrates and validates the same manifest descriptors, and the filesystem sink
  applies the same exact named-stream replacement and attributes after either
  the file-copy cascade or tar extraction completes. After named streams land,
  both local paths reread the source `SystemTime` and restamp the destination,
  preserving sub-second precision unavailable in `FileHeader.mtime_seconds`;
  wire receives retain the timestamp precision carried by their header.

## Errors, cancel, stall

**What is allowed to end a session (D-2026-09-28-2, owner ruling).** "No
one error is EVER fatal to the entire run unless it is genuinely
impossible for the run to continue." The session-fatal classes are
exactly: transport death, a protocol desynchronisation (any ledger
transition outside the contract-v7 table), the destination root being
unavailable, a volume-level write failure (read-only or full
destination), a path-safety breach, and a precondition refusal decided
before any payload — contract mismatch at HELLO, `CHECKSUM_DISABLED`, an
open-time validation failure, or Windows metadata bound for a destination
that cannot represent it without `--drop-windows-metadata` (contract v5
above). A source-side per-file failure
of any kind — cannot open, cannot stat, cannot read, changed size, a name
the destination cannot store — is that file's failure (skip before the
record, failed terminator after it) and never the session's; nor is a
destination-side per-file failure. Anything not in the list above that
ends a session is a defect.

- `SessionError{code, message}` codes (plus both build ids on
  BUILD_MISMATCH):
  `BUILD_MISMATCH`, `MODULE_UNKNOWN`, `READ_ONLY`,
  `DELEGATION_REFUSED`, `SCAN_INCOMPLETE`, `PROTOCOL_VIOLATION`,
  `DATA_PLANE_FAILED`, `CANCELLED`, `INTERNAL`, `CHECKSUM_DISABLED`
  (contract v3, below), `DESTINATION_NOT_MADE` (contract v40: a directory
  the DESTINATION must make to write into — its root, or one on the way to
  it — cannot be made; `message` says which and why, for people, and is
  said alone, with no code before it). An end that refuses
  or aborts says why before closing; operators never diagnose from a
  bare stream reset. Since contract v2 (otp-7b-2, the D-2026-07-09-1
  Q2 rider) the frame also carries `optional relative_path` — the
  file the fault concerns, when one is known (per-file read/write
  failures name their file; optional because "" is itself the valid
  identity of a single-file-root transfer). Both ends can therefore
  name the affected file in their end-of-operation summary,
  structurally, wherever the fault originated.
- **Checksum compare (contract v3, otp-10b-1)**: a session opened
  with `COMPARISON_MODE_CHECKSUM` is a content compare — the SOURCE
  fills each `FileHeader.checksum` (Blake3, hashed through its own
  read path, after the filter so only in-scope files pay), and the
  DESTINATION hashes its same-size candidates during the diff, so a
  content-equal file SKIPS regardless of mtime and a content-differing
  same-size+mtime file transfers. Role-agnostic: whichever end holds
  SOURCE hashes the manifest; whichever holds DESTINATION hashes its
  candidates. A responder whose operator disabled hashing
  (`--no-server-checksums` / `[daemon] no_server_checksums = true`)
  refuses the open with `CHECKSUM_DISABLED` — the session never
  silently degrades a content-compare request to a weaker mode. A
  missing checksum on either side of a comparison degrades to
  transfer (conservative, never a false skip).
- **Windows metadata failure (contract v5):** enumeration, payload hydration,
  destination comparison, validation, stream replacement, and attribute apply
  are correctness steps, not best-effort decoration. An error names the
  file and is that file's failure: a `source:` skip when hydration fails
  at the SOURCE, a destination-side failure when validation, stream
  replacement or attribute apply fails — reported through the per-file
  failure report while the session continues (D-2026-09-28-2). The
  exception is the strict-preservation refusal above, decided before any
  payload. Cancellation races metadata work through the existing session
  cancellation path and never yields a per-file success.
- `CancelJob` interop: the responder registers the session in
  `ActiveJobs` at OPEN (same transfer_id contract as today); the
  cancel token races the session exactly as w4-3 wired, and the
  peer receives `SessionError{CANCELLED}` — carrying, where this end is
  the destination, its account so far (`so_far`: files and bytes copied,
  entries deleted, files failed), which the command records for the run
  that ended early. The field is additive: a peer that does not know it
  reads past it, and no version was raised for it. A serving daemon
  sends its cancel on a lane read before the frames it has queued for
  the peer, and sends none of those after it.
- On the in-stream carrier the DESTINATION's wait on the control lane
  counts toward the stall limit while the lane is owed bytes — a record
  open on it, or a need asked for and not begun, from `ManifestComplete`
  to `SourceDone` — measured from the call's last HTTP/2 DATA frame, so a
  slow link is never a stall; it ends as the data plane's does
  (`TimedOut`). The opening (the call's answer, `SessionHello`,
  `SessionOpen`, `SessionAccept`) is owed at both ends. An in-stream
  SOURCE has no limit on its own sends: it, and every wait where nothing
  is owed, ends by HTTP/2 keep-alive (a client: 30 s, 90 s to answer; a
  daemon: 30 s, 20 s).
- StallGuard, byte-accounting, and progress events (w6-1/rel-5 contract)
  attach at the same boundaries they do today. Each accepted need contributes
  its declared primary plus Windows-stream payload bytes and one file to the
  denominator; payload/file completion contributes once to the completed lane.
  The session summary converges terminal bytes, files, and whether the
  in-stream carrier was used. The daemon emits those values through GetState,
  `DaemonEvent`, delegated progress, and persisted recents.
- Session-owned asynchronous work is joined on every normal, error, and cancel
  exit: SOURCE scan/count/filter/checksum helpers, the dial tuner, elastic
  pipeline and nested workers, and all DESTINATION receive workers. Cleanup
  closes bounded scan inputs before joining non-abortable blocking producers,
  and terminal acknowledgements are emitted only after the owned work is
  reaped.
- The aggregate dial observer is default-off, wire-neutral, and policy-inert.
  Sample events carry raw inputs and one exact sample reason; lifecycle events
  separately carry pending/settlement state. Final logical membership and peak
  observed membership are distinct fields.

## What this replaced

Cutover is DONE (otp-10c-2, 2026-07-11): `Push`, `PullSync`, their
message choreographies, and the four per-direction drivers are
deleted from the proto and the tree — no bridge (D-2026-07-05-2).
`DelegatedPull` survives as trigger + progress relay only (no payload
bytes; proof recorded in the otp-10c-2 finding doc).

Progress (historical — otp-3..5 all landed; kept as the record of the
ramp): otp-3 landed the role-parameterized drivers over the
in-process transport; **otp-4a** made the daemon serve `Transfer` for
real (runs `run_destination` as Responder; a client `run_source`s as
SOURCE initiator over gRPC, in-stream carrier) — the RPC no longer
returns `UNIMPLEMENTED`. The TCP data plane grant + resize land at
otp-4b; the daemon-as-SOURCE (pull-equivalent) layout at otp-5.
