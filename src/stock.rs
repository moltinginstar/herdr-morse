use crate::{PlayerTask, Trace, audio, engine, hconfig, pcm};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RPC_TIMEOUT: Duration = Duration::from_millis(400);
mod remote;

const POLL: Duration = Duration::from_millis(500);
const TTL: Duration = Duration::from_millis(5000);
const REFRESH: Duration = Duration::from_secs(2);
const GUARD_POLL: Duration = Duration::from_secs(2);
const METADATA_BUDGET: Duration = Duration::from_millis(100);
const METADATA_COUNT: usize = 2;
const SOURCE: &str = "plugin:herdr.morse";
static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn getppid() -> i32;
}
extern "C" fn interrupted(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Letters follow the sidebar's grouped order.
    Position,
    /// An agent keeps its letter for as long as it lives.
    Identity,
}

/// How `$morse` shows an agent's label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sidebar {
    /// `A`
    Letter,
    /// `•−`
    Code,
}

impl Sidebar {
    fn show(self, label: &str) -> String {
        match self {
            Sidebar::Letter => label.to_owned(),
            Sidebar::Code => pcm::code(label),
        }
    }
}

#[derive(Clone)]
struct Options {
    command: String,
    socket: PathBuf,
    state: PathBuf,
    mode: Mode,
    sidebar: Sidebar,
    suppress_focused_done: bool,
    acknowledged: bool,
    autostart: bool,
    cues: engine::Cues,
    trace: Option<PathBuf>,
    record: Option<PathBuf>,
    muted: HashSet<String>,
    /// This machine's Herdr config; `None` skips the local sound check.
    herdr_config: Option<PathBuf>,
    /// False: letters only, no cues from this machine's watcher.
    audio: bool,
    /// Also play cues for the agents on saved SSH machines.
    remote_machines: bool,
    machines_file: Option<PathBuf>,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    native_sound_disabled: Option<bool>,
    autostart: Option<bool>,
    mode: Option<String>,
    sidebar: Option<String>,
    suppress_focused_done: Option<bool>,
    done_cue: Option<PathBuf>,
    request_cue: Option<PathBuf>,
    global_cue: Option<PathBuf>,
    mute_agents: Option<Vec<String>>,
    event_log: Option<PathBuf>,
    record_dir: Option<PathBuf>,
    audio: Option<bool>,
    remote_machines: Option<bool>,
    machines_file: Option<PathBuf>,
}
fn config_path() -> Option<PathBuf> {
    env_path("HERDR_MORSE_CONFIG_PATH")
        .or_else(|| env_path("HERDR_PLUGIN_CONFIG_DIR").map(|p| p.join("morse.json")))
}
fn load_config(opts: &mut Options) -> Result<(), String> {
    use std::io::Read;
    let Some(path) = config_path() else {
        return Ok(());
    };
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && env_path("HERDR_MORSE_CONFIG_PATH").is_none() =>
        {
            return Ok(());
        }
        Err(e) => return Err(format!("config {}: {e}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 65536 {
        return Err("Morse config exceeds 64KiB".into());
    }
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|e| format!("config {}: {e}", path.display()))?;
    if let Some(value) = config.native_sound_disabled {
        opts.acknowledged = value;
    }
    if let Some(value) = config.autostart {
        opts.autostart = value;
    }
    if let Some(mode) = config.mode {
        opts.mode = parse_mode(&mode)?;
    }
    if let Some(sidebar) = config.sidebar {
        opts.sidebar = match sidebar.as_str() {
            "letter" => Sidebar::Letter,
            "code" => Sidebar::Code,
            _ => return Err(format!("sidebar {sidebar:?}: use \"letter\" or \"code\"")),
        };
    }
    if let Some(value) = config.suppress_focused_done {
        opts.suppress_focused_done = value;
    }
    let cue = |p: PathBuf| -> String {
        (if p.is_absolute() {
            p
        } else {
            path.parent().unwrap_or(Path::new(".")).join(p)
        })
        .to_string_lossy()
        .into()
    };
    opts.trace = config.event_log.map(|p| PathBuf::from(cue(p)));
    opts.record = config.record_dir.map(|p| PathBuf::from(cue(p)));
    opts.cues.done_override = config.done_cue.map(cue);
    opts.cues.request_override = config.request_cue.map(cue);
    opts.cues.global_override = config.global_cue.map(cue);
    if let Some(muted) = config.mute_agents {
        opts.muted = muted.into_iter().collect();
    }
    if let Some(value) = config.audio {
        opts.audio = value;
    }
    if let Some(value) = config.remote_machines {
        opts.remote_machines = value;
    }
    opts.machines_file = config.machines_file.map(|p| PathBuf::from(cue(p)));
    Ok(())
}

fn options() -> Result<Options, String> {
    let root = env_path("HERDR_PLUGIN_ROOT").unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent()?.parent()?.parent().map(Path::to_owned))
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
    });
    let mut opts = Options {
        command: std::env::args().nth(1).unwrap_or_else(|| "help".into()),
        socket: env_path("HERDR_SOCKET_PATH").unwrap_or_default(),
        state: env_path("HERDR_PLUGIN_STATE_DIR")
            .map(|p| p.join("morse-runtime"))
            .unwrap_or_else(|| std::env::temp_dir().join(format!("herdr-morse-{}", audio::uid()))),
        mode: Mode::Position,
        sidebar: Sidebar::Code,
        suppress_focused_done: true,
        acknowledged: std::env::var("HERDR_MORSE_NATIVE_SOUND_DISABLED").as_deref() == Ok("1"),
        autostart: false,
        cues: engine::Cues {
            done: Some(root.join("assets/done.wav").to_string_lossy().into()),
            request: Some(root.join("assets/request.wav").to_string_lossy().into()),
            ..Default::default()
        },
        trace: None,
        record: None,
        muted: HashSet::from(["droid".to_owned()]),
        herdr_config: Some(herdr_config_path()),
        audio: true,
        remote_machines: true,
        machines_file: None,
    };
    if matches!(
        opts.command.as_str(),
        "watch" | "restart" | "doctor" | "ensure-watch"
    ) {
        load_config(&mut opts)?;
        if std::env::var("HERDR_MORSE_NATIVE_SOUND_DISABLED").as_deref() == Ok("1") {
            opts.acknowledged = true;
        }
        if let Ok(mode) = std::env::var("HERDR_MORSE_MODE") {
            opts.mode = parse_mode(&mode)?;
        }
    }
    let mut args = std::env::args().skip(2);
    while let Some(arg) = args.next() {
        if opts.command == "ensure-watch" && arg != "--socket" {
            return Err("ensure-watch accepts only --socket; configure the server-owned watch action through morse.json and the plugin environment".into());
        }
        let mut value = || args.next().ok_or_else(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "--socket" => opts.socket = value()?.into(),
            "--state-dir" => opts.state = value()?.into(),
            "--mode" => opts.mode = parse_mode(&value()?)?,
            "--native-sound-disabled" => opts.acknowledged = true,
            "--done-cue" => {
                opts.cues.done_override = Some(absolute(value()?.into())?.to_string_lossy().into())
            }
            "--request-cue" => {
                opts.cues.request_override =
                    Some(absolute(value()?.into())?.to_string_lossy().into())
            }
            "--global-cue" => {
                opts.cues.global_override =
                    Some(absolute(value()?.into())?.to_string_lossy().into())
            }
            "--event-log" => opts.trace = Some(value()?.into()),
            "--record-dir" => opts.record = Some(value()?.into()),
            "--mute-agent" => {
                opts.muted.insert(value()?);
            }
            "--include-droid" => {
                opts.muted.remove("droid");
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    Ok(opts)
}
fn absolute(path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path))
    }
}
fn parse_mode(s: &str) -> Result<Mode, String> {
    match s {
        "position" => Ok(Mode::Position),
        "identity" => Ok(Mode::Identity),
        _ => Err(format!("mode {s:?}: use \"position\" or \"identity\"")),
    }
}
fn herdr_config_path() -> PathBuf {
    env_path("HERDR_CONFIG_PATH").unwrap_or_else(|| {
        env_path("XDG_CONFIG_HOME")
            .or_else(|| env_path("HOME").map(|h| h.join(".config")))
            .unwrap_or_default()
            .join("herdr/config.toml")
    })
}
/// This machine's Herdr config as the Morse checks see it. A missing file
/// means Herdr's defaults, which include native sound.
fn local_config(path: PathBuf) -> (PathBuf, Result<hconfig::Report, String>) {
    let report = match std::fs::read_to_string(&path) {
        Ok(text) => hconfig::check(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => hconfig::check(""),
        Err(e) => Err(e.to_string()),
    };
    (path, report)
}
/// A client on this machine reads this config, so sound left on here would
/// play over the cues. Clients elsewhere still rest on the acknowledgement.
fn local_sound_on(opts: &Options) -> Option<PathBuf> {
    match local_config(opts.herdr_config.clone()?) {
        (path, Ok(report)) if report.sound == hconfig::Sound::On => Some(path),
        _ => None,
    }
}

fn connect(path: &Path) -> Result<UnixStream, String> {
    let socket =
        UnixStream::connect(path).map_err(|e| format!("socket {}: {e}", path.display()))?;
    socket
        .set_read_timeout(Some(RPC_TIMEOUT))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(RPC_TIMEOUT))
        .map_err(|e| e.to_string())?;
    Ok(socket)
}
fn response(reader: &mut impl std::io::BufRead) -> Result<Value, String> {
    let bytes = crate::frame(reader)?.ok_or("socket EOF")?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if !value["error"].is_null() {
        return Err(format!("Herdr API: {}", value["error"]));
    }
    if value["id"] != "morse" {
        return Err("unexpected response id".into());
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| "missing API result".into())
}
fn rpc(path: &Path, method: &str, params: Value) -> Result<Value, String> {
    rpc_within(path, method, params, RPC_TIMEOUT)
}
fn rpc_within(
    path: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    let mut socket = deadline_connect(path, deadline)?;
    write_request(&mut socket, method, params, deadline)?;
    deadline_response(&mut BufReader::new(socket), deadline)
}
fn write_request(
    socket: &mut UnixStream,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<(), String> {
    let request = format!(
        "{}\n",
        json!({"id":"morse","method":method,"params":params})
    );
    if request.len() > 4 * 1024 * 1024 {
        return Err("RPC request exceeds 4MiB".into());
    }
    let mut pending = request.as_bytes();
    while !pending.is_empty() {
        remaining(deadline)?;
        match socket.write(pending) {
            Ok(0) => return Err("socket write zero".into()),
            Ok(written) => pending = &pending[written..],
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_socket(socket, 4, deadline)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}
fn deadline_response(
    reader: &mut BufReader<UnixStream>,
    deadline: Instant,
) -> Result<Value, String> {
    let mut bytes = Vec::new();
    loop {
        remaining(deadline)?;
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_socket(reader.get_ref(), 1, deadline)?;
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        };
        if chunk.is_empty() {
            return Err("socket EOF".into());
        }
        let end = chunk.iter().position(|b| *b == b'\n').map(|n| n + 1);
        let count = end.unwrap_or(chunk.len());
        if bytes.len() + count > 4 * 1024 * 1024 {
            return Err("RPC frame exceeds 4MiB".into());
        }
        bytes.extend_from_slice(&chunk[..count]);
        reader.consume(count);
        if end.is_some() {
            let result = response(&mut std::io::Cursor::new(bytes))?;
            remaining(deadline)?;
            return Ok(result);
        }
    }
}
fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "RPC deadline exceeded".into())
}
fn wait_socket(socket: &UnixStream, events: i16, deadline: Instant) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: u32, timeout: i32) -> i32;
    }
    loop {
        let mut ready = PollFd {
            fd: socket.as_raw_fd(),
            events,
            revents: 0,
        };
        let wait = remaining(deadline)?.as_millis().clamp(1, i32::MAX as u128) as i32;
        let result = unsafe { poll(&mut ready, 1, wait) };
        if result > 0 {
            return Ok(());
        }
        if result == 0 {
            return Err("socket I/O deadline exceeded".into());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.to_string());
        }
    }
}
fn deadline_connect(path: &Path, deadline: Instant) -> Result<UnixStream, String> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    #[repr(C)]
    struct Address {
        #[cfg(target_os = "macos")]
        len: u8,
        #[cfg(target_os = "macos")]
        family: u8,
        #[cfg(not(target_os = "macos"))]
        family: u16,
        path: [u8; 108],
    }
    unsafe extern "C" {
        #[link_name = "socket"]
        fn unix_socket(domain: i32, kind: i32, protocol: i32) -> i32;
        #[link_name = "connect"]
        fn unix_connect(fd: i32, address: *const Address, len: u32) -> i32;
        fn fcntl(fd: i32, command: i32, ...) -> i32;
    }
    let bytes = path.as_os_str().as_bytes();
    let limit = if cfg!(target_os = "macos") { 104 } else { 108 };
    if bytes.len() >= limit || bytes.contains(&0) {
        return Err("invalid Unix socket path".into());
    }
    let mut address = Address {
        #[cfg(target_os = "macos")]
        len: (2 + bytes.len() + 1) as u8,
        family: 1,
        path: [0; 108],
    };
    address.path[..bytes.len()].copy_from_slice(bytes);
    let fd = unsafe { unix_socket(1, 1, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { fcntl(fd, 2, 1) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let flags = unsafe { fcntl(fd, 3) };
    let nonblock = if cfg!(target_os = "macos") { 4 } else { 2048 };
    if flags < 0 || unsafe { fcntl(fd, 4, flags | nonblock) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    if unsafe { unix_connect(fd, &address, (2 + bytes.len() + 1) as u32) } < 0 {
        let error = std::io::Error::last_os_error();
        let progress = if cfg!(target_os = "macos") { 36 } else { 115 };
        if error.raw_os_error() != Some(progress) {
            return Err(error.to_string());
        }
        wait_socket(&stream, 4, deadline)?;
        if let Some(error) = stream.take_error().map_err(|e| e.to_string())? {
            return Err(error.to_string());
        }
    }
    remaining(deadline)?;
    Ok(stream)
}

struct Subscription {
    socket: UnixStream,
    thread: Option<std::thread::JoinHandle<()>>,
    dirty: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
}
impl Subscription {
    fn start(path: &Path, subscriptions: Vec<Value>, timeout: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        let mut socket = deadline_connect(path, deadline)?;
        write_request(
            &mut socket,
            "events.subscribe",
            json!({"subscriptions":subscriptions}),
            deadline,
        )?;
        let control = socket.try_clone().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(socket);
        let ack = deadline_response(&mut reader, deadline)?;
        if ack["type"] != "subscription_started" {
            return Err("missing subscription_started".into());
        }
        reader
            .get_mut()
            .set_nonblocking(false)
            .map_err(|e| e.to_string())?;
        let dirty = Arc::new(AtomicBool::new(true));
        let lost = Arc::new(AtomicBool::new(false));
        let (d, l) = (dirty.clone(), lost.clone());
        let thread = std::thread::Builder::new()
            .name("morse-events".into())
            .spawn(move || {
                while let Ok(Some(line)) = crate::frame(&mut reader) {
                    match serde_json::from_slice::<Value>(&line) {
                        Ok(v) if v["error"].is_null() => {
                            d.store(true, Ordering::Release);
                        }
                        _ => break,
                    }
                }
                l.store(true, Ordering::Release);
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            socket: control,
            thread: Some(thread),
            dirty,
            lost,
        })
    }
    fn dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
    fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn topology() -> Vec<Value> {
    [
        "workspace.created",
        "workspace.updated",
        "workspace.closed",
        "workspace.moved",
        "workspace.reordered",
        "tab.created",
        "tab.closed",
        "tab.moved",
        "pane.created",
        "pane.closed",
        "pane.moved",
        "pane.exited",
        "pane.agent_detected",
        "layout.updated",
    ]
    .iter()
    .map(|kind| json!({"type":kind}))
    .collect()
}

/// Event subscriptions that follow the latest snapshot's panes: one for
/// layout changes and one for the agent status of every current pane.
#[derive(Default)]
struct Watch {
    topology: Option<Subscription>,
    scoped: Option<Subscription>,
    panes: Vec<String>,
}
impl Watch {
    fn dirty(&self) -> bool {
        self.topology.as_ref().is_some_and(Subscription::dirty)
            | self.scoped.as_ref().is_some_and(Subscription::dirty)
    }
    fn lost(&self) -> bool {
        self.topology.as_ref().is_some_and(Subscription::lost)
            || self.scoped.as_ref().is_some_and(Subscription::lost)
    }
    /// Reads a snapshot, subscribing first where needed. Also returns whether
    /// the subscriptions just started, and whether they changed, after which
    /// the caller should read again: events between the two reads are lost.
    fn read(&mut self, path: &Path, timeout: Duration) -> Result<(Snapshot, bool, bool), String> {
        let started = self.topology.is_none();
        if started {
            self.topology = Some(Subscription::start(path, topology(), timeout)?);
        }
        let mut snap = snapshot_within(path, timeout)?;
        let mut panes: Vec<_> = snap.panes.iter().map(|p| p.pane_id.clone()).collect();
        panes.sort();
        panes.dedup();
        let changed = panes != self.panes || (self.scoped.is_none() && !panes.is_empty());
        if changed {
            self.scoped = if panes.is_empty() {
                None
            } else {
                Some(Subscription::start(
                    path,
                    panes
                        .iter()
                        .map(|p| json!({"type":"pane.agent_status_changed","pane_id":p}))
                        .collect(),
                    timeout,
                )?)
            };
            self.panes = panes;
            snap = snapshot_within(path, timeout)?;
        }
        if self.lost() {
            return Err("subscription lost while reconciling".into());
        }
        Ok((snap, started, changed))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct OwnedAction {
    id: String,
    command: Vec<String>,
    platforms: Option<Vec<String>>,
}
#[derive(Deserialize)]
struct OwnedPlugin {
    plugin_id: String,
    enabled: bool,
    plugin_root: PathBuf,
    version: String,
    platforms: Option<Vec<String>>,
    #[serde(default)]
    actions: Vec<OwnedAction>,
}
struct Ownership {
    root: PathBuf,
    action: String,
    executable: PathBuf,
    args: Vec<String>,
    fingerprint: Option<(String, OwnedAction, Option<Vec<String>>)>,
}
impl Ownership {
    fn action_id(
        plugin: Option<&str>,
        action: Option<&str>,
        command: &str,
    ) -> Result<Option<String>, String> {
        let Some(action) = action else {
            return Ok(None);
        };
        if plugin != Some("herdr.morse")
            || action != command
            || !matches!(action, "watch" | "restart")
        {
            return Err("watch action ownership context mismatch".into());
        }
        Ok(Some(action.into()))
    }
    fn context(command: &str) -> Result<Option<Self>, String> {
        let action = std::env::var("HERDR_PLUGIN_ACTION_ID");
        if matches!(action, Err(std::env::VarError::NotUnicode(_))) {
            return Err("invalid action id".into());
        }
        let Some(action) = Self::action_id(
            std::env::var("HERDR_PLUGIN_ID").ok().as_deref(),
            action.ok().as_deref(),
            command,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            root: env_path("HERDR_PLUGIN_ROOT")
                .ok_or("missing action root")?
                .canonicalize()
                .map_err(|e| e.to_string())?,
            action,
            executable: std::env::current_exe()
                .and_then(|p| p.canonicalize())
                .map_err(|e| e.to_string())?,
            args: std::env::args().skip(1).collect(),
            fingerprint: None,
        }))
    }
    fn check(&mut self, result: Value) -> Result<bool, String> {
        if result["type"] != "plugin_list" {
            return Err("invalid plugin.list type".into());
        }
        let plugins: Vec<OwnedPlugin> = serde_json::from_value(result["plugins"].clone())
            .map_err(|e| format!("invalid plugin.list: {e}"))?;
        if plugins.is_empty() {
            return Ok(false);
        }
        if plugins.len() != 1 || plugins[0].plugin_id != "herdr.morse" {
            return Err("invalid filtered plugin.list identity".into());
        }
        let plugin = &plugins[0];
        if !plugin.enabled {
            return Ok(false);
        }
        let registered_root = plugin
            .plugin_root
            .canonicalize()
            .unwrap_or_else(|_| plugin.plugin_root.clone());
        if registered_root != self.root {
            return Ok(false);
        }
        let mut actions = plugin.actions.iter().filter(|a| a.id == self.action);
        let Some(action) = actions.next() else {
            return Ok(false);
        };
        if actions.next().is_some() || action.command.is_empty() || plugin.version.is_empty() {
            return Err("invalid running action fingerprint".into());
        }
        let fingerprint = (
            plugin.version.clone(),
            action.clone(),
            plugin.platforms.clone(),
        );
        if let Some(expected) = &self.fingerprint {
            return Ok(expected == &fingerprint);
        }
        let platforms = action.platforms.as_ref().or(plugin.platforms.as_ref());
        if platforms.is_some_and(|p| !p.iter().any(|p| p == std::env::consts::OS)) {
            return Ok(false);
        }
        if action.command[1..] != self.args[..]
            || self
                .root
                .join(&action.command[0])
                .canonicalize()
                .map_err(|e| e.to_string())?
                != self.executable
        {
            return Ok(false);
        }
        self.fingerprint = Some(fingerprint);
        Ok(true)
    }
}
#[derive(Clone)]
struct OwnershipStatus {
    valid: bool,
    revoked: bool,
    epoch: u64,
    detail: String,
}
fn pause_audio(state: &Mutex<engine::State>) {
    let mut state = engine::lock(state);
    if !state.shutdown {
        let revision = state.revision;
        let _ = state.apply(engine::Message::Snapshot {
            revision,
            baseline: true,
            client_active: false,
            agents: Vec::new(),
        });
    }
}
struct OwnershipGuard {
    latest: Arc<Mutex<OwnershipStatus>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl OwnershipGuard {
    fn allows(&self, epoch: u64) -> bool {
        let status = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        status.valid && status.epoch == epoch
    }
    fn start(
        path: PathBuf,
        owner: Option<Ownership>,
        state: Arc<Mutex<engine::State>>,
    ) -> Result<Self, String> {
        let latest = Arc::new(Mutex::new(OwnershipStatus {
            valid: owner.is_none(),
            revoked: false,
            epoch: 0,
            detail: if owner.is_none() {
                "independent CLI".into()
            } else {
                "validating action ownership".into()
            },
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = if let Some(mut owner) = owner {
            let (latest, stop) = (latest.clone(), stop.clone());
            Some(
                std::thread::Builder::new()
                    .name("morse-ownership".into())
                    .spawn(move || {
                        while !stop.load(Ordering::Acquire) {
                            let next_poll = Instant::now() + GUARD_POLL;
                            let result =
                                rpc(&path, "plugin.list", json!({"plugin_id":"herdr.morse"}))
                                    .and_then(|result| owner.check(result));
                            {
                                let mut status = latest.lock().unwrap_or_else(|e| e.into_inner());
                                match result {
                                    Ok(true) => {
                                        status.valid = true;
                                        status.detail = "action ownership validated".into();
                                    }
                                    result => {
                                        if status.valid {
                                            status.epoch += 1;
                                        }
                                        status.valid = false;
                                        status.revoked = matches!(result, Ok(false));
                                        status.detail = match result {
                                            Ok(false) => "action ownership revoked".into(),
                                            Err(error) => format!("ownership unknown: {error}"),
                                            _ => unreachable!(),
                                        };
                                        pause_audio(&state);
                                    }
                                }
                                if status.revoked {
                                    break;
                                }
                            }
                            while !stop.load(Ordering::Acquire) {
                                let Some(wait) = next_poll.checked_duration_since(Instant::now())
                                else {
                                    break;
                                };
                                std::thread::park_timeout(wait);
                            }
                        }
                    })
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        Ok(Self {
            latest,
            stop,
            thread,
        })
    }
}
impl Drop for OwnershipGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct PublicAgent {
    terminal_id: String,
    pane_id: String,
    agent: Option<String>,
    agent_session: Option<Value>,
    agent_status: String,
    state_change_seq: u64,
    completion_seq: Option<u64>,
    #[serde(default)]
    tokens: HashMap<String, String>,
}
#[derive(Deserialize)]
struct Pane {
    pane_id: String,
}
#[derive(Deserialize)]
struct Snapshot {
    version: String,
    agents: Vec<PublicAgent>,
    panes: Vec<Pane>,
}
fn snapshot(path: &Path) -> Result<Snapshot, String> {
    snapshot_within(path, RPC_TIMEOUT)
}
fn snapshot_within(path: &Path, timeout: Duration) -> Result<Snapshot, String> {
    let response = rpc_within(path, "session.snapshot", json!({}), timeout)?;
    let snapshot: Snapshot = serde_json::from_value(response["snapshot"].clone())
        .map_err(|e| format!("snapshot: {e}"))?;
    if snapshot.agents.len() > 16_384 || snapshot.panes.len() > 16_384 {
        return Err("snapshot exceeds 16384-agent/pane limit".into());
    }
    let mut terminals = HashSet::new();
    if snapshot
        .agents
        .iter()
        .any(|a| a.terminal_id.is_empty() || !terminals.insert(&a.terminal_id))
    {
        return Err("duplicate/empty terminal identity".into());
    }
    Ok(snapshot)
}
fn label(mut index: usize) -> String {
    let chars = pcm::ALPHABET.as_bytes();
    let mut out = Vec::new();
    loop {
        out.push(chars[index % chars.len()]);
        index /= chars.len();
        if index == 0 {
            break;
        }
        index -= 1;
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII alphabet")
}
/// The index `label` was made from.
fn slot(label: &str) -> Option<usize> {
    label
        .bytes()
        .try_fold(0usize, |index, c| {
            let digit = pcm::ALPHABET.bytes().position(|a| a == c)?;
            index
                .checked_mul(pcm::ALPHABET.len())?
                .checked_add(digit + 1)
        })?
        .checked_sub(1)
}
#[derive(Clone)]
struct Observed {
    agent: PublicAgent,
    lifetime: u64,
    slot: usize,
}
const REMEMBERED_LIMIT: usize = 512;
/// Stable across server restarts: Herdr resumes agents with the same session id
/// but new terminal ids, so identity slots are remembered per agent session.
fn session_key(agent: &PublicAgent) -> Option<String> {
    let session = agent.agent_session.as_ref()?;
    Some(format!(
        "{}/{}",
        session["agent"].as_str()?,
        session["value"].as_str()?
    ))
}
struct Reconciler {
    previous: HashMap<String, Observed>,
    remembered: HashMap<String, usize>,
    recency: VecDeque<String>,
    store: Option<PathBuf>,
    lifetime: u64,
    revision: u64,
    run: String,
    /// Watching another machine: its own plugin picks the letters.
    listen: bool,
}
impl Reconciler {
    fn persistent(store: PathBuf) -> Self {
        let mut reconciler = Self::new();
        let saved: Vec<(String, usize)> = std::fs::read(&store)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        for (key, slot) in saved.into_iter().take(REMEMBERED_LIMIT) {
            if reconciler.remembered.insert(key.clone(), slot).is_none() {
                reconciler.recency.push_back(key);
            }
        }
        reconciler.store = Some(store);
        reconciler
    }
    fn remember(&mut self) {
        let mut changed = false;
        for observed in self.previous.values() {
            let Some(key) = session_key(&observed.agent) else {
                continue;
            };
            if self.remembered.insert(key.clone(), observed.slot) != Some(observed.slot) {
                changed = true;
                self.recency.retain(|k| k != &key);
                self.recency.push_back(key);
            }
        }
        while self.recency.len() > REMEMBERED_LIMIT {
            if let Some(key) = self.recency.pop_front() {
                self.remembered.remove(&key);
            }
        }
        if let (true, Some(store)) = (changed, &self.store) {
            let saved: Vec<_> = self
                .recency
                .iter()
                .filter_map(|k| Some((k, self.remembered.get(k)?)))
                .collect();
            let temp = store.with_extension("tmp");
            let _ = std::fs::write(&temp, json!(saved).to_string())
                .and_then(|()| std::fs::rename(&temp, store));
        }
    }
    fn new() -> Self {
        Self {
            previous: HashMap::new(),
            remembered: HashMap::new(),
            recency: VecDeque::new(),
            store: None,
            lifetime: 0,
            revision: 0,
            listen: false,
            run: format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
        }
    }
    fn assignments(&self, agents: &[PublicAgent], mode: Mode) -> Vec<(usize, String)> {
        let mut used: HashSet<usize> = agents
            .iter()
            .filter_map(|a| self.previous.get(&a.terminal_id).map(|o| o.slot))
            .collect();
        // An agent this watcher hasn't seen keeps the letter it already shows:
        // another computer may label this machine too, and the shown letter is
        // the one memory every writer shares.
        let shown: HashMap<&str, usize> = if mode == Mode::Identity {
            agents
                .iter()
                .filter(|a| !self.previous.contains_key(&a.terminal_id))
                .filter_map(|a| {
                    let slot = slot(&pcm::decode(a.tokens.get("morse")?)?)?;
                    used.insert(slot).then_some((a.terminal_id.as_str(), slot))
                })
                .collect()
        } else {
            HashMap::new()
        };
        let mut free = 0;
        agents
            .iter()
            .enumerate()
            .map(|(position, agent)| {
                let slot = self
                    .previous
                    .get(&agent.terminal_id)
                    .map(|o| o.slot)
                    .or_else(|| shown.get(agent.terminal_id.as_str()).copied())
                    .unwrap_or_else(|| {
                        if let Some(&slot) =
                            session_key(agent).and_then(|k| self.remembered.get(&k))
                            && used.insert(slot)
                        {
                            return slot;
                        }
                        while used.contains(&free) {
                            free += 1;
                        }
                        let slot = free;
                        used.insert(slot);
                        free += 1;
                        slot
                    });
                (
                    slot,
                    label(if mode == Mode::Identity {
                        slot
                    } else {
                        position
                    }),
                )
            })
            .collect()
    }
    #[cfg(test)]
    fn reconcile(
        &mut self,
        agents: &[PublicAgent],
        baseline: bool,
        opts: &Options,
        state: &Mutex<engine::State>,
        trace: &Trace,
    ) -> Result<Vec<(String, String)>, String> {
        self.reconcile_labeled(agents, baseline, opts, state, trace, None)
    }
    fn reconcile_labeled(
        &mut self,
        agents: &[PublicAgent],
        baseline: bool,
        opts: &Options,
        state: &Mutex<engine::State>,
        trace: &Trace,
        metadata: Option<&Metadata>,
    ) -> Result<Vec<(String, String)>, String> {
        self.revision += 1;
        let mut next = HashMap::new();
        let assignments = self.assignments(agents, opts.mode);
        let now = Instant::now();
        let mut projected = Vec::new();
        let mut notices = Vec::new();
        let mut labels = Vec::new();
        for (current, (slot, assigned)) in agents.iter().zip(assignments) {
            let mut current = current.clone();
            current.agent_session = current
                .agent_session
                .filter(|v| !v.is_null())
                .map(|v| json!({"agent":v["agent"],"kind":v["kind"],"value":v["value"]}));
            let old = self.previous.get(&current.terminal_id);
            let replaced = old.is_none_or(|old|
                matches!((&old.agent.agent, &current.agent), (Some(a), Some(b)) if a != b)
                || matches!((&old.agent.agent_session, &current.agent_session), (Some(a), Some(b)) if a != b)
                || current.state_change_seq < old.agent.state_change_seq);
            if !replaced && let Some(old) = old {
                if current.agent_session.is_none() {
                    current.agent_session = old.agent.agent_session.clone();
                }
                if current.agent.is_none() {
                    current.agent = old.agent.agent.clone();
                }
            }
            let lifetime = if replaced {
                self.lifetime += 1;
                self.lifetime
            } else {
                old.ok_or("missing instance")?.lifetime
            };
            labels.push((current.pane_id.clone(), assigned.clone()));
            let enabled = opts.audio
                && !current
                    .agent
                    .as_ref()
                    .is_some_and(|a| opts.muted.contains(a));
            projected.push(engine::Agent {
                key: current.terminal_id.clone(),
                endpoint: opts.socket.to_string_lossy().into(),
                boot_id: self.run.clone(),
                agent: current.agent.clone(),
                session: current.agent_session.clone(),
                instance: Some(json!({"run":self.run,"lifetime":lifetime})),
                label: if self.listen {
                    current.tokens.get("morse").and_then(|v| pcm::decode(v))
                } else {
                    metadata
                        .is_none_or(|m| {
                            m.ready(&current.pane_id, &opts.sidebar.show(&assigned), now)
                        })
                        .then_some(assigned)
                },
                status: current.agent_status.clone(),
                state_seq: current.state_change_seq,
                online: true,
                baseline: None,
                audio_enabled: enabled,
                local: true,
            });
            if !baseline && !replaced {
                let old = old.ok_or("missing prior observation")?;
                let request = current.agent_status == "blocked"
                    && current.state_change_seq > old.agent.state_change_seq;
                let done = matches!(current.agent_status.as_str(), "idle" | "done")
                    && current.completion_seq == Some(current.state_change_seq)
                    && current.completion_seq.is_some()
                    && current.completion_seq != old.agent.completion_seq
                    && current.state_change_seq > old.agent.state_change_seq;
                // Herdr marks a finish as seen, and reports it as idle rather
                // than done, when it happened in the active tab of a focused
                // terminal: the same test native Herdr uses to skip its sound.
                let watched = done && opts.suppress_focused_done && current.agent_status == "idle";
                if watched {
                    trace.event(
                        json!({"event":"stock_done_suppressed_seen","pane_id":current.pane_id}),
                    );
                }
                if request || (done && !watched) {
                    let kind = if request {
                        engine::Kind::Request
                    } else {
                        engine::Kind::Done
                    };
                    notices.push(engine::Message::Notification {
                        event_id: format!(
                            "stock/{}/{}/{lifetime}/{:?}/{}",
                            self.run, current.terminal_id, kind, current.state_change_seq
                        ),
                        key: Some(current.terminal_id.clone()),
                        kind,
                        state_seq: Some(current.state_change_seq),
                        revision: self.revision,
                    });
                }
            }
            next.insert(
                current.terminal_id.clone(),
                Observed {
                    agent: current,
                    lifetime,
                    slot,
                },
            );
        }
        let mut state = engine::lock(state);
        state.apply(engine::Message::Snapshot {
            revision: self.revision,
            baseline,
            client_active: true,
            agents: projected,
        })?;
        for notice in notices {
            trace.event(json!({"event":"stock_notification","notification":format!("{notice:?}")}));
            let result = state.apply(notice)?;
            trace.event(
                json!({"event":"stock_decision","decision":result,"revision":self.revision}),
            );
        }
        trace.event(json!({"event":"stock_snapshot","baseline":baseline,"revision":self.revision,"labels":labels,"startup_waiting":state.waiting()}));
        self.previous = next;
        if opts.mode == Mode::Identity {
            self.remember();
        }
        Ok(labels)
    }
}

fn endpoint_key(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let hash = path
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ *b as u64).wrapping_mul(0x100000001b3)
        });
    format!("stock-{hash:016x}")
}
fn control_path(opts: &Options) -> Result<PathBuf, String> {
    let dir = PathBuf::from("/tmp").join(format!("herdr-morse-{}-control", audio::uid()));
    audio::private_dir(&dir)?;
    let identity = absolute(opts.state.clone())?.join(endpoint_key(&opts.socket));
    Ok(dir.join(format!("{}.sock", endpoint_key(&identity))))
}
fn lockfile(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())
}
fn metadata(
    path: &Path,
    pane: &str,
    value: Option<&str>,
    ttl: Duration,
    timeout: Duration,
) -> Result<(), String> {
    rpc_within(
        path,
        "pane.report_metadata",
        json!({"pane_id":pane,"source":SOURCE,"tokens":{"morse":value},"ttl_ms":ttl.as_millis() as u64}),
        timeout,
    )
    .map(|_| ())
}
fn clear_view(path: &Path) {
    let _ = rpc(path, "agent.view.clear", json!({"source":SOURCE}));
}
struct Publication {
    desired: Option<String>,
    published: Option<(String, Instant)>,
    observed: Option<String>,
    next_attempt: Instant,
    failures: u32,
}
struct Metadata {
    panes: HashMap<String, Publication>,
    rotation: VecDeque<String>,
    /// Per request, and per pump: a remote write costs an SSH round trip.
    timeout: Duration,
    budget: Duration,
    count: usize,
    /// How long a written letter lives, and how soon an unchanged one is
    /// rewritten. A letter only blinks when rewriting every letter takes
    /// longer than its lifetime.
    ttl: Duration,
    refresh: Duration,
    /// Send each pump's writes at once instead of one after another.
    parallel: bool,
}
#[derive(Default)]
struct Job {
    pane: String,
    desired: Option<String>,
    published: Option<String>,
}
impl Default for Metadata {
    fn default() -> Self {
        Self {
            panes: HashMap::new(),
            rotation: VecDeque::new(),
            timeout: RPC_TIMEOUT,
            budget: METADATA_BUDGET,
            count: METADATA_COUNT,
            ttl: TTL,
            refresh: REFRESH,
            parallel: false,
        }
    }
}
impl Metadata {
    fn sync(&mut self, labels: Vec<(String, String)>, snap: &Snapshot, now: Instant) {
        let present: HashSet<_> = snap.panes.iter().map(|p| p.pane_id.as_str()).collect();
        let observed: HashMap<_, _> = snap
            .agents
            .iter()
            .map(|a| (a.pane_id.as_str(), a.tokens.get("morse")))
            .collect();
        let desired: HashSet<_> = labels.iter().map(|(pane, _)| pane.clone()).collect();
        for (pane, publication) in &mut self.panes {
            if !desired.contains(pane.as_str()) && publication.desired.take().is_some() {
                publication.failures = 0;
                publication.next_attempt = now;
            }
        }
        for (pane, value) in labels {
            let publication = self.panes.entry(pane.clone()).or_insert_with(|| {
                self.rotation.push_back(pane.clone());
                Publication {
                    desired: None,
                    published: None,
                    observed: None,
                    next_attempt: now,
                    failures: 0,
                }
            });
            publication.observed = observed.get(pane.as_str()).and_then(|v| *v).cloned();
            if publication.desired.as_ref() != Some(&value) {
                publication.failures = 0;
                publication.next_attempt = now;
            } else if publication.failures == 0 && publication.observed.as_ref() != Some(&value) {
                publication.next_attempt = now;
            }
            publication.desired = Some(value);
        }
        self.panes.retain(|pane, publication| {
            present.contains(pane.as_str())
                && (publication.desired.is_some()
                    || publication
                        .published
                        .as_ref()
                        .is_some_and(|(_, at)| now.duration_since(*at) < self.ttl))
        });
        self.rotation.retain(|pane| self.panes.contains_key(pane));
    }
    /// Whether `snap` shows a letter this side didn't write last: someone
    /// else is writing them too.
    fn foreign(&self, snap: &Snapshot) -> bool {
        snap.agents.iter().any(|agent| {
            let published = self.panes.get(&agent.pane_id).and_then(|p| p.published.as_ref());
            matches!((agent.tokens.get("morse"), published), (Some(shown), Some((ours, _))) if shown != ours)
        })
    }
    fn ready(&self, pane: &str, label: &str, now: Instant) -> bool {
        self.panes.get(pane).is_some_and(|p| {
            p.observed.as_deref() == Some(label)
                && p.published
                    .as_ref()
                    .is_some_and(|(v, at)| v == label && now.duration_since(*at) < self.ttl)
        })
    }
    fn degraded(&self, now: Instant) -> usize {
        self.panes
            .iter()
            .filter(|(pane, p)| {
                p.desired
                    .as_deref()
                    .is_some_and(|value| !self.ready(pane, value, now))
            })
            .count()
    }
    fn pump(&mut self, path: &Path, trace: &Trace, mut allowed: impl FnMut() -> bool) {
        let start = Instant::now();
        let mut batch = Vec::new();
        for _ in 0..self.rotation.len() {
            if batch.len() >= self.count || start.elapsed() >= self.budget || !allowed() {
                break;
            }
            let Some(pane) = self.rotation.pop_front() else {
                break;
            };
            self.rotation.push_back(pane.clone());
            let Some(publication) = self.panes.get(&pane) else {
                continue;
            };
            if Instant::now() < publication.next_attempt {
                continue;
            }
            let job = Job {
                desired: publication.desired.clone(),
                published: publication.published.as_ref().map(|(v, _)| v.clone()),
                pane,
            };
            if self.parallel {
                batch.push(job);
            } else {
                let started = Instant::now();
                let result = self.write(path, &job, &mut allowed);
                self.record(job.pane, started, result, trace);
                batch.push(Job::default());
            }
        }
        if !self.parallel || batch.is_empty() {
            return;
        }
        // Each remote write waits on its own SSH round trip; send the batch at once.
        let started = Instant::now();
        let results: Vec<_> = std::thread::scope(|scope| {
            let this = &*self;
            let handles: Vec<_> = batch
                .iter()
                .map(|job| scope.spawn(move || this.write(path, job, &mut || true)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err("write panicked".into())))
                .collect()
        });
        for (job, result) in batch.into_iter().zip(results) {
            self.record(job.pane, started, result, trace);
        }
    }
    /// Publishes the pane's letter, or clears ours if it's still showing.
    fn write(
        &self,
        path: &Path,
        job: &Job,
        allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), String> {
        if let Some(value) = &job.desired {
            metadata(path, &job.pane, Some(value), self.ttl, self.timeout)
        } else if let Some(value) = &job.published {
            let current = rpc_within(path, "pane.get", json!({"pane_id":job.pane}), self.timeout)?;
            if current["pane"]["tokens"]["morse"].as_str() == Some(value.as_str()) && allowed() {
                metadata(path, &job.pane, None, self.ttl, self.timeout)
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    }
    fn record(
        &mut self,
        pane: String,
        started: Instant,
        result: Result<(), String>,
        trace: &Trace,
    ) {
        let (ttl, refresh) = (self.ttl.as_millis() as u64, self.refresh);
        let Some(publication) = self.panes.get_mut(&pane) else {
            return;
        };
        match result {
            Ok(()) => {
                publication.observed = publication.desired.clone();
                publication.published = publication.desired.clone().map(|value| (value, started));
                publication.failures = 0;
                publication.next_attempt = started + refresh;
                trace.event(json!({"event":"stock_metadata","pane_id":pane,"morse":publication.desired,"ttl_ms":ttl}));
            }
            Err(error) => {
                publication.failures = publication.failures.saturating_add(1);
                publication.next_attempt =
                    Instant::now() + Duration::from_secs(1 << publication.failures.min(3));
                trace.event(json!({"event":"stock_metadata_degraded","pane_id":pane,"error":error,"failures":publication.failures,"ttl_ms":ttl}));
            }
        }
    }
    fn cleanup(&self, path: &Path) {
        let start = Instant::now();
        if self.parallel {
            // One read for every pane, then clear ours in batches.
            let Ok(snap) = snapshot_within(path, self.timeout) else {
                return;
            };
            let ours: Vec<&str> = snap
                .agents
                .iter()
                .filter(|a| {
                    let published = self.panes.get(&a.pane_id).and_then(|p| p.published.as_ref());
                    matches!((a.tokens.get("morse"), published), (Some(shown), Some((v, _))) if shown == v)
                })
                .map(|a| a.pane_id.as_str())
                .collect();
            for chunk in ours.chunks(self.count.max(1)) {
                if start.elapsed() >= Duration::from_secs(2) {
                    break;
                }
                std::thread::scope(|scope| {
                    for pane in chunk {
                        scope.spawn(|| metadata(path, pane, None, self.ttl, self.timeout));
                    }
                });
            }
            return;
        }
        for (pane, publication) in &self.panes {
            if start.elapsed() >= Duration::from_secs(2) {
                break;
            }
            let Some((value, _)) = &publication.published else {
                continue;
            };
            if let Ok(current) = rpc_within(path, "pane.get", json!({"pane_id":pane}), self.timeout)
                && current["pane"]["tokens"]["morse"].as_str() == Some(value.as_str())
                && start.elapsed() < Duration::from_secs(2)
            {
                let _ = metadata(path, pane, None, self.ttl, self.timeout);
            }
        }
    }
}
struct Service {
    listener: UnixListener,
    path: PathBuf,
    _lock: File,
}
impl Service {
    fn bind(opts: &Options) -> Result<Self, String> {
        let base = endpoint_key(&opts.socket);
        let lock = lockfile(&opts.state.join(format!("{base}.lock")))?;
        lock.try_lock().map_err(|_| {
            "watcher already running for this state directory/socket; use status or restart"
                .to_owned()
        })?;
        let path = control_path(opts)?;
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        let listener = UnixListener::bind(&path).map_err(|e| {
            format!(
                "control socket {}: {e}; choose a shorter --state-dir if necessary",
                path.display()
            )
        })?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(Self {
            listener,
            path,
            _lock: lock,
        })
    }
    fn control(&self, health: &str, revision: u64, opts: &Options) -> Result<bool, String> {
        match self.listener.accept() {
            Ok((mut socket, _)) => {
                socket
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .map_err(|e| e.to_string())?;
                socket
                    .set_write_timeout(Some(Duration::from_millis(100)))
                    .map_err(|e| e.to_string())?;
                let request = crate::frame(&mut BufReader::new(&mut socket));
                let stop = request
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::from_slice::<Value>(&v).ok())
                    .is_some_and(|v| v["op"] == "stop");
                let _ = writeln!(
                    socket,
                    "{}",
                    json!({"running":true,"pid":std::process::id(),"health":health,"revision":revision,"mode":format!("{:?}", opts.mode),"sidebar":format!("{:?}", opts.sidebar).to_lowercase(),"notes":remote::notes(opts),"stopping":stop})
                );
                Ok(stop)
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
fn control(opts: &Options, stop: bool) -> Result<(), String> {
    let path = control_path(opts)?;
    let mut socket = match connect(&path) {
        Ok(socket) => socket,
        Err(error) => {
            let lock = lockfile(
                &opts
                    .state
                    .join(format!("{}.lock", endpoint_key(&opts.socket))),
            )?;
            if lock.try_lock().is_ok() {
                println!("{}", json!({"running":false}));
                return Ok(());
            }
            return Err(format!(
                "watcher owns lock but control unavailable: {error}"
            ));
        }
    };
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    let sent = writeln!(socket, "{}", json!({"op":if stop {"stop"} else {"status"}}));
    if !stop {
        sent.map_err(|e| e.to_string())?;
        let line = crate::frame(&mut BufReader::new(socket))?.ok_or("control EOF")?;
        print!("{}", String::from_utf8_lossy(&line));
        return Ok(());
    }
    drop(socket);
    let lock = lockfile(
        &opts
            .state
            .join(format!("{}.lock", endpoint_key(&opts.socket))),
    )?;
    let start = Instant::now();
    loop {
        if lock.try_lock().is_ok() {
            println!("{}", json!({"running":false,"stopped":true}));
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(6) {
            return Err(format!(
                "stop not confirmed within 6s; request send={}; no process was killed",
                if sent.is_ok() { "accepted" } else { "failed" }
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Fingerprint of the files the watcher's behaviour is derived from; a change
/// re-executes the watcher in place so edits apply without a manual restart.
fn config_fingerprint() -> Vec<Option<(std::time::SystemTime, u64)>> {
    [config_path(), Some(herdr_config_path())]
        .into_iter()
        .map(|path| {
            let meta = std::fs::metadata(path?).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        })
        .collect()
}
/// Written by `stop` so agent event hooks do not undo an explicit stop.
fn stopped_marker(opts: &Options) -> PathBuf {
    opts.state
        .join(format!("{}.stopped", endpoint_key(&opts.socket)))
}
fn ensure_watch(opts: &Options) -> Result<(), String> {
    // startup and agent event hooks all land here; autostart gates all of them.
    let event = std::env::var("HERDR_PLUGIN_EVENT").ok();
    if event.is_some() && !opts.autostart {
        println!("{}", json!({"autostart":false,"started":false}));
        return Ok(());
    }
    // A new server (startup) starts fresh; agent events respect an explicit stop.
    if event.as_deref().is_some_and(|e| e != "startup") && stopped_marker(opts).exists() {
        println!("{}", json!({"stopped_by_user":true,"started":false}));
        return Ok(());
    }
    if opts.audio && !opts.acknowledged {
        notify_refusal(opts);
        return Err(
            "ensure-watch refused: first acknowledge native sound disabled in morse.json".into(),
        );
    }
    if let Some(path) = local_sound_on(opts).filter(|_| opts.audio) {
        notify_refusal(opts);
        return Err(format!(
            "ensure-watch refused: Herdr's own sounds are on in {}",
            path.display()
        ));
    }
    let base = endpoint_key(&opts.socket);
    let _ = std::fs::remove_file(refusal_marker(opts));
    let ensure = lockfile(&opts.state.join(format!("{base}.ensure.lock")))?;
    match ensure.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            println!("{}", json!({"ensure_in_progress":true}));
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    }
    let watcher = lockfile(&opts.state.join(format!("{base}.lock")))?;
    match watcher.try_lock() {
        Ok(()) => {
            watcher.unlock().map_err(|e| e.to_string())?;
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            println!("{}", json!({"running":true,"already_running":true}));
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    }
    let invoked = rpc(
        &opts.socket,
        "plugin.action.invoke",
        json!({"action_id":"herdr.morse.watch"}),
    )?;
    if invoked["type"] != "plugin_action_invoked" || invoked["log"]["status"] != "running" {
        return Err(format!("watch action not admitted: {invoked}"));
    }
    let start = Instant::now();
    loop {
        match watcher.try_lock() {
            Ok(()) => {
                watcher.unlock().map_err(|e| e.to_string())?;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                println!(
                    "{}",
                    json!({"running":true,"action":"herdr.morse.watch","log_id":invoked["log"]["log_id"]})
                );
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        }
        if start.elapsed() >= Duration::from_secs(2) {
            return Err(format!(
                "watch action admitted but did not retain singleton lock within 2s; inspect plugin log {}",
                invoked["log"]["log_id"]
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Whether setup can replace `file` and leave a backup beside it, checked
/// without changing either: a missing file needs a writable folder.
fn writable(file: &Path) -> std::io::Result<()> {
    if file.exists() {
        std::fs::OpenOptions::new().append(true).open(file)?;
    }
    let mut dir = file.parent().unwrap_or(Path::new("/"));
    while !dir.exists() {
        dir = dir.parent().unwrap_or(Path::new("/"));
    }
    let probe = dir.join(format!(".morse-probe-{}", std::process::id()));
    std::fs::write(&probe, b"")?;
    std::fs::remove_file(probe)
}

/// Make this machine's Herdr config ready for Morse and acknowledge it:
/// native sound off, `$morse` in every Agent row layout, after a backup.
fn setup(opts: &Options) -> Result<(), String> {
    let path = herdr_config_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let edited = hconfig::setup(&text).map_err(|e| {
        format!(
            "{} needs a manual edit ({e}): set [ui.sound] enabled = false and add \"$morse\" after \"state_icon\" in every Agent row layout",
            path.display()
        )
    })?;
    let mut backup = None;
    if edited != text {
        // A symlinked config (stow, home-manager's out-of-store links) is
        // edited where it really lives; one in the Nix store is read-only.
        let target = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if let Err(e) = writable(&target) {
            let proposed = opts.state.join("config.toml.proposed");
            std::fs::create_dir_all(&opts.state).map_err(|e| e.to_string())?;
            std::fs::write(&proposed, &edited).map_err(|e| e.to_string())?;
            let shown = if target == path {
                path.display().to_string()
            } else {
                format!("{} (a link to {})", path.display(), target.display())
            };
            return Err(format!(
                "Your Herdr config {shown} is read-only ({e}), so setup changed nothing. It is probably generated, for example by a Nix module. Make these two changes where it is defined: set [ui.sound] enabled = false, and add \"$morse\" after \"state_icon\" in every Agent row layout. The fully edited file is at {}. Then run setup again.",
                proposed.display()
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if !text.is_empty() {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let to = target.with_extension(format!("toml.morse-backup-{secs}"));
            std::fs::write(&to, &text).map_err(|e| e.to_string())?;
            backup = Some(to);
        }
        std::fs::write(&target, &edited).map_err(|e| e.to_string())?;
    }
    let morse = config_path().ok_or("no plugin config dir (HERDR_PLUGIN_CONFIG_DIR)")?;
    let mut config = match std::fs::read(&morse) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("{}: {e}", morse.display()))?,
        Err(_) => json!({}),
    };
    let object = config
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", morse.display()))?;
    object.insert("native_sound_disabled".into(), json!(true));
    // The finish message promises a start on the next agent change, which
    // only the autostart hooks deliver; keep an explicit opt-out.
    let autostart = object
        .entry("autostart")
        .or_insert(json!(true))
        .as_bool()
        .unwrap_or(false);
    if let Some(parent) = morse.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&morse, format!("{config:#}\n")).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(refusal_marker(opts));
    let start = if autostart {
        "Morse starts with the next agent change."
    } else {
        "autostart is off in morse.json, so run the watch action to start Morse."
    };
    let body = if edited == text {
        format!("Your config was already set. {start}")
    } else {
        format!("Choose \"reload config\" in the Herdr menu to apply it. {start}")
    };
    let _ = rpc(
        &opts.socket,
        "notification.show",
        json!({"title":"Morse is set up","body":body,"sound":"none"}),
    );
    println!(
        "{}",
        json!({"config":path,"changed":edited != text,"backup":backup,"morse_config":morse})
    );
    Ok(())
}

fn refusal_marker(opts: &Options) -> PathBuf {
    opts.state
        .join(format!("{}.refusal-shown", endpoint_key(&opts.socket)))
}

// Agent events retry ensure-watch constantly, so explain the refusal on
// screen once per server rather than on every status change.
fn notify_refusal(opts: &Options) {
    let marker = refusal_marker(opts);
    if marker.exists() || std::fs::create_dir_all(&opts.state).is_err() {
        return;
    }
    let body = "Turn off Herdr's own sounds ([ui.sound] enabled = false), then add {\"native_sound_disabled\": true} to morse.json. See the herdr-morse README.";
    let shown = rpc(
        &opts.socket,
        "notification.show",
        json!({"title":"Morse cues are off","body":body,"sound":"none"}),
    );
    if shown.is_ok() {
        let _ = std::fs::write(marker, b"");
    }
}

fn watch(opts: &Options) -> Result<(), String> {
    if opts.audio && !opts.acknowledged {
        return Err("refusing audio: set [ui.sound] enabled=false on EVERY attached client, then pass --native-sound-disabled or HERDR_MORSE_NATIVE_SOUND_DISABLED=1. Stock cannot verify client-local configuration; this is your explicit acknowledgement, not automatic detection".into());
    }
    if let Some(path) = local_sound_on(opts).filter(|_| opts.audio) {
        return Err(format!(
            "refusing audio: Herdr's own sounds are on in {}; set [ui.sound] enabled = false or run the setup action",
            path.display()
        ));
    }
    if opts.audio && audio::player().is_none() {
        return Err(if cfg!(target_os = "macos") {
            "missing /usr/bin/afplay".into()
        } else {
            "no WAV player on PATH: install paplay (PulseAudio), pw-play (PipeWire), aplay (ALSA) or ffplay".into()
        });
    }
    let ownership = Ownership::context(&opts.command)?;
    let service = Service::bind(opts)?;
    let _ = std::fs::remove_file(stopped_marker(opts));
    let trace = Trace::new(opts.trace.clone())?;
    trace.warning("client-local native sound must remain disabled on every attached client");
    if audio::decoder().is_none() {
        trace.warning(
            "no cue decoder (ffmpeg) on PATH: custom non-WAV cues fall back to the bundled cues",
        );
    }
    let state = Arc::new(Mutex::new(engine::State::new(false)));
    engine::lock(&state).apply(engine::Message::Hello {
        protocol: 1,
        client_id: "stock-adapter-internal".into(),
        cues: opts.cues.clone(),
        native_sound_enabled: false,
    })?;
    if let Some(record) = &opts.record {
        audio::private_dir(record)?;
    }
    let guard = OwnershipGuard::start(opts.socket.clone(), ownership, state.clone())?;
    // Earlier builds sorted the sidebar themselves; give it back to Herdr.
    clear_view(&opts.socket);
    let player = audio::Audio::new(
        state.clone(),
        trace.clone(),
        opts.state.clone(),
        opts.record.clone(),
        pcm::note(0),
    );
    let mut worker = PlayerTask {
        state: state.clone(),
        thread: Some(
            std::thread::Builder::new()
                .name("morse-audio".into())
                .spawn(move || player.run())
                .map_err(|e| e.to_string())?,
        ),
    };
    STOP.store(false, Ordering::Relaxed);
    let parent = unsafe { getppid() };
    let previous_signals = unsafe {
        (
            signal(2, interrupted as *const () as usize),
            signal(15, interrupted as *const () as usize),
        )
    };
    let _remotes = remote::Remotes::start(opts, &trace);
    let mut reconciler = Reconciler::persistent(
        opts.state
            .join(format!("{}.identity.json", endpoint_key(&opts.socket))),
    );
    let mut watch = Watch::default();
    let mut baseline = true;
    let mut last_read = Instant::now() - POLL;
    let mut health = "connecting".to_owned();
    let mut metadata_state = Metadata::default();
    let mut ownership_epoch = 0;
    let mut ownership_paused = true;
    let mut force = true;
    let fingerprint = config_fingerprint();
    let mut last_config_check = Instant::now();
    let mut reload = false;
    let result: Result<(), String> = (|| {
        loop {
            audio::cleanup_confirmed()?;
            if last_config_check.elapsed() >= Duration::from_secs(1) {
                last_config_check = Instant::now();
                if config_fingerprint() != fingerprint {
                    trace.event(json!({"event":"stock_config_reload"}));
                    reload = true;
                    break;
                }
            }
            if STOP.load(Ordering::Relaxed)
                || unsafe { getppid() } != parent
                || service.control(&health, reconciler.revision, opts)?
            {
                break;
            }
            let ownership = guard
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if ownership.revoked {
                trace.warning(&ownership.detail);
                break;
            }
            if !ownership.valid {
                health = ownership.detail;
                ownership_paused = true;
                baseline = true;
                force = true;
                std::thread::sleep(Duration::from_millis(60));
                continue;
            }
            if ownership_paused || ownership_epoch != ownership.epoch {
                ownership_paused = false;
                ownership_epoch = ownership.epoch;
                baseline = true;
                force = true;
            }
            if watch.lost() {
                watch = Watch::default();
                baseline = true;
                force = true;
                engine::lock(&state).apply(engine::Message::Snapshot {
                    revision: reconciler.revision,
                    baseline: true,
                    client_active: false,
                    agents: Vec::new(),
                })?;
            }
            let mut publication_pumped = false;
            if force || watch.dirty() || last_read.elapsed() >= POLL {
                force = false;
                last_read = Instant::now();
                let update: Result<(), String> = (|| {
                    let (snap, started, changed) = watch.read(&opts.socket, RPC_TIMEOUT)?;
                    baseline |= started;
                    force |= changed;
                    let labels = snap
                        .agents
                        .iter()
                        .zip(reconciler.assignments(&snap.agents, opts.mode))
                        .map(|(a, (_, label))| (a.pane_id.clone(), opts.sidebar.show(&label)))
                        .collect();
                    metadata_state.sync(labels, &snap, Instant::now());
                    publication_pumped = true;
                    metadata_state.pump(&opts.socket, &trace, || {
                        !STOP.load(Ordering::Relaxed)
                            && unsafe { getppid() } == parent
                            && guard.allows(ownership_epoch)
                    });
                    let ownership = guard.latest.lock().unwrap_or_else(|e| e.into_inner());
                    if !ownership.valid || ownership.epoch != ownership_epoch {
                        baseline = true;
                        force = true;
                        return Ok(());
                    }
                    reconciler.reconcile_labeled(
                        &snap.agents,
                        baseline,
                        opts,
                        &state,
                        &trace,
                        Some(&metadata_state),
                    )?;
                    baseline = false;
                    let degraded = metadata_state.degraded(Instant::now());
                    health = format!(
                        "watching stock {}; metadata degraded panes={degraded}",
                        snap.version
                    );
                    Ok(())
                })();
                if let Err(error) = update {
                    trace.warning(&format!("reconcile paused: {error}"));
                    health = format!("reconnecting: {error}");
                    watch = Watch::default();
                    baseline = true;
                    engine::lock(&state).apply(engine::Message::Snapshot {
                        revision: reconciler.revision,
                        baseline: true,
                        client_active: false,
                        agents: Vec::new(),
                    })?;
                }
            }
            if !publication_pumped && !baseline {
                metadata_state.pump(&opts.socket, &trace, || {
                    !STOP.load(Ordering::Relaxed)
                        && unsafe { getppid() } == parent
                        && guard.allows(ownership_epoch)
                });
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        Ok(())
    })();
    pause_audio(&state);
    drop(watch);
    drop(guard);
    let stopped = worker.stop().and_then(|()| audio::cleanup_confirmed());
    // A reload keeps labels in place; the re-executed watcher republishes
    // them before their TTL lapses.
    if !reload {
        metadata_state.cleanup(&opts.socket);
        clear_view(&opts.socket);
    }
    unsafe {
        signal(2, previous_signals.0);
        signal(15, previous_signals.1);
    }
    trace.event(json!({"event":"stock_stopped","metadata_expiry_ms":TTL.as_millis() as u64,"reload":reload}));
    stopped?;
    result?;
    drop(service);
    if reload {
        use std::os::unix::process::CommandExt;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        // exec keeps the PID, so Herdr still sees the same running action.
        let error = std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .exec();
        return Err(format!("config reload exec failed: {error}"));
    }
    Ok(())
}

pub fn run() -> Result<(), String> {
    let mut opts = options()?;
    // One server reached by two spellings of its path must share one watcher.
    if let Ok(socket) = opts.socket.canonicalize() {
        opts.socket = socket;
    }
    if matches!(opts.command.as_str(), "help" | "--help" | "-h") {
        println!(
            "herdr-morse watch|ensure-watch|restart|stop|status|doctor|setup [--socket PATH] [--state-dir PATH] [--mode auto|spaces|priority|identity] [--native-sound-disabled] [--done-cue PATH] [--request-cue PATH] [--global-cue PATH] [--event-log PATH] [--record-dir PATH] [--mute-agent NAME] [--include-droid]\nwatch/restart stay foreground. HERDR_SOCKET_PATH required; HERDR_PLUGIN_STATE_DIR shared by actions. HERDR_MORSE_MODE sets mode. HERDR_MORSE_NATIVE_SOUND_DISABLED=1 acknowledges disabling native audio on every client. See README for setup and stock API gaps."
        );
        return Ok(());
    }
    if opts.socket.as_os_str().is_empty() {
        return Err("set HERDR_SOCKET_PATH or --socket to the stock server socket".into());
    }
    if let Some(parent) = opts.state.parent()
        && !parent.exists()
    {
        return Err(format!(
            "state parent {} does not exist; create it first",
            parent.display()
        ));
    }
    audio::private_dir(&opts.state)?;
    match opts.command.as_str() {
        "watch" => watch(&opts),
        "ensure-watch" => ensure_watch(&opts),
        "restart" => {
            control(&opts, true)?;
            watch(&opts)
        }
        "stop" => {
            std::fs::write(stopped_marker(&opts), b"").map_err(|e| e.to_string())?;
            control(&opts, true)
        }
        "status" => control(&opts, false),
        "setup" => setup(&opts),
        "doctor" => {
            let snap = snapshot(&opts.socket)?;
            let (config_path, config) = local_config(herdr_config_path());
            let (local_sound, missing) = match &config {
                Ok(r) => (
                    json!(if r.sound == hconfig::Sound::Off {
                        "off"
                    } else {
                        "on"
                    }),
                    json!(
                        r.layouts
                            .iter()
                            .filter(|l| !l.has_morse)
                            .map(|l| &l.name)
                            .collect::<Vec<_>>()
                    ),
                ),
                Err(e) => (json!(format!("unreadable: {e}")), json!(null)),
            };
            println!(
                "{}",
                json!({"stock_version":snap.version,"agents":snap.agents.len(),"socket":opts.socket,"state_dir":opts.state,
                "herdr_bin_path":env_path("HERDR_BIN_PATH"),"transport":"public Unix JSON socket; no Herdr CLI subprocess",
                "autostart":opts.autostart,"event_log":opts.trace,"record_dir":opts.record,
                "native_audio_acknowledged_not_verified":opts.acknowledged,"herdr_config":config_path,"native_sound_in_local_config":local_sound,"layouts_missing_morse":missing,"native_audio_requirement":"[ui.sound] enabled=false on EVERY attached local/remote client; stock cannot inspect client config",
                "player":audio::player().map(|(p, _)| p),"decoder_for_non_wav_cues":audio::decoder(),
                "cue_candidates_done":opts.cues.paths(engine::Kind::Done),"cue_candidates_request":opts.cues.paths(engine::Kind::Request),
                "mode":format!("{:?}", opts.mode).to_lowercase(),"suppress_focused_done":opts.suppress_focused_done,
                "sidebar_requirement":"put $morse after the state icon in the first expanded Agent row AND every rows_by_agent override; letters follow the grouped order",
                "gaps":["labels are per server; agents from several machines in one client can share a label","remote servers need a watcher on that machine","native sound guard is explicit user acknowledgement, not config verification"]})
            );
            Ok(())
        }
        _ => Err(format!("unknown command {}", opts.command)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn agent(id: &str, pane: &str, seq: u64, status: &str, completion: Option<u64>) -> PublicAgent {
        PublicAgent {
            terminal_id: id.into(),
            pane_id: pane.into(),
            agent: Some("claude".into()),
            agent_session: None,
            agent_status: status.into(),
            state_change_seq: seq,
            completion_seq: completion,
            tokens: HashMap::new(),
        }
    }
    fn opts() -> Options {
        Options {
            command: "watch".into(),
            socket: "/tmp/test.sock".into(),
            state: "/tmp/unused".into(),
            mode: Mode::Position,
            sidebar: Sidebar::Letter,
            suppress_focused_done: true,
            acknowledged: true,
            autostart: false,
            cues: Default::default(),
            trace: None,
            record: None,
            muted: HashSet::new(),
            herdr_config: None,
            audio: true,
            remote_machines: false,
            machines_file: None,
        }
    }
    fn state() -> Mutex<engine::State> {
        let mut s = engine::State::new(false);
        s.apply(engine::Message::Hello {
            protocol: 1,
            client_id: "test".into(),
            cues: Default::default(),
            native_sound_enabled: false,
        })
        .unwrap();
        Mutex::new(s)
    }
    #[test]
    fn setup_tells_writable_configs_from_read_only_ones() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("morse-writable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = dir.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let file = store.join("config.toml");
        std::fs::write(&file, "x").unwrap();
        assert!(writable(&file).is_ok());
        assert!(writable(&dir.join("new/herdr/config.toml")).is_ok());
        // Like the Nix store: a read-only file in a read-only folder.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o555)).unwrap();
        let file_err = writable(&file);
        let dir_err = writable(&store.join("missing.toml"));
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        if audio::uid() != 0 {
            assert!(file_err.is_err());
            assert!(dir_err.is_err());
        }
    }
    #[test]
    fn stop_accepts_owner_exit_without_acknowledgement() {
        let dir = std::env::temp_dir().join(format!(
            "morse-stop-race-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        audio::private_dir(&dir).unwrap();
        let mut opts = opts();
        opts.state = dir.clone();
        let service = Service::bind(&opts).unwrap();
        let client = std::thread::spawn(move || control(&opts, true));
        let start = Instant::now();
        let (mut socket, _) = loop {
            match service.listener.accept() {
                Ok(socket) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(2) =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(error) => panic!("control accept: {error}"),
            }
        };
        let request = crate::frame(&mut BufReader::new(&mut socket))
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&request).unwrap()["op"],
            "stop"
        );
        drop(socket);
        drop(service);
        client.join().unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn recovered_ownership_rejects_stale_epoch_publication() {
        let state = Arc::new(state());
        let guard = OwnershipGuard::start("/tmp/unused".into(), None, state.clone()).unwrap();
        let captured_epoch = 0;
        assert!(guard.allows(captured_epoch));
        {
            let mut status = guard.latest.lock().unwrap();
            status.valid = false;
            status.epoch += 1;
            pause_audio(&state);
            status.valid = true;
        }
        let snap = Snapshot {
            version: "0.9.5".into(),
            agents: vec![agent("terminal", "w1:p1", 1, "idle", None)],
            panes: vec![Pane {
                pane_id: "w1:p1".into(),
            }],
        };
        let mut metadata = Metadata::default();
        metadata.sync(vec![("w1:p1".into(), "A".into())], &snap, Instant::now());
        let trace = Trace::new(None).unwrap();
        for _ in 0..2 {
            metadata.pump(
                Path::new("/tmp/never-contact-stale-epoch.sock"),
                &trace,
                || guard.allows(captured_epoch),
            );
            assert_eq!(metadata.panes["w1:p1"].failures, 0);
            assert!(metadata.panes["w1:p1"].published.is_none());
        }
        let fresh_epoch = guard.latest.lock().unwrap().epoch;
        let mut reconciler = Reconciler::new();
        reconciler
            .reconcile(&snap.agents, true, &opts(), &state, &trace)
            .unwrap();
        assert!(guard.allows(fresh_epoch));
        assert!(!guard.allows(captured_epoch));
        assert!(engine::lock(&state).queue.is_empty());
    }
    #[test]
    fn rpc_reads_buffered_response_after_peer_closes() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        writeln!(peer, "{}", json!({"id":"morse","result":{"type":"pong"}})).unwrap();
        drop(peer);
        let result =
            deadline_response(&mut BufReader::new(socket), Instant::now() + RPC_TIMEOUT).unwrap();
        assert_eq!(result["type"], "pong");
    }
    #[test]
    fn labels_follow_api_order_and_expand_without_id_sorting() {
        let (mut r, s, o, t) = (
            Reconciler::new(),
            state(),
            opts(),
            Trace::new(None).unwrap(),
        );
        let a = agent("z", "w1:p2", 1, "working", None);
        let b = agent("a", "w1:p1", 2, "idle", None);
        assert_eq!(
            r.reconcile(&[a.clone(), b.clone()], true, &o, &s, &t)
                .unwrap(),
            vec![("w1:p2".into(), "A".into()), ("w1:p1".into(), "B".into())]
        );
        assert_eq!(r.reconcile(&[b, a], false, &o, &s, &t).unwrap()[0].1, "A");
        assert_eq!(label(35), "9");
        assert_eq!(label(36), "AA");
        assert!(pcm::valid_label(&label(16_383)));
    }
    #[test]
    fn audio_off_keeps_letters_and_plays_nothing() {
        let (mut r, s, mut o, t) = (
            Reconciler::new(),
            state(),
            opts(),
            Trace::new(None).unwrap(),
        );
        o.audio = false;
        r.reconcile(&[agent("t", "w1:p1", 1, "working", None)], true, &o, &s, &t)
            .unwrap();
        let labels = r
            .reconcile(
                &[agent("t", "w1:p1", 9, "blocked", None)],
                false,
                &o,
                &s,
                &t,
            )
            .unwrap();
        assert_eq!(labels[0].1, "A");
        assert!(engine::lock(&s).queue.is_empty());
    }
    #[test]
    fn a_listener_plays_the_letter_the_remote_shows() {
        let (mut r, s, o, t) = (
            Reconciler::new(),
            state(),
            opts(),
            Trace::new(None).unwrap(),
        );
        r.listen = true;
        let mut lettered = agent("t", "w1:p1", 1, "working", None);
        // The remote shows code; the letter is what plays.
        lettered.tokens.insert("morse".into(), "−•−".into());
        let plain = agent("u", "w1:p2", 1, "working", None);
        r.reconcile(&[lettered.clone(), plain.clone()], true, &o, &s, &t)
            .unwrap();
        lettered.state_change_seq = 5;
        lettered.agent_status = "blocked".into();
        r.reconcile(&[lettered, plain.clone()], false, &o, &s, &t)
            .unwrap();
        let state = engine::lock(&s);
        let job = state.queue.front().unwrap().clone();
        assert_eq!(state.resolve(&job).unwrap().label.as_deref(), Some("K"));
        drop(state);
        let mut plain = plain;
        plain.state_change_seq = 6;
        plain.agent_status = "blocked".into();
        engine::lock(&s).queue.clear();
        r.reconcile(&[plain], false, &o, &s, &t).unwrap();
        let state = engine::lock(&s);
        let job = state.queue.front().unwrap().clone();
        assert_eq!(state.resolve(&job).unwrap().label, None);
    }
    #[test]
    fn app_global_sequence_gaps_and_completion_evidence() {
        let (mut r, s, o, t) = (
            Reconciler::new(),
            state(),
            opts(),
            Trace::new(None).unwrap(),
        );
        r.reconcile(&[agent("t", "w1:p1", 7, "working", None)], true, &o, &s, &t)
            .unwrap();
        assert!(engine::lock(&s).queue.is_empty());
        r.reconcile(
            &[agent("t", "w1:p1", 90, "blocked", None)],
            false,
            &o,
            &s,
            &t,
        )
        .unwrap();
        assert_eq!(
            engine::lock(&s).queue.front().unwrap().kind,
            engine::Kind::Request
        );
        r.reconcile(&[agent("t", "w1:p1", 104, "idle", None)], false, &o, &s, &t)
            .unwrap();
        assert!(engine::lock(&s).queue.is_empty());
        let done = agent("t", "w1:p1", 220, "done", Some(220));
        r.reconcile(std::slice::from_ref(&done), false, &o, &s, &t)
            .unwrap();
        r.reconcile(&[done], false, &o, &s, &t).unwrap();
        assert_eq!(engine::lock(&s).queue.len(), 1);
        assert_eq!(
            engine::lock(&s).queue.front().unwrap().kind,
            engine::Kind::Done
        );
    }
    #[test]
    fn late_identity_moving_terminal_reuse_and_reconnect_are_safe() {
        let (mut r, s, mut o, t) = (
            Reconciler::new(),
            state(),
            opts(),
            Trace::new(None).unwrap(),
        );
        o.mode = Mode::Identity;
        r.reconcile(&[], true, &o, &s, &t).unwrap();
        let mut a = agent("terminal", "w1:p1", 5, "working", None);
        r.reconcile(&[a.clone()], false, &o, &s, &t).unwrap();
        assert_eq!(engine::lock(&s).queue.len(), 1);
        a.agent_session = Some(json!({"value":"session","source":"first"}));
        a.pane_id = "w2:p7".into();
        r.reconcile(&[a.clone()], false, &o, &s, &t).unwrap();
        assert_eq!(engine::lock(&s).queue.len(), 1);
        a.agent_session = Some(json!({"value":"session","source":"enriched"}));
        r.reconcile(&[a.clone()], false, &o, &s, &t).unwrap();
        assert_eq!(engine::lock(&s).queue.len(), 1);
        r.reconcile(&[a.clone()], true, &o, &s, &t).unwrap();
        assert!(engine::lock(&s).queue.is_empty());
        r.reconcile(&[], false, &o, &s, &t).unwrap();
        let labels = r
            .reconcile(
                &[agent("replacement", "w2:p7", 800, "done", Some(800))],
                false,
                &o,
                &s,
                &t,
            )
            .unwrap();
        assert_eq!(labels[0].1, "A");
        assert!(
            engine::lock(&s)
                .queue
                .iter()
                .all(|j| j.kind == engine::Kind::Startup)
        );
    }
    #[test]
    fn subscriptions_drain_buffered_events_and_mark_events_lost() {
        let path = PathBuf::from(format!(
            "/tmp/morse-sub-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let (release, held) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request: Value = serde_json::from_slice(
                &crate::frame(&mut BufReader::new(&mut socket))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(request["method"], "events.subscribe");
            assert_eq!(request["params"]["subscriptions"][0]["pane_id"], "w1:p1");
            writeln!(
                socket,
                "{}\n{}\n{}",
                json!({"id":"morse","result":{"type":"subscription_started"}}),
                json!({"event":"pane.agent_status_changed"}),
                json!({"id":"morse","error":{"code":"events_lost"}})
            )
            .unwrap();
            let _ = held.recv_timeout(Duration::from_secs(3));
        });
        let sub = Subscription::start(
            &path,
            vec![json!({"type":"pane.agent_status_changed","pane_id":"w1:p1"})],
            RPC_TIMEOUT,
        )
        .unwrap();
        let start = Instant::now();
        while !sub.lost() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sub.lost());
        assert!(sub.dirty());
        drop(sub);
        release.send(()).unwrap();
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn metadata_uses_only_owned_token_and_ttl() {
        let path = PathBuf::from(format!(
            "/tmp/morse-meta-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for expected in [json!("B"), Value::Null] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let request: Value = serde_json::from_slice(
                    &crate::frame(&mut BufReader::new(&mut socket))
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(request["method"], "pane.report_metadata");
                assert_eq!(
                    request["params"],
                    json!({"pane_id":"w1:p1","source":SOURCE,"tokens":{"morse":expected},"ttl_ms":TTL.as_millis() as u64})
                );
                writeln!(
                    socket,
                    "{}",
                    json!({"id":"morse","result":{"type":"pane_metadata_reported"}})
                )
                .unwrap();
            }
        });
        metadata(&path, "w1:p1", Some("B"), TTL, RPC_TIMEOUT).unwrap();
        metadata(&path, "w1:p1", None, TTL, RPC_TIMEOUT).unwrap();
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn ensure_watch_invokes_an_ordinary_action_then_returns() {
        let dir = PathBuf::from(format!(
            "/tmp/morse-ensure-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        audio::private_dir(&dir).unwrap();
        let mut o = opts();
        o.state = dir.clone();
        o.socket = dir.join("server.sock");
        let listener = UnixListener::bind(&o.socket).unwrap();
        let watcher_path = o.state.join(format!("{}.lock", endpoint_key(&o.socket)));
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request: Value = serde_json::from_slice(
                &crate::frame(&mut BufReader::new(&mut socket))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(request["method"], "plugin.action.invoke");
            assert_eq!(request["params"], json!({"action_id":"herdr.morse.watch"}));
            let owner = lockfile(&watcher_path).unwrap();
            owner.try_lock().unwrap();
            writeln!(socket, "{}", json!({"id":"morse","result":{"type":"plugin_action_invoked","log":{"status":"running","log_id":"test-log"}}})).unwrap();
            let _ = rx.recv_timeout(Duration::from_secs(3));
            drop(owner);
        });
        ensure_watch(&o).unwrap();
        ensure_watch(&o).unwrap();
        tx.send(()).unwrap();
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
    fn fixture_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "morse-{name}-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
    fn read_request(socket: &mut UnixStream) -> Value {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        serde_json::from_slice(&crate::frame(&mut BufReader::new(socket)).unwrap().unwrap())
            .unwrap()
    }
    fn public_snapshot(agents: Vec<PublicAgent>) -> Snapshot {
        Snapshot {
            version: "fixture".into(),
            panes: agents
                .iter()
                .map(|a| Pane {
                    pane_id: a.pane_id.clone(),
                })
                .collect(),
            agents,
        }
    }
    fn fixture_owner(action: &str) -> (Ownership, Value) {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
        let result = json!({"type":"plugin_list","plugins":[{
            "plugin_id":"herdr.morse","enabled":true,"plugin_root":root,"version":"0.1.0","platforms":[std::env::consts::OS],
            "actions":[{"id":action,"command":[executable,action]}]
        }]});
        (
            Ownership {
                root,
                executable,
                action: action.into(),
                args: vec![action.into()],
                fingerprint: None,
            },
            result,
        )
    }
    fn wait_until(mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "fixture condition timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn independent_cli_and_actual_entry_action_ownership() {
        assert_eq!(Ownership::action_id(None, None, "watch").unwrap(), None);
        assert_eq!(
            Ownership::action_id(Some("herdr.morse"), None, "watch").unwrap(),
            None
        );
        assert!(Ownership::action_id(Some("other"), Some("watch"), "watch").is_err());
        assert!(Ownership::action_id(Some("herdr.morse"), Some("watch"), "restart").is_err());
        assert_eq!(
            Ownership::action_id(Some("herdr.morse"), Some("restart"), "restart")
                .unwrap()
                .as_deref(),
            Some("restart")
        );
        for action in ["watch", "restart"] {
            let (mut owner, result) = fixture_owner(action);
            assert!(owner.check(result.clone()).unwrap());
            assert!(owner.check(result.clone()).unwrap());
            for field in ["enabled", "version", "plugin_root", "actions"] {
                let mut changed = result.clone();
                changed["plugins"][0][field] = match field {
                    "enabled" => json!(false),
                    "version" => json!("replacement"),
                    "plugin_root" => json!("/"),
                    _ => json!([]),
                };
                assert!(!owner.check(changed).unwrap(), "{field}");
            }
            for field in ["command", "platforms"] {
                let mut changed = result.clone();
                changed["plugins"][0]["actions"][0][field] = json!(["changed"]);
                assert!(!owner.check(changed).unwrap());
            }
            let mut changed = result.clone();
            changed["plugins"][0]["platforms"] = json!(["windows"]);
            assert!(!owner.check(changed).unwrap());
            assert!(
                !owner
                    .check(json!({"type":"plugin_list","plugins":[]}))
                    .unwrap()
            );
            assert!(
                owner
                    .check(json!({"type":"plugin_list","plugins":[{"enabled":true}]}))
                    .is_err()
            );
            assert!(owner.check(json!({"type":"wrong","plugins":[]})).is_err());
        }
    }
    #[test]
    fn ownership_worker_unknown_cancels_and_recovery_requires_silent_baseline() {
        let path = fixture_path("guard");
        let listener = UnixListener::bind(&path).unwrap();
        let (owner, valid) = fixture_owner("restart");
        let mut disabled = valid.clone();
        disabled["plugins"][0]["enabled"] = json!(false);
        let server = std::thread::spawn(move || {
            for result in [valid.clone(), json!({"type":"malformed"}), valid, disabled] {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                assert_eq!(request["method"], "plugin.list");
                assert_eq!(request["params"], json!({"plugin_id":"herdr.morse"}));
                writeln!(socket, "{}", json!({"id":"morse","result":result})).unwrap();
            }
        });
        let state = Arc::new(state());
        let trace = Trace::new(None).unwrap();
        let mut r = Reconciler::new();
        let o = opts();
        let guard = OwnershipGuard::start(path.clone(), Some(owner), state.clone()).unwrap();
        wait_until(|| guard.latest.lock().unwrap().valid);
        r.reconcile(
            &[agent("t", "w1:p1", 7, "working", None)],
            true,
            &o,
            &state,
            &trace,
        )
        .unwrap();
        r.reconcile(
            &[agent("t", "w1:p1", 90, "blocked", None)],
            false,
            &o,
            &state,
            &trace,
        )
        .unwrap();
        let job = engine::lock(&state).queue.front().unwrap().clone();
        guard.thread.as_ref().unwrap().thread().unpark();
        wait_until(|| !guard.latest.lock().unwrap().valid);
        assert!(engine::lock(&state).resolve(&job).is_none());
        assert!(engine::lock(&state).queue.is_empty());
        assert!(!engine::lock(&state).shutdown);
        let epoch = guard.latest.lock().unwrap().epoch;
        assert!(epoch > 0);
        guard.thread.as_ref().unwrap().thread().unpark();
        wait_until(|| guard.latest.lock().unwrap().valid);
        assert_eq!(guard.latest.lock().unwrap().epoch, epoch);
        r.reconcile(
            &[agent("t", "w1:p1", 200, "done", Some(200))],
            true,
            &o,
            &state,
            &trace,
        )
        .unwrap();
        assert!(engine::lock(&state).queue.is_empty());
        guard.thread.as_ref().unwrap().thread().unpark();
        wait_until(|| guard.latest.lock().unwrap().revoked);
        assert!(!guard.latest.lock().unwrap().valid);
        drop(guard);
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn rejected_metadata_is_local_backed_off_and_plain_cues_survive() {
        let path = fixture_path("rejected");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for (pane, response) in [
                (
                    "w1:p1",
                    json!({"id":"morse","error":{"code":"metadata_token_limit"}}),
                ),
                (
                    "w1:p2",
                    json!({"id":"morse","result":{"type":"pane_metadata_reported"}}),
                ),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                assert_eq!(request["params"]["pane_id"], pane);
                writeln!(socket, "{response}").unwrap();
            }
        });
        let mut snap = public_snapshot(vec![
            agent("bad", "w1:p1", 7, "working", None),
            agent("healthy", "w1:p2", 8, "working", None),
        ]);
        let labels = vec![("w1:p1".into(), "A".into()), ("w1:p2".into(), "B".into())];
        let mut m = Metadata::default();
        let trace = Trace::new(None).unwrap();
        m.sync(labels.clone(), &snap, Instant::now());
        m.pump(&path, &trace, || true);
        server.join().unwrap();
        assert_eq!(m.panes["w1:p1"].failures, 1);
        let retry = m.panes["w1:p1"].next_attempt;
        assert!(!m.ready("w1:p1", "A", Instant::now()));
        assert!(m.ready("w1:p2", "B", Instant::now()));
        let (mut r, s, o) = (Reconciler::new(), state(), opts());
        r.reconcile_labeled(&snap.agents, true, &o, &s, &trace, Some(&m))
            .unwrap();
        snap.agents[0].agent_status = "blocked".into();
        snap.agents[0].state_change_seq = 90;
        snap.agents[1].agent_status = "done".into();
        snap.agents[1].state_change_seq = 104;
        snap.agents[1].completion_seq = Some(104);
        snap.agents[1].tokens.insert("morse".into(), "B".into());
        m.sync(labels, &snap, Instant::now());
        assert_eq!(m.panes["w1:p1"].next_attempt, retry);
        r.reconcile_labeled(&snap.agents, false, &o, &s, &trace, Some(&m))
            .unwrap();
        let state = engine::lock(&s);
        assert_eq!(state.queue.len(), 2);
        assert!(
            state
                .queue
                .iter()
                .any(|job| job.kind == engine::Kind::Request
                    && state.resolve(job).unwrap().label.is_none())
        );
        assert!(state.queue.iter().any(|job| job.kind == engine::Kind::Done
            && state.resolve(job).unwrap().label.as_deref() == Some("B")));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn a_startup_waits_for_its_letter_to_be_published() {
        let path = fixture_path("late-letter");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            assert_eq!(request["method"], "pane.report_metadata");
            assert_eq!(request["params"]["pane_id"], "w1:p1");
            writeln!(socket, "{}", json!({"id":"morse","result":{}})).unwrap();
        });
        let (mut r, s, o, t) = (
            Reconciler::new(),
            state(),
            opts(),
            Trace::new(None).unwrap(),
        );
        let mut m = Metadata::default();
        r.reconcile_labeled(&[], true, &o, &s, &t, Some(&m))
            .unwrap();
        let mut codex = agent("codex", "w1:p1", 3, "working", None);
        codex.agent = Some("codex".into());
        let snap = public_snapshot(vec![codex]);
        m.sync(vec![("w1:p1".into(), "A".into())], &snap, Instant::now());
        // Herdr lists the agent before the watcher has written its letter.
        r.reconcile_labeled(&snap.agents, false, &o, &s, &t, Some(&m))
            .unwrap();
        assert!(engine::lock(&s).queue.is_empty());
        m.pump(&path, &t, || true);
        server.join().unwrap();
        r.reconcile_labeled(&snap.agents, false, &o, &s, &t, Some(&m))
            .unwrap();
        let state = engine::lock(&s);
        assert_eq!(state.queue.len(), 1);
        let job = state.queue.front().unwrap();
        assert_eq!(job.kind, engine::Kind::Startup);
        assert_eq!(state.resolve(job).unwrap().label.as_deref(), Some("A"));
        assert_eq!(state.waiting(), 0);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn slow_metadata_is_budgeted_rotates_and_yields_to_snapshots_and_stop() {
        let path = fixture_path("slow");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for pane in ["w1:p0", "w1:p1"] {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                assert_eq!(request["method"], "pane.report_metadata");
                assert_eq!(request["params"]["pane_id"], pane);
                std::thread::sleep(Duration::from_millis(150));
                writeln!(socket, "{}", json!({"id":"morse","result":{}})).unwrap();
                let (mut socket, _) = listener.accept().unwrap();
                assert_eq!(read_request(&mut socket)["method"], "session.snapshot");
                writeln!(socket, "{}", json!({"id":"morse","result":{"snapshot":{"version":"fixture",
                    "panes":[{"pane_id":"w1:p19"}],"agents":[{"terminal_id":"t19","pane_id":"w1:p19","agent":"claude",
                        "agent_session":null,"agent_status":"blocked","state_change_seq":90,"completion_seq":null,"tokens":{}}]}}})).unwrap();
            }
        });
        let snap = public_snapshot(
            (0..20)
                .map(|i| agent(&format!("t{i}"), &format!("w1:p{i}"), 1, "working", None))
                .collect(),
        );
        let labels = snap
            .agents
            .iter()
            .enumerate()
            .map(|(i, a)| (a.pane_id.clone(), label(i)))
            .collect();
        let trace = Trace::new(None).unwrap();
        let mut m = Metadata::default();
        m.sync(labels, &snap, Instant::now());
        let (mut r, s, o) = (Reconciler::new(), state(), opts());
        r.reconcile_labeled(&snap.agents, true, &o, &s, &trace, Some(&m))
            .unwrap();
        for count in 1..=2 {
            let start = Instant::now();
            m.pump(&path, &trace, || true);
            assert!(start.elapsed() < Duration::from_secs(1));
            assert_eq!(
                m.panes.values().filter(|p| p.published.is_some()).count(),
                count
            );
            let updated = snapshot(&path).unwrap();
            r.reconcile_labeled(&updated.agents, false, &o, &s, &trace, Some(&m))
                .unwrap();
            assert_eq!(engine::lock(&s).queue.len(), 1);
            assert_eq!(
                engine::lock(&s).queue.front().unwrap().kind,
                engine::Kind::Request
            );
        }
        let start = Instant::now();
        m.pump(&path, &trace, || false);
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(m.rotation.len(), 20);
        assert_eq!(m.degraded(Instant::now()), 18);
        assert!(!m.ready(
            "w1:p0",
            "A",
            Instant::now() + TTL + Duration::from_millis(1)
        ));
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn a_letter_this_side_did_not_write_is_foreign() {
        let agent = |pane: &str, morse: Option<&str>| {
            let mut tokens = json!({});
            if let Some(m) = morse {
                tokens["morse"] = json!(m);
            }
            serde_json::from_value::<PublicAgent>(json!({
                "pane_id": pane, "terminal_id": pane, "agent": "claude",
                "agent_status": "idle", "state_change_seq": 1, "tokens": tokens
            }))
            .unwrap()
        };
        let snap = |agents| Snapshot {
            version: "fixture".into(),
            agents,
            panes: Vec::new(),
        };
        let mut m = Metadata::default();
        // Nothing written yet: whatever shows is no reason to hold back.
        assert!(!m.foreign(&snap(vec![agent("w1:p1", Some("A"))])));
        m.panes.insert(
            "w1:p1".into(),
            Publication {
                desired: Some("•−".into()),
                observed: None,
                published: Some(("•−".into(), Instant::now())),
                failures: 0,
                next_attempt: Instant::now(),
            },
        );
        assert!(!m.foreign(&snap(vec![agent("w1:p1", Some("•−"))])));
        // Expired or never shown.
        assert!(!m.foreign(&snap(vec![agent("w1:p1", None)])));
        assert!(!m.foreign(&snap(vec![agent("w1:p2", Some("−•••"))])));
        assert!(m.foreign(&snap(vec![agent("w1:p1", Some("A"))])));
    }
    #[test]
    fn cleanup_rejection_retries_locally_then_expires_without_global_reset() {
        let path = fixture_path("cleanup");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            assert_eq!(read_request(&mut socket)["method"], "pane.get");
            writeln!(
                socket,
                "{}",
                json!({"id":"morse","error":{"code":"pane_not_found"}})
            )
            .unwrap();
        });
        let mut m = Metadata::default();
        m.rotation.push_back("w1:p1".into());
        m.panes.insert(
            "w1:p1".into(),
            Publication {
                desired: Some("A".into()),
                observed: Some("A".into()),
                published: Some(("A".into(), Instant::now())),
                failures: 0,
                next_attempt: Instant::now(),
            },
        );
        let snap = Snapshot {
            version: "fixture".into(),
            agents: Vec::new(),
            panes: vec![Pane {
                pane_id: "w1:p1".into(),
            }],
        };
        m.sync(Vec::new(), &snap, Instant::now());
        m.pump(&path, &Trace::new(None).unwrap(), || true);
        assert_eq!(m.panes["w1:p1"].failures, 1);
        assert!(m.panes["w1:p1"].published.is_some());
        m.sync(
            Vec::new(),
            &snap,
            Instant::now() + TTL + Duration::from_millis(1),
        );
        assert!(m.panes.is_empty());
        assert!(m.rotation.is_empty());
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn metadata_coalesces_latest_labels_and_identity_slots_are_unique() {
        let snap = public_snapshot(
            (0..1000)
                .map(|i| agent(&format!("t{i}"), &format!("w1:p{i}"), 1, "working", None))
                .collect(),
        );
        let r = Reconciler::new();
        let assignments = r.assignments(&snap.agents, Mode::Identity);
        assert_eq!(
            assignments
                .iter()
                .map(|(slot, _)| slot)
                .collect::<HashSet<_>>()
                .len(),
            1000
        );
        assert_eq!(assignments.last().unwrap().0, 999);
        let mut m = Metadata::default();
        m.sync(vec![("w1:p0".into(), "A".into())], &snap, Instant::now());
        m.sync(vec![("w1:p0".into(), "Z".into())], &snap, Instant::now());
        assert_eq!(m.rotation.len(), 1);
        assert_eq!(m.panes.len(), 1);
        assert_eq!(m.panes["w1:p0"].desired.as_deref(), Some("Z"));
        assert!(!m.ready("w1:p0", "Z", Instant::now()));
    }
    #[test]
    fn a_new_watcher_keeps_the_letters_already_shown() {
        for (index, label) in [(0, "A"), (35, "9"), (36, "AA"), (1331, "99"), (1332, "AAA")] {
            assert_eq!(super::label(index), label);
            assert_eq!(slot(label), Some(index));
        }
        assert_eq!(slot("a"), None);
        // Another computer already showed C and A; the newcomer gets B, the
        // lowest free letter, and a duplicate A loses its claim.
        let mut agents: Vec<_> = ["t0", "t1", "t2", "t3"]
            .iter()
            .enumerate()
            .map(|(i, t)| agent(t, &format!("w1:p{i}"), 1, "working", None))
            .collect();
        agents[0].tokens.insert("morse".into(), "−•−•".into());
        agents[1].tokens.insert("morse".into(), "A".into());
        agents[3].tokens.insert("morse".into(), "•−".into());
        let r = Reconciler::new();
        let labels: Vec<_> = r
            .assignments(&agents, Mode::Identity)
            .into_iter()
            .map(|(_, label)| label)
            .collect();
        assert_eq!(labels, ["C", "A", "B", "D"]);
        // Position mode ignores what is shown.
        let labels: Vec<_> = r
            .assignments(&agents, Mode::Position)
            .into_iter()
            .map(|(_, label)| label)
            .collect();
        assert_eq!(labels, ["A", "B", "C", "D"]);
    }
    #[test]
    fn rpc_whole_response_deadline_rejects_trickle_frames() {
        let path = fixture_path("trickle");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket);
            for _ in 0..10 {
                if socket.write_all(b" ").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        });
        let start = Instant::now();
        assert!(rpc(&path, "plugin.list", json!({"plugin_id":"herdr.morse"})).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn strict_scoped_subscriptions_and_owned_token_patch() {
        assert!(
            topology()
                .iter()
                .all(|v| v["type"] != "pane.agent_status_changed")
        );
        assert_ne!(endpoint_key(Path::new("/a")), endpoint_key(Path::new("/b")));
        assert!(parse_mode("position").is_ok_and(|m| m == Mode::Position));
        assert!(parse_mode("identity").is_ok_and(|m| m == Mode::Identity));
        // Morse no longer sorts the sidebar, so a sort-shaped mode is an error.
        for gone in ["auto", "grouped", "priority", "bogus"] {
            assert!(parse_mode(gone).is_err());
        }
    }
    #[test]
    fn done_is_skipped_only_for_a_finish_herdr_saw() {
        let (o, t) = (opts(), Trace::new(None).unwrap());
        // Seen: Herdr reports the finish as idle, so Done is skipped, but a
        // later request still plays.
        let (mut r, s) = (Reconciler::new(), state());
        r.reconcile(&[agent("t", "w1:p1", 7, "working", None)], true, &o, &s, &t)
            .unwrap();
        r.reconcile(
            &[agent("t", "w1:p1", 20, "idle", Some(20))],
            false,
            &o,
            &s,
            &t,
        )
        .unwrap();
        assert!(engine::lock(&s).queue.is_empty());
        r.reconcile(
            &[agent("t", "w1:p1", 30, "blocked", None)],
            false,
            &o,
            &s,
            &t,
        )
        .unwrap();
        assert_eq!(
            engine::lock(&s).queue.front().unwrap().kind,
            engine::Kind::Request
        );
        // Unseen: another tab, or the terminal window was not focused.
        let (mut r, s) = (Reconciler::new(), state());
        r.reconcile(&[agent("t", "w1:p1", 7, "working", None)], true, &o, &s, &t)
            .unwrap();
        r.reconcile(
            &[agent("t", "w1:p1", 20, "done", Some(20))],
            false,
            &o,
            &s,
            &t,
        )
        .unwrap();
        assert_eq!(
            engine::lock(&s).queue.front().unwrap().kind,
            engine::Kind::Done
        );
        // With suppression off, a seen finish plays too.
        let (mut r, s, mut o) = (Reconciler::new(), state(), opts());
        o.suppress_focused_done = false;
        r.reconcile(&[agent("t", "w1:p1", 7, "working", None)], true, &o, &s, &t)
            .unwrap();
        r.reconcile(
            &[agent("t", "w1:p1", 20, "idle", Some(20))],
            false,
            &o,
            &s,
            &t,
        )
        .unwrap();
        assert_eq!(
            engine::lock(&s).queue.front().unwrap().kind,
            engine::Kind::Done
        );
    }
    #[test]
    fn identity_slots_survive_a_restart_by_agent_session() {
        let store = std::env::temp_dir().join(format!(
            "morse-identity-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (s, mut o, t) = (state(), opts(), Trace::new(None).unwrap());
        o.mode = Mode::Identity;
        let with_session = |id: &str, pane: &str, session: &str| {
            let mut a = agent(id, pane, 1, "idle", None);
            a.agent_session =
                Some(json!({"source":"hook","agent":"claude","kind":"session_id","value":session}));
            a
        };
        let mut first = Reconciler::persistent(store.clone());
        let labels = first
            .reconcile(
                &[
                    with_session("t1", "w1:p1", "s1"),
                    with_session("t2", "w1:p2", "s2"),
                ],
                true,
                &o,
                &s,
                &t,
            )
            .unwrap();
        assert_eq!(labels[1].1, "B");
        drop(first);
        let mut second = Reconciler::persistent(store.clone());
        let labels = second
            .reconcile(&[with_session("t9", "w2:p1", "s2")], true, &o, &s, &t)
            .unwrap();
        assert_eq!(labels, vec![("w2:p1".into(), "B".into())]);
        std::fs::remove_file(store).unwrap();
    }
}
