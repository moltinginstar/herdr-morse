use crate::Trace;
use crate::engine::{Job, Kind, Resolved, State};
use crate::pcm;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

static CLEANUP_CONFIRMED: AtomicBool = AtomicBool::new(true);

pub fn cleanup_confirmed() -> Result<(), String> {
    if CLEANUP_CONFIRMED.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err("audio watchdog cleanup was not acknowledged; native audio handoff refused".into())
    }
}

pub struct OwnedChild(Child, PathBuf);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        if self.0.wait().is_ok() {
            if std::fs::remove_file(&self.1).is_err() {
                CLEANUP_CONFIRMED.store(false, Ordering::Release);
            }
        } else {
            CLEANUP_CONFIRMED.store(false, Ordering::Release);
        }
    }
}

struct TempFile(PathBuf);
impl TempFile {
    fn persist(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn ledger(dir: &Path) -> Result<(VecDeque<String>, bool), String> {
    let path = dir.join("audio-completed.json");
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((VecDeque::new(), false)),
        Err(e) => return Err(e.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(1_100_001)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    match serde_json::from_slice::<VecDeque<String>>(&bytes) {
        Ok(ids) if bytes.len() <= 1_100_000 && ids.len() <= 256 => Ok((ids, false)),
        _ => Ok((VecDeque::new(), true)),
    }
}

fn save_ledger(dir: &Path, ids: &VecDeque<String>) -> Result<(), String> {
    let nonce = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let temp = TempFile(dir.join(format!("ledger-{}-{nonce}.tmp", std::process::id())));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temp.0).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut file, ids).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&temp.0, dir.join("audio-completed.json")).map_err(|e| e.to_string())?;
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}

fn frames(reader: impl Read + Send + 'static) -> Receiver<Value> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        while let Ok(Some(line)) = crate::frame(&mut reader) {
            let Ok(value) = serde_json::from_slice(&line) else {
                break;
            };
            if tx.send(value).is_err() {
                break;
            }
        }
    });
    rx
}

fn reply(value: Value) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{value}")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

// Players for the composed WAV, first available wins. The Linux list mirrors
// Herdr's own, plus aplay: it is unsafe for Herdr's MP3 cues but fine here,
// because the plugin only ever plays 24 kHz PCM WAV.
#[cfg(target_os = "macos")]
const PLAYERS: &[(&str, &[&str])] = &[("/usr/bin/afplay", &[])];
#[cfg(not(target_os = "macos"))]
const PLAYERS: &[(&str, &[&str])] = &[
    ("paplay", &[]),
    ("pw-play", &[]),
    ("aplay", &["-q"]),
    ("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
];
/// Slack past a cue's length before a player is presumed hung.
const PLAYBACK_MARGIN_SECS: f64 = 5.0;
/// A cold ffmpeg start can take seconds on a loaded Linux host.
const DECODE_TIMEOUT_MS: u64 = 10_000;
#[cfg(target_os = "macos")]
const DECODER: &str = "/usr/bin/afconvert";
#[cfg(not(target_os = "macos"))]
const DECODER: &str = "ffmpeg";

fn executable(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return runnable(Path::new(name)).then(|| PathBuf::from(name));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| runnable(path))
}

/// The native WAV player this host would use, with its fixed arguments.
pub fn player() -> Option<(PathBuf, &'static [&'static str])> {
    PLAYERS
        .iter()
        .find_map(|(name, args)| Some((executable(name)?, *args)))
}

/// The decoder for cues that are not already 24 kHz mono PCM WAV.
pub fn decoder() -> Option<PathBuf> {
    executable(DECODER)
}

fn decode_command(decoder: PathBuf, input: &str, output: &str) -> Command {
    let mut cmd = Command::new(decoder);
    if cfg!(target_os = "macos") {
        cmd.args(["-f", "WAVE", "-d", "LEI16@24000", "-c", "1", input, output]);
    } else {
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-i",
            input,
        ]);
        cmd.args([
            "-ac",
            "1",
            "-ar",
            "24000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
            output,
        ]);
    }
    cmd
}

// This process alone owns the stable lock inode and native children. EOF must
// kill/reap the child before dropping the lock, including helper SIGKILL.
pub fn watchdog() -> Result<(), String> {
    let mut args = std::env::args().skip(2);
    let dir = PathBuf::from(args.next().ok_or("watchdog requires state directory")?);
    let id = args.next().ok_or("watchdog requires event id")?;
    private_dir(&dir)?;
    let input = frames(std::io::stdin());
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock = opts
        .open(dir.join("audio.lock"))
        .map_err(|e| e.to_string())?;
    loop {
        match input.try_recv() {
            Err(TryRecvError::Empty) => {}
            _ => return Ok(()),
        }
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let native_marker = dir.join("audio-native-active.json");
    match std::fs::symlink_metadata(&native_marker) {
        Ok(_) => return Err("unconfirmed native audio owner; inspect audio-native-active.json and verify cleanup before recovery".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let (mut ids, corrupt) = ledger(&dir)?;
    if corrupt {
        save_ledger(&dir, &ids)?;
    }
    reply(json!({"ready":true,"duplicate":ids.contains(&id),"ledger_recovered":corrupt}))?;
    if ids.contains(&id) {
        return Ok(());
    }
    let mut native: Option<(OwnedChild, Instant, Duration, bool)> = None;
    loop {
        match input.try_recv() {
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
            Ok(command) => {
                if command["op"] == "cancel" {
                    drop(native.take());
                    cleanup_confirmed()?;
                    reply(json!({"cancelled":true}))?;
                    continue;
                }
                if native.is_some() {
                    return Err("native child already running".into());
                }
                let play = command["op"] == "play";
                let path = command["path"].as_str().ok_or("missing native path")?;
                let mut cmd = match command["op"].as_str() {
                    Some("play") => match player() {
                        Some((program, args)) => {
                            let mut cmd = Command::new(program);
                            cmd.args(args).arg(path);
                            cmd
                        }
                        None => {
                            reply(json!({"error":"no WAV player found on PATH"}))?;
                            continue;
                        }
                    },
                    Some("decode") => match decoder() {
                        Some(decoder) => decode_command(
                            decoder,
                            path,
                            command["output"].as_str().ok_or("missing decode output")?,
                        ),
                        None => {
                            reply(
                                json!({"error":format!("{DECODER} not found; only 24 kHz mono 16-bit WAV cues can play")}),
                            )?;
                            continue;
                        }
                    },
                    _ => return Err("invalid watchdog operation".into()),
                };
                let mut marker_options = OpenOptions::new();
                marker_options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    marker_options.mode(0o600);
                }
                let mut marker_file = marker_options
                    .open(&native_marker)
                    .map_err(|e| e.to_string())?;
                let marker = TempFile(native_marker.clone());
                writeln!(marker_file, "{}", json!({"watchdog_pid":std::process::id(),"event_id":id,"operation":command["op"]}))
                    .map_err(|e| e.to_string())?;
                marker_file.sync_all().map_err(|e| e.to_string())?;
                match cmd
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => {
                        let pid = child.id();
                        native = Some((
                            OwnedChild(child, marker.persist()),
                            Instant::now(),
                            Duration::from_millis(
                                command["timeout_ms"].as_u64().unwrap_or(2000).min(120_000),
                            ),
                            play,
                        ));
                        reply(json!({"pid":pid}))?;
                    }
                    Err(e) => reply(json!({"error":format!("native spawn: {e}")}))?,
                }
            }
        }
        if let Some((child, start, timeout, play)) = native.as_mut() {
            if start.elapsed() > *timeout {
                drop(native.take());
                cleanup_confirmed()?;
                reply(json!({"error":"native operation timed out"}))?;
            } else if let Some(status) = child.0.try_wait().map_err(|e| e.to_string())? {
                let success = status.success();
                let completed = *play && success;
                drop(native.take());
                cleanup_confirmed()?;
                if completed {
                    while ids.len() >= 256 {
                        ids.pop_front();
                    }
                    ids.push_back(id.clone());
                    save_ledger(&dir, &ids)?;
                }
                reply(json!({"success":success,"completed":completed}))?;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(native);
    drop(lock);
    cleanup_confirmed()
}

struct Watchdog {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
}
impl Watchdog {
    fn start(dir: &Path, id: &str) -> Result<Self, String> {
        let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        cmd.arg("--audio-watchdog")
            .arg(dir)
            .arg(id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let input = child.stdin.take();
        let output = frames(child.stdout.take().ok_or("watchdog stdout missing")?);
        Ok(Self {
            child,
            input,
            output,
        })
    }
    fn send(&mut self, value: Value) -> Result<(), String> {
        writeln!(self.input.as_mut().ok_or("watchdog closed")?, "{value}")
            .map_err(|e| e.to_string())
    }
    fn cancel(&mut self) -> Result<(), String> {
        self.send(json!({"op":"cancel"}))?;
        loop {
            match self.output.recv().map_err(|e| e.to_string())? {
                value if value["cancelled"] == true => return Ok(()),
                _ => {}
            }
        }
    }
    fn poll(&self) -> Result<Option<Value>, String> {
        match self.output.try_recv() {
            Ok(value) => {
                if let Some(error) = value["error"].as_str() {
                    return Err(error.into());
                }
                Ok(Some(value))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err("audio watchdog exited".into()),
        }
    }
}
impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.input.take());
        // Never kill the lock owner: it must reap native children before exit.
        if !self.child.wait().is_ok_and(|status| status.success()) {
            CLEANUP_CONFIRMED.store(false, Ordering::Release);
        }
    }
}

pub struct Audio {
    state: Arc<Mutex<State>>,
    trace: Trace,
    dir: PathBuf,
    record_dir: Option<PathBuf>,
    /// The Morse tone, which tells machines apart.
    pitch: f64,
    cache: VecDeque<(PathBuf, u64, SystemTime, Vec<u8>)>,
}

impl Audio {
    pub fn new(
        state: Arc<Mutex<State>>,
        trace: Trace,
        dir: PathBuf,
        record_dir: Option<PathBuf>,
        pitch: f64,
    ) -> Self {
        Self {
            state,
            trace,
            dir,
            record_dir,
            pitch,
            cache: VecDeque::new(),
        }
    }

    fn resolved(&self, job: &Job) -> Option<Resolved> {
        if cleanup_confirmed().is_err() {
            return None;
        }
        crate::engine::lock(&self.state).resolve(job)
    }
    fn valid(&self, job: &Job, label: &Option<String>) -> bool {
        self.resolved(job)
            .is_some_and(|current| current.label == *label)
    }
    fn temp(&mut self, extension: &str) -> Result<TempFile, String> {
        // One counter for the whole process: the local and remote players
        // share the directory, so per-player numbering would collide.
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = self.dir.join(format!(
            "{}-{}.{extension}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed) + 1
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).map_err(|e| e.to_string())?;
        Ok(TempFile(path))
    }

    fn lock(&self, job: &Job) -> Result<Option<(Watchdog, bool)>, String> {
        cleanup_confirmed()?;
        let watchdog = Watchdog::start(&self.dir, &job.event_id)?;
        self.trace.event(
            json!({"event":"watchdog_start","event_id":job.event_id,"pid":watchdog.child.id()}),
        );
        loop {
            if job.expired() || self.resolved(job).is_none() {
                return Ok(None);
            }
            if let Some(ready) = watchdog.poll()? {
                if ready["ready"] != true {
                    return Err("invalid watchdog readiness".into());
                }
                if ready["ledger_recovered"] == true {
                    self.trace.warning(
                        "corrupt audio completion ledger reset; bounded dedup history lost",
                    );
                }
                return Ok(Some((watchdog, ready["duplicate"] == true)));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn decode(
        &mut self,
        watchdog: &mut Watchdog,
        path: &Path,
        job: &Job,
        label: &Option<String>,
    ) -> Result<Vec<u8>, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("cue {}: {e}", path.display()))?;
        if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
            return Err("cue must be a regular file <=8MiB".into());
        }
        let modified = meta.modified().map_err(|e| e.to_string())?;
        if let Some((_, _, _, pcm)) = self
            .cache
            .iter()
            .find(|(p, len, time, _)| p == path && *len == meta.len() && *time == modified)
        {
            return Ok(pcm.clone());
        }
        // Cues that already are 24 kHz mono PCM WAV, like the bundled ones,
        // need no native decoder; that keeps ffmpeg optional on Linux.
        let bytes = std::fs::read(path).map_err(|e| format!("cue {}: {e}", path.display()))?;
        if let Ok(pcm) = pcm::decode_wav(&bytes) {
            self.trace
                .event(json!({"event":"decode_direct","event_id":job.event_id,"source":path}));
            self.cache_cue(path, meta.len(), modified, &pcm);
            return Ok(pcm);
        }
        let output = self.temp("decode.wav")?;
        watchdog.send(
            json!({"op":"decode","path":path,"output":output.0,"timeout_ms":DECODE_TIMEOUT_MS}),
        )?;
        let mut pid = 0;
        let start = Instant::now();
        let result: Result<Vec<u8>, String> = (|| {
            loop {
                if !self.valid(job, label) {
                    return Err("decode cancelled: state/label/lifetime changed".into());
                }
                if start.elapsed() > Duration::from_secs(2)
                    || std::fs::metadata(&output.0)
                        .is_ok_and(|m| m.len() > (pcm::MAX_CUE + 4096) as u64)
                {
                    return Err("cue decode exceeds 2s/8s decoded PCM bound".into());
                }
                match watchdog.poll()? {
                    Some(value) if value["pid"].is_u64() => {
                        pid = value["pid"].as_u64().ok_or("missing decoder pid")?;
                        self.trace.event(json!({"event":"decode_start","event_id":job.event_id,"pid":pid,"source":path,"wav":output.0}));
                    }
                    Some(value) if value["success"] == true => break,
                    Some(_) => {
                        return Err(format!("selected cue {} cannot decode", path.display()));
                    }
                    None => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            let mut bytes = Vec::new();
            File::open(&output.0)
                .map_err(|e| e.to_string())?
                .take((pcm::MAX_CUE + 4097) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > pcm::MAX_CUE + 4096 {
                return Err("decoded WAV exceeds bound".into());
            }
            pcm::decode_wav(&bytes)
        })();
        self.trace.event(json!({"event":if result.is_ok(){"decode_end"}else{"decode_cancel"},"event_id":job.event_id,"pid":pid,"error":result.as_ref().err()}));
        let pcm = result?;
        self.cache_cue(path, meta.len(), modified, &pcm);
        Ok(pcm)
    }

    fn cache_cue(&mut self, path: &Path, len: u64, modified: SystemTime, pcm: &[u8]) {
        if self.cache.len() == 4 {
            self.cache.pop_front();
        }
        self.cache
            .push_back((path.to_owned(), len, modified, pcm.to_vec()));
    }

    fn play(&mut self, job: &Job) -> Result<bool, String> {
        if !crate::engine::lock(&self.state).active {
            let until = Instant::now() + Duration::from_millis(100);
            while Instant::now() < until {
                if self.resolved(job).is_none() {
                    return Ok(false);
                }
                if crate::engine::lock(&self.state).active {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let Some((mut watchdog, duplicate)) = self.lock(job)? else {
            self.trace
                .event(json!({"event":"cancel","stage":"lock_wait","event_id":job.event_id}));
            return Ok(false);
        };
        if duplicate {
            self.trace
                .event(json!({"event":"duplicate","stage":"host_lock","event_id":job.event_id}));
            return Ok(true);
        }
        let Some(current) = self.resolved(job) else {
            return Ok(false);
        };
        let cue = if job.kind == Kind::Startup {
            Vec::new()
        } else {
            let path = current
                .cues
                .paths(job.kind)
                .into_iter()
                .next()
                .ok_or("host did not provide selected cue path")?;
            match self.decode(&mut watchdog, Path::new(&path), job, &current.label) {
                Ok(cue) => cue,
                Err(error) => {
                    if !self.valid(job, &current.label) {
                        return Ok(false);
                    }
                    let builtin = match job.kind {
                        Kind::Done => current.cues.done.as_ref(),
                        Kind::Request => current.cues.request.as_ref(),
                        Kind::Startup => None,
                    }
                    .filter(|builtin| **builtin != path);
                    let Some(builtin) = builtin else {
                        return Err(error);
                    };
                    self.trace
                        .warning(&format!("{error}; trying host builtin {}", builtin));
                    watchdog.cancel()?;
                    if !self.valid(job, &current.label) {
                        return Ok(false);
                    }
                    match self.decode(&mut watchdog, Path::new(builtin), job, &current.label) {
                        Ok(cue) => cue,
                        Err(_) if !self.valid(job, &current.label) => return Ok(false),
                        Err(error) => return Err(error),
                    }
                }
            }
        };
        if !self.valid(job, &current.label) {
            self.trace
                .event(json!({"event":"cancel","stage":"compose","event_id":job.event_id}));
            return Ok(false);
        }
        let latest = self
            .resolved(job)
            .ok_or("state changed before composition")?;
        let wav = pcm::compose(latest.label.as_deref(), self.pitch, &cue)?;
        let temp = self.temp("play.wav")?;
        std::fs::write(&temp.0, &wav).map_err(|e| e.to_string())?;
        let path = if let Some(dir) = &self.record_dir {
            let path = dir.join(temp.0.file_name().ok_or("missing WAV filename")?);
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&path)
                .and_then(|mut f| f.write_all(&wav))
                .map_err(|e| e.to_string())?;
            path
        } else {
            temp.0.clone()
        };
        self.trace.event(json!({"event":"resolved","event_id":job.event_id,"kind":format!("{:?}",job.kind),"key":job.key,"label":latest.label,"revision":latest.revision,"wav":path,"pcm_bytes":wav.len()-44,"sample_rate":pcm::RATE,"gap_samples":if latest.label.is_some() && !cue.is_empty(){pcm::UNIT}else{0}}));
        if !self.valid(job, &latest.label) {
            return Ok(false);
        }
        let mut pid = 0;
        let started = Instant::now();
        // Players finish after the last sample has drained, which takes ~2 s on
        // PulseAudio and longer on Bluetooth or network sinks.
        let deadline = Duration::from_secs_f64(
            (wav.len() - 44) as f64 / (pcm::RATE * 2) as f64 + PLAYBACK_MARGIN_SECS,
        );
        watchdog.send(json!({"op":"play","path":path,"timeout_ms":deadline.as_millis() as u64}))?;
        loop {
            if !self.valid(job, &latest.label) || started.elapsed() > deadline {
                let reason = if started.elapsed() > deadline {
                    "playback_timeout"
                } else {
                    "state_label_or_shutdown"
                };
                drop(watchdog);
                self.trace.event(json!({"event":"play_cancel","event_id":job.event_id,"pid":pid,"reason":reason}));
                return Ok(false);
            }
            match watchdog.poll()? {
                Some(value) if value["pid"].is_u64() => {
                    pid = value["pid"].as_u64().ok_or("missing player pid")?;
                    self.trace.event(json!({"event":"play_start","event_id":job.event_id,"pid":pid,"wav":path,"label":latest.label,"revision":latest.revision}));
                }
                Some(value) => {
                    self.trace.event(json!({"event":"play_end","event_id":job.event_id,"pid":pid,"success":value["success"]}));
                    if value["completed"] != true {
                        return Err("audio player did not complete".into());
                    }
                    return Ok(true);
                }
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    pub fn run(mut self) {
        loop {
            if let Err(error) = cleanup_confirmed() {
                self.trace.warning(&error);
                let _ = crate::engine::lock(&self.state).apply(crate::engine::Message::Shutdown);
                break;
            }
            let job = {
                let mut s = crate::engine::lock(&self.state);
                if s.shutdown {
                    break;
                }
                s.queue.pop_front()
            };
            if let Some(job) = job {
                let label = self.resolved(&job).map(|current| current.label);
                match self.play(&job) {
                    Ok(true) => crate::engine::lock(&self.state).complete(&job),
                    Ok(false) => {
                        let mut state = crate::engine::lock(&self.state);
                        if !state.retry(job.clone()) {
                            state.abandon(&job);
                        }
                    }
                    Err(error) => {
                        self.trace
                            .warning(&format!("audio {}: {error}", job.event_id));
                        let mut state = crate::engine::lock(&self.state);
                        if state
                            .resolve(&job)
                            .is_some_and(|current| Some(current.label) != label)
                            && state.retry(job.clone())
                        {
                            continue;
                        }
                        state.abandon(&job);
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.trace.event(json!({"event":"audio_stopped"}));
    }
}

pub fn private_dir(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("directory {}: {e}", path.display())),
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("state/record directory must not be a symlink".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != uid() || meta.mode() & 0o077 != 0 {
            return Err(
                "state/record directory must be owned by current uid with mode 0700".into(),
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}
#[cfg(not(unix))]
pub fn uid() -> u32 {
    0
}
