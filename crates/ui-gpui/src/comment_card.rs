//! The preview's comment card and its "Add a comment" chip, drawn over the markdown body: the quoted passage, a
//! multi-line text field, **Add comment** and **Send comment**; the pure rules for the buttons and the placement.

use app_core::comment_anchor::Anchor;
use app_core::comments::SendBlock;
use app_core::shortcuts::{self, Platform};
use app_core::text_field::TextField;
use gpui::{
    Bounds, Context, FontWeight, HighlightStyle, MouseButton, MouseDownEvent, SharedString, StyledText, canvas, div,
    fill, prelude::*, px, rgb, rgba, size, svg,
};

use crate::assets::COMMENT_ICON;
use crate::hover_card;
use crate::preview_view::{PreviewEvent, PreviewView, bidi_label, plain_card};
use crate::theme::{FadeKind, RADIUS, RADIUS_SMALL, Theme, UI_FONT, fade_in};

/// The card's width in px at UI scale 1 (the mockup's).
const CARD_WIDTH: f32 = 380.0;
/// The card's height in px at UI scale 1 with a short comment, used to keep it inside the body (the field grows).
const CARD_HEIGHT: f32 = 190.0;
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

/// A comment being written on a passage of the active markdown file. It lives in the preview view, so it keeps its text
/// across model updates; it closes when the active file changes.
pub(crate) struct CommentCard {
    /// The passage it is on.
    pub anchor: Anchor,
    /// The comment's text.
    pub field: TextField,
    /// Where it opens, relative to the markdown body (the release that showed the chip); `None` = near the top.
    pub at: Option<(f32, f32)>,
}

impl CommentCard {
    /// An empty card on `anchor`, opened at `at`.
    pub(crate) fn new(anchor: Anchor, at: Option<(f32, f32)>) -> Self {
        Self { anchor, field: TextField::default(), at }
    }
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

/// The card's place in a body of `area` px, at UI scale `scale`.
pub(crate) fn card_place(at: Option<(f32, f32)>, area: (f32, f32), scale: f32) -> (f32, f32) {
    let width = (CARD_WIDTH * scale).min(area.0 - 2.0 * GAP);
    place(at, (width, CARD_HEIGHT * scale), area)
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
        .absolute()
        .left(px(origin.0))
        .top(px(origin.1))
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
    fade_in(chip, ("comment-chip-fade", generation), FadeKind::Card, animate)
}

/// What the card shows besides its own state.
pub(crate) struct CardLook {
    /// Where it goes (px in the body).
    pub origin: (f32, f32),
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
    let quote = format!("“{}”", one_line(&card.anchor.quote));
    let send_key = key_label(Some(if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" }));
    let hint = format!("{} sends · Esc cancels", send_key.unwrap_or_default());
    let CardButtons { add, send, reason } = look.buttons;
    let add_reason = reason.clone().filter(|_| !add && !card.field.text().trim().is_empty());
    let element = div()
        .id(("comment-card", look.generation))
        .absolute()
        .left(px(look.origin.0))
        .top(px(look.origin.1))
        .w(theme.ui(CARD_WIDTH))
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
        .when(look.bypass, |el| el.child(div().text_xs().text_color(rgb(amber(theme))).child(BYPASS_LINE)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme.ui(8.))
                .child(div().flex_1().text_xs().text_color(rgb(theme.tokens.muted)).child(hint))
                .child(button("comment-add", "Add comment", false, add, add_reason, theme, cx))
                .child(button("comment-send", "Send comment", true, send, reason, theme, cx)),
        );
    fade_in(element, ("comment-card-fade", look.generation), FadeKind::Card, look.animate)
}

/// The amber of the bypass line: the Needs input dot.
fn amber(theme: &Theme) -> u32 {
    theme.tone(app_core::session_tree::Tone::NeedsInput).dot
}

/// One of the card's buttons: Send comment (`send`, the primary one, in the accent fill) or Add comment; dimmed and
/// inert when not `enabled`; `reason` as its hover line. A click submits the card.
fn button(
    id: &'static str,
    label: &'static str,
    send: bool,
    enabled: bool,
    reason: Option<String>,
    theme: &Theme,
    cx: &mut Context<PreviewView>,
) -> gpui::Stateful<gpui::Div> {
    let primary = send;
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
        .when(enabled, |el| el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.submit_card(send, cx))))
        .when_some(reason, |el, reason| el.tooltip(hover_card::tooltip(plain_card(&reason))))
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
