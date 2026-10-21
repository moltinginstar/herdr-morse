//! Cues for agents on saved SSH machines, played where you sit.
//!
//! Native Herdr plays a remote agent's sound on the client that views it.
//! A plugin runs on the server instead, so the laptop's watcher reaches each
//! enabled machine in the client's saved list over its own SSH link, a
//! forwarded copy of that machine's API socket, and reads it like the local
//! one. The machine's own Morse plugin picks the letters; this side only
//! listens, so two laptops watching one machine never fight over them.

use super::{Options, Reconciler, Snapshot, snapshot};
use crate::{PlayerTask, Trace, audio, engine};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RESCAN: Duration = Duration::from_secs(5);
const CONNECT: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

unsafe extern "C" {
    fn getuid() -> u32;
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct Machine {
    id: String,
    label: String,
    target: String,
    session: String,
    enabled: bool,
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
        .map(|e| e.ssh.into_iter().filter(|m| m.enabled).collect())
        .unwrap_or_default()
}

/// Short, private socket paths: Unix socket paths top out near 104 bytes.
fn local_socket(machine: &Machine) -> Result<PathBuf, String> {
    let dir = PathBuf::from(format!("/tmp/herdr-morse-{}", unsafe { getuid() }));
    audio::private_dir(&dir)?;
    let id: String = machine
        .id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    Ok(dir.join(format!("{id}.sock")))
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

/// Where the remote Herdr keeps its API socket, as remote Herdr computes it.
fn remote_socket(machine: &Machine, stop: &AtomicBool) -> Result<String, String> {
    let mut child = ssh(&machine.target, &[])
        .arg("sh -c 'printf %s \"${XDG_CONFIG_HOME:-$HOME/.config}\"'")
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
    if !ok || !out.starts_with('/') {
        return Err(format!("ssh {}: {}", machine.target, err.trim()));
    }
    Ok(if machine.session == "default" {
        format!("{out}/herdr/herdr.sock")
    } else {
        format!("{out}/herdr/sessions/{}/herdr.sock", machine.session)
    })
}

struct Tunnel {
    child: Child,
    socket: PathBuf,
}
impl Tunnel {
    fn open(machine: &Machine, stop: &AtomicBool) -> Result<Self, String> {
        let remote = remote_socket(machine, stop)?;
        let socket = local_socket(machine)?;
        let _ = std::fs::remove_file(&socket);
        let forward = format!("{}:{remote}", socket.display());
        let child = ssh(
            &machine.target,
            &[
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "StreamLocalBindUnlink=yes",
                "-L",
                &forward,
            ],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
        let mut tunnel = Self { child, socket };
        let deadline = Instant::now() + CONNECT;
        while !tunnel.socket.exists() {
            if tunnel.exited() || Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                return Err(format!(
                    "ssh {}: could not forward {remote}",
                    machine.target
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(tunnel)
    }
    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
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
        let mut tunnel = match Tunnel::open(&machine, &stop) {
            Ok(tunnel) => tunnel,
            Err(e) => {
                trace
                    .event(json!({"event":"remote_unreachable","machine":machine.label,"error":e}));
                sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        trace.event(json!({"event":"remote_connected","machine":machine.label}));
        let mut reconciler = Reconciler::new();
        reconciler.listen = true;
        // The player drops news older than what it has seen, so keep counting.
        reconciler.revision = engine::lock(&state).revision;
        let mut baseline = true;
        let mut failures = 0;
        while !stop.load(Ordering::Relaxed) && !tunnel.exited() {
            match snapshot(&tunnel.socket).and_then(|snap: Snapshot| {
                reconciler
                    .reconcile_labeled(&snap.agents, baseline, &opts, &state, &trace, None)
                    .map(|_| ())
            }) {
                Ok(()) => {
                    baseline = false;
                    failures = 0;
                    backoff = Duration::from_secs(2);
                }
                Err(e) => {
                    failures += 1;
                    if failures >= 6 {
                        trace.event(
                            json!({"event":"remote_lost","machine":machine.label,"error":e}),
                        );
                        break;
                    }
                }
            }
            sleep(super::POLL);
        }
        // Nothing heard while away counts as news on return.
        super::pause_audio(&state);
        drop(tunnel);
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
                {"id":"0123456789abcdef0123456789abcdef","label":"box","target":"me@box","session":"default","enabled":true},
                {"id":"fedcba9876543210fedcba9876543210","label":"off","target":"off","session":"work","enabled":false}
            ]})
            .to_string(),
        )
        .unwrap();
        let found = machines(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "box");
        let socket = local_socket(&found[0]).unwrap();
        assert!(socket.to_string_lossy().len() < 100);
        assert!(socket.ends_with("0123456789abcdef.sock"));
        assert!(machines(Path::new("/nonexistent/endpoints.json")).is_empty());
    }
}
