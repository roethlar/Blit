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
| F4 | One destination link that points out of the destination ends the whole run, exit 1 (`PROTOCOL_VIOLATION: manifest path … escapes the destination root`), and nothing else is copied | measured by both agents | `dest-link-out-ends-run`, HIGH, admitted 2026-11-27 |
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
| F15 | A pull whose one file cannot be written ends the whole run, exit 1; a local copy fails that file, exit 2 | measured by the job-log fix's agent and by the working agent (`ulimit -f 128`: `session INTERNAL: receiving big.bin: … File too large`, both carriers) | `write-failure-ends-pull`, HIGH, admitted 2026-11-27; a full disk is F5, the owner's |
| F16 | Two ways a run can still hang after cr-r46-3: a destination wedged while a resize's acknowledgement is pending; and a failed data connection is looked for only between control frames, so a long step (hashing under `--checksum`, a mirror's delete pass, a send blocked on a source that stopped reading) puts it off | read by the stall fix's agent | `cr-r49-3`, HIGH, admitted 2026-11-27 (measured by the reviewer of `combined-r49`; `stall-wake-gaps` closed into it) |
| F17 | A file whose `lstat` fails during the walk ends the scan, and the run | read by the sweep fix's agent | to be measured; a fault if so (one entry ends a run) |
| F18 | `--retry` does not try again where the failure crosses as words: a daemon-to-daemon run whose destination cannot reach its source; a name that does not resolve; a send that finds the peer gone | measured (0 retries → 0) and read | the first is `cr-r49-5`, MEDIUM, admitted 2026-11-27; a finding each for the others once measured |
| F19 | A link-local IPv6 source with a named zone loses the zone in the daemon-to-daemon gate | read; measured by the reviewer of `combined-r49` | `cr-r49-6`, MEDIUM, admitted 2026-11-27 |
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

## Still to sweep

The intake above came from one reading of the help and one of the manual's facts. Owed before the sweep is called made: the same side-by-side reading of every verb's refusals and their wording; of every summary and every `--json` output against each other; of the three routes (local, through a daemon, daemon to daemon) for the same command; and of Windows and macOS where a host answers.

## For the owner — the batch (drafted; asked when the list work is in)

In plain words, each with what was measured and a recommendation:
1. A destination that is a hard link to another file: one rule for a plain copy and for `--resume`, on every system? (C10)
2. Should a folder keep its own date and permissions when copied, as a file does? (C11)
3. Should `mirror` replace a folder that stands where the source now has a file or a link (and the reverse) by itself? Today that entry fails and is said.
4. An overwrite that fails leaves neither the old file nor the new one (F2) — the cost of writing in place, which you ruled. Keep?
5. A full destination ends the whole run rather than failing file by file (F5). Keep?
6. Exit status 2 means six things (C1, C2). One meaning per number?
7. `--force` and `--ignore-times` do the same thing (H2). Keep both names?
8. One closing line and one wording for every route (C4)?
9. Sizes: K as 1000 or 1024, the same for `--min-size` and `find -size` (H7)?

## Slices

Drawn when the sweep is made and the batch answered. The faults do not wait for it: each is admitted and fixed as it is measured.

## Review history

- None yet.
