# tf-4a: what is not carried is counted by kind, said, and makes the exit status 2

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 4 (not carried: counted, said): a l…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 4), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 4 of `docs/plan/TREE_FIDELITY.md`, D9: what a transfer does not carry is counted by kind and named with `-v`, and makes the exit status 2 — "nothing is left out in silence". Before it a symbolic link, a FIFO, a socket or a device below the source was passed over without a word, exit 0.

## What
- **The walk records what it passes over** — both walks, with no system call added: the kind its listing gave, or, where the listing types no entry, the mode of the look it already makes (`NotCarriedKind`: link, FIFO, socket, character device, block device, other). A directory exchanged for a link as the walk reaches it is a link (ledger C80: it was silent). Only what the run selects BY NAME is recorded — includes, excludes, a list; a size or age limit takes none of them.
- **Every name travels**, exact (its bytes where it is not text), after the last manifest entry and before `ManifestComplete`, on every session: `ManifestNotCarried` (frame 24), at most 1 MiB of names a frame, as many frames as it takes, none dropped.
- **The destination counts** each by kind (`TransferSummary.not_carried`, exact), keeps a sample of at most 64 names in 16 KiB for people, and refuses as a protocol violation a frame after the manifest's end, a kind it does not have, and a name that is no relative path below the root.
- **Said**: `Not carried: 4 (2 link, 2 FIFO)` after the summary on every route; each named with `-v`; `--json` gives `not_carried` (`total`, `by_kind`, `entries`, `truncated`); the run's log names every one; the run's record, `blit jobs` and a daemon's record keep the counts. A dry run says the same.
- **Exit status 2** when anything was not carried (`exit_for_outcome`), on every route. `move` keeps its own rule and status (1). A source holding only such entries is not "empty" and not "up to date".
- **Versions**: contract 39 → 40, the daemon-to-daemon request 19 → 20; checked by hand with the base's binaries against the head's in eight mismatched pairings — each refused, the destination untouched.
- The `--help` of `copy` and `mirror` says what is not carried.

## Cost (the agent's; release, Btrfs, alternating, five rounds each begun below load 4, medians in ms)
- No such entry in the tree, no change: 46,000 files — local 698 → 727 fresh, 283 → 240 nothing to do; push 931 → 946, 420 → 425; pull 843 → 857, 365 → 381. 500,000 files — local 7222 → 7243, push 11761 → 11785, pull 10261 → 10157; every difference within the spread, both ways.
- 10,000 FIFOs beside 1,000 files: about 0.6 µs for each to record, send, count and log.

## Guard proof
- By the real binaries on four routes (`crates/blit-cli/tests/not_carried.rs`): counted by kind, said, `-v`, `--json`, exit 2, everything else copied, the log, the `jobs` row here and a daemon's; what the run does not select by name is not counted; ten thousand counted exactly and logged every one; a dry run; `move`'s own status; a source of only such entries.
- In the core: the walk records by kind and name (the kind from the mode; the exchanged directory); the names ride more than one frame, each under its bound, with the source as initiator and as responder; each refusal at intake; the version refusals; the worst-case summary still fits its frame (3,633,819 bytes of 4,194,304; no budget raised).
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations (44 on the slice, 26 on its mends), each red and restored byte for byte — but the daemon's two writes of a push's counts to its record, green alone and red together (the base writes its other counts the same two ways).
- **The working agent's own**, on the commits stacked on master: six, each run alone and put back from a kept copy, every named test green again afterwards — all red: under `mirror` the text names shielding nothing (`what_stands_at_a_name_not_carried_is_kept_under_either_scope_on_every_route`, `ten_thousand_names_not_carried_keep_every_counterpart_and_ride_several_frames`); a name that is not text shielding nothing (`a_name_not_carried_that_is_not_text_keeps_what_stands_at_it`); a directory the source has and does not carry not kept (`a_directory_the_filter_leaves_nothing_of_keeps_its_counterpart_on_every_route`); the exit status reading the failed files alone (seven guards); a run that failed no file recorded `ok` whatever it left (five); a listed name the walk did not carry asked for as missing again (two). Thirteen scenarios were run by hand with the agent's build in scratch, an isolated home: a tree with a FIFO, two links and a directory holding only a FIFO copied, with `-v`, with `--json`, again, and dry; a `mirror` over destination entries standing at those names; a `mirror` with an exclude over empty counterparts; an excluded FIFO; a `move`; `blit jobs list`; one file to a place not there and to one that cannot be made; a failed directory; a list naming a FIFO and a link. Four of them showed what became `tf-4f` to `tf-4i`.

## Files changed
- `crates/blit-core/proto/blit.proto`; `src/not_carried.rs` (new), `enumeration.rs`, `fs_enum.rs`, `remote/transfer/{source,progress,delegated_summary,operation_spec}.rs`, `transfer_session/{mod,local}.rs`, `run_log.rs`, `job_log.rs`, `job_record.rs`; `crates/blit-cli/src/transfers/` (`not_carried.rs` new), `jobs.rs`, `run_log.rs`, `cli.rs`; `crates/blit-daemon/src/` (`active_jobs.rs`, `service/`).
- `docs/cli/blit.1.md`, `docs/cli/blit-daemon.1.md`, `README.md`, `CHANGELOG.md`, `docs/RELEASE_NOTES_1_0.md`, `docs/TRANSFER_SESSION.md`, `docs/plan/TREE_FIDELITY.md`.

## Known gaps
- **A tree that holds a symbolic link now ends with exit status 2** until links are carried (slice 5: Linux first; a Mac or Windows destination will go on refusing them until its code can be run there). For the owner (the batch).
- **Windows**: a junction or a symbolic link is counted as a link not carried and the run exits 2 — by reading; never run.
- A source operand that is itself such an entry is passed over as before ("source is empty").
- `move`'s own list of what it left, and `FAILED: N file(s)` in a daemon's `blit jobs` row, still say files of everything.
- Each of the daemon's two writes of a push's counts to its record is unguarded alone.
