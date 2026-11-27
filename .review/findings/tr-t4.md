# tr-t4: `move --help` shows what `move` takes (TRANSFER_RULINGS slice T4)

**Severity**: LOW — help that offered what the command always refuses.
**Status**: Landed; awaiting review
**Branch**: — (default-branch mode; slices land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T4`)
**Reviewer**: none — a slice of `docs/plan/TRANSFER_RULINGS.md` (Active, D-2026-11-27-8; the owner's ruling D-2026-11-27-4: "Hide them"); written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit move --help` listed `--dry-run`, `--detach`, the seven filter options, `--ignore-existing`, `--null`, `--force`, `--ignore-times` and `--size-only`, each of which `move` refuses on every invocation, and `--delete-scope`, which `move` accepts and does nothing with (every move route runs with no mirror; measured: `move --delete-scope all` is an ordinary move).

## What
- `move`'s help, long and short, offers none of the fourteen options it refuses, nor `--delete-scope` (nineteen names with the four hidden since cr-ecm2-5). Its Filtering heading is gone with them. `copy`'s and `mirror`'s help are byte for byte what they were.
- **Each refusal is exactly what it was** — the same words, exit 1, the source untouched; they still parse, which is what lets each say why.
- `move`'s one line now reads "copy, then remove from the source what was carried" (true since `9491e827`).
- `--delete-scope` on `move` is hidden, not refused: it cannot delete anything, it defaults to a value so "typed" cannot be told from "not typed" without changing what a saved job records, and no ruling covers it. For the consistency sweep's batch (an option with nothing to act on, accepted in silence — the same for `copy`).

## Guard proof
- `move_help_offers_nothing_move_does_not_take` — both forms; only names that begin an option line are read, never prose; `move` offers none of the nineteen and does offer `--checksum`; `copy` and `mirror` offer all nineteen. The list is written out in the guard.
- `every_option_move_help_offers_is_one_move_takes` — each option `move --help` shows, typed alone, passes `move`'s refusals: one refused later without being hidden fails here.
- `move_refuses_every_option_its_help_hides_in_its_own_words` — the real binary over the eighteen refused options: the whole error line exactly, exit 1, the source kept, nothing at the destination. (`--include`, `--files-from` and the four size and age options had no guard before.)
- `runtime_tuning_knobs_stay_out_of_help` takes `--checksum` as its proof that options are shown.
- The agent's mutations, each restored: `--size-only` shown again on `move` (both help guards red), hidden from the long help only (red on `-h`), hidden for every verb (red on `copy`); the `--ignore-times` refusal removed (the table red, exit 0); one word added to a refusal (the table red).

## Files changed
- `crates/blit-cli/src/cli.rs` — the `Move` subcommand's hidden options, its one line, the help guards.
- `crates/blit-cli/tests/cli_arg_safety_gates.rs` — the table of refusals.
- `CHANGELOG.md`, `docs/plan/TRANSFER_RULINGS.md`, `docs/plan/CONSISTENCY_SWEEP.md`, `docs/STATE.md` — the words.

## Known gaps
- The shell completion still offers the hidden options for `move`, as it offers `--workers`.
- `--delete-scope` on `move` and on `copy`: accepted and ignored. The sweep's.
