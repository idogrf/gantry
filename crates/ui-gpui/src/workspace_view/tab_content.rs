use super::layout::{CARD_PAD, content_frame};
use super::{PANE_GAP, WorkspaceView};

use app_core::attention::without_claude_glyph;
use app_core::launcher::{self, LauncherItem};
use app_core::preview::ItemsButton;
use app_core::split_tree::{self, Axis, NodeId};
use app_core::theme_colors::mix;
use app_core::workspace::{DirBadge, MAX_PANES_PER_TAB};
use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, Div, DragMoveEvent, FontWeight, IntoElement, MouseButton,
    MouseDownEvent, Pixels, Point, Window, canvas, div, prelude::*, px, relative, rgb, rgba, svg,
};
use protocol::host::HostId;
use protocol::message::SessionStatus;

use app_core::menus::{self, MenuAction, MenuEntry, MenuItem};
use app_core::session_tree::{Tone, Unseen, display_path, leaf_tone, status_tone, tone_word};
use app_core::shortcuts::{self, Platform};

use crate::assets::{CLOSE_ICON, FILE_ICON, PROMPT_ICON, SPLIT_DOWN_ICON, SPLIT_RIGHT_ICON};
use crate::context_menu::OpenMenu;
use crate::hover_card::{self, HoverCard};
use crate::launcher_view::{FolderRow, star};
use crate::pane_drag::{DraggedFile, DraggedPane};
use crate::settings_store::SettingsStore;
use crate::theme::{
    RADIUS, RADIUS_LARGE, RADIUS_SMALL, Theme, container_icon, dir_badge, globe_icon, pane_marker, pin_icon,
    shell_tile, side_line, ssh_icon, sweeping, theme, working_sweep,
};

impl WorkspaceView {
    /// The split right and split down buttons in the top right corner of a pane's terminal area (so under its
    /// header): visible while the pane is hovered or focused, or while its popup is open.
    fn split_buttons(
        &self,
        leaf: NodeId,
        index: usize,
        focused: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let settings = cx.global::<SettingsStore>().settings();
        let popup_open = self.pane_menu.as_ref().is_some_and(|menu| {
            matches!(
                menu.items.first(),
                Some(MenuItem::Entry(MenuEntry { action: MenuAction::SplitPane { leaf: open, .. }, .. })) if *open == leaf
            )
        });
        let group = format!("pane-card-{index}");
        let can_split = self.workspace.can_split();
        let button = |axis: Axis, label: &'static str, shortcut: &'static str, icon: &'static str| {
            let platform = Platform::current();
            let title = match shortcuts::current(shortcut, &settings.shortcuts, platform) {
                Some(keystroke) => format!("{label} ({})", shortcuts::label(Some(&keystroke), platform)),
                None => label.to_string(),
            };
            let title = if can_split { title } else { format!("{title} ({MAX_PANES_PER_TAB} panes max)") };
            let card = HoverCard {
                title,
                status: None,
                dir: None,
                container: false,
                host: None,
                folder: None,
                files: None,
                chrome: false,
            };
            div()
                .id((label, index))
                .flex_none()
                .size(theme.ui(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(RADIUS_SMALL - 2.))
                .when(can_split, |button| button.cursor_pointer().hover(|style| style.bg(rgb(theme.tokens.raised))))
                .tooltip(hover_card::tooltip(card))
                .child(svg().path(icon).size(theme.ui(14.)).text_color(rgb(theme.tokens.muted)).opacity(if can_split {
                    1.
                } else {
                    0.35
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        if can_split {
                            this.open_pane_menu(leaf, axis, event.position + gpui::point(px(0.), px(14.)), window, cx);
                        }
                        // Keep focus on the popup: the workspace's tracked focus must not take it back.
                        window.prevent_default();
                        cx.stop_propagation();
                    }),
                )
        };
        let close_title = {
            let platform = Platform::current();
            match shortcuts::current("closePane", &settings.shortcuts, platform) {
                Some(keystroke) => format!("Close pane ({})", shortcuts::label(Some(&keystroke), platform)),
                None => "Close pane".to_string(),
            }
        };
        let close_card = HoverCard {
            title: close_title,
            status: None,
            dir: None,
            container: false,
            host: None,
            folder: None,
            files: None,
            chrome: false,
        };
        let danger = theme.tokens.danger;
        div()
            .absolute()
            .top(px(2.))
            .right(px(4.))
            .flex()
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(RADIUS_SMALL))
            // 70 % of the terminal color behind all buttons, so they read over text.
            .bg(rgba((theme.tokens.terminal << 8) | 0xb3))
            .opacity(if focused || popup_open { 1. } else { 0. })
            .group_hover(group, |style| style.opacity(1.))
            .child(button(Axis::Horizontal, "Split right", "splitRightClaude", SPLIT_RIGHT_ICON))
            .child(button(Axis::Vertical, "Split down", "splitDownClaude", SPLIT_DOWN_ICON))
            .child(div().w(px(1.)).h(theme.ui(14.)).bg(rgb(theme.tokens.line)).self_center())
            .child(
                div()
                    .id(("Close pane", index))
                    .flex_none()
                    .size(theme.ui(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(RADIUS_SMALL - 2.))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgba((danger << 8) | 0x24)))
                    .tooltip(hover_card::tooltip(close_card))
                    .child(svg().path(CLOSE_ICON).size(theme.ui(14.)).text_color(rgba((danger << 8) | 0xc7)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            this.confirm_close(vec![leaf], window, cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        }),
                    ),
            )
    }

    /// The Items button of `leaf` (the `Files` chip when `title_bar`, else the icon alone for a pane header), or none
    /// when `items_state` has none. A click opens or closes the preview of its Claude pane.
    pub(super) fn items_button_of(
        &self,
        leaf: NodeId,
        id: impl Into<gpui::ElementId>,
        title_bar: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let (claude, state) = self.items_state(leaf, cx)?;
        let open = self.workspace.preview_of(claude).is_some();
        let settings = cx.global::<SettingsStore>().settings();
        let platform = Platform::current();
        let title = match shortcuts::current("openPreview", &settings.shortcuts, platform) {
            _ if open => "Close preview".to_string(),
            Some(keystroke) => format!("Open preview ({})", shortcuts::label(Some(&keystroke), platform)),
            None => "Open preview".to_string(),
        };
        let look = if title_bar { ItemsLook::Chip } else { ItemsLook::Icon };
        Some(items_button_element(
            id,
            state,
            title,
            look,
            theme,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                this.toggle_preview_for(claude, window, cx);
                window.prevent_default();
                cx.stop_propagation();
            }),
        ))
    }

    /// Open the Claude / Terminal popup of pane `leaf`'s split button at `position`.
    fn open_pane_menu(
        &mut self,
        leaf: NodeId,
        axis: Axis,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.pane_menu = Some(OpenMenu::new(menus::split_menu(leaf, axis), position, focus));
        cx.notify();
    }

    /// The screen with no tabs: what a session is, the recent folders of every host to start one in, and the other ways in.
    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx).clone();
        let settings = cx.global::<SettingsStore>().settings().clone();
        let platform = Platform::current();
        let key = |action: &str| {
            shortcuts::current(action, &settings.shortcuts, platform).map(|key| shortcuts::label(Some(&key), platform))
        };
        let home = std::env::home_dir();
        let hosts: Vec<HostId> = self.ssh_hosts.iter().map(|entry| HostId::named(&entry.name)).collect();
        let cached = self.welcome_items.borrow().clone();
        let items = cached.unwrap_or_else(|| {
            let items = launcher::welcome_items(&self.recent_folders(cx), home.as_deref(), &settings.favorites, &hosts);
            *self.welcome_items.borrow_mut() = Some(items.clone());
            items
        });
        let rows = items.iter().enumerate().filter_map(|(index, item)| {
            let LauncherItem::Dir { host, path, favorite, exists } = item else { return None };
            let (host, path, dimmed) = (host.clone(), path.clone(), !exists);
            let group = format!("welcome-row-{index}");
            let lead = star(*favorite, &theme);
            let row = FolderRow {
                host: &host,
                path: &path,
                home: home.as_deref(),
                host_tag: Some(self.client(&host).is_some()),
                lead,
                selected: false,
                dimmed,
            };
            let start = (!dimmed).then(|| {
                div()
                    .flex_none()
                    .h(theme.ui(22.))
                    .px(theme.ui(10.))
                    .flex()
                    .items_center()
                    .rounded(px(RADIUS_SMALL))
                    .bg(rgb(theme.tokens.accent))
                    .text_color(rgb(theme.tokens.on_accent))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .opacity(0.)
                    .group_hover(group.clone(), |style| style.opacity(1.))
                    .child("Start")
                    .into_any_element()
            });
            let row = row.render(&theme, ("welcome-row", index), start.into_iter().collect()).group(group);
            Some(if dimmed {
                row
            } else {
                row.on_click(cx.listener(move |this, _, window, cx| {
                    // A start waits for the daemon's container answer; a second click would open a second session.
                    if this.pending_opens.is_empty() {
                        this.open_folder(host.clone(), path.clone(), true, None, None, window, cx)
                    }
                }))
            })
        });
        let rows: Vec<_> = rows.collect();
        let has_rows = !rows.is_empty();
        let action = |id: &'static str, title: &'static str, sub: String, claude: bool| {
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .p(theme.ui(14.))
                .flex()
                .flex_col()
                .gap(theme.ui(2.))
                .rounded(px(RADIUS))
                .border_1()
                .border_color(rgb(theme.tokens.line))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme.tokens.raised)).border_color(rgb(theme.tokens.accent)))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_xs().text_color(rgb(theme.tokens.muted)).child(sub))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if claude { this.show_recents(None, window, cx) } else { this.show_launcher(false, window, cx) }
                }))
        };
        let continue_sub = match key("openRecents") {
            Some(key) => format!("Pick up a past session · {key}"),
            None => "Pick up a past session".into(),
        };
        div()
            .id("welcome")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .py(theme.ui(48.))
            .text_sm()
            .child(
                div()
                    .w(theme.ui(560.))
                    .max_w_full()
                    .px(theme.ui(16.))
                    .flex()
                    .flex_col()
                    .gap(theme.ui(16.))
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Start a Claude session"))
                    .child(
                        div()
                            .text_color(rgb(theme.tokens.muted))
                            .child("Claude works inside a folder. Pick the project you want it to work on."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .rounded(px(RADIUS_LARGE))
                            .border_1()
                            .border_color(rgb(theme.tokens.line))
                            .bg(rgb(theme.tokens.surface))
                            .overflow_hidden()
                            .when(has_rows, |card| {
                                card.child(
                                    div()
                                        .px(theme.ui(16.))
                                        .py(theme.ui(10.))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme.tokens.muted))
                                        .child("Recent folders"),
                                )
                                .children(rows)
                            })
                            .child(
                                div()
                                    .id("welcome-choose")
                                    .h(theme.ui(40.))
                                    .px(theme.ui(16.))
                                    .flex()
                                    .items_center()
                                    .when(has_rows, |foot| foot.border_t_1().border_color(rgb(theme.tokens.line)))
                                    .text_color(rgb(theme.tokens.accent))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(theme.tokens.raised)))
                                    .child(if has_rows { "Choose another folder…" } else { "Choose a folder…" })
                                    .on_click(cx.listener(|this, _, window, cx| this.show_launcher(true, window, cx))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(theme.ui(12.))
                            .child(action("welcome-continue", "Resume a conversation", continue_sub, true))
                            .child(action(
                                "welcome-terminal",
                                "Open a terminal",
                                "A plain shell, no Claude".into(),
                                false,
                            )),
                    )
                    .children(key("openLauncher").map(|key| {
                        div()
                            .text_xs()
                            .text_color(rgb(theme.tokens.muted))
                            .child(format!("Anywhere in Gantry, {key} starts a new session."))
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_active_tab(&self, animate: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let Some(tab) = self.workspace.active_tab().filter(|_| !self.active_tab_off_screen()) else {
            return self.render_welcome(cx);
        };
        self.welcome_items.take(); // rebuilt when the screen shows again
        if tab.settings {
            return match self.settings.clone() {
                Some(page) => div().id("tab-content").flex_1().min_h_0().w_full().child(page).into_any_element(),
                None => div().flex_1().into_any_element(),
            };
        }
        let multiple = tab.root.leaves().len() > 1;
        let layout = tab.root.layout(self.final_region());
        let drawn = self.drawn_rects();
        let animating = self.pane_anim.is_some() || self.panel_anim.is_some();
        let entering = self.pane_anim.as_ref().and_then(|anim| anim.entering);
        let size = self.content_bounds.size;
        // A file dragged in from the OS is a drag too, but not a pane's: only a pane drag gets the overlay.
        let dragging_pane = self.pane_dragging;
        div()
            .id("tab-content")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            // The entering pane slides in from beyond the tab's edge.
            .when(animating, |content| content.overflow_hidden())
            .child({
                let view = cx.entity();
                let resized = move |bounds: Bounds<Pixels>, _: &mut Window, cx: &mut App| {
                    view.update(cx, |this, _| {
                        // A window resize ends a split or close animation at its end.
                        if this.content_bounds.size != bounds.size {
                            this.cancel_pane_anim();
                        }
                        this.content_bounds = bounds
                    })
                };
                canvas(resized, |_, _, _, _| {}).absolute().size_full()
            })
            .children(layout.into_iter().zip(drawn).enumerate().filter_map(|(index, ((leaf, end), (_, rect)))| {
                // A preview leaf draws its own view; every other leaf its terminal.
                let preview = self.previews.get(&leaf).map(|slot| slot.view.clone());
                let view = match &preview {
                    Some(_) => None,
                    None => Some(self.slots.get(&leaf)?.view.clone()),
                };
                let focused = leaf == tab.focused;
                let title = self
                    .workspace
                    .leaf_name(leaf)
                    .map_or_else(|| view.as_ref().map_or_else(String::new, |view| view.read(cx).title()), String::from);
                let status = self.workspace.leaf_status(leaf, self.sidebar.read(cx).sessions()).cloned();
                let title = if status.is_some() { without_claude_glyph(&title).to_string() } else { title };
                let shell = self.workspace.leaf_shell(leaf, self.sidebar.read(cx).sessions());
                let unseen = self.unseen_of(leaf);
                let offline = self.leaf_offline(leaf);
                let paused = self.workspace.is_paused(leaf);
                let container = self.workspace.leaves.get(&leaf).is_some_and(|entry| entry.launch.container.is_some());
                let host = self.workspace.leaves.get(&leaf).and_then(|leaf| leaf.host.remote_name().map(String::from));
                let chrome = self.leaf_chrome(leaf);
                let dir = self.leaf_dir_badge(leaf, cx);
                let project = self.leaf_project_color(leaf, cx);
                let marker = self.workspace.leaf_color(leaf).map(|tint| tint.value(theme.preset));
                let git_chip = self.git_chip_of(leaf, ("git-chip-pane", index), &theme, cx);
                // Only a split tab's pane has a header to put it in.
                let items_button = (multiple && preview.is_none())
                    .then(|| self.items_button_of(leaf, ("items-pane", index), false, &theme, cx))
                    .flatten();
                let folder = self
                    .workspace
                    .leaves
                    .get(&leaf)
                    .map(|entry| display_path(&entry.launch.cwd, std::env::home_dir().as_deref()));
                let last_prompt_settings = cx.global::<SettingsStore>().settings().last_prompt;
                let last_prompt = if last_prompt_settings.enabled && preview.is_none() {
                    self.workspace.leaf_last_prompt(leaf, self.sidebar.read(cx).sessions()).map(str::to_string)
                } else {
                    None
                };
                // While a pane is being dragged, an overlay takes the pointer from the terminal and tracks the drop.
                let overlay = dragging_pane.then(|| {
                    div()
                        .id(("pane-drop", index))
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<DraggedPane>, _, cx| {
                            this.drag_over_pane(leaf, event, cx)
                        }))
                        .on_drop(cx.listener(move |this, dragged: &DraggedPane, window, cx| {
                            this.drop_pane(dragged.leaf, leaf, window, cx)
                        }))
                        .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<DraggedFile>, _, cx| {
                            this.drag_file_over_pane(leaf, event, cx)
                        }))
                        .on_drop(cx.listener(move |this, dragged: &DraggedFile, window, cx| {
                            this.drop_file(&dragged.file, leaf, window, cx)
                        }))
                });
                // The entering pane keeps its final size and moves; every other pane's card follows its drawn rectangle.
                let entering_axis = entering.filter(|(new, _)| *new == leaf).map(|(_, axis)| axis);
                let rect = entering_axis.map_or(rect, |axis| split_tree::slide_rect(rect, end, axis));
                Some(
                    div()
                        .absolute()
                        .left(relative(rect.x))
                        .top(relative(rect.y))
                        .w(relative(rect.w))
                        .h(relative(rect.h))
                        .p(px(PANE_GAP / 2.))
                        .child(
                            // A rounded card; the terminal sits inside its padding, clear of the corners. While a split
                            // or close animates, a surviving card resizes and clips its content, which keeps its final
                            // size (one resize, not one per frame); the entering card is already at its final size.
                            div()
                                .size_full()
                                .group(format!("pane-card-{index}"))
                                .p(px(CARD_PAD))
                                .rounded(px(RADIUS_LARGE))
                                .bg(rgb(theme.tokens.terminal))
                                .border_2()
                                .border_color(rgb(if focused && multiple {
                                    theme.tokens.accent
                                } else {
                                    theme.tokens.line
                                }))
                                .when(animating && entering_axis.is_none(), |card| card.overflow_hidden())
                                .child({
                                    let content = div().flex().flex_col();
                                    let content = if animating && entering_axis.is_none() {
                                        let [left, top, w, h] =
                                            content_frame(end, size.width.into(), size.height.into());
                                        content.absolute().left(px(left)).top(px(top)).w(px(w)).h(px(h))
                                    } else {
                                        content.size_full()
                                    };
                                    content
                                        .when(multiple && preview.is_none(), |pane| {
                                            pane.child(pane_header(
                                                index,
                                                leaf,
                                                title,
                                                status,
                                                shell,
                                                unseen,
                                                offline,
                                                paused,
                                                animate,
                                                container,
                                                chrome,
                                                host,
                                                dir,
                                                folder,
                                                project,
                                                marker,
                                                items_button,
                                                git_chip,
                                                &theme,
                                            ))
                                        })
                                        .when_some(last_prompt, |pane, text| {
                                            pane.child(prompt_card(
                                                text,
                                                multiple,
                                                last_prompt_settings.size,
                                                last_prompt_settings.color,
                                                &theme,
                                            ))
                                        })
                                        .child(match (preview, view) {
                                            (Some(preview), _) => div().relative().flex_1().min_h_0().child(preview),
                                            (None, view) => div()
                                                .relative()
                                                .flex_1()
                                                .min_h_0()
                                                .children(view)
                                                .child(self.split_buttons(leaf, index, focused, &theme, cx)),
                                        })
                                }),
                        )
                        .children(overlay),
                )
            }))
            .children(self.pane_drop_preview(tab, &theme, cx))
            .children(self.render_git_panel(&theme, cx))
            .children(tab.root.dividers(self.drawn_region()).into_iter().map(|divider| {
                let handle = div().id(("divider", divider.split as usize)).absolute();
                let handle = match divider.axis {
                    Axis::Horizontal => handle
                        .left(relative(divider.area.x + divider.area.w * divider.ratio))
                        .top(relative(divider.area.y))
                        .h(relative(divider.area.h))
                        .w(px(6.))
                        .ml(px(-3.))
                        .cursor(CursorStyle::ResizeLeftRight),
                    Axis::Vertical => handle
                        .top(relative(divider.area.y + divider.area.h * divider.ratio))
                        .left(relative(divider.area.x))
                        .w(relative(divider.area.w))
                        .h(px(6.))
                        .mt(px(-3.))
                        .cursor(CursorStyle::ResizeUpDown),
                };
                handle.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.dragging = Some(divider);
                        cx.stop_propagation();
                    }),
                )
            }))
            .on_mouse_move(cx.listener(Self::drag_divider))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.dragging.take().is_some() {
                        this.save(cx);
                    }
                }),
            )
            .into_any_element()
    }
}

/// Your last prompt in a card above a Claude pane's terminal: a fixed two lines, clipped with an ellipsis, on a
/// tint of `color` (the theme's accent when unset) with a rounded bar of it inset on the left (GPUI clips to a
/// rectangle, so a bar at the edge would poke out of the rounded corners). `size` is the text size.
fn prompt_card(text: String, multiple: bool, size: f32, color: Option<u32>, theme: &Theme) -> Div {
    let color = color.unwrap_or(theme.tokens.accent);
    let line = (size * 1.38).round();
    div()
        .relative()
        .flex_none()
        .h(theme.ui(line * 2. + 20.))
        .mb(px(6.))
        .when(multiple, |card| card.mt(px(6.)))
        .px(theme.ui(14.))
        .py(theme.ui(9.))
        .flex()
        .items_center()
        .gap(theme.ui(10.))
        .overflow_hidden()
        .rounded(px(RADIUS_SMALL))
        .bg(rgb(mix(color, theme.tokens.surface, 0.18)))
        .border_1()
        .border_color(rgb(mix(color, theme.tokens.line, 0.55)))
        .child(div().absolute().left(px(5.)).top(px(8.)).bottom(px(8.)).w(px(3.)).rounded_full().bg(rgb(color)))
        .child(svg().path(PROMPT_ICON).flex_none().size(theme.ui(size)).text_color(rgb(color)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme.ui(size))
                .line_height(theme.ui(line))
                .text_color(rgb(theme.tokens.text))
                .line_clamp(2)
                .text_ellipsis()
                .child(text),
        )
}

/// A split pane's header: filled like its tab, with the session's status in words.
#[allow(clippy::too_many_arguments)]
fn pane_header(
    index: usize,
    leaf: NodeId,
    title: String,
    status: Option<SessionStatus>,
    shell: bool,
    unseen: Unseen,
    offline: bool,
    paused: bool,
    animate: bool,
    container: bool,
    chrome: bool,
    host: Option<String>,
    dir: Option<DirBadge>,
    folder: Option<String>,
    project: Option<u32>,
    marker: Option<u32>,
    items_button: Option<gpui::Stateful<Div>>,
    git_chip: Option<gpui::Stateful<Div>>,
    theme: &Theme,
) -> impl IntoElement {
    let tone = leaf_tone(status.as_ref(), shell, unseen, offline, paused);
    let colors = tone.map(|tone| theme.tone(tone));
    let pin = (!offline && status_tone(status.as_ref(), shell, unseen) == Tone::Unread)
        .then(|| pin_icon(colors.map_or(theme.tokens.text, |colors| colors.dot), theme));
    let sweep = tone.is_some_and(|tone| sweeping(tone, animate, true));
    let card = HoverCard {
        title: title.clone(),
        status: tone.map(|tone| tone_word(tone).to_string()),
        dir: dir.clone(),
        container,
        host: host.clone(),
        folder,
        files: None,
        chrome,
    };
    div()
        .id(("pane-header", index))
        .tooltip(hover_card::tooltip(card))
        .on_drag(DraggedPane { leaf, title: title.clone() }, |dragged: &DraggedPane, _offset, _window, cx: &mut App| {
            cx.new(|_| dragged.clone())
        })
        .relative()
        .flex_none()
        .h(theme.ui(28.))
        .mb(theme.ui(4.))
        .when(project.is_some(), |header| header.pl(theme.ui(if marker.is_some() { 28. } else { 16. })))
        .when(project.is_none(), |header| header.pl(theme.ui(if marker.is_some() { 18. } else { 12. })))
        .pr_3()
        .flex()
        .items_center()
        .gap_2()
        .rounded(px(RADIUS_SMALL))
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .bg(rgb(colors.and_then(|colors| colors.fill).unwrap_or(theme.tokens.raised)))
        .text_color(rgb(colors.map_or(theme.tokens.text, |colors| colors.ink)))
        .when(sweep, |header| header.child(working_sweep(("sweep-pane", index), px(RADIUS_SMALL), theme)))
        .when_some(project, |header, color| header.child(side_line(color, theme)))
        .when_some(marker, |header, color| {
            header.child(pane_marker(color, if project.is_some() { 12. } else { 4. }, theme))
        })
        .children(pin)
        .child(div().flex_1().min_w_0().truncate().child(title))
        .children(items_button)
        .children(git_chip)
        .when(chrome, |header| header.child(globe_icon(colors.map_or(theme.tokens.text, |colors| colors.ink), theme)))
        .when(container, |header| {
            header.child(container_icon(colors.map_or(theme.tokens.text, |colors| colors.ink), theme))
        })
        .when(host.is_some(), |header| {
            header.child(ssh_icon(colors.map_or(theme.tokens.text, |colors| colors.ink), theme))
        })
        .when(tone == Some(Tone::Shell), |header| {
            header.child(shell_tile(("shell-tile-pane", index), theme.ui(20.), theme, animate))
        })
        .children(dir.map(|badge| dir_badge(&badge, theme)))
}

/// How the Items button is drawn.
#[derive(Clone, Copy)]
pub(super) enum ItemsLook {
    /// The icon alone in a square box (the pane header).
    Icon,
    /// The icon and the word `Files` in the git chip's look (the title bar).
    Chip,
}

/// The Items button: the file icon, with the word `Files` for [`ItemsLook::Chip`]. Lit (accent border and tint)
/// while the preview is open; a dot at the top right when `state.dot`. `on_down` runs on a left press.
pub(super) fn items_button_element(
    id: impl Into<gpui::ElementId>,
    state: ItemsButton,
    title: String,
    look: ItemsLook,
    theme: &Theme,
    on_down: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<Div> {
    let accent = theme.tokens.accent;
    let card = HoverCard {
        title,
        status: None,
        dir: None,
        container: false,
        host: None,
        folder: None,
        files: None,
        chrome: false,
    };
    let button = div()
        .id(id)
        .relative()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .when(state.lit, |button| button.bg(rgba((accent << 8) | 0x24)))
        .tooltip(hover_card::tooltip(card));
    let ink = if state.lit { accent } else { theme.tokens.muted };
    let button = match look {
        ItemsLook::Icon => button
            .size(theme.ui(22.))
            .rounded(px(RADIUS_SMALL - 2.))
            .border_color(if state.lit { rgb(accent) } else { rgba(0) })
            .child(svg().path(FILE_ICON).size(theme.ui(14.)).text_color(rgb(ink))),
        ItemsLook::Chip => button
            .h(theme.ui(20.))
            .px(theme.ui(8.))
            .gap(theme.ui(5.))
            .rounded(px(RADIUS_SMALL))
            .border_color(if state.lit { rgb(accent) } else { rgb(theme.tokens.line) })
            .text_xs()
            .font_weight(FontWeight::NORMAL)
            .text_color(rgb(if state.lit { accent } else { theme.tokens.text }))
            .child(svg().path(FILE_ICON).flex_none().size(theme.ui(12.)).text_color(rgb(ink)))
            .child("Files"),
    };
    let button = button.when(state.dot, |button| {
        button.child(
            div().absolute().top(theme.ui(1.)).right(theme.ui(1.)).size(theme.ui(7.)).rounded_full().bg(rgb(accent)),
        )
    });
    button
        .cursor_pointer()
        .when(!state.lit, |button| button.hover(|style| style.bg(rgb(theme.tokens.raised))))
        .on_mouse_down(MouseButton::Left, on_down)
}
