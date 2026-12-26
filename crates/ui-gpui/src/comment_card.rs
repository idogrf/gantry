//! The preview's comment card and its "Add a comment" chip, drawn over the markdown body: the quoted passage, a
//! multi-line text field, **Add comment** and **Send comment**; the pure rules for the buttons and the placement.

use app_core::comment_anchor::Anchor;
use app_core::comments::{SendBlock, state_tag};
use app_core::session_tree::{Tone, age};
use app_core::shortcuts::{self, Platform};
use app_core::text_field::TextField;
use gpui::{
    Bounds, Context, FontWeight, HighlightStyle, Keystroke, Modifiers, MouseButton, MouseDownEvent, SharedString,
    StyledText, canvas, div, fill, prelude::*, px, rgb, rgba, size, svg,
};

use crate::assets::COMMENT_ICON;
use crate::hover_card;
use crate::preview_view::{PreviewEvent, PreviewView, bidi_label, bidi_text, now_ms, plain_card};
use crate::theme::{FadeKind, RADIUS, RADIUS_SMALL, Theme, UI_FONT, fade_in};
use protocol::comments::{Comment, CommentState};

/// The card's width in px at UI scale 1 (the mockup's).
const CARD_WIDTH: f32 = 380.0;
/// The card's tallest height in px at UI scale 1: the field at its tallest plus the quote, the bypass line and the
/// buttons. It is placed with this, so a growing comment never runs past the body's edge.
const CARD_MAX_HEIGHT: f32 = 440.0;
/// The chip's size in px at UI scale 1, used to keep it inside the body.
const CHIP_SIZE: (f32, f32) = (200.0, 28.0);
/// The field's least height in px at UI scale 1.
const FIELD_HEIGHT: f32 = 78.0;
/// The space between the pointer and the chip or card, and the least space to the body's edges.
const GAP: f32 = 10.0;
/// How far above the pointer a chip or card goes when there is no room under it (about one line of text).
const LINE: f32 = 24.0;

/// The amber line shown while a Send reaches a session in bypass-permissions mode.
pub(crate) const BYPASS_LINE: &str = "This session holds messages until you approve them";

/// A comment being written on a passage of the active markdown file, or an open one being edited. It lives in the
/// preview view, so it keeps its text across model updates and a re-send of its file; it closes when the active
/// file's path changes.
pub(crate) struct CommentCard {
    /// The passage it is on.
    pub anchor: Anchor,
    /// The comment's text.
    pub field: TextField,
    /// Where it opens, relative to the markdown body (the release that showed the chip); `None` = near the top.
    pub at: Option<(f32, f32)>,
    /// The id of the open comment being edited; `None` for a new comment.
    pub editing: Option<String>,
}

impl CommentCard {
    /// An empty card on `anchor`, opened at `at`.
    pub(crate) fn new(anchor: Anchor, at: Option<(f32, f32)>) -> Self {
        Self { anchor, field: TextField::default(), at, editing: None }
    }

    /// A card editing `comment`, filled with its text, opened at `at`.
    pub(crate) fn edit(comment: &Comment, at: Option<(f32, f32)>) -> Self {
        let anchor = Anchor {
            quote: comment.quote.clone(),
            before: comment.before.clone(),
            after: comment.after.clone(),
            block: comment.block,
        };
        let mut field = TextField::default();
        field.insert_lines(&comment.text);
        Self { anchor, field, at, editing: Some(comment.id.clone()) }
    }
}

/// The color of a comment state: open in the accent, sent in amber, resolved in the Done green.
pub(crate) fn state_color(state: CommentState, theme: &Theme) -> u32 {
    match state {
        CommentState::Open => theme.tokens.accent,
        CommentState::Sent => amber(theme),
        CommentState::Resolved => theme.tone(Tone::Done).dot,
    }
}

/// The state tag of a comment: its word on a faint fill of its color.
pub(crate) fn state_pill(state: CommentState, theme: &Theme) -> gpui::Div {
    let color = state_color(state, theme);
    div()
        .flex_none()
        .px(theme.ui(7.))
        .rounded(px(RADIUS_SMALL))
        .bg(rgba((color << 8) | 0x2e))
        .text_color(rgb(color))
        .text_size(theme.ui(10.5))
        .font_weight(FontWeight::BOLD)
        .child(state_tag(state))
}

/// Which of the card's buttons can be pressed, and the line shown when hovering a blocked one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardButtons {
    /// Add comment.
    pub add: bool,
    /// Send comment.
    pub send: bool,
    /// Why Send (and, for a host away, Add) cannot be used now.
    pub reason: Option<String>,
}

/// The buttons for a comment `text` when a Send is blocked by `block`: both need text; Send needs no block; Add is
/// blocked only while the host is away.
pub(crate) fn card_buttons(text: &str, block: Option<&SendBlock>) -> CardButtons {
    let filled = !text.trim().is_empty();
    CardButtons {
        add: filled && !block.is_some_and(SendBlock::blocks_add),
        send: filled && block.is_none(),
        reason: block.map(SendBlock::reason),
    }
}

/// The quote on one line: runs of white space (line breaks too) become one space.
pub(crate) fn one_line(quote: &str) -> String {
    quote.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The top left corner of a box of `size` placed under the point `at` inside an `area` (all in px, relative to the
/// body): centered on the point, kept `GAP` inside the edges, and above the point when there is no room under it.
/// Without a point it goes near the top, centered.
pub(crate) fn place(at: Option<(f32, f32)>, size: (f32, f32), area: (f32, f32)) -> (f32, f32) {
    let x_max = (area.0 - size.0 - GAP).max(GAP);
    let y_max = (area.1 - size.1 - GAP).max(GAP);
    let Some((x, y)) = at else { return (((area.0 - size.0) / 2.0).clamp(GAP, x_max), (4.0 * GAP).min(y_max)) };
    let x = (x - size.0 / 2.0).clamp(GAP, x_max);
    let below = y + GAP;
    let y = if below <= y_max { below } else { (y - LINE - GAP - size.1).clamp(GAP, y_max) };
    (x, y)
}

/// The chip's place for a release at `at` in a body of `area` px, at UI scale `scale`.
pub(crate) fn chip_place(at: (f32, f32), area: (f32, f32), scale: f32) -> (f32, f32) {
    place(Some(at), (CHIP_SIZE.0 * scale, CHIP_SIZE.1 * scale), area)
}

/// Which edge of the card is pinned, in px from the body's top or bottom.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Edge {
    /// The card hangs from this distance below the body's top (under the selection).
    Top(f32),
    /// The card stands on this distance above the body's bottom (above the selection).
    Bottom(f32),
}

/// Where the card goes in the body, in px: its left edge, its width, the pinned edge and the most height it may take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CardPlace {
    /// Left edge.
    pub x: f32,
    /// Width (the card's own, or less in a narrow body).
    pub width: f32,
    /// The pinned edge.
    pub edge: Edge,
    /// The room it has from that edge to the far edge of the body.
    pub max_height: f32,
}

/// The card's place for the point `at` in a body of `area` px, at UI scale `scale`: under the point when the card at its
/// tallest fits there, else above it when it fits there, else on the side with more room. Without a point it hangs
/// near the top, centered.
pub(crate) fn card_place(at: Option<(f32, f32)>, area: (f32, f32), scale: f32) -> CardPlace {
    let width = (CARD_WIDTH * scale).min(area.0 - 2.0 * GAP).max(0.0);
    let height = CARD_MAX_HEIGHT * scale;
    let x_max = (area.0 - width - GAP).max(GAP);
    let room = |edge: Edge| match edge {
        Edge::Top(top) => (area.1 - top - GAP).max(0.0),
        Edge::Bottom(bottom) => (area.1 - bottom - GAP).max(0.0),
    };
    let (x, edge) = match at {
        None => (((area.0 - width) / 2.0).clamp(GAP, x_max), Edge::Top(4.0 * GAP)),
        Some((x, y)) => {
            let below = Edge::Top((y + GAP).clamp(GAP, (area.1 - GAP).max(GAP)));
            let above = Edge::Bottom((area.1 - (y - LINE - GAP)).clamp(GAP, (area.1 - GAP).max(GAP)));
            let edge = if room(below) >= height || room(below) >= room(above) { below } else { above };
            ((x - width / 2.0).clamp(GAP, x_max), edge)
        }
    };
    CardPlace { x, width, edge, max_height: room(edge) }
}

/// The point to place a list row's comments card at (`card_place`'s `at`), in px from the body's top left: just under
/// the row whose bottom is at `row_bottom`, lined up with the start of the text column (its end when `mirror`); the
/// column is at most `column_max` px wide at scale 1 and centered in a body `viewport` px wide, with `inset` px of
/// padding on each side at scale 1.
pub(crate) fn list_card_at(
    viewport: f32,
    column_max: f32,
    inset: f32,
    row_bottom: f32,
    scale: f32,
    mirror: bool,
) -> (f32, f32) {
    let column = viewport.min(column_max * scale);
    let (start, end) = ((viewport - column) / 2.0 + inset * scale, (viewport + column) / 2.0 - inset * scale);
    let half = (CARD_WIDTH * scale).min(viewport - 2.0 * GAP) / 2.0;
    (if mirror { end - half } else { start + half }, row_bottom)
}

/// The point to place a comments card at (`card_place`'s `at`) so it opens under a passage: its left edge at the
/// passage's start `x`, its top under `bottom` (the bottom of the passage's last line), both in px from the body's top
/// left, in a body `area_width` px wide.
pub(crate) fn under_passage(x: f32, bottom: f32, area_width: f32, scale: f32) -> (f32, f32) {
    let width = (CARD_WIDTH * scale).min(area_width - 2.0 * GAP).max(0.0);
    (x + width / 2.0, bottom)
}

/// `quote` cut to `max_chars` characters with `…` at the end when longer: the ellipsis for a quote drawn one character
/// at a time (right-to-left letters), which the text system cannot cut for us.
pub(crate) fn clip_quote(quote: &str, max_chars: usize) -> String {
    if quote.chars().count() <= max_chars {
        return quote.to_string();
    }
    let mut clipped: String = quote.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// One line of text for a `width` px (at UI scale `ui_scale`) slot: as it is, unless it has a right-to-left letter;
/// such a line is drawn one character at a time (`bidi_label`), so its ellipsis is put in by hand.
pub(crate) fn fit_rtl(line: &str, width: f32, ui_scale: f32) -> String {
    if !line.chars().any(app_core::bidi::is_rtl_letter) {
        return line.to_string();
    }
    let fits = (width / (QUOTE_CHAR * ui_scale)).max(4.0) as usize;
    clip_quote(line, fits.saturating_sub(4))
}

/// About how wide one character of the quote is, in px at UI scale 1 (it is drawn in the small text size).
const QUOTE_CHAR: f32 = 7.0;

/// What a key does while the comment card is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CardKey {
    /// Esc: close the card.
    Close,
    /// Ctrl+Enter (Cmd on macOS): Send comment.
    Send,
    /// Enter or Shift+Enter: a new line.
    NewLine,
    /// Ctrl+V (Cmd on macOS): paste, keeping line breaks.
    Paste,
    /// Anything else: an editing key for the field, or nothing.
    Field,
}

/// Where a key pressed in a focused preview goes: to the card while it is open (the pane's own keys, such as Ctrl+W,
/// Ctrl+D, Delete and Ctrl+Z, never see it then), else to the pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyRoute {
    /// The card takes it.
    Card(CardKey),
    /// The pane's own handling.
    Pane,
}

/// The route of `keystroke` with the card open or not.
pub(crate) fn route_key(card_open: bool, keystroke: &Keystroke) -> KeyRoute {
    if !card_open {
        return KeyRoute::Pane;
    }
    let m = keystroke.modifiers;
    let plain = !(m.control || m.alt || m.platform);
    KeyRoute::Card(match keystroke.key.as_str() {
        "escape" if !m.modified() => CardKey::Close,
        "enter" if m == Modifiers::secondary_key() => CardKey::Send,
        "enter" if plain => CardKey::NewLine,
        "v" if m == Modifiers::secondary_key() => CardKey::Paste,
        _ => CardKey::Field,
    })
}

/// The label of a keystroke on this platform (`Ctrl+M`, `⌘M`).
fn key_label(keystroke: Option<&str>) -> Option<String> {
    keystroke.map(|keystroke| shortcuts::label(Some(keystroke), Platform::current()))
}

/// The "Add a comment" chip at `origin` (px in the body), with the `addComment` key when it has one. A press opens the
/// card. `generation` keys its fade, so a new release fades in again.
pub(crate) fn chip(
    origin: (f32, f32),
    keystroke: Option<&str>,
    generation: u64,
    animate: bool,
    theme: &Theme,
    cx: &mut Context<PreviewView>,
) -> gpui::AnyElement {
    let chip = div()
        .id(("comment-chip", generation))
        .occlude()
        .flex()
        .items_center()
        .gap(theme.ui(6.))
        .px(theme.ui(11.))
        .py(theme.ui(5.))
        .rounded(px(RADIUS_SMALL))
        .bg(rgb(theme.tokens.accent))
        .text_color(rgb(theme.tokens.on_accent))
        .font_family(UI_FONT)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                cx.emit(PreviewEvent::Focused);
                this.open_card(window, cx);
            }),
        )
        .child(svg().path(COMMENT_ICON).size(theme.ui(13.)).text_color(rgb(theme.tokens.on_accent)))
        .child("Add a comment")
        .when_some(key_label(keystroke), |chip, key| {
            chip.child(div().opacity(0.65).font_weight(FontWeight::MEDIUM).child(key))
        });
    // The fade moves the element itself (relative), so the place is set on a wrapper.
    div()
        .absolute()
        .left(px(origin.0))
        .top(px(origin.1))
        .child(fade_in(chip, ("comment-chip-fade", generation), FadeKind::Card, animate))
        .into_any_element()
}

/// What the card shows besides its own state.
pub(crate) struct CardLook {
    /// Where it goes in the body.
    pub place: CardPlace,
    /// The buttons' states.
    pub buttons: CardButtons,
    /// Show the amber bypass line.
    pub bypass: bool,
    /// The preview is focused, so the field shows its caret.
    pub focused: bool,
    /// `window.rightToLeft`, for the quote.
    pub right_to_left: bool,
    /// Keys the fade-in: one per opened card.
    pub generation: u64,
    /// Fade in (`animateUi` on and the window active).
    pub animate: bool,
}

/// The comment card for `card`.
pub(crate) fn card(
    card: &CommentCard,
    look: CardLook,
    theme: &Theme,
    cx: &mut Context<PreviewView>,
) -> gpui::AnyElement {
    let quote = format!("“{}”", fit_rtl(&one_line(&card.anchor.quote), look.place.width, theme.ui_scale));
    let send_key = key_label(Some(if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" }));
    let editing = card.editing.is_some();
    let verb = if editing { "saves" } else { "sends" };
    let hint = format!("{} {verb} · Esc cancels", send_key.unwrap_or_default());
    let CardButtons { add, send, reason } = look.buttons;
    let add_reason = reason.clone().filter(|_| !add && !card.field.text().trim().is_empty());
    let buttons: Vec<gpui::Stateful<gpui::Div>> = if editing {
        vec![
            button("comment-cancel", "Cancel", CardAction::Cancel, true, None, theme, cx),
            button("comment-save", "Save", CardAction::Save, add, add_reason, theme, cx),
        ]
    } else {
        vec![
            button("comment-add", "Add comment", CardAction::Add, add, add_reason, theme, cx),
            button("comment-send", "Send comment", CardAction::Send, send, reason, theme, cx),
        ]
    };
    let element = div()
        .id(("comment-card", look.generation))
        .w(px(look.place.width))
        .max_h(px(look.place.max_height))
        .overflow_hidden()
        .occlude()
        .p(theme.ui(12.))
        .flex()
        .flex_col()
        .gap(theme.ui(10.))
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
        .child(
            div()
                .pl(theme.ui(8.))
                .border_l(px(3.))
                .border_color(rgb(theme.tokens.accent))
                .text_xs()
                .text_color(rgb(theme.tokens.muted))
                .truncate()
                .child(bidi_label(&quote, look.right_to_left)),
        )
        .child(text_area(&card.field, look.focused, theme, cx))
        .when(look.bypass && !editing, |el| el.child(div().text_xs().text_color(rgb(amber(theme))).child(BYPASS_LINE)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme.ui(8.))
                .child(div().flex_1().min_w_0().text_xs().text_color(rgb(theme.tokens.muted)).child(hint))
                .children(buttons),
        );
    placed(look.place, fade_in(element, ("comment-card-fade", look.generation), FadeKind::Card, look.animate))
}

/// The amber of the bypass line and of sent comments: the Needs input dot.
pub(crate) fn amber(theme: &Theme) -> u32 {
    theme.tone(app_core::session_tree::Tone::NeedsInput).dot
}

/// What a button of the card does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CardAction {
    /// Add comment.
    Add,
    /// Send comment (primary).
    Send,
    /// Save an edited comment (primary).
    Save,
    /// Close the card without saving.
    Cancel,
}

/// One of the card's buttons: the primary ones (Send comment, Save) in the accent fill; dimmed and inert when not
/// `enabled`; `reason` as its hover line.
fn button(
    id: &'static str,
    label: &'static str,
    action: CardAction,
    enabled: bool,
    reason: Option<String>,
    theme: &Theme,
    cx: &mut Context<PreviewView>,
) -> gpui::Stateful<gpui::Div> {
    let primary = matches!(action, CardAction::Send | CardAction::Save);
    let (bg, ink) =
        if primary { (Some(theme.tokens.accent), theme.tokens.on_accent) } else { (None, theme.tokens.text) };
    let border = if primary { theme.tokens.accent } else { theme.tokens.line };
    div()
        .id(id)
        .flex_none()
        .px(theme.ui(12.))
        .h(theme.ui(28.))
        .flex()
        .items_center()
        .rounded(px(RADIUS_SMALL))
        .border_1()
        .border_color(rgb(border))
        .when_some(bg, |el, bg| el.bg(rgb(bg)))
        .text_color(rgb(ink))
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .when(!enabled, |el| el.opacity(0.45))
        .when(enabled, |el| {
            el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| match action {
                CardAction::Add => this.submit_card(false, cx),
                CardAction::Send | CardAction::Save => this.submit_card(true, cx),
                CardAction::Cancel => this.close_card(cx),
            }))
        })
        .when_some(reason, |el, reason| el.tooltip(hover_card::tooltip(plain_card(&reason))))
        .child(label)
}

/// What the comments card shows besides the comments.
pub(crate) struct ThreadLook {
    /// Where it goes in the body.
    pub place: CardPlace,
    /// Edit, Delete and Reopen can be used (the host is connected).
    pub can_change: bool,
    /// `window.rightToLeft`, for the comments' text and Claude's notes.
    pub right_to_left: bool,
    /// Keys the fade-in: one per opened card.
    pub generation: u64,
    /// Fade in (`animateUi` on and the window active).
    pub animate: bool,
}

/// The card of the comments on a passage or a block (a highlight or a margin marker was clicked), oldest first: each
/// with its time and state tag, its text, Claude's note when resolved, and Edit and Delete (open) or Reopen and Delete
/// (resolved).
pub(crate) fn thread(
    comments: &[&Comment],
    look: ThreadLook,
    theme: &Theme,
    cx: &mut Context<PreviewView>,
) -> gpui::AnyElement {
    let now = now_ms();
    let green = state_color(CommentState::Resolved, theme);
    let items = comments.iter().enumerate().map(|(n, comment)| {
        let when = |ms: u64| match age(now, ms).as_str() {
            "now" => "now".to_string(),
            short => format!("{short} ago"),
        };
        let note = comment.note.clone().filter(|_| comment.state == CommentState::Resolved);
        let actions: Vec<gpui::Stateful<gpui::Div>> = match comment.state {
            CommentState::Open => {
                let (edit, delete) = (comment.id.clone(), comment.id.clone());
                vec![
                    small_button(("comment-edit", n), "Edit", look.can_change, theme).when(look.can_change, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| this.start_edit(&edit, cx)))
                    }),
                    small_button(("comment-delete", n), "Delete", look.can_change, theme).when(look.can_change, |el| {
                        el.on_click(
                            cx.listener(move |_, _, _, cx| cx.emit(PreviewEvent::DeleteComment(delete.clone()))),
                        )
                    }),
                ]
            }
            CommentState::Resolved => {
                let (id, delete) = (comment.id.clone(), comment.id.clone());
                vec![
                    small_button(("comment-reopen", n), "Reopen", look.can_change, theme).when(look.can_change, |el| {
                        el.on_click(cx.listener(move |_, _, _, cx| cx.emit(PreviewEvent::ReopenComment(id.clone()))))
                    }),
                    small_button(("comment-delete", n), "Delete", look.can_change, theme).when(look.can_change, |el| {
                        el.on_click(
                            cx.listener(move |_, _, _, cx| cx.emit(PreviewEvent::DeleteComment(delete.clone()))),
                        )
                    }),
                ]
            }
            CommentState::Sent => Vec::new(),
        };
        div()
            .flex()
            .flex_col()
            .gap(theme.ui(3.))
            .when(n > 0, |el| el.pt(theme.ui(9.)).border_t_1().border_color(rgb(theme.tokens.line)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.ui(8.))
                    .text_xs()
                    .text_color(rgb(theme.tokens.muted))
                    .child(format!("You · {}", when(comment.created_ms)))
                    .child(state_pill(comment.state, theme)),
            )
            .child(bidi_text(&comment.text, look.right_to_left))
            .when_some(note, |el, note| {
                el.child(
                    div()
                        .mt(theme.ui(4.))
                        .px(theme.ui(9.))
                        .py(theme.ui(7.))
                        .rounded(px(RADIUS_SMALL))
                        .bg(rgb(theme.tokens.surface))
                        .border_l(px(3.))
                        .border_color(rgb(green))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.tokens.muted))
                                .child(format!("Claude · {}", when(comment.resolved_ms.unwrap_or(now)))),
                        )
                        .child(bidi_text(&note, look.right_to_left)),
                )
            })
            .when(!actions.is_empty(), |el| {
                el.child(div().mt(theme.ui(4.)).flex().justify_end().gap(theme.ui(6.)).children(actions))
            })
    });
    let element = div()
        .id(("comment-thread", look.generation))
        .w(px(look.place.width))
        .max_h(px(look.place.max_height))
        .overflow_y_scroll()
        .occlude()
        .p(theme.ui(12.))
        .flex()
        .flex_col()
        .gap(theme.ui(0.))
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
        .children(items);
    placed(look.place, fade_in(element, ("comment-thread-fade", look.generation), FadeKind::Card, look.animate))
}

/// `card` at `place` in the body. The fade moves the card itself (relative), so the place is set on a wrapper.
fn placed(place: CardPlace, card: gpui::AnyElement) -> gpui::AnyElement {
    div()
        .absolute()
        .left(px(place.x))
        .map(|el| match place.edge {
            Edge::Top(top) => el.top(px(top)),
            Edge::Bottom(bottom) => el.bottom(px(bottom)),
        })
        .child(card)
        .into_any_element()
}

/// A small outlined button of the comments card (Edit, Delete, Reopen); dimmed and inert when not `enabled`.
fn small_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    enabled: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .px(theme.ui(9.))
        .h(theme.ui(22.))
        .flex()
        .items_center()
        .rounded(px(RADIUS_SMALL))
        .border_1()
        .border_color(rgb(theme.tokens.line))
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .when(!enabled, |el| el.opacity(0.45))
        .when(enabled, |el| el.cursor_pointer().hover(|style| style.bg(rgb(theme.tokens.surface))))
        .child(label)
}

/// The multi-line field: wrapped text with the selection highlighted and a caret at the cursor while `focused`. A
/// press places the cursor (two clicks a word, three all).
fn text_area(field: &TextField, focused: bool, theme: &Theme, cx: &mut Context<PreviewView>) -> gpui::Div {
    let area = div()
        .relative()
        .min_h(theme.ui(FIELD_HEIGHT))
        .max_h(theme.ui(4.0 * FIELD_HEIGHT))
        .overflow_hidden()
        .p(theme.ui(8.))
        .rounded(px(RADIUS_SMALL))
        .bg(rgb(theme.tokens.terminal))
        .border_1()
        .border_color(rgb(theme.tokens.accent))
        .cursor_text();
    let caret = |theme: &Theme| div().flex_none().w(px(1.)).h(theme.ui(16.)).bg(rgb(theme.tokens.accent));
    if field.text().is_empty() {
        return area
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .when(focused, |row| row.child(caret(theme)))
                    .child(div().text_color(rgb(theme.tokens.muted)).child("Write a comment…")),
            );
    }
    let highlights = field.selection().map(|range| {
        (
            range,
            HighlightStyle {
                background_color: Some(rgba((theme.tokens.accent << 8) | 0x55).into()),
                ..Default::default()
            },
        )
    });
    let text = StyledText::new(SharedString::from(field.text().to_string())).with_highlights(highlights);
    let (press_layout, caret_layout) = (text.layout().clone(), text.layout().clone());
    let (cursor, accent) = (field.cursor(), theme.tokens.accent);
    area.on_mouse_down(
        MouseButton::Left,
        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            let offset = press_layout.index_for_position(event.position).unwrap_or_else(|ix| ix);
            this.press_card_field(offset, event.click_count, cx);
        }),
    )
    .child(div().whitespace_normal().child(text))
    .when(focused, |area| {
        area.child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    if let Some(at) = caret_layout.position_for_index(cursor) {
                        let height = caret_layout.line_height();
                        window.paint_quad(fill(Bounds::new(at, size(px(1.), height)), rgb(accent)));
                    }
                },
            )
            .absolute()
            .size_full(),
        )
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_card_under_a_passage_starts_where_the_passage_does() {
        let (x, y) = under_passage(600.0, 140.0, 1500.0, 1.0);
        let place = card_place(Some((x, y)), (1500.0, 900.0), 1.0);
        assert_eq!(place.x, 600.0, "its left edge at the passage's start");
        assert_eq!(place.edge, Edge::Top(140.0 + GAP), "just under the passage's last line");
        let near_edge = card_place(Some(under_passage(1400.0, 140.0, 1500.0, 1.0)), (1500.0, 900.0), 1.0);
        assert!(near_edge.x + near_edge.width <= 1500.0 - GAP, "kept inside the body");
    }

    #[test]
    fn a_list_rows_card_lines_up_with_the_text_column_under_the_row() {
        // A 1500 px body: the 980 px column starts at 260, the text 16 px in; the card's center is half its width on.
        let (x, y) = list_card_at(1500.0, 980.0, 16.0, 120.0, 1.0, false);
        assert_eq!((x, y), (260.0 + 16.0 + CARD_WIDTH / 2.0, 120.0));
        let (x, _) = list_card_at(1500.0, 980.0, 16.0, 120.0, 1.0, true);
        assert_eq!(x, 1240.0 - 16.0 - CARD_WIDTH / 2.0, "right to left: lined up with the column's end");
        let place = card_place(Some((x, 120.0)), (1500.0, 900.0), 1.0);
        assert!(place.x + place.width <= 1240.0 && place.x >= 260.0, "the card stays over the column");
    }

    use super::*;

    #[test]
    fn card_buttons_state() {
        let away = SendBlock::HostAway("devbox: Reconnecting".into());
        let none = SendBlock::NoSession;
        let reason = |block: &SendBlock| Some(block.reason());
        for (text, block, add, send, why) in [
            ("", None, false, false, None),
            ("  \n ", None, false, false, None),
            ("ok", Some(&away), false, false, reason(&away)),
            ("ok", Some(&none), true, false, reason(&none)),
            ("", Some(&none), false, false, reason(&none)),
            ("ok", None, true, true, None),
        ] {
            assert_eq!(card_buttons(text, block), CardButtons { add, send, reason: why }, "{text:?} {block:?}");
        }
    }

    #[test]
    fn keys_go_to_the_card_while_it_is_open() {
        let key = |text: &str| Keystroke::parse(text).unwrap();
        let secondary = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };
        for text in ["ctrl-w", "ctrl-d", "ctrl-z", "delete", "a", "ctrl-c"] {
            assert_eq!(route_key(true, &key(text)), KeyRoute::Card(CardKey::Field), "{text} never reaches the pane");
            assert_eq!(route_key(false, &key(text)), KeyRoute::Pane, "{text} without a card");
        }
        assert_eq!(route_key(true, &key("escape")), KeyRoute::Card(CardKey::Close));
        assert_eq!(route_key(true, &key(&format!("{secondary}-enter"))), KeyRoute::Card(CardKey::Send));
        assert_eq!(route_key(true, &key("enter")), KeyRoute::Card(CardKey::NewLine));
        assert_eq!(route_key(true, &key("shift-enter")), KeyRoute::Card(CardKey::NewLine));
        assert_eq!(route_key(true, &key(&format!("{secondary}-v"))), KeyRoute::Card(CardKey::Paste));
    }

    #[test]
    fn the_card_is_as_wide_as_placed_and_fits_its_tallest_height() {
        let narrow = card_place(Some((100.0, 50.0)), (300.0, 900.0), 1.0);
        assert_eq!((narrow.x, narrow.width), (GAP, 300.0 - 2.0 * GAP), "a narrow body: the card shrinks to fit");
        let below = card_place(Some((300.0, 100.0)), (800.0, 900.0), 1.0);
        assert_eq!(below.edge, Edge::Top(110.0));
        assert!(below.max_height >= CARD_MAX_HEIGHT, "room for the tallest card under the selection");
        let above = card_place(Some((300.0, 700.0)), (800.0, 900.0), 1.0);
        assert_eq!(above.edge, Edge::Bottom(900.0 - (700.0 - LINE - GAP)), "no room under it: above the selection");
        assert!(above.max_height >= CARD_MAX_HEIGHT);
        let tight = card_place(Some((300.0, 150.0)), (800.0, 400.0), 1.0);
        assert_eq!(tight.edge, Edge::Top(160.0), "neither fits: the side with more room");
        assert_eq!(tight.max_height, 400.0 - 160.0 - GAP, "and never past the edge");
        assert_eq!(card_place(None, (800.0, 900.0), 1.0).edge, Edge::Top(4.0 * GAP));
    }

    #[test]
    fn a_long_quote_gets_an_ellipsis() {
        assert_eq!(clip_quote("שלום עולם", 20), "שלום עולם");
        assert_eq!(clip_quote("שלום עולם", 5), "שלום…");
        assert_eq!(clip_quote("abc", 0), "…");
    }

    #[test]
    fn only_a_right_to_left_line_is_clipped_by_hand() {
        let long = "abc ".repeat(100);
        assert_eq!(fit_rtl(&long, 70.0, 1.0), long, "left-to-right text keeps the shaper's ellipsis");
        // 70 px holds 10 characters; 4 go to the quote marks and the ellipsis.
        assert_eq!(fit_rtl(&"שלום ".repeat(10), 70.0, 1.0), "שלום …");
        assert_eq!(fit_rtl("שלום", 70.0, 1.0), "שלום", "a short line stays whole");
    }

    #[test]
    fn the_quote_is_one_line() {
        assert_eq!(one_line("  once its\ncreator \t approves "), "once its creator approves");
    }

    #[test]
    fn a_box_goes_under_the_point_and_stays_inside() {
        let area = (600.0, 400.0);
        assert_eq!(place(Some((300.0, 100.0)), (200.0, 30.0), area), (200.0, 110.0), "centered under the point");
        assert_eq!(place(Some((20.0, 100.0)), (200.0, 30.0), area).0, GAP, "kept off the left edge");
        assert_eq!(place(Some((590.0, 100.0)), (200.0, 30.0), area).0, 390.0, "kept off the right edge");
        let (_, y) = place(Some((300.0, 380.0)), (200.0, 30.0), area);
        assert_eq!(y, 380.0 - LINE - GAP - 30.0, "above the line when there is no room under it");
        assert_eq!(place(None, (200.0, 30.0), area), (200.0, 4.0 * GAP), "no point: near the top, centered");
        assert_eq!(place(Some((10.0, 10.0)), (800.0, 30.0), area).0, GAP, "wider than the body: at the left edge");
    }
}
