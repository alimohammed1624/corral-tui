# Building and testing

Use Rust 1.88 or newer. From the repository root, run the following checks.

```sh
cargo build --locked --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The [kitty harness](../tests/e2e/README.md) runs on Linux with a private
display. For server tests put `herdr-core` and `rex` on PATH. The fixtures
use private server sockets, homes and XDG directories. Run each suite with
a different `--out` directory to keep screenshots and logs.

```sh
python3 tests/e2e/corral_servers.py --out /tmp/corral-live
python3 tests/e2e/corral_servers.py --regressions --out /tmp/corral-regressions
python3 tests/e2e/corral_servers.py --pastes --out /tmp/corral-pastes
python3 tests/e2e/corral_layout.py --out /tmp/corral-layout
python3 tests/e2e/corral_screen.py --out /tmp/corral-resize
python3 tests/e2e/corral_screen.py --extended --out /tmp/corral-vt
python3 tests/e2e/corral_routing.py --out /tmp/corral-routing
python3 tests/e2e/corral_settings.py --out /tmp/corral-settings
```

- `corral_settings.py` adds, tests and removes SSH machines and changes the
  appearance through the settings menu. It needs tmux and `sshd`, not kitty.
- `corral_servers.py` checks real sessions, input, graphics, layout edits,
  reconnect and detach. `--regressions` adds size ownership, close races,
  input ordering, agent exit, inherited directories, focus and stream loss.
  It also checks two viewers handling the same shell exit, cleanup on
  connect, last-pane and last-tab prompts, and startup with an empty
  Rex session. Divider tests wait
  for the press indicator, send 21 X11 movements, then check the stored
  position and the rendered split. Losing focus must cancel the preview
  without changing the server layout.
  The outer bell and cursor test uses util-linux `script`.
- `--ssh` adds a throwaway loopback SSH server for an ordinary user with
  `sshd`. It checks a changed host key and a refused client key on
  loopback, and simulates a name lookup failure without DNS. `--latency` runs flows at 50 and 200 ms round trips, optionally
  over that SSH connection with `--latency --ssh`. Use Python 3.11+.
- `--pastes` checks zsh, Bash and Vim on both servers at 0, 200 and 800 ms
  round trips and detaching during a paste.
- `corral_layout.py` checks light and dark themes, hidden tabs, compact
  Switch rows, server names with the sidebar hidden and offline sockets.
- `corral_screen.py` compares the viewport, cursor and scrollback against
  independent server dumps during resize and reattach. It reports the
  [known history limits](behavior.md#terminal-and-graphics) separately.
  `--extended` compares 100 styled VT programs per server, including wide
  characters and pending wraps. Reproduce individual cases with
  `--extended --seed 14 208 --tag R` or use `--tag H` for herdr-core.
- `corral_routing.py` checks input destinations across creations, delayed
  connections and detach. Pass `--binary PATH` when using a custom target
  directory. In the same folder, `corral_graphics.py` covers images,
  `corral_fidelity.py` input and exit, and `corral_keys.py` keyboard encoding.
