# Agent instructions

- Rust 2024 with `serde` and `serde_json` as the only dependencies. `make check` runs rustfmt, clippy and the tests; `make format` formats.
- Stock Herdr only, with no Herdr patch or fork: everything goes through the public socket API, plugin hooks and pane metadata tokens.
- Users install without Rust, so `prebuilt/` must match the source. After changing `src/`, `Cargo.toml` or `Cargo.lock`, rebuild every platform and restage them with `package.py`; `build.sh` refuses a stale prebuilt.
- Never play a cue on top of Herdr's own sound. The watcher refuses to start until the user says native sound is off.
- Try behavior changes against a real Herdr server with real agents, in a real Kitty window, not only in the tests.
