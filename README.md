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

- Only visible terminals stream. Rex keeps its server grid until you focus or
  type in a pane. A smaller view follows the cursor. Rex receives UTF-8 input.
- herdr-core edits update the shared desktop document. Focus stays local.
  Closing the last block removes its tab and keeps the space. Unplaced
  terminals are accessible separately. Nonterminal blocks are omitted and
  stacks appear side by side with divider editing disabled. Closing a whole
  tab or space also removes its desktop-only content.
- Kitty supports live inline PNG and RGB(A) images and Unicode placeholders.
  Image replay depends on the server. Rex snapshots omit virtual placements
  and animation. Scrollback is limited to 5,000 lines.

Run `cargo test --workspace` for Rust tests. After a debug build,
`python3 tests/e2e/corral_servers.py` exercises both private servers in
real kitty. See [harness requirements](tests/e2e/README.md).
Add `--ssh` to include a throwaway loopback SSH server as an ordinary user.
