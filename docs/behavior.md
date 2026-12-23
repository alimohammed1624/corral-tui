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

## Layout and closing

A herdr-core space is a session. Corral shares the desktop layout and keeps
its own focus. A Rex window is a tab and a terminal block is a pane. New
tabs and splits inherit the current pane's directory when the server
reports it. Stacks and Rex layers appear side by side. You can drag real
split dividers.

Closing the last block in a herdr-core tab removes the tab and keeps the
space. Exited tabs remain closable. Unplaced terminals appear separately.
Close prompts count hidden desktop items. Corral preserves unknown fields
and refuses edits that would remove or move an unknown block. If the
layout becomes unreadable, Corral keeps the last good view with a warning.

Corral checks the selection again before closing. On herdr-core it writes
the versioned document and rechecks the child before stopping it in the
background. The check and stop are separate operations. A failed stop can
leave an unplaced shell. Rex has no conditional close or divider edit, so
another client can change the window after the final check.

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
  the screen until you press **Ctrl-b R**.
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
