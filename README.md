# seance

One picker for the sessions every coding agent leaves behind. Browse them all in one
list, preview the conversation, press Enter to pick up where you left off, or start a
new session with any agent, here or in a folder you browse to.

```
 seance   142 sessions                                                          ~/src/app
  all 142   claude 51   codex 18   agy 12   omp 9   pi 22   hermes 4   fx 7   goose 3 …
╭──────────────────────────────────────────╮╭────────────────────────────────────────────╮
│ ⌕ flaky▏  2 matches                      ││ Fix flaky login test                       │
│                                          ││ ● codex  ·  2d ago  ·  ~/src/app  ·  gpt-5 │
│ ＋ New session                           ││ ↵ codex resume 019a3c1e-…  in ~/src/app    │
│    any agent, here or in a folder you pi ││ ────────────────────────────────────────── │
│▌● Fix flaky login test               2d  ││ › you                                      │
│▌   codex  ~/src/app · 14 msg · gpt-5     ││ │ the login e2e test fails one run in five │
╰──────────────────────────────────────────╯╰────────────────────────────────────────────╯
 ↵ resume   ^N new   ^F new in folder   ⇥ agent   ^O here only   PgUp/Dn scroll   ? help
```

## Agents

| agent      | sessions read from                                   | resumed with                              |
|------------|------------------------------------------------------|-------------------------------------------|
| `claude`   | `~/.claude/projects/*/<id>.jsonl`                    | `claude --resume <id>` (in its folder)    |
| `claurst`  | `~/.claurst/sessions/<id>.json` + `.jsonl` journal   | `claurst --resume <id>` (in its folder)   |
| `codex`    | `~/.codex/sessions/**/rollout-*.jsonl`               | `codex resume <id>`                       |
| `agy`      | `~/.gemini/antigravity-cli/` (metadata, history, db) | `agy --conversation <id>`                 |
| `omp`      | `~/.omp/agent/sessions/*/*.jsonl`                    | `omp --resume <file>`                     |
| `pi`       | `~/.pi/agent/sessions/*/*.jsonl`                     | `pi --session <file>`                     |
| `hermes`   | `~/.hermes/state.db`                                 | `hermes --resume <id>`                    |
| `fx`       | `~/.fx/sessions/v2/`                                 | `fx session resume <id>`                  |
| `goose`    | `~/.local/share/goose/sessions/sessions.db`          | `goose session --resume --session-id <id>`|
| `opencode` | `~/.local/share/opencode/opencode.db`                | `opencode --session <id>`                 |
| `sparkle`  | `~/.local/share/sparkle/sparkle.db`                  | `sparkle chat --cid <id>`                 |
| `sd`       | `~/.local/share/sd-tui/sessions/<id>.jsonl`          | `sd --resume <id>`                        |

### Search

The filter searches titles, first prompts, folders, models and ids, **and what was said**:
every word must appear somewhere in the session's details or its conversation. A session
that matched only in its conversation shows the matching words on its second line
(`⌕ …snippet…`), and the preview highlights every match and opens at the latest one. Only
your messages, the agent's replies and compaction summaries are indexed, not tool output or
system prompts. The
text index lives in `~/.cache/seance/text-index.json` and is kept current in the background
(`⌕ indexing N` in the header); only sessions that changed are read again.

### Live

The list and the open preview update live: seance asks the kernel (inotify) to tell it when
a file in one of the agents' session folders is written, so it never polls. A new session
shows up within a second of its agent writing it; the session you are previewing streams in
as the agent replies (it follows the bottom, or stays put if you scrolled up). Each burst of
writes is debounced and only the agent that changed is rescanned, re-reading only the files
whose size or time changed. Seance's own reads never wake it (SQLite `-shm` files and
open/close events are ignored); idle, it uses no measurable CPU. `● live` in the header
shows the watches are on; ^R still rescans everything.

`CLAUDE_CONFIG_DIR`, `CLAURST_HOME`, `CODEX_HOME`, `HERMES_HOME`, `PI_CODING_AGENT_SESSION_DIR`,
`SPARKLE_HOME`, `LLM_USER_PATH` and `XDG_DATA_HOME` are honoured. seance only reads these files
and databases (SQLite is opened read-only); it never changes one, and only adds new session
files — or, for sparkle, a new conversation in its database — when you move a session to
another agent (see [Archive](#archive)). Parsed file sessions are cached in
`~/.cache/seance/index.json` by size and modification time, so a rescan only reads what
changed. Sparkle previews follow the active branch and show compaction entries as summaries.

Antigravity keeps its steps as protobuf without a published schema; its preview shows the
prompts, the assistant's prose and the tool calls it can read from them.

### Archive

seance keeps its own copy of every session it sees, so a conversation outlives the agent's
logs: `~/.local/share/seance/archive.db`, an SQLite file readable only by you. Per session it
holds the details, the conversation in seance's portable form (what `seance show` prints), and,
for agents that keep a file per session (Claude Code, Codex, pi, omp, tengu, sd), that file
byte for byte. Everything is zstd-compressed, and a session is archived again only when it
changes. The picker archives as it scans and as sessions change live, and every CLI command
brings the archive up to date before it answers (after the first run this costs a few
milliseconds). Session files full of pasted images barely compress, since images already
are compressed; the conversations themselves take very little space.

When an agent deletes a session (or its logs), seance keeps listing it, marked `◌` and
`archived` (`"ghost": true` in JSON). It previews, searches and copies like any other.
Enter restores it: the archived file goes back where it was, and the agent resumes it as
usual. A sparkle conversation is written back as a new conversation in sparkle's database.
An agent whose sessions live in a database it owns can't be handed the session back
that way, so seance asks which agent should take it.

**Any session can move to another agent** (^T in the picker, or `seance open ID --with AGENT`):

| to                     | how                                                                 |
|------------------------|---------------------------------------------------------------------|
| claude, pi, omp, sparkle | **full history**: written as a new session in that agent's own format and resumed, the whole conversation in context. Sparkle sessions are inserted into its database; if it is missing or too old, seance attaches the transcript to sparkle's first message with `-f` instead |
| codex, opencode, fx, agy, hermes | **handoff**: the conversation goes to `~/.local/share/seance/handoff/AGENT-ID.md`, and the agent starts a new session asked to read it |
| its own agent          | resume, or restore if the agent deleted it                          |

Tool calls travel as one-line notes (`[tool: bash  ls]`); their output is not carried over.
A moved session opens with a short note saying where it came from. pi and omp sessions get
the model those agents are set to start with.

Add `--compact` to open a smaller conversation (`Tab` cycles the mode in the picker's
open-with menu): `--compact` or `--compact auto` reuses a sparkle compaction summary when
there is one and otherwise applies `shake`; `shake[:N]` elides large code blocks and long
older messages while keeping the last N intact; `trim[:N]` keeps only the last N messages.
Compaction is local (no model call) and applies to full-history and handoff opens.
`archive = false` in the config turns all of this off.

To bring in sessions from another machine or a backup, point `seance import` at a copied
home directory (or an agent config directory):

```sh
seance import /path/to/old-home
```

It reads Claude's `.claude/projects` and `.claude-*/projects`, Codex's `.codex/sessions`
(plus `session_index.jsonl`), `.pi/agent/sessions`, and `.omp/agent/sessions`. Imported
sessions go straight into seance's archive as ghosts, so they show up in the picker,
`seance search`, and `seance show` without copying anything into the local agents'
directories. Run `seance open ID --with AGENT` to carry one into a new local session.

## Keys

| key            | does                                                           |
|----------------|----------------------------------------------------------------|
| type           | filter (every word must match title, prompt, folder, model or id) |
| ↑ ↓, ^K ^J     | move                                                           |
| Enter          | resume the highlighted session; on **＋ New session**, start one |
| Tab, ← →       | switch agent tab                                               |
| ^N             | new session: pick an agent; Enter starts it in the current folder, Tab opens the folder browser |
| ^F             | new session with the highlighted session's agent, browsing from its folder |
| ^O             | only sessions under the current folder                         |
| PgUp PgDn, Shift+↑↓ | scroll the preview                                        |
| ^V             | show or hide the preview                                       |
| ^Y             | copy the conversation to the clipboard (`wl-copy` on Wayland, `xclip`/`xsel` on X11, else OSC 52) |
| ^E             | copy the resume command (or click the `↵ …` line above the preview) |
| ^T             | open the session with another agent; Tab in that menu cycles full ↔ compacted (see [Archive](#archive)) |
| ^R             | rescan                                                         |
| Esc            | clear the filter, then quit                                    |
| ^C ^C, ^D ^D   | quit (press twice quickly; the first ^C also clears the filter) |

### Mouse

The mouse is captured by default, so it works like the keyboard: click a tab or a session
to select it, double-click to resume (or to open / choose in the menus), and scroll the list,
the preview or a menu with the wheel. **Dragging in the preview selects text and copies it on
release** — only the conversation, not the borders, gutters or the session list next to it,
with wrapped lines joined back together. Double-click a message to copy all of it. Copies go
through `wl-copy` (or `xclip`/`xsel`, or OSC 52). `mouse = false` in the config or
`--no-mouse` gives the mouse back to the terminal; most terminals also bypass the capture
while Shift is held.

In the folder browser: Enter opens a folder (or chooses **✓ start here**), → / ← go in and
up, Backspace on an empty filter goes up, Tab switches to the folders recent sessions ran
in, ^T shows hidden folders, ^S starts in the highlighted folder, and typing a path such
as `~/src/x` then Enter jumps there.

## Command line

```
seance [FILTER…]          open the picker (-a AGENT one tab, -H only this folder, -n new-session menu, --no-mouse, --once)
seance list [-a AGENT] [-H] [-n N] [--json]
seance search QUERY…      search titles and conversations (--json, -a, -H, -n)
seance show ID [--copy]   print a session's whole conversation, or copy it (--json, --last N)
seance resume ID          resume by id (a unique prefix is enough); restores an archived one first
seance open ID --with AGENT [--compact [METHOD]]   move a session to another agent and open it there
seance archive            bring the archive up to date and show what it holds
seance import DIR         import sessions from another machine's agent logs into the archive
seance new AGENT [DIR]    start a new session
seance agents             which agents are installed, with session counts
```

`--print` prints `cd DIR && COMMAND` instead of running it. The picker draws on stderr, so
this shell function resumes a session and leaves your shell in its folder:

```sh
sea() { local c; c=$(seance --print "$@") && eval "$c"; }
```

Without `--print`, seance runs the agent in the session's folder and **comes back to the
picker when it exits**, with the session you just used on top (a failed exit is shown in the
footer). While the agent runs, Ctrl+C goes to the agent only; Ctrl+Z suspends both and your
shell's `fg` resumes them. `--once` (or `return = false` in the config) hands the terminal
over for good instead (`exec`).

## For scripts and agents

Everything the picker shows is available without a terminal, and the CLI is safe to run
while the TUI is open (both only read the agents' stores; their caches are written
atomically per process):

```
seance search QUERY… [-a AGENT] [-H] [-n N] [--json]   sessions whose details or conversation match
seance show ID [--json] [--last N]                      a whole conversation (untrimmed)
seance list [-a AGENT] [-H] [-n N] [--json]             newest first
seance agents                                           installed agents and session counts
```

`--json` prints one object per session (`agent`, `id`, `title`, `prompt`, `cwd`, `updated` as
Unix seconds, `messages`, `model`, `path`, and `ghost` when only seance's archive still has
it) plus `resume`, the shell command that reopens it (`seance resume ID` for a ghost);
`search` adds `matched` (`details` or `text`) and `snippet`, and `show --json` adds `turns`
(`role`: user / assistant / tool / info / compaction, `text`). Ids can be shortened to any unique prefix.
`search` exits 1 when nothing matches. Run without a terminal, bare `seance` says how to
use these instead of trying to draw the picker.

## Config

`~/.config/seance/config.toml`, all optional:

```toml
hide = ["sd"]                 # agents left out of the list and the new-session menu
preview = true                # show the preview pane on start
mouse = true                  # clicks, wheel and drag-to-copy; false leaves the mouse to the terminal
return = true                 # back to seance when the agent exits; false hands over for good (--once)
archive = true                # keep a compressed copy of every session; false: no archive, no ghosts

[agents.claude]
command = "claude"            # program to run
args = ["--model", "opus"]    # added to every launch, new or resumed
```

Warnings (an unreadable store, a failed launch) go to the system log: `journalctl -t seance`.

## Building

```
cargo install --path .        # ~/.cargo/bin/seance
packaging/rpm.sh [--install]  # RPM in target/rpmbuild/RPMS/
packaging/deb.sh              # .deb in target/deb/ (no dpkg needed to build it)
```

Licensed under the Apache License 2.0.
