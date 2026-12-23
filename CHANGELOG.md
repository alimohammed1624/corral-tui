# Changelog

## [0.1.1]

**Copy and search**

- Copying freezes the pane while its program keeps running, so you get exactly
  what you highlighted, even from `top` or a busy log.
- Search in copy mode with `/` and `?`. Ctrl-b commands work there too.
- Select a whole wrapped line with `V` or a triple-click. A drag held at the
  edge of a pane scrolls.
- Scrolling back is remembered until you type into the pane.

**Panes and layouts**

- herdr-core panes close when their programs exit, and a failed program shows
  its exit code. Closing the last tab also closes its session, which the
  confirmation names.
- Closing a tab returns to the one you used before it. Zoom survives detaching.
- Ctrl-b `q` shows pane numbers, and Ctrl-b with Ctrl and an arrow resizes.
- Dragging a divider shows a preview and saves once, when you let go.
- Restore a minimized Rex layer from Switch or with Enter on its tab.
- Unfamiliar herdr-core layout items no longer prevent edits elsewhere.

**Safer with other people and slow connections**

- Pastes on Rex arrive whole. On a slow connection, zsh could add a stray `~`.
- Typing stays out of other terminals when a pane disappears, a Switch search
  finds nothing, or a new tab is still opening.
- Rename keeps changes someone else made while the prompt was open.
- On Rex, a close removes only the panes you confirmed.
- New tabs and splits open up to twice as fast over slow connections.

**Setup and looks**

- A misspelled connection name in the settings is now an error with a
  suggestion, instead of quietly connecting to the local server.
- Light themes mark the active pane clearly. The tab bar counts hidden tabs,
  and the server name stays visible when the sidebar is hidden.
- Switch puts exact name matches first and numbers sessions that share a name.
- Corral keeps running when it cannot write its small state files.

## [0.1.0]

- Browse herdr-core spaces and Rex sessions in one terminal.
- Switch tabs, split panes, follow agent activity and view inline images in kitty.
- Install a Linux release with one command and update it from inside Corral.
