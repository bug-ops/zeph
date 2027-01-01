// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! `zeph init` suspended at a prompt and then killed ends, instead of being stopped by `SIGTTOU`
//! while it restores the terminal (#7522).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::process::{Command, Stdio};

/// A job-control shell on a new pty, which `sh` cannot be in a script: it suspends the prompt,
/// takes the terminal back and runs what `kill %1` does.
const HARNESS: &str = r#"
import os, pty, signal, sys, termios, time

binary, home = sys.argv[1], sys.argv[2]
signal.alarm(90)

# Which thread takes SIGTERM is up to the kernel, so a prompt thread that takes it fails only
# sometimes (#7587). Its mask says whether it can.
def stop_signals_blocked(pid):
    for tid in os.listdir("/proc/%d/task" % pid):
        with open("/proc/%d/task/%s/status" % (pid, tid)) as status:
            fields = dict(line.split(":", 1) for line in status)
        if fields["Name"].strip() == "zeph-main":
            mask = int(fields["SigBlk"], 16)
            return all(mask & 1 << (s - 1) for s in (signal.SIGTERM, signal.SIGHUP))
    return False

def shell():
    child = os.fork()
    if child == 0:
        os.setpgid(0, 0)
        while os.tcgetpgrp(0) != os.getpid():
            time.sleep(0.01)
        os.chdir(home)
        env = {"HOME": home, "XDG_CONFIG_HOME": home, "XDG_DATA_HOME": home,
               "PATH": "/usr/bin:/bin", "TERM": "xterm"}
        os.execve(binary, [binary, "init", "--output", home + "/out.toml"], env)
    os.setpgid(child, child)
    signal.signal(signal.SIGTTOU, signal.SIG_IGN)
    os.tcsetpgrp(0, child)
    for _ in range(600):
        if not termios.tcgetattr(0)[3] & termios.ICANON:
            break
        time.sleep(0.05)
    else:
        os.kill(child, signal.SIGKILL)
        return "no prompt"
    if sys.platform == "linux" and not stop_signals_blocked(child):
        os.kill(child, signal.SIGKILL)
        return "the prompt thread takes stop signals"
    os.kill(child, signal.SIGTSTP)
    os.waitpid(child, os.WUNTRACED)
    os.tcsetpgrp(0, os.getpgrp())
    os.kill(child, signal.SIGTERM)
    os.kill(child, signal.SIGCONT)
    for _ in range(600):
        pid, status = os.waitpid(child, os.WUNTRACED | os.WNOHANG)
        if pid:
            break
        time.sleep(0.05)
    if pid and os.WIFSIGNALED(status):
        return "signal %d" % os.WTERMSIG(status)
    result = "stopped by %d" % os.WSTOPSIG(status) if pid else "still running"
    os.kill(child, signal.SIGKILL)
    os.waitpid(child, 0)
    return result

pid, master = pty.fork()
if pid == 0:
    result = shell()
    with open(home + "/result", "w") as out:
        out.write(result)
    os._exit(0)
while True:
    try:
        if not os.read(master, 4096):
            break
    except OSError:
        break
os.waitpid(pid, 0)
"#;

#[test]
fn killing_a_suspended_init_prompt_ends_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    // Not `python3` from `PATH`: a version manager's shim may refuse to run here.
    let status = Command::new("/usr/bin/python3")
        .args(["-I", "-c", HARNESS, &bin])
        .arg(dir.path())
        .stdin(Stdio::null())
        .status()
        .unwrap();

    assert!(status.success(), "{status}");
    let result = std::fs::read_to_string(dir.path().join("result")).unwrap();
    assert_eq!(result, "signal 15");
}
