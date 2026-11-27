# Lists compiled into jobs

**Status**: Draft
**Created**: 2026-11-27
**Supersedes**: `docs/plan/FILES_FROM_LISTS.md` (a Draft, never Active; D-2026-11-27-2). Its measurements and its seven review rounds stand as the record this plan was drawn from.
**Decision ref**: D-2026-11-27-2 (the direction), D-2026-11-27-3 (the rulings below, and the owner's word that the plan is made Active and built once its review reaches consensus)

## The owner's words (verbatim)

- 2026-11-26: "well I need it to work, so plan for that. then review the plan with codex until consensus." — "lists from whatever tool in whatever format cannot erroneously delete files or skip files while reporting success or this tool is dangerous." — the working example, in PowerShell: `(Get-ChildItem D:\ -recurse).FullName > filelist.txt`.
- 2026-11-27, on `mirror` with a list: "folders only. anything in the list that does not cleanly parse to an existing folder gets skipped with a log line." Asked what the run then exits with: 2 if anything was skipped.
- On a line that names a folder: "we cannot possibly account for every scenario here. make it clear that using a list file is first in order of operations. if it lists D:\Photos and D:\Photos\pic.jpg and D:\Photos has pic2.jpg in it, that gets swept up in D:\Photos. rely on help and man page (we have one? if not, we need one) to make this clear."
- On a line's text: "# is for comments. lines are literal, including spaces. we're not leaning into accounting for every user error. make the help clear, make the messages clear. obey the core principles: FAST, SIMPLE, RELIABLE file transfer. simple and reliable mean follow the easy, obvious, CONSISTENT rules. do a sweep for consistency after this, so any place where something works differently from all the other things like it gets a plan to fix."
- On a `copy` line that cannot be acted on: the same rule as `mirror` — skipped with a log line, exit 2.
- The direction: "we need a overall plan about path translation and how these lists work. how about a normalization action that reads a file, resolves the paths in some way that is unambiguous to blit or blit-daemon, the transfer engine, and saves that as a job, hands the user the job ID and the start command for the user to run later? maybe simpler?" — and: "the list saved in the job should essentially be compiled code for blit. meaning, comments don't need to be in there. a user can add comments to a saved / exported job, so they can live there or in the user's source files. this might need more machinery for the job comments. plan it"
- On where the step lives: "jobs save should do that, no need for a separate compile within jobs unless you have a reason I'm not seeing." — "if someone's running any action with a list file, blit needs to do the resolution step, so any a list is specified, it needs to do the resolution and save the job, but not run it until the user runs it with the job ID or specifies --now or similar during the step. the SIMPLE and RELIABLE parts need to guide how the user is informed and walked through the process, how obvious is it whether the job was saved and run or just saved, what the ID is, how to list stored jobs, etc."
- On the job's name when none is given: "generated ID, but make it simple, like "<verb>_yyyy-MM-dd_HH:mm:ss" or similar. I might have those letters wrong, but you understand a simple timestamp."
- On the job's comment: "I meant comments as a job description or notes made by the user, not code comments."
- On `--now` when lines were skipped: run what resolved, "but verify unless -y is specified like with destructive ops. summarize the failures. "23 files did not match. Show list (l), Abort (A), or Continue (y).""

## Goal

A command given a list of files resolves it and saves a job; it does not transfer unless told to in the same step. Resolving reads the list, looks up every line on the machine that holds the source, says what each line became and which lines were skipped, and changes nothing at either end. The job holds the exact entries, in blit's own form. It runs when the user runs it — or at once, with `--now`. The transfer engine never reads a list: it is given entries. Whatever a list's tool or format, nothing is copied or deleted from it until the user has been shown what it resolved to, or has said not to wait.

## The rules (every one the owner's ruling, or what follows from one)

1. **A list is text, one path to a line.** A line starting with `#` is a comment. Every other line is the path exactly as written, spaces included. (A file whose name starts with `#` is listed as `./#name`. Said in the help.)
2. **The list comes first.** It decides what the job holds; the job's other options then apply to those entries as they apply to any transfer.
3. **A line names a path on the machine that holds the source**, in that machine's own syntax: relative to the source, or a full path that lies inside it. The same on every system: a full path outside the source is skipped (rule 5).
4. **A folder is the folder and everything in it** — as it stands when the job runs.
5. **A line that cannot be acted on is skipped with a log line** — it names nothing there, lies outside the source, or names what no transfer carries — and anything skipped makes the exit status 2. One rule, for resolving and for running, for `copy` and for `mirror`.
6. **`mirror` takes folders only.** A line that is not an existing folder is skipped (rule 5). Each folder listed is mirrored from the source's own content, and nothing is deleted outside the folders listed.
7. **The saved list is blit's, not the user's.** It holds entries, not lines: no comments, nothing to read again.
8. **A command with a list always saves a job, and runs it only with `--now`.** There is no separate command: `--files-from` on `copy` and `mirror` is the way in. The job is saved whether or not it is run.
9. **The job's name** is the one given with `--save NAME`; with none, the verb and the local time it was saved — `copy_2026-11-27_15-22-08` (a job's name holds no `:`, and neither does a Windows file name) — with `_2` after it if that name is taken.
10. **`--now` and skipped lines.** With `--now`, a list whose lines all resolved runs at once. If any line was skipped the command says how many and asks — `23 lines did not match. Show list (l), Abort (A), or Continue (y)` — as the commands that delete ask: `l` shows the skipped lines and asks again; `y` runs what resolved; anything else stops with the job saved and not run; `-y` runs without asking; and with nobody to answer the job is saved, not run, and the command fails naming `-y` (the rule of `confirm.rs`). A `mirror` then asks its own question about deleting, as it does today; `-y` answers both.
11. **The user is never left to guess.** Every command with a list says, in the same few lines: what the list resolved to, whether the job was only saved or saved and run, its name, the command that runs it, and the command that lists saved jobs.
12. **A job has notes**: one piece of text, the user's own description of the job. Given with `--note "text"` on any command that saves a job, set or replaced afterwards with `blit jobs note NAME "text"`, shown by `blit jobs list`, and kept in the job's exported file, where it can be edited. Nothing reads it for a decision.
13. **A list is plain text**: UTF-8, or UTF-16 or UTF-8 saved with a byte-order mark (Windows PowerShell 5.1's `>`). Anything else — bytes that are not text, a NUL — refuses the whole list and says how to save it. A name holding a line break cannot be listed; the help says so.
14. **A job saved with a list by an earlier blit is refused** when run, in words that say to give the list to the command again. Nothing of the old reading is kept.
15. **The help and the manual say all of this.** The manual (`docs/cli/blit.1.md`, which names no filter option today) is brought up to date with it.

## Non-goals

- Reading every list any tool can write. The rules above are few and said; a list that does not fit them is refused or its lines skipped, in plain words (the owner: "we're not leaning into accounting for every user error").
- A separate command for making a job from a list (the owner: "no need for a separate compile within jobs").
- A NUL-separated list, or any other format (rule 13).
- `move` with a list: refused, as today.
- Patterns: a list holds paths; patterns are `--include` and `--exclude`.
- Mending the engine's own faults here (Engine work this plan leans on): each has its own plan or finding; this plan says what a list's job does until they are mended.

## Design

**Resolving.** The list is read once. On the source's machine — this one for a local source, the daemon for a remote one — each line is parsed by that machine's path syntax and looked up: a relative line under the source, a full path where the source is one of its folders. What it finds decides the entry: a file, or a folder (rule 4). A line that finds nothing, lies outside, climbs above the source, or names what no transfer carries is skipped, with its line number and why (rule 5). For `mirror`, only folders become entries (rule 6). Two lines that are one entry are one; an entry inside a listed folder is covered by the folder. Nothing at the source or the destination is touched.

**What the user is shown (rule 11).** Always, and in this order:
- *what the list became* — how many lines were read and how many entries made; every folder entry by its path, marked as taking everything in it; and what was not made an entry — each skipped line with its number and why, and how many lines were duplicates or covered by a listed folder (`-v` names those, and each file entry). Where rule 10 asks its question, the skipped lines are a count until `l` is typed;
- *what happened* — one line that cannot be misread: `Saved as job NAME. Nothing has been copied yet.`, or `Saved as job NAME. Running it now:` followed by the transfer's own report, or `Saved as job NAME. Not run.` after a question answered no;
- *what to do next* — `Run it: blit jobs run NAME` and `Saved jobs: blit jobs list`.

Every line of the list is accounted for: an entry, part of a listed folder, a duplicate, a comment, or skipped.

**The saved selection.** The job keeps the entries — each a path below the source as its exact components (text, or the name's own bytes where it is not text), and whether it was a file or a folder — in order, each with its number. Not the list's lines, not its comments. For people it also keeps the list file's name, how many lines it had and how many were skipped. The form is versioned; the engine is given this and nothing else. A job file given to `jobs run` is checked as it is read: an entry whose components are not plain names is refused.

**Running.** `blit jobs run NAME`, as any saved job — the name is the job's own from the moment it is saved, and the command printed works whether or not the list file still exists.
- The entries are the manifest: nothing is matched against a walk of the source, and only listed folders are walked.
- Each entry is opened beneath the source as what it was when resolved. One that is gone, or is no longer that — a file where a folder was listed, a folder where a file was — is skipped and said, exit 2 (rule 5).
- A folder entry is walked when the job runs: a file added to it since is copied; and every file found in it travels under its own exact path and has its own outcome in the run's record. A retry sends exactly the files that failed — one file of a listed folder, not the folder — with no deletion, as a retry is made today; a fresh run walks the folder again.
- An entry, and each file found under one, is known by its exact path and number from manifest to outcome, never by the text shown for it (D-2026-11-24-1). `jobs retry` and a list's job give the engine the same thing: a selection of exact entries.
- The job's other options are the job's, as `--save` keeps them today: a job saved with `--dry-run` runs as a dry run.

**`mirror`'s boundary.** The folders a `mirror` job lists travel to the destination as the roots of the mirror, and deletion is planned within them and nowhere else, whatever the delete scope. That a root was listed is what allows deletion in it — not what was sent from it: a listed folder that is empty at the source empties its counterpart, and a list whose every line was skipped lists no root and deletes nothing. A root that has gone from the source since, or could not be read whole, is skipped and said, and nothing under its counterpart is deleted.

**A remote source.** Resolving sends the list's bytes to the source's daemon in bounded messages and gets back the entries and the report as structured fields; running sends the selection the same way. Both are spoken under a raised contract — the session's and the daemon-to-daemon operation's — and an older peer refuses them before anything changes; a selection cut short in the sending starts nothing. The destination receives entries as it receives any manifest, and a mirror's roots with them.

**`check` with a list.** `blit check --files-from` resolves the list by the same rules and compares the entries it resolved to, saying the skipped lines the same way, exit 2 where any was skipped. It saves no job and asks nothing: it changes nothing.

**Notes (rule 12).** A saved job gains one optional text. `--note` is taken wherever a job is saved — a transfer with `--save` or a list, and `blit jobs save` — and refused, with the reason, on a command that saves none. `blit jobs note NAME "text"` sets or replaces it; an empty text removes it. `blit jobs list` shows it under the job. It travels in the exported file as a field of its own.

**What leaves.** The engine's reading of a list at transfer time, and with it the measured hazard: `mirror -y --delete-scope all --files-from` deleting every destination file a list does not name — and, with lines written `./a.txt`, the whole destination. The first slice closes the hazard before anything else is built.

## Measured (2026-11-26 and -27; the whole record is in `FILES_FROM_LISTS.md`)

- The owner's list fails today: from Windows PowerShell 5.1 (UTF-16 with a mark) it is refused whole with a raw error report; from PowerShell 7 every line — a full path — fails, exit 2, after a 30 s retry pass; a folder line copies nothing in it.
- `mirror -y --delete-scope all --files-from`: every unlisted destination file deleted, exit 0; with `./` lines, nothing copied and everything deleted.
- A line with a space at its end copies the file without one, exit 0 (the list's lines are stripped today).
- A list is matched against a walk of the whole source: a three-line list enters every folder, and a file in a folder that can be entered but not listed is reported missing.
- Today's words: `--save nightly` prints `saved job nightly; \`blit jobs run nightly\` runs it again` and then runs; `blit jobs list` shows the runs, then `Saved jobs (N):`; `blit jobs run` takes a saved job's name or a job file, and a name shaped like a run's ID is refused. A job's name is 1 to 64 letters, digits, `-`, `_` or `.`.
- Today's question before deleting (`confirm.rs`): `[y/N]`; anything but yes stops with nothing done, exit 0; with nobody to answer, exit 1 naming `-y`.

## Engine work this plan leans on

Each was measured on today's build, is older than every Active plan, and is a fault of every transfer, not of lists. Each has its own plan or finding (`TRANSFER_RULINGS.md`, `TREE_FIDELITY.md`; D-2026-11-27-4); until it is mended, a list's job does what is said here.
- **The source opens an entry by a path it rebuilds**, so a file or folder swapped for a link after resolving is followed. A list's job needs each entry opened beneath the source's root as what it was; that is the same rooted open every transfer needs.
- **Two source names that are one name at the destination** — `A` and `a` where it folds case — lose a file, exit 0. Ruled 2026-11-27: the second is a reported failure, exit 2, for every transfer.
- **A destination file's other hard-linked names, and a destination link's target, are written through.** Ruled 2026-11-27: kept, and said in the manual.
- **Of two source names with one display text, one is delivered**, exit 2.
- **No transfer carries an empty directory or a link.** Ruled (D-2026-11-26-1, D-2026-11-27-4): both are to be carried. Until they are, a listed folder that is empty, and a listed link, are skipped and said (rule 5).

## Acceptance criteria

- [ ] **AC-1 (the owner's example)**: on Windows, `(Get-ChildItem <src> -Recurse).FullName > filelist.txt` from Windows PowerShell 5.1 and from PowerShell 7, then `blit copy --files-from filelist.txt <src>\ <dst>\`: every line accounted for in the report, a job saved under a name of rule 9, its run command printed, nothing copied, exit 0. `blit jobs run` of that name: the tree is at the destination, exit 0 — also after `filelist.txt` has been deleted. With `--now`: the same in one step, the report saying it was saved and run, and the job in `blit jobs list`. With `<src>` a drive root, and a folder below it (NETWATCH-01).
- [ ] **AC-2 (Unix)**: `find . > list` and `find "$PWD/src" > list`, resolved and run: the tree copied, exit 0, on Linux and macOS.
- [ ] **AC-3 (the rules)**: a `#` line is no entry; `a.txt ` with a space at its end names that file and not `a.txt`; a folder line brings everything in the folder, and a file added to it after resolving is copied by the run; a line outside the source, one that names nothing, and a link are each skipped with their line number and reason, the rest saved, exit 2; a list holding a NUL, and one that is not text, are refused whole, nothing saved.
- [ ] **AC-4 (`mirror`)**: a list of two folders and one file, for `mirror`: two entries, the file's line skipped, exit 2. Run: each folder mirrored — a listed folder that is empty at the source empties its counterpart — and a destination file outside both untouched whatever the delete scope. A list whose every line is skipped deletes nothing; a listed folder gone since resolving deletes nothing. Local, push, pull and daemon to daemon. The measured wipe cannot be made.
- [ ] **AC-5 (nothing until run)**: a command with a list and without `--now` changes nothing at either end, on every route; the report's second part says so in the words of rule 11, and the words differ when it ran.
- [ ] **AC-6 (`--now` and skipped lines)**: with a line skipped, `--now` asks rule 10's question; `l` shows the skipped lines and asks again; `y` runs what resolved, exit 2; any other answer leaves the job saved and not run, nothing changed, exit 2; `-y` runs without asking; standard input closed: saved, not run, exit 1, `-y` named.
- [ ] **AC-7 (at run)**: a listed file gone since resolving, and a listed file that is now a folder, are each skipped and said, the rest copied, exit 2; a three-line list in a large tree enters no folder the list does not name; a file in a folder that can be entered but not listed is copied.
- [ ] **AC-8 (retry)**: a folder entry of three files, one failing: `jobs retry` sends that one file and deletes nothing; a later fresh run copies a file added to the folder since.
- [ ] **AC-9 (remote)**: AC-1 to AC-8 with the source on a daemon, and daemon to daemon; a list of 100,000 lines resolves and runs within the transport's message limit; a selection cut short in the sending starts nothing; an older peer, on either version check, refuses before anything changes.
- [ ] **AC-10 (names and notes)**: with no `--save`, the job's name is the verb and the time, and a second job saved in the same second has another name; `--note` and `blit jobs note` each set the text `blit jobs list` shows and the export holds; `--note` on a command that saves no job is refused.
- [ ] **AC-11 (an earlier job)**: a job saved with a list by the release before this is refused when run, nothing changed, with the command to give instead.
- [ ] **AC-12 (`check`)**: `blit check --files-from` compares the entries the list resolves to and says its skipped lines, exit 2 where any was skipped.
- [ ] **AC-13 (said)**: the help for `--files-from`, `--now` and `--note`, and the manual, state the rules and the limits; a refused list and a skipped line each say what to do.

## Slices

1. **The hazard, first** — `mirror` with `--files-from` is refused at the command, in the core's entry points and at a daemon, until slice 2 gives lists their own way. Independent, small, and it removes the one way a list deletes today.
2. **Resolve, save and run, local** — the rules; the report of rule 11; the saved selection and the job's name; the engine taking entries as its manifest; `--now` and its question; `mirror`'s roots; a retry's exact files; `check`; an earlier job refused.
3. **Remote** — the daemon resolves; the selection, a mirror's roots and the report in bounded messages; both contracts raised.
4. **Notes** — the job's text, `--note`, `blit jobs note`, `blit jobs list`.
5. **Said** — the help, the manual brought up to date, the CHANGELOG; AC-1 on NETWATCH-01, AC-2 on macOS through CI.

## Open questions

None the owner's. Every decision above is ruled (D-2026-11-27-3).

## Review history

- **`list-jobs-plan-r1`** (Codex openreview, the plan's file alone, at `d1fdada8`; 2026-11-27): `acceptable_with_changes`, capability_ok and guard_confirmed true — "I would keep the draft's two-step design. … The compile/run split serves the goal." Five revisions, four made as asked: (1) a mirror's listed folders travel as its roots, deletion planned within them only, an empty folder told from an empty list (`mirror`'s boundary, AC-4); (2) each entry opened at run as what it was when resolved, a hand-edited job file checked, and the engine's own faults named as work this plan leans on (Running, AC-7); (3) every file found under a folder entry has its own path and outcome, so a retry sends the files that failed (AC-8); (5) the job has a name of its own from the moment it is saved, and `check` follows the same rules (rule 9, AC-12). The fourth — a report that accounts for every line — is made (rule 11); its other half, a separate command with no run in the same step, is not: the owner ruled the same day that a command with a list saves and does not run unless told to (rule 8), and that a run in the same step asks first when lines were skipped (rule 10).
- **After r1, the owner ruled every pending decision** (2026-11-27, D-2026-11-27-3): `--now`; the name of rule 9; notes as the user's description of a job, set both ways; rule 10's question; one rule for a full path on every system; plain text only; an earlier job's list refused; a job saved on every command with a list, `--now` or not.
- The superseded draft had seven Codex openreviews (`files-from-plan-r1` to `-r7`, 2026-11-27), each `acceptable_with_changes`. Every round upheld closing the `mirror` hazard first; the rounds' other findings were, more and more, the cost of reading a list at transfer time on every route. Carried into this plan from them: the list's lines resolved on the machine that holds the source; the entries as the manifest, with no walk of the source; an entry known by its number, never its text; bounded messages for a large list; the hazard as the first slice.
