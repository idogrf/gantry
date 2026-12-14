//! Page layout, zoom and loading order for the PDF view in the preview pane (pure, no drawing).

use std::ops::Range;

/// Smallest zoom, in percent.
pub const ZOOM_MIN: u16 = 50;
/// Largest zoom, in percent.
pub const ZOOM_MAX: u16 = 400;
/// One zoom step, in percent.
pub const ZOOM_STEP: u16 = 10;
/// Space between pages (and above the first and below the last) at a UI scale of 1.
pub const PAGE_GAP: f32 = 12.0;
/// Pages rendered ahead of the visible ones, in the scrolling direction.
pub const AHEAD: usize = 3;
/// Pages rendered behind the visible ones, against the scrolling direction.
pub const BEHIND: usize = 1;

/// Height over width of a page whose size is unknown (A4).
const DEFAULT_ASPECT: f32 = 1.414;
/// The most a page's height may be over its width, or its width over its height; a page outside it is laid out like
/// a page with no size.
const MAX_ASPECT: f32 = 50.0;

/// The next zoom in a direction: the next multiple of [`ZOOM_STEP`], clamped to the range.
pub fn zoom_step(zoom: u16, larger: bool) -> u16 {
    let next = if larger {
        (zoom / ZOOM_STEP + 1) * ZOOM_STEP
    } else {
        zoom.div_ceil(ZOOM_STEP).saturating_sub(1) * ZOOM_STEP
    };
    next.clamp(ZOOM_MIN, ZOOM_MAX)
}

/// Where one page sits in the scrolled column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slot {
    /// Distance from the column's top to the slot's top.
    pub top: f32,
    /// Distance from the column's left edge to the slot's left edge (the slot is centered).
    pub x: f32,
    /// Slot width.
    pub width: f32,
    /// Slot height.
    pub height: f32,
}

/// The column of pages: one slot per page, top to bottom.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfLayout {
    /// One slot per page.
    pub slots: Vec<Slot>,
    /// The column's height, including the gap above the first and below the last page.
    pub total_height: f32,
    /// The column's width: the fit width, or the widest slot when that is wider.
    pub content_width: f32,
    /// The gap between slots, already scaled.
    pub gap: f32,
}

/// A page's height over its width, when it is a usable size: both sides finite and positive, and the aspect within
/// 1/[`MAX_ASPECT`] … [`MAX_ASPECT`].
fn aspect(&(w, h): &(f32, f32)) -> Option<f32> {
    let aspect = h / w;
    (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 && (1.0 / MAX_ASPECT..=MAX_ASPECT).contains(&aspect))
        .then_some(aspect)
}

/// Lay the pages out. Each page's own width fits `fit_width` at 100%, then `zoom` percent applies; a page with no
/// usable size (see `aspect`) takes the aspect of the first good page (A4 when none).
pub fn layout(pages_pt: &[(f32, f32)], fit_width: f32, zoom: u16, ui_scale: f32) -> PdfLayout {
    let gap = PAGE_GAP * ui_scale;
    let scale = f32::from(zoom) / 100.0;
    let fallback = pages_pt.iter().find_map(aspect).unwrap_or(DEFAULT_ASPECT);
    let width = fit_width * scale;
    let sizes: Vec<(f32, f32)> = pages_pt.iter().map(|p| (width, width * aspect(p).unwrap_or(fallback))).collect();
    let content_width = sizes.iter().fold(fit_width, |m, &(w, _)| m.max(w));
    let mut top = gap;
    let mut slots = Vec::with_capacity(sizes.len());
    for (width, height) in sizes {
        slots.push(Slot { top, x: (content_width - width) / 2.0, width, height });
        top += height + gap;
    }
    let total_height = if slots.is_empty() { 0.0 } else { top };
    PdfLayout { slots, total_height, content_width, gap }
}

/// The pages to draw for a viewport: every slot within one gap of it, so a page just below the fold counts.
pub fn visible(layout: &PdfLayout, scroll_top: f32, viewport_h: f32) -> Range<usize> {
    let (from, to) = (scroll_top - layout.gap, scroll_top + viewport_h + layout.gap);
    let mut shown = layout.slots.iter().enumerate().filter(|(_, s)| s.top + s.height > from && s.top < to);
    let Some((first, _)) = shown.next() else { return 0..0 };
    let last = shown.next_back().map_or(first, |(i, _)| i);
    first..last + 1
}

/// The page counter, `"3 / 12"`: the first page showing at least half the viewport, else the first visible one.
pub fn counter(layout: &PdfLayout, scroll_top: f32, viewport_h: f32) -> String {
    let count = layout.slots.len();
    let range = visible(layout, scroll_top, viewport_h);
    if range.is_empty() {
        return format!("0 / {count}");
    }
    let bottom = scroll_top + viewport_h;
    let shows = |s: &Slot| (s.top + s.height).min(bottom) - s.top.max(scroll_top);
    let page = range.clone().find(|&i| shows(&layout.slots[i]) >= viewport_h / 2.0).unwrap_or(range.start);
    format!("{} / {count}", page + 1)
}

/// A place in the document that survives a relayout: a page and how far down it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    /// Page index.
    pub page: usize,
    /// Fraction of the page's height, 0..=1.
    pub fraction: f32,
}

/// The anchor at the viewport's top (a position in a gap anchors to the top of the next page).
pub fn anchor_at(layout: &PdfLayout, scroll_top: f32) -> Anchor {
    let Some(last) = layout.slots.len().checked_sub(1) else { return Anchor { page: 0, fraction: 0.0 } };
    for (page, s) in layout.slots.iter().enumerate() {
        if scroll_top < s.top {
            return Anchor { page, fraction: 0.0 };
        }
        if scroll_top < s.top + s.height {
            let fraction = (scroll_top - s.top) / s.height;
            return Anchor { page, fraction: if fraction.is_finite() { fraction } else { 0.0 } };
        }
    }
    Anchor { page: last, fraction: 1.0 }
}

/// The scroll position of an anchor (page clamped to the last slot); the caller clamps it to the scrollable range.
pub fn scroll_for(layout: &PdfLayout, anchor: Anchor) -> f32 {
    let Some(last) = layout.slots.len().checked_sub(1) else { return 0.0 };
    let s = &layout.slots[anchor.page.min(last)];
    // A bad fraction would make `0 * inf` or NaN: the page's top then.
    let fraction = if anchor.fraction.is_finite() { anchor.fraction.clamp(0.0, 1.0) } else { 0.0 };
    s.top + fraction * s.height
}

/// Which way the user is scrolling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Toward later pages.
    Down,
    /// Toward earlier pages.
    Up,
}

/// The pages to have rendered, in priority order: the visible ones top to bottom, then up to [`AHEAD`] in
/// `direction`, then [`BEHIND`] the other way.
pub fn wanted(visible: Range<usize>, count: usize, direction: Direction) -> Vec<usize> {
    let end = visible.end.min(count);
    let start = visible.start.min(end);
    let mut pages: Vec<usize> = (start..end).collect();
    let after = |n: usize| (end..count).take(n);
    let before = |n: usize| (0..start).rev().take(n);
    match direction {
        Direction::Down => {
            pages.extend(after(AHEAD));
            pages.extend(before(BEHIND));
        }
        Direction::Up => {
            pages.extend(before(AHEAD));
            pages.extend(after(BEHIND));
        }
    }
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: (f32, f32) = (612.0, 792.0);

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.1
    }

    #[test]
    fn zoom_steps() {
        assert_eq!(zoom_step(100, true), 110);
        assert_eq!(zoom_step(400, true), 400);
        assert_eq!(zoom_step(50, false), 50);
        assert_eq!(zoom_step(55, false), 50);
    }

    #[test]
    fn layout_uniform() {
        let l = layout(&[LETTER; 3], 600.0, 100, 1.0);
        for s in &l.slots {
            assert!(near(s.height, 776.5), "{}", s.height);
        }
        assert!(near(l.slots[0].top, 12.0));
        assert!(near(l.slots[1].top, 800.5));
        assert!(near(l.slots[2].top, 1589.0));
        assert!(near(l.total_height, 2377.5), "{}", l.total_height);
    }

    #[test]
    fn layout_mixed_sizes() {
        let l = layout(&[LETTER, (792.0, 612.0)], 600.0, 100, 1.0);
        assert!(near(l.slots[0].height, 776.5));
        assert!(near(l.slots[1].height, 463.6), "{}", l.slots[1].height);
        assert!(near(l.slots[1].top, l.slots[0].top + l.slots[0].height + 12.0));
    }

    #[test]
    fn degenerate_pages() {
        let l = layout(&[(0.0, 0.0), LETTER], 600.0, 100, 1.0);
        for s in &l.slots {
            assert!(s.height.is_finite() && s.height > 0.0 && s.top.is_finite());
        }
        assert!(near(l.slots[0].height, l.slots[1].height));
        let none = layout(&[(f32::NAN, 5.0)], 600.0, 100, 1.0);
        assert!(near(none.slots[0].height, 600.0 * 1.414));
        let empty = layout(&[], 600.0, 100, 1.0);
        assert_eq!(empty.total_height, 0.0);
        assert_eq!(counter(&empty, 0.0, 800.0), "0 / 0");
    }

    #[test]
    fn extreme_aspect_is_clamped() {
        let l = layout(&[(1.0, 1e30), (1e30, 1.0), (f32::INFINITY, 1.0), LETTER], 600.0, 100, 1.0);
        for s in &l.slots {
            assert!(s.height.is_finite() && s.height <= 50.0 * s.width, "{}", s.height);
            assert!(near(s.height, 776.5), "{}", s.height);
        }
        assert!(l.total_height.is_finite());
        // 50 to 1 is still a usable page.
        assert!(near(layout(&[(10.0, 500.0)], 600.0, 100, 1.0).slots[0].height, 30_000.0));
        let only = layout(&[(1.0, 1e30)], 600.0, 100, 1.0);
        assert!(near(only.slots[0].height, 600.0 * 1.414));
    }

    #[test]
    fn scroll_for_stays_finite() {
        let l = layout(&[LETTER], 600.0, 100, 1.0);
        for fraction in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 7.0] {
            let top = scroll_for(&l, Anchor { page: 0, fraction });
            assert!(top.is_finite() && top <= l.total_height, "{top}");
        }
        let empty = layout(&[], 600.0, 100, 1.0);
        assert_eq!(scroll_for(&empty, Anchor { page: 3, fraction: f32::NAN }), 0.0);
        let degenerate = layout(&[(0.0, 0.0), (f32::NAN, f32::INFINITY)], 600.0, 100, 1.0);
        assert!(scroll_for(&degenerate, anchor_at(&degenerate, 5_000.0)).is_finite());
    }

    #[test]
    fn visible_and_counter() {
        let l = layout(&[LETTER; 3], 600.0, 100, 1.0);
        assert_eq!(visible(&l, 0.0, 800.0), 0..2);
        assert_eq!(counter(&l, 0.0, 800.0), "1 / 3");
        assert_eq!(counter(&l, 900.0, 800.0), "2 / 3");
    }

    #[test]
    fn wanted_order() {
        assert_eq!(wanted(2..4, 10, Direction::Down), [2, 3, 4, 5, 6, 1]);
        assert_eq!(wanted(2..4, 10, Direction::Up), [2, 3, 1, 0, 4]);
        assert_eq!(wanted(8..10, 10, Direction::Down), [8, 9, 7]);
    }

    #[test]
    fn anchor_survives_fewer_pages() {
        let l = layout(&[LETTER; 3], 600.0, 100, 1.0);
        let top = scroll_for(&l, Anchor { page: 9, fraction: 0.5 });
        assert!(near(top, l.slots[2].top + l.slots[2].height / 2.0));
        let a = anchor_at(&l, l.slots[1].top + l.slots[1].height / 4.0);
        assert_eq!(a.page, 1);
        assert!(near(a.fraction, 0.25));
        assert_eq!(scroll_for(&layout(&[], 600.0, 100, 1.0), a), 0.0);
    }

    #[test]
    fn zoom_200_doubles_width() {
        let at = |z| layout(&[LETTER; 2], 600.0, z, 1.0);
        assert!(near(at(200).content_width, 2.0 * at(100).content_width));
        assert!(near(at(200).slots[0].x, 0.0));
        assert!(near(at(50).slots[0].x, 150.0));
    }
}
