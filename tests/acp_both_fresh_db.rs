// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! #7484: ACP autostart with `transport = "both"` runs two transports over one `SQLite`
//! database, which must not race on the migrations of a fresh one.

#![cfg(all(unix, feature = "acp-http"))]

use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn zeph_bin_path() -> String {
    std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("NEXTEST_BIN_EXE_zeph or CARGO_BIN_EXE_zeph must be set by the test runner")
}

fn write_config(dir: &Path, http_bind: &str) -> std::path::PathBuf {
    let mut doc: toml_edit::DocumentMut = zeph_core::config::Config::dump_defaults()
        .expect("dump default config")
        .parse()
        .expect("parse default config toml");
    let path = |name: &str| dir.join(name).display().to_string();
    doc["memory"]["sqlite_path"] = toml_edit::value(path("zeph.db"));
    doc["skills"]["paths"] =
        toml_edit::value(toml_edit::Array::from_iter([path("skills").as_str()]));
    doc["vault"]["backend"] = toml_edit::value("env");
    doc["acp"]["enabled"] = toml_edit::value(true);
    doc["acp"]["transport"] = toml_edit::value("both");
    doc["acp"]["http_bind"] = toml_edit::value(http_bind);
    let config = dir.join("acp-both.toml");
    std::fs::write(&config, doc.to_string()).expect("write test config");
    config
}

fn start_and_stop_on_a_fresh_database() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port")
        .port();
    let config = write_config(dir.path(), &format!("127.0.0.1:{port}"));
    let log = dir.path().join("stderr.log");
    let mut child = KillOnDrop(
        Command::new(zeph_bin_path())
            .arg("--config")
            .arg(&config)
            .current_dir(dir.path())
            // Keeps the run off the developer's own configuration, data and vault.
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("create log"))
            .spawn()
            .expect("spawn zeph"),
    );
    let stderr = || std::fs::read_to_string(&log).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            child.0.try_wait().expect("try_wait").is_none() && Instant::now() < deadline,
            "the HTTP transport did not come up: {}",
            stderr()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Both transports build their memory, and so migrate, right after the listener is up.
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        child.0.try_wait().expect("try_wait").is_none(),
        "a transport failed at startup: {}",
        stderr()
    );

    // End of input stops the stdio transport, which stops the HTTP one.
    drop(child.0.stdin.take());
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "zeph did not exit: {}", stderr());
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        status.success(),
        "zeph exited with {status:?}: {}",
        stderr()
    );
}

#[test]
fn transport_both_starts_on_a_fresh_database() {
    for _ in 0..3 {
        start_and_stop_on_a_fresh_database();
    }
}
