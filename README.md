# herdr-morse

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![CI](https://github.com/moltinginstar/herdr-morse/actions/workflows/ci.yaml/badge.svg)](https://github.com/moltinginstar/herdr-morse/actions/workflows/ci.yaml)

herdr-morse gives each of your [Herdr](https://herdr.dev) agents a letter and taps it in Morse code before the agent's sounds. When something beeps, you know who it was without looking: `•−` and then the done chime means agent A finished; `−•••` and then the request chime means agent B needs you.

Letters follow the sidebar from top to bottom (A, B, C, …, Z, 0–9, AA, …), and the sidebar shows each agent's code next to its status dot. Agents on your other machines tap on a different note, so you can also tell which machine it was by ear.

## Requirements

- Herdr 0.9.5 or newer, on macOS or Linux
- A sound player: `afplay` on macOS (built in); `paplay`, `pw-play`, `aplay` or `ffplay` on Linux

Each release ships ready-made helpers for macOS (Apple silicon and Intel) and Linux (arm64 and x86_64), and installing downloads the one for your computer. Anywhere else, or when the code you install has changed since the last release, it builds from source, which needs Rust 1.89 or newer.

## Installation

```bash
herdr plugin install moltinginstar/herdr-morse
herdr plugin action invoke herdr.morse.setup
```

`setup` saves a backup of your Herdr config and then makes two changes to it:

- It turns off Herdr's own sounds (`[ui.sound] enabled = false`), so you never hear a sound twice. herdr-morse plays the same sounds.
- It adds the code to the sidebar, right after the status dot: `["state_icon", "$morse", "machine", "workspace", "tab"]`.

Then choose "reload config" in the Herdr menu. Morse starts with the next agent change, and again whenever the Herdr server starts.

If your config is read-only, for example because a Nix module generates it, `setup` leaves it alone, tells you the two changes to make where it's defined, and saves an edited copy for reference. If it's a link, `setup` edits the file it points to.

If nothing happens:

```bash
herdr plugin action invoke herdr.morse.doctor
```

## Configuration

Settings live in `morse.json` in the plugin's config folder (normally `~/.config/herdr/plugins/config/herdr.morse/morse.json`), which `setup` creates. Changes apply within a second.

```json
{
  "native_sound_disabled": true,
  "autostart": true,
  "mode": "position",
  "sidebar": "code",
  "mute_agents": ["droid"]
}
```

| Setting                 | Description                                                                                                              |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `native_sound_disabled` | Your promise that Herdr's own sounds are off. Morse plays nothing without it; `setup` sets it                            |
| `autostart`             | Start with the Herdr server and with the first agent (default: off; `setup` turns it on)                                 |
| `mode`                  | `position`: letters follow the sidebar from top to bottom. `identity`: each agent keeps its letter (default: `position`) |
| `sidebar`               | `code` shows dots and dashes (`•−`); `letter` shows the letter (`A`) (default: `code`)                                   |
| `suppress_focused_done` | Skip Done when you watched the agent finish, like Herdr does (default: `true`)                                           |
| `mute_agents`           | Agent types that never make a sound (default: `["droid"]`)                                                               |
| `done_cue`              | Your own sound file for Done (path relative to `morse.json`)                                                             |
| `request_cue`           | Your own sound file for Request                                                                                          |
| `global_cue`            | One sound file for both, unless the two above are set                                                                    |
| `audio`                 | `false` labels agents but plays nothing (default: `true`)                                                                |
| `remote_machines`       | Label and play the agents on your saved remote machines (default: `true`)                                                |
| `machines_file`         | A machines list to use instead of Herdr's own                                                                            |

Herdr's rules for when a sound plays still apply: Request always plays, and Done plays unless you were looking at the agent's tab, in a focused terminal, when it finished.

In `identity` mode an agent keeps its letter for as long as it lives, even when an agent above it closes, so the letters can read out of order. A resumed Claude session gets its old letter back.

## Remote machines

Agents on the machines in your Herdr machines list get letters too, and their cues play here, on the computer you're sitting at. Each machine numbers its own agents, so your laptop and a remote can both have an A; the sidebar's machine column tells them apart, and so does the note.

| Machine                   | Note                                  |
| ------------------------- | ------------------------------------- |
| This computer             | C5                                    |
| 1st in your machines list | E5                                    |
| 2nd                       | G5                                    |
| 3rd                       | C6                                    |
| 4th                       | E6                                    |
| 5th                       | G6                                    |
| 6th and later             | the notes in between, never repeating |

Positions count disabled machines, so turning one off never changes another's note; reordering the list does. `status` lists every machine's note.

The remote doesn't need herdr-morse. If it doesn't have it, this computer writes the letters there itself. If it does, it labels its own agents and this computer follows along. In that case, turn its speakers off unless you sit at it:

```json
{ "native_sound_disabled": true, "autostart": true, "audio": false }
```

Morse reaches each machine through the SSH connection Herdr already has open, so a machine that asks for a password works once Herdr is logged in. Without that connection it uses your normal `ssh`, and it reconnects by itself.

## Running it by hand

```bash
herdr plugin action invoke herdr.morse.status
herdr plugin action invoke herdr.morse.stop      # stays stopped until you start it or the server restarts
herdr plugin action invoke herdr.morse.restart
herdr plugin action invoke herdr.morse.watch
```

## Caveats

- **Sound plays on every computer running Morse.** Herdr's own sounds follow the screen you're using; Morse plays wherever it runs. If two of your laptops list the same remote, both play its cues.
- **Letters follow Herdr's grouped order.** If you click the sidebar header to sort by priority, agents move but keep their letters. Herdr saves that choice per screen, where Morse can't see it.
- **The machine header can't show its note**, because Herdr draws that line itself. You can put it in the name instead, e.g. `herdr machine rename <id> --label "home ♪E"`.
- **Very fast changes can be missed.** If an agent asks for something and is answered before Morse reads its state, there's no sound.
- **`$morse` needs one owner.** Another plugin writing the same field would fight with it.
- **Whether you "saw" a remote agent finish is the remote's call.** With two laptops attached, the other one's focus can decide whether you hear Done.
- **A remote with Morse installed but stopped** shows no letters for about three seconds before this computer takes over.
- **After a crash, letters on a remote can linger** for up to a minute.
- **Compact and mobile sidebars** don't show the code.

Stock Herdr doesn't let a plugin add to its own sounds or to a machine's header, which is why `setup` turns Herdr's sounds off and the notes live in `status`. If Herdr ever grows those, most of these caveats go away. [`docs/internals.md`](docs/internals.md) has the details and every known limit.

## Development

```bash
make check
```

This runs rustfmt, clippy and the tests. The tests start real sound players, so turn your volume down.

To release, bump `version` in `herdr-plugin.toml` and `Cargo.toml`, merge, then push a signed tag:

```bash
git tag -s v0.2.0 -m v0.2.0 && git push origin v0.2.0
```

The release workflow builds the helpers for every platform and publishes them. `build.sh` only installs a helper built from exactly the source being installed, so a stale one is never used.

## License

This project is licensed under the [MIT License](LICENSE). The done and request sounds come from Herdr and are under the [Apache License 2.0](LICENSE-APACHE); see [`NOTICE`](NOTICE).
