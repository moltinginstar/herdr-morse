# herdr-morse

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![CI](https://github.com/moltinginstar/herdr-morse/actions/workflows/ci.yml/badge.svg)](https://github.com/moltinginstar/herdr-morse/actions/workflows/ci.yml)

herdr-morse gives each of your [Herdr](https://herdr.dev) agents a letter, shows it in the sidebar, and taps that letter in Morse code before the agent's sounds. When something beeps, you know which agent it was without looking: `·−` and then the done chime means agent A finished, `−···` and then the request chime means agent B needs you.

Letters follow the sidebar from top to bottom (A, B, C, …, Z, 0–9, AA, …), so the first agent you see is always A.

## Requirements

- Herdr 0.9.5 or newer, on macOS or Linux
- A sound player: `afplay` on macOS (built in); `paplay`, `pw-play`, `aplay` or `ffplay` on Linux

Ready-made helpers are included for macOS (Apple silicon and Intel) and Linux (arm64 and x86_64), so you don't need Rust. On any other system it builds from source, which needs Rust 1.89 or newer.

## Installation

```bash
herdr plugin install moltinginstar/herdr-morse
herdr plugin action invoke herdr.morse.setup
```

`setup` makes two changes to this computer's Herdr config, after saving a backup next to it:

- It turns off Herdr's own sounds (`[ui.sound] enabled = false`), so you never hear a sound twice.
- It adds the letter to the sidebar, right after the status dot: `["state_icon", "$morse", "machine", "workspace", "tab"]`.

Then choose "reload config" in the Herdr menu. Morse starts with the next agent change, and starts again by itself whenever the Herdr server does.

If your config is a symlink, for example one managed by home-manager, `setup` won't touch it. It saves the edited file in the plugin's state folder and tells you where, so you can make the same change where the config really lives. To check your setup at any time:

```bash
herdr plugin action invoke herdr.morse.doctor
```

## Using it

You don't need to do anything once it's running. Herdr's own rules for sounds still apply:

- **Request** (the agent is waiting for you) always plays.
- **Done** plays unless you already saw the agent finish: you were on its tab and the terminal window was focused. In a different tab, or in another app, you hear it.

Other actions: `status`, `stop` (stays stopped until you start it again or the Herdr server restarts), `restart` and `watch`, all as `herdr plugin action invoke herdr.morse.<action>`.

## Configuration

Settings live in `morse.json` in the plugin's config folder (normally `~/.config/herdr/plugins/config/herdr.morse/morse.json`). `setup` creates it. Changes apply within a second, without a restart.

```json
{
  "native_sound_disabled": true,
  "autostart": true,
  "mode": "auto",
  "mute_agents": ["droid"]
}
```

| Setting                 | Description                                                                                                                   |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `native_sound_disabled` | Your promise that Herdr's own sounds are off. Morse won't play anything without it. `setup` sets it.                          |
| `autostart`             | Start Morse with the Herdr server and with the first agent (default: off; `setup` turns it on)                                |
| `mode`                  | How letters are ordered: `auto` follows Herdr's sidebar sort setting, `grouped`, `priority` or `identity` (default: `auto`)   |
| `suppress_focused_done` | Skip Done when you saw the agent finish, like Herdr does (default: `true`)                                                   |
| `mute_agents`           | Agent types that never make a sound (default: `["droid"]`; `[]` mutes none)                                                   |
| `done_cue`              | Your own sound file for Done (path relative to `morse.json`)                                                                  |
| `request_cue`           | Your own sound file for Request                                                                                               |
| `global_cue`            | One sound file for both, unless the two above are set                                                                         |
| `first_letter`          | Where the letters start, e.g. `"K"`. Use it on a remote machine so its letters don't clash with yours (default: `"A"`)        |
| `audio`                 | `false` shows letters but plays nothing. Use it on a remote machine you only reach over SSH (default: `true`)                |
| `remote_machines`       | Play the cues of agents on your saved remote machines on this computer (default: `true`)                                      |
| `machines_file`         | A different machines list to use instead of Herdr's own                                                                       |

In `identity` mode an agent keeps its letter for as long as it lives, even when the sidebar reorders; a resumed Claude session gets its old letter back.

## Remote machines

If you work on agents on other computers through Herdr's machines list, their cues play here, on the computer you're sitting at, with the letter that machine shows.

To set it up, install herdr-morse on the remote machine too and give it its own letters and no speakers. Its `morse.json`:

```json
{ "native_sound_disabled": true, "autostart": true, "first_letter": "K", "audio": false }
```

This computer connects to each enabled machine with your normal `ssh` and reconnects by itself if the connection drops. The connection must not ask for a password (use an SSH key or agent), and the remote's SSH server must allow socket forwarding, which is on by default.

## Caveats

- **Other computers' sound settings.** Morse can only check this computer's config. If a second computer attached to the same Herdr still has Herdr's own sounds on, that computer hears both.
- **Click-to-sort is off while Morse runs.** Morse sorts the sidebar so the letters always read top to bottom; the header then says `morse grouped` (or your mode), and clicking it does nothing. `stop` gives the sidebar back.
- **Very fast changes can be missed.** Morse reads an agent's state when Herdr says it changed, and a remote machine's twice a second. If an agent asks for something and is answered before the next read, there is no sound.
- **One owner for `$morse`.** If another plugin or script writes the same sidebar field, the two keep overwriting each other and the letter can be wrong.
- **Letters are per machine.** Without `first_letter`, a remote machine starts at A too, so two agents can both be A.
- **Two computers on one remote.** Whether you "saw" a remote agent finish is the remote's call, and it judges by whichever computer it thinks is in front. If two laptops are attached, the other one's focus can decide whether you hear Done.
- **Remote machines without herdr-morse** still play their cues here, but with no letter in front.
- **Compact and mobile sidebars** don't show the letter, though they keep the same order.
- The ready-made helpers are not signed by Apple. Delete `prebuilt/` before installing to build your own instead.

[`docs/internals.md`](docs/internals.md) covers how it works in detail, with every known limit.

## Development

```bash
make check
```

This runs rustfmt, clippy and the tests. The tests start real sound players, so turn your volume down. After changing the source, rebuild the helpers for every platform and stage them together:

```bash
python3 package.py macos-universal=PATH linux-aarch64=PATH linux-x86_64=PATH
```

`build.sh` won't install a helper that doesn't match the source, so a stale one is never used.

## License

This project is licensed under the [MIT License](LICENSE). The done and request sounds come from Herdr and are under the [Apache License 2.0](LICENSE-APACHE); see [`NOTICE`](NOTICE).
