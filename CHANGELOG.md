# Changelog

## [Unreleased]

- The sidebar, Switch and settings name the server on each machine, such as
  **rex · mba** and **herdr · mba**.
- Adding a second server on the same machine suggests a name such as `mba-herdr`.

## [0.1.4]

**Settings and machines**

- Ctrl-b m or a click on Settings opens a menu to add, test, edit and remove
  machines. It lists the hosts in your SSH config.
- Corral finds the server's socket on an SSH host, including Rex on macOS.
  `--ssh` and `[ssh]` no longer need a matching socket.
- Hide the sidebar for good, set its width, and choose an accent color and
  prefix key. Changes apply at once and keep comments in `config.toml`.

## [0.1.3]

**Input and focus**

- After you confirm a close, Corral holds typing and pastes for the next
  pane. If the close fails, Corral discards the queued input and tells you.
  An immediate refusal opens a box that consumes the next key.
- When a connection or pane recovers, Corral keeps the rest of a discarded
  command out of the shell.
- Ctrl-b moves left while editing a copy-mode search. Narrow windows keep
  the query and cursor visible.

**Display and updates**

- Enlarging a window after “Too small” restores the Rex grid immediately.
- The sidebar highlight spans the full row and scrolls out of view with it.
- Images follow their text through splits, zoom, resizing and scrollback, and popups hide only the images they cover.
- Ctrl-b U reports when Corral could not reach GitHub.

## [0.1.2]

**Closing panes and sessions**

- Closing the last Rex pane or tab asks to close the session too. Corral
  keeps an empty session for other clients who are using it or just left.
- A program that exits on Rex leaves its session in place. Corral marks
  empty sessions and starts in a live pane when one is available.
- Corral keeps a herdr-core terminal when it detects another viewer
  resizing it or a late change to the desktop layout during a close.
- When another client takes away your pane, typing and pastes stay blocked
  until you press Return on its own, press Esc, click a pane or navigate.
  After a confirmed program exit, a short pause also resumes input.
- Close prompts and notices shorten long names in the middle so the
  choices stay visible.

**Connections**

- SSH failures show the reason in Corral and in the log, including a
  changed host key or a rejected login.
- Connecting over SSH from tmux or screen keeps the graphics query out
  of the pane title.
- When a Rex pane narrows, live images now use the same right edge as
  images restored after reconnecting.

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
