# corral-rex

Async Unix client for Rex. Uses Tokio and two WebSocket subprotocols. It never runs Rex or writes to its configuration. The client offers API revisions 8 through 31. Live tests cover revision 31.

## Getting started

```rust,no_run
use corral_rex::{Client, Transport, TerminalEvent};

# async fn run(path: &str, session: &str, block: &str) -> corral_rex::Result<()> {
let client = Client::connect(Transport::unix(path)).await?;
let mut models = client.model();
let initial = models.borrow_and_update().clone();
let mut stream = client.terminal(session, block).await?;
while let Some(event) = stream.recv().await {
    match event? {
        TerminalEvent::Snapshot(snapshot) => {
            // Create a fresh emulator with snapshot.rows and snapshot.columns.
            // Feed it snapshot.vt, including the trailing parser continuation.
        }
        TerminalEvent::Output(bytes) => { /* feed verbatim */ }
        TerminalEvent::Resize(size) => { /* resize the emulator */ }
        TerminalEvent::Theme(theme) => { /* replace its default colors */ }
        TerminalEvent::ChildExited(code) => break,
        TerminalEvent::Reconnecting | TerminalEvent::Resumed { .. } => {}
    }
}
# Ok(()) }
```

- `Transport::discover()` resolves a local path from `REX_SERVER`, `REX_RUNTIME_DIR`, `XDG_RUNTIME_DIR`, or `HOME` in that order. `Transport::ssh(host, remote_path)` runs OpenSSH with a private local Unix socket and a Unix socket forward. Use an SSH config alias for a custom port or identity. The child and socket directory belong to the transport.
- `Client::connect` returns once the initial model is ready. Watch `model()` and `connection()` for changes. Clone the model's Arc and release the watch borrow before awaiting. `events()` is a bounded broadcast of normalized server events. On lag, read the latest model. Each control generation restarts sequence numbering.
- Layouts contain absolute window fractions in x, y, width, height order. The model includes terminal titles and OSC 7501 records. Plain `view` and `attach` return only the layout fields supplied by Rex. `close_checked` checks membership, closes confirmed blocks by ID in batches of up to 16, and returns `BlocksKept` if unconfirmed blocks remain. Rex cannot make the final empty check and session or empty window removal atomic.
- `terminal` attaches without claiming ownership. `resize` only submits a desired size. To queue for ownership call `own_block` with `Ownership::Request`. Only use `Take` when the user wants to displace the current owner. A client can have one stream per block.
- Send user input using `write`, `key` or `input`. Discard all replies from your VT emulator because Rex answers queries. Independent metadata reads, stream setup, explicit block closes, focus and size requests can overlap. Terminal writes stay serialized. Await dependent calls in order. Timeout and disconnect can leave a request's result unknown. The library never replays it. Suppress input while reconnecting.
- Dropping a terminal cancels its worker. The last client handle, including any kept by a stream, closes the control connection. A refused data resume starts a new stream with a replacement snapshot. Do not append a replacement to old scrollback.

## Snapshot fidelity

The pure Rust reader follows [Ghostty's public v1 schema](https://github.com/ghostty-org/ghostty/blob/83fb95624b0439ee660c2679b43b38c8b63769cd/src/terminal/snapshot/snapshot.ksy). It verifies CRC32C, reconstructs chronological scrollback, primary and active alternate screens, graphemes, SGR, palette overrides, cursor position and shape, saved cursor, Kitty keyboard stacks, tab stops, common DEC modes and vertical margins. It appends parser continuation bytes at the exact handoff to live PTY data. The input snapshot and synthesized VT are each capped at 64 MiB. Live messages are limited to 64 KiB and the worker has a bounded output queue.

Replay depends on the emulator's Unicode widths and mode support. Hyperlinks, inactive alternate screens, saved wrap state, some character sets and shell marks can be lost. Visible pinned Kitty RGB/RGBA images use inline transfers. Animation, historical, relative and virtual placements are omitted. Live Kitty bytes pass through. Unknown record tags are skipped. Unsupported versions return `Error::SnapshotVersion`. Use `format_vt` for a static preview in that case. The format RPC has no stream offset, so combining it with live data could replay or skip output.

## Probe and tests

```sh
cargo run --example rex_probe -- "$SOCKET" list
cargo run --example rex_probe -- "$SOCKET" follow
cargo run --example rex_probe -- "$SOCKET" attach "$BLOCK_ID"
cargo test -- --nocapture
```

Use a trusted block in a disposable terminal for raw attach. It forwards terminal output directly to stdout and UTF-8 stdin to the child, including any automatic replies your outer terminal generates. Ctrl-] detaches. Use an embedded VT emulator for a TUI.

Integration tests start disposable servers under unique temporary directories with cleared environments, explicit socket paths and autostart disabled. They skip when Rex is unavailable.
