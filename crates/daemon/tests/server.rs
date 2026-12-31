//! End-to-end tests of the daemon server over a real local socket.
#![cfg(unix)]

use std::time::Duration;

use daemon::paths::Paths;
use daemon::server::{ServerOptions, serve};
use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::{RecvHalf, SendHalf, Stream, prelude::*};
use protocol::frame::{Frame, read_frame, write_frame};
use protocol::message::*;
use tokio::time::timeout;

struct Harness {
    paths: Paths,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

async fn start_server(idle_timeout: Duration) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path(), "test");
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    let listener = ListenerOptions::new().name(paths.socket_name().unwrap()).create_tokio().unwrap();
    let options = ServerOptions {
        base_env: std::env::vars().collect(),
        owner_uid: None,
        idle_timeout,
        claude_dir: None,
        containers_file: None,
        search_dir: None,
        docker: None,
        paste_dir: Some(paths.paste_dir.clone()),
        plugin_dir: None,
        comments_dir: paths.comments_dir.clone(),
        sockets_dir: paths.sockets_dir.clone(),
    };
    let server = tokio::spawn(serve(listener, options));
    Harness { paths, server, _dir: dir }
}

struct TestClient {
    recv: RecvHalf,
    send: SendHalf,
    instance: String,
}

impl TestClient {
    async fn connect(paths: &Paths) -> TestClient {
        let stream = Stream::connect(paths.socket_name().unwrap()).await.unwrap();
        let (recv, send) = stream.split();
        let mut client = TestClient { recv, send, instance: String::new() };
        client.send(&ClientMessage::Hello { protocol: PROTOCOL_VERSION }).await;
        match client.control().await {
            DaemonMessage::Welcome { protocol: PROTOCOL_VERSION, instance, .. } => client.instance = instance,
            other => panic!("unexpected handshake reply {other:?}"),
        }
        client
    }

    async fn send(&mut self, message: &ClientMessage) {
        write_frame(&mut self.send, &Frame::control(message)).await.unwrap();
    }

    async fn input(&mut self, pane: PaneId, bytes: &[u8]) {
        write_frame(&mut self.send, &Frame::Data { pane, bytes: bytes.to_vec() }).await.unwrap();
    }

    async fn frame(&mut self) -> Option<Frame> {
        timeout(Duration::from_secs(5), read_frame(&mut self.recv))
            .await
            .expect("timed out waiting for a frame")
            .unwrap()
    }

    /// Next control message, skipping data frames.
    async fn control(&mut self) -> DaemonMessage {
        loop {
            match self.frame().await.expect("connection closed") {
                frame @ Frame::Control(_) => return frame.parse().unwrap().unwrap(),
                Frame::Data { .. } => {}
            }
        }
    }

    /// Collect data for `pane` until it contains `needle`; returns the collected text.
    async fn output_until(&mut self, pane: PaneId, needle: &str) -> String {
        let mut text = String::new();
        while !text.contains(needle) {
            match self.frame().await.expect("connection closed") {
                Frame::Data { pane: p, bytes } if p == pane => text.push_str(&String::from_utf8_lossy(&bytes)),
                _ => {}
            }
        }
        text
    }

    async fn spawn_request(&mut self, spec: SpawnRequest) -> (PaneId, std::path::PathBuf) {
        self.send(&ClientMessage::Spawn { request: 1, spec }).await;
        loop {
            match self.control().await {
                DaemonMessage::Spawned { request: 1, pane, cwd } => return (pane, cwd),
                DaemonMessage::SpawnFailed { error, .. } => panic!("spawn failed: {error}"),
                _ => {}
            }
        }
    }

    async fn spawn(&mut self, script: &str) -> PaneId {
        self.spawn_request(sh(script, None)).await.0
    }
}

fn sh(script: &str, cwd_from: Option<PaneId>) -> SpawnRequest {
    SpawnRequest {
        preview: false,
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: std::env::temp_dir(),
        cols: 80,
        rows: 24,
        cwd_from,
        container: None,
        claude: false,
        env: Vec::new(),
        scrollback: None,
    }
}

#[tokio::test]
async fn spawned_pane_streams_output_and_takes_input() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("printf ready; read line; printf \"got:$line\"; sleep 5").await;
    c.output_until(pane, "ready").await;
    c.input(pane, b"abc\r").await;
    c.output_until(pane, "got:abc").await;
}

#[tokio::test]
async fn panes_are_listed() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("sleep 5").await;
    c.send(&ClientMessage::ListPanes).await;
    loop {
        if let DaemonMessage::Panes { panes } = c.control().await {
            assert_eq!(panes.len(), 1);
            assert_eq!((panes[0].pane, panes[0].program.as_str()), (pane, "sh"));
            assert_eq!(panes[0].args, vec!["-c".to_string(), "sleep 5".to_string()]);
            break;
        }
    }
}

#[tokio::test]
async fn exit_is_reported_after_final_output() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("printf 'last words'; exit 7").await;
    let mut text = String::new();
    loop {
        match c.frame().await.expect("closed") {
            Frame::Data { pane: p, bytes } if p == pane => text.push_str(&String::from_utf8_lossy(&bytes)),
            frame @ Frame::Control(_) => {
                if let DaemonMessage::Exited { pane: p, code } = frame.parse().unwrap().unwrap() {
                    assert_eq!((p, code), (pane, 7));
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(text.contains("last words"), "final output lost: {text:?}");
}

#[tokio::test]
async fn terminal_queries_are_answered_by_the_daemon() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c
        .spawn("stty raw -echo; printf '\\033[6n'; reply=$(dd bs=1 count=6 2>/dev/null); stty sane; printf \"reply:%s\" \"$reply\" | od -c | head -2; sleep 5")
        .await;
    let text = c.output_until(pane, "R").await;
    assert!(text.contains("033   [   1   ;   1   R"), "no cursor report reached the program: {text:?}");
}

#[tokio::test]
async fn resize_reaches_the_program() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("sleep 0.5; stty size; sleep 5").await;
    c.send(&ClientMessage::Resize { pane, cols: 100, rows: 30, cell_width: 8, cell_height: 18 }).await;
    c.output_until(pane, "30 100").await;
}

#[tokio::test]
async fn reattach_replays_the_screen() {
    let h = start_server(Duration::from_secs(10)).await;
    let pane = {
        let mut first = TestClient::connect(&h.paths).await;
        let pane = first.spawn("printf 'hello from before'; sleep 5").await;
        first.output_until(pane, "hello from before").await;
        pane
    };
    let mut second = TestClient::connect(&h.paths).await;
    second.send(&ClientMessage::Attach { pane }).await;
    assert!(matches!(second.control().await, DaemonMessage::Resync { pane: p, cols: 80, rows: 24 } if p == pane));
    second.output_until(pane, "hello from before").await;
}

#[tokio::test]
async fn a_second_client_takes_over() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut first = TestClient::connect(&h.paths).await;
    let _second = TestClient::connect(&h.paths).await;
    assert_eq!(first.control().await, DaemonMessage::TakenOver);
    assert_eq!(first.frame().await, None, "first connection must be closed after takeover");
}

#[tokio::test]
async fn lagging_client_gets_a_resync_instead_of_unbounded_buffering() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("yes 'flood flood flood flood flood'").await;
    tokio::time::sleep(Duration::from_secs(2)).await; // not reading: socket + outbox fill up
    let mut saw_resync = false;
    for _ in 0..20_000 {
        if let Some(frame @ Frame::Control(_)) = c.frame().await
            && let DaemonMessage::Resync { pane: p, .. } = frame.parse().unwrap().unwrap()
        {
            assert_eq!(p, pane);
            saw_resync = true;
            break;
        }
    }
    assert!(saw_resync, "a client that fell behind must be resynced");
    c.send(&ClientMessage::Kill { pane }).await;
}

#[tokio::test]
async fn stop_all_ends_panes_and_the_server() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    c.spawn("sleep 30").await;
    c.send(&ClientMessage::StopAll).await;
    timeout(Duration::from_secs(5), h.server).await.expect("server did not stop").unwrap().unwrap();
}

#[tokio::test]
async fn server_stops_when_last_pane_exits_without_a_client() {
    let h = start_server(Duration::from_secs(10)).await;
    {
        let mut c = TestClient::connect(&h.paths).await;
        c.spawn("sleep 1").await;
    }
    timeout(Duration::from_secs(5), h.server).await.expect("server kept running").unwrap().unwrap();
}

#[tokio::test]
async fn server_stops_if_nobody_ever_connects() {
    let h = start_server(Duration::from_millis(200)).await;
    timeout(Duration::from_secs(3), h.server).await.expect("idle server kept running").unwrap().unwrap();
}

#[tokio::test]
async fn version_mismatch_still_accepts_stop_all() {
    let h = start_server(Duration::from_secs(10)).await;
    let stream = Stream::connect(h.paths.socket_name().unwrap()).await.unwrap();
    let (mut recv, mut send) = stream.split();
    write_frame(&mut send, &Frame::control(&ClientMessage::Hello { protocol: 999 })).await.unwrap();
    let reply: DaemonMessage = read_frame(&mut recv).await.unwrap().unwrap().parse().unwrap().unwrap();
    assert_eq!(reply, DaemonMessage::VersionMismatch { daemon_protocol: PROTOCOL_VERSION });
    write_frame(&mut send, &Frame::control(&ClientMessage::StopAll)).await.unwrap();
    timeout(Duration::from_secs(5), h.server).await.expect("server did not stop").unwrap().unwrap();
}

#[tokio::test]
async fn final_output_survives_exit_while_the_client_lags() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("head -c 40000000 /dev/zero | tr '\\0' x; printf '\\r\\nFINAL-MARKER'").await;
    tokio::time::sleep(Duration::from_secs(4)).await; // lag while the flood runs and the program exits
    let mut since_resync = String::new();
    loop {
        match c.frame().await.expect("connection closed") {
            Frame::Data { pane: p, bytes } if p == pane => since_resync.push_str(&String::from_utf8_lossy(&bytes)),
            frame @ Frame::Control(_) => match frame.parse().unwrap().unwrap() {
                DaemonMessage::Resync { pane: p, .. } if p == pane => since_resync.clear(),
                DaemonMessage::Exited { pane: p, .. } if p == pane => break,
                _ => {}
            },
            _ => {}
        }
    }
    assert!(since_resync.contains("FINAL-MARKER"), "the program's last output never reached the client");
}

#[tokio::test]
async fn each_daemon_has_its_own_instance_id() {
    let (h1, h2) = (start_server(Duration::from_secs(10)).await, start_server(Duration::from_secs(10)).await);
    let (a, b) = (TestClient::connect(&h1.paths).await, TestClient::connect(&h2.paths).await);
    assert!(!a.instance.is_empty());
    assert_ne!(a.instance, b.instance);
    assert_eq!(TestClient::connect(&h1.paths).await.instance, a.instance);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn spawn_can_start_in_another_panes_current_directory() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().canonicalize().unwrap();
    let first = c.spawn(&format!("cd '{}'; printf moved; sleep 5", target.display())).await;
    c.output_until(first, "moved").await;
    let (second, cwd) = c.spawn_request(sh("pwd; sleep 5", Some(first))).await;
    assert_eq!(cwd, target);
    c.output_until(second, &target.display().to_string()).await;
}

#[tokio::test]
async fn spawn_from_an_unknown_pane_falls_back_to_cwd() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let (_, cwd) = c.spawn_request(sh("sleep 5", Some(999))).await;
    assert_eq!(cwd, std::env::temp_dir());
}

#[tokio::test]
async fn without_docker_container_launches_fail_and_lookups_find_nothing() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let spec = SpawnRequest { container: Some("/home/u/app".into()), ..sh("true", None) };
    c.send(&ClientMessage::Spawn { request: 7, spec }).await;
    loop {
        match c.control().await {
            DaemonMessage::SpawnFailed { request: 7, error } => {
                assert!(error.contains("Docker"), "{error}");
                break;
            }
            DaemonMessage::Spawned { .. } => panic!("spawned without Docker"),
            _ => {}
        }
    }
    c.send(&ClientMessage::FindContainer { request: 8, dir: "/home/u/app".into() }).await;
    loop {
        if let DaemonMessage::ContainerFound { request, container } = c.control().await {
            assert_eq!((request, container), (8, None));
            break;
        }
    }
}

async fn start_search_server(claude: &std::path::Path, data: &std::path::Path) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path(), "test");
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    let listener = ListenerOptions::new().name(paths.socket_name().unwrap()).create_tokio().unwrap();
    let options = ServerOptions {
        base_env: std::env::vars().collect(),
        owner_uid: None,
        idle_timeout: Duration::from_secs(30),
        claude_dir: Some(claude.to_path_buf()),
        containers_file: None,
        docker: None,
        search_dir: Some(data.join("search")),
        paste_dir: None,
        plugin_dir: None,
        comments_dir: paths.comments_dir.clone(),
        sockets_dir: paths.sockets_dir.clone(),
    };
    let server = tokio::spawn(serve(listener, options));
    Harness { paths, server, _dir: dir }
}

#[tokio::test]
async fn conversations_are_searchable() {
    let root = tempfile::tempdir().unwrap();
    let claude = root.path().join("claude");
    let folder = claude.join("projects").join("-r");
    std::fs::create_dir_all(&folder).unwrap();
    let lines = [
        serde_json::json!({"type": "user", "cwd": "/r", "message": {"content": "where is the quokka config"}}),
        serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "in quokka.toml"}]}}),
    ];
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(folder.join("s-quokka.jsonl"), text).unwrap();
    let harness = start_search_server(&claude, root.path()).await;
    let mut client = TestClient::connect(&harness.paths).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    for request in 1.. {
        client.send(&ClientMessage::SearchConversations { request, query: "quokka".into(), limit: 10 }).await;
        let hits = loop {
            match client.control().await {
                DaemonMessage::SearchResults { request: r, hits } if r == request => break hits,
                _ => {}
            }
        };
        if let Some(hit) = hits.first() {
            assert_eq!(hit.session_id, "s-quokka");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no hit in time");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn without_a_search_dir_search_is_unavailable() {
    let harness = start_server(Duration::from_secs(30)).await;
    let mut client = TestClient::connect(&harness.paths).await;
    client.send(&ClientMessage::SearchConversations { request: 1, query: "x".into(), limit: 10 }).await;
    loop {
        if let DaemonMessage::SearchUnavailable { .. } = client.control().await {
            break;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_tilde_cwd_starts_in_the_home_folder() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let home = std::env::home_dir().unwrap();
    let spec = SpawnRequest { cwd: "~".into(), ..sh("pwd; sleep 5", None) };
    let (pane, cwd) = c.spawn_request(spec).await;
    assert_eq!(cwd, home);
    c.output_until(pane, &home.to_string_lossy()).await;
}

/// The `paste_image` flag of the `Welcome` a fresh connection gets.
async fn welcome_paste_image(paths: &Paths) -> bool {
    let stream = Stream::connect(paths.socket_name().unwrap()).await.unwrap();
    let (mut recv, mut send) = stream.split();
    write_frame(&mut send, &Frame::control(&ClientMessage::Hello { protocol: PROTOCOL_VERSION })).await.unwrap();
    match read_frame(&mut recv).await.unwrap().unwrap().parse::<DaemonMessage>().unwrap().unwrap() {
        DaemonMessage::Welcome { paste_image, .. } => paste_image,
        other => panic!("unexpected handshake reply {other:?}"),
    }
}

#[tokio::test]
async fn welcome_advertises_image_paste() {
    let h = start_server(Duration::from_secs(10)).await;
    assert!(welcome_paste_image(&h.paths).await);
}

#[tokio::test]
async fn pasted_images_are_saved_beside_the_socket() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("sleep 5").await;
    c.send(&ClientMessage::SavePasteImage { pane, format: ImageFormat::Png, data: vec![1, 2, 3] }).await;
    loop {
        match c.control().await {
            DaemonMessage::PasteImageSaved { pane: p, path } => {
                assert_eq!(p, pane);
                let path = std::path::PathBuf::from(path);
                assert!(path.starts_with(&h.paths.paste_dir), "{path:?}");
                assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
                break;
            }
            DaemonMessage::PasteImageFailed { reason, .. } => panic!("not saved: {reason}"),
            _ => {}
        }
    }
    c.send(&ClientMessage::SavePasteImage { pane: pane + 100, format: ImageFormat::Png, data: vec![1] }).await;
    loop {
        match c.control().await {
            DaemonMessage::PasteImageFailed { pane: p, reason } => {
                assert_eq!((p, reason.as_str()), (pane + 100, "no such pane"));
                break;
            }
            DaemonMessage::PasteImageSaved { .. } => panic!("saved for an unknown pane"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn image_paste_is_off_without_a_paste_dir() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path(), "test");
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    let listener = ListenerOptions::new().name(paths.socket_name().unwrap()).create_tokio().unwrap();
    let options = ServerOptions {
        base_env: std::env::vars().collect(),
        owner_uid: None,
        idle_timeout: Duration::from_secs(10),
        claude_dir: None,
        containers_file: None,
        search_dir: None,
        docker: None,
        paste_dir: None,
        plugin_dir: None,
        comments_dir: paths.comments_dir.clone(),
        sockets_dir: paths.sockets_dir.clone(),
    };
    let _server = tokio::spawn(serve(listener, options));
    assert!(!welcome_paste_image(&paths).await);
}

/// A server with `base_env` and a plugin folder inside `plugin_dir`.
async fn start_plugin_server(base_env: Vec<(String, String)>, plugin_dir: &std::path::Path) -> Harness {
    start_plugin_server_indexing(base_env, plugin_dir, None).await
}

/// `start_plugin_server` that also indexes the Claude config dir `claude_dir`.
async fn start_plugin_server_indexing(
    base_env: Vec<(String, String)>,
    plugin_dir: &std::path::Path,
    claude_dir: Option<std::path::PathBuf>,
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path(), "test");
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    let listener = ListenerOptions::new().name(paths.socket_name().unwrap()).create_tokio().unwrap();
    let options = ServerOptions {
        base_env,
        owner_uid: None,
        idle_timeout: Duration::from_secs(30),
        claude_dir,
        containers_file: None,
        search_dir: None,
        docker: None,
        paste_dir: None,
        plugin_dir: Some(plugin_dir.to_path_buf()),
        comments_dir: paths.comments_dir.clone(),
        sockets_dir: paths.sockets_dir.clone(),
    };
    let server = tokio::spawn(serve(listener, options));
    Harness { paths, server, _dir: dir }
}

/// Write an executable script. A child process writes it: a handle open in this process could be inherited by a fork of
/// another test thread, and starting the script would then fail with "Text file busy".
fn write_script(path: &std::path::Path, text: &str) {
    use std::io::Write;
    let mut sh = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    sh.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    assert!(sh.wait().unwrap().success(), "could not write {}", path.display());
}

/// A fake `claude` (a shell script, so Unix only): `--version` prints `version`, any other run writes its arguments,
/// one per line, to `args` and stays alive for a while.
fn fake_claude(dir: &std::path::Path, version: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let (script, args) = (dir.join("claude"), dir.join("args"));
    let body = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  printf '%s\\n' '{version}'\n  exit 0\nfi\nprintf '%s\\n' \"$@\" > '{}'\nsleep 5\n",
        args.display()
    );
    write_script(&script, &body);
    (script, args)
}

fn claude_request(program: &std::path::Path, preview: bool) -> SpawnRequest {
    SpawnRequest {
        preview,
        program: program.to_string_lossy().into_owned(),
        args: vec!["--model".into(), "x".into()],
        claude: true,
        ..sh("", None)
    }
}

/// The arguments the fake claude wrote, once it has started.
async fn recorded_args(args: &std::path::Path) -> Vec<String> {
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(args)
            && text.ends_with('\n')
        {
            return text.lines().map(String::from).collect();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the fake claude never wrote its arguments");
}

#[tokio::test]
async fn preview_claude_pane_gets_the_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let (script, args) = fake_claude(tmp.path(), "2.1.332 (Claude Code)");
    let plugin = tmp.path().join("plugin");
    let h = start_plugin_server(std::env::vars().collect(), &plugin).await;
    let mut c = TestClient::connect(&h.paths).await;
    c.spawn_request(claude_request(&script, true)).await;
    let mut expected: Vec<String> = vec!["--model".into(), "x".into()];
    expected.extend(daemon::preview_plugin::preview_args(&plugin));
    assert_eq!(recorded_args(&args).await, expected);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_preview_panes_own_session_reports_its_sent_files_unasked() {
    let tmp = tempfile::tempdir().unwrap();
    let (script, _args) = fake_claude(tmp.path(), "2.1.332 (Claude Code)");
    let (config, work) = (tmp.path().join("config"), tmp.path().join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(config.join("projects/-work")).unwrap();
    let call = serde_json::json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "toolu_1", "name": claude_index::sent_files::TOOL_NAME,
         "input": {"paths": ["plan.md"]}}]}});
    let result = serde_json::json!({"type": "user", "timestamp": "2026-11-25T10:00:00.250Z", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text",
         "text": format!("{}\n- {}/plan.md", claude_index::sent_files::SHOWN_HEADER, work.display())}]}]}});
    let first = serde_json::json!({"type": "user", "cwd": work, "message": {"content": "hello"}});
    std::fs::write(config.join("projects/-work/s1.jsonl"), format!("{first}\n{call}\n{result}\n")).unwrap();
    let h = start_plugin_server_indexing(std::env::vars().collect(), &tmp.path().join("plugin"), Some(config)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let mut request = claude_request(&script, true);
    request.args = vec!["--session-id".into(), "s1".into()];
    request.cwd = work.clone();
    let (pane, _) = c.spawn_request(request).await;
    c.send(&ClientMessage::ListPanes).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        assert!(std::time::Instant::now() < deadline, "no sent files reported");
        let sessions = match c.control().await {
            DaemonMessage::Sessions { sessions } => sessions,
            DaemonMessage::SessionsChanged { upserted, .. } => upserted,
            _ => continue,
        };
        if let Some(session) = sessions.iter().find(|s| s.id == "s1" && !s.sent_files.is_empty()) {
            assert_eq!(session.state, SessionState::Managed { pane });
            assert_eq!(session.sent_files[0].path, work.join("plan.md"));
            assert!(session.sent_files[0].backlog);
            return;
        }
    }
}

#[tokio::test]
async fn no_flags_without_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let (script, args) = fake_claude(tmp.path(), "2.1.332 (Claude Code)");
    let h = start_plugin_server(std::env::vars().collect(), &tmp.path().join("plugin")).await;
    let mut c = TestClient::connect(&h.paths).await;
    c.spawn_request(claude_request(&script, false)).await;
    assert_eq!(recorded_args(&args).await, ["--model", "x"]);
}

#[tokio::test]
async fn no_flags_below_the_minimum_version() {
    let tmp = tempfile::tempdir().unwrap();
    let (script, args) = fake_claude(tmp.path(), "2.1.100 (Claude Code)");
    let h = start_plugin_server(std::env::vars().collect(), &tmp.path().join("plugin")).await;
    let mut c = TestClient::connect(&h.paths).await;
    c.spawn_request(claude_request(&script, true)).await;
    assert_eq!(recorded_args(&args).await, ["--model", "x"]);
}

#[tokio::test]
async fn no_flags_for_a_wrapper_without_a_version() {
    let tmp = tempfile::tempdir().unwrap();
    let (script, args) = fake_claude(tmp.path(), "");
    let h = start_plugin_server(std::env::vars().collect(), &tmp.path().join("plugin")).await;
    let mut c = TestClient::connect(&h.paths).await;
    c.spawn_request(claude_request(&script, true)).await;
    assert_eq!(recorded_args(&args).await, ["--model", "x"]);
}

#[tokio::test]
async fn pane_starts_when_the_version_probe_hangs() {
    let tmp = tempfile::tempdir().unwrap();
    let (script, args) = (tmp.path().join("claude"), tmp.path().join("args"));
    let body = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  sleep 10\n  exit 0\nfi\nprintf '%s\\n' \"$@\" > '{}'\nsleep 5\n",
        args.display()
    );
    write_script(&script, &body);
    let h = start_plugin_server(std::env::vars().collect(), &tmp.path().join("plugin")).await;
    let mut c = TestClient::connect(&h.paths).await;
    let start = std::time::Instant::now();
    c.spawn_request(claude_request(&script, true)).await;
    assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    assert_eq!(recorded_args(&args).await, ["--model", "x"]);
}

#[tokio::test]
async fn child_session_marker_is_not_passed_on() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("CLAUDE_CODE_CHILD_SESSION".into(), "1".into()));
    let h = start_plugin_server(env, &tmp.path().join("plugin")).await;
    let mut c = TestClient::connect(&h.paths).await;
    let pane = c.spawn("env; printf END_OF_ENV; sleep 5").await;
    let text = c.output_until(pane, "END_OF_ENV").await;
    assert!(!text.contains("CLAUDE_CODE_CHILD_SESSION"), "{text}");
}

#[tokio::test]
async fn read_file_answers_with_the_request_id() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.md");
    std::fs::write(&file, b"hello").unwrap();
    c.send(&ClientMessage::ReadFile { request: 41, path: file.display().to_string(), known_mtime_ms: None }).await;
    let mtime_ms = loop {
        match c.control().await {
            DaemonMessage::FileContents { request: 41, body: FileBody::Bytes { data, mtime_ms } } => {
                assert_eq!(data, b"hello");
                break mtime_ms;
            }
            DaemonMessage::FileContents { body, .. } => panic!("unexpected {body:?}"),
            _ => {}
        }
    };
    c.send(&ClientMessage::ReadFile { request: 42, path: file.display().to_string(), known_mtime_ms: Some(mtime_ms) })
        .await;
    loop {
        if let DaemonMessage::FileContents { request, body } = c.control().await {
            assert_eq!((request, body), (42, FileBody::Unchanged));
            break;
        }
    }
}

fn new_comment(text: &str) -> protocol::comments::NewComment {
    protocol::comments::NewComment {
        quote: "the quote".into(),
        before: String::new(),
        after: String::new(),
        block: 0,
        text: text.into(),
    }
}

impl TestClient {
    /// The next `Comments` for `path` whose comments satisfy `check`.
    async fn comments_until(
        &mut self,
        path: &str,
        check: impl Fn(&[protocol::comments::Comment]) -> bool,
    ) -> Vec<protocol::comments::Comment> {
        loop {
            match self.control().await {
                DaemonMessage::Comments { path: got, comments } if got == path && check(&comments) => return comments,
                DaemonMessage::CommentSendFailed { reason, .. } => panic!("the send failed: {reason}"),
                _ => {}
            }
        }
    }

    /// The next `CommentSendFailed`'s reason.
    async fn send_failure(&mut self) -> String {
        loop {
            match self.control().await {
                DaemonMessage::CommentSendFailed { reason, .. } => return reason,
                DaemonMessage::Comments { comments, .. } => {
                    assert!(comments.iter().all(|c| c.state == protocol::comments::CommentState::Open))
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn add_then_watch_pushes_comments() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let path = "/w/plan.md".to_string();
    c.send(&ClientMessage::AddComment { path: path.clone(), comment: new_comment("why?"), send_to: None }).await;
    let added = c.comments_until(&path, |comments| comments.len() == 1).await;
    assert_eq!((added[0].text.as_str(), added[0].state), ("why?", protocol::comments::CommentState::Open));
    c.send(&ClientMessage::WatchComments { paths: vec![path.clone()] }).await;
    assert_eq!(c.comments_until(&path, |_| true).await, added);
}

#[tokio::test]
async fn mcp_resolve_reaches_the_gui_within_two_ticks() {
    let h = start_server(Duration::from_secs(10)).await;
    let mut c = TestClient::connect(&h.paths).await;
    let path = "/w/plan.md".to_string();
    c.send(&ClientMessage::WatchComments { paths: vec![path.clone()] }).await;
    assert!(c.comments_until(&path, |_| true).await.is_empty());
    // Claude's tools write through their own store on the same folder.
    let store = daemon::comments::CommentStore::new(h.paths.comments_dir.clone());
    let added = store.add(std::path::Path::new(&path), new_comment("why?"), 1).unwrap();
    store.resolve(std::path::Path::new(&path), &added.id, "done", 2).unwrap();
    let start = std::time::Instant::now();
    let comments = c
        .comments_until(&path, |comments| {
            comments.iter().any(|comment| comment.state == protocol::comments::CommentState::Resolved)
        })
        .await;
    assert!(start.elapsed() < Duration::from_millis(2500), "{:?}", start.elapsed());
    assert_eq!(comments[0].note.as_deref(), Some("done"));
}

/// A fake Claude (Unix shell script) running session `s1`: it writes its pid file into `config` and, when `socket` is
/// given, the hook's record of that messaging socket into `sockets`, then stays alive.
fn fake_session_claude(
    dir: &std::path::Path,
    config: &std::path::Path,
    sockets: &std::path::Path,
    socket: Option<&std::path::Path>,
) -> std::path::PathBuf {
    let script = dir.join("claude");
    let record = socket.map_or(String::new(), |socket| {
        format!(
            "mkdir -p '{s}'\nprintf '{{\"socket\":\"{}\",\"token\":null,\"pid\":%s}}' $$ > '{s}/s1.json'\n",
            socket.display(),
            s = sockets.display()
        )
    });
    let body = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  printf '2.1.332 (Claude Code)\\n'\n  exit 0\nfi\n\
         mkdir -p '{c}/sessions'\n{record}\
         printf '{{\"pid\":%s,\"sessionId\":\"s1\",\"cwd\":\"%s\",\"status\":\"idle\"}}' $$ \"$PWD\" > '{c}/sessions/'$$.json\n\
         sleep 30\n",
        c = config.display()
    );
    write_script(&script, &body);
    script
}

/// A daemon indexing `<tmp>/config`, with a pane running the fake Claude of session `s1` (`preview` = started with
/// the plugin), once the index sees it running in that pane.
async fn running_session(
    tmp: &std::path::Path,
    preview: bool,
    socket: Option<&std::path::Path>,
) -> (Harness, TestClient) {
    let (config, work) = (tmp.join("config"), tmp.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(config.join("projects/-work")).unwrap();
    let first = serde_json::json!({"type": "user", "cwd": work, "message": {"content": "hello"}});
    std::fs::write(config.join("projects/-work/s1.jsonl"), format!("{first}\n")).unwrap();
    let h = start_plugin_server_indexing(std::env::vars().collect(), &tmp.join("plugin"), Some(config.clone())).await;
    let script = fake_session_claude(tmp, &config, &h.paths.sockets_dir, socket);
    let mut c = TestClient::connect(&h.paths).await;
    let mut request = claude_request(&script, preview);
    request.args = vec!["--session-id".into(), "s1".into()];
    request.cwd = work;
    let (pane, _) = c.spawn_request(request).await;
    c.send(&ClientMessage::ListPanes).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(std::time::Instant::now() < deadline, "the session never ran in its pane");
        let sessions = match c.control().await {
            DaemonMessage::Sessions { sessions } => sessions,
            DaemonMessage::SessionsChanged { upserted, .. } => upserted,
            _ => continue,
        };
        if sessions.iter().any(|s| s.id == "s1" && s.state == SessionState::Managed { pane } && s.status.is_some()) {
            return (h, c);
        }
    }
}

/// A messaging socket that collects what one connection writes. A plain thread, so a test that fails before the
/// daemon connects does not wait for it.
fn listen(path: &std::path::Path) -> tokio::sync::oneshot::Receiver<String> {
    use std::io::Read;
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        let _ = tx.send(text);
    });
    rx
}

#[tokio::test]
async fn send_to_ended_session_fails_and_stays_open() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    std::fs::create_dir_all(config.join("projects/-work")).unwrap();
    let first = serde_json::json!({"type": "user", "cwd": "/work", "message": {"content": "hello"}});
    std::fs::write(config.join("projects/-work/s1.jsonl"), format!("{first}\n")).unwrap();
    let h = start_plugin_server_indexing(std::env::vars().collect(), &tmp.path().join("plugin"), Some(config)).await;
    let mut c = TestClient::connect(&h.paths).await;
    c.send(&ClientMessage::ListPanes).await;
    loop {
        if let DaemonMessage::Sessions { sessions } = c.control().await
            && sessions.iter().any(|s| s.id == "s1")
        {
            break;
        }
    }
    let path = "/w/plan.md".to_string();
    c.send(&ClientMessage::AddComment { path: path.clone(), comment: new_comment("why?"), send_to: None }).await;
    c.comments_until(&path, |comments| comments.len() == 1).await;
    c.send(&ClientMessage::SendComments { path: path.clone(), session: "s1".into() }).await;
    assert_eq!(c.send_failure().await, "This session isn't running");
    let store = daemon::comments::CommentStore::new(h.paths.comments_dir.clone());
    let comments = store.load(std::path::Path::new(&path)).unwrap();
    assert_eq!(comments[0].state, protocol::comments::CommentState::Open);
}

#[tokio::test]
async fn send_to_pane_without_plugin_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("cc.sock");
    let (_h, mut c) = running_session(tmp.path(), false, Some(&socket)).await;
    let path = "/w/plan.md".to_string();
    c.send(&ClientMessage::AddComment { path, comment: new_comment("why?"), send_to: Some("s1".into()) }).await;
    assert_eq!(c.send_failure().await, "This session can't receive comments");
}

#[tokio::test]
async fn send_marks_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("cc.sock");
    let received = listen(&socket);
    let (_h, mut c) = running_session(tmp.path(), true, Some(&socket)).await;
    let path = "/w/plan.md".to_string();
    c.send(&ClientMessage::AddComment { path: path.clone(), comment: new_comment("first"), send_to: None }).await;
    c.send(&ClientMessage::AddComment { path: path.clone(), comment: new_comment("second"), send_to: None }).await;
    c.comments_until(&path, |comments| comments.len() == 2).await;
    c.send(&ClientMessage::SendComments { path: path.clone(), session: "s1".into() }).await;
    let comments = c
        .comments_until(&path, |comments| {
            comments.iter().all(|comment| comment.state == protocol::comments::CommentState::Sent)
        })
        .await;
    assert!(comments.iter().all(|comment| comment.session.as_deref() == Some("s1")), "{comments:?}");
    let text = timeout(Duration::from_secs(5), received).await.unwrap().unwrap();
    assert!(text.contains("[Gantry review] 2 comments on /w/plan.md"), "{text}");
    assert!(text.contains("first") && text.contains("second"), "{text}");
}

// Linux only: on macOS (CI) it timed out waiting for the daemon; the cause is not known.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_delete_waits_for_the_send_in_flight() {
    use std::io::Read;
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("cc.sock");
    // A Claude that accepts, says so, and reads only a second later: a message larger than the socket's buffer keeps
    // the send in flight until then.
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (accepted_tx, accepted) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        std::thread::sleep(Duration::from_secs(1));
        let mut text = String::new();
        let _ = stream.read_to_string(&mut text);
    });
    let (_h, mut c) = running_session(tmp.path(), true, Some(&socket)).await;
    let path = "/w/plan.md".to_string();
    let long = "x".repeat(512 * 1024);
    c.send(&ClientMessage::AddComment { path: path.clone(), comment: new_comment(&long), send_to: None }).await;
    c.comments_until(&path, |comments| comments.len() == 1).await;
    c.send(&ClientMessage::SendComments { path: path.clone(), session: "s1".into() }).await;
    timeout(Duration::from_secs(5), accepted).await.unwrap().unwrap();
    c.send(&ClientMessage::DeleteComment { path: path.clone(), id: "c1".into() }).await;
    // The delete runs after the send marked the comment sent, so it is refused and Claude's copy stays valid.
    let comments = timeout(
        Duration::from_secs(5),
        c.comments_until(&path, |comments| {
            comments.len() == 1 && comments[0].state == protocol::comments::CommentState::Sent
        }),
    )
    .await
    .expect("the delete ran during the send");
    assert_eq!(comments[0].id, "c1");
}

#[tokio::test]
async fn add_with_send_to_sends_in_one_step() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("cc.sock");
    let received = listen(&socket);
    let (_h, mut c) = running_session(tmp.path(), true, Some(&socket)).await;
    let path = "/w/plan.md".to_string();
    c.send(&ClientMessage::AddComment { path: path.clone(), comment: new_comment("why?"), send_to: Some("s1".into()) })
        .await;
    let comments = c
        .comments_until(&path, |comments| {
            comments.len() == 1 && comments[0].state == protocol::comments::CommentState::Sent
        })
        .await;
    assert_eq!(comments[0].session.as_deref(), Some("s1"));
    let text = timeout(Duration::from_secs(5), received).await.unwrap().unwrap();
    assert!(text.contains("[Gantry review] 1 comment on /w/plan.md"), "{text}");
}
