# corral

A Rust TUI for existing herdr-core spaces and Superlogical Rex sessions.
Browse both servers, see agent activity, and work in their terminals from
one window. Corral is an unofficial client, unaffiliated with either project.
Corral is MIT licensed. Rex has its own terms, which you should read before use.

![Corral showing herdr-core and Rex sessions, with Vim and images in split panes](docs/corral.png)

## Get started

On Linux (x86-64 or Arm64), this installs the latest release in `~/.local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/alimohammed1624/corral-tui/main/install.sh | sh
```

You can also build from source with Rust 1.88+.

```sh
cargo install --git https://github.com/alimohammed1624/corral-tui --locked
```

<details>
<summary>Install options and manual download</summary>

Put `CORRAL_INSTALL_DIR="$HOME/bin"` or `CORRAL_VERSION=v0.1.0` before
`sh` on the right of the pipe. The installer checks SHA-256 before replacing
the binary. It needs curl, tar and sha256sum or shasum. No sudo required.

For a manual install, download `SHA256SUMS` and the
`corral-<arch>-unknown-linux-musl.tar.gz` archive from the same
[release](https://github.com/alimohammed1624/corral-tui/releases).
Choose `x86_64` or `aarch64`. Run `sha256sum --check --ignore-missing SHA256SUMS`,
then extract the verified archive and put `corral` on your PATH.

</details>

<details>
<summary>Updates and how to turn them off</summary>

Corral checks GitHub with curl after startup and daily while running.
A badge and a brief notice announce stable releases. **Ctrl-b U** opens
the update box. Update now, wait, or skip that version. After updating,
restart to reconnect to running server terminals. Demo shells are disposable.

Disable background checks with `--no-update-check`, `CORRAL_NO_UPDATE_CHECK=1`,
`CI=1` or `update_check = false` in the config. Explicit commands still work.
`corral check-update` exits 100 for a newer release, 0 when current and 1 on
failure. `corral update` verifies and replaces a writable release installation.
For Cargo installs, rerun the Cargo command above.

</details>

<details>
<summary>Uninstall</summary>

Remove `~/.local/bin/corral` (or your chosen path), or run
`cargo uninstall corral`. To clear the update cache, remove
`${XDG_STATE_HOME:-$HOME/.local/state}/corral/update-check.json`.

</details>

## First steps

Run `corral` with either server already running. Corral looks for both
local Unix sockets and retries offline connections. It never starts a server.
Try `corral --demo` for disposable Bash shells without either server.

Press **Ctrl-b w** to switch panes. Search for a name, `tab 2` or `pane 3`.
Choose with the arrows or Ctrl-N/P and press Enter. **Ctrl-b d** detaches
and leaves server terminals running. Corral tries to reopen your last pane
on startup, then uses the active pane reported by the first available
server in configuration order.

## Keys

Press **Ctrl-b**, release it, then press a key. Repeat the prefix to send it
to the program. **Ctrl-b ?** shows the commands available in the current pane.

| Key | Action |
| --- | --- |
| `w` · `b` | Switch · toggle sidebar |
| `C` · `c` | New session · new tab |
| `v` or `%` · `-` or `"` | Split into columns · split into rows |
| `o` or arrows · `z` | Focus another pane · zoom |
| `n` · `p` · `1`–`9` | Next, previous or numbered tab |
| `S` or `$` · `t` or `,` · `r` | Rename session, tab or pane |
| `X` · `T` or `&` · `x` | Close session, tab or pane after confirmation |
| `i` or `[` | Enter copy mode |
| `R` · `d` | Reconnect · detach |

**Rename** starts with the old name selected. Type to replace it or use
the usual line-editing keys. Enter without edits leaves the name unchanged.
Clear the name and press Enter to restore the default. Esc or Ctrl-C cancels.

**Copy mode** uses arrows or `hjkl`, Home/End, `b`/`w` for words and `g`/`G`
for top/bottom. Space or `v` marks characters. `V` and triple-click select
the whole line, including any wrapped rows. Press
`y` or Enter to copy the selection or current line via OSC 52. Esc or `q` exits.

**Mouse** clicks focus panes. Drag a divider to resize. Drag text to copy on
release, double-click a word or triple-click a line. In mouse-aware programs,
use Shift-drag if your terminal passes it through.

## Configuration and SSH

`--backend` replaces the connection list. Give each connection a unique name
when using several of the same kind. Each connection accepts one `--socket`
and one `--ssh` override. Local socket paths accept `~/`. Local discovery
also respects `HC_SOCKET` and `REX_SERVER`.

```sh
corral --backend rex
corral --backend home=herdr-core,lab=herdr-core --socket lab=/tmp/lab.sock
corral --backend work=rex --ssh work=devbox --socket work=/run/user/1000/rex/server.sock
```

Save defaults in `$XDG_CONFIG_HOME/corral/config.toml` (usually
`~/.config/corral/config.toml`). Names in `[ssh]` and `[sockets]` must match
configured connections. SSH requires an absolute remote socket path and a
trusted OpenSSH host or alias with noninteractive login. Set the port and
identity in SSH config.

```toml
prefix = "ctrl-b"
sidebar_width = 24
backends = ["herdr-core", "rex", "work=rex"]

[sockets]
work = "/run/user/1000/rex/server.sock"

[ssh]
work = "devbox"
```

## Things to know

- New tabs and splits inherit the current directory when available.
- Rex keeps another client's terminal size until you focus the pane or type.
  Closing a tab or session targets the panes you confirmed.
- Corral keeps unfamiliar herdr-core layout items intact. Their terminals
  can appear under **Unplaced**, where you can use them but cannot close them.
- Kitty can show inline images. herdr-core cannot restore images on reconnect.
- Enlarging a herdr-core pane after attaching can shift the screen if its
  history ends in blank lines. Press **Ctrl-b R** to refresh it.
- Corral forwards HTTP, HTTPS and mailto links. It drops `file://` links
  because a remote path could open the wrong local file.

See [server and terminal behavior](docs/behavior.md) and
[building and testing](docs/testing.md).
