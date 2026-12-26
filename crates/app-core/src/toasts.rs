//! The in-app pop-up queue, without drawing: a pure model on a clock the caller supplies (no clock reads here).
//!
//! The view schedules one timer from [`Toasts::next_wake`] and calls [`Toasts::tick`] when it fires, so nothing runs
//! while no toast counts down.

use std::path::Path;

use protocol::host::HostId;

use crate::attention::AlertKind;
use crate::split_tree::NodeId;

/// How long a pop-up stays, counted only while the window is active and the pointer is not over it.
pub const SHOW_MS: u64 = 6_000;
/// Pop-ups shown at once; the oldest go first.
pub const MAX_SHOWN: usize = 3;
/// How long a notice stays (same pauses as [`SHOW_MS`]).
pub const NOTICE_MS: u64 = 3_000;
/// The fade-out the caller passes to [`Toasts::tick`] (0 with `animateUi` off).
pub const FADE_OUT_MS: u64 = 250;

/// One pop-up.
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    /// Stable across joins, so the view can key its fade on it.
    pub id: u64,
    /// The pane of the session.
    pub leaf: NodeId,
    /// The session's host.
    pub host: HostId,
    /// The session id.
    pub session: String,
    /// What it says.
    pub kind: ToastKind,
    /// Fading out; it can no longer be joined.
    pub leaving: bool,
    /// Time left while paused (hover, inactive window); the full life when it has not started.
    left_ms: u64,
    /// When it starts to leave; `None` while paused or leaving.
    deadline: Option<u64>,
    hovered: bool,
    /// When a leaving toast is removed.
    gone_at: Option<u64>,
}

/// What a pop-up says.
#[derive(Clone, Debug, PartialEq)]
pub enum ToastKind {
    /// A session's alert; a `FileSent` toast collects the files of its session.
    Alert(AlertKind),
    /// A short note about something the user just did, with no session (`Toast.session` is empty).
    Notice(Notice),
}

/// A short note: a heading and one line, no buttons.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    /// Its mark.
    pub mark: NoticeMark,
    /// What happened.
    pub heading: String,
    /// What it happened to.
    pub line: String,
}

/// The mark before a notice's heading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeMark {
    /// Something opened.
    Opened,
    /// Something could not be done.
    Problem,
}

impl Notice {
    /// A clicked file opened in the system's app for its type.
    pub fn opened_file(path: &Path) -> Self {
        Notice { mark: NoticeMark::Opened, heading: "Opened in default app".into(), line: last_part(path) }
    }

    /// A clicked folder opened in the file manager.
    pub fn opened_folder(path: &Path) -> Self {
        Notice { mark: NoticeMark::Opened, heading: "Opened in file manager".into(), line: last_part(path) }
    }

    /// A clicked path (`written` as in the pane) does not exist; `host` names an SSH host.
    pub fn not_found(written: &str, host: Option<&str>) -> Self {
        let heading = match host {
            Some(host) => format!("File not found on {host}"),
            None => "File not found".into(),
        };
        Notice { mark: NoticeMark::Problem, heading, line: written.into() }
    }

    /// A clicked folder that is not on this machine: on SSH host `host`, else in a dev container.
    pub fn folder_elsewhere(written: &str, host: Option<&str>) -> Self {
        let heading = match host {
            Some(host) => format!("Can't open folders on {host}"),
            None => "Can't open folders in a dev container".into(),
        };
        Notice { mark: NoticeMark::Problem, heading, line: written.into() }
    }
}

/// The last part of `path`, or all of it when it has none (`/`).
fn last_part(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// The queue, oldest first.
#[derive(Default)]
pub struct Toasts {
    list: Vec<Toast>,
    next_id: u64,
    running: bool,
}

impl Toast {
    fn is_notice(&self) -> bool {
        matches!(self.kind, ToastKind::Notice(_))
    }

    /// The alert it shows; `None` for a notice.
    fn alert(&self) -> Option<&AlertKind> {
        match &self.kind {
            ToastKind::Alert(kind) => Some(kind),
            ToastKind::Notice(_) => None,
        }
    }
}

/// Whether a new `kind` joins a shown toast of `shown` kind (same session): sent files join the session's file toast,
/// resolved comments the toast of the same file.
fn joins(shown: &AlertKind, kind: &AlertKind) -> bool {
    match (shown, kind) {
        (AlertKind::FileSent { .. }, AlertKind::FileSent { .. }) => true,
        (AlertKind::CommentsResolved { path: a, .. }, AlertKind::CommentsResolved { path: b, .. }) => a == b,
        _ => false,
    }
}

/// Whether a new `kind` replaces a shown toast of `shown` kind (same session): a status change the session's older
/// one, a failed send the older failure of the same file.
fn replaces(kind: &AlertKind, shown: &AlertKind) -> bool {
    match (kind, shown) {
        (AlertKind::CommentSendFailed { path: a, .. }, AlertKind::CommentSendFailed { path: b, .. })
        | (AlertKind::CommentChangeFailed { path: a, .. }, AlertKind::CommentChangeFailed { path: b, .. }) => a == b,
        _ => kind.is_status() && shown.is_status(),
    }
}

impl Toast {
    /// Starts or restarts the count with `left_ms`, unless something holds it.
    fn arm(&mut self, now_ms: u64, running: bool) {
        self.deadline = (running && !self.hovered && !self.leaving).then(|| now_ms + self.left_ms);
    }

    fn pause(&mut self, now_ms: u64) {
        if let Some(deadline) = self.deadline.take() {
            self.left_ms = deadline.saturating_sub(now_ms);
        }
    }
}

impl Toasts {
    /// Shows `kind` for a session. A `FileSent` joins the session's shown file toast (the files it lacks, by id, its
    /// time restarted, now the newest), a `CommentsResolved` the session's toast of that file (counts added); a status
    /// kind replaces the session's shown status toast, a `CommentSendFailed` its older failure of that file; else a
    /// new toast.
    /// The oldest go while more than [`MAX_SHOWN`] are not leaving. `running` false (window inactive) = its time
    /// starts when [`Toasts::set_running`] says so. Returns the toast's id.
    pub fn push(
        &mut self,
        leaf: NodeId,
        host: HostId,
        session: String,
        kind: AlertKind,
        now_ms: u64,
        running: bool,
    ) -> u64 {
        self.running = running;
        let same = |t: &Toast| !t.leaving && t.host == host && t.session == session;
        let mut joined = None;
        if let Some(at) = self.list.iter().position(|t| same(t) && t.alert().is_some_and(|shown| joins(shown, &kind))) {
            let mut toast = self.list.remove(at);
            match (&mut toast.kind, &kind) {
                (ToastKind::Alert(AlertKind::FileSent { files: have }), AlertKind::FileSent { files }) => {
                    for file in files {
                        if !have.iter().any(|h| h.id == file.id) {
                            have.push(file.clone());
                        }
                    }
                }
                (
                    ToastKind::Alert(AlertKind::CommentsResolved { count: have, .. }),
                    AlertKind::CommentsResolved { count, .. },
                ) => {
                    *have += count;
                }
                _ => {}
            }
            toast.leaf = leaf;
            toast.left_ms = SHOW_MS;
            toast.arm(now_ms, running);
            joined = Some(toast.id);
            self.list.push(toast);
        } else {
            self.list.retain(|t| !(same(t) && t.alert().is_some_and(|shown| replaces(&kind, shown))));
        }
        let id = joined.unwrap_or_else(|| {
            self.next_id += 1;
            let mut toast = Toast {
                id: self.next_id,
                leaf,
                host,
                session,
                kind: ToastKind::Alert(kind),
                leaving: false,
                left_ms: SHOW_MS,
                deadline: None,
                hovered: false,
                gone_at: None,
            };
            toast.arm(now_ms, running);
            self.list.push(toast);
            self.next_id
        });
        self.keep_max();
        id
    }

    /// Shows `notice` for [`NOTICE_MS`] about pane `leaf`, replacing the notice shown before it.
    pub fn push_notice(&mut self, leaf: NodeId, host: HostId, notice: Notice, now_ms: u64, running: bool) -> u64 {
        self.running = running;
        self.list.retain(|t| !(t.is_notice() && !t.leaving));
        self.next_id += 1;
        let mut toast = Toast {
            id: self.next_id,
            leaf,
            host,
            session: String::new(),
            kind: ToastKind::Notice(notice),
            leaving: false,
            left_ms: NOTICE_MS,
            deadline: None,
            hovered: false,
            gone_at: None,
        };
        toast.arm(now_ms, running);
        self.list.push(toast);
        self.keep_max();
        self.next_id
    }

    /// Drops the oldest while more than [`MAX_SHOWN`] are not leaving.
    fn keep_max(&mut self) {
        while self.list.iter().filter(|t| !t.leaving).count() > MAX_SHOWN {
            if let Some(at) = self.list.iter().position(|t| !t.leaving) {
                self.list.remove(at);
            }
        }
    }

    /// Pauses (window inactive) or resumes every toast's time, keeping what is left.
    pub fn set_running(&mut self, running: bool, now_ms: u64) {
        self.running = running;
        for toast in &mut self.list {
            if running {
                if toast.deadline.is_none() {
                    toast.arm(now_ms, true);
                }
            } else {
                // A pointer that left with the window never reports its leave: forget the hover.
                toast.hovered = false;
                toast.pause(now_ms);
            }
        }
    }

    /// Pauses or resumes one toast's time (the pointer over it).
    pub fn set_hovered(&mut self, id: u64, hovered: bool, now_ms: u64) {
        let running = self.running;
        if let Some(toast) = self.list.iter_mut().find(|t| t.id == id) {
            toast.hovered = hovered;
            if hovered {
                toast.pause(now_ms);
            } else if toast.deadline.is_none() {
                toast.arm(now_ms, running);
            }
        }
    }

    /// Removes a toast at once.
    pub fn dismiss(&mut self, id: u64) {
        self.list.retain(|t| t.id != id);
    }

    /// Removes the toasts of a closed pane at once.
    pub fn remove_leaf(&mut self, leaf: NodeId) {
        self.list.retain(|t| t.leaf != leaf);
    }

    /// Moves the queue to `now_ms`: a toast past its deadline starts leaving (removed after `fade_ms`, at once when 0),
    /// a leaving one past its end is removed. Returns whether anything changed.
    pub fn tick(&mut self, now_ms: u64, fade_ms: u64) -> bool {
        let before = self.list.len();
        let mut changed = false;
        for toast in &mut self.list {
            if toast.deadline.is_some_and(|d| d <= now_ms) {
                toast.deadline = None;
                toast.leaving = true;
                toast.gone_at = Some(now_ms + fade_ms);
                changed = true;
            }
        }
        self.list.retain(|t| t.gone_at.is_none_or(|g| g > now_ms));
        changed || self.list.len() != before
    }

    /// Milliseconds until the next change (a deadline or the end of a fade); `None` while nothing counts down.
    pub fn next_wake(&self, now_ms: u64) -> Option<u64> {
        self.list.iter().filter_map(|t| t.deadline.or(t.gone_at)).min().map(|at| at.saturating_sub(now_ms))
    }

    /// The toasts, oldest first (drawn bottom-up: the newest nearest the corner).
    pub fn shown(&self) -> &[Toast] {
        &self.list
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::message::SentFile;
    use std::path::Path;

    fn push(t: &mut Toasts, leaf: NodeId, session: &str, kind: AlertKind, now: u64, running: bool) -> u64 {
        t.push(leaf, HostId::local(), session.into(), kind, now, running)
    }

    fn needs() -> AlertKind {
        AlertKind::NeedsInput { reason: None }
    }

    fn files(ids: &[&str]) -> AlertKind {
        let files = ids
            .iter()
            .map(|id| SentFile {
                id: (*id).into(),
                path: format!("/r/{id}.md").into(),
                sent_ms: 0,
                caption: None,
                backlog: false,
            })
            .collect();
        AlertKind::FileSent { files }
    }

    fn file_ids(t: &Toast) -> Vec<String> {
        match &t.kind {
            ToastKind::Alert(AlertKind::FileSent { files }) => files.iter().map(|f| f.id.clone()).collect(),
            _ => panic!("not a file toast"),
        }
    }

    #[test]
    fn a_toast_leaves_after_six_seconds() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", needs(), 0, true);
        assert_eq!(t.next_wake(0), Some(6000));
        assert!(!t.tick(5999, 250));
        assert!(t.tick(6000, 250));
        assert!(t.shown()[0].leaving);
        assert_eq!(t.next_wake(6000), Some(250));
        assert!(!t.tick(6249, 250));
        assert!(t.tick(6250, 250));
        assert!(t.shown().is_empty());
        assert_eq!(t.next_wake(6250), None);

        push(&mut t, 1, "s", needs(), 0, true);
        assert!(t.tick(6000, 0));
        assert!(t.shown().is_empty());
    }

    #[test]
    fn hover_pauses_only_that_toast() {
        let mut t = Toasts::default();
        let a = push(&mut t, 1, "a", needs(), 0, true);
        push(&mut t, 2, "b", needs(), 0, true);
        t.set_hovered(a, true, 1000);
        assert!(t.tick(7000, 250));
        assert_eq!(t.shown().len(), 2);
        assert!(!t.shown()[0].leaving);
        assert!(t.shown()[1].leaving);
        t.set_hovered(a, false, 8000);
        // 5000 ms were left at the hover: the deadline is 13000.
        assert!(t.tick(8250, 250));
        assert_eq!(t.shown().len(), 1);
        assert_eq!(t.next_wake(8250), Some(4750));
    }

    #[test]
    fn an_inactive_window_holds_the_time() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", needs(), 0, false);
        assert_eq!(t.next_wake(0), None);
        assert!(!t.tick(100_000, 250));
        t.set_running(true, 50_000);
        assert_eq!(t.next_wake(50_000), Some(6000));
        t.set_running(false, 52_000);
        assert_eq!(t.next_wake(52_000), None);
        t.set_running(true, 60_000);
        assert_eq!(t.next_wake(60_000), Some(4000));
    }

    #[test]
    fn pausing_the_window_forgets_a_hover() {
        let mut t = Toasts::default();
        let a = push(&mut t, 1, "a", needs(), 0, true);
        t.set_hovered(a, true, 1000);
        t.set_running(false, 2000);
        assert!(!t.shown()[0].hovered);
        t.set_running(true, 3000);
        assert!(t.next_wake(3000).is_some(), "the time runs again with no pointer leave");
    }

    #[test]
    fn at_most_three_and_the_oldest_goes() {
        let mut t = Toasts::default();
        for (i, s) in ["a", "b", "c", "d"].iter().enumerate() {
            push(&mut t, i as u64, s, needs(), 0, true);
        }
        let sessions: Vec<_> = t.shown().iter().map(|x| x.session.as_str()).collect();
        assert_eq!(sessions, ["b", "c", "d"]);
    }

    #[test]
    fn file_sent_joins_its_session_toast() {
        let mut t = Toasts::default();
        let first = push(&mut t, 1, "s", files(&["a", "b"]), 0, true);
        push(&mut t, 2, "other", needs(), 100, true);
        let again = push(&mut t, 1, "s", files(&["b", "c", "d"]), 2000, true);
        assert_eq!(first, again);
        assert_eq!(t.shown().len(), 2);
        let last = t.shown().last().unwrap();
        assert_eq!(last.id, first);
        assert_eq!(file_ids(last), ["a", "b", "c", "d"]);
        // The other toast (deadline 6100) is nearer than the restarted one (8000).
        assert_eq!(t.next_wake(2000), Some(4100));
        assert!(t.tick(6100, 250));
        assert_eq!(t.next_wake(6100), Some(250));
        t.tick(6350, 250);
        assert_eq!(t.next_wake(6350), Some(1650));
    }

    #[test]
    fn a_leaving_toast_is_not_joined() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", files(&["a"]), 0, true);
        t.tick(6000, 250);
        push(&mut t, 1, "s", files(&["b"]), 6100, true);
        assert_eq!(t.shown().len(), 2);
        assert!(t.shown()[0].leaving);
        assert_eq!(file_ids(&t.shown()[1]), ["b"]);
    }

    #[test]
    fn a_status_toast_replaces_the_previous_one_of_its_session() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", needs(), 0, true);
        push(&mut t, 1, "s", AlertKind::Finished, 10, true);
        assert_eq!(t.shown().len(), 1);
        assert_eq!(t.shown()[0].kind, ToastKind::Alert(AlertKind::Finished));
    }

    fn resolved(path: &str, count: usize) -> AlertKind {
        AlertKind::CommentsResolved { path: path.into(), count }
    }

    fn failed(path: &str, reason: &str) -> AlertKind {
        AlertKind::CommentSendFailed { path: path.into(), reason: reason.into() }
    }

    #[test]
    fn comments_resolved_joins_its_file_toast() {
        let mut t = Toasts::default();
        let first = push(&mut t, 1, "s", resolved("/r/a.md", 1), 0, true);
        push(&mut t, 1, "s", resolved("/r/b.md", 1), 10, true);
        let again = push(&mut t, 1, "s", resolved("/r/a.md", 2), 2000, true);
        assert_eq!(first, again);
        assert_eq!(t.shown().len(), 2);
        // The joined toast is now the newest, with the counts added and its time restarted.
        assert_eq!(t.shown()[1].kind, ToastKind::Alert(resolved("/r/a.md", 3)));
        assert_eq!(t.next_wake(2000), Some(4010));
    }

    #[test]
    fn comment_toasts_and_status_toasts_leave_each_other_alone() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", needs(), 0, true);
        push(&mut t, 1, "s", resolved("/r/a.md", 1), 0, true);
        push(&mut t, 1, "s", failed("/r/a.md", "no socket"), 0, true);
        push(&mut t, 1, "s", AlertKind::Finished, 0, true);
        let kinds: Vec<_> = t.shown().iter().filter_map(|x| x.alert().cloned()).collect();
        assert_eq!(kinds, [resolved("/r/a.md", 1), failed("/r/a.md", "no socket"), AlertKind::Finished]);
    }

    #[test]
    fn a_send_failure_replaces_the_previous_one_of_its_file() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", failed("/r/a.md", "one"), 0, true);
        push(&mut t, 1, "s", failed("/r/b.md", "other file"), 0, true);
        push(&mut t, 1, "s", failed("/r/a.md", "two"), 0, true);
        let kinds: Vec<_> = t.shown().iter().filter_map(|x| x.alert().cloned()).collect();
        assert_eq!(kinds, [failed("/r/b.md", "other file"), failed("/r/a.md", "two")]);
    }

    #[test]
    fn closing_a_pane_drops_its_toasts() {
        let mut t = Toasts::default();
        push(&mut t, 1, "a", needs(), 0, true);
        push(&mut t, 2, "b", needs(), 0, true);
        t.remove_leaf(1);
        assert_eq!(t.shown().len(), 1);
        assert_eq!(t.shown()[0].leaf, 2);
        let id = t.shown()[0].id;
        t.dismiss(id);
        assert!(t.shown().is_empty());
    }

    #[test]
    fn twenty_updates_of_one_session_stay_one_toast() {
        let mut t = Toasts::default();
        for i in 0..20u64 {
            push(&mut t, 1, "s", needs(), i, true);
            push(&mut t, 1, "s", files(&[&format!("f{i}")]), i, true);
        }
        // One status toast and one file toast.
        assert_eq!(t.shown().len(), 2);
        assert_eq!(file_ids(&t.shown()[1]).len(), 20);
    }

    fn notice(heading: &str) -> Notice {
        Notice { mark: NoticeMark::Opened, heading: heading.into(), line: "x".into() }
    }

    #[test]
    fn a_notice_leaves_after_three_seconds() {
        let mut t = Toasts::default();
        t.push_notice(1, HostId::local(), notice("Opened"), 0, true);
        assert_eq!(t.next_wake(0), Some(NOTICE_MS));
        assert!(t.tick(NOTICE_MS, 0));
        assert!(t.shown().is_empty());
    }

    #[test]
    fn a_notice_replaces_the_previous_notice_only() {
        let mut t = Toasts::default();
        push(&mut t, 1, "s", needs(), 0, true);
        t.push_notice(1, HostId::local(), notice("first"), 0, true);
        t.push_notice(2, HostId::named("box"), notice("second"), 10, true);
        assert_eq!(t.shown().len(), 2);
        assert_eq!(t.shown()[0].kind, ToastKind::Alert(needs()));
        assert_eq!(t.shown()[1].kind, ToastKind::Notice(notice("second")));
    }

    #[test]
    fn a_status_toast_never_replaces_a_notice() {
        let mut t = Toasts::default();
        t.push_notice(1, HostId::local(), notice("n"), 0, true);
        push(&mut t, 1, "", needs(), 0, true);
        assert_eq!(t.shown().len(), 2);
    }

    #[test]
    fn notices_name_what_happened() {
        let opened = Notice::opened_file(Path::new("/r/sounds/blip.wav"));
        assert_eq!(
            (opened.mark, opened.heading.as_str(), opened.line.as_str()),
            (NoticeMark::Opened, "Opened in default app", "blip.wav")
        );
        let folder = Notice::opened_folder(Path::new("/r/docs"));
        assert_eq!((folder.heading.as_str(), folder.line.as_str()), ("Opened in file manager", "docs"));
        let gone = Notice::not_found("~/x/nope.md", None);
        assert_eq!(
            (gone.mark, gone.heading.as_str(), gone.line.as_str()),
            (NoticeMark::Problem, "File not found", "~/x/nope.md")
        );
        assert_eq!(Notice::not_found("/a/b.md", Some("build-box")).heading, "File not found on build-box");
        let away = Notice::folder_elsewhere("/srv/data", Some("build-box"));
        assert_eq!(
            (away.mark, away.heading.as_str(), away.line.as_str()),
            (NoticeMark::Problem, "Can't open folders on build-box", "/srv/data")
        );
        assert_eq!(Notice::folder_elsewhere("/workspaces/p", None).heading, "Can't open folders in a dev container");
    }
}
