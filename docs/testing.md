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
python3 tests/e2e/corral_screen.py --out /tmp/corral-resize
python3 tests/e2e/corral_screen.py --extended --out /tmp/corral-vt
python3 tests/e2e/corral_routing.py --out /tmp/corral-routing
```

- `corral_servers.py` checks real sessions, input, graphics, layout edits,
  reconnect and detach. `--regressions` adds size ownership, close races,
  input ordering, agent exit, inherited directories, focus and stream loss.
  The outer bell and cursor test uses util-linux `script`.
- `--ssh` adds a throwaway loopback SSH server for an ordinary user with
  `sshd`. `--latency` runs flows at 50 and 200 ms round trips, optionally
  over that SSH connection with `--latency --ssh`. Use Python 3.11+.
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
