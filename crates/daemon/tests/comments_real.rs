//! Real Claude gets a review comment over its messaging socket and resolves it (run by hand: `-- --ignored`; it runs
//! `claude`). Build `gantryd` first (`scripts/cargo build -p gantry --bin gantryd`).
#![cfg(unix)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use daemon::paths::Paths;
use daemon::preview_plugin::write_plugin;
use daemon::server::{ServerOptions, serve};
use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::{Stream, prelude::*};
use protocol::comments::{CommentState, NewComment};
use protocol::frame::{Frame, read_frame, write_frame};
use protocol::message::*;
use tokio::time::timeout;

#[tokio::test]
#[ignore = "runs a real claude (costs a request)"]
async fn real_claude_resolves_a_comment() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path(), "test");
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    let gantryd = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/gantryd");
    let plugin_dir = dir.path().join("claude-plugin");
    write_plugin(&plugin_dir, &gantryd.canonicalize().expect("build gantryd first"), dir.path()).unwrap();
    let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".claude"));
    println!("temp dirs: {} and {}", dir.path().display(), work.path().display());
    let plan = work.path().join("plan.md");
    std::fs::write(&plan, "# Plan\n\nApprovals wait until the creator approves them on a card.\n").unwrap();
    let path = plan.to_string_lossy().into_owned();

    let listener = ListenerOptions::new().name(paths.socket_name().unwrap()).create_tokio().unwrap();
    let options = ServerOptions {
        base_env: std::env::vars().collect(),
        owner_uid: None,
        idle_timeout: Duration::from_secs(300),
        claude_dir: Some(claude_dir),
        containers_file: None,
        search_dir: None,
        docker: None,
        paste_dir: Some(paths.paste_dir.clone()),
        plugin_dir: Some(plugin_dir),
        comments_dir: paths.comments_dir.clone(),
        sockets_dir: paths.sockets_dir.clone(),
    };
    tokio::spawn(serve(listener, options));

    let stream = Stream::connect(paths.socket_name().unwrap()).await.unwrap();
    let (mut recv, mut send) = stream.split();
    write_frame(&mut send, &Frame::control(&ClientMessage::Hello { protocol: PROTOCOL_VERSION })).await.unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    // Interactive, so it stays up to read the message; the comment tools are allowed by the plugin's arguments.
    let spec = SpawnRequest {
        program: "claude".into(),
        args: vec!["--session-id".into(), session.clone(), "--permission-mode".into(), "acceptEdits".into()],
        cwd: work.path().to_path_buf(),
        cols: 100,
        rows: 30,
        cwd_from: None,
        container: None,
        claude: true,
        env: Vec::new(),
        scrollback: None,
        preview: true,
    };
    write_frame(&mut send, &Frame::control(&ClientMessage::Spawn { request: 1, spec })).await.unwrap();
    let watch = ClientMessage::WatchComments { paths: vec![path.clone()] };
    write_frame(&mut send, &Frame::control(&watch)).await.unwrap();

    let record = paths.sockets_dir.join(format!("{session}.json"));
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut pane = None;
    let mut sent = false;
    // The GUI enables Send only once the session list shows the session running (its pid file indexed); the hook's
    // record can come first.
    let mut running = false;
    let mut nudged = Instant::now();
    while Instant::now() < deadline {
        // Until the session's hook wrote its socket record, Enter now and then accepts a folder trust question.
        if !sent && running && record.exists() {
            let comment = NewComment {
                quote: "the creator approves them on a card".into(),
                before: "Approvals wait until ".into(),
                after: ".".into(),
                block: 1,
                text: "What if the creator is offline for days? Add an expiry.".into(),
            };
            let add = ClientMessage::AddComment { path: path.clone(), comment, send_to: Some(session.clone()) };
            write_frame(&mut send, &Frame::control(&add)).await.unwrap();
            sent = true;
        } else if !sent && nudged.elapsed() > Duration::from_secs(5) {
            if let Some(pane) = pane {
                write_frame(&mut send, &Frame::Data { pane, bytes: b"\r".to_vec() }).await.unwrap();
            }
            nudged = Instant::now();
        }
        let Ok(frame) = timeout(Duration::from_secs(1), read_frame(&mut recv)).await else { continue };
        let Some(Frame::Control(bytes)) = frame.unwrap() else { continue };
        let message: DaemonMessage = serde_json::from_slice(&bytes).unwrap();
        match message {
            DaemonMessage::SpawnFailed { error, .. } => panic!("spawn failed: {error}"),
            DaemonMessage::Spawned { pane: id, .. } => pane = Some(id),
            DaemonMessage::Sessions { sessions: list } | DaemonMessage::SessionsChanged { upserted: list, .. } => {
                running |= list.iter().any(|info| info.id == session && info.status.is_some());
            }
            DaemonMessage::CommentSendFailed { reason, .. } => panic!("send failed: {reason}"),
            DaemonMessage::Comments { comments, .. } => {
                println!("comments: {comments:?}");
                if let Some(done) = comments.iter().find(|c| c.state == CommentState::Resolved) {
                    assert!(done.note.as_deref().is_some_and(|note| !note.trim().is_empty()), "a note");
                    if let Some(pane) = pane {
                        write_frame(&mut send, &Frame::control(&ClientMessage::Kill { pane })).await.unwrap();
                    }
                    return;
                }
            }
            _ => {}
        }
    }
    panic!(
        "no resolved comment within 180 s (session {session}, running {running}, sent {sent}, record {})",
        record.display()
    );
}
