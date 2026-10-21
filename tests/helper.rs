use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
static SERIAL: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "herdr-morse-test-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(path)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("retained helper failure artifacts: {}", self.0.display());
            return;
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Helper(Child);
impl Helper {
    fn start(dir: &Dir, name: &str) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_herdr-morse"))
                .args([
                    "--state-dir",
                    dir.0.to_str().unwrap(),
                    "--event-log",
                    dir.0.join(format!("{name}.jsonl")).to_str().unwrap(),
                    "--record-dir",
                    dir.0.join("records").to_str().unwrap(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }
    fn send(&mut self, v: Value) {
        if let Err(error) = writeln!(self.0.stdin.as_mut().unwrap(), "{v}") {
            let status = self.wait();
            let mut stderr = String::new();
            if let Some(mut pipe) = self.0.stderr.take() {
                std::io::Read::read_to_string(&mut pipe, &mut stderr).unwrap();
            }
            panic!(
                "helper {} input failed: {error}; status={status}; message={v}; stderr={stderr}",
                self.0.id()
            );
        }
    }
    fn hello(&mut self, native: bool, cues: Value) {
        self.send(json!({"type":"hello","protocol":1,"client_id":format!("test{}",self.0.id()),"cues":cues,"native_sound_enabled":native}));
        let mut line = String::new();
        BufReader::new(self.0.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let configure: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(configure["type"], "configure");
        assert_eq!(configure["protocol"], 1);
        assert_eq!(
            configure["alphabet"],
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
        );
    }
    fn eof(&mut self) {
        drop(self.0.stdin.take());
    }
    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "helper failed to stop promptly");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn snapshot(rev: u64, baseline: bool, agents: Vec<Value>) -> Value {
    json!({"type":"snapshot","revision":rev,"baseline":baseline,"client_active":true,"agents":agents})
}
fn agent(key: &str, label: Option<&str>, seq: u64, status: &str) -> Value {
    json!({"key":key,"endpoint":"local","boot_id":"testboot","pane_id":"w:p","agent":"pi","session":null,"label":label,"status":status,"state_seq":seq,"completion_seq":null,"online":true,"local":true})
}
fn records(dir: &Dir, name: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.0.join(format!("{name}.jsonl")))
        .unwrap_or_default()
        .lines()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect()
}

#[cfg(unix)]
fn await_matching(dir: &Dir, name: &str, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(value) = records(dir, name).into_iter().find(&predicate) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "missing event: {:?}",
            records(dir, name)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn cue_file(dir: &Dir, name: &str, sample: i16) -> PathBuf {
    cue_file_at(dir, name, sample, 24000)
}

/// A mono 16-bit WAV at `rate`; anything but 24 kHz needs the native decoder.
#[cfg(unix)]
fn cue_file_at(dir: &Dir, name: &str, sample: i16, rate: u32) -> PathBuf {
    let path = dir.0.join(name);
    let pcm: Vec<u8> = (0..rate / 10).flat_map(|_| sample.to_le_bytes()).collect();
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&[1, 0, 1, 0]);
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&[2, 0, 16, 0]);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    std::fs::write(&path, wav).unwrap();
    path
}

#[cfg(unix)]
fn request(h: &mut Helper, id: &str) {
    h.send(json!({"type":"notification","event_id":id,"key":"a","kind":"request","state_seq":2,"revision":1}));
}

#[cfg(unix)]
fn blocked(h: &mut Helper, label: &str, cues: Value) {
    h.hello(false, cues);
    h.send(snapshot(
        1,
        true,
        vec![agent("a", Some(label), 2, "blocked")],
    ));
}

#[cfg(unix)]
fn pid_alive(pid: u64) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
fn await_reaped(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while pid_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "native PID {pid} survived helper teardown"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn real_helper_configure_native_guard_and_eof() {
    let dir = Dir::new();
    let mut h = Helper::start(&dir, "guard");
    h.hello(true, json!({}));
    h.send(snapshot(1, true, vec![]));
    h.send(snapshot(
        2,
        false,
        vec![agent("a", Some("A"), 1, "blocked")],
    ));
    h.send(json!({"type":"notification","event_id":"guard-request","key":"a","kind":"request","state_seq":1,"revision":2}));
    h.eof();
    assert!(h.wait().success());
    let trace = records(&dir, "guard");
    assert!(trace.iter().any(|v| v["decision"] == "native_sound_guard"));
    assert!(!trace.iter().any(|v| v["event"] == "play_start"));
}

#[test]
fn real_helpers_concurrently_create_shared_private_record_directory() {
    let dir = Dir::new();
    let mut helpers: Vec<_> = (0..8)
        .map(|i| Helper::start(&dir, &format!("concurrent-{i}")))
        .collect();
    for h in &mut helpers {
        h.hello(false, json!({}));
    }
    for h in &mut helpers {
        h.eof();
        assert!(h.wait().success());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.0.join("records"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}

#[test]
fn real_helper_malformed_protocol_exits_without_stdout_noise() {
    let dir = Dir::new();
    let mut h = Helper::start(&dir, "bad");
    h.send(json!({"type":"hello","protocol":99,"client_id":"bad","cues":{},"native_sound_enabled":false}));
    h.eof();
    assert!(!h.wait().success());
    use std::io::Read;
    let mut stdout = String::new();
    h.0.stdout
        .as_mut()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(stdout.is_empty());
}

#[cfg(unix)]
fn await_event(dir: &Dir, name: &str, event: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = records(dir, name).into_iter().find(|v| v["event"] == event) {
            return v;
        }
        assert!(
            Instant::now() < deadline,
            "no {event}: {:?}",
            records(dir, name)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn real_player_startup_eof_cancels_owned_child() {
    let dir = Dir::new();
    let mut h = Helper::start(&dir, "cancel");
    h.hello(false, json!({}));
    h.send(snapshot(1, true, vec![]));
    h.send(snapshot(
        2,
        false,
        vec![agent("a", Some("99999999"), 1, "working")],
    ));
    let start = await_event(&dir, "cancel", "play_start");
    let pid = start["pid"].as_u64().unwrap();
    let at = Instant::now();
    h.eof();
    assert!(h.wait().success());
    assert!(at.elapsed() < Duration::from_secs(1));
    assert!(
        records(&dir, "cancel")
            .iter()
            .any(|v| v["event"] == "play_cancel")
    );
    assert!(
        !Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[test]
fn real_abnormal_watchdog_exit_refuses_clean_shutdown_acknowledgement() {
    let dir = Dir::new();
    let cue = cue_file(&dir, "cue.wav", 50);
    let lock = std::fs::File::create(dir.0.join("audio.lock")).unwrap();
    lock.lock().unwrap();
    let mut h = Helper::start(&dir, "watchdog-crash");
    blocked(&mut h, "E", json!({"request":cue}));
    request(&mut h, "watchdog-crash");
    let watchdog = await_matching(&dir, "watchdog-crash", |v| v["event"] == "watchdog_start");
    let pid = watchdog["pid"].as_u64().unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    h.eof();
    assert!(
        !h.wait().success(),
        "unacknowledged watchdog cleanup must fail helper shutdown"
    );
    assert!(
        !records(&dir, "watchdog-crash")
            .iter()
            .any(|v| v["event"] == "play_start")
    );
    drop(lock);
}

#[cfg(unix)]
#[test]
fn real_watchdog_sigkill_during_playback_blocks_all_successors() {
    let dir = Dir::new();
    let cue = cue_file(&dir, "cue.wav", 100);
    let mut a = Helper::start(&dir, "owner-lost");
    blocked(&mut a, "99999999", json!({"request":cue}));
    request(&mut a, "owner-lost");
    let start = await_matching(&dir, "owner-lost", |v| v["event"] == "play_start");
    let player = start["pid"].as_u64().unwrap();
    struct PlayerCleanup(u64);
    impl Drop for PlayerCleanup {
        fn drop(&mut self) {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", &self.0.to_string()])
                .stderr(Stdio::null())
                .status();
        }
    }
    let cleanup = PlayerCleanup(player);
    let watchdog = await_matching(&dir, "owner-lost", |v| v["event"] == "watchdog_start");
    let pid = watchdog["pid"].as_u64().unwrap();
    request(&mut a, "must-not-start-after-owner-loss");
    assert!(
        Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    await_matching(&dir, "owner-lost", |v| v["event"] == "audio_stopped");
    assert!(dir.0.join("audio-native-active.json").is_file());
    assert_eq!(
        records(&dir, "owner-lost")
            .iter()
            .filter(|v| v["event"] == "watchdog_start")
            .count(),
        1
    );
    let mut b = Helper::start(&dir, "blocked-successor");
    blocked(&mut b, "E", json!({"request":cue}));
    request(&mut b, "blocked-successor");
    await_matching(&dir, "blocked-successor", |v| v["event"] == "audio_stopped");
    assert!(
        !records(&dir, "blocked-successor")
            .iter()
            .any(|v| v["event"] == "play_start")
    );
    a.eof();
    b.eof();
    assert!(!a.wait().success());
    assert!(!b.wait().success());
    drop(cleanup);
    await_reaped(player);
}

#[cfg(unix)]
#[test]
fn real_helper_sigkill_reaps_player_before_cross_helper_handoff() {
    let dir = Dir::new();
    let cue = cue_file(&dir, "cue.wav", 100);
    let mut a = Helper::start(&dir, "crash");
    let mut b = Helper::start(&dir, "successor");
    blocked(&mut a, "99999999", json!({"request":cue}));
    blocked(&mut b, "E", json!({"request":cue}));
    request(&mut a, "crash-handoff");
    let start = await_matching(&dir, "crash", |v| v["event"] == "play_start");
    let player = start["pid"].as_u64().unwrap();
    assert!(pid_alive(player));
    request(&mut b, "crash-handoff");
    a.0.kill().unwrap();
    a.0.wait().unwrap();
    await_matching(&dir, "successor", |v| v["event"] == "play_start");
    assert!(
        !pid_alive(player),
        "successor unlocked before old player was reaped"
    );
    await_matching(&dir, "successor", |v| {
        v["event"] == "play_end" && v["success"] == true
    });
    let ledger: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.0.join("audio-completed.json")).unwrap())
            .unwrap();
    assert_eq!(ledger, vec!["crash-handoff"]);
    b.eof();
    assert!(b.wait().success());
}

#[cfg(unix)]
#[test]
fn real_helper_sigkill_during_decode_reaps_native_pid() {
    let dir = Dir::new();
    let cue = cue_file_at(&dir, "cue.wav", 200, 48000);
    let mut h = Helper::start(&dir, "decoder-crash");
    blocked(&mut h, "99999999", json!({"request":cue}));
    request(&mut h, "decoder-crash");
    let decode = await_matching(&dir, "decoder-crash", |v| v["event"] == "decode_start");
    h.0.kill().unwrap();
    h.0.wait().unwrap();
    await_reaped(decode["pid"].as_u64().unwrap());
    for play in records(&dir, "decoder-crash")
        .iter()
        .filter(|v| v["event"] == "play_start")
    {
        await_reaped(play["pid"].as_u64().unwrap());
    }
    let mut next = Helper::start(&dir, "decoder-next");
    blocked(&mut next, "E", json!({"request":cue}));
    request(&mut next, "decoder-crash");
    await_matching(&dir, "decoder-next", |v| {
        v["event"] == "play_end" && v["success"] == true
    });
    next.eof();
    assert!(next.wait().success());
}

#[cfg(unix)]
#[test]
fn real_relabel_retries_once_stable_and_shared_duplicate_completes() {
    let dir = Dir::new();
    let cue = cue_file(&dir, "cue.wav", 300);
    let mut a = Helper::start(&dir, "relabel");
    let mut b = Helper::start(&dir, "relabel-peer");
    blocked(&mut a, "99999999", json!({"request":cue}));
    blocked(&mut b, "E", json!({"request":cue}));
    request(&mut a, "relabel-shared");
    await_matching(&dir, "relabel", |v| v["event"] == "play_start");
    for (rev, label) in [(2, "88888888"), (3, "77777777"), (4, "E")] {
        a.send(snapshot(
            rev,
            false,
            vec![agent("a", Some(label), 2, "blocked")],
        ));
        if rev < 4 {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    request(&mut b, "relabel-shared");
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let mut all = records(&dir, "relabel");
        all.extend(records(&dir, "relabel-peer"));
        let completed: Vec<_> = all
            .iter()
            .filter(|v| v["event"] == "play_end" && v["success"] == true)
            .collect();
        if !completed.is_empty() && all.iter().any(|v| v["event"] == "duplicate") {
            assert_eq!(completed.len(), 1);
            let pid = &completed[0]["pid"];
            let start = all
                .iter()
                .find(|v| v["event"] == "play_start" && &v["pid"] == pid)
                .unwrap();
            assert_eq!(start["label"], "E");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "relabel did not recover: {all:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    a.eof();
    b.eof();
    assert!(a.wait().success());
    assert!(b.wait().success());
}

#[cfg(unix)]
#[test]
fn real_semantic_invalidation_does_not_retry_or_claim() {
    for retire in [false, true] {
        let dir = Dir::new();
        let cue = cue_file(&dir, "cue.wav", 400);
        let mut h = Helper::start(&dir, "invalidate");
        blocked(&mut h, "99999999", json!({"request":cue}));
        request(&mut h, "invalid-request");
        let start = await_matching(&dir, "invalidate", |v| v["event"] == "play_start");
        let agents = if retire {
            vec![]
        } else {
            vec![agent("a", Some("E"), 3, "working")]
        };
        h.send(snapshot(2, false, agents));
        await_matching(&dir, "invalidate", |v| v["event"] == "play_cancel");
        await_reaped(start["pid"].as_u64().unwrap());
        h.eof();
        assert!(h.wait().success());
        assert!(
            !records(&dir, "invalidate")
                .iter()
                .any(|v| v["event"] == "play_end" && v["success"] == true)
        );
        assert!(!dir.0.join("audio-completed.json").exists());
    }
}

#[cfg(unix)]
#[test]
fn real_missing_corrupt_override_falls_back_but_valid_precedence_wins() {
    for selected in ["specific", "global", "builtin", "missing", "corrupt"] {
        let dir = Dir::new();
        let builtin = cue_file(&dir, "builtin.wav", 101);
        let global = cue_file(&dir, "global.wav", 202);
        let specific = cue_file(&dir, "specific.wav", 303);
        let corrupt = dir.0.join("corrupt.wav");
        std::fs::write(&corrupt, b"not audio").unwrap();
        let missing = dir.0.join("missing.wav");
        let (cues, expected) = match selected {
            "specific" => (
                json!({"request":builtin,"global_override":global,"request_override":specific}),
                specific,
            ),
            "global" => (json!({"request":builtin,"global_override":global}), global),
            "builtin" => (json!({"request":builtin}), builtin),
            "missing" => (
                json!({"request":builtin,"global_override":global,"request_override":missing}),
                builtin,
            ),
            _ => (
                json!({"request":builtin,"global_override":global,"request_override":corrupt}),
                builtin,
            ),
        };
        let mut h = Helper::start(&dir, selected);
        blocked(&mut h, "E", cues);
        request(&mut h, selected);
        await_matching(&dir, selected, |v| {
            v["event"] == "play_end" && v["success"] == true
        });
        let trace = records(&dir, selected);
        // Every valid cue here is native-rate WAV, so it is read directly.
        let decoded = trace
            .iter()
            .find(|v| v["event"] == "decode_direct")
            .unwrap();
        assert_eq!(decoded["source"], json!(expected));
        let resolved = trace.iter().find(|v| v["event"] == "resolved").unwrap();
        let wav = std::fs::read(resolved["wav"].as_str().unwrap()).unwrap();
        assert_eq!(resolved["gap_samples"], 1680);
        assert!(wav[44 + 1680 * 2..44 + 1680 * 4].iter().all(|b| *b == 0));
        assert_eq!(
            &wav[44 + 1680 * 4..],
            &std::fs::read(expected).unwrap()[44..]
        );
        assert_eq!(
            trace.iter().filter(|v| v["event"] == "play_start").count(),
            1
        );
        h.eof();
        assert!(h.wait().success());
    }
}

#[cfg(unix)]
#[test]
fn real_non_native_rate_cue_goes_through_native_decoder() {
    let dir = Dir::new();
    let cue = cue_file_at(&dir, "cue48k.wav", 700, 48000);
    let mut h = Helper::start(&dir, "resample");
    blocked(&mut h, "E", json!({"request":cue}));
    request(&mut h, "resample");
    await_matching(&dir, "resample", |v| {
        v["event"] == "play_end" && v["success"] == true
    });
    let trace = records(&dir, "resample");
    assert!(trace.iter().all(|v| v["event"] != "decode_direct"));
    let start = trace.iter().find(|v| v["event"] == "decode_start").unwrap();
    assert_eq!(start["source"], json!(cue));
    assert!(
        trace
            .iter()
            .any(|v| v["event"] == "decode_end" && v["error"].is_null())
    );
    h.eof();
    assert!(h.wait().success());
}

#[cfg(unix)]
#[test]
fn real_native_spawn_failure_does_not_claim_delivery() {
    use std::os::unix::process::CommandExt;
    #[repr(C)]
    struct Limit {
        soft: u64,
        hard: u64,
    }
    unsafe extern "C" {
        fn setrlimit(resource: i32, limit: *const Limit) -> i32;
    }
    let dir = Dir::new();
    let cue = cue_file(&dir, "cue.wav", 450);
    // The lowest descriptor limit the watchdog starts under leaves it none
    // for the player's pipes. How many it needs to start depends on the OS
    // release, so search for that limit instead of fixing one.
    let mut tried = Vec::new();
    let failed = (6..=32u64).find_map(|limit| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_herdr-morse"));
        cmd.arg("--audio-watchdog")
            .arg(&dir.0)
            .arg("spawn-recovery")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                // RLIMIT_NOFILE differs: 8 on macOS, 7 on Linux.
                let nofile = if cfg!(target_os = "macos") { 8 } else { 7 };
                let cap = Limit {
                    soft: limit,
                    hard: limit,
                };
                if setrlimit(nofile, &cap) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut watchdog = Helper(cmd.spawn().unwrap());
        let mut out = BufReader::new(watchdog.0.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let started = serde_json::from_str::<Value>(&line).is_ok_and(|v| v["ready"] == true);
        let reply = started.then(|| {
            watchdog.send(json!({"op":"play","path":cue,"timeout_ms":2000}));
            line.clear();
            out.read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap_or(Value::Null)
        });
        watchdog.eof();
        let exited = watchdog.wait();
        tried.push(format!("{limit}: {reply:?}"));
        let reply = reply?;
        let error = reply["error"].as_str().unwrap_or_default();
        assert!(
            reply["error"].is_string(),
            "played despite the limit: {tried:?}"
        );
        (error.starts_with("native spawn:") && exited.success()).then_some(reply)
    });
    assert!(failed.is_some(), "spawn never failed: {tried:?}");
    assert!(!dir.0.join("audio-completed.json").exists());
    let mut h = Helper::start(&dir, "spawn-recovered");
    blocked(&mut h, "E", json!({"request":cue}));
    request(&mut h, "spawn-recovery");
    await_matching(&dir, "spawn-recovered", |v| {
        v["event"] == "play_end" && v["success"] == true
    });
    h.eof();
    assert!(h.wait().success());
}

#[cfg(unix)]
#[test]
fn real_corrupt_ledger_recovers_without_replacing_lock_inode() {
    use std::os::unix::fs::MetadataExt;
    let dir = Dir::new();
    let cue = cue_file(&dir, "cue.wav", 500);
    std::fs::write(dir.0.join("audio.lock"), b"old partial claim").unwrap();
    let inode = std::fs::metadata(dir.0.join("audio.lock")).unwrap().ino();
    std::fs::write(dir.0.join("audio-completed.json"), b"[\"partial").unwrap();
    std::fs::write(dir.0.join("ledger-interrupted.tmp"), b"[\"also partial").unwrap();
    let mut h = Helper::start(&dir, "repair");
    blocked(&mut h, "E", json!({"request":cue}));
    request(&mut h, "after-corruption");
    await_matching(&dir, "repair", |v| {
        v["event"] == "play_end" && v["success"] == true
    });
    assert_eq!(
        std::fs::metadata(dir.0.join("audio.lock")).unwrap().ino(),
        inode
    );
    let ids: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.0.join("audio-completed.json")).unwrap())
            .unwrap();
    assert_eq!(ids, vec!["after-corruption"]);
    assert!(records(&dir, "repair").iter().any(|v| {
        v["event"] == "warning"
            && v["message"]
                .as_str()
                .unwrap_or_default()
                .contains("ledger reset")
    }));
    h.eof();
    assert!(h.wait().success());
}

#[cfg(unix)]
#[test]
fn real_native_composite_cross_helper_dedup_and_no_overlap() {
    let dir = Dir::new();
    let record = dir.0.join("records");
    std::fs::create_dir(&record).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cue = dir.0.join("cue.wav");
    let pcm = vec![1u8; 2400];
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&[1, 0, 1, 0]);
    wav.extend_from_slice(&24000u32.to_le_bytes());
    wav.extend_from_slice(&48000u32.to_le_bytes());
    wav.extend_from_slice(&[2, 0, 16, 0]);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    std::fs::write(&cue, wav).unwrap();
    let mut a = Helper::start(&dir, "one");
    let mut b = Helper::start(&dir, "two");
    for h in [&mut a, &mut b] {
        h.hello(false, json!({"request":cue}));
        h.send(snapshot(1, true, vec![agent("a", Some("E"), 2, "blocked")]));
        h.send(json!({"type":"notification","event_id":"shared-real-request","key":"a","kind":"request","state_seq":2,"revision":1}));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut all = records(&dir, "one");
        all.extend(records(&dir, "two"));
        if all.iter().any(|v| v["event"] == "play_end")
            && all.iter().any(|v| v["event"] == "duplicate")
        {
            assert_eq!(all.iter().filter(|v| v["event"] == "play_start").count(), 1);
            let resolved = all.iter().find(|v| v["event"] == "resolved").unwrap();
            assert_eq!(resolved["gap_samples"], 1680);
            assert_eq!(resolved["label"], "E");
            let actual = std::fs::read(resolved["wav"].as_str().unwrap()).unwrap();
            assert_eq!(&actual[..4], b"RIFF");
            assert_eq!(actual.len(), 44 + 1680 * 2 + 1680 * 2 + pcm.len());
            assert!(actual[44 + 1680 * 2..44 + 1680 * 4].iter().all(|b| *b == 0));
            assert_eq!(&actual[44 + 1680 * 4..], pcm.as_slice());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "missing real playback/dedup: {all:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    for (h, id) in [(&mut a, "distinct-one"), (&mut b, "distinct-two")] {
        h.send(json!({"type":"notification","event_id":id,"key":"a","kind":"request","state_seq":2,"revision":1}));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut all = records(&dir, "one");
        all.extend(records(&dir, "two"));
        let mut intervals: Vec<_> = all
            .iter()
            .filter(|v| v["event"] == "play_start")
            .map(|start| {
                let end = all
                    .iter()
                    .find(|end| end["event"] == "play_end" && end["event_id"] == start["event_id"]);
                (
                    start["unix_us"].as_u64().unwrap(),
                    end.and_then(|v| v["unix_us"].as_u64()),
                )
            })
            .collect();
        if intervals.len() == 3 && intervals.iter().all(|(_, end)| end.is_some()) {
            intervals.sort_by_key(|(start, _)| *start);
            for pair in intervals.windows(2) {
                assert!(pair[0].1.unwrap() <= pair[1].0, "native players overlapped");
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "missing distinct cross-client playback: {all:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    a.eof();
    b.eof();
    assert!(a.wait().success());
    assert!(b.wait().success());
}
