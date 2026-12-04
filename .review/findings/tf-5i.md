# tf-5i: a way out of a module is refused by a walk that looks at nothing outside it, in one set of words

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5i: a way out of a module is refused by a walk that l…`)
**Reviewer**: none — found by the guards of `tf-5f`, built by an Opus 5.5 agent, and fixed by it; checked by the working agent (its own break-it mutation on the fix: red); for the next openreview.

## Symptom
Every request but `rm` judged its path with `canonicalize` — through every link, out of the module too — and said what it found. A link out to a place that is there: `path '<module>/x/' resolves to '<outside>' which escapes module root '<module>'`. A link out to a place where nothing is: `No such file or directory` (`ls`, `du`, `find`; `ls` exit 2), `session INTERNAL: enumeration root does not exist: <module>/x` (a pull). So any client that may put a link in a module — and since links are carried, a push does — could ask whether a path exists on the daemon's machine, and read the daemon's own paths in the answer.

## Fix
- `util::refuse_a_way_out`: before anything else, the way to the place a request names is walked BENEATH the module's root, each link followed by what it holds and never out of it (`deletion::directory_beneath`, `rm`'s own). One that leads out is refused there — before anything outside is looked at, and so whatever lies where it points, or does not.
- One set of words for every request: `path containment: '<path as asked>': the path leaves the module` (`rm`: `the path leaves the module`). Nothing of the daemon's machine is named.
- The path check (`verify_contained`) and the holds stand behind it, unchanged.

## Guard proof
- `a_refusal_through_a_link_out_tells_nothing_of_what_lies_outside` (real binaries, every request, a target that is there against one that is not: the same answer) and the daemon's `a_way_out_is_refused_alike_whatever_lies_where_it_points`.
- The agent's mutation: no walk → the oracle guard, the unit test and the resolver test red.
- **The working agent's own**, on the commits stacked on master, each run alone and put back from a kept copy: the walk made never to refuse → red in the daemon's guard and in the real binaries' `a_refusal_through_a_link_out_tells_nothing_of_what_lies_outside`.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-daemon/src/service/util.rs`, `transfer.rs`, `admin.rs`, `core.rs`; `crates/blit-core/src/rooted.rs`.
- `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`.

## Known gaps
- Where a second line of defence catches a race, the words still differ by which line it was (`ls`: "cannot access '…': it leads out of the directory it is read in", exit 2; the holds: "<daemon path> leads out of the module"; the path check: "resolves to … which escapes module root").
- A read-only module: a push into a link out says containment where a push of a tree, `rm` and `find -delete` say read-only; both refuse.
- An ENTRY pushed through a link out is still refused in words that tell whether the place exists (`dest-comparison-by-path`, open).
- Windows: nothing walked; the path check and its words as before.
