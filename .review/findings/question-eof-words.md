# question-eof-words: a question that gets no answer is said in plain words, with no source location

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix question-eof-words`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Ctrl-D at `mirror`'s question: "no answer could be read (standard input is closed) …", a "Location: crates/blit-cli/src/confirm.rs:48" line and a hint about backtraces, exit 1.

## Intake
Admitted.

## What
- No answer is a typed error (`NoAnswer`), said plainly: "blit: nothing was done: the question got no answer (its input ended); pass -y to go ahead without being asked" (`rm` names `-f` too). Exit 1, as the manual has it. The other ends of the question never printed a location: anything typed that is not yes says "Aborted.", exit 0; Ctrl-C ends the command by its signal.

## Guard proof
- `crates/blit-cli/tests/question_no_answer.rs`: a closed standard input (every system) and Ctrl-D on a pseudo-terminal (Linux) — the words, the status, no "Location:", nothing deleted. The agent's mutation: said as any error is — both red.

## Files changed
- `crates/blit-cli/src/confirm.rs`, `main.rs`; the guards (and the words three older tests expect).
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- None known.
