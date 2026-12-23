# corral-herdr

Standalone Tokio client for generation 1 of herdr-core on Unix. Requires a Tokio runtime with I/O and timers enabled.

- `Endpoint::Unix(path)` and `Endpoint::local()?` only open sockets. Local resolution checks HC_SOCKET, the configured socket, then the runtime directory and session. `Endpoint::Spawn { program, args }` opts into launching a command directly. Both `hc connect` and `ssh host hc connect` can start a core.
- `endpoint.connect().await?` returns a cloneable client. Use `hello()` to inspect negotiated features. Concurrent RPCs, subscriptions and terminal streams share the connection. Each connection supports 64 pending RPCs and 128 streams.
- `endpoint.watch()` gives a Tokio watch receiver. Clone the current model before awaiting other work. The model retains its last snapshot through backoff. Match `node.terminal()` against `model.terminals` and include `model.unplaced`. Terminal status is available through `agent()`. Missing seen labels can yield `UnknownSeen`.
- For manual event processing, start with `client.model().await?` and pass each event to `model.apply_event(&client, event).await?`. On failure, resubscribe. The model reads the connected core's layout. It includes mirrored terminals but does not fetch other machines' documents.
- Attach with `client.attach(&Attach::new(id, cols, rows)).await?`. Finish processing each output before the next `recv` returns its byte credit. Apply size notices in order. Use `prefer_size` to update a negotiated grid without taking ownership. Track model sizes on legacy paths. Send emulator replies via `automatic_input`. On negotiated size control, suppress local mode 2048 replies. Reattach after a disconnect or terminal restart.
- Start each edit with `client.edit().await?`. The editor preserves original JSON and retries version conflicts up to seven times. Use `create_space_with_tab` for an initial terminal. New tabs append by space ID. Use `client.split_from` to check the tab, block and process the user saw while fetching the working directory, or bind a held editor with `verify_split` and `expect_terminal`. Unknown containers are opaque. Check `layout.opaque_terminals` before offering to close unplaced terminals. Use `verify` with the document shown at confirmation to reject a changed selection. `close` preserves desktop containers, tabs and spaces while collapsing redundant wrappers created by corral. `close_group` removes a tab or space by version and kills its unshared terminals. The low-level `doc_set` replaces an entire value at a matching version.
- For a program that has ended, `client.prune_ended` rechecks its address, process and layout binding on every retry. It removes a confirmed exit without sending a kill. Supply a child identity only if you observed that exact live process. Without one, a missing record leaves the block intact. `layout.closing_space` indicates whether closing a tab should also close a space.
- A terminal mutation and a document write cannot be atomic. Await edits to completion. A creation reuses one child across retries and attempts to stop it after a failed write only if it is still unplaced and still the same child. `Unplaced` and `CloseFailed` include the affected address. Reconcile against a fresh model before retrying ambiguous writes. Cancellation cannot undo an RPC already sent.

## Probe

Use a running, trusted core. The raw attach example forwards bytes directly between the two terminals. Ctrl-] detaches.

```sh
cargo run --example herdr_probe -- --socket /path/to/session.sock list
cargo run --example herdr_probe -- --socket /path/to/session.sock follow
cargo run --example herdr_probe -- --socket /path/to/session.sock attach t1
```

## Tests

Run `cargo test --all-targets -- --nocapture`. The private integration tests use `herdr-core` from PATH and skip if it is absent. Each starts a separate instance with an empty inherited environment and private directories under /tmp. No existing server is needed.
