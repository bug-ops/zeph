// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #7522: `SIGTERM` at a `zeph init` prompt restores the terminal.
//! The terminal is a pty made by `script`.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::process::{Command, Stdio};

const SCRIPT: &str = r#"
"$ZEPH" init --output "$PWD/out.toml" </dev/tty &
pid=$!
i=0
while [ $i -lt 300 ]; do
  stty -a </dev/tty | grep -q -- '-icanon' && break
  sleep 0.1
  i=$((i + 1))
done
stty -a </dev/tty > during
kill -TERM $pid
wait $pid
echo $? > status
stty -a </dev/tty > after
"#;

#[test]
fn sigterm_at_an_init_prompt_restores_echo_line_mode_and_cursor() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("run.sh"), SCRIPT).unwrap();
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let mut command = Command::new("script");
    if cfg!(target_os = "macos") {
        command.args(["-q", "/dev/null", "sh", "run.sh"]);
    } else {
        command.args(["-qec", "sh run.sh", "/dev/null"]);
    }
    let output = command
        .current_dir(dir.path())
        .env("ZEPH", bin)
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env("TERM", "xterm")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    let flags = |text: &str, flag: &str| text.split_whitespace().any(|word| word == flag);
    let screen = String::from_utf8_lossy(&output.stdout);

    assert!(
        flags(&read("during"), "-icanon"),
        "no raw-mode prompt: {screen}"
    );
    let after = read("after");
    assert!(flags(&after, "icanon") && flags(&after, "echo"), "{after}");
    assert_eq!(read("status").trim(), "143", "{screen}");
    let shown = screen.rfind("\x1b[?25h");
    assert!(
        shown > screen.rfind("\x1b[?25l"),
        "cursor left hidden: {screen:?}"
    );
}
