//! The sidebar: the Active list (every pane and every Claude session running outside Gantry, by project), colored
//! by what each needs, with a fuzzy filter.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use app_core::gantry_project::{self, Assign, ProjectError};
use app_core::host_state::{HostDot, hosts_summary};
use app_core::hosts_fold::HostsFold;
use app_core::menus::{self, MenuAction, MenuContext};
use app_core::preview::{FileCounts, chip_shown, files_line};
use app_core::session_tree::{
    self, Activation, ActiveInput, Arrivals, DragSource, DropAt, DropCue, GroupEdges, PaneEntry, ProjectItems,
    ProjectOrder, ProjectRoots, Row, RowKey, RowKind, TabEntry, Tone, display_path, drop_cue, hover_at, labels,
    placed_order, project_items, reorder, session_title, shown_order, zone_folder,
};
use app_core::sessions::SessionStore;
use app_core::sidebar_compact::tile_letter;
use app_core::sidebar_order::SidebarOrder;
use app_core::split_tree::NodeId;
use app_core::text_field::TextField;
use app_core::theme_colors::{ToneColors, marked_border};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, DragMoveEvent, EventEmitter, FocusHandle, Focusable, FontWeight,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollStrategy, Stateful, Task,
    UniformListDecoration, UniformListScrollHandle, Window, div, prelude::*, px, relative, rgb, rgba, svg,
    uniform_list,
};
use protocol::host::{HostId, split_project_key};
use protocol::message::SessionInfo;

use crate::assets::{
    CHEVRON_DOWN_ICON, CHEVRON_RIGHT_ICON, CLOSE_ICON, CONTAINER_ICON, EYE_ICON, FILE_ICON, FOLDER_ICON, GLOBE_ICON,
    LAYERS_ICON, PAUSE_ICON, PLAY_ICON, SSH_ICON,
};
use crate::context_menu::{self, OpenMenu};
use crate::field;
use crate::git_scrollbar::Extent;
use crate::hover_card::{self, HostsCard, HoverCard, Lead, lead, line_width};
use crate::pane_drag::DraggedPane;
use crate::preview_view::bidi_label;
use crate::settings_store::{SettingsStore, dir_badge_for, shortcut_label};
use crate::theme::{
    RADIUS, RADIUS_TILE, ROW_CHIP, ROW_CHIP_GAP, ROW_CHIP_GLYPH, Theme, UI_FONT, container_icon, dir_badge, globe_icon,
    group_tint, pane_marker, pill_sweep, pin_icon, quiet_chip, shell_dot, shell_tile, side_line, ssh_icon, sweeping,
    theme, working_sweep,
};

/// The width of the pill that shows a project's state, three dots wide.
const PILL_WIDTH: f32 = 24.0;

/// Every row is this tall (the list is uniform); session rows draw a pill inside it.
const ROW_HEIGHT: f32 = 39.0;
/// Empty space above and below a row's fill inside its slot; two neighbours are twice this far apart.
const ROW_PAD_Y: f32 = 2.0;
/// Space left of a project heading's fill, inside the group.
const HEADING_INSET: f32 = 10.0;
/// Space left of a session's (or tab's, or pane's) fill, inside the group. Its bar and text sit further in the fill
/// (`lined`) than the heading's name, so the fill starts 5 px, not 10, right of the heading's.
const SESSION_INSET: f32 = 15.0;
/// The same for a row in a split-tab group, which is indented under the split tab's heading.
const TAB_INSET: f32 = 37.0;
/// The least width the hairline in a project heading is drawn at.
const MIN_RULE: f32 = 16.0;
/// Space left of a compact tile's fill inside the row's own padding (the row's `PILL_INSET` comes on top).
const TILE_EDGE: f32 = 3.0;
/// Width of the ring around the selected row.
const RING: f32 = 2.0;
/// Empty space between the ring and the selected row's fill, besides `PILL_INSET`.
const RING_GAP: f32 = 1.0;
/// How far a row's fill is pulled in from its slot on every side; the ring stays where the slot puts it.
const PILL_INSET: f32 = 2.0;
/// Ages ("5m") and project roots are recomputed this often.
const REFRESH: Duration = Duration::from_secs(30);

/// What an inline rename edits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RenameTarget {
    /// A shell pane, by leaf.
    Pane(NodeId),
    /// A tab, by index.
    Tab(usize),
}

/// The inline name field of a Gantry project.
struct ProjectEdit {
    /// The project being renamed (its display name); `None` = a new project.
    from: Option<String>,
    field: TextField,
    /// Why the name was refused, while the field still holds it.
    error: Option<ProjectError>,
}

/// What the sidebar asks the workspace to do.
#[derive(Clone, Debug, PartialEq)]
pub enum SidebarEvent {
    /// Focus or resume what a row stands for; `split` = as a split of the focused pane.
    Activate {
        /// What to do.
        activation: Activation,
        /// Open as a split instead of a new tab.
        split: bool,
    },
    /// A right-click menu entry was picked.
    Menu(MenuAction),
    /// Open the right-click menu of tab `index` (a tab heading was right-clicked).
    TabMenu {
        /// The tab.
        index: usize,
        /// Where the menu opens.
        position: Point<Pixels>,
    },
    /// The inline rename was confirmed; an empty `name` clears the name.
    Rename {
        /// What was renamed.
        target: RenameTarget,
        /// The new name, as typed.
        name: String,
    },
    /// A New button was pressed: open the launcher (Claude first, or terminal first).
    New {
        /// Claude (true) or a terminal.
        claude: bool,
    },
    /// A pane of a split tab was dropped on the sidebar: make it a tab of its own.
    PullOut(NodeId),
    /// The new project button was pressed: show the sidebar with its name field open.
    StartProject,
    /// A name was confirmed for a new Gantry project.
    NewProject(String),
    /// A Gantry project's inline rename was confirmed.
    RenameProject {
        /// The project's display name before.
        from: String,
        /// The new name (checked: not empty, not another project's).
        to: String,
    },
    /// The × of a Gantry project heading was pressed.
    DeleteProject(String),
    /// A pane, tab or session was dropped on a project heading (or inside a Gantry project): `project` is the
    /// Gantry project it goes into, `None` = back to its folder project.
    AssignToProject {
        /// What was dropped.
        source: Assign,
        /// The target Gantry project's display name.
        project: Option<String>,
    },
    /// The user moved a project or a tab: this is the order to save in the layout.
    OrderChanged(SidebarOrder),
    /// Open the recent sessions pop-up.
    OpenRecents,
    /// The toggle button was pressed: collapse the sidebar to its compact column, or expand it.
    ToggleCompact,
    /// Give keyboard focus back to the pane.
    Dismiss,
    /// The Settings row was clicked: show Settings.
    ShowSettings,
    /// The × of the Settings row was clicked: close Settings.
    CloseSettings,
    /// The × of the Git row was clicked: close the git page.
    CloseGit,
    /// The × of an SSH host in the SSH hosts block was clicked.
    DisconnectHost(HostId),
    /// A host row that is not up was clicked: connect it, or open its Install / Update.
    ConnectHost(HostId),
    /// "Add SSH host…" was clicked.
    AddSshHost,
    /// The SSH hosts heading was clicked: the block is now folded (`true`) or open, to be saved.
    HostsCollapsed(bool),
    /// The update pill of an SSH host was clicked, at this window position.
    UpdateHost {
        /// The host.
        host: HostId,
        /// Where the click was, for the card.
        position: Point<Pixels>,
    },
}

/// A configured SSH host in the SSH hosts block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRow {
    /// The host.
    pub host: HostId,
    /// The dot before its name: green when connected.
    pub dot: HostDot,
    /// Its short state, shown while it is not connected ("connecting…", "not connected").
    pub label: Option<String>,
    /// Connected or on its way: the row has an × and a click does nothing.
    pub up: bool,
    /// The update pill's text (`↑ 0.9.1`) while its daemon is older than this Gantry; `None` = no pill.
    pub update: Option<String>,
    /// Its daemon is being updated: "updating…" replaces the pill and the ×.
    pub updating: bool,
}

/// The session sidebar.
pub struct SidebarView {
    focus_handle: FocusHandle,
    sessions: SessionStore,
    panes: Vec<PaneEntry>,
    tabs: Vec<TabEntry>,
    arrivals: Arrivals,
    order: ProjectOrder,
    /// The order the user gave projects and tabs, as saved in the layout.
    saved_order: SidebarOrder,
    /// The movable items of the listed projects (none while a filter is typed).
    items: Rc<Vec<ProjectItems>>,
    /// What a dragged pane or split tab shows over the row it is on.
    drop_hint: Option<DropHint>,
    /// The drop-in zone offered while a pane or split tab is dragged (see `update_zone`).
    zone: Option<Zone>,
    filter: TextField,
    /// The row being renamed and its text field.
    renaming: Option<(RenameTarget, TextField)>,
    /// The Gantry project name being typed: a new project's, or the rename of one.
    project_edit: Option<ProjectEdit>,
    toggled: HashSet<PathBuf>,
    details: Option<String>,
    /// Sessions with an alert the user has not seen.
    unseen: HashSet<String>,
    marked: HashSet<String>,
    /// Sessions that run with Chrome (`Workspace.chrome_sessions`).
    chrome: HashSet<String>,
    /// The Working glow runs: the setting is on and the window is active.
    animate: bool,
    /// Every row with no filter, every project expanded and no details: the order Ctrl+Tab and the title bar use.
    all_rows: Vec<Row>,
    rows: Vec<Row>,
    selected: Option<RowKey>,
    /// The workspace's focused leaf; its row is selected unless the user moved the ring.
    focused_leaf: Option<NodeId>,
    /// The open right-click menu of a row or heading.
    menu: Option<OpenMenu>,
    scroll: UniformListScrollHandle,
    home: Option<PathBuf>,
    /// Project of each directory seen (it stats parent directories; cleared on every refresh).
    roots: ProjectRoots,
    gantry_projects: Vec<String>,
    session_projects: BTreeMap<String, String>,
    /// The Settings tab is open (a row above the list), and is the visible tab.
    settings_open: bool,
    settings_active: bool,
    /// The git page is open: the label of its row (the repo's folder name).
    git_row: Option<String>,
    /// The SSH hosts block above Recent sessions: every configured host.
    hosts: Vec<HostRow>,
    /// Whether the SSH hosts block is folded to one line, by hand or by the sessions list starting to scroll.
    hosts_fold: HostsFold,
    /// What a middle press started on, until the button is released: a row, or the Settings row (`None`).
    middle_pressed: Option<Option<RowKey>>,
    /// How compact the sidebar is drawn: 0 = expanded, 1 = the compact column, between while it animates.
    amount: f32,
    /// What the file chip counts for each session with sent files, by (host, session id).
    file_counts: HashMap<(HostId, String), FileCounts>,
    /// `alerts.fileSent.badge`: off keeps the chip outlined.
    file_badge: bool,
    _refresh: Task<()>,
}

impl EventEmitter<SidebarEvent> for SidebarView {}

impl Focusable for SidebarView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SidebarView {
    /// An empty sidebar; sessions arrive with `set_sessions`.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let refresh = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                // Also forget project roots, so a repository created (or removed) since shows up.
                let refreshed = this.update(cx, |this, cx| {
                    this.roots.clear();
                    this.rebuild(cx);
                });
                if refreshed.is_err() {
                    return;
                }
            }
        });
        let mut sidebar = SidebarView {
            focus_handle: cx.focus_handle(),
            sessions: SessionStore::default(),
            panes: Vec::new(),
            tabs: Vec::new(),
            arrivals: Arrivals::default(),
            order: ProjectOrder::default(),
            saved_order: SidebarOrder::default(),
            items: Rc::new(Vec::new()),
            drop_hint: None,
            zone: None,
            filter: TextField::default(),
            renaming: None,
            project_edit: None,
            toggled: HashSet::new(),
            details: None,
            unseen: HashSet::new(),
            marked: HashSet::new(),
            chrome: HashSet::new(),
            animate: false,
            all_rows: Vec::new(),
            rows: Vec::new(),
            selected: None,
            focused_leaf: None,
            file_counts: HashMap::new(),
            file_badge: true,
            menu: None,
            scroll: UniformListScrollHandle::new(),
            home: std::env::home_dir(),
            roots: ProjectRoots::new(std::env::home_dir()),
            gantry_projects: Vec::new(),
            session_projects: BTreeMap::new(),
            settings_open: false,
            settings_active: false,
            git_row: None,
            hosts: Vec::new(),
            hosts_fold: HostsFold::new(false),
            middle_pressed: None,
            amount: 0.0,
            _refresh: refresh,
        };
        sidebar.rebuild(cx);
        sidebar
    }

    /// Draw the sidebar `amount` of the way to its compact column (0 = expanded, 1 = compact). The rows follow the
    /// filter again, or stop following it, when this crosses half way.
    pub fn set_amount(&mut self, amount: f32, cx: &mut Context<Self>) {
        if self.amount != amount {
            let compact = self.amount > 0.5;
            self.amount = amount;
            if (amount > 0.5) != compact {
                self.rebuild(cx);
            }
            cx.notify();
        }
    }

    /// The filter text the rows follow: none while the sidebar is compact (the text itself is kept).
    fn filter_text(&self) -> &str {
        applied_filter(self.filter.text(), self.amount)
    }

    /// The `>_` button that opens a terminal: `scale` = 1 at full size, 0 collapsed to nothing.
    fn new_terminal_button(
        &self,
        id: &'static str,
        scale: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        div()
            .id(id)
            .flex_none()
            .w(theme.ui(36. * scale))
            .h(theme.ui(36.))
            .overflow_hidden()
            .opacity(scale)
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(RADIUS))
            .border_1()
            .border_color(rgb(theme.tokens.line))
            .text_color(rgb(theme.tokens.muted))
            .text_xs()
            .cursor_pointer()
            .hover(|style| style.text_color(rgb(theme.tokens.text)).bg(rgb(theme.tokens.raised)))
            .child(">_")
            .tooltip(hover_card::tooltip(HoverCard {
                title: "New terminal".into(),
                status: None,
                dir: None,
                container: false,
                host: None,
                folder: None,
                files: None,
                chrome: false,
            }))
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(SidebarEvent::New { claude: false })))
    }

    /// The project a pane belongs to: the Gantry project `gantry` when given, else its directory's (its git
    /// repository, else the directory).
    pub(crate) fn project_of(&self, host: &HostId, cwd: &Path, gantry: Option<&str>) -> PathBuf {
        self.roots.of_member(host, cwd, gantry)
    }

    /// The Gantry projects and the projects sessions were put in.
    pub fn set_projects(
        &mut self,
        projects: Vec<String>,
        session_projects: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        if projects != self.gantry_projects || session_projects != self.session_projects {
            self.gantry_projects = projects;
            self.session_projects = session_projects;
            self.rebuild(cx);
        }
    }

    /// Every Gantry leaf in sidebar order, whatever the filter or collapsed projects hide.
    pub fn leaf_order(&self) -> Vec<NodeId> {
        session_tree::leaves_in_order(&self.all_rows)
    }

    /// The leaves whose rows a collapsed project hides (none while a filter expands every project).
    pub fn collapsed_leaves(&self) -> Vec<NodeId> {
        if self.filter_text().is_empty() { session_tree::hidden_leaves(&self.all_rows, &self.rows) } else { Vec::new() }
    }

    /// The leaves whose session needs input, in sidebar order.
    pub fn needs_input(&self) -> Vec<NodeId> {
        session_tree::needs_input_leaves(&self.all_rows)
    }

    /// The leaf needing input after `focused` in sidebar order, wrapping around.
    pub fn next_needing_input(&self, focused: Option<NodeId>) -> Option<NodeId> {
        session_tree::next_needing_input(&self.all_rows, focused)
    }

    /// The name the sidebar gives the project `root`.
    pub fn project_label(&self, root: &Path) -> Option<String> {
        session_tree::project_label(&self.all_rows, root)
    }

    /// The title of `leaf`'s row.
    pub fn leaf_title(&self, leaf: NodeId) -> Option<String> {
        session_tree::leaf_title(&self.all_rows, leaf)
    }

    /// Starts the SSH hosts block as saved in the layout.
    pub fn set_hosts_collapsed(&mut self, collapsed: bool) {
        self.hosts_fold = HostsFold::new(collapsed);
    }

    /// Whether Settings is open and whether it is the visible tab: its row above the list.
    pub fn set_settings(&mut self, open: bool, active: bool, cx: &mut Context<Self>) {
        if (open, active) != (self.settings_open, self.settings_active) {
            self.settings_open = open;
            self.settings_active = active;
            cx.notify();
        }
    }

    /// Whether the git page is open: its row (labelled `label`) sits under the Settings row.
    pub fn set_git(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        if label != self.git_row {
            self.git_row = label;
            cx.notify();
        }
    }

    /// The daemon's sessions as last received.
    pub fn sessions(&self) -> &SessionStore {
        &self.sessions
    }

    /// Replace the session list of `host`.
    pub fn set_sessions(&mut self, host: &HostId, sessions: Vec<SessionInfo>, cx: &mut Context<Self>) {
        self.sessions.replace(host, sessions);
        self.rebuild(cx);
    }

    /// The hosts the SSH hosts block lists.
    pub fn set_hosts(&mut self, hosts: Vec<HostRow>, cx: &mut Context<Self>) {
        if self.hosts != hosts {
            self.hosts = hosts;
            cx.notify();
        }
    }

    /// The SSH hosts block: a filled card with a heading that folds it, a row per host and "Add SSH host…"; folded, it
    /// is the heading with the number of connected hosts and one status dot.
    fn render_hosts(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let open = !self.hosts_fold.collapsed();
        // A connected host being updated shows the Busy dot on its row but still counts as connected.
        let summary_dot = |row: &HostRow| if row.up && row.label.is_none() { HostDot::Ok } else { row.dot };
        let summary = hosts_summary(&self.hosts.iter().map(summary_dot).collect::<Vec<_>>());
        let pill_color = if summary.connected > 0 { theme.tokens.accent } else { theme.tokens.muted };
        let amount = self.amount;
        let hosts_card = || HostsCard {
            hosts: self
                .hosts
                .iter()
                .map(|row| {
                    (summary_dot(row), row.host.name().to_string(), row.label.clone().unwrap_or("connected".into()))
                })
                .collect(),
        };
        // Compact: one tile with the connected count and the status dot; a click opens the sidebar.
        if amount > 0.5 {
            return div()
                .id("ssh-hosts-tile")
                .flex_none()
                .mx(theme.ui(lerp(12., 6., amount)))
                .mt_2()
                .h(theme.ui(36.))
                .flex()
                .items_center()
                .justify_center()
                .gap(theme.ui(5.))
                .rounded(px(RADIUS))
                .opacity(2. * amount - 1.)
                .cursor_pointer()
                .hover(|style| style.bg(rgba((theme.tokens.raised << 8) | 0x80)))
                .when(summary.total > 0, |tile| {
                    tile.child(
                        div()
                            .flex_none()
                            .h(theme.ui(16.))
                            .px(theme.ui(6.))
                            .flex()
                            .items_center()
                            .rounded_full()
                            .bg(rgba((pill_color << 8) | 0x26))
                            .text_size(theme.ui(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(pill_color))
                            .child(summary.connected.to_string()),
                    )
                    .tooltip(hover_card::tooltip(hosts_card()))
                })
                .child(
                    div()
                        .flex_none()
                        .size(px(7.))
                        .rounded_full()
                        .bg(rgb(crate::context_menu::host_dot_color(theme, summary.dot))),
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::ToggleCompact)))
                .into_any_element();
        }
        let heading = div()
            .id("ssh-hosts-heading")
            .px_2()
            .pt(px(2.))
            .pb_1()
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .text_color(rgb(theme.tokens.muted))
            .cursor_pointer()
            .hover(|style| style.text_color(rgb(theme.tokens.text)))
            .child(div().flex_none().child(if open { "▾" } else { "▸" }))
            .child(div().flex_1().truncate().child("SSH hosts"))
            .when(!open && summary.total > 0, |heading| {
                heading.child(
                    div()
                        .flex_none()
                        .h(theme.ui(16.))
                        .px(theme.ui(6.))
                        .flex()
                        .items_center()
                        .rounded_full()
                        .bg(rgba((pill_color << 8) | 0x26))
                        .text_size(theme.ui(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(pill_color))
                        .child(summary.connected.to_string()),
                )
            })
            .when(!open, |heading| {
                heading.child(
                    div()
                        .flex_none()
                        .size(px(7.))
                        .rounded_full()
                        .bg(rgb(crate::context_menu::host_dot_color(theme, summary.dot))),
                )
            })
            .when(!open && summary.total > 0, |heading| heading.tooltip(hover_card::tooltip(hosts_card())))
            .on_click(cx.listener(|this, _, _, cx| {
                let collapsed = this.hosts_fold.toggle();
                cx.emit(SidebarEvent::HostsCollapsed(collapsed));
                cx.notify();
            }));
        let row_base = |id: (&'static str, usize)| {
            div().id(id).h(theme.ui(28.)).px_2().flex().items_center().gap_2().rounded(px(RADIUS - 2.)).text_xs()
        };
        div()
            .flex_none()
            .mx(theme.ui(lerp(12., 6., amount)))
            .mt_2()
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .rounded(px(RADIUS))
            .opacity(1. - 2. * amount)
            .bg(rgba((theme.tokens.raised << 8) | 0x80))
            .child(heading)
            .when(open, |card| {
                card.children(self.hosts.iter().enumerate().map(|(index, row)| {
                    let host = row.host.clone();
                    let dot = div()
                        .flex_none()
                        .size(px(7.))
                        .rounded_full()
                        .bg(rgb(crate::context_menu::host_dot_color(theme, row.dot)));
                    let name_color = if row.up { theme.tokens.text } else { theme.tokens.muted };
                    let name = div().flex_1().truncate().text_color(rgb(name_color)).child(host.name().to_string());
                    let label = row.label.clone().map(|label| div().text_color(rgb(theme.tokens.muted)).child(label));
                    if row.up {
                        let update = row.update.clone().filter(|_| !row.updating).map(|text| {
                            let host = host.clone();
                            div()
                                .id(("update-host", index))
                                .flex_none()
                                .h(theme.ui(18.))
                                .px(theme.ui(7.))
                                .flex()
                                .items_center()
                                .rounded_full()
                                .border_1()
                                .border_color(rgb(theme.tokens.accent))
                                .text_size(theme.ui(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.tokens.accent))
                                .cursor_pointer()
                                .child(text)
                                .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(SidebarEvent::UpdateHost {
                                        host: host.clone(),
                                        position: event.position(),
                                    });
                                }))
                        });
                        let updating = row
                            .updating
                            .then(|| div().flex_none().text_color(rgb(theme.tokens.muted)).child("updating…"));
                        let close = (!row.updating).then(|| {
                            div()
                                .id(("disconnect-host", index))
                                .size(theme.ui(18.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .text_color(rgb(theme.tokens.muted))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgba(0x00000026)).text_color(rgb(theme.tokens.text)))
                                .child("×")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(SidebarEvent::DisconnectHost(host.clone()));
                                }))
                        });
                        row_base(("ssh-host", index))
                            .child(dot)
                            .child(name)
                            .children(label)
                            .children(update)
                            .children(updating)
                            .children(close)
                    } else {
                        row_base(("ssh-host", index))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme.tokens.raised)))
                            .child(dot)
                            .child(name)
                            .children(label)
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(SidebarEvent::ConnectHost(host.clone()))))
                    }
                }))
                .child(
                    row_base(("ssh-host-add", 0))
                        .cursor_pointer()
                        .text_color(rgb(theme.tokens.muted))
                        .hover(|style| style.bg(rgb(theme.tokens.raised)).text_color(rgb(theme.tokens.text)))
                        .child(div().flex_none().w(px(7.)).child("+"))
                        .child("Add SSH host…")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::AddSshHost))),
                )
            })
            .into_any_element()
    }

    /// Apply a session change of `host`.
    pub fn apply(&mut self, host: &HostId, upserted: Vec<SessionInfo>, removed: &[String], cx: &mut Context<Self>) {
        self.sessions.apply(host, upserted, removed);
        self.rebuild(cx);
    }

    /// Sessions to mark with the unseen badge, and those of them marked unread by hand.
    pub fn set_unseen(&mut self, unseen: HashSet<String>, marked: HashSet<String>, cx: &mut Context<Self>) {
        if unseen != self.unseen || marked != self.marked {
            self.unseen = unseen;
            self.marked = marked;
            self.rebuild(cx);
        }
    }

    /// The sessions that run with Chrome; rebuilds only on change.
    pub fn set_chrome(&mut self, sessions: HashSet<String>, cx: &mut Context<Self>) {
        if sessions != self.chrome {
            self.chrome = sessions;
            self.rebuild(cx);
        }
    }

    /// The sent files of each session and whether the badge setting fills the chip; notifies only on change.
    pub fn set_file_counts(
        &mut self,
        counts: HashMap<(HostId, String), FileCounts>,
        badge: bool,
        cx: &mut Context<Self>,
    ) {
        if counts != self.file_counts || badge != self.file_badge {
            self.file_counts = counts;
            self.file_badge = badge;
            cx.notify();
        }
    }

    /// The workspace's focused leaf: its row gets the selection ring.
    pub fn set_focused(&mut self, leaf: Option<NodeId>, cx: &mut Context<Self>) {
        self.focused_leaf = leaf;
        self.selected =
            leaf.and_then(|leaf| session_tree::row_of_leaf(&self.rows, leaf)).map(|index| self.rows[index].key());
        cx.notify();
    }

    /// The order saved in the layout: where projects and tabs sit until the user moves them.
    pub fn set_saved_order(&mut self, order: SidebarOrder, cx: &mut Context<Self>) {
        if !order.projects.is_empty() {
            self.order.seed(&order.projects);
        }
        self.saved_order = order;
        self.rebuild(cx);
    }

    /// A Gantry project was renamed: its heading keeps its place and its fold; `saved` is the workspace's order now.
    pub fn project_renamed(&mut self, from: &Path, to: &Path, saved: SidebarOrder, cx: &mut Context<Self>) {
        self.order.rename(from, to);
        if self.toggled.remove(from) {
            self.toggled.insert(to.to_path_buf());
        }
        self.saved_order = saved;
        self.rebuild(cx);
    }

    /// A Gantry project was deleted: its place is forgotten; `saved` is the workspace's order now.
    pub fn project_removed(&mut self, key: &Path, saved: SidebarOrder, cx: &mut Context<Self>) {
        self.order.forget(key);
        self.toggled.remove(key);
        self.saved_order = saved;
        self.rebuild(cx);
    }

    /// The workspace's panes and tabs.
    pub fn set_panes(&mut self, panes: Vec<PaneEntry>, tabs: Vec<TabEntry>, cx: &mut Context<Self>) {
        if panes != self.panes || tabs != self.tabs {
            self.panes = panes;
            self.tabs = tabs;
            self.rebuild(cx);
        }
    }

    /// Edit the name of `target` in place on its row, starting from `current` (selected). False, changing nothing
    /// (focus stays), when the row is not in the drawn list (collapsed project, filter).
    pub fn start_rename(
        &mut self,
        target: RenameTarget,
        current: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.rows.iter().position(|row| renames(&row.kind, target)) else { return false };
        self.scroll.scroll_to_item(index, ScrollStrategy::Center);
        let mut field = TextField::default();
        field.insert(current);
        field.select_all();
        self.renaming = Some((target, field));
        self.focus_handle.focus(window, cx);
        cx.notify();
        true
    }

    /// Open the name field of a new Gantry project at the top of the list.
    pub fn start_new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        self.project_edit = Some(ProjectEdit { from: None, field: TextField::default(), error: None });
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Edit the name of the Gantry project `name` in place on its heading. False, changing nothing, when its
    /// heading is not in the drawn list (collapsed sidebar, filter).
    pub fn start_project_rename(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let key = gantry_project::key(name);
        let Some(index) =
            self.rows.iter().position(|row| matches!(&row.kind, RowKind::Project { path, .. } if *path == key))
        else {
            return false;
        };
        self.scroll.scroll_to_item(index, ScrollStrategy::Center);
        let mut field = TextField::default();
        field.insert(name);
        field.select_all();
        self.renaming = None;
        self.project_edit = Some(ProjectEdit { from: Some(name.to_string()), field, error: None });
        self.focus_handle.focus(window, cx);
        cx.notify();
        true
    }

    /// The project name field: the text, with a red line under it while the name is refused.
    fn project_field(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let edit = self.project_edit.as_ref()?;
        let press = field::on_press(cx, |this, offset, clicks, _, cx| {
            if let Some(edit) = &mut this.project_edit {
                edit.field.press(offset, clicks);
            }
            cx.notify();
        });
        let line = if edit.error.is_some() { theme.tokens.danger } else { theme.tokens.line };
        Some(
            div()
                .flex_1()
                .min_w_0()
                // A press in the field must not activate the row.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .border_b_1()
                .border_color(rgb(line))
                .child(field::render(&edit.field, "Project name", true, theme, press)),
        )
    }

    /// The inline field standing in for the title of the row of `target`, while it is being renamed.
    fn rename_field(&self, target: RenameTarget, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let (_, field) = self.renaming.as_ref().filter(|(editing, _)| *editing == target)?;
        let press = field::on_press(cx, |this, offset, clicks, _, cx| {
            if let Some((_, field)) = &mut this.renaming {
                field.press(offset, clicks);
            }
            cx.notify();
        });
        Some(
            div()
                .flex_1()
                .min_w_0()
                // A press in the field must not activate the row.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(field::render(field, "Name", true, theme, press)),
        )
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let (all_rows, rows) = {
            let sessions: Vec<&SessionInfo> = self.sessions.all().collect();
            let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            let roots = &self.roots;
            let project_of = |host: &HostId, cwd: &Path| roots.of(host, cwd);
            let build = |filter: &str,
                         toggled: &HashSet<PathBuf>,
                         details: Option<&str>,
                         arrivals: &mut Arrivals,
                         order: &mut ProjectOrder| {
                let input = ActiveInput {
                    sessions: &sessions,
                    panes: &self.panes,
                    home: self.home.as_deref(),
                    filter,
                    toggled,
                    details,
                    unseen: &self.unseen,
                    marked: &self.marked,
                    tabs: &self.tabs,
                    project_of: &project_of,
                    session_projects: &self.session_projects,
                    gantry_projects: &self.gantry_projects,
                    saved_order: &self.saved_order,
                    now_ms,
                };
                session_tree::active(&input, arrivals, order)
            };
            // Until the session list arrives, number nothing: panes and sessions must get their arrival
            // numbers together, so that at startup leaves land above outside sessions.
            let mut unloaded = (Arrivals::default(), ProjectOrder::default());
            let (arrivals, order) = if self.sessions.loaded(&HostId::local()) {
                (&mut self.arrivals, &mut self.order)
            } else {
                (&mut unloaded.0, &mut unloaded.1)
            };
            let all_rows = build("", &HashSet::new(), None, arrivals, order);
            let filter = applied_filter(self.filter.text(), self.amount);
            // The details of an outside session have no place in the compact column.
            let details = if self.amount > 0.5 { None } else { self.details.as_deref() };
            let plain = filter.is_empty() && self.toggled.is_empty() && details.is_none();
            let rows = if plain { all_rows.clone() } else { build(filter, &self.toggled, details, arrivals, order) };
            (all_rows, rows)
        };
        self.all_rows = all_rows;
        self.rows = rows;
        // Tabs can only be moved while nothing is filtered away.
        self.items = Rc::new(if self.filter_text().is_empty() { project_items(&self.rows) } else { Vec::new() });
        // A row that is gone (its pane closed) ends its rename.
        if let Some((target, _)) = &self.renaming
            && !self.rows.iter().any(|row| renames(&row.kind, *target))
        {
            self.renaming = None;
        }
        // A selection whose row is gone falls back to the focused pane's row.
        if self.selected_index().is_none() {
            self.selected = self
                .focused_leaf
                .and_then(|leaf| session_tree::row_of_leaf(&self.rows, leaf))
                .map(|index| self.rows[index].key());
        }
        cx.notify();
    }

    fn selected_index(&self) -> Option<usize> {
        session_tree::find(&self.rows, self.selected.as_ref()?)
    }

    /// Move the selection to the next (or previous) selectable row; from nothing, to the first one.
    fn move_selection(&mut self, down: bool) {
        let selectable: Vec<usize> = (0..self.rows.len()).filter(|&i| self.rows[i].selectable()).collect();
        let Some(&first) = selectable.first() else { return };
        let next = match self.selected_index() {
            None => first,
            Some(current) if down => selectable.iter().copied().find(|&i| i > current).unwrap_or(current),
            Some(current) => selectable.iter().rev().copied().find(|&i| i < current).unwrap_or(current),
        };
        self.selected = Some(self.rows[next].key());
        self.scroll.scroll_to_item(next, ScrollStrategy::Center);
    }

    /// The pane a row can mark as working on and whether it is marked: a pane's own row or a Gantry session's row;
    /// `None` for headings, sessions running outside Gantry and the other rows.
    fn marked_leaf(&self, row: &Row) -> Option<(NodeId, bool)> {
        let leaf = match &row.kind {
            RowKind::Session { leaf: Some(leaf), .. } => *leaf,
            RowKind::Pane { entry, .. } => entry.leaf,
            _ => return None,
        };
        self.panes.iter().find(|pane| pane.leaf == leaf).map(|pane| (pane.leaf, pane.marked))
    }

    fn activate(&mut self, index: usize, split: bool, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index) else { return };
        self.selected = Some(row.key());
        match row.activation() {
            Activation::ToggleProject(dir) => {
                if !self.toggled.remove(&dir) {
                    self.toggled.insert(dir);
                }
                self.rebuild(cx);
            }
            Activation::ToggleDetails(id) => {
                self.details = if self.details.as_ref() == Some(&id) { None } else { Some(id) };
                self.rebuild(cx);
            }
            Activation::Nothing => cx.notify(),
            activation => cx.emit(SidebarEvent::Activate { activation, split }),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if let Some(edit) = &mut self.project_edit {
            match keystroke.key.as_str() {
                "enter" => {
                    let (from, name) = (edit.from.clone(), edit.field.text().to_string());
                    match gantry_project::validate_name(&self.gantry_projects, &name, from.as_deref()) {
                        Ok(to) => {
                            self.project_edit = None;
                            cx.emit(match from {
                                Some(from) => SidebarEvent::RenameProject { from, to },
                                None => SidebarEvent::NewProject(to),
                            });
                            cx.emit(SidebarEvent::Dismiss);
                        }
                        Err(error) => edit.error = Some(error).filter(|error| error.message().is_some()),
                    }
                }
                "escape" => {
                    self.project_edit = None;
                    cx.emit(SidebarEvent::Dismiss);
                }
                _ => {
                    if field::edit(&mut edit.field, keystroke, cx) {
                        edit.error = None;
                    }
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some((target, field)) = &mut self.renaming {
            match keystroke.key.as_str() {
                "enter" => {
                    let (target, name) = (*target, field.text().to_string());
                    self.renaming = None;
                    cx.emit(SidebarEvent::Rename { target, name });
                    cx.emit(SidebarEvent::Dismiss);
                }
                "escape" => {
                    self.renaming = None;
                    cx.emit(SidebarEvent::Dismiss);
                }
                _ => {
                    field::edit(field, keystroke, cx);
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        match keystroke.key.as_str() {
            "up" => self.move_selection(false),
            "down" => self.move_selection(true),
            "enter" => {
                if let Some(index) = self.selected_index() {
                    self.activate(index, keystroke.modifiers.secondary(), cx);
                }
            }
            "escape" if self.filter.text().is_empty() => cx.emit(SidebarEvent::Dismiss),
            "escape" => {
                self.filter.clear();
                self.rebuild(cx);
            }
            _ => {
                if !field::edit(&mut self.filter, keystroke, cx) {
                    return;
                }
                self.rebuild(cx);
                // Enter right after typing opens the first matching session (not a directory row).
                self.selected = self
                    .rows
                    .iter()
                    .position(|row| matches!(row.kind, RowKind::Session { .. } | RowKind::Pane { .. }))
                    .map(|index| {
                        self.scroll.scroll_to_item(index, ScrollStrategy::Center);
                        self.rows[index].key()
                    });
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Open the right-click menu of row `index` at `position`.
    fn open_menu(&mut self, index: usize, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index) else { return };
        if let RowKind::Tab { index: tab, .. } = row.kind {
            // The workspace owns the tab menu; only one menu may be open.
            self.menu = None;
            cx.emit(SidebarEvent::TabMenu { index: tab, position });
            cx.notify();
            return;
        }
        let settings = cx.global::<SettingsStore>().settings();
        let folder = match &row.kind {
            RowKind::Project { path, .. } => Some(path.as_path()),
            RowKind::Session { session, .. } => Some(session.cwd.as_path()),
            RowKind::Pane { entry, .. } => Some(entry.cwd.as_path()),
            _ => None,
        };
        // A remote folder has no Claude dirs or colors here, but a project heading can be a favorite (saved under its
        // project key), so a heading's context comes from the key itself.
        let remote = match &row.kind {
            RowKind::Project { .. } => false,
            RowKind::Session { session, .. } => !session.host.is_local(),
            RowKind::Pane { entry, .. } => !entry.host.is_local(),
            _ => false,
        };
        let mut context =
            folder.filter(|_| !remote).map(|folder| MenuContext::for_folder(settings, folder)).unwrap_or_default();
        let menu_leaf = match &row.kind {
            RowKind::Session { leaf, .. } => *leaf,
            RowKind::Pane { entry, .. } => Some(entry.leaf),
            _ => None,
        };
        context.pane_color = menu_leaf
            .and_then(|leaf| self.panes.iter().find(|pane| pane.leaf == leaf))
            .map(|pane| (pane.leaf, pane.color));
        context.working_on = self.marked_leaf(row);
        context.chrome = menu_leaf
            .and_then(|leaf| self.panes.iter().find(|pane| pane.leaf == leaf))
            .and_then(|pane| pane.session.as_ref().map(|session| (pane.leaf, self.chrome.contains(session))));
        let alone = |leaf: NodeId| self.panes.iter().find(|pane| pane.leaf == leaf).is_none_or(|pane| pane.alone);
        let items = match &row.kind {
            RowKind::Project { path, label, .. } => {
                // The dev container one of its listed sessions runs in.
                let container = self.rows[index + 1..]
                    .iter()
                    .take_while(|row| !matches!(row.kind, RowKind::Project { .. }))
                    // Rows of another project listed under a tab heading are not this project's.
                    .filter(|row| row.project_label.is_none())
                    .find_map(|row| match &row.kind {
                        RowKind::Session { session, .. } => {
                            session.container.as_ref().filter(|place| place.host_folder.is_some())
                        }
                        _ => None,
                    });
                match gantry_project::is_key(path) {
                    true => Some(menus::gantry_project_menu(label, path, &context)),
                    false => Some(menus::project_menu(path, container, &context)),
                }
            }
            _ => menus::row_menu(row, &alone, &context),
        };
        let Some(items) = items else { return };
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.menu = Some(OpenMenu::new(items, position, focus));
        cx.notify();
    }

    /// A dragged project heading was dropped: place it before `before` (`None` = at the end).
    fn drop_project(&mut self, root: &Path, before: Option<&Path>, cx: &mut Context<Self>) {
        if before != Some(root) {
            self.order.move_project(root, before);
            self.rebuild(cx);
            let (projects, leaves) = shown_order(&project_items(&self.all_rows), None);
            self.record_order(&projects, &leaves, cx);
        }
    }

    /// What dragging `source` over row `index` shows, from where the pointer is in the row (`fraction`: 0 = top,
    /// 1 = bottom). `None` = nothing (the drop is not for this row's project).
    fn hint_for(&self, index: usize, source: DragSource, fraction: f32) -> Option<DropHint> {
        if matches!(self.rows[index].kind, RowKind::Detail { .. }) {
            return None;
        }
        let heading = self.rows[..=index].iter().rposition(|row| matches!(row.kind, RowKind::Project { .. }))?;
        let target = self.rows[heading].project.as_ref()?;
        let project = self.items.iter().position(|items| &items.path == target)?;
        let at = hover_at(&self.items, project, index, fraction)?;
        let (current, real) = self.drag_facts(source)?;
        match drop_cue(&self.items, source, &current, &real, at) {
            DropCue::Neutral => None,
            DropCue::Land(at) => Some(DropHint { row: index, target: target.clone(), at }),
        }
    }

    /// The project `source` is listed in and the folder project of its pane.
    fn drag_facts(&self, source: DragSource) -> Option<(PathBuf, PathBuf)> {
        let current = self.rows.iter().find_map(|row| match (&row.kind, source) {
            (RowKind::Session { leaf: Some(leaf), .. }, DragSource::Pane(pane)) if *leaf == pane => row.project.clone(),
            (RowKind::Pane { entry, .. }, DragSource::Pane(pane)) if entry.leaf == pane => row.project.clone(),
            (RowKind::Tab { first, .. }, DragSource::Tab(tab)) if *first == tab => row.project.clone(),
            _ => None,
        })?;
        let (DragSource::Pane(leaf) | DragSource::Tab(leaf)) = source;
        let pane = self.panes.iter().find(|pane| pane.leaf == leaf)?;
        Some((current, self.roots.of(&pane.host, &pane.cwd)))
    }

    /// A pane or split tab is being dragged, `inside` the sidebar or not (`bounds`: the sidebar, `position`: the
    /// pointer): offer the drop-in zone of its folder while the pointer is over the sidebar, the item is in a Gantry
    /// project and the folder has no heading. Never with a filter typed or the compact column. A new zone is not armed
    /// until the pointer has been outside its box once.
    fn update_zone(
        &mut self,
        source: DragSource,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let offered = bounds.contains(&position) && self.amount < 0.5 && self.filter_text().is_empty();
        let zone = offered
            .then(|| {
                let (current, real) = self.drag_facts(source)?;
                let folder = zone_folder(&self.items, &current, &real)?;
                let project = gantry_project::display_name(&current, &self.gantry_projects, None)?;
                let armed = self.zone.as_ref().is_some_and(|old| {
                    old.armed && old.source == source && old.folder == folder && old.project == project
                });
                Some(Zone { source, folder, project, armed, hovered: false })
            })
            .flatten();
        if self.zone != zone {
            self.zone = zone;
            cx.notify();
        }
    }

    /// A drag that is not a pane or split tab: no drop-in zone.
    fn clear_zone(&mut self, cx: &mut Context<Self>) {
        if self.zone.take().is_some() {
            cx.notify();
        }
    }

    /// A pane or split tab moved, `bounds` being the drop-in zone's box: no row shows a drop hint while the pointer is
    /// in it, and once it has been outside the box the zone is armed.
    fn drag_over_zone(&mut self, bounds: Bounds<Pixels>, position: Point<Pixels>, cx: &mut Context<Self>) {
        let inside = bounds.contains(&position);
        if inside && self.drop_hint.take().is_some() {
            cx.notify();
        }
        if let Some(zone) = self.zone.as_mut() {
            let armed = zone.armed || !inside;
            let hovered = inside && armed;
            if zone.armed != armed || zone.hovered != hovered {
                zone.armed = armed;
                zone.hovered = hovered;
                cx.notify();
            }
        }
    }

    /// `source` was dropped on the drop-in zone's box: when the zone is armed it leaves its Gantry project for its
    /// folder; the drop is taken either way.
    fn drop_on_zone(&mut self, source: DragSource, cx: &mut Context<Self>) {
        self.drop_hint = None;
        if self.zone.take().is_some_and(|zone| zone.armed && zone.source == source) {
            let source = match source {
                DragSource::Pane(leaf) => Assign::Leaf(leaf),
                DragSource::Tab(first) => Assign::Tab(first),
            };
            cx.emit(SidebarEvent::AssignToProject { source, project: None });
        }
        cx.notify();
    }

    /// The drop-in zone: a dashed box for the folder, drawn below the list while one is offered.
    fn render_zone(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<Stateful<gpui::Div>> {
        let zone = self.zone.as_ref().filter(|_| cx.has_active_drag() && self.amount < 0.5)?;
        let hovered = zone.hovered;
        let (host, root) = split_project_key(&zone.folder);
        let home = self.home.as_deref().filter(|_| host.is_local());
        let mut paths: Vec<PathBuf> = self.items.iter().map(|items| items.path.clone()).collect();
        paths.push(zone.folder.clone());
        let name = labels(&paths, home, &self.gantry_projects).remove(&zone.folder).unwrap_or_default();
        let color = theme.tokens.accent;
        Some(
            div()
                .id("drop-in-zone")
                .flex_none()
                .flex()
                .flex_col()
                .mx(theme.ui(12.))
                .mt(theme.ui(4.))
                .mb(theme.ui(6.))
                .gap(theme.ui(4.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.tokens.muted))
                        .child("BACK TO ITS FOLDER"),
                )
                .child(
                    div()
                        .id("drop-in-zone-box")
                        .flex()
                        .flex_col()
                        .gap(theme.ui(2.))
                        .px(theme.ui(10.))
                        .py(theme.ui(8.))
                        .rounded(px(RADIUS))
                        .border_2()
                        .border_dashed()
                        .border_color(rgb(color))
                        .bg(rgba((color << 8) | if hovered { 0x40 } else { 0x1a }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(theme.ui(6.))
                                .child(
                                    svg()
                                        .path(FOLDER_ICON)
                                        .flex_none()
                                        .size(theme.ui(14.))
                                        .text_color(rgb(theme.tokens.muted)),
                                )
                                .when(!host.is_local(), |line| line.child(ssh_icon(theme.tokens.muted, theme)))
                                .child(
                                    div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(name),
                                ),
                        )
                        .child(if hovered {
                            div()
                                .text_xs()
                                .text_color(rgb(color))
                                .child(format!("Drop to take it out of {}", zone.project))
                        } else {
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(rgba((theme.tokens.muted << 8) | 0xb3))
                                .child(display_path(&root, home))
                        })
                        .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedPane>, _, cx| {
                            this.drag_over_zone(event.bounds, event.event.position, cx)
                        }))
                        .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                            this.drag_over_zone(event.bounds, event.event.position, cx)
                        }))
                        // Taking the drop here keeps the sidebar's own pull-out from also firing.
                        .on_drop(cx.listener(|this, dragged: &DraggedPane, _, cx| {
                            this.drop_on_zone(DragSource::Pane(dragged.leaf), cx)
                        }))
                        .on_drop(cx.listener(|this, dragged: &DraggedTab, _, cx| {
                            this.drop_on_zone(DragSource::Tab(dragged.first), cx)
                        })),
                ),
        )
    }

    /// A pane or split tab is over row `index`: keep the drop hint in step with the pointer.
    fn drag_over_row(
        &mut self,
        index: usize,
        source: DragSource,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let next = bounds.contains(&position).then(|| {
            let fraction = f32::from(position.y - bounds.origin.y) / f32::from(bounds.size.height).max(1.);
            self.hint_for(index, source, fraction)
        });
        match next {
            Some(hint) if self.drop_hint != hint => {
                self.drop_hint = hint;
                cx.notify();
            }
            None if self.drop_hint.as_ref().is_some_and(|hint| hint.row == index) => {
                self.drop_hint = None;
                cx.notify();
            }
            _ => {}
        }
    }

    /// A pane or split tab was dropped on a row: it goes where the hint showed; with no hint a pane of a split tab
    /// becomes a tab of its own.
    fn drop_item(&mut self, source: DragSource, cx: &mut Context<Self>) {
        match self.drop_hint.take() {
            Some(hint) => self.land(source, hint.at, cx),
            None => {
                cx.notify();
                if let DragSource::Pane(leaf) = source
                    && session_tree::pullable_leaves(&self.panes).contains(&leaf)
                {
                    cx.emit(SidebarEvent::PullOut(leaf));
                }
            }
        }
    }

    /// Put `source` at `at`: a move inside its project saves the new order; into another project, the order with the
    /// item at that place is saved first and then the workspace gives it the project.
    fn land(&mut self, source: DragSource, at: DropAt, cx: &mut Context<Self>) {
        let (DropAt::Before { project, .. } | DropAt::End { project }) = at;
        let Some(target) = self.items.get(project).map(|items| items.path.clone()) else { return };
        let all = project_items(&self.all_rows);
        let Some(shown) = all.iter().position(|items| items.path == target) else { return };
        if self.drag_facts(source).is_some_and(|(current, ..)| current == target) {
            let Some((_, blocks)) = reorder(&self.items, source, at) else { return };
            let (projects, leaves) = shown_order(&all, Some((shown, &blocks)));
            self.record_order(&projects, &leaves, cx);
            return;
        }
        let at = match at {
            DropAt::Before { block, .. } if block < all[shown].blocks.len() => DropAt::Before { project: shown, block },
            _ => DropAt::End { project: shown },
        };
        if let Some((projects, leaves)) = placed_order(&all, source, at) {
            self.record_order(&projects, &leaves, cx);
        }
        let name = gantry_project::display_name(&target, &self.gantry_projects, None);
        let source = match source {
            DragSource::Pane(leaf) => Assign::Leaf(leaf),
            DragSource::Tab(first) => Assign::Tab(first),
        };
        cx.emit(SidebarEvent::AssignToProject { source, project: name });
    }

    /// Save the order shown now (the user just changed it) and tell the workspace.
    fn record_order(&mut self, shown_projects: &[PathBuf], leaves: &[NodeId], cx: &mut Context<Self>) {
        let projects = self.order.to_save(shown_projects);
        self.saved_order.record(&projects, leaves);
        let panes = &self.panes;
        self.saved_order.retain_leaves(|leaf| panes.iter().any(|pane| pane.leaf == leaf));
        self.order.seed(&self.saved_order.projects);
        self.rebuild(cx);
        cx.emit(SidebarEvent::OrderChanged(self.saved_order.clone()));
    }

    /// One list row: the project's grey group border (drawn in segments, one per row) around the row itself, and
    /// where a dragged project heading may land.
    fn render_row(&self, index: usize, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let theme = theme(cx).clone();
        let edges = session_tree::group_edges(&self.rows, index);
        // A dragged project goes before this row's project (at its heading), or after it (at its last row).
        let target: Option<Option<PathBuf>> = match &self.rows[index].kind {
            RowKind::Project { path, .. } => Some(Some(path.clone())),
            _ if edges.last => Some(self.rows.get(index + 1).and_then(|next| match &next.kind {
                RowKind::Project { path, .. } => Some(path.clone()),
                _ => None,
            })),
            _ => None,
        };
        let content = self.render_row_content(index, window, cx);
        // The drop cue of a pane or split tab being dragged: this row's part of the target's box, and the line.
        let cue = self.drop_cue_parts(index, &theme, cx);
        let group_name = format!("row-{index}");
        let marker = div().absolute().left(theme.ui(14.)).right(theme.ui(14.)).h(px(3.)).rounded(px(2.));
        let marker = if edges.first { marker.top(px(0.)) } else { marker.bottom(px(0.)) };
        let amount = self.amount;
        let faded = 1.0 - amount;
        // A split tab's box: absent when expanded, an accent-tinted box around the heading and its panes when compact.
        let content = match session_tree::tab_group_edges(&self.rows, index) {
            Some(tab) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .ml(theme.ui(2. * amount))
                .mr(theme.ui(2. * amount))
                .when(amount > 0.0, |boxed| {
                    boxed
                        .border_l_1()
                        .border_r_1()
                        .border_color(rgba(with_opacity(theme.tokens.accent, 0.55 * amount)))
                        .bg(rgba(with_opacity(theme.tokens.accent, 0.16 * amount)))
                        .when(tab.first, |boxed| boxed.border_t_1().rounded_t(px(RADIUS)))
                        .when(tab.last, |boxed| boxed.border_b_1().rounded_b(px(RADIUS)))
                })
                .child(content)
                .into_any_element(),
            None => content.into_any_element(),
        };
        // The project group's border and tint fade out with the compact column.
        let group_alpha = |color: u32, opacity: f32| rgba(with_opacity(color, opacity * faded));
        let group = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .border_l_1()
            .border_r_1()
            .border_color(group_alpha(theme.tokens.line, 1.0))
            .bg(rgba((theme.tokens.text << 8) | ((group_tint(theme.tokens.text) & 0xff) as f32 * faded).round() as u32))
            .when(edges.first, |group| group.border_t_1().rounded_t(px(RADIUS)))
            .when(edges.last, |group| group.border_b_1().rounded_b(px(RADIUS)))
            .child(content);
        div()
            .group(group_name.clone())
            .relative()
            .h(theme.ui(ROW_HEIGHT))
            .w_full()
            .px(theme.ui(6. * faded))
            .flex()
            .flex_col()
            // The whole gap between groups is in the heading row, which has no fill.
            .when(edges.first, |row| row.pt(theme.ui(8.)))
            .child(group)
            // Compact: a hairline in that gap above every project's dot but the first.
            .when(matches!(self.rows[index].kind, RowKind::Project { .. }) && index > 0 && amount > 0.0, |row| {
                row.child(
                    div()
                        .absolute()
                        .top(theme.ui(3.))
                        .left(theme.ui(12.))
                        .right(theme.ui(12.))
                        .h(px(1.))
                        .bg(rgba(with_opacity(theme.tokens.line, amount))),
                )
            })
            .children(cue)
            .when(target.is_some(), |row| {
                row.child(
                    marker.group_drag_over::<DraggedProject>(group_name, |style| style.bg(rgb(theme.tokens.accent))),
                )
            })
            // Every row takes the drop, so that one that is no landing place does not pass it on to the list.
            .on_drop(cx.listener(move |this, dragged: &DraggedProject, _, cx| {
                if let Some(before) = &target {
                    this.drop_project(&dragged.root, before.as_deref(), cx);
                }
            }))
            // Every row takes a dragged pane or split tab, where the hint says it lands.
            .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<DraggedPane>, _, cx| {
                let leaf = event.drag(cx).leaf;
                this.drag_over_row(index, DragSource::Pane(leaf), event.bounds, event.event.position, cx)
            }))
            .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                let first = event.drag(cx).first;
                this.drag_over_row(index, DragSource::Tab(first), event.bounds, event.event.position, cx)
            }))
            .on_drop(
                cx.listener(|this, dragged: &DraggedPane, _, cx| this.drop_item(DragSource::Pane(dragged.leaf), cx)),
            )
            .on_drop(
                cx.listener(|this, dragged: &DraggedTab, _, cx| this.drop_item(DragSource::Tab(dragged.first), cx)),
            )
    }

    /// Row `index`'s part of the drop cue while a pane or split tab is dragged: the box around the target project's
    /// group in segments and, where it lands, the line.
    fn drop_cue_parts(&self, index: usize, theme: &Theme, cx: &App) -> Vec<gpui::Div> {
        let Some(hint) = self.drop_hint.as_ref().filter(|_| cx.has_active_drag()) else { return Vec::new() };
        let Some(heading) = self.rows[..=index].iter().rposition(|row| matches!(row.kind, RowKind::Project { .. }))
        else {
            return Vec::new();
        };
        if self.rows[heading].project.as_ref() != Some(&hint.target) {
            return Vec::new();
        }
        let edges = session_tree::group_edges(&self.rows, index);
        let faded = 1.0 - self.amount;
        let color = theme.tokens.accent;
        let boxed = div()
            .absolute()
            .left(theme.ui(6. * faded))
            .right(theme.ui(6. * faded))
            .top(if edges.first { theme.ui(8.) } else { px(0.) })
            .bottom(px(0.))
            .border_l_2()
            .border_r_2()
            .border_dashed()
            .border_color(rgb(color))
            .bg(rgba((color << 8) | 0x2e))
            .when(edges.first, |boxed| boxed.border_t_2().rounded_t(px(RADIUS)))
            .when(edges.last, |boxed| boxed.border_b_2().rounded_b(px(RADIUS)));
        let mut parts = vec![boxed];
        let at = hint.at;
        let blocks = &self.items.iter().find(|items| items.path == hint.target).map(|items| &items.blocks);
        let (above, below) = match (at, blocks) {
            (DropAt::Before { block, .. }, Some(blocks)) => {
                (blocks.get(block).is_some_and(|item| item.row == index), false)
            }
            (DropAt::End { .. }, Some(blocks)) => {
                (false, blocks.last().map_or(index == heading, |item| item.last_row == index))
            }
            _ => (false, false),
        };
        if above || below {
            let line = div()
                .absolute()
                .left(theme.ui(6. * faded + 8.))
                .right(theme.ui(6. * faded + 8.))
                .h(px(2.))
                .bg(rgb(theme.tokens.accent))
                .when(above, |line| line.top(px(0.)))
                .when(below, |line| line.bottom(px(0.)))
                .child(
                    div()
                        .absolute()
                        .left(px(-3.))
                        .top(px(-2.))
                        .size(px(6.))
                        .rounded_full()
                        .bg(rgb(theme.tokens.accent)),
                );
            parts.push(line);
        }
        parts
    }

    /// The buttons row `index` shows while hovered, right after its title: the `menus::hover_action` button (pause /
    /// resume), then the close button. Each opens a slot of its own, taking the room from the title, so the marks
    /// after them (icons, file chip, config dir badge) never move. None when the row has neither. A slot that opens on
    /// hover changes the layout, which GPUI's group hover only does for an element with an id.
    fn hover_buttons(&self, index: usize, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let button = |id: &'static str, action: MenuAction, icon: &'static str, size: f32, color: u32| {
            div()
                .id((id, index))
                .flex_none()
                .size(theme.ui(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(rgba((color << 8) | 0x24)))
                .child(svg().path(icon).size(theme.ui(size)).text_color(rgba((color << 8) | 0xc7)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                        cx.emit(SidebarEvent::Menu(action.clone()));
                        cx.stop_propagation();
                    }),
                )
        };
        let row = &self.rows[index];
        let action = match menus::hover_action(row) {
            Some(action @ MenuAction::Pause(_)) => {
                let ink = row_tone(row).map_or(theme.tokens.text, |tone| theme.tone(tone).ink);
                Some(button("hover-action", action, PAUSE_ICON, 12., ink).tooltip(tip("Pause session")))
            }
            Some(action) => {
                Some(button("hover-action", action, PLAY_ICON, 12., theme.tokens.accent).tooltip(tip("Resume session")))
            }
            None => None,
        };
        let close =
            menus::middle_click(row).map(|action| button("close-row", action, CLOSE_ICON, 14., theme.tokens.danger));
        if action.is_none() && close.is_none() {
            return None;
        }
        let group = format!("row-{index}");
        let (open, gap, row_gap) = (theme.ui(20.), theme.ui(4.), theme.ui(8.));
        let both = action.is_some() && close.is_some();
        let slot = |id: &'static str, button: Stateful<gpui::Div>, spaced: bool| {
            let group = group.clone();
            div()
                .id((id, index))
                .flex_none()
                .w(px(0.))
                .overflow_hidden()
                .group_hover(group, move |style| if spaced { style.w(open).mr(gap) } else { style.w(open) })
                .child(button)
        };
        Some(
            div()
                .id(("hover-buttons", index))
                .flex_none()
                .flex()
                .items_center()
                // Shut, the buttons take no room and cancel the row's gap before them.
                .ml(-row_gap)
                .group_hover(group.clone(), |style| style.ml(px(0.)))
                .children(action.map(|button| slot("hover-slot", button, both)))
                .children(close.map(|button| slot("close-slot", button, false)))
                .into_any_element(),
        )
    }

    fn render_row_content(&self, index: usize, window: &Window, cx: &mut Context<Self>) -> Stateful<gpui::Div> {
        let row = &self.rows[index];
        let key = row.key();
        let menu_key = key.clone();
        let (middle_down, middle_up) = (key.clone(), key.clone());
        let theme = theme(cx).clone();
        let amount = self.amount;
        let faded = 1.0 - amount;
        let base = div()
            .id(index)
            .flex_1()
            .min_h_0()
            .w_full()
            .pl(theme.ui(lerp(SESSION_INSET, TILE_EDGE, amount)) + px(PILL_INSET))
            .pr(theme.ui(lerp(HEADING_INSET, TILE_EDGE, amount)) + px(PILL_INSET))
            .py(px(ROW_PAD_Y + PILL_INSET))
            .flex()
            .flex_row()
            .items_center()
            .text_sm()
            .whitespace_nowrap()
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.focus_handle.focus(window, cx);
                // The list may have been rebuilt since it was drawn: act on the row that was
                // clicked, by identity, or on nothing if it is gone.
                if let Some(index) = session_tree::find(&this.rows, &key) {
                    this.activate(index, event.modifiers().secondary(), cx);
                    // A double-click toggles the pane's working-on mark.
                    if event.click_count() == 2
                        && let Some((leaf, marked)) = this.marked_leaf(&this.rows[index])
                    {
                        let action =
                            if marked { MenuAction::UnmarkWorkingOn(leaf) } else { MenuAction::MarkWorkingOn(leaf) };
                        cx.emit(SidebarEvent::Menu(action));
                    }
                }
            }))
            // A middle click closes the pane or tab the row stands for (press and release on the same row).
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, _, cx| {
                    this.middle_pressed = Some(Some(middle_down.clone()));
                    cx.stop_propagation();
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if this.middle_pressed.take() != Some(Some(middle_up.clone())) {
                        return;
                    }
                    let action = session_tree::find(&this.rows, &middle_up)
                        .and_then(|index| menus::middle_click(&this.rows[index]));
                    if let Some(action) = action {
                        cx.emit(SidebarEvent::Menu(action));
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // By identity: the list may have been rebuilt since this row was drawn.
                    if let Some(index) = session_tree::find(&this.rows, &menu_key) {
                        this.open_menu(index, event.position, window, cx);
                        // Keep focus on the menu: the tracked-focus handlers above must not take it back.
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }),
            );
        // A row marked as working on: its border color (from its status colors; a shell row has none).
        let marked = self.marked_leaf(row).is_some_and(|(_, marked)| marked);
        let mark = marked.then(|| {
            let tone = match &row.kind {
                RowKind::Session { tone, .. } => Some(*tone),
                RowKind::Pane { entry, tone, .. } if entry.claude => Some(*tone),
                _ => None,
            };
            let colors = tone.map(|tone| (tone, theme.tone(tone)));
            marked_border(theme.marked_border, colors.as_ref().map(|(tone, c)| (*tone, c)), theme.tokens.accent)
        });
        // The visible part of a row: a rounded pill; the selection ring is drawn outside it.
        // A paused row has a dashed outline, so it reads as kept on purpose rather than ended.
        let paused = row_tone(row) == Some(Tone::Paused);
        let pill = |fill: Option<u32>| {
            div()
                .size_full()
                .px(theme.ui(12. * faded))
                .relative()
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .rounded(px(RADIUS))
                .cursor_pointer()
                // The panes of a split tab are a little smaller than the other tiles when compact.
                .when(row.in_tab && amount > 0.0, |pill| {
                    pill.h(theme.ui(ROW_HEIGHT) - px(2. * (ROW_PAD_Y + PILL_INSET)) - theme.ui(4. * amount))
                })
                .map(|pill| match fill {
                    Some(fill) => pill.bg(rgb(fill)),
                    None => pill.hover(|style| style.bg(rgb(theme.tokens.raised))),
                })
                .children(mark.into_iter().flat_map(marked_rings))
                .when(paused, |pill| pill.border_1().border_dashed().border_color(rgb(theme.tone(Tone::Paused).dot)))
        };
        // The row's project color, as a side line inside the pill's left edge.
        let line = row.project.as_ref().and_then(|root| theme.project(root));
        // The pane's own color, as a second bar beside it; a split tab's heading shows only the project line.
        let pane_color = match &row.kind {
            RowKind::Session { leaf: Some(leaf), .. } => {
                self.panes.iter().find(|pane| pane.leaf == *leaf).and_then(|pane| pane.color)
            }
            RowKind::Pane { entry, .. } => entry.color,
            _ => None,
        }
        .map(|tint| tint.value(theme.preset));
        let lined = |pill: gpui::Div| match (line, pane_color) {
            (Some(color), marker) => pill
                .pl(theme.ui(35. * faded))
                .child(side_line(color, &theme).left(theme.ui(9.)).opacity(faded))
                .children(marker.map(|marker| pane_marker(marker, lerp(17., 4., amount), &theme))),
            (None, Some(marker)) => {
                pill.pl(theme.ui(23. * faded)).child(pane_marker(marker, lerp(9., 4., amount), &theme))
            }
            (None, None) => pill.pl(theme.ui(17. * faded)),
        };
        // What a row says in words (marks, title, notes, badge); it fades out as the column closes.
        let line_content =
            |faded: f32| div().flex_1().min_w_0().flex().flex_row().items_center().gap_2().opacity(faded);
        let label_rtl = cx.global::<SettingsStore>().settings().window.right_to_left;
        let title = |text: String| {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(marked, |title| title.font_weight(FontWeight::BOLD))
                .child(bidi_label(&text, label_rtl))
        };
        let aside =
            |text: String, ink: u32| div().flex_none().text_xs().text_color(rgba((ink << 8) | 0xcc)).child(text);
        let guide = row.in_tab.then(|| {
            div().absolute().left(theme.ui(30.)).top_0().bottom_0().w(px(2.)).opacity(faded).bg(rgb(theme.tokens.line))
        });
        let base = base
            .when(row.in_tab, |base| base.relative().pl(theme.ui(lerp(TAB_INSET, TILE_EDGE, amount)) + px(PILL_INSET)))
            .children(guide);
        // A row that stands for a pane of the layout can be picked up and dropped on a pane or on the sidebar.
        let dragged_pane = match &row.kind {
            RowKind::Session { session, leaf: Some(leaf), .. } => {
                Some(DraggedPane { leaf: *leaf, title: session_title(session).to_string() })
            }
            RowKind::Pane { entry, .. } => Some(DraggedPane { leaf: entry.leaf, title: entry.title.clone() }),
            _ => None,
        };
        let base = base.when_some(dragged_pane, |base, dragged| {
            base.on_drag(dragged, |dragged: &DraggedPane, _offset, _window, cx: &mut App| cx.new(|_| dragged.clone()))
        });
        // A row listed under another project's tab heading names its own project.
        let project = || {
            row.project_label
                .clone()
                .map(|label| div().flex_none().text_xs().text_color(rgb(theme.tokens.muted)).child(label))
        };
        match &row.kind {
            RowKind::Project { path, label, expanded, urgent, working } => {
                let dot = urgent.map_or(theme.tokens.muted, |tone| {
                    let colors = theme.tone(tone);
                    colors.fill.unwrap_or(colors.dot)
                });
                // The glow over the pill says a session in the project is working, whatever state the pill shows; its
                // band is the saturated color of that state.
                let glow = *working && sweeping(Tone::Working, self.animate, true);
                let band = theme.tone(urgent.unwrap_or(Tone::Working)).dot;
                let color = theme.project(path);
                let gantry = gantry_project::is_key(path);
                let editing = self.project_edit.as_ref().is_some_and(|edit| {
                    gantry && edit.from.as_deref().is_some_and(|from| gantry_project::same(from, label))
                });
                let mark = color.unwrap_or(theme.tokens.muted);
                let dragged = DraggedProject { root: path.clone(), label: label.clone() };
                // The hairline needs room: with less than `MIN_RULE` left between the name and the dot it is not drawn
                // and the name takes the space, so no stub is left. The width is the list's of the last frame.
                let rule = Extent::of(&self.scroll).is_none_or(|extent| {
                    let name = line_width(window, label, window.rem_size() * 0.875, FontWeight::SEMIBOLD);
                    let marks = theme.ui(PILL_WIDTH) + theme.ui(14.);
                    let chrome = theme.ui(12. + 2. + HEADING_INSET * 2. + 8. + 6.) + theme.ui(6.) * 3.;
                    px(extent.viewport.0) - chrome - marks - name >= theme.ui(MIN_RULE)
                });
                // The name starts further left than the sessions' bars, so the heading reads as their parent; the
                // project dot and the fold chevron sit together at the right, joined to the name by a hairline.
                base.pl(theme.ui(lerp(HEADING_INSET, TILE_EDGE, amount)) + px(PILL_INSET))
                    .on_drag(dragged, |dragged: &DraggedProject, _offset, _window, cx: &mut App| {
                        cx.new(|_| dragged.clone())
                    })
                    .child(
                        pill(None)
                            .pl(theme.ui(8.))
                            .pr(theme.ui(6.))
                            .gap(theme.ui(6.))
                            .children(gantry.then(|| {
                                svg()
                                    .path(LAYERS_ICON)
                                    .flex_none()
                                    .size(theme.ui(14.))
                                    .opacity(faded)
                                    .text_color(rgb(mark))
                            }))
                            .child(match editing.then(|| self.project_field(&theme, cx)).flatten() {
                                Some(field) => field.into_any_element(),
                                None => div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when_some(color, |name, color| name.text_color(rgb(color)))
                                    .when(!rule, |name| name.flex_1())
                                    .opacity(faded)
                                    .child(label.clone())
                                    .into_any_element(),
                            })
                            // A hairline in the project color joins the name to the dot and the chevron.
                            .when(rule, |pill| {
                                pill.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .h(px(1.))
                                        .opacity(faded)
                                        .bg(rgba((color.unwrap_or(theme.tokens.muted) << 8) | 0x61)),
                                )
                            })
                            // The dot keeps its place in the line (an empty slot) and is drawn over it, so that it can slide
                            // to the column's center when compact.
                            .child(div().flex_none().w(theme.ui(PILL_WIDTH)).h(theme.ui(8.)))
                            .child(
                                svg()
                                    .path(if *expanded { CHEVRON_DOWN_ICON } else { CHEVRON_RIGHT_ICON })
                                    .flex_none()
                                    .size(theme.ui(14.))
                                    .opacity(faded)
                                    .text_color(rgb(theme.tokens.muted)),
                            )
                            // Compact: a Gantry project's layers icon takes the place of the pill.
                            .when(gantry && amount > 0.0, |pill| {
                                pill.child(
                                    svg()
                                        .path(LAYERS_ICON)
                                        .absolute()
                                        .right(theme.ui(26. - (PILL_WIDTH - 8.) * amount + PILL_WIDTH / 2. - 7.))
                                        .top(relative(0.5))
                                        .mt(theme.ui(-7.))
                                        .size(theme.ui(14.))
                                        .opacity(amount)
                                        .text_color(rgb(dot)),
                                )
                            })
                            // Expanded: a Gantry project's × deletes it, in the pill's place while the heading is hovered.
                            .when(gantry && close_slot_shown(amount), |pill| {
                                let danger = theme.tokens.danger;
                                let name = label.clone();
                                pill.child(
                                    div()
                                        .id(("delete-project", index))
                                        .absolute()
                                        .right(theme.ui(26. + PILL_WIDTH / 2. - 8.))
                                        .top(relative(0.5))
                                        .mt(theme.ui(-8.))
                                        .size(theme.ui(16.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(5.))
                                        .cursor_pointer()
                                        .opacity(0.)
                                        .group_hover(format!("row-{index}"), |style| style.opacity(1.))
                                        .hover(|style| style.bg(rgba((danger << 8) | 0x24)))
                                        .child(
                                            svg()
                                                .path(CLOSE_ICON)
                                                .size(theme.ui(12.))
                                                .text_color(rgba((danger << 8) | 0xc7)),
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                                                cx.emit(SidebarEvent::DeleteProject(name.clone()));
                                                cx.stop_propagation();
                                            }),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .absolute()
                                    .right(theme.ui(26. - (PILL_WIDTH - 8.) * amount))
                                    .top(relative(0.5))
                                    .mt(theme.ui(-4.))
                                    .w(theme.ui(PILL_WIDTH))
                                    .h(theme.ui(8.))
                                    .rounded(px(3.))
                                    .bg(rgb(dot))
                                    // A Gantry project's pill gives way to its × while hovered, and to its icon when compact.
                                    .when(gantry && close_slot_shown(amount), |pill| {
                                        pill.group_hover(format!("row-{index}"), |style| style.opacity(0.))
                                    })
                                    .when(gantry && amount > 0.0, |pill| pill.opacity(1. - amount))
                                    .when(glow, |pill| {
                                        pill.child(pill_sweep(("pill-sweep", index), theme.ui(3.), band))
                                    }),
                            ),
                    )
            }
            RowKind::Session { session, tone, note, leaf, .. } => {
                let colors = theme.tone(*tone);
                let counts = self.file_counts.get(&(session.host.clone(), session.id.clone())).copied();
                let file_chip = counts.zip(*leaf).and_then(|(counts, leaf)| {
                    chip_shown(counts, matches!(tone, Tone::Closed | Tone::Paused), self.file_badge).then_some(leaf)
                });
                let files = counts.filter(|counts| counts.total > 0).map(files_line);
                let badge = dir_badge_for(
                    cx.global::<SettingsStore>().settings(),
                    session.claude_dir.as_deref(),
                    &session.host,
                )
                .map(|badge| {
                    dir_badge(&badge, &theme).size(theme.ui(ROW_CHIP)).text_size(theme.ui(11.)).rounded(px(RADIUS_TILE))
                })
                .filter(|_| close_slot_shown(amount));
                let hover = self.hover_buttons(index, &theme, cx).filter(|_| close_slot_shown(amount));
                let card = HoverCard {
                    title: session_title(session).to_string(),
                    status: Some(note.clone()),
                    dir: dir_badge_for(
                        cx.global::<SettingsStore>().settings(),
                        session.claude_dir.as_deref(),
                        &session.host,
                    ),
                    container: session.container.is_some(),
                    host: session.host.remote_name().map(String::from),
                    folder: Some(display_path(&session.cwd, std::env::home_dir().as_deref())),
                    files,
                    chrome: self.chrome.contains(&session.id),
                };
                let (container, remote) = (session.container.is_some(), !session.host.is_local());
                let chrome = card.chrome;
                let row_chip = file_chip
                    .filter(|_| close_slot_shown(amount))
                    .map(|leaf| file_chip_element(index, leaf, &theme, cx));
                let bubble = file_chip
                    .filter(|_| !close_slot_shown(amount))
                    .map(|leaf| file_bubble(index, leaf, colors, amount, &theme, cx));
                let compact_shell =
                    |on: bool| on.then(|| shell_dot(("shell-tile-compact", index), theme.ui(8.), &theme, self.animate));
                let letter = tile_letter(session_title(session)).to_string();
                base.tooltip(hover_card::tooltip(card)).child(
                    lined(pill(colors.fill))
                        .when(sweeping(*tone, self.animate, true), |pill| {
                            pill.relative().child(working_sweep(("sweep-row", index), px(RADIUS), &theme))
                        })
                        .text_color(rgb(colors.ink))
                        .child(
                            line_content(faded)
                                .children(lead_mark(*tone, &colors, &theme))
                                .child(
                                    title(session_title(session).to_string())
                                        .when_some(title_weight(marked, *tone), |title, weight| {
                                            title.font_weight(weight)
                                        }),
                                )
                                .children(hover)
                                .children(row_chips(
                                    [
                                        chrome.then_some(GLOBE_ICON),
                                        container.then_some(CONTAINER_ICON),
                                        remote.then_some(SSH_ICON),
                                    ],
                                    row_chip.map(IntoElement::into_any_element),
                                    (*tone == Tone::Shell).then(|| {
                                        shell_tile(("shell-tile", index), theme.ui(ROW_CHIP), &theme, self.animate)
                                            .into_any_element()
                                    }),
                                    badge.map(IntoElement::into_any_element),
                                    colors,
                                    &theme,
                                ))
                                .children(project()),
                        )
                        .children(bubble)
                        .when(amount > 0.0, |pill| {
                            pill.child(tile_glyph(letter.into_any_element(), amount, &theme)).child(corner_marks(
                                (lead_mark(*tone, &colors, &theme), compact_shell(*tone == Tone::Shell)),
                                chrome,
                                container,
                                remote,
                                colors.ink,
                                amount,
                                &theme,
                            ))
                        }),
                )
            }
            RowKind::Pane { entry, tone, note } if !entry.claude => {
                let hover = self.hover_buttons(index, &theme, cx).filter(|_| close_slot_shown(amount));
                base.tooltip(hover_card::tooltip(HoverCard {
                    title: entry.title.clone(),
                    status: Some(note.clone()),
                    dir: None,
                    container: false,
                    host: entry.host.remote_name().map(String::from),
                    folder: Some(display_path(&entry.cwd, std::env::home_dir().as_deref())),
                    files: None,
                    chrome: false,
                }))
                .child(
                    lined(pill(None))
                        .text_color(rgb(if *tone == Tone::Closed { theme.tokens.muted } else { theme.tokens.text }))
                        .child(
                            line_content(faded)
                                .child(if entry.preview {
                                    svg()
                                        .path(EYE_ICON)
                                        .flex_none()
                                        .size(theme.ui(14.))
                                        .text_color(rgb(theme.tokens.muted))
                                        .into_any_element()
                                } else {
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(rgb(theme.tokens.muted))
                                        .child(">_")
                                        .into_any_element()
                                })
                                .child(
                                    self.rename_field(RenameTarget::Pane(entry.leaf), &theme, cx)
                                        .unwrap_or_else(|| title(entry.title.clone())),
                                )
                                .children(hover)
                                .when(!entry.host.is_local(), |line| line.child(ssh_icon(theme.tokens.muted, &theme)))
                                .children(project()),
                        )
                        .when(amount > 0.0, |pill| {
                            let glyph = if entry.preview {
                                svg()
                                    .path(EYE_ICON)
                                    .flex_none()
                                    .size(theme.ui(16.))
                                    .text_color(rgb(theme.tokens.muted))
                                    .into_any_element()
                            } else {
                                ">_".into_any_element()
                            };
                            pill.child(tile_glyph(glyph, amount, &theme)).child(corner_marks(
                                (None, None),
                                false,
                                false,
                                !entry.host.is_local(),
                                theme.tokens.muted,
                                amount,
                                &theme,
                            ))
                        }),
                )
            }
            RowKind::Pane { entry, tone, note } => {
                let colors = theme.tone(*tone);
                let hover = self.hover_buttons(index, &theme, cx).filter(|_| close_slot_shown(amount));
                let card = HoverCard {
                    title: "New session".into(),
                    status: Some(note.clone()),
                    dir: None,
                    container: false,
                    host: entry.host.remote_name().map(String::from),
                    folder: Some(display_path(&entry.cwd, std::env::home_dir().as_deref())),
                    files: None,
                    chrome: entry.session.as_ref().is_some_and(|session| self.chrome.contains(session)),
                };
                let chrome = card.chrome;
                let compact_shell =
                    |on: bool| on.then(|| shell_dot(("shell-tile-compact", index), theme.ui(8.), &theme, self.animate));
                base.tooltip(hover_card::tooltip(card)).child(
                    lined(pill(colors.fill))
                        .when(sweeping(*tone, self.animate, true), |pill| {
                            pill.relative().child(working_sweep(("sweep-row", index), px(RADIUS), &theme))
                        })
                        .text_color(rgb(colors.ink))
                        .child(
                            line_content(faded)
                                .children(lead_mark(*tone, &colors, &theme))
                                .child(title("New session".into()))
                                .children(hover)
                                .children(row_chips(
                                    [chrome.then_some(GLOBE_ICON), None, (!entry.host.is_local()).then_some(SSH_ICON)],
                                    None,
                                    (*tone == Tone::Shell).then(|| {
                                        shell_tile(("shell-tile", index), theme.ui(ROW_CHIP), &theme, self.animate)
                                            .into_any_element()
                                    }),
                                    None,
                                    colors,
                                    &theme,
                                ))
                                .children(project()),
                        )
                        .when(amount > 0.0, |pill| {
                            pill.child(tile_glyph("N".into_any_element(), amount, &theme)).child(corner_marks(
                                (lead_mark(*tone, &colors, &theme), compact_shell(*tone == Tone::Shell)),
                                chrome,
                                false,
                                !entry.host.is_local(),
                                colors.ink,
                                amount,
                                &theme,
                            ))
                        }),
                )
            }
            RowKind::Tab { title: tab_title, panes, index: tab, first, .. } => {
                let hover = self.hover_buttons(index, &theme, cx).filter(|_| close_slot_shown(amount));
                base.on_drag(
                    DraggedTab { first: *first, title: tab_title.clone() },
                    |dragged: &DraggedTab, _offset, _window, cx: &mut App| cx.new(|_| dragged.clone()),
                )
                .when(amount >= 1.0, |base| {
                    base.tooltip(hover_card::tooltip(HoverCard {
                        title: tab_title.clone(),
                        status: Some(format!("Split tab · {panes} panes")),
                        dir: None,
                        container: false,
                        host: None,
                        folder: None,
                        files: None,
                        chrome: false,
                    }))
                })
                .child(
                    lined(pill(None))
                        .h(theme.ui(28.))
                        .child(
                            line_content(faded)
                                .child(
                                    self.rename_field(RenameTarget::Tab(*tab), &theme, cx)
                                        .unwrap_or_else(|| title(tab_title.clone()))
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(aside(format!("{panes} panes"), theme.tokens.muted))
                                .children(hover),
                        )
                        .when(amount > 0.0, |pill| {
                            // The pane count in a badge that fills with the accent as the column closes.
                            let badge = div()
                                .flex_none()
                                .size(theme.ui(22.))
                                .rounded(px(7.))
                                .border_1()
                                .border_color(rgb(theme.tokens.accent))
                                .bg(rgba(with_opacity(theme.tokens.accent, amount)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(theme.ui(12.))
                                .text_color(rgb(if amount > 0.5 {
                                    theme.tokens.on_accent
                                } else {
                                    theme.tokens.accent
                                }))
                                .child(panes.to_string());
                            pill.child(tile_glyph(badge.into_any_element(), amount, &theme))
                        }),
                )
            }
            RowKind::Empty => base.child(
                div()
                    .pl(theme.ui(39.))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_xs()
                    .italic()
                    .opacity(faded)
                    .text_color(rgb(theme.tokens.muted))
                    .child("Empty. Drag a session here."),
            ),
            RowKind::Detail { text, .. } => base.child(
                div()
                    .pl(theme.ui(39.))
                    .overflow_hidden()
                    .text_xs()
                    .italic()
                    .text_color(rgb(theme.tokens.muted))
                    .child(text.clone()),
            ),
            RowKind::TakeOver { .. } => {
                base.child(pill(None).pl(theme.ui(37.)).text_color(rgb(theme.tokens.accent)).child("Take over…"))
            }
        }
    }
}

/// The space left of the fill of a row, inside its group.
fn row_inset(row: &Row) -> f32 {
    match (&row.kind, row.in_tab) {
        (RowKind::Project { .. }, _) => HEADING_INSET,
        (_, true) => TAB_INSET,
        _ => SESSION_INSET,
    }
}

/// The selection ring, drawn by the list after all rows (inside its clip) so it passes over the neighbouring rows.
struct SelectionRing {
    /// The selected row, its group edges, the space left of its fill (`HEADING_INSET`, `SESSION_INSET` or `TAB_INSET`)
    /// and the ring color.
    row: Option<(usize, GroupEdges, f32, u32)>,
    /// How compact the sidebar is drawn.
    amount: f32,
    /// The row is inside a split tab's box (compact tiles there are narrower).
    boxed: bool,
    /// The row is a pane of a split tab (its tile is a little lower when compact).
    shrinks: bool,
    /// The theme's UI scale, for the paddings the row itself uses.
    theme: Theme,
}

impl UniformListDecoration for SelectionRing {
    fn compute(
        &self,
        visible_range: Range<usize>,
        bounds: Bounds<Pixels>,
        _scroll_offset: Point<Pixels>,
        item_height: Pixels,
        _item_count: usize,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let root = div().w(bounds.size.width).h(bounds.size.height);
        let Some((index, edges, inset, color)) = self.row.filter(|(index, ..)| visible_range.contains(index)) else {
            return root.into_any_element();
        };
        let theme = &self.theme;
        let out = px(RING + RING_GAP);
        // The fill sits inside the row's side padding, the group's 1 px side border and its own padding, and under
        // the group's top gap and top/bottom border.
        let top = item_height * index + if edges.first { theme.ui(8.) + px(1.) } else { px(0.) };
        let bottom = item_height * (index + 1) - if edges.last { px(1.) } else { px(0.) };
        let (left, side) = ring_insets(inset, self.boxed, self.amount);
        let (left, side) = (theme.ui(left) - out, theme.ui(side) - out);
        let shrink = theme.ui(if self.shrinks { 2. * self.amount } else { 0. });
        let ring = div()
            .absolute()
            .left(left)
            .right(side)
            .top(top + px(ROW_PAD_Y) + shrink - out)
            .h(bottom - top - px(ROW_PAD_Y * 2.) - shrink * 2. + out * 2.)
            .rounded(px(RADIUS) + out)
            .border_2()
            .border_color(rgb(color));
        root.child(ring).into_any_element()
    }
}

/// Whether a row is the one `target` names.
fn renames(kind: &RowKind, target: RenameTarget) -> bool {
    match (kind, target) {
        (RowKind::Pane { entry, .. }, RenameTarget::Pane(leaf)) => entry.leaf == leaf,
        (RowKind::Tab { index, .. }, RenameTarget::Tab(tab)) => *index == tab,
        _ => false,
    }
}

/// The drop cue of a dragged pane or split tab, from the row the pointer is over.
#[derive(Clone, Debug, PartialEq)]
struct DropHint {
    /// The row the pointer is over.
    row: usize,
    /// The project it would go to (its key).
    target: PathBuf,
    /// Where the item lands.
    at: DropAt,
}

/// The drop-in zone offered for the item being dragged.
#[derive(Clone, Debug, PartialEq)]
struct Zone {
    /// The dragged pane or split tab.
    source: DragSource,
    /// The folder project it goes back to (its key).
    folder: PathBuf,
    /// The display name of the Gantry project it is in now.
    project: String,
    /// The pointer has been outside the zone's box since it appeared: only then does it take a drop.
    armed: bool,
    /// The pointer is in the zone's box and the zone is armed: the drop cue shows.
    hovered: bool,
}

/// A split tab's heading being dragged to a new place inside its project.
#[derive(Clone)]
struct DraggedTab {
    /// The first leaf of the tab's panes, which names the tab among its project's items.
    first: NodeId,
    title: String,
}

impl Render for DraggedTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        div()
            .px(theme.ui(12.))
            .py(theme.ui(6.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(rgb(theme.tokens.accent))
            .bg(rgb(theme.tokens.raised))
            .text_color(rgb(theme.tokens.text))
            .text_sm()
            .font_family(UI_FONT)
            .font_weight(FontWeight::SEMIBOLD)
            .child(self.title.clone())
    }
}

/// A project heading being dragged to a new place in the list.
#[derive(Clone)]
struct DraggedProject {
    root: PathBuf,
    label: String,
}

impl Render for DraggedProject {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let color = theme.project(&self.root).unwrap_or(theme.tokens.accent);
        div()
            .px(theme.ui(12.))
            .py(theme.ui(6.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(rgb(color))
            .bg(rgb(theme.tokens.raised))
            .text_color(rgb(color))
            .text_sm()
            .font_family(UI_FONT)
            .font_weight(FontWeight::SEMIBOLD)
            .child(self.label.clone())
    }
}

/// Small rounded counters in the tones of a project's live sessions.
/// The tone of a session or pane row.
fn row_tone(row: &Row) -> Option<Tone> {
    match &row.kind {
        RowKind::Session { tone, .. } | RowKind::Pane { tone, .. } => Some(*tone),
        _ => None,
    }
}

/// The mark before a row's title: a ring for Closed, `↗` for Elsewhere, a pin for Unread, none for the other filled
/// tones.
fn lead_mark(tone: Tone, colors: &ToneColors, theme: &Theme) -> Option<gpui::Div> {
    match lead(tone) {
        Lead::None => None,
        Lead::Pin => Some(div().flex_none().child(pin_icon(colors.dot, theme))),
        Lead::Ring => {
            Some(div().flex_none().size(theme.ui(8.)).rounded_full().border_1().border_color(rgb(colors.dot)))
        }
        Lead::Arrow => Some(div().flex_none().w(theme.ui(10.)).text_color(rgb(colors.dot)).child("↗")),
        Lead::Pause => {
            Some(div().flex_none().child(svg().path(PAUSE_ICON).size(theme.ui(10.)).text_color(rgb(colors.dot))))
        }
    }
}

impl Render for SidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.animate = cx.global::<SettingsStore>().settings().animate_working && window.is_window_active();
        let focused = self.focus_handle.is_focused(window);
        // Clicking elsewhere (focus left the sidebar) cancels a rename.
        if !focused {
            self.renaming = None;
            self.project_edit = None;
        }
        // The rename field has the focus then, not the filter.
        let focused = focused && self.renaming.is_none() && self.project_edit.is_none();
        // The sessions list started to scroll (or fits again): the SSH hosts block may fold by itself.
        // Not while compact: the column's own bottom rows are taller, and a fold made then would still be there when
        // the sidebar expands.
        // A drag that ended (dropped elsewhere, cancelled) leaves no zone behind.
        if self.zone.is_some() && !cx.has_active_drag() {
            self.zone = None;
        }
        // Not while the drop-in zone is shown: it shrinks the list, which is no scrolling to react to.
        if follows_list_scroll(self.amount)
            && self.zone.is_none()
            && let Some(extent) = Extent::of(&self.scroll)
        {
            self.hosts_fold.observe(extent.contents.1 > extent.viewport.1 + 0.5);
        }
        let theme = theme(cx).clone();
        let amount = self.amount;
        div()
            .key_context("Sidebar")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_up(MouseButton::Middle, cx.listener(|this, _, _, _| this.middle_pressed = None))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme.tokens.surface))
            .text_color(rgb(theme.tokens.text))
            .font_family(UI_FONT)
            // A pane of a split tab dropped anywhere on the sidebar becomes a tab of its own.
            .drag_over::<DraggedPane>({
                let pullable = session_tree::pullable_leaves(&self.panes);
                let tint = rgba((theme.tokens.accent << 8) | 0x2e);
                move |style, dragged, _, _| if pullable.contains(&dragged.leaf) { style.bg(tint) } else { style }
            })
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedPane>, _, cx| {
                let source = DragSource::Pane(event.drag(cx).leaf);
                this.update_zone(source, event.bounds, event.event.position, cx)
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                let source = DragSource::Tab(event.drag(cx).first);
                this.update_zone(source, event.bounds, event.event.position, cx)
            }))
            // Any other drag (a project heading, files) shows no zone.
            .on_drag_move(cx.listener(|this, _: &DragMoveEvent<DraggedProject>, _, cx| this.clear_zone(cx)))
            .on_drag_move(cx.listener(|this, _: &DragMoveEvent<gpui::ExternalPaths>, _, cx| this.clear_zone(cx)))
            .on_drop(cx.listener(|this, dragged: &DraggedPane, _, cx| {
                this.drop_hint = None;
                if session_tree::pullable_leaves(&this.panes).contains(&dragged.leaf) {
                    cx.emit(SidebarEvent::PullOut(dragged.leaf));
                }
            }))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(theme.ui(36.))
                    .ml(theme.ui(10.))
                    .mr_3()
                    .mt_3()
                    .mb_1()
                    .when(self.amount < 1.0, |row| {
                        row.child(
                            div()
                                .id("filter")
                                .h(theme.ui(36.))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .opacity(1.0 - self.amount)
                                .px_3()
                                .flex()
                                .items_center()
                                .text_sm()
                                .rounded(px(RADIUS))
                                .bg(rgb(theme.tokens.raised))
                                .border_1()
                                .border_color(rgb(if focused { theme.tokens.accent } else { theme.tokens.line }))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                }))
                                .child(field::render(
                                    &self.filter,
                                    "Filter active sessions",
                                    focused,
                                    &theme,
                                    field::on_press(cx, |this, offset, clicks, _, cx| {
                                        this.filter.press(offset, clicks);
                                        cx.notify();
                                    }),
                                )),
                        )
                    })
                    // New project: the layers icon with a small plus; also the first tile of the compact column.
                    .child(
                        div()
                            .id("new-project")
                            .relative()
                            .flex_none()
                            .size(theme.ui(36.))
                            .when(self.amount < 1.0, |button| button.ml(theme.ui(6.) * (1.0 - self.amount)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(RADIUS))
                            .bg(rgb(theme.tokens.raised))
                            .border_1()
                            .border_color(rgb(theme.tokens.line))
                            .cursor_pointer()
                            .hover(|style| style.border_color(rgb(theme.tokens.accent)))
                            .tooltip(hover_card::tooltip(HoverCard {
                                title: "New project".into(),
                                status: None,
                                dir: None,
                                container: false,
                                host: None,
                                folder: None,
                                files: None,
                                chrome: false,
                            }))
                            .child(svg().path(LAYERS_ICON).size(theme.ui(18.)).text_color(rgb(theme.tokens.muted)))
                            .child(
                                div()
                                    .absolute()
                                    .right(theme.ui(3.))
                                    .bottom(theme.ui(3.))
                                    .size(theme.ui(11.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(rgb(theme.tokens.accent))
                                    .text_color(rgb(theme.tokens.on_accent))
                                    .text_size(theme.ui(10.))
                                    .child("+"),
                            )
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(SidebarEvent::StartProject))),
                    ),
            )
            .when(self.settings_open, |this| {
                let out = RING + RING_GAP;
                let ring = self.settings_active.then(|| {
                    div()
                        .absolute()
                        .top(px(-out))
                        .bottom(px(-out))
                        .left(px(-out))
                        .right(px(-out))
                        .rounded(px(RADIUS + out))
                        .border_2()
                        .border_color(rgb(theme.selection()))
                });
                this.child(
                    div()
                        .relative()
                        .h(theme.ui(ROW_HEIGHT - 4.))
                        .flex_none()
                        .p(px(PILL_INSET))
                        .ml(theme.ui(12. - 8. * amount))
                        .mr(theme.ui(12. - 8. * amount))
                        .mb_1()
                        .children(ring)
                        .child(
                            div()
                                .id("settings-row")
                                .size_full()
                                .overflow_hidden()
                                .pl(theme.ui(12. + 3. * amount))
                                .pr(theme.ui(12. * (1. - amount)))
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .rounded(px(RADIUS))
                                .bg(rgb(theme.tokens.text))
                                .text_color(rgb(theme.tokens.ground))
                                .cursor_pointer()
                                .when(amount >= 1.0, |row| {
                                    row.tooltip(hover_card::tooltip(HoverCard {
                                        title: "Settings".into(),
                                        status: None,
                                        dir: None,
                                        container: false,
                                        host: None,
                                        folder: None,
                                        files: None,
                                        chrome: false,
                                    }))
                                })
                                .child("⚙")
                                .child(div().flex_1().min_w_0().truncate().opacity(1. - amount).child("Settings"))
                                .children((amount < 1.0).then(|| {
                                    div()
                                        .id("close-settings")
                                        .flex_none()
                                        .size(theme.ui(20.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .text_xs()
                                        .hover(|style| style.bg(rgba(0x00000026)))
                                        .child("×")
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(SidebarEvent::CloseSettings);
                                        }))
                                }))
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::ShowSettings)))
                                .on_mouse_down(
                                    MouseButton::Middle,
                                    cx.listener(|this, _, _, cx| {
                                        this.middle_pressed = Some(None);
                                        cx.stop_propagation();
                                    }),
                                )
                                .on_mouse_up(
                                    MouseButton::Middle,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        if this.middle_pressed.take() == Some(None) {
                                            cx.emit(SidebarEvent::CloseSettings);
                                        }
                                    }),
                                ),
                        ),
                )
            })
            .when_some(self.git_row.clone(), |this, label| {
                let out = RING + RING_GAP;
                this.child(
                    div()
                        .relative()
                        .h(theme.ui(ROW_HEIGHT - 4.))
                        .flex_none()
                        .p(px(PILL_INSET))
                        .ml(theme.ui(12. - 8. * amount))
                        .mr(theme.ui(12. - 8. * amount))
                        .mb_1()
                        .child(
                            div()
                                .absolute()
                                .top(px(-out))
                                .bottom(px(-out))
                                .left(px(-out))
                                .right(px(-out))
                                .rounded(px(RADIUS + out))
                                .border_2()
                                .border_color(rgb(theme.selection())),
                        )
                        .child(
                            div()
                                .id("git-row")
                                .size_full()
                                .overflow_hidden()
                                .pl(theme.ui(12. + 3. * amount))
                                .pr(theme.ui(12. * (1. - amount)))
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .rounded(px(RADIUS))
                                .bg(rgb(theme.tokens.text))
                                .text_color(rgb(theme.tokens.ground))
                                .when(amount >= 1.0, |row| {
                                    row.tooltip(hover_card::tooltip(HoverCard {
                                        title: "Git".into(),
                                        status: Some(label.to_string()),
                                        dir: None,
                                        container: false,
                                        host: None,
                                        folder: None,
                                        files: None,
                                        chrome: false,
                                    }))
                                })
                                .child("⎇")
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .opacity(1. - amount)
                                        .child(format!("Git · {label}")),
                                )
                                .children((amount < 1.0).then(|| {
                                    div()
                                        .id("close-git")
                                        .flex_none()
                                        .size(theme.ui(20.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .text_xs()
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgba(0x00000026)))
                                        .child("×")
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(SidebarEvent::CloseGit);
                                        }))
                                })),
                        ),
                )
            })
            .child(
                // Dropping a project heading on the empty space below the rows puts it last.
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .on_drop(
                        cx.listener(|this, dragged: &DraggedProject, _, cx| this.drop_project(&dragged.root, None, cx)),
                    )
                    // The name field of a project being made: an empty heading at the top of the list.
                    .children(
                        self.project_edit.as_ref().filter(|edit| edit.from.is_none() || edit.error.is_some()).map(
                            |edit| {
                                div()
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .mx(theme.ui(12.))
                                    .mb(theme.ui(4.))
                                    .when(edit.from.is_none(), |card| {
                                        card.child(
                                            div()
                                                .h(theme.ui(34.))
                                                .px(theme.ui(10.))
                                                .flex()
                                                .items_center()
                                                .gap(theme.ui(6.))
                                                .rounded(px(RADIUS))
                                                .border_1()
                                                .border_color(rgb(theme.tokens.accent))
                                                .child(
                                                    svg()
                                                        .path(LAYERS_ICON)
                                                        .size(theme.ui(14.))
                                                        .text_color(rgb(theme.tokens.muted)),
                                                )
                                                .children(self.project_field(&theme, cx)),
                                        )
                                    })
                                    .children(edit.error.and_then(ProjectError::message).map(|message| {
                                        div()
                                            .px(theme.ui(10.))
                                            .pt(theme.ui(2.))
                                            .text_xs()
                                            .text_color(rgb(theme.tokens.danger))
                                            .child(message)
                                    }))
                            },
                        ),
                    )
                    .child(
                        uniform_list(
                            "session-rows",
                            self.rows.len(),
                            cx.processor(|this, range: Range<usize>, window, cx| {
                                range.map(|index| this.render_row(index, window, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .with_decoration(SelectionRing {
                            row: self.selected_index().map(|index| {
                                let edges = session_tree::group_edges(&self.rows, index);
                                (index, edges, row_inset(&self.rows[index]), theme.selection())
                            }),
                            amount,
                            boxed: self
                                .selected_index()
                                .is_some_and(|index| session_tree::tab_group_edges(&self.rows, index).is_some()),
                            shrinks: self.selected_index().is_some_and(|index| self.rows[index].in_tab),
                            theme: theme.clone(),
                        })
                        .track_scroll(&self.scroll)
                        // Room under the last row for its ring.
                        .pb(px(RING + RING_GAP))
                        .flex_1(),
                    )
                    .children(self.render_zone(&theme, cx)),
            )
            .child(self.render_hosts(&theme, cx))
            .child(
                div()
                    .id("recent-sessions")
                    .flex_none()
                    .relative()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .h(theme.ui(34.))
                    .mx(theme.ui(lerp(12., 6., amount)))
                    .mt_2()
                    .px(theme.ui(12. * (1. - amount)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(rgba(with_opacity(theme.tokens.line, 1. - amount)))
                    .text_xs()
                    .text_color(rgb(theme.tokens.muted))
                    .cursor_pointer()
                    .hover(|style| style.text_color(rgb(theme.tokens.text)))
                    .child(div().flex_1().opacity(1. - amount).child("Recent sessions"))
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .bg(rgb(theme.tokens.raised))
                            .opacity(1. - amount)
                            .child(shortcut_label(cx.global::<SettingsStore>().settings(), "openRecents")),
                    )
                    .when(amount > 0.0, |row| row.child(tile_glyph("↺".into_any_element(), amount, &theme)))
                    .when(amount >= 1.0, |row| {
                        row.tooltip(hover_card::tooltip(HoverCard {
                            title: "Recent sessions".into(),
                            status: Some(shortcut_label(cx.global::<SettingsStore>().settings(), "openRecents")),
                            dir: None,
                            container: false,
                            host: None,
                            folder: None,
                            files: None,
                            chrome: false,
                        }))
                    })
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::OpenRecents))),
            )
            .child(
                div()
                    .flex_none()
                    .px(theme.ui(lerp(12., 6., amount)))
                    .py_3()
                    .flex()
                    .flex_col()
                    .text_sm()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.ui(8. * (1. - amount)))
                            .child(
                                div()
                                    .id("new-claude")
                                    .relative()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .flex_1()
                                    .min_w_0()
                                    .h(theme.ui(36.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(RADIUS))
                                    .bg(rgb(theme.tokens.accent))
                                    .text_color(rgb(theme.tokens.on_accent))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .cursor_pointer()
                                    .hover(|style| style.opacity(0.9))
                                    .child(div().opacity(1. - amount).child("New Claude session"))
                                    .when(amount > 0.0, |button| {
                                        button.child(tile_glyph("+".into_any_element(), amount, &theme))
                                    })
                                    .when(amount >= 1.0, |button| {
                                        button.tooltip(hover_card::tooltip(HoverCard {
                                            title: "New Claude session".into(),
                                            status: Some(shortcut_label(
                                                cx.global::<SettingsStore>().settings(),
                                                "openLauncher",
                                            )),
                                            dir: None,
                                            container: false,
                                            host: None,
                                            folder: None,
                                            files: None,
                                            chrome: false,
                                        }))
                                    })
                                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                        cx.emit(SidebarEvent::New { claude: true })
                                    })),
                            )
                            // Beside "New Claude session" when expanded; the compact column puts it below instead.
                            .child(self.new_terminal_button("new-shell", 1. - amount, &theme, cx)),
                    )
                    .when(amount > 0.0, |column| {
                        column.child(
                            div()
                                .h(theme.ui(36. * amount + 6. * amount))
                                .pt(theme.ui(6. * amount))
                                .overflow_hidden()
                                .opacity(amount)
                                .child(self.new_terminal_button("new-shell-compact", amount, &theme, cx).w_full()),
                        )
                    }),
            )
            .when_some(self.menu.as_ref(), |el, menu| {
                let pick = cx.listener(|this, action: &MenuAction, _, cx| {
                    this.menu = None;
                    cx.emit(SidebarEvent::Dismiss);
                    cx.emit(SidebarEvent::Menu(action.clone()));
                    cx.notify();
                });
                let dismiss = cx.listener(|this, _: &(), _, cx| {
                    this.menu = None;
                    cx.emit(SidebarEvent::Dismiss);
                    cx.notify();
                });
                el.child(context_menu::render(
                    "sidebar-menu",
                    menu,
                    &theme,
                    cx.global::<SettingsStore>().settings(),
                    window.viewport_size().height - gpui::px(16.),
                    move |action, window, cx| pick(action, window, cx),
                    move |window, cx| dismiss(&(), window, cx),
                ))
            })
    }
}

/// The weight of a session row's title: bold when marked as working on, else semibold while it needs input, else the
/// default.
fn title_weight(marked: bool, tone: Tone) -> Option<FontWeight> {
    if marked { Some(FontWeight::BOLD) } else { (tone == Tone::NeedsInput).then_some(FontWeight::SEMIBOLD) }
}

/// A one-line hover card naming a button.
fn tip(title: &'static str) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    hover_card::tooltip(HoverCard { title: title.into(), ..HoverCard::default() })
}

/// Whether a row has its hover buttons (and config badge) at this compact `amount`: not on a compact tile, where
/// they are invisible and must not take clicks.
fn close_slot_shown(amount: f32) -> bool {
    amount <= 0.5
}

/// Whether the sessions list's scrolling may fold the SSH hosts card: only while the sidebar is fully expanded.
fn follows_list_scroll(amount: f32) -> bool {
    amount == 0.0
}

/// `from` at `amount` 0, `to` at 1.
fn lerp(from: f32, to: f32, amount: f32) -> f32 {
    from + (to - from) * amount
}

/// The working-on border inside a marked row's pill: a 2.5 px edge in `color` and, inside it, a 1.5 px glow of the same
/// color at a quarter strength.
fn marked_rings(color: u32) -> [gpui::Div; 2] {
    let ring = |inset: f32, width: f32, color: u32| {
        div()
            .absolute()
            .top(px(inset))
            .bottom(px(inset))
            .left(px(inset))
            .right(px(inset))
            .rounded(px(RADIUS - inset))
            .border(px(width))
            .border_color(rgba(color))
    };
    [ring(0., 2.5, with_opacity(color, 1.)), ring(2.5, 1.5, with_opacity(color, 0.25))]
}

/// `color` (`0xRRGGBB`) at `opacity` (0..1) as `rgba` bits.
fn with_opacity(color: u32, opacity: f32) -> u32 {
    (color << 8) | (opacity.clamp(0., 1.) * 255.).round() as u32
}

/// How far in, from the list's left and right edges, the selection ring starts for a row whose fill is `inset` from
/// its group when expanded, with the sidebar `amount` compact; `boxed` = the row is inside a split tab's box (its tile
/// is narrower). In `theme.ui` units, before the ring's own width and gap are taken off.
fn ring_insets(inset: f32, boxed: bool, amount: f32) -> (f32, f32) {
    let compact = if boxed { 7.0 } else { 4.0 };
    (lerp(7.0 + inset, compact, amount), lerp(17.0, compact, amount))
}

/// The marks a compact tile shows in its corners: the unread pin, closed ring or ↗ top right, the Chrome, container
/// and SSH icons top left, the background shell tile (`shell`, with `lead` as a pair) bottom left. They fade in with
/// `amount`.
fn corner_marks(
    (lead, shell): (Option<gpui::Div>, Option<gpui::Div>),
    chrome: bool,
    container: bool,
    ssh: bool,
    ink: u32,
    amount: f32,
    theme: &Theme,
) -> gpui::Div {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0()
        .opacity(amount)
        .children(lead.map(|mark| mark.absolute().top(theme.ui(2.)).right(theme.ui(4.))))
        .child(
            div()
                .absolute()
                .top(theme.ui(2.))
                .left(theme.ui(12.))
                .flex()
                .flex_row()
                .gap(px(2.))
                .when(chrome, |icons| icons.child(globe_icon(ink, theme).size(theme.ui(10.))))
                .when(container, |icons| icons.child(container_icon(ink, theme).size(theme.ui(10.))))
                .when(ssh, |icons| icons.child(ssh_icon(ink, theme).size(theme.ui(10.)))),
        )
        .children(shell.map(|tile| tile.absolute().bottom(theme.ui(1.)).left(theme.ui(12.))))
}

/// The chip's background and glyph color: the row's ink as background and its fill (else the `surface`) as glyph.
fn chip_colors(colors: ToneColors, surface: u32) -> (u32, u32) {
    (colors.ink, colors.fill.unwrap_or(surface))
}

/// A sidebar row's chips after its title, 3 px apart: the quiet Chrome, dev container and SSH chips (`quiet`, each
/// `Some` when shown), then the file chip, the shell tile and the config badge. `None` when the row has none, so an
/// empty group adds no gap after the title.
fn row_chips(
    quiet: [Option<&'static str>; 3],
    file: Option<AnyElement>,
    shell: Option<AnyElement>,
    badge: Option<AnyElement>,
    colors: ToneColors,
    theme: &Theme,
) -> Option<gpui::Div> {
    let fill = colors.fill.unwrap_or(theme.tokens.surface);
    let chips: Vec<AnyElement> = quiet
        .into_iter()
        .flatten()
        .map(|icon| quiet_chip(icon, colors.ink, fill, theme).into_any_element())
        .chain(file)
        .chain(shell)
        .chain(badge)
        .collect();
    (!chips.is_empty()).then(|| div().flex_none().flex().items_center().gap(theme.ui(ROW_CHIP_GAP)).children(chips))
}

/// The file chip of a session row: a dark file glyph on a light square (the theme's text color), the same on every
/// row color. A click opens its preview.
fn file_chip_element(
    index: usize,
    leaf: NodeId,
    theme: &Theme,
    cx: &mut Context<SidebarView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("file-chip", index))
        .flex_none()
        .size(theme.ui(ROW_CHIP))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(RADIUS_TILE))
        .cursor_pointer()
        .bg(rgb(theme.tokens.text))
        .child(svg().path(FILE_ICON).flex_none().size(theme.ui(ROW_CHIP_GLYPH)).text_color(rgb(theme.tokens.surface)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                cx.emit(SidebarEvent::Menu(MenuAction::OpenPreview(leaf)));
                cx.stop_propagation();
            }),
        )
}

/// A compact tile's bubble on its bottom-right corner: the file glyph; fades in with `amount`.
fn file_bubble(
    index: usize,
    leaf: NodeId,
    colors: ToneColors,
    amount: f32,
    theme: &Theme,
    cx: &mut Context<SidebarView>,
) -> gpui::Stateful<gpui::Div> {
    let (background, glyph) = chip_colors(colors, theme.tokens.surface);
    div()
        .id(("file-bubble", index))
        .absolute()
        .bottom(theme.ui(1.))
        .right(theme.ui(3.))
        .size(theme.ui(14.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .opacity(amount)
        .bg(rgb(background))
        .child(svg().path(FILE_ICON).flex_none().size(theme.ui(9.)).text_color(rgb(glyph)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                cx.emit(SidebarEvent::Menu(MenuAction::OpenPreview(leaf)));
                cx.stop_propagation();
            }),
        )
}

/// What a compact tile shows in its middle, centered: the title's letter, `>_` or the pane count. It fades in with
/// `amount`.
fn tile_glyph(content: AnyElement, amount: f32, theme: &Theme) -> gpui::Div {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0()
        .flex()
        .items_center()
        .justify_center()
        .opacity(amount)
        .font_weight(FontWeight::BOLD)
        .text_size(theme.ui(15.))
        .child(content)
}

/// The filter text that applies when the sidebar is `amount` compact: none once it is past half way, the text itself
/// is kept for when it expands again.
fn applied_filter(text: &str, amount: f32) -> &str {
    if amount > 0.5 { "" } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marked_title_is_bold_even_when_it_needs_input() {
        assert_eq!(title_weight(true, Tone::NeedsInput), Some(FontWeight::BOLD));
        assert_eq!(title_weight(true, Tone::Idle), Some(FontWeight::BOLD));
        assert_eq!(title_weight(false, Tone::NeedsInput), Some(FontWeight::SEMIBOLD));
        assert_eq!(title_weight(false, Tone::Working), None);
    }

    #[test]
    fn compact_tiles_have_no_close_slot_and_the_list_does_not_feed_the_hosts_fold() {
        assert!(close_slot_shown(0.0));
        assert!(close_slot_shown(0.5));
        assert!(!close_slot_shown(0.6));
        assert!(!close_slot_shown(1.0));
        assert!(follows_list_scroll(0.0));
        assert!(!follows_list_scroll(0.01));
        assert!(!follows_list_scroll(1.0));
    }

    #[test]
    fn ring_insets_follow_the_amount() {
        // Expanded: the existing values (group padding + border + the row's inset on the left, 17 on the right).
        assert_eq!(ring_insets(SESSION_INSET, false, 0.0), (22.0, 17.0));
        assert_eq!(ring_insets(TAB_INSET, true, 0.0), (44.0, 17.0));
        // Compact: 6 px from the column's edge (9 px inside a split tab's box), less the row's own `PILL_INSET`.
        assert_eq!(ring_insets(SESSION_INSET, false, 1.0), (4.0, 4.0));
        assert_eq!(ring_insets(TAB_INSET, true, 1.0), (7.0, 7.0));
        assert_eq!(ring_insets(SESSION_INSET, false, 0.5), (13.0, 10.5));
    }

    #[test]
    fn colors_fade_with_their_opacity() {
        assert_eq!(with_opacity(0x112233, 1.0), 0x112233ff);
        assert_eq!(with_opacity(0x112233, 0.0), 0x11223300);
        assert_eq!(with_opacity(0x112233, 0.5), 0x11223380);
        assert_eq!(lerp(10.0, 3.0, 0.5), 6.5);
    }

    #[test]
    fn chip_colors_fill_with_the_ink() {
        let colors = ToneColors { fill: Some(0x123456), ink: 0xffffff, dot: 0 };
        assert_eq!(chip_colors(colors, 0x111111), (0xffffff, 0x123456));
        let bare = ToneColors { fill: None, ..colors };
        assert_eq!(chip_colors(bare, 0x111111), (0xffffff, 0x111111));
    }

    #[test]
    fn the_filter_is_ignored_while_compact_and_kept_for_later() {
        assert_eq!(applied_filter("abc", 0.0), "abc");
        assert_eq!(applied_filter("abc", 0.5), "abc");
        assert_eq!(applied_filter("abc", 0.6), "");
        assert_eq!(applied_filter("abc", 1.0), "");
    }
}
