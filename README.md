# Pie Crust

A macOS desktop client for [pi] and [Command Code]: open a project, talk to a
coding agent, watch it work, close the app, come back.

![Pie Crust](pie-crust-png.png)

Pie Crust is a **client, not a replacement**. It launches the installed agent
runtime as a child process, speaks its JSONL stream, and draws the
conversation. The runtime keeps owning messages, models, queues, compaction,
retries, sessions and auth.

- **pi** — one long-lived `pi --mode rpc` child, JSONL over stdin/stdout.
- **Command Code** — one headless `cmd -p` process per turn, translated into
  pi-shaped records so both runtimes look identical in the transcript.

Written in Rust on [GPUI] (Zed's UI framework, pinned to `=0.2.2`), macOS 14+.

## What it can do

### Projects, sessions and tabs

- Projects and sessions are read straight from the runtimes' own session
  directories (`~/.pi/agent/sessions`, `~/.commandcode/projects`) — read-only;
  nothing is indexed or copied.
- The sidebar groups by **Workspace** (folder → sessions) or **Time** (pinned,
  Today / Last 7 Days / Last 30 Days / Older). Sessions can be pinned, renamed
  (through pi itself), hidden, revealed in Finder, or jumped to from the command
  palette.
- **Session tabs** along the titlebar; up to three turns run at once, and a
  running turn keeps going while you look at another chat.
- `⇧⌘P` **command palette** over commands, sessions and projects.
- **Export session…** writes a new Markdown file to Downloads.

### Transcript

- Streaming assistant replies rendered as Markdown — headings, lists, tables,
  code blocks, quotes — with reasoning and tool activity folded into one
  activity card per turn.
- Per-turn stats: output tokens, duration and tokens per second.
- Drag-selection across blocks; `⌘C` copies exactly what is highlighted,
  and each reply has a copy button.
- **Edit an already-sent prompt**: rewinds the chat to just before that prompt
  through pi's own `fork` and puts the text back in the composer, unsent.
- Long sessions load lazily; **Load older history** reveals the rest while
  holding your scroll position. Auto-scroll while following, **Jump to latest**
  otherwise.
- Completion signals: a dock badge while the app is away, a dot on the titlebar
  icon, and a red dot on the session row.

### Composer

- Multiline field with IME, undo, selection and prompt-history cycling (`↑`/`↓`).
- `Return` sends; while a turn runs `Return` queues a follow-up and `⌘Return`
steers. The **Send key** setting swaps those chords.
- `/` at the start of the prompt opens the runtime's own command menu
(extension commands, prompt templates, skills).
- **Model picker** (`⇧⌘M`) and thinking-level picker, populated from the live
runtime — never hard-coded — with favourites and per-model remembered levels.
- Image attachments, a context-usage chip (`used / window`) and a project
switcher chip.

### Review pane

- **Uncommitted changes** for the open project and a **file browser** with
previews. File chips in a reply open the file in the review pane — as a diff
when it changed, or a preview when it did not.

### Settings and appearance

- **Light**, **Dark** or **System** appearance, plus **Reduce motion**.
- Harness switches: the Command Code adapter, `CMD_ZDR=1` for every `cmd`
turn, and a `pi` executable override.
- **nono sandbox profile**: runs pi chats (not `pi --version`, package
commands, or Command Code turns) through
`nono run --profile <profile> --allow-cwd -- pi …`, so the agent
and its tools run kernel-sandboxed under that nono profile (e.g.
`nolabs-ai/pi`); nono's banner and exit summary ride stderr into
diagnostics, keeping the transcript clean (Settings → Diagnostics shows
the active profile). Blank is off; a profile set with no `nono` binary found
refuses to start pi rather than running it unsandboxed.
- Diagnostics: app version, GPUI pin, probed `pi`/`cmd` versions and the app
support path.

## Install

Requirements:

- macOS 14 or newer
- a Rust toolchain with edition 2024 support (Rust 1.85+) — `cargo build`
  compiles GPUI `=0.2.2` with runtime shaders
- at least one runtime on your `PATH` for a live chat: [pi] (`pi --mode rpc`)
  and/or the Command Code CLI (`cmd`). The build and tests need neither.

### Run from source

```bash
git clone https://github.com/mufflegyro/pie-crust.git
cd pie-crust
cargo run              # debug build, opens one window
cargo build --release  # release binary at target/release/pie-crust
```

### Build a Mac app and DMG

```bash
scripts/package-macos.sh   # builds dist/Pie Crust.app and dist/pie-crust-0.1.0.dmg
```

Open the DMG and drag **Pie Crust** into Applications. The bundle is ad-hoc
signed, so macOS Gatekeeper warns on first launch: right-click the app →
**Open**, or clear the quarantine flag:

```bash
xattr -dr com.apple.quarantine "/Applications/Pie Crust.app"
```

### Tests and gates

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests cover the JSONL decoder, the protocol, the transcript row model, the
Command Code translator, Markdown, fuzzy ranking, storage, discovery and the
layout rules — including an end-to-end run against `tests/fixtures/fake-pi.sh`
(a canned pi that streams a reply). No window, network or model is required.

## Inspired by

- **[PiCode]** ([hieunc229/Pie]) — the design and interaction reference: the
  light palette, icon rail, card shell, settings layout and session row menus.
  The app icon artwork is PiCode's own (MIT, © hieunc229 and contributors).
  Pie Crust is an independent Rust + GPUI implementation; only icons and the
  icon artwork are vendored from the PiCode app.
- **[pi]** ([badlogic/pi-mono]) — the coding agent whose RPC mode this client
  speaks.
- **[pi-gpui]** ([bytesbay/pi-gpui]) — the text field started from it (MIT),
  and its sidebar's Time grouping is mirrored here as an option.
- **[GPUI]** ([zed-industries/zed]) — the UI framework; the text input began as
  `examples/input.rs` from GPUI 0.2.2.
- **[Command Code]** ([CommandCodeAI/command-code]) — the second runtime.
- **[Hugeicons]** — the bundled "Stroke Rounded" icon set (MIT).

## Layout

```text
src/                  app: window, state, pi RPC, Command Code adapter,
                      transcript model, storage, discovery, review, ui/
crates/gpui-kit/      reusable UI crate: theme, text input, markdown,
                      transcript view, palette, fuzzy, shell chrome
tests/fixtures/       fake-pi.sh — canned JSONL for the end-to-end test
scripts/              packaging
```

## Notes

- The app writes only under `~/Library/Application Support/Pie Crust/`.
  Session files under `~/.pi/` and `~/.commandcode/` are read-only (renames go
  through pi itself).
- Upgrading from the pre-rename `rust-pi-mvp` build: the first launch moves the
  old `~/Library/Application Support/rust-pi-mvp/` directory to the new one,
  so settings, pins, favourites and drafts carry over.
- No network, no telemetry, no shell interpolation: children are always
  spawned with an argv vector.

[pi]: https://github.com/badlogic/pi-mono
[Command Code]: https://github.com/CommandCodeAI/command-code
[CommandCodeAI/command-code]: https://github.com/CommandCodeAI/command-code
[PiCode]: https://github.com/hieunc229/PiCode
[hieunc229/Pie]: https://github.com/hieunc229/Pie
[pi-gpui]: https://github.com/bytesbay/pi-gpui
[GPUI]: https://github.com/zed-industries/zed
[Hugeicons]: https://hugeicons.com
