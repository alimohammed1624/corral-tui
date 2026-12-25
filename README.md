<h1 align="center">corral</h1>

<p align="center">A terminal workspace for <a href="https://github.com/herdrdev/herdr-core">herdr-core</a> and <a href="https://www.superlogical.com/rex">Superlogical Rex</a>.</p>

<p align="center">
  <a href="https://github.com/alimohammed1624/corral-tui/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/alimohammed1624/corral-tui?style=flat-square"></a>
  <a href="https://github.com/alimohammed1624/corral-tui/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/alimohammed1624/corral-tui/ci.yml?branch=main&amp;style=flat-square&amp;label=CI"></a>
  <a href="#install"><img alt="Platform: Linux" src="https://img.shields.io/badge/platform-Linux-informational?style=flat-square"></a>
  <a href="#development"><img alt="Rust 1.88+" src="https://img.shields.io/badge/Rust-1.88%2B-b7410e?style=flat-square"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-3d7b46?style=flat-square"></a>
</p>

<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#first-steps">First steps</a> ·
  <a href="#features">Features</a> ·
  <a href="#screenshots">Screenshots</a> ·
  <a href="#keys">Keys</a> ·
  <a href="#configuration-and-ssh">Configuration</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

<p align="center">
  <img src="docs/screenshots/workspace.png" width="100%" alt="Vim, seven passing tests and a sunset preview in herdr-core, with a working agent and a Rex session in the sidebar">
</p>

<p align="center"><sub>
  Editing the trail API in herdr-core, with the website running on Rex. Captured in kitty at 136×36.
  <a href="#screenshots">More screenshots and demo</a>
</sub></p>

> [!NOTE]
> **Unofficial.** Corral is unaffiliated with either project.
> Read [Superlogical’s terms](https://www.superlogical.com/terms) before using Rex.

## What it is

Corral is a Rust TUI for terminals you already have on herdr-core or Rex.
Press **Ctrl-b w** and type a few letters to jump from an editor on one server
to a running test on another.

- **One sidebar.** Browse herdr-core spaces and Rex sessions in the same window.
- **Leave a job running.** Detach and come back later. The servers keep your terminals alive.
- **Agent activity.** See which agents are working, blocked or done without opening each pane.
- **Inline images.** Preview a plot or screenshot beside your code with kitty graphics.
- **Local or over SSH.** Add machines from the settings menu. Corral finds the remote server's socket for you.
- **One binary.** Update a release build from inside Corral with **Ctrl-b U**.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/alimohammed1624/corral-tui/main/install.sh | sh
```

The installer picks the latest [Linux release](https://github.com/alimohammed1624/corral-tui/releases)
for x86-64 or Arm64, checks its SHA-256 checksum and installs `corral` in
`~/.local/bin` without sudo. Follow the printed PATH hint if needed.

<details>
<summary><strong>Installer options</strong></summary>

The script needs `curl`, `tar`, `awk`, `mktemp` and either `sha256sum` or `shasum`.
Put either or both settings before `sh` on the right of the pipe.

```sh
curl -fsSL https://raw.githubusercontent.com/alimohammed1624/corral-tui/main/install.sh | CORRAL_INSTALL_DIR="$HOME/bin" CORRAL_VERSION=v0.1.0 sh
```

Omit `CORRAL_VERSION` for the latest stable release.

</details>

<details>
<summary><strong>Download an archive by hand</strong></summary>

Download `SHA256SUMS` and one archive from the same
[release](https://github.com/alimohammed1624/corral-tui/releases).

| Linux CPU | Static musl archive |
| --- | --- |
| x86-64 | `corral-x86_64-unknown-linux-musl.tar.gz` |
| Arm64 | `corral-aarch64-unknown-linux-musl.tar.gz` |

In a clean download directory, run `sha256sum --check --ignore-missing SHA256SUMS`.
Check that your archive appears with `OK` before extracting it. Place the
`corral` executable from the extracted directory on your PATH.

</details>

<details>
<summary><strong>Build from source with Rust 1.88+</strong></summary>

```sh
cargo install --git https://github.com/alimohammed1624/corral-tui --locked
```

Run the same command again to update a Cargo installation.

</details>

<details>
<summary><strong>Updates and how to turn them off</strong></summary>

Corral uses `curl` to check GitHub after startup and once a day while running.
A badge and a brief notice announce new stable releases. Press **Ctrl-b U**
and choose `u` to update, `l` for later or `s` to skip that version’s notice.
After updating, press `r` to restart and reconnect. Restarting closes demo shells.

- `corral check-update` exits with `100` if an update is available, `0` if current or `1` on failure.
- `corral update` checks the archive checksum, architecture and version before
  replacing the binary atomically. It requires a release build in a writable directory.

Disable background checks and notices with `--no-update-check`,
`CORRAL_NO_UPDATE_CHECK=1`, `CI=1` or `update_check = false` in the
[config](#configuration-and-ssh). Explicit commands still work.

</details>

<details>
<summary><strong>Uninstall</strong></summary>

Remove `~/.local/bin/corral` or the executable in your chosen directory.
For a Cargo installation, run `cargo uninstall corral`. To clear the update
cache, remove `${XDG_STATE_HOME:-$HOME/.local/state}/corral/update-check.json`.

</details>

## First steps

Run `corral` with either server already running. Corral checks both local Unix
sockets and retries offline connections. It never starts a server.
To try it without either server, run `corral --demo` for disposable Bash shells.

1. Press **Ctrl-b**, release it, then press **w** to open Switch.
2. Type a name, a directory, `tab 2` or `pane 3`. Choose with ↑/↓ or Ctrl-N/P and press Enter.
3. Press **Ctrl-b m** to add another machine or change the sidebar, accent color and prefix key.
4. Press **Ctrl-b d** to detach. Run `corral` again to return to your last pane.

<p align="center">
  <img src="docs/screenshots/settings.gif" width="100%" alt="Adding a remote machine called studio from the SSH config, testing it, restarting to connect, opening its render session, then changing the accent color and hiding the sidebar">
  <br><sub>Add a machine over SSH, open its session, then change the accent color and hide the sidebar.</sub>
</p>

If that pane is gone, Corral follows your connection order, preferring servers
with sessions and using the active pane when the server reports one.

## Features

| Feature | How it works |
| --- | --- |
| **Sessions, tabs and panes** | A herdr-core space appears as a session. A Rex window becomes a tab and each terminal block becomes a pane. |
| **Splits** | Work side by side or stack panes vertically. New tabs and splits inherit the current directory when available. |
| **Search and copy** | Freeze the view while output keeps flowing. Search up to 5,000 lines of local history and copy whole wrapped lines. |
| **Small windows** | Hidden tabs have clickable counts. Below 56 columns the sidebar gives way to the server name in the status line. |
| **Terminal colors** | Corral uses your terminal palette. An arrow marks the focused pane in a split, even when the colors look alike. |

## Screenshots

<table>
  <tr>
    <td width="50%"><a href="docs/screenshots/switch.png"><img src="docs/screenshots/switch.png" width="100%" alt="Switch filtered to the five panes in the website session on Rex"></a><p align="center"><sub><b>Switch across servers</b> · Ctrl-b w</sub></p></td>
    <td width="50%"><a href="docs/screenshots/search.png"><img src="docs/screenshots/search.png" width="100%" alt="Copy mode highlighting timeout in a stream of HTTP requests"></a><p align="center"><sub><b>Search a live log</b> · Ctrl-b [ then /</sub></p></td>
  </tr>
</table>

<p align="center">
  <img src="docs/screenshots/images.png" width="100%" alt="Sunset Ridge and Mirror Lake illustrations displayed side by side in two Rex panes">
  <br><sub>Two image previews in kitty, each in its own Rex pane.</sub>
</p>

<details>
<summary><strong>Watch a 16-second demo</strong> · zoom, switch servers and search a log</summary>

![Zooming Vim, opening the Rex gallery and finding timeouts in the herdr-core request log](docs/screenshots/demo.gif)

</details>

<details>
<summary><strong>Light theme, Help and a narrow window</strong></summary>

![The same three panes with a light terminal palette](docs/screenshots/light.png)

![Help listing shortcuts available in the focused pane](docs/screenshots/help.png)

<p align="center">
  <img src="docs/screenshots/narrow.png" width="540" alt="Vim zoomed in a 54-column window with herdr-core in the status line">
</p>

</details>

## Keys

Press **Ctrl-b** before each command. Press **Ctrl-b** twice to send it to
the program. **Ctrl-b ?** shows the commands available in the current pane.

| After Ctrl-b | Action |
| --- | --- |
| `w` · `b` | Switch panes · toggle the sidebar |
| `C` · `c` | New session · new tab |
| `v` · `-` | Split into columns · split into rows |
| Arrows · `z` | Focus a neighboring pane · toggle zoom |
| `n` · `p` · `1`–`9` | Next, previous or numbered tab |
| `m` | Settings, machines and appearance |
| `[` · `d` | Enter copy mode · detach |

<details>
<summary><strong>All commands, copy mode and mouse controls</strong></summary>

| After Ctrl-b | Action |
| --- | --- |
| `?` or F1 | Help. Scroll with ↑/↓, `k`/`j` or Page Up/Down. Space pages down. Close with Esc, Enter, `?` or `q`. |
| `w`, `s` or `f` | Switch. Tab or Ctrl-N moves down, Ctrl-P moves up. Shift-←/→ pans a long result. |
| `m` | Settings. Move with ↑/↓, change with Enter or ←/→, close with Esc. |
| `b` · `z` | Show or hide the sidebar, also for later runs · toggle zoom |
| `C` · `c` | Create a session · create a tab, or a session if none is selected |
| `v`, `%` or `\|` · `-` or `"` | Split into columns · split into rows |
| `n` · `p` · `1`–`9` | Next, previous or numbered tab |
| Arrows or `hjkl` | Focus a neighboring pane |
| `o` or Tab · `O` or Shift-Tab | Next pane · previous pane |
| `q` then a digit | Show pane numbers and select one |
| Ctrl-arrows | Resize a split |
| `S` or `$` · `t` or `,` · `r` | Rename session · tab · pane |
| `X` · `T` or `&` · `x` | Close session · tab · pane. Confirm with `y` or cancel with `n` or Esc. |
| `i` or `[` · Page Up | Enter copy mode · enter and scroll up a page |
| `R` · `d` | Reconnect · detach |
| `U` | Open the update box when background checks are enabled |
| `]` · `!` | After an uncertain herdr-core paste, send a closing marker · resume without one |

**Rename** starts with the old name selected. Type to replace it. Enter without
edits keeps it. Clear the name and press Enter to restore the default.
Esc or Ctrl-C cancels. In text fields, use ←/→ or Ctrl-B/F, Home/End or
Ctrl-A/E, and Alt-B/F for words. Backspace or Ctrl-H deletes to the left,
Delete to the right, Ctrl-W or Alt-Backspace removes a word, and Ctrl-U/K
clears to the start or end.

**Copy mode** takes these keys directly, without the prefix.

| Key | Action |
| --- | --- |
| Arrows or `hjkl` · Home/End or `0`/`$` | Move · go to the start or end of a row |
| `b`/`w` or Alt-←/→ or Ctrl-←/→ | Move by word |
| `u`/`d` or Page Up/Down · `g`/`G` | Page up or down · jump to the top or bottom |
| `/` or `?`, then Enter · `n`/`N` | Search forward or backward · repeat or reverse |
| Space or `v` · `V` | Mark characters · select whole lines, including wrapped rows |
| `y` or Enter | Copy the selection or current line via OSC 52 |
| Esc, `q`, `]` or Ctrl-C | Exit copy mode |

**Mouse.** Click a pane to focus it. Drag a divider to resize. Drag text to
copy on release, double-click a word or triple-click a whole line. In
mouse-aware programs, use Shift-drag if your terminal passes it through.

</details>

## Configuration and SSH

Press **Ctrl-b m**, or click **≡ Settings** above the sidebar.

**Add a remote machine**, as shown in the [video above](#first-steps). Choose **Add a machine**, pick a host from your SSH
config or type one, then **Test connection** and **Save**. Press `r` to restart
Corral and connect. Server terminals keep running and you return to your last pane.

The host needs a running Rex or herdr-core server and an SSH login that works
without a prompt. Set the port and identity in your SSH config. Leave **Socket**
empty to let Corral find it on each connection. This runs a short script over
SSH that only looks for the socket.

**Change the look.** Show or hide the sidebar, set its width and choose an accent
color. These and the prefix key apply at once.

Corral saves to `config.toml`, keeping your comments. Command-line options apply
to a single run. `--backend` replaces the connection list. Give each connection a
unique name. Each accepts one `--socket` and one `--ssh` override. Local sockets
accept `~/`. Corral also respects `HC_SOCKET` and `REX_SERVER`.

```sh
corral --backend rex
corral --backend home=herdr-core,lab=herdr-core --socket lab=/tmp/lab.sock
corral --backend work=rex --ssh work=devbox
```

<details>
<summary><strong>Edit config.toml by hand</strong></summary>

Use `$XDG_CONFIG_HOME/corral/config.toml`, usually `~/.config/corral/config.toml`.
Names in `[sockets]` and `[ssh]` must match configured connections.

```toml
prefix = "ctrl-b"
sidebar = true
sidebar_width = 24
accent = "cyan"  # blue, green, magenta, yellow, red or plain
update_check = true
log = false
backends = ["herdr-core", "rex", "work=rex"]

[ssh]
work = "devbox"

[sockets]  # Optional. A remote socket must be an absolute path.
work = "/run/user/1000/rex/server.sock"
```

</details>

## Things to know

- **Rex.** Corral keeps another client’s terminal size until you focus the pane or type.
  Closing a tab or session targets only the panes you confirmed.
- **herdr-core layouts.** Corral preserves unfamiliar items. Their terminals can
  appear under **Unplaced**, where you can use them but cannot close them.
- **Images.** On herdr-core, rerun the preview command after reconnecting.
- **Scrollback.** If a herdr-core pane’s history ends in blank lines when you
  attach, enlarging the pane can shift the screen. Press **Ctrl-b R** to refresh it.
- **Links.** Corral forwards HTTP, HTTPS and `mailto:` links. It drops `file://` links
  because a remote path could open the wrong local file.

See [server and terminal behavior](docs/behavior.md) for details on reconnects,
pastes, shared layouts and [image previews](docs/behavior.md#terminal-and-graphics).

## Development

Build with Rust 1.88+ using `cargo build --locked --workspace`. See
[building and testing](docs/testing.md) for the checks and private server fixtures.

## License

[MIT](LICENSE). Rex has its own [license agreement](https://www.superlogical.com/terms).
