# Server and terminal behavior

## Connecting and restoring focus

Each connection retries independently. SSH uses OpenSSH batch mode to forward
a Unix socket. Without a configured socket, each connection first runs a short
`sh` script on the host. It checks the server's environment variables and usual
locations, prints the sockets it finds and changes nothing. Corral uses the
first one that answers. The offline view shows a short diagnostic from SSH, including
host key and authentication failures. Run `corral --log` to record connections
and errors in `$XDG_STATE_HOME/corral/corral.log`. The state directory defaults to
`~/.local/state`.

Corral saves connection and selection identifiers in
`$XDG_STATE_HOME/corral/position.json`. If the position is unavailable,
Corral picks an available server in configuration order, preferring one
with live panes. It uses the active pane when the server identifies one.
If herdr-core omits a tab or pane selection, Corral uses the first terminal
tab in the active space or the first live pane in that tab. Rex reports an
active window per session, so Corral uses that hint only when there is a
single session with live panes. Empty sessions appear as **(empty)** in
the sidebar and Switch. A live pane takes priority over a saved empty session.
Starting Corral does not change desktop focus.

If focus moves unexpectedly, for example when another client closes your
pane, Corral discards typing and pastes until you press **Return** on its
own, press **Esc**, click a pane or navigate. Corral consumes that Return
or Esc. A Return inside a paste or in the same burst as discarded text
doesn’t count. Without key releases, pause at least 150 ms before Return.
Only a confirmed program exit also lets you resume after 250 ms of quiet.

## Settings

Corral reads the file again when you open the settings menu and before each
change, so edits made elsewhere are kept. It refuses a change the next start
would reject, and leaves read-only files alone. A symlinked `config.toml` stays a
link. Connections, the log and update checks need a restart, which the menu
offers. With `--backend`, saved machines wait for a start without it.

## Layout and closing

After you confirm a close, Corral queues typing and pastes until the server
confirms the change and the next pane is ready. If the close fails, Corral
discards the queued input and shows a notice. If Corral cannot offer a
close, a box explains why and takes the next key.

A herdr-core space is a session. Corral shares the desktop layout and keeps
its own focus. A Rex window is a tab and a terminal block is a pane. New
tabs and splits inherit the current pane's directory when the server
reports it. On herdr-core, before a foreground process is visible, Corral
uses the directory it requested for the shell or the launch directory the
server reports. Stacks and Rex layers appear side by side.

Drag a split divider to preview its position. Release the left button to
send one change to the server. Losing window focus or replacing the split
cancels the drag. Corral explains a cancelled drag or a fixed divider in
the status bar.

Minimized Rex layers appear as separate **Minimized** entries. Browsing
with **Ctrl-b n** or **Ctrl-b p** leaves them minimized.
Press **Enter**, click inside the entry or choose it in Switch to restore
the layer. You cannot type into a minimized layer or close its window or
session until you restore it.

Rex limits session, tab and pane names to 128 Unicode scalar values after
trimming whitespace. A joined emoji can count as several values. Rex
rejects control characters inside a name.

When a herdr-core program exits, Corral removes its pane and shows the
exit code if it failed. Closing the last block removes the tab. Closing
the last tab removes the space unless it contains unfamiliar data. The
confirmation prompt names any session that will also close. After the
last session closes, you can keep working on another server or create
a new session with **Ctrl-b C**.

Before removing an exited pane, Corral checks its block, terminal address
and process on each write attempt. On connect it removes confirmed past
exits. If the address is missing and Corral has never seen the terminal
live, you can close the pane manually.
Losing a stream or waiting for a kept shell to restart does not close a
pane. Corral leaves the desktop's private history alone and updates a
legacy recent list only if the shared document already has one.

Unplaced terminals appear separately. Close prompts count hidden desktop
items. Corral preserves unknown fields and refuses edits that would move,
change or remove an unknown block or container. Other panes and spaces
remain editable. Terminals referenced only inside an unknown item appear
under **Unplaced** with Close disabled.
If the layout becomes unreadable, Corral keeps the last good view with a
warning.

Corral checks the selection again before closing. On herdr-core it writes
the versioned layout, then checks the child identity and layout before
stopping an unshared terminal. It keeps the terminal if it sees a resize,
a change of size owner, a gap in events or a newer layout than the final
read. A kept terminal can appear under **Unplaced**. The core does not
announce every attachment or keystroke. Another viewer can use the same
size without sending Corral any signal.

On Rex, closing the last pane or tab also asks to close the session.
Corral closes the confirmed blocks, checks for windows and detached
blocks, then checks other clients before removing the empty session.
It keeps the session if another client is attached or listed as lost,
if it saw another client attach or detach in the last minute, or if it
cannot check. Even a short CLI visit can count. Rex gives no last-use
time, so Corral can only remember activity on the current connection.
If the program exits by itself, Corral always leaves the session in place.

Neither server offers a conditional stop. A terminal placed after the
last check can still be killed. A new block or attachment can still
race removal of a Rex session or empty window, even while the request
is in transit. Rex divider edits also have no version check.

## Pasting

Rex receives a paste as one event and adds brackets only if the program
has enabled them. Its limit is about 1 MB including JSON escaping. Larger
pastes are refused before sending. Rex replaces escape characters with
spaces. If the connection drops before Rex replies, the whole paste may
have arrived or none of it. Corral never retries it.

herdr-core streams large pastes. If delivery of an opening marker is
uncertain, **Ctrl-b ]** sends a closing marker and **Ctrl-b !** resumes
without one.

## Size, output and attention

Corral streams visible panes and caches up to eight recently hidden panes.
Cached panes continue to receive output without resize requests. A smaller
view follows the cursor. Grids Corral controls track visible pane sizes down
to 12 columns and 3 rows.

Rex keeps its grid until you explicitly focus the pane or type. Older
herdr-core versions lack a size ownership flag. Corral relies on observed
size changes and cannot detect another viewer taking the same size. When
the grid already matches on attach, Corral waits for focus or typing.

Corral marks visible agents in the focused window as seen, including
siblings. It leaves covered or hidden panes unread. Without focus reports
it assumes the window is focused. Unnamed herdr-core agents share seen
turns through `herdr.seen`. Named herdr-core agents and Rex agents use
connection-local state, so a reconnect can show a completion again.

A lost stream freezes the pane and blocks input. If you typed while it
was blocked, press **Return** or **Esc** before retyping the command.
Corral consumes that key to keep a partial command out of the shell.
Rex tries to resume the stream. Use **Ctrl-b R** to reconnect manually. On a busy machine Rex can
close a pane before delivering the last output of a program that prints a
lot and exits immediately.

## Terminal and graphics

- Local scrollback holds up to 5,000 lines. Older herdr-core history can
  retain its original line breaks after resizing. After attaching to a
  herdr-core pane whose history ends in blank lines, enlarging it can shift
  the screen. The shift can also appear when you leave a full-screen
  program after resizing. Press **Ctrl-b R** to restore the current view.
- Both servers use viewer defaults and program overrides for foreground,
  background and cursor color queries (OSC 10, 11 and 12). Rex also uses
  the outer terminal's palette for OSC 4. herdr-core has no palette field
  in its display facts and answers OSC 4 with its own defaults.
- Programs cannot write directly to the system clipboard through a pane.
- A focused live pane can ring the outer bell at most once per 250 ms.
  Hidden panes keep a sidebar mark. Programs may request a cursor shape.
  On Rex attach, a saved block shape is indistinguishable from the default,
  so Corral keeps the outer terminal's default in that case.
- Kitty displays live inline PNG, RGB(A) and Unicode placeholder graphics.
  Images survive tab switches while cached. herdr-core cannot replay images
  after eviction or reconnect. Rex restores pinned RGB(A) images, omitting
  virtual placements and animation.
- Use `kitten icat FILE` on Rex. herdr-core reports no pixel size to
  programs, so pass the pane's columns, rows, pixel width and pixel height.
  For example, run
  `kitten icat --transfer-mode=stream --use-window-size=84,28,840,532 FILE`.
- Kitty can draw joined emoji and flags. Terminals without explicit-width
  support, including tmux, can show a replacement character for joined emoji.
