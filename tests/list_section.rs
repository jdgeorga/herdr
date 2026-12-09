//! End-to-end check of the SLURM jobs list section: a real server process
//! polls a provider command and a ClientShell connection receives the
//! `endpoint.list-section.v1` projection, including a live mode switch.

#![cfg(unix)]

pub mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::Value;
use support::{
    cleanup_test_base, client_shell_handshake, register_runtime_dir, register_spawned_herdr_pid,
    unregister_spawned_herdr_pid, wait_for_client_shell_bootstrap, wait_for_endpoint_control,
    CURRENT_ENDPOINT_PROTOCOL_GENERATION as CURRENT_PROTOCOL,
};

const LIST_SECTION_KIND: &str = "endpoint.list-section.v1";

fn unique_test_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    PathBuf::from(format!(
        "/tmp/herdr-list-section-{}-{nanos}",
        std::process::id()
    ))
}

struct SpawnedHerdr {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

impl Drop for SpawnedHerdr {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        support::stop_spawned_herdr(&mut *self.child);
        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let mut status = 0;
                let done = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                if done == pid as libc::pid_t || done == -1 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            unregister_spawned_herdr_pid(Some(pid));
        }
    }
}

fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear at {}", path.display());
}

/// A provider that reports one row whose id and summary name the mode it
/// was invoked with, so the test can see which poll a projection came from.
fn write_provider(base: &Path) -> PathBuf {
    let script = base.join("provider.sh");
    fs::write(
        &script,
        r#"#!/bin/sh
mode="$1"
printf '{"version":1,"title":"JOBS","summary":"%s","groups":[{"id":"g","label":"Group","rows":[{"id":"%s-1","cells":["%s-1","R","0:01"],"style":"ok","actions":["cancel"]}]}],"notify":[]}' "$mode" "$mode" "$mode"
"#,
    )
    .unwrap();
    script
}

fn spawn_server(config: &Path, runtime: &Path, api: &Path, provider: &Path) -> SpawnedHerdr {
    // Debug builds read `herdr-dev`, release builds `herdr`.
    let app_dir = config.join(if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    });
    fs::create_dir_all(&app_dir).unwrap();
    fs::create_dir_all(runtime).unwrap();
    register_runtime_dir(runtime);
    fs::write(
        app_dir.join("config.toml"),
        format!(
            r#"onboarding = false

[ui.sidebar.list]
enabled = true
refresh_seconds = 3
timeout_seconds = 2
command = ["/bin/sh", "{}", "{{mode}}"]
modes = ["live", "history"]

[[ui.sidebar.list.actions]]
id = "cancel"
label = "Cancel"
command = ["/bin/true"]
"#,
            provider.display()
        ),
    )
    .unwrap();
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
    support::isolate_herdr_test_process(&mut cmd);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config);
    cmd.env("XDG_RUNTIME_DIR", runtime);
    cmd.env("HERDR_SOCKET_PATH", api);
    cmd.env_remove("HERDR_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("HERDR_ENV");
    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_herdr_pid(child.process_id());
    drop(pair.slave);
    SpawnedHerdr {
        _master: pair.master,
        child,
    }
}

fn api_request(socket: &Path, request: &str) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    writeln!(stream, "{request}").unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    serde_json::from_str(&response).unwrap()
}

/// Reads list-section projections until one satisfies `accept`.
fn wait_for_projection(
    stream: &mut UnixStream,
    log: &Path,
    timeout: Duration,
    accept: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(data) = wait_for_endpoint_control(stream, remaining, LIST_SECTION_KIND).unwrap()
        {
            let projection: Value = serde_json::from_str(&data).unwrap();
            if accept(&projection) {
                return projection;
            }
        }
    }
    let log = fs::read_to_string(log).unwrap_or_default();
    let tail: Vec<&str> = log.lines().rev().take(20).collect();
    panic!(
        "no matching list section projection within {timeout:?}; server log tail:\n{}",
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn polled_provider_rows_reach_a_client_shell_and_follow_mode_changes() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config = base.join("config");
    let runtime = base.join("runtime");
    let api = runtime.join("herdr.sock");
    let clients = runtime.join("herdr-client.sock");
    fs::create_dir_all(&base).unwrap();
    let provider = write_provider(&base);
    let server = spawn_server(&config, &runtime, &api, &provider);
    wait_for_socket(&api, Duration::from_secs(10));
    wait_for_socket(&clients, Duration::from_secs(10));

    let mut stream = UnixStream::connect(&clients).unwrap();
    let (version, error) = client_shell_handshake(&mut stream, CURRENT_PROTOCOL, 100, 30).unwrap();
    assert_eq!(version, CURRENT_PROTOCOL);
    assert!(error.is_none(), "ClientShell handshake failed: {error:?}");
    wait_for_client_shell_bootstrap(&mut stream, Duration::from_secs(5)).unwrap();
    let log = config.join(if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    });
    let log = log.join("herdr-server.log");

    // The first poll result arrives after attach, in live mode.
    let live = wait_for_projection(&mut stream, &log, Duration::from_secs(10), |projection| {
        projection.pointer("/section/mode") == Some(&Value::String("live".into()))
    });
    assert_eq!(
        live.pointer("/section/groups/0/rows/0/id"),
        Some(&Value::String("live-1".into())),
        "projection: {live}"
    );
    assert_eq!(
        live.pointer("/section/summary"),
        Some(&Value::String("live".into()))
    );
    assert_eq!(
        live.pointer("/section/modes"),
        Some(&serde_json::json!(["live", "history"]))
    );
    assert_eq!(
        live.pointer("/section/groups/0/rows/0/actions"),
        Some(&serde_json::json!(["cancel"]))
    );

    // Switching mode over the API lane re-polls immediately and the client
    // receives the history rows, not a stale live result.
    let response = api_request(
        &api,
        r#"{"id":"mode","method":"list_section.mode.set","params":{"mode":"history"}}"#,
    );
    assert!(
        response.get("error").is_none(),
        "mode.set failed: {response}"
    );
    let history = wait_for_projection(&mut stream, &log, Duration::from_secs(10), |projection| {
        projection.pointer("/section/mode") == Some(&Value::String("history".into()))
            && projection.pointer("/section/groups/0/rows/0/id")
                == Some(&Value::String("history-1".into()))
    });
    assert_eq!(
        history.pointer("/section/summary"),
        Some(&Value::String("history".into()))
    );

    // An unknown mode is refused without disturbing the section.
    let refused = api_request(
        &api,
        r#"{"id":"bad","method":"list_section.mode.set","params":{"mode":"nope"}}"#,
    );
    assert_eq!(
        refused.pointer("/error/code"),
        Some(&Value::String("list_mode_unavailable".into()))
    );

    drop(stream);
    drop(server);
    cleanup_test_base(&base);
}
