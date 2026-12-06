//! `hfs` refuses to start on an audit, S3, MongoDB, composite-sync or
//! subscription setting whose value is not of its type (#3095), naming the
//! variable and the value. `HFS_AUDIT_BACKEND=fille` used to start with audit
//! logging off, and `HFS_S3_ALLOW_HTTP=no` used to read as "allow".
//!
//! The tests start the real binary, read its output up to the startup line or
//! its exit, and stop it.

#![cfg(feature = "sqlite")]

use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const STARTED: &str = "Starting Helios FHIR Server";

/// What `hfs` wrote, stdout and stderr together, up to and including the
/// first line containing [`STARTED`], and its exit code when it exited by
/// itself within 60 seconds.
fn run_hfs(test: &str, env: &[(&str, &str)]) -> (String, Option<i32>) {
    let data = std::env::temp_dir().join(format!("hfs-env-value-{test}-{}", std::process::id()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_hfs"))
        .envs(env.iter().copied())
        .env("HFS_SERVER_HOST", "127.0.0.1")
        .env("HFS_SERVER_PORT", free_port().to_string())
        .env("HFS_DATA_DIR", &data)
        .env("HFS_LOG_LEVEL", "info")
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start hfs");

    let (sender, lines) = mpsc::channel();
    let readers = [
        forward_lines(child.stdout.take().expect("stdout"), sender.clone()),
        forward_lines(child.stderr.take().expect("stderr"), sender),
    ];

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut output = String::new();
    let mut started = false;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match lines.recv_timeout(left) {
            Ok(line) => {
                output.push_str(&line);
                output.push('\n');
                if line.contains(STARTED) {
                    started = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let exited = if started {
        None
    } else {
        child.try_wait().ok().flatten()
    };
    let _ = child.kill();
    let status = child.wait().ok();
    for reader in readers {
        let _ = reader.join();
    }
    let _ = std::fs::remove_dir_all(&data);
    let code = exited
        .or(if started { None } else { status })
        .and_then(|s| s.code());
    (output, code)
}

/// A port nothing is listening on; `hfs` rejects port 0.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("reserve a local port")
        .port()
}

fn forward_lines(
    stream: impl Read + Send + 'static,
    sender: mpsc::Sender<String>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    })
}

#[test]
fn a_misspelt_audit_backend_refuses_startup() {
    let (output, code) = run_hfs("audit-backend", &[("HFS_AUDIT_BACKEND", "fille")]);
    assert!(!output.contains(STARTED), "hfs started:\n{output}");
    assert_eq!(code, Some(1), "{output}");
    assert!(
        output.contains("Configuration error: HFS_AUDIT_BACKEND=\"fille\""),
        "{output}"
    );
}

#[test]
fn every_unparsable_value_is_reported_before_exiting() {
    let (output, code) = run_hfs(
        "several",
        &[
            ("HFS_S3_ALLOW_HTTP", "never"),
            ("HFS_SUBSCRIPTIONS_ENABLED", "enabled"),
            ("HFS_MONGODB_MAX_CONNECTIONS", "ten"),
            ("HFS_COMPOSITE_SYNC_MODE", "eventual"),
            ("HFS_AUDIT_WRITERS", "many"),
        ],
    );
    assert!(!output.contains(STARTED), "hfs started:\n{output}");
    assert_eq!(code, Some(1), "{output}");
    for expected in [
        "HFS_S3_ALLOW_HTTP=\"never\"",
        "HFS_SUBSCRIPTIONS_ENABLED=\"enabled\"",
        "HFS_MONGODB_MAX_CONNECTIONS=\"ten\"",
        "HFS_COMPOSITE_SYNC_MODE=\"eventual\"",
        "HFS_AUDIT_WRITERS=\"many\"",
    ] {
        assert!(
            output.contains(expected),
            "{expected} missing from:\n{output}"
        );
    }
}

#[test]
fn off_spellings_and_blank_values_start() {
    let (output, _) = run_hfs(
        "valid",
        &[
            ("HFS_AUDIT_BACKEND", "none"),
            ("HFS_S3_ALLOW_HTTP", "no"),
            ("HFS_S3_VALIDATE_BUCKETS", "off"),
            ("HFS_SUBSCRIPTIONS_ENABLED", "No"),
            ("HFS_SUBSCRIPTION_MESSAGING_ENABLED", ""),
            ("HFS_MONGODB_MAX_CONNECTIONS", " 20 "),
            ("HFS_COMPOSITE_SYNC_MODE", "sync"),
        ],
    );
    assert!(output.contains(STARTED), "hfs did not start:\n{output}");
    assert!(!output.contains("Configuration error"), "{output}");
}
