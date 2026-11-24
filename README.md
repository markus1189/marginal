# marginal

> [!WARNING]
> ## 🚨 SLOP WARNING 🚨
>
> **This is a vibe-coded, LLM-generated toy.** Nearly every line of code,
> commit message, and paragraph of documentation here — including this
> sentence — came out of an agent. It has not been reviewed line by line by a
> human, it has not been audited, and it is not production software.
>
> Do not depend on it. Do not run it on anything you would miss. Read the
> source before you trust a single claim in this README, because the README was
> written by the same process that wrote the bugs.

Annotate a document in a terminal at whatever granularity you actually mean —
an inline code span, a table row, a range of list items, a whole section — and
emit the result as prose an agent can act on. Markdown gets all of that; any
other text file gets paragraphs and lines, through the plain backend below.

POC scope: open a file, navigate, select, comment, emit JSON + feedback
markdown. No gate semantics yet; three launchers exist — two for annotating an
agent's reply, one per host style, and one that reviews a git diff and hands
back comments anchored to real files. See `STATUS.md` for what exists, what does
not, and why.

## Run

```sh
nix develop                      # rust toolchain + the checkers behind ./check
cargo run --release -- PLAN.md
```

or without the dev shell:

```sh
nix run . -- PLAN.md
```

## Usage

```
marginal FILE.md [--result PATH] [--label NAME] [--format NAME] [--raw]
marginal --dump-blocks FILE.md     # headless: print the navigation units
marginal --help                    # exits 0 (2 if an argument is not UTF-8)
```

`--label NAME` replaces the path everywhere a human reads it — the title bar and
every location in the feedback markdown. It exists for launchers, which open a
temp file whose absolute path is noise the consumer cannot use. `source.path` in
the result JSON still records where the bytes came from; `source.label` carries
the name, and is omitted entirely when no label was given.

`--dump-blocks` prints the flat navigation-unit table, which is how the parser
gets checked without a terminal:

```
  0  heading      L1-1  level=1
  1  list-item    L3-3
  2  paragraph    L5-5
```

## File formats

Two backends. Which one runs is decided by the extension, once, before either
the TUI or `--dump-blocks` sees a unit:

| extension | backend | what you get |
|---|---|---|
| `.md`, `.markdown`, `.mdown`, `.mkd`, `.mkdn`, `.mdwn` | **markdown**, via comrak | everything below: headings, list items, table rows, YAML front matter as one unit, the inline hierarchy, syntax colour |
| anything else | **plain** | paragraphs, lines, comments, JSON |

`--format markdown` and `--format plain` override the guess in either direction.
It is the answer for a file with no extension, and for the `.txt` that is really
markdown. An unknown name is refused before the session starts, because the
wrong backend is otherwise silent — a `.tex` file parsed as markdown does not
fail, it builds units out of `#` and `_` that mean nothing there and files every
comment against the wrong lines.

The plain backend knows exactly one rule: **a paragraph is a run of consecutive
non-blank lines.** That is enough for `.tex`, `.rst`, `.org`, `.txt` and anything
else to navigate by paragraph, narrow to a single line with `-`, select ranges,
comment, and emit the same result JSON and feedback markdown as markdown does —
the output format never follows the input format. What it does not give you is
syntax colour (there is nothing to tag), table alignment (there are no table
rows), or any structure a blank line does not reveal: a `\section{Intro}` on the
line above its first sentence is one unit with that sentence, and no amount of
staring at the bytes says otherwise.

It is also, unlike the markdown backend, *universally* gapless: the units are a
partition of the lines, so every non-blank line is in exactly one of them
whatever the input. `blocks.rs` lists four shapes where markdown does not manage
that.

## Output

**Use `--result PATH`.** The TUI needs a real tty, so it refuses to start when
stdout is redirected — which means the feedback markdown it prints on exit can
only ever land on the screen, never in a pipe. The result JSON is the only
machine-readable route, and it carries the same markdown in
`feedbackMarkdown`.

Exit codes: `0` nothing was annotated, `1` something was, `2` tool failure
(unreadable file, no tty, bad flag, an argument that is not valid UTF-8) — or a
session that ended without the human quitting: SIGTERM, SIGHUP or SIGINT, a
terminal that failed or hung up, an internal panic. Those still go through the
same ending as a quit: the terminal is restored, the result file is written
(with `"final": false`, see below), the feedback is printed if there is still a
terminal to print it on, and the reason goes to stderr. Only SIGKILL skips all
of that, and what it cannot skip is the autosave.

Argv is decoded before a single flag is read, so an argument that is not valid
UTF-8 is a tool failure whatever else is on the command line — `--help`
included. A Linux filename is an arbitrary byte string, so this is reachable
from an ordinary glob; the alternative, printing help while quietly dropping the
one argument nobody could read, is worse than exiting `2` and saying so.

A real run, annotating the inline code span in
``Use `parse_document` and the [comrak docs](https://docs.rs) here.``:

```json
{
  "version": 2,
  "decision": "changes-requested",
  "source": { "path": "PLAN.md", "lines": 5 },
  "annotations": [
    {
      "id": "a1",
      "type": "comment",
      "blockKind": "code-span",
      "startLine": 5,
      "startCol": 5,
      "endLine": 5,
      "endCol": 20,
      "wholeLines": false,
      "originalText": "`parse_document`",
      "text": "parse once and reuse the arena"
    }
  ],
  "feedbackMarkdown": "# Review feedback: PLAN.md\n\n## PLAN.md:5:5-20 · code-span\n> `parse_document`\n\nparse once and reuse the arena\n",
  "final": true
}
```

`annotations` and the `##` sections of `feedbackMarkdown` run in **document
order** — general comments first, then by `startLine` and `startCol` — whatever
order they were written in. Ids are handed out in creation order and never renumbered, so `a3` can come
before `a1`, and an id removed with `x` leaves a gap.

`wholeLines` says whether the span covers its lines entirely, so a consumer
knows to quote whole lines rather than a fragment. It also picks the location
format: `PLAN.md:5` for whole lines, `PLAN.md:5:5-20` for a fragment.

**General comments** (`C`) are about the document as a whole and quote nothing.
In the JSON one is `type: "general"` and carries **only** `id`, `type` and
`text` — no `blockKind`, no line or column fields, no `originalText`, not even as
`null`. Branch on `type` before reading a location; a span comment is always
`type: "comment"` and always has all of them. In `feedbackMarkdown` each gets a
section headed by the bare name and no blockquote:

```json
{ "id": "a3", "type": "general", "text": "split this plan in two" }
```

```markdown
## PLAN.md · general

split this plan in two
```

`version` is `2` since general comments exist, because a `1` consumer could
assume every annotation has a span. The top-level `final` key below is additive
and did not bump it.

### The result file

**It is saved as you go, and `final` says whether the session is over.** The
annotations are the product, so they are not kept only in memory until the last
keypress: every time one is added, removed or changed, the whole result is
rewritten with `"final": false`. When you quit, `finish` writes it once more
with `"final": true`. A session that is killed outright — `SIGKILL`, a power
cut — therefore leaves every annotation it had committed, and loses at most the
comment still open in the editor.

Every write goes to a temporary file beside the target that is then renamed
over it, so a reader sees the previous version or the next one, never a
truncated or half-written file. The target is the far end of any symlink, so a
`--result` link stays a link.

What this means for a consumer:

| File | Meaning |
|---|---|
| absent | **No verdict.** Nothing was ever committed, or marginal never ran, or the write failed (see below). Before the first annotation nothing is written, so a session killed early still leaves no file. |
| `"final": true` | **The verdict.** The human quit; `decision` and `annotations` are what they meant to hand back. |
| `"final": false` | **Not a verdict, but real work.** The session ended without the human quitting. Every annotation in it was committed by the human; whether they were done is unknown. Surface it as an interrupted review — do not discard it, and do not report it as approval when it is empty. |

The bundled launchers read it that way. On `"final": false` with annotations,
they hand the annotations back under a notice that the review was interrupted
and may be incomplete: `marginal-last` and `marginal-diff` on stdout with exit
`0`, and the pi extension as the next prompt. With no annotations they report
an interrupted review with no verdict (`2` from the bash launchers, a warning
in pi), never "No annotations". A file without the key comes from a marginal
that wrote only on quit, and counts as final.

## Launchers: annotating an agent's reply

Two hosts, two ways onto a tty. pi is a terminal program and can lend marginal
the one it already holds; Claude Code runs the launcher from a tool call with no
tty anywhere in reach, so one has to be borrowed from tmux. The document model —
which messages go in, how they are headed, what `--label` they carry — is the
same in both, deliberately.

All five ride the package, so `nix profile install github:markus1189/marginal`
is the whole install and there is no separate version to keep in step:

```
$out/bin/marginal
$out/share/pi/extensions/marginal-annotate.ts
$out/share/claude-code/skills/marginal-{last,diff}/{SKILL.md,marginal-*}
$out/share/claude-code/mods/marginal/
$out/share/opencode/plugins/marginal/
$out/share/claude-code/lib/marginal-launch.bash
```

The two bash launchers and the mod share one file, `launchers/lib/marginal-launch.bash`:
the binary lookup and the tty borrowing below. They source it, from
`../lib/` in a checkout and from its store path once packaged.

The packaged launchers are wrapped (`makeWrapper --suffix PATH`) with
everything they call: jq, git, gawk, iconv, coreutils, grep, sed and tmux. A
bare install works on a machine that has none of them. It's a suffix, so your
own tools still come first, above all your own tmux: a tmux client of a
different version than the running server fails with a protocol mismatch. In
a checkout, a missing tool is named on stderr instead of surfacing as a
misleading error. A missing `iconv` used to report "not valid UTF-8".

Each of them looks its binary up as `$MARGINAL_BIN`, then
`<repo>/target/release/marginal`, then the absolute path baked in at install
time, then `marginal` on `PATH`. The repo build wins in a checkout, so you
review with what you just compiled; a packaged copy finds the binary it was
built beside rather than whatever `PATH` offers, because the two are one
derivation and therefore one version. The sentinel is `@marginalBin@` and the
flake substitutes it with `--replace-fail`, so renaming it breaks the build
instead of shipping a launcher that cannot find anything.

In all three, a candidate is taken only if it actually runs (`marginal --help`
exits 0), not merely because it exists or is executable. A repo build linked against a nix glibc
keeps its `x` bit after a garbage collection deletes that glibc's loader, and
exec then fails with ENOENT. A candidate that exists but doesn't run is
skipped with a warning on stderr.

### pi — `/marginal`

`.pi/extensions/marginal-annotate.ts` registers `/marginal` in
[pi](https://github.com/badlogic/pi-mono). It takes the agent's last message,
writes it to a temp `.md`, suspends pi's TUI, runs marginal over it, and sends
`feedbackMarkdown` back as the next prompt. Exit `0` sends nothing.

| Command | Document handed to marginal |
|---|---|
| `/marginal` | the last assistant message, bare |
| `/marginal 3` | the last 3 assistant messages, plus the prompts between them |
| `/marginal all` | the whole branch |

One message goes in bare, so its line numbers are its own. Anything wider is
assembled with a `## you [n]` / `## agent [n]` heading per message — otherwise a
comment cannot say which message it means. Thinking blocks, tool calls and tool
results are dropped; the numbering counts what survived.

In a checkout it loads as a project-local extension, which pi only does in a
trusted project — so start pi with `-a`, or trust the project once. Everywhere
else, symlink the packaged copy into pi's global extension directory, which is
auto-discovered and `/reload`-able:

```sh
ln -s "$(nix build --print-out-paths .#marginal)/share/pi/extensions/marginal-annotate.ts" \
  ~/.pi/agent/extensions/marginal-annotate.ts
```

`--label` is what makes it readable: the temp path is noise, so every location
reads `assistant-message:29 · list-item`, or `conversation:64 · paragraph` for
the wider views.

No tty relocation is involved. pi already owns the terminal, so the extension
stops the host TUI and starts it again in a `finally`. That is the whole trick,
and it only works for a host that is itself a terminal program.

The one thing that trick loses is what marginal prints on its way out. On exit
`2` after a session, where the result file couldn't be written and the review
went to stdout as its last copy, that text is on the terminal and nowhere
else. It can't be captured, because stdout has to be the tty. So the extension
holds the screen ("Press Enter to return to pi") before pi repaints over it,
then reports that nothing was sent. A result file that isn't valid JSON is
reported the same way instead of throwing out of the command.

The document builder — which messages go in, how they are headed — has its own
tests, since it is the part that can be wrong quietly:

```sh
node --test .pi/extensions/marginal-annotate.test.mjs
```

`./check` runs them too, as a flake check with its own `nodejs` — they used to
be skipped whenever `node` was absent from `PATH`, which locally was always.

### Claude Code — `/marginal-last`

`launchers/claude-code/marginal-last` is a bash script and `SKILL.md` beside it
is the slash command, which does nothing but run the script and read its stdout.
Both live here; installing is one symlink of the directory, so the two copies
cannot drift — from the checkout while working on it, from the package
otherwise:

```sh
ln -s "$PWD/launchers/claude-code" ~/.claude/skills/marginal-last
ln -s "$(nix build --print-out-paths .#marginal)/share/claude-code/skills/marginal-last" \
  ~/.claude/skills/marginal-last
```

Same three views (`/marginal-last`, `/marginal-last 3`, `/marginal-last all`),
same labels, same headers on the feedback.

The transcript is read from `~/.claude/projects/*/$CLAUDE_CODE_SESSION_ID.jsonl`
rather than from a session API. `isSidechain` entries (subagents) are dropped
along with thinking, tool calls, tool results and `isMeta` entries — the last of
those matters, since the injected skill body itself arrives as a user message.
So are the assistant entries Claude Code writes in the model's place: model
`<synthetic>` ("No response requested." after an interrupt) and
`isApiErrorMessage` ("API Error: …"). Either one would otherwise be offered as
"the last message".

There is deliberately **no fallback** when the session id is missing. A project
directory accumulates hundreds of past sessions and two windows on one repo
share it, so picking by mtime would hand over a conversation the human was never
in — silently, and with nothing in the document to give it away.

**The transcript is cut at the most recent user prompt before anything is
assembled.** That prompt is the `/marginal-last` invocation itself, so what is
offered for review is the message the human had actually read when they asked —
not the half-finished turn that is running the launcher. This has no pi
equivalent, where commands run outside the agent loop.

Which means "user prompt" has to be exact. Claude Code writes machine traffic as
ordinary user messages — task notifications, `!command` input and its output —
and the two kinds are not interchangeable: a slash-command stub records that the
human invoked something and is a valid place to cut, while a notification that
landed mid-turn is not, and cutting there would leave the in-flight turn in the
document. Both kinds are kept out of the document, matched by Claude Code's own
tag names (`command-name`, `bash-stdout`, `task-notification`, …), not by
"starts with a tag". A prompt that begins with `<div>` is the human's and
stays. The `[Request interrupted by user]` marker and the `isCompactSummary`
entry `/compact` leaves behind are machine traffic too.

`--dump` prints the assembled document and launches nothing, which is how the
builder gets checked without a terminal — the same trick as `--dump-blocks`:

```sh
launchers/claude-code/marginal-last 3 --dump
```

The tty comes from `tmux display-popup -E`, which blocks the caller for exactly
as long as the TUI runs and propagates its exit status unchanged (0/1/2/3 all
survive, measured). Without `$TMUX` it falls back to `alacritty -e`. With
neither, the launcher fails — a gate that cannot reach the human must say so
rather than answer for them.

**The result file is the verdict; the exit status is only a diagnostic.**
marginal writes it with `"final": true` in `finish` — after the last keypress,
before it picks its own exit code — on every run that reached the TUI, and keeps
a `"final": false` snapshot there while the session runs (see "The result file"
above). That is not a stylistic
preference: `alacritty -e sh -c 'exit 7'` returns **0**, so a launcher that reads
the exit status for the annotated/clean split announces "no annotations" over
real feedback on that path. Terminals that fork outright (ghostty,
gnome-terminal) are not used, because they would not block either.

**A missing result file does not mean the TUI never ran.** The write can fail
*after* a full session — the directory went away, the disk filled, the path was
replaced — and `finish` answers that by exiting `2` and printing the review to
stdout anyway, because at that point the markdown is the only copy of the
annotations there is. Driven in a 90×30 tmux pane to check it: annotate the code
span on line 3, delete the `--result` directory mid-session, press `q`. Result:
no file, `marginal: cannot write …: No such file or directory` on stderr, the
complete `# Review feedback` block on stdout, `rc=2`. Under the
`tmux display-popup -E` this launcher uses, that pane closes when the process
exits — so by the time the launcher looks, the rescued review is already gone.

The only thing a consumer may conclude from a missing result file is therefore
**that no verdict is available**: not that nothing happened, and not that the
human did not comment. The launcher's response is right in shape — refuse, exit
`2`, never answer for the human — and it now says "no verdict" rather than "it
never ran". What it still cannot do is *recover* the review in the lost-write
case, because nothing captures the popup's stdout. That is a code change and has
not been made.

Five behaviours the code has to defend against, all measured:

| Behaviour | Consequence |
|---|---|
| A tmux session with no attached client still runs the command and reports its status | A TUI nobody can see, waiting for a keypress nobody can send. Refused up front via `list-clients`. |
| One popup per client — a second concurrent caller gets `rc=0` having never run | Handled by the same rule as above: no result file, no verdict, exit `2`. |
| The popup inherits the tmux server's environment, not the caller's | The binary is passed by absolute path, and `LANG`/`LC_ALL`/`COLORTERM` are forwarded explicitly. |
| `alacritty` does not forward its child's exit status | Nothing reads `$rc` as a verdict; it appears only in the error message when no result file exists. |
| A popup outlives the launcher that opened it: kill the launcher (a tool timeout, Ctrl-C) and the human keeps annotating into a result nobody reads | The popup runs as a background job the launcher `wait`s on, since bash defers traps while a foreground child runs. TERM/INT/HUP exit `2`, and the exit closes the popup (`display-popup -C`) and kills the window. Measured on a nested tmux server: popup, marginal and tmux client all gone within a second, for a kill of the launcher or of its whole process group. |

marginal's `0`/`1` split is deliberately not propagated to the agent: a tool call
that exits non-zero reads as a broken command, and "the human commented" is not a
failure. The launcher exits `0` for both and puts the distinction in stdout,
which is what the agent actually reads; `2` is every failure, jq's included.

### Claude Code — `/marginal` (mod)

`launchers/claude-code-mod` is the same command as a Claude Code mod, a plugin
of function hooks, and it closes the gaps that make `/marginal-last` a
workaround. It reads `$.session.messages()` instead of guessing a transcript
path, and it runs as a command outside the agent loop, so there is no
in-flight turn to cut away. The feedback is submitted as your own next prompt,
as in pi, rather than handed to the model in a tool result for it to relay.
The plumbing filter is `/marginal-last`'s, by the same tag names.

The tty is still borrowed from tmux: the command spawns an inline bash helper
that sources `marginal-launch.bash` (sentinel `@marginalLaunchLib@`, or the
library beside the `marginal` on `PATH` in an unpackaged copy). The document
goes in on its stdin and the result file comes back on its stdout. The review
runs detached from the command hook, whose time budget it would outlast. A
second `/marginal` while one is open is refused.

Install by putting `$out/share/claude-code/mods/marginal` on
`CLAUDE_CODE_PLUGIN_DIRS`. Unverified so far: `/marginal` while a turn is
running (pi refuses then; this reviews whatever is there), and a reload of the
mod mid-review. A reload ends the helper, its trap closes the popup, and any
comment not yet committed is lost.

The `claude-mod` check runs `claude plugin validate --strict` and
`claude plugin test` against the `claude-code` of this flake's nixpkgs. Strict
`tsc` is out of the sandbox, because the engine writes the declarations it needs
(`.claude-plugin/types/`, gitignored by the engine itself) only when a session
loads the mod. After that, `tsc -p launchers/claude-code-mod` checks it by hand.

### opencode 2 — `/marginal` (TUI plugin)

`launchers/opencode/tui.ts` is the pi extension's command for opencode 2: same
arguments, same document, same prompts, and the same suspend-and-resume of a
host that already owns the terminal. It is also on the palette and on
`<leader>m`, as the command `marginal.annotate`. A second review while one is
open, and a review while the agent is running, are refused.

Install by linking the directory, not `tui.ts` alone, since it imports its two
siblings:

```sh
ln -s "$(nix build --print-out-paths .#marginal)/share/opencode/plugins/marginal" \
  ~/.config/opencode/plugins/marginal
```

`document.ts` there is a copy of the mod's (a symlink in the checkout), so the
document model and the prompt prefaces have one source. The `opencode` check
runs `bun test launchers/opencode`. Unverified: rebinding the key through
`cli.json`'s `keybinds."marginal.annotate"`, which did not take in the one run
that tried it with 2.0.26.

## Reviewing a git diff — `/marginal-diff`

`launchers/claude-code-diff/marginal-diff` reviews changes rather than prose:
the usual case is an agent that just did some work, committed or not, and a
human who would rather comment on the diff than describe the problem.

```sh
ln -s "$PWD/launchers/claude-code-diff" ~/.claude/skills/marginal-diff
ln -s "$(nix build --print-out-paths .#marginal)/share/claude-code/skills/marginal-diff" \
  ~/.claude/skills/marginal-diff
```

Its own directory, because the symlink above targets a skill and
`launchers/claude-code` is already spoken for by `marginal-last`. The package
keeps them apart the same way, under `share/claude-code/skills/`.

Every argument goes to `git diff` verbatim, so there is no second vocabulary:
nothing means `HEAD` (staged and unstaged together, which is what "what has
changed" usually means), `--cached` is staged only, `main...HEAD` is a branch,
`HEAD~3` the last three commits.

**There is no diff backend.** The launcher renders each hunk into a fenced
` ```diff ` block under a `##` file heading and a `###` hunk heading, and the
markdown backend opens that. Four granularities come out of it for free — the
two headings and the fence are navigation units, and `V` reaches any run of
lines *inside* the fence, because `Sel::Lines` is line arithmetic on the cursor
and never consults the block list.

What makes the result usable is that the launcher rendered the document, so it
knows what every line of it was. It writes a sidecar map — one row per document
line, carrying the file and line number on each side of the diff — and resolves
the annotations through it on the way back out. The human comments on a diff;
the agent is told `src/app.rs:312-314 (new)`. Paths are git's, relative to the
repository root whatever the current directory, and the feedback preamble says
so and names the root by its absolute path.

Deleted lines resolve to the **old** side and are labelled as such. They are not
in the working tree, and naming a nearby line for them would be a guess wearing
a fact's clothing. A selection crossing a hunk boundary comes back as separate
ranges rather than one spanning range, because the new-side numbering has a gap
there and a single range would claim lines nobody selected.

Both dumps are headless, the same trick as `--dump-blocks`:

```sh
launchers/claude-code-diff/marginal-diff --cached --dump      # the document
launchers/claude-code-diff/marginal-diff --cached --dump-map  # the line map
```

The map is worth printing because it is the one part that can be wrong without
looking wrong: a bad line number renders as a perfectly ordinary line number.

Six of git's own configuration knobs are overridden on the way in —
`--no-ext-diff`, `--no-color`, `--no-textconv`, `--submodule=short` (under
`diff.submodule=log` a submodule bump has no `diff --git` header and vanished),
`core.quotepath=false` and an explicit `--src-prefix=a/ --dst-prefix=b/`. The
last is not decoration: this was
written on a machine with `diff.mnemonicPrefix` set, where git emits
`--- c/keep.txt`, and under `diff.noprefix` the prefix strip would have eaten
the first two characters of every path. Combined (merge) diffs are refused
outright — `@@@` headers carry two prefix columns, and every counter here
assumes one.

Paths come from the `diff --git` header first, because a binary file, a mode
change and an empty new file have no `---`/`+++` pair to name them, and are
then refined by `rename`/`copy` lines and the `---`/`+++` pair. The TAB git
appends to a `---`/`+++` path containing a space is dropped. A path that git
C-quotes is decoded when all it holds is a `"` or a `\`. When it holds a
control character (TAB, newline) it stays in git's quoted form, `"tab\there.txt"`,
because that can't sit on one line of a document or in a field of the map. A
mode change is shown as `mode 100644 → 100755` under the file heading.

## Keys

| Key | Action |
|---|---|
| `h`/`j`/`k`/`l`, arrows | move by character / line |
| `C-d` / `C-u` | half page down / up |
| `C-f` / `C-b`, PgDn/PgUp | full page down / up (two lines of overlap) |
| `0` or Home / End | start / end of line |
| `J` / `K` | move by navigation unit |
| `w` / `b` | move by **inline node** — the next/previous code span, link, emphasis or text run |
| `g` / `G` | first / last line |
| `C-n` / `C-p` | move by **screen row** — reaches the middle of a line that wraps to many rows |
| `v` | select a range of units — `J`/`K` extends |
| `V` | select whole lines, ignoring unit boundaries — `j`/`k` extends |
| `+` / `-` (also `=` / `_`) | widen / narrow along the markdown hierarchy |
| `P` | pretty on / off — soft wrap and aligned tables (on by default; `--raw` starts off) |
| `z` | peek: the selection, wrapped, over the source view — `j`/`k` scroll, `z`/`Esc`/`q` close |
| `Enter` (also `c`) | comment on the selection |
| `C` | general comment — on the whole document, quoting nothing |
| `y` / `n` | annotate the selection `yes` / `no` without opening the editor — on a span that already carries the other answer, **replaces** it |
| `.` | the last comment you committed — typed, answered or edited — again, on the selection, without the editor; `j.j.j.` marks a run of lines. Does nothing on a span that already says it |
| `x` | remove an annotation on the cursor's **line** — the most recent one, if several overlap |
| `e` | edit that same annotation: its text reopens in the comment editor; `Enter` keeps its id and span, `Esc` leaves it as it was, and saving it **empty removes it** |
| `E` | edit the most recent **general** comment, by the same rules — emptying it is how a general comment is removed, since it sits on no line for `x` to find |
| `]` / `[` | next / previous **annotation** or open **question**, in document order, wrapping at both ends |
| `$` / `#` | next / previous uncommented **step** of a numbered list, by the same rules |
| `Esc` | drop the selection |
| `?` | every key on this list, grouped, over the source view — `j`/`k` scroll, `?`/`Esc`/`q` close |
| `q`, `C-c` / `Q` | quit / abort: quit and send nothing — no result file, no feedback, exit `2`. With annotations the first `Q` only asks; a second one straight after discards them |

The `?` overlay is drawn from a table in `src/help.rs`, and a test reads this
table and fails when the two list different keys — add a binding to one and
not the other and `cargo test` says so.

A **mark** is an annotation you have written, a question the document asks that
you have not answered yet, or a step of a numbered list you have not commented
on. The gutter cell between the line number and the selection bar shows which:

| cell | meaning |
|---|---|
| `?` cyan | an unanswered question |
| `▸` green | a step of a numbered list, not yet commented on |
| `●` magenta | an annotation — including one you just wrote on a question or a step |

Commenting turns a `?` or a `▸` into `●`, so the
fringe is a worklist that drains as you work down the message. The status field
reports where you are in the ring — `question 2/5`, `step 4/7` — which is also
how you notice a detector has found more than you expected. The three states are
exclusive, so one cell is enough: a line that carries an annotation has no open
question and no open step left on it, and a step that asks something shows as
the question — though `$` still stops on it, and so does `]`.

The **right border of the source pane carries the same three glyphs for the whole
file**, so a mark four hundred lines down is visible without pressing `]` to
find it. See below.

A question is a `?` followed by whitespace or end-of-line, optionally through a
run of closing punctuation, and not inside a code block, code span or raw HTML.
So `Is it (really?) so?` is two, and `docs.rs/?q=1`, `ls *.rs?` and a `?:` in a
fenced block are none. Note that this is the inverse of `?\b`, which matches a
`?` followed by a word character — precisely the cases worth excluding.

A **step** is an item of an ordered list — `1.` or `1)` — where the list is not
nested inside another list and has at least two items. That is the shape of an
agent's reply that offers you seven things to do, and walking those seven is what
`]` is for; `J`/`K` reaches them too, but reaches every paragraph and heading on
the way. Bullets are not steps, the sub-steps of step 3 are not steps, and a lone
`1.` is a sentence that starts with a digit far more often than it is an
enumeration.

Steps come from the parse tree, never from a line scan, which is what keeps the
false ones out: `Released in` / `2019. It was a year.` is one paragraph, because
a list may only interrupt a paragraph when it starts at 1, and a fenced block
full of `1.` lines is a code block. Prose that merely mentions an ordinal
mid-line is never a step either.

Steps have their own keys, `$` and `#`, so a document that *is* one long
numbered list cannot bury its questions: of the 3,501 markdown files this was
measured against, 675 hold an ordinal-marker line, median 5 and p90 15 — but the
worst holds 210.

Questions and steps are derived from the source, not authored by you: they never
appear in `--result` JSON, and a document full of them with no comments is still
an `approved` decision.

Raw mode delivers `C-c` as a keystroke and no `SIGINT` is ever raised, so it is
bound explicitly. Without that binding there is no way out but `q`.

### Where you are in a large file

Three readouts, and they all count the same thing.

The **right border of the source pane is a scrollbar**. A dark thumb marks the
rows on screen; the rest of the track is the rest of the document. It is drawn
only when there is something to scroll.

The track is also a **map of the fringe**: a magenta `●` where you have
annotated, a cyan `?` where the document asks something you have not, a green `▸`
at a step you have not commented on, at the cell that part of the file falls in —
the same glyphs as the gutter; `]`/`[` walk its `●`s and `?`s, `$`/`#` its `▸`s. A cell is
many rows on a large file, so marks collide, and outstanding work wins: question
over step over dot, because the dot is work finished. Note that this ranking is
the reverse of the gutter's, which is not a disagreement — the gutter decodes one
line's single state, the track picks between several lines' marks that landed in
one cell. Where a mark is on screen it keeps its glyph and takes the thumb's grey
background, so the cell says both things at once.

The **bottom border** says exactly: `rows 3289-3309/8847`. Rows and not lines,
because with pretty mode on they are different numbers — the top border's `5959
lines` is the same document as the bottom border's 8,847 rows. Rows are what the
bar is drawn from, and what a screenful is measured in.

The scrollbar therefore moves while you scroll through a single line that wraps
to thousands of rows, which a line-measured one would not.

### Lines wider than the pane

The view soft-wraps: a line longer than the pane continues on the rows below it.
The view still does not scroll sideways, and never will — every implementation
surveyed makes the two mutually exclusive.

- **One line, one number.** The line number and the mark glyph sit on a
  line's first row only; a repeated number would read as a repeated line. The
  selection bar marks every row, because the line is still selected halfway
  down it.
- **Continuation rows line up under the text.** A wrapped list item continues
  under its own text rather than under the bullet, and a blockquote keeps its
  indent — otherwise the rest of an item reads as a new top-level one. The
  padding is display only: the byte columns in the JSON never see it.
- **An over-wide word breaks at its own separators.** A URL breaks after a `/`,
  not mid-token. CJK, which has no spaces at all, breaks between characters.
- **`j`/`k` move a source line, `C-n`/`C-p` a screen row.** One `j` clears a
  line however tall it wraps; `C-n` reaches the middle of one. `V` keeps
  extending by line either way.

### Tables

Markdown table source is not column-aligned, and reading a review diff of one
that is not is miserable. Pretty mode aligns it on screen by **inserting
padding** — spaces inside a cell, and dashes in the delimiter row so the rule
stays a rule. Nothing is moved, hidden or rewritten:

```
| id | description | ok |            | id |        description        | ok |
|---|:---:|---|                      |----|:-------------------------:|----|
| 1 | short | y |            ───►    | 1  |           short           | y  |
| 22 | a much longer… | n |          | 22 | a much longer…            | n  |
```

- **The columns are still bytes of the file.** Padding is inserted between
  bytes rather than over them, so a selection is addressed exactly as before
  and the JSON cannot tell the difference. `short` above is `L3:7-11` whether
  it is drawn at column 7 or column 19.
- **A table that does not fit is left ragged.** Aligning widens a table, and a
  grid cut in half by a wrap is worse to read than a ragged one — so below the
  width it needs, a table is left alone and soft-wraps like anything else. An
  aligned row therefore never wraps.
- **Rows may disagree about spacing.** `|a|` and `| bb |` in the same table
  still line up: each of a cell's two gaps grows to what its column needs.
- **`:---:` is obeyed**, and a column is padded left, right or centred to match.
- **The padding belongs to the cell.** Select a cell and the whole padded width
  highlights; select a word inside it and only the word does.

Every other tool that aligns markdown tables — prettier, mdformat,
vim-table-mode — does it by editing the file. marginal cannot: the file is the
thing under review.

### Turning it off

`P` turns pretty off, and `--raw` starts that way. Off, every cell on screen is
a byte of the file — which is the mode to reach for when a column looks wrong.
A long line is cut at the right edge with a dim `›` in the last column, and
three things make that survivable rather than a trap:

- **`w`/`b` reach what you cannot see.** The interesting columns on a long line
  are its inline node starts, and there are a handful of them, not two hundred.
  `w` lands *inside* the code span at column 176 so `-` can narrow onto it; the
  status line and the title both report where the cursor went.
- **The cursor is never silently gone.** When it sits past the right edge the
  `›` on that row takes the cursor's own colour, and the title carries
  `L{line}:{col}` regardless.
- **`z` shows the whole thing.** The peek overlay wraps the current selection,
  read-only, whichever mode the source view is in.

Wrapping is a rendering decision and reaches nothing else: `(line, col)` in the
JSON and the feedback markdown are computed from the source, and a test asserts
the output is byte-identical with wrapping on and off.

The gutter is a separate column, so the line number, the annotation dot and the
selection bar cannot be pushed off screen by anything the body does.

### Writing a comment

Readline bindings, because that is what fingers expect. `Enter` saves, `Esc` or
`C-c` cancels, and **`C-j` inserts a newline** — comments can be several lines.
A cancelled comment is not thrown away: it becomes the newest history entry, so
the next comment's `C-p` brings it back.

| Key | Action |
|---|---|
| `C-a` / `C-e` | start / end of line (line-local in a multi-line comment) |
| `C-b` / `C-f`, arrows | back / forward one character |
| `M-b` / `M-f` | back / forward one word |
| `C-d`, Delete | delete character forward |
| `C-h`, Backspace | delete character back |
| `C-w` | delete word back, whitespace-delimited — takes punctuation with it |
| `M-DEL` | delete word back, stopping at punctuation |
| `M-d` | delete word forward |
| `C-k` | kill to end of line; at the end, joins the next line |
| `C-u` | kill to start of line, keeping anything after the cursor |
| `C-p` / `C-n` | recall earlier comments from this session |
| Up / Down | row above / below in a multi-line comment; from the first / last row, the same recall as `C-p` / `C-n` |

There is no kill ring: killed text is gone.

## Selection

Three mechanisms, all resolving to one `(line, column)` span — and the screen
shows **raw source lines**, so there is no rendered→source mapping layer to get
wrong. Every node already *is* a span.

**`v` — units.** `J`/`K` steps through *navigation units*: headings,
paragraphs, list items, code blocks, **table rows**, and the inner blocks of a
blockquote. The unit list is flat and ordered, and on ordinary prose it is also
gapless and non-overlapping, which is what makes stepping through it
predictable. There are shapes where it is not — a link reference definition, an
unreferenced footnote definition, `- - a` — and the `blocks.rs` module doc names
them; the cursor resolves to the nearest unit above rather than falling out of
the list.

**`V` — lines.** Ignores structure entirely. This is what you want for four
lines in the middle of a forty-line fence.

**`+` / `-` — the hierarchy.** Put the cursor anywhere and press `-` to narrow
onto the innermost thing under it, or `+` to widen:

```
text run  →  link  →  paragraph  →  list item  →  list  →  section  →  document
```

You never have to point precisely — land near the thing and adjust. `-` from a
paragraph gets you the code span inside it; `+` from a table row gets you the
whole table. Runs of nodes with identical spans collapse, so every press
visibly moves.

A **section** is a heading and everything after it up to the next heading of
the same level or shallower, so `+` keeps widening from a `###` section to the
`##` around it and then the `#`. Only headings at the top level of the
document open one — a heading inside a blockquote or list item belongs to that
container.

Note that the cursor must actually sit *inside* a node to reach it: with the
cursor on the `#` of a heading, `-` has nothing to narrow to, because the text
run starts two columns later.

Positions come from [comrak](https://github.com/kivikakk/comrak)'s `sourcepos`.
Container nodes carry real ranges, markers and fences sit *inside* the range,
ranges are contiguous, and it reaches all the way down to inline nodes:

```
Paragraph   L1:1  - L2:37
  Code      L1:5  - L1:20     ← includes the backticks
  Link      L1:30 - L1:66     ← includes [label](url)
    Text    L1:31 - L1:41     ← just the label
TableRow    L4:1  - L4:9
  TableCell L4:2  - L4:4
```

**Columns are 1-based *byte* offsets, not characters.** In ``Prüfen `köde` ``
the backtick is character 8 and comrak calls it column 9. Every slice and every
render cut is forced onto a character boundary. The four normalisations layered
on top of `sourcepos`, each pinned by a test, are documented in `STATUS.md`.

## Syntax highlighting

Headings, fences, inline code, links, emphasis, blockquotes, table pipes and
list markers are coloured from **the AST that already exists** — no second
parser, no regexes, no extra dependency. `blocks::parse_tree` knows where every
node is to the byte, `highlight` turns that into per-line tagged ranges, and
`ui` maps tags to colours.

The renderer composites overlapping ranges with later marks winning, so the
layering is: syntax, then selection, then cursor. Highlighting can never hide
where you are or what you have chosen, and `**bold**` inside a blockquote wins
over the quote's own styling.

Code *inside* a fence is not highlighted by language. Deliberately out of
scope — see `STATUS.md` for the options if it ever matters. The one exception
is a ```` ```diff ```` or ```` ```patch ```` fence, which is what `/marginal-diff`
renders every hunk into: added lines are green, removed lines red, `@@` hunk
headers dim cyan, and a `---`/`+++` file header pair bold. That needs no
grammar, only the first byte of each line — and a removed line that itself
starts with `--` stays a removed line, because inside a hunk the `@@` counts
decide and outside one `---` is a header only with a `+++` under it.

## Tests and checks

```sh
cargo test
./check                          # everything CI runs; no dev shell needed
```

The suite is the `checks` output of `flake.nix`, so `nix flake check` is the
whole thing and CI is one line. Each check is its own derivation over the
smallest set of files that can affect it — nix caches and parallelises them, so
a docs-only edit re-runs `typos` and nothing else.

It covers: `cargo fmt --check`, `taplo` on the TOML, `cargo clippy -D
warnings`, the test suite (via the package's check phase), `typos`, `cargo
machete` (unused deps), `cargo deny check` for licenses/bans/provenance, the
`.pi` extension's node tests, the Claude Code mod's own tests,
`shellcheck` over `./check` and the launchers, and a `marginal-diff` regression
check. That last one builds a fixture git
repository in the sandbox (spaced, quoted and tabbed paths, binary, mode-only,
empty, deleted, renamed, a submodule, a markdown fence, no newline at EOF) and
compares `--dump`, `--dump-map` and a full review round trip with golden files
in `launchers/test/golden/`. `launchers/test/run-regression` runs it outside
nix, and `--update` rewrites the goldens.

`./check` wraps that with cheapest-first ✓/✗ output and adds the one check that
cannot run in a build sandbox: `cargo deny check advisories`, which fetches the
RustSec database over the network. CI runs it as a separate scheduled job.

Clippy runs with `pedantic` and `nursery` enabled. The exceptions live in
`[lints.clippy]` in `Cargo.toml`, each with a comment saying why — that list is
meant to be argued with, not grown silently.

Two tools are in the dev shell but deliberately out of `./check`, being far too
slow for a pre-commit loop:

```sh
cargo mutants     # do the tests actually catch anything?
bacon             # watch loop
```

**No test requires a terminal.** The UI is covered through ratatui's
`TestBackend`, which renders into an in-memory buffer, so the gutter, partial
line highlighting, multibyte segmentation, narrow-pane layout and scrolling are
asserted on rather than assumed.

What that leaves uncovered is `main.rs::handle_key` — crossterm's key decoding
and the mode dispatch. Driving the real binary in a tmux pane is the way to
exercise it; `AGENTS.md` has the recipe.
