//! Preview panes in the window: opening one beside a Claude pane, keeping its model current as the session list
//! changes, titles for its rows, and telling each daemon which sessions to watch for sent files.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use app_core::menus::{all_files_menu, preview_menu};
use app_core::preview::{
    self, FileKind, ImageType, ItemsButton, MAX_UNKNOWN_TEXT, TextDoc, file_name, image_size, image_too_large, is_link,
    is_read, kind_of, newly_sent, row_title,
};
use app_core::preview_reads::{FileKey, POLL, Shown};
use app_core::session_tree::{age, session_title};
use app_core::split_tree::{Axis, NodeId};
use app_core::toasts::Notice;
use app_core::url::{container_path, local_path};
use app_core::workspace::{DropFile, PreviewPlace};
use gpui::{App, AppContext, ClipboardItem, Context, Task, Window};
use preview_doc::highlight::highlight_file;
use preview_doc::markdown::{self, LinkTarget, MAX_MARKDOWN_BYTES};
use preview_doc::pdf_wire::LoadFailure;
use protocol::host::HostId;
use protocol::message::SentFile;

use super::layout::start_rects;
use super::{PreviewSlot, WorkspaceView};
use crate::context_menu::OpenMenu;
use crate::pdf_renderer::{FileStatus, RendererEvent, file_key};
use crate::preview_view::{
    Content, MAX_IMAGES_IN_VIEW, PDF_BROKEN, PDF_ENCRYPTED, PDF_WRONG_BUILD, PdfWant, PreviewEvent, PreviewModel,
    PreviewTab, PreviewView, now_ms, same_content, tab_after_send,
};
use crate::settings_store::SettingsStore;

/// The undo bar's text for the files just closed: `Closed plan.md` or `Closed 3 files`.
fn closed_label(files: &[SentFile]) -> String {
    match files {
        [one] => format!("Closed {}", file_name(&one.path)),
        _ => format!("Closed {} files", files.len()),
    }
}

/// What to send each host's daemon with `WatchSentFiles`: the hosts (among `connected`) whose wanted session list
/// differs from the one `sent` last, with the new list (empty when the host lost its last preview). A `fresh` host
/// (its session list just arrived, so possibly a daemon that still watches old sessions) always gets its list.
pub(super) fn watch_changes(
    want: &BTreeMap<HostId, Vec<String>>,
    sent: &HashMap<HostId, Vec<String>>,
    fresh: &HashSet<HostId>,
    connected: &[HostId],
) -> Vec<(HostId, Vec<String>)> {
    let hosts: BTreeSet<&HostId> = want.keys().chain(sent.keys()).chain(fresh.iter()).collect();
    hosts
        .into_iter()
        .filter(|host| connected.contains(host))
        .filter_map(|host| {
            let wanted = want.get(host).cloned().unwrap_or_default();
            let before = sent.get(host).map_or(&[][..], Vec::as_slice);
            (fresh.contains(host) || wanted != before).then(|| (host.clone(), wanted))
        })
        .collect()
}

/// The model's title and followed session: a holding pane is titled with its file's name and follows nothing; a
/// following pane takes its session's title and id.
fn title_and_session(
    holding: bool,
    held_name: Option<String>,
    session: Option<(&str, &str)>,
) -> (String, Option<String>) {
    if holding {
        return (held_name.unwrap_or_default(), None);
    }
    session.map_or((String::new(), None), |(title, id)| (title.to_string(), Some(id.to_string())))
}

/// Whether two models draw the same thing, so the view need not be given the new one.
fn same_model(a: &PreviewModel, b: &PreviewModel) -> bool {
    (&a.title, a.holding, &a.host, &a.session) == (&b.title, b.holding, &b.host, &b.session)
        && a.active == b.active
        && a.host_card == b.host_card
        && a.can_open == b.can_open
        && same_content(&a.content, &b.content)
        && a.pdf_failed == b.pdf_failed
        && a.pdf_pages.len() == b.pdf_pages.len()
        && a.pdf_pages.iter().all(|(page, x)| b.pdf_pages.get(page).is_some_and(|y| Arc::ptr_eq(x, y)))
        && a.images.len() == b.images.len()
        && a.images.iter().all(|(path, x)| b.images.get(path).is_some_and(|y| same_content(x, y)))
        && a.closed == b.closed
        && (&a.comments, &a.send_block, a.bypass) == (&b.comments, &b.send_block, b.bypass)
        && a.tabs.len() == b.tabs.len()
        && a.tabs.iter().zip(&b.tabs).all(|(x, y)| {
            (&x.id, &x.name, &x.path, &x.caption, x.unseen, x.sent_ms)
                == (&y.id, &y.name, &y.path, &y.caption, y.unseen, y.sent_ms)
        })
}

/// How a file's bytes are parsed on the background executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ParseKind {
    /// A text file of a known kind: parsed and highlighted.
    Text,
    /// A markdown file: parsed into a document (plain text above `MAX_MARKDOWN_BYTES`).
    Markdown,
    /// A file of no known kind: text when it is UTF-8 and small enough.
    Unknown,
}

/// One file version waiting to be parsed.
#[derive(Clone)]
pub(super) struct ParseJob {
    /// What to make of the bytes.
    pub kind: ParseKind,
    /// The file's path (its extension picks the syntax, its folder resolves a markdown document's links).
    pub path: PathBuf,
    /// The file's bytes.
    pub data: Arc<[u8]>,
    /// The modification time the bytes came with, to tell a stale result.
    pub mtime_ms: u64,
}

/// What `decode_now` makes of a file: content at once, a parse for the background executor, or a PDF's bytes for
/// its helper.
enum Decode {
    Ready(Content),
    Parse(ParseJob),
    Pdf { data: Arc<[u8]>, mtime_ms: u64 },
}

/// What the pane shows for `path` given the last reply about it (`None` = no reply yet): everything that needs no
/// parsing at once (an image is only header-checked), text and markdown as a job, a PDF's bytes for its helper.
fn decode_now(path: &Path, shown: Option<&Shown>) -> Decode {
    let kind = kind_of(path);
    if !is_read(kind) {
        return Decode::Ready(if kind == FileKind::Html { Content::Html } else { Content::Unsupported { size: None } });
    }
    let Some(shown) = shown else { return Decode::Ready(Content::Loading) };
    let (data, mtime_ms) = match shown {
        Shown::Missing => return Decode::Ready(Content::Missing),
        Shown::TooLarge { size } => return Decode::Ready(Content::TooLarge(Some(*size))),
        Shown::Failed { reason } => return Decode::Ready(Content::Failed(reason.clone())),
        Shown::Bytes { data, mtime_ms } => (data, *mtime_ms),
    };
    let job = |kind| Decode::Parse(ParseJob { kind, path: path.to_path_buf(), data: data.clone(), mtime_ms });
    match kind {
        FileKind::Image(kind) => {
            let Some((width, height)) = image_size(data, kind) else {
                return Decode::Ready(Content::Failed("not a readable image".into()));
            };
            if image_too_large(data, kind, (width, height)) {
                return Decode::Ready(Content::TooLarge(None));
            }
            let format = match kind {
                ImageType::Png => gpui::ImageFormat::Png,
                ImageType::Jpeg => gpui::ImageFormat::Jpeg,
                ImageType::Gif => gpui::ImageFormat::Gif,
                ImageType::Webp => gpui::ImageFormat::Webp,
                ImageType::Svg => gpui::ImageFormat::Svg,
            };
            Decode::Ready(Content::Image {
                image: Arc::new(gpui::Image::from_bytes(format, data.to_vec())),
                natural: (width as f32, height as f32),
            })
        }
        FileKind::Text => job(ParseKind::Text),
        FileKind::Markdown => job(ParseKind::Markdown),
        FileKind::Unknown => job(ParseKind::Unknown),
        FileKind::Pdf => Decode::Pdf { data: data.clone(), mtime_ms },
        _ => Decode::Ready(Content::Unsupported { size: Some(data.len() as u64) }),
    }
}

/// Parse (and highlight) a job's bytes. Runs on the background executor only: the first highlight loads the syntaxes.
fn run_parse(job: &ParseJob) -> Content {
    let unsupported = Content::Unsupported { size: Some(job.data.len() as u64) };
    let text = |highlight: bool| match TextDoc::parse(&job.data) {
        // The BOM-free text: highlight offsets are byte offsets into what `TextDoc` shows.
        Some(doc) => {
            let highlights = highlight.then(|| highlight_file(&job.path, doc.text())).flatten().map(Arc::new);
            Content::Text { doc: Arc::new(doc), highlights }
        }
        None => unsupported.clone(),
    };
    match job.kind {
        ParseKind::Text => text(true),
        ParseKind::Markdown if job.data.len() > MAX_MARKDOWN_BYTES => text(false),
        ParseKind::Markdown => match std::str::from_utf8(&job.data) {
            Ok(source) => {
                let source = source.strip_prefix('\u{feff}').unwrap_or(source);
                Content::Markdown(Arc::new(markdown::parse(source, job.path.parent().unwrap_or(Path::new("")))))
            }
            Err(_) => unsupported,
        },
        ParseKind::Unknown if job.data.len() <= MAX_UNKNOWN_TEXT => text(true),
        ParseKind::Unknown => unsupported,
    }
}

/// What a file shows before any read has been answered (`Loading`, or the card of a never-read type).
fn ready_content(path: &Path) -> Content {
    match decode_now(path, None) {
        Decode::Ready(content) => content,
        Decode::Parse(_) | Decode::Pdf { .. } => Content::Loading,
    }
}

/// How often the PDF renderer's tick runs (its watchdog and idle end) while a PDF is on screen or a helper lives.
const PDF_TICK: Duration = Duration::from_secs(1);

/// What a PDF version shows given where its helper stands: its pages once loaded, a card when it will not be shown,
/// `None` while it loads (or was never shown).
fn pdf_content(key: u64, status: Option<FileStatus>, sizes: Option<&[(f32, f32)]>) -> Option<Content> {
    match status? {
        FileStatus::Loading => None,
        FileStatus::Ready => Some(Content::Pdf { key, pages: sizes?.into() }),
        FileStatus::Failed(failure) => Some(failure_card(failure)),
        FileStatus::WrongBuild => Some(Content::PdfCard { title: PDF_WRONG_BUILD, detail: None }),
    }
}

/// The card of a PDF that did not open.
fn failure_card(failure: LoadFailure) -> Content {
    match failure {
        LoadFailure::Encrypted => Content::PdfCard { title: PDF_ENCRYPTED, detail: None },
        LoadFailure::Broken(reason) => Content::PdfCard { title: PDF_BROKEN, detail: Some(reason) },
    }
}

/// One wish for a PDF version shown in several panes: every pane's visible pages first (in pane order, each once),
/// then their look-ahead pages, at the widest width asked.
fn merge_wants(wants: &[PdfWant]) -> PdfWant {
    let mut wanted: Vec<usize> = Vec::new();
    let visible_pages = wants.iter().flat_map(|want| &want.wanted[..want.visible.min(want.wanted.len())]);
    for &page in visible_pages {
        if !wanted.contains(&page) {
            wanted.push(page);
        }
    }
    let visible = wanted.len();
    let ahead = wants.iter().flat_map(|want| &want.wanted[want.visible.min(want.wanted.len())..]);
    for &page in ahead {
        if !wanted.contains(&page) {
            wanted.push(page);
        }
    }
    PdfWant { wanted, visible, width_px: wants.iter().map(|want| want.width_px).max().unwrap_or(0) }
}

/// The bitmap to draw for each wanted page: the one at the wanted width (`exact`), else the closest width held
/// (`any`, drawn stretched until the right one arrives), else none.
fn page_bitmaps<T>(
    want: &PdfWant,
    exact: impl Fn(usize, u32) -> Option<T>,
    any: impl Fn(usize, u32) -> Option<T>,
) -> HashMap<usize, T> {
    want.wanted
        .iter()
        .filter_map(|&page| Some((page, exact(page, want.width_px).or_else(|| any(page, want.width_px))?)))
        .collect()
}

/// Whether a reloaded PDF still draws its previous version's pages: while that version's helper lives (`alive`) and
/// not every visible page of the new version has a bitmap yet (no visible pages = not reported yet).
fn keeps_previous(alive: bool, visible: &[usize], arrived: impl Fn(usize) -> bool) -> bool {
    alive && (visible.is_empty() || !visible.iter().all(|&page| arrived(page)))
}

/// The source text of text or markdown content.
fn source_text(content: &Content) -> Option<&str> {
    match content {
        Content::Text { doc, .. } => Some(doc.text()),
        Content::Markdown(doc) => Some(doc.source()),
        _ => None,
    }
}

/// Whether the cached bytes of a file of `kind` are text to copy: text or markdown, or an unknown type that is small
/// enough and valid UTF-8 (a Makefile, a Dockerfile, a `.vue`).
fn bytes_are_source(kind: FileKind, data: &[u8]) -> bool {
    match kind {
        FileKind::Text | FileKind::Markdown => std::str::from_utf8(data).is_ok(),
        FileKind::Unknown => data.len() <= MAX_UNKNOWN_TEXT && std::str::from_utf8(data).is_ok(),
        _ => false,
    }
}

/// Whether a parse made from bytes modified at `mtime_ms` still matches what the cache holds.
fn parse_is_current(shown: Option<&Shown>, mtime_ms: u64) -> bool {
    matches!(shown, Some(Shown::Bytes { mtime_ms: now, .. }) if *now == mtime_ms)
}

/// What to do when a parse of bytes modified at `mtime_ms` ends: whether to show its content, and whether to start
/// the queued job (which `queued_mtime` is the time of). A result for older bytes is still shown while a newer job is
/// queued (the file may change faster than it parses; the queued job then replaces it), but never when the file is
/// gone or nothing newer is coming.
fn after_parse(shown: Option<&Shown>, mtime_ms: u64, queued_mtime: Option<u64>) -> (bool, bool) {
    let has_bytes = matches!(shown, Some(Shown::Bytes { .. }));
    let keep = has_bytes && (parse_is_current(shown, mtime_ms) || queued_mtime.is_some());
    (keep, queued_mtime.is_some_and(|mtime| parse_is_current(shown, mtime)))
}

/// Route a new job for `key`: it starts now (returned) unless a parse is `running`, when it replaces the queued job.
fn route_job(running: bool, queue: &mut HashMap<FileKey, ParseJob>, key: FileKey, job: ParseJob) -> Option<ParseJob> {
    if running {
        queue.insert(key, job);
        None
    } else {
        Some(job)
    }
}

/// Whether the unseen dot and the saved seen list cover tab `id`: not a file opened from a link.
fn tracks_seen(id: &str) -> bool {
    !is_link(id)
}

/// A path component made safe: no separators, and not `.` or `..` (empty becomes `fallback`).
fn safe_part(part: &str, fallback: &str) -> String {
    let part = part.replace(['/', '\\'], "-");
    if part.is_empty() {
        fallback.to_string()
    } else if part == "." || part == ".." {
        "-".to_string()
    } else {
        part
    }
}

/// Where the copy of a remote file for the system viewer goes in the private folder `root` (`preview_dir`): one folder
/// per host and file id, so two files with the same name never overwrite each other, and nothing a host, id or name
/// says can leave that folder.
fn temp_copy_path(root: &Path, host: &str, id: &str, name: &str) -> PathBuf {
    root.join(safe_part(host, "-")).join(safe_part(&id.replace(':', "-"), "-")).join(safe_part(name, "file"))
}

/// Whether the file is known to be gone. A local file of a type the pane never reads (`Unsupported`, `Html`) is never
/// reported `Missing`, so `exists` (a look at the disk, passed in to keep this pure) says it.
fn gone(local: bool, exists: bool, content: &Content) -> bool {
    matches!(content, Content::Missing) || (local && !exists)
}

/// Whether Open in system viewer works for the shown file. A local file opens unless it is gone; a remote one needs
/// its host and is read once for it, which the daemon refuses above its cap (`TooLarge(Some)`); an image over the
/// pixel cap (`TooLarge(None)`) is small enough to send and the viewer is the way to see it.
fn can_open(local: bool, connected: bool, exists: bool, content: &Content) -> bool {
    !gone(local, exists, content) && (local || (connected && !matches!(content, Content::TooLarge(Some(_)))))
}

/// What to do with a path Ctrl/Cmd+clicked in an SSH pane, from its host's `ReadFile` answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteOutcome {
    /// It is a file (sent, or too large to send): open it held.
    Open,
    /// No such file.
    NotFound,
    /// A folder (or another non-file): it cannot be opened from here.
    Folder,
    /// It could not be read for another reason: nothing.
    Nothing,
}

fn remote_outcome(shown: Option<&Shown>) -> RemoteOutcome {
    match shown {
        Some(Shown::Bytes { .. } | Shown::TooLarge { .. }) => RemoteOutcome::Open,
        Some(Shown::Missing) => RemoteOutcome::NotFound,
        Some(Shown::Failed { reason }) if reason == protocol::message::NOT_A_FILE => RemoteOutcome::Folder,
        Some(Shown::Failed { .. }) | None => RemoteOutcome::Nothing,
    }
}

/// Whether a file's decoded content must be made again from the byte cache: nothing decoded and no parse under way,
/// but the cache holds it.
fn needs_refill(decoded: bool, parsing: bool, shown: Option<&Shown>) -> bool {
    !decoded && !parsing && shown.is_some()
}

/// The decoded files to drop: those no preview lists (and no document shows as an `in_view` image), those whose bytes
/// the cache no longer holds, and the images, parsed text, parsed markdown and PDFs (loaded or still loading) that are
/// neither the active file of some preview nor in view in a document (GPUI keeps a full bitmap and an atlas tile for
/// each decoded image, a parse is about three times its file; one is decoded again from the cached bytes when its tab
/// is shown or it scrolls back, which also starts a PDF's load again).
/// An in-view image is never dropped for being inactive: only the view's next report ends that.
fn stale_decoded(
    decoded: &HashMap<FileKey, Content>,
    listed: &HashSet<FileKey>,
    active: &HashSet<FileKey>,
    in_view: &HashSet<FileKey>,
    cached: impl Fn(&FileKey) -> bool,
) -> Vec<FileKey> {
    decoded
        .iter()
        .filter(|(key, content)| {
            let shown = in_view.contains(*key);
            !(listed.contains(*key) || shown)
                || !cached(key)
                || (matches!(
                    content,
                    Content::Image { .. }
                        | Content::Text { .. }
                        | Content::Markdown(_)
                        | Content::Pdf { .. }
                        | Content::Loading
                ) && !active.contains(*key)
                    && !shown)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Whether the result of a parse made for generation `done` is still wanted: `current` is the generation recorded for
/// the file, `None` once the parse was cancelled and a newer number once another one replaced it.
fn parse_is_wanted(current: Option<u64>, done: u64) -> bool {
    current == Some(done)
}

/// Split `pending` images into the ones to release and the ones some view's model still draws (`referenced`), which
/// wait for the next flush.
fn releasable(
    pending: Vec<Arc<gpui::Image>>,
    referenced: &[Arc<gpui::Image>],
) -> (Vec<Arc<gpui::Image>>, Vec<Arc<gpui::Image>>) {
    pending.into_iter().partition(|image| !referenced.iter().any(|used| Arc::ptr_eq(used, image)))
}

/// The images a model draws: the file's own and its document's in-view images.
fn model_images(model: &PreviewModel) -> Vec<Arc<gpui::Image>> {
    let own = match &model.content {
        Content::Image { image, .. } => Some(image.clone()),
        _ => None,
    };
    let doc = model.images.values().filter_map(|content| match content {
        Content::Image { image, .. } => Some(image.clone()),
        _ => None,
    });
    own.into_iter().chain(doc).collect()
}

/// The files to read for a document's in-view image paths: the ones whose type is an image, at most
/// `MAX_IMAGES_IN_VIEW`, on `host`.
fn doc_image_keys(host: &HostId, paths: &[PathBuf]) -> Vec<FileKey> {
    paths
        .iter()
        .filter(|path| matches!(kind_of(path), FileKind::Image(_)))
        .take(MAX_IMAGES_IN_VIEW)
        .map(|path| FileKey { host: host.clone(), path: path.clone() })
        .collect()
}

/// What following a markdown link does.
#[derive(Debug, PartialEq)]
enum LinkAction<'a> {
    /// Open the address in the browser.
    Browser(&'a str),
    /// Show the file as a linked tab.
    Tab(&'a Path),
}

/// What a click on `target` does at the workspace: only a web address goes to the browser and only a file path opens a
/// tab; an anchor is the view's own and anything inert does nothing.
fn link_action(target: &LinkTarget) -> Option<LinkAction<'_>> {
    match target {
        LinkTarget::Web(url) => Some(LinkAction::Browser(url)),
        LinkTarget::File(path) => Some(LinkAction::Tab(path)),
        LinkTarget::Anchor(_) | LinkTarget::Inert(_) => None,
    }
}

/// The images among `contents`, which GPUI holds a decoded bitmap and an atlas tile for until released.
fn images_of(contents: Vec<Content>) -> Vec<Arc<gpui::Image>> {
    contents
        .into_iter()
        .filter_map(|content| match content {
            Content::Image { image, .. } => Some(image),
            _ => None,
        })
        .collect()
}

impl WorkspaceView {
    /// The timer that asks for the shown files again every `POLL`. It only reads state and sends requests.
    pub(super) fn start_preview_timer(window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.update_in(cx, |view, window, cx| view.preview_tick(window, cx)).is_err() {
                    return;
                }
            }
        })
    }

    /// The files to keep read: with the window active, the active file of each preview pane in the visible tab whose
    /// host is connected and whose type is read at all. Nothing else is ever read.
    fn wanted_reads(&self, window: &Window, cx: &App) -> Vec<FileKey> {
        if !window.is_window_active() {
            return Vec::new();
        }
        let Some(tab) = self.workspace.active_tab().filter(|tab| !tab.settings) else { return Vec::new() };
        let sessions = self.sidebar.read(cx).sessions();
        let mut wanted = Vec::new();
        for leaf in tab.root.leaves().into_iter().filter(|leaf| self.previews.contains_key(leaf)) {
            let Some(host) = self.workspace.leaves.get(&leaf).map(|entry| &entry.host) else { continue };
            if self.client(host).is_none() {
                continue;
            }
            let Some(file) = self.workspace.preview_active(leaf, sessions) else { continue };
            if is_read(kind_of(&file.path)) {
                wanted.push(FileKey { host: host.clone(), path: file.path.clone() });
            }
        }
        // The images of the document rows in view are read too (on the pane's host), and nothing else.
        wanted.extend(self.doc_images(cx).into_iter().filter(|key| self.client(&key.host).is_some()));
        wanted
    }

    /// The image files of the markdown documents in the visible tab's previews, in view as last reported: at most
    /// `MAX_IMAGES_IN_VIEW` per pane.
    fn doc_images(&self, cx: &App) -> Vec<FileKey> {
        let Some(tab) = self.workspace.active_tab().filter(|tab| !tab.settings) else { return Vec::new() };
        let mut out = Vec::new();
        for leaf in tab.root.leaves() {
            // Whatever the view reported stays until it reports again (see `keeps_images`).
            out.extend(self.leaf_doc_images(leaf, cx));
        }
        out
    }

    /// The image files in view of one preview leaf's markdown document, as the view last reported: the one source for
    /// "images in view" (what to read, what to keep decoded, what a model carries).
    fn leaf_doc_images(&self, leaf: NodeId, cx: &App) -> Vec<FileKey> {
        let Some(slot) = self.previews.get(&leaf) else { return Vec::new() };
        let Some(host) = self.workspace.leaves.get(&leaf).map(|entry| entry.host.clone()) else { return Vec::new() };
        doc_image_keys(&host, slot.view.read(cx).images_in_view())
    }

    fn send_read(&self, key: &FileKey, request: u64, known: Option<u64>) {
        if let Some(client) = self.client(&key.host) {
            client.read_file(request, &key.path.to_string_lossy(), known);
        }
    }

    /// Ask for the wanted files that are due (the timer).
    fn preview_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_releases(window, cx);
        let wanted = self.wanted_reads(window, cx);
        for (request, key, known) in self.reads.due(&wanted, Instant::now()) {
            self.send_read(&key, request, known);
        }
    }

    /// Ask at once for a shown file the cache does not hold yet (a tab click, a new send, a pane coming into view).
    fn ask_previews(&mut self, window: &Window, cx: &mut Context<Self>) {
        for key in self.wanted_reads(window, cx) {
            if self.reads.shown(&key).is_none()
                && let Some((request, known)) = self.reads.request_now(&key, Instant::now())
            {
                self.send_read(&key, request, known);
            }
        }
    }

    /// What the previews in view need after the session list, the tab or the window changed: their files marked seen,
    /// the ones not cached asked for and their PDFs shown to the renderer.
    pub(super) fn previews_in_view(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.mark_previews_seen(window, cx);
        self.ask_previews(window, cx);
        self.pdf_refresh(cx);
        self.sync_comment_watch(cx);
    }

    /// The task that hands each helper message to the renderer as it arrives (all that are waiting at once), then
    /// shows what changed. Never waits for a timer.
    pub(super) fn start_pdf_events(&self, cx: &mut Context<Self>) -> Task<()> {
        let events = self.pdf.events();
        cx.spawn(async move |this, cx| {
            while let Ok(first) = events.recv().await {
                let mut messages = vec![first];
                while let Ok(more) = events.try_recv() {
                    messages.push(more);
                }
                let applied = this.update(cx, |view, cx| {
                    let now = Instant::now();
                    let mut out = Vec::new();
                    for message in messages {
                        out.extend(view.pdf.handle(message, now));
                    }
                    view.apply_pdf_events(out, cx);
                });
                if applied.is_err() {
                    return;
                }
            }
        })
    }

    /// The PDF versions on screen, with the pages their view wants: the active file of each preview pane in the
    /// visible tab (focused window or not). Each pane's shown version and, while a reload loads, the newer one.
    fn pdfs_on_screen(&self, cx: &App) -> Vec<(u64, PdfWant)> {
        let Some(tab) = self.workspace.active_tab().filter(|tab| !tab.settings) else { return Vec::new() };
        let mut wants: Vec<(u64, Vec<PdfWant>)> = Vec::new();
        for leaf in tab.root.leaves() {
            let Some(slot) = self.previews.get(&leaf) else { continue };
            // A host card covers the pane: nothing to render.
            if self.workspace.leaves.get(&leaf).is_some_and(|entry| self.host_card(&entry.host).is_some()) {
                continue;
            }
            let Some((file, id)) = self.active_file(leaf, cx) else { continue };
            let want = slot.view.read(cx).pdf_want(Some(&id)).cloned().unwrap_or_default();
            let shown = match self.decoded.get(&file) {
                Some(Content::Pdf { key, .. }) => Some(*key),
                _ => None,
            };
            let mut keys: Vec<u64> = shown.into_iter().chain(self.pdf_latest.get(&file).copied()).collect();
            keys.dedup();
            for key in keys {
                match wants.iter_mut().find(|(listed, _)| *listed == key) {
                    Some((_, listed)) => listed.push(want.clone()),
                    None => wants.push((key, vec![want.clone()])),
                }
            }
        }
        wants.into_iter().map(|(key, wants)| (key, merge_wants(&wants))).collect()
    }

    /// Show the renderer every PDF on screen, and stop drawing a previous version once it is no longer needed
    /// (`keeps_previous`); whether any PDF is on screen.
    fn show_pdfs(&mut self, cx: &App) -> bool {
        let now = Instant::now();
        let shown = self.pdfs_on_screen(cx);
        for (key, want) in &shown {
            if let Some(bytes) = self.pdf_bytes.get(key) {
                self.pdf.show(*key, bytes.clone(), want.wanted.clone(), want.visible, want.width_px, now);
            }
        }
        let (pdf, decoded) = (&self.pdf, &self.decoded);
        self.pdf_previous.retain(|file, previous| {
            let Some(Content::Pdf { key, .. }) = decoded.get(file) else { return pdf.status(*previous).is_some() };
            let visible = shown
                .iter()
                .find(|(shown, _)| shown == key)
                .map_or(&[][..], |(_, want)| &want.wanted[..want.visible.min(want.wanted.len())]);
            keeps_previous(pdf.status(*previous).is_some(), visible, |page| pdf.any_image(*key, page, 0).is_some())
        });
        !shown.is_empty()
    }

    /// Forget the PDF versions no preview shows or loads: the newest version of files no preview has active, and the
    /// bytes of versions neither newest nor drawn.
    fn prune_pdfs(&mut self, cx: &App) {
        let active = self.active_keys(cx);
        self.pdf_latest.retain(|file, _| active.contains(file));
        self.pdf_previous.retain(|file, _| active.contains(file));
        let drawn = self.decoded.values().filter_map(|content| match content {
            Content::Pdf { key, .. } => Some(*key),
            _ => None,
        });
        let keep: HashSet<u64> = self.pdf_latest.values().copied().chain(drawn).collect();
        self.pdf_bytes.retain(|key, _| keep.contains(key));
    }

    /// Show the renderer the PDFs on screen and tick it at once (a view reported new pages, a file arrived, the tab
    /// changed), then keep its timer running while needed.
    fn pdf_refresh(&mut self, cx: &mut Context<Self>) {
        self.prune_pdfs(cx);
        if !self.show_pdfs(cx) && !self.pdf.active() {
            return;
        }
        let events = self.pdf.tick(Instant::now());
        self.apply_pdf_events(events, cx);
        self.start_pdf_timer(cx);
    }

    /// Start the renderer's timer unless it runs. It ticks every `PDF_TICK` while a PDF is on screen or a helper lives
    /// (`PdfRenderers::active`), showing every on-screen PDF just before each tick, and stops when neither holds. It
    /// never asks for frames.
    fn start_pdf_timer(&mut self, cx: &mut Context<Self>) {
        if self.pdf_ticking {
            return;
        }
        self.pdf_ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PDF_TICK).await;
                if !this.update(cx, |view, cx| view.pdf_timer_tick(cx)).unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    /// One tick of the renderer's timer; whether the timer goes on.
    fn pdf_timer_tick(&mut self, cx: &mut Context<Self>) -> bool {
        self.prune_pdfs(cx);
        let on_screen = self.show_pdfs(cx);
        let events = self.pdf.tick(Instant::now());
        self.apply_pdf_events(events, cx);
        self.pdf_ticking = on_screen || self.pdf.active();
        self.pdf_ticking
    }

    /// Apply what the renderer reported: a version that opened (or will not) changes the content of the files that
    /// show or load it; a page that arrived or failed is picked up by the models.
    fn apply_pdf_events(&mut self, events: Vec<RendererEvent>, cx: &mut Context<Self>) {
        if events.is_empty() {
            return;
        }
        for event in events {
            let (key, content) = match event {
                RendererEvent::Loaded(key, sizes) => (key, Content::Pdf { key, pages: sizes.into() }),
                RendererEvent::LoadFailed(key, failure) => (key, failure_card(failure)),
                RendererEvent::WrongBuild(key) => (key, Content::PdfCard { title: PDF_WRONG_BUILD, detail: None }),
                RendererEvent::Page(key, page, width_px, image) => {
                    tracing::trace!(key, page, width_px, "a PDF page arrived");
                    self.pdf_drawn.push(image);
                    continue;
                }
                RendererEvent::PageFailed(key, page, width_px) => {
                    tracing::debug!(key, page, width_px, "a PDF page could not be rendered");
                    continue;
                }
            };
            // The files loading this version as their newest, and the ones still drawing it.
            let loading = self.pdf_latest.iter().filter(|(_, latest)| **latest == key).map(|(file, _)| file);
            let drawing = self.decoded.iter().filter_map(|(file, content)| match content {
                Content::Pdf { key: shown, .. } if *shown == key => Some(file),
                _ => None,
            });
            let files: Vec<FileKey> = loading.chain(drawing).cloned().collect();
            for file in files {
                // A new version replacing a shown one: the old pages stay drawn until the new ones arrive.
                if let (Content::Pdf { .. }, Some(Content::Pdf { key: old, .. })) = (&content, self.decoded.get(&file))
                    && *old != key
                {
                    self.pdf_previous.insert(file.clone(), *old);
                }
                self.decoded.insert(file, content.clone());
            }
        }
        self.push_models(cx);
    }

    /// With the window active, each preview in the visible tab has seen its active file.
    fn mark_previews_seen(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !window.is_window_active() {
            return;
        }
        let Some(tab) = self.workspace.active_tab().filter(|tab| !tab.settings) else { return };
        let sessions = self.sidebar.read(cx).sessions();
        let seen: Vec<(String, String)> = tab
            .root
            .leaves()
            .into_iter()
            .filter(|leaf| self.previews.contains_key(leaf))
            .filter_map(|leaf| {
                let (_, session) = self.workspace.preview_session(leaf)?;
                let id = self.workspace.preview_active(leaf, sessions)?.id.clone();
                tracks_seen(&id).then(|| (session.to_string(), id))
            })
            .collect();
        let mut changed = false;
        for (session, id) in seen {
            changed |= self.workspace.mark_seen(&session, &id);
        }
        if changed {
            self.save(cx);
            self.push_preview_models(cx);
        }
    }

    /// A reply to a `ReadFile`: decode what changed once, show it, and finish an Open in system viewer that waited.
    pub(super) fn on_file_contents(
        &mut self,
        host: &HostId,
        request: u64,
        body: protocol::message::FileBody,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.reads.apply(host, request, body);
        let mut old = Vec::new();
        if let Some(key) = &changed {
            old.extend(self.start_decode(key.clone(), cx));
        }
        // A wish whose request is over is answered (or dropped when the file could not be read).
        let waiting: Vec<FileKey> =
            self.open_after_read.keys().filter(|key| !self.reads.in_flight(key)).cloned().collect();
        for key in waiting {
            let Some(id) = self.open_after_read.remove(&key) else { continue };
            if let Some(Shown::Bytes { data, .. }) = self.reads.shown(&key) {
                Self::open_copy(&key, &id, data, cx);
            }
        }
        let checked: Vec<FileKey> =
            self.open_path_after_read.keys().filter(|key| !self.reads.in_flight(key)).cloned().collect();
        for key in checked {
            let Some(leaf) = self.open_path_after_read.remove(&key) else { continue };
            let written = key.path.to_string_lossy().into_owned();
            let notice = match remote_outcome(self.reads.shown(&key)) {
                RemoteOutcome::Open => {
                    self.show_held(leaf, key.host, key.path, window, cx);
                    continue;
                }
                RemoteOutcome::NotFound => Notice::not_found(&written, Some(key.host.name())),
                RemoteOutcome::Folder => Notice::folder_elsewhere(&written, Some(key.host.name())),
                RemoteOutcome::Nothing => continue,
            };
            self.push_notice(leaf, key.host, notice, window, cx);
        }
        if changed.is_some() {
            self.push_preview_models(cx);
            cx.notify();
        }
        // After the views have the new content, so a replaced image is not drawn (and decoded) again.
        old.extend(self.prune_decoded(cx));
        self.pending_release.extend(images_of(old));
        // An in-view image whose bytes are cached but whose decoded entry is gone (an Unchanged reply does not
        // decode) is made again and shown.
        if self.refill_decoded(cx) {
            self.push_preview_models(cx);
        }
        self.flush_releases(window, cx);
    }

    /// Free what GPUI holds for the images that were replaced or dropped: the atlas tile of each (it is keyed by a new
    /// id per version) and its decoded bitmap.
    /// An image some view's model still draws waits for the next flush.
    pub(super) fn flush_releases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let referenced: Vec<Arc<gpui::Image>> =
            self.previews.values().flat_map(|slot| model_images(slot.view.read(cx).model())).collect();
        let (release, keep) = releasable(std::mem::take(&mut self.pending_release), &referenced);
        self.pending_release = keep;
        for image in release {
            if let Some(render) = image.clone().get_render_image(window, cx) {
                cx.drop_image(render, Some(window));
            }
            image.remove_asset(cx);
        }
        // A page bitmap held only here has left the renderer's cache and every model: free its atlas tile.
        let (gone, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.pdf_drawn).into_iter().partition(|image| Arc::strong_count(image) == 1);
        self.pdf_drawn = kept;
        for image in gone {
            cx.drop_image(image, Some(window));
        }
    }

    /// Decode each shown file the cache holds but `decoded` lost (it was unlisted for a while, and the daemon answers
    /// `Unchanged` for it), once: a file whose parse is running is left to it. Whether it started any.
    fn refill_decoded(&mut self, cx: &mut Context<Self>) -> bool {
        let wanted: Vec<FileKey> = self
            .previews
            .keys()
            .filter_map(|leaf| self.active_file(*leaf, cx))
            .map(|(key, _)| key)
            .chain(self.doc_images(cx))
            .filter(|key| is_read(kind_of(&key.path)))
            .filter(|key| {
                needs_refill(self.decoded.contains_key(key), self.parsing.contains_key(key), self.reads.shown(key))
            })
            .collect();
        let any = !wanted.is_empty();
        for key in wanted {
            let old = self.start_decode(key, cx);
            self.pending_release.extend(images_of(old.into_iter().collect()));
        }
        any
    }

    /// The one way into `decoded`: content that needs no parse goes in at once, a text or markdown file is parsed on
    /// the background executor (one parse per file at a time, the newest job waits; only a preview's active file is
    /// parsed, the others are made again from the cached bytes when shown). While it runs the old content stays
    /// shown. Returns the content a direct insert replaced.
    fn start_decode(&mut self, key: FileKey, cx: &mut Context<Self>) -> Option<Content> {
        match decode_now(&key.path, self.reads.shown(&key)) {
            Decode::Ready(content) => {
                self.parse_queued.remove(&key);
                self.decoded.insert(key, content)
            }
            Decode::Pdf { data, mtime_ms } => {
                self.parse_queued.remove(&key);
                let pdf = file_key(&key.host, &key.path, mtime_ms);
                self.pdf_bytes.insert(pdf, data);
                self.pdf_latest.insert(key.clone(), pdf);
                match pdf_content(pdf, self.pdf.status(pdf), self.pdf.sizes(pdf)) {
                    Some(content) => self.decoded.insert(key, content),
                    // A reload: the older version stays shown until this one is ready (`pdfs_on_screen` loads it).
                    None if matches!(self.decoded.get(&key), Some(Content::Pdf { .. })) => None,
                    None => self.decoded.insert(key, Content::Loading),
                }
            }
            Decode::Parse(_) if !self.active_keys(cx).contains(&key) => None,
            Decode::Parse(job) => {
                if let Some(job) = route_job(self.parsing.contains_key(&key), &mut self.parse_queued, key.clone(), job)
                {
                    self.spawn_parse(key, job, cx);
                }
                None
            }
        }
    }

    fn spawn_parse(&mut self, key: FileKey, job: ParseJob, cx: &mut Context<Self>) {
        let mtime_ms = job.mtime_ms;
        let done_key = key.clone();
        self.parse_counter += 1;
        let generation = self.parse_counter;
        self.parse_gen.insert(key.clone(), generation);
        let task = cx.spawn(async move |this, cx| {
            let content = cx.background_executor().spawn(async move { run_parse(&job) }).await;
            this.update(cx, |view, cx| view.parse_done(done_key, generation, mtime_ms, content, cx)).ok();
        });
        self.parsing.insert(key, task);
    }

    /// A parse finished: keep its content when it is still wanted (see `parse_is_wanted`, `after_parse`), then start
    /// the queued job. The task stays in `parsing` until now, so no second parse of the file ran beside it.
    fn parse_done(&mut self, key: FileKey, generation: u64, mtime_ms: u64, content: Content, cx: &mut Context<Self>) {
        self.parsing.remove(&key);
        let wanted = parse_is_wanted(self.parse_gen.get(&key).copied(), generation);
        if wanted {
            self.parse_gen.remove(&key);
        }
        let queued = self.parse_queued.get(&key).map(|job| job.mtime_ms);
        let (keep, run_queued) = after_parse(self.reads.shown(&key), mtime_ms, queued);
        if keep && wanted {
            let old = self.decoded.insert(key.clone(), content);
            self.pending_release.extend(images_of(old.into_iter().collect()));
            self.push_preview_models(cx);
            cx.notify();
        }
        if let Some(job) = self.parse_queued.remove(&key)
            && run_queued
        {
            self.spawn_parse(key, job, cx);
        } else if !wanted {
            // A cancelled parse held back a refill of the file, which may be shown again by now.
            self.push_preview_models(cx);
        }
    }

    /// The file of each preview pane's active tab.
    fn active_keys(&self, cx: &App) -> HashSet<FileKey> {
        self.previews.keys().filter_map(|leaf| self.active_file(*leaf, cx)).map(|(key, _)| key).collect()
    }

    /// Drop the decoded content that is no longer needed (see `stale_decoded`); returns it.
    fn prune_decoded(&mut self, cx: &App) -> Vec<Content> {
        let sessions = self.sidebar.read(cx).sessions();
        let mut listed: HashSet<FileKey> = HashSet::new();
        for leaf in self.previews.keys() {
            let Some(entry) = self.workspace.leaves.get(leaf) else { continue };
            for file in self.workspace.preview_files(*leaf, sessions) {
                listed.insert(FileKey { host: entry.host.clone(), path: file.path.clone() });
            }
        }
        let active = self.active_keys(cx);
        // A parse of a file that is not shown any more (or whose bytes left the cache) is cancelled: its result will
        // be dropped. Its task stays until the work ends, so a new parse of the file waits for it.
        let wanted = |key: &FileKey| active.contains(key) && self.reads.shown(key).is_some();
        self.parse_gen.retain(|key, _| wanted(key));
        self.parse_queued.retain(|key, _| wanted(key));
        let in_view: HashSet<FileKey> = self.doc_images(cx).into_iter().collect();
        let gone = stale_decoded(&self.decoded, &listed, &active, &in_view, |key| self.reads.shown(key).is_some());
        gone.iter().filter_map(|key| self.decoded.remove(key)).collect()
    }

    /// Drop and release the decoded content nothing lists any more.
    pub(super) fn release_unlisted_previews(&mut self, cx: &mut Context<Self>) {
        let old = self.prune_decoded(cx);
        self.pending_release.extend(images_of(old));
    }

    /// Forget a host's reads and the Open in system viewer wishes waiting on them.
    pub(super) fn forget_host_reads(&mut self, host: &HostId) {
        self.reads.forget_host(host);
        self.parse_gen.retain(|key, _| &key.host != host);
        self.parse_queued.retain(|key, _| &key.host != host);
        self.open_after_read.retain(|key, _| &key.host != host);
        self.open_path_after_read.retain(|key, _| &key.host != host);
    }

    /// A path Ctrl/Cmd+clicked in pane `leaf`, as written there. On an SSH host it is asked about first and a file
    /// opens held. Here (a dev container's path mapped through its session's folder): a file the preview shows opens
    /// held, any other file in the system's app, a folder in the file manager unless it is a container's. A notice
    /// says what opened outside Gantry, what does not exist and which folder cannot be opened.
    pub(super) fn open_path(&mut self, leaf: NodeId, written: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.workspace.leaves.get(&leaf) else { return };
        let host = entry.host.clone();
        if !host.is_local() {
            let key = FileKey { host, path: PathBuf::from(written) };
            if let Some((request, known)) = self.reads.request_now(&key, Instant::now()) {
                self.send_read(&key, request, known);
            }
            self.open_path_after_read.insert(key, leaf);
            return;
        }
        let container = entry.launch.container.is_some();
        let path = if container {
            let sessions = self.sidebar.read(cx).sessions();
            let info = entry.session.as_deref().and_then(|id| sessions.get(&host, id));
            info.and_then(|info| container_path(written, &info.container.as_ref()?.path, &info.cwd))
        } else {
            local_path(written, std::env::home_dir().as_deref())
        };
        let Some(path) = path else { return };
        let notice = if path.is_dir() {
            if container {
                Notice::folder_elsewhere(written, None)
            } else {
                cx.open_with_system(&path);
                Notice::opened_folder(&path)
            }
        } else if path.is_file() {
            if !matches!(kind_of(&path), FileKind::NotPreviewed | FileKind::Html) {
                self.show_held(leaf, host, path, window, cx);
                return;
            }
            cx.open_with_system(&path);
            Notice::opened_file(&path)
        } else if !path.exists() {
            Notice::not_found(written, None)
        } else {
            return;
        };
        self.push_notice(leaf, host, notice, window, cx);
    }

    /// Show `path` on `host` in a holding pane beside pane `leaf` (`Workspace::open_held`).
    fn show_held(&mut self, leaf: NodeId, host: HostId, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let id = format!("path:{}", path.display());
        let file = SentFile { id, path, sent_ms: now_ms(), caption: None, backlog: false };
        let file = DropFile { host, session: None, file };
        let Some(shown) = self.workspace.open_held(&file, leaf, self.sidebar.read(cx).sessions()) else { return };
        if !self.previews.contains_key(&shown) {
            self.add_preview(shown, window, cx);
        }
        self.update_previews(cx);
        self.previews_in_view(window, cx);
        self.focus_current(window, cx);
        self.save(cx);
        cx.notify();
    }

    /// Write a remote file's bytes to a temporary copy and open that in the system viewer.
    fn open_copy(key: &FileKey, id: &str, data: &[u8], cx: &mut Context<Self>) {
        let Some(root) = crate::preview_dir::root(&daemon::paths::current_profile()) else {
            tracing::warn!("no private folder for the preview copy");
            return;
        };
        let path = temp_copy_path(&root, key.host.name(), id, &file_name(&key.path));
        match crate::preview_dir::write_private(&root, &path, data) {
            Ok(()) => cx.open_with_system(&path),
            Err(err) => tracing::warn!("writing the preview copy failed: {err}"),
        }
    }

    /// The file preview `leaf` shows, as its key and sent-file id.
    pub(super) fn active_file(&self, leaf: NodeId, cx: &App) -> Option<(FileKey, String)> {
        let host = self.workspace.leaves.get(&leaf)?.host.clone();
        let file = self.workspace.preview_active(leaf, self.sidebar.read(cx).sessions())?;
        Some((FileKey { host, path: file.path.clone() }, file.id.clone()))
    }

    /// Open preview `leaf`'s active file in the system viewer: a local file directly, a remote one as a copy.
    fn open_in_system_viewer(&mut self, leaf: NodeId, cx: &mut Context<Self>) {
        let Some((key, id)) = self.active_file(leaf, cx) else { return };
        if key.host.is_local() {
            cx.open_with_system(&key.path);
            return;
        }
        // A type the pane never reads has no live copy: every open asks again (an unchanged file is one tiny reply).
        if is_read(kind_of(&key.path))
            && let Some(Shown::Bytes { data, .. }) = self.reads.shown(&key)
        {
            Self::open_copy(&key, &id, data, cx);
            return;
        }
        if let Some((request, known)) = self.reads.request_now(&key, Instant::now()) {
            self.send_read(&key, request, known);
        }
        self.open_after_read.insert(key, id);
    }

    /// Show file `id` in preview `leaf`.
    pub(super) fn activate_file(&mut self, leaf: NodeId, id: &str, window: &Window, cx: &mut Context<Self>) {
        self.workspace.set_preview_active(leaf, id);
        self.save(cx);
        self.mark_previews_seen(window, cx);
        self.push_preview_models(cx);
        self.ask_previews(window, cx);
        cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
    }

    /// Hide file `id` from preview `leaf`'s list.
    pub(super) fn remove_file(&mut self, leaf: NodeId, id: &str, window: &Window, cx: &mut Context<Self>) {
        let closed = self.workspace.remove_sent(leaf, id, self.sidebar.read(cx).sessions());
        self.offer_undo(leaf, closed, cx);
        self.save(cx);
        self.previews_in_view(window, cx);
        self.push_preview_models(cx);
        cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
    }

    /// Bring the closed file `id` of preview `leaf` back and show it.
    pub(super) fn reopen_file(&mut self, leaf: NodeId, id: &str, window: &Window, cx: &mut Context<Self>) {
        let sessions = self.sidebar.read(cx).sessions();
        let files: Vec<SentFile> =
            self.workspace.closed_files(leaf, sessions).into_iter().filter(|f| f.id == id).cloned().collect();
        if !self.workspace.reopen_sent(leaf, &files, sessions) {
            return;
        }
        self.save(cx);
        self.mark_previews_seen(window, cx);
        self.previews_in_view(window, cx);
        self.push_preview_models(cx);
        self.ask_previews(window, cx);
        cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
    }

    /// Keep what a close hid and show the pane's Undo bar for it; nothing hidden means no bar.
    fn offer_undo(&mut self, leaf: NodeId, closed: Vec<SentFile>, cx: &mut Context<Self>) {
        if closed.is_empty() {
            return;
        }
        let Some((_, session)) = self.workspace.preview_session(leaf) else { return };
        let label = closed_label(&closed);
        self.preview_undo.insert(leaf, (session.to_string(), closed));
        if let Some(slot) = self.previews.get(&leaf) {
            slot.view.update(cx, |view, cx| view.show_undo(label, cx));
        }
    }

    /// Bring back the files the last close of preview `leaf` hid.
    fn undo_close(&mut self, leaf: NodeId, window: &Window, cx: &mut Context<Self>) {
        let Some((session, files)) = self.preview_undo.remove(&leaf) else { return };
        if !self.workspace.reopen_sent_in(leaf, &session, &files, self.sidebar.read(cx).sessions()) {
            return;
        }
        self.save(cx);
        self.mark_previews_seen(window, cx);
        self.previews_in_view(window, cx);
        self.push_preview_models(cx);
        self.ask_previews(window, cx);
        cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
    }

    /// Hide every file of preview `leaf`'s session.
    pub(super) fn clear_files(&mut self, leaf: NodeId, window: &Window, cx: &mut Context<Self>) {
        let closed = self.workspace.clear_sent(leaf, self.sidebar.read(cx).sessions());
        self.offer_undo(leaf, closed, cx);
        self.save(cx);
        self.previews_in_view(window, cx);
        self.push_preview_models(cx);
        cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
    }

    /// The text of file `id` of preview `leaf` when it is text or markdown: from its decoded content, or, for a file
    /// that is not the active one and so not decoded, from the cached bytes.
    pub(super) fn source_of(&self, leaf: NodeId, id: &str, cx: &App) -> Option<String> {
        let host = self.workspace.leaves.get(&leaf)?.host.clone();
        let file =
            self.workspace.preview_files(leaf, self.sidebar.read(cx).sessions()).into_iter().find(|f| f.id == id)?;
        let key = FileKey { host, path: file.path.clone() };
        if let Some(text) = self.decoded.get(&key).and_then(source_text) {
            return Some(text.to_string());
        }
        match (kind_of(&key.path), self.reads.shown(&key)?) {
            (kind, Shown::Bytes { data, .. }) if bytes_are_source(kind, data) => {
                let text = std::str::from_utf8(data).ok()?;
                Some(text.strip_prefix('\u{feff}').unwrap_or(text).to_string())
            }
            _ => None,
        }
    }

    /// Whether file `id` of preview `leaf` has text to copy, without building it (see `source_of`).
    fn has_source(&self, leaf: NodeId, id: &str, cx: &App) -> bool {
        let Some(host) = self.workspace.leaves.get(&leaf).map(|entry| entry.host.clone()) else { return false };
        let Some(file) =
            self.workspace.preview_files(leaf, self.sidebar.read(cx).sessions()).into_iter().find(|f| f.id == id)
        else {
            return false;
        };
        let key = FileKey { host, path: file.path.clone() };
        if self.decoded.get(&key).and_then(source_text).is_some() {
            return true;
        }
        match (kind_of(&key.path), self.reads.shown(&key)) {
            (kind, Some(Shown::Bytes { data, .. })) => bytes_are_source(kind, data),
            _ => false,
        }
    }

    /// Put the text of file `id` on the clipboard.
    pub(super) fn copy_file_contents(&mut self, leaf: NodeId, id: &str, cx: &mut Context<Self>) {
        if let Some(text) = self.source_of(leaf, id, cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Show a pane menu made of `items` at `position`.
    fn open_preview_menu(
        &mut self,
        items: Vec<app_core::menus::MenuItem>,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.pane_menu = Some(OpenMenu::new(items, position, focus));
        cx.notify();
    }

    /// Create the view of preview leaf `leaf`.
    pub(super) fn add_preview(&mut self, leaf: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| PreviewView::new(leaf, cx));
        let subscription = cx.subscribe_in(&view, window, move |this, _, event: &PreviewEvent, window, cx| {
            this.on_preview_event(leaf, event, window, cx)
        });
        self.previews.insert(leaf, PreviewSlot { view, _subscription: subscription });
    }

    /// The Claude leaf that `leaf`'s Items button acts on and the button's state: none for a shell, a holding preview,
    /// or a Claude leaf that cannot get a preview while none is open (`app_core::preview::items_button`).
    pub(super) fn items_state(&self, leaf: NodeId, cx: &App) -> Option<(NodeId, ItemsButton)> {
        let claude = self.workspace.preview_claude(leaf)?;
        let found = self.workspace.leaves.get(&claude)?;
        let counts = found
            .session
            .as_deref()
            .and_then(|id| self.sidebar.read(cx).sessions().get(&found.host, id))
            .map(|session| {
                preview::file_counts(
                    &session.sent_files,
                    self.workspace.sent_removed.get(&session.id),
                    self.workspace.sent_seen.get(&session.id),
                )
            })
            .unwrap_or_default();
        let badge = cx.global::<SettingsStore>().settings().alerts.file_sent.badge;
        let button = preview::items_button(
            self.workspace.can_open_preview(claude),
            self.workspace.preview_of(claude).is_some(),
            counts,
            badge,
        )?;
        Some((claude, button))
    }

    /// Close the preview that follows Claude pane `claude` (no dialog: a preview runs nothing) and focus the Claude
    /// pane, or open it when none is open.
    pub(super) fn toggle_preview_for(&mut self, claude: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        match self.workspace.preview_of(claude) {
            Some(preview) => {
                self.close_leaf(preview, window, cx);
                self.focus_leaf(claude, window, cx);
            }
            None => self.open_preview_for(claude, window, cx),
        }
    }

    /// Open (or focus) the preview pane that follows Claude pane `claude`. Does nothing unless `claude` is a Claude
    /// leaf of a tab (`Workspace::open_preview` is the one rule).
    pub(super) fn open_preview_for(&mut self, claude: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.drawn_rects();
        let Some(place) = self.workspace.open_preview(claude) else { return };
        match place {
            PreviewPlace::Existing(_) => {}
            PreviewPlace::Split { leaf, beside } => {
                // Only a tab that was on screen slides the new pane in.
                if from.iter().any(|(drawn, _)| *drawn == beside) {
                    self.start_pane_anim(
                        start_rects(&from, beside, leaf, Axis::Horizontal),
                        Some((leaf, Axis::Horizontal)),
                        window,
                        cx,
                    );
                }
                self.add_preview(leaf, window, cx);
            }
            PreviewPlace::NewTab(leaf) => self.add_preview(leaf, window, cx),
        }
        self.update_previews(cx);
        self.focus_current(window, cx);
        self.save(cx);
    }

    /// Open (or focus) the preview that follows Claude pane `claude` and show file `id` in it.
    pub(super) fn preview_file_for(&mut self, claude: NodeId, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_preview_for(claude, window, cx);
        if let Some(preview) = self.workspace.preview_of(claude) {
            self.activate_file(preview, id, window, cx);
        }
    }

    /// A preview pane's row title (and the title bar's): `Preview · <file>`, else a terminal's title.
    pub(super) fn leaf_title(&self, leaf: NodeId, cx: &App) -> String {
        let Some(entry) = self.workspace.leaves.get(&leaf) else { return String::new() };
        if entry.preview.is_some() {
            let sessions = self.sidebar.read(cx).sessions();
            return row_title(self.workspace.preview_active(leaf, sessions));
        }
        entry.name.clone().unwrap_or_else(|| {
            self.slots.get(&leaf).map_or_else(|| entry.launch.label(), |slot| slot.view.read(cx).title())
        })
    }

    /// The model of preview pane `leaf` from the session list, the layout and its host's state.
    pub(super) fn preview_model(&self, leaf: NodeId, cx: &App) -> PreviewModel {
        let sessions = self.sidebar.read(cx).sessions();
        let info = self.workspace.preview_session(leaf).and_then(|(host, id)| sessions.get(host, id));
        let seen_in = info.map(|info| info.id.as_str());
        let holding = self.workspace.is_holding(leaf);
        // A holding pane holds one file: no tab row.
        let listed = if holding { Vec::new() } else { self.workspace.preview_files(leaf, sessions) };
        let tabs: Vec<PreviewTab> = listed
            .into_iter()
            .map(|file| PreviewTab {
                id: file.id.clone(),
                name: file_name(&file.path),
                path: file.path.clone(),
                caption: file.caption.clone(),
                unseen: tracks_seen(&file.id)
                    && !seen_in.is_some_and(|session| self.workspace.is_seen(session, &file.id)),
                sent_ms: file.sent_ms,
            })
            .collect();
        let closed = if holding {
            Vec::new()
        } else {
            self.workspace
                .closed_files(leaf, sessions)
                .into_iter()
                .map(|file| (file.id.clone(), file_name(&file.path), file.sent_ms))
                .collect()
        };
        let active = self.workspace.preview_active(leaf, sessions).map(|file| file.id.clone());
        let host = self.workspace.leaves.get(&leaf).map(|entry| entry.host.clone());
        let file = self.workspace.preview_active(leaf, sessions);
        let content = match (&host, file) {
            (Some(host), Some(file)) => {
                let key = FileKey { host: host.clone(), path: file.path.clone() };
                match self.decoded.get(&key) {
                    Some(content) => content.clone(),
                    // Never-read types (HTML, and the types the pane does not preview) have no decoded entry: their
                    // card comes from the type alone.
                    None => ready_content(&file.path),
                }
            }
            _ => Content::NoFiles,
        };
        let images = match (&host, &content) {
            (Some(_), Content::Markdown(_)) => self
                .leaf_doc_images(leaf, cx)
                .into_iter()
                .filter_map(|key| Some((key.path.clone(), self.decoded.get(&key)?.clone())))
                .collect(),
            _ => HashMap::new(),
        };
        let previous = match (&host, file) {
            (Some(host), Some(file)) => {
                self.pdf_previous.get(&FileKey { host: host.clone(), path: file.path.clone() }).copied()
            }
            _ => None,
        };
        let (pdf_pages, pdf_failed) = match (&content, self.previews.get(&leaf).map(|slot| slot.view.read(cx))) {
            (Content::Pdf { key, .. }, Some(view)) => match view.pdf_want(active.as_deref()) {
                Some(want) => (
                    page_bitmaps(
                        want,
                        |page, width| self.pdf.page_image(*key, page, width),
                        // Then the previous version's page, while a reload's own pages render.
                        |page, width| {
                            self.pdf
                                .any_image(*key, page, width)
                                .or_else(|| previous.and_then(|previous| self.pdf.any_image(previous, page, width)))
                        },
                    ),
                    want.wanted
                        .iter()
                        .copied()
                        .filter(|&page| self.pdf.page_failed(*key, page, want.width_px))
                        .collect(),
                ),
                None => Default::default(),
            },
            _ => Default::default(),
        };
        let can_open = match (&host, file) {
            (Some(host), Some(file)) => {
                // Only a local file of a never-read type needs a look at the disk; the others know from their read.
                let exists = !host.is_local()
                    || !matches!(content, Content::Unsupported { .. } | Content::Html)
                    || file.path.exists();
                can_open(host.is_local(), self.client(host).is_some(), exists, &content)
            }
            _ => false,
        };
        let (title, session) = title_and_session(
            holding,
            file.map(|file| file_name(&file.path)),
            info.map(|info| (session_title(info), info.id.as_str())),
        );
        PreviewModel {
            title,
            holding,
            host: host.clone(),
            session,
            tabs,
            closed,
            active,
            content,
            images,
            host_card: self.workspace.leaves.get(&leaf).and_then(|entry| self.host_card(&entry.host)),
            can_open,
            pdf_pages,
            pdf_failed,
            comments: self.file_comments(leaf, cx).cloned(),
            send_block: self.comment_send_target(leaf, cx).err(),
            bypass: self.comment_bypass(leaf, cx),
        }
    }

    /// The project directory a preview's sidebar entry sits in: the shown session's, else the pane's.
    pub(super) fn preview_cwd(&self, leaf: NodeId, cx: &App) -> PathBuf {
        let sessions = self.sidebar.read(cx).sessions();
        self.workspace
            .preview_session(leaf)
            .and_then(|(host, session)| sessions.get(host, session))
            .map(|info| info.cwd.clone())
            .or_else(|| self.workspace.leaves.get(&leaf).map(|entry| entry.launch.cwd.clone()))
            .unwrap_or_default()
    }

    /// The session list or a host's state changed: jump each preview to a file sent since it last looked, push the
    /// models that changed, refresh the sidebar entries whose row changed and tell the daemons what to watch.
    pub(super) fn update_previews(&mut self, cx: &mut Context<Self>) {
        let leaves: Vec<NodeId> = self.previews.keys().copied().collect();
        let mut saved = false;
        for leaf in &leaves {
            let listed: Option<Vec<SentFile>> = self
                .workspace
                .preview_session(*leaf)
                .and_then(|(host, id)| self.sidebar.read(cx).sessions().get(host, id))
                .map(|info| info.sent_files.clone());
            if let Some(files) = listed {
                if let Some(newest) = newly_sent(self.preview_known.get(leaf), &files)
                    && let Some(sent) = files.iter().find(|file| file.id == newest)
                {
                    // Never move away from a half-written comment: its tab stays, the new one stays unseen.
                    let card = self.previews.get(leaf).and_then(|slot| {
                        slot.view.read(cx).card_file().map(|(id, path)| (id.to_string(), path.to_path_buf()))
                    });
                    let card = card.as_ref().map(|(id, path)| (id.as_str(), path.as_path()));
                    let id = tab_after_send(card, (&sent.id, &sent.path));
                    saved |= self.workspace.set_preview_active(*leaf, id);
                }
                self.preview_known.insert(*leaf, files.iter().map(|file| file.id.clone()).collect::<HashSet<_>>());
            }
        }
        let rows_changed = self.push_preview_models(cx);
        self.release_unlisted_previews(cx);
        self.sync_watch(cx);
        if saved {
            self.save(cx); // also refreshes the sidebar entries
        } else if rows_changed {
            self.sync_panes(cx);
        }
    }

    /// Give each preview view its model when something it draws changed, then show the renderer the PDFs on screen;
    /// whether a sidebar entry's row changed.
    fn push_preview_models(&mut self, cx: &mut Context<Self>) -> bool {
        let rows_changed = self.push_models(cx);
        self.pdf_refresh(cx);
        self.sync_comment_watch(cx);
        rows_changed
    }

    /// Give each preview view its model when something it draws changed; whether a sidebar entry's row changed.
    fn push_models(&mut self, cx: &mut Context<Self>) -> bool {
        self.refill_decoded(cx);
        let leaves: Vec<NodeId> = self.previews.keys().copied().collect();
        let mut rows_changed = false;
        for leaf in &leaves {
            let model = self.preview_model(*leaf, cx);
            if let Some(slot) = self.previews.get(leaf)
                && !same_model(slot.view.read(cx).model(), &model)
            {
                slot.view.update(cx, |view, cx| view.set_model(model, cx));
            }
            let row = (self.leaf_title(*leaf, cx), self.preview_cwd(*leaf, cx));
            rows_changed |= self.preview_rows.insert(*leaf, row.clone()) != Some(row);
        }
        // After the views have their models, so a replaced or switched-away image is no longer drawn.
        self.release_unlisted_previews(cx);
        self.sync_file_chips(cx);
        rows_changed
    }

    /// Give the sidebar what its file chips count: every session with sent files, and the badge setting.
    pub(super) fn sync_file_chips(&mut self, cx: &mut Context<Self>) {
        let badge = cx.global::<SettingsStore>().settings().alerts.file_sent.badge;
        let counts: HashMap<(HostId, String), preview::FileCounts> = self
            .sidebar
            .read(cx)
            .sessions()
            .all()
            .filter(|session| !session.sent_files.is_empty())
            .map(|session| {
                let counts = preview::file_counts(
                    &session.sent_files,
                    self.workspace.sent_removed.get(&session.id),
                    self.workspace.sent_seen.get(&session.id),
                );
                ((session.host.clone(), session.id.clone()), counts)
            })
            .collect();
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_file_counts(counts, badge, cx));
    }

    /// Send each connected host the sessions its preview panes follow, and the markdown files on screen whose comments
    /// it watches, when those lists changed.
    pub(super) fn sync_watch(&mut self, cx: &mut Context<Self>) {
        let connected: Vec<HostId> =
            self.hosts.iter().filter(|(_, conn)| conn.connected).map(|(host, _)| host.clone()).collect();
        let changes =
            watch_changes(&self.workspace.watched_sessions(), &self.watch_sent, &self.watch_fresh, &connected);
        for (host, sessions) in changes {
            self.watch_fresh.remove(&host);
            if let Some(client) = self.client(&host) {
                client.watch_sent_files(&sessions);
            }
            if sessions.is_empty() {
                self.watch_sent.remove(&host);
            } else {
                self.watch_sent.insert(host, sessions);
            }
        }
        self.sync_comment_watch(cx);
    }

    /// Follow a click on a link of preview `leaf`'s markdown document: a web address opens in the browser and a file
    /// path as a linked tab (read at once); anything else is the view's own or does nothing.
    fn follow_link(&mut self, leaf: NodeId, target: &LinkTarget, window: &mut Window, cx: &mut Context<Self>) {
        match link_action(target) {
            Some(LinkAction::Browser(url)) => cx.open_url(url),
            Some(LinkAction::Tab(path)) => {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                if self.workspace.open_link(leaf, path, now_ms, self.sidebar.read(cx).sessions()).is_some() {
                    self.save(cx);
                    self.push_preview_models(cx);
                    self.previews_in_view(window, cx);
                    cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
                }
            }
            None => {}
        }
    }

    /// Something happened in preview pane `leaf`.
    fn on_preview_event(&mut self, leaf: NodeId, event: &PreviewEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            PreviewEvent::Focused => self.focus_leaf(leaf, window, cx),
            PreviewEvent::Close => self.close_leaf(leaf, window, cx),
            PreviewEvent::HostAction => {
                if let Some(host) = self.workspace.leaves.get(&leaf).map(|entry| entry.host.clone()) {
                    self.run_host_action(&host, window, cx);
                }
            }
            PreviewEvent::Activate(id) => self.activate_file(leaf, id, window, cx),
            PreviewEvent::Remove(id) => self.remove_file(leaf, id, window, cx),
            PreviewEvent::Menu { position, file } => {
                let active = self.active_file(leaf, cx).map(|(_, id)| id);
                let target = file.clone().or(active);
                let copy = target.filter(|id| self.has_source(leaf, id, cx));
                let path = file.as_ref().and_then(|id| {
                    let model = self.previews.get(&leaf)?.view.read(cx).model();
                    model.tabs.iter().find(|tab| &tab.id == id).map(|tab| tab.path.clone())
                });
                let host =
                    self.workspace.leaves.get(&leaf).map(|entry| entry.host.clone()).unwrap_or_else(HostId::local);
                let clicked = file.as_deref().zip(path.as_deref());
                self.open_preview_menu(
                    preview_menu(leaf, clicked, &host, copy.as_deref(), self.workspace.is_holding(leaf)),
                    *position,
                    window,
                    cx,
                );
            }
            PreviewEvent::AllFiles { position } => {
                let Some(slot) = self.previews.get(&leaf) else { return };
                let (now, model) = (now_ms(), slot.view.read(cx).model());
                let listed = |id: &String, name: &String, sent_ms: u64| (id.clone(), name.clone(), age(now, sent_ms));
                let mut open: Vec<_> = model.tabs.iter().map(|tab| (&tab.id, &tab.name, tab.sent_ms)).collect();
                open.sort_by_key(|(_, _, sent_ms)| std::cmp::Reverse(*sent_ms));
                let open: Vec<_> = open.into_iter().map(|(id, name, sent_ms)| listed(id, name, sent_ms)).collect();
                let closed: Vec<_> =
                    model.closed.iter().map(|(id, name, sent_ms)| listed(id, name, *sent_ms)).collect();
                self.open_preview_menu(all_files_menu(leaf, &open, &closed), *position, window, cx);
            }
            PreviewEvent::Undo => self.undo_close(leaf, window, cx),
            PreviewEvent::Reopen(id) => self.reopen_file(leaf, id, window, cx),
            PreviewEvent::OpenExternal => self.open_in_system_viewer(leaf, cx),
            PreviewEvent::Link(target) => self.follow_link(leaf, target, window, cx),
            PreviewEvent::ImagesInView => {
                self.ask_previews(window, cx);
                self.push_preview_models(cx);
                cx.defer_in(window, |this, window, cx| this.flush_releases(window, cx));
            }
            // The cached pages at the new place go into the model, then the renderer hears the new wish at once.
            PreviewEvent::PdfInView => {
                self.push_preview_models(cx);
            }
            PreviewEvent::AddComment { anchor, text, send } => {
                self.add_comment(leaf, anchor.clone(), text.clone(), *send, window, cx)
            }
            PreviewEvent::EditComment { id, text } => self.edit_comment(leaf, id, text, cx),
            PreviewEvent::DeleteComment(id) => self.delete_comment(leaf, id, cx),
            PreviewEvent::ReopenComment(id) => self.reopen_comment(leaf, id, cx),
            PreviewEvent::DeleteAllComments => self.confirm_delete_all(leaf, window, cx),
            PreviewEvent::SendComments => self.send_comments(leaf, window, cx),
            PreviewEvent::CopyComments => self.copy_comments(leaf, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_text_counts_as_source() {
        assert!(bytes_are_source(FileKind::Unknown, b"all:\n"));
        assert!(!bytes_are_source(FileKind::Unknown, &[0xff, 0xfe]));
        assert!(!bytes_are_source(FileKind::Unknown, &vec![b'a'; MAX_UNKNOWN_TEXT + 1]));
        assert!(!bytes_are_source(FileKind::Image(ImageType::Png), b"\x89PNG"));
        assert!(bytes_are_source(FileKind::Markdown, b"# a"));
    }

    fn host(name: &str) -> HostId {
        HostId::named(name)
    }

    fn file(path: &str) -> SentFile {
        SentFile { id: path.into(), path: PathBuf::from(path), sent_ms: 0, caption: None, backlog: false }
    }

    #[test]
    fn a_clicked_remote_path_follows_its_hosts_answer() {
        let bytes = Shown::Bytes { data: Arc::from(&b"x"[..]), mtime_ms: 1 };
        assert_eq!(remote_outcome(Some(&bytes)), RemoteOutcome::Open);
        assert_eq!(remote_outcome(Some(&Shown::TooLarge { size: 1 << 30 })), RemoteOutcome::Open);
        assert_eq!(remote_outcome(Some(&Shown::Missing)), RemoteOutcome::NotFound);
        let folder = Shown::Failed { reason: protocol::message::NOT_A_FILE.into() };
        assert_eq!(remote_outcome(Some(&folder)), RemoteOutcome::Folder);
        let denied = Shown::Failed { reason: "permission denied".into() };
        assert_eq!(remote_outcome(Some(&denied)), RemoteOutcome::Nothing);
        assert_eq!(remote_outcome(None), RemoteOutcome::Nothing);
    }

    #[test]
    fn closed_label_names_one_file_and_counts_several() {
        assert_eq!(closed_label(&[file("/a/plan.md")]), "Closed plan.md");
        assert_eq!(closed_label(&[file("/a/x.md"), file("/a/y.md"), file("/a/z.md")]), "Closed 3 files");
    }

    fn want(entries: &[(&str, &[&str])]) -> BTreeMap<HostId, Vec<String>> {
        entries.iter().map(|(h, s)| (host(h), s.iter().map(|s| s.to_string()).collect())).collect()
    }

    fn sent(entries: &[(&str, &[&str])]) -> HashMap<HostId, Vec<String>> {
        want(entries).into_iter().collect()
    }

    #[test]
    fn watch_is_sent_only_on_change_and_to_connected_hosts() {
        let connected = [HostId::local(), host("box")];
        let none = HashSet::new();
        // Unchanged: nothing.
        let same = want(&[("box", &["a", "b"])]);
        assert!(watch_changes(&same, &sent(&[("box", &["a", "b"])]), &none, &connected).is_empty());
        // Nothing wanted, nothing sent: nothing.
        assert!(watch_changes(&BTreeMap::new(), &HashMap::new(), &none, &connected).is_empty());
        // A new session list is sent.
        assert_eq!(
            watch_changes(&same, &sent(&[("box", &["a"])]), &none, &connected),
            vec![(host("box"), vec!["a".to_string(), "b".to_string()])]
        );
        // A host that lost its last preview is told to watch nothing.
        assert_eq!(
            watch_changes(&BTreeMap::new(), &sent(&[("box", &["a"])]), &none, &connected),
            vec![(host("box"), vec![])]
        );
        // A host that is not connected is skipped, in both directions.
        let away = want(&[("away", &["x"])]);
        assert!(watch_changes(&away, &HashMap::new(), &none, &connected).is_empty());
        assert!(watch_changes(&BTreeMap::new(), &sent(&[("away", &["x"])]), &none, &connected).is_empty());
    }

    #[test]
    fn a_fresh_host_gets_its_list_once_even_when_empty_or_unchanged() {
        let connected = [host("box")];
        let fresh: HashSet<HostId> = [host("box")].into();
        assert_eq!(watch_changes(&BTreeMap::new(), &HashMap::new(), &fresh, &connected), vec![(host("box"), vec![])]);
        let same = want(&[("box", &["a"])]);
        assert_eq!(
            watch_changes(&same, &sent(&[("box", &["a"])]), &fresh, &connected),
            vec![(host("box"), vec!["a".to_string()])]
        );
        // Not connected yet: it waits.
        assert!(watch_changes(&BTreeMap::new(), &HashMap::new(), &fresh, &[]).is_empty());
    }

    fn model() -> PreviewModel {
        PreviewModel {
            title: String::new(),
            holding: false,
            host: None,
            session: None,
            closed: Vec::new(),
            tabs: vec![PreviewTab {
                id: "a".into(),
                name: "a.md".into(),
                path: "/r/a.md".into(),
                caption: None,
                unseen: true,
                sent_ms: 1,
            }],
            active: Some("a".into()),
            content: Content::Loading,
            images: HashMap::new(),
            host_card: None,
            can_open: false,
            pdf_pages: HashMap::new(),
            pdf_failed: HashSet::new(),
            comments: None,
            send_block: None,
            bypass: false,
        }
    }

    #[test]
    fn two_panes_on_one_pdf_merge_their_wants() {
        let top = PdfWant { wanted: vec![0, 1, 2, 3, 4], visible: 2, width_px: 800 };
        let further = PdfWant { wanted: vec![7, 8, 9, 10, 6], visible: 2, width_px: 1200 };
        let overlapping = PdfWant { wanted: vec![1, 2, 3], visible: 2, width_px: 600 };
        let merged = merge_wants(&[top.clone(), further, overlapping]);
        // Every pane's visible pages first, each once, then the look-ahead; the widest width.
        assert_eq!(merged.wanted, [0, 1, 7, 8, 2, 3, 4, 9, 10, 6]);
        assert_eq!(merged.visible, 5);
        assert_eq!(merged.width_px, 1200);
        assert_eq!(merge_wants(std::slice::from_ref(&top)), top, "one pane is its own wish");
        assert_eq!(merge_wants(&[]), PdfWant::default());
    }

    #[test]
    fn stale_bitmap_used_until_new_width_arrives() {
        // The renderer holds page 0 at 800 px and 1600 px, page 1 only at 800 px, page 2 not at all.
        let held = [(0, 800), (0, 1600), (1, 800)];
        let exact = |page: usize, width: u32| held.contains(&(page, width)).then_some((page, width));
        let any = |page: usize, _: u32| held.iter().copied().find(|(p, _)| *p == page);
        let want = PdfWant { wanted: vec![0, 1, 2], visible: 2, width_px: 1600 };
        let picked = page_bitmaps(&want, exact, any);
        assert_eq!(picked.get(&0), Some(&(0, 1600)), "the exact width first");
        assert_eq!(picked.get(&1), Some(&(1, 800)), "else the old width, drawn stretched");
        assert_eq!(picked.get(&2), None, "else nothing: a blank page");
        assert_eq!(picked.len(), 2);
    }

    #[test]
    fn previous_version_stays_until_the_visible_pages_arrive() {
        let arrived = |page: usize| page < 2;
        assert!(keeps_previous(true, &[1, 2], arrived), "page 2 has not arrived");
        assert!(!keeps_previous(true, &[0, 1], arrived), "every visible page arrived");
        assert!(keeps_previous(true, &[], arrived), "nothing reported yet");
        assert!(!keeps_previous(false, &[1, 2], arrived), "the old helper ended");
    }

    #[test]
    fn pdf_states_pick_their_card() {
        let sizes = [(612.0, 792.0)];
        assert!(pdf_content(1, None, None).is_none());
        assert!(pdf_content(1, Some(FileStatus::Loading), None).is_none());
        assert!(matches!(
            pdf_content(1, Some(FileStatus::Ready), Some(&sizes)),
            Some(Content::Pdf { key: 1, pages }) if pages.len() == 1
        ));
        let card = |status| match pdf_content(1, Some(status), None) {
            Some(Content::PdfCard { title, detail }) => (title, detail),
            _ => panic!("not a card"),
        };
        assert_eq!(card(FileStatus::Failed(LoadFailure::Encrypted)), ("This PDF is password-protected", None));
        assert_eq!(
            card(FileStatus::Failed(LoadFailure::Broken("bad xref".into()))),
            ("This PDF couldn't be opened", Some("bad xref".to_string()))
        );
        assert_eq!(card(FileStatus::WrongBuild), ("Restart Gantry to view PDFs", None));
        // A PDF never has text to copy.
        assert!(!bytes_are_source(FileKind::Pdf, b"%PDF-1.7"));
        assert!(source_text(&Content::Pdf { key: 1, pages: sizes.into() }).is_none());
    }

    #[test]
    fn pdf_pages_count_in_same_model() {
        let image = Arc::new(gpui::RenderImage::new(Vec::new()));
        let mut a = model();
        let mut b = model();
        assert!(same_model(&a, &b));
        a.pdf_pages.insert(0, image.clone());
        assert!(!same_model(&a, &b));
        b.pdf_pages.insert(0, image.clone());
        assert!(same_model(&a, &b));
        b.pdf_pages.insert(0, Arc::new(gpui::RenderImage::new(Vec::new())));
        assert!(!same_model(&a, &b), "another bitmap of the page draws again");
        b.pdf_pages.insert(0, image);
        b.pdf_failed.insert(3);
        assert!(!same_model(&a, &b));
    }

    #[test]
    fn holding_models_are_named_by_their_file_and_follow_nothing() {
        assert_eq!(title_and_session(true, Some("plan.md".into()), Some(("api", "s1"))), ("plan.md".into(), None));
        assert_eq!(title_and_session(true, None, None), (String::new(), None));
        assert_eq!(title_and_session(false, Some("x".into()), Some(("api", "s1"))), ("api".into(), Some("s1".into())));
        assert_eq!(title_and_session(false, None, None), (String::new(), None));
    }

    #[test]
    fn models_differ_by_mode() {
        let mut changed = model();
        changed.holding = true;
        assert!(!same_model(&model(), &changed));
        let mut changed = model();
        changed.session = Some("s".into());
        assert!(!same_model(&model(), &changed));
        let mut changed = model();
        changed.host = Some(host("box"));
        assert!(!same_model(&model(), &changed));
    }

    #[test]
    fn a_model_is_pushed_only_when_something_it_draws_changed() {
        assert!(same_model(&model(), &model()));
        let mut changed = model();
        changed.tabs[0].unseen = false;
        assert!(!same_model(&model(), &changed));
        let mut changed = model();
        changed.title = "x".into();
        assert!(!same_model(&model(), &changed));
        let mut changed = model();
        changed.content = Content::NoFiles;
        assert!(!same_model(&model(), &changed));
        let mut changed = model();
        changed.tabs.clear();
        assert!(!same_model(&model(), &changed));
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        out.extend(width.to_be_bytes());
        out.extend(height.to_be_bytes());
        out.extend([8, 6, 0, 0, 0]);
        out
    }

    fn bytes(data: Vec<u8>) -> Shown {
        Shown::Bytes { data: data.into(), mtime_ms: 1 }
    }

    /// What `decode_now` answers at once; a deferred parse panics.
    fn ready(path: &str, shown: Option<&Shown>) -> Content {
        match decode_now(Path::new(path), shown) {
            Decode::Ready(content) => content,
            Decode::Parse(_) | Decode::Pdf { .. } => panic!("{path} was deferred"),
        }
    }

    /// The content of a file after its parse ran (what the background executor makes).
    fn parsed(path: &str, shown: &Shown) -> Content {
        match decode_now(Path::new(path), Some(shown)) {
            Decode::Ready(content) => content,
            Decode::Parse(job) => run_parse(&job),
            Decode::Pdf { .. } => panic!("{path} is a PDF"),
        }
    }

    fn job_kind(path: &str, shown: &Shown) -> Option<ParseKind> {
        match decode_now(Path::new(path), Some(shown)) {
            Decode::Parse(job) => Some(job.kind),
            Decode::Ready(_) | Decode::Pdf { .. } => None,
        }
    }

    #[test]
    fn decode_now_defers_text_and_markdown() {
        assert_eq!(job_kind("/a.md", &bytes(b"# hi".to_vec())), Some(ParseKind::Markdown));
        assert_eq!(job_kind("/a.rs", &bytes(b"fn x(){}".to_vec())), Some(ParseKind::Text));
        assert_eq!(job_kind("/a.xyz", &bytes(b"x".to_vec())), Some(ParseKind::Unknown));
        assert!(matches!(ready("/a.png", Some(&bytes(png(1, 1)))), Content::Image { natural: (1., 1.), .. }));
        assert!(matches!(ready("/a.md", None), Content::Loading));
        assert!(matches!(ready("/report.pdf", None), Content::Loading));
        assert!(matches!(ready("/data.csv", None), Content::Unsupported { size: None }));
        assert!(matches!(
            decode_now(Path::new("/report.pdf"), Some(&bytes(b"%PDF-1.7".to_vec()))),
            Decode::Pdf { mtime_ms: 1, .. }
        ));
        assert!(matches!(ready("/page.html", None), Content::Html));
        assert!(matches!(ready("/a.md", Some(&Shown::Missing)), Content::Missing));
        assert!(matches!(ready("/a.md", Some(&Shown::TooLarge { size: 9 })), Content::TooLarge(Some(9))));
        assert!(matches!(
            ready("/a.md", Some(&Shown::Failed { reason: "x".into() })),
            Content::Failed(reason) if reason == "x"
        ));
        assert!(matches!(ready("/a.png", Some(&bytes(png(20000, 20000)))), Content::TooLarge(None)));
        assert!(matches!(ready("/a.png", Some(&bytes(b"junk".to_vec()))), Content::Failed(_)));
    }

    #[test]
    fn run_parse_maps_every_kind() {
        assert!(matches!(parsed("/a.md", &bytes(b"# hi".to_vec())), Content::Markdown(_)));
        assert!(matches!(parsed("/a.rs", &bytes(b"fn x(){}".to_vec())), Content::Text { highlights: Some(_), .. }));
        assert!(matches!(parsed("/a.txt", &bytes(b"x".to_vec())), Content::Text { highlights: None, .. }));
        assert!(matches!(parsed("/a.md", &bytes(vec![0xff, 0xfe])), Content::Unsupported { size: Some(2) }));
        let big = bytes(vec![b'a'; 2 * 1024 * 1024]);
        assert!(matches!(parsed("/x.xyz", &big), Content::Unsupported { size: Some(_) }));
        assert!(matches!(parsed("/x.xyz", &bytes(b"ok".to_vec())), Content::Text { .. }));
    }

    #[test]
    fn a_bom_does_not_shift_the_highlight_offsets() {
        let mut data = vec![0xef, 0xbb, 0xbf];
        data.extend(b"fn x(){}");
        let Content::Text { doc, highlights: Some(highlights) } = parsed("/a.rs", &bytes(data)) else {
            panic!("highlighted text expected");
        };
        assert!(!doc.text().starts_with('\u{feff}'));
        assert!(highlights.line(0).iter().all(|span| span.range.end <= doc.line_len(0)));
    }

    #[test]
    fn markdown_over_the_cap_shows_as_plain_text() {
        let big = bytes(vec![b'a'; MAX_MARKDOWN_BYTES + 1]);
        assert!(matches!(parsed("/a.md", &big), Content::Text { highlights: None, .. }));
    }

    #[test]
    fn same_content_compares_markdown_by_pointer() {
        let a = parsed("/a.md", &bytes(b"# hi".to_vec()));
        let b = parsed("/a.md", &bytes(b"# hi".to_vec()));
        assert!(!same_content(&a, &b));
        assert!(same_content(&a, &a.clone()));
        let text = parsed("/a.txt", &bytes(b"# hi".to_vec()));
        assert!(!same_content(&a, &text));
        assert!(!same_content(&text, &a));
        let rust = parsed("/a.rs", &bytes(b"fn x(){}".to_vec()));
        let again = parsed("/a.rs", &bytes(b"fn x(){}".to_vec()));
        assert!(same_content(&rust, &rust.clone()));
        assert!(!same_content(&rust, &again));
    }

    #[test]
    fn source_text_covers_text_and_markdown() {
        let md = parsed("/a.md", &bytes(b"# hi".to_vec()));
        assert_eq!(source_text(&md), Some("# hi"));
        assert_eq!(source_text(&parsed("/a.txt", &bytes(b"x".to_vec()))), Some("x"));
        assert_eq!(source_text(&image()), None);
        assert_eq!(source_text(&Content::Loading), None);
    }

    #[test]
    fn a_parse_result_is_kept_only_for_the_bytes_it_was_made_from() {
        let shown = Shown::Bytes { data: b"x".to_vec().into(), mtime_ms: 5 };
        assert!(parse_is_current(Some(&shown), 5));
        assert!(!parse_is_current(Some(&shown), 4));
        assert!(!parse_is_current(Some(&Shown::Missing), 5));
        assert!(!parse_is_current(None, 5));
    }

    #[test]
    fn a_never_read_file_without_a_decoded_entry_shows_its_card() {
        assert!(matches!(ready_content(Path::new("/page.html")), Content::Html));
        let pdf = ready_content(Path::new("/data.csv"));
        assert!(matches!(pdf, Content::Unsupported { size: None }));
        assert!(matches!(ready_content(Path::new("/a.md")), Content::Loading));
        // A deleted local file of that type cannot open (the existence check applies to these cards).
        assert!(!can_open(true, false, false, &pdf));
        assert!(can_open(true, false, true, &pdf));
    }

    fn job(mtime_ms: u64) -> ParseJob {
        ParseJob { kind: ParseKind::Text, path: "/a.rs".into(), data: Arc::from(&b"x"[..]), mtime_ms }
    }

    #[test]
    fn a_change_during_a_parse_queues_one_job_and_the_stale_result_is_kept_until_it_lands() {
        let mut queue = HashMap::new();
        let k = key("/a.rs");
        let at = |m| Shown::Bytes { data: b"x".to_vec().into(), mtime_ms: m };
        // First job runs at once; two changes while it runs leave only the newest queued.
        assert!(route_job(false, &mut queue, k.clone(), job(1)).is_some());
        assert!(route_job(true, &mut queue, k.clone(), job(2)).is_none());
        assert!(route_job(true, &mut queue, k.clone(), job(3)).is_none());
        let queued = queue.get(&k).map(|job| job.mtime_ms);
        assert_eq!(queued, Some(3));
        // The first result is stale but nothing newer is shown yet: kept, and the queued job starts.
        assert_eq!(after_parse(Some(&at(3)), 1, queued), (true, true));
        // The queued job's own result is current; nothing is queued after it.
        assert_eq!(after_parse(Some(&at(3)), 3, None), (true, false));
        // A stale result with nothing queued, or for a file that is gone, is dropped.
        assert_eq!(after_parse(Some(&at(3)), 1, None), (false, false));
        assert_eq!(after_parse(Some(&Shown::Missing), 1, Some(3)), (false, false));
    }

    #[test]
    fn highlighted_and_plain_text_are_different_content() {
        let Content::Text { doc, highlights: Some(highlights) } = parsed("/a.rs", &bytes(b"fn x(){}".to_vec())) else {
            panic!("highlighted text expected");
        };
        let with = Content::Text { doc: doc.clone(), highlights: Some(highlights) };
        let without = Content::Text { doc, highlights: None };
        assert!(!same_content(&with, &without));
        assert!(!same_content(&without, &with));
    }

    #[test]
    fn linked_tabs_never_count_as_unseen() {
        assert!(tracks_seen("toolu_1:0"));
        assert!(!tracks_seen("link:/a/b.md"));
    }

    #[test]
    fn a_file_being_parsed_is_not_decoded_again() {
        let held = bytes(b"x".to_vec());
        assert!(!needs_refill(false, true, Some(&held)));
        assert!(needs_refill(false, false, Some(&held)));
    }

    #[test]
    fn temp_copy_path_is_per_host_and_file() {
        assert_eq!(
            temp_copy_path(Path::new("/tmp"), "box", "toolu_1:0", "after.png"),
            PathBuf::from("/tmp/box/toolu_1-0/after.png")
        );
    }

    #[test]
    fn temp_copy_path_cannot_leave_its_folder() {
        let root = Path::new("/tmp");
        assert_eq!(temp_copy_path(root, "..", "a/b:0", ".."), PathBuf::from("/tmp/-/a-b-0/-"));
        assert_eq!(temp_copy_path(root, "x\\y", "i", ""), PathBuf::from("/tmp/x-y/i/file"));
    }

    #[test]
    fn open_in_system_viewer_is_blocked_only_where_it_cannot_work() {
        let text = Content::NoFiles;
        assert!(can_open(true, false, true, &text));
        assert!(!can_open(true, false, true, &Content::Missing));
        assert!(can_open(true, false, true, &Content::TooLarge(Some(9))));
        assert!(!can_open(false, false, true, &text));
        assert!(can_open(false, true, true, &text));
        assert!(!can_open(false, true, true, &Content::TooLarge(Some(9))));
        assert!(can_open(false, true, true, &Content::TooLarge(None)));
        assert!(!can_open(false, true, true, &Content::Missing));
    }

    #[test]
    fn a_deleted_local_file_of_a_never_read_type_cannot_open() {
        let pdf = Content::Unsupported { size: None };
        assert!(can_open(true, false, true, &pdf));
        assert!(!can_open(true, false, false, &pdf));
        assert!(!can_open(true, false, false, &Content::Html));
        // A remote file's existence is not looked up on this disk.
        assert!(can_open(false, true, false, &pdf));
    }

    fn key(path: &str) -> FileKey {
        FileKey { host: HostId::local(), path: PathBuf::from(path) }
    }

    fn image() -> Content {
        ready("/a.png", Some(&bytes(png(1, 1))))
    }

    #[test]
    fn only_the_active_file_keeps_its_decoded_image() {
        let decoded: HashMap<FileKey, Content> = [
            (key("/shown.png"), image()),
            (key("/other.png"), image()),
            (key("/other.md"), Content::NoFiles),
            (key("/unlisted.png"), image()),
            (key("/evicted.png"), image()),
        ]
        .into();
        let listed: HashSet<FileKey> =
            ["/shown.png", "/other.png", "/other.md", "/evicted.png"].into_iter().map(key).collect();
        let active: HashSet<FileKey> = [key("/shown.png"), key("/evicted.png")].into();
        let in_view = HashSet::new();
        let mut gone = stale_decoded(&decoded, &listed, &active, &in_view, |key| key != &self::key("/evicted.png"));
        gone.sort_by(|a, b| a.path.cmp(&b.path));
        // The inactive image, the unlisted one and the one whose bytes left the cache; the text stays.
        assert_eq!(gone, [key("/evicted.png"), key("/other.png"), key("/unlisted.png")]);
    }

    #[test]
    fn a_cached_file_is_decoded_again_instead_of_loading() {
        let held = bytes(b"x".to_vec());
        assert!(needs_refill(false, false, Some(&held)));
        assert!(!needs_refill(true, false, Some(&held)));
        assert!(!needs_refill(false, false, None));
    }

    #[test]
    fn a_reloaded_file_is_a_different_content() {
        let a = parsed("/a.md", &bytes(b"one".to_vec()));
        let b = parsed("/a.md", &bytes(b"two".to_vec()));
        assert!(same_content(&a, &a.clone()));
        assert!(!same_content(&a, &b));
        assert!(same_content(&Content::TooLarge(Some(1)), &Content::TooLarge(Some(1))));
        assert!(!same_content(&Content::TooLarge(Some(1)), &Content::TooLarge(Some(2))));
        assert!(!same_content(&Content::Failed("a".into()), &Content::Failed("b".into())));
        let mut changed = model();
        changed.content = a.clone();
        let mut other = model();
        other.content = b;
        assert!(!same_model(&changed, &other));
        other.content = a;
        assert!(same_model(&changed, &other));
    }

    #[test]
    fn in_view_images_are_kept_and_others_released() {
        let decoded: HashMap<FileKey, Content> = [
            (key("/doc.md"), Content::NoFiles),
            (key("/in.png"), image()),
            (key("/out.png"), image()),
            (key("/in-missing.png"), Content::Missing),
            (key("/gone.png"), image()),
        ]
        .into();
        let listed: HashSet<FileKey> = [key("/doc.md")].into();
        let active: HashSet<FileKey> = [key("/doc.md")].into();
        let in_view: HashSet<FileKey> = [key("/in.png"), key("/in-missing.png"), key("/gone.png")].into();
        let mut gone = stale_decoded(&decoded, &listed, &active, &in_view, |key| key != &self::key("/gone.png"));
        gone.sort_by(|a, b| a.path.cmp(&b.path));
        // Listed by no tab, yet kept while in view; the one out of view and the one whose bytes left the cache go.
        assert_eq!(gone, [key("/gone.png"), key("/out.png")]);
    }

    #[test]
    fn parsed_text_of_an_inactive_file_is_dropped_and_refilled_on_activation() {
        let decoded: HashMap<FileKey, Content> = [
            (key("/active.md"), parsed("/active.md", &bytes(b"# a".to_vec()))),
            (key("/other.md"), parsed("/other.md", &bytes(b"# b".to_vec()))),
            (key("/other.txt"), parsed("/other.txt", &bytes(b"b".to_vec()))),
            (key("/missing"), Content::Missing),
        ]
        .into();
        let listed: HashSet<FileKey> =
            ["/active.md", "/other.md", "/other.txt", "/missing"].into_iter().map(key).collect();
        let active: HashSet<FileKey> = [key("/active.md")].into();
        let mut gone = stale_decoded(&decoded, &listed, &active, &HashSet::new(), |_| true);
        gone.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(gone, [key("/other.md"), key("/other.txt")]);
        // Activated later: nothing is decoded, the bytes are cached, so it is made again.
        assert!(needs_refill(false, false, Some(&bytes(b"# b".to_vec()))));
    }

    #[test]
    fn an_inactive_pdf_is_dropped_loaded_or_still_loading() {
        let decoded: HashMap<FileKey, Content> = [
            (key("/shown.pdf"), Content::Pdf { key: 1, pages: [(612.0, 792.0)].into() }),
            (key("/loading.pdf"), Content::Loading),
            (key("/open.pdf"), Content::Pdf { key: 2, pages: [(612.0, 792.0)].into() }),
        ]
        .into();
        let listed: HashSet<FileKey> = ["/shown.pdf", "/loading.pdf", "/open.pdf"].into_iter().map(key).collect();
        let active: HashSet<FileKey> = [key("/open.pdf")].into();
        let mut gone = stale_decoded(&decoded, &listed, &active, &HashSet::new(), |_| true);
        gone.sort_by(|a, b| a.path.cmp(&b.path));
        // Shown again later, each is decoded again from the cached bytes, so a load left behind never sticks.
        assert_eq!(gone, [key("/loading.pdf"), key("/shown.pdf")]);
    }

    #[test]
    fn an_in_view_image_with_cached_bytes_is_refilled_never_pruned() {
        let held = bytes(png(1, 1));
        // Pruned from `decoded` (say after the view briefly reported nothing) while its bytes stay cached: the next
        // pass must decode it again.
        assert!(needs_refill(false, false, Some(&held)));
        // While the view reports it, no prune takes it, cached or not listed.
        let decoded: HashMap<FileKey, Content> = [(key("/in.png"), image())].into();
        let in_view: HashSet<FileKey> = [key("/in.png")].into();
        assert!(stale_decoded(&decoded, &HashSet::new(), &HashSet::new(), &in_view, |_| true).is_empty());
        // The view keeps its list across a transient Loading, and drops it for content that has no images.
        assert!(crate::preview_view::keeps_images(&Content::Loading));
        assert!(crate::preview_view::keeps_images(&parsed("/a.md", &bytes(b"# a".to_vec()))));
        assert!(!crate::preview_view::keeps_images(&Content::Missing));
        assert!(!crate::preview_view::keeps_images(&parsed("/a.txt", &bytes(b"a".to_vec()))));
    }

    #[test]
    fn an_image_a_model_still_draws_is_not_released() {
        let (a, b, c) = (image(), image(), image());
        let (Content::Image { image: a, .. }, Content::Image { image: b, .. }, Content::Image { image: c, .. }) =
            (a, b, c)
        else {
            panic!("images")
        };
        let referenced = [b.clone()];
        let (release, keep) = releasable(vec![a.clone(), b.clone(), c.clone()], &referenced);
        assert_eq!(release.len(), 2);
        assert!(release.iter().any(|i| Arc::ptr_eq(i, &a)) && release.iter().any(|i| Arc::ptr_eq(i, &c)));
        assert_eq!(keep.len(), 1);
        assert!(Arc::ptr_eq(&keep[0], &b));
    }

    #[test]
    fn a_cancelled_parse_is_not_kept_and_a_new_job_waits_for_it() {
        // The running parse has generation 3. A prune forgets the generation; its result must be dropped.
        assert!(parse_is_wanted(Some(3), 3));
        assert!(!parse_is_wanted(None, 3));
        // A newer parse of the same file replaced it.
        assert!(!parse_is_wanted(Some(4), 3));
        // A job for a key whose parse still runs (cancelled or not) is queued, never started beside it.
        let mut queue = HashMap::new();
        let job = ParseJob { kind: ParseKind::Markdown, path: "/a.md".into(), data: Vec::new().into(), mtime_ms: 1 };
        assert!(route_job(true, &mut queue, key("/a.md"), job).is_none());
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn only_image_paths_are_wanted() {
        let paths: Vec<PathBuf> = ["/a.png", "/notes.txt", "/b.svg", "/c.md"].iter().map(PathBuf::from).collect();
        assert_eq!(doc_image_keys(&HostId::local(), &paths), [key("/a.png"), key("/b.svg")]);
        let many: Vec<PathBuf> = (0..20).map(|n| PathBuf::from(format!("/{n}.png"))).collect();
        assert_eq!(doc_image_keys(&HostId::local(), &many).len(), crate::preview_view::MAX_IMAGES_IN_VIEW);
    }

    #[test]
    fn models_differ_when_an_image_arrives() {
        let mut changed = model();
        changed.images.insert(PathBuf::from("/a.png"), image());
        assert!(!same_model(&model(), &changed));
        let mut other = model();
        other.images.insert(PathBuf::from("/a.png"), image());
        // A different decode of the same file is a different image.
        assert!(!same_model(&changed, &other));
        other.images = changed.images.clone();
        assert!(same_model(&changed, &other));
        other.images.insert(PathBuf::from("/b.png"), Content::Missing);
        assert!(!same_model(&changed, &other));
    }

    #[test]
    fn only_a_web_link_opens_the_browser_and_only_a_file_link_a_tab() {
        use preview_doc::markdown::LinkTarget;
        let web = LinkTarget::Web("https://example.com".into());
        let file = LinkTarget::File(PathBuf::from("/r/x.md"));
        assert_eq!(link_action(&web), Some(LinkAction::Browser("https://example.com")));
        assert_eq!(link_action(&file), Some(LinkAction::Tab(Path::new("/r/x.md"))));
        assert_eq!(link_action(&LinkTarget::Anchor("a".into())), None);
        assert_eq!(link_action(&LinkTarget::Inert("javascript:x".into())), None);
    }
}
