# Agent instructions

- Rust 2024 with `serde` and `serde_json` as the only dependencies. `make check` runs rustfmt, clippy and the tests; `make format` formats.
- Stock Herdr only, with no Herdr patch or fork: everything goes through the public socket API, plugin hooks and pane metadata tokens.
- Users install without Rust by downloading the helper from the GitHub release for the manifest's version; `build.sh` uses it only when the release's `SOURCE.sha256` matches `src/`, `Cargo.toml` and `Cargo.lock`, and builds with cargo otherwise. After a change to those files lands on main, bump the version in `herdr-plugin.toml` and `Cargo.toml`, tag it with a signed `vX.Y.Z`, and push both at once with `git push --atomic origin main vX.Y.Z`; `.github/workflows/release.yaml` builds and publishes every platform. Never commit binaries.
- Never play a cue on top of Herdr's own sound. The watcher refuses to start until the user says native sound is off.
- Try behavior changes against a real Herdr server with real agents, in a real Kitty window, not only in the tests.
