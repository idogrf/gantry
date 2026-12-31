//! Review comments on previewed markdown files, without drawing: each shown file's comments as its daemon sent them,
//! which files each daemon watches, the preview's comment actions as daemon requests, where a Send goes, and the
//! pop-ups for resolved comments and failed sends.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use app_core::attention::AlertKind;
use app_core::comment_anchor::Anchor;
use app_core::comment_message::{copy_path, copy_text};
use app_core::comments::{FileComments, SendBlock, bypass_warning, new_comment, send_target, watch_paths};
use app_core::dialogs;
use app_core::preview::{FileKind, kind_of};
use app_core::split_tree::NodeId;
use gpui::{App, ClipboardItem, Context, Window};
use protocol::comments::Comment;
use protocol::host::HostId;

use super::preview::watch_changes;
use super::{DialogAction, WorkspaceView};
use crate::settings_store::SettingsStore;

impl WorkspaceView {
    /// The markdown files on screen, per host: the active file of each preview pane in the visible tab (focused window
    /// or not), as the daemon is asked about them.
    fn comment_files_on_screen(&self, cx: &App) -> BTreeMap<HostId, Vec<String>> {
        let Some(tab) = self.workspace.active_tab().filter(|tab| !tab.settings) else { return BTreeMap::new() };
        let shown = tab
            .root
            .leaves()
            .into_iter()
            .filter(|leaf| self.previews.contains_key(leaf))
            .filter_map(|leaf| self.active_file(leaf, cx))
            .map(|(key, _)| (key.host, key.path));
        watch_paths(shown)
    }

    /// The host and path of preview `leaf`'s active file when it is markdown (the only kind that takes comments).
    fn comment_file(&self, leaf: NodeId, cx: &App) -> Option<(HostId, String)> {
        if !self.previews.contains_key(&leaf) {
            return None;
        }
        let (key, _) = self.active_file(leaf, cx)?;
        (kind_of(&key.path) == FileKind::Markdown).then(|| (key.host, key.path.to_string_lossy().into_owned()))
    }

    /// Tell each connected host which of its markdown files are on screen when that changed (`WatchComments`, the
    /// same rules as `WatchSentFiles`), and forget the comments of files no longer shown. Runs wherever the files on
    /// screen can change: `push_preview_models` (every model change: a file tab, a new file, the session list),
    /// `previews_in_view` (another tab, the window) and `sync_watch` (a closed pane).
    pub(super) fn sync_comment_watch(&mut self, cx: &mut Context<Self>) {
        let want = self.comment_files_on_screen(cx);
        let connected: Vec<HostId> =
            self.hosts.iter().filter(|(_, conn)| conn.connected).map(|(host, _)| host.clone()).collect();
        for (host, paths) in watch_changes(&want, &self.comments_watched, &self.comments_fresh, &connected) {
            self.comments_fresh.remove(&host);
            if let Some(client) = self.client(&host) {
                client.watch_comments(&paths);
            }
            if paths.is_empty() {
                self.comments_watched.remove(&host);
            } else {
                self.comments_watched.insert(host, paths);
            }
        }
        self.comments.retain(|(host, path), _| want.get(host).is_some_and(|paths| paths.contains(path)));
    }

    /// `host`'s daemon starts over (a new connection) or is forgotten: what it watches is sent again.
    pub(super) fn reset_comment_watch(&mut self, host: &HostId, fresh: bool) {
        self.comments_watched.remove(host);
        if fresh {
            self.comments_fresh.insert(host.clone());
        } else {
            self.comments_fresh.remove(host);
        }
    }

    /// A file's comments arrived: keep them, give the previews their models, and pop up "Claude resolved n
    /// comments" for the ones that turned resolved since the last list (none for a file's first list).
    pub(super) fn comments_arrived(
        &mut self,
        host: &HostId,
        path: &str,
        comments: &[Comment],
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // A late reply for a file no longer watched would become a stale baseline when the file comes back.
        if !self.comments_watched.get(host).is_some_and(|paths| paths.iter().any(|watched| watched == path)) {
            return;
        }
        let key = (host.clone(), path.to_string());
        let (resolved, resolver) = self.comments.get(&key).map_or((0, None), |known| {
            let now: Vec<&Comment> = known.resolved_now(comments).collect();
            (now.len(), now.iter().find_map(|comment| comment.session.clone()))
        });
        self.comments.insert(key, FileComments { comments: comments.to_vec() });
        if resolved > 0
            && let Some(leaf) = self.comment_leaf(host, path, cx)
        {
            let session = resolver
                .or_else(|| self.workspace.preview_session(leaf).map(|(_, id)| id.to_string()))
                .unwrap_or_default();
            let kind = AlertKind::CommentsResolved { path: PathBuf::from(path), count: resolved };
            self.push_comment_toast(leaf, host, session, kind, window, cx);
        }
        self.update_previews(cx);
    }

    /// Sending comments failed (they stay open): an error pop-up with the daemon's reason. Never retried.
    pub(super) fn comment_send_failed(
        &mut self,
        host: &HostId,
        path: &str,
        session: &str,
        reason: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let leaf = self
            .comment_leaf(host, path, cx)
            .or_else(|| {
                self.workspace
                    .leaves
                    .iter()
                    .find(|(_, leaf)| leaf.session.as_deref() == Some(session))
                    .map(|(id, _)| *id)
            })
            .or_else(|| self.workspace.active_tab().map(|tab| tab.focused));
        if let Some(leaf) = leaf {
            let kind = AlertKind::CommentSendFailed { path: PathBuf::from(path), reason: reason.to_string() };
            self.push_comment_toast(leaf, host, session.to_string(), kind, window, cx);
        }
    }

    /// The daemon refused or failed an edit, delete or reopen on `host`'s `path`: an error pop-up on the preview
    /// showing it (else the focused pane).
    pub(super) fn comment_change_failed(
        &mut self,
        host: &HostId,
        path: &str,
        reason: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let leaf = self.comment_leaf(host, path, cx).or_else(|| self.workspace.active_tab().map(|tab| tab.focused));
        if let Some(leaf) = leaf {
            let session = self.workspace.preview_session(leaf).map(|(_, id)| id.to_string()).unwrap_or_default();
            let kind = AlertKind::CommentChangeFailed { path: PathBuf::from(path), reason: reason.to_string() };
            self.push_comment_toast(leaf, host, session, kind, window, cx);
        }
    }

    /// The preview pane showing `host`'s `path`: one in the visible tab first, else any.
    fn comment_leaf(&self, host: &HostId, path: &str, cx: &App) -> Option<NodeId> {
        let shows = |leaf: &NodeId| self.comment_file(*leaf, cx).is_some_and(|(h, p)| &h == host && p == path);
        let visible: HashSet<NodeId> =
            self.workspace.active_tab().map(|tab| tab.root.leaves().into_iter().collect()).unwrap_or_default();
        let mut leaves: Vec<NodeId> = self.previews.keys().copied().filter(shows).collect();
        leaves.sort_by_key(|leaf| (!visible.contains(leaf), *leaf));
        leaves.first().copied()
    }
}

/// What the preview's comment events call, and what its model reads.
impl WorkspaceView {
    /// The comments of preview `leaf`'s active markdown file; `None` before its daemon sent them (or not markdown).
    pub(super) fn file_comments(&self, leaf: NodeId, cx: &App) -> Option<&FileComments> {
        self.comments.get(&self.comment_file(leaf, cx)?)
    }

    /// Where a Send from preview `leaf` goes, or why it cannot go now.
    pub(super) fn comment_send_target(&self, leaf: NodeId, cx: &App) -> Result<String, SendBlock> {
        let entry = self.workspace.leaves.get(&leaf).ok_or(SendBlock::NoSession)?;
        let preview = entry.preview.as_ref().ok_or(SendBlock::NoSession)?;
        let away = self
            .client(&entry.host)
            .is_none()
            .then(|| format!("{}: {}", entry.host.name(), self.host_state(&entry.host).label()));
        let plugin = cx.global::<SettingsStore>().settings().preview.enabled;
        send_target(preview, &entry.host, self.sidebar.read(cx).sessions(), away.as_deref(), plugin)
    }

    /// Whether a Send from preview `leaf` would reach a session that holds messages until the user approves them.
    pub(super) fn comment_bypass(&self, leaf: NodeId, cx: &App) -> bool {
        let Ok(session) = self.comment_send_target(leaf, cx) else { return false };
        let Some(host) = self.workspace.leaves.get(&leaf).map(|entry| &entry.host) else { return false };
        self.sidebar.read(cx).sessions().get(host, &session).is_some_and(bypass_warning)
    }

    /// Add a comment on `anchor` of preview `leaf`'s active file, sent at once when `send` (Send comment). When the
    /// Send is blocked meanwhile, the comment is kept open and a pop-up says why.
    pub(super) fn add_comment(
        &mut self,
        leaf: NodeId,
        anchor: Anchor,
        text: String,
        send: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((host, path)) = self.comment_file(leaf, cx) else { return };
        let target = if send { Some(self.comment_send_target(leaf, cx)) } else { None };
        if let Some(client) = self.client(&host) {
            let send_to = target.as_ref().and_then(|target| target.as_deref().ok());
            client.add_comment(&path, new_comment(&anchor, text), send_to);
        }
        if let Some(Err(block)) = target {
            self.comment_blocked(leaf, &host, &path, &block, window, cx);
        }
    }

    /// Send every open comment of preview `leaf`'s active file (Send comments), or say why it cannot go.
    pub(super) fn send_comments(&mut self, leaf: NodeId, window: &Window, cx: &mut Context<Self>) {
        let Some((host, path)) = self.comment_file(leaf, cx) else { return };
        match self.comment_send_target(leaf, cx) {
            Ok(session) => {
                if let Some(client) = self.client(&host) {
                    client.send_comments(&path, &session);
                }
            }
            Err(block) => self.comment_blocked(leaf, &host, &path, &block, window, cx),
        }
    }

    /// Put every open comment of preview `leaf`'s active file on the clipboard as one message, to paste into a session
    /// a Send cannot reach. They stay open.
    pub(super) fn copy_comments(&mut self, leaf: NodeId, cx: &mut Context<Self>) {
        let Some((key, id)) = self.active_file(leaf, cx) else { return };
        let Some(file) = self.file_comments(leaf, cx) else { return };
        let path = copy_path(&key.path, &key.host, self.sidebar.read(cx).sessions());
        let source = self.source_of(leaf, &id, cx);
        if let Some(text) = copy_text(&path, source.as_deref(), &file.comments) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Change the text of open comment `id` of preview `leaf`'s active file.
    pub(super) fn edit_comment(&mut self, leaf: NodeId, id: &str, text: &str, cx: &mut Context<Self>) {
        if let Some((host, path)) = self.comment_file(leaf, cx)
            && let Some(client) = self.client(&host)
        {
            client.edit_comment(&path, id, text);
        }
    }

    /// Make comment `id` of preview `leaf`'s active file open again.
    pub(super) fn reopen_comment(&mut self, leaf: NodeId, id: &str, cx: &mut Context<Self>) {
        if let Some((host, path)) = self.comment_file(leaf, cx)
            && let Some(client) = self.client(&host)
        {
            client.reopen_comment(&path, id);
        }
    }

    /// Delete open or resolved comment `id` of preview `leaf`'s active file.
    pub(super) fn delete_comment(&mut self, leaf: NodeId, id: &str, cx: &mut Context<Self>) {
        if let Some((host, path)) = self.comment_file(leaf, cx)
            && let Some(client) = self.client(&host)
        {
            client.delete_comment(&path, id);
        }
    }

    /// Ask before deleting the open and resolved comments of preview `leaf`'s active file (Delete all in the list).
    pub(super) fn confirm_delete_all(&mut self, leaf: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, path)) = self.comment_file(leaf, cx) else { return };
        let Some(file) = self.file_comments(leaf, cx) else { return };
        let ids = file.deletable_ids();
        if ids.is_empty() {
            return;
        }
        let name = std::path::Path::new(&path).file_name().map_or(path.clone(), |n| n.to_string_lossy().into_owned());
        let spec = dialogs::delete_comments(&name, ids.len(), file.sent_count());
        self.open_dialog(spec, DialogAction::DeleteComments { leaf, ids }, window, cx);
    }

    /// A Send that could not go out: the error pop-up with the block's reason.
    fn comment_blocked(
        &mut self,
        leaf: NodeId,
        host: &HostId,
        path: &str,
        block: &SendBlock,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.workspace.preview_session(leaf).map(|(_, id)| id.to_string()).unwrap_or_default();
        let kind = AlertKind::CommentSendFailed { path: PathBuf::from(path), reason: block.reason() };
        self.push_comment_toast(leaf, host, session, kind, window, cx);
    }
}
