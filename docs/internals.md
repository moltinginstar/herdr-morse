# How `herdr-morse` works

The detailed reference behind the [README](../README.md): protocol, lifecycle, bounds, and every known limit.

A standalone macOS and Linux plugin for **unmodified Herdr 0.9.5**. An ordinary plugin **action** runs a long-lived foreground watcher. It reads public socket JSON, adds `$morse` pane metadata, and feeds a real serialized native audio queue. No host patches, custom client-helper API, agent renames, lifecycle authority reports, detached daemons, or global configuration writes are required.

## Build and install

Install from a GitHub checkout of this plugin (Herdr installs only from GitHub `owner/repo[/subdir]` shorthand):

```bash
herdr plugin install moltinginstar/herdr-morse
herdr plugin action list --plugin herdr.morse
```

The manifest's build step runs `sh build.sh`. It downloads `herdr-morse-<platform>` (`macos-universal`, `linux-aarch64`, `linux-x86_64`) from the GitHub release `v<version>`, where the version comes from `herdr-plugin.toml`, so no Rust toolchain is needed. It installs the helper only when the release's `SOURCE.sha256` equals the hash of the current `src/`, `Cargo.toml`, and `Cargo.lock` (`sh build.sh --source-hash`) and the file matches the release's `SHA256SUMS`. Otherwise, including on other CPU architectures and for source on main that no release covers yet, it builds from source with `cargo build --release --locked` (Rust 1.89+), and it fails with an install hint when `cargo` is missing. Linux helpers are static musl binaries. macOS helpers are not Developer-ID signed or notarized; Gatekeeper doesn't check them, because files that `curl` downloads carry no quarantine flag. `HERDR_MORSE_RELEASES` overrides the download URL; CI uses it to serve a fake release from disk.

For a local checkout, build first, because `herdr plugin link` does not run the build step:

```bash
sh build.sh
herdr plugin link "$PWD"
```

Maintainers release by bumping `version` in `herdr-plugin.toml` and `Cargo.toml` and pushing a signed `vX.Y.Z` tag. `.github/workflows/release.yaml` checks the tag against both versions, builds all three platforms from that commit, and uploads them with `SHA256SUMS` and `SOURCE.sha256` to a draft release before publishing it, since release immutability locks the files on publish. Use the actual stock `herdr` binary for registration; registration changes its plugin registry, so choose an isolated environment when testing.

## Required manual setup

Disable native audio in the configuration used by **every attached Herdr client**:

```toml
[ui.sound]
enabled = false
```

The `setup` action makes this edit and the `$morse` row edit below on this machine's config, after a backup, and writes the acknowledgment into `morse.json`. A symlinked config is edited at its target, with the backup beside it. A read-only target (a Nix store file, say) is left alone: `setup` fails with the two edits spelled out and writes the proposed file next to its state. Reload/restart the relevant clients as required by Herdr. A server config alone is not proof of a local/remote client's effective audio settings. The stock API cannot inspect client-local configuration, so the watcher **refuses to start** until you acknowledge this setup. It cannot detect subsequent re-enabling.

Create `morse.json` in the plugin-owned `HERDR_PLUGIN_CONFIG_DIR` (stock injects this path into actions; normally `<Herdr config dir>/plugins/config/herdr.morse`):

```json
{ "native_sound_disabled": true, "mode": "position" }
```

This is a user acknowledgment, **not** an automatic native-sound check. Alternatively, export `HERDR_MORSE_NATIVE_SOUND_DISABLED=1` to the watcher or pass `--native-sound-disabled` when launching it directly. Environment variables set only on a later CLI invocation need not reach server-launched plugin actions; the plugin-owned config is the reliable action configuration mechanism.

Keep `"state_icon"` first and insert `"$morse"` immediately after it in your **existing first expanded Agent row**. The identifier is the first textual field, not a replacement for the leading status icon. Preserve every other token and its style. For the stock defaults:

```toml
[ui.sidebar.agents]
row_gap = 0
rows = [
  ["state_icon", "$morse", "machine", "workspace", "tab"],
  ["agent"],
]
```

Apply the same icon-then-identifier ordering to the first row of **each existing `rows_by_agent` override**; those layouts replace rather than extend the main rows. Do not replace a custom layout with the defaults above. Styled occurrences can use `{ token = "$morse" }`. The watcher never installs an agent view; on start and on `stop` it clears one left by an earlier build (`agent.view.clear` scoped to its own source).

## Actions and CLI

```bash
herdr plugin action invoke herdr.morse.doctor
herdr plugin action invoke herdr.morse.ensure-watch
herdr plugin action invoke herdr.morse.status
herdr plugin action invoke herdr.morse.stop
herdr plugin action invoke herdr.morse.restart
```

`watch` stays foreground for its entire lifetime and remains a **running ordinary plugin command** in Herdr's command log. The invoking CLI may return after the server accepts the action; the watcher process itself does not detach or spawn an orphan service. One watcher consumes one stock plugin-command slot. An optional one-shot startup hook invokes `ensure-watch`, which calls public `plugin.action.invoke` to start that ordinary `.watch` action, then exits. It never detaches a child. Enable this with `"autostart": true` in `morse.json`; default is false. Stock runs startup hooks on server startup/handoff, **not** link/enable/client attach, so the plugin also runs `ensure-watch` on every `pane.agent_detected` and `pane.agent_status_changed` event: with autostart on, the first agent that appears after linking or enabling starts the watcher, and a crashed watcher restarts on the next agent state change. Every hook is a no-op while autostart is off or a watcher already runs. An explicit `stop` writes a `<endpoint>.stopped` marker in the state directory so these event hooks do not undo it; server startup, `watch`, and `restart` clear it. `ensure-watch` uses a separate short-lived lock to coalesce invocations and checks the watcher singleton before starting a new command. It waits at most two seconds for the new watcher lock; an admission log is not proof of audio health. The hook briefly uses a second command slot, then exits; the long-running watcher uses one. Read `herdr plugin log list` for action output, or run the binary directly:

```bash
HERDR_SOCKET_PATH=/path/to/stock/socket \
  target/release/herdr-morse watch --native-sound-disabled \
  --state-dir /tmp/my-morse-private --mode position \
  --event-log /tmp/morse-events.jsonl --record-dir /tmp/morse-records
```

Use the same socket and state directory for `status`, `stop`, and `restart`. `restart` waits for cleanup, then becomes a new foreground watcher with a silent baseline. A second watcher for that state/socket is rejected by an OS file lock. `stop` requests graceful cancellation, waits up to six seconds for release, and never kills an arbitrary PID. `status` reports health, PID, mode, and reconciliation revision; an owned lock with an unreachable control socket is an error, not reported as stopped. Broken `morse.json` does not prevent `stop` or `status`.

`SIGINT`/`SIGTERM`, explicit stop, and parent-process death end the watcher and cancel/reap its owned audio. Detaching a UI does not necessarily stop it: the parent for ordinary actions is the server. It may continue making local sound without an attached UI while the registration remains enabled. Action-owned watchers validate public `plugin.list` ownership before audio and sample it every two seconds using one bounded guard worker. Confirmed disable, unlink, root, version, or running-action/platform replacement revokes the watcher and performs owned cleanup. Unknown/malformed ownership pauses audio/publication, reports degraded health, and silently baselines before resuming after validation. A direct CLI watcher without action context remains independent of the registry. Stop first when possible; polling is not instantaneous, and a disable/re-enable entirely between polls can be missed. Re-enable/relink requires a fresh start. In-place binary changes with identical public root/version/actions are not detected. Server death/handoff ends the old watcher; the new server's one-shot startup hook starts a fresh ordinary watcher if `autostart` is enabled, otherwise invoke `watch` explicitly. If a live handoff runs the new hook before the old watcher releases its lock, `ensure-watch` can find the old watcher and exit; if that old parent subsequently dies, manually invoke `ensure-watch` again. There is no durable restart supervisor. Reconnects while the parent remains alive are supported and begin with a silent baseline.

### Configuration

`morse.json` is bounded to 64 KiB and rejects unknown fields. The watcher checks `morse.json` and Herdr's `config.toml` once a second; on a change it re-executes itself in place (same PID and plugin action, labels kept), so edits such as `mode` apply without a restart. Full example:

```json
{
  "native_sound_disabled": true,
  "autostart": true,
  "mode": "position",
  "suppress_focused_done": true,
  "done_cue": "sounds/my-done.mp3",
  "request_cue": "sounds/my-request.mp3",
  "global_cue": "sounds/fallback.mp3",
  "mute_agents": ["droid"],
  "event_log": "/tmp/morse-events.jsonl",
  "record_dir": "/tmp/morse-records"
}
```

Cue, event-log, and recording paths in JSON resolve relative to that file. Diagnostic paths are optional and their parents must exist. `ensure-watch` forwards no CLI mode/path overrides into the server action: configure that action through this JSON and the plugin environment. Only `--socket` is accepted by `ensure-watch`. `mute_agents` replaces the built-in mute list (`droid` only); `[]` enables all detected agent types. Per-kind override wins over global override, then the bundled original cue. An unreadable/invalid selected override falls back to the original, not a beep. There is no automatic import of Herdr's per-agent/native sound overrides.

| Input | Meaning |
| --- | --- |
| `HERDR_SOCKET_PATH`, `--socket PATH` | Required stock Unix socket; explicit flag wins. |
| `HERDR_PLUGIN_STATE_DIR` | Runtime is its private `morse-runtime` child, because stock creates the parent with ordinary permissions. |
| `--state-dir PATH` | Exact private runtime/audio-lock directory; existing parent required. Overrides environment default. |
| No state environment | Private `herdr-morse-<uid>` under the OS temp directory. |
| `HERDR_PLUGIN_CONFIG_DIR` | Optional `morse.json` source. |
| `HERDR_MORSE_CONFIG_PATH` | Explicit config file override; missing file is an error. |
| `HERDR_PLUGIN_ROOT` | Bundled cue root; otherwise derived from the standalone target binary location. |
| `HERDR_BIN_PATH` | Reported by `doctor`; no CLI subprocess needed because transport is direct public JSON. |
| `HERDR_MORSE_MODE`, `--mode` | `position` (default: snapshot order, which is the sidebar's grouped order) or `identity`; CLI wins over environment, environment over JSON. |
| `suppress_focused_done` (JSON) | Default `true`: like native Herdr, skip the Done cue when Herdr marks the finish as seen (you were on that tab with the terminal window focused). Request cues always play. |
| `--native-sound-disabled` | Explicit acknowledgment, equivalent to environment value `1`. |
| `--done-cue`, `--request-cue`, `--global-cue` | CLI overrides; relative paths resolve against current working directory. |
| `--mute-agent NAME`, `--include-droid` | Extend mute list or remove default Droid mute. |
| `--event-log PATH` | JSONL diagnostics; no unbounded in-memory log. File rotation is caller-owned. |
| `--record-dir PATH` | Private directory containing the actual composed WAVs passed to the audio player. |

All cooperating watchers must share the same runtime directory to share the host-wide audio lock/completion ledger. Different state roots can cause duplicate cues/overlap; do not configure competing instances. Commands must use the same socket spelling and state root. The short private control socket lives under `/tmp/herdr-morse-<uid>-control/`, hashed by runtime path and endpoint, to avoid macOS's Unix socket path limit. Runtime and recording directories must be owned by this UID, mode `0700`, and not symlinks. Lock files/ledger intentionally persist; the control socket is removed on normal exit, and safely replaced only while holding the watcher lock after a crash. Metadata expires after five seconds even if cleanup is interrupted. Files are local; no new API credentials are used.

## Actual behavior and protocol

The watcher subscribes to public workspace/tab/pane topology before its first snapshot, then subscribes to `pane.agent_status_changed` **with each pane ID**. It starts draining each stream after `subscription_started`, refreshes scoped subscriptions on topology changes, and reads `session.snapshot` on a separate connection. Events are invalidations, never state replay. Events arriving during a read trigger another read, with a 60 ms coalescing interval; a periodic 500 ms read also catches late identity/title/session changes and missed invalidations. Local metadata uses per-pane two-second refresh deadlines and a five-second TTL (remote machines use longer ones; see below). Publication is a coalesced rotating queue, limited to two attempted operations or 100 ms per chunk, checked between operations. One admitted RPC (or a cleanup read/write pair) may finish beyond that chunk budget. Each RPC connection, request and response shares a 400 ms deadline; nonblocking socket I/O uses `poll` rather than resetting an independent timeout for every received byte. JSON lines are bounded to 4 MiB. Recovery from EOF, `events_lost`, invalid subscriptions, or failed reads cancels stale work, opens new subscriptions, and silently reconciles authoritative state. API sequence numbers are app-global: no per-agent contiguous `floor + 1` test is used.

The initial/reconnect snapshot never plays historical startup/request/done cues. New live instances observed later get one startup identifier in Morse code. `terminal_id` anchors continuity across moving panes; late session enrichment does not create a second instance/startup. A changed known session/agent or sequence regression retires the old lifecycle. Disappearance frees an identity slot; slot reuse does not inherit queued audio. Labels are `A..Z,0..9,AA,...` in snapshot order, which is the sidebar's grouped workspace/tab/layout order (`position`), or stable slots (`identity`). Identity slots are remembered per agent session (512 most recent) in the state directory, so a resumed Claude session keeps its label across watcher restarts.

The watcher publishes only the `morse` token and leaves sorting to Herdr. An agent view cannot sort by machine, so a letter sort would interleave machines in a multi-machine client; and the priority/grouped toggle is a per-client preference that the server-side watcher cannot read. Letters therefore follow the grouped order, and a client sorted by priority shows them out of order.

Machines are told apart by pitch instead of by unique letters (`pcm::note`). This computer plays C5; the saved machines, by their 1-based place in `endpoints.json` counting disabled entries, take E5, G5, C6, E6, G6, then the remaining C-major scale notes, then the remaining semitones up to C7, then ever-finer subdivisions of those semitones, so no two places share a pitch. Each machine numbers its own agents, so two machines can both show `A`; the row's machine column and the pitch disambiguate.

`$morse` shows the label as letters or as code (`sidebar`, `pcm::code`); a listener decodes either form (`pcm::decode`), since each machine's own setting picks how its tokens read. The note cannot appear in `$morse`: a token is written by the agent's own machine, which cannot know the viewer's list order, and the machine header has no plugin-writable field. The `status` action lists the notes instead (`remote::notes`).

### Remote letters

A remote machine's `$morse` tokens live on that machine's server, so any letter shown for a remote agent was written there. One side writes them:

- If the machine's own `herdr-morse` is enabled (`plugin.list`), it labels its agents and this computer only reads the letters it shows.
- If it isn't installed or enabled, this computer writes the letters itself, through the same bridge, in the shared mode and sidebar form.
- Enabled is not running, so this computer also takes over when an enabled machine leaves every agent unlabeled for three seconds. An unlabeled read triggers a `plugin.list` recheck at most once a second, so a disable hands over in about a third of a second.
- A writer keeps writing until it sees a foreign letter: a shown token that differs from what it last published for that pane. It then never overwrites; it steps aside at once if the machine's `herdr-morse` is enabled, otherwise after one more `plugin.list` check. Two laptops watching a machine without `herdr-morse` therefore settle on whichever wrote first.

Remote letters use a 60-second TTL refreshed every 20 seconds, since every write is an SSH round trip (35-160 ms measured) and a five-second TTL blinked with many agents. Writes go out in parallel batches of six, under OpenSSH's default ten sessions per connection; a 29-agent relabel takes about 1.6 seconds. On a clean stop the writer reads one snapshot and clears, in parallel, only the letters that still equal its own, within two seconds (27 agents cleared in 0.65 s). After a crash its letters linger up to the TTL. In `identity` mode a remote's slots are kept per machine (`remote-<id>.identity.json`).

Pane-local publication errors do not reset healthy agents or subscriptions. Failed panes retry after 2/4/8 seconds, coalescing changed labels, and status reports `metadata degraded panes=N`. An unpublished, rejected, or expired label uses a plain request/completion cue, not a possibly incorrect identifier. Startup uses only Morse code, so a startup whose label is not yet published waits for it, off the audio queue, and plays once the label is published, if that happens within five seconds of the agent's first observation. Five seconds is the local TTL: it covers a write in the same pass, a relabel that fills several two-write chunks, and one rejected write with its two-second backoff, and the engine sees each result at the next read. The waiting startup is dropped, never played plain, when the deadline passes, the agent closes or is replaced, a baseline or the native-sound guard clears the queue, or the agent's first request or finish is admitted before the label: a startup never plays after one. The event log's `stock_snapshot` reports `startup_waiting`. Publication admission is not proof of client rendering. Extreme/slow sessions may not refresh every label before its TTL; bounded work takes priority over a false visibility guarantee.

A new blocked state with a strictly newer observed `state_change_seq` yields a request. Completion requires a new non-null `completion_seq` equal to the current `state_change_seq` while current status is idle/done. Plain idle, focus/seen changes, duplicate snapshots, and startup baselines are not finishes. New agents already in blocked/completed state get startup only: a missing earlier observation cannot prove that transition. An agent that disappears and reappears between two reads can evade lifecycle detection if stock reuses all observable identity.

The adapter calls the existing engine structs directly. Its `Hello`/`Snapshot`/ `Notification` names are an **internal adapter-to-audio boundary**, not socket methods or a custom Herdr requirement. Legacy no-command stdin mode remains only for existing engine/watchdog subprocess regression tests. Public CLI commands are `watch`, `ensure-watch`, `restart`, `stop`, `status`, `doctor`, and `help`.

One audio worker owns a bounded 32-job queue, 15-second job expiry, cancellation and label/state revalidation, decode cache, and disk completion dedup. A dedicated owned watchdog holds the shared audio lock and owns the decoder and player, so native processes cannot overlap across cooperating watchers or survive loss of their watchdog input pipe. It retains the copied tested watchdog rather than replacing native playback with mocks. `herdr-morse` uses 24 kHz mono PCM, the machine's pitch, a 70 ms unit, and a one-unit (70 ms) zero-sample label/cue gap. The combined label + original cue is one WAV player operation. The player is `/usr/bin/afplay` on macOS; on Linux the first of `paplay`, `pw-play`, `aplay` or `ffplay` on `PATH`. The bundled cues are 24 kHz mono 16-bit WAVs and so need no decoder. Other cue files go through `/usr/bin/afconvert` on macOS or `ffmpeg` on Linux; without a decoder they fall back to the bundled cues, with a startup warning. Decode input must be a regular file no larger than 8 MiB; decode time is bounded to two seconds and decoded cue duration to eight seconds. Unlabeled notifications play a plain cue; successfully published labels are used for supported observed agents (maximum 16,384 agents/panes per snapshot).

## Comprehensive stock limitations

| Requirement | Actual implementation / remaining gap |
| --- | --- |
| Exact visible position | Letters follow the grouped order Herdr reports. A client sorted by priority (a per-client preference the watcher cannot read) shows them out of order, and `identity` mode keeps letters through reorders. Labels are per server, so two machines can both show `A`; the pitch and the machine column tell them apart. |
| Sidebar rendering | Requires manual `$morse` placement after `state_icon` in each expanded layout. Compact/mobile layouts omit tokens; truncation and styles can hide labels. |
| Relabeling atomicity | Snapshot, metadata updates, and client rendering have no shared transaction; reorder/close can expose transient mismatches. Audio revalidates against latest observed label, not physical rendered pixels. |
| Multiple clients/plugins | One shared token value per pane; competing writers are last-writer-wins. Cleanup compares current value to its last publication but cannot prove ownership when another writer writes the same value; reserve `$morse` exclusively. On remote machines this computer yields to any letter it did not write. |
| Exact-once transitions | Only observed current states are recoverable. Fast blocked/finish/lifecycle transitions between reads and all disconnected history can be missed. Reconnect deliberately suppresses historical audio. |
| Startup identity | Silent baseline by design. Late enrichment is not startup; entirely hidden close/reuse with identical observable identity is not distinguishable. |
| Native sound overlap | Explicit acknowledgment, **not** automatic verification of every client's config. Later native re-enabling can overlap; stop plugin before doing so. |
| Native custom sounds/mutes | Explicit plugin paths/mute list only; no automatic server/client TOML or per-agent sound-config import. |
| Lifecycle/autostart | Opt-in `ensure-watch` on server startup and on each `pane.agent_detected`/`pane.agent_status_changed`; it invokes the ordinary tracked watch action on server startup/handoff. No orphan hook. UI detach can leave audio active. Action-owned watchers stop after sampled public revocation; stop-first remains preferable. Direct CLI watchers are independent, and unchanged public fingerprints do not detect binary replacement. A crashed watcher restarts on the next agent detection or state change, not before; an explicit stop is remembered until the next start or server startup. A configuration-reload restart can briefly let a hook start a second watcher, which then exits with "watcher already running". Initial autostart baseline remains silent, including agents already present. |
| Process crashes | Watchdog pipe ownership protects native cleanup when the watchdog survives helper death; crash metadata TTL is five seconds locally and sixty on remote machines this computer labels. OS-level `SIGKILL` cannot run adapter cleanup, and completion dedup is bounded, not durable event history. |
| State configuration | Shared runtime root required for global serialization; separate roots can create duplicate watchers; socket paths are canonicalized, so symlinked aliases share one watcher. Control path hashes are local identifiers, not a security boundary against the same UID. |
| Remote | The watcher also reads every enabled machine in Herdr's saved machines list (`endpoints.json`, or `machines_file`) and plays those agents' cues on this computer, using the letter each remote shows. Each request runs the remote's own `herdr remote-api-bridge` over SSH: through Herdr's shared ControlMaster (`/tmp/hssh-<euid>/…`) when it is up, so password and keyboard-interactive logins work once Herdr has authenticated; otherwise through a private non-interactive master of its own. No port or socket forwarding is used, because `-L` through a mux client would attach the forward to Herdr's master and outlive the watcher. A remote's cues play on the remote's pitch (see above). The remote should set `"audio": false` if nobody sits at it, or its own speakers play too. Seen/unseen for remote finishes is that server's verdict, which follows its foreground client, so with two laptops attached the other laptop's focus can decide. A remote without the plugin, or with it disabled or stopped, is labeled by this computer (see Remote letters); a stopped-but-enabled one is unlabeled for about three seconds first. |
| Platform | macOS and Linux. No Windows support: the helper uses Unix sockets, Unix file locks, and Unix process control. |
| Cue provenance | Original byte-identical upstream MP3s plus WAV conversions of them, covered by repository Apache-2.0 baseline with NOTICE; recording provenance not independently audited. Explicit user files supported. |
| Resource bounds | 4 MiB JSON line, 16,384 panes/agents, 32 jobs, 15-second jobs, 8 MiB input/8-second decoded cue. Large snapshots/slow sockets can time out; bounded rotating metadata publication can degrade/expire labels and drop a startup whose label is not published within five seconds. Queue overflow/expiry intentionally drops cues; cancellation has a final-check/native-start observation window. Heavy native-device contention can consume the PCM-duration-plus-five-second playback budget (PulseAudio alone takes about two seconds to drain). A successful watchdog completion can race the helper timeout and be learned later through ledger dedup, so logs can show cancellation followed by duplicate instead of a direct play-end receipt. |
| Cleanup | Stop cancels audio before clearing tokens. Explicit token cleanup has a two-second budget plus current bounded RPC, with TTL fallback; stop reports an error rather than killing a PID if lock release exceeds six seconds. |
| Physical audio | Actual PCM/native player must be verified separately; recorded nonzero samples and player success do not prove speaker audibility when system volume is muted. |

## Audio ownership failure and recovery

The watchdog creates `audio-native-active.json` under the shared runtime root before starting any native operation. Normal cleanup reaps the child before removing this marker and releasing the audio lock. If the watchdog itself dies, the marker remains: every cooperating helper refuses further playback, including new processes after a restart. The surviving helper also latches failed cleanup and stops its audio worker. This deliberately fails closed rather than risking overlapping an orphan player.

A killed watchdog cannot reap its native child; that child may finish naturally. This is different from helper death with a surviving watchdog, which reaps the child before another helper can play. Recovery is manual: stop all cooperating watchers, verify the exact owned native processes in their event logs have exited (or terminate only those verified owned processes), then remove only the stale `audio-native-active.json` and restart. Never remove the marker merely because a PID or lock disappeared; a marker without a live child can be a conservative false positive after a crash between marker creation and spawn. Keep the shared runtime root consistent across all cooperating helpers.

## Validation

Tested against the byte-identical installed stock Herdr 0.9.5 on macOS `arm64`, not a rebuilt host. Actual isolated registry linking, ordinary action execution, normal-profile Kitty and Claude Code 2.1.301 startup→AskUserQuestion→Blocked→Enter answer→new completion sequences were exercised with two agents and an observer. Recorded startup/request/done PCM was nonzero and native player exits succeeded without overlapping playback intervals. Physical speaker audibility was not tested: shared output remained muted at volume zero.

Actual tab reorder, silent restart, explicit stop/token cleanup, duplicate watcher exclusion, identity mode reorder, and real third-agent close/label reuse were exercised. Compact rail and narrow mobile main layouts visibly omit the custom identifiers. Socket fixtures cover subscription loss recovery; no real stock history overflow was forced. Remote playback was tested against a Herdr server in a Debian container reached over SSH: request and done cues played locally with the remote's letters, a finish on the remote's active tab was skipped as seen, and cues resumed after the connection was killed. A password-only remote (keys refused) was reached through Herdr's own master after `herdr machine reconnect`, and its request cue played locally. Remote labeling was tested against the same container: disabling its `herdr-morse` handed the letters to this computer after about 0.3 s of blank, re-enabling handed them back in one flip, a stopped-but-enabled remote was taken over after about four seconds, 30 remote agents kept their letters for 80 s with no blink, and a stop cleared every letter this computer wrote. Two laptops on one remote without `herdr-morse` were covered by unit tests only. These scoped results are not guarantees for every client layout, crash or scale boundary.

Linux was tested on Debian bookworm `arm64` in a container against the stock `herdr-linux-aarch64` 0.9.5 release binary, with PulseAudio and a null sink recorded by `parec`, as a non-root user. `build.sh` installed a committed helper with no `cargo` on `PATH` and refused a stale one (before helpers moved to GitHub releases; CI now checks the release path). The `pane.agent_detected` hook autostarted the watcher; two self-reported agents got `A` and `B`; request and done cues played through `paplay` straight from the bundled WAVs and the recording was nonzero. A watcher killed with `SIGKILL` was restarted by `pane.agent_status_changed`; after an explicit stop, status changes did not restart it; an explicit `watch` did. The full test suite also passes on Linux (run under `docker --init` so orphaned players are reaped). `x86_64` Linux and the Intel slice of the macOS helper were built but not run live. macOS crash recovery, WAV built-ins, and stop persistence were rechecked with real Claude agents.

Run the standalone package checks with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --locked -- --test-threads=1`. Serial test cases avoid unrelated cases competing for the shared audio device; individual multi-helper concurrency tests still exercise lock handoff. The native process tests require a WAV player (and, for decoder tests, `afconvert` or `ffmpeg`) and may start actual players. They are regression tests, not substitutes for the separate real-stock acceptance run. Bundled originals: see `NOTICE` and Apache-2.0 `LICENSE`.
