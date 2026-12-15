# Scope: Pie Crust — a Rust + GPUI client for pi and Command Code

**Date:** 2026-11-28 — revision 2, reflecting the shipped state.
**Original:** 2026-11-27, the M0–M3 plan for a pi-only MVP.
**Reference:** [PiCode](https://github.com/hieunc229/PiCode) — a native macOS
GUI for the Pi coding agent, the design this app follows.
**Harness:** `pi --mode rpc` (pi 1.6.1 targeted) and `cmd -p` (Command Code).
**Environment (verified):** macOS, Rust 2024, GPUI `=0.2.2` with `runtime_shaders`.
**Size:** ~15k lines of Rust — ~9.8k in the app, ~5.2k in `crates/gpui-kit`.

Revision 2 keeps the shape of revision 1 but updates every section to what the
code does today. The MVP it planned is complete and has grown a second agent
runtime, a reusable UI crate, a command palette, and the interaction features
that revision 1 listed as cuts. §4 now lists only what is still absent.

---

## 1. The point

Open a project, talk to an agent, watch it work, close the app, come back.

This is a client, not a replacement and not a port. It launches an installed
agent runtime as a child process, speaks its JSONL stream, and draws the
conversation. The agent keeps owning messages, models, queues, compaction,
retries, sessions, extensions and auth.

Two runtimes are supported behind one transcript:

- **pi** — a long-lived `pi --mode rpc` child, JSONL RPC over stdin/stdout.
- **Command Code** — a separate runtime (`cmd`), one headless process per turn,
  whose output is translated into pi-shaped records before it reaches the UI.

The second runtime exists so a model served by Command Code looks and behaves
like a pi model in the transcript: same records, same tool rows, same usage
fields, same end-of-turn signal. A chat is served by one runtime at a time; a
model switch that crosses runtimes is confirmed first because it starts a new
chat.

## 2. The acceptance journey

This is the product. If any step fails, the app is not done. Everything in §3
exists to make these steps work.

1. `cargo run` opens one light window: icon rail, sidebar, transcript,
   composer, inside a rounded card under a transparent titlebar.
2. `⌘O` picks a folder. The sidebar shows it among the projects both runtimes
   know about, with sessions read from pi's session directory and, when the
   adapter is on, `~/.commandcode/projects`.
3. **New chat** focuses the composer.
4. A prompt on `Return` starts a turn; assistant text streams in place, and
   reasoning streams above it.
5. Tool activity appears as compact rows folded into the turn's activity card
   (running spinner → done / failed). Completed assistant text renders as
   Markdown, including tables, with a per-reply copy button and drag selection.
6. `⌘.` stops a running turn; the row shows it was cancelled.
7. While a turn runs, `Return` queues a follow-up and `⌘Return` steers; the
   queued texts show above the composer with a **Clear queue** control.
8. `⇧⌘P` opens the command palette to run an action or jump to a session or
   project.
9. `⌘Q`, then relaunch: the project and session are still listed, opening the
   session restores the conversation, and a follow-up continues the same
   session. No `pi` process survives the quit.

## 3. In scope

### 3.1 Window

- One window, light only, following PiCode's light palette: a chrome band and
  icon rail around one rounded content card holding sidebar · transcript ·
  composer. No inspector column.
- Custom transparent titlebar with the macOS traffic lights positioned into the
  chrome band; a titlebar menu button.
- Remembers window frame and sidebar width; the sidebar width is drag-resizable
  between 220 and 380 points.
- Minimum size 900×600.
- Shortcuts: `⌘Q` quit, `⌘O` open folder, `⌘N`/`⌘T` new chat (a new tab),
  `⌘W` close the current tab, `⌘L` focus composer,
  `⌘.` stop, `⇧⌘P` command palette, `⇧⌘M` model picker, `⌘C` copy selection,
  `Return` send (or queue while busy), `⌘Return` steer, `⌥⌘Enter` steer's
  alias — the only steer chord when the Send key is `⌘Return` — `Esc` close
  the open overlay.
- Completion signals: a red dot on the titlebar notification icon while the
  newest finished reply is out of view, and a dock badge counting turns that
  finished while the app was not frontmost. Both clear when the app is front
  again and the reply is in view; clicking the icon jumps to that reply. A
  cancelled turn raises neither.
- Appearance: **Light**, **Dark**, or **System** (the default). System
  follows macOS appearance changes live, without a relaunch; the choice is
  persisted in `settings.json` and restored on launch.
- Reduce motion: a settings toggle whose unset state follows macOS's own
  Reduce Motion (read once at startup). While reduced, animations the kit
  draws — the spinner's frame cycle — hold still; the indicator stays.
  One gate, `gpui_kit::motion::allowed()`, consulted by every animation.
- The sidebar can be hidden and shown from the palette or the menu.
- The titlebar carries the **session tabs** and nothing else on that
  line — no project title (the switcher anchors the project; the tab
  titles anchor the sessions). Every chat opened this run is a tab
  (sidebar, palette, `⌘N`/`⌘T` and the strip's `+` open or reactivate one);
  clicking switches through the suspend/resume path, `×`/`⌘W` closes only the
  tab (the neighbour takes over when it was the visible chat; the last
  tab closes with the chat kept alive), and a turn that runs — visible or
  hidden — spins on its tab. The slot stays flexible and the `+` is
  always visible — with no tabs yet it is another way to start a chat;
  tabs do not survive a relaunch.

### 3.2 Sidebar

- Scans pi's session directory (`PI_CODING_AGENT_SESSION_DIR`, else
  `PI_CODING_AGENT_DIR`, else `~/.pi/agent/sessions`) and, when the Command
  Code adapter is enabled, `~/.commandcode/projects`, read-only.
- Session metadata comes from a bounded head/tail read, cached by modification
  time and size. pi: header line → cwd/id/timestamp, newest `session_info` →
  name, first user message → fallback title. Command Code: its `.meta.json`
  title and transcript.
- Groups by canonical working directory, folder name as the group title,
  most-recent-activity first. Projects are collapsed until clicked, and
  nothing else opens them: selecting a session — row, palette jump, tab —
  or starting a new chat leaves the folder as it stands (the row
  highlights only if it is already open); only the folder's own row
  toggles it.
- Pinned sessions sort first inside their project. Project rows show a session
  count when collapsed.
- The header's customize button (**Grouping ›**) switches the list between
  **Workspace** (the folder blocks above) and **Time** (pi-gui's mirror:
  a Pinned section, then Today / Last 7 Days / Last 30 Days / Older by
  local-midnight buckets, two-line rows with the folder name as the
  subtitle). The choice persists; Workspace is the default. Time mode
  has no folder rows, so folder menus and the two-day filter are
  Workspace-only; hidden projects never appear in either.
- A project can be hidden from the sidebar: right-click the folder's row →
  **Hide project** (the menu also offers New chat here, Refresh and Reveal
  in Finder). **Show project** stays in the palette — a hidden row cannot be
  right-clicked — and the settings screen lists what is hidden. Hiding is a
  property of the folder path: the group is not built until unhidden,
  whatever sessions the folder gains meanwhile, and no file is touched.
- At most 5 sessions per section (project or recency bucket), then
  **Show more**. Inactive projects (nothing in the last two days) are hidden
  unless pinned or current, with one **Show more…** to reveal them
  (Workspace only).
- Row: title, relative time, a spinner when that session is the live one and
  working, a terminal glyph for a Command Code chat, a bookmark glyph when
  pinned. Selected row is highlighted. One leading status slot carries,
  in precedence: the working spinner, a red dot when the session's last
  turn errored, an accent dot when a turn finished unseen (activity
  newer than the session's persisted read watermark).
- Opening a session (row, palette or tab) clears both dots and raises
  its read watermark; a completion while the chat is open but the
  window unfocused still dots. Failed marks and watermarks persist in
  `settings.json`, bounded.
- Right-click a session row — or its hover `⋯`, which both row kinds carry —
  for its menu: **Keep Working** on the open chat (every other row: **Open**),
  **Rename…** (pi renames the chat its child has bound: another row opens
  first and then asks; disabled mid-turn and on Command Code files, whose
  title lives in `.meta.json`), **Pin/Unpin**, then behind one rule **Copy
  Session Path**, **Reveal Session File**, **Hide from Sidebar**. Disabled
  entries carry their reason as the hint and never run.
- A hidden session's row is dropped from its group — the folder stays — and
  returns only in bulk: the settings **Sessions** page counts them behind
  **Forget Hidden Sessions** (the reference's path; no per-session unhide).
  Hiding the open chat hands over to the nearest visible session above it,
  else the next one below (hidden rows skipped), else a fresh chat in its
  project; a hidden session's tab closes with its row, and a hidden live
  file never arms the row scan.
- Header has the **Pi** title, a search button that opens the command palette,
  **New chat**, and a **Threads** header with the Grouping customize button
  and an open-folder button. Refresh lives in each folder's menu.
- No text search, context menus, delete, or export. Rename and pin live in the
  palette and the titlebar menu.

### 3.3 Transcript

- Rows hydrate two ways: a direct read of the newest 250 messages from the
  session file so a resumed chat paints immediately, then the authoritative
  `get_messages` response, then live events.
- Rows are grouped into turns. Reasoning and tool work fold into one activity
  card (five newest steps while live, `+N more` once finished); the final
  answer is lifted out and carries the turn's stats (tokens, duration).
- User prompts: tinted bubble on the trailing edge. A stored prompt in a pi
  chat carries a hover pencil and a right-click **Edit prompt**: it rewinds
  the chat to just before that prompt through pi's `fork` and puts the
  prompt's text into the composer as the new session's draft (unsent). The
  original session stays listed, untouched; Command Code chats and busy or
  compacting turns show the action disabled with its reason.
- Assistant: Markdown subset — paragraphs, headings, bold, italic, inline code,
  fenced code (Menlo, no highlighting), nested ordered/unordered lists,
  blockquotes, horizontal rules, and tables. Links lose their destination;
  images render as `[image]`.
- Tool rows: one line each with a human label (`Run command`, `Read file`,
  `Edited file`) and a short target. Running keeps a spinner; failure keeps a
  `Failed` pill; completion is quiet. Bash output is monospace, ANSI-stripped,
  capped at 20 lines with an ellipsis.
- Thinking rows render above the answer.
- System notices, one quiet line each: auto-retry, compaction, error,
  cancelled, and an unexpected child exit.
- Streaming appends to the last assistant row, flushed in word-sized batches
  (~45 ms cadence). Auto-scroll only while the view is at the bottom; otherwise
  a **Jump to latest** pill.
- While scrolled up, a height change above the viewport — a window-resize
  rewrap, an Activity card expanding above, history arriving above —
  compensates the scroll offset by the measured delta (per unit, and inside
  the anchor turn per child and block), so the text at the top of the
  viewport stays put. While following, pinning to the bottom stands instead.
- Prose and code are drag-selectable; `⌘C` copies the selection. Each completed
  reply has a copy button that copies the selection when it lives in that reply,
  otherwise the whole reply, and shows a check for 1.5 s.
- History opens on the newest 250 messages; when more exist, a
  **Load older history** gate at the top reveals them in batches from
  the session file (or all at once), with the scroll anchor holding
  the reader's place. Hydrated replies parse their Markdown lazily
  on first render. No virtualization.

### 3.4 Composer

- Multiline field from 2 lines growing to 6, then scroll. Full IME, selection,
  clipboard, undo and macOS keys from the shared text field.
- `Return` sends when idle; while a turn runs, `Return` queues a follow-up and
  `⌘Return` steers. The input is never blocked; the queued texts appear in a
  strip above the card with **Clear queue**.
- The **Send key** setting (Composer page) swaps the chords: with `⌘Return`
  chosen, `Return` adds a line, `⌘Return` sends — queueing while busy, as
  `Return` does in the other mode — and `⌥⌘Enter` keeps the steer, since
  `⌘Return` is taken. Shift-Return adds a line in both modes, and overlays
  above the composer (palette, dialogs, menus, pickers) keep committing on
  `Return` either way.
- `/` at the start of the field opens the **command menu**: pi's own
  `get_commands` list — extension commands, prompt templates, `skill:` names
  — fuzzy-filtered by the typed token, refreshed on every chat start. The
  composer keeps focus: `↑`/`↓` choose, `Return` inserts `/name ` (never
  sends), `Esc` dismisses leaving the token alone. Sending it runs the
  command — pi intercepts `/`-prefixed prompts and executes them with no
  agent turn behind them; extension commands run their handler directly,
  skills and templates expand into the prompt the model receives. A
  command's result lands as a transcript notice (`extension_ui_request`
  → `notify`), and the prompt's `handled` response ends the turn and drops
  the warmup line, since no agent event ever will. The menu appears only
  while a pi chat is open: Command Code prompts go to `cmd`.
- Send becomes Stop while a turn runs (Stop is disabled while aborting).
- A chip in the controls row shows the open project's folder, sized to its
  name; clicking it opens a project switcher over the composer — the
  sidebar's folders fuzzily filtered with the current project marked,
  `↑`/`↓`/`Return`/`Esc` like the model picker, and a **New project** row
  that opens the folder picker.
- Model picker (fuzzy filter, `⇧⌘M`) and thinking-level picker, populated from
  the live runtime — pi's `get_available_*`, or Command Code's model catalog
  and effort list. Never hard-coded. Both are available before any chat
  exists: the model picker from the cached `models.json`, the thinking picker
  from the Command Code catalog or the levels remembered per model in
  `thinking-levels.json` — and the first prompt typed afterwards starts the
  session in the selected folder with the chosen model and level, the level
  being sent to pi when its child spawns. With no level of its own, a chat
  starts from the level last chosen for that model — persisted per model in
  `settings.json` — and an explicit choice is never clobbered by pi's own
  default in `get_state`.
- The model picker carries a bookmark mark on every row: clicking it toggles
  the model as a favourite without selecting it. Favourites persist per
  `provider/id` in `settings.json`, and favourited models head the picker's
  list, each group keeping its order.
- The extensions' status line: pi's `setStatus` records — the
  `ollama-usage-pi` quota gauge for the active model's platform, and any
  other extension's status — draw as one muted line above the composer card,
  keyed in order as pi's footer joins them. The line clears when the chat's
  child is replaced or exits.
- Picking a model from the other runtime — a Command Code model in a pi chat
  that already has turns, or a pi model inside a Command Code chat — asks to
  start a new chat before switching. Only while the adapter is on: with it
  off, a Command Code model is not another runtime, and the pick applies in
  place through pi's own provider endpoint.
- Switching folders never blanks the model chip: the chat stops, but the chip
  keeps the model the next chat would use (the last one), with its thinking
  levels resolved the same way `choose_model` resolves them, and a Command
  Code model stays usable through pi when the adapter is off.
- Context-usage chip (`used / window`, colored past 60% and 85%) from
  `get_session_stats`.
- Draft per session, saved on change, restored when that session is reopened.
- Plain text only: no `@` file search, no attachments. The `/` command menu
  (below) runs pi's own commands; the add and mic glyphs are visual only.

### 3.5 Command palette and titlebar menu

- `⇧⌘P` opens a fuzzy command palette over three sections: **Commands**,
  **Sessions** (pinned first, then newest), and **Projects**. Up/Down moves,
  `Return` runs, `Esc` closes. Commands with no applicable session are hidden.
- Commands: New chat, Open folder, Refresh sessions, Rename session, Pin/Unpin
  session, Compact context, Compact with instructions, Copy last response,
  Reveal project in Finder, Reveal session file in Finder, Export session…,
  Toggle sidebar,
  Toggle Command Code adapter, Quit.
- The titlebar menu mirrors the subset that is currently valid, adding the
  Command Code adapter toggle and Quit.
- Rename and compact-with-instructions use a small single-line dialog; rename
  asks pi to write the name into its own session file.
- **Settings…** (`⇧⌘P` → Settings…, `⌘,`, the titlebar menu, or the rail's
  gear at the bottom left of the window — the gear highlights while the
  panel is open, the other rail buttons un-highlight, and pressing it again
  closes) opens a panel inside the content card: a ~256 px nav column of
  grouped pages (Personal: General, Composer · Integrations: Harnesses ·
  Coding: Sessions, Diagnostics) beside the open page, whose 30 px title is
  pinned over its rows; `Esc` closes and the last page is restored on the
  next open. **General** holds appearance (Light/Dark/System and **Reduce
  motion** — off follows macOS's Reduce Motion, read once at startup; the
  toggle forces it, gating every animation through `gpui_kit::motion`) and
  Workspace (the project folder's path with **Copy** and **Reveal** — the
  picker stays on `⌘O`). **Composer** holds the **Send key** (see §3.4) and
  the defaults for new sessions: a **Thinking level** row whose options are
  the active model's own levels (never hard-coded; `Default` when nothing
  is chosen) and a **Default model** row from the live catalog — both write
  the fields the chat-start chain already reads. **Harnesses** holds
  runtime (the Command Code adapter switch, the **Command Code ZDR** switch
  that sets `CMD_ZDR=1` on every `cmd` turn, the `pi` executable override,
  and the login-shell PATH note). **Sessions** holds the session path with
  Reveal in Finder, draft count with Clear drafts, and the hidden-projects
  note. **Diagnostics** holds version, the GPUI pin, the `pi`/`cmd` versions
  probed at first open, and the app support path. A page with no rows is
  not listed — Providers joins when the model manager lands. There is no
  Apply button: every change writes through the atomic save immediately.

### 3.6 pi RPC

Sixteen commands, all decoder-tested:

`get_state`, `get_messages`, `get_available_models`,
`get_available_thinking_levels`, `get_session_stats`, `set_model`,
`set_thinking_level`, `prompt`, `abort`, `set_session_name`, `compact`,
`steer`, `follow_up`, `clear_queue`, `get_fork_messages`, `fork`.

- Launch: `pi --mode rpc` in the project folder; resume adds `--session <file>`.
  At startup a throwaway `pi --mode rpc --no-session --no-approve` runs in the
  background to warm the Node/module cache so the first real spawn is fast.
- Discovery: `PI_EXECUTABLE`, then `PATH`, then the user's login shell; the
  login shell's `PATH` is prepended to children so `#!/usr/bin/env node` scripts
  run from a Finder launch.
- Trust: read `trust.json` in pi's agent directory (`PI_CODING_AGENT_DIR`, else
  `~/.pi/agent`), exact path or nearest ancestor, and pass `--approve` or
  `--no-approve`. No entry means `--no-approve`. No trust UI.
- `prompt` is awaited on a background task; the UI never blocks on it and
  `abort` is the escape hatch. One request in flight; a small queue.
- `get_fork_messages` lists the forkable user entries; `fork {entryId}`
  forks before that user message into a new session file on the same child
  and answers `{text, cancelled}` — the prompt rewind's two commands.
  `cancelled: true` (an extension's `session_before_fork`) changes nothing;
  on success `get_state` reports the new `sessionFile` and the chat, its tab
  and its draft follow it.
- Decoder: strict JSONL, UTF-8 across arbitrary byte boundaries, LF split,
  optional trailing `\r`, empty lines skipped. Unknown records and unknown
  event types go to a bounded diagnostics buffer, never fatal.
- Events decoded from pi 1.6.1's set, using the render subset: agent and turn
  lifecycle, `message_start/update/end` (text and thinking deltas),
  `tool_execution_start/update/end`, `bash_execution_update`,
  `compaction_start/end`, `auto_retry_*`, `queue_update`,
  `session_info_changed`, and `agent_settled`. Everything else is ignored or
  reported.
- Extension `select`/`confirm`/`input` requests: answered with a minimal inline
  modal, replied to as a bare `extension_ui_response` line.

### 3.7 Command Code adapter

- Off-or-on in settings; on by default. Toggling rebuilds the session index.
- Models from pi's `command-code` provider are served by `cmd` rather than a
  pi provider endpoint. Model ids strip a display-only `command-code/` prefix
  before reaching `cmd --model`.
- With the adapter off, those models are neither hidden nor a dead end: pi
  serves them from its own `command-code` provider (`models.json`), with pi's
  model and thinking levels, and picking one never offers a Command Code chat
  — it is an ordinary model change in the chat that is open.
- The picker offers only the models Command Code includes in the configured
  plan (`command_code_plan`, Go by default): the cached catalog's
  `minimumPlan` outranks the plan and the model is hidden. Plan order mirrors
  `cmd` (Go < GOAT < Pro < Provider < Max); models the catalog does not list
  stay visible, and an unreadable catalog hides nothing.
- One turn = one process:
  `cmd -p --output-format json --yolo --tools-all --skip-onboarding
  --no-auto-update`, in the project folder, with `--session` when resuming,
  `--model`, `--effort`, and `--` before the prompt. `NO_COLOR=1` is set and
  stdout is closed to input.
- The turn translator maps `cmd`'s event stream into pi's records: message
  start/deltas/end, thinking deltas, tool start/end, usage, a synthesized
  `command_code_session` response, and the settle/abort signal.
- Tool names and argument keys are canonicalized into pi's vocabulary
  (`read_file` → `read` + `path`, `shell` → `bash` + `command`, `edit_file` →
  `edit` + `edits`, and so on) so the transcript's rows and details read the
  same as a pi turn.
- Sessions live under `~/.commandcode/projects/<project>/<id>.jsonl` with a
  sibling `.meta.json` title. They are read-only to this app and appear beside
  pi sessions in the sidebar.
- Thinking levels for a Command Code model come from Command Code's cached
  model catalog (`~/.commandcode/cache/model-catalog`), not from pi.
- `cmd` reveals a new session's id only in its turn-result line, at turn end —
  too late for the row's highlight, spinner, drafts and the next turn's
  `--session`. The file itself exists from prompt accept, so a scan armed for
  the whole turn adopts the newest Command Code row written after dispatch
  (time-gated, so a concurrent `cmd` elsewhere is never mistaken for ours)
  and the result line simply confirms it.
- Abort kills the turn process. There is no persistent child for this backend.

### 3.8 Process lifecycle

- One visible `pi` child, plus at most one `cmd` turn — and running turns
  whose chat is not on screen. A switch mid-turn suspends the chat into a
  hidden slot instead of killing its child; switching back resumes that
  child (same process, same record stream). Only the visible child is
  reachable by the composer, steer, stop, the queue strip and the gauge.
- A hidden turn is reaped the moment it settles — close stdin, `SIGTERM`,
  `SIGKILL` — because its session file holds the conversation and returning
  later starts from the file. Idle switches still kill the idle child:
  "running turns only" bounds the concurrency.
- At most three running turns. Starting a fourth asks which running turn to
  stop — a chooser over the running chats; the chosen child is asked to abort
  first (pi keeps the partial answer in the session file), and cancelling
  leaves every turn and the typed prompt untouched.
- Quit: every child, visible or hidden, closes stdin, `SIGTERM`, waits 2 s,
  `SIGKILL`. No orphans.
- Unexpected exit: an inline notice naming the exit and the last stderr lines;
  opening the session again restarts it. stderr is diagnostics only, never
  parsed as protocol.

### 3.9 App-owned storage

`~/Library/Application Support/Pie Crust/`:

- `settings.json` — last project, window frame, sidebar width, drafts (one per
  session file, pruned to 50), pinned sessions, Command Code adapter flag, and
  the last model. Written atomically through a temp file.
- `models.json` — the last model catalog, so the picker works before a fresh
  runtime starts.

Nothing is written under `~/.pi/` or `~/.commandcode/`. There is no session
index database and no copied transcript.

## 4. Deliberately not built

Each row is a decision, not an omission.

| Not built | Why | What the user sees instead |
| --- | --- | --- |
| Inspector, file preview, diff viewer, git client | A second rendering surface with its own path resolution | Tool row names the tool and target; no viewer |
| Full-text search of messages | A separate index and ranking; the sidebar is a view of the files | Command palette searches commands, session titles, and projects |
| Delete | The app treats session files as read-only — session files are never written or removed | Rename, pin and **Export session…** (a new Markdown file in Downloads, never overwriting) only; Reveal in Finder |
| Session tree, fork, clone | A tree UI and a message picker | Linear transcript |
| Syntax highlighting | syntect adds a dependency and per-frame work | Menlo fenced code |
| Image decoding and attachments | No image pipeline | `[image]` text; add/mic glyphs are cosmetic |
| `@` file search | Fuzzy file ranking over the tree is its own subsystem | The `/` command menu runs pi's own commands from `get_commands` |
| Virtualization and full history | Variable-height rows make it a project of its own | Last 250 messages on open, older history on demand |
| Trust UI | Reads pi's trust store and passes the flag; changing a decision is pi's own UI | Untrusted folders run without project-local extensions; no in-app trust control |
| Auto session titles via `pi --print` | A second process and a race with the user's rename | pi's name, else first prompt, else file stem |
| Project pins, session context menus, git integration | Scope | Palette and pin toggle |
| Other harnesses, auto-update, VoiceOver, Windows/Linux | Out of product scope | macOS only |

## 5. Architecture

```text
GPUI views (rail · Sidebar · Transcript · Composer · overlays)
        ↕
AppState (visible chat + hidden turns) · Settings/Drafts/Models (serde JSON)
        ↕                              ↕
pi RPC client        Command Code turn translator
(JSONL codec, one    (one `cmd -p` per turn,
 request in flight)   pi-shaped records)
        ↕                              ↕
one `pi --mode rpc` child     one `cmd -p` child
        ↕
~/.pi/agent/sessions/ and ~/.commandcode/projects/  (read-only scan)
```

App modules: `main` (window, actions, key bindings), `app` (state/actions),
`discovery` (find executables, login PATH, trust), `sessions` (scan both
session stores, preview, grouping), `rpc` (codec + pi child), `protocol` (typed
commands/records), `command_code` (turn translator + process),
`transcript` (record/event → rows), `palette` (command/session/project model),
`storage`, `ui/{mod, sidebar, composer, palette}`.

Reusable crate `crates/gpui-kit`: `theme`, `assets` (vendored Hugeicons),
`components`, `shell` (chrome, card, rail, modal, menu), `text_input` (IME,
selection, clipboard, undo), `fuzzy`, `format`, `markdown`, `markdown_view`,
`selectable_text`, `transcript`, `transcript_view`, `palette`.

Threading: pi stdout is read on a background thread and lines cross to the UI
over a futures channel; Command Code reads its process on a spawned thread and
sends the same message type. Session scans and previews run on the background
executor. GPUI entities update on the foreground executor. No locks are held
across await points.

Ownership is unchanged:

| Runtime owns | This app owns | Never touched |
| --- | --- | --- |
| messages, state, models, queues, compaction, retries, extensions, auth, trust | window layout, last project, drafts, pins, scroll position | session files (read-only), project files, git |

## 6. Tech choices

- **GPUI** `=0.2.2` with `runtime_shaders`, macOS/Metal. Same pin as pi-gpui.
- **Rust 2024.** App: `gpui`, `gpui-kit`, `serde`, `serde_json`, `futures`.
  Kit: `gpui`, `pulldown-cmark` 0.13.6, `unicode-segmentation`, `anyhow`,
  `libc`, `serde_json`.
- `std::process::Command` with a direct executable (never `sh -c`), piped
  stdin/stdout/stderr.
- No syntect, no image decoding, no git library, no network, no telemetry.
- `[profile.dev] opt-level = 1` plus `[profile.dev.package."*"] opt-level = 3`
  to keep GPUI builds bearable.
- macOS only. No Windows/Linux abstraction.

## 7. Status

Revision 1's milestones are complete, and the app has shipped past them.

| Milestone | State |
| --- | --- |
| M0 — Window + themed frame, spawn pi, one prompt, streamed text | Done |
| M1 — Session scan, sidebar, resume, pickers, drafts, stop, lifecycle, settings | Done |
| M2 — Markdown, tool rows and folding, bash output, notices, copy, jump-to-latest, 250 cap | Done |
| M3 — Exit notices, discovery guidance, diagnostics, switch-while-running, quit, fake-pi tests, clippy | Done |

Delivered beyond revision 1: `gpui-kit` extraction; Command Code runtime and
adapter toggle; command palette and titlebar menu; pin, rename, compact (with
instructions); steer, follow-up, queue strip, clear queue; copy last response;
Reveal in Finder; drag selection and `⌘C`; rendered tables and turn stats;
context-usage chip; fuzzy model filter; cached model catalog; login-shell PATH
and prewarm; light theme; macOS `.app`/DMG packaging.

## 8. Verification

- **Fake pi.** `tests/fixtures/fake-pi.sh` prints canned JSONL (a state
  response, a streamed reply, a tool call with ANSI output, retry events, a
  settle, and one malformed line). `rpc::tests` drives the real `PiProcess`
  against it and asserts the resulting rows; no window, no network, no model.
- **Unit tests.** Roughly 130 `#[test]` functions across 18 files: decoder
  (split UTF-8, CRLF, partial line, unknown type, canned stream), protocol
  commands and records, session scanner, message/event → rows, Markdown,
  palette ranking, storage and drafts, discovery/trust, transcript view, text
  input.
- **Manual script.** The nine steps in §2 against real pi 1.6.1 and Command
  Code, plus `pgrep -f 'pi --mode rpc'` returning nothing after quit, plus
  relaunch.
- **Gates.** `cargo build`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test`.
- **"Seen" means:** a human runs §2 once and signs off. The agent cannot drive
  the GUI; a green build is not evidence the window works.

## 9. Risks

- **Two runtimes, one transcript.** The Command Code translator must keep
  emitting only records the pi decoder knows. A translation gap shows up as a
  wrong row, not a crash. Mitigation: canonicalize tool names/args and test the
  translator's output against the pi record shapes.
- **Text input and IME** remain the largest UI cost in GPUI 0.2.2. It lives in
  `gpui-kit::text_input`; keep it isolated.
- **Markdown layout** across mixed inline/block content is fiddly. Mitigation:
  the fixed subset only; tables and code are plain.
- **Streaming scroll.** Perfect anchoring is a rabbit hole. Mitigation: pin only
  when at the bottom, otherwise the pill.
- **Heavy pi calls block prompts** (pi serializes requests). Mitigation: the
  fourteen-command list, no `get_entries`/`get_tree`, long calls off the UI
  path, and a direct file preview for first paint.
- **GPUI pin and sparse docs.** Mitigation: keep the UI in `ui/` + `gpui-kit`,
  upgrade only deliberately.
- **Runtime drift.** pi 1.6.1 and the current `cmd` are the targets; unknown
  events are tolerated and logged. A `cmd` flag change is a breaking risk
  because a turn is a single invocation.
- **No GUI automation.** Mitigation: fake pi and unit tests below the view
  layer; human sign-off for the rest.
- **Trust.** The app reads pi's `trust.json` and passes a flag but offers no way
  to change a decision. An unknown folder launches untrusted, so its
  project-local extensions and skills are off.

## 10. Definition of done

- All nine acceptance steps pass on a clean checkout with the installed pi and,
  when enabled, Command Code.
- No orphaned `pi` or `cmd` processes, no writes under `~/.pi/` or
  `~/.commandcode/`.
- `cargo test` and `clippy -D warnings` clean.
- The remaining cuts in §4 stay absent; nothing from §11 has leaked in.

## 11. Possible next work, in rough order

1. Inspector: file preview and diff from a tool row.
2. Full-text transcript search.
3. Syntax highlighting (syntect + two-face).
4. Session delete and export.
5. `@` file search and `/` command menu for pi.
6. Virtualization and full history.
7. Dark mode and a settings screen.
8. Trust UI.
9. Images and attachments.
10. Fork/clone and the session tree.
11. The other seven harnesses — a separate product decision, not a roadmap item.

## 12. Notes on the starting point

Revision 1 reused `../rust-pie/src/text_input.rs` (1,488 lines) and the JSONL
codec, then scoped itself down. Both now live in `gpui-kit`. The historical
lesson still holds: scaffold the vertical slice first, and do not build the
sidebar, Markdown, or any inspector before a streamed reply has been seen in a
window.
