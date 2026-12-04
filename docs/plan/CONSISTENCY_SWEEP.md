# The consistency sweep

**Status**: Draft
**Created**: 2026-11-27
**Supersedes**: nothing
**Decision ref**: D-2026-11-27-6 (the sweep is made after the list work; what it finds that the owner has not ruled on goes to the owner as one batch before any of it is built)

## The owner's words

- 2026-11-27: "obey the core principles: FAST, SIMPLE, RELIABLE file transfer. simple and reliable mean follow the easy, obvious, CONSISTENT rules. do a sweep for consistency after this, so any place where something works differently from all the other things like it gets a plan to fix."
- 2026-11-27, of plans: "I don't read plans. plans are for agents." — every question below reaches the owner as what the program would do, never as this document.

## Goal

Wherever blit does one thing two ways — one situation, two outcomes; one option, two meanings; one fact, two wordings — there is one rule, the one a user would guess, and the other way is gone. This document is the sweep's ledger: what was found, how each was shown, and what becomes of it.

## What becomes of an entry

- **A fault** — the program does what nobody would defend (it loses data, it skips in silence, it opens what it was told to close): measured by the working agent, admitted to `REVIEW.md` as a finding, fixed under the review loop. No owner question.
- **Already ruled** — the owner's rule exists and the code or the help departs from it: fixed, citing the ruling.
- **A choice** — two defensible ways: put to the owner in the batch, with what was measured and a recommendation.

## Intake 1 — found while the manual was brought up to date (2026-11-27)

The agent that rewrote `docs/cli/blit.1.md` ran the built program (`35e19ea4`, Linux, Btrfs) and read the code it describes. Its report is the source of every line here; "measured" is its measurement unless the working agent's is named. Nothing here has been re-measured by the working agent except where said.

### Faults

| # | What | Evidence | Becomes |
|---|---|---|---|
| F1 | A local `move`, and a push `move`, delete the links and empty directories they never carried, exit 0 | measured by both agents | `local-move-loses-uncarried`, HIGH, being fixed |
| F2 | An overwrite that fails (a full disk, a size limit) leaves neither the old file nor the new: the old one was cut short in place and the partial is then removed, exit 2 | measured (`ulimit -f`, a 1 MiB tmpfs) | the owner's in-place ruling (D-2026-09-29-2, D-2026-11-23-1) has this consequence; said to the owner in the batch, with what rsync does |
| F3 | `copy` exits 0 when a source directory cannot be read: it is skipped with a warning, and what is in it is not sent; an unreadable *file* is exit 2 | measured by both agents | `unreadable-dir-exit-0`, HIGH, fixed 2026-11-27 |
| F4 | One destination link that points out of the destination ends the whole run, exit 1 (`PROTOCOL_VIOLATION: manifest path … escapes the destination root`), and nothing else is copied | measured by both agents | `dest-link-out-ends-run`, HIGH, fixed 2026-11-27; admitted 2026-11-27 |
| F5 | A destination that runs out of room ends the whole run, exit 1, rather than failing that file | measured | a choice (every later file may fail too; a smaller one may fit) |
| F6 | `--retries` does not try again after a refused connection — it failed in 28 ms — though the code lists that error as one to retry (`remote/retry.rs`) | measured by both agents | `retry-not-on-refused`, MEDIUM, fixed 2026-11-27 (a name that does not resolve, and a delegated run whose destination cannot reach its source, are still not retried) |
| F7 | A daemon ignores a configuration key it does not know, in silence: a module written with `readonly = true` (the key is `read_only`) starts writable | measured by both agents | `daemon-config-unknown-key`, HIGH, fixed 2026-11-27; the client's own settings files drop a misspelt key the same way — to be admitted on its own |
| F8 | A transfer's data connections listen on every address (`0.0.0.0`) whatever the daemon's `--bind` says | measured by both agents | `data-plane-binds-all-addresses`, HIGH, fixed 2026-11-27 |
| F9 | Output piped into a program that stops reading: `copy … | head -1` aborts (exit 134); `jobs list | head` prints `Error: Broken pipe`, exit 1; `find` exits 141 | measured | a finding — one situation, three endings |
| F10 | The destination does not notice a data connection it has given up until the source says it is done, so a source that wedges while bytes are owed hangs the run instead of failing it | read by the stall fix's agent, then by the reviewer of `combined-r46` | `cr-r46-3`, HIGH, fixed 2026-11-27; two narrower ways to hang remain (a resize's acknowledgement pending; a long step inside the destination's loop) — to be admitted |
| F13 | A daemon-to-daemon transfer from an IPv6 source fails before it starts: `invalid endpoint uri http://[[::1]]:33109` — the address is bracketed twice | measured by both agents | `delegated-ipv6-source-uri`, MEDIUM, fixed 2026-11-27 |
| F14 | mDNS announces every address of the machine whatever `--bind` says | read by the data-port fix's agent | a choice or a finding, to be measured |
| F12 | `--retry`, which gives the whole command again after the connection failed, settles the destination afresh: a pull into a destination that was not there, cut off once the first attempt had made it, would write the second attempt under the source's name inside it | read by the reviewer of `list-jobs-plan-r5`, not measured | a finding, to be measured (`jobs retry` already keeps the first run's answer: cr-ecm13-2) |
| F11 | With `CARGO_TARGET_DIR` set to a directory not named `target`, every guard that starts a daemon fails at setup (the harness takes the name for a cross-compile triple) | met by three agents | a finding, LOW — the test harness |

### Help that says what is not so

| # | Where | What it says, and what is so |
|---|---|---|
| H1 | `move --help` | listed the options `move` refuses — hidden 2026-11-27 (`tr-t4`), `--delete-scope` with them; `--delete-scope` typed is still accepted and ignored by `move` and `copy` (H3) |
| H2 | `--force` | "Force exact mirror even if destination files are newer (dangerous)"; it sends every file, exactly as `--ignore-times` does, on `copy` too; with `--checksum` or `--size-only` it wins in silence |
| H3 | `--delete-scope` | accepted and ignored by `copy` and `move` |
| H4 | `--dry-run` | "Perform a dry run without making changes"; refused with any daemon end and by `move`, and the help says neither (`REMOTE_DRY_RUN.md` is the draft that would lift the first) |
| H5 | `check` | takes local paths only, and a daemon path fails as "source path does not exist"; it calls times within 2 s the same, which is not `copy`'s rule, so after `copy` leaves a newer same-size file `check` reports it differs |
| H6 | blank help | `check`'s `--include`, `--files-from`, `--min-size`, `--max-size`, `--min-age`, `--max-age`; `list-modules --json`; `profile --json`, `--limit` |
| H7 | sizes | `--min-size 100K`: K is 1000, unsaid, and `3k` is refused; `find -size 3k` is 3 KiB |
| H8 | `completions` | "Fetch remote path completions"; it also writes shell scripts, and its examples print as one line |
| H9 | notes for developers in a user's help | `--diagnostics-counter-file` (a script's name, "audit-l39", "hide_short_help = true…"); `--null` ("**Restrictions** (R54-F1)"); `--detach`'s list run together |
| H10 | daemon `--root` | "when no modules are defined"; the root is served beside modules too |
| H11 | daemon `--config` | names `/etc/blit/config.toml` only; Windows reads `C:\ProgramData\Blit\config.toml` |
| H12 | daemon `--no-server-checksums` | "clients will transfer files for local verification"; `--checksum` is refused (`CHECKSUM_DISABLED`), in words that name a key that does not exist (`server_checksums_enabled`; the key is `no_server_checksums`) |
| H13 | daemon `--metrics` | "No exposure mechanism today"; it prints `[metrics]` lines and feeds `blit jobs list HOST` |
| H14 | `ls`'s alias `list` | hidden from help; the manual keeps it in one clause |
| H15 | daemon `motd`, a module's `comment` | the first is printed only on the daemon's own output, the second never shown |
| H16 | where a daemon keeps things | `recents.jsonl` goes to the user's configuration folder even when a state directory is set; job logs go to the state directory |
| H17 | the name | the daemon calls itself "blit v2" and prints `blitd v2 listening`; its version is 1.0.0 |

### One thing, several ways

| # | What | The ways |
|---|---|---|
| C1 | exit status 2 | a command line that cannot be read (every command); files that did not land (`copy`, `mirror`); a path not listed (`ls`); could not compare (`check`); unsupported (`jobs cancel`); not found (`jobs watch`) |
| C2 | one situation, two statuses | files failed: `jobs watch` 1, `copy` 2; an ID not found: `watch` 2, `cancel` 1; a refused operator: `find` 1, a refused option of `ls`/`du`/`df`/`rm` 2 |
| C3 | seconds, named four ways | `scan --wait <WAIT>`, a transfer's `--wait <SECS>`, `--retry-wait <SECONDS>`, `--timeout-secs` |
| C4 | the last line of a run | "Copy complete" (local), "Transfer complete" (push), "Pull complete", "Delegated remote-to-remote transfer complete"; a local `move` says "Copy complete"; nothing to do is "Up to date: N files examined" for `copy` and "Copied: 0 file(s)" for `mirror`; after a retry that failed the last line still says "Up to date … 0 changed" with exit 2 |
| C5 | messages that mislead | a list's line that names nothing is "missing at retry (not found by the retry scan)" on the first pass, and each waits the default 30 s; `--detach` always prints "retries ignored" at the default; a daemon address warning printed three times |
| C6 | how an error looks | a user's mistake carries `Location: crates/…` and a backtrace hint; a link that leads out is a "PROTOCOL_VIOLATION"; `warning:`, `blit: warn:` and `blit: warning:` |
| C7 | small ones | `rm` "only supports remote paths" where `du`, `df`, `find` say "requires a remote path"; `completions remote` on a bad prefix shows the daemon's own path |
| C8 | a time through a daemon | kept to the whole second; between two local paths, to the nanosecond |
| C9 | a line's edges | a pattern file strips both ends of each line; a list's lines are literal (ruled 2026-11-27 for lists) |
| C10 | a destination that is a hard link | written through by a plain copy; under `--resume` replaced on Linux and macOS and written through on Windows (`TRANSFER_RULINGS.md`, Open questions) |
| C11 | what carries its time and permissions | a file does; a directory does not (`TREE_FIDELITY.md`, Open questions) |

## Intake 2 — met by the agents that fixed the first faults (2026-11-27)

Each line is an agent's report of something it met and did not fix, as received; "read" means read in the code, not run. None is ruled; none is built from here.

| # | What | Evidence | Becomes |
|---|---|---|---|
| F15 | A pull whose one file cannot be written ends the whole run, exit 1; a local copy fails that file, exit 2 | measured by the job-log fix's agent and by the working agent (`ulimit -f 128`: `session INTERNAL: receiving big.bin: … File too large`, both carriers) | `write-failure-ends-pull`, HIGH, fixed 2026-11-27 (a push too); a full disk is F5, the owner's |
| F16 | Two ways a run can still hang after cr-r46-3: a destination wedged while a resize's acknowledgement is pending; and a failed data connection is looked for only between control frames, so a long step (hashing under `--checksum`, a mirror's delete pass, a send blocked on a source that stopped reading) puts it off | read by the stall fix's agent | `cr-r49-3`, HIGH, fixed 2026-11-27 (measured by the reviewer of `combined-r49`; `stall-wake-gaps` closed into it) |
| F17 | A file whose `lstat` fails during the walk ends the scan, and the run | read by the sweep fix's agent | to be measured; a fault if so (one entry ends a run) |
| F18 | `--retry` does not try again where the failure crosses as words: a daemon-to-daemon run whose destination cannot reach its source; a name that does not resolve; a send that finds the peer gone | measured (0 retries → 0) and read | the first is `cr-r49-5`, MEDIUM, fixed 2026-11-27 (a lookup that timed out with it); the command's own connection to the destination daemon is `d2d-cli-connection-kind-lost`; a name with no address stays final |
| F19 | A link-local IPv6 source with a named zone loses the zone in the daemon-to-daemon gate | read; measured by the reviewer of `combined-r49` | `cr-r49-6`, MEDIUM, fixed 2026-11-27 |
| F20 | `blit jobs watch` lists failed files from every daemon log, with no check that the log is the job's | read by the job-log fix's agent | to be measured |
| F21 | A local `move`'s refusal of a source it cannot remove comes after the "Continue?" question, and is not made when the job is only saved (`--save`): the job is saved, then refused when run | measured by the move fix's agent | a finding, LOW |
| F22 | A `move` can leave a kept link dangling: what it points to was carried and removed | read | `TREE_FIDELITY.md` (links carried) ends it |
| F23 | A `move` whose source is named by its full path, or through `..`, removes it even when it is the directory the command was run in; only a bare `.` is kept | measured by the move fix's agent | as `rm -r` does; said in the manual, or a choice |
| F24 | Why an entry stays after a `move` is a kind in the process and words on the wire (`RmFailure`); `--json` has no field for it | read | a wire field, with the next contract raise that touches a move |

### One thing, several ways (added)

| # | What | The ways |
|---|---|---|
| C12 | "file(s)" | said of a directory that could not be read (`1 file(s) did not land …: locked: source: cannot read this directory`) |
| C13 | a time that could not be read | `ls -l` shows time 0; a transfer fails the entry (`tr-t1`); a local `move` refused over it says "scan was incomplete" |
| C14 | bytes sent | a local `--resume` reports a resumed file's whole size (`TRANSFER_RULINGS.md` T3's) |
| C15 | a link whose text ends in `/` or `..` at the destination | the kernel says "is a directory"; blit refuses in other words (refused either way) |

## Intake 3 — the sweep's second pass (2026-11-27)

A measuring agent ran the built program (the tree of `47a0ba0f`, Linux, Btrfs; daemons on the loopback only) through every verb's refusals, every summary and `--json` output, and the four routes for the same command, and read the code where it could not run it. It changed nothing. Its whole report, with the commands, is the three tables below as it wrote them; its run scripts are kept outside the repository (`target/agents/sweepread/work/scripts/`). Two things it did against its brief, said here: one `blit scan`, which asks the local network for daemons, and one lookup of a name that does not exist. **Not swept: Windows and macOS** (no host answers).

### What becomes of each fault

| # | Becomes |
|---|---|
| F17 | `scan-entry-look-ends-run`, HIGH, admitted 2026-11-27 (measured again by the working agent) — in hand |
| F25 | `check-unread-dir-silent`, HIGH, fixed 2026-11-27 (measured again by the working agent) |
| F12 | `retry-pull-lands-deeper`, HIGH, fixed 2026-11-28 |
| F26 | `move-leftover-no-report`, MEDIUM, fixed 2026-11-28 (its exit status is the owner's, with the batch) |
| F27 | `question-on-stdout`, MEDIUM, fixed 2026-11-28 |
| F9, F28 | `closed-output-endings`, MEDIUM, fixed 2026-11-28 (141 only where the command otherwise succeeded: with the batch's question on exit numbers) |
| F20 | `jobs-watch-other-pass`, MEDIUM, fixed 2026-11-28 |
| F21 | `move-refusal-late`, MEDIUM, fixed 2026-11-28 for what can be told on this machine (Linux); a read-only module is `cr-r50-3`, fixed |
| F29 | `daemon-listening-then-fails`, LOW, admitted 2026-11-27 |
| F30 | `check-file-dir-empty-name`, LOW, admitted 2026-11-27 |
| F31 | `df-drops-reason`, LOW, admitted 2026-11-27 |
| F32 | `json-transferred-zero`, LOW, admitted 2026-11-27 |
| F14, F19 | read, not measured: F19 is `cr-r49-6`; F14 needs a network to measure and stays here |
| F23 | a choice — the owner's batch |
| H18–H29, C16–C39 | the sweep's slices, drawn when the batch is answered; a wording that says what is not so is mended as its command is next touched |

### The ledger's open entries, measured again

| # | At this build | Evidence |
|---|---|---|
| F9 | **So, with five endings now.** Into a reader that closes its input at once, `closed(){ exec 0<&-; sleep 1; }`: <br>• exit **101**, a panic (`The application panicked (crashed). Message: failed printing to stdout: Broken pipe`): `copy` (local and push), `copy --json`, `find --json`, `list-modules`, `check`, `completions shell bash` (panic inside clap_complete), `completions remote`, `profile`, `diagnostics dump`<br>• exit **1** (`Error: 0: Broken pipe (os error 32)`): `jobs list`, `jobs list --json`, `du`, `df`, `jobs log`<br>• exit **141**: `find`<br>• exit **0**: `ls`, `ls -l`, `--help`<br>With `\| head -1` the copy's summary fits before `head` exits, so `copy` exits 0 three times in three (racy); `jobs list` exits 1 and `find` 141. The exit 134 in the ledger was not seen. Files still landed: `copy -v H:/m/f9many/ ./c/f9pull/ \| closed` exits 101 with 300 of 300 landed, and push `-v` exits 101 with 4 of 4 landed. A new consequence is F28. | `p "copy local" blit copy ./c/f9src/ ./c/f9dst1/` and the rest of the batch in the F9 run |
| F12 | **So.** In the measurement below, d1 was stopped while the pull was running and started again within `--wait` (3 seconds). <br>• Attempt 1 wrote into `./c/f12dst/`. <br>• Attempt 2 printed `starting copy 127.0.0.1:47311:/m/f12/src -> ./c/f12dst/src` and wrote the whole tree under `c/f12dst/src/`. <br>• The run ended with exit **0** and `Pull complete: 21 file(s), 3145728051 bytes -> ./c/f12dst/src.` <br>• The 20 small files of attempt 1 stayed at `c/f12dst/f*.txt`, beside `c/f12dst/src/`, so the tree is there twice. | `blit copy --retry 1 --wait 3 H:/m/f12/src ./c/f12dst &` (`src` holds a 3000 MiB file and 20 small ones); poll until `c/f12dst` exists; `dstop d1; dstart d1 47311`. On stderr: `blit: transfer failed, retrying (1/1) in 3s: … socket closed inside a file record body`. |
| F14 | **So (read, not measured).** The advertisement is built with no address and `.enable_addr_auto()`, and `AdvertiseOptions` has no bind field. With `--bind 127.0.0.1` it would therefore name every interface's address. Measuring it would mean sending multicast on the LAN. | read `crates/blit-core/src/mdns.rs:175-184` (`ServiceInfo::new(…, (), options.port, …).enable_addr_auto()`) and `:81-89` |
| F17 | **So: a fault, HIGH.** One entry whose `lstat` fails (a directory with read and no search, mode 644) ends the run with exit 1, and nothing is copied. This holds on all four routes, and for `mirror`, `move` and `check`. `ls -l`, `du` and `find` on the same tree go on past it as their namesakes do. | `mkdir -p s/rnox s/ok; echo h > s/rnox/hidden1.txt; echo o > s/ok/o.txt; echo t > s/top.txt; chmod 644 s/rnox; blit copy --retries 0 ./s/ ./o/` → exit 1, `session INTERNAL: stat file …/rnox/hidden1.txt: … Permission denied`, no `o/`. Route runs: `route4 copy lstat f17 --retries 0` (push, pull and d2d the same; the pull and d2d errors print the daemon's own disk path). `route4 mirror lstat …` exits 1 on all routes and deletes nothing. `move` exits 1 and the source stays. `check` exits 1 with `stat file …`. `blit ls -l H:/m/f17adm/rnox/` exits 1, printing `? ?  ? hidden1.txt` and a `cannot access` line for each entry. |
| F19 | **So (read, not measured).** The gate resolves the source into `IpAddr` (`addrs.map(\|sa\| sa.ip())`), which drops an IPv6 scope ID, and then builds `SocketAddr::new(ip, port)`, whose zone is 0. A link-local `fe80::…%eth0` source is dialed without its zone. Measuring it needs a link-local address and a daemon bound off loopback. | read `crates/blit-daemon/src/delegation_gate.rs:272`, `:342`, `:383` |
| F20 | **So.** One d2d run had a main pass (2 files failed) and a retry pass in which `noread.txt` was made readable and landed. <br>• `jobs watch` on the retry pass names `noread.txt`, a file that pass landed: `blit: 1 file(s) failed in transfer t1795816055999-33: noread.txt: source: cannot open … noreaddir: … (the job's log names 2 of the 1 failed file(s))`, exit 1. <br>• `blit jobs log H2 t1795816055999-33` prints the main pass's log (`attempt 1`, `FAILED noread.txt`). | `blit copy -v --retries 1 --retry-wait 4 H:/m/f20/src/ H2:/m/f20/ &`; after 2 s, `chmod 644 …/noread.txt`; `blit jobs watch --timeout-secs 5 H2 t1795816055999-33` |
| F21 | **So, and wider.** A move refuses up front only a link, `..` or a root (read `crates/blit-cli/src/transfers/mod.rs:1117`, `refuse_a_local_source_a_move_cannot_remove`). <br>• Answering `y` with the source's parent read-only: the question is asked, the file is copied, `src/a.txt` is removed and `src` stays, exit 1: `cannot remove './c/f21/ro/src': Permission denied; 1 entries were removed`. <br>• From a read-only module, pull and d2d alike: everything is copied and then `module 'ro' is read-only`, exit 1. The source stays whole and the destination holds a full copy. <br>• `--save` saves the job first: `blit: saved job f21job…` and then the refusal. A refused option is not saved, as the manual says. | `printf 'y\n' \| blit move ./c/f21/ro/src ./c/f21/dst` (`chmod 555 c/f21/ro`); `blit move -y --save f21job …`; `blit move -y H:/ro/sub/ ./ref/mvro/` → `ref/mvro/r.txt` present, `d1/ro/sub/r.txt` present; `blit move -y H:/ro/sub/ H2:/m/mvro/` the same |
| F23 | **So.** From inside the source: `blit move -y $PWD ../dst` and `blit move -y ../src ../dst` remove the current directory, exit 0. `blit move -y . ../dst` and `blit move -y ./ ../dst` keep it, empty. | the four runs under `c/f23/` |

Still so, met along the way. One line each; the command is in the session.

- **C4.** The closing lines are still:
  - local `Copy complete in …` and `• Copied: …`
  - push `Transfer complete: …` and `Destination: …`
  - pull `Pull complete: … -> …/.`
  - d2d `Delegated remote-to-remote transfer complete: … (zero-copy 0 bytes) …`
  - a local `move` says `Copy complete`.
- **C5.**
  - The warning about a daemon-like local path is printed three times (`blit copy ./ref/dir/ 127.0.0.1:47311//tmpx/`).
  - A list line that names nothing gives `missing at retry (not found by the retry scan)` on the first pass and takes `in 30.02s`.
  - `--detach` prints `retry passes are not applied … (--retries 1 ignored)`.
- **C6.**
  - `Location: crates/…` and the backtrace hint follow every user mistake.
  - Warnings come as `blit: warn:` and as `blit: warning:` (`this run's job is not kept`).
- **C7.**
  - `rm` says "only supports remote paths".
  - `completions remote` names the daemon's disk path (`read_dir /home/…/d1/m/nope`).
- **C8.** A time through a daemon lands as `.000000000`.
- **H3.** `--delete-scope all` is accepted by `copy` and `move`, exit 0.
- **H4.** Every route with a daemon end says `--dry-run is not supported for remote transfers`.
- **H5.** `blit check H:/m/push1/ ./ref/dir/` gives `source path does not exist: 127.0.0.1:47311:/m/push1/`.
- **H6.** `check --help` still has a blank text under `--include`, `--files-from`, `--min-size`, `--max-size`, `--min-age` and `--max-age`. So do `list-modules --json`, and `profile`'s `--json` and `--limit`.
- **H7.** `--min-size 3k` → `invalid size number: 3k`.
- **H8, H9.** The help texts are unchanged.
- **H10–H13, H17.** The daemon's `--help` lines are as the ledger quotes them. `Remote transfer daemon for blit v2` and `blitd v2 listening on …` are unchanged.
- **F18.** `--retry 1` against an unresolvable name makes one attempt.
- **Fixed and confirmed.**
  - F6: a refused connection is now tried again (`blit: transfer failed, retrying (1/1) in 1s: … Connection refused`).
  - F3: an unreadable directory gives exit 2 on all four routes, and `mirror` deletes nothing.
  - F7: an unknown daemon key stops the daemon (`line 4: unknown key `readonly` in [[module]] #1 … did you mean `read_only`?`, exit 1).
- **Known and scheduled.**
  - Links, empty directories and FIFOs are not carried, on all four routes, exit 0 (`route4 copy links|empty|fifo`).
  - A move leaves them, names each one and exits 1, on all four routes.


### Faults

| # | Severity | What | Smallest reproduction and what it printed |
|---|---|---|---|
| F25 | **HIGH** | `check` passes over a directory it cannot read, in silence. <br>• Both sides unreadable: it reports **`no differences found`, exit 0**, though the contents differ. <br>• Only one side unreadable: it reports the files there as **missing** on that side. No error is given and the exit is 1 rather than 2 ("could not compare"). <br>• A copy of the same source names the directory as a failure and exits 2. | `mkdir -p s/locked d/locked; echo one > s/locked/x.txt; echo DIFFERENT > d/locked/x.txt; chmod 000 s/locked d/locked; blit check ./s/ ./d/` → `Check complete: 0 files match, no differences found.`, exit 0 (the same with `-c`). <br>Source side only: `Missing on source (1): - locked/x.txt`, exit 1, `"errors": []` under `--json`. <br>Contrast: `blit copy --retries 0 ./s/ ./o/` → `locked: source: cannot read this directory`, exit 2. <br>Read: `crates/blit-core/src/check.rs:68-85` takes `enumerate_local` entries only. |
| F26 | MEDIUM | A `move` that leaves anything behind (a link, an empty directory) prints **no summary of what it moved**, only an error, exit 1. Under `--json` it prints **nothing on standard output**, though it copied files and removed them from the source. This is the same on all four routes. | `mkdir -p s/emptyd s/full; echo f > s/full/f.txt; blit move -y --json ./s/ ./o/` → stdout empty; stderr `Error: 0: cannot remove '…/s/emptyd': it is a directory nothing was carried into …; 2 entries were removed`; exit 1; `o/full/f.txt` landed and `s/full` is gone. `route4 move empty mvj_empty -y --json` gives the same on every route. |
| F27 | MEDIUM | `mirror`, `move`, `rm` and `find -delete` write their **question on standard output**. With `--json` the document can then not be parsed. When standard output goes to a file or a pipe, the question goes with it. **Assumption, not measured on a terminal:** the person at the terminal does not see it, and the command waits for an answer. | `printf 'y\n' \| blit mirror --json ./c/q2/ ./c/q2o2/ 2>/dev/null \| python3 -c 'import json,sys; json.load(sys.stdin)'` → `JSONDecodeError: Expecting value: line 1 column 1`; stdout begins `Mirror will delete extraneous files at destination './c/q2o/'. Continue? [y/N]: {`. <br>The same with `rm --json H:/m/q3/a`. |
| F28 | LOW–MEDIUM | A local run that died on a closed output (F9's panic) **disappears from `jobs list`**. <br>• Its directory holds `ID.lock` and `ID.spec.json` and no `ID.run.json`. <br>• `jobs retry ID` says `no job … on this machine`. <br>• `jobs log ID` shows it, ending `interrupted: the run ended without closing its log`. <br>• A push that died the same way is listed as `interrupted: its command stopped before the run ended`. <br>The files landed. | `blit copy -v ./c/f9src/ ./c/f9dst3/ \| (exec 0<&-; sleep 1)` → exit 101, job `f1657a04…`. <br>`blit jobs list \| grep f1657a04` finds nothing (54 specs on disk, 51 jobs listed; the other two missing ones also died this way). <br>`blit jobs retry f1657a04ad73e689ad21e2f791e09563` → exit 1, `no job … on this machine`. |
| F29 | LOW | The daemon **says it is listening and then fails**, exit 1. | Start a second daemon on a port in use, `blit-daemon --config dcfg/d1.toml --bind 127.0.0.1 --port 47311 --no-mdns` → `blitd v2 listening on 127.0.0.1:47311` then `Error: transport error Caused by: Address already in use (os error 98)`, exit 1. |
| F30 | LOW | `check FILE DIR` lists an **empty name** as missing on the destination. | `blit check ./c/wk/file.txt ./c/wk/srcd/` → `Missing on destination (1):` and `  + ` with nothing after it; `--json` → `"missing_on_dest": [""]`. |
| F31 | LOW | `df` drops the reason a daemon could not be reached; every other verb gives the reason. | `blit df HX:/m/` → `blit df: 127.0.0.1:47399:/m/: connecting to http://127.0.0.1:47399`, exit 1, with no "Connection refused". The same for an unresolved name. Contrast: `blit rm -y HX:/m/x` → `… connecting to http://127.0.0.1:47399: transport error: tcp connect error: tcp connect error: Connection refused (os error 111)`. |
| F32 | LOW | Several summaries state facts that are not true. <br>• **`--json` `outcome: "transferred"` with `files_transferred: 0`** under `--checksum` or `--size-only` when nothing was to do. Without those options the outcome is `up_to_date`. <br>• `jobs export ID ./c/` (a directory) fails with `writing ./c/: Not a directory (os error 20)`. | `route4 copy plain nd_cmp` (local route), then `NORESET=1 route4 copy plain nd_cmp --json --checksum` → `"files_transferred": 0`, `"outcome": "transferred"`. <br>`blit jobs export 03be852d… ./c/` → exit 1, `Not a directory`. |

These are already known and not counted again: F12, F17, F20, F21 and F23 (part 0).


### Help or manual that says what is not so

| # | Where | What it says | What is so |
|---|---|---|---|
| H18 | manual, EXIT STATUS | `2` means "a value that is not allowed" | Only values the argument parser checks exit 2: `--retries -1`, and a job name with `/` or a space. Values blit checks itself exit **1** with an error report: `--min-size 3k`, `--min-age 0`, a bad glob (`--exclude '['`, `--exclude '[aé]'`), `find -maxdepth abc`, `find -size 3q`, `find -type x`. |
| H19 | manual, `ls` | "`2` the path itself could not be listed" | That holds for a missing path (`blit ls H:/m/nope` → 2). It does not hold for an unknown module (`blit ls H:/zz/` → 1), a daemon that is not there (`blit ls HX:/m/` → 1) or `HOST:/` (`blit ls H:/` → 1). None of those uses `ls` words; each is a numbered error report. |
| H20 | manual, `find` | "`141` the reader of its output went away" | Without `--json`, yes. `find --json` into a closed reader exits **101** (panic). The manual names no ending for any other command (F9). |
| H21 | the `move` refusals | `--ignore-existing`, the filters and `--detach` each end "then `blit rm` the source manually" | For a local source, `blit rm` refuses: `blit rm -y ./ref/dir/f` → `` `blit rm` only supports remote paths (received local path: ./ref/dir/f) ``. |
| H22 | `check --help` ("verifies that a destination tree matches what `blit copy` or `blit mirror` would have produced"); manual, `check` ("`2` a file could not be compared") | (as quoted) | Given the arguments of the copy that made the destination, `check` compares other trees (C32). An unreadable directory is never reported (F25). |
| H23 | manual, TRANSFER OPTIONS `--json` | "print the summary on standard output as one JSON object" | A `move` that leaves an entry prints none (F26). `mirror` without `-y` puts its question first (F27). |
| H24 | manual, `jobs log HOST JOB_ID` | "from the daemon on HOST for its transfer ID" | It prints every log of the run that the transfer belongs to: the main pass for a retry pass's ID, headed `(attempt 1)` (F20). |
| H25 | `copy --help`, `-y` | "Skip confirmation prompt for destructive operations (mirror deletions, move)", shown on `copy` | `copy` asks nothing. `blit copy -y ./ref/dir/ ./ref/cy/` is accepted and ignored, exit 0 (with H3). |
| H26 | manual, `diagnostics perf --limit` | "0 for all" | `blit diagnostics perf --limit 0` → `Performance history (showing up to 0 entries): 163`. `profile --limit 0` lists all. |
| H27 | every verb's "did not land" closing line | "Everything else in the manifest landed; re-run the same command to converge." | It is printed whatever the cause, including causes a re-run cannot fix: a file where the source has a directory (`route4 copy conflict cp_conf`), and a read-only destination directory (`route4 copy plain cp_rodir`). Push and pull with a directory source onto a destination file also print `affected file: a.txt — partial data at the destination is preserved; re-run the same command to converge (resume transfers only what is still missing)`, though nothing was written and a re-run fails the same way (`blit copy ./c/wk/srcd/ H:/m/wkfile.txt`). |
| H28 | the run's headline | `Source is empty: 0 files copied` | It is printed for a source that holds files, when `--files-from` names none of them (`blit copy --files-from ./ref/file.txt ./ref/dir/ ./ref/o8c/`) or when its only directory could not be read (`blit copy --retries 0 ./c/ck4/s/ ./c/ck4/o/`). |
| H29 | refusal words that name the wrong thing | (each command's message, quoted in "What is so") | • `blit completions remote H:/m` → `` requires a remote path (received local path: 127.0.0.1:47311:/m) ``. It is a remote path without its `/`. <br>• `blit ls H:/` → `module path must end with '/'`. It does end with one; the module is missing. <br>• `blit du H` → `remote target must include a module path (e.g., server:/module/path)`. That never names the root form `server://path`, which `copy` names (`remote source must include a module or root (e.g., server:/module/ or server://path)`). |


### One thing, several ways

| # | The situation | The ways it comes out (all measured; commands from the session) |
|---|---|---|
| C16 | the closing line for deletions | • local: `• Deleted: 2 file(s), 1 dir(s)`<br>• push: `Remote purge removed 3 entries.`<br>• pull: `Mirror purge removed 3 entries.`<br>• d2d: `Mirror purge removed 3 entrie(s) on destination.`<br>`--json`: local has `deleted_files` and `deleted_dirs`; the remote routes have `entries_deleted`. (`route4 mirror plain mi_plain -y` with an extra file and directory at the destination.) |
| C17 | the `--json` summary of one transfer | **local:** `operation:"copy"\|"mirror"`, `total_bytes`, `files_examined`, `outcome`, `dry_run`, `duration_ms`, `source`, `deleted_files`/`deleted_dirs`, `files_repaired`; no resumed count.<br>**push and pull:** `operation:"push"\|"pull"`, `bytes_transferred`, `entries_deleted`, `files_resumed`, `tcp_fallback`; no `source`, `outcome` or duration.<br>**d2d:** `operation:"delegated_pull"`, `bytes_zero_copy`, `source`, `source_peer_observed`; no resumed count.<br>`operation` is the **verb** locally and the **route** remotely, so a `mirror` push says `"push"` and the verb is lost. The same facts have still other names elsewhere: `jobs watch --json` and `jobs list HOST --json` use `bytes`, `files`, `tcp_fallback_used`, `state`/`ok`, `start_unix_ms`; the local job record uses `files_copied`, `bytes_copied`, `files_deleted`, `started_ms`; `ls --json` uses `mtime_seconds`. |
| C18 | a failure in `--json` | • copy, mirror and move: `{relative_path, reason, path_shortened}`<br>• ls and du: `{action, path, reason}`<br>• rm: `{path, reason}` (plus `unfinished`)<br>• find: `{deleting, path, reason}`<br>• df: **no document at all**, only the text on stderr (`blit df --json H:/m/nope`)<br>`ls --json` prints the document **and** the text on stderr; du, rm and find print the document only. Each `reason` is words only; no field names the kind of failure (cf. the owner's rule that nothing is decided from prose). |
| C19 | `--json` when the command fails outright | • transfers, check, list-modules, `jobs list HOST`, `jobs log`: nothing on stdout; the error report goes to stderr.<br>• ls, du, rm, find: a document.<br>• `jobs cancel --json H nope` → `{"outcome":"not_found",…}`, exit 1.<br>• `jobs watch --json H nope` → `{"state":"not_found"}`, exit 2.<br>The last two state the same fact under two field names and two statuses. |
| C20 | `-v` | • local: planner lines (`• Planned 4 file(s)…`, `Manifest enumeration complete …`), no file names.<br>• push and pull: **every file name on stdout** before the summary.<br>• d2d: one stderr line, `blit: delegation: destination pulling from tcp:127.0.0.1:47311 (0 stream(s))`, and no names.<br>All four print the job ID line on stderr. (`route4 copy plain v_plain -v`) |
| C21 | nothing to do | **Local copy:**<br>• by default, and with `--ignore-existing` or `--resume`: `Up to date: 4 files examined, 0 changed` (`outcome: up_to_date`)<br>• with `--size-only` or `--checksum`: `Copy complete` / `• Copied: 0 file(s), 0 B` (`outcome: transferred`)<br>• with `-c --ignore-existing` on an already-copied tree: `Copied: 0 file(s)`<br>**Local mirror:** `Mirror complete` / `• Copied: 0 file(s), 0 B` (as C4 says).<br>**Push:** two lines, `Remote already up to date; nothing to upload (…)` and `Transfer complete: 0 file(s), 0 bytes.`<br>**Pull:** `Pull complete: 0 file(s), 0 bytes`.<br>**d2d:** `… transfer complete: 0 file(s), 0 bytes`. |
| C22 | a dry run's counts | `Copy (dry run) complete` / `• Copied: 3 file(s), 0 B` / `• Average: 0 B/s`. The files are what *would* be sent and the bytes are what *was* sent. `mirror --dry-run` adds `• Deleted: 1 file(s), 0 dir(s)` (nothing was deleted). JSON: `files_transferred: 3`, `total_bytes: 0`, `deleted_files: 1`, `outcome: transferred`, `dry_run: true`. The job log reads "dry run: nothing was written; it would have copied N" (read `crates/blit-core/src/run_log.rs:964`). |
| C23 | a run that finished and left something undone | • `copy` and `mirror`: the summary, then `N file(s) did not land …`, exit **2**, a JSON document.<br>• `move`: one error report, no summary, exit **1**, no JSON (F26).<br>A move names what it left as the local full path for local and push sources, and **module-relative without host or module** for pull and d2d sources (`cannot remove 's/pull/mv_links/links/lfile'`). |
| C24 | a path in a message | ls, du, df, rm and find name `HOST:/module/path` as typed. Messages relayed from a daemon name **the daemon's own disk path**: <br>• `creating /home/…/d1/m/o/push/cp_rodir/sub/b.txt: Permission denied` (push and d2d failure reasons)<br>• `enumeration root does not exist: /home/…/d1/m/nope` (pull, mirror, move and d2d of a missing source)<br>• `stat file /home/…/d1/m/…` (F17 on pull and d2d)<br>• `read_dir /home/…` (completions)<br>This extends C7. |
| C25 | a source that is not there | • local copy, mirror and move: `source path does not exist: ./nope/`, exit 1.<br>• pull, mirror, move and d2d: `session INTERNAL: enumeration root does not exist: <daemon disk path>`, exit 1, called "INTERNAL" for a user's mistake.<br>• ls: `blit ls: cannot access '…': No such file or directory`, exit 2.<br>• du, rm and find: the same words, exit 1.<br>• df: `blit df: …: No such file or directory`, exit 1.<br>• completions: `read_dir …: No such file or directory`, exit 1.<br>• check: `source path does not exist` for a daemon path that exists (H5).<br>• `diagnostics dump`: exit 0, `exists : false`. |
| C26 | an unknown module, and a read-only one | **Unknown module:**<br>• push and pull: `session MODULE_UNKNOWN: module 'zz' not found`<br>• d2d source: `source refused delegated pull: delegated transfer: session MODULE_UNKNOWN: …`<br>• d2d destination: `delegation rejected by destination daemon: module 'zz' not found`<br>• ls, du, find and completions: `module 'zz' not found` with a `Location:`<br>• df and rm: one line in the namesake's form, `blit rm: cannot remove '…': module 'zz' not found`<br>**Read-only module:**<br>• push: `session READ_ONLY: destination module is read-only`<br>• d2d: `delegation rejected by destination daemon: module 'ro' is read-only`<br>• a move from it: `module 'ro' is read-only`, **after copying** (F21)<br>• rm: `blit rm: cannot remove '…': module 'ro' is read-only`<br>• `find -delete`: an error report<br>All exit 1. |
| C27 | a daemon not there, or a name that does not resolve | • Every verb but two: a numbered chain, `connecting to http://… / transport error / tcp connect error / tcp connect error / Connection refused` (or `dns error / dns error / failed to lookup …`).<br>• rm: one line holding the whole chain.<br>• df: the first link only (F31).<br>• d2d with the source down: `destination daemon cannot reach source (…); if this host can reach both daemons, pull to a local path first, then push it`.<br>• `jobs watch` prints `Watching transfer t1 … (streaming)...` first.<br>All exit 1. |
| C28 | a local path where a daemon's is needed, and the reverse | • du, df, find and completions: `` `blit X` requires a remote path (received local path: …) ``<br>• rm: `only supports remote paths`<br>• list-modules, `jobs list`, `jobs watch` and `jobs cancel`: `parsing remote endpoint './ref' / input appears to be a local path`<br>• check given a daemon path: `source path does not exist`<br>• `list-modules H:/m/` **accepts a path and ignores it** (`Modules on 127.0.0.1:47311:/m/:`), and `ls -l H` ignores `-l`. |
| C29 | an option that does not apply to the command | • `move` refuses it by name, exit **1**: `--force`, `--size-only`, `--ignore-times`, `--ignore-case`, `--match-case`, `--ignore-existing`, filters, `--null`, `--detach`, `--dry-run`.<br>• check, ls, du, df, rm, find, jobs and list-modules refuse it as unknown, exit **2** (`check -v`, `check -y`, `check --dry-run`, `ls -r`, `du -x`, `rm -i`).<br>• `copy` takes `-y` and `--delete-scope`, and `move` takes `--delete-scope`: **accepted and ignored**, exit 0.<br>This extends C2 and H3. |
| C30 | where the answer is printed | • Transfers' summaries: stdout.<br>• `--detach`'s transfer ID and its two commands: **stderr** (stdout only under `--json`).<br>• `jobs watch`, including the outcome: **stderr** (stdout under `--json`).<br>• Saving a job: `--save` says `blit: saved job NAME (…)` on **stderr**, `jobs save` says `Saved job NAME from run …` on **stdout**.<br>• The question of mirror, move, rm and `find -delete`: **stdout** (F27). |
| C31 | a value that is refused | Values the argument parser checks: `error: invalid value …`, exit 2. Values blit checks: an error report with a `Location:`, exit 1 (the H18 list). |
| C32 | the paths `check` and `copy` take | `copy ./src ./out` with `out` an existing directory writes `out/src/a.txt`; `check ./src ./out` then reports `+ a.txt` and `- src/a.txt`, exit 1. Only `check ./src/ ./out/src/` matches. `copy` applies the trailing-slash rule; `check` takes the two paths as two roots. |
| C33 | how an error looks on stderr | • The CLI's error reports carry ANSI colour codes (`[91m…[0m`, `[35m…[0m`) even when stderr is a file or a pipe; the summary on stdout is plain in a file.<br>• The daemon's errors have another layout: `Error: … Caused by: … Location: crates/blit-daemon/src/runtime.rs:208:10`, with no numbered chain.<br>• `ls`, `du`, `df`, `rm` and `find` use the namesake's one line.<br>This extends C6. |
| C34 | a file named by an option that cannot be read | • `--files-from ./nolist`: `starting copy …`, then `blit: warning: this run's job is not kept: ./nolist: No such file …`, then `opening files-from list ./nolist: …`.<br>• `--exclude-from ./nolist`: no starting line and no job warning, then `opening pattern file ./nolist / No such file or directory`.<br>Both exit 1. |
| C35 | the resumed count | • push and pull: `(1 resumed block-wise)`, JSON `files_resumed`.<br>• local and d2d: nothing said and no field. (`route4 copy plain cpp_resume --resume` onto a partial destination.) |
| C36 | the `starting …` line | • A local destination is shown resolved (`-> ./c/ck/out/src`); a remote one as typed, minus its slash.<br>• A remote source loses the trailing slash it was typed with (`H:/m/s/pull/…/plain/` shows as `…/plain`). That is the slash that decides contents or directory.<br>• Under F12 the line changes between attempts. |
| C37 | per-file warnings on stderr, for the same two failures | • local: 4 lines (`scan skipping …`, `file failed …` twice, `tar shard member skipped, shard continues: …` — an internal word)<br>• push: 3<br>• pull: 2<br>• d2d: 0<br>(`route4 copy unread cp_unread --retries 0`) |
| C38 | `df` given `-h` and `-k` | blit always takes `-h` (`blit df -h -k H:/m/` → `Size Used Avail`). GNU `df` takes the last one given (`df -h -k .` → `1K-blocks`). |
| C39 | small wordings | • `1 entries were removed`; `entrie(s)`.<br>• A job's path is kept with `./` inside (`jobs list` shows `…/work/./c/f9src/`).<br>• "file(s)", "files", "difference(s)" and "files match" are mixed (`Check complete: 1 files match`). |


### What could not be swept, and why

- **Windows and macOS.** Out of reach. The only facts about them here come from reading `cfg` branches (F19 is Linux code read).
- **F14 (mDNS addresses).** Measuring it needs a daemon advertising on the LAN. Rule 2 requires `--no-mdns`, so it was read only. `blit scan` was run once by mistake (see "How it was measured").
- **F19 (zoned link-local source).** It needs a link-local address on a real interface and a daemon bound off loopback. Both are outside rules 2 and 3, so it was read only. IPv6 routes in general were not measured, because daemons were bound to `127.0.0.1` only.
- **Unresolvable names.** Measured once through the system resolver, then not repeated (see "How it was measured").
- **Progress output (`-p`) and the question on a real terminal.** No terminal was available, so the "the command waits unseen" half of F27 is an assumption.
- **`jobs cancel` of an active transfer.** Not run. Only "not found" and "already finished" were measured, both exit 1.
- **Already known or scheduled, so not re-proved:**
  - a full destination (F5)
  - the in-place overwrite (F2)
  - hard-linked destinations (C10)
  - `--resume` speed
  - two names for one destination file
  - links out of the destination (F4)
  - a pull whose one file cannot be written (F15)
  - the stall gaps (F16)
  - directory times (C11)
- **Two observations not chased to a cause:**
  - Why a run that died on a closed output keeps its `.lock` and loses its `.run.json` (F28). The facts are measured; the cause was not read.
  - Whether `--force` beats `--checksum`. It was accepted with `-c` (exit 0), but only against an empty destination, so it was not re-proved.

### Met while the job's notes were built (2026-11-27)

| # | What | The ways |
|---|---|---|
| C40 | the key `note` in `blit jobs list --json` | a run's row: the status of a `--detach` run ("still going on HOST"); a saved job's row: the user's note (`lj-notes`) — with the batch's question on one set of names |
| F33 | a path holding a line break makes a line of its own in `blit jobs list` | `jobs-list-raw-paths`, LOW, fixed 2026-11-28 |

### Met while the night's fixes were made (2026-11-27)

| # | What | Becomes |
|---|---|---|
| F34 | a `move` from a daemon copies nothing over a directory it cannot read; a push and a local move copy the rest and try again | `pull-move-unread-dir-copies-nothing`, MEDIUM, admitted |
| F35 | an entry the run did not select — vanished, or not to be looked at — still makes its scan incomplete | `unselected-vanished-blocks`, MEDIUM, admitted |
| F36 | that a mirror withheld its deletions is a warning line only; the summary and `--json` have no word of it | with `move-leftover-no-report` and the batch's question on one report |
| F37 | when a run does end on a write (out of room, `--force-grpc`) the command says "partial data at the destination is preserved; re-run…": not so for a single file, whose partial is removed | a wording (H27) |
| F38 | `small_file_probe_is_complete_and_inert_across_roles_and_carriers` timed out once in an agent's suite at a load of about 11, and not in 47 runs after | watched for in the gates; a finding if met again |
| C41 | a `move` kept by a failed file exits 1; a copy with failed files exits 2; since T2 a move kept by a clash exits 2 | the batch's question on exit numbers |
| C42 | why a link out of the destination failed a file is a kind at the destination and words on the wire: a retry pass tries it again and it fails again | the batch's question on one report (a failure's kind in `--json`) |

### Met while round two's fixes were made (2026-11-28)

| # | What | Becomes |
|---|---|---|
| F39 | `check` does not report a destination file where the source has a directory | `check-dir-vs-file-missed`, MEDIUM, fixed 2026-11-28 |
| F40 | between two daemons the command's own connection to the destination daemon is not retried when it is reset | `d2d-cli-connection-kind-lost`, MEDIUM, fixed 2026-11-28 (not for a detached transfer) |
| F41 | a connection lost in the middle of a message is not retried on any route; lost between messages, it is | `retry-not-on-mid-frame-loss`, MEDIUM, admitted |
| F42 | the question before a deletion is asked again on each attempt `--retry` makes | `retry-asks-again`, MEDIUM, measured and fixed 2026-11-28 |
| F43 | two daemons sharing a folder can tear the recent-transfers file | `recents-shared-temp-name`, LOW, fixed 2026-11-28 |
| C43 | 141 when nobody reads | only where the command otherwise succeeded; the system's tools end 141 whatever came before — the batch's question on exit numbers |
| C44 | a root `check` cannot read | exit 1, the status it also gives for "differences were found" — the same question |
| C45 | a failure with nothing copied, locally | `Copy complete … Copied: 0 file(s)`, `"outcome": "transferred"`: no word there is true — the batch's question on one report |
| C46 | `du`, `ls`, `find`, `completions`, `list-modules` for a daemon that is not there | a numbered report of several lines with a source location; `rm` and `df` one line (C27) |
| C47 | a move's `left_at_source` | a kind on this machine and on a push; the daemon's words only on a pull and between daemons (a wire field, with the next raise that touches a move) |

### Met while round three's small fixes were made (2026-11-28)

| # | What | Becomes |
|---|---|---|
| F44 | a connection lost while blit is sending, at the start of a transfer, is not retried | `send-side-close-no-kind`, MEDIUM, fixed 2026-11-28 |
| F45 | two processes trimming the performance history at once can tear it | `perf-history-shared-temp-name`, LOW, fixed 2026-11-28 |
| F41 | (above) a connection cut in the middle of a message | measured again: no structured fact at any layer — the batch's twelfth question |
| C48 | a `--detach`ed daemon-to-daemon transfer whose connection to the destination is lost | not tried again, on purpose: the destination may be running it |

### Met while the rooted read and the later retry were built (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C49 | `mirror`, a folder on the way to an entry replaced by a link while it deletes: the delete pass ends with an error | the batch's thirteenth question |
| C50 | a retry of a run recorded by an earlier blit; an identity across a remount; an up-to-date file come since | the batch's fourteenth to sixteenth questions |
| C51 | an older blit reads a run's record written by a newer one as "a damaged blit-run-record document" — every field the record has gained has had that effect | to be said in the manual with the records' other words (`TRANSFER_RULINGS` T5); not a fault of this build |
| F46 | the library's local session, given a destination root that is not yet made, ends INTERNAL on a source failure met before any directory is made | the command makes the root first (measured: contained, exit 2); a caller of the library alone — noted, not admitted |
| F47 | the walk at the source goes by path: a directory exchanged for a link while it is walked can list an outside tree's names and sizes (their bytes are refused by the rooted read) | the rest of `TREE_FIDELITY` slice 2 |
| F48 | a run with a clash ends "re-run the same command to converge", which never settles a clash; a retry that sends nothing says "Source is empty" | `clash-rerun-words` and `tr-t2f`, fixed 2026-11-28 |
| F49 | the whole summary message with every bounded list full came to 3.89 MiB of the 4 MiB a message may be, unguarded | `tr-t2e`, fixed 2026-11-28: guarded with 512 KiB to spare |
| F50 | records appended to the performance history by two commands at once tear each other (a record is written in two writes) | `perf-history-append-two-writes`, LOW, fixed 2026-11-28 |
| C52 | a performance record written at the instant another command trims the history can be lost (22 in 20,000 on Btrfs, measured) | said, not asked: left so — a lock between commands is more machinery than a record that only tunes the planner is worth |

### Met while the performance history's appends were fixed (2026-11-28)

| # | What | Becomes |
|---|---|---|
| F51 | two commands settling at once can tear the planner's seed file, or lose one's update | `seed-store-shared-temp-name`, LOW, made to happen and fixed 2026-11-28 |
| F52 | the performance history's settings are emptied before they are written, and a reader at that moment takes the defaults | `perf-settings-truncated-in-place`, LOW, made to happen and fixed 2026-11-28 |
| F53 | one line that is not text stops the performance history's trimming for good | `perf-rotation-stops-on-bad-line`, LOW, made to happen and fixed 2026-11-28 |
| F54 | a record appended after a cut-off last line is joined to it and lost | `perf-append-after-cut-line`, LOW, made to happen and fixed 2026-11-28 |
| F55 | one byte that is not text empties the daemon's recent-transfers list | `recents-load-one-bad-byte`, LOW, made to happen and fixed 2026-11-28 |

### Met while the program's own files were mended (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C53 | a settings file that cannot be read gets three different answers | the batch's seventeenth question |
| C54 | of two commands finishing at once, one's update of the planner's seeds is lost (measured), as a history record written at the instant of a trim is | said, not asked: left so — the seeds are hints measured before they are used; one lock between commands would close both and is more machinery than they are worth |
| C55 | a temporary file left by a command killed in the middle of a rewrite (seeds, settings, history, recent transfers) is never swept | noted: a few bytes each, named apart from the files they were for |
| C56 | the daemon's own settings file has no command that sets it | with the seventeenth question |

### Met while the held parent was built for every Unix (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C60 | a destination folder on a daemon renamed away during a run, another put at its name: blit goes on writing into the folder it began on (nothing reaches outside, or into the new one) and reports those files as not copied, or ends as for a destination that is gone | said, not asked: left so — the files are not at the path that was named, which is what "not copied" says |
| F78 | a daemon pulling from another daemon still holds its destination by its path | landed 2026-11-28 (`tf-2h`) |
| F79 | `mirror`'s delete pass on a daemon reaches its root again by its path as the pass begins | landed 2026-11-28 (`tf-2i`), for every route |
| F80 | macOS's copy between two local folders probes, clones, makes and stamps its destination by name | blocked: it can be written only where it can be run |

## Intake 4 — the sweep's third pass: IPv6 daemons, `jobs cancel`, a real terminal (2026-11-28)

Measured by an agent that ran the release build of `b319a4ac` as a user would and changed nothing: daemons bound to `::1`, `::`, a link-local address and a local one; transfers cancelled and interrupted in every phase, through relays that slow a link; every command under a pseudo-terminal of 40, 80 and 200 columns. Twenty-two faults, each admitted with its record; three questions for the owner.

| # | What | Becomes |
|---|---|---|
| F56 | an IPv6 address without brackets is read as another address and dialled | `ipv6-unbracketed-misread`, MEDIUM, fixed 2026-11-28 |
| F57 | `--bind`, the client and the allowlist each read a zone differently; an allowlist entry with a zone is accepted and admits nothing | `ipv6-zone-three-readings`, MEDIUM, fixed 2026-11-28 |
| F58 | the daemon's log line for a delegated pull is the one place an endpoint is not written `HOST:PORT:/MODULE/PATH` | `daemon-log-source-form`, LOW, fixed 2026-11-28 |
| F59 | `-v` lists a single pulled file as an empty line | `pull-v-single-file-empty-name`, LOW, fixed 2026-11-28 |
| F60 | a dual-stack daemon judges and prints IPv4 peers in mapped form: loopback may not cancel | `mapped-ipv4-not-loopback`, MEDIUM, fixed 2026-11-28 |
| F61 | an attached run that is cancelled records 0 copied and 0 deleted whatever landed or was deleted | `cancelled-record-zero-counts`, MEDIUM, fixed 2026-11-28 |
| F62 | a retry of a cancelled or interrupted run says "failed no files; nothing to retry" and exits 0 | `retry-of-unfinished-run-noop`, HIGH, fixed 2026-11-28 |
| F63 | a cancel is told six ways, twice as something else, and `--json` carries it only as words | `cancel-has-no-kind`, MEDIUM, fixed 2026-11-28 |
| F64 | a pull reported cancelled keeps changing the destination for 13 to 16 s | `cancelled-pull-keeps-writing`, MEDIUM, fixed 2026-11-28 |
| F65 | an in-stream push under `--resume` that is cut leaves nothing: the manual says the partial stays | `resume-push-cut-leaves-no-partial`, MEDIUM, fixed 2026-11-28 |
| F66 | the in-stream carrier has no stall limit at the client: a silent link hangs the command for good | `grpc-carrier-no-stall-limit`, HIGH, fixed 2026-11-28 |
| F67 | a refused cancel exits 1 (the manual's "no such ID"), prints no JSON, and the rule is nowhere said | `cancel-refusal-wrong-exit`, MEDIUM, fixed 2026-11-28 |
| F68 | the retry wait looks like a hang; its record says "listed above" | `retry-wait-silent`, LOW, fixed 2026-11-28 |
| F69 | `jobs list HOST` orders text and `--json` oppositely | `jobs-list-json-order`, LOW, fixed 2026-11-28 |
| F70 | `jobs watch` restarts the transfer's counts at zero when it attaches | `jobs-watch-counts-from-watch-start`, LOW, fixed 2026-11-28 |
| F71 | names with control characters reach the terminal raw from listings, `-v` lists and remote warnings; one name is shown three ways | `names-raw-on-terminal`, HIGH, fixed 2026-11-28 (what blit says for people; the listing verbs wait for the owner) |
| F72 | `-p` draws two different displays, and the remote one overruns 80 columns | `remote-progress-not-fitted`, MEDIUM, fixed 2026-11-28 |
| F73 | a push's progress counts what was sent, not what landed | `remote-progress-counts-sent`, LOW, fixed 2026-11-28 |
| F74 | `--json -p` prints text locally, zero bytes for every file, and different events by route | `json-progress-not-json`, MEDIUM, fixed 2026-11-28 |
| F75 | `NO_COLOR` does not reach the error report; an empty `NO_COLOR` counts as set | `color-rules-two`, LOW, fixed 2026-11-28 |
| F76 | the question's end-of-input words are wrong at a terminal | `question-eof-words`, LOW, fixed 2026-11-28 |
| F77 | "see destination log" names nothing a person can run | `failure-block-names-no-log-command`, LOW, fixed 2026-11-28 |
| C57 | a command blit prints to be pasted (`blit jobs cancel [::1]:47602 ID`) is not quoted: zsh refuses it, and bash takes it for a pattern | the batch's twenty-first question |
| C58 | Ctrl-C in the main pass ends the command at once: files being written are left half written (a rerun mends them), and the daemon tells a client that went away in two different ways | the batch's twenty-second question |
| C59 | the listing verbs print a name as it is on a terminal, by the manual's own rule | the batch's twenty-third question (with `names-raw-on-terminal`) |

Found RIGHT, so known to be covered: every address form the manual gives, on every verb; a name that resolves to both families falling through to the one that answers; the data plane going to the address the control connection reached; daemon to daemon across families; a cancel's own words and status; a `move` cancelled during its copy keeping its whole source; a `mirror` cancelled before its delete pass deleting nothing; the question's place, its answers, and its ends.

### Met while the address faults were fixed (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C61 | a bare word that is an IPv6 address not ending like a port is a local folder's name for a transfer and refused by `list-modules` and `jobs` | the batch's twenty-fourth question |
| C62 | an allowlist entry cannot limit an address to one interface; one written with an interface stops the daemon at start (the first build read it as the address on any interface, which admits more than was written, and was sent back) | built so; honouring the interface is not built |
| C63 | `--json` of a transfer of one file reports the file under an empty path, as its record and log do by design | noted |
| C64 | `blit completions remote` reads its operand another way and calls a refused address a local path; `blit-daemon --help` describes `--bind` as a host or address though a host name is refused; the daemon's own push and pull log lines name the client by its passing port | noted, small |
| C65 | a test that fails if ANYTHING answers on one loopback port (`a_session_data_plane_listens_only_where_its_control_connection_arrived`) failed once on the shared machine and passed five times alone | a watch item |

## Still to sweep

The third pass is made (Intake 4). Owed before the sweep is called made: Windows and macOS, where a host answers; a second machine (the cancel's owner rule, an IPv6-only host); a terminal emulator of the owner's own.

### Met while the terminal faults were fixed (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C66 | `-v` lists files on a local copy off a terminal too (it listed them only where a progress line was drawn); a push's and a pull's `-v` list and progress lines are on standard error, where the local route always had them, and the "[progress]" lines on standard output are gone | said, not asked: landed with remote-progress-not-fitted, in the CHANGELOG; what is left is the batch's ninth question (daemon to daemon) |
| C67 | `--json` has two forms for the bytes of a name that is not UTF-8: an array (`bytes`) in a transfer's `failures`, `clashes` and progress events; an escaped string (`raw`) in the listing verbs | noted: one form is a change of a published output, for the owner when that JSON is next touched |
| C68 | `file_complete`'s size was called `bytes` and was always 0; it is `size`, and `bytes` is the name's, as in `failures` | said, not asked: the old field never held a size |
| C69 | under `--json -p` a warning and `-v`'s run-ID line are still text on standard error | noted |
| C70 | `rm`'s and `find -delete`'s per-entry error lines and `df`'s first column print names as they are, as the listing verbs do | with the batch's twenty-third question |
| F81 | between two daemons there is no `file_complete` event and `-v` lists no file: the delegated progress message carries running totals only | a per-file completion on the wire; with the batch's ninth question |
| F82 | a push's progress counts what was sent, never what landed: the destination says nothing of each file until its closing summary | said by the display (`sending`, `counted`); showing what landed is a wire change, not scheduled |

### Met while slice 2's remainders were built (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C71 | the guard of the destination session's stack (`stack_budget`, the in-stream pull-shaped case) passes at 256 KiB and overflows at 254 on master (Linux, a debug build): any growth of that session's frame trips it | a watch item: where it trips, what grew is moved off the frame; the budget is not raised |
| C72 | the walks disagree on two corners, as before: the copy's refuses a link that climbs above its root and comes back in by name (`../module/x`), which the listing, `rm` and `find -delete` follow; a link to the root by another path through a link outside it is taken by the listing and the copy and refused by `rm` and `find -delete` | noted |
| C73 | a `mirror` whose delete pass is refused (its destination's path given to something else during the run) ends with the words of an internal session error before the reason | noted: it is said, and nothing is deleted; the words are not a person's |
| F83 | the plan `mirror` deletes by is made by a walk by path: a path exchanged during that walk and put back has a plan of something else applied beneath the held root (never outside it) | landed 2026-11-28: the plan's walk by descriptor (`tf-2k`) and from the directory the run holds (`tf-2l`) |

### Met while the cancel and stall faults were fixed (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C74 | a run made with `--ignore-existing` whose command is killed in the middle of a file leaves that file half written, and a later run with the option — or `blit jobs retry`, which now runs an unfinished run again — keeps it | the batch's twenty-second question, amended |
| C75 | the exit status of a cancelled transfer is 1, as any failure's | the batch's sixth question |
| C76 | the retry of an unfinished `mirror` first named `blit mirror SRC DST` for the deletions — a mirror made up from the run's two paths, without its options | mended before it landed: the words name the run saved as a job and run again; a note for every command blit prints (the batch's twenty-first question) |
| C77 | on the in-stream carrier the SENDER has no stall limit of its own (a limit on its sends would end healthy `--checksum` runs): a frozen push ends at the command by keep-alive in about two minutes | said in the manual; left so |
| C78 | `jobs-daemon-words-raw`: three places in `blit jobs` printed a daemon's ID and words as they were | fixed with this batch |
| C79 | one guard of the cancel work failed once on the shared machine and passed alone and in every suite since (`the_retry_of_a_run_whose_daemon_was_gone_runs_it_again`: a port picked, then bound) | read to its cause and fixed (`retry-test-port-taken`): another test's relay was given the port the guard had let go |
| F84 | a daemon's keep-alive (20 s to answer) cuts an in-stream pull on a link slower than about 100 KB/s, with a kind `--retry` does not act on | the batch's twenty-fifth question |
| F85 | small files that travel batched together are removed when their batch ends early, with `--resume` too | said in the manual; not scheduled |
| F86 | a push whose connection is lost records that what landed is not known, and does not ask the daemon afterwards; the SOURCE daemon of a cancelled daemon-to-daemon copy records a peer's close, not a cancel | noted |

### Met while the source's walk was built (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C80 | a source directory that became a symbolic link while the source was being walked is now the link it has become: not entered, nothing said, exit 0 (it was walked through, its files failed one by one, exit 2) | said in the manual; what is not carried is said from `TREE_FIDELITY` slice 4 on |
| C81 | the walk by descriptor is not measured on macOS: by reading Apple's library, two more calls for each directory, the same for each file | for the owner once a Mac can be reached, which needs the push |
| C82 | two refusals to follow a link had no guard — the scan's own opens of an entry it had looked at, and a directory reached by name beneath a hold: with either taken out every guard stayed green | found by the working agent's mutations and guarded before landing; a mutation that takes out each no-follow is run on every slice that adds one |
| C83 | `check --checksum`'s hashing, a move's sighting of its root, and Windows' metadata are still read by path | noted |
| F87 | `tf-2m`: as `mirror`'s pass begins, the destination's own spellings of excluded and pruned names are read by path; on a disk that folds case, a path exchanged at that moment hides the spelling an excluded entry is stored under, and the entry is deleted beneath the held root where the filter decides what may be deleted | landed 2026-11-28 (`tf-2m`) |
| F88 | with a filter, the look that keeps a directory holding left-out entries is by path: an exchanged path can leave an empty directory behind, never delete wrongly | landed 2026-11-28 (`tf-2m`) |

### Met while the last of slice 2 was built (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C84 | on a disk that folds case, a plain excluded name costs `mirror` two system calls more for each directory it visits (no time shows: 58 ms and 58 ms over 946 directories) | said, not asked: the read is made in the directory the run holds |
| C85 | guards that need a filesystem that folds case run that case only under `scripts/linux/fold-run.sh`; in the ordinary gate they say on standard error that it was not run | the folding run is made after a change of names, case, patterns or `mirror`'s pass; it is a step of the working agent's gate since 2026-11-28 (C89) |
| C86 | the source side reads the SOURCE by path when it respells an absolute `--exclude` typed in another case: an exchange there can have an excluded entry copied, never anything deleted | noted |
| F89 | Windows reads all of `mirror`'s pass by path, and NTFS folds case: the fault `tf-2m` fixed stands there | blocked on a host |

### Met while directories were carried (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C87 | the agent that built slice 3 changed what a `--files-from` line naming a folder does: it made the folder, empty, and exited 0, where the line was reported not found, exit 2 | sent back before landing — a listed folder will be the folder and everything in it (`LIST_JOBS.md` rule 4), and until that is built it is a line that cannot be acted on; a retry asks again for a failed directory by a field of its own |
| C88 | two places no guard held, found by the working agent's mutations: the refusal of a directory's entry that carries a file's Windows metadata, and the count of directories on the path Windows uses | guarded before landing; both mutations are red |
| C89 | the gate runs the whole suite a third time, on a filesystem that folds case (C85's owed step) | done: it accepts one failure, the known one, and fails if a folding guard says its folding case was not run |
| C90 | the session's stack guard stood at its edge (it passed at 256 KiB and overflowed at 254), and slice 3's fields pushed it over | the opening and the summary of a session's frames ride boxed: the smallest stack that passes is 246 KiB, the budget untouched |
| C91 | the changelog and the release notes said wire contract 29; the code had been raised ten times since | both say 39 with this landing; a raise carries them from now on |
| C92 | `blit-core`'s build script reads its own directory when it is compiled: two source trees sharing one build directory compile the first tree's protocol file | noted — every agent has a build directory of its own |
| C93 | the checker dial's warm start depends on the run history: up to 11% between two identical runs of 500,000 files | noted |
| C94 | the directories to make are held in memory until the manifest is whole — one entry for each | noted |
| C95 | this session's records dated what was done on 2026-11-28 as the day after — 42 places in the plans, the review list and two finding records: the working agent's count of days ran one ahead of the clock | corrected with this entry, by the commits' own dates; the decision's ID `D-2026-11-29-1` keeps the name it was given |
| F90 | on the wire carrier a directory's entry costs a file's comparison: 20,000 directories with one file each push in 975 ms where they took 561 (pull 521 → 894); ordinary trees unchanged | landed 2026-11-28 (`diff-resolve-uncached`) |
| F91 | `tf-4c`: under a filter, `mirror` removes an empty destination directory whose source directory holds only what the filter leaves out, as it did before slice 3; `TREE_FIDELITY` D10 keeps it | landed 2026-11-28 (`tf-4c`) |
| F92 | `tf-4d`: a failed directory is counted in "N file(s) did not land" and warned of as a file | landed 2026-11-28 (`tf-4d`) |
| F93 | `tf-4e`: one file copied between two local paths to a place whose directories are not there makes them and counts none; through a daemon it counts them | landed 2026-11-28 (`tf-4e`) |
| F94 | a directory holding only links or special files is not carried, and `mirror` removes its counterpart with what is in it (as before) | slices 4 and 5 |

### Met while the comparison's cost was fixed (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C96 | the agent's first cut held a proof of containment for the whole session on every system; on Windows nothing is held, and there the path check is the only line | sent back before landing: session-long only where the session holds its root; Windows keeps a proof for each directory, as before, by the code it had |
| C97 | the timings of this fix were taken while other builds ran (load 6 to 34) | a measurement on a quiet machine is owed |
| C98 | where the root is held and its path is given to another directory in the middle of a run, a file is written beneath the hold and its completion, which looks by the destination's path, finds another file there, removes the copy and fails that entry | noted: nothing outside, nothing left behind; the completion's look is one of the reads still made by path |
| C99 | the first gate of this landing failed once: a test of the source's own error reporting, in the run where case folds, under another agent's load; 180 runs of it alone, with the fix and without, did not fail | read to its cause and fixed first as `send-worker-cause-lost`: the first asker to join a failed send pipeline was given the failure and the slot left empty; the main checkout was put back by reversing exactly the patch the landing tool had applied |
| F95 | `checker-dial-cheap-checks`: between two local paths the comparison's checker pool settles at few checkers when each check is cheap (20,000 empty directories: 360 ms in half the runs, 275 with the walk), and `DirStatCache`'s one lock becomes the queue — so the local comparison does not use the cache | landed 2026-11-28 (`checker-dial-cheap-checks`) |
| F96 | `batch-member-walk-uncached`: the writers walk each member of a small-file batch from the filesystem's root | landed 2026-11-28 (`batch-member-walk-uncached`) |
| F97 | on Windows a directory is made by its path with no containment check of its own | with every Windows half; blocked on a host |

### Met while what is not carried was built (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C100 | the comparison's fix measured again by the working agent (C97), with the agent's builds, medians of five through a loopback daemon — before directories were carried / after / the fix where the root is held: 20,000 directories with a file each, push fresh 526 / 921 / 417 ms, nothing to do 282 / 433 / 318; 46,000 files, push fresh 856 / 866 / 593, nothing to do 401 / 405 / 236; 500,000 files, push fresh 10738 / 10918 / 7597, nothing to do 4060 / 4117 / 2573 | answered: the slowdown is gone; ordinary trees about 30% faster fresh and 40% with nothing to do; the 20,000-directory tree with nothing to do stays 13% above where it was, carrying 20,201 more entries |
| C101 | slice 4's check sent four things back before it landed: a run that exited 2 for what it did not carry was recorded `ok`; a listed FIFO or link was said twice, once as missing, and retried; a name check written beside the session's own; a destination that cannot be made said as `session INTERNAL` | fixed by the agent as `tf-4f` to `tf-4i`, landed with the slice |
| C102 | a tree that holds a symbolic link ends with exit status 2 until links are carried — slice 5, Linux first; a Mac or Windows destination goes on refusing them until its code can be run there | the batch's twenty-sixth question |
| C103 | `move` says what it left twice — its own list, and "Not carried" in its copy's summary; that list, and a daemon's `FAILED: N file(s)` row, still say files of everything | with slice 5 (`tf-5d`) |
| C104 | any error is printed with a `Location:` line and "Backtrace omitted" | noted; older than the slice |
| C105 | a daemon's JSON row keeps `"ok": true` for a job that ran to its end and did not succeed — files failed, or something not carried | noted: `ok` there means it ran to its end; the counts say the rest |
| F98 | with nothing held — what Windows gets — a fresh copy through a daemon measured 5% slower than before `diff-resolve-uncached` (909 ms against 866, 46,000 files; forced on Linux): each entry pays the looks at its way before the same walk; with nothing to do it is 47% faster | unmeasured on Windows; blocked on a host |
| F99 | each of the daemon's two writes of a push's counts to its record is unguarded alone (taken out together a guard is red) | noted |

### Met while the two speed findings were fixed (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C106 | the agent's first cut of `batch-member-walk-uncached` let an older proof answer, where nothing is held, for a place below a directory not made yet — for a first directory not made yet, the destination root's own proof, with nothing of the root read again: twice as fast on a fresh copy, and a root whose path was given to a link elsewhere in mid-run was believed where each such entry's walk had refused it | sent back before landing: such a place takes its own walk, as it did; the speed is the batch's twenty-seventh question |
| C107 | a race in the containment cache since `diff-resolve-uncached`: a checker that found an anchor unproven threw away the proof another had just made and walked again (more walks than checkers; a guard failed once at 5 against a bound of 4) | closed with `batch-member-walk-uncached`: a proof that matches what was just read is used |
| C108 | where nothing is held, a file directly in the destination root is answered by the root's own proof with nothing of the root read again (sf-3d's rule, older than this work); reading the root's own shape for each entry would cost one look an entry and would notice a root that became a link, not an ancestor exchanged above it | noted, not built: with Windows' own hold of its root it goes |
| C109 | an agent's shell command wrote a 4-byte file into the main checkout's root (a redirect run from the wrong directory); found by `git status` before the landing tool, which refuses a tree that is not clean | removed; the agent told; a brief now says where every written file goes |
| C110 | 23 test daemons of an earlier agent's run were still alive 17 hours on, their build directory long removed | stopped by their exact path and age; nothing else was touched |
| F100 | with nothing held, a tree with many directories and nothing to do costs one walk a directory through a daemon (20,000 with a file each: about 410 ms against 304 where the root is held) | Windows; with its hold of the root |

### Met while slice 5's first job was checked (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C111 | read by the working agent in the agent's `make_links`: on a destination filesystem that makes no links, one run removed EVERY file standing where the source has a link — each removal followed by a making that failed, and the failure of one did not stop the next (the agent had listed it as one file lost, as a failed overwrite) | fixed in `tf-5b` before it landed: links that replace nothing are made first, then those that replace a link, then those that replace a file; before each file is removed the filesystem of its directory is asked what it is, and FAT and exFAT are refused by their own number with nothing removed; the first file lost to a filesystem that then refuses stops the run's replacements. The working agent's own first instruction — ask once a run — left a FAT card mounted inside another filesystem unasked, and was sent back too. No real FAT or exFAT has run it (none can be mounted here without root). What is left is the batch's Q28 |
| C112 | the agent's commits did not build on master: its base was two landings old, and a guard landed since (`checker-dial-cheap-checks`) builds by hand a struct `tf-5b` gives a field. The working agent's first break-it run was started on that stack before its lint was read, and every library run in it failed for not compiling | mended in the stack as part of `tf-5b`; that run's results thrown away; the break-it tool now runs every named test unchanged first and stops when one is not green; each landing point of a stack is linted before a batch is cut |
| C113 | both guards written for a macOS destination that makes no links (`a_macos_destination_says_each_link_it_does_not_make`, `a_local_move_to_macos_whose_links_are_not_made_removes_nothing`) are built for macOS only; nothing has run them | macOS CI, once pushed; the records say so |
| F101 | with links carried, a run with nothing to do through a daemon is 2 to 4% slower on a tree that holds no link (46,000 files pulled: 213 → 221 ms; 500,000: 2300 → 2381); a first copy is unchanged. Bisected: about half is every entry's header carrying the new field (0.05 µs an entry), the rest within what two identical builds differ by | taken as the price; links in a frame of their own would give it back and touch every reader of a link — not scheduled |
| F102 | a file `a` written through a destination link `A` that stood before the run, where the destination folds case, and then the source's link `A` accepted as up to date: not said as two names that are one | LOW; with slice 5's last job |
| F103 | a retry of a link honours only the other-name clash its run found (T2), not what else came to stand at the name since | LOW; with slice 5's last job |
| F104 | a dry run's count of names that fold together does not cover links | LOW; with slice 5's last job |
| F105 | a destination that spans filesystems, one of which makes no links: a making refused there (at a name where nothing stands) stops every later link of the run, on the other filesystems too — exit 2, nothing removed, and the words name the wrong filesystem for those | LOW; with slice 5's last job |

### Met while the operand that is a link was checked (2026-11-28)

| # | What | Becomes |
|---|---|---|
| C114 | `tf-5e` raised both versions with no new field: what a source path typed without a `/` after it MEANS changed, and a peer of contract 41 would follow the link where the link was asked for | as built: contract 42, spec 22, refused both ways before anything is written |
| C115 | found by the agent beside its job, by hand: `blit mirror a.txt dst/` with nothing at the file's name copied the file and ended `session INTERNAL: mirror delete failed … Not a directory`, exit 1, on every route | fixed as `tf-5e-mirror-one-file` |
| F106 | `blit copy link-to-file/ dst/` and `copy dangling/ dst/` say different things by route — "source path does not exist" here (wrong of a link to a file), "Not a directory" from a daemon, `INTERNAL enumeration root does not exist` for a dangling one; all exit 1, nothing copied | LOW; with slice 5's last job |
| F107 | `check link other` follows a link named as an operand, on both sides — a dangling one "does not exist", exit 1 — and `check link-to-file its-own-target` says "Missing on source: link"; `copy` now takes such an operand as the link | LOW; with slice 5's last job: `check` reads its operands as `copy` does |
| F108 | a failed entry that is the source itself is named `<destination root>` in the warning and `<the transfer root file>` in the list of what did not land — two names for one entry, and "file" of a link (older than this work; a link named as the source now shows it) | LOW; with slice 5's last job |

### Met when CI first saw the work (2026-12-04)

| # | What | Becomes |
|---|---|---|
| C116 | two hundred commits had run on one machine only — Linux, 32 cores, tmpfs and Btrfs — and were pushed: CI failed on every system (Linux 5 tests, macOS 18, Windows 8 and a stack overflow), and the owner's `Cargo.lock` update then added a lint refusal and seven tests | each failure read to its cause from CI's own log by an agent (`ci-*` findings); for Windows and macOS the proof is the next push; the local gate was never evidence for them and is not called so |
| C117 | a file watcher (the session's shell tool, and a second of the owner's, home-wide) opens every new directory beneath the repository and between them held all 524,288 inotify watches: guards that look with inotify failed for no watch, and a guard that nothing outside a module is opened saw the watcher's own look | the working agent removed 700,000 directories of its own old scratch; the gate's Btrfs directory is `/var/tmp/blit-btrfs-gate`, outside the repository; the guard settles first and says another process read where one did |
| C118 | the machine locked up (2026-12-04 01:19) with six agents and the working agent's own check building at once on 29 GB of memory; an agent's break-it mutation was left applied in the MAIN checkout and found the next morning | every cargo command runs one at a time under a lock; the mutation undone exactly; each brief says to work in a session of its own, by absolute paths |
| F109 | `[[:alpha:]]`: the pattern library now reads a POSIX class; blit's own reader of a bracket class, which widens it for `--ignore-case`, does not — the pattern copies `a` and `A` with `--match-case` and `a]` and `p]` with `--ignore-case`, and as an exclude under `mirror` that deletes what the typed pattern keeps | `ci-glob-posix-class`: admitted, MEDIUM; its own job, next |

### Met while a module's guards were built and checked (2026-12-04)

| # | What | Becomes |
|---|---|---|
| C119 | guards written to prove a module stays a module found three holes in what had been taken for proved — a path's completion and `df` reading by path after the check, and every request but `rm` telling whether a path outside the module exists | fixed as `tf-5g`, `tf-5h`, `tf-5i`, each HIGH; the ledger's F104 to F107 closed with them (`tf-5k`, `tf-5l`, `tf-5j`, `tf-5m`) |
| F110 | **`dest-comparison-by-path`, HIGH, open**: a destination writes beneath the root it holds and COMPARES by path after the path was judged — its directory's sweep, each entry's look, the hash under `--checksum`. At a daemon, a name in the module exchanged for a link out between the two has it list, stat and read what lies outside the module (seen at the first try; nothing is written there); and with no race, an entry pushed through a link out is refused in words that tell whether the place exists and name the daemon's paths | its own job, next: the comparison made beneath the held root by descriptor, as the writers resolve — measured, since it is the hottest code there is |
| F102 | (open, from before) a file `a` written through a destination link `A`, where case folds, and then the source's link `A` accepted: mending it means claiming the link's own identity during the comparison — a look more on the hot path | waits for F110's work in the same code, and its measure |
| F103 | (open, from before) a retry of a link honours only the other-name clash its run found: mending it means the file's rule for a retried place applied to links, which first needs said what a link's own entry is | LOW; with the next work on retries |
| F108 | (open, from before) a failed entry that is the source itself is named two ways and called a file: the code that says it does not know the destination's name; about eight places to carry it through, no wire change | LOW; scheduled with the words' last reading |

### Met while a list's job was checked and landed (2026-12-04)

| # | What | Becomes |
|---|---|---|
| C120 | two jobs built side by side met when the second was stacked on master: `check --files-from` and `check link other` both rewrote the start of one function, and a new test aged a file with a crate master had since dropped | merged by the working agent (a link named as the source keeps its early return, then the list's body; the standard library's call in the test), each on the stack before its lint and suite ran |
| C121 | the working agent's check sent three things back before the slice landed: `--json --now` printed two documents; a bare-word source with a list met the daemon route's refusal where the hint belongs; a list's case pair to a folding destination had no guard | mended as `lj-2c-mends`; a fourth — a guard of `--retry` keeping the first attempt's destination — was not built, the agent being stopped before it (F113) |
| F111 | a job of 100,000 lines: its file is 18.8 MB and a run takes about three times the memory of the same files copied with no list (265 MiB against 87) | LOW; measured, not built: where the bytes go, and the cheapest halving, with slice 3 — which sends the selection over the wire and must bound it anyway |
| F112 | `blit check --files-from` says of a listed folder "(and everything in it, as it stands when the job runs)": `check` saves no job | LOW; the words, with slice 6's last reading |
| F113 | the plan's AC-8 clause for `--retry` with a list — a fresh run of the saved selection that keeps the destination the first attempt settled on — has no guard: by reading only | with slice 3, where `--retry` can first arise (a connection lost) |

### Met while five of CI's failures were fixed and landed (2026-12-04)

| # | What | Becomes |
|---|---|---|
| C122 | the work of agents the owner stopped before they reported was landed from their commits: each commit's message carried its cause and proof, and the working agent checked each on a stack (lint at every landing point, the suite, mutations of its own) — which found a helper the Windows lint called dead code, and that two of its own first mutations proved nothing (one on a path with no guard, one on code that does not compile here) | the helper gated; the mutations made again where a guard can see them; what stayed green is said in the records as a gap |
| C123 | `ci-win-stack-budget` boxes the session's larger frames — an allocation for each manifest entry among them: measured against master by the working agent before it landed. The stack fix's boxed frames were measured against master before it landed: at most about one in a hundred, inside the runs' spread (500,000 files with nothing to do: 1888 → 1907 ms local, 2374 → 2410 pushed, 2216 → 2222 pulled; a first copy 5082 → 5123, 5555 → 5597, 5577 → 5569). | as measured |
| F114 | **the local gate's blind spot**: tmpfs and Btrfs never give a removed file's number to a new file; ext4 and XFS do. Every place blit keeps a file's device and number past one call (a run's claims, a move's account, "is it still the file I made") is untested for reuse here — `ci-claim-outlives-file` lived through two hundred gates | a filesystem that gives numbers back, in the gate beside the fold run (the agent's FUSE passthrough is the start); until then CI's Linux job is the only evidence |
| F115 | two of the three places `ci-claim-outlives-file` ends a claim have no guard of their own: a file found already gone from its name, in the record's settling and in the write's | LOW; with the Linux agent's remaining work |

## For the owner — the batch (drafted; not yet asked; none blocks work in hand)

In plain words, each with what the program does today and a recommendation. What is a fault is not here: it is fixed.

1. **A destination file that has a second name (a hard link).** A plain copy writes through it, so the other name changes too (ruled: kept). With `--resume`, on Linux and macOS the file is replaced by a fresh one and the other name keeps its old contents; on Windows it is written through. One rule for both, on every system? *The recommendation is to be made with the reasons of D-2026-11-23-1 (the `--resume` rule, your decision) put beside the question when it is asked.*
2. **A folder's own date and permissions** are not copied; a file's are. Should a folder keep them? *Recommended: yes.*
3. **A folder standing where the source now has a file** (or the reverse), under `mirror`: today that entry fails and is said. Should `mirror` replace it by itself? *Recommended: keep it as it is — it fails and is said — because replacing a folder removes everything in it (the plan for carrying folders and links was reviewed three times on that footing).*
4. **An overwrite that fails** (a full disk, a size limit) leaves neither the old file nor the new one — the cost of writing in place, which you ruled. Keep? *Recommended: keep, and say it in the manual.*
5. **A destination that runs out of room** ends the whole run at once. A file too large for a limit will fail alone (being fixed). Should a full disk also fail file by file, so that a smaller file may still fit? *Recommended: end the run — every later file would fail too — and say so in one plain line.*
6. **Exit numbers.** Today 2 means six different things, and the same mistake ends with 1 in one command and 2 in another. One rule: 2 for a command that was refused before it did anything; 1 for a run that finished with something not done; 0 for all done? (Today a copy with failed files exits 2 and a move that left something exits 1.) *Recommended: that rule, on every command.*
7. **`--force` and `--ignore-times`** do the same thing. Keep both names? *Recommended: keep `--ignore-times`, keep `--force` working but out of the help.*
8. **Sizes.** `--min-size 100K` means 100,000 bytes and `3k` is refused; `find -size 3k` means 3 × 1024. One meaning? *Recommended: 1024, and both letters' cases taken, as the system's tools do.*
9. **What `-v` shows.** It lists each file on a copy between two local folders, on a push and on a pull — on standard error, since the terminal faults were fixed (2026-11-28), and off a terminal too, where a local copy listed none and a push and a pull listed them on standard output. Between two daemons it lists none: the command is told only running totals, and a list needs the daemons to say each file as it lands. Have them say it? *Recommended: yes — one list on every route.* (If the list of a local copy off a terminal is not wanted, say so: it landed with the fix as the recommended answer to this question, before it was asked.)
10. **A `move` whose source is the folder you are standing in.** Typed as `.`, the folder is kept, emptied. Typed by its full path or through `..`, it is removed, as `rm -r` would. *Recommended: keep `rm`'s behaviour and say it in the manual.*
11. **One report for every route.** The closing lines and the `--json` names differ by route (bytes are `total_bytes` locally and `bytes_transferred` through a daemon; a `mirror` through a daemon calls itself `push`; "nothing to do" reads four ways; a dry run says "Copied: 3 file(s)" for files it did not copy). You asked for one way; this changes names that scripts may read. Go ahead before 1.0? *Recommended: yes — one set of names, "would copy" for a dry run.*
12. **A connection cut in the middle of a message.** `--retry` runs a transfer again after a lost connection — but not when the connection was cut in the middle of a message: the network libraries then report an error of no kind, and only its wording says what happened, which blit does not decide from. Cut between two messages, the same loss is retried. Three ways: retry on any no-kind network error from that layer (wider than this case); have blit watch its own connections for it (exact, more code); or leave it and say so in the manual. *Recommended: the first.*
13. **`mirror` meeting a folder that became a link while it was deleting.** When something else replaces a folder inside the destination with a link during the run, `mirror` deletes nothing through the link and stops deleting, ending with an error. Should it instead leave that one entry, say so, finish deleting the rest, and exit 2? (That needs the run to report each deletion it could not make, which it cannot do yet.) *Recommended: yes, once deletions that could not be made can be reported — it is the rule for files.*
14. **Retrying a run that an earlier blit recorded.** A run now records what stood at each failed file's place, and `blit jobs retry` keeps to it. A run recorded before this build has no such record, so its retry copies the files whose names are still empty and leaves alone any failed file whose name already holds a file — including one that run left half written — saying so; running the transfer itself again replaces them. The other way is to write over what stands there as before, at the risk of writing one name over another name's file. *Recommended: leave it as built — it only touches runs made before this build.*
15. **Retrying after the destination disk was mounted again.** A retry writes a failed file only while the file at its name is the very same file the run left, known by the disk's and the file's numbers. On some systems the disk's number changes when it is mounted again (often at a restart); a retry made after that leaves those files failed, and says to run the transfer itself again. Accept that, or know the file by its own number alone (which two disks can share)? *Recommended: accept it.*
16. **A file that turned up where a retry expected nothing.** When a failed file's name was empty as the run ended and holds a file when the retry runs, the retry reports it not copied — even when that file is in fact up to date (copied by another run, say). It is so that a `move`'s retry never removes a source file whose bytes it did not put there itself. *Recommended: keep it.*
17. **A settings file that cannot be read.** The file that says whether blit keeps its performance history can be left empty or damaged (only by an older blit stopped in the middle of writing it, or by hand). blit then cannot tell whether you had turned the history off, and today its parts answer differently: an empty file means ON; a damaged one means no history is kept, the planner still learns and uses its hints, and `blit profile` refuses to run. One rule: a file that cannot be read means OFF everywhere, said once, until `blit diagnostics perf --enable` or `--disable` writes it again? *Recommended: yes — nobody is opted back in by a damaged file.*
18. **The flush at the end of a resume.** When `--resume` has written into a file, blit waits until those bytes are on the disk before it calls the file finished; a copy without `--resume` never waits. The wait is what makes a resumed file safe after a power cut: a resume writes inside a file that already has its full length, so without the wait a power cut seconds later can leave a file with the right size and date holding old data or zeros — and the next run would call it up to date. But the wait is also why a resume that writes much is slower than starting over, which you ruled it should not be: measured on a fast disk, 2 GiB rewritten whole takes about 0.7 s with `--resume` against 0.3 s without; a file three quarters there, 0.06 to 0.25 s more than starting over; a resume that changes one block, or is a clone, nothing. Keep the wait, or drop it and let a resume be exactly as safe as a plain copy's first write? *Recommended: keep it — a file that looks finished and is not is the worst thing this program can leave; and say in the manual that a resume which rewrites most of a file is slower than a plain copy.*
19. **A file whose beginning changed.** `--resume` now compares 16 MiB first; if less than half of that matches, it takes the file at the destination for a different file, stops comparing, and sends everything — as a copy without `--resume` would. So a destination file whose first part differs and whose rest is the same (say, three quarters of it) is now sent whole, where before the matching three quarters were reused: four times the bytes on a slow link, in return for never hashing a whole wrong file before finding out. *Recommended: keep it — it is the rule that makes a resume never send more than starting over; a later run could look further before giving up if this case turns out to matter.*
20. **Clones for a resume on macOS and Windows.** On Linux a local `--resume` is now a clone where the disk makes one — nothing is copied. On macOS (APFS) and Windows (ReFS) it is not built, because it cannot be run here: there a local resume still compares and rewrites, and so is slower than a plain copy, which clones. Build it once a machine of each kind can test it? *Recommended: yes.*
21. **Commands blit prints for you to paste.** After a detached copy to an IPv6 address, blit prints `blit jobs cancel [::1]:47602 ID`. Pasted into zsh that fails ("no matches found"), and in bash the brackets are a pattern that can match a file. ssh and scp users quote such addresses by hand. Should blit print them quoted — `blit jobs cancel '[::1]:47602' ID` — wherever it prints a command to paste? *Recommended: yes, and the manual says to quote a bracketed address.*
22. **Ctrl-C while files are being copied.** Ctrl-C during the copy ends blit at once: a file it was writing is left half written, and nothing is printed. The next run copies that file again, so nothing stays wrong — except under `--ignore-existing`, which keeps a file it finds "in any state": there the half-written file stays, and every later run with that option, and `blit jobs retry`, keeps it. During the wait before a retry pass, Ctrl-C already ends tidily — exit 130, with the summary. Should Ctrl-C during the copy end the same way: stop, remove the files it was in the middle of (or leave them marked unfinished under `--resume`), say what was and was not copied, exit 130? *Recommended: yes.*
23. **Strange file names on your terminal.** A file's name can hold characters that move the cursor, change colours or set the window's title. `blit ls`, `find`, `du` and `check` print names exactly as they are — the manual says so, so that what they print can be passed back as a path — and a name on someone else's daemon can therefore overwrite lines on your screen or hide another name (measured). GNU `ls` shows such characters in a quoted form when it prints to a terminal, and exactly as they are when it prints to a pipe or a file. Do the same — escape them on a terminal only — and for the lines `rm` and `find -delete` print about an entry they could not remove, and `df`'s first column? (blit's own messages — warnings, the `-v` lists, progress, failure lists, questions, errors — never pass such characters now: they show them escaped, on every route, since 2026-11-28.) *Recommended: yes — as GNU `ls` does.*
24. **A word that is an IPv6 address, typed where a folder could be.** An IPv6 address must be written in brackets. Typed without them, most forms are now refused with words that say so. One kind is not: a bare word that is an IPv6 address but does not end like a port — `fe80::1%eth0`, `2001:db8::abcd` — is still taken as the name of a local folder by `copy`, `mirror` and `move`, as any word with colons is (`a:b:c`), so `blit copy ./src/ fe80::1%eth0` makes a folder called that; `list-modules` and `jobs` refuse the same word. Refuse it in a transfer too, and keep `./fe80::1%eth0` for someone who really has such a folder? *Recommended: yes.*
25. **A slow link and the daemon's patience.** A daemon gives up on a connection that does not answer its check for 20 seconds. On a slow link that check waits behind data the daemon has already sent, so a `--force-grpc` copy FROM a daemon slower than about 100 KB/s is cut after about a minute (measured at 30 KB/s: it failed at 72 seconds) with an error that `--retry` does not act on. The command itself now waits 90 seconds for its own checks. Make the daemon's 20 seconds 90 too? A dead connection is then noticed by the daemon in about two minutes where it takes 50 seconds today. *Recommended: yes.*
26. **A link or a special file in what you copy.** blit never carries FIFOs, sockets or devices, and until this work it passed them — and symbolic links — over without a word, exit status 0. It now counts and names what it does not carry — `Not carried: 2 (1 FIFO, 1 socket)` — and ends with exit status 2, so that a script sees something was left out; and `mirror` keeps whatever stands at such a name at the destination. Symbolic links are now carried as links to a Linux destination. A Mac or a Windows destination makes none yet and says each one (named, exit status 2), and a Windows source still counts its links as not carried, until that code can be run on such a machine, which needs the push. The same now holds for a link named as the source itself: `blit copy link dst/` makes the link, where it used to copy what the link points to — so on a Mac that command fails (exit status 2) until links are made there, and what the link points to has to be named instead. Keep it so, at the price that every tree holding a link ends with exit status 2 on those systems until links are carried there? Or pass links over in silence (exit status 0) where they are not carried yet? *Recommended: keep it — a backup that drops links without a word is what this work is ending.*
27. **Windows only: a faster first copy through a daemon, or a second look at where the destination is.** On Linux and macOS blit holds the destination folder open and writes beneath it, so it need not ask again where that folder is. On Windows it still writes by path, and for every folder not made yet it looks the destination's path up afresh from the drive's root — which is what would notice if that path were swapped for a link to another place in the middle of a run. Trusting the first lookup for folders not made yet would make a first copy through a daemon about twice as fast there (measured on Linux, made to work as Windows does: 46,000 files in 0.50 s where it takes 0.94; 500,000 files in 5.7 s where it takes 9.6), and for the rest of that run blit would not notice such a swap. Take the speed on Windows, or keep the repeated lookup? *Recommended: keep the lookup until blit holds the destination folder on Windows too — that work needs a Windows machine — and Windows then gets both.*
28. **When a file must give way to a link, may blit make the link under a temporary name first?** Links are now carried as links. Where the source has a link and the destination has a file of that name, blit removes the file and then makes the link — two steps, in place, as you ruled for writes (no temporary names at the destination). If the second step fails, the file is gone and the link is not there; the run says so and exits 2, and the source still has its own. blit now avoids the case it can foresee: it makes the links that replace nothing first, it asks what kind of disk a folder is on before it removes a file there and removes nothing on one it knows makes no links (FAT, exFAT — a USB stick, an SD card), and it stops at the first such failure. What is left: a disk blit does not know that makes no links loses one file, once; and a run cut between the two steps leaves the name empty until the next run. Making the link under a temporary name beside the file and swapping the two is one step that cannot be half done and loses nothing (about forty lines, Linux) — and it is a temporary name at the destination, for an instant; a crash at that instant leaves a stray link, which the next `mirror` removes. **Recommended: allow it for links** — a link holds no content that could be left half-written, which is what the rule against temporary names protects.

Said, not asked — each follows from a rule you have already given: `copy link dst/` will carry the link itself; a FAT destination has the files whose times it rounded copied again each run (`--size-only` avoids it); on macOS a local `--resume` within one volume stays slower than starting over; `check A B` will read its two paths exactly as `copy A B` does; a command whose output is closed will end quietly, as the system's tools do; `df -h -k` will follow the last option given, as the system's does; the question before a deletion will go to the screen, not into the output.

## Slices

Drawn when the sweep is made and the batch answered. The faults do not wait for it: each is admitted and fixed as it is measured.

## Review history

- None yet.
