use super::{DialogAction, Restart, RestartStage, WorkspaceView};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use app_core::attention::{Alert, AlertKind, alert_channels, describe};
use app_core::dialogs;
use app_core::split_tree::NodeId;
use daemon::client::ClientEvent;
use gpui::{Context, Window};
use protocol::host::{HostId, PaneKey};
use protocol::message::{SessionInfo, SessionState};

use app_core::session_tree::{Tone, Unseen, session_title, status_tone};

use crate::alerts::{self, Notice};
use crate::git_diff_view::DiffState;
use crate::recents_view::SEARCH_LIMIT;
use crate::settings_store::SettingsStore;

impl WorkspaceView {
    pub(super) fn on_events(
        &mut self,
        host: &HostId,
        events: Vec<ClientEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for event in events {
            // By value: a file's bytes can be 25 MB, so they are moved to the cache, never cloned.
            let event = match event {
                ClientEvent::FileContents { request, body } => {
                    self.on_file_contents(host, request, body, window, cx);
                    continue;
                }
                event => event,
            };
            match &event {
                ClientEvent::FileContents { .. } => {} // taken above
                ClientEvent::Output { pane, .. }
                | ClientEvent::Resync { pane, .. }
                | ClientEvent::PasteImageSaved { pane, .. }
                | ClientEvent::PasteImageFailed { pane, .. } => {
                    if let Some(slot) = self
                        .workspace
                        .leaf_for_pane(&PaneKey::new(host.clone(), *pane))
                        .and_then(|leaf| self.slots.get(&leaf))
                    {
                        slot.view.update(cx, |view, cx| view.on_event(&event, cx));
                    }
                }
                ClientEvent::Exited { pane, code } => {
                    if let Some(leaf) = self.workspace.pane_exited(&PaneKey::new(host.clone(), *pane)) {
                        let paused = self.workspace.is_paused(leaf);
                        self.slots[&leaf].view.update(cx, |view, cx| view.ended(Some(*code), paused, cx));
                        self.save(cx);
                        match self.restarts.remove(&leaf) {
                            Some(RestartStage::Stopping(restart)) => self.restart_leaf(leaf, restart, window, cx),
                            Some(RestartStage::Started(at, restart))
                                if *code != 0 && at.elapsed() < Duration::from_secs(3) =>
                            {
                                match restart {
                                    Restart::Rename(_) => {
                                        let spec = dialogs::rename_failed(host.remote_name());
                                        self.open_dialog(spec, DialogAction::Ack, window, cx);
                                    }
                                    // Claude refused `--chrome`: the session goes back to plain resumes.
                                    Restart::Chrome(true) => {
                                        if let Some(session) = self.workspace.leaves[&leaf].session.clone()
                                            && self.workspace.set_chrome(&session, false)
                                        {
                                            self.save(cx);
                                            self.sync_panes(cx);
                                        }
                                        let spec = dialogs::chrome_failed(host.remote_name());
                                        self.open_dialog(spec, DialogAction::Ack, window, cx);
                                    }
                                    Restart::Chrome(false) => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ClientEvent::Spawned { request, pane, cwd } => match self.pending.remove(request) {
                    Some(leaf) => {
                        self.workspace.pane_started(leaf, *pane, cwd.clone());
                        let launch = self.workspace.leaves[&leaf].launch.clone();
                        self.slots[&leaf].view.update(cx, |view, cx| view.attach(*pane, launch, cx));
                        if self.workspace.focused() == Some(leaf)
                            && let Some(client) = self.client(host)
                        {
                            client.focus(*pane);
                        }
                        self.save(cx);
                    }
                    // The leaf was closed while its process was starting.
                    None => {
                        if let Some(client) = self.client(host) {
                            client.kill(*pane);
                        }
                    }
                },
                ClientEvent::SpawnFailed { request, error } => {
                    if let Some(leaf) = self.pending.remove(request) {
                        self.slots[&leaf].view.update(cx, |view, cx| view.failed(error.clone(), cx));
                    }
                }
                ClientEvent::Sessions { sessions } => {
                    self.track_sessions(host, sessions, cx);
                    if self.recents.is_some()
                        && !self.search_query.is_empty()
                        && !self.search_answers.contains_key(host)
                    {
                        // The host connected while a search is on: ask it the same query.
                        if let Some(client) = self.client(host) {
                            client.search(self.search_request, &self.search_query, SEARCH_LIMIT);
                        }
                        self.search_answers.insert(host.clone(), Default::default());
                        self.push_search_hits(cx);
                    }
                    self.attention.reset(host, sessions);
                    let sessions = sessions.clone();
                    self.sidebar.update(cx, |sidebar, cx| sidebar.set_sessions(host, sessions, cx));
                    // A fresh connection (a new daemon): what to watch is sent again.
                    self.watch_sent.remove(host);
                    self.watch_fresh.insert(host.clone());
                    self.reset_comment_watch(host, true);
                    self.update_previews(cx);
                    self.previews_in_view(window, cx);
                    self.remember_folders(host, cx);
                    self.push_recents(cx);
                    self.resume_finished(window, cx);
                }
                ClientEvent::ClaudeDirsIndexed => {
                    if host.is_local() {
                        self.local_dirs_indexed = true;
                        self.resume_finished(window, cx);
                    }
                }
                ClientEvent::SessionsChanged { upserted, removed } => {
                    self.track_sessions(host, upserted, cx);
                    self.drop_marks_of_changed(host, upserted, cx);
                    let alerts = self.attention.update(host, upserted, removed);
                    let upserted = upserted.clone();
                    self.sidebar.update(cx, |sidebar, cx| sidebar.apply(host, upserted, removed, cx));
                    self.update_previews(cx);
                    self.previews_in_view(window, cx);
                    self.remember_folders(host, cx);
                    self.restart_drained(host, window, cx);
                    for alert in alerts {
                        self.raise(alert, window, cx);
                    }
                }
                ClientEvent::TakeOverResult { session, outcome } => {
                    self.on_take_over(host.clone(), session.clone(), outcome.clone(), window, cx)
                }
                ClientEvent::ContainerFound { request, container } => {
                    self.on_container_found(*request, container.clone(), window, cx)
                }
                ClientEvent::SearchResults { request, hits } => {
                    if *request == self.search_request {
                        let answer = self.search_answers.entry(host.clone()).or_default();
                        (answer.hits, answer.answered) = (hits.clone(), true);
                        self.push_search_hits(cx);
                    }
                }
                ClientEvent::SearchIndexing { done, total } => {
                    let progress = (done < total).then(|| (done * 100 / (*total).max(1)) as u8);
                    self.search_answers.entry(host.clone()).or_default().progress = progress;
                    self.push_search_state(cx);
                }
                ClientEvent::SearchUnavailable { .. } => {
                    self.search_answers.entry(host.clone()).or_default().unavailable = true;
                    self.push_search_hits(cx);
                    self.push_search_state(cx);
                }
                ClientEvent::DirListing { request, path, dirs } => {
                    if let Some((view, _)) = &self.launcher {
                        let (path, dirs) = (path.clone(), dirs.clone());
                        view.update(cx, |view, cx| view.set_listing(*request, path, dirs, cx));
                    }
                }
                ClientEvent::DirListingFailed { request, reason } => {
                    if let Some((view, _)) = &self.launcher {
                        let reason = reason.clone();
                        view.update(cx, |view, cx| view.set_listing_failed(*request, reason, cx));
                    }
                }
                ClientEvent::GitStatus { request, state } => {
                    if self.git.apply(host, *request, Ok(state.clone()), Instant::now()) {
                        self.refresh_git_diff(false, cx);
                        cx.notify();
                    }
                }
                ClientEvent::GitDiff { request, body, .. } => {
                    if let Some(page) = self.git_page.as_mut().filter(|p| p.host == *host && p.request == *request) {
                        page.state = DiffState::from_body(body.clone());
                        cx.notify();
                    }
                }
                ClientEvent::GitCommit { request, detail } => {
                    let current = self.git_page.as_ref().is_some_and(|page| {
                        page.host == *host && page.commit.as_ref().is_some_and(|commit| commit.request == *request)
                    });
                    if current {
                        let first = detail.files.first().map(|file| (file.path.clone(), file.old_path.clone()));
                        if let Some(commit) = self.git_page.as_mut().and_then(|page| page.commit.as_mut()) {
                            commit.detail = Some(detail.clone());
                        }
                        if let Some((path, old_path)) = first {
                            self.pick_git_file(path, old_path, false, cx);
                        }
                        cx.notify();
                    }
                }
                ClientEvent::GitUnavailable { request, problem } => {
                    let reason = match problem {
                        protocol::message::GitProblem::NotRepo => "this folder is not in a git repository".to_string(),
                        protocol::message::GitProblem::NoGit => "git is not installed on this host".to_string(),
                        protocol::message::GitProblem::Failed { reason } => reason.clone(),
                    };
                    if let Some(commit) = self
                        .git_page
                        .as_mut()
                        .filter(|page| page.host == *host)
                        .and_then(|page| page.commit.as_mut())
                        .filter(|commit| commit.request == *request)
                    {
                        commit.failed = Some(reason);
                        cx.notify();
                    } else if let Some(page) =
                        self.git_page.as_mut().filter(|p| p.host == *host && p.request == *request)
                    {
                        page.state = DiffState::Failed(reason);
                        cx.notify();
                    } else if self.git.apply(host, *request, Err(problem.clone()), Instant::now()) {
                        cx.notify();
                    }
                }
                ClientEvent::Comments { path, comments } => self.comments_arrived(host, path, comments, window, cx),
                ClientEvent::CommentSendFailed { path, session, reason } => {
                    self.comment_send_failed(host, path, session, reason, window, cx)
                }
                ClientEvent::CommentChangeFailed { path, reason } => {
                    self.comment_change_failed(host, path, reason, window, cx)
                }
                ClientEvent::TakenOver if !host.is_local() => self.host_taken_over(host, cx),
                ClientEvent::Disconnected if !host.is_local() => self.host_dropped(host, window, cx),
                ClientEvent::TakenOver | ClientEvent::Disconnected => {
                    if matches!(event, ClientEvent::TakenOver) {
                        cx.quit();
                        continue;
                    }
                    if let Some(conn) = self.hosts.get_mut(host) {
                        conn.connected = false;
                    }
                    self.forget_host_reads(host);
                    let leaves: Vec<NodeId> = self
                        .workspace
                        .leaves
                        .iter()
                        .filter(|(_, leaf)| &leaf.host == host)
                        .map(|(id, _)| *id)
                        .collect();
                    for leaf in leaves {
                        if let Some(slot) = self.slots.get(&leaf) {
                            slot.view.update(cx, |view, cx| view.disconnected(cx));
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    /// Leaves follow the session their pane runs (it changes on `/clear`).
    fn track_sessions(&mut self, host: &HostId, sessions: &[SessionInfo], cx: &mut Context<Self>) {
        let mut changed = false;
        for session in sessions {
            if let SessionState::Managed { pane } = session.state {
                changed |= self.workspace.session_seen(&PaneKey::new(host.clone(), pane), &session.id);
            }
        }
        if changed {
            let stale: Vec<NodeId> = self
                .preview_undo
                .iter()
                .filter(|(leaf, (closed_in, _))| {
                    self.workspace.preview_session(**leaf).is_none_or(|(_, session)| session != closed_in)
                })
                .map(|(leaf, _)| *leaf)
                .collect();
            for leaf in stale {
                self.preview_undo.remove(&leaf);
                if let Some(slot) = self.previews.get(&leaf) {
                    slot.view.update(cx, |view, cx| view.hide_undo(cx));
                }
            }
            self.save(cx);
        }
    }

    /// Remember an SSH host's recent folders in the layout, for the launcher while the host is away.
    fn remember_folders(&mut self, host: &HostId, cx: &mut Context<Self>) {
        self.welcome_items.take();
        self.push_launcher_folders(cx);
        if host.is_local() {
            return;
        }
        let sessions: Vec<SessionInfo> =
            self.sidebar.read(cx).sessions().all().filter(|s| s.host == *host).cloned().collect();
        let refs: Vec<&SessionInfo> = sessions.iter().collect();
        if self.workspace.remember_host_folders(host, &refs) {
            self.save(cx);
        }
    }

    /// Drop the hand-made unread mark of every session whose status is no longer Idle.
    fn drop_marks_of_changed(&mut self, host: &HostId, sessions: &[SessionInfo], cx: &mut Context<Self>) {
        let mut changed = false;
        for session in sessions {
            let SessionState::Managed { pane } = session.state else { continue };
            let Some(leaf) = self.workspace.leaf_for_pane(&PaneKey::new(host.clone(), pane)) else { continue };
            if status_tone(session.status.as_ref(), session.shell, Unseen::No) != Tone::Idle
                && self.workspace.set_unread(leaf, false)
            {
                self.unseen.remove(&leaf);
                changed = true;
            }
        }
        if changed {
            self.save(cx);
            self.sync_unseen(cx);
        }
    }

    /// Raise `alert` on the channels the settings allow for its pane (badge, notification, sound).
    fn raise(&mut self, alert: Alert, window: &mut Window, cx: &mut Context<Self>) {
        let Some(leaf) = self.workspace.leaf_for_pane(&alert.pane) else { return };
        // The user paused it: its Claude may report Idle while it stops, which is no result to announce.
        if self.workspace.leaves[&leaf].paused {
            return;
        }
        let settings = cx.global::<SettingsStore>().settings().clone();
        let visible = self.workspace.is_visible(leaf);
        let channels = alert_channels(
            &settings.alerts,
            &alert.kind,
            visible,
            window.is_window_active(),
            self.alert_preview_in_view(&alert),
        );
        if channels.badge && alert.kind.marks_unseen() {
            self.unseen.insert(leaf, alert.kind.clone());
            self.sync_unseen(cx);
            self.clear_seen(window, cx);
        }
        if channels.popup {
            self.push_toast(leaf, alert.clone(), window, cx);
        }
        if !channels.notification && channels.sound.is_none() {
            return;
        }
        let sidebar = self.sidebar.read(cx);
        let session = sidebar.sessions().get(&alert.pane.host, &alert.session);
        let title = session.map(|session| session_title(session).to_string()).unwrap_or_default();
        let last_prompt = session.and_then(|session| session.last_prompt.as_deref());
        let (summary, body) = describe(&alert.kind, &title, last_prompt);
        alerts::deliver(Notice { leaf, summary, body }, channels, settings.alerts.volume, self.clicked.clone());
    }

    /// Forget alerts of the panes the user has seen: on screen in the active window for `alerts.readAfterSeconds`.
    /// While one is still waiting, a timer looks again when it is due.
    pub(super) fn clear_seen(&mut self, window: &Window, cx: &mut Context<Self>) {
        let active = window.is_window_active();
        let delay = Duration::from_secs(cx.global::<SettingsStore>().settings().alerts.read_after_seconds.into());
        let before = self.unseen.len();
        let workspace = &self.workspace;
        let wait = forget_seen(
            &mut self.unseen,
            &mut self.seen_since,
            |leaf| workspace.is_unread(leaf),
            |leaf| active && workspace.is_visible(leaf),
            Instant::now(),
            delay,
        );
        self.read_timer = wait.map(|wait| {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update_in(cx, |view, window, cx| view.clear_seen(window, cx));
            })
        });
        if self.unseen.len() != before {
            self.sync_unseen(cx);
        }
        self.previews_in_view(window, cx);
        if active {
            cx.notify();
        }
    }

    /// Tell the sidebar which sessions carry the unseen badge.
    pub(super) fn sync_unseen(&self, cx: &mut Context<Self>) {
        let session_of = |leaf: &NodeId| self.workspace.leaves.get(leaf)?.session.clone();
        let sessions: HashSet<String> = self.unseen.keys().filter_map(session_of).collect();
        let marked: HashSet<String> = self.workspace.unread_leaves().filter_map(|leaf| session_of(&leaf)).collect();
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_unseen(sessions, marked, cx));
    }

    /// Why `leaf`'s result is unseen, if it is.
    pub(super) fn unseen_of(&self, leaf: NodeId) -> Unseen {
        if self.workspace.is_unread(leaf) {
            Unseen::Marked
        } else if self.unseen.contains_key(&leaf) {
            Unseen::Alert
        } else {
            Unseen::No
        }
    }
}

/// Drop the alerts of the leaves that have been visible since `delay` ago (`since` keeps when each came into view),
/// except those marked unread by hand. Returns how long until the next waiting one is due, if any waits.
fn forget_seen(
    unseen: &mut HashMap<NodeId, AlertKind>,
    since: &mut HashMap<NodeId, Instant>,
    marked: impl Fn(NodeId) -> bool,
    visible: impl Fn(NodeId) -> bool,
    now: Instant,
    delay: Duration,
) -> Option<Duration> {
    let watched = |leaf: NodeId| visible(leaf) && !marked(leaf);
    since.retain(|leaf, _| unseen.contains_key(leaf) && watched(*leaf));
    let mut wait: Option<Duration> = None;
    unseen.retain(|leaf, _| {
        if !watched(*leaf) {
            return true;
        }
        let left = delay.saturating_sub(now.duration_since(*since.entry(*leaf).or_insert(now)));
        if left.is_zero() {
            since.remove(leaf);
            return false;
        }
        wait = Some(wait.map_or(left, |wait| wait.min(left)));
        true
    });
    wait
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_leaf_marked_unread_keeps_its_alert_in_view_while_others_are_forgotten() {
        let (marked, seen): (NodeId, NodeId) = (1, 2);
        let mut unseen = HashMap::from([(marked, AlertKind::Finished), (seen, AlertKind::Finished)]);
        let wait = forget_seen(
            &mut unseen,
            &mut HashMap::new(),
            |leaf| leaf == marked,
            |_| true,
            Instant::now(),
            Duration::ZERO,
        );
        assert_eq!(unseen.keys().copied().collect::<Vec<_>>(), vec![marked]);
        assert_eq!(wait, None);
    }

    #[test]
    fn an_alert_is_forgotten_only_after_its_pane_stayed_in_view_for_the_delay() {
        let delay = Duration::from_secs(2);
        let start = Instant::now();
        let mut unseen = HashMap::from([(1, AlertKind::Finished)]);
        let mut since = HashMap::new();
        let check =
            |unseen: &mut HashMap<NodeId, AlertKind>, since: &mut HashMap<NodeId, Instant>, visible: bool, at| {
                forget_seen(unseen, since, |_| false, |_| visible, start + Duration::from_millis(at), delay)
            };
        assert_eq!(check(&mut unseen, &mut since, true, 0), Some(delay));
        assert_eq!(check(&mut unseen, &mut since, true, 500), Some(Duration::from_millis(1500)));
        // Passing on to another tab starts the count again.
        assert_eq!(check(&mut unseen, &mut since, false, 1000), None);
        assert_eq!(check(&mut unseen, &mut since, true, 1200), Some(delay));
        assert!(unseen.contains_key(&1));
        assert_eq!(check(&mut unseen, &mut since, true, 3200), None);
        assert!(unseen.is_empty() && since.is_empty());
    }
}
