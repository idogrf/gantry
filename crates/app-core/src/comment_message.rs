//! The text that carries review comments to Claude: what Send delivers (the daemon adds how to resolve them) and what
//! Copy puts on the clipboard.

use std::path::{Path, PathBuf};

use protocol::comments::{Comment, CommentState};
use protocol::host::HostId;
use protocol::message::SessionState;

use crate::sessions::SessionStore;

/// The longest quote a message repeats, in characters; a longer one is cut with `…` (the line number points to it).
pub const MAX_QUOTE_CHARS: usize = 100;

/// The heading and `comments` on the file at `path`, each with its id, line and quote; `source` is the file's text when
/// it could be read, for the line each passage is on.
pub fn list_text(path: &Path, source: Option<&str>, comments: &[Comment]) -> String {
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
    text
}

/// What Copy comments puts on the clipboard: the open ones of `comments`, without how to resolve them (the session it
/// is pasted into may not have that tool). `None` when none is open.
pub fn copy_text(path: &Path, source: Option<&str>, comments: &[Comment]) -> Option<String> {
    let open: Vec<Comment> = comments.iter().filter(|comment| comment.state == CommentState::Open).cloned().collect();
    (!open.is_empty()).then(|| list_text(path, source, &open).trim_end().to_string())
}

/// How copied comments name `file` on `host`: relative to the deepest host folder of a running dev container session
/// that contains it (the host path does not exist in the container), else the full path.
pub fn copy_path(file: &Path, host: &HostId, sessions: &SessionStore) -> PathBuf {
    sessions
        .all()
        .filter(|info| &info.host == host && info.state != SessionState::Closed)
        .filter_map(|info| file.strip_prefix(info.container.as_ref()?.host_folder.as_ref()?).ok())
        .min_by_key(|rest| rest.components().count())
        .unwrap_or(file)
        .to_path_buf()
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

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::message::{ContainerPlace, SessionInfo};

    fn comment(id: &str, state: CommentState, quote: &str, text: &str) -> Comment {
        Comment {
            id: id.into(),
            quote: quote.into(),
            before: String::new(),
            after: String::new(),
            block: 0,
            text: text.into(),
            state,
            created_ms: 0,
            sent_ms: None,
            resolved_ms: None,
            note: None,
            session: None,
        }
    }

    #[test]
    fn passage_lines_ignore_markup_and_span_lines() {
        let source = "# Spec\n\n- an offer not tapped blocks that kind for `IGNORED_DAYS` (2) days;\n- **Pattern detection** across\n  days (a later step).\n";
        let found = |quote: &str| passage_lines(source, &comment("c1", CommentState::Open, quote, ""));
        assert_eq!(found("IGNORED_DAYS (2) days"), Some((3, 3)));
        assert_eq!(found("Pattern detection across days"), Some((4, 5)), "a passage over a soft line break");
        assert_eq!(found("not in the file"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn passage_lines_pick_the_place_its_context_matches() {
        let source = "the cap is 2 a day\n\nlater: the cap is gone\n";
        let mut second = comment("c1", CommentState::Open, "the cap", "");
        second.before = "later: ".into();
        second.after = " is gone".into();
        assert_eq!(passage_lines(source, &second), Some((3, 3)));
        assert_eq!(
            passage_lines(source, &comment("c2", CommentState::Open, "the cap", "")),
            Some((1, 1)),
            "no context: the first one"
        );
    }

    #[test]
    fn a_long_quote_is_cut() {
        let long = "word ".repeat(40);
        let cut = short_quote(&long);
        assert!(cut.ends_with('…') && cut.chars().count() <= MAX_QUOTE_CHARS + 1, "{cut}");
        assert_eq!(short_quote("a\n  b"), "a b", "on one line");
    }

    fn container_session(id: &str, state: SessionState, host_folder: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            cwd: host_folder.into(),
            title: String::new(),
            last_active_ms: 0,
            state,
            cwd_exists: true,
            status: None,
            status_since_ms: 0,
            container: Some(ContainerPlace { host_folder: Some(host_folder.into()), path: "/workspaces/x".into() }),
            claude_dir: None,
            last_prompt: None,
            permission_mode: None,
            sent_files: Vec::new(),
            shell: false,
            host: HostId::local(),
        }
    }

    #[test]
    fn copy_text_has_only_open_comments_and_no_resolve_line() {
        let source = "# Plan\n\nWait for approval.\n";
        let comments = [
            comment("c1", CommentState::Open, "Wait for approval", "how long?"),
            comment("c2", CommentState::Sent, "Plan", "sent already"),
            comment("c3", CommentState::Resolved, "Plan", "done"),
            comment("c4", CommentState::Open, "not there any more", "still matters"),
        ];
        let expected = "[Gantry review] 2 comments on docs/plan.md:\n\n\
            c1 · line 3 · on \"Wait for approval\"\nhow long?\n\n\
            c4 · on \"not there any more\"\nstill matters";
        assert_eq!(copy_text(Path::new("docs/plan.md"), Some(source), &comments).as_deref(), Some(expected));
        assert_eq!(copy_text(Path::new("docs/plan.md"), Some(source), &comments[1..3]), None);
    }

    #[test]
    fn copy_path_is_relative_to_a_running_container_folder() {
        let running = SessionState::External { pid: None };
        let mut sessions = SessionStore::default();
        sessions.replace(
            &HostId::local(),
            vec![
                container_session("app", running.clone(), "/r/app"),
                container_session("web", running, "/r/app/web"),
                container_session("old", SessionState::Closed, "/r/old"),
            ],
        );
        let at = |file: &str| copy_path(Path::new(file), &HostId::local(), &sessions);
        assert_eq!(at("/r/app/docs/a.md"), Path::new("docs/a.md"));
        assert_eq!(at("/r/app/web/a.md"), Path::new("a.md"), "the deepest folder wins");
        assert_eq!(at("/r/app2/a.md"), Path::new("/r/app2/a.md"));
        assert_eq!(at("/r/old/a.md"), Path::new("/r/old/a.md"), "an ended session does not count");
        let other = copy_path(Path::new("/r/app/docs/a.md"), &HostId::named("box"), &sessions);
        assert_eq!(other, Path::new("/r/app/docs/a.md"), "another host's containers do not count");
    }
}
