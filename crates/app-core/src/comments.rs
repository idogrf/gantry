//! The GUI's side of review comments, without drawing: a file's comments as the daemon last sent them, where a Send
//! goes and what blocks it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use protocol::comments::{Comment, CommentState, NewComment};
use protocol::host::HostId;
use protocol::message::{SessionInfo, SessionState};

use crate::comment_anchor::Anchor;
use crate::preview::{FileKind, kind_of};
use crate::sessions::SessionStore;
use crate::workspace::PreviewLeaf;

/// The permission mode in which Claude holds peer messages until the user approves them.
pub const BYPASS_MODE: &str = "bypassPermissions";

/// One file's comments, as its host's daemon last sent them (oldest first).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileComments {
    /// The comments, oldest first.
    pub comments: Vec<Comment>,
}

impl FileComments {
    fn count(&self, state: CommentState) -> usize {
        self.comments.iter().filter(|comment| comment.state == state).count()
    }

    /// Comments not sent yet.
    pub fn open_count(&self) -> usize {
        self.count(CommentState::Open)
    }

    /// Comments sent and not resolved yet.
    pub fn sent_count(&self) -> usize {
        self.count(CommentState::Sent)
    }

    /// Comments Claude resolved.
    pub fn resolved_count(&self) -> usize {
        self.count(CommentState::Resolved)
    }

    /// How many comments of `newer` are resolved there but were here and not resolved: only the transitions, so a
    /// note replaced on a resolved comment, or a comment first seen resolved, counts nothing.
    pub fn newly_resolved(&self, newer: &[Comment]) -> usize {
        self.resolved_now(newer).count()
    }

    /// The comments of `newer` that turned resolved since this list (the ones `newly_resolved` counts).
    pub fn resolved_now<'a>(&'a self, newer: &'a [Comment]) -> impl Iterator<Item = &'a Comment> + 'a {
        newer.iter().filter(|comment| comment.state == CommentState::Resolved).filter(|comment| {
            self.comments.iter().any(|old| old.id == comment.id && old.state != CommentState::Resolved)
        })
    }
}

/// What each host's daemon is asked to watch for comments, given the active file of each preview pane on screen: the
/// markdown files only, per host, each once, sorted (so an unchanged screen gives an equal list).
pub fn watch_paths(shown: impl IntoIterator<Item = (HostId, PathBuf)>) -> BTreeMap<HostId, Vec<String>> {
    let mut out: BTreeMap<HostId, Vec<String>> = BTreeMap::new();
    for (host, path) in shown {
        if kind_of(&path) == FileKind::Markdown {
            out.entry(host).or_default().push(path.to_string_lossy().into_owned());
        }
    }
    for paths in out.values_mut() {
        paths.sort();
        paths.dedup();
    }
    out
}

/// Why a Send cannot go out now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendBlock {
    /// No session to send to: a holding pane whose file's sender is not live in a Gantry pane, or a following pane
    /// with no session yet.
    NoSession,
    /// The followed session is not running in a Gantry pane.
    NotRunning,
    /// The session has no comment tools: a dev container session, or the preview is turned off.
    NoPlugin,
    /// The file's host is not connected; the host's line (`<host>: not connected`).
    HostAway(String),
}

impl SendBlock {
    /// The line that says why (a disabled button's hover line, an error pop-up).
    pub fn reason(&self) -> String {
        match self {
            SendBlock::NoSession => "No live session to send to".into(),
            SendBlock::NotRunning => "The session is not running".into(),
            SendBlock::NoPlugin => "This session can't receive comments".into(),
            SendBlock::HostAway(line) => line.clone(),
        }
    }

    /// Whether it also blocks adding a comment (only a host that is away does).
    pub fn blocks_add(&self) -> bool {
        matches!(self, SendBlock::HostAway(_))
    }
}

/// Where a Send from preview pane `preview` on `host` goes: the session it follows, or for a holding pane the session
/// that sent its file when that one is live in a Gantry pane. `away` is the host's line while it is not connected;
/// `plugin` is whether Claude panes get the preview tools (`preview.enabled`).
pub fn send_target(
    preview: &PreviewLeaf,
    host: &HostId,
    sessions: &SessionStore,
    away: Option<&str>,
    plugin: bool,
) -> Result<String, SendBlock> {
    if let Some(line) = away {
        return Err(SendBlock::HostAway(line.to_string()));
    }
    let live = |info: &SessionInfo| matches!(info.state, SessionState::Managed { .. });
    let info = match &preview.held {
        Some(held) => {
            let mut senders = sessions
                .all()
                .filter(|info| &info.host == host && info.sent_files.iter().any(|file| file.id == held.id));
            senders.find(|info| live(info)).ok_or(SendBlock::NoSession)?
        }
        None => {
            let id = preview.session.as_deref().ok_or(SendBlock::NoSession)?;
            sessions.get(host, id).filter(|info| live(info)).ok_or(SendBlock::NotRunning)?
        }
    };
    if info.container.is_some() || !plugin {
        return Err(SendBlock::NoPlugin);
    }
    Ok(info.id.clone())
}

/// Whether the session holds peer messages until the user approves them (bypass-permissions mode), so the card and
/// the bar warn.
pub fn bypass_warning(info: &SessionInfo) -> bool {
    info.permission_mode.as_deref() == Some(BYPASS_MODE)
}

/// The comment to add for `anchor` with the user's `text`.
pub fn new_comment(anchor: &Anchor, text: String) -> NewComment {
    NewComment {
        quote: anchor.quote.clone(),
        before: anchor.before.clone(),
        after: anchor.after.clone(),
        block: anchor.block,
        text,
    }
}

/// The pop-up heading for `count` comments Claude resolved.
pub fn resolved_heading(count: usize) -> String {
    if count == 1 { "Claude resolved 1 comment".to_string() } else { format!("Claude resolved {count} comments") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::message::{ContainerPlace, SentFile};

    fn comment(id: &str, state: CommentState) -> Comment {
        Comment {
            id: id.into(),
            quote: "q".into(),
            before: String::new(),
            after: String::new(),
            block: 0,
            text: "t".into(),
            state,
            created_ms: 0,
            sent_ms: None,
            resolved_ms: None,
            note: None,
            session: None,
        }
    }

    fn session(id: &str, state: SessionState, sent: &[&str]) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            cwd: "/r".into(),
            title: String::new(),
            last_active_ms: 0,
            state,
            cwd_exists: true,
            status: None,
            status_since_ms: 0,
            container: None,
            claude_dir: None,
            last_prompt: None,
            permission_mode: None,
            sent_files: sent
                .iter()
                .map(|file| SentFile {
                    id: (*file).into(),
                    path: "/r/plan.md".into(),
                    sent_ms: 1,
                    caption: None,
                    backlog: false,
                })
                .collect(),
            shell: false,
            host: HostId::local(),
        }
    }

    fn store(host: &HostId, sessions: Vec<SessionInfo>) -> SessionStore {
        let mut store = SessionStore::default();
        store.replace(host, sessions);
        store
    }

    fn following(session: &str) -> PreviewLeaf {
        PreviewLeaf { follows: Some(1), held: None, session: Some(session.into()), active: None, linked: Vec::new() }
    }

    fn holding(file: &str) -> PreviewLeaf {
        let held = SentFile { id: file.into(), path: "/r/plan.md".into(), sent_ms: 1, caption: None, backlog: false };
        PreviewLeaf { follows: None, held: Some(held), session: None, active: None, linked: Vec::new() }
    }

    const LIVE: SessionState = SessionState::Managed { pane: 3 };

    #[test]
    fn counts_split_by_state() {
        let file = FileComments {
            comments: vec![
                comment("c1", CommentState::Open),
                comment("c2", CommentState::Open),
                comment("c3", CommentState::Sent),
                comment("c4", CommentState::Resolved),
            ],
        };
        assert_eq!((file.open_count(), file.sent_count(), file.resolved_count()), (2, 1, 1));
        assert_eq!(FileComments::default().open_count(), 0);
    }

    #[test]
    fn newly_resolved_counts_only_transitions() {
        let before = FileComments {
            comments: vec![
                comment("c1", CommentState::Sent),
                comment("c2", CommentState::Resolved),
                comment("c3", CommentState::Open),
                comment("c4", CommentState::Sent),
            ],
        };
        let after = vec![
            comment("c1", CommentState::Resolved), // sent -> resolved
            comment("c2", CommentState::Resolved), // still resolved (a new note)
            comment("c3", CommentState::Resolved), // open -> resolved
            comment("c4", CommentState::Sent),     // unchanged
            comment("c5", CommentState::Resolved), // first seen resolved
        ];
        assert_eq!(before.newly_resolved(&after), 2);
        assert_eq!(FileComments::default().newly_resolved(&after), 0);
    }

    #[test]
    fn resolved_now_gives_only_the_transitions() {
        // An older resolved comment sent to another session (before a /clear) is not one of them.
        let old = Comment { session: Some("before-clear".into()), ..comment("c1", CommentState::Resolved) };
        let before = FileComments { comments: vec![old.clone(), comment("c2", CommentState::Sent)] };
        let now = Comment { session: Some("now".into()), ..comment("c2", CommentState::Resolved) };
        let after = vec![old, now];
        let ids: Vec<_> = before.resolved_now(&after).map(|c| c.session.as_deref()).collect();
        assert_eq!(ids, [Some("now")]);
    }

    #[test]
    fn watch_paths_keeps_markdown_per_host_once() {
        let local = HostId::local();
        let remote = HostId::named("box");
        let shown = vec![
            (local.clone(), PathBuf::from("/w/b.md")),
            (local.clone(), PathBuf::from("/w/a.md")),
            (local.clone(), PathBuf::from("/w/b.md")), // two panes on one file
            (local.clone(), PathBuf::from("/w/shot.png")),
            (remote.clone(), PathBuf::from("/srv/plan.md")),
            (remote.clone(), PathBuf::from("/srv/notes.txt")),
        ];
        let want = watch_paths(shown);
        assert_eq!(want[&local], ["/w/a.md", "/w/b.md"]);
        assert_eq!(want[&remote], ["/srv/plan.md"]);
        // A screen with no markdown asks for nothing.
        assert!(watch_paths(vec![(local, PathBuf::from("/w/x.pdf"))]).is_empty());
    }

    #[test]
    fn send_target_follows_session() {
        let host = HostId::local();
        let sessions = store(&host, vec![session("s1", LIVE, &[])]);
        assert_eq!(send_target(&following("s1"), &host, &sessions, None, true), Ok("s1".into()));
        // Not running.
        let closed = store(&host, vec![session("s1", SessionState::Closed, &[])]);
        assert_eq!(send_target(&following("s1"), &host, &closed, None, true), Err(SendBlock::NotRunning));
        let external = store(&host, vec![session("s1", SessionState::External { pid: Some(9) }, &[])]);
        assert_eq!(send_target(&following("s1"), &host, &external, None, true), Err(SendBlock::NotRunning));
        assert_eq!(send_target(&following("gone"), &host, &sessions, None, true), Err(SendBlock::NotRunning));
        // No session yet.
        let none = PreviewLeaf { session: None, ..following("s1") };
        assert_eq!(send_target(&none, &host, &sessions, None, true), Err(SendBlock::NoSession));
        // No comment tools: the preview turned off, or a dev container session.
        assert_eq!(send_target(&following("s1"), &host, &sessions, None, false), Err(SendBlock::NoPlugin));
        let mut boxed = session("s1", LIVE, &[]);
        boxed.container = Some(ContainerPlace { host_folder: None, path: "/w".into() });
        let boxed = store(&host, vec![boxed]);
        assert_eq!(send_target(&following("s1"), &host, &boxed, None, true), Err(SendBlock::NoPlugin));
    }

    #[test]
    fn send_target_holding_pane_uses_sender_when_live() {
        let host = HostId::local();
        let sessions =
            store(&host, vec![session("other", LIVE, &["t9:0"]), session("sender", LIVE, &["t1:0", "t1:1"])]);
        assert_eq!(send_target(&holding("t1:1"), &host, &sessions, None, true), Ok("sender".into()));
    }

    #[test]
    fn send_target_holding_pane_without_live_sender_is_blocked() {
        let host = HostId::local();
        let closed = store(&host, vec![session("sender", SessionState::Closed, &["t1:0"]), session("x", LIVE, &[])]);
        assert_eq!(send_target(&holding("t1:0"), &host, &closed, None, true), Err(SendBlock::NoSession));
        // A file no listed session sent (dropped from elsewhere).
        assert_eq!(send_target(&holding("nobody"), &host, &closed, None, true), Err(SendBlock::NoSession));
        // The sender on another host does not count.
        let elsewhere = store(&HostId::named("box"), vec![session("sender", LIVE, &["t1:0"])]);
        assert_eq!(send_target(&holding("t1:0"), &host, &elsewhere, None, true), Err(SendBlock::NoSession));
    }

    #[test]
    fn host_away_blocks() {
        let host = HostId::named("box");
        let sessions = store(&host, vec![session("s1", LIVE, &[])]);
        let blocked = send_target(&following("s1"), &host, &sessions, Some("box: not connected"), true);
        assert_eq!(blocked, Err(SendBlock::HostAway("box: not connected".into())));
        let block = blocked.unwrap_err();
        assert!(block.blocks_add());
        assert_eq!(block.reason(), "box: not connected");
        assert!(!SendBlock::NoSession.blocks_add());
        assert!(!SendBlock::NotRunning.blocks_add());
        assert!(!SendBlock::NoPlugin.blocks_add());
    }

    #[test]
    fn bypass_warning_only_for_bypass() {
        let mut info = session("s1", LIVE, &[]);
        assert!(!bypass_warning(&info));
        for mode in ["default", "acceptEdits", "plan", "auto"] {
            info.permission_mode = Some(mode.into());
            assert!(!bypass_warning(&info), "{mode}");
        }
        info.permission_mode = Some("bypassPermissions".into());
        assert!(bypass_warning(&info));
    }

    #[test]
    fn new_comment_copies_the_anchor() {
        let anchor = Anchor { quote: "q".into(), before: "b".into(), after: "a".into(), block: 4 };
        let new = new_comment(&anchor, "why?".into());
        assert_eq!(
            new,
            NewComment { quote: "q".into(), before: "b".into(), after: "a".into(), block: 4, text: "why?".into() }
        );
    }

    #[test]
    fn resolved_heading_counts() {
        assert_eq!(resolved_heading(1), "Claude resolved 1 comment");
        assert_eq!(resolved_heading(3), "Claude resolved 3 comments");
    }
}
