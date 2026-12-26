//! `gantry claude-hook session-start`: a hook must never disturb Claude, so it prints nothing and exits 0.
#![cfg(unix)]

use std::io::Write;
use std::process::{Command, Stdio};

fn run(args: &[&str], stdin: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gantry"))
        .arg("claude-hook")
        .args(args)
        .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
fn garbage_stdin_exits_zero_with_empty_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(&["session-start", "--data", dir.path().to_str().unwrap()], "not json {{");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn no_arguments_exits_zero_with_empty_stdout() {
    let out = run(&[], "");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn a_session_start_writes_the_record_and_prints_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("a dir");
    let mut child = Command::new(env!("CARGO_BIN_EXE_gantry"))
        .args(["claude-hook", "session-start", "--data", data.to_str().unwrap()])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", "/run/user/1/cc-socks/77.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"session_id":"s-9"}"#).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(data.join("s-9.json").exists());
}
