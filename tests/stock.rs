#![cfg(unix)]
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
static SERIAL: AtomicU64 = AtomicU64::new(0);
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let path = PathBuf::from(format!(
            "/tmp/morse-stock-cli-{}-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        std::fs::write(path.join("config.toml"), "[ui.sound]\nenabled = false\n").unwrap();
        Self(path)
    }
    fn command(&self, operation: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-morse"));
        command.arg(operation).args([
            "--socket",
            self.0.join("server.sock").to_str().unwrap(),
            "--state-dir",
            self.0.to_str().unwrap(),
        ]);
        command.env("HERDR_CONFIG_PATH", self.0.join("config.toml"));
        for name in [
            "HERDR_MORSE_CONFIG_PATH",
            "HERDR_PLUGIN_CONFIG_DIR",
            "HERDR_MORSE_MODE",
            "HERDR_MORSE_NATIVE_SOUND_DISABLED",
        ] {
            command.env_remove(name);
        }
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[test]
fn watch_refuses_unacknowledged_native_sound_without_connecting() {
    let fixture = Fixture::new();
    let output = fixture.command("watch").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("refusing audio"));
}
#[test]
fn stopped_status_and_stop_ignore_broken_user_config() {
    let fixture = Fixture::new();
    let config = fixture.0.join("bad.json");
    std::fs::write(&config, b"not JSON").unwrap();
    for op in ["status", "stop"] {
        let output = fixture
            .command(op)
            .env("HERDR_MORSE_CONFIG_PATH", &config)
            .env("HERDR_MORSE_MODE", "invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["running"], false);
    }
}
#[test]
fn doctor_uses_public_snapshot_and_reports_unverified_audio_guard() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.0.join("server.sock")).unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = String::new();
        BufReader::new(&mut socket).read_line(&mut request).unwrap();
        let request: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(
            request,
            json!({"id":"morse","method":"session.snapshot","params":{}})
        );
        writeln!(socket, "{}", json!({"id":"morse","result":{"type":"session_snapshot","snapshot":{"version":"0.9.5","agents":[],"panes":[]}}})).unwrap();
    });
    let output = fixture.command("doctor").output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["stock_version"], "0.9.5");
    assert_eq!(report["native_audio_acknowledged_not_verified"], false);
    assert!(
        report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("acknowledgement"))
    );
}
#[test]
fn invalid_modes_fail_explicitly() {
    let fixture = Fixture::new();
    for mode in ["bogus", "alphabetical", "priority", "auto"] {
        let output = fixture
            .command("watch")
            .args(["--mode", mode])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("use \"position\" or \"identity\"")
        );
    }
}

#[test]
fn watch_refuses_while_this_machines_herdr_sound_is_on() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("config.toml"), "").unwrap();
    let output = fixture
        .command("watch")
        .arg("--native-sound-disabled")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("own sounds are on"));
}

#[test]
fn setup_edits_the_config_once_and_acknowledges() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.toml");
    std::fs::write(&config, "[ui.sound]\nenabled = true\n").unwrap();
    let run = || {
        let output = fixture
            .command("setup")
            .env("HERDR_PLUGIN_CONFIG_DIR", &fixture.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = run();
    assert_eq!(first["changed"], true);
    let backup = PathBuf::from(first["backup"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(backup).unwrap(),
        "[ui.sound]\nenabled = true\n"
    );
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("enabled = false"));
    assert!(text.contains("\"state_icon\", \"$morse\""));
    let morse: Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("morse.json")).unwrap()).unwrap();
    assert_eq!(morse["native_sound_disabled"], true);
    assert_eq!(morse["autostart"], true);
    assert_eq!(run()["changed"], false);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
    std::fs::write(fixture.0.join("morse.json"), r#"{"autostart":false}"#).unwrap();
    run();
    let morse: Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("morse.json")).unwrap()).unwrap();
    assert_eq!(morse["autostart"], false, "setup keeps an explicit opt-out");
}
