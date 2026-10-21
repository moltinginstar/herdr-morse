mod audio;
mod engine;
mod hconfig;
mod pcm;
#[cfg(unix)]
mod stock;

use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Trace {
    file: Arc<Mutex<Option<File>>>,
    warnings: Arc<Mutex<usize>>,
    start: Instant,
}
impl Trace {
    fn new(path: Option<PathBuf>) -> Result<Self, String> {
        let file = path
            .map(|p| {
                let mut opts = OpenOptions::new();
                opts.append(true).create(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                opts.open(p)
            })
            .transpose()
            .map_err(|e| format!("event log: {e}"))?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
            warnings: Arc::new(Mutex::new(0)),
            start: Instant::now(),
        })
    }
    pub fn event(&self, mut value: Value) {
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        let Some(file) = guard.as_mut() else {
            return;
        };
        value["helper_pid"] = json!(std::process::id());
        value["unix_us"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64
        );
        value["elapsed_us"] = json!(self.start.elapsed().as_micros() as u64);
        let Ok(mut line) = serde_json::to_vec(&value) else {
            return;
        };
        line.push(b'\n');
        if file.write_all(&line).is_err() {
            eprintln!("herdr-morse: event log write failed; diagnostics disabled");
            *guard = None;
        }
    }
    pub fn warning(&self, message: &str) {
        self.event(json!({"event":"warning","message":message}));
        let Ok(mut count) = self.warnings.lock() else {
            return;
        };
        if *count < 100 {
            eprintln!(
                "herdr-morse: {}",
                message.chars().take(2048).collect::<String>()
            );
        }
        *count += 1;
    }
}

struct Options {
    assignment: &'static str,
    scope: String,
    state_dir: PathBuf,
    record_dir: Option<PathBuf>,
    event_log: Option<PathBuf>,
}

fn options() -> Result<Option<Options>, String> {
    let mut opts = Options {
        assignment: "position",
        scope: "all".into(),
        state_dir: std::env::temp_dir().join(format!("herdr-morse-{}", audio::uid())),
        record_dir: None,
        event_log: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--status" => {
                println!(
                    "Use herdr-morse watch|restart|stop|status|doctor for stock Herdr 0.9.5. The stdin protocol is an internal audio-engine/test interface, not a host requirement."
                );
                return Ok(None);
            }
            "--help" | "-h" => {
                println!(
                    "Use herdr-morse help for the stock adapter. No-command stdin mode is an internal audio-engine regression interface. All cooperating players MUST share --state-dir."
                );
                return Ok(None);
            }
            "--assignment" => {
                opts.assignment = match args.next().as_deref() {
                    Some("sidebar") => "position",
                    Some("agent") => "identity",
                    _ => return Err("--assignment requires sidebar|agent".into()),
                }
            }
            "--scope" => {
                opts.scope = args.next().ok_or("--scope requires all|local")?;
                if !["all", "local"].contains(&opts.scope.as_str()) {
                    return Err("--scope requires all|local".into());
                }
            }
            "--state-dir" => {
                opts.state_dir = PathBuf::from(args.next().ok_or("--state-dir requires PATH")?)
            }
            "--record-dir" => {
                opts.record_dir = Some(PathBuf::from(
                    args.next().ok_or("--record-dir requires PATH")?,
                ))
            }
            "--event-log" => {
                opts.event_log = Some(PathBuf::from(
                    args.next().ok_or("--event-log requires PATH")?,
                ))
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    Ok(Some(opts))
}

const MAX_LINE: usize = 4 * 1024 * 1024;
fn frame(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf().map_err(|e| e.to_string())?;
        if buffer.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err("EOF inside JSON line".into())
            };
        }
        let end = buffer.iter().position(|b| *b == b'\n').map(|p| p + 1);
        let count = end.unwrap_or(buffer.len());
        if line.len() + count > MAX_LINE {
            return Err("JSON line exceeds 4 MiB limit".into());
        }
        line.extend_from_slice(&buffer[..count]);
        reader.consume(count);
        if end.is_some() {
            return Ok(Some(line));
        }
    }
}

struct PlayerTask {
    state: Arc<Mutex<engine::State>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl PlayerTask {
    fn stop(&mut self) -> Result<(), String> {
        {
            let mut state = engine::lock(&self.state);
            state.shutdown = true;
            state.queue.clear();
        }
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| "audio worker panicked".to_string())?;
        }
        Ok(())
    }
}
impl Drop for PlayerTask {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run() -> Result<(), String> {
    if std::env::args().nth(1).as_deref() == Some("--audio-watchdog") {
        return audio::watchdog();
    }
    #[cfg(unix)]
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some(
            "watch"
                | "ensure-watch"
                | "restart"
                | "stop"
                | "status"
                | "doctor"
                | "setup"
                | "help"
                | "--help"
                | "-h"
        )
    ) {
        return stock::run();
    }
    let Some(options) = options()? else {
        return Ok(());
    };
    audio::private_dir(&options.state_dir)?;
    if let Some(dir) = &options.record_dir {
        audio::private_dir(dir)?;
    }
    let trace = Trace::new(options.event_log)?;
    let state = Arc::new(Mutex::new(engine::State::new(options.scope == "local")));
    let player = audio::Audio::new(
        state.clone(),
        trace.clone(),
        options.state_dir,
        options.record_dir,
        crate::pcm::note(0),
    );
    let thread = std::thread::Builder::new()
        .name("morse-audio".into())
        .spawn(move || player.run())
        .map_err(|e| e.to_string())?;
    let mut worker = PlayerTask {
        state: state.clone(),
        thread: Some(thread),
    };
    let result: Result<(), String> = (|| {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        while let Some(line) = frame(&mut reader)? {
            let value: Value =
                serde_json::from_slice(&line).map_err(|e| format!("invalid protocol JSON: {e}"))?;
            trace.event(json!({"event":"received","message":value}));
            let message: engine::Message = serde_json::from_value(value)
                .map_err(|e| format!("invalid protocol message: {e}"))?;
            let hello = matches!(&message, engine::Message::Hello { .. });
            let shutdown = matches!(&message, engine::Message::Shutdown);
            let (decision, revision, before, after) = {
                let mut state = engine::lock(&state);
                let before: Vec<_> = state.queue.iter().map(|j| j.event_id.clone()).collect();
                let decision = state.apply(message)?;
                let after: Vec<_> = state.queue.iter().map(|j| j.event_id.clone()).collect();
                (decision, state.revision, before, after)
            };
            trace.event(json!({"event":"decision","decision":decision,"revision":revision,"queue_before":before,"queue_after":after}));
            for id in before.iter().filter(|id| !after.contains(id)) {
                trace.event(json!({"event":"queue_cancel","event_id":id,"revision":revision,"reason":"state_baseline_guard_or_capacity"}));
            }
            for id in after.iter().filter(|id| !before.contains(id)) {
                trace.event(json!({"event":"queue_admit","event_id":id,"revision":revision}));
            }
            if decision == "native_sound_guard" {
                trace.warning("native sound enabled; helper audio refused");
            }
            if hello {
                let configure = json!({"type":"configure","protocol":1,"alphabet":pcm::ALPHABET,"assignment":options.assignment,"scope":options.scope});
                let stdout = std::io::stdout();
                let mut out = stdout.lock();
                serde_json::to_writer(&mut out, &configure).map_err(|e| e.to_string())?;
                out.write_all(b"\n")
                    .and_then(|_| out.flush())
                    .map_err(|e| e.to_string())?;
            }
            if shutdown {
                break;
            }
        }
        Ok(())
    })();
    {
        let mut state = engine::lock(&state);
        state.shutdown = true;
        state.queue.clear();
    }
    trace.event(json!({"event":"input_closed","error":result.as_ref().err()}));
    worker.stop()?;
    audio::cleanup_confirmed()?;
    result
}

fn main() {
    if let Err(error) = run() {
        eprintln!(
            "herdr-morse: {}",
            error.chars().take(2048).collect::<String>()
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protocol_frames_are_bounded_and_require_delimiters() {
        assert!(frame(&mut std::io::Cursor::new(vec![b'x'; MAX_LINE + 1])).is_err());
        assert!(frame(&mut std::io::Cursor::new(b"{}".to_vec())).is_err());
        assert_eq!(
            frame(&mut std::io::Cursor::new(b"{}\n".to_vec()))
                .unwrap()
                .unwrap(),
            b"{}\n"
        );
    }
}
