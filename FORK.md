# rdelpret's herdr

herdr (upstream: https://github.com/herdrdev/herdr, remote `upstream`) with local patches on
branch `tab-colors` of the fork (https://github.com/rdelpret/herdr, remote `origin`), based
on a release tag (v0.9.5). It replaces the Homebrew build on Robbie's Mac, together with a
plugin and a config kept in `local/`. Upstream's `AGENTS.md` / `CLAUDE.md` still apply; this
file is what is different here.

## How the pieces fit

Three parts, which change together:

| Part | Where | Does |
|------|-------|------|
| Patches | `src/` on `tab-colors` | generic hooks: the dock, the sidebar terminal, tab colors and marks from pane tokens, agent sections, hidden spaces |
| quiet-blink plugin | `local/quiet-blink/blink.py` (linked with `herdr plugin link`) | decides every state and drives the hooks through metadata tokens, 8 times a second |
| Config | `local/config.toml` (`~/.config/herdr/config.toml` is a symlink to it) | sidebar rows and color rules, sections, theme, `ui.dock` |

The patches know nothing about Claude or snoozing: they draw what tokens say. The plugin
owns the meaning. Prefer changing the plugin or config; patch `src/` only for a new hook.

## Patches

- **Dock** (`src/dock.rs`, `ui.dock = true`): a strip under every tab's panes, drawn by the
  server into the surface it already streams (no wire change): a port of rdelpret/lltop
  (Ollama's loaded model, GPU and RAM with a 4-minute history, the OpenCode and
  `claude-local` sessions working now, their recent replies). A collector thread reads
  Ollama over plain HTTP, OpenCode's database through the system `sqlite3`, Claude Code's
  transcripts (`~/.claude/projects/*/*.jsonl`, new lines only, local-model replies only),
  `ioreg` and `vm_stat`. The tabs give up its rows in the server's geometry
  (`Dock::split` in `compute_tab_surface_for`, `resize_tab_surface`, `new_pane_area`). Its
  top border is reported as a split with path `DOCK_SPLIT_PATH`, so the client's split drag
  resizes it via `layout.set_split_ratio`; the height is in `<data dir>/dock-rows`. It
  takes `theme.custom.sidebar_bg` as its background. `cargo test --release --bin herdr
  dock::tests::print_live -- --ignored --nocapture` renders it with live data as text.
- **Tabs** (`src/client/shell/tabs.rs`): the first agent pane in a tab colors it through
  pane tokens `tab_bg`, `tab_fg`, `tab_focus_bg`, `tab_focus_fg`, and puts `tab_prefix`
  (in `tab_prefix_fg`) before the name. No underline on the focused tab.
- **Agent sections** (`src/client/shell/agent_sidebar.rs`, `mouse.rs`):
  `[ui.sidebar.agents] sections` lists headers; each agent goes under its `section` token.
  Dragging a row onto a section reports `section_drop` on the pane (source
  `custom:sidebar-drop`; `pane.report_metadata` was added to the client shell's methods
  and its shape frozen in `client_commands.rs`). Clicking a header rolls it up, saved with
  the sidebar's collapsed groups as `agent-section:<name>`.
- **Sidebar terminal** (`src/app/sidebar_terminal.rs`, `ui.sidebar_terminal = [argv]`): one
  server-owned terminal outside every tab, like the popup but always on (spawned on the first
  size a client reports, respawned 3s after it exits, gone on live handoff until the next
  report). Clients draw it at the bottom of the sidebar under a draggable divider
  (`sidebar_terminal_split` in the chrome preferences). Its surface is sent as its own
  endpoint control `endpoint.sidebar-terminal.v1` (JSON `ClientShellPopupSurface`) after
  every render attempt, not in the frozen pane surface. Input reuses the popup's message
  with its terminal id; clients report size and focus with
  `client_shell.sidebar_terminal.set`. A click gives it the keyboard (prefix and bindings
  still work), a click elsewhere takes it back. Robbie runs Sample Digger
  (`~/github.com/rdelpret/crate/bin/crate`, compact under 72 columns) there.
- **Hidden spaces** (`src/client/shell/sidebar.rs`): a space with a non-empty `hidden`
  workspace token leaves the list and navigation, unless focused.

## The plugin (local/quiet-blink)

`blink.py`, started by herdr (`start.sh`, a pidfile keeps it single). Per tick it reads
`agent.list`, `workspace.list` and `tab.list` over the socket, and Claude Code's
`~/.claude/sessions/<pid>.json` in a thread. An agent is **quiet** when herdr says idle or
done and Claude's session status is `idle` (`busy` is working; `shell` means background
shells, which count as active unless they serve a TCP port: a dev server). OpenCode has no
session file, so herdr's state alone decides.

- Sidebar circle `$dot`: blue ● idle; a pink braille ring spinning (vertical, `FRAMES`)
  while active, red and blinking when blocked. Invisible leading marks (`​`,
  `⁠`, `‌`) pick colors through the config's `starts_with` rules; herdr allows
  at most 16 rules per token.
- Sections: `section` = idle / active / snoozed. Snoozes live in `snoozed.json` by session
  id, so they survive restarts; a drop sets or clears one, real work (working, blocked,
  busy, shell) ends one, an unknown state after a restart does not.
- Tabs: a dark tint per state with a mark (● idle, ◌ snoozed, the horizontal braille ring
  `TAB_FRAMES` active); the focused tab lifts its own colors.
- Spaces: the same circle; `hidden` when every pane is an agent and all are snoozed.
- Speed is `TICK` (1/8 s). Socket calls are sent one after another: a thread pool cost
  ~100ms a tick.

## Build and test

Needs the Rust toolchain from `rust-toolchain.toml` (rustup from Homebrew) and Zig 0.16.0
exactly (`~/.local/zig/zig-aarch64-macos-0.16.0`, from ziglang.org; Homebrew's is newer).
Tests run under cargo-nextest (one process per test), with herdr's own env vars removed,
since the session building it runs inside herdr:

    export PATH="/opt/homebrew/opt/rustup/bin:/opt/homebrew/bin:$PATH"
    export ZIG="$HOME/.local/zig/zig-aarch64-macos-0.16.0/zig"
    env -u HERDR_ENV -u HERDR_SOCKET_PATH -u HERDR_PANE_ID -u HERDR_TAB_ID \
        -u HERDR_WORKSPACE_ID -u HERDR_BIN_PATH cargo nextest run --release --no-fail-fast
    cargo build --release

Known failures on this Mac, also on the unpatched base: `api_ping
server_reload_agent_manifests_reports_runtime_override` and five `live_handoff_*` tests
(they see the live herdr setup); `remote_attach ssh_check_message_*` flakes under load.

## Install (no restart)

`/opt/homebrew/bin/herdr` is a symlink to `~/.local/herdr/herdr`; the Homebrew formula is
unlinked and pinned so `brew upgrade` leaves it alone.

    cp target/release/herdr ~/.local/herdr/herdr.new && mv ~/.local/herdr/herdr.new ~/.local/herdr/herdr

Hand the running server off to it (panes and their processes survive):

    python3 -c 'import json,os,socket; s=socket.socket(socket.AF_UNIX); s.connect(os.path.expanduser("~/.config/herdr/herdr.sock")); s.sendall((json.dumps({"id":"h","method":"server.live_handoff","params":{"import_exe":os.path.expanduser("~/.local/herdr/herdr")}})+"\n").encode()); print(s.recv(4096))'

Server-side changes (the dock) show at once; client-side ones (tabs, sidebar) need the
client restarted: detach (prefix+q) and run `herdr`. Config: `herdr server reload-config`.
Plugin: `kill $(cat local/quiet-blink/blink.pid); bash local/quiet-blink/start.sh`.

Outside the repo: Ghostty pads the window top (`window-padding-y = 10,2` in
`~/Library/Application Support/com.mitchellh.ghostty/config.ghostty`) so the tab bar
clears its drag handle; `claude-local` in `~/.zshrc` runs Claude Code on the local model.

## Taking a new upstream release

    git fetch upstream --tags
    git rebase --onto vX.Y.Z vOLD tab-colors

Rebuild, test, install, hand off, then `git push --force-with-lease origin tab-colors`.
Never run `herdr update`: it installs the stock build. Back to stock: `rm
/opt/homebrew/bin/herdr && brew unpin herdr && brew link herdr`, and unlink the plugin.
