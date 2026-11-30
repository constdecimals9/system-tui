# Install (for agents)

Follow Build and install in `~/context/harness/tools/system-tui/README.md`. Needs macOS, `cargo` and `python3` on PATH.

```sh
cargo test
cargo install --path . --locked
ln -sf ~/.cargo/bin/monitor ~/.cargo/bin/system-tui
```

Done when `command -v system-tui` resolves and `system-tui` draws every panel. AGENT USAGE fills once the harness statusline writes `~/context/cache/usage.txt`.
