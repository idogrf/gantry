//! The Gantry Claude Code plugin: the folder Claude panes load with `--plugin-dir` so they get the preview tool.
//!
//! The plugin lives under the daemon's data dir and is never written into a Claude config dir.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use claude_index::sent_files::TOOL_NAME;
use serde_json::json;

/// The full name of the tool that lists a file's review comments.
const TOOL_LIST_COMMENTS: &str = "mcp__plugin_gantry_preview__list_comments";
/// The full name of the tool that resolves a review comment.
const TOOL_RESOLVE_COMMENT: &str = "mcp__plugin_gantry_preview__resolve_comment";

/// Added to the system prompt of a preview Claude pane.
pub const INSTRUCTION: &str = "This session runs inside Gantry, a terminal app with a preview pane beside this terminal. You have a tool, mcp__plugin_gantry_preview__show_in_preview (input: {\"paths\": [\"<path>\", ...], \"caption\": \"<optional>\"}), that shows files to the user in that pane. Call it, without being asked, once a file meant for the user to look at is complete: after writing a plan, spec, design note, report or other document for the user to read; after making a screenshot, chart, diagram or other image. Do not call it for source files you edit as part of a task, or for scratch files. When the user sends review comments from Gantry, address each one, then call resolve_comment with its id and a one-line note of what you did.";

/// The oldest Claude Code that takes the plugin flags.
pub const MIN_CLAUDE: (u32, u32, u32) = (2, 1, 332);

/// Write the plugin into `dir`: its manifest, the MCP server entry that runs `<exe> preview-mcp --data <comments>`
/// and the `SessionStart` hook that records the session's messaging socket, with the comments and `claude-sockets`
/// folders under `data` (`<data>/<profile>`). A file whose content already matches is left alone.
pub fn write_plugin(dir: &Path, exe: &Path, data: &Path) -> io::Result<()> {
    let manifest = json!({
        "name": "gantry",
        "version": protocol::build::VERSION,
        "description": "Lets Claude show files in Gantry's preview pane.",
    });
    let comments = data.join("comments");
    let args = json!(["preview-mcp", "--data", comments.to_string_lossy()]);
    let mcp = json!({"mcpServers": {"preview": {"command": exe.to_string_lossy(), "args": args}}});
    write_if_changed(&dir.join(".claude-plugin").join("plugin.json"), &manifest.to_string())?;
    write_if_changed(&dir.join(".mcp.json"), &mcp.to_string())?;
    let command = format!(
        "{} claude-hook session-start --data {}",
        shell_quote(&exe.to_string_lossy()),
        shell_quote(&data.join("claude-sockets").to_string_lossy())
    );
    let hooks = json!({"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": command}]}]}});
    write_if_changed(&dir.join("hooks").join("hooks.json"), &hooks.to_string())
}

/// `text` as one POSIX shell word: single quotes, an embedded `'` written as `'\''`.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn write_if_changed(path: &Path, content: &str) -> io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == content) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)
}

/// The extra arguments of a preview Claude pane: load the plugin at `dir`, allow its tool, add the instruction.
pub fn preview_args(dir: &Path) -> Vec<String> {
    vec![
        "--plugin-dir".into(),
        dir.to_string_lossy().into_owned(),
        "--allowedTools".into(),
        TOOL_NAME.into(),
        TOOL_LIST_COMMENTS.into(),
        TOOL_RESOLVE_COMMENT.into(),
        "--append-system-prompt".into(),
        INSTRUCTION.into(),
    ]
}

/// The first `X.Y.Z` in `output` (`2.1.332 (Claude Code)` gives `(2, 1, 332)`).
pub fn parse_version(output: &str) -> Option<(u32, u32, u32)> {
    output.split(|c: char| !(c.is_ascii_digit() || c == '.')).find_map(|word| {
        let mut parts = word.split('.');
        let version = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        parts.next().is_none().then_some(version)
    })
}

/// How long `probe_version` keeps reading after the program exited.
const EXIT_GRACE: Duration = Duration::from_millis(200);

/// Run `<program> --version` with `env` as its whole environment and read the version it prints. `None` when it does
/// not start, prints no version or has not finished after `timeout` (then it is killed).
pub fn probe_version(program: &str, env: &[(String, String)], timeout: Duration) -> Option<(u32, u32, u32)> {
    let mut child = Command::new(program)
        .arg("--version")
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read on a helper thread: a wrapper's background child can hold the pipe open long after the wrapper exits.
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    // When the direct child was seen to have exited: its last write may still be in the channel or the reader thread.
    let mut exited_at: Option<Instant> = None;
    let version = loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(chunk) => output.extend(chunk),
            Err(RecvTimeoutError::Disconnected) => break parse_version(&String::from_utf8_lossy(&output)),
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                if exited_at.is_none() && matches!(child.try_wait(), Ok(Some(_))) {
                    exited_at = Some(now);
                }
                // After the exit, a short grace for the reader; a leftover holder of the pipe is not waited for.
                if exited_at.is_some_and(|at| now.duration_since(at) >= EXIT_GRACE) {
                    break parse_version(&String::from_utf8_lossy(&output));
                }
                if now >= deadline {
                    break exited_at.and_then(|_| parse_version(&String::from_utf8_lossy(&output)));
                }
            }
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    version
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_plugin_writes_both_files() {
        let dir = tempfile::tempdir().unwrap();
        write_plugin(dir.path(), Path::new("/opt/gantryd"), Path::new("/d/default")).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".claude-plugin/plugin.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest,
            json!({
                "name": "gantry",
                "version": protocol::build::VERSION,
                "description": "Lets Claude show files in Gantry's preview pane.",
            })
        );
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(
            mcp,
            json!({"mcpServers": {"preview": {"command": "/opt/gantryd", "args": ["preview-mcp", "--data", "/d/default/comments"]}}})
        );
    }

    #[test]
    fn write_plugin_writes_hooks_json() {
        let dir = tempfile::tempdir().unwrap();
        write_plugin(dir.path(), Path::new("/opt/gantryd"), Path::new("/d/default")).unwrap();
        let hooks: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("hooks/hooks.json")).unwrap()).unwrap();
        assert_eq!(
            hooks,
            json!({"hooks": {"SessionStart": [{"hooks": [{
                "type": "command",
                "command": "'/opt/gantryd' claude-hook session-start --data '/d/default/claude-sockets'",
            }]}]}})
        );
    }

    #[test]
    fn the_hook_command_quotes_paths_with_spaces_and_quotes() {
        let dir = tempfile::tempdir().unwrap();
        write_plugin(
            dir.path(),
            Path::new("/Apps/My Gantry/gantryd"),
            Path::new("/Users/o'neil/Application Support/g"),
        )
        .unwrap();
        let hooks: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("hooks/hooks.json")).unwrap()).unwrap();
        assert_eq!(
            hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "'/Apps/My Gantry/gantryd' claude-hook session-start --data '/Users/o'\\''neil/Application Support/g/claude-sockets'"
        );
    }

    #[test]
    fn write_plugin_leaves_equal_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        write_plugin(dir.path(), Path::new("/opt/gantryd"), Path::new("/d/default")).unwrap();
        let files = [dir.path().join(".claude-plugin/plugin.json"), dir.path().join(".mcp.json")];
        let before: Vec<_> = files.iter().map(|f| std::fs::metadata(f).unwrap().modified().unwrap()).collect();
        std::thread::sleep(Duration::from_millis(30));
        write_plugin(dir.path(), Path::new("/opt/gantryd"), Path::new("/d/default")).unwrap();
        let after: Vec<_> = files.iter().map(|f| std::fs::metadata(f).unwrap().modified().unwrap()).collect();
        assert_eq!(before, after);
        write_plugin(dir.path(), Path::new("/opt/other"), Path::new("/d/default")).unwrap();
        assert!(std::fs::read_to_string(&files[1]).unwrap().contains("/opt/other"));
    }

    #[test]
    fn preview_args_are_exact() {
        assert_eq!(
            preview_args(Path::new("/p/claude-plugin")),
            vec![
                "--plugin-dir",
                "/p/claude-plugin",
                "--allowedTools",
                "mcp__plugin_gantry_preview__show_in_preview",
                "mcp__plugin_gantry_preview__list_comments",
                "mcp__plugin_gantry_preview__resolve_comment",
                "--append-system-prompt",
                "This session runs inside Gantry, a terminal app with a preview pane beside this terminal. You have a tool, mcp__plugin_gantry_preview__show_in_preview (input: {\"paths\": [\"<path>\", ...], \"caption\": \"<optional>\"}), that shows files to the user in that pane. Call it, without being asked, once a file meant for the user to look at is complete: after writing a plan, spec, design note, report or other document for the user to read; after making a screenshot, chart, diagram or other image. Do not call it for source files you edit as part of a task, or for scratch files. When the user sends review comments from Gantry, address each one, then call resolve_comment with its id and a one-line note of what you did.",
            ]
        );
    }

    #[test]
    fn parse_version_reads_claude_output() {
        assert_eq!(parse_version("2.1.332 (Claude Code)"), Some((2, 1, 332)));
        assert_eq!(parse_version("claude 2.0.9"), Some((2, 0, 9)));
        assert_eq!(parse_version("no version"), None);
    }

    /// Write an executable shell script and wait until it starts. A script this process just wrote can briefly fail
    /// to start ("Text file busy") while another test thread forks with its write handle still open; once one start
    /// works, no handle is left, so later starts cannot fail that way.
    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..100 {
            let start = Command::new(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            match start {
                Ok(mut child) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return path;
                }
                Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("could not start {}: {e}", path.display()),
            }
        }
        panic!("{} stayed busy", path.display());
    }

    // Needs a shell script to stand in for a wrapper whose background child keeps stdout open.
    #[cfg(unix)]
    #[test]
    fn probe_returns_when_a_background_child_holds_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let script = script(dir.path(), "wrapper", "(sleep 5 &)\necho 2.1.332");
        let start = Instant::now();
        let env = vec![("PATH".to_string(), std::env::var("PATH").unwrap_or_default())];
        let version = probe_version(script.to_str().unwrap(), &env, Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(version, Some((2, 1, 332)));
    }

    // Needs a shell script: a program that prints its version and exits at once.
    #[cfg(unix)]
    #[test]
    fn probe_reads_the_output_of_a_program_that_exits() {
        let dir = tempfile::tempdir().unwrap();
        let script = script(dir.path(), "claude", "printf '2.1.332 (Claude Code)'");
        let env = vec![("PATH".to_string(), std::env::var("PATH").unwrap_or_default())];
        for _ in 0..20 {
            assert_eq!(probe_version(script.to_str().unwrap(), &env, Duration::from_secs(2)), Some((2, 1, 332)));
        }
    }

    // Needs a shell script to stand in for a program that hangs.
    #[cfg(unix)]
    #[test]
    fn probe_gives_up_after_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let script = script(dir.path(), "slow", "sleep 5");
        let start = Instant::now();
        let env = vec![("PATH".to_string(), std::env::var("PATH").unwrap_or_default())];
        assert_eq!(probe_version(script.to_str().unwrap(), &env, Duration::from_millis(300)), None);
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
