# daemon-config-unknown-key: a daemon ignored a configuration key it did not know

**Severity**: HIGH — a daemon told to protect a module did not, and said nothing: one letter wrong in `read_only` left the module writable.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix daemon-config-unknown-key`)
**Reviewer**: none — found 2026-11-27 by the agent that rewrote the manual, measured again by the working agent; written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Release build, Linux, one module, a push of one file into it:
- `read_only = true`: exit 1, `session READ_ONLY: destination module is read-only`, nothing written;
- `readonly = true`: **exit 0, the file in the module**, and no line from the daemon about the key; `bogus_key = 1` the same.
- Also started in silence, as the fix's agent measured: `[mdns]`, `[deamon]`, `[[modules]]`; `port = 9031` written above `[daemon]`; `Read_Only = true`; `[daemon.mdns]`.
- Why: the file was read into structures that take what they know and drop the rest.

## Intake
Admitted 2026-11-27.

## What
- **A daemon does not start on a configuration it does not wholly understand.** A key or table that no part of the configuration reads — at the top of the file, in `[daemon]`, in a `[[module]]`, in `[delegation]`, in `[jobs]` — stops it before it listens, exit 1, naming each one with its line, the table it is in (a module by its place and name), the file, and what that table does take:
  ```
  config file /…/readonly_misspelt.toml has a key the daemon does not know; it does not start on a configuration it does not understand
    line 4: unknown key `readonly` in [[module]] #1 (name = "test"); did you mean `read_only`?
      a [[module]] takes: name, path, comment, read_only, delegation_allowed
  ```
- The list of what a table takes is the fields of the structure that reads it, taken from the structure itself — there is no second list to fall out of step — and each structure also refuses a field it does not have, so a table the walk did not check still cannot drop a key.
- A suggestion (a key spelt within two letters of the one written; a key that belongs to another table) is only a hint: whether a key is refused never depends on it.
- **The same cause, one more case**: `root_read_only = true` with no `root` had nothing to make read-only, and with no module either the daemon served its working directory read-write. It is refused, in words that say why.
- Not changed: no option, no wire message.

## Guard proof
- `runtime::unknown_key_tests` (8): the measured `readonly` case with its exact words; an unknown key in every table — the guard fails if a table is added without a case; unknown and misspelt tables; a key in the wrong table; every unknown key named in the file's order; **every key the code reads loads and takes effect** (the file must name exactly the keys the code reads, so this guard is also the one that holds the manual's list to the code); other nonsense refused (a wrong type, a module named twice); the hint's reach.
- End to end, the real binary (`readonly_enforcement.rs`): `a_misspelt_read_only_key_stops_the_daemon_before_it_listens` — exit 1, `listening` never printed, the message whole; `the_read_only_key_spelt_right_refuses_the_push`.
- The agent's two mutations, restored byte for byte: every refusal taken out — 6 unit guards red (the misspelt module loads with `read_only: false`, the measured fault) and the end-to-end guard red (`the daemon started on a config with readonly = true`); the walk forgetting `[jobs]` — 3 red.
- The working agent's own: see the commit's gate.

## Files changed
- `crates/blit-daemon/src/runtime.rs` — the walk, the refusal, the structures' own refusal, `--config`'s help.
- `crates/blit-cli/tests/readonly_enforcement.rs`, `tests/common/mod.rs` (`spawn_daemon_with_config`).
- `docs/cli/blit-daemon.1.md`, `docs/DAEMON_CONFIG.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md`, `docs/STATE.md` — the words.

## Known gaps
- **A configuration that still holds the retired `use_chroot` or `root_use_chroot` no longer starts**: they are keys the daemon does not know, refused like any other, with no word that they were once keys. Said in the CHANGELOG.
- As a service, the refusal is where each manager puts a failed start: systemd's journal (with `Restart=on-failure` it tries again every few seconds), launchd's error log; under NSSM, by its documented defaults, it may not be kept (not run here).
- **The client's own settings have the same fault, not fixed here**: `config.toml` in blit's configuration folder (`[jobs] keep`) drops a misspelt key, and `settings.json` reads a misspelt `perf_history_enabled` as on. For the consistency sweep.
- Left as they are: `bind = "localhost"` fails with words that name neither the key nor the file; a module name holding `/` or spaces at its ends is taken.
- Not run on Windows or macOS (cross-target lint only).
