//! The preview pane's view: a header, a row of file tabs and the active file's body (text lines, an image or a card
//! saying why there is nothing to draw). It draws a `PreviewModel` and reports what the user did as `PreviewEvent`s;
//! `workspace_view` owns the model and acts on the events.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use app_core::comment_anchor::{self, Found, anchor_for};
use app_core::comments::{FileComments, ListRow, PASSAGE_CHANGED, Placed, SendBlock, bar_label, list_rows, place};
use app_core::host_state::HostCard;
use app_core::pdf_view::{self, AHEAD, Anchor, Direction, PAGE_GAP, PdfLayout, Slot, zoom_step};
use app_core::preview::{FileKind, TEXT_SIZE_DEFAULT, TabFit, TextDoc, file_name, fit_tabs, kind_of, text_size_step};
use app_core::preview_zoom::{STEP, WHEEL_STEP_PX, Zoom, wheel_factor};
use app_core::session_tree::age;
use app_core::shortcuts::{self, Platform};
use app_core::split_tree::NodeId;
use app_core::workspace::DropFile;
use gpui::{
    App, Bounds, Context, EventEmitter, FocusHandle, Focusable, FontWeight, IntoElement, KeyDownEvent, Keystroke,
    ListAlignment, ListHorizontalSizingBehavior, ListOffset, ListState, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, PinchEvent, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollHandle,
    ScrollWheelEvent, SharedString, Task, UniformListScrollHandle, Window, canvas, div, img, list, point, prelude::*,
    px, rgb, rgba, svg, uniform_list,
};
use preview_doc::markdown::{DocImage, ImageSrc, LinkTarget, MdDoc, RowKind};
use preview_doc::words::{logical_words, visual_words};
use protocol::host::HostId;
use protocol::message::SentFile;

use crate::assets::{CLOSE_ICON, DIRECTION_ICON, EYE_ICON, FILE_ICON, LIST_ICON, OPEN_EXTERNAL_ICON};
use crate::comment_card::{
    self, CardKey, CardLook, CommentCard, KeyRoute, ThreadLook, amber, card_buttons, route_key, state_pill,
};
use crate::field;
use crate::git_diff_view::size_text;
use crate::git_scrollbar::{self, Bar, Bars, Extent};
use crate::hover_card::{self, HoverCard};
use crate::pane_drag::{DraggedFile, DraggedPane};
use crate::preview_markdown::{
    self, Gesture, Interact, PassageProbe, RowState, Unit, code_line, display_spans, doc_rtl, drag_selection, pad,
};
use crate::settings_store::SettingsStore;
use crate::terminal_view::{host_card_element, installed_families, installed_family, pane_font};
use crate::theme::{RADIUS, RADIUS_SMALL, Theme, UI_FONT, theme};

gpui::actions!(preview, [AddComment]);

/// The binding of a preview-only shortcut (`addComment`), live only while a preview pane is focused.
pub(crate) fn preview_binding(id: &str, key: &str) -> Option<gpui::KeyBinding> {
    (id == "addComment").then(|| gpui::KeyBinding::new(key, AddComment, Some("Preview")))
}

/// The width of a file tab, in UI px.
pub(crate) const TAB_WIDTH: f32 = 160.0;
/// The width of the `All files` button, in UI px.
pub(crate) const ALL_FILES_WIDTH: f32 = 120.0;

/// The most images of a markdown document read and decoded at once (those of the rows being drawn).
pub(crate) const MAX_IMAGES_IN_VIEW: usize = 12;

/// One file tab.
pub(crate) struct PreviewTab {
    /// The file's id (the key the pane's state uses).
    pub id: String,
    /// The label.
    pub name: String,
    /// The full path, shown in the hover card.
    pub path: PathBuf,
    /// What the session said about the file, shown in the hover card.
    pub caption: Option<String>,
    /// A new file the user has not looked at yet.
    pub unseen: bool,
    /// When Claude sent it, ms since the Unix epoch.
    pub sent_ms: u64,
}

/// The header's label and tag: a holding pane shows the file's name and `Holds this file`, a following one
/// `Preview · <session title>` (`Preview` while the title is empty) and `Follows session`.
pub(crate) fn header_text(holding: bool, title: &str) -> (String, &'static str) {
    match (holding, title.is_empty()) {
        (true, _) => (title.to_string(), "Holds this file"),
        (false, true) => ("Preview".to_string(), "Follows session"),
        (false, false) => (format!("Preview · {title}"), "Follows session"),
    }
}

/// What the body shows for the active file.
#[derive(Clone)]
pub(crate) enum Content {
    /// The session has sent no files.
    NoFiles,
    /// The file is being read.
    Loading,
    /// A text file, with its syntax colors when it has a known syntax and is small enough.
    Text {
        /// The parsed text.
        doc: Arc<TextDoc>,
        /// The colored spans of each line.
        highlights: Option<Arc<preview_doc::highlight::Highlights>>,
    },
    /// A markdown document.
    Markdown(Arc<preview_doc::markdown::MdDoc>),
    /// A decoded image with its natural size in pixels.
    Image {
        /// The image.
        image: Arc<gpui::Image>,
        /// Width and height in pixels.
        natural: (f32, f32),
    },
    /// The file is gone.
    Missing,
    /// Over the read cap (the size when known; `None` = over the pixel cap of an image).
    TooLarge(Option<u64>),
    /// A type the pane does not preview, with its size when known.
    Unsupported {
        /// Size in bytes.
        size: Option<u64>,
    },
    /// An HTML file, which opens in the browser.
    Html,
    /// The read failed, with the reason.
    Failed(String),
    /// A PDF the helper opened.
    Pdf {
        /// The file version's key (`pdf_renderer::file_key`).
        key: u64,
        /// Width and height of each page, in points.
        pages: Arc<[(f32, f32)]>,
    },
    /// A PDF that cannot be shown: the card's title ([`PDF_ENCRYPTED`], [`PDF_BROKEN`], [`PDF_WRONG_BUILD`]) and, for
    /// a broken file, the reason.
    PdfCard {
        /// The card's title.
        title: &'static str,
        /// The reason, shown under the title.
        detail: Option<String>,
    },
}

/// The card of a password-protected PDF.
pub(crate) const PDF_ENCRYPTED: &str = "This PDF is password-protected";
/// The card of a PDF the helper could not open.
pub(crate) const PDF_BROKEN: &str = "This PDF couldn't be opened";
/// The card shown when the PDF helper is another build than the running Gantry.
pub(crate) const PDF_WRONG_BUILD: &str = "Restart Gantry to view PDFs";
/// The text of a page slot whose render failed.
const PDF_PAGE_FAILED: &str = "This page couldn't be rendered";
/// The color of a PDF page: the paper, not a theme color, so pages stay white in a dark theme too.
const PAGE_WHITE: u32 = 0xffffff;

/// Whether the images a pane reported in view stay reported while it shows `content`: a document, and the moment it
/// is loading again, keep them (the workspace keeps those images decoded until the view reports again); anything else
/// has no images.
pub(crate) fn keeps_images(content: &Content) -> bool {
    matches!(content, Content::Markdown(_) | Content::Loading)
}

/// Whether two contents draw the same thing: the same parsed text or decoded image (a reload makes a new one), or
/// equal payloads.
pub(crate) fn same_content(a: &Content, b: &Content) -> bool {
    match (a, b) {
        (Content::Text { doc: a, highlights: x }, Content::Text { doc: b, highlights: y }) => {
            Arc::ptr_eq(a, b)
                && match (x, y) {
                    (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                    (None, None) => true,
                    _ => false,
                }
        }
        (Content::Markdown(a), Content::Markdown(b)) => Arc::ptr_eq(a, b),
        (Content::Image { image: a, natural: x }, Content::Image { image: b, natural: y }) => {
            Arc::ptr_eq(a, b) && x == y
        }
        (Content::TooLarge(a), Content::TooLarge(b)) => a == b,
        (Content::Unsupported { size: a }, Content::Unsupported { size: b }) => a == b,
        (Content::Failed(a), Content::Failed(b)) => a == b,
        // A key is one version of one file, so its pages are the same too.
        (Content::Pdf { key: a, .. }, Content::Pdf { key: b, .. }) => a == b,
        (Content::PdfCard { title: a, detail: x }, Content::PdfCard { title: b, detail: y }) => a == b && x == y,
        (Content::Html, Content::Html)
        | (Content::Loading, Content::Loading)
        | (Content::Missing, Content::Missing)
        | (Content::NoFiles, Content::NoFiles) => true,
        (
            Content::Text { .. }
            | Content::Markdown(_)
            | Content::Image { .. }
            | Content::TooLarge(_)
            | Content::Unsupported { .. }
            | Content::Failed(_)
            | Content::Pdf { .. }
            | Content::PdfCard { .. }
            | Content::Html
            | Content::Loading
            | Content::Missing
            | Content::NoFiles,
            _,
        ) => false,
    }
}

/// Everything the view draws.
pub(crate) struct PreviewModel {
    /// The followed session's bare title; the header reads `Preview · <title>`, or `Preview` while it is empty. A
    /// holding pane's is the held file's name.
    pub title: String,
    /// Whether the pane holds one dropped file (no tab row, no session) instead of following a session.
    pub holding: bool,
    /// The leaf's host.
    pub host: Option<HostId>,
    /// The followed session's id; `None` for a holding pane.
    pub session: Option<String>,
    /// The file tabs, oldest first.
    pub tabs: Vec<PreviewTab>,
    /// The session's closed files, newest first, as `(id, name, sent_ms)`.
    pub closed: Vec<(String, String, u64)>,
    /// The active tab's id.
    pub active: Option<String>,
    /// The active file's body.
    pub content: Content,
    /// The decoded or state content of the in-view images of the active markdown document, by path.
    pub images: HashMap<PathBuf, Content>,
    /// The state of the host when it is not usable; replaces the body.
    pub host_card: Option<HostCard>,
    /// Whether Open in system viewer can be used.
    pub can_open: bool,
    /// The bitmap of each wanted page of the active PDF that has one (at the wanted width, else the closest one).
    pub pdf_pages: HashMap<usize, Arc<RenderImage>>,
    /// The wanted pages of the active PDF whose render failed at the wanted width.
    pub pdf_failed: HashSet<usize>,
    /// The active markdown file's comments; `None` before its daemon sent them (or not markdown).
    pub comments: Option<FileComments>,
    /// Why a Send cannot go now; `None` = it can.
    pub send_block: Option<SendBlock>,
    /// A Send reaches a session that holds messages until the user approves them.
    pub bypass: bool,
}

/// How long the Undo bar shows after a close.
const UNDO_MS: u64 = 6_000;

/// What the user did in the pane.
pub(crate) enum PreviewEvent {
    /// A mouse press in the pane.
    Focused,
    /// Close the pane.
    Close,
    /// Show the tab with this id.
    Activate(String),
    /// Hide the file with this id from the list.
    Remove(String),
    /// A right-click: the pane's menu, for a file when it was on one.
    Menu {
        /// Where the pointer was.
        position: Point<Pixels>,
        /// The file's id.
        file: Option<String>,
    },
    /// The `All files` button: the list of open and closed files.
    AllFiles {
        /// Where the button was pressed.
        position: Point<Pixels>,
    },
    /// Bring the closed file with this id back and show it.
    Reopen(String),
    /// Bring back the files the last close hid (the Undo bar).
    Undo,
    /// Open the active file in the system viewer.
    OpenExternal,
    /// The button on the host's card.
    HostAction,
    /// A click on a link of the markdown document that opens something (a web address or a file).
    Link(LinkTarget),
    /// The set of document images whose rows are being drawn changed (see `PreviewView::images_in_view`).
    ImagesInView,
    /// The PDF pages to render or their width changed (see `PreviewView::pdf_want`, which the workspace reads again
    /// on every renderer tick).
    PdfInView,
    /// Add a comment on a passage of the active file, sent to the session at once when `send`.
    AddComment {
        /// The passage.
        anchor: comment_anchor::Anchor,
        /// The comment.
        text: String,
        /// Send comment (else Add comment).
        send: bool,
    },
    /// Change the text of an open comment of the active file.
    EditComment {
        /// The comment's id.
        id: String,
        /// The new text.
        text: String,
    },
    /// Delete an open comment of the active file.
    DeleteComment(String),
    /// Make a resolved comment of the active file open again.
    ReopenComment(String),
    /// Delete the active file's open and resolved comments (after a confirm).
    DeleteAllComments,
    /// Send the active file's open comments.
    SendComments,
    /// Copy the active file's open comments as one message.
    CopyComments,
}

/// Whether the "Add a comment" chip shows: a markdown file, a released selection with something in it, no card open.
pub(crate) fn chip_shows(markdown: bool, selection: Option<BlockSelection>, dragging: bool, card_open: bool) -> bool {
    markdown && !dragging && !card_open && selection.is_some_and(|s| s.anchor != s.head)
}

/// Where the last release of a markdown selection was: relative to the body, and the list's scroll then (the chip
/// hides once the list scrolled away from it).
#[derive(Clone, Copy)]
struct ChipAt {
    at: (f32, f32),
    top: ListOffset,
}

/// A selection inside one block of a markdown document, as byte offsets into the block's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockSelection {
    /// The block.
    pub block: usize,
    /// Where the selection started.
    pub anchor: usize,
    /// Where the pointer is now.
    pub head: usize,
}

impl BlockSelection {
    /// The selected bytes, whichever end is first.
    pub(crate) fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
}

/// A selection in a text file: `(line, byte in the raw line)` at both ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextSelection {
    /// Where the selection started.
    pub anchor: (usize, usize),
    /// Where the pointer is now.
    pub head: (usize, usize),
}

/// The text of a block selection (a selection never leaves its block).
fn copy_block_selection(doc: &MdDoc, selection: &BlockSelection) -> String {
    doc.copy(selection.block, selection.range())
}

/// The text of a text selection, lines joined by `\n`.
fn copy_text_selection(doc: &TextDoc, selection: &TextSelection) -> String {
    doc.copy_span(selection.anchor, selection.head)
}

/// The selected bytes of raw line `line` (of `len` bytes), `None` when none of it is selected.
fn line_range(selection: &TextSelection, line: usize, len: usize) -> Option<Range<usize>> {
    let (from, to) = if selection.anchor <= selection.head {
        (selection.anchor, selection.head)
    } else {
        (selection.head, selection.anchor)
    };
    if line < from.0 || line > to.0 {
        return None;
    }
    let start = if line == from.0 { from.1.min(len) } else { 0 };
    let end = if line == to.0 { to.1.min(len) } else { len };
    (start < end).then_some(start..end)
}

/// The bytes of the displayed line `line` (tabs as four spaces, long lines cut) that show the raw bytes `raw`.
fn display_range(doc: &TextDoc, line: usize, raw: Range<usize>) -> Range<usize> {
    let shown = doc.display(line).len();
    // The first displayed byte whose raw offset reaches `at`; raw offsets never go back as the display advances.
    let first_at = |at: usize| {
        if at == 0 {
            return 0;
        }
        if at >= doc.line_len(line) {
            return shown;
        }
        let (mut low, mut high) = (0, shown);
        while low < high {
            let mid = (low + high) / 2;
            if doc.raw_offset(line, mid) < at {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    };
    first_at(raw.start)..first_at(raw.end)
}

/// The `All files` button's text for `count` files, open and closed.
fn files_count_label(count: usize) -> String {
    format!("All files ({count})")
}

/// The empty preview's line about the session's closed files.
fn closed_files_line(count: usize) -> String {
    let files = if count == 1 { "1 file".to_string() } else { format!("{count} files") };
    format!("This session sent {files}. Pick one to show it again.")
}

/// Milliseconds since the Unix epoch (the clock of `SentFile::sent_ms`).
pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// How long a pane may go undrawn before a drag scroll takes it for hidden (one late frame is not that).
const HIDDEN_AFTER: Duration = Duration::from_millis(100);

/// Whether a pane last drawn `since_drawn` ago is hidden (not in the visible tab).
fn pane_hidden(since_drawn: Duration) -> bool {
    since_drawn > HIDDEN_AFTER
}

/// The width of the zone along the top and bottom edge of the body where a drag scrolls it, in px.
const EDGE_PX: f32 = 24.0;
/// The most a drag scrolls per tick, in px.
const MAX_STEP_PX: f32 = 20.0;
/// The time between two drag scroll ticks.
const AUTO_SCROLL_TICK: Duration = Duration::from_millis(16);

/// How far a drag at height `y` scrolls a body between `top` and `bottom`: negative (up) inside the top edge zone,
/// positive (down) inside the bottom one, 0 elsewhere; grows linearly with the depth into the zone, up to
/// `MAX_STEP_PX`, and a pointer outside the body counts as the deepest.
pub(crate) fn auto_scroll_step(y: f32, top: f32, bottom: f32) -> f32 {
    if y < top + EDGE_PX {
        -MAX_STEP_PX * (top + EDGE_PX - y).min(EDGE_PX) / EDGE_PX
    } else if y > bottom - EDGE_PX {
        MAX_STEP_PX * (y - (bottom - EDGE_PX)).min(EDGE_PX) / EDGE_PX
    } else {
        0.0
    }
}

/// Pixels one wheel line pans an image.
const PAN_LINE_PX: f32 = 20.0;

/// The longest side of the small map, in UI px.
const MAP_SIZE: f32 = 120.0;

/// The size of the small map: the image's shape fitted inside a `limit` x `limit` box.
fn map_box(natural: (f32, f32), limit: f32) -> (f32, f32) {
    let longest = natural.0.max(natural.1);
    if !(longest.is_finite() && longest > 0.0 && natural.0.min(natural.1) > 0.0) {
        return (limit, limit);
    }
    (limit * natural.0 / longest, limit * natural.1 / longest)
}

/// The label of the zoom bar: the scale as a rounded percent.
fn zoom_label(zoom: &Zoom) -> String {
    format!("{}%", zoom.percent())
}

/// The zoom factor of a wheel movement: one line (or 50 px) is one step, wheel up zooms in.
fn wheel_zoom_factor(delta: ScrollDelta) -> f32 {
    let dy = match delta {
        ScrollDelta::Lines(lines) => lines.y * WHEEL_STEP_PX,
        ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
    };
    wheel_factor(-dy)
}

/// The text size steps of a Ctrl+wheel movement (up = larger): a `Lines` event is one step, `Pixels` add to `acc`, one
/// step per 50 px, and a change of direction drops what was collected.
fn wheel_text_steps(acc: &mut f32, delta: ScrollDelta) -> i32 {
    match delta {
        ScrollDelta::Lines(lines) => {
            *acc = 0.0;
            if lines.y == 0.0 { 0 } else { lines.y.signum() as i32 }
        }
        ScrollDelta::Pixels(pixels) => {
            let dy = f32::from(pixels.y);
            if dy != 0.0 && *acc != 0.0 && dy.signum() != acc.signum() {
                *acc = 0.0;
            }
            *acc += dy;
            let steps = (*acc / WHEEL_STEP_PX).trunc();
            *acc -= steps * WHEEL_STEP_PX;
            steps as i32
        }
    }
}

/// The pan of a wheel movement in pixels: a line is 20 px, the content follows the delta.
fn wheel_pan(delta: ScrollDelta) -> (f32, f32) {
    match delta {
        ScrollDelta::Lines(lines) => (lines.x * PAN_LINE_PX, lines.y * PAN_LINE_PX),
        ScrollDelta::Pixels(pixels) => (f32::from(pixels.x), f32::from(pixels.y)),
    }
}

/// The scrolling view of the body that has scrollbars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarTarget {
    Markdown,
    Text,
    Closed,
    Pdf,
}

/// The room under a text or markdown body for the text size bar: its height plus its 12 px offset.
const BAR_ROOM: f32 = 46.0;
/// The room the floating comments bar takes above the text size bar while the file has comments.
const COMMENT_BAR_ROOM: f32 = 40.0;
/// The comments list's width in px at UI scale 1 (narrower in a narrow pane).
const COMMENT_LIST_WIDTH: f32 = 440.0;

/// About how much of a comments list row is not its text (padding, gaps, state pill, ×), in px at UI scale 1.
const LIST_ROW_CHROME: f32 = 136.0;

/// The comments card shown for a clicked highlight, margin marker or list row.
struct Viewing {
    /// The comments it shows, oldest first.
    ids: Vec<String>,
    /// Where the click was, relative to the markdown body.
    at: (f32, f32),
    /// Opened from the list: the card goes under this row of the document once it is laid out.
    row: Option<usize>,
    /// A frame was asked for to lay that row out (once, so a row out of view never keeps frames coming).
    asked: std::cell::Cell<bool>,
    /// Opened from the list: where the comment's passage is drawn, so the card opens under it.
    probe: Option<Rc<PassageProbe>>,
}

/// The list row of the markdown document where `block` starts: its text, item, code or table row.
pub(crate) fn row_of_block(doc: &MdDoc, block: usize) -> Option<usize> {
    doc.rows.iter().position(|row| match &row.kind {
        RowKind::Text { block: b } | RowKind::Item { block: b, .. } | RowKind::Code { block: b, .. } => *b == block,
        RowKind::TableRow { cells, .. } => cells.contains(&block),
        _ => false,
    })
}

/// The PDF pages a view wants rendered: in priority order, the first `visible` of them on screen, at `width_px`
/// device pixels wide.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PdfWant {
    /// Page indexes, visible ones first (`pdf_view::wanted`).
    pub wanted: Vec<usize>,
    /// How many of `wanted` are on screen.
    pub visible: usize,
    /// The slot width in device pixels.
    pub width_px: u32,
}

/// Keep `next` as the last report when it differs from `last`; whether it did (and so must be sent).
fn report_want(last: &mut Option<PdfWant>, next: PdfWant) -> bool {
    if last.as_ref() == Some(&next) {
        return false;
    }
    *last = Some(next);
    true
}

/// The zoom after `steps` steps of the PDF zoom bar or Ctrl+wheel (positive = larger), within 50-400 %.
fn step_zoom(zoom: u16, steps: i32) -> u16 {
    (0..steps.unsigned_abs()).fold(zoom, |zoom, _| zoom_step(zoom, steps > 0))
}

/// What a PDF tab keeps while another tab is shown: its zoom and its place (`place_at`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct KeptPdf {
    /// Zoom in percent.
    zoom: u16,
    /// Where it was scrolled to; `None` = the top.
    place: Option<(Anchor, f32)>,
}

impl KeptPdf {
    /// A file shown for the first time: 100 %, at the top.
    const FRESH: KeptPdf = KeptPdf { zoom: 100, place: None };
}

/// The zoom and place a newly shown tab starts at: the ones it had while open, else 100 % at the top. Tabs no longer
/// open are forgotten first, so a closed and reopened file starts over too.
fn kept_pdf(kept: &mut HashMap<String, KeptPdf>, tabs: &[PreviewTab], active: Option<&str>) -> KeptPdf {
    kept.retain(|id, _| tabs.iter().any(|tab| &tab.id == id));
    active.and_then(|id| kept.get(id)).copied().unwrap_or(KeptPdf::FRESH)
}

/// The full width of a PDF column: the pages plus a gap on each side.
fn column_width(layout: &PdfLayout) -> f32 {
    layout.content_width + 2.0 * layout.gap
}

/// The place of height `y` in a column: its anchor, and how far above the anchored page it is when it lies in a gap
/// (gaps do not zoom, and `anchor_at` puts a gap on the next page's top).
fn place_at(layout: &PdfLayout, y: f32) -> (Anchor, f32) {
    let anchor = pdf_view::anchor_at(layout, y);
    let above = match layout.slots.get(anchor.page) {
        Some(slot) if anchor.fraction == 0.0 => (slot.top - y).max(0.0),
        _ => 0.0,
    };
    (anchor, above)
}

/// The height of a place (`place_at`) in another layout of the same document.
fn place_y(layout: &PdfLayout, (anchor, above): (Anchor, f32)) -> f32 {
    pdf_view::scroll_for(layout, anchor) - above
}

/// The scroll top that shows `place` (`place_at`) in `layout`, clamped to what it can scroll in a viewport
/// `viewport_h` high.
fn place_top(layout: &PdfLayout, place: (Anchor, f32), viewport_h: f32) -> f32 {
    place_y(layout, place).clamp(0.0, (layout.total_height - viewport_h).max(0.0))
}

/// The scroll position (x, y) after a zoom from layout `old` to `new` that keeps the document point under `at` (in the
/// viewport) in place: vertically by page and fraction (`anchor_at`), sideways by the share of the column's width;
/// clamped to what `new` can scroll in a `viewport`.
fn zoom_scroll(
    old: &PdfLayout,
    new: &PdfLayout,
    scroll: (f32, f32),
    at: (f32, f32),
    viewport: (f32, f32),
) -> (f32, f32) {
    let y = place_y(new, place_at(old, scroll.1 + at.1)) - at.1;
    let x = (scroll.0 + at.0) * column_width(new) / column_width(old).max(1.0) - at.0;
    (x.clamp(0.0, (column_width(new) - viewport.0).max(0.0)), y.clamp(0.0, (new.total_height - viewport.1).max(0.0)))
}

/// The scroll top after a paging key: PageUp/PageDown move by the viewport less 10 %, Home/End to either end.
fn key_scroll(key: &str, top: f32, viewport_h: f32, total: f32) -> Option<f32> {
    let max = (total - viewport_h).max(0.0);
    let page = viewport_h * 0.9;
    let top = match key {
        "pageup" => top - page,
        "pagedown" => top + page,
        "home" => 0.0,
        "end" => max,
        _ => return None,
    };
    Some(top.clamp(0.0, max))
}

/// The PDF body's own state: zoom, scroll and what the workspace was last told.
struct PdfState {
    /// Zoom in percent (100 = the page fits the width); kept per tab while it is open (`kept_pdf`) and on a reload.
    zoom: u16,
    /// The scrolled column.
    scroll: ScrollHandle,
    /// The way the user last scrolled, for the look-ahead.
    direction: Direction,
    /// The scroll top the direction was last measured from.
    last_top: f32,
    /// The fit width (the viewport less a gap each side) and UI scale the layout was made for.
    fit: (f32, f32),
    /// The viewport width `layout` was made for; another one after layout draws again.
    viewport_w: f32,
    /// What `sync_pdf` last built `layout` from: (file version, fit width, zoom, UI scale).
    built: Option<(u64, f32, u16, f32)>,
    /// The column drawn last (anchors across a reload or a zoom are taken from it).
    layout: Option<PdfLayout>,
    /// The file version `layout` belongs to.
    key: Option<u64>,
    /// Where to scroll once the next layout is made (a reload of the file, or a tab shown again), as `place_at`
    /// gives it.
    anchor: Option<(Anchor, f32)>,
    /// What `PdfInView` last reported.
    reported: Option<PdfWant>,
}

impl PdfState {
    fn new() -> PdfState {
        PdfState {
            zoom: 100,
            scroll: ScrollHandle::new(),
            direction: Direction::Down,
            last_top: 0.0,
            fit: (0.0, 1.0),
            viewport_w: 0.0,
            built: None,
            layout: None,
            key: None,
            anchor: None,
            reported: None,
        }
    }

    /// The column's scroll position, (x, y), both positive.
    fn scroll_pos(&self) -> (f32, f32) {
        let offset = self.scroll.offset();
        (-f32::from(offset.x), -f32::from(offset.y))
    }

    /// The viewport's size.
    fn viewport(&self) -> (f32, f32) {
        let size = self.scroll.bounds().size;
        (f32::from(size.width), f32::from(size.height))
    }
}

/// A font's measures at the terminal font size.
struct Metrics {
    family: SharedString,
    size: f32,
    row_height: f32,
    cell_width: f32,
}

/// One preview pane.
pub(crate) struct PreviewView {
    leaf: NodeId,
    focus_handle: FocusHandle,
    model: PreviewModel,
    scroll: UniformListScrollHandle,
    /// The closed files list on the empty body.
    closed_scroll: ScrollHandle,
    /// The scrollbars' activity and the thumb being dragged.
    bars: Bars,
    /// The selection in a text file.
    selection: Option<TextSelection>,
    /// The selection in a markdown document.
    md_selection: Option<BlockSelection>,
    /// The left button is held after a press on text.
    dragging: bool,
    /// What the last markdown press selected: its unit and the range it covered.
    md_press: Option<(Unit, Range<usize>)>,
    /// A press landed on text since the root view last saw one (a press elsewhere clears the selection).
    pressed_text: bool,
    /// When the pane was last drawn (a pane not drawn for `HIDDEN_AFTER` is hidden and stops the drag scroll).
    drawn: Instant,
    /// The loop that scrolls while a drag sits at an edge of the body.
    auto_scroll: Option<Task<()>>,
    /// The tab row's width in px, measured while drawing.
    row_width: f32,
    /// How the active image is placed; `None` until an image is shown, reset when the active file changes.
    zoom: Option<Zoom>,
    /// The image body's bounds in the window, measured while drawing.
    viewport: Bounds<Pixels>,
    /// The last pointer position of a drag that pans the image.
    panning: Option<Point<Pixels>>,
    /// The file tab a middle press started on; the release on the same tab removes it.
    middle_pressed: Option<String>,
    /// The markdown document's rows.
    md_list: ListState,
    /// The document `md_list` was reset for.
    md_doc: Option<Arc<MdDoc>>,
    /// The list width and scale the markdown rows' estimated height was set for; `None` = not set for this document.
    /// GPUI drops every row height when the list's width changes, so a new width sets the estimate again.
    md_estimate: Option<(f32, f32)>,
    /// The code block whose Copy button shows `Copied`, with the timer that puts the label back.
    copied: Option<(usize, Task<()>)>,
    /// The comment bar's copy button shows `Copied`: the timer that puts the icon back.
    comments_copied: Option<Task<()>>,
    /// The Undo bar: its text, the number of the close it belongs to and the timer that hides it.
    undo: Option<(String, u64, Task<()>)>,
    /// Counts the closes shown, so an old timer never hides a newer bar.
    undo_gen: u64,
    /// The Undo bar is fading out (its last `FADE_CARD` before it goes).
    undo_fading: bool,
    /// The ⇄ toggle: the document's direction is flipped. Reset when the active file changes, kept on a reload.
    flipped: bool,
    /// The measured `char_px` with what it was measured for (UI scale bits, font family, size bits).
    char_px_cache: Option<((u32, SharedString, u32), f32)>,
    /// Pixels of Ctrl+wheel movement not yet worth a text size step.
    wheel_acc: f32,
    /// What the rows were last measured with; a change remeasures the list.
    md_look: Option<MdLook>,
    /// The image files of the rows laid out in the frame being drawn (cleared at its start).
    frame_images: Vec<PathBuf>,
    /// The list's width in px the rows were drawn with (read in `render`, never inside a row closure).
    md_width: f32,
    /// The image files of the rows drawn when `ImagesInView` was last sent.
    images_in_view: Vec<PathBuf>,
    /// The PDF body's zoom, scroll and last report.
    pdf: PdfState,
    /// The zoom last set on each open tab's PDF, by tab id (memory only).
    pdf_kept: HashMap<String, KeptPdf>,
    /// The comment being written, if the card is open.
    card: Option<CommentCard>,
    /// Counts the cards opened, so each fades in once.
    card_gen: u64,
    /// Where the chip goes, set when a markdown selection is released.
    chip_at: Option<ChipAt>,
    /// Counts the releases that showed the chip, so each fades in once.
    chip_gen: u64,
    /// Where the active markdown file's comments are in its document, set with each model.
    placed: Rc<Vec<Placed>>,
    /// The comments under the last plain press on text (a release without a selection shows them).
    pressed_comments: Vec<String>,
    /// The comments card of a clicked highlight or margin marker.
    viewing: Option<Viewing>,
    /// Counts the comments cards opened, so each fades in once.
    view_gen: u64,
    /// The comments list (opened from the bar's count) is open.
    list_open: bool,
    /// Counts the times the list opened, so each fades in once.
    list_gen: u64,
    /// The list shows resolved comments too.
    show_resolved: bool,
}

/// Whether `ch` is zero width and belongs to the character before it: combining marks (accents, Hebrew and Arabic
/// points), variation selectors and the zero width joiner.
fn is_attached(ch: char) -> bool {
    matches!(ch as u32,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
        | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8
        | 0x06EA..=0x06ED | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200D | 0x20D0..=0x20FF | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F)
}

/// The pieces of a label in the order they are drawn when it must not reach the shaper as one run: `None` unless the
/// text has a right-to-left letter (any other text is one string, so it keeps its ellipsis and its emoji sequences);
/// else one piece per character with its combining marks, in display order (`bidi::display_line`) when
/// `right_to_left` is on, logical order when off.
fn label_parts(text: &str, right_to_left: bool) -> Option<Vec<String>> {
    if !text.chars().any(app_core::bidi::is_rtl_letter) {
        return None;
    }
    let mut pieces: Vec<String> = Vec::new();
    for ch in text.chars() {
        match pieces.last_mut() {
            Some(last) if is_attached(ch) => last.push(ch),
            _ => pieces.push(ch.to_string()),
        }
    }
    if right_to_left {
        let bases: String = pieces.iter().filter_map(|p| p.chars().next()).collect();
        if let Some(line) = app_core::bidi::display_line(&bases) {
            return Some(
                line.into_iter()
                    .map(|(logical, shown)| {
                        let mut piece = pieces[logical].clone();
                        piece.replace_range(..piece.chars().next().map_or(0, char::len_utf8), &shown.to_string());
                        piece
                    })
                    .collect(),
            );
        }
    }
    Some(pieces)
}

/// A file or session name as an element: one plain string unless it has a right-to-left letter, else one element per
/// character in a row, so right-to-left letters never reach the shaper as one run.
pub(crate) fn bidi_label(text: &str, right_to_left: bool) -> gpui::AnyElement {
    match label_parts(text, right_to_left) {
        None => text.to_string().into_any_element(),
        Some(chars) => div()
            .flex()
            .whitespace_nowrap()
            .overflow_hidden()
            .children(chars.into_iter().map(|piece| div().flex_none().child(piece)))
            .into_any_element(),
    }
}

/// Wrapping text written by the user or Claude (a comment, a note) as an element: plain wrapping text unless it has a
/// right-to-left letter, else its words in a wrapping row (reversed when the text reads right to left), each word with a
/// non-ASCII character drawn one element per character, so right-to-left letters never reach the shaper as one run.
/// Words are in display order with `right_to_left` on, as typed with it off; a line break starts a new row.
pub(crate) fn bidi_text(text: &str, right_to_left: bool) -> gpui::AnyElement {
    if !text.chars().any(app_core::bidi::is_rtl_letter) {
        return div().whitespace_normal().child(text.to_string()).into_any_element();
    }
    let words = if right_to_left { visual_words(text) } else { logical_words(text) };
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .when(words.rtl, |el| el.flex_row_reverse())
        .children(words.words.iter().map(|word| {
            if word.chars.first().is_some_and(|(c, _)| *c == '\n') {
                return div().w_full().h_0();
            }
            let el = div().flex().flex_none();
            if word.split {
                el.children(word.chars.iter().map(|(c, _)| div().child(c.to_string())))
            } else {
                el.child(word.chars.iter().map(|(c, _)| *c).collect::<String>())
            }
        }))
        .into_any_element()
}

/// The settings a markdown row's height depends on besides the width.
#[derive(Clone, Default, PartialEq)]
struct MdLook {
    family: SharedString,
    size: f32,
    line_height: f32,
    ui_scale: f32,
    rtl: bool,
    /// The document is laid out right to left (`doc_rtl`).
    mirror: bool,
    /// The ⇄ toggle is on.
    flipped: bool,
    /// The measured average width of a body text character, for table columns.
    char_px: f32,
    /// Rows keep a column for the margin markers.
    margin: bool,
}

impl EventEmitter<PreviewEvent> for PreviewView {}

impl Focusable for PreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The tab id a middle release removes: the press must have been on the same tab.
fn middle_release(pressed: Option<String>, released: &str) -> Option<String> {
    pressed.filter(|id| id == released)
}

impl PreviewView {
    /// An empty preview pane for `leaf`.
    pub(crate) fn new(leaf: NodeId, cx: &mut Context<Self>) -> Self {
        Self {
            leaf,
            focus_handle: cx.focus_handle(),
            model: PreviewModel {
                title: String::new(),
                holding: false,
                host: None,
                session: None,
                tabs: Vec::new(),
                closed: Vec::new(),
                active: None,
                content: Content::NoFiles,
                images: HashMap::new(),
                host_card: None,
                can_open: false,
                pdf_pages: HashMap::new(),
                pdf_failed: HashSet::new(),
                comments: None,
                send_block: None,
                bypass: false,
            },
            scroll: UniformListScrollHandle::new(),
            closed_scroll: ScrollHandle::new(),
            bars: Bars::new(),
            selection: None,
            md_selection: None,
            auto_scroll: None,
            dragging: false,
            md_press: None,
            pressed_text: false,
            drawn: Instant::now(),
            row_width: 0.0,
            zoom: None,
            viewport: Bounds::default(),
            panning: None,
            middle_pressed: None,
            md_list: ListState::new(0, ListAlignment::Top, px(400.)),
            md_doc: None,
            copied: None,
            comments_copied: None,
            undo: None,
            undo_gen: 0,
            undo_fading: false,
            md_look: None,
            flipped: false,
            char_px_cache: None,
            md_estimate: None,
            wheel_acc: 0.0,
            frame_images: Vec::new(),
            md_width: 0.0,
            images_in_view: Vec::new(),
            pdf: PdfState::new(),
            pdf_kept: HashMap::new(),
            card: None,
            card_gen: 0,
            chip_at: None,
            chip_gen: 0,
            placed: Rc::new(Vec::new()),
            pressed_comments: Vec::new(),
            viewing: None,
            view_gen: 0,
            list_open: false,
            list_gen: 0,
            show_resolved: false,
        }
    }

    /// The tab id and path of the file the open comment card is on; `None` without a card.
    pub(crate) fn card_file(&self) -> Option<(&str, &Path)> {
        self.card.as_ref()?;
        Some((self.model.active.as_deref()?, active_path(&self.model)?))
    }

    /// Show `model`. Scroll and selection stay while the active file is the same (the selection cut to the new line
    /// count) and start over when it changes; an open comment card stays while the path is the same (a re-send).
    pub(crate) fn set_model(&mut self, model: PreviewModel, cx: &mut Context<Self>) {
        let same_file = model.active == self.model.active;
        // A re-send or reload of the same path is a new tab id, but comments belong to the path.
        let same_path = keeps_comments(
            (self.model.host.as_ref(), active_path(&self.model)),
            (model.host.as_ref(), active_path(&model)),
        );
        if !keep_flip(self.model.active.as_deref(), model.active.as_deref()) {
            self.flipped = false;
        }
        if !same_file {
            self.scroll = UniformListScrollHandle::new();
            self.selection = None;
            self.md_selection = None;
            self.zoom = None;
            self.panning = None;
            self.md_doc = None;
            self.copied = None;
            self.comments_copied = None;
            self.chip_at = None;
            // A comment belongs to the file it was written on.
            if !same_path {
                self.card = None;
                self.viewing = None;
                self.list_open = false;
                self.show_resolved = false;
            }
            // The PDF tab left keeps its zoom and place for when it is shown again.
            if let (Some(id), Content::Pdf { .. }) = (&self.model.active, &self.model.content) {
                let place = self.pdf.layout.as_ref().map(|layout| place_at(layout, self.pdf.scroll_pos().1));
                self.pdf_kept.insert(id.clone(), KeptPdf { zoom: self.pdf.zoom, place });
            }
            self.pdf = PdfState::new();
            let kept = kept_pdf(&mut self.pdf_kept, &model.tabs, model.active.as_deref());
            self.pdf.zoom = kept.zoom;
            self.pdf.anchor = kept.place;
        }
        if let Content::Pdf { key, .. } = &model.content {
            // A new version of the same file (a live reload) keeps the place by page and offset in it.
            if self.pdf.key.is_some_and(|shown| shown != *key)
                && let Some(layout) = &self.pdf.layout
            {
                self.pdf.anchor = Some(place_at(layout, self.pdf.scroll_pos().1));
            }
            self.pdf.key = Some(*key);
        }
        if !same_file || !keeps_images(&model.content) {
            self.images_in_view.clear();
        }
        // Rows whose image arrived or changed have another height now.
        if let Content::Markdown(doc) = &model.content {
            let changed = |path: &PathBuf| {
                model
                    .images
                    .get(path)
                    .is_some_and(|new| !self.model.images.get(path).is_some_and(|old| same_content(old, new)))
            };
            for (ix, row) in doc.rows.iter().enumerate() {
                if let RowKind::Image { image } = &row.kind
                    && let Some(DocImage { src: ImageSrc::File(path), .. }) = doc.images.get(*image)
                    && changed(path)
                {
                    self.md_list.remeasure_items(ix..ix + 1);
                }
            }
        }
        self.model = model;
        if let Content::Markdown(doc) = &self.model.content
            && !self.md_doc.as_ref().is_some_and(|shown| Arc::ptr_eq(shown, doc))
        {
            // A new parse of the same file (a live reload) keeps the place; another file starts at the top.
            let top = self.md_doc.is_some().then(|| self.md_list.logical_scroll_top());
            self.md_list.reset(doc.rows.len());
            self.md_estimate = None;
            if let Some(top) = top.filter(|_| !doc.rows.is_empty()) {
                let item_ix = top.item_ix.min(doc.rows.len() - 1);
                self.md_list.scroll_to(ListOffset { item_ix, ..top });
            }
            self.md_selection = None;
            self.copied = None;
            self.md_doc = Some(doc.clone());
        }
        self.placed = Rc::new(match (&self.model.content, &self.model.comments) {
            (Content::Markdown(doc), Some(file)) => {
                let blocks: Vec<&str> = doc.blocks.iter().map(|block| block.text.as_str()).collect();
                place(&blocks, &file.comments)
            }
            _ => Vec::new(),
        });
        if self.model.comments.as_ref().is_some_and(|file| file.comments.is_empty()) {
            self.list_open = false;
        }
        // Other content (loading, an error) keeps the selection, so Text -> Loading -> Text on one file still has it.
        if let Content::Text { doc, .. } = &self.model.content {
            self.selection = self.selection.and_then(|selection| {
                let last = doc.line_count().checked_sub(1)?;
                let clamp = |(line, byte): (usize, usize)| {
                    let line = line.min(last);
                    (line, byte.min(doc.line_len(line)))
                };
                Some(TextSelection { anchor: clamp(selection.anchor), head: clamp(selection.head) })
            });
        }
        cx.notify();
    }

    /// Open a link of the markdown document: an anchor scrolls to its row, anything else goes to the workspace.
    pub(crate) fn open_link(&mut self, target: LinkTarget, cx: &mut Context<Self>) {
        match target {
            LinkTarget::Anchor(anchor) => {
                if let Some(row) = self.md_doc.as_ref().and_then(|doc| doc.anchor_row(&anchor)) {
                    self.md_list.scroll_to_reveal_item(row);
                    cx.notify();
                }
            }
            LinkTarget::Inert(_) => {}
            target => cx.emit(PreviewEvent::Link(target)),
        }
    }

    /// Copy a markdown code block's text and show `Copied` on its button for 1.5 s.
    pub(crate) fn copy_block(&mut self, block: usize, cx: &mut Context<Self>) {
        let Content::Markdown(doc) = &self.model.content else { return };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(doc.copy(block, 0..usize::MAX)));
        // A second click replaces the timer: dropping the old task cancels it.
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            })
            .ok();
        });
        self.copied = Some((block, timer));
        cx.notify();
    }

    /// Ask for the open comments on the clipboard and show `Copied` in the comment bar for 1.5 s.
    fn copy_comments(&mut self, cx: &mut Context<Self>) {
        cx.emit(PreviewEvent::Focused);
        cx.emit(PreviewEvent::CopyComments);
        // A second click replaces the timer: dropping the old task cancels it.
        self.comments_copied = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            this.update(cx, |this, cx| {
                this.comments_copied = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Show the Undo bar with `label` for `UNDO_MS`; a newer close replaces it.
    pub(crate) fn show_undo(&mut self, label: String, cx: &mut Context<Self>) {
        self.undo_gen += 1;
        let generation = self.undo_gen;
        let fade = crate::theme::FADE_CARD;
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(UNDO_MS).saturating_sub(fade)).await;
            let shown = |this: &Self| this.undo.as_ref().is_some_and(|(_, shown, _)| *shown == generation);
            let fading = this.update(cx, |this, cx| {
                let still = shown(this);
                if still {
                    this.undo_fading = true;
                    cx.notify();
                }
                still
            });
            if !matches!(fading, Ok(true)) {
                return;
            }
            cx.background_executor().timer(fade).await;
            this.update(cx, |this, cx| {
                if shown(this) {
                    this.undo = None;
                    this.undo_fading = false;
                    cx.notify();
                }
            })
            .ok();
        });
        self.undo = Some((label, generation, timer));
        self.undo_fading = false;
        cx.notify();
    }

    /// Hide the Undo bar without undoing (its files no longer belong to the pane's session).
    pub(crate) fn hide_undo(&mut self, cx: &mut Context<Self>) {
        if self.undo.take().is_some() {
            self.undo_fading = false;
            cx.notify();
        }
    }

    /// Hide the Undo bar and ask the workspace to bring the files back.
    fn undo_close(&mut self, cx: &mut Context<Self>) {
        if self.undo.take().is_some() {
            self.undo_fading = false;
            cx.emit(PreviewEvent::Undo);
            cx.notify();
        }
    }

    /// The Undo bar: what closed and an Undo button, bottom center above the text size bar.
    fn undo_bar(
        &self,
        label: &str,
        has_text_size: bool,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let bottom = if has_text_size { 48. } else { 12. };
        let bottom = if self.comment_bar_shows() { bottom + COMMENT_BAR_ROOM } else { bottom };
        let generation = self.undo_gen;
        let animate = cx.global::<SettingsStore>().settings().animate_ui && window.is_window_active();
        let card = div()
            .flex()
            .items_center()
            .gap(theme.ui(8.))
            .p(theme.ui(3.))
            .pl(theme.ui(10.))
            .rounded(px(RADIUS_SMALL))
            .bg(rgb(theme.tokens.raised))
            .border_1()
            .border_color(rgb(theme.tokens.line))
            .text_xs()
            .font_family(UI_FONT)
            .text_color(rgb(theme.tokens.text))
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()))
            .on_mouse_down(MouseButton::Right, cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()))
            .child(label.to_string())
            .child(self.undo_button(theme, cx));
        use gpui::AnimationExt as _;
        let card = if self.undo_fading && animate {
            card.with_animation(
                ("preview-undo-out", generation),
                gpui::Animation::new(crate::theme::FADE_CARD).with_easing(app_core::split_tree::ease_out_cubic),
                |card, progress| card.opacity(1.0 - progress),
            )
            .into_any_element()
        } else {
            crate::theme::fade_in(card, ("preview-undo-in", generation), crate::theme::FadeKind::Card, animate)
        };
        div().absolute().left_0().right_0().bottom(theme.ui(bottom)).flex().justify_center().child(card)
    }

    /// The Undo bar's button, in the accent color so it stands out.
    fn undo_button(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let hover = app_core::theme_colors::deepen(theme.tokens.accent, 0.45);
        div()
            .id("undo-close")
            .px(theme.ui(10.))
            .h(theme.ui(22.))
            .flex()
            .items_center()
            .rounded(px(RADIUS_SMALL))
            .bg(rgb(theme.tokens.accent))
            .text_color(rgb(theme.tokens.on_accent))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(hover)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    cx.emit(PreviewEvent::Focused);
                    this.undo_close(cx);
                    cx.stop_propagation();
                }),
            )
            .child("Undo")
    }

    /// Measure the settings markdown rows depend on once per frame; a change remeasures the list, so the heights of
    /// rows out of view do not go stale.
    fn sync_md(&mut self, scaled: &Theme, window: &Window, cx: &App) {
        let Content::Markdown(doc) = &self.model.content else { return };
        let settings = cx.global::<SettingsStore>().settings();
        let mirror = doc_rtl(settings.window.right_to_left, doc.rtl, self.flipped);
        let metrics = Self::metrics(window, cx);
        let key = (scaled.ui_scale.to_bits(), metrics.family.clone(), metrics.size.to_bits());
        let char_px = match &self.char_px_cache {
            Some((cached, px)) if *cached == key => *px,
            _ => {
                let px = preview_markdown::char_px(window, scaled);
                self.char_px_cache = Some((key, px));
                px
            }
        };
        let look = MdLook {
            family: metrics.family,
            size: metrics.size,
            line_height: metrics.row_height,
            ui_scale: scaled.ui_scale,
            rtl: settings.window.right_to_left,
            mirror,
            flipped: self.flipped,
            char_px,
            margin: self.has_margin(),
        };
        if self.md_look.as_ref() != Some(&look) {
            if self.md_look.is_some() {
                self.md_list.remeasure();
            }
            self.md_look = Some(look);
        }
        // Rows not yet measured get an estimated height, so the scrollbar is about right before they are seen.
        let width = f32::from(self.md_list.viewport_bounds().size.width);
        if self.md_estimate != Some((width, scaled.ui_scale)) {
            if width <= 0.0 {
                // The list has not been laid out yet: try again on the next frame.
                window.request_animation_frame();
                return;
            }
            self.md_estimate = Some((width, scaled.ui_scale));
            let estimate = preview_markdown::average_row_height(doc, scaled.ui_scale, width, char_px);
            let top = self.md_list.logical_scroll_top();
            self.md_list.reset_with_uniform_height(doc.rows.len(), px(estimate));
            if !doc.rows.is_empty() {
                self.md_list.scroll_to(ListOffset { item_ix: top.item_ix.min(doc.rows.len() - 1), ..top });
            }
        }
    }

    /// One row of the markdown document's list.
    fn md_row(&mut self, ix: usize, theme: &Theme, look: &MdLook, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Content::Markdown(doc) = &self.model.content else { return div().into_any_element() };
        let doc = doc.clone();
        self.note_row_image(&doc, ix);
        let image = match doc.rows.get(ix).map(|row| &row.kind) {
            Some(RowKind::Image { image }) => match doc.images.get(*image).map(|image| &image.src) {
                Some(ImageSrc::File(path)) => self.model.images.get(path).cloned(),
                _ => None,
            },
            _ => None,
        };
        let state = RowState {
            image,
            viewport: self.md_width,
            code_font: look.family.clone(),
            rtl: look.rtl,
            mirror: look.mirror,
            flipped: look.flipped,
            copied: self.copied.as_ref().map(|(block, _)| *block),
            selection: self.md_selection,
            char_px: look.char_px,
            placed: self.placed.clone(),
            focused: Rc::new(self.focused_comments()),
            probe: self.viewing.as_ref().and_then(|viewing| viewing.probe.clone()),
            margin: look.margin,
        };
        preview_markdown::row(&doc, ix, &state, theme, cx)
    }

    /// The image files of the markdown rows drawn at the last `ImagesInView`: the ones to read and keep decoded.
    pub(crate) fn images_in_view(&self) -> &[PathBuf] {
        &self.images_in_view
    }

    /// Note that the row `ix` is being laid out: its image file, when it has one that is an image, joins the frame's
    /// list (at most `MAX_IMAGES_IN_VIEW`).
    fn note_row_image(&mut self, doc: &MdDoc, ix: usize) {
        let Some(RowKind::Image { image }) = doc.rows.get(ix).map(|row| &row.kind) else { return };
        let Some(ImageSrc::File(path)) = doc.images.get(*image).map(|image| &image.src) else { return };
        if self.frame_images.len() < MAX_IMAGES_IN_VIEW
            && matches!(kind_of(path), FileKind::Image(_))
            && !self.frame_images.contains(path)
        {
            self.frame_images.push(path.clone());
        }
    }

    /// After the list laid out: tell the workspace when the images in view differ from the last report.
    fn sync_images(&mut self, cx: &mut Context<Self>) {
        // The list lays out with the width it had before this frame: one more frame when it changed.
        if f32::from(self.md_list.viewport_bounds().size.width) != self.md_width {
            cx.notify();
        }
        if self.frame_images != self.images_in_view {
            self.images_in_view = std::mem::take(&mut self.frame_images);
            cx.emit(PreviewEvent::ImagesInView);
        }
    }

    /// What the pane shows now.
    pub(crate) fn model(&self) -> &PreviewModel {
        &self.model
    }

    /// The selected text, `None` with nothing selected.
    pub(crate) fn copy_selection(&self) -> Option<String> {
        match &self.model.content {
            Content::Text { doc, .. } => {
                let selection = self.selection.filter(|s| s.anchor != s.head)?;
                Some(copy_text_selection(doc, &selection))
            }
            Content::Markdown(doc) => {
                let selection = self.md_selection.filter(|s| s.anchor != s.head)?;
                Some(copy_block_selection(doc, &selection))
            }
            _ => None,
        }
    }

    /// Whether a markdown selection with something in it exists (a click on a link that ends one does not open it).
    pub(crate) fn md_selecting(&self) -> bool {
        self.md_selection.is_some_and(|s| s.anchor != s.head)
    }

    /// Open the comment card on the markdown selection (the chip or `addComment`); nothing without a selection or with
    /// a card already open.
    pub(crate) fn open_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.card.is_some() {
            return;
        }
        let Content::Markdown(doc) = &self.model.content else { return };
        let Some(selection) = self.md_selection.filter(|s| s.anchor != s.head) else { return };
        let blocks: Vec<&str> = doc.blocks.iter().map(|block| block.text.as_str()).collect();
        if selection.block >= blocks.len() {
            return;
        }
        let anchor = anchor_for(&blocks, selection.block, selection.range());
        self.card = Some(CommentCard::new(anchor, self.chip_at.map(|chip| chip.at)));
        self.card_gen += 1;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Add comment, or Send comment with `send`, when that button can be used: the card closes and the selection with
    /// it.
    pub(crate) fn submit_card(&mut self, send: bool, cx: &mut Context<Self>) {
        let Some(card) = &self.card else { return };
        let buttons = card_buttons(card.field.text(), self.model.send_block.as_ref());
        // Saving an edit follows the Add rule.
        if !(if send && card.editing.is_none() { buttons.send } else { buttons.add }) {
            return;
        }
        let Some(card) = self.card.take() else { return };
        let text = card.field.text().trim().to_string();
        if let Some(id) = card.editing {
            cx.emit(PreviewEvent::EditComment { id, text });
            cx.notify();
            return;
        }
        cx.emit(PreviewEvent::AddComment { anchor: card.anchor, text, send });
        self.md_selection = None;
        self.chip_at = None;
        cx.notify();
    }

    /// A press at byte `offset` of the card's field, with `clicks` clicks.
    pub(crate) fn press_card_field(&mut self, offset: usize, clicks: usize, cx: &mut Context<Self>) {
        if let Some(card) = self.card.as_mut() {
            card.field.press(offset, clicks);
            cx.notify();
        }
    }

    /// A key while the card is open (`route_key`): Esc closes it, Ctrl+Enter (Cmd on macOS) sends, Enter starts a new
    /// line, a paste keeps its line breaks, anything else edits the field. `None` without a card (the pane handles the
    /// key); `Some(false)` for a key the card does not use, which still never reaches the pane's own keys.
    fn card_key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> Option<bool> {
        let KeyRoute::Card(kind) = route_key(self.card.is_some(), keystroke) else { return None };
        let card = self.card.as_mut()?;
        match kind {
            CardKey::Close => self.card = None,
            CardKey::Send => self.submit_card(true, cx),
            CardKey::NewLine => card.field.insert_lines("\n"),
            CardKey::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    card.field.insert_lines(&text);
                }
            }
            CardKey::Field => {
                if !field::edit(&mut card.field, keystroke, cx) {
                    return Some(false);
                }
            }
        }
        cx.notify();
        Some(true)
    }

    /// The left button went up at `position`: a markdown selection with something in it shows the chip there.
    fn note_release(&mut self, position: Point<Pixels>) {
        let pressed = std::mem::take(&mut self.pressed_comments);
        if self.card.is_some() {
            return;
        }
        if !pressed.is_empty() && !self.md_selecting() {
            self.chip_at = None;
            self.open_viewing(pressed, position);
            return;
        }
        if !matches!(self.model.content, Content::Markdown(_)) || !self.md_selecting() {
            self.chip_at = None;
            return;
        }
        let origin = self.md_list.viewport_bounds().origin;
        let at = (f32::from(position.x - origin.x), f32::from(position.y - origin.y));
        self.chip_at = Some(ChipAt { at, top: self.md_list.logical_scroll_top() });
        self.chip_gen += 1;
    }

    /// Whether the markdown rows keep a column for margin markers: a comment of the file is found in the document.
    fn has_margin(&self) -> bool {
        self.placed.iter().any(|placed| matches!(placed.found, Found::At { .. }))
    }

    /// The ids of the comments whose card is open (the comments card, or the card editing one).
    fn focused_comments(&self) -> Vec<String> {
        match (&self.viewing, self.card.as_ref().and_then(|card| card.editing.clone())) {
            (_, Some(id)) => vec![id],
            (Some(viewing), None) => viewing.ids.clone(),
            (None, None) => Vec::new(),
        }
    }

    /// Show the comments card for `ids` at the window point `position`.
    fn open_viewing(&mut self, ids: Vec<String>, position: Point<Pixels>) {
        let origin = self.md_list.viewport_bounds().origin;
        let at = (f32::from(position.x - origin.x), f32::from(position.y - origin.y));
        self.viewing = Some(Viewing { ids, at, row: None, asked: Default::default(), probe: None });
        self.view_gen += 1;
        self.list_open = false;
    }

    /// A press on a margin marker: show its comments (unless a comment is being written).
    pub(crate) fn view_comments(&mut self, ids: Vec<String>, position: Point<Pixels>, cx: &mut Context<Self>) {
        cx.emit(PreviewEvent::Focused);
        if self.card.is_none() {
            self.chip_at = None;
            self.open_viewing(ids, position);
            cx.notify();
        }
    }

    /// Edit open comment `id` in the card, where the comments card was.
    pub(crate) fn start_edit(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(comment) = self.comment(id) else { return };
        let card = CommentCard::edit(comment, self.viewing.as_ref().map(|viewing| viewing.at));
        self.card = Some(card);
        self.card_gen += 1;
        self.viewing = None;
        cx.notify();
    }

    /// Close the card without saving.
    pub(crate) fn close_card(&mut self, cx: &mut Context<Self>) {
        self.card = None;
        cx.notify();
    }

    /// The active file's comment `id`.
    fn comment(&self, id: &str) -> Option<&protocol::comments::Comment> {
        self.model.comments.as_ref()?.comments.iter().find(|comment| comment.id == id)
    }

    /// Close the comments card and the list; whether one was open.
    fn close_comment_popups(&mut self) -> bool {
        let open = self.viewing.is_some() || self.list_open;
        self.viewing = None;
        self.list_open = false;
        open
    }

    /// Whether the floating comments bar shows: a markdown file with comments, no host card.
    fn comment_bar_shows(&self) -> bool {
        matches!(self.model.content, Content::Markdown(_))
            && self.model.host_card.is_none()
            && self.model.comments.as_ref().is_some_and(|file| !file.comments.is_empty())
    }

    /// The floating bar above the text size bar: the counts (a click opens the list) and, while comments wait, a copy
    /// button and Send comments (dimmed with the reason when a Send cannot go), with the amber bypass line above it.
    fn comment_bar(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let file = self.model.comments.as_ref()?;
        let label = bar_label(file.open_count(), file.sent_count(), file.resolved_count())?;
        let animate = cx.global::<SettingsStore>().settings().animate_ui && window.is_window_active();
        let blocked = self.model.send_block.clone();
        let send = label.send.then(|| {
            let enabled = blocked.is_none();
            div()
                .id("comments-send")
                .flex_none()
                .px(theme.ui(12.))
                .h(theme.ui(24.))
                .flex()
                .items_center()
                .rounded_full()
                .bg(rgb(theme.tokens.accent))
                .text_color(rgb(theme.tokens.on_accent))
                .font_weight(FontWeight::SEMIBOLD)
                .when(!enabled, |el| el.opacity(0.45))
                .when(enabled, |el| {
                    el.cursor_pointer().on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(PreviewEvent::Focused);
                        cx.emit(PreviewEvent::SendComments);
                    }))
                })
                .when_some(blocked.map(|block| block.reason()), |el, reason| {
                    el.tooltip(hover_card::tooltip(plain_card(&reason)))
                })
                .child("Send comments")
        });
        let copy = label.send.then(|| {
            let button = div()
                .id("comments-copy")
                .flex_none()
                .px(theme.ui(8.))
                .h(theme.ui(24.))
                .flex()
                .items_center()
                .rounded_full()
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme.tokens.surface)))
                .tooltip(hover_card::tooltip(plain_card("Copy comments")))
                .on_click(cx.listener(|this, _, _, cx| this.copy_comments(cx)));
            if self.comments_copied.is_some() {
                button.child("Copied")
            } else {
                let icon = svg().path(crate::assets::COPY_ICON).size(theme.ui(12.));
                button.child(icon.text_color(rgb(theme.tokens.muted)))
            }
        });
        let pill = div()
            .id("comments-bar")
            .flex()
            .items_center()
            .gap(theme.ui(10.))
            .p(theme.ui(4.))
            .pl(theme.ui(4.))
            .rounded_full()
            .bg(rgb(theme.tokens.raised))
            .border_1()
            .border_color(rgb(theme.tokens.line))
            .text_xs()
            .font_family(UI_FONT)
            .text_color(rgb(theme.tokens.text))
            .whitespace_nowrap()
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()))
            .on_mouse_down(MouseButton::Right, cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()))
            .child(
                div()
                    .id("comments-count")
                    .px(theme.ui(10.))
                    .h(theme.ui(24.))
                    .flex()
                    .items_center()
                    .gap(theme.ui(6.))
                    .rounded_full()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme.tokens.surface)))
                    .tooltip(hover_card::tooltip(plain_card("Show the comments")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.emit(PreviewEvent::Focused);
                        this.list_open = !this.list_open;
                        if this.list_open {
                            this.list_gen += 1;
                            this.viewing = None;
                        }
                        cx.notify();
                    }))
                    .child(
                        svg()
                            .path(crate::assets::COMMENT_ICON)
                            .size(theme.ui(12.))
                            .text_color(rgb(theme.tokens.accent)),
                    )
                    .child(label.count),
            )
            .children(copy)
            .children(send);
        let bypass = label.send && self.model.bypass;
        let bar = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(theme.ui(4.))
            .when(bypass, |el| {
                el.child(
                    div()
                        .px(theme.ui(8.))
                        .rounded(px(RADIUS_SMALL))
                        .bg(rgb(theme.tokens.terminal))
                        .text_xs()
                        .font_family(UI_FONT)
                        .text_color(rgb(amber(theme)))
                        .child(comment_card::BYPASS_LINE),
                )
            })
            .child(pill);
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(theme.ui(BAR_ROOM + 2.))
                .flex()
                .justify_center()
                .child(crate::theme::fade_in(bar, "comments-bar-fade", crate::theme::FadeKind::Card, animate)),
        )
    }

    /// The comments list over the body, above the bar: a row per comment (state tag, text, quote or "passage
    /// changed"; a click scrolls to its passage; an × deletes an open or resolved one) and Show resolved / Hide resolved when some are resolved.
    fn comment_list(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if !self.list_open {
            return None;
        }
        let file = self.model.comments.as_ref()?;
        let rows = list_rows(&file.comments, &self.placed, self.show_resolved);
        let resolved = file.resolved_count();
        let animate = cx.global::<SettingsStore>().settings().animate_ui && window.is_window_active();
        let label_rtl = cx.global::<SettingsStore>().settings().window.right_to_left;
        let width = theme.ui(COMMENT_LIST_WIDTH).min(self.md_list.viewport_bounds().size.width - theme.ui(20.));
        // The row's padding, gaps, state pill and × come off the text's width.
        let text_width = (f32::from(width) / theme.ui_scale - LIST_ROW_CHROME).max(0.0);
        // A host that is away takes no changes.
        let can_change = !self.model.send_block.as_ref().is_some_and(SendBlock::blocks_add);
        let items = rows.into_iter().enumerate().map(|(n, row)| {
            let ListRow { id, state, text, quote, block, deletable } = row;
            let delete = (deletable && can_change).then(|| {
                let id = id.clone();
                div()
                    .id(("comment-row-delete", n))
                    .flex_none()
                    .mt(theme.ui(2.))
                    .size(theme.ui(16.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(RADIUS_SMALL))
                    .cursor_pointer()
                    // Red like the file tabs' close button.
                    .hover(|style| style.bg(rgba((theme.tokens.danger << 8) | 0x24)))
                    .tooltip(hover_card::tooltip(plain_card("Delete comment")))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        // Not a click on the row, which goes to the passage.
                        cx.stop_propagation();
                        cx.emit(PreviewEvent::DeleteComment(id.clone()));
                    }))
                    .child(
                        svg().path(CLOSE_ICON).size(theme.ui(10.)).text_color(rgba((theme.tokens.danger << 8) | 0xc7)),
                    )
            });
            let place = match block {
                Some(_) => div().child(bidi_label(&format!("“{}”", comment_card::one_line(&quote)), label_rtl)),
                None => div().italic().child(PASSAGE_CHANGED),
            };
            div()
                .id(("comment-row", n))
                .flex()
                .items_start()
                .gap(theme.ui(10.))
                .px(theme.ui(12.))
                .py(theme.ui(8.))
                .when(block.is_some(), |el| {
                    el.cursor_pointer().hover(|style| style.bg(rgb(theme.tokens.surface))).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(block) = block {
                                this.go_to_comment(block, id.clone(), cx);
                            }
                        },
                    ))
                })
                .child(state_pill(state, theme).mt(theme.ui(2.)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(bidi_label(
                            &comment_card::fit_rtl(&comment_card::one_line(&text), text_width, theme.ui_scale),
                            label_rtl,
                        )))
                        .child(place.text_xs().text_color(rgb(theme.tokens.muted)).truncate()),
                )
                .children(delete)
        });
        let can_delete = !file.deletable_ids().is_empty() && can_change;
        let delete_all = can_delete.then(|| {
            div()
                .id("comments-delete-all")
                .mt(theme.ui(4.))
                .px(theme.ui(9.))
                .h(theme.ui(22.))
                .flex()
                .items_center()
                .rounded(px(RADIUS_SMALL))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.tokens.danger))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme.tokens.surface)))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PreviewEvent::DeleteAllComments)))
                .child("Delete all")
        });
        let toggle = (resolved > 0).then(|| {
            let label =
                if self.show_resolved { "Hide resolved".to_string() } else { format!("Show resolved ({resolved})") };
            div()
                .id("comments-show-resolved")
                .mt(theme.ui(4.))
                .px(theme.ui(9.))
                .h(theme.ui(22.))
                .flex()
                .items_center()
                .self_start()
                .rounded(px(RADIUS_SMALL))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme.tokens.surface)))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_resolved = !this.show_resolved;
                    cx.notify();
                }))
                .child(label)
        });
        let list = div()
            .id(("comments-list", self.list_gen))
            .w(width)
            .max_h(theme.ui(320.))
            .overflow_y_scroll()
            .py(theme.ui(6.))
            .flex()
            .flex_col()
            .rounded(px(RADIUS))
            .bg(rgb(theme.tokens.raised))
            .border_1()
            .border_color(rgb(theme.tokens.line))
            .font_family(UI_FONT)
            .text_sm()
            .text_color(rgb(theme.tokens.text))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    cx.emit(PreviewEvent::Focused);
                }),
            )
            .on_mouse_down(MouseButton::Right, cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()))
            .children(items)
            .when(toggle.is_some() || delete_all.is_some(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(theme.ui(12.))
                        .children(toggle)
                        .child(div().flex_1())
                        .children(delete_all),
                )
            });
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(theme.ui(BAR_ROOM + COMMENT_BAR_ROOM + 6.))
                .flex()
                .justify_center()
                .child(crate::theme::fade_in(
                    list,
                    ("comments-list-fade", self.list_gen),
                    crate::theme::FadeKind::Card,
                    animate,
                )),
        )
    }

    /// Scroll the document so the row of `block` is at the top, and close the list.
    fn scroll_to_block(&mut self, block: usize, cx: &mut Context<Self>) {
        let Some(row) = self.md_doc.as_ref().and_then(|doc| row_of_block(doc, block)) else { return };
        self.md_list.scroll_to(ListOffset { item_ix: row, offset_in_item: px(0.) });
        self.list_open = false;
        cx.notify();
    }

    /// A list row was clicked: scroll comment `id`'s `block` to the top and open its comments card under the block's
    /// first line (unless a comment is being written).
    fn go_to_comment(&mut self, block: usize, id: String, cx: &mut Context<Self>) {
        let row = self.md_doc.as_ref().and_then(|doc| row_of_block(doc, block));
        self.scroll_to_block(block, cx);
        if self.card.is_none() && row.is_some() {
            self.chip_at = None;
            let probe = self.placed.iter().find(|placed| placed.id == id).and_then(|placed| match &placed.found {
                Found::At { block, range } => {
                    Some(Rc::new(PassageProbe { block: *block, range: range.clone(), found: Default::default() }))
                }
                Found::Lost => None,
            });
            self.viewing = Some(Viewing { ids: vec![id], at: (0.0, 0.0), row, asked: Default::default(), probe });
            self.view_gen += 1;
        }
    }

    /// Whether the markdown body is drawn right to left (mirrored).
    fn md_mirror(&self, cx: &App) -> bool {
        let Content::Markdown(doc) = &self.model.content else { return false };
        doc_rtl(cx.global::<SettingsStore>().settings().window.right_to_left, doc.rtl, self.flipped)
    }

    /// The comment card, or the chip under a released selection (hidden once the list scrolled), over the markdown
    /// body.
    fn comment_overlay(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let bounds = self.md_list.viewport_bounds();
        let area = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let settings = cx.global::<SettingsStore>().settings();
        let animate = settings.animate_ui && window.is_window_active();
        if let Some(card) = &self.card {
            let look = CardLook {
                place: comment_card::card_place(card.at, area, theme.ui_scale),
                buttons: card_buttons(card.field.text(), self.model.send_block.as_ref()),
                bypass: self.model.bypass,
                focused: self.focus_handle.is_focused(window),
                right_to_left: settings.window.right_to_left,
                generation: self.card_gen,
                animate,
            };
            return Some(comment_card::card(card, look, theme, cx));
        }
        if let Some(viewing) = &self.viewing {
            let comments: Vec<&protocol::comments::Comment> =
                viewing.ids.iter().filter_map(|id| self.comment(id)).collect();
            if comments.is_empty() {
                return None;
            }
            let at = match viewing.row {
                None => viewing.at,
                // The row scrolled to the top is laid out in this frame; until then there is nothing to line up with.
                Some(row) => {
                    match (self.md_list.bounds_for_item(row), viewing.probe.as_ref().and_then(|p| p.found.get())) {
                        // Under the passage, from where it starts, once its text was drawn.
                        (Some(_), Some((x, bottom))) => comment_card::under_passage(
                            f32::from(x - bounds.origin.x),
                            f32::from(bottom - bounds.origin.y),
                            area.0,
                            theme.ui_scale,
                        ),
                        (None, _) | (_, None) if !viewing.asked.replace(true) => {
                            window.request_animation_frame();
                            return None;
                        }
                        // A passage drawn a character at a time (right to left) is not measured: under its row.
                        (Some(row), None) => comment_card::list_card_at(
                            area.0,
                            preview_markdown::MAX_WIDTH,
                            16.0,
                            f32::from(row.bottom() - bounds.origin.y),
                            theme.ui_scale,
                            self.md_mirror(cx),
                        ),
                        (None, _) => return None,
                    }
                }
            };
            let look = ThreadLook {
                place: comment_card::card_place(Some(at), area, theme.ui_scale),
                can_change: !self.model.send_block.as_ref().is_some_and(SendBlock::blocks_add),
                right_to_left: settings.window.right_to_left,
                generation: self.view_gen,
                animate,
            };
            return Some(comment_card::thread(&comments, look, theme, cx));
        }
        let top = self.md_list.logical_scroll_top();
        let chip = self
            .chip_at
            .filter(|chip| (chip.top.item_ix, chip.top.offset_in_item) == (top.item_ix, top.offset_in_item))?;
        if !chip_shows(true, self.md_selection, self.dragging, false) {
            return None;
        }
        let key = shortcuts::current("addComment", &settings.shortcuts, Platform::current());
        let origin = comment_card::chip_place(chip.at, area, theme.ui_scale);
        Some(comment_card::chip(origin, key.as_deref(), self.chip_gen, animate, theme, cx))
    }

    /// A press or drag on the text of markdown block `block`, at byte `offset` of it.
    pub(crate) fn md_gesture(&mut self, block: usize, offset: usize, gesture: Gesture, cx: &mut Context<Self>) {
        let Content::Markdown(doc) = &self.model.content else { return };
        let Some(text) = doc.blocks.get(block).map(|b| b.text.as_str()) else { return };
        let mut offset = offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        match gesture {
            Gesture::Press { shift, clicks } => {
                let selection =
                    preview_markdown::press_selection(self.md_selection, block, offset, shift, clicks, text);
                let unit = Unit::of(clicks);
                let origin = if unit == Unit::Char { selection.anchor..selection.anchor } else { selection.range() };
                self.md_press = Some((unit, origin));
                self.pressed_comments = if shift || clicks != 1 {
                    Vec::new()
                } else {
                    app_core::comments::highlights(&self.placed, block)
                        .into_iter()
                        .filter(|(range, _, _)| range.start <= offset && offset < range.end)
                        .map(|(_, _, id)| id.to_string())
                        .collect()
                };
                self.md_selection = Some(selection);
                self.selection = None;
                self.dragging = true;
                self.pressed_text = true;
            }
            Gesture::Drag => {
                // A selection never leaves its block: another block's text does not move it.
                let (Some(selection), Some((unit, origin))) = (self.md_selection.as_mut(), self.md_press.as_ref())
                else {
                    return;
                };
                if !self.dragging || selection.block != block {
                    return;
                }
                let next = drag_selection(*unit, origin, block, offset, text);
                if next == *selection {
                    return;
                }
                *selection = next;
            }
        }
        cx.notify();
    }

    /// A press or drag on line `line` of a text file, at byte `shown` of the displayed line.
    fn text_gesture(&mut self, line: usize, shown: usize, gesture: Gesture, cx: &mut Context<Self>) {
        let Content::Text { doc, .. } = &self.model.content else { return };
        let at = (line, doc.raw_offset(line, shown));
        match gesture {
            Gesture::Press { shift, .. } => {
                let anchor = self.selection.filter(|_| shift).map_or(at, |s| s.anchor);
                self.selection = Some(TextSelection { anchor, head: at });
                self.md_selection = None;
                self.dragging = true;
                self.pressed_text = true;
            }
            Gesture::Drag => match self.selection.as_mut() {
                Some(selection) if self.dragging && selection.head != at => selection.head = at,
                _ => return,
            },
        }
        cx.notify();
    }

    /// A left press reached the root view: unless it was on text (or extends with Shift) it clears the selection.
    fn press_elsewhere(&mut self, shift: bool, cx: &mut Context<Self>) {
        if self.close_comment_popups() {
            cx.notify();
        }
        let on_text = std::mem::take(&mut self.pressed_text);
        if !on_text && !shift && (self.selection.is_some() || self.md_selection.is_some()) {
            self.selection = None;
            self.md_selection = None;
            cx.notify();
        }
    }

    /// The button went up: the drag and its scroll loop end.
    fn end_drag(&mut self) {
        self.dragging = false;
        self.auto_scroll = None;
        self.release_bar();
    }

    /// Which scrolling view the body shows, if any.
    fn bar_target(&self) -> Option<BarTarget> {
        match &self.model.content {
            Content::Markdown(_) => Some(BarTarget::Markdown),
            Content::Text { .. } => Some(BarTarget::Text),
            Content::NoFiles if !self.model.closed.is_empty() => Some(BarTarget::Closed),
            Content::Pdf { .. } => Some(BarTarget::Pdf),
            _ => None,
        }
    }

    /// How far the body's scrolling view is scrolled, once it has been laid out.
    fn bar_extent(&self) -> Option<Extent> {
        match self.bar_target()? {
            BarTarget::Markdown => Extent::of_list(&self.md_list),
            BarTarget::Text => Extent::of(&self.scroll),
            BarTarget::Closed => Extent::of_handle(&self.closed_scroll, false),
            BarTarget::Pdf => Extent::of_handle(&self.pdf.scroll, true),
        }
        .map(|extent| Extent { shared_corner: false, ..extent })
    }

    /// The scrollbars of the body's scrolling view (the ones that have something to scroll). `Markdown` and `Closed`
    /// only get a vertical one; the text and PDF bodies also a horizontal one, below the view in the room kept for the
    /// bars.
    fn bar_elements(&self, window: &mut Window, theme: &Theme, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let Some(extent) = self.bar_extent() else { return Vec::new() };
        self.bars.see(extent.offset);
        let animate = cx.global::<SettingsStore>().settings().animate_ui && window.is_window_active();
        let level = if animate || self.bars.grab.is_some() { self.bars.level() } else { 0.0 };
        if animate && level > 0.0 {
            window.request_animation_frame();
        }
        let color = git_scrollbar::thumb_color(theme, level);
        let (vertical, horizontal) = extent.thumbs(theme.ui_scale);
        let corner = f32::from(theme.ui(git_scrollbar::WIDTH));
        let mut bars = Vec::new();
        if let Some(thumb) = vertical {
            bars.push(
                div()
                    .id("preview-bar-v")
                    .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                        this.wheel_on_bar(event, window, cx);
                        cx.stop_propagation();
                    }))
                    .absolute()
                    .top_0()
                    .right_0()
                    .w(px(corner))
                    .h(px(extent.viewport.1))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.press_bar(Bar::Vertical, event.position, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(git_scrollbar::thumb_div(Bar::Vertical, thumb, color, theme))
                    .into_any_element(),
            );
        }
        if let Some(thumb) = horizontal {
            bars.push(
                div()
                    .id("preview-bar-h")
                    .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                        this.wheel_on_bar(event, window, cx);
                        cx.stop_propagation();
                    }))
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .h(px(corner))
                    .w(px(extent.viewport.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.press_bar(Bar::Horizontal, event.position, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(git_scrollbar::thumb_div(Bar::Horizontal, thumb, color, theme))
                    .into_any_element(),
            );
        }
        bars
    }

    /// A press on a scrollbar: grab its thumb, or move the thumb under the pointer when the press is on the track.
    fn press_bar(&mut self, bar: Bar, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(extent) = self.bar_extent() else { return };
        let (vertical, horizontal) = extent.thumbs(theme(cx).ui_scale);
        let (thumb, along) = match bar {
            Bar::Vertical => (vertical, f32::from(position.y - extent.bounds.origin.y)),
            Bar::Horizontal => (horizontal, f32::from(position.x - extent.bounds.origin.x)),
        };
        let Some(thumb) = thumb else { return };
        let on_thumb = along >= thumb.top && along <= thumb.top + thumb.len;
        self.bars.grab = Some((bar, if on_thumb { along - thumb.top } else { thumb.len / 2.0 }));
        if self.bar_target() == Some(BarTarget::Markdown) {
            // The list's height may grow while rows are measured; the thumb keeps its scale during the drag.
            self.md_list.scrollbar_drag_started();
        }
        self.drag_bar(position, cx);
    }

    /// Scroll so the grabbed thumb follows the pointer.
    fn drag_bar(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((bar, grab)) = self.bars.grab else { return };
        let Some(extent) = self.bar_extent() else { return };
        let scale = theme(cx).ui_scale;
        let (vertical, horizontal) = extent.thumbs(scale);
        let (thumb, along) = match bar {
            Bar::Vertical => (vertical, f32::from(position.y - extent.bounds.origin.y)),
            Bar::Horizontal => (horizontal, f32::from(position.x - extent.bounds.origin.x)),
        };
        let Some(thumb) = thumb else { return };
        let offset = px(-extent.offset_for(bar, along - grab, thumb.len, scale));
        match self.bar_target() {
            // Rows measured during the drag can make the document taller than the list's frozen height, so a thumb
            // dragged to the end of the track goes to the real end.
            Some(BarTarget::Markdown) if -f32::from(offset) >= extent.contents.1 - extent.viewport.1 - 1.0 => {
                self.md_list.scroll_to_end()
            }
            Some(BarTarget::Markdown) => self.md_list.set_offset_from_scrollbar(point(px(0.), offset)),
            Some(BarTarget::Text) => {
                let handle = self.scroll.0.borrow().base_handle.clone();
                let current = handle.offset();
                handle.set_offset(match bar {
                    Bar::Vertical => point(current.x, offset),
                    Bar::Horizontal => point(offset, current.y),
                });
            }
            Some(BarTarget::Closed) => {
                let current = self.closed_scroll.offset();
                self.closed_scroll.set_offset(point(current.x, offset));
            }
            Some(BarTarget::Pdf) => {
                let current = self.pdf.scroll.offset();
                self.pdf.scroll.set_offset(match bar {
                    Bar::Vertical => point(current.x, offset),
                    Bar::Horizontal => point(offset, current.y),
                });
            }
            None => {}
        }
        cx.notify();
    }

    /// A wheel over a scrollbar scrolls the view it belongs to, as over the view itself.
    fn wheel_on_bar(&mut self, event: &ScrollWheelEvent, window: &Window, cx: &mut Context<Self>) {
        let Some(extent) = self.bar_extent() else { return };
        let delta = event.delta.pixel_delta(window.line_height());
        let clamp = |offset: f32, viewport: f32, contents: f32| offset.clamp(-(contents - viewport).max(0.0), 0.0);
        match self.bar_target() {
            Some(BarTarget::Markdown) => self.md_list.scroll_by(-delta.y),
            Some(BarTarget::Text) => {
                let handle = self.scroll.0.borrow().base_handle.clone();
                let current = handle.offset();
                handle.set_offset(point(
                    px(clamp(f32::from(current.x + delta.x), extent.viewport.0, extent.contents.0)),
                    px(clamp(f32::from(current.y + delta.y), extent.viewport.1, extent.contents.1)),
                ));
            }
            Some(BarTarget::Closed) => {
                let current = self.closed_scroll.offset();
                let y = clamp(f32::from(current.y + delta.y), extent.viewport.1, extent.contents.1);
                self.closed_scroll.set_offset(point(current.x, px(y)));
            }
            Some(BarTarget::Pdf) => {
                let current = self.pdf.scroll.offset();
                self.pdf.scroll.set_offset(point(
                    px(clamp(f32::from(current.x + delta.x), extent.viewport.0, extent.contents.0)),
                    px(clamp(f32::from(current.y + delta.y), extent.viewport.1, extent.contents.1)),
                ));
            }
            None => {}
        }
        cx.notify();
    }

    /// The thumb is let go.
    fn release_bar(&mut self) {
        if self.bars.grab.take().is_some() {
            self.md_list.scrollbar_drag_ended();
        }
    }

    /// The top and bottom of the body's scrolling list in the window, when it shows text that can be selected.
    fn body_edges(&self) -> Option<(f32, f32)> {
        let bounds = match &self.model.content {
            Content::Markdown(_) => self.md_list.viewport_bounds(),
            Content::Text { .. } => self.scroll.0.borrow().base_handle.bounds(),
            _ => return None,
        };
        Some((f32::from(bounds.top()), f32::from(bounds.bottom())))
    }

    /// The pointer moved over the pane: while a selection drag holds it in an edge zone of the body, scroll.
    fn pointer_moved(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.bars.grab.is_some() {
            if event.pressed_button == Some(MouseButton::Left) {
                self.drag_bar(event.position, cx);
            } else {
                self.release_bar();
                cx.notify();
            }
            return;
        }
        if !self.dragging {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            // The release happened where this pane did not see it.
            self.dragging = false;
            self.auto_scroll = None;
            return;
        }
        let Some((top, bottom)) = self.body_edges() else { return };
        if self.auto_scroll.is_none() && auto_scroll_step(f32::from(event.position.y), top, bottom) != 0.0 {
            self.auto_scroll = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(AUTO_SCROLL_TICK).await;
                    let go = this.update_in(cx, |this, window, cx| this.auto_scroll_tick(window, cx)).unwrap_or(false);
                    if !go {
                        break;
                    }
                }
                this.update(cx, |this, _| this.auto_scroll = None).ok();
            }));
        }
    }

    /// One step of the drag scroll; `false` ends the loop (button up, window inactive or the pointer left the zone).
    fn auto_scroll_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.dragging || !window.is_window_active() {
            self.dragging = false;
            return false;
        }
        // Nothing changing (the end of the list) draws nothing either, so this only ends the loop: the next pointer
        // move over a visible pane starts it again.
        if pane_hidden(self.drawn.elapsed()) {
            return false;
        }
        let Some((top, bottom)) = self.body_edges() else { return false };
        let step = auto_scroll_step(f32::from(window.mouse_position().y), top, bottom);
        if step == 0.0 {
            return false;
        }
        let changed = match &self.model.content {
            Content::Markdown(doc) => {
                let (top, head) = (self.md_list.logical_scroll_top(), self.md_selection.map(|s| s.head));
                let place = |o: ListOffset| (o.item_ix, f32::from(o.offset_in_item));
                self.md_list.scroll_by(px(step));
                if let Some(selection) = self.md_selection.as_mut() {
                    let length = doc.blocks.get(selection.block).map_or(0, |b| b.text.len());
                    selection.head = if step < 0.0 { 0 } else { length };
                }
                place(top) != place(self.md_list.logical_scroll_top()) || head != self.md_selection.map(|s| s.head)
            }
            Content::Text { doc, .. } => {
                let handle = self.scroll.0.borrow().base_handle.clone();
                let (offset, max) = (handle.offset(), handle.max_offset());
                let moved = (f32::from(offset.y) - step).clamp(-f32::from(max.y), 0.0);
                handle.set_offset(point(offset.x, px(moved)));
                let row = Self::metrics(window, cx).row_height;
                let last = doc.line_count().saturating_sub(1);
                let first_in_view = ((-moved / row) as usize).min(last);
                let last_in_view = (((-moved + f32::from(handle.bounds().size.height)) / row) as usize).min(last);
                let head = self.selection.map(|s| s.head);
                if let Some(selection) = self.selection.as_mut() {
                    selection.head =
                        if step < 0.0 { (first_in_view, 0) } else { (last_in_view, doc.line_len(last_in_view)) };
                }
                moved != f32::from(offset.y) || head != self.selection.map(|s| s.head)
            }
            _ => return false,
        };
        if changed {
            cx.notify();
        }
        true
    }

    /// The active image's natural size.
    fn natural(&self) -> Option<(f32, f32)> {
        match &self.model.content {
            Content::Image { natural, .. } => Some(*natural),
            _ => None,
        }
    }

    /// The image body's size in px.
    fn viewport_size(&self) -> (f32, f32) {
        (f32::from(self.viewport.size.width), f32::from(self.viewport.size.height))
    }

    /// A window position as a point in the image body.
    fn in_body(&self, position: Point<Pixels>) -> (f32, f32) {
        (f32::from(position.x - self.viewport.origin.x), f32::from(position.y - self.viewport.origin.y))
    }

    /// Changes the zoom with `change` (given the natural and viewport sizes) and redraws.
    fn change_zoom(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Zoom, (f32, f32), (f32, f32))) {
        let (Some(natural), viewport) = (self.natural(), self.viewport_size()) else { return };
        if let Some(zoom) = self.zoom.as_mut() {
            change(zoom, natural, viewport);
            cx.notify();
        }
    }

    /// Zooms by `factor` around the center of the body (the zoom bar's buttons).
    fn zoom_center(&mut self, factor: f32, cx: &mut Context<Self>) {
        let (width, height) = self.viewport_size();
        self.change_zoom(cx, |zoom, natural, viewport| {
            zoom.zoom_at(factor, (width / 2.0, height / 2.0), natural, viewport)
        });
    }

    /// Places the image for the current content: first Fit, then adapted to the body's size.
    fn sync_zoom(&mut self) {
        let (Some(natural), viewport) = (self.natural(), self.viewport_size()) else { return };
        if viewport.0 <= 0.0 || viewport.1 <= 0.0 {
            return;
        }
        match self.zoom.as_mut() {
            Some(zoom) => zoom.relayout(natural, viewport),
            None => self.zoom = Some(Zoom::fit(natural, viewport)),
        }
    }

    /// One button of the zoom bar.
    fn zoom_button(
        &self,
        id: &'static str,
        label: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .px(theme.ui(8.))
            .h(theme.ui(22.))
            .flex()
            .items_center()
            .rounded(px(RADIUS_SMALL))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme.tokens.surface)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    cx.emit(PreviewEvent::Focused);
                    action(this, cx);
                    cx.stop_propagation();
                }),
            )
            .child(label)
    }

    /// The image with its zoom bar and, while part of it is out of view, the small map.
    fn image_body(
        &self,
        image: &Arc<gpui::Image>,
        natural: (f32, f32),
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let zoom = self.zoom;
        let view = cx.entity();
        let minimap = zoom.and_then(|zoom| zoom.minimap(natural, self.viewport_size()));
        let bar = div().absolute().left_0().right_0().bottom(theme.ui(12.)).flex().justify_center().child(
            div()
                .flex()
                .items_center()
                .gap(theme.ui(2.))
                .p(theme.ui(3.))
                .rounded(px(RADIUS_SMALL))
                .bg(rgb(theme.tokens.raised))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .text_xs()
                .font_family(UI_FONT)
                .text_color(rgb(theme.tokens.text))
                .child(self.zoom_button("zoom-out", "−", theme, cx, |this, cx| this.zoom_center(1.0 / STEP, cx)))
                .child(
                    div()
                        .min_w(theme.ui(40.))
                        .flex()
                        .justify_center()
                        .child(zoom.map(|zoom| zoom_label(&zoom)).unwrap_or_default()),
                )
                .child(self.zoom_button("zoom-in", "+", theme, cx, |this, cx| this.zoom_center(STEP, cx)))
                .child(self.zoom_button("zoom-fit", "Fit", theme, cx, |this, cx| {
                    this.change_zoom(cx, |zoom, natural, viewport| *zoom = Zoom::fit(natural, viewport));
                }))
                .child(self.zoom_button("zoom-100", "100%", theme, cx, |this, cx| {
                    let scale = this.zoom.map_or(1.0, |zoom| zoom.scale);
                    this.zoom_center(1.0 / scale, cx);
                })),
        );
        let map = minimap.map(|[x, y, w, h]| {
            let (box_width, box_height) = map_box(natural, f32::from(theme.ui(MAP_SIZE)));
            let (width, height) = (px(box_width), px(box_height));
            div()
                .absolute()
                .right(theme.ui(12.))
                .bottom(theme.ui(12.))
                .w(width)
                .h(height)
                .bg(rgb(theme.tokens.raised))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _: &MouseDownEvent, _, cx| {
                        cx.emit(PreviewEvent::Focused);
                        cx.stop_propagation();
                    }),
                )
                .child(img(image.clone()).absolute().size_full().object_fit(ObjectFit::Contain))
                .child(
                    div()
                        .absolute()
                        .left(width * x)
                        .top(height * y)
                        .w(width * w)
                        .h(height * h)
                        .border_2()
                        .border_color(rgb(theme.tokens.accent)),
                )
        });
        div()
            .id("preview-image")
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        view.update(cx, |this, cx| {
                            let resized = (this.viewport.size.width - bounds.size.width).abs() > px(0.5)
                                || (this.viewport.size.height - bounds.size.height).abs() > px(0.5);
                            this.viewport = bounds;
                            if resized {
                                cx.notify();
                            }
                        })
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(zoom.map(|zoom| {
                img(image.clone())
                    .object_fit(ObjectFit::Fill)
                    .absolute()
                    .left(px(zoom.origin.0))
                    .top(px(zoom.origin.1))
                    .w(px(natural.0 * zoom.scale))
                    .h(px(natural.1 * zoom.scale))
            }))
            .child(bar)
            .children(map)
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                let pointer = this.in_body(event.position);
                let delta = event.delta;
                if event.modifiers.secondary() {
                    let factor = wheel_zoom_factor(delta);
                    this.change_zoom(cx, |zoom, natural, viewport| zoom.zoom_at(factor, pointer, natural, viewport));
                } else {
                    let pan = wheel_pan(delta);
                    this.change_zoom(cx, |zoom, natural, viewport| zoom.pan(pan, natural, viewport));
                }
                cx.stop_propagation();
            }))
            .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                let pointer = this.in_body(event.position);
                let factor = 1.0 + event.delta;
                this.change_zoom(cx, |zoom, natural, viewport| zoom.zoom_at(factor, pointer, natural, viewport));
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.emit(PreviewEvent::Focused);
                    if event.click_count == 2 {
                        let pointer = this.in_body(event.position);
                        this.panning = None;
                        this.change_zoom(cx, |zoom, natural, viewport| zoom.toggle(pointer, natural, viewport));
                    } else {
                        this.panning = Some(event.position);
                    }
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                let Some(last) = this.panning else { return };
                if event.pressed_button != Some(MouseButton::Left) {
                    this.panning = None;
                    return;
                }
                let delta = point(event.position.x - last.x, event.position.y - last.y);
                this.panning = Some(event.position);
                let pan = (f32::from(delta.x), f32::from(delta.y));
                this.change_zoom(cx, |zoom, natural, viewport| zoom.pan(pan, natural, viewport));
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| this.panning = None))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| this.panning = None))
            .into_any_element()
    }

    fn active_tab(&self) -> Option<&PreviewTab> {
        let id = self.model.active.as_ref()?;
        self.model.tabs.iter().find(|tab| &tab.id == id)
    }

    fn metrics(window: &Window, cx: &App) -> Metrics {
        let font = cx.global::<SettingsStore>().settings().terminal_font.clone();
        let family = installed_family(font.family.as_deref(), installed_families(cx)).to_string();
        let face = pane_font(Some(&family));
        let text_system = window.text_system();
        let id = text_system.resolve_font(&face);
        let cell_width =
            text_system.advance(id, px(font.size), 'm').map_or(font.size * 0.6, |advance| f32::from(advance.width));
        let scale = Self::text_scale(cx);
        Metrics {
            family: family.into(),
            size: font.size * scale,
            row_height: (font.size * scale * font.line_height).round(),
            cell_width: cell_width * scale,
        }
    }

    /// The text size setting as a factor (1.0 at 100 %).
    fn text_scale(cx: &App) -> f32 {
        f32::from(cx.global::<SettingsStore>().settings().preview.text_size) / 100.0
    }

    /// The theme with its UI scale multiplied by the text size: what markdown is drawn and measured with.
    fn scaled_theme(cx: &App) -> Theme {
        let mut scaled = theme(cx).clone();
        scaled.ui_scale *= Self::text_scale(cx);
        scaled
    }

    /// Steps the text size `steps` times (positive = larger) and saves it.
    fn step_text_size(&mut self, steps: i32, cx: &mut Context<Self>) {
        let mut size = cx.global::<SettingsStore>().settings().preview.text_size;
        for _ in 0..steps.unsigned_abs() {
            size = text_size_step(size, steps > 0);
        }
        self.set_text_size(size, cx);
    }

    /// Saves the text size (only that key).
    fn set_text_size(&mut self, size: u16, cx: &mut Context<Self>) {
        SettingsStore::update(cx, |settings| settings.preview.text_size = size);
        cx.notify();
    }

    /// The text size bar: smaller, the percent (click resets), larger.
    fn text_size_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let size = cx.global::<SettingsStore>().settings().preview.text_size;
        let reset = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            cx.emit(PreviewEvent::Focused);
            this.set_text_size(TEXT_SIZE_DEFAULT, cx);
            cx.stop_propagation();
        });
        div().absolute().left_0().right_0().bottom(theme.ui(12.)).flex().justify_center().child(
            div()
                .flex()
                .items_center()
                .gap(theme.ui(2.))
                .p(theme.ui(3.))
                .rounded(px(RADIUS_SMALL))
                .bg(rgb(theme.tokens.raised))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .text_xs()
                .font_family(UI_FONT)
                .text_color(rgb(theme.tokens.text))
                .child(
                    self.zoom_button("text-smaller", "−", theme, cx, |this, cx| this.step_text_size(-1, cx))
                        .tooltip(hover_card::tooltip(plain_card("Smaller text"))),
                )
                .child(
                    div()
                        .id("text-reset")
                        .min_w(theme.ui(40.))
                        .flex()
                        .justify_center()
                        .h(theme.ui(22.))
                        .items_center()
                        .rounded(px(RADIUS_SMALL))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme.tokens.surface)))
                        .tooltip(hover_card::tooltip(plain_card("Reset text size")))
                        .on_mouse_down(MouseButton::Left, reset)
                        .child(format!("{size}%")),
                )
                .child(
                    self.zoom_button("text-larger", "+", theme, cx, |this, cx| this.step_text_size(1, cx))
                        .tooltip(hover_card::tooltip(plain_card("Larger text"))),
                ),
        )
    }

    /// Catches Ctrl+wheel over the document before the list scrolls and steps the text size (a PDF: zooms around the
    /// pointer). It asks `should_handle_scroll`, not `is_hovered`: holding Ctrl is keyboard input, and `is_hovered` is
    /// false after any.
    fn text_size_wheel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                let view = view.clone();
                window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                    if phase != gpui::DispatchPhase::Capture
                        || !event.modifiers.secondary()
                        || !hitbox.should_handle_scroll(window)
                    {
                        return;
                    }
                    view.update(cx, |this, cx| {
                        let steps = wheel_text_steps(&mut this.wheel_acc, event.delta);
                        if steps == 0 {
                            return;
                        }
                        if matches!(this.model.content, Content::Pdf { .. }) {
                            let origin = this.pdf.scroll.bounds().origin;
                            let at = (f32::from(event.position.x - origin.x), f32::from(event.position.y - origin.y));
                            this.zoom_pdf(steps, Some(at), cx);
                        } else {
                            this.step_text_size(steps, cx);
                        }
                    });
                    cx.stop_propagation();
                });
            },
        )
        // Pinned to the corner: an absolute element without an inset sits where the flow would put it, below the body.
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    fn header(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let label_rtl = cx.global::<SettingsStore>().settings().window.right_to_left;
        let leaf = self.leaf;
        let holding = self.model.holding;
        let (title, tag) = header_text(holding, &self.model.title);
        // The part of the label before the title: drawn as text, while the title goes through `bidi_label`.
        let prefix = title.strip_suffix(self.model.title.as_str()).unwrap_or("").trim_end().to_string();
        let has_title = !self.model.title.is_empty();
        let can_open = self.model.can_open;
        let can_flip = matches!(self.model.content, Content::Markdown(_))
            && cx.global::<SettingsStore>().settings().window.right_to_left;
        let flipped = self.flipped;
        let icon_button = |id: &'static str, path: &'static str, color: u32| {
            div()
                .id(id)
                .flex_none()
                .size(theme.ui(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(RADIUS_SMALL))
                .child(svg().path(path).size(theme.ui(14.)).text_color(rgb(color)))
        };
        div()
            .id("preview-header")
            .on_drag(
                DraggedPane { leaf, title: title.clone() },
                |dragged: &DraggedPane, _offset, _window, cx: &mut App| cx.new(|_| dragged.clone()),
            )
            .flex_none()
            .h(theme.ui(28.))
            .mb(theme.ui(4.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(RADIUS_SMALL))
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .bg(rgb(theme.tokens.raised))
            .text_color(rgb(theme.tokens.text))
            .child(svg().path(EYE_ICON).flex_none().size(theme.ui(14.)).text_color(rgb(theme.tokens.muted)))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .truncate()
                    .when(!prefix.is_empty(), |label| {
                        label.child(div().flex_none().when(has_title, |d| d.mr(theme.ui(4.))).child(prefix))
                    })
                    .child(bidi_label(&self.model.title, label_rtl)),
            )
            .child(
                div()
                    .flex_none()
                    .px(theme.ui(8.))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(theme.tokens.line))
                    .text_color(rgb(theme.tokens.muted))
                    .font_weight(FontWeight::NORMAL)
                    .child(tag),
            )
            .child(div().flex_1())
            .when(can_flip, |header| {
                header.child(
                    icon_button(
                        "preview-flip",
                        DIRECTION_ICON,
                        if flipped { theme.tokens.accent } else { theme.tokens.muted },
                    )
                    .when(flipped, |button| {
                        button.bg(rgb(theme.tokens.raised)).border_1().border_color(rgb(theme.tokens.accent))
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme.tokens.surface)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.flipped = !this.flipped;
                        cx.notify();
                    }))
                    .tooltip(hover_card::tooltip(plain_card("Flip text direction"))),
                )
            })
            .child(
                icon_button("preview-open", OPEN_EXTERNAL_ICON, theme.tokens.muted)
                    .when(!can_open, |button| button.opacity(0.4))
                    .when(can_open, |button| {
                        button
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme.tokens.surface)))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(PreviewEvent::OpenExternal)))
                    })
                    .tooltip(hover_card::tooltip(plain_card("Open in system viewer"))),
            )
            .child(
                icon_button("preview-close", CLOSE_ICON, theme.tokens.muted)
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme.tokens.surface)))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PreviewEvent::Close))),
            )
    }

    /// Which tabs fit the row beside the `All files` button.
    fn tab_fit(&self, theme: &Theme) -> TabFit {
        let active_index = self.model.active.as_ref().and_then(|id| self.model.tabs.iter().position(|t| &t.id == id));
        fit_tabs(
            self.model.tabs.len(),
            active_index,
            self.row_width,
            f32::from(theme.ui(TAB_WIDTH)),
            f32::from(theme.ui(ALL_FILES_WIDTH)),
        )
    }

    fn tab_row(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let label_rtl = cx.global::<SettingsStore>().settings().window.right_to_left;
        let fit = self.tab_fit(theme);
        let view = cx.entity();
        let tabs = fit.shown.iter().filter_map(|&index| self.model.tabs.get(index).map(|tab| (index, tab)));
        // Only the active file's comments are known: its tab counts the open and sent ones.
        let waiting = self.model.comments.as_ref().map_or(0, |file| file.open_count() + file.sent_count());
        div()
            .relative()
            .flex_none()
            .h(theme.ui(28.))
            .mb(theme.ui(4.))
            .flex()
            .items_center()
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let width = f32::from(bounds.size.width);
                        view.update(cx, |this, cx| {
                            if (this.row_width - width).abs() > 0.5 {
                                this.row_width = width;
                                cx.notify();
                            }
                        })
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(tabs.map(|(_, tab)| {
                let active = self.model.active.as_deref() == Some(tab.id.as_str());
                let group = SharedString::from(format!("preview-tab-{}", tab.id));
                let (activate, remove, menu) = (tab.id.clone(), tab.id.clone(), tab.id.clone());
                let (middle_down, middle_up) = (tab.id.clone(), tab.id.clone());
                let card = HoverCard {
                    title: tab.name.clone(),
                    status: tab.caption.clone(),
                    dir: None,
                    container: false,
                    host: None,
                    folder: Some(tab.path.display().to_string()),
                    files: None,
                    chrome: false,
                };
                // A tab of a following preview drags its file out (a copy: the tab stays).
                let dragged = self.model.host.clone().zip(self.model.session.clone()).map(|(host, session)| {
                    let file = SentFile {
                        id: tab.id.clone(),
                        path: tab.path.clone(),
                        sent_ms: tab.sent_ms,
                        caption: tab.caption.clone(),
                        backlog: false,
                    };
                    DraggedFile { file: DropFile { host, session: Some(session), file }, name: tab.name.clone() }
                });
                div()
                    .id(SharedString::from(format!("preview-tab-{}", tab.id)))
                    .group(group.clone())
                    .when_some(dragged, |row, dragged| {
                        row.on_drag(dragged, |dragged: &DraggedFile, _offset, _window, cx: &mut App| {
                            cx.new(|_| dragged.clone())
                        })
                    })
                    .flex_none()
                    .w(theme.ui(TAB_WIDTH))
                    .h_full()
                    .px(theme.ui(8.))
                    .flex()
                    .items_center()
                    .gap(theme.ui(6.))
                    .text_xs()
                    .cursor_pointer()
                    .border_b_2()
                    .border_color(rgb(if active { theme.tokens.accent } else { theme.tokens.ground }))
                    .when(active, |row| row.bg(rgb(theme.tokens.raised)).text_color(rgb(theme.tokens.text)))
                    .when(!active, |row| {
                        row.text_color(rgb(theme.tokens.muted)).hover(|style| style.bg(rgb(theme.tokens.surface)))
                    })
                    .child(svg().path(FILE_ICON).flex_none().size(theme.ui(13.)).text_color(rgb(theme.tokens.muted)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(bidi_label(&tab.name, label_rtl)),
                    )
                    .when(active && waiting > 0, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .px(theme.ui(6.))
                                .rounded_full()
                                .bg(rgb(theme.tokens.accent))
                                .text_color(rgb(theme.tokens.on_accent))
                                .text_size(theme.ui(10.5))
                                .font_weight(FontWeight::BOLD)
                                .child(waiting.to_string()),
                        )
                    })
                    .when(tab.unseen, |row| {
                        row.child(div().flex_none().size(theme.ui(6.)).rounded_full().bg(rgb(theme.tokens.accent)))
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("preview-tab-x-{}", tab.id)))
                            .flex_none()
                            .size(theme.ui(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(RADIUS_SMALL))
                            .invisible()
                            .group_hover(group, |style| style.visible())
                            // Red like the sidebar rows' close button.
                            .hover(|style| style.bg(rgba((theme.tokens.danger << 8) | 0x24)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _, _, cx| {
                                    cx.emit(PreviewEvent::Focused);
                                    cx.emit(PreviewEvent::Remove(remove.clone()));
                                    cx.stop_propagation();
                                }),
                            )
                            .child(
                                svg()
                                    .path(CLOSE_ICON)
                                    .size(theme.ui(10.))
                                    .text_color(rgba((theme.tokens.danger << 8) | 0xc7)),
                            ),
                    )
                    .tooltip(hover_card::tooltip(card))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(PreviewEvent::Activate(activate.clone()))))
                    // A middle click removes the tab, like its x (press and release on the same tab).
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            this.middle_pressed = Some(middle_down.clone());
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(id) = middle_release(this.middle_pressed.take(), &middle_up) {
                                cx.emit(PreviewEvent::Focused);
                                cx.emit(PreviewEvent::Remove(id));
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                            cx.emit(PreviewEvent::Focused);
                            cx.emit(PreviewEvent::Menu { position: event.position, file: Some(menu.clone()) });
                            cx.stop_propagation();
                        }),
                    )
            }))
            .child(
                div()
                    .id("preview-all-files")
                    .flex_none()
                    .ml_auto()
                    .w(theme.ui(ALL_FILES_WIDTH))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(theme.ui(4.))
                    .text_xs()
                    .text_color(rgb(theme.tokens.muted))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme.tokens.surface)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, event: &MouseDownEvent, _, cx| {
                            cx.emit(PreviewEvent::Focused);
                            cx.emit(PreviewEvent::AllFiles { position: event.position });
                            cx.stop_propagation();
                        }),
                    )
                    .child(svg().path(LIST_ICON).flex_none().size(theme.ui(12.)).text_color(rgb(theme.tokens.muted)))
                    .child(files_count_label(self.model.tabs.len() + self.model.closed.len())),
            )
    }

    /// The visible lines of a text file.
    fn text_rows(&self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let Content::Text { doc, highlights } = &self.model.content else { return Vec::new() };
        let theme = theme(cx).clone();
        let metrics = Self::metrics(window, cx);
        let font = pane_font(Some(&metrics.family));
        let width = px(metrics.cell_width * (doc.widest() as f32 + 2.0) + 24.0);
        let right_to_left = cx.global::<SettingsStore>().settings().window.right_to_left;
        let view = cx.entity();
        range
            .filter(|&index| index < doc.line_count())
            .map(|index| {
                let selected = self
                    .selection
                    .and_then(|selection| line_range(&selection, index, doc.line_len(index)))
                    .map(|raw| display_range(doc, index, raw));
                let view = view.clone();
                let interact = Interact {
                    hit: Rc::new(move |gesture, shown, app| {
                        view.update(app, |this, cx| this.text_gesture(index, shown, gesture, cx))
                    }),
                    selected,
                    marks: Vec::new(),
                };
                let shown = doc.display(index);
                let spans = match highlights {
                    Some(highlights) if doc.line_len(index) == shown.len() => {
                        highlights.line(index).iter().map(|s| (s.range.clone(), s.token)).collect()
                    }
                    Some(highlights) => display_spans(&doc.copy(index..index + 1), highlights.line(index)),
                    None => Vec::new(),
                };
                div()
                    .id(("preview-row", index))
                    .h(px(metrics.row_height))
                    .w_full()
                    .min_w(width)
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .font_family(metrics.family.clone())
                    .text_size(px(metrics.size))
                    .bg(rgb(theme.tokens.terminal))
                    .text_color(rgb(theme.tokens.text))
                    .child(pad(px(12.), &interact.hit, 0))
                    .child(code_line(&shown, &spans, &font, right_to_left, false, &theme, &interact))
                    .child(pad(px(12.), &interact.hit, shown.len()))
                    .into_any_element()
            })
            .collect()
    }

    fn body(&self, theme: &Theme, scaled: &Theme, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label_rtl = cx.global::<SettingsStore>().settings().window.right_to_left;
        let muted = |text: &'static str| div().text_sm().text_color(rgb(theme.tokens.muted)).child(text);
        let centered = |children: Vec<gpui::AnyElement>| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(theme.ui(16.))
                .child(card(theme).children(children))
                .into_any_element()
        };
        let bars = self.bar_elements(window, theme, cx);
        let corner = theme.ui(git_scrollbar::WIDTH);
        let name = self.active_tab().map(|tab| file_name(&tab.path)).unwrap_or_default();
        let folder = self.active_tab().and_then(|tab| tab.path.parent().map(Path::to_path_buf));
        let file_card = |lines: Vec<gpui::AnyElement>| {
            let mut all = vec![
                svg().path(FILE_ICON).size(theme.ui(28.)).text_color(rgb(theme.tokens.muted)).into_any_element(),
                div().font_weight(FontWeight::SEMIBOLD).child(bidi_label(&name, label_rtl)).into_any_element(),
            ];
            all.extend(lines);
            centered(all)
        };
        match &self.model.content {
            Content::NoFiles if self.model.closed.is_empty() => {
                div().size_full().flex().items_center().justify_center().child(muted("No files yet")).into_any_element()
            }
            Content::NoFiles => {
                let now = now_ms();
                let rows = self.model.closed.iter().enumerate().map(|(index, (id, file, sent_ms))| {
                    let id = id.clone();
                    div()
                        .id(("preview-closed", index))
                        .w_full()
                        .px_3()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_4()
                        .rounded(px(RADIUS_SMALL))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme.tokens.surface)))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PreviewEvent::Focused);
                            cx.emit(PreviewEvent::Reopen(id.clone()));
                        }))
                        .child(
                            svg().path(FILE_ICON).flex_none().size(theme.ui(13.)).text_color(rgb(theme.tokens.muted)),
                        )
                        .child(div().flex_1().truncate().child(bidi_label(file, label_rtl)))
                        .child(div().text_xs().text_color(rgb(theme.tokens.muted)).child(age(now, *sent_ms)))
                });
                // The heading lines stay on top; the rows scroll below them, with room under the last one for the
                // undo bar and the text size bar.
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(theme.ui(8.))
                    .p(theme.ui(16.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("No open files"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(theme.tokens.muted))
                            .child(closed_files_line(self.model.closed.len())),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .max_w(theme.ui(360.))
                            .flex_1()
                            .min_h_0()
                            .child(
                                div()
                                    .id("preview-closed-list")
                                    .size_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.closed_scroll)
                                    .flex()
                                    .flex_col()
                                    .pr(corner)
                                    .pb(theme.ui(BAR_ROOM + 12.))
                                    .children(rows),
                            )
                            .children(bars),
                    )
                    .into_any_element()
            }
            Content::Loading => div().size_full().into_any_element(),
            Content::Markdown(_) => {
                let overlay = self.comment_overlay(theme, window, cx);
                let comment_list = self.comment_list(theme, window, cx);
                let view = cx.entity();
                let extra = if self.comment_bar_shows() { COMMENT_BAR_ROOM } else { 0.0 };
                let room = theme.ui(BAR_ROOM + extra);
                let theme = scaled.clone();
                let look = self.md_look.clone().unwrap_or_default();
                let after = cx.entity();
                div()
                    .relative()
                    .size_full()
                    .child(
                        div().size_full().pb(room).pr(corner).child(
                            list(self.md_list.clone(), move |ix, _, cx| {
                                view.update(cx, |this, cx| this.md_row(ix, &theme, &look, cx))
                            })
                            .size_full(),
                        ),
                    )
                    .children(bars)
                    .children(overlay)
                    .children(comment_list)
                    // Paints after the list laid out its rows, so the frame's images are complete.
                    .child(
                        canvas(move |_, _, cx| after.update(cx, |this, cx| this.sync_images(cx)), |_, _, _, _| {})
                            .absolute()
                            .size_0(),
                    )
                    .into_any_element()
            }
            Content::Text { doc, .. } => {
                // Every row has its own `min_w`, so the width needs no scan of the document.
                let longest = (doc.line_count() > 0).then_some(0);
                div()
                    .relative()
                    .size_full()
                    .child(
                        div().size_full().pb(theme.ui(BAR_ROOM)).pr(corner).child(
                            uniform_list(
                                "preview-rows",
                                doc.line_count(),
                                cx.processor(|this, range: Range<usize>, window, cx| this.text_rows(range, window, cx)),
                            )
                            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                            .with_width_from_item(longest)
                            .track_scroll(&self.scroll)
                            .size_full(),
                        ),
                    )
                    .children(bars)
                    .into_any_element()
            }
            Content::Image { image, natural } => self.image_body(image, *natural, theme, cx),
            Content::Missing => centered(vec![muted("This file no longer exists").into_any_element()]),
            Content::TooLarge(size) => {
                let mut lines =
                    vec![div().font_weight(FontWeight::SEMIBOLD).child("Too large to preview").into_any_element()];
                if let Some(size) = size {
                    lines.push(muted_line(size_text(*size), theme));
                }
                centered(lines)
            }
            Content::Unsupported { size } => {
                let mut lines = Vec::new();
                if let Some(folder) = folder {
                    lines.push(muted_line(folder.display().to_string(), theme));
                }
                if let Some(size) = size {
                    lines.push(muted_line(size_text(*size), theme));
                }
                lines.push(muted("This file type has no preview").into_any_element());
                file_card(lines)
            }
            Content::Html => file_card(vec![muted("HTML files open in your browser").into_any_element()]),
            Content::Failed(reason) => centered(vec![muted_line(reason.clone(), theme)]),
            Content::Pdf { .. } => self.pdf_body(theme, bars, cx),
            Content::PdfCard { title, detail } => {
                let mut lines = vec![div().font_weight(FontWeight::SEMIBOLD).child(*title).into_any_element()];
                lines.extend(detail.clone().map(|detail| muted_line(detail, theme)));
                centered(lines)
            }
        }
    }
}

impl PreviewView {
    /// The PDF pages this view wants rendered for tab `active`, as last reported with `PdfInView`; `None` when the
    /// view shows another tab (a model built for a newly shown file must not use the last file's pages).
    pub(crate) fn pdf_want(&self, active: Option<&str>) -> Option<&PdfWant> {
        self.pdf.reported.as_ref().filter(|_| self.model.active.as_deref() == active)
    }

    /// Lay the PDF column out for the viewport measured last (only when the file version, fit width, zoom or UI scale
    /// changed), and scroll to a reload's anchor, or keep the page at the top when the fit width or scale changed.
    fn sync_pdf(&mut self, ui_scale: f32) {
        let Content::Pdf { key, pages } = &self.model.content else { return };
        let (width, height) = self.pdf.viewport();
        self.pdf.viewport_w = width;
        let fit = (width - 2.0 * PAGE_GAP * ui_scale).max(1.0);
        let built = (*key, fit, self.pdf.zoom, ui_scale);
        if self.pdf.anchor.is_none() && self.pdf.layout.is_some() && self.pdf.built == Some(built) {
            return;
        }
        let layout = pdf_view::layout(pages, fit, self.pdf.zoom, ui_scale);
        // Page heights follow the width, so a resize keeps the place by page, not by pixels.
        let top = self.pdf.scroll_pos().1;
        let resized =
            self.pdf.layout.as_ref().filter(|_| self.pdf.fit != (fit, ui_scale)).map(|old| place_at(old, top));
        if let Some(place) = self.pdf.anchor.take().or(resized) {
            let top = place_top(&layout, place, height);
            let x = self.pdf.scroll.offset().x;
            self.pdf.scroll.set_offset(point(x, px(-top)));
        }
        self.pdf.fit = (fit, ui_scale);
        self.pdf.built = Some(built);
        self.pdf.layout = Some(layout);
    }

    /// After the column laid out: draw again when its width changed, else note the scroll direction and tell the
    /// workspace when the wanted pages or their width changed.
    fn after_pdf_layout(&mut self, window: &Window, cx: &mut Context<Self>) {
        let (width, height) = self.pdf.viewport();
        if (width - self.pdf.viewport_w).abs() > 0.5 {
            cx.notify();
            return;
        }
        let Some(layout) = &self.pdf.layout else { return };
        let top = self.pdf.scroll_pos().1;
        if top > self.pdf.last_top {
            self.pdf.direction = Direction::Down;
        } else if top < self.pdf.last_top {
            self.pdf.direction = Direction::Up;
        }
        self.pdf.last_top = top;
        let visible = pdf_view::visible(layout, top, height);
        let wanted = pdf_view::wanted(visible.clone(), layout.slots.len(), self.pdf.direction);
        let width_px = layout.slots.first().map_or(0, |slot| (slot.width * window.scale_factor()).round() as u32);
        if report_want(&mut self.pdf.reported, PdfWant { wanted, visible: visible.len(), width_px }) {
            cx.emit(PreviewEvent::PdfInView);
        }
    }

    /// Zoom `steps` steps (positive = larger) around `at` in the viewport, its center when `None`.
    fn zoom_pdf(&mut self, steps: i32, at: Option<(f32, f32)>, cx: &mut Context<Self>) {
        self.set_pdf_zoom(step_zoom(self.pdf.zoom, steps), at, cx);
    }

    /// Set the zoom, keeping the document point under `at` (the viewport's center when `None`) in place.
    fn set_pdf_zoom(&mut self, zoom: u16, at: Option<(f32, f32)>, cx: &mut Context<Self>) {
        let Content::Pdf { pages, .. } = &self.model.content else { return };
        if zoom == self.pdf.zoom {
            return;
        }
        if let Some(old) = &self.pdf.layout {
            let viewport = self.pdf.viewport();
            let at = at.unwrap_or((viewport.0 / 2.0, viewport.1 / 2.0));
            let (fit, ui_scale) = self.pdf.fit;
            let new = pdf_view::layout(pages, fit, zoom, ui_scale);
            let (x, y) = zoom_scroll(old, &new, self.pdf.scroll_pos(), at, viewport);
            self.pdf.scroll.set_offset(point(px(-x), px(-y)));
            self.pdf.layout = Some(new);
        }
        self.pdf.zoom = zoom;
        cx.notify();
    }

    /// A paging key on a PDF (see `key_scroll`); whether it was one.
    fn pdf_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let Some(layout) = &self.pdf.layout else { return false };
        let (x, top) = self.pdf.scroll_pos();
        let Some(next) = key_scroll(key, top, self.pdf.viewport().1, layout.total_height) else { return false };
        self.pdf.scroll.set_offset(point(px(-x), px(-next)));
        cx.notify();
        true
    }

    /// The PDF's bottom bar: the page counter, then zoom out, the percent (click resets) and zoom in.
    fn pdf_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let counter = self.pdf.layout.as_ref().map_or_else(String::new, |layout| {
            pdf_view::counter(layout, self.pdf.scroll_pos().1, self.pdf.viewport().1)
        });
        let reset = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            cx.emit(PreviewEvent::Focused);
            this.set_pdf_zoom(100, None, cx);
            cx.stop_propagation();
        });
        div().absolute().left_0().right_0().bottom(theme.ui(12.)).flex().justify_center().child(
            div()
                .flex()
                .items_center()
                .gap(theme.ui(2.))
                .p(theme.ui(3.))
                .rounded(px(RADIUS_SMALL))
                .bg(rgb(theme.tokens.raised))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .text_xs()
                .font_family(UI_FONT)
                .text_color(rgb(theme.tokens.text))
                .child(div().px(theme.ui(8.)).text_color(rgb(theme.tokens.muted)).child(counter))
                .child(
                    self.zoom_button("pdf-smaller", "−", theme, cx, |this, cx| this.zoom_pdf(-1, None, cx))
                        .tooltip(hover_card::tooltip(plain_card("Zoom out"))),
                )
                .child(
                    div()
                        .id("pdf-zoom-reset")
                        .min_w(theme.ui(40.))
                        .flex()
                        .justify_center()
                        .h(theme.ui(22.))
                        .items_center()
                        .rounded(px(RADIUS_SMALL))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme.tokens.surface)))
                        .tooltip(hover_card::tooltip(plain_card("Reset zoom")))
                        .on_mouse_down(MouseButton::Left, reset)
                        .child(format!("{}%", self.pdf.zoom)),
                )
                .child(
                    self.zoom_button("pdf-larger", "+", theme, cx, |this, cx| this.zoom_pdf(1, None, cx))
                        .tooltip(hover_card::tooltip(plain_card("Zoom in"))),
                ),
        )
    }

    /// One page slot: its bitmap scaled to the slot, else a white page with a border (with a card when its render
    /// failed).
    fn pdf_page(&self, page: usize, slot: &Slot, gap: f32, theme: &Theme) -> gpui::AnyElement {
        let place = div()
            .absolute()
            .left(px(gap + slot.x))
            .top(px(slot.top))
            .w(px(slot.width))
            .h(px(slot.height))
            .bg(rgb(PAGE_WHITE));
        let blank = |place: gpui::Div| place.border_1().border_color(rgb(theme.tokens.line));
        if self.model.pdf_failed.contains(&page) {
            blank(place)
                .flex()
                .items_center()
                .justify_center()
                .p(theme.ui(8.))
                .child(card(theme).child(PDF_PAGE_FAILED))
                .into_any_element()
        } else if let Some(image) = self.model.pdf_pages.get(&page) {
            place.child(img(image.clone()).size_full().object_fit(ObjectFit::Fill)).into_any_element()
        } else {
            blank(place).into_any_element()
        }
    }

    /// The PDF column: a scroll container as tall and wide as the whole column, holding only the slots near the
    /// viewport, with its scrollbars and the canvas that reports the wanted pages after layout.
    fn pdf_body(&self, theme: &Theme, bars: Vec<gpui::AnyElement>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut column = div().relative();
        if let Some(layout) = &self.pdf.layout {
            let visible = pdf_view::visible(layout, self.pdf.scroll_pos().1, self.pdf.viewport().1);
            let drawn = visible.start.saturating_sub(AHEAD)..(visible.end + AHEAD).min(layout.slots.len());
            column = column
                .w(px(column_width(layout)))
                .h(px(layout.total_height))
                .children(drawn.map(|page| self.pdf_page(page, &layout.slots[page], layout.gap, theme)));
        }
        let after = cx.entity();
        div()
            .relative()
            .size_full()
            .child(div().size_full().pb(theme.ui(BAR_ROOM)).pr(theme.ui(git_scrollbar::WIDTH)).child(
                div().id("preview-pdf").size_full().overflow_scroll().track_scroll(&self.pdf.scroll).child(column),
            ))
            .children(bars)
            // Prepaints after the column, so the scroll offset and the viewport are this frame's.
            .child(
                canvas(
                    move |_, window, cx| after.update(cx, |this, cx| this.after_pdf_layout(window, cx)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_0(),
            )
            .into_any_element()
    }
}

/// The card the state bodies sit in.
fn card(theme: &Theme) -> gpui::Div {
    div()
        .max_w(theme.ui(360.))
        .px(theme.ui(20.))
        .py(theme.ui(18.))
        .flex()
        .flex_col()
        .items_center()
        .gap(theme.ui(10.))
        .rounded(px(RADIUS))
        .bg(rgb(theme.tokens.raised))
        .border_1()
        .border_color(rgb(theme.tokens.line))
        .text_color(rgb(theme.tokens.text))
        .font_family(UI_FONT)
        .text_sm()
}

/// A small muted line in a card.
fn muted_line(text: String, theme: &Theme) -> gpui::AnyElement {
    div().text_xs().text_color(rgb(theme.tokens.muted)).child(text).into_any_element()
}

/// The path of the active tab's file; `None` with no active tab (or a holding pane, which has no tab row).
fn active_path(model: &PreviewModel) -> Option<&Path> {
    let id = model.active.as_deref()?;
    model.tabs.iter().find(|tab| tab.id == id).map(|tab| tab.path.as_path())
}

/// Whether the comment card, the comments card and the list stay when the active file changes from `old` to `new`
/// (each `(host, path)`): only for the same file on the same host, such as a re-send of it, since a comment is on a
/// path.
pub(crate) fn keeps_comments(old: (Option<&HostId>, Option<&Path>), new: (Option<&HostId>, Option<&Path>)) -> bool {
    old.1.is_some() && old == new
}

/// The tab to make active after file `sent` (`(id, path)`) arrived, in a pane whose comment card is open on `card`
/// (`(id, path)` of its file; `None` = no card): the sent file, unless that would leave the file of a half-written
/// comment; then the card's own tab, kept active by its id (the new tab stays unseen).
pub(crate) fn tab_after_send<'a>(card: Option<(&'a str, &Path)>, sent: (&'a str, &Path)) -> &'a str {
    match card {
        Some((id, path)) if path != sent.1 => id,
        _ => sent.0,
    }
}

/// Whether the flip toggle survives a model change: a reload of the same file keeps it, another file (or none) resets.
pub(crate) fn keep_flip(old_active: Option<&str>, new_active: Option<&str>) -> bool {
    old_active.is_some() && old_active == new_active
}

/// A hover card with only a title.
pub(crate) fn plain_card(title: &str) -> HoverCard {
    HoverCard {
        title: title.to_string(),
        status: None,
        dir: None,
        container: false,
        host: None,
        folder: None,
        files: None,
        chrome: false,
    }
}

impl Render for PreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn = Instant::now();
        self.sync_zoom();
        self.sync_pdf(theme(cx).ui_scale);
        let scaled = Self::scaled_theme(cx);
        self.sync_md(&scaled, window, cx);
        self.frame_images.clear();
        if matches!(self.model.content, Content::Markdown(_)) {
            self.md_width = f32::from(self.md_list.viewport_bounds().size.width);
        }
        let theme = theme(cx).clone();
        let active = self.model.active.clone();
        let host_card = self.model.host_card.clone();
        let has_text_size = host_card.is_none()
            && matches!(self.model.content, Content::Markdown(_) | Content::Text { .. } | Content::Pdf { .. });
        let is_pdf = matches!(self.model.content, Content::Pdf { .. });
        let undo_label = self.undo.as_ref().map(|(label, _, _)| label.clone());
        let comment_bar = if self.comment_bar_shows() { self.comment_bar(&theme, window, cx) } else { None };
        let body = match host_card {
            Some(card) => host_card_element(
                card,
                &theme,
                cx.listener(|_, _, _, cx| cx.emit(PreviewEvent::HostAction)),
                cx.listener(|_, _, _, cx| cx.emit(PreviewEvent::Close)),
            )
            .into_any_element(),
            None => self.body(&theme, &scaled, window, cx),
        };
        div()
            .key_context("Preview")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .on_action(cx.listener(|this, _: &AddComment, window, cx| this.open_card(window, cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if let Some(handled) = this.card_key(&event.keystroke, cx) {
                    if handled {
                        cx.stop_propagation();
                    }
                    return;
                }
                let key = &event.keystroke;
                if key.key == "escape" && !key.modifiers.modified() && this.close_comment_popups() {
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                let ctrl_only =
                    key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt && !key.modifiers.platform;
                if (key.key == "w" || key.key == "d") && ctrl_only {
                    // Like closing a pane: the active file tab, or with none open (or a pane holding one file),
                    // the preview itself.
                    match this.model.active.clone().filter(|_| !this.model.holding) {
                        Some(id) => cx.emit(PreviewEvent::Remove(id)),
                        None => cx.emit(PreviewEvent::Close),
                    }
                    cx.stop_propagation();
                } else if key.key == "delete" && !key.modifiers.modified() {
                    if let Some(id) = this.model.active.clone() {
                        cx.emit(PreviewEvent::Remove(id));
                        cx.stop_propagation();
                    }
                } else if !key.modifiers.modified()
                    && matches!(this.model.content, Content::Pdf { .. })
                    && this.pdf_key(&key.key, cx)
                {
                    cx.stop_propagation();
                } else if key.key == "z" && key.modifiers == Modifiers::secondary_key() && this.undo.is_some() {
                    this.undo_close(cx);
                    cx.stop_propagation();
                } else if key.key == "c"
                    && key.modifiers == Modifiers::secondary_key()
                    && let Some(text) = this.copy_selection()
                {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.press_elsewhere(event.modifiers.shift, cx);
                    cx.emit(PreviewEvent::Focused);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                    cx.emit(PreviewEvent::Focused);
                    cx.emit(PreviewEvent::Menu { position: event.position, file: active.clone() });
                }),
            )
            .on_mouse_move(
                cx.listener(|this, event: &MouseMoveEvent, window, cx| this.pointer_moved(event, window, cx)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.end_drag();
                    this.note_release(event.position);
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.end_drag();
                    this.note_release(event.position);
                    cx.notify();
                }),
            )
            .on_mouse_up(MouseButton::Middle, cx.listener(|this, _: &MouseUpEvent, _, _| this.middle_pressed = None))
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, _: &MouseUpEvent, _, _| this.middle_pressed = None),
            )
            .child(self.header(&theme, cx))
            .when(!self.model.tabs.is_empty(), |pane| pane.child(self.tab_row(&theme, cx)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .bg(rgb(theme.tokens.terminal))
                    .child(body)
                    .children(comment_bar)
                    .when_some(undo_label, |pane, label| {
                        pane.child(self.undo_bar(&label, has_text_size, &theme, window, cx))
                    })
                    .when(has_text_size, |pane| {
                        let bar = if is_pdf { self.pdf_bar(&theme, cx) } else { self.text_size_bar(&theme, cx) };
                        pane.child(self.text_size_wheel(cx)).child(bar)
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_in_view_changes_only_on_change() {
        let mut last = None;
        let want = PdfWant { wanted: vec![0, 1, 2, 3], visible: 1, width_px: 800 };
        assert!(report_want(&mut last, want.clone()), "the first report goes out");
        assert!(!report_want(&mut last, want.clone()), "the same pages and width again: no event");
        let wider = PdfWant { width_px: 1600, ..want.clone() };
        assert!(report_want(&mut last, wider.clone()));
        assert!(report_want(&mut last, PdfWant { wanted: vec![1, 2, 3, 4, 0], visible: 2, ..wider }));
        assert_eq!(last.map(|want| want.visible), Some(2));
    }

    #[test]
    fn zoom_and_place_are_kept_per_open_tab() {
        let tab = |id: &str| PreviewTab {
            id: id.into(),
            name: format!("{id}.pdf"),
            path: format!("/r/{id}.pdf").into(),
            caption: None,
            unseen: false,
            sent_ms: 1,
        };
        let mut kept = HashMap::new();
        let both = [tab("a"), tab("b")];
        assert_eq!(kept_pdf(&mut kept, &both, Some("a")), KeptPdf::FRESH, "a new file starts at 100 %, at the top");
        let left = KeptPdf { zoom: 250, place: Some((Anchor { page: 41, fraction: 0.5 }, 0.0)) };
        kept.insert("a".to_string(), left);
        // A -> B -> A: B starts fresh, A gets its zoom and place back.
        assert_eq!(kept_pdf(&mut kept, &both, Some("b")), KeptPdf::FRESH);
        assert_eq!(kept_pdf(&mut kept, &both, Some("a")), left);
        // A closed, then reopened: forgotten.
        assert_eq!(kept_pdf(&mut kept, &[tab("b")], Some("b")), KeptPdf::FRESH);
        assert_eq!(kept_pdf(&mut kept, &both, Some("a")), KeptPdf::FRESH);
        assert!(kept.is_empty());
    }

    #[test]
    fn zoom_keys_and_bar_clamp() {
        assert_eq!(step_zoom(100, 1), 110);
        assert_eq!(step_zoom(100, -3), 70);
        assert_eq!(step_zoom(100, 0), 100);
        assert_eq!(step_zoom(390, 5), app_core::pdf_view::ZOOM_MAX);
        assert_eq!(step_zoom(60, -4), app_core::pdf_view::ZOOM_MIN);
        // Paging keys: one viewport less 10 %, clamped to the column.
        assert_eq!(key_scroll("pagedown", 0.0, 1000.0, 5000.0), Some(900.0));
        assert_eq!(key_scroll("pagedown", 3900.0, 1000.0, 5000.0), Some(4000.0));
        assert_eq!(key_scroll("pageup", 100.0, 1000.0, 5000.0), Some(0.0));
        assert_eq!(key_scroll("home", 2500.0, 1000.0, 5000.0), Some(0.0));
        assert_eq!(key_scroll("end", 0.0, 1000.0, 5000.0), Some(4000.0));
        assert_eq!(key_scroll("end", 0.0, 1000.0, 600.0), Some(0.0), "a short document does not scroll");
        assert_eq!(key_scroll("a", 0.0, 1000.0, 5000.0), None);
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer() {
        let pages = [(612.0, 792.0); 10];
        let old = pdf_view::layout(&pages, 600.0, 100, 1.0);
        let new = pdf_view::layout(&pages, 600.0, 200, 1.0);
        let (x, y) = zoom_scroll(&old, &new, (0.0, 2000.0), (300.0, 200.0), (624.0, 800.0));
        // The point 200 px down the viewport is page 2 at the same fraction after the zoom.
        let before = pdf_view::anchor_at(&old, 2200.0);
        let after = pdf_view::anchor_at(&new, y + 200.0);
        assert_eq!(after.page, before.page);
        assert!((after.fraction - before.fraction).abs() < 1e-3);
        assert!(x > 0.0, "a column wider than the viewport scrolls sideways toward the pointer");
        // The top of the document stays the top (a point in a gap keeps its distance to the next page).
        assert_eq!(zoom_scroll(&new, &old, (0.0, 0.0), (0.0, 0.0), (624.0, 800.0)), (0.0, 0.0));
        let gap = old.slots[1].top - 5.0;
        assert!((place_y(&new, place_at(&old, gap)) - (new.slots[1].top - 5.0)).abs() < 1e-3);
    }

    #[test]
    fn resizing_keeps_the_page_at_the_top() {
        let pages = [(612.0, 792.0); 120];
        let old = pdf_view::layout(&pages, 600.0, 100, 1.0);
        let new = pdf_view::layout(&pages, 720.0, 100, 1.0);
        let top = old.slots[99].top + old.slots[99].height * 0.4;
        let after = pdf_view::anchor_at(&new, place_top(&new, place_at(&old, top), 800.0));
        assert_eq!(after.page, 99);
        assert!((after.fraction - 0.4).abs() < 1e-3, "{}", after.fraction);
        // Near the end the place is clamped to what the narrower column can scroll.
        let end = new.total_height - 800.0;
        let narrow = pdf_view::layout(&pages, 500.0, 100, 1.0);
        let clamped = place_top(&narrow, place_at(&new, end), 800.0);
        assert!((clamped - (narrow.total_height - 800.0)).abs() < 1.0, "{clamped}");
    }

    #[test]
    fn middle_release_needs_the_same_tab() {
        assert_eq!(middle_release(Some("a".into()), "a"), Some("a".to_string()));
        assert_eq!(middle_release(Some("a".into()), "b"), None);
        assert_eq!(middle_release(None, "a"), None);
    }

    #[test]
    fn header_text_depends_on_the_mode() {
        assert_eq!(header_text(true, "plan.md"), ("plan.md".to_string(), "Holds this file"));
        assert_eq!(header_text(false, "api"), ("Preview · api".to_string(), "Follows session"));
        assert_eq!(header_text(false, ""), ("Preview".to_string(), "Follows session"));
    }

    #[test]
    fn labels_with_hebrew_are_split_per_character() {
        assert_eq!(label_parts("notes.md", true), None);
        assert_eq!(label_parts("Fix the build", false), None, "an ASCII title is one element");
        assert_eq!(label_parts("Preview · plan.md", true), None, "non-ASCII without Hebrew stays one string");
        assert_eq!(label_parts("fix \u{1F468}\u{200D}\u{1F469} \u{2014} it\u{2019}s \u{1F1EE}\u{1F1F1}", true), None);
        let text = "תוכנית.md";
        let display: Vec<String> =
            app_core::bidi::display_line(text).unwrap().into_iter().map(|(_, c)| c.to_string()).collect();
        assert_eq!(label_parts(text, true), Some(display));
        assert_eq!(label_parts(text, false), Some(text.chars().map(String::from).collect()));
    }

    #[test]
    fn the_all_files_button_counts_open_and_closed_files() {
        assert_eq!(files_count_label(0), "All files (0)");
        assert_eq!(files_count_label(3), "All files (3)");
    }

    #[test]
    fn the_empty_preview_says_how_many_files_the_session_sent() {
        assert_eq!(closed_files_line(1), "This session sent 1 file. Pick one to show it again.");
        assert_eq!(closed_files_line(4), "This session sent 4 files. Pick one to show it again.");
    }

    #[test]
    fn combining_marks_stay_with_their_base() {
        let text = "ש\u{05B8}לום";
        let logical = label_parts(text, false).unwrap();
        assert_eq!(logical, vec!["ש\u{05B8}", "ל", "ו", "ם"]);
        let shown = label_parts(text, true).unwrap();
        assert_eq!(shown.len(), 4);
        assert_eq!(shown.last().unwrap(), "ש\u{05B8}", "the mark follows its letter to the right end");
    }

    #[test]
    fn a_block_scrolls_to_its_row() {
        let doc = preview_doc::markdown::parse(
            "# Title\n\npara\n\n- item\n\n```\ncode\n```\n\n| a | b |\n|---|---|\n| c | d |\n",
            Path::new("/"),
        );
        let text = |needle: &str| doc.blocks.iter().position(|block| block.text == needle).unwrap();
        for needle in ["Title", "para", "item", "code", "d"] {
            let row = row_of_block(&doc, text(needle)).unwrap_or_else(|| panic!("{needle} has a row"));
            let blocks: Vec<usize> = match &doc.rows[row].kind {
                RowKind::Text { block } | RowKind::Item { block, .. } | RowKind::Code { block, .. } => vec![*block],
                RowKind::TableRow { cells, .. } => cells.clone(),
                _ => Vec::new(),
            };
            assert!(blocks.contains(&text(needle)), "{needle}");
        }
        assert_eq!(row_of_block(&doc, 999), None);
    }

    #[test]
    fn the_flip_resets_on_another_file_but_not_on_reload() {
        assert!(keep_flip(Some("a.md"), Some("a.md")));
        assert!(!keep_flip(Some("a.md"), Some("b.md")));
        assert!(!keep_flip(Some("a.md"), None));
        assert!(!keep_flip(None, Some("a.md")));
        assert!(!keep_flip(None, None));
    }

    #[test]
    fn comments_stay_on_a_resend_of_the_same_file_only() {
        let local = HostId::local();
        let other = HostId::named("box");
        let plan = Path::new("/w/plan.md");
        let notes = Path::new("/w/notes.md");
        assert!(keeps_comments((Some(&local), Some(plan)), (Some(&local), Some(plan))), "a re-send: new id, same path");
        assert!(!keeps_comments((Some(&local), Some(plan)), (Some(&local), Some(notes))), "another file");
        assert!(!keeps_comments((Some(&local), Some(plan)), (Some(&other), Some(plan))), "same path, other host");
        assert!(!keeps_comments((Some(&local), Some(plan)), (Some(&local), None)), "no file now");
        assert!(!keeps_comments((Some(&local), None), (Some(&local), None)), "no file before or after");
    }

    #[test]
    fn a_send_never_moves_the_pane_away_from_an_open_card() {
        let plan = Path::new("/w/plan.md");
        let notes = Path::new("/w/notes.md");
        assert_eq!(tab_after_send(None, ("t2:0", notes)), "t2:0", "no card: jump to the sent file");
        assert_eq!(tab_after_send(Some(("t1:0", plan)), ("t2:0", plan)), "t2:0", "a re-send of the card's file");
        assert_eq!(tab_after_send(Some(("t1:0", plan)), ("t2:0", notes)), "t1:0", "another file: the card's tab stays");
    }

    #[test]
    fn chip_shows_only_for_nonempty_markdown_selection() {
        let sel = |anchor, head| Some(BlockSelection { block: 1, anchor, head });
        assert!(chip_shows(true, sel(2, 9), false, false), "a released selection in markdown");
        assert!(chip_shows(true, sel(9, 2), false, false), "either direction");
        assert!(!chip_shows(true, sel(4, 4), false, false), "a caret is not a selection");
        assert!(!chip_shows(true, None, false, false), "no selection");
        assert!(!chip_shows(false, sel(2, 9), false, false), "not markdown");
        assert!(!chip_shows(true, sel(2, 9), true, false), "still dragging");
        assert!(!chip_shows(true, sel(2, 9), false, true), "the card is open");
    }

    #[test]
    fn block_selection_orders_its_range() {
        assert_eq!(BlockSelection { block: 0, anchor: 7, head: 2 }.range(), 2..7);
        assert_eq!(BlockSelection { block: 0, anchor: 2, head: 7 }.range(), 2..7);
    }

    #[test]
    fn text_selection_copies_across_lines() {
        let doc = TextDoc::parse(b"abc\ndef").unwrap();
        let selection = TextSelection { anchor: (1, 1), head: (0, 1) };
        assert_eq!(copy_text_selection(&doc, &selection), "bc\nd");
    }

    #[test]
    fn markdown_copy_stays_in_the_block() {
        let doc = preview_doc::markdown::parse("first one\n\nsecond", Path::new("/"));
        let selection = BlockSelection { block: 0, anchor: 6, head: 999 };
        assert_eq!(copy_block_selection(&doc, &selection), "one");
        let nothing = BlockSelection { block: 0, anchor: 3, head: 3 };
        assert_eq!(copy_block_selection(&doc, &nothing), "");
    }

    #[test]
    fn a_text_selection_paints_its_part_of_each_line() {
        let selection = TextSelection { anchor: (3, 4), head: (1, 2) };
        assert_eq!(line_range(&selection, 0, 9), None);
        assert_eq!(line_range(&selection, 1, 9), Some(2..9));
        assert_eq!(line_range(&selection, 2, 5), Some(0..5));
        assert_eq!(line_range(&selection, 3, 9), Some(0..4));
        assert_eq!(line_range(&selection, 4, 9), None);
        let one_line = TextSelection { anchor: (2, 6), head: (2, 3) };
        assert_eq!(line_range(&one_line, 2, 9), Some(3..6));
        assert_eq!(line_range(&one_line, 2, 4), Some(3..4));
    }

    #[test]
    fn a_pane_is_hidden_only_after_a_while_undrawn() {
        assert!(!pane_hidden(Duration::from_millis(20)));
        assert!(pane_hidden(Duration::from_millis(150)));
    }

    #[test]
    fn auto_scroll_is_zero_away_from_the_edges_and_grows_into_them() {
        assert_eq!(auto_scroll_step(250.0, 0.0, 500.0), 0.0);
        assert_eq!(auto_scroll_step(0.0, 0.0, 500.0), -20.0);
        assert_eq!(auto_scroll_step(12.0, 0.0, 500.0), -10.0);
        assert_eq!(auto_scroll_step(500.0, 0.0, 500.0), 20.0);
        assert_eq!(auto_scroll_step(600.0, 0.0, 500.0), 20.0);
        assert_eq!(auto_scroll_step(-50.0, 0.0, 500.0), -20.0);
    }

    #[test]
    fn a_display_offset_maps_back_to_the_raw_line() {
        let doc = TextDoc::parse(b"\tab\tc").unwrap();
        // Shown as "    ab    c".
        assert_eq!(display_range(&doc, 0, 0..1), 0..4);
        assert_eq!(display_range(&doc, 0, 1..3), 4..6);
        assert_eq!(display_range(&doc, 0, 0..doc.line_len(0)), 0..doc.display(0).len());
    }

    #[test]
    fn the_map_fits_a_square_box() {
        assert_eq!(map_box((1000.0, 20000.0), 120.0), (6.0, 120.0));
        assert_eq!(map_box((2000.0, 1000.0), 120.0), (120.0, 60.0));
        assert_eq!(map_box((50.0, 50.0), 120.0), (120.0, 120.0));
    }

    #[test]
    fn zoom_bar_label_is_the_rounded_percent() {
        let mut zoom = Zoom::fit((1000.0, 1000.0), (333.0, 333.0));
        zoom.scale = 0.333;
        assert_eq!(zoom_label(&zoom), "33%");
    }

    #[test]
    fn wheel_text_steps_accumulate_pixels() {
        let pixels = |y: f32| ScrollDelta::Pixels(gpui::point(px(0.), px(y)));
        let mut acc = 0.0;
        assert_eq!(wheel_text_steps(&mut acc, pixels(20.)), 0);
        assert_eq!(wheel_text_steps(&mut acc, pixels(20.)), 0);
        assert_eq!(wheel_text_steps(&mut acc, pixels(20.)), 1);
        assert_eq!(acc, 10.0);
        assert_eq!(wheel_text_steps(&mut acc, pixels(-5.)), 0);
        assert_eq!(acc, -5.0);
        assert_eq!(wheel_text_steps(&mut acc, ScrollDelta::Lines(gpui::point(0.0, 1.0))), 1);
        assert_eq!(acc, 0.0);
        assert_eq!(wheel_text_steps(&mut acc, ScrollDelta::Lines(gpui::point(0.0, -3.0))), -1);
    }

    #[test]
    fn a_wheel_line_zooms_one_step_and_up_zooms_in() {
        let line = ScrollDelta::Lines(gpui::point(0.0, 1.0));
        assert_eq!(wheel_zoom_factor(line), STEP);
        assert!((wheel_zoom_factor(ScrollDelta::Pixels(gpui::point(px(0.), px(-50.)))) - 1.0 / STEP).abs() < 1e-6);
    }

    #[test]
    fn a_wheel_line_pans_20_px_and_pixels_pass_through() {
        assert_eq!(wheel_pan(ScrollDelta::Lines(gpui::point(1.0, -2.0))), (20.0, -40.0));
        assert_eq!(wheel_pan(ScrollDelta::Pixels(gpui::point(px(3.), px(4.)))), (3.0, 4.0));
    }
}
