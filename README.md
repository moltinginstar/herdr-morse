# `herdr-morse`

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE) [![CI](https://github.com/moltinginstar/herdr-morse/actions/workflows/ci.yaml/badge.svg)](https://github.com/moltinginstar/herdr-morse/actions/workflows/ci.yaml)

`herdr-morse` gives each of your [Herdr](https://herdr.dev) agents a unique call sign so you can tell them apart by ear.

Here's how it works:

1. Agents are labeled in sidebar order (A–Z, then 0–9, then AA, AB, etc.)
2. At startup and before each notification, they identify themselves using Morse code
3. Each connected machine is assigned a distinct pitch from a C major chord, starting at C5 locally, then E5, G5, C6, and so on for remotes

<https://github.com/user-attachments/assets/ff6d3309-8cab-44da-bbef-82a166fab231>

## Requirements

- [Herdr](https://herdr.dev) 0.9.5 or newer, on macOS or Linux
- On Linux, one of `paplay`, `pw-play`, `aplay`, or `ffplay` (macOS has `afplay` built in)

Installing downloads a prebuilt helper for macOS or Linux (`arm64` or `x86_64`). Anywhere else, or if you install a commit newer than the latest release, it builds the helper from source, which needs [Rust](https://rustup.rs) 1.89 or newer.

## Installation

```bash
herdr plugin install moltinginstar/herdr-morse
herdr plugin action invoke herdr.morse.setup
```

`setup` backs up your Herdr config and makes two changes to it. It turns off Herdr's own sounds, so you never hear a chime twice (`herdr-morse` plays the same ones after the code). And it adds the code to the sidebar, right after the status dot:

```toml
[ui.sound]
enabled = false

[ui.sidebar.agents]
rows = [
  ["state_icon", "$morse", "machine", "workspace", "tab"],
  ["agent"],
]
```

If you already have your own rows, `setup` keeps them and adds `"$morse"` after the status dot in each layout.

Then choose "reload config" in the Herdr menu. `herdr-morse` starts with the next agent change, and with Herdr from then on.

If your config is readonly, e.g., because Nix generates it, `setup` leaves it alone, tells you what to change where it's defined, and saves an edited copy for reference. If it's a symlink, `setup` edits the file it points to.

If nothing happens:

```bash
herdr plugin action invoke herdr.morse.doctor
```

## Configuration

Settings live in `~/.config/herdr/plugins/config/herdr.morse/morse.json`, which `setup` creates. Changes apply within a second.

Here's every setting (the real file needs to be plain JSON with no comments):

```jsonc
{
  // Your promise that Herdr's own sounds are off. herdr-morse plays nothing until it's true (setup sets it)
  "native_sound_disabled": true,

  // Start with Herdr and with the first agent (default: false; setup turns it on)
  "autostart": true,

  // "position": letters follow the sidebar from top to bottom
  // "identity": each agent keeps its letter for as long as it runs, even if that leaves gaps
  // (default: "position")
  "mode": "position",

  // "code" shows •− in the sidebar, "letter" shows A (default: "code")
  "sidebar": "code",

  // Skip Done if you were looking at the agent when it finished, like Herdr does.
  // Request always plays (default: true)
  "suppress_focused_done": true,

  // Agent types that never make a sound (default: ["droid"])
  "mute_agents": ["droid"],

  // Your own sound files, relative to morse.json (default: null, which means Herdr's chimes)
  // global_cue is used for both unless the other two are set
  "done_cue": null,
  "request_cue": null,
  "global_cue": null,

  // false shows letters but plays nothing (default: true)
  "audio": true,

  // Assign letters and play notifications for remote agents too (default: true)
  "remote_machines": true,

  // A machines list to use instead of Herdr's (default: null)
  "machines_file": null,

  // Write diagnostic events to a JSONL file (default: null, disabled)
  "event_log": null,

  // Save the played sounds as WAV files in this directory (default: null, disabled)
  "record_dir": null,
}
```

In `identity` mode, a resumed Claude session gets its old letter back.

## Remote machines

Agents on the machines in your Herdr machines list get letters too, and their cues play on the computer you're sitting at. Each machine numbers its own agents, so your laptop and a remote can both have an A. The sidebar's machine column tells them apart, and so does the pitch:

| Machine                   | Note                                  |
| ------------------------- | ------------------------------------- |
| This computer             | C5                                    |
| 1st in your machines list | E5                                    |
| 2nd                       | G5                                    |
| 3rd                       | C6                                    |
| 4th                       | E6                                    |
| 5th                       | G6                                    |
| 6th and later             | The notes in between, never repeating |

Disabled machines keep their place, so turning one off never changes another's note. Reordering the list does. `status` lists every machine's note.

Remote machines don't need `herdr-morse`; your computer can add the letters itself. If the plugin is installed on a remote, that remote assigns letters locally and your computer follows along. Unless you also use the remote directly, give it this `morse.json` so it stays quiet:

```json
{
  "native_sound_disabled": true,
  "autostart": true,
  "audio": false
}
```

`herdr-morse` reaches each machine through the SSH connection Herdr already has open, so machines that ask for a password work once Herdr is logged in. Without that connection, it uses your normal `ssh` and reconnects on its own.

## Running it by hand

```bash
herdr plugin action invoke herdr.morse.status
herdr plugin action invoke herdr.morse.stop      # until you start it again or Herdr restarts
herdr plugin action invoke herdr.morse.restart
herdr plugin action invoke herdr.morse.watch
```

## Caveats

- Herdr's own sounds play on the screen you're using, but `herdr-morse` plays wherever it runs. If two of your laptops list the same remote, both play its cues, and either one's focus can decide whether you hear Done.
- Letters follow Herdr's grouped order. If you click the sidebar header to sort by priority, agents move but keep their letters, because Herdr keeps that choice where plugins can't see it.
- If an agent asks for something and gets an answer before `herdr-morse` notices, there's no sound.
- If `herdr-morse` is installed on a remote but stopped, that remote's agents go without letters for about three seconds before your computer takes over. If it crashes, its letters can linger there for up to a minute.
- The compact and mobile sidebars don't show the code.

Herdr doesn't let plugins add to its own sounds or to a machine's header, which is why `setup` turns Herdr's sounds off and the notes live in `status`. If it ever does, most of these go away. [`docs/internals.md`](docs/internals.md) has the details.

## Development

```bash
make check
```

This runs `rustfmt`, `clippy`, and the tests. The tests play real sounds so you may want to turn your volume down.

## License

This project is licensed under the [MIT License](LICENSE). The done and request sounds come from Herdr and are under the [Apache License 2.0](LICENSE-APACHE); see [`NOTICE`](NOTICE).
