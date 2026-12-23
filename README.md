# corral

A Rust TUI for existing herdr-core spaces and Superlogical Rex sessions.
Browse both servers, see agent activity, and work in their terminals from
one window. Corral is an unofficial client, unaffiliated with either project.
Corral is MIT licensed. Rex has its own terms, which you should read before use.

![Corral showing herdr-core and Rex sessions, with Vim and images in split panes](docs/corral.png)

## Get started

On Linux with Rust 1.88+ and Cargo, run these commands from the repository root.

```sh
cargo build --locked
cargo install --locked --path .
corral
```

Both local connections are enabled by default. Corral uses the servers'
Unix sockets and retries offline connections with backoff. It never starts
either server. Set `HC_SOCKET` or `REX_SERVER` to override discovery.
`corral --demo` runs disposable Bash shells without connecting to a server.

```sh
corral --backend rex
corral --backend home=herdr-core,lab=herdr-core --socket lab=/tmp/lab.sock
corral --backend work=rex --ssh work=devbox --socket work=/run/user/1000/rex/server.sock
```

## Keys

Press **Ctrl-b**, release it, then press a command key. Repeat the prefix
to send it through. Click to focus, drag a divider to resize.

| Key | Action |
| --- | --- |
| `?` · `w` · `b` | Help, search and switch, toggle sidebar |
| `C` · `c` | Create session, create tab |
| `%` · `"` | Split into columns or rows |
| `o` or arrows · `z` | Focus pane, zoom |
| `n` · `p` · `1`–`9` | Next, previous, numbered tab |
| `$` · `,` · `r` | Rename session, tab, pane |
| `X` · `&` · `x` | Close session, tab, pane after confirmation |
| `[` | Copy mode. Move with arrows, mark with Space, copy with y via OSC 52, exit with q |
| `R` · `d` | Reconnect, detach and leave server terminals running |

## Configuration

Save TOML in `$XDG_CONFIG_HOME/corral/config.toml` (normally
`~/.config/corral/config.toml`). Names must be unique. `--backend` replaces
the list and `--socket` and `--ssh` override individual settings.

```toml
prefix = "ctrl-b"
sidebar_width = 24
backends = ["herdr-core", "rex", "work=rex"]

[sockets]
work = "/run/user/1000/rex/server.sock"

[ssh]
work = "devbox"
```

SSH uses OpenSSH Unix socket forwarding with batch mode. Supply an absolute
remote socket and a trusted SSH host or alias with noninteractive login.
Use SSH config for identity and port. `--log` writes connection and error
messages to `$XDG_STATE_HOME/corral/corral.log`.

## Behavior and limits

- Corral streams visible panes and caches up to eight recently hidden ones.
  Hidden panes keep receiving output without resize requests. A smaller view
  follows the cursor. Grids Corral controls track each visible pane down to
  12 columns and 3 rows. Rex keeps its grid until you focus or type. Older
  herdr-core versions lack an ownership flag. Corral relies on the last
  observed size change and cannot detect another viewer taking the same
  size. If the grid already matches on attach, it waits for focus or typing.
- Like herdr-app, Corral marks every visible agent in the focused window as
  seen, including sibling panes. It leaves hidden and covered panes unread.
  Without focus reports, Corral assumes the window is focused. Only unnamed
  herdr-core agents share seen turns with other clients through `herdr.seen`.
  Named herdr-core agents and all Rex agents use connection-local seen state.
  A reconnect can show their last completion again.
- herdr-core shares the desktop layout. Focus stays local. Closing the last
  block removes its tab and keeps the space. Exited tabs remain closable.
  Unplaced terminals are listed separately. Corral shows stacked panes and
  Rex layers side by side. Only real split dividers can be dragged.
  Close prompts count hidden desktop items in a tab or space. Unknown
  blocks stay untouched. Edits elsewhere work, but Corral refuses to remove
  or move an unknown block. An unreadable layout leaves the last good view
  with a warning.
- On a busy machine, Rex can close a pane before sending the last output
  when a program prints a lot and exits immediately.
- If a pane loses its output stream, Corral marks it stale and blocks input.
  Rex tries to resume the stream. Use `Ctrl-b R` to reconnect manually.
- Older herdr-core scrollback can keep its original line breaks after a resize.
  After attaching to a herdr-core pane whose history ends in blank lines,
  enlarging it can shift the screen until you press `Ctrl-b R`.
- Corral sends outer terminal colours to herdr-core as display facts and to
  Rex through `set_theme`. The servers answer OSC 10, 11 and 12 using the
  active viewer's defaults and the program's overrides. Programs inside
  panes cannot write to the system clipboard.
- Close checks the selection again. herdr-core uses a versioned document
  write and rechecks the child before stopping it in the background. There
  is no atomic check-and-kill. A failed stop can leave an unplaced shell.
  Rex has no conditional close or divider edit, so another client can still
  change a window after the final check.
- Kitty displays live inline PNG, RGB(A) and Unicode placeholder graphics.
  Images survive tab switches while cached. **herdr-core never replays
  images** after eviction or reconnect. Rex restores pinned RGB(A)
  images, omitting virtual placements and animation. Scrollback is limited
  to 5,000 lines.
- `kitten icat FILE` works as usual on Rex. herdr-core reports no pixel size
  to programs, so give icat the pane's columns, rows, width and height, e.g.
  `kitten icat --transfer-mode=stream --use-window-size=84,28,840,532 FILE`.
- Kitty draws joined emoji and flags as they are. Terminals without its
  explicit-width support, such as tmux, show a replacement for joined emoji.

Run `cargo test --workspace` for Rust tests. After a debug build,
`python3 tests/e2e/corral_servers.py` exercises both private servers in
real kitty. See [harness requirements](tests/e2e/README.md).
Add `--ssh` to include a throwaway loopback SSH server as an ordinary user.
Use `--latency` for 50 and 200 ms round trips over local sockets or
`--latency --ssh` for the same flows through loopback SSH (Python 3.11+).
Run the same script with `--regressions` for close conflicts, sizing,
input ordering, agent status, focus, interrupted streams and frozen
connections. In the same folder, `corral_graphics.py` covers images,
`corral_fidelity.py` input and exit, `corral_keys.py` keyboard encoding,
`corral_routing.py` where new input goes, and `corral_screen.py` compares
Corral's screen with each server's own copy.
