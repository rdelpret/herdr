# rdelpret's herdr

herdr (upstream: https://github.com/herdrdev/herdr, remote `upstream`; this fork: https://github.com/rdelpret/herdr, remote `origin`) with local patches on
branch `tab-colors`, based on a release tag. Installed in place of the Homebrew build.

## Patches

- **Tab colors** (`src/client/shell/tabs.rs`): a pane metadata token `tab_bg` (and optional
  `tab_fg`), a hex color, paints the tab holding that pane. The quiet-blink plugin
  (`~/.config/herdr/plugins/quiet-blink`) sets it from each tab's agents: green quiet,
  yellow active, red blocked.

## Build

Needs the Rust toolchain from `rust-toolchain.toml` (rustup from Homebrew) and Zig 0.16.0
exactly (`~/.local/zig/zig-aarch64-macos-0.16.0`, from ziglang.org; Homebrew's is newer).

    export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
    export ZIG="$HOME/.local/zig/zig-aarch64-macos-0.16.0/zig"
    cargo test --release --bin herdr tabs::
    cargo build --release

## Install

`/opt/homebrew/bin/herdr` is a symlink to `~/.local/herdr/herdr`; the Homebrew formula is
unlinked and pinned so `brew upgrade` leaves it alone.

    cp target/release/herdr ~/.local/herdr/herdr

Then hand the running server off to it without killing panes (what `herdr update --handoff`
does), and detach (prefix+q) and run `herdr` to get the new client, which draws the tab bar:

    python3 -c 'import json,os,socket; s=socket.socket(socket.AF_UNIX); s.connect(os.path.expanduser("~/.config/herdr/herdr.sock")); s.sendall((json.dumps({"id":"h","method":"server.live_handoff","params":{"import_exe":os.path.expanduser("~/.local/herdr/herdr")}})+"\n").encode()); print(s.recv(4096))'

## Taking a new upstream release

    git fetch upstream --tags
    git rebase --onto vX.Y.Z vOLD tab-colors

Rebuild, test, install, hand off. Do not use `herdr update`: it installs the stock build.
To go back to stock: `rm /opt/homebrew/bin/herdr && brew unpin herdr && brew link herdr`.

After a rebase, `git push --force-with-lease origin tab-colors`.
