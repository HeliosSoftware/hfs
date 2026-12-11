//! `hfs` warns at startup when authentication is off and tenants nobody
//! provisioned are accepted (#3538): a caller then names its own tenant, so
//! only the server-wide budgets for requests without authentication bound
//! its jobs, and all callers share those.
//!
//! Each test starts the real binary, reads its output up to the startup
//! line, and stops it.

#![cfg(feature = "sqlite")]

use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MARKER: &str = "Starting Helios FHIR Server";
const WARNING: &str = "Authentication is disabled and HFS_TENANT_REQUIRE_PROVISIONED=false";

/// `hfs` output, stdout and stderr together, up to and including the first
/// line containing [`MARKER`], or everything it wrote before exiting or
/// before 60 seconds passed. `name` keeps the data directories of tests that
/// run at once apart.
fn startup_output(name: &str, env: &[(&str, &str)]) -> String {
    let data = std::env::temp_dir().join(format!(
        "hfs-anonymous-budget-{name}-{}",
        std::process::id()
    ));
    let mut child = Command::new(env!("CARGO_BIN_EXE_hfs"))
        .env_remove("HFS_AUTH_ENABLED")
        .env_remove("HFS_TENANT_REQUIRE_PROVISIONED")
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
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match lines.recv_timeout(left) {
            Ok(line) => {
                output.push_str(&line);
                output.push('\n');
                if line.contains(MARKER) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    for reader in readers {
        let _ = reader.join();
    }
    let _ = std::fs::remove_dir_all(&data);
    output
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
fn auth_off_with_unprovisioned_tenants_accepted_is_warned_about() {
    let output = startup_output("warns", &[]);
    assert!(output.contains(MARKER), "hfs never started:\n{output}");
    let warning = output
        .lines()
        .find(|line| line.contains(WARNING))
        .unwrap_or_else(|| panic!("no warning:\n{output}"));
    assert!(warning.contains("WARN"), "{warning}");
    for variable in [
        "HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS",
        "HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS",
        "HFS_EXPORT_MAX_JOBS_ANONYMOUS",
    ] {
        assert!(
            warning.contains(variable),
            "`{variable}` missing: {warning}"
        );
    }
}

#[test]
fn auth_off_with_provisioned_tenants_required_is_not_warned_about() {
    let output = startup_output("quiet", &[("HFS_TENANT_REQUIRE_PROVISIONED", "true")]);
    assert!(output.contains(MARKER), "hfs never started:\n{output}");
    assert!(!output.contains(WARNING), "{output}");
}
