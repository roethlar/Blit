# Lists compiled into jobs

**Status**: Draft
**Created**: 2026-11-27
**Supersedes**: `docs/plan/FILES_FROM_LISTS.md` (a Draft, never Active; D-2026-11-27-2). Its measurements and its seven review rounds stand as the record this plan was drawn from.
**Decision ref**: D-2026-11-27-2 (the direction); — (activation, once approved)

## The owner's words (verbatim)

- 2026-11-26: "well I need it to work, so plan for that. then review the plan with codex until consensus." — "lists from whatever tool in whatever format cannot erroneously delete files or skip files while reporting success or this tool is dangerous." — the working example, in PowerShell: `(Get-ChildItem D:\ -recurse).FullName > filelist.txt`.
- 2026-11-27, on `mirror` with a list: "folders only. anything in the list that does not cleanly parse to an existing folder gets skipped with a log line." Asked what the run then exits with: 2 if anything was skipped.
- On a line that names a folder: "we cannot possibly account for every scenario here. make it clear that using a list file is first in order of operations. if it lists D:\Photos and D:\Photos\pic.jpg and D:\Photos has pic2.jpg in it, that gets swept up in D:\Photos. rely on help and man page (we have one? if not, we need one) to make this clear."
- On a line's text: "# is for comments. lines are literal, including spaces. we're not leaning into accounting for every user error. make the help clear, make the messages clear. obey the core principles: FAST, SIMPLE, RELIABLE file transfer. simple and reliable mean follow the easy, obvious, CONSISTENT rules. do a sweep for consistency after this, so any place where something works differently from all the other things like it gets a plan to fix."
- On a `copy` line that cannot be acted on: the same rule as `mirror` — skipped with a log line, exit 2.
- The direction: "we need a overall plan about path translation and how these lists work. how about a normalization action that reads a file, resolves the paths in some way that is unambiguous to blit or blit-daemon, the transfer engine, and saves that as a job, hands the user the job ID and the start command for the user to run later? maybe simpler?" — and: "the list saved in the job should essentially be compiled code for blit. meaning, comments don't need to be in there. a user can add comments to a saved / exported job, so they can live there or in the user's source files. this might need more machinery for the job comments. plan it"

## Goal

A list of files is turned into a job in one visible step, and run in another. The first step — compiling — reads the list, resolves every line on the machine that holds the source, says what each line became and which lines it skipped, copies and deletes nothing, and saves the result as a job: the exact entries, in blit's own form, with the job's ID and the command that runs it. The second step runs that job like any saved job. The transfer engine never reads a list: it is given entries. Whatever a list's tool or format, nothing is copied or deleted until the owner of the list has seen what it resolved to.

## The rules (the owner's rulings, and what follows from them)

1. **A list is text, one path to a line.** A line starting with `#` is a comment. Every other line is the path exactly as written, spaces included. (A file whose name starts with `#` is listed as `./#name`. Said in the help.)
2. **The list comes first.** It decides what the job holds; the job's other options then apply to those entries as they apply to any transfer.
3. **A line names a path on the machine that holds the source**, in that machine's own syntax: relative to the source, or a full path that lies inside it.
4. **A folder is the folder and everything in it** — as it stands when the job runs.
5. **A line that cannot be acted on is skipped with a log line** — it names nothing there, lies outside the source, or names what no transfer carries — and anything skipped makes the exit status 2. One rule, for compiling and for running, for `copy` and for `mirror`.
6. **`mirror` takes folders only.** A line that is not an existing folder is skipped (rule 5). Each folder listed is mirrored from the source's own content, and nothing is deleted outside the folders listed.
7. **The compiled list is blit's, not the user's.** It holds entries, not lines: no comments, nothing to read again. Comments live in the user's own list, and on the job (Comments, below).
8. **The help and the manual say all of this.** The manual (`docs/cli/blit.1.md`, which names no filter option today) is brought up to date with it.

## Pending owner decisions (each with the plan's recommendation)

- **P1 — where compiling lives.** (a) A `jobs` action beside `save`, `export` and `run` — `blit jobs compile copy --list filelist.txt D:\ E:\backup\`, taking the verb and that verb's own options — which prints the job's ID and `blit jobs run <ID>` [recommended: `jobs` is where jobs are made, kept and run, and a transfer verb then always transfers]. (b) The verbs' own `--files-from` does it: `blit copy --files-from filelist.txt D:\ E:\backup\` compiles, saves and does not copy.
- **P2 — the verbs' `--files-from`.** (a) Removed: one way to use a list, and a command that still gives the option is told so, with the command to use [recommended]. (b) Kept as a short form that compiles, shows the summary and runs at once.
- **P3 — a job's comment.** (a) One piece of text on the job — given when compiling (`--comment`), kept in the saved job and in its exported file, shown by `blit jobs list`; an exported job file can be edited by hand to change it, and `blit jobs save` takes a job file as well as a run's ID, so the edited file can be kept [recommended]. (b) No comment on the job; comments live only in the user's own list.
- **P4 — lines skipped while compiling.** (a) The job is made from what resolved, each skipped line is said, exit 2 — rule 5, unchanged [recommended]. (b) No job is made unless every line resolved.
- **P5 — a full path.** (a) The same on every system: one inside the source names that entry, one outside is skipped (rule 5) [recommended]. (b) On Unix a leading `/` is read as rsync reads it, relative to the source.
- **P6 — a list that is not text.** (a) UTF-8, or UTF-16 or UTF-8 saved with a byte-order mark (Windows PowerShell 5.1's `>`); anything else — bytes that are not text, a NUL — refuses the whole list, with the way to save it said [recommended: nothing is guessed; a name holding a line break cannot be listed, and the help says so]. (b) Also a NUL-separated form, behind an option.
- **P7 — a job saved with a list by an earlier blit** (its lines kept as they were). (a) Refused when run, with the command that compiles its list anew [recommended: no old rule is kept alive to read it]. (b) Read by the old rule.

## Non-goals

- Reading every list any tool can write. The rules above are few and said; a list that does not fit them is refused or its lines skipped, in plain words (the owner: "we're not leaning into accounting for every user error").
- `move` with a list: refused, as today.
- Patterns: a list holds paths; patterns are `--include` and `--exclude`.
- The faults of the transfer itself met while this was planned (Found on the way): they are not about lists, and go to the consistency sweep the owner asked for.

## Design

**Compiling.** The list is read once. On the source's machine — this one for a local source, the daemon for a remote one — each line is parsed by that machine's path syntax and looked up: a relative line under the source, a full path where the source is one of its folders. What it finds decides the entry: a file, or a folder (rule 4). A line that finds nothing, lies outside, climbs above the source, or names what no transfer carries (a link, a device) is skipped and said, with its line number and why (rule 5). For `mirror`, only folders become entries (rule 6). Two lines that are one entry are one; an entry inside a listed folder is covered by the folder. The summary says how many lines were read, how many entries were made, and each line skipped; then the job's ID and the command that runs it. Nothing at the source or the destination is touched.

**The compiled selection.** The job keeps the entries — each a path below the source as its exact components (text, or the name's own bytes where it is not text), and whether it was a file or a folder — in order, each with its number. Not the list's lines, not its comments, not its file name's contents. For people it also keeps where the list was and how many lines it had. The form is versioned; the engine is given this and nothing else.

**Running.** `blit jobs run <ID|NAME|FILE>`, as any saved job. The entries are the manifest: nothing is matched against a walk of the source, and only listed folders are walked. An entry that is not there when the job runs — or is no longer what `mirror` needs — is skipped and said, exit 2 (rule 5). An entry is known by its number from manifest to outcome, never by the text shown for it (D-2026-11-24-1), which is also how a retry names what failed: `jobs retry` and a list job give the engine the same thing, a selection of exact entries.

**A remote source.** Compiling sends the list's bytes to the source's daemon in bounded messages and gets back the entries and the skipped lines as structured fields; running sends the selection the same way. Both are spoken under a raised contract, and an older peer refuses them before anything changes. The destination needs nothing new: it receives entries as it receives any manifest.

**Comments (P3).** A job gains one optional text, for people; nothing reads it for a decision. It is set when compiling, travels in the saved job and its export, and shows in `blit jobs list`. The exported file is the form to edit by hand; `blit jobs save <FILE> <NAME>` keeps an edited file — today `save` takes only the ID of a job that ran.

**What leaves.** The engine's reading of a list at transfer time, and with it the measured hazard: `mirror -y --delete-scope all --files-from` deleting every destination file a list does not name — and, with lines written `./a.txt`, the whole destination. Under P2 (a) the option leaves the verbs. The first slice closes the hazard before anything else is built.

## Measured (2026-11-26 and -27; the whole record is in `FILES_FROM_LISTS.md`)

- The owner's list fails today: from Windows PowerShell 5.1 (UTF-16 with a mark) it is refused whole with a raw error report; from PowerShell 7 every line — a full path — fails, exit 2, after a 30 s retry pass; a folder line copies nothing in it.
- `mirror -y --delete-scope all --files-from`: every unlisted destination file deleted, exit 0; with `./` lines, nothing copied and everything deleted.
- A line with a space at its end copies the file without one, exit 0 (the list's lines are stripped today).
- A list is matched against a walk of the whole source: a three-line list enters every folder, and a file in a folder that can be entered but not listed is reported missing.

## Found on the way — not this plan's

Measured on today's build, older than every Active plan, and not about lists: two source names that are one name at the destination lose a file, exit 0 (STATE, Open questions); a destination file's other hard-linked names, and a destination link's target, are written through; of two source names with one display text one is delivered, exit 2; a plain copy carries no link and no empty directory (D-2026-11-26-1 for the second); a newer destination file of the same size is reported `Up to date`; the source opens an entry by a path it rebuilds. Each goes to the consistency sweep or a finding of its own.

## Acceptance criteria

- [ ] **AC-1 (the owner's example)**: on Windows, `(Get-ChildItem <src> -Recurse).FullName > filelist.txt` from Windows PowerShell 5.1 and from PowerShell 7, compiled for `copy`: every line an entry, exit 0, the job's ID and run command printed, nothing copied. Run: the tree is at the destination, exit 0. With `<src>` a drive root, and a folder below it (NETWATCH-01).
- [ ] **AC-2 (Unix)**: `find . > list` and `find "$PWD/src" > list`, compiled and run: the tree copied, exit 0, on Linux and macOS.
- [ ] **AC-3 (the rules)**: a `#` line is no entry; `a.txt ` with a space at its end names that file and not `a.txt`; a folder line brings everything in the folder, and a file added to it after compiling is copied by the run; a line outside the source, one that names nothing, and a link are each skipped with their line number and reason, the rest compiled, exit 2.
- [ ] **AC-4 (`mirror`)**: a list of two folders and one file, compiled for `mirror`: two entries, the file's line skipped, exit 2. Run: each folder mirrored, a destination file outside both untouched whatever the delete scope. The measured wipe cannot be made: no command reads a list and deletes.
- [ ] **AC-5 (nothing until run)**: compiling changes nothing at either end, on every route; a job compiled and never run leaves both as they were.
- [ ] **AC-6 (at run)**: a listed file gone since compiling is skipped and said, the rest copied, exit 2; a three-line list in a large tree enters no folder the list does not name.
- [ ] **AC-7 (remote)**: AC-1 to AC-6 with the source on a daemon, and daemon to daemon; a list of 100,000 lines compiles and runs within the transport's message limit; an older peer refuses before anything changes.
- [ ] **AC-8 (comments, P3)**: a comment given at compile shows in `blit jobs list` and in the export; an exported file edited by hand is kept with `blit jobs save` and runs the same entries.
- [ ] **AC-9 (said)**: `--help` for the compile action and the manual state rules 1 to 6 and the limits; a refused list and a skipped line each say what to do.

## Slices

1. **The hazard, first** — `mirror` with `--files-from` is refused at the command, in the core's entry points and at a daemon, until slice 2 gives lists their own door. Independent, small, and it removes the one way a list deletes today.
2. **Compile and run, local** — the compile action (P1), the rules, the compiled selection in the job, the engine taking entries as its manifest, `jobs run`; the verbs' `--files-from` under P2; an earlier job's list under P7.
3. **Remote** — the daemon resolves; the selection and its answers in bounded messages; the contract raised.
4. **Comments** — the job's text, `jobs list`, `jobs save <FILE>` (P3).
5. **Said** — the help, the manual brought up to date, the CHANGELOG; AC-1 on NETWATCH-01, AC-2 on macOS through CI.

## Open questions

P1–P7 above.

## Review history

- The superseded draft had seven Codex openreviews (`files-from-plan-r1` to `-r7`, 2026-11-27), each `acceptable_with_changes`. Every round upheld closing the `mirror` hazard first; the rounds' other findings were, more and more, the cost of reading a list at transfer time on every route — what bytes mean, whose syntax, what an older peer or an older job would do. Carried into this plan from them: the list's lines resolved on the machine that holds the source; the entries as the manifest, with no walk of the source; an entry known by its number, never its text; bounded messages for a large list; the hazard as the first slice. Left behind with the draft: reading lists inside the transfer.
