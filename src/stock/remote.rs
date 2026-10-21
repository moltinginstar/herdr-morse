//! Cues for agents on saved SSH machines, played where you sit.
//!
//! Native Herdr plays a remote agent's sound on the client that views it.
//! A plugin runs on the server instead, so the laptop's watcher reaches each
//! enabled machine in the client's saved list and reads its API like the
//! local one. Requests travel through Herdr's own `remote-api-bridge`, over the
//! SSH connection Herdr already logged in with when there is one.
//!
//! Each machine has one writer for its letters, so they never fight: a
//! machine that runs Morse labels its own agents and this side only reads
//! them; for one that doesn't, this side writes them. Installed is not
//! running, so this side also writes when the machine's Morse leaves its
//! agents unlabeled for a while, and steps aside as soon as a letter it
//! didn't write appears.

use super::{Metadata, Options, Reconciler, Watch, rpc_within};
use crate::{PlayerTask, Trace, audio, engine, pcm};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RESCAN: Duration = Duration::from_secs(5);
const CONNECT: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// One request starts an SSH session and a remote process, which a slow link
/// can stretch well past the local API's budget.
const REMOTE_RPC: Duration = Duration::from_secs(5);
/// Letters written on a machine live this long and are rewritten a third of
/// the way in. Each write costs an SSH round trip, so a short life makes
/// letters blink once a machine has more agents than fit in one.
const REMOTE_TTL: Duration = Duration::from_secs(60);
const REMOTE_REFRESH: Duration = Duration::from_secs(20);
/// How long a machine whose Morse is installed may leave its agents
/// unlabeled before this side writes their letters itself. Its own Morse
/// labels a new agent within a second.
const UNLABELED_GRACE: Duration = Duration::from_secs(3);
/// The soonest to ask a machine again whether it runs Morse after a letter
/// this side didn't write appears; another computer writing too would
/// otherwise ask on every read.
const RECHECK: Duration = Duration::from_secs(1);

unsafe extern "C" {
    fn getuid() -> u32;
    fn geteuid() -> u32;
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct Machine {
    id: String,
    label: String,
    target: String,
    session: String,
    enabled: bool,
    /// Place in the saved list, counting disabled machines, from 1; it picks
    /// the pitch, so enabling one machine never changes another's.
    #[serde(skip)]
    position: usize,
}

#[derive(Deserialize)]
struct Endpoints {
    #[serde(default)]
    ssh: Vec<Machine>,
}

fn endpoints_path(opts: &Options) -> Option<PathBuf> {
    opts.machines_file.clone().or_else(|| {
        super::env_path("XDG_STATE_HOME")
            .or_else(|| super::env_path("HOME").map(|h| h.join(".local/state")))
            .map(|d| d.join("herdr/client/endpoints.json"))
    })
}

fn machines(path: &Path) -> Vec<Machine> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Endpoints>(&bytes).ok())
        .map(|e| {
            e.ssh
                .into_iter()
                .zip(1..)
                .map(|(m, position)| Machine { position, ..m })
                .filter(|m| m.enabled)
                .collect()
        })
        .unwrap_or_default()
}

/// Which note each machine plays, for `status`: this computer first, then
/// every saved machine in list order.
pub(super) fn notes(opts: &Options) -> Value {
    let all = endpoints_path(opts)
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Endpoints>(&bytes).ok())
        .map(|e| e.ssh)
        .unwrap_or_default();
    let mut notes = vec![json!({"machine":"this computer","note":pcm::note_name(0)})];
    for (machine, position) in all.iter().zip(1..) {
        notes.push(json!({"machine":machine.label,"note":pcm::note_name(position),"enabled":machine.enabled}));
    }
    json!(notes)
}

/// Short, private socket paths: Unix socket paths top out near 104 bytes.
fn local_dir() -> Result<PathBuf, String> {
    let dir = PathBuf::from(format!("/tmp/herdr-morse-{}", unsafe { getuid() }));
    audio::private_dir(&dir)?;
    Ok(dir)
}
fn short_id(machine: &Machine) -> String {
    machine
        .id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect()
}
fn local_socket(machine: &Machine) -> Result<PathBuf, String> {
    Ok(local_dir()?.join(format!("{}.sock", short_id(machine))))
}

/// Options go before `--`: anything after the target is the remote command.
fn ssh(target: &str, options: &[&str]) -> Command {
    let mut command = Command::new("ssh");
    command
        .args(options)
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=4",
            "--",
            target,
        ])
        .stdin(Stdio::null());
    command
}

fn wait_with_deadline(
    child: &mut Child,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<bool, String> {
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The socket Herdr shares its logged-in SSH connection through, as
/// `shared_ssh_control_path` in Herdr's platform/unix_common.rs names it.
fn herdr_control_path(namespace: &Path, target: &str) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let namespace = if namespace.is_absolute() {
        namespace.to_owned()
    } else {
        std::env::current_dir().ok()?.join(namespace)
    };
    let mut bytes = namespace.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(target.as_bytes());
    let hash: String = sha256(&bytes)[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(format!("/tmp/hssh-{}/{hash}-%C", unsafe { geteuid() }))
}

/// Ride Herdr's connection when it has one, so a machine you log in to with
/// a password works without a key. Never become that connection's master:
/// a master we own would die with us and take Herdr's sessions along.
/// Without it, keep a short-lived connection of our own, which needs a key.
fn mux_options(machine: &Machine, stop: &AtomicBool) -> Result<Vec<String>, String> {
    if let Some(path) = herdr_control_path(&super::herdr_config_path(), &machine.target) {
        let shared = format!("ControlPath={path}");
        let alive = ssh(&machine.target, &["-O", "check", "-o", &shared])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ssh: {e}"))
            .and_then(|mut child| wait_with_deadline(&mut child, Instant::now() + CONNECT, stop))
            .unwrap_or(false);
        if alive {
            return Ok(vec![
                "-o".into(),
                shared,
                "-o".into(),
                "ControlMaster=no".into(),
            ]);
        }
    }
    let own = local_dir()?.join(format!("{}-%C", short_id(machine)));
    Ok([
        format!("ControlPath={}", own.display()),
        "ControlMaster=auto".into(),
        "ControlPersist=60".into(),
    ]
    .into_iter()
    .flat_map(|o| ["-o".to_string(), o])
    .collect())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Login shells may print before the command runs; the bridge's bytes start
/// after this line.
const READY: &str = "herdr-morse-bridge-ready";

/// The remote Herdr that can bridge its API, searched where Herdr looks.
fn executable(machine: &Machine, mux: &[&str], stop: &AtomicBool) -> Result<String, String> {
    let script = r#"for c in "$(command -v herdr 2>/dev/null)" "$HOME/.local/bin/herdr" /opt/homebrew/bin/herdr /usr/local/bin/herdr /home/linuxbrew/.linuxbrew/bin/herdr "$HOME/.nix-profile/bin/herdr" "/etc/profiles/per-user/$USER/bin/herdr" /run/current-system/sw/bin/herdr; do
case "$c" in */mise/shims/herdr) continue ;; /*) ;; *) continue ;; esac
[ -x "$c" ] || continue
if [ "$("$c" remote-api-bridge --check </dev/null 2>/dev/null)" = herdr-api-bridge-v1 ]; then printf '\n%s\n' "$c"; exit 0; fi
done
echo 'no Herdr with remote-api-bridge on this machine' >&2
exit 2"#;
    let mut child = ssh(&machine.target, mux)
        .arg(format!("/bin/sh -c {}", shell_quote(script)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
    let ok = wait_with_deadline(&mut child, Instant::now() + CONNECT, stop)?;
    let mut out = String::new();
    let mut err = String::new();
    use std::io::Read;
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut err);
    }
    match out.lines().last() {
        Some(path) if ok && path.starts_with('/') => Ok(path.to_string()),
        _ => Err(format!("ssh {}: {}", machine.target, err.trim())),
    }
}

fn bridge_command(executable: &str, session: &str) -> String {
    let session = if session == "default" {
        String::new()
    } else {
        format!(" --session {}", shell_quote(session))
    };
    let script = format!(
        "printf '\\n%s\\n' {READY}; exec {}{session} remote-api-bridge",
        shell_quote(executable)
    );
    format!("/bin/sh -c {}", shell_quote(&script))
}

/// A local socket that reaches the machine's API: each connection runs
/// Herdr's own `remote-api-bridge` over SSH, so no socket forwarding is
/// needed and nothing outlives the connection.
struct Bridge {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}
impl Bridge {
    fn open(machine: &Machine, stop: &AtomicBool) -> Result<Self, String> {
        let mux = mux_options(machine, stop)?;
        let options: Vec<&str> = mux.iter().map(String::as_str).collect();
        let command = bridge_command(&executable(machine, &options, stop)?, &machine.session);
        let socket = local_socket(machine)?;
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let done = Arc::new(AtomicBool::new(false));
        let (flag, target) = (done.clone(), machine.target.clone());
        let accept = std::thread::Builder::new()
            .name("morse-bridge".into())
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let (target, mux, command) =
                                (target.clone(), mux.clone(), command.clone());
                            let _ = std::thread::Builder::new()
                                .name("morse-bridge-conn".into())
                                .spawn(move || carry(conn, &target, &mux, &command));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => return,
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            socket,
            stop: done,
            accept: Some(accept),
        })
    }
    fn exited(&self) -> bool {
        self.accept.as_ref().is_none_or(JoinHandle::is_finished)
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Copies one API connection through one SSH session in both directions.
fn carry(conn: UnixStream, target: &str, mux: &[String], command: &str) {
    use std::io::{BufRead, BufReader, Write};
    let _ = conn.set_nonblocking(false);
    let options: Vec<&str> = mux.iter().map(String::as_str).collect();
    let Ok(mut child) = ssh(target, &options)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let (Some(mut stdin), Some(stdout), Ok(mut up)) =
        (child.stdin.take(), child.stdout.take(), conn.try_clone())
    else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let sender = std::thread::spawn(move || {
        let _ = std::io::copy(&mut up, &mut stdin);
    });
    let mut down = BufReader::new(stdout);
    let mut line = String::new();
    let mut ready = false;
    while down.read_line(&mut line).is_ok_and(|n| n > 0) {
        if line.trim_end() == READY {
            ready = true;
            break;
        }
        line.clear();
    }
    if ready {
        let mut conn = &conn;
        let _ = std::io::copy(&mut down, &mut conn);
        let _ = conn.flush();
    }
    let _ = conn.shutdown(std::net::Shutdown::Both);
    let _ = child.kill();
    let _ = child.wait();
    let _ = sender.join();
}

/// SHA-256 (FIPS 180-4), only to find Herdr's shared SSH socket.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for (k, w) in K.iter().zip(w) {
            let t1 = hh
                .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(*k)
                .wrapping_add(w);
            let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                .wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 32];
    for (bytes, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Whether the machine runs its own Morse, which then picks its letters. A
/// Herdr too old to list plugins can't run it.
fn runs_morse(socket: &Path) -> Result<bool, String> {
    match rpc_within(
        socket,
        "plugin.list",
        json!({"plugin_id":"herdr.morse"}),
        REMOTE_RPC,
    ) {
        Ok(result) => Ok(result["plugins"]
            .as_array()
            .ok_or("invalid plugin.list")?
            .iter()
            .any(|p| p["plugin_id"] == "herdr.morse" && p["enabled"] == true)),
        Err(e) if e.starts_with("Herdr API:") => Ok(false),
        Err(e) => Err(e),
    }
}

/// Turns one machine's snapshots into cues, and into its letters when this
/// side writes them.
struct Labeler {
    reconciler: Reconciler,
    metadata: Metadata,
    /// The machine's own Morse writes the letters; only read them.
    listen: bool,
    baseline: bool,
    announced: bool,
}
impl Labeler {
    fn new(listen: bool, identity: &Path, state: &Mutex<engine::State>) -> Self {
        let mut reconciler = if listen {
            Reconciler::new()
        } else {
            Reconciler::persistent(identity.to_owned())
        };
        reconciler.listen = listen;
        // The player drops news older than what it has seen, so keep counting.
        reconciler.revision = engine::lock(state).revision;
        Self {
            reconciler,
            metadata: Metadata {
                timeout: REMOTE_RPC,
                // OpenSSH allows 10 sessions per connection by default; Herdr
                // and the two event streams take some.
                budget: Duration::from_millis(300),
                count: 6,
                ttl: REMOTE_TTL,
                refresh: REMOTE_REFRESH,
                parallel: true,
                ..Metadata::default()
            },
            listen,
            baseline: true,
            announced: false,
        }
    }
    /// Reads the machine once.
    fn update(
        &mut self,
        watch: &mut Watch,
        socket: &Path,
        opts: &Options,
        state: &Mutex<engine::State>,
        trace: &Trace,
        stop: &AtomicBool,
    ) -> Result<Read, String> {
        let (snap, started, changed) = watch.read(socket, REMOTE_RPC)?;
        if started {
            self.baseline = true;
        }
        let read = Read {
            changed,
            foreign: !self.listen && self.metadata.foreign(&snap),
            unlabeled: !snap.agents.is_empty()
                && snap.agents.iter().all(|a| !a.tokens.contains_key("morse")),
        };
        // Hold off until it's clear who else writes, rather than overwrite them.
        if !self.listen && !read.foreign {
            let labels = snap
                .agents
                .iter()
                .zip(self.reconciler.assignments(&snap.agents, opts.mode))
                .map(|(a, (_, label))| (a.pane_id.clone(), opts.sidebar.show(&label)))
                .collect();
            self.metadata.sync(labels, &snap, Instant::now());
            self.metadata
                .pump(socket, trace, || !stop.load(Ordering::Relaxed));
        }
        self.reconciler.reconcile_labeled(
            &snap.agents,
            self.baseline,
            opts,
            state,
            trace,
            (!self.listen).then_some(&self.metadata),
        )?;
        self.baseline = false;
        Ok(read)
    }
}
struct Read {
    /// Read again right away.
    changed: bool,
    /// A letter this side didn't write is showing.
    foreign: bool,
    /// Agents are open and none has a letter.
    unlabeled: bool,
}

/// Watch one machine until told to stop, reconnecting with backoff.
fn watch_machine(machine: Machine, opts: Options, trace: Trace, stop: Arc<AtomicBool>) {
    let state = Arc::new(Mutex::new(engine::State::new(false)));
    let _ = engine::lock(&state).apply(engine::Message::Hello {
        protocol: 1,
        client_id: format!("stock-remote-{}", machine.id),
        cues: opts.cues.clone(),
        native_sound_enabled: false,
    });
    let player = audio::Audio::new(
        state.clone(),
        trace.clone(),
        opts.state.clone(),
        opts.record.clone(),
        pcm::note(machine.position),
    );
    let Ok(thread) = std::thread::Builder::new()
        .name("morse-remote-audio".into())
        .spawn(move || player.run())
    else {
        return;
    };
    let _worker = PlayerTask {
        state: state.clone(),
        thread: Some(thread),
    };
    let mut backoff = Duration::from_secs(2);
    let sleep = |d: Duration| {
        let until = Instant::now() + d;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    while !stop.load(Ordering::Relaxed) {
        let bridge = match Bridge::open(&machine, &stop) {
            Ok(bridge) => bridge,
            Err(e) => {
                trace
                    .event(json!({"event":"remote_unreachable","machine":machine.label,"error":e}));
                sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        trace.event(json!({"event":"remote_connected","machine":machine.label}));
        let identity = opts
            .state
            .join(format!("remote-{}.identity.json", machine.id));
        let mut labeler = Labeler::new(true, &identity, &state);
        let mut owner_checked: Option<Instant> = None;
        // The machine's Morse is installed and enabled.
        let mut installed = true;
        let mut unlabeled_since: Option<Instant> = None;
        let mut watch = Watch::default();
        let mut last_read = Instant::now();
        let mut force = true;
        let mut failures = 0;
        while !stop.load(Ordering::Relaxed) && !bridge.exited() {
            if owner_checked.is_none_or(|at| at.elapsed() >= RESCAN) {
                owner_checked = Some(Instant::now());
                match runs_morse(&bridge.socket) {
                    Ok(owner) => {
                        installed = owner;
                        // Once writing, only a letter this side didn't write
                        // hands the letters back: installed isn't running.
                        if labeler.listen && (!owner || !labeler.announced) {
                            if !owner {
                                labeler = Labeler::new(false, &identity, &state);
                                unlabeled_since = None;
                                force = true;
                            }
                            labeler.announced = true;
                            let by = if owner { "machine" } else { "this computer" };
                            trace.event(
                                json!({"event":"remote_letters","machine":machine.label,"by":by}),
                            );
                        }
                    }
                    Err(e) => {
                        failures += 1;
                        trace.event(json!({"event":"remote_owner_unknown","machine":machine.label,"error":e}));
                        if failures >= 6 {
                            break;
                        }
                        sleep(super::POLL);
                        owner_checked = None;
                        continue;
                    }
                }
            }
            if watch.lost() {
                watch = Watch::default();
                force = true;
            }
            if force || watch.dirty() || last_read.elapsed() >= super::POLL {
                force = false;
                last_read = Instant::now();
                match labeler.update(&mut watch, &bridge.socket, &opts, &state, &trace, &stop) {
                    Ok(read) => {
                        force = read.changed;
                        failures = 0;
                        backoff = Duration::from_secs(2);
                        if read.foreign
                            && !installed
                            && owner_checked.is_none_or(|at| at.elapsed() >= RECHECK)
                        {
                            // Maybe the machine's Morse was just turned on. If not,
                            // another computer writes; leave its letters be.
                            owner_checked = None;
                        } else if read.foreign && installed {
                            // The machine's Morse is writing its own letters.
                            labeler = Labeler::new(true, &identity, &state);
                            labeler.announced = true;
                            unlabeled_since = None;
                            force = true;
                            trace.event(json!({"event":"remote_letters","machine":machine.label,"by":"machine"}));
                        }
                        if labeler.listen && read.unlabeled {
                            if owner_checked.is_none_or(|at| at.elapsed() >= RECHECK) {
                                // Maybe its Morse was just turned off.
                                owner_checked = None;
                            }
                            let since = *unlabeled_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= UNLABELED_GRACE {
                                labeler = Labeler::new(false, &identity, &state);
                                labeler.announced = true;
                                unlabeled_since = None;
                                force = true;
                                trace.event(json!({"event":"remote_letters","machine":machine.label,"by":"this computer","reason":"machine's Morse isn't labeling"}));
                            }
                        } else {
                            unlabeled_since = None;
                        }
                    }
                    Err(e) => {
                        watch = Watch::default();
                        failures += 1;
                        if failures >= 6 {
                            trace.event(
                                json!({"event":"remote_lost","machine":machine.label,"error":e}),
                            );
                            break;
                        }
                    }
                }
            } else if !labeler.listen && !labeler.baseline {
                labeler
                    .metadata
                    .pump(&bridge.socket, &trace, || !stop.load(Ordering::Relaxed));
            }
            sleep(Duration::from_millis(60));
        }
        drop(watch);
        if !labeler.listen && stop.load(Ordering::Relaxed) {
            // Letters outlive a lost connection by a minute; on a clean stop
            // take ours down now.
            labeler.metadata.cleanup(&bridge.socket);
        }
        // Nothing heard while away counts as news on return.
        super::pause_audio(&state);
        drop(bridge);
        // A box that answers SSH but runs no Herdr fails here every time.
        sleep(backoff);
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Keeps one listener per enabled saved machine.
pub(super) struct Remotes {
    stop: Arc<AtomicBool>,
    supervisor: Option<JoinHandle<()>>,
}
impl Remotes {
    pub(super) fn start(opts: &Options, trace: &Trace) -> Option<Self> {
        if !opts.audio || !opts.remote_machines {
            return None;
        }
        let path = endpoints_path(opts)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (opts, trace, flag) = (opts.clone(), trace.clone(), stop.clone());
        let supervisor = std::thread::Builder::new()
            .name("morse-remotes".into())
            .spawn(move || {
                let mut running: HashMap<String, (Machine, Arc<AtomicBool>, JoinHandle<()>)> =
                    HashMap::new();
                while !flag.load(Ordering::Relaxed) {
                    let wanted = machines(&path);
                    running.retain(|id, (machine, stop, _)| {
                        let keep = wanted.iter().any(|m| &m.id == id && m == machine);
                        if !keep {
                            stop.store(true, Ordering::Relaxed);
                        }
                        keep
                    });
                    for machine in wanted {
                        if running.contains_key(&machine.id) {
                            continue;
                        }
                        let stop = Arc::new(AtomicBool::new(false));
                        let (m, o, t, s) =
                            (machine.clone(), opts.clone(), trace.clone(), stop.clone());
                        if let Ok(handle) = std::thread::Builder::new()
                            .name("morse-remote".into())
                            .spawn(move || watch_machine(m, o, t, s))
                        {
                            running.insert(machine.id.clone(), (machine, stop, handle));
                        }
                    }
                    let until = Instant::now() + RESCAN;
                    while Instant::now() < until && !flag.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                for (_, stop, _) in running.values() {
                    stop.store(true, Ordering::Relaxed);
                }
                for (_, (_, _, handle)) in running {
                    let _ = handle.join();
                }
            })
            .ok()?;
        Some(Self {
            stop,
            supervisor: Some(supervisor),
        })
    }
}
impl Drop for Remotes {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.supervisor.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_enabled_saved_machines_are_watched() {
        let path =
            std::env::temp_dir().join(format!("morse-endpoints-{}.json", std::process::id()));
        std::fs::write(
            &path,
            json!({"version":1,"ssh":[
                {"id":"fedcba9876543210fedcba9876543210","label":"off","target":"off","session":"work","enabled":false},
                {"id":"0123456789abcdef0123456789abcdef","label":"box","target":"me@box","session":"default","enabled":true}
            ]})
            .to_string(),
        )
        .unwrap();
        let found = machines(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "box");
        // A disabled machine above it still counts toward its pitch.
        assert_eq!(found[0].position, 2);
        let socket = local_socket(&found[0]).unwrap();
        assert!(socket.to_string_lossy().len() < 100);
        assert!(socket.ends_with("0123456789abcdef.sock"));
        assert!(machines(Path::new("/nonexistent/endpoints.json")).is_empty());
    }
    #[test]
    fn sha256_matches_the_standard_vectors() {
        let hex = |d: &[u8]| -> String { sha256(d).iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(
            hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
    #[test]
    fn control_path_is_the_one_herdr_shares() {
        let path =
            herdr_control_path(Path::new("/home/me/.config/herdr/config.toml"), "me@box").unwrap();
        assert!(path.ends_with("/dd0d3829c61de4f172bebdc1-%C"), "{path}");
        assert!(path.starts_with("/tmp/hssh-"));
    }
    #[test]
    fn bridge_command_runs_under_sh() {
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(bridge_command("/bin/echo", "default"))
            .output()
            .unwrap();
        assert_eq!(
            out.stdout,
            b"\nherdr-morse-bridge-ready\nremote-api-bridge\n"
        );
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf %s {}", shell_quote("it's")))
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"it's");
        assert!(bridge_command("/h", "work").contains("--session"));
    }
}
