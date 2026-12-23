# Server and terminal behavior

## Connecting and restoring focus

Each connection retries independently. SSH uses OpenSSH batch mode to forward
a Unix socket. Run `corral --log` to record connections and errors in
`$XDG_STATE_HOME/corral/corral.log`. The state directory defaults to
`~/.local/state`.

Corral saves connection and selection identifiers in
`$XDG_STATE_HOME/corral/position.json`. If the position is unavailable,
Corral picks an available server in configuration order, preferring one
with sessions. It uses the active pane when the server identifies one.
If herdr-core omits a tab or pane selection, Corral uses the first terminal
tab in the active space or the first live pane in that tab. Rex reports an
active window per session, so Corral uses that hint only when there is a
single session.
Starting Corral does not change desktop focus.

If focus moves unexpectedly, for example when another client closes your
pane, Corral warns you and discards typing and pastes until you pause for
half a second. Return, a click or a navigation key also ends the pause.

## Layout and closing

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
the versioned document, then checks both the child identity and the latest
layout immediately before stopping an unshared terminal. A failed stop can
leave an unplaced shell.

On Rex, Corral closes only the confirmed block IDs. If another client adds
a pane during the close, Corral keeps it and tells you. Rex removes a window
when its last block closes. For a session close, Corral also checks for
remaining windows and detached blocks before removing the empty session.

Neither server can combine the last check and removal in one operation.
Another client can still place a terminal between the final layout read
and stop, or add a block between the empty check and removal of a Rex
session or empty window. Rex divider edits also have no version check.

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

A lost stream freezes the pane and blocks input. Rex tries to resume the
stream. Use **Ctrl-b R** to reconnect manually. On a busy machine Rex can
close a pane before delivering the last output of a program that prints a
lot and exits immediately.

## Terminal and graphics

- Local scrollback holds up to 5,000 lines. Older herdr-core history can
  retain its original line breaks after resizing. After attaching to a
  herdr-core pane whose history ends in blank lines, enlarging it can shift
  the screen. The shift can also appear when you leave a full-screen
  program after resizing. Press **Ctrl-b R** to restore the current view.
- Corral reports the outer terminal's colors to herdr-core as display facts
  and to Rex via `set_theme`. The servers answer OSC 10, 11 and 12 using
  viewer defaults and program overrides. Programs cannot write directly
  to the system clipboard through a pane.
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
