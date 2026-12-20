//! Reaching a running Claude Code session: its cross-session messaging socket, the record a `SessionStart` hook leaves
//! for it, and the text of a comment message.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use protocol::comments::Comment;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Where a session's messaging socket is and how to talk to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketRecord {
    /// The Unix socket Claude Code listens on.
    pub socket: PathBuf,
    /// The token for the auth line, when Claude Code gave one.
    pub token: Option<String>,
    /// The Claude process.
    pub pid: u32,
}

/// A session id is a file name here: only plain characters, so an id can never leave the folder.
fn record_path(dir: &Path, session: &str) -> io::Result<PathBuf> {
    let plain = !session.is_empty() && session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !plain {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a session id"));
    }
    Ok(dir.join(format!("{session}.json")))
}

/// Save `record` as `<dir>/<session>.json`, atomically and readable by this user only.
pub fn write_record(dir: &Path, session: &str, record: &SocketRecord) -> io::Result<()> {
    let path = record_path(dir, session)?;
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{session}.json.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    drop(file);
    std::fs::rename(temp, path)
}

/// The socket of `session`: the record its hook wrote, else (Linux) the path Claude Code uses for process `pid`. With
/// a `pid` given, a record of another process (a stale one) is not used.
pub fn socket_for(dir: &Path, session: &str, pid: Option<u32>) -> Option<SocketRecord> {
    let recorded = record_path(dir, session)
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<SocketRecord>(&bytes).ok())
        .filter(|record| pid.is_none_or(|pid| record.pid == pid));
    recorded.or_else(|| derived(pid?))
}

#[cfg(target_os = "linux")]
fn derived(pid: u32) -> Option<SocketRecord> {
    let uid = rustix::process::getuid().as_raw();
    let socket = PathBuf::from(format!("/run/user/{uid}/cc-socks/{pid}.sock"));
    socket.exists().then_some(SocketRecord { socket, token: None, pid })
}

#[cfg(not(target_os = "linux"))]
fn derived(_pid: u32) -> Option<SocketRecord> {
    None
}

/// The longest quote a message repeats, in characters; a longer one is cut with `…` (the line number points to it).
pub const MAX_QUOTE_CHARS: usize = 100;

/// The message that carries `comments` on the file at `path` to Claude; `source` is the file's text when it could be
/// read, for the line each passage is on.
pub fn compose(path: &Path, source: Option<&str>, comments: &[Comment]) -> String {
    let count = comments.len();
    let noun = if count == 1 { "comment" } else { "comments" };
    let mut text = format!("[Gantry review] {count} {noun} on {}:\n", path.display());
    for comment in comments {
        let place = match source.and_then(|source| passage_lines(source, comment)) {
            Some((first, last)) if first == last => format!("line {first} · "),
            Some((first, last)) => format!("lines {first}-{last} · "),
            None => String::new(),
        };
        let quote = short_quote(&comment.quote);
        text.push_str(&format!("\n{} · {place}on \"{quote}\"\n{}\n", comment.id, comment.text));
    }
    text.push_str("\nAddress each, then call resolve_comment with its id and a one-line note of what you did.");
    text
}

/// `quote` on one line, cut at `MAX_QUOTE_CHARS` characters with `…`.
fn short_quote(quote: &str) -> String {
    let one_line = quote.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= MAX_QUOTE_CHARS {
        return one_line;
    }
    let cut: String = one_line.chars().take(MAX_QUOTE_CHARS).collect();
    format!("{}…", cut.trim_end())
}

/// Characters of markdown markup a quote (taken from the rendered text) does not have.
fn is_markup(c: char) -> bool {
    matches!(c, '*' | '_' | '`' | '~' | '\\')
}

/// `text` without markup and with every run of white space as one space, and for each kept character the byte offset
/// it came from.
fn normalized(text: &str) -> (Vec<char>, Vec<usize>) {
    let (mut chars, mut offsets) = (Vec::new(), Vec::new());
    for (at, c) in text.char_indices() {
        if is_markup(c) {
            continue;
        }
        if c.is_whitespace() {
            if chars.last().is_none_or(|last: &char| *last != ' ') {
                chars.push(' ');
                offsets.push(at);
            }
            continue;
        }
        chars.push(c);
        offsets.push(at);
    }
    (chars, offsets)
}

/// The first and last line (from 1) of `source` that `comment`'s passage is on, found by its quote with markup and
/// white space ignored; when the quote is there more than once, the place whose surroundings match the comment's
/// `before` and `after` best. `None` when it is not there.
pub fn passage_lines(source: &str, comment: &Comment) -> Option<(usize, usize)> {
    let (text, offsets) = normalized(source);
    let quote: Vec<char> = normalized(comment.quote.trim()).0;
    if quote.is_empty() || quote.len() > text.len() {
        return None;
    }
    let before: Vec<char> = normalized(&comment.before).0;
    let after: Vec<char> = normalized(&comment.after).0;
    let score = |start: usize| {
        let back = text[..start].iter().rev().zip(before.iter().rev()).take_while(|(a, b)| a == b).count();
        let ahead = text[start + quote.len()..].iter().zip(after.iter()).take_while(|(a, b)| a == b).count();
        back + ahead
    };
    let start = (0..=text.len() - quote.len())
        .filter(|&start| text[start..start + quote.len()] == quote[..])
        .max_by_key(|&start| (score(start), std::cmp::Reverse(start)))?;
    let line = |offset: usize| source[..offset].matches('\n').count() + 1;
    Some((line(offsets[start]), line(offsets[start + quote.len() - 1])))
}

/// Send `text` to the session at `record` as one user message: the auth line when a token is known, the message, then
/// close. Fails when the socket is missing or refuses, or does not take the bytes within `timeout`.
#[cfg(unix)]
pub fn send(record: &SocketRecord, text: &str, timeout: Duration) -> io::Result<()> {
    // A connect to a stopped process can block on a full backlog, so the whole send runs on a helper thread that is
    // given up on after `timeout`.
    let (record, text) = (record.clone(), text.to_owned());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(send_now(&record, &text, timeout));
    });
    rx.recv_timeout(timeout).unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut)))
}

#[cfg(unix)]
fn send_now(record: &SocketRecord, text: &str, timeout: Duration) -> io::Result<()> {
    let mut stream = std::os::unix::net::UnixStream::connect(&record.socket)?;
    stream.set_write_timeout(Some(timeout))?;
    let mut bytes = Vec::new();
    if let Some(token) = &record.token {
        bytes.extend(json!({"type": "auth", "token": token}).to_string().into_bytes());
        bytes.push(b'\n');
    }
    bytes.extend(json!({"type": "user", "message": {"role": "user", "content": text}}).to_string().into_bytes());
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}

/// Claude Code's messaging socket is a Unix socket; there is no Windows route yet (a platform gap like the others).
#[cfg(not(unix))]
pub fn send(_record: &SocketRecord, _text: &str, _timeout: Duration) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// `claude-hook session-start`: read the hook's JSON from `stdin`, and with a session id and the messaging socket in
/// `env` write the session's record into `dir`. `parent_pid` stands in for the Claude process when the socket's file
/// name is not its pid.
pub fn session_start_hook(
    dir: &Path,
    mut stdin: impl Read,
    env: impl Fn(&str) -> Option<String>,
    parent_pid: u32,
) -> io::Result<()> {
    let mut input = String::new();
    stdin.read_to_string(&mut input)?;
    let hook: serde_json::Value = serde_json::from_str(&input)?;
    let session = hook.get("session_id").and_then(|id| id.as_str());
    let socket = env("CLAUDE_CODE_MESSAGING_SOCKET").filter(|socket| !socket.is_empty());
    let (Some(session), Some(socket)) = (session, socket) else { return Ok(()) };
    let socket = PathBuf::from(socket);
    let pid = socket.file_stem().and_then(|stem| stem.to_str()?.parse().ok()).unwrap_or(parent_pid);
    let token = env("CLAUDE_CODE_MESSAGING_TOKEN").filter(|token| !token.is_empty());
    write_record(dir, session, &SocketRecord { socket, token, pid })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use protocol::comments::CommentState;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    fn comment(id: &str, quote: &str, text: &str) -> Comment {
        Comment {
            id: id.into(),
            quote: quote.into(),
            before: String::new(),
            after: String::new(),
            block: 0,
            text: text.into(),
            state: CommentState::Open,
            created_ms: 0,
            sent_ms: None,
            resolved_ms: None,
            note: None,
            session: None,
        }
    }

    fn read_lines(listener: UnixListener) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            BufReader::new(stream).lines().map(Result::unwrap).collect()
        })
    }

    #[test]
    fn compose_matches_the_spec_text() {
        let comments = [
            comment(
                "c7",
                "once its creator approves them on a card",
                "What if the creator is offline for days? Should approvals expire?",
            ),
            comment("c8", "bash scripts/deploy.sh test", "Run the food tests twice before flagging."),
        ];
        let source = "# Plan\n\nApprovals wait\nonce its creator approves them on a card.\n\n```\nbash scripts/deploy.sh test\n```\n";
        let expected = "[Gantry review] 2 comments on /p/plan.md:\n\
\n\
c7 · line 4 · on \"once its creator approves them on a card\"\n\
What if the creator is offline for days? Should approvals expire?\n\
\n\
c8 · line 7 · on \"bash scripts/deploy.sh test\"\n\
Run the food tests twice before flagging.\n\
\n\
Address each, then call resolve_comment with its id and a one-line note of what you did.";
        assert_eq!(compose(Path::new("/p/plan.md"), Some(source), &comments), expected);
        let unread = compose(Path::new("/p/plan.md"), None, &comments[..1]);
        assert!(unread.starts_with("[Gantry review] 1 comment on /p/plan.md:"), "{unread}");
        assert!(unread.contains("c7 · on \"once its"), "no line when the file could not be read: {unread}");
    }

    #[test]
    fn passage_lines_ignore_markup_and_span_lines() {
        let source = "# Spec\n\n- an offer not tapped blocks that kind for `IGNORED_DAYS` (2) days;\n- **Pattern detection** across\n  days (a later step).\n";
        let found = |quote: &str| passage_lines(source, &comment("c1", quote, ""));
        assert_eq!(found("IGNORED_DAYS (2) days"), Some((3, 3)));
        assert_eq!(found("Pattern detection across days"), Some((4, 5)), "a passage over a soft line break");
        assert_eq!(found("not in the file"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn passage_lines_pick_the_place_its_context_matches() {
        let source = "the cap is 2 a day\n\nlater: the cap is gone\n";
        let mut second = comment("c1", "the cap", "");
        second.before = "later: ".into();
        second.after = " is gone".into();
        assert_eq!(passage_lines(source, &second), Some((3, 3)));
        assert_eq!(passage_lines(source, &comment("c2", "the cap", "")), Some((1, 1)), "no context: the first one");
    }

    #[test]
    fn a_long_quote_is_cut() {
        let long = "word ".repeat(40);
        let cut = short_quote(&long);
        assert!(cut.ends_with('…') && cut.chars().count() <= MAX_QUOTE_CHARS + 1, "{cut}");
        assert_eq!(short_quote("a\n  b"), "a b", "on one line");
    }

    #[test]
    fn send_writes_auth_then_user_line() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("1.sock");
        let reader = read_lines(UnixListener::bind(&socket).unwrap());
        let record = SocketRecord { socket, token: Some("tok".into()), pid: 1 };
        send(&record, "hello\nthere", Duration::from_secs(2)).unwrap();
        let lines = reader.join().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&lines[0]).unwrap(),
            json!({"type": "auth", "token": "tok"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&lines[1]).unwrap(),
            json!({"type": "user", "message": {"role": "user", "content": "hello\nthere"}})
        );
    }

    #[test]
    fn send_without_token_writes_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("1.sock");
        let reader = read_lines(UnixListener::bind(&socket).unwrap());
        send(&SocketRecord { socket, token: None, pid: 1 }, "hi", Duration::from_secs(2)).unwrap();
        let lines = reader.join().unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&lines[0]).unwrap(),
            json!({"type": "user", "message": {"role": "user", "content": "hi"}})
        );
    }

    #[test]
    fn send_to_missing_socket_errors() {
        let dir = tempfile::tempdir().unwrap();
        let record = SocketRecord { socket: dir.path().join("none.sock"), token: None, pid: 1 };
        assert!(send(&record, "hi", Duration::from_secs(1)).is_err());
    }

    #[test]
    fn record_round_trips_with_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        let record = SocketRecord { socket: "/run/user/1/cc-socks/5.sock".into(), token: Some("t".into()), pid: 5 };
        write_record(&dir.path().join("socks"), "abc-1", &record).unwrap();
        let path = dir.path().join("socks/abc-1.json");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(socket_for(&dir.path().join("socks"), "abc-1", None), Some(record));
        assert!(write_record(dir.path(), "../x", &SocketRecord { socket: "/s".into(), token: None, pid: 1 }).is_err());
    }

    #[test]
    fn socket_for_prefers_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let record = SocketRecord { socket: "/elsewhere.sock".into(), token: None, pid: 9 };
        write_record(dir.path(), "s1", &record).unwrap();
        assert_eq!(socket_for(dir.path(), "s1", Some(9)), Some(record.clone()));
        assert_eq!(socket_for(dir.path(), "s1", None), Some(record));
        // A record of another process is stale: not used.
        assert_eq!(socket_for(dir.path(), "s1", Some(4_000_000)), None);
        assert_eq!(socket_for(dir.path(), "s2", Some(4_000_000)), None);
        assert_eq!(socket_for(dir.path(), "s2", None), None);
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    }

    #[test]
    fn hook_writes_record_from_env_and_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_of(&[
            ("CLAUDE_CODE_MESSAGING_SOCKET", "/run/user/1000/cc-socks/4242.sock"),
            ("CLAUDE_CODE_MESSAGING_TOKEN", "secret"),
        ]);
        session_start_hook(dir.path(), r#"{"session_id":"s-1","source":"clear"}"#.as_bytes(), env, 7).unwrap();
        assert_eq!(
            socket_for(dir.path(), "s-1", None),
            Some(SocketRecord {
                socket: "/run/user/1000/cc-socks/4242.sock".into(),
                token: Some("secret".into()),
                pid: 4242
            })
        );
        let odd = env_of(&[("CLAUDE_CODE_MESSAGING_SOCKET", "/x/odd.sock")]);
        session_start_hook(dir.path(), r#"{"session_id":"s-2"}"#.as_bytes(), odd, 7).unwrap();
        assert_eq!(socket_for(dir.path(), "s-2", None).map(|r| (r.pid, r.token)), Some((7, None)));
    }

    #[test]
    fn hook_with_no_env_writes_nothing_and_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        session_start_hook(dir.path(), r#"{"session_id":"s-1"}"#.as_bytes(), env_of(&[]), 7).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
