# Changelog

## [0.1.1]

- herdr-core panes close when their programs exit. A failed program shows
  its exit code. Closing the last tab also closes its space, and the
  confirmation names the session.
- Concurrent session creations get distinct default names.
- Restore a minimized Rex layer from Switch or press Enter on its tab.
- Rex receives each paste as a single event, including on slow connections.
- Misspelled connection names in settings now produce an error and suggest
  a matching name when available.
- Light themes mark the active pane more clearly. The tab bar counts hidden
  tabs, and the server name stays visible with the sidebar hidden.
- Typing stays out of other terminals when a pane disappears or a Switch search finds nothing.
- Rename preserves changes made by someone else while the prompt is open.
- Closing a tab returns to the previously used tab.
- Select a whole wrapped line with `V` or a triple-click.
- Corral keeps running if it cannot save its local state.
- New tabs and splits open faster over high-latency connections.
- An immediate split in a new herdr-core tab inherits its working directory.
- Unfamiliar herdr-core layout items no longer prevent edits elsewhere.
- Rex closes the panes you confirmed and keeps panes added during a close.
  Corral also rechecks for shared herdr-core terminals just before stopping them.

## [0.1.0]

- Browse herdr-core spaces and Rex sessions in one terminal.
- Switch tabs, split panes, follow agent activity and view inline images in kitty.
- Install a Linux release with one command and update it from inside Corral.
