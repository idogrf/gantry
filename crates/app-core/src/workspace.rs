//! The GUI's workspace: tabs of split panes, what each pane runs, and reconciling a saved layout
//! with the daemon's live panes at startup.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use protocol::host::{HostId, PaneKey};
use protocol::message::{
    PaneId, PaneInfo, SentFile, SessionInfo, SessionState, SessionStatus, SpawnRequest, claude_session,
};
use serde::{Deserialize, Serialize};

use crate::attention::most_urgent;
use crate::gantry_project::{self, ProjectError};
use crate::launcher::HostFolder;
use crate::preview;
use crate::sessions::SessionStore;
use crate::settings::{Settings, ShellSettings, expand_home};
use crate::sidebar_order::SidebarOrder;
use crate::split_tree::{Axis, Direction, DropZone, Node, NodeId};
use crate::theme_colors::{ProjectColor, Tint};

/// Program name of Claude Code.
pub const CLAUDE: &str = "claude";

/// What a pane runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLaunch {
    /// Program.
    pub program: String,
    /// Arguments.
    pub args: Vec<String>,
    /// Directory it runs in.
    pub cwd: PathBuf,
    /// Host folder of the dev container it runs in; `None` = this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<PathBuf>,
    /// Runs Claude Code, whatever the program is called. Layouts from before this flag leave it unset and
    /// fall back to the program name (see `is_claude`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claude: bool,
    /// The host Claude config dir it runs with; `None` = the daemon's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_dir: Option<PathBuf>,
    /// Extra environment variables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
}

/// The config dirs in effect: the configured list, or the implicit Default (the daemon's dir, `claude`, no
/// arguments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeDirs {
    /// The dirs, in settings order.
    pub dirs: Vec<ResolvedDir>,
    /// Index of the default dir.
    pub default: usize,
}

/// One config dir with its path expanded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedDir {
    /// Display name.
    pub name: String,
    /// Directory, `~` expanded.
    pub path: PathBuf,
    /// Program that runs Claude.
    pub command: String,
    /// Arguments placed before Gantry's own.
    pub args: Vec<String>,
    /// Picked badge color.
    pub color: Option<ProjectColor>,
}

/// A config dir's mark on sessions, tabs and pane headers: the first letter of its name on its color.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirBadge {
    /// The dir's name.
    pub name: String,
    /// Its first letter, upper-cased.
    pub letter: String,
    /// The picked color, else the automatic color of its path.
    pub color: ProjectColor,
}

impl ResolvedDir {
    /// Its badge.
    pub fn badge(&self) -> DirBadge {
        let letter = self.name.chars().next().map(|first| first.to_uppercase().collect()).unwrap_or_default();
        DirBadge {
            name: self.name.clone(),
            letter,
            color: self.color.unwrap_or_else(|| ProjectColor::auto(&self.path)),
        }
    }
}

impl ClaudeDirs {
    /// The dirs of `settings`; with none configured, the implicit "Default" at `daemon_dir` (else `<home>/.claude`).
    pub fn from_settings(settings: &Settings, daemon_dir: Option<&Path>, home: Option<&Path>) -> ClaudeDirs {
        if settings.claude_dirs.is_empty() {
            let path =
                daemon_dir.map(Path::to_path_buf).or_else(|| home.map(|home| home.join(".claude"))).unwrap_or_default();
            return ClaudeDirs {
                dirs: vec![ResolvedDir {
                    name: "Default".into(),
                    path,
                    command: CLAUDE.into(),
                    args: Vec::new(),
                    color: None,
                }],
                default: 0,
            };
        }
        let dirs: Vec<ResolvedDir> = settings
            .claude_dirs
            .iter()
            .map(|dir| ResolvedDir {
                name: dir.name.clone(),
                path: expand_home(&dir.path, home),
                command: dir.command.clone(),
                args: dir.args.clone(),
                color: dir.color,
            })
            .collect();
        let default = settings
            .default_claude_dir
            .as_deref()
            .and_then(|name| dirs.iter().position(|dir| dir.name == name))
            .unwrap_or(0);
        ClaudeDirs { dirs, default }
    }

    /// The dir for a new session in `folder`: the explicit `pick` (a name), else the one remembered for exactly
    /// this folder, else the default. Names that match no dir are skipped.
    pub fn for_folder(&self, folder: &Path, pick: Option<&str>, memory: &BTreeMap<PathBuf, String>) -> &ResolvedDir {
        let named = |name: &str| self.dirs.iter().find(|dir| dir.name == name);
        pick.and_then(named)
            .or_else(|| memory.get(folder).and_then(|name| named(name)))
            .unwrap_or(&self.dirs[self.default])
    }

    /// The dir at `path`, if configured.
    pub fn by_path(&self, path: &Path) -> Option<&ResolvedDir> {
        self.dirs.iter().find(|dir| dir.path == path)
    }
}

impl PaneLaunch {
    /// A new Claude Code session, with its own `--session-id`, in `cwd`.
    pub fn claude(cwd: PathBuf) -> PaneLaunch {
        PaneLaunch {
            program: CLAUDE.into(),
            args: vec!["--session-id".into(), uuid::Uuid::new_v4().to_string()],
            cwd,
            container: None,
            claude: true,
            claude_dir: None,
            env: Vec::new(),
        }
    }

    /// The launch of a preview pane: it runs nothing, `cwd` is the followed Claude leaf's folder.
    pub fn preview(cwd: PathBuf) -> PaneLaunch {
        PaneLaunch {
            program: String::new(),
            args: Vec::new(),
            cwd,
            container: None,
            claude: false,
            claude_dir: None,
            env: Vec::new(),
        }
    }

    /// This launch with `--name <name>` added: Claude renames the session it starts or resumes.
    pub fn with_name(mut self, name: &str) -> PaneLaunch {
        self.args.extend(["--name".into(), name.into()]);
        self
    }

    /// This launch with `--chrome` added (once): Claude starts with Claude in Chrome turned on.
    pub fn with_chrome(mut self) -> PaneLaunch {
        if !self.args.iter().any(|arg| arg == "--chrome") {
            self.args.push("--chrome".into());
        }
        self
    }

    /// Claude Code resuming `session` in `cwd`, in the dev container serving `container` (`None` = this machine).
    pub fn resume(session: &str, cwd: PathBuf, container: Option<PathBuf>) -> PaneLaunch {
        PaneLaunch {
            program: CLAUDE.into(),
            args: vec!["--resume".into(), session.into()],
            cwd,
            container,
            claude: true,
            claude_dir: None,
            env: Vec::new(),
        }
    }

    /// A new Claude Code session in `cwd` with `dir`'s command and arguments. A dir other than `daemon_dir` adds
    /// `CLAUDE_CONFIG_DIR`. In a dev container (`container`) the program stays `claude`, the container's own config
    /// dir applies and only the dir's arguments are kept.
    pub fn claude_with(
        cwd: PathBuf,
        dir: &ResolvedDir,
        daemon_dir: Option<&Path>,
        container: Option<PathBuf>,
    ) -> PaneLaunch {
        let mut args = dir.args.clone();
        args.extend(["--session-id".into(), uuid::Uuid::new_v4().to_string()]);
        Self::claude_in(cwd, args, dir, daemon_dir, container)
    }

    /// Claude Code resuming `session` in `cwd`. `session_dir` is the config dir the session was recorded in: its
    /// command and arguments are used when it is configured (else the default dir's), and `CLAUDE_CONFIG_DIR`
    /// keeps pointing at it unless it is the daemon's own.
    pub fn resume_with(
        session: &str,
        cwd: PathBuf,
        container: Option<PathBuf>,
        session_dir: Option<&Path>,
        dirs: &ClaudeDirs,
        daemon_dir: Option<&Path>,
    ) -> PaneLaunch {
        Self::session_with("--resume", session, cwd, container, session_dir, dirs, daemon_dir)
    }

    /// Like `resume_with`, for a session with no transcript yet: starts it afresh under the same id (`--session-id`).
    pub fn restart_with(
        session: &str,
        cwd: PathBuf,
        container: Option<PathBuf>,
        session_dir: Option<&Path>,
        dirs: &ClaudeDirs,
        daemon_dir: Option<&Path>,
    ) -> PaneLaunch {
        Self::session_with("--session-id", session, cwd, container, session_dir, dirs, daemon_dir)
    }

    fn session_with(
        flag: &str,
        session: &str,
        cwd: PathBuf,
        container: Option<PathBuf>,
        session_dir: Option<&Path>,
        dirs: &ClaudeDirs,
        daemon_dir: Option<&Path>,
    ) -> PaneLaunch {
        let configured = session_dir.and_then(|path| dirs.by_path(path));
        let dir = configured.unwrap_or(&dirs.dirs[dirs.default]);
        let mut args = dir.args.clone();
        args.extend([flag.into(), session.into()]);
        let recorded =
            ResolvedDir { path: session_dir.map_or_else(|| dir.path.clone(), Path::to_path_buf), ..dir.clone() };
        Self::claude_in(cwd, args, &recorded, daemon_dir, container)
    }

    fn claude_in(
        cwd: PathBuf,
        args: Vec<String>,
        dir: &ResolvedDir,
        daemon_dir: Option<&Path>,
        container: Option<PathBuf>,
    ) -> PaneLaunch {
        if container.is_some() {
            return PaneLaunch {
                program: CLAUDE.into(),
                args,
                cwd,
                container,
                claude: true,
                claude_dir: None,
                env: Vec::new(),
            };
        }
        let own = daemon_dir == Some(dir.path.as_path());
        PaneLaunch {
            program: dir.command.clone(),
            args,
            cwd,
            container: None,
            claude: true,
            claude_dir: (!own).then(|| dir.path.clone()),
            env: if own {
                Vec::new()
            } else {
                vec![("CLAUDE_CONFIG_DIR".into(), dir.path.to_string_lossy().into_owned())]
            },
        }
    }

    /// A launch typed on the command line (`gantry -- claude …`): when the program is Claude, it becomes a Claude
    /// session like one started in Gantry. The program and the typed arguments stay as typed; a `--session-id` is
    /// added unless the arguments already pick or continue a session, and the config dir is the folder's `dir`.
    pub fn as_command_line(self, dir: &ResolvedDir, daemon_dir: Option<&Path>) -> PaneLaunch {
        const NOT_SESSIONS: [&str; 12] = [
            "mcp",
            "config",
            "update",
            "doctor",
            "install",
            "plugin",
            "setup-token",
            "migrate-installer",
            "-v",
            "--version",
            "-h",
            "--help",
        ];
        let is_claude = Path::new(&self.program).file_stem().is_some_and(|stem| stem == CLAUDE);
        if !is_claude || self.args.first().is_some_and(|first| NOT_SESSIONS.contains(&first.as_str())) {
            return self;
        }
        let mut args = self.args;
        let has_session = args.iter().any(|arg| {
            matches!(arg.as_str(), "--resume" | "-r" | "--session-id" | "--continue" | "-c")
                || arg.starts_with("--resume=")
                || arg.starts_with("--session-id=")
        });
        if !has_session {
            args.extend(["--session-id".into(), uuid::Uuid::new_v4().to_string()]);
        }
        let own = daemon_dir == Some(dir.path.as_path());
        PaneLaunch {
            args,
            claude: true,
            claude_dir: (!own).then(|| dir.path.clone()),
            env: if own {
                Vec::new()
            } else {
                vec![("CLAUDE_CONFIG_DIR".into(), dir.path.to_string_lossy().into_owned())]
            },
            ..self
        }
    }

    /// A shell in `cwd`; an empty `shell.program` is the daemon's default shell.
    pub fn shell(cwd: PathBuf, shell: &ShellSettings) -> PaneLaunch {
        PaneLaunch {
            program: shell.program.clone(),
            args: shell.args.clone(),
            cwd,
            container: None,
            claude: false,
            claude_dir: None,
            env: Vec::new(),
        }
    }

    /// The same launch, in the dev container serving `host_folder` (`None` = this machine).
    pub fn in_container(self, host_folder: Option<PathBuf>) -> PaneLaunch {
        PaneLaunch { container: host_folder, ..self }
    }

    /// The Claude session this command line names (`--session-id`, `--resume`, `-r`).
    pub fn session(&self) -> Option<&str> {
        claude_session(self.is_claude(), &self.program, &self.args)
    }

    /// Whether this runs Claude Code.
    pub fn is_claude(&self) -> bool {
        self.claude || Path::new(&self.program).file_stem().is_some_and(|stem| stem == CLAUDE)
    }

    /// Short label: program and directory names, e.g. `claude · repo`.
    pub fn label(&self) -> String {
        let name = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
        let program = name(Path::new(&self.program))
            .unwrap_or_else(|| if self.program.is_empty() { "terminal".into() } else { self.program.clone() });
        match name(&self.cwd) {
            Some(dir) => format!("{program} · {dir}"),
            None => program,
        }
    }

    /// The daemon request that starts this, optionally in `cwd_from`'s current directory.
    ///
    /// `preview` is the `preview.enabled` setting: only a Claude pane on the host (not in a dev container) gets it.
    pub fn request(
        &self,
        cwd_from: Option<PaneId>,
        cols: u16,
        rows: u16,
        scrollback: u32,
        preview: bool,
    ) -> SpawnRequest {
        SpawnRequest {
            program: self.program.clone(),
            args: self.args.clone(),
            cwd: self.cwd.clone(),
            cols,
            rows,
            cwd_from,
            container: self.container.clone(),
            claude: self.is_claude(),
            env: self.env.clone(),
            scrollback: Some(scrollback),
            preview: preview && self.is_claude() && self.container.is_none(),
        }
    }
}

/// What the GUI was asked to open at startup.
#[derive(Clone, Debug)]
pub struct Launch {
    /// Explicitly requested command (`gantry -- cmd` or `--cwd`); always opens a new tab.
    pub explicit: Option<PaneLaunch>,
    /// Where new tabs start when no pane gives a folder; nothing is opened from it at start.
    pub default: PaneLaunch,
}

/// One pane slot of the layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leaf {
    /// Daemon pane shown here; `None` while starting or after its process ended.
    pub pane: Option<PaneId>,
    /// The host whose daemon runs (ran) it; `local` unless it is on an SSH host.
    #[serde(default, skip_serializing_if = "HostId::is_local")]
    pub host: HostId,
    /// What it runs.
    pub launch: PaneLaunch,
    /// Claude session it last ran (followed across `/clear`); `None` for other programs.
    #[serde(default)]
    pub session: Option<String>,
    /// Name the user gave a shell pane; `None` = the pane's own title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The color the user gave the pane; `None` = only the project color. A value that does not parse loads as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "lenient_tint")]
    pub color: Option<Tint>,
    /// Marked unread by hand: it keeps the mark, even in view, until Claude's status changes or the user marks it read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// Marked as working on by the user (a double-click on its sidebar row); stays until unmarked or closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marked: bool,
    /// Paused by the user: its Claude was stopped on purpose and is not started again until the user resumes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// The Gantry project the user put the pane in (its display name); `None` = the pane's folder project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Set on a preview pane: which Claude leaf it follows and what it shows. `None` for every other leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewLeaf>,
}

/// What a preview pane follows and shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewLeaf {
    /// The Claude leaf it follows; `None` for a holding pane, which shows `held` and outlives every session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<NodeId>,
    /// The one file a holding pane shows (dropped on it); `None` for a following pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<SentFile>,
    /// The session it shows: the followed leaf's. The model keeps it when that leaf closes; the window then closes the
    /// follower, so a preview does not outlive its Claude pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The active tab's file id; `None` = the newest file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// Tabs opened from links in a file: `backlog`, no caption, `sent_ms` = when opened; at most
    /// `preview::MAX_LINKED`, cleared with the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked: Vec<SentFile>,
}

/// A file dragged to a pane: where it lives and, when Claude sent it, the session it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct DropFile {
    /// The host the file is on.
    pub host: HostId,
    /// The session that sent it, if Claude did.
    pub session: Option<String>,
    /// The file.
    pub file: SentFile,
}

/// Where `Workspace::open_preview` put the preview pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewPlace {
    /// The Claude leaf already had one; it was focused.
    Existing(NodeId),
    /// A new pane split beside the Claude leaf.
    Split {
        /// The new preview leaf.
        leaf: NodeId,
        /// The Claude leaf it sits beside.
        beside: NodeId,
    },
    /// The Claude leaf's tab was full: a new tab.
    NewTab(NodeId),
}

/// Reads a saved pane color, treating anything unreadable as none.
fn lenient_tint<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Tint>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(|value| value.as_str()).and_then(Tint::parse))
}

impl Leaf {
    /// A leaf about to run `launch`.
    pub fn new(launch: PaneLaunch) -> Leaf {
        let session = launch.session().map(String::from);
        Leaf {
            pane: None,
            host: HostId::local(),
            launch,
            session,
            name: None,
            color: None,
            unread: false,
            marked: false,
            paused: false,
            project: None,
            preview: None,
        }
    }

    /// The pane's host and id, while it runs.
    pub fn key(&self) -> Option<PaneKey> {
        Some(PaneKey::new(self.host.clone(), self.pane?))
    }

    /// What Continue / Restart does, given the daemon's sessions: focus the pane that already runs the
    /// leaf's session, refuse while it runs outside Gantry, else start `rerun` — resuming when the session is
    /// known, or when the list has not arrived yet.
    pub fn rerun_with(&self, sessions: &SessionStore, dirs: &ClaudeDirs, daemon_dir: Option<&Path>) -> Rerun {
        let known = self.session.as_deref().and_then(|id| sessions.get(&self.host, id));
        match known.map(|session| session.state) {
            Some(SessionState::Managed { pane }) => Rerun::Focus(PaneKey::new(self.host.clone(), pane)),
            Some(SessionState::External { .. }) => Rerun::Busy,
            _ => Rerun::Start(self.rerun_resolved(
                known.is_some() || !sessions.loaded(&self.host),
                known.and_then(|info| info.claude_dir.as_deref()),
                dirs,
                daemon_dir,
            )),
        }
    }

    /// `rerun`, but a Claude leaf with a session is launched through its config dir's current command, arguments and
    /// environment (a leaf on an SSH host runs plain `claude`): `session_dir` (where the session was recorded), else
    /// the dir the leaf ran with.
    pub fn rerun_resolved(
        &self,
        resumable: bool,
        session_dir: Option<&Path>,
        dirs: &ClaudeDirs,
        daemon_dir: Option<&Path>,
    ) -> PaneLaunch {
        let launch = &self.launch;
        let Some(id) = self.session.as_deref().filter(|_| launch.is_claude()) else { return self.rerun(resumable) };
        if !self.host.is_local() {
            // A remote host uses its own config dir and command; nothing configured here applies there.
            let plain = PaneLaunch::resume(id, launch.cwd.clone(), None);
            return if resumable {
                plain
            } else {
                PaneLaunch { args: vec!["--session-id".into(), id.into()], ..plain }
            };
        }
        let session_dir = session_dir.or(launch.claude_dir.as_deref());
        let (cwd, container) = (launch.cwd.clone(), launch.container.clone());
        if resumable {
            PaneLaunch::resume_with(id, cwd, container, session_dir, dirs, daemon_dir)
        } else {
            PaneLaunch::restart_with(id, cwd, container, session_dir, dirs, daemon_dir)
        }
    }

    /// What restarting this stopped Claude leaf in place runs: its session resumed when it has a transcript
    /// (`known` has a title; a live session is listed from its pid file before that), else started afresh under the
    /// same id; with `--name` when `name` is given (a rename).
    pub fn restart_launch(
        &self,
        known: Option<&SessionInfo>,
        name: Option<&str>,
        dirs: &ClaudeDirs,
        daemon_dir: Option<&Path>,
    ) -> PaneLaunch {
        let resumable = known.is_some_and(|info| !info.title.is_empty());
        let session_dir = known.and_then(|info| info.claude_dir.as_deref());
        let launch = self.rerun_resolved(resumable, session_dir, dirs, daemon_dir);
        match name {
            Some(name) => launch.with_name(name),
            None => launch,
        }
    }

    /// Whether a rename can restart this leaf now. In a dev container, killing the pane ends `docker exec` before
    /// the Claude inside it, so it waits until the session (`known`) no longer runs.
    pub fn rename_can_restart(&self, known: Option<&SessionInfo>) -> bool {
        self.launch.container.is_none()
            || !known
                .is_some_and(|info| matches!(info.state, SessionState::Managed { .. } | SessionState::External { .. }))
    }

    /// What re-running this finished leaf starts. Claude: `--resume` its session when the daemon knows
    /// it (it has a transcript), else the same `--session-id` afresh; without a session (layouts from
    /// before session tracking) `--continue`. Other programs: the same command.
    pub fn rerun(&self, resumable: bool) -> PaneLaunch {
        let launch = &self.launch;
        if !launch.is_claude() {
            return launch.clone();
        }
        let args = match &self.session {
            Some(id) if resumable => vec!["--resume".into(), id.clone()],
            Some(id) => vec!["--session-id".into(), id.clone()],
            None => vec!["--continue".into()],
        };
        // Arguments before the session flag (a config dir's own) are kept.
        let own = launch
            .args
            .iter()
            .position(|arg| matches!(arg.as_str(), "--session-id" | "--resume" | "-r" | "--continue"))
            .unwrap_or(0);
        let args = launch.args[..own].iter().cloned().chain(args).collect();
        PaneLaunch { args, ..launch.clone() }
    }
}

/// What Continue / Restart on a finished leaf should do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rerun {
    /// Start this.
    Start(PaneLaunch),
    /// The session already runs in this pane: show it instead.
    Focus(PaneKey),
    /// The session runs outside Gantry; starting it again would run it twice.
    Busy,
}

/// One tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    /// Its panes.
    pub root: Node,
    /// The leaf with focus inside this tab.
    pub focused: NodeId,
    /// The Settings tab (not saved; its root is a node id with no leaf).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settings: bool,
    /// Name the user gave the tab; `None` = the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Default sidebar width, in pixels.
pub const SIDEBAR_WIDTH: f32 = 280.0;

/// How the sidebar is shown (saved with the layout).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawSidebarState")]
pub struct SidebarState {
    /// The thin icon column instead of the full sidebar. Written only when true; a layout from before the compact
    /// column has `visible` instead, and `visible: false` loads as compact.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact: bool,
    /// Expanded width in pixels (kept while compact).
    pub width: f32,
    /// The SSH hosts card is folded to one line by hand (an automatic fold is not saved).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hosts_collapsed: bool,
}

/// `SidebarState` as the layout file spells it, with the `visible` key of earlier versions.
#[derive(Deserialize)]
struct RawSidebarState {
    #[serde(default)]
    compact: Option<bool>,
    #[serde(default)]
    visible: Option<bool>,
    width: f32,
    #[serde(default)]
    hosts_collapsed: bool,
}

impl From<RawSidebarState> for SidebarState {
    fn from(raw: RawSidebarState) -> Self {
        let compact = raw.compact.or(raw.visible.map(|visible| !visible)).unwrap_or(false);
        SidebarState { compact, width: raw.width, hosts_collapsed: raw.hosts_collapsed }
    }
}

impl Default for SidebarState {
    fn default() -> Self {
        SidebarState { compact: false, width: SIDEBAR_WIDTH, hosts_collapsed: false }
    }
}

/// Most panes one tab may hold; further splits are refused.
pub const MAX_PANES_PER_TAB: usize = 4;

/// What a drop of one pane on another would do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropCheck {
    /// Nothing to drop here (the pane itself, a pane outside the visible tab, the Settings tab).
    Nothing,
    /// The drop works.
    Allowed,
    /// The visible tab already holds `MAX_PANES_PER_TAB` panes and the drop would add one.
    Full,
}

/// The panes of a Gantry project that deleting it closes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeletePlan {
    /// Leaves whose pane runs: the user is asked before they are stopped.
    pub running: Vec<NodeId>,
    /// Leaves whose pane ended (the pane bar shows): closed without asking.
    pub dead: Vec<NodeId>,
}

/// All tabs of the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    /// The daemon instance each host's pane ids belong to.
    #[serde(default)]
    pub instances: BTreeMap<HostId, String>,
    /// Tabs, left to right.
    pub tabs: Vec<Tab>,
    /// Index of the visible tab.
    pub active: usize,
    /// Every leaf by id.
    pub leaves: BTreeMap<NodeId, Leaf>,
    /// Sidebar visibility and width.
    #[serde(default)]
    pub sidebar: SidebarState,
    /// Each SSH host's most recently used folders, kept while the host is away so the launcher can still list them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_folders: BTreeMap<HostId, Vec<HostFolder>>,
    /// The order the user gave projects and tabs in the sidebar.
    #[serde(default, skip_serializing_if = "SidebarOrder::is_empty")]
    pub sidebar_order: SidebarOrder,
    /// The Gantry projects that exist (display names), newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gantry_projects: Vec<String>,
    /// The Gantry project (display name) each session was put in, kept for closed sessions and never pruned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_projects: BTreeMap<String, String>,
    /// The Claude sessions restarted with Chrome: each launch of one adds `--chrome` (`spawn_launch`). Never pruned.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub chrome_sessions: BTreeSet<String>,
    /// The sent file ids each session's preview has shown, never pruned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sent_seen: BTreeMap<String, BTreeSet<String>>,
    /// The sent file ids the user removed from each session's preview, never pruned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sent_removed: BTreeMap<String, BTreeSet<String>>,
    /// The tabs shown so far, for Back / Forward; never saved.
    #[serde(skip)]
    history: TabHistory,
    next_id: NodeId,
}

/// Folders remembered per SSH host (`Workspace::host_folders`).
pub const HOST_FOLDERS_KEPT: usize = 20;

/// Most tabs `TabHistory` remembers.
const HISTORY_LIMIT: usize = 50;

/// The tabs that were shown, oldest first, and where the visible one is in the list. Each entry is the focused leaf
/// of its tab when it was last shown (the Settings tab has a leaf of its own).
#[derive(Clone, Debug, Default, PartialEq)]
struct TabHistory {
    entries: Vec<NodeId>,
    at: usize,
}

/// The folder a dropped file sits in, on its own host.
fn file_folder(file: &DropFile) -> PathBuf {
    file.file.path.parent().map(Path::to_path_buf).unwrap_or_default()
}

impl Workspace {
    fn alloc(&mut self) -> NodeId {
        self.next_id += 1;
        self.next_id
    }

    /// Remember which daemon instance `host`'s pane ids belong to.
    pub fn set_instance(&mut self, host: &HostId, instance: &str) {
        self.instances.insert(host.clone(), instance.into());
    }

    /// Open `launch` in a new tab (before the Settings tab, which stays last) and focus it. Returns the new leaf.
    pub fn new_tab(&mut self, launch: PaneLaunch) -> NodeId {
        let leaf = self.alloc();
        self.leaves.insert(leaf, Leaf::new(launch));
        let at = self.settings_tab().unwrap_or(self.tabs.len());
        self.tabs.insert(at, Tab { root: Node::Leaf(leaf), focused: leaf, settings: false, name: None });
        self.active = at;
        leaf
    }

    /// `new_tab`, running on `host`.
    pub fn new_tab_on(&mut self, launch: PaneLaunch, host: HostId) -> NodeId {
        let leaf = self.new_tab(launch);
        self.leaves.get_mut(&leaf).expect("the leaf was just created").host = host;
        leaf
    }

    /// Every host that has a leaf or a daemon instance in this workspace.
    pub fn host_names(&self) -> BTreeSet<HostId> {
        self.leaves.values().map(|leaf| &leaf.host).chain(self.instances.keys()).cloned().collect()
    }

    /// Move `from`'s leaves and its daemon instance to the name `to` (a rename of an SSH host). Refused, changing
    /// nothing, when `to` still has leaves or an instance here (their panes would be mixed up with `from`'s).
    pub fn rename_host(&mut self, from: &HostId, to: &HostId) -> Result<(), String> {
        if from == to {
            return Ok(());
        }
        if self.host_names().contains(to) {
            return Err(format!("{} still has panes in the layout", to.name()));
        }
        for leaf in self.leaves.values_mut().filter(|leaf| leaf.host == *from) {
            leaf.host = to.clone();
        }
        if let Some(instance) = self.instances.remove(from) {
            self.instances.insert(to.clone(), instance);
        }
        let folders = self.host_folders.remove(from);
        self.host_folders.remove(to);
        if let Some(folders) = folders {
            self.host_folders.insert(to.clone(), folders);
        }
        Ok(())
    }

    /// Drop every leaf of `host` (closing the tabs that empties) and its daemon instance. Returns the panes those
    /// leaves had.
    pub fn remove_host(&mut self, host: &HostId) -> Vec<PaneKey> {
        let doomed: Vec<NodeId> =
            self.leaves.iter().filter(|(_, leaf)| leaf.host == *host).map(|(id, _)| *id).collect();
        let mut panes = Vec::new();
        for id in doomed {
            if let Some(leaf) = self.close(id) {
                panes.extend(leaf.pane.map(|pane| PaneKey::new(host.clone(), pane)));
            }
        }
        self.instances.remove(host);
        self.host_folders.remove(host);
        panes
    }

    /// Remember the folders of the existing-folder sessions of the SSH host `host` (its newest `HOST_FOLDERS_KEPT`,
    /// newest first, each once). This machine is never remembered, and a host with no folders in `sessions` keeps what
    /// it had. True when the remembered folders or their order changed; newer times alone are stored but report false,
    /// so a busy session does not rewrite the layout.
    pub fn remember_host_folders(&mut self, host: &HostId, sessions: &[&SessionInfo]) -> bool {
        if host.is_local() {
            return false;
        }
        let mut latest: BTreeMap<&Path, u64> = BTreeMap::new();
        for session in sessions.iter().filter(|session| session.cwd_exists) {
            let last = latest.entry(session.cwd.as_path()).or_default();
            *last = (*last).max(session.last_active_ms);
        }
        let mut folders: Vec<HostFolder> = latest
            .into_iter()
            .map(|(path, last_active_ms)| HostFolder { path: path.to_path_buf(), last_active_ms })
            .collect();
        folders.sort_by(|a, b| b.last_active_ms.cmp(&a.last_active_ms).then_with(|| a.path.cmp(&b.path)));
        folders.truncate(HOST_FOLDERS_KEPT);
        if folders.is_empty() {
            return false;
        }
        let same_folders = self.host_folders.get(host).is_some_and(|kept| {
            kept.len() == folders.len() && kept.iter().zip(&folders).all(|(a, b)| a.path == b.path)
        });
        self.host_folders.insert(host.clone(), folders);
        !same_folders
    }

    /// Name a shell pane (trimmed; empty clears it). False, changing nothing, for a missing or Claude leaf.
    pub fn rename_leaf(&mut self, leaf: NodeId, name: &str) -> bool {
        match self.leaves.get_mut(&leaf) {
            Some(found) if !found.launch.is_claude() => {
                found.name = Some(name.trim().to_string()).filter(|name| !name.is_empty());
                true
            }
            _ => false,
        }
    }

    /// Give a pane a color of its own (`None` clears it). False, changing nothing, for a missing leaf.
    pub fn set_leaf_color(&mut self, leaf: NodeId, color: Option<Tint>) -> bool {
        match self.leaves.get_mut(&leaf) {
            Some(found) => {
                found.color = color;
                true
            }
            None => false,
        }
    }

    /// Mark a pane unread by hand, or clear the mark. True when the mark changed.
    pub fn set_unread(&mut self, leaf: NodeId, unread: bool) -> bool {
        match self.leaves.get_mut(&leaf) {
            Some(found) if found.unread != unread => {
                found.unread = unread;
                true
            }
            _ => false,
        }
    }

    /// Whether the user marked the pane unread by hand.
    pub fn is_unread(&self, leaf: NodeId) -> bool {
        self.leaves.get(&leaf).is_some_and(|leaf| leaf.unread)
    }

    /// Mark a pane as working on, or clear the mark. True when the mark changed.
    pub fn set_marked(&mut self, leaf: NodeId, marked: bool) -> bool {
        match self.leaves.get_mut(&leaf) {
            Some(found) if found.marked != marked => {
                found.marked = marked;
                true
            }
            _ => false,
        }
    }

    /// Whether the user marked the pane as working on.
    pub fn is_marked(&self, leaf: NodeId) -> bool {
        self.leaves.get(&leaf).is_some_and(|leaf| leaf.marked)
    }

    /// Pause a pane or clear the mark; pausing also drops its unread mark. True when the mark changed.
    pub fn set_paused(&mut self, leaf: NodeId, paused: bool) -> bool {
        match self.leaves.get_mut(&leaf) {
            Some(found) if found.paused != paused => {
                found.paused = paused;
                found.unread &= !paused;
                true
            }
            _ => false,
        }
    }

    /// Turn Chrome on or off for `session`'s later launches. True when it changed.
    pub fn set_chrome(&mut self, session: &str, on: bool) -> bool {
        if on { self.chrome_sessions.insert(session.to_string()) } else { self.chrome_sessions.remove(session) }
    }

    /// Whether `session` runs with Chrome.
    pub fn has_chrome(&self, session: &str) -> bool {
        self.chrome_sessions.contains(session)
    }

    /// What starting `leaf` sends: its launch, plus `--chrome` when it is a Claude launch of a Chrome session. The
    /// flag is never stored in the leaf, so turning Chrome off needs no clean-up. `None` for an unknown leaf.
    pub fn spawn_launch(&self, leaf: NodeId) -> Option<PaneLaunch> {
        let launch = self.leaves.get(&leaf)?.launch.clone();
        let chrome = launch.is_claude() && launch.session().is_some_and(|session| self.has_chrome(session));
        Some(if chrome { launch.with_chrome() } else { launch })
    }

    /// Whether the pane is paused and its process is gone (a pane being stopped is still live).
    pub fn is_paused(&self, leaf: NodeId) -> bool {
        self.leaves.get(&leaf).is_some_and(|leaf| leaf.paused && leaf.pane.is_none())
    }

    /// The panes marked unread by hand.
    pub fn unread_leaves(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.leaves.iter().filter(|(_, leaf)| leaf.unread).map(|(id, _)| *id)
    }

    /// The canonical display name of the Gantry project called `name` (ignoring case and spaces), if it exists.
    pub fn project_exists(&self, name: &str) -> Option<&str> {
        self.gantry_projects.iter().map(String::as_str).find(|existing| gantry_project::same(existing, name))
    }

    /// The Gantry project `leaf` is shown under: its own label, else its session's while that project exists.
    pub fn leaf_project(&self, leaf: NodeId) -> Option<&str> {
        let found = self.leaves.get(&leaf)?;
        found.project.as_deref().or_else(|| {
            let name = self.session_projects.get(found.session.as_deref()?)?;
            self.project_exists(name)
        })
    }

    /// The Gantry projects and session labels, for lists that show sessions without a pane.
    pub fn membership(&self) -> gantry_project::Membership {
        gantry_project::Membership { projects: self.gantry_projects.clone(), sessions: self.session_projects.clone() }
    }

    /// Make a Gantry project called `name` (trimmed) at the top of the list; returns the name kept.
    pub fn create_project(&mut self, name: &str) -> Result<String, ProjectError> {
        let name = gantry_project::validate_name(&self.gantry_projects, name, None)?;
        self.gantry_projects.insert(0, name.clone());
        Ok(name)
    }

    /// Rename the Gantry project `from` to `to`: the list, every leaf and every session label follow. A case-only
    /// rename of itself is allowed; a name another project has is refused.
    pub fn rename_project(&mut self, from: &str, to: &str) -> Result<String, ProjectError> {
        let to = gantry_project::validate_name(&self.gantry_projects, to, Some(from))?;
        for name in self.gantry_projects.iter_mut().filter(|name| gantry_project::same(name, from)) {
            *name = to.clone();
        }
        let labels = self.leaves.values_mut().filter_map(|leaf| leaf.project.as_mut());
        for name in labels.chain(self.session_projects.values_mut()) {
            if gantry_project::same(name, from) {
                *name = to.clone();
            }
        }
        let (old, new) = (gantry_project::key(from), gantry_project::key(&to));
        for key in self.sidebar_order.projects.iter_mut().filter(|key| **key == old) {
            *key = new.clone();
        }
        Ok(to)
    }

    /// The display name `project` goes by: the existing project of that name, else a new one made now. `None` for an
    /// empty name.
    fn ensure_project(&mut self, project: &str) -> Option<String> {
        if let Some(existing) = self.project_exists(project) {
            return Some(existing.to_string());
        }
        self.create_project(project).ok()
    }

    /// Put a pane in the Gantry project `project` (made if missing), or back in its folder project with `None`. The
    /// leaf's session is labeled too. False, changing nothing, for a missing leaf or an empty name.
    pub fn set_leaf_project(&mut self, leaf: NodeId, project: Option<&str>) -> bool {
        if !self.leaves.contains_key(&leaf) {
            return false;
        }
        let name = match project {
            Some(project) => match self.ensure_project(project) {
                Some(name) => Some(name),
                None => return false,
            },
            None => None,
        };
        let found = self.leaves.get_mut(&leaf).expect("checked above");
        found.project = name.clone();
        if let Some(session) = found.session.clone() {
            match name {
                Some(name) => self.session_projects.insert(session, name),
                None => self.session_projects.remove(&session),
            };
        }
        true
    }

    /// `set_leaf_project` for every pane of tab `index`. False for a missing or Settings tab.
    pub fn set_tab_project(&mut self, index: usize, project: Option<&str>) -> bool {
        let Some(tab) = self.tabs.get(index).filter(|tab| !tab.settings) else { return false };
        let leaves = tab.root.leaves();
        let mut any = false;
        for leaf in leaves {
            any |= self.set_leaf_project(leaf, project);
        }
        any
    }

    /// Put what was dropped in the Gantry project `project` (made if missing), or, with `None`, take it out of its
    /// Gantry project (back to its folder project). A pane of a split tab becomes a tab of its own first. False,
    /// changing nothing, when it is already there, or the source is unknown.
    pub fn assign_to_project(&mut self, source: &gantry_project::Assign, project: Option<&str>) -> bool {
        use gantry_project::Assign;
        let current = |name: Option<&String>| match (name, project) {
            (Some(name), Some(project)) => gantry_project::same(name, project),
            (None, None) => true,
            _ => false,
        };
        match source {
            Assign::Leaf(leaf) => {
                let Some(found) = self.leaves.get(leaf) else { return false };
                if current(found.project.as_ref())
                    || project.is_some_and(|name| gantry_project::normalize(name).is_none())
                {
                    return false;
                }
                self.pull_out(*leaf);
                self.set_leaf_project(*leaf, project)
            }
            Assign::Tab(first) => {
                let Some(index) = self.tab_of(*first) else { return false };
                if self.tabs[index].root.leaves().iter().all(|leaf| current(self.leaves[leaf].project.as_ref())) {
                    return false;
                }
                self.set_tab_project(index, project)
            }
        }
    }

    /// What deleting the Gantry project `name` closes: its leaves with a running pane and its dead ones.
    pub fn delete_plan(&self, name: &str) -> DeletePlan {
        let mut plan = DeletePlan::default();
        for (id, leaf) in &self.leaves {
            if leaf.project.as_deref().is_some_and(|project| gantry_project::same(project, name)) {
                if leaf.pane.is_some() { plan.running.push(*id) } else { plan.dead.push(*id) }
            }
        }
        plan
    }

    /// Remove the Gantry project `name` from the list and from the saved order. Its panes are closed by the caller
    /// (`delete_plan`); closed sessions keep their label in `session_projects`.
    pub fn remove_project(&mut self, name: &str) {
        self.gantry_projects.retain(|known| !gantry_project::same(known, name));
        let key = gantry_project::key(name);
        self.sidebar_order.projects.retain(|project| *project != key);
    }

    /// The project session `session` goes back to when it is resumed: the one of its saved label, made fresh (top of
    /// the list, no color) when it no longer exists, or the existing one of that name. `None` for a session without
    /// a label.
    pub fn resume_project_for(&mut self, session: &str) -> Option<String> {
        let name = self.session_projects.get(session)?.clone();
        self.ensure_project(&name)
    }

    /// Make every project a leaf names exist (a layout may carry a leaf label for a project missing from the list).
    /// Names only in `session_projects` are deleted projects and stay labels.
    pub fn normalize_projects(&mut self) {
        let named: Vec<String> = self.leaves.values().filter_map(|leaf| leaf.project.clone()).collect();
        for name in named {
            if self.project_exists(&name).is_none() {
                self.create_project(&name).ok();
            }
        }
    }

    /// Close the previews a layout cannot make sense of: one following a leaf that is missing, is itself a preview or
    /// is not a Claude launch, and one with neither a followed leaf nor a held file. One with both keeps `follows` and
    /// loses `held`.
    pub fn normalize_previews(&mut self) {
        let mut bad = Vec::new();
        let mut both = Vec::new();
        for (id, leaf) in &self.leaves {
            let Some(view) = &leaf.preview else { continue };
            match view.follows {
                Some(followed) => {
                    let ok = self.leaves.get(&followed).is_some_and(|f| f.preview.is_none() && f.launch.is_claude());
                    if !ok {
                        bad.push(*id);
                    } else if view.held.is_some() {
                        both.push(*id);
                    }
                }
                None if view.held.is_none() => bad.push(*id),
                None => {}
            }
        }
        for id in both {
            if let Some(view) = self.leaves.get_mut(&id).and_then(|leaf| leaf.preview.as_mut()) {
                view.held = None;
            }
        }
        for id in bad {
            self.close(id);
        }
    }

    /// The color the user gave a pane, if any.
    pub fn leaf_color(&self, leaf: NodeId) -> Option<Tint> {
        self.leaves.get(&leaf)?.color
    }

    /// Name a tab (trimmed; empty clears it). False, changing nothing, for a missing tab or the Settings tab.
    pub fn rename_tab(&mut self, index: usize, name: &str) -> bool {
        match self.tabs.get_mut(index) {
            Some(tab) if !tab.settings => {
                tab.name = Some(name.trim().to_string()).filter(|name| !name.is_empty());
                true
            }
            _ => false,
        }
    }

    /// The name the user gave a shell pane, if any (a Claude pane never shows one, even from a hand-edited layout).
    pub fn leaf_name(&self, leaf: NodeId) -> Option<&str> {
        self.leaves.get(&leaf).filter(|leaf| !leaf.launch.is_claude())?.name.as_deref()
    }

    /// The name the user gave a tab, if any.
    pub fn tab_name(&self, index: usize) -> Option<&str> {
        self.tabs.get(index)?.name.as_deref()
    }

    /// Show the Settings tab, opening it as the last tab if it is not open. Returns its index.
    pub fn open_settings(&mut self) -> usize {
        let index = match self.settings_tab() {
            Some(index) => index,
            None => {
                let id = self.alloc();
                self.tabs.push(Tab { root: Node::Leaf(id), focused: id, settings: true, name: None });
                self.tabs.len() - 1
            }
        };
        self.active = index;
        index
    }

    /// Index of the Settings tab, if open.
    pub fn settings_tab(&self) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.settings)
    }

    /// Close the Settings tab (as `close` does for a last leaf: the neighbour becomes active).
    pub fn close_settings(&mut self) {
        let Some(index) = self.settings_tab() else { return };
        self.tabs.remove(index);
        if index < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
    }

    /// A copy without the Settings tab, for saving.
    pub fn saveable(&self) -> Workspace {
        let mut saved = self.clone();
        saved.close_settings();
        saved
    }

    /// Whether the active tab can take another pane: it is not the Settings tab and holds fewer than
    /// `MAX_PANES_PER_TAB` panes.
    pub fn can_split(&self) -> bool {
        self.tabs.get(self.active).is_some_and(|tab| !tab.settings && tab.root.leaves().len() < MAX_PANES_PER_TAB)
    }

    /// What dropping leaf `src` on `zone` of leaf `target` (a pane of the visible tab) would do.
    pub fn drop_check(&self, src: NodeId, target: NodeId, zone: DropZone) -> DropCheck {
        let (Some(from), Some(here)) = (self.tab_of(src), self.tab_of(target)) else { return DropCheck::Nothing };
        if src == target
            || here != self.active
            || self.tabs[from].settings
            || self.tabs[here].settings
            || !self.leaves.contains_key(&src)
        {
            return DropCheck::Nothing;
        }
        let adds_a_pane = from != here;
        if matches!(zone, DropZone::Edge(_)) && adds_a_pane && self.tabs[here].root.leaves().len() >= MAX_PANES_PER_TAB
        {
            return DropCheck::Full;
        }
        DropCheck::Allowed
    }

    /// Split the focused leaf, putting `launch` second (on this machine), and focus it. `None` when there are no
    /// tabs or the tab is full.
    pub fn split(&mut self, axis: Axis, launch: PaneLaunch) -> Option<NodeId> {
        self.split_on(axis, launch, HostId::local())
    }

    /// Like `split`, with the new leaf on `host`.
    pub fn split_on(&mut self, axis: Axis, launch: PaneLaunch, host: HostId) -> Option<NodeId> {
        if !self.can_split() {
            return None;
        }
        let target = self.focused()?;
        let project = self.leaves.get(&target).and_then(|leaf| leaf.project.clone());
        let (split_id, leaf) = (self.alloc(), self.alloc());
        let tab = &mut self.tabs[self.active];
        tab.root.split(target, axis, split_id, leaf);
        tab.focused = leaf;
        self.leaves.insert(leaf, Leaf { host, ..Leaf::new(launch) });
        // The new pane stays in the Gantry project of the one it split.
        if let Some(project) = project {
            self.set_leaf_project(leaf, Some(&project));
        }
        Some(leaf)
    }

    /// Remove `leaf` (and its tab if it was the last leaf). Focus moves to its sibling.
    pub fn close(&mut self, leaf: NodeId) -> Option<Leaf> {
        self.tab_of(leaf)?;
        self.detach(leaf);
        self.leaves.remove(&leaf)
    }

    /// Take `leaf` out of its tab's tree (the tab goes with its last leaf), leaving its `Leaf` entry alone. The tab's
    /// focus moves to the sibling when it was on `leaf`; `active` follows the visible tab.
    fn detach(&mut self, leaf: NodeId) {
        let index = self.tab_of(leaf).expect("a detached leaf is in a tab");
        let tab = &mut self.tabs[index];
        let sibling = tab.root.sibling_leaf(leaf);
        let root = std::mem::replace(&mut tab.root, Node::Leaf(0));
        match root.without(leaf) {
            Some(root) => {
                tab.root = root;
                if tab.focused == leaf {
                    tab.focused = sibling.expect("a split leaf has a sibling");
                }
            }
            None => {
                self.tabs.remove(index);
                if index < self.active || self.active >= self.tabs.len() {
                    self.active = self.active.saturating_sub(1);
                }
            }
        }
    }

    /// A tab of its own for `leaf`, before the Settings tab (which stays last). The visible tab stays visible.
    fn push_tab(&mut self, leaf: NodeId) {
        let at = self.settings_tab().unwrap_or(self.tabs.len());
        self.tabs.insert(at, Tab { root: Node::Leaf(leaf), focused: leaf, settings: false, name: None });
        if self.active >= at {
            self.active += 1;
        }
    }

    /// Make `leaf`, a pane of a split tab, a tab of its own (before the Settings tab); the visible tab stays visible.
    /// False, with nothing changed, if `leaf` is unknown, in the Settings tab or alone in its tab.
    pub fn pull_out(&mut self, leaf: NodeId) -> bool {
        let Some(index) = self.tab_of(leaf) else { return false };
        if self.tabs[index].settings || self.tabs[index].root.leaves().len() < 2 {
            return false;
        }
        self.detach(leaf);
        self.push_tab(leaf);
        true
    }

    /// Drop leaf `src` on `zone` of leaf `target` (a pane of the visible tab): an edge splits `target` on that side
    /// with `src`, the middle swaps them. A tab left without panes disappears; when `src` came from another tab and
    /// the middle was hit, `target` becomes a tab of its own. The visible tab stays visible and `src` gets focus.
    /// False, with nothing changed, unless `drop_check` allows it.
    pub fn move_leaf(&mut self, src: NodeId, target: NodeId, zone: DropZone) -> bool {
        if self.drop_check(src, target, zone) != DropCheck::Allowed {
            return false;
        }
        let same_tab = self.tab_of(src) == Some(self.active);
        match zone {
            DropZone::Center if same_tab => {
                self.tabs[self.active].root.swap_leaves(src, target);
            }
            DropZone::Center => {
                // Detach first: while `src` is in two trees `tab_of` would find the earlier one.
                self.detach(src);
                self.tabs[self.active].root.replace_leaf(target, src);
                self.push_tab(target);
            }
            DropZone::Edge(side) => {
                self.detach(src);
                let split = self.alloc();
                self.tabs[self.active].root.insert_beside(target, side, split, src);
            }
        }
        self.tabs[self.active].focused = src;
        true
    }

    /// What dropping `file` on `zone` of leaf `target` would do. `Nothing` unless `target` is a pane of the visible,
    /// non-Settings tab. An edge makes a new holding pane (`Full` at `MAX_PANES_PER_TAB`). The middle switches a
    /// holding pane to the file (not when it holds it already) or a following pane of the same host and session to the
    /// file, while that session still lists it; any other pane gets nothing.
    pub fn file_drop_check(
        &self,
        file: &DropFile,
        target: NodeId,
        zone: DropZone,
        sessions: &SessionStore,
    ) -> DropCheck {
        let Some(tab) = self.tab_of(target) else { return DropCheck::Nothing };
        if tab != self.active || self.tabs[tab].settings {
            return DropCheck::Nothing;
        }
        let Some(leaf) = self.leaves.get(&target) else { return DropCheck::Nothing };
        match zone {
            DropZone::Edge(_) if self.tabs[tab].root.leaves().len() >= MAX_PANES_PER_TAB => DropCheck::Full,
            DropZone::Edge(_) => DropCheck::Allowed,
            DropZone::Center => {
                let Some(view) = &leaf.preview else { return DropCheck::Nothing };
                let allowed = match &view.held {
                    Some(held) => !(leaf.host == file.host && held.path == file.file.path),
                    None => {
                        leaf.host == file.host
                            && file.session.is_some()
                            && view.session == file.session
                            && self.preview_files(target, sessions).iter().any(|listed| listed.id == file.file.id)
                    }
                };
                if allowed { DropCheck::Allowed } else { DropCheck::Nothing }
            }
        }
    }

    /// The folder a holding pane dropped beside `target` (on the same host) sits under in the sidebar: the target's
    /// session folder when known, else the target's own, so it joins the target's project and not the file's folder.
    fn drop_folder(&self, target: NodeId, sessions: &SessionStore) -> PathBuf {
        let Some(leaf) = self.leaves.get(&target) else { return PathBuf::new() };
        let session = leaf.session.as_deref().or_else(|| leaf.preview.as_ref().and_then(|v| v.session.as_deref()));
        session
            .and_then(|id| sessions.get(&leaf.host, id))
            .map_or_else(|| leaf.launch.cwd.clone(), |info| info.cwd.clone())
    }

    /// Drop `file` on `zone` of leaf `target`. An edge makes a holding pane on the file's host beside `target`, in
    /// `target`'s Gantry project, focused; the middle of a holding pane makes it hold the file and takes the file's
    /// host, the middle of a following pane makes the file its active tab. Returns the pane that shows the file;
    /// `None`, with nothing changed, unless `file_drop_check` allows it.
    pub fn drop_file(
        &mut self,
        file: &DropFile,
        target: NodeId,
        zone: DropZone,
        sessions: &SessionStore,
    ) -> Option<NodeId> {
        if self.file_drop_check(file, target, zone, sessions) != DropCheck::Allowed {
            return None;
        }
        match zone {
            DropZone::Edge(side) => {
                let same_host = self.leaves.get(&target).is_some_and(|leaf| leaf.host == file.host);
                let folder = if same_host { self.drop_folder(target, sessions) } else { file_folder(file) };
                let project = self.leaves.get(&target).and_then(|leaf| leaf.project.clone());
                let (split, id) = (self.alloc(), self.alloc());
                let view = PreviewLeaf {
                    follows: None,
                    held: Some(file.file.clone()),
                    session: None,
                    active: None,
                    linked: Vec::new(),
                };
                let leaf =
                    Leaf { host: file.host.clone(), preview: Some(view), ..Leaf::new(PaneLaunch::preview(folder)) };
                self.leaves.insert(id, leaf);
                self.tabs[self.active].root.insert_beside(target, side, split, id);
                self.tabs[self.active].focused = id;
                if let Some(project) = project {
                    self.set_leaf_project(id, Some(&project));
                }
                Some(id)
            }
            DropZone::Center => {
                let leaf = self.leaves.get_mut(&target)?;
                match leaf.preview.as_mut()?.held.as_mut() {
                    Some(held) => {
                        *held = file.file.clone();
                        if leaf.host != file.host {
                            // The old folder is a path on the old host.
                            leaf.launch.cwd = file_folder(file);
                            leaf.host = file.host.clone();
                        }
                    }
                    None => {
                        self.set_preview_active(target, &file.file.id);
                    }
                }
                Some(target)
            }
        }
    }

    /// Show `file` (Ctrl/Cmd+clicked in leaf `beside`) in a holding pane, focused: the visible tab's holding pane
    /// switches to it, else a new one splits to the right of `beside`, else (a full tab) opens in a new tab. `None`
    /// unless `beside` is a pane of the visible, non-Settings tab.
    pub fn open_held(&mut self, file: &DropFile, beside: NodeId, sessions: &SessionStore) -> Option<NodeId> {
        let tab = self.tab_of(beside).filter(|tab| *tab == self.active && !self.tabs[*tab].settings)?;
        let holding = self.tabs[tab].root.leaves().into_iter().find(|leaf| self.is_holding(*leaf));
        let shown = match holding {
            Some(leaf) => {
                // Already holding this file: `drop_file` refuses, the pane only gets the focus.
                self.drop_file(file, leaf, DropZone::Center, sessions);
                leaf
            }
            None if self.tabs[tab].root.leaves().len() < MAX_PANES_PER_TAB => {
                self.drop_file(file, beside, DropZone::Edge(Direction::Right), sessions)?
            }
            None => {
                let same_host = self.leaves.get(&beside).is_some_and(|leaf| leaf.host == file.host);
                let folder = if same_host { self.drop_folder(beside, sessions) } else { file_folder(file) };
                let project = self.leaves.get(&beside).and_then(|leaf| leaf.project.clone());
                let leaf = self.new_tab_on(PaneLaunch::preview(folder), file.host.clone());
                self.leaves.get_mut(&leaf).expect("the leaf was just created").preview = Some(PreviewLeaf {
                    follows: None,
                    held: Some(file.file.clone()),
                    session: None,
                    active: None,
                    linked: Vec::new(),
                });
                if let Some(project) = project {
                    self.set_leaf_project(leaf, Some(&project));
                }
                leaf
            }
        };
        self.focus(shown);
        Some(shown)
    }

    /// Whether a following preview of `session` on `host` is a pane of the visible tab.
    pub fn following_preview_in_view(&self, host: &HostId, session: &str) -> bool {
        let Some(tab) = self.active_tab().filter(|tab| !tab.settings) else { return false };
        tab.root.leaves().into_iter().any(|id| {
            self.leaves.get(&id).is_some_and(|leaf| {
                &leaf.host == host
                    && leaf
                        .preview
                        .as_ref()
                        .is_some_and(|view| view.follows.is_some() && view.session.as_deref() == Some(session))
            })
        })
    }

    /// The visible tab.
    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    /// The focused leaf of the visible tab.
    pub fn focused(&self) -> Option<NodeId> {
        self.active_tab().filter(|tab| !tab.settings).map(|tab| tab.focused)
    }

    /// Focus `leaf`, selecting its tab. False if it is not in the layout.
    pub fn focus(&mut self, leaf: NodeId) -> bool {
        let Some(index) = self.tab_of(leaf) else { return false };
        self.active = index;
        self.tabs[index].focused = leaf;
        true
    }

    /// Move focus to the neighbouring leaf in `direction`; returns it.
    pub fn focus_direction(&mut self, direction: Direction) -> Option<NodeId> {
        let tab = self.tabs.get_mut(self.active).filter(|tab| !tab.settings)?;
        let next = tab.root.neighbor(tab.focused, direction)?;
        tab.focused = next;
        Some(next)
    }

    /// Show tab `index`. False if out of range.
    pub fn select_tab(&mut self, index: usize) -> bool {
        let valid = index < self.tabs.len();
        if valid {
            self.active = index;
        }
        valid
    }

    /// Index of the tab holding `leaf`, the Settings tab included.
    fn tab_holding(&self, leaf: NodeId) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.root.contains(leaf))
    }

    /// Record the visible tab in the Back / Forward history. Showing a tab other than the current entry's drops
    /// everything after that entry and adds the tab; staying on it only remembers its focused leaf.
    pub fn note_visit(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let (leaf, active) = (tab.focused, self.active);
        let history = &self.history;
        let current = history.entries.get(history.at).and_then(|entry| self.tab_holding(*entry));
        let history = &mut self.history;
        if current == Some(active) {
            history.entries[history.at] = leaf;
            return;
        }
        if !history.entries.is_empty() {
            history.entries.truncate(history.at + 1);
        }
        history.entries.push(leaf);
        if history.entries.len() > HISTORY_LIMIT {
            history.entries.remove(0);
        }
        history.at = history.entries.len() - 1;
    }

    /// Whether tab `index` is hidden: it has leaves and `away` holds for all of them (a tab of an SSH host that is not
    /// connected has no sidebar row, so tab switching passes it by).
    fn tab_hidden(&self, index: usize, away: impl Fn(NodeId) -> bool) -> bool {
        let leaves = self.tabs[index].root.leaves();
        !self.tabs[index].settings && !leaves.is_empty() && leaves.into_iter().all(away)
    }

    /// Show the tab `delta` places away in the history (-1 Back, 1 Forward), skipping tabs that were closed and tabs
    /// `away` hides (their entries stay). False when there is none.
    pub fn history_step(&mut self, delta: isize, away: impl Fn(NodeId) -> bool + Copy) -> bool {
        let old_at = self.history.at;
        let entries = std::mem::take(&mut self.history.entries);
        let mut kept = Vec::with_capacity(entries.len());
        let mut at = 0;
        for (index, entry) in entries.into_iter().enumerate() {
            if self.tab_holding(entry).is_some() {
                if index <= old_at {
                    at = kept.len();
                }
                kept.push(entry);
            }
        }
        self.history = TabHistory { entries: kept, at };
        let mut target = self.history.at as isize + delta;
        let (leaf, index) = loop {
            let Some(leaf) = usize::try_from(target).ok().and_then(|i| self.history.entries.get(i)).copied() else {
                return false;
            };
            let Some(index) = self.tab_holding(leaf) else { return false };
            if !self.tab_hidden(index, away) {
                break (leaf, index);
            }
            target += delta;
        };
        self.history.at = target as usize;
        self.active = index;
        self.tabs[index].focused = leaf;
        true
    }

    /// Whether the visible tab is hidden: it has leaves and `away` holds for all of them.
    pub fn active_hidden(&self, away: impl Fn(NodeId) -> bool) -> bool {
        self.active < self.tabs.len() && self.tab_hidden(self.active, away)
    }

    /// Move off the visible tab when `away` hides it: to the last tab visited that is not hidden, else the first one
    /// in sidebar order (see `cycle_tab_in`). False when every tab is hidden (nothing changes).
    pub fn leave_hidden_tab(&mut self, leaf_order: &[NodeId], away: impl Fn(NodeId) -> bool + Copy) -> bool {
        if !self.active_hidden(away) || self.history_step(-1, away) {
            return true;
        }
        let Some(&index) = self.tab_order(leaf_order, away).first() else { return false };
        self.active = index;
        true
    }

    /// The tabs in sidebar order: the Settings tab first (its row is at the top), each tab once (at its first leaf in
    /// `leaf_order`, the sidebar's leaves top to bottom), then tabs with no listed leaf in workspace order. Tabs `away`
    /// hides are left out.
    fn tab_order(&self, leaf_order: &[NodeId], away: impl Fn(NodeId) -> bool + Copy) -> Vec<usize> {
        let mut order: Vec<usize> = self.settings_tab().into_iter().collect();
        for index in leaf_order.iter().filter_map(|leaf| self.tab_of(*leaf)).chain(0..self.tabs.len()) {
            if !order.contains(&index) && !self.tab_hidden(index, away) {
                order.push(index);
            }
        }
        order
    }

    /// Show the tab `delta` places away in sidebar order (`tab_order`), wrapping around.
    pub fn cycle_tab_in(&mut self, leaf_order: &[NodeId], delta: isize, away: impl Fn(NodeId) -> bool + Copy) {
        let order = self.tab_order(leaf_order, away);
        let Some(at) = order.iter().position(|index| *index == self.active) else { return };
        let len = order.len() as isize;
        self.active = order[(at as isize + delta).rem_euclid(len) as usize];
    }

    /// Set a split's ratio in the visible tab.
    pub fn set_ratio(&mut self, split: NodeId, ratio: f32) {
        if let Some(tab) = self.tabs.get_mut(self.active).filter(|tab| !tab.settings) {
            tab.root.set_ratio(split, ratio);
        }
    }

    /// Leaf showing pane `key`.
    pub fn leaf_for_pane(&self, key: &PaneKey) -> Option<NodeId> {
        self.leaves.iter().find(|(_, leaf)| leaf.host == key.host && leaf.pane == Some(key.pane)).map(|(id, _)| *id)
    }

    /// Leaf on `host` whose Claude session is `session`.
    pub fn leaf_for_session(&self, host: &HostId, session: &str) -> Option<NodeId> {
        self.leaves
            .iter()
            .find(|(_, leaf)| leaf.host == *host && leaf.session.as_deref() == Some(session))
            .map(|(id, _)| *id)
    }

    /// Whether `leaf` is in the visible tab.
    pub fn is_visible(&self, leaf: NodeId) -> bool {
        self.active_tab().is_some_and(|tab| tab.root.contains(leaf))
    }

    /// What `leaf`'s Claude session is doing, while its pane runs that session.
    pub fn leaf_status<'s>(&self, leaf: NodeId, sessions: &'s SessionStore) -> Option<&'s SessionStatus> {
        let leaf = self.leaves.get(&leaf)?;
        let pane = leaf.pane?;
        let session = sessions.get(&leaf.host, leaf.session.as_deref()?)?;
        if session.state != (SessionState::Managed { pane }) {
            return None;
        }
        session.status.as_ref()
    }

    /// Whether `leaf`'s Claude session waits on a background shell, while its pane runs that session.
    pub fn leaf_shell(&self, leaf: NodeId, sessions: &SessionStore) -> bool {
        let Some(leaf) = self.leaves.get(&leaf) else { return false };
        let Some(pane) = leaf.pane else { return false };
        let Some(session) = leaf.session.as_deref().and_then(|id| sessions.get(&leaf.host, id)) else { return false };
        session.shell && session.state == (SessionState::Managed { pane })
    }

    /// The newest prompt of the session `leaf`'s pane runs, if it has one.
    pub fn leaf_last_prompt<'s>(&self, leaf: NodeId, sessions: &'s SessionStore) -> Option<&'s str> {
        let leaf = self.leaves.get(&leaf)?;
        let pane = leaf.pane?;
        let session = sessions.get(&leaf.host, leaf.session.as_deref()?)?;
        if session.state != (SessionState::Managed { pane }) {
            return None;
        }
        session.last_prompt.as_deref().filter(|prompt| !prompt.is_empty())
    }

    /// The most urgent status among tab `index`'s leaves.
    pub fn tab_status<'s>(&self, index: usize, sessions: &'s SessionStore) -> Option<&'s SessionStatus> {
        let tab = self.tabs.get(index).filter(|tab| !tab.settings)?;
        most_urgent(tab.root.leaves().into_iter().filter_map(|leaf| self.leaf_status(leaf, sessions)))
    }

    /// Index of the tab containing `leaf`.
    pub fn tab_of(&self, leaf: NodeId) -> Option<usize> {
        self.tabs.iter().position(|tab| !tab.settings && tab.root.contains(leaf))
    }

    /// Leaves without a running pane (they show Continue / Restart), tab by tab in screen order.
    pub fn finished_leaves(&self) -> Vec<NodeId> {
        let tabs = self.tabs.iter().flat_map(|tab| tab.root.leaves());
        tabs.filter(|id| {
            self.leaves.get(id).is_some_and(|leaf| leaf.pane.is_none() && leaf.preview.is_none() && !leaf.paused)
        })
        .collect()
    }

    /// `leaf`'s process started as `pane` in `cwd`.
    pub fn pane_started(&mut self, leaf: NodeId, pane: PaneId, cwd: PathBuf) {
        if let Some(leaf) = self.leaves.get_mut(&leaf) {
            leaf.pane = Some(pane);
            leaf.launch.cwd = cwd;
            leaf.paused = false;
        }
    }

    /// `key`'s process ended; returns the leaf that showed it.
    pub fn pane_exited(&mut self, key: &PaneKey) -> Option<NodeId> {
        let leaf = self.leaf_for_pane(key)?;
        self.leaves.get_mut(&leaf)?.pane = None;
        Some(leaf)
    }

    /// The daemon reports that pane `key` runs `session`; returns whether the leaf's session changed.
    pub fn session_seen(&mut self, key: &PaneKey, session: &str) -> bool {
        let Some(leaf) = self.leaf_for_pane(key).and_then(|leaf| self.leaves.get_mut(&leaf)) else { return false };
        if leaf.session.as_deref() == Some(session) {
            return false;
        }
        leaf.session = Some(session.into());
        if let Some(project) = leaf.project.clone() {
            self.session_projects.insert(session.into(), project);
        }
        let followed = self.leaf_for_pane(key).expect("the leaf was found above");
        for view in
            self.leaves.values_mut().filter_map(|leaf| leaf.preview.as_mut()).filter(|v| v.follows == Some(followed))
        {
            view.session = Some(session.into());
            view.active = None;
            view.linked.clear();
        }
        true
    }

    /// Whether `leaf` is a holding preview pane (it shows one dropped file and follows no session).
    pub fn is_holding(&self, leaf: NodeId) -> bool {
        self.leaves.get(&leaf).and_then(|leaf| leaf.preview.as_ref()).is_some_and(|view| view.follows.is_none())
    }

    /// Whether `leaf` is a preview pane.
    pub fn is_preview(&self, leaf: NodeId) -> bool {
        self.leaves.get(&leaf).is_some_and(|leaf| leaf.preview.is_some())
    }

    /// The preview pane in the layout that follows Claude leaf `claude`.
    pub fn preview_of(&self, claude: NodeId) -> Option<NodeId> {
        self.leaves
            .iter()
            .find(|(id, leaf)| {
                leaf.preview.as_ref().is_some_and(|view| view.follows == Some(claude)) && self.tab_of(**id).is_some()
            })
            .map(|(id, _)| *id)
    }

    /// Whether Claude leaf `claude` can get a preview: a live Claude pane on the host (not ended, not in a dev
    /// container) in a tab, and not a preview.
    pub fn can_open_preview(&self, claude: NodeId) -> bool {
        self.leaves.get(&claude).is_some_and(|leaf| {
            leaf.preview.is_none() && leaf.launch.is_claude() && leaf.pane.is_some() && leaf.launch.container.is_none()
        }) && self.tab_of(claude).is_some()
    }

    /// The Claude leaf the preview buttons act on for `leaf`: a Claude leaf itself, a following preview its Claude
    /// leaf; anything else (a shell, a holding preview) none.
    pub fn preview_claude(&self, leaf: NodeId) -> Option<NodeId> {
        let found = self.leaves.get(&leaf)?;
        match &found.preview {
            None => found.launch.is_claude().then_some(leaf),
            Some(view) => view.follows,
        }
    }

    /// Open the preview of Claude leaf `claude`: focus its existing one, else split a new one to its right (a new tab
    /// when its tab is full). `None` unless `claude` is a live Claude pane on the host (not ended, not in a dev
    /// container) in a tab, and not a preview.
    pub fn open_preview(&mut self, claude: NodeId) -> Option<PreviewPlace> {
        if !self.can_open_preview(claude) {
            return None;
        }
        let leaf = self.leaves.get(&claude)?;
        let (cwd, host, session, project) =
            (leaf.launch.cwd.clone(), leaf.host.clone(), leaf.session.clone(), leaf.project.clone());
        if let Some(existing) = self.preview_of(claude) {
            self.focus(existing);
            return Some(PreviewPlace::Existing(existing));
        }
        if !self.focus(claude) {
            return None;
        }
        let place = if self.can_split() {
            let leaf = self.split_on(Axis::Horizontal, PaneLaunch::preview(cwd), host)?;
            PreviewPlace::Split { leaf, beside: claude }
        } else {
            let leaf = self.new_tab_on(PaneLaunch::preview(cwd), host);
            if let Some(project) = project {
                self.set_leaf_project(leaf, Some(&project));
            }
            PreviewPlace::NewTab(leaf)
        };
        let (PreviewPlace::Split { leaf, .. } | PreviewPlace::NewTab(leaf) | PreviewPlace::Existing(leaf)) = place;
        self.leaves.get_mut(&leaf).expect("the leaf was just created").preview =
            Some(PreviewLeaf { follows: Some(claude), held: None, session, active: None, linked: Vec::new() });
        Some(place)
    }

    /// The host and session a preview pane shows.
    pub fn preview_session(&self, leaf: NodeId) -> Option<(&HostId, &str)> {
        let leaf = self.leaves.get(&leaf)?;
        Some((&leaf.host, leaf.preview.as_ref()?.session.as_deref()?))
    }

    /// The files a preview pane lists as tabs: the session's (the removed ones left out) and the linked ones, oldest
    /// first; on equal times the session's first.
    pub fn preview_files<'a>(&'a self, leaf: NodeId, sessions: &'a SessionStore) -> Vec<&'a SentFile> {
        let Some(view) = self.leaves.get(&leaf).and_then(|leaf| leaf.preview.as_ref()) else { return Vec::new() };
        if let Some(held) = &view.held {
            return vec![held];
        }
        let mut files = match self.preview_session(leaf) {
            Some((host, session)) => sessions
                .get(host, session)
                .map(|info| preview::listed(&info.sent_files, self.sent_removed.get(session)))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        files.extend(&view.linked);
        files.sort_by_key(|file| file.sent_ms);
        files
    }

    /// The file a preview pane shows: its saved tab while listed, else the newest.
    pub fn preview_active<'a>(&'a self, leaf: NodeId, sessions: &'a SessionStore) -> Option<&'a SentFile> {
        let view = self.leaves.get(&leaf)?.preview.as_ref()?;
        if let Some(held) = &view.held {
            return Some(held);
        }
        let files = self.preview_files(leaf, sessions);
        let saved = view.active.as_deref();
        let id = preview::active_id(&files, saved)?;
        files.into_iter().find(|file| file.id == id)
    }

    /// Make `id` the active tab of a preview pane. True when that changed something.
    pub fn set_preview_active(&mut self, leaf: NodeId, id: &str) -> bool {
        let Some(view) = self.leaves.get_mut(&leaf).and_then(|leaf| leaf.preview.as_mut()) else { return false };
        if view.held.is_some() || view.active.as_deref() == Some(id) {
            return false;
        }
        view.active = Some(id.into());
        true
    }

    /// Hide file `id` from a preview pane; a linked tab is dropped, a sent file is hidden in its session. When it was
    /// the active tab the newest other file becomes active. Returns the file that was listed (empty = nothing).
    pub fn remove_sent(&mut self, leaf: NodeId, id: &str, sessions: &SessionStore) -> Vec<SentFile> {
        if !self.is_preview(leaf) || self.is_holding(leaf) {
            return Vec::new();
        }
        let files = self.preview_files(leaf, sessions);
        let was_active = self.preview_active(leaf, sessions).is_some_and(|file| file.id == id);
        let next = preview::after_remove(&files, id);
        let Some(gone) = files.iter().find(|file| file.id == id).map(|file| (*file).clone()) else {
            return Vec::new();
        };
        if preview::is_link(id) {
            let view = self.leaves.get_mut(&leaf).and_then(|leaf| leaf.preview.as_mut()).expect("checked above");
            let Some(at) = view.linked.iter().position(|file| file.id == id) else { return Vec::new() };
            view.linked.remove(at);
        } else {
            let Some((_, session)) = self.preview_session(leaf) else { return Vec::new() };
            if !self.sent_removed.entry(session.to_string()).or_default().insert(id.into()) {
                return Vec::new();
            }
        }
        if was_active && let Some(view) = self.leaves.get_mut(&leaf).and_then(|leaf| leaf.preview.as_mut()) {
            view.active = next;
        }
        vec![gone]
    }

    /// Hide every file a preview pane lists and drop its linked tabs. Returns the files that were listed, oldest
    /// first (empty = there was none).
    pub fn clear_sent(&mut self, leaf: NodeId, sessions: &SessionStore) -> Vec<SentFile> {
        if !self.is_preview(leaf) || self.is_holding(leaf) {
            return Vec::new();
        }
        let files: Vec<SentFile> = self.preview_files(leaf, sessions).into_iter().cloned().collect();
        let ids: Vec<String> = files.iter().map(|f| f.id.clone()).filter(|id| !preview::is_link(id)).collect();
        if let Some((_, session)) = self.preview_session(leaf) {
            let session = session.to_string();
            self.sent_removed.entry(session).or_default().extend(ids);
        }
        if let Some(view) = self.leaves.get_mut(&leaf).and_then(|leaf| leaf.preview.as_mut()) {
            view.active = None;
            view.linked.clear();
        }
        files
    }

    /// Bring `files` back to a following preview pane: the session's files are un-hidden, the linked ones added again
    /// unless already linked, and the newest of `files` becomes the active tab. True when anything changed; false
    /// for a pane that is not a following preview.
    pub fn reopen_sent(&mut self, leaf: NodeId, files: &[SentFile], sessions: &SessionStore) -> bool {
        if !self.is_preview(leaf) || self.is_holding(leaf) {
            return false;
        }
        let mut changed = false;
        if let Some((_, session)) = self.preview_session(leaf) {
            let session = session.to_string();
            if let Some(removed) = self.sent_removed.get_mut(&session) {
                for file in files.iter().filter(|f| !preview::is_link(&f.id)) {
                    changed |= removed.remove(&file.id);
                }
                if removed.is_empty() {
                    self.sent_removed.remove(&session);
                }
            }
        }
        if let Some(view) = self.leaves.get_mut(&leaf).and_then(|leaf| leaf.preview.as_mut()) {
            for file in files.iter().filter(|f| preview::is_link(&f.id)) {
                if !view.linked.iter().any(|linked| linked.id == file.id) {
                    view.linked.push(file.clone());
                    changed = true;
                }
            }
            while view.linked.len() > preview::MAX_LINKED {
                view.linked.remove(0);
            }
        }
        let listed = self.preview_files(leaf, sessions);
        let newest = files.iter().filter(|f| listed.iter().any(|l| l.id == f.id)).max_by_key(|f| f.sent_ms);
        if let Some(id) = newest.map(|f| f.id.clone())
            && let Some(view) = self.leaves.get_mut(&leaf).and_then(|leaf| leaf.preview.as_mut())
            && view.active.as_deref() != Some(&id)
        {
            view.active = Some(id);
            changed = true;
        }
        changed
    }

    /// [`Self::reopen_sent`] for files closed while the pane showed `closed_in`: false, and nothing changed, when the
    /// pane shows another session now (`/clear`), so an old session's files never come back into a new one.
    pub fn reopen_sent_in(
        &mut self,
        leaf: NodeId,
        closed_in: &str,
        files: &[SentFile],
        sessions: &SessionStore,
    ) -> bool {
        if self.preview_session(leaf).is_none_or(|(_, session)| session != closed_in) {
            return false;
        }
        self.reopen_sent(leaf, files, sessions)
    }

    /// The files of a following preview pane's session that were hidden (not the linked tabs), newest first.
    pub fn closed_files<'a>(&'a self, leaf: NodeId, sessions: &'a SessionStore) -> Vec<&'a SentFile> {
        let Some((host, session)) = self.preview_session(leaf) else { return Vec::new() };
        if self.is_holding(leaf) {
            return Vec::new();
        }
        let Some(removed) = self.sent_removed.get(session) else { return Vec::new() };
        let mut files: Vec<&SentFile> = sessions
            .get(host, session)
            .map(|info| info.sent_files.iter().filter(|f| removed.contains(&f.id)).collect())
            .unwrap_or_default();
        files.sort_by_key(|f| std::cmp::Reverse(f.sent_ms));
        files
    }

    /// Open `path` as a tab of preview pane `leaf` (a link in a file): a listed file with that path becomes active,
    /// else a linked tab is added (the oldest dropped past `preview::MAX_LINKED`) and made active. Returns the active
    /// tab's id; `None` unless `leaf` is a preview. A holding pane switches its one file to `path` instead.
    pub fn open_link(&mut self, leaf: NodeId, path: &Path, now_ms: u64, sessions: &SessionStore) -> Option<String> {
        if let Some(held) = self.leaves.get_mut(&leaf)?.preview.as_mut()?.held.as_mut() {
            if held.path != path {
                *held = SentFile {
                    id: preview::link_id(path),
                    path: path.to_path_buf(),
                    sent_ms: now_ms,
                    caption: None,
                    backlog: true,
                };
            }
            return Some(held.id.clone());
        }
        let listed =
            self.preview_files(leaf, sessions).into_iter().find(|file| file.path == path).map(|f| f.id.clone());
        let view = self.leaves.get_mut(&leaf)?.preview.as_mut()?;
        let id = listed.unwrap_or_else(|| {
            view.linked.push(SentFile {
                id: preview::link_id(path),
                path: path.to_path_buf(),
                sent_ms: now_ms,
                caption: None,
                backlog: true,
            });
            if view.linked.len() > preview::MAX_LINKED {
                view.linked.remove(0);
            }
            preview::link_id(path)
        });
        view.active = Some(id.clone());
        Some(id)
    }

    /// Record that `session`'s file `id` has been shown. True when it was new.
    pub fn mark_seen(&mut self, session: &str, id: &str) -> bool {
        self.sent_seen.entry(session.into()).or_default().insert(id.into())
    }

    /// Whether `session`'s file `id` has been shown.
    pub fn is_seen(&self, session: &str, id: &str) -> bool {
        self.sent_seen.get(session).is_some_and(|ids| ids.contains(id))
    }

    /// The sessions the preview panes show, per host, sorted and without repeats.
    pub fn watched_sessions(&self) -> BTreeMap<HostId, Vec<String>> {
        let mut by_host: BTreeMap<HostId, BTreeSet<&str>> = BTreeMap::new();
        for leaf in self.leaves.values() {
            let following = leaf.preview.as_ref().filter(|view| view.follows.is_some());
            if let Some(session) = following.and_then(|view| view.session.as_deref()) {
                by_host.entry(leaf.host.clone()).or_default().insert(session);
            }
        }
        by_host.into_iter().map(|(host, ids)| (host, ids.into_iter().map(String::from).collect())).collect()
    }

    /// Whether every tab's leaves exist, each tab's focus is one of its leaves, ids are unique and
    /// below the id counter, every leaf belongs to exactly one tab, and `active` is in range.
    pub fn is_consistent(&self) -> bool {
        let mut seen = HashSet::new();
        let mut tab_leaves = 0;
        for tab in &self.tabs {
            for id in tab.root.ids() {
                if id > self.next_id || !seen.insert(id) {
                    return false;
                }
            }
            if tab.settings {
                continue;
            }
            let leaves = tab.root.leaves();
            if !leaves.contains(&tab.focused) || !leaves.iter().all(|leaf| self.leaves.contains_key(leaf)) {
                return false;
            }
            tab_leaves += leaves.len();
        }
        self.tabs.iter().filter(|tab| tab.settings).count() <= 1
            && tab_leaves == self.leaves.len()
            && (self.tabs.is_empty() || self.active < self.tabs.len())
    }
}

/// One connected host's daemon, as `restore` sees it.
pub struct HostLive<'a> {
    /// The host.
    pub host: HostId,
    /// Its daemon's instance id (in `Welcome`).
    pub instance: &'a str,
    /// Its live panes, most recently focused first.
    pub panes: &'a [PaneInfo],
}

/// A saved layout reconciled with the daemons' live panes.
pub struct Restored {
    /// The workspace to show.
    pub workspace: Workspace,
    /// Leaves to attach to their (live) pane.
    pub attach: Vec<(NodeId, PaneKey)>,
    /// Leaves whose process must be started.
    pub spawn: Vec<NodeId>,
}

/// Match one host's leaves with its daemon's live panes, when the host connects (at start, or again after a
/// reconnect): leaves keep their pane while it is the same daemon instance and the pane is still live, the others
/// lose it (they show Continue / Restart); live panes no leaf shows become new tabs on that host (most recently
/// focused last). The host's instance is recorded. Returns the leaves to attach, with their panes.
pub fn reconcile(workspace: &mut Workspace, live: &HostLive<'_>) -> Vec<(NodeId, PaneKey)> {
    let same_instance = workspace.instances.get(&live.host).map(String::as_str) == Some(live.instance);
    let live_panes: HashSet<PaneId> = live.panes.iter().map(|info| info.pane).collect();
    for leaf in workspace.leaves.values_mut().filter(|leaf| leaf.host == live.host) {
        if !leaf.pane.is_some_and(|pane| same_instance && live_panes.contains(&pane)) {
            leaf.pane = None;
        }
    }
    workspace.set_instance(&live.host, live.instance);
    let mut attach: Vec<(NodeId, PaneKey)> = workspace
        .leaves
        .iter()
        .filter(|(_, leaf)| leaf.host == live.host)
        .filter_map(|(id, leaf)| Some((*id, leaf.key()?)))
        .collect();
    let known: HashSet<PaneId> = attach.iter().map(|(_, key)| key.pane).collect();
    let mut orphans: Vec<&PaneInfo> = live.panes.iter().filter(|info| !known.contains(&info.pane)).collect();
    orphans.sort_by_key(|info| (info.last_focused, info.pane));
    for info in orphans {
        let leaf = workspace.new_tab_on(
            PaneLaunch {
                program: info.program.clone(),
                args: info.args.clone(),
                cwd: info.cwd.clone(),
                container: info.container.clone(),
                claude: info.claude,
                claude_dir: None,
                env: Vec::new(),
            },
            live.host.clone(),
        );
        workspace.pane_started(leaf, info.pane, info.cwd.clone());
        attach.push((leaf, PaneKey::new(live.host.clone(), info.pane)));
    }
    attach
}

/// A pane closed while its host was not connected: the host, the daemon instance it belonged to, and its id.
pub type KilledOffline = (HostId, String, PaneId);

/// Take `host`'s entries out of `killed` and apply them to the live panes of the daemon instance `instance` that
/// just connected: returns the panes that are left to show, and the ones to kill now (closed while offline, still
/// running). Entries of another instance of the host mean nothing now and are dropped.
pub fn without_killed_offline(
    killed: &mut Vec<KilledOffline>,
    host: &HostId,
    instance: &str,
    panes: &[PaneInfo],
) -> (Vec<PaneInfo>, Vec<PaneId>) {
    let mut ours = HashSet::new();
    killed.retain(|(killed_host, killed_instance, pane)| {
        if killed_host != host {
            return true;
        }
        if killed_instance == instance {
            ours.insert(*pane);
        }
        false
    });
    let to_kill: Vec<PaneId> = panes.iter().map(|info| info.pane).filter(|pane| ours.contains(pane)).collect();
    let kept = panes.iter().filter(|info| !ours.contains(&info.pane)).cloned().collect();
    (kept, to_kill)
}

/// Rebuild the workspace at startup, host by host through `reconcile`. Leaves keep their live pane; leaves whose
/// pane is gone (or belongs to another daemon instance) become dead; leaves of a host that is not connected keep their
/// saved pane and instance until `reconcile` runs for it (and are never dropped, even without `restore_layout`); live panes
/// missing from the layout become new tabs (most recently focused last, and active); an explicit launch opens a new
/// focused tab; an empty result stays empty (the GUI shows its empty state). Without `restore_layout`, leaves whose pane is gone are dropped
/// from the workspace for good (live panes still reattach); leaves in `keep` (the ones that
/// were running when an update stopped everything) stay in the workspace as finished leaves instead.
pub fn restore(
    saved: Option<Workspace>,
    hosts: &[HostLive<'_>],
    launch: &Launch,
    restore_layout: bool,
    keep: &HashSet<NodeId>,
) -> Restored {
    let mut workspace = saved.unwrap_or_default();
    workspace.normalize_projects();
    workspace.normalize_previews();
    // A host that is not connected keeps its leaves as saved (pane and instance): `reconcile` decides when it connects.
    let connected: HashSet<&HostId> = hosts.iter().map(|live| &live.host).collect();
    let mut attach = Vec::new();
    for live in hosts {
        attach.extend(reconcile(&mut workspace, live));
    }
    if !restore_layout {
        let dead: Vec<NodeId> = workspace
            .leaves
            .iter()
            .filter(|(id, leaf)| {
                leaf.pane.is_none()
                    && leaf.preview.is_none()
                    && !leaf.paused
                    && !keep.contains(id)
                    && connected.contains(&leaf.host)
            })
            .map(|(id, _)| *id)
            .collect();
        for leaf in dead {
            workspace.close(leaf);
        }
        // A following preview stays exactly when the Claude leaf it follows does; a holding pane stays.
        let orphans: Vec<NodeId> = workspace
            .leaves
            .iter()
            .filter(|(_, leaf)| {
                leaf.preview
                    .as_ref()
                    .and_then(|view| view.follows)
                    .is_some_and(|id| !workspace.leaves.contains_key(&id))
            })
            .map(|(id, _)| *id)
            .collect();
        for leaf in orphans {
            workspace.close(leaf);
        }
    }
    let mut spawn = Vec::new();
    if let Some(explicit) = &launch.explicit {
        spawn.push(workspace.new_tab(explicit.clone()));
    }
    Restored { workspace, attach, spawn }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ClaudeDir;

    fn typed(program: &str, args: &[&str]) -> PaneLaunch {
        PaneLaunch {
            program: program.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            cwd: "/r".into(),
            container: None,
            claude: false,
            claude_dir: None,
            env: Vec::new(),
        }
    }

    fn dir_at(path: &str) -> ResolvedDir {
        ResolvedDir {
            name: "Work".into(),
            path: path.into(),
            command: "claude-alt".into(),
            args: vec!["--x".into()],
            color: None,
        }
    }

    #[test]
    fn a_command_line_claude_gets_a_session_id() {
        let launch = typed("claude", &["--model", "x"]).as_command_line(&dir_at("/cfg"), Some(Path::new("/cfg")));
        assert!(launch.claude);
        assert_eq!(launch.program, "claude");
        assert_eq!(launch.args[..3], ["--model", "x", "--session-id"]);
        assert_eq!(launch.args.len(), 4);
        assert!(uuid::Uuid::parse_str(&launch.args[3]).is_ok());
    }

    #[test]
    fn a_command_line_claude_keeps_its_own_session_flag() {
        for args in [
            &["--resume", "abc"][..],
            &["-r", "abc"],
            &["--resume"],
            &["-r"],
            &["--resume=abc"],
            &["--session-id=abc"],
            &["--continue"],
            &["-c"],
            &["--session-id", "s1"],
        ] {
            let launch = typed("claude", args).as_command_line(&dir_at("/cfg"), None);
            assert!(launch.claude);
            assert_eq!(launch.args, args);
        }
    }

    #[test]
    fn claude_subcommands_and_info_flags_are_not_sessions() {
        for args in [&["update"][..], &["--version"], &["mcp", "list"], &["-h"]] {
            let launch = typed("claude", args);
            assert_eq!(launch.clone().as_command_line(&dir_at("/cfg"), None), launch);
        }
    }

    #[test]
    fn a_command_line_claude_by_path_counts() {
        let by_path = typed("/usr/bin/claude", &[]).as_command_line(&dir_at("/cfg"), None);
        assert!(by_path.claude);
        assert_eq!(by_path.program, "/usr/bin/claude");
        let other = typed("claude-work", &["a"]);
        assert_eq!(other.clone().as_command_line(&dir_at("/cfg"), None), other);
        let shell = typed("bash", &[]);
        assert_eq!(shell.clone().as_command_line(&dir_at("/cfg"), None), shell);
    }

    #[test]
    fn a_command_line_claude_runs_as_typed_under_the_folders_dir() {
        let dir = dir_at("/cfg/work");
        let other = typed("claude", &[]).as_command_line(&dir, Some(Path::new("/cfg/main")));
        assert_eq!(other.program, "claude");
        assert!(!other.args.contains(&"--x".to_string()));
        assert_eq!(other.claude_dir, Some("/cfg/work".into()));
        assert_eq!(other.env, [("CLAUDE_CONFIG_DIR".to_string(), "/cfg/work".to_string())]);
        let own = typed("claude", &[]).as_command_line(&dir, Some(Path::new("/cfg/work")));
        assert_eq!(own.claude_dir, None);
        assert!(own.env.is_empty());
    }

    #[test]
    fn a_dirs_badge_is_its_upper_cased_first_letter_on_its_color() {
        let dir = |name: &str, color| ResolvedDir {
            name: name.into(),
            path: "/c/one".into(),
            command: "claude".into(),
            args: vec![],
            color,
        };
        assert_eq!(dir("work", None).badge().letter, "W");
        assert_eq!(dir("élan", None).badge().letter, "É");
        assert_eq!(
            dir("Private", Some(ProjectColor::Pink)).badge(),
            DirBadge { name: "Private".into(), letter: "P".into(), color: ProjectColor::Pink }
        );
    }

    #[test]
    fn an_unpicked_dir_color_follows_its_path_not_its_name() {
        let dir = |name: &str| ResolvedDir {
            name: name.into(),
            path: "/c/one".into(),
            command: "claude".into(),
            args: vec![],
            color: None,
        };
        assert_eq!(dir("Work").badge().color, ProjectColor::auto(Path::new("/c/one")));
        assert_eq!(dir("Work").badge().color, dir("Renamed").badge().color);
    }

    #[test]
    fn resolved_dirs_carry_the_picked_color() {
        let settings = Settings {
            claude_dirs: vec![
                ClaudeDir {
                    name: "A".into(),
                    path: "/a".into(),
                    command: "claude".into(),
                    args: vec![],
                    color: Some(ProjectColor::Lime),
                },
                ClaudeDir { name: "B".into(), path: "/b".into(), command: "claude".into(), args: vec![], color: None },
            ],
            ..Settings::default()
        };
        let dirs = ClaudeDirs::from_settings(&settings, None, None);
        assert_eq!(dirs.dirs[0].color, Some(ProjectColor::Lime));
        assert_eq!(dirs.dirs[1].color, None);
    }

    #[test]
    fn layouts_saved_before_containers_load_as_local_launches() {
        let json = r#"{"program":"claude","args":["--resume","s"],"cwd":"/r"}"#;
        let launch: PaneLaunch = serde_json::from_str(json).unwrap();
        assert_eq!(launch.container, None);
        assert_eq!(serde_json::to_string(&launch).unwrap(), json);
    }

    #[test]
    fn a_container_launch_reruns_and_requests_in_its_container() {
        let launch = PaneLaunch::claude("/home/u/app".into()).in_container(Some("/home/u/app".into()));
        let leaf = Leaf::new(launch);
        assert_eq!(leaf.rerun(true).container, Some(PathBuf::from("/home/u/app")));
        assert_eq!(leaf.launch.request(None, 80, 24, 10_000, false).container, Some(PathBuf::from("/home/u/app")));
    }

    fn shell(cwd: &str) -> PaneLaunch {
        PaneLaunch {
            program: "/bin/bash".into(),
            args: vec![],
            cwd: cwd.into(),
            container: None,
            claude: false,
            claude_dir: None,
            env: Vec::new(),
        }
    }

    fn info(pane: PaneId, program: &str, last_focused: u64) -> PaneInfo {
        PaneInfo {
            pane,
            program: program.into(),
            args: vec!["-l".into()],
            cwd: "/srv".into(),
            last_focused,
            container: None,
            claude: false,
        }
    }

    #[test]
    fn new_tabs_and_splits_focus_the_new_leaf() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        assert_eq!((ws.tabs.len(), ws.focused()), (1, Some(a)));
        let b = ws.split(Axis::Horizontal, shell("/b")).unwrap();
        assert_eq!(ws.focused(), Some(b));
        assert_eq!(ws.active_tab().unwrap().root.leaves(), vec![a, b]);
        let c = ws.new_tab(shell("/c"));
        assert_eq!((ws.active, ws.focused()), (1, Some(c)));
        assert!(ws.is_consistent());
    }

    fn workspace_with_tabs(count: usize) -> Workspace {
        let mut ws = Workspace::default();
        for index in 0..count {
            ws.new_tab(shell(&format!("/t{index}")));
        }
        ws
    }

    fn visit(ws: &mut Workspace, leaf: NodeId) {
        ws.focus(leaf);
        ws.note_visit();
    }

    #[test]
    fn history_goes_back_and_forward() {
        let mut ws = Workspace::default();
        let (a, b, c) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")), ws.new_tab(shell("/c")));
        ws.note_visit();
        visit(&mut ws, a);
        visit(&mut ws, c);
        assert!(ws.history_step(-1, |_| false));
        assert_eq!(ws.focused(), Some(a));
        ws.note_visit();
        assert!(ws.history_step(-1, |_| false));
        assert_eq!(ws.focused(), Some(c));
        assert!(!ws.history_step(-1, |_| false));
        assert!(ws.history_step(1, |_| false) && ws.history_step(1, |_| false));
        assert_eq!(ws.focused(), Some(c));
        assert!(!ws.history_step(1, |_| false));
        let _ = b;
    }

    #[test]
    fn a_new_visit_drops_the_forward_history() {
        let mut ws = Workspace::default();
        let (a, b, c) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")), ws.new_tab(shell("/c")));
        visit(&mut ws, a);
        visit(&mut ws, b);
        assert!(ws.history_step(-1, |_| false));
        visit(&mut ws, c);
        assert!(!ws.history_step(1, |_| false));
        assert!(ws.history_step(-1, |_| false));
        assert_eq!(ws.focused(), Some(a));
    }

    #[test]
    fn history_skips_closed_tabs() {
        let mut ws = Workspace::default();
        let (a, b, c) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")), ws.new_tab(shell("/c")));
        visit(&mut ws, a);
        visit(&mut ws, b);
        visit(&mut ws, c);
        ws.close(b);
        assert!(ws.history_step(-1, |_| false));
        assert_eq!(ws.focused(), Some(a));
    }

    /// A tab of `count` side-by-side shell panes (the last tab, visible); returns its leaves.
    fn tab_of_panes(ws: &mut Workspace, count: usize) -> Vec<NodeId> {
        let mut leaves = vec![ws.new_tab(shell("/p0"))];
        for index in 1..count {
            leaves.push(ws.split(Axis::Horizontal, shell(&format!("/p{index}"))).unwrap());
        }
        leaves
    }

    const LEFT: DropZone = DropZone::Edge(Direction::Left);

    #[test]
    fn drop_check_allows_edges_below_the_limit() {
        let mut ws = Workspace::default();
        let other = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, 3);
        assert_eq!(ws.drop_check(other, here[0], LEFT), DropCheck::Allowed);
        assert_eq!(ws.drop_check(here[2], here[0], LEFT), DropCheck::Allowed);
    }

    #[test]
    fn a_full_tab_refuses_an_edge_drop_from_another_tab_but_allows_one_from_itself() {
        let mut ws = Workspace::default();
        let other = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, MAX_PANES_PER_TAB);
        assert_eq!(ws.drop_check(other, here[0], LEFT), DropCheck::Full);
        assert_eq!(ws.drop_check(here[3], here[0], LEFT), DropCheck::Allowed);
    }

    #[test]
    fn a_full_tab_still_allows_a_swap() {
        let mut ws = Workspace::default();
        let other = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, MAX_PANES_PER_TAB);
        assert_eq!(ws.drop_check(other, here[0], DropZone::Center), DropCheck::Allowed);
    }

    #[test]
    fn dropping_a_pane_on_itself_is_nothing() {
        let mut ws = Workspace::default();
        let here = tab_of_panes(&mut ws, 2);
        assert_eq!(ws.drop_check(here[0], here[0], DropZone::Center), DropCheck::Nothing);
        assert_eq!(ws.drop_check(here[0], here[0], LEFT), DropCheck::Nothing);
    }

    #[test]
    fn a_target_outside_the_visible_tab_is_nothing() {
        let mut ws = Workspace::default();
        let first = tab_of_panes(&mut ws, 2);
        let second = tab_of_panes(&mut ws, 2);
        assert_eq!(ws.drop_check(second[0], first[0], LEFT), DropCheck::Nothing);
        assert_eq!(ws.drop_check(first[0], 9999, LEFT), DropCheck::Nothing);
        assert_eq!(ws.drop_check(9999, second[0], LEFT), DropCheck::Nothing);
    }

    #[test]
    fn the_settings_tab_is_never_a_source_or_a_target() {
        let mut ws = Workspace::default();
        let here = tab_of_panes(&mut ws, 2);
        let other = ws.new_tab(shell("/o"));
        let settings = ws.open_settings();
        let settings_leaf = ws.tabs[settings].focused;
        assert_eq!(ws.drop_check(other, here[0], LEFT), DropCheck::Nothing, "Settings is visible: no target");
        ws.focus(here[0]);
        assert_eq!(ws.drop_check(settings_leaf, here[0], LEFT), DropCheck::Nothing, "Settings cannot be a source");
        assert_eq!(ws.drop_check(other, here[0], LEFT), DropCheck::Allowed);
    }

    fn leaves_of(ws: &Workspace, tab: usize) -> Vec<NodeId> {
        ws.tabs[tab].root.leaves()
    }

    #[test]
    fn an_edge_drop_from_the_same_tab_reorders() {
        let mut ws = Workspace::default();
        let [a, b, c] = tab_of_panes(&mut ws, 3)[..] else { panic!("three panes") };
        assert!(ws.move_leaf(c, a, LEFT));
        assert_eq!(leaves_of(&ws, 0), vec![c, a, b]);
        assert_eq!(ws.focused(), Some(c));
        assert!(ws.is_consistent());
    }

    #[test]
    fn dropping_a_pane_on_the_edge_of_its_sibling_changes_the_axis() {
        let mut ws = Workspace::default();
        let [a, b] = tab_of_panes(&mut ws, 2)[..] else { panic!("two panes") };
        assert!(ws.move_leaf(a, b, DropZone::Edge(Direction::Down)));
        assert_eq!(leaves_of(&ws, 0), vec![b, a]);
        assert!(matches!(ws.tabs[0].root, Node::Split { axis: Axis::Vertical, .. }));
        assert!(ws.move_leaf(b, a, LEFT));
        assert_eq!(leaves_of(&ws, 0), vec![b, a]);
        assert!(matches!(ws.tabs[0].root, Node::Split { axis: Axis::Horizontal, .. }));
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_swap_in_the_same_tab_trades_places() {
        let mut ws = Workspace::default();
        let [a, b, c] = tab_of_panes(&mut ws, 3)[..] else { panic!("three panes") };
        assert!(ws.move_leaf(a, c, DropZone::Center));
        assert_eq!(leaves_of(&ws, 0), vec![c, b, a]);
        assert_eq!(ws.focused(), Some(a));
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_single_pane_tab_dropped_on_an_edge_joins_the_visible_tab_and_its_tab_disappears() {
        let mut ws = Workspace::default();
        let o = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, 2);
        assert_eq!(ws.active, 1);
        let leaves_before = ws.leaves.clone();
        assert!(ws.move_leaf(o, here[1], DropZone::Edge(Direction::Right)));
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.active, 0, "the visible tab is still the visible tab");
        assert_eq!(leaves_of(&ws, 0), vec![here[0], here[1], o]);
        assert_eq!(ws.focused(), Some(o));
        assert_eq!(ws.leaves, leaves_before, "only the layout changed");
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_pane_of_a_split_tab_moves_and_the_source_tab_keeps_a_valid_focus() {
        let mut ws = Workspace::default();
        let source = tab_of_panes(&mut ws, 2);
        let here = tab_of_panes(&mut ws, 2);
        assert_eq!(ws.tabs[0].focused, source[1]);
        assert!(ws.move_leaf(source[1], here[0], DropZone::Edge(Direction::Right)));
        assert_eq!(leaves_of(&ws, 0), vec![source[0]]);
        assert_eq!(ws.tabs[0].focused, source[0]);
        assert_eq!(leaves_of(&ws, 1), vec![here[0], source[1], here[1]]);
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_center_drop_from_another_tab_pushes_the_target_into_a_new_last_tab() {
        let mut ws = Workspace::default();
        let o = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, 2);
        assert!(ws.move_leaf(o, here[0], DropZone::Center));
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(leaves_of(&ws, 0), vec![o, here[1]]);
        assert_eq!(leaves_of(&ws, 1), vec![here[0]]);
        assert_eq!((ws.active, ws.focused()), (0, Some(o)));
        assert_eq!(ws.tabs[1].focused, here[0]);
        assert!(ws.is_consistent());
    }

    /// `ws` written and read back the way the GUI saves and restores it (refused when inconsistent).
    fn saved_and_loaded(ws: &Workspace) -> Workspace {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        crate::layout_store::save(&path, ws).unwrap();
        crate::layout_store::load(&path).unwrap().expect("a layout that loads")
    }

    #[test]
    fn a_middle_drop_from_a_tab_after_the_visible_one_keeps_the_layout_consistent() {
        let mut ws = Workspace::default();
        let here = tab_of_panes(&mut ws, 2);
        let later = ws.new_tab(shell("/later"));
        ws.focus(here[0]);
        assert!(ws.move_leaf(later, here[0], DropZone::Center));
        assert_eq!(leaves_of(&ws, 0), vec![later, here[1]]);
        assert_eq!(leaves_of(&ws, 1), vec![here[0]]);
        assert_eq!((ws.active, ws.focused()), (0, Some(later)));
        assert!(ws.is_consistent());
        assert_eq!(saved_and_loaded(&ws).tabs, ws.tabs);
    }

    #[test]
    fn a_middle_drop_of_a_pane_from_a_split_tab_after_the_visible_one_keeps_the_layout_consistent() {
        let mut ws = Workspace::default();
        let here = tab_of_panes(&mut ws, 2);
        let source = tab_of_panes(&mut ws, 2);
        ws.focus(here[0]);
        assert!(ws.move_leaf(source[1], here[0], DropZone::Center));
        assert_eq!(leaves_of(&ws, 0), vec![source[1], here[1]]);
        assert_eq!(leaves_of(&ws, 1), vec![source[0]]);
        assert_eq!(leaves_of(&ws, 2), vec![here[0]]);
        assert!(ws.is_consistent());
        assert_eq!(saved_and_loaded(&ws).tabs, ws.tabs);
    }

    #[test]
    fn an_edge_drop_from_a_tab_after_the_visible_one_keeps_the_layout_consistent() {
        let mut ws = Workspace::default();
        let here = tab_of_panes(&mut ws, 2);
        let later = ws.new_tab(shell("/later"));
        ws.focus(here[0]);
        assert!(ws.move_leaf(later, here[1], DropZone::Edge(Direction::Down)));
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(leaves_of(&ws, 0), vec![here[0], here[1], later]);
        assert!(ws.is_consistent());
        assert_eq!(saved_and_loaded(&ws).tabs, ws.tabs);
    }

    #[test]
    fn a_new_tab_from_a_move_goes_before_the_settings_tab() {
        let mut ws = Workspace::default();
        let o = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, 2);
        ws.open_settings();
        ws.focus(here[0]);
        assert!(ws.move_leaf(o, here[0], DropZone::Center));
        assert!(ws.tabs.last().unwrap().settings, "Settings stays last");
        assert_eq!(ws.tabs[ws.active].root.leaves(), vec![o, here[1]]);
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_refused_drop_changes_nothing() {
        let mut ws = Workspace::default();
        let o = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, MAX_PANES_PER_TAB);
        let before = ws.clone();
        assert!(!ws.move_leaf(o, here[0], LEFT));
        assert!(!ws.move_leaf(here[0], here[0], DropZone::Center));
        assert_eq!(ws, before);
    }

    #[test]
    fn mixed_hosts_may_share_a_tab() {
        let mut ws = Workspace::default();
        let remote = ws.new_tab_on(shell("/r"), HostId::named("prod-1"));
        let here = tab_of_panes(&mut ws, 2);
        assert!(ws.move_leaf(remote, here[0], LEFT));
        assert_eq!(leaves_of(&ws, 0), vec![remote, here[0], here[1]]);
        assert_eq!(ws.leaves[&remote].host, HostId::named("prod-1"));
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_moved_layout_survives_save_and_load() {
        let mut ws = Workspace::default();
        let o = ws.new_tab(shell("/o"));
        let here = tab_of_panes(&mut ws, 2);
        assert!(ws.move_leaf(o, here[1], DropZone::Edge(Direction::Down)));
        let loaded: Workspace = serde_json::from_str(&serde_json::to_string(&ws).unwrap()).unwrap();
        assert_eq!((loaded.tabs, loaded.leaves, loaded.active), (ws.tabs.clone(), ws.leaves.clone(), ws.active));
        assert!(ws.is_consistent());
    }

    #[test]
    fn back_and_forward_survive_a_move_that_removes_a_tab() {
        let mut ws = Workspace::default();
        let (a, b, c) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")), ws.new_tab(shell("/c")));
        visit(&mut ws, a);
        visit(&mut ws, b);
        visit(&mut ws, c);
        assert!(ws.move_leaf(b, c, DropZone::Edge(Direction::Right)));
        assert_eq!(ws.tabs.len(), 2);
        assert!(ws.history_step(-1, |_| false), "the entry for b now resolves to the tab that holds it");
        assert!(ws.history_step(-1, |_| false));
        assert_eq!(ws.focused(), Some(a));
        assert!(ws.history_step(1, |_| false));
        assert!(ws.is_consistent());
    }

    #[test]
    fn pulling_a_pane_out_makes_it_the_last_tab_and_keeps_the_visible_tab() {
        let mut ws = Workspace::default();
        let [a, b, c] = tab_of_panes(&mut ws, 3)[..] else { panic!("three panes") };
        ws.focus(a);
        let leaves_before = ws.leaves.clone();
        assert!(ws.pull_out(b));
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(leaves_of(&ws, 0), vec![a, c]);
        assert_eq!(leaves_of(&ws, 1), vec![b]);
        assert_eq!((ws.active, ws.focused()), (0, Some(a)));
        assert_eq!(ws.tabs[1].focused, b);
        assert_eq!(ws.leaves, leaves_before);
        assert!(ws.is_consistent());
    }

    #[test]
    fn leaf_color_survives_moves() {
        use crate::theme_colors::Tint;
        let mut ws = Workspace::default();
        let [a, b, c] = tab_of_panes(&mut ws, 3)[..] else { panic!("three panes") };
        assert_eq!(ws.leaf_color(b), None);
        assert!(ws.set_leaf_color(b, Some(Tint::Custom(0xf08a4b))));
        assert!(ws.pull_out(b));
        assert_eq!(ws.leaf_color(b), Some(Tint::Custom(0xf08a4b)));
        assert!(ws.move_leaf(b, c, DropZone::Edge(Direction::Right)));
        assert_eq!(ws.leaf_color(b), Some(Tint::Custom(0xf08a4b)));
        assert!(ws.set_leaf_color(b, None));
        assert_eq!(ws.leaf_color(b), None);
        assert!(!ws.set_leaf_color(9999, None));
        let _ = a;
    }

    #[test]
    fn pulling_out_the_focused_pane_moves_focus_to_its_sibling() {
        let mut ws = Workspace::default();
        let [a, b] = tab_of_panes(&mut ws, 2)[..] else { panic!("two panes") };
        assert_eq!(ws.focused(), Some(b));
        assert!(ws.pull_out(b));
        assert_eq!((ws.active, ws.focused()), (0, Some(a)));
        assert!(ws.is_consistent());
    }

    #[test]
    fn pulling_out_a_lone_pane_does_nothing() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let before = ws.clone();
        assert!(!ws.pull_out(a));
        assert!(!ws.pull_out(9999));
        assert_eq!(ws, before);
    }

    #[test]
    fn pulling_out_from_a_background_tab_leaves_the_visible_tab_alone() {
        let mut ws = Workspace::default();
        let source = tab_of_panes(&mut ws, 2);
        let visible = ws.new_tab(shell("/v"));
        assert!(ws.pull_out(source[0]));
        assert_eq!((ws.active, ws.focused()), (1, Some(visible)));
        assert_eq!(leaves_of(&ws, 2), vec![source[0]]);
        assert!(ws.is_consistent());
    }

    #[test]
    fn pulling_out_while_settings_is_visible_keeps_settings_visible() {
        let mut ws = Workspace::default();
        let source = tab_of_panes(&mut ws, 2);
        let settings = ws.open_settings();
        assert!(ws.pull_out(source[0]));
        assert!(ws.tabs[ws.active].settings, "Settings is still the visible tab");
        assert_eq!(ws.tabs.iter().position(|tab| tab.settings), Some(ws.tabs.len() - 1));
        assert_eq!(settings, 1);
        assert!(ws.is_consistent());
    }

    #[test]
    fn history_is_capped() {
        let mut ws = Workspace::default();
        let (a, b) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")));
        for _ in 0..HISTORY_LIMIT {
            visit(&mut ws, a);
            visit(&mut ws, b);
        }
        assert_eq!(ws.history.entries.len(), HISTORY_LIMIT);
    }

    #[test]
    fn new_tabs_go_before_settings() {
        let mut ws = workspace_with_tabs(2);
        ws.open_settings();
        ws.new_tab(shell("/new"));
        assert!(ws.tabs.last().unwrap().settings);
        assert_eq!(ws.active, ws.tabs.len() - 2, "the new tab is visible");
        assert!(ws.is_consistent());
    }

    #[test]
    fn cycle_follows_the_sidebar_order_with_settings_first() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.new_tab(shell("/b"));
        let c = ws.new_tab(shell("/c"));
        ws.open_settings();
        // The sidebar lists c, a, b.
        let order = [c, a, b];
        ws.active = ws.tab_of(c).unwrap();
        ws.cycle_tab_in(&order, 1, |_| false);
        assert_eq!(ws.focused(), Some(a));
        ws.cycle_tab_in(&order, 1, |_| false);
        assert_eq!(ws.focused(), Some(b));
        ws.cycle_tab_in(&order, 1, |_| false);
        assert_eq!(ws.settings_tab(), Some(ws.active), "wraps to Settings, the top row");
        ws.cycle_tab_in(&order, 1, |_| false);
        assert_eq!(ws.focused(), Some(c));
        ws.cycle_tab_in(&order, -1, |_| false);
        assert_eq!(ws.settings_tab(), Some(ws.active));
        assert!(ws.is_consistent());
    }

    #[test]
    fn cycle_counts_a_split_tab_once_and_appends_unlisted_tabs() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let a2 = ws.split(Axis::Horizontal, shell("/a2")).unwrap();
        let b = ws.new_tab(shell("/b"));
        let c = ws.new_tab(shell("/c"));
        // The sidebar lists the split tab's two leaves, then b; c has no row.
        let order = [a, a2, b];
        ws.active = ws.tab_of(a).unwrap();
        ws.cycle_tab_in(&order, 1, |_| false);
        assert_eq!(ws.focused(), Some(b), "the split tab's second leaf is not a step");
        ws.cycle_tab_in(&order, 1, |_| false);
        assert_eq!(ws.focused(), Some(c), "a tab with no row comes after the listed ones");
        ws.cycle_tab_in(&[], 1, |_| false);
        assert_eq!(ws.active, 0, "an empty order falls back to workspace order");
    }

    #[test]
    fn cycle_skips_tabs_whose_leaves_are_all_away() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let gone = ws.new_tab(shell("/gone"));
        let c = ws.new_tab(shell("/c"));
        let away = |leaf| leaf == gone;
        ws.active = ws.tab_of(a).unwrap();
        ws.cycle_tab_in(&[a, c], 1, away);
        assert_eq!(ws.focused(), Some(c));
        ws.cycle_tab_in(&[a, c], 1, away);
        assert_eq!(ws.focused(), Some(a));
        ws.cycle_tab_in(&[a, c], -1, away);
        assert_eq!(ws.focused(), Some(c));
    }

    #[test]
    fn leave_hidden_tab_goes_back_in_history() {
        let mut ws = Workspace::default();
        let (a, b, gone) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")), ws.new_tab(shell("/gone")));
        for leaf in [b, a, gone] {
            ws.active = ws.tab_of(leaf).unwrap();
            ws.note_visit();
        }
        assert!(ws.leave_hidden_tab(&[b, a, gone], |leaf| leaf == gone));
        assert_eq!(ws.focused(), Some(a));
    }

    #[test]
    fn leave_hidden_tab_falls_back_to_sidebar_order() {
        let mut ws = Workspace::default();
        let (a, b, gone) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")), ws.new_tab(shell("/gone")));
        ws.active = ws.tab_of(gone).unwrap();
        assert!(ws.leave_hidden_tab(&[b, a, gone], |leaf| leaf == gone));
        assert_eq!(ws.focused(), Some(b));
    }

    #[test]
    fn leave_hidden_tab_keeps_a_visible_tab() {
        let mut ws = Workspace::default();
        let (a, b) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")));
        let b2 = ws.split(Axis::Horizontal, shell("/b2")).unwrap();
        assert!(ws.leave_hidden_tab(&[a, b, b2], |leaf| leaf == b2));
        assert_eq!(ws.active, ws.tab_of(b).unwrap());
    }

    #[test]
    fn leave_hidden_tab_with_every_tab_hidden_changes_nothing() {
        let mut ws = Workspace::default();
        let (a, b) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/b")));
        assert!(!ws.leave_hidden_tab(&[a, b], |_| true));
        assert_eq!(ws.focused(), Some(b));
    }

    #[test]
    fn cycle_keeps_a_split_tab_with_one_live_leaf() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.new_tab(shell("/b"));
        let b2 = ws.split(Axis::Horizontal, shell("/b2")).unwrap();
        let away = |leaf| leaf == b2;
        ws.active = ws.tab_of(a).unwrap();
        ws.cycle_tab_in(&[a, b], 1, away);
        assert_eq!(ws.active, ws.tab_of(b).unwrap());
    }

    #[test]
    fn history_skips_away_tabs_and_keeps_their_entries() {
        let mut ws = Workspace::default();
        let (a, gone, c) = (ws.new_tab(shell("/a")), ws.new_tab(shell("/gone")), ws.new_tab(shell("/c")));
        visit(&mut ws, a);
        visit(&mut ws, gone);
        visit(&mut ws, c);
        assert!(ws.history_step(-1, |leaf| leaf == gone));
        assert_eq!(ws.focused(), Some(a));
        // Back on the host: the entry is still there.
        assert!(ws.history_step(1, |_| false));
        assert_eq!(ws.focused(), Some(gone));
        // Nothing before `a` and nothing visible to go forward to past `gone` when `c` is away too.
        assert!(!ws.history_step(1, |leaf| leaf == c));
    }

    #[test]
    fn open_settings_twice_gives_one_tab() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/a"));
        ws.new_tab(shell("/b"));
        assert_eq!(ws.open_settings(), 2);
        ws.select_tab(0);
        assert_eq!(ws.open_settings(), 2);
        assert_eq!((ws.tabs.len(), ws.active, ws.settings_tab()), (3, 2, Some(2)));
        assert!(!ws.leaves.contains_key(&ws.tabs[2].focused));
        assert_eq!(ws.tab_status(2, &SessionStore::default()), None);
    }

    #[test]
    fn settings_tab_takes_part_in_select() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.new_tab(shell("/b"));
        ws.open_settings();
        assert_eq!(ws.tabs.iter().map(|t| t.focused).take(2).collect::<Vec<_>>(), vec![a, b]);
        assert!(ws.select_tab(1));
        assert_eq!(ws.focused(), Some(b));
        assert!(ws.is_consistent());
    }

    #[test]
    fn closing_settings_activates_neighbour() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        ws.open_settings();
        let b = ws.new_tab(shell("/b"));
        ws.select_tab(1);
        ws.close_settings();
        assert_eq!((ws.settings_tab(), ws.active, ws.focused()), (None, 1, Some(b)));
        ws.open_settings();
        ws.close_settings();
        assert_eq!((ws.active, ws.focused()), (1, Some(b)), "closing the last tab activates the new last");
        ws.select_tab(0);
        ws.open_settings();
        ws.select_tab(1);
        ws.close_settings();
        assert_eq!((ws.active, ws.focused()), (1, Some(b)), "closing a tab before the active one keeps it active");
        ws.close_settings();
        assert_eq!(ws.tabs.len(), 2);
        assert!(ws.focus(a) && ws.is_consistent());
    }

    #[test]
    fn settings_tab_is_never_saved() {
        let mut ws = workspace_on("i");
        let a = ws.new_tab(shell("/a"));
        ws.open_settings();
        let b = ws.new_tab(shell("/b"));
        ws.select_tab(1);
        let saved = ws.saveable();
        assert_eq!((saved.settings_tab(), saved.tabs.len(), saved.active, saved.focused()), (None, 2, 1, Some(b)));
        assert!(saved.is_consistent());
        ws.select_tab(2);
        assert_eq!(ws.saveable().active, 1, "settings before active: active shifts down");
        ws.select_tab(0);
        assert_eq!((ws.saveable().active, ws.saveable().focused()), (0, Some(a)));
        ws.select_tab(1);
        assert_eq!((ws.saveable().active, ws.saveable().focused()), (1, Some(b)), "settings last and active: last tab");
        assert_eq!(ws.tabs.len(), 3, "the original keeps it");
    }

    #[test]
    fn split_and_focus_do_nothing_while_settings_active() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Horizontal, shell("/b")).unwrap();
        ws.open_settings();
        let before = ws.clone();
        assert_eq!(ws.focused(), None);
        assert_eq!(ws.split(Axis::Vertical, shell("/c")), None);
        assert_eq!(ws.focus_direction(Direction::Left), None);
        ws.set_ratio(ws.tabs[0].root.ids()[0], 0.3);
        assert_eq!(ws, before);
        assert!(!ws.is_visible(a) && !ws.is_visible(b));
    }

    #[test]
    fn consistent_with_settings_open() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/a"));
        ws.open_settings();
        assert!(ws.is_consistent());
        let mut two = ws.clone();
        two.tabs.push(two.tabs[1].clone());
        assert!(!two.is_consistent(), "ids stay unique and there is one settings tab");
        ws.close_settings();
        assert!(ws.is_consistent());
    }

    #[test]
    fn close_leaf_with_settings_id_does_nothing() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/a"));
        ws.open_settings();
        let id = ws.tabs[1].focused;
        assert_eq!((ws.tab_of(id), ws.close(id), ws.focus(id)), (None, None, false));
        assert_eq!((ws.leaf_for_pane(&PaneKey::local(1)), ws.leaf_for_session(&HostId::local(), "x")), (None, None));
        assert_eq!((ws.tabs.len(), ws.active), (2, 1));
    }

    #[test]
    fn split_without_tabs_does_nothing() {
        assert_eq!(Workspace::default().split(Axis::Vertical, shell("/")), None);
    }

    #[test]
    fn closing_the_focused_leaf_focuses_its_sibling() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Horizontal, shell("/b")).unwrap();
        let c = ws.split(Axis::Vertical, shell("/c")).unwrap(); // a | (b over c), c focused
        assert_eq!(ws.close(c).unwrap().launch.cwd, PathBuf::from("/c"));
        assert_eq!(ws.focused(), Some(b));
        ws.focus(a);
        ws.close(b);
        assert_eq!((ws.focused(), ws.leaves.len()), (Some(a), 1));
        assert!(ws.is_consistent());
    }

    #[test]
    fn closing_an_unfocused_leaf_keeps_focus() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Horizontal, shell("/b")).unwrap();
        ws.close(a);
        assert_eq!(ws.focused(), Some(b));
    }

    #[test]
    fn closing_a_tabs_last_leaf_removes_the_tab_and_keeps_active_valid() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.new_tab(shell("/b"));
        let c = ws.new_tab(shell("/c"));
        ws.close(c);
        assert_eq!((ws.tabs.len(), ws.active, ws.focused()), (2, 1, Some(b)));
        ws.close(a);
        assert_eq!((ws.tabs.len(), ws.active, ws.focused()), (1, 0, Some(b)));
        ws.close(b);
        assert_eq!((ws.tabs.len(), ws.focused()), (0, None));
        assert_eq!(ws.close(b), None);
    }

    #[test]
    fn select_tab_stops_at_the_last_tab() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/a"));
        ws.new_tab(shell("/b"));
        ws.new_tab(shell("/c"));
        assert!(ws.select_tab(0) && !ws.select_tab(3));
        assert_eq!(ws.active, 0);
    }

    #[test]
    fn focus_moves_between_neighbours_and_across_tabs() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Horizontal, shell("/b")).unwrap();
        assert_eq!(ws.focus_direction(Direction::Left), Some(a));
        assert_eq!(ws.focus_direction(Direction::Left), None);
        let other = ws.new_tab(shell("/o"));
        assert!(ws.focus(b));
        assert_eq!(ws.active, 0, "focusing a leaf selects its tab");
        assert!(ws.focus(other) && ws.active == 1);
    }

    #[test]
    fn pane_lifecycle_updates_the_leaf() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/guess"));
        ws.pane_started(a, 7, "/real".into());
        assert_eq!(
            (ws.leaf_for_pane(&PaneKey::local(7)), ws.leaves[&a].launch.cwd.clone()),
            (Some(a), PathBuf::from("/real"))
        );
        assert_eq!(ws.pane_exited(&PaneKey::local(7)), Some(a));
        assert_eq!(ws.leaves[&a].pane, None);
    }

    #[test]
    fn an_unread_mark_is_saved_with_the_leaf_and_absent_when_cleared() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(PaneLaunch::claude("/repo".into()));
        assert!(!ws.set_unread(leaf, false));
        assert!(ws.set_unread(leaf, true));
        assert!(!ws.set_unread(leaf, true));
        assert!(!ws.set_unread(leaf + 100, true));
        let text = serde_json::to_string(&ws).unwrap();
        assert!(text.contains(r#""unread":true"#));
        let loaded: Workspace = serde_json::from_str(&text).unwrap();
        assert!(loaded.is_unread(leaf));
        assert_eq!(loaded.unread_leaves().collect::<Vec<_>>(), vec![leaf]);
        assert!(ws.set_unread(leaf, false));
        assert!(!serde_json::to_string(&ws).unwrap().contains("unread"));
    }

    #[test]
    fn a_working_mark_is_saved_with_the_leaf_and_absent_when_cleared() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(PaneLaunch::claude("/repo".into()));
        assert!(!ws.set_marked(leaf, false));
        assert!(ws.set_marked(leaf, true));
        assert!(!ws.set_marked(leaf, true));
        assert!(!ws.set_marked(leaf + 100, true));
        let text = serde_json::to_string(&ws).unwrap();
        assert!(text.contains(r#""marked":true"#));
        let loaded: Workspace = serde_json::from_str(&text).unwrap();
        assert!(loaded.is_marked(leaf));
        assert!(ws.set_marked(leaf, false));
        assert!(!serde_json::to_string(&ws).unwrap().contains("marked"));
    }

    #[test]
    fn a_marked_pane_keeps_its_mark_through_a_session_change() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(PaneLaunch::claude("/r".into()));
        ws.pane_started(leaf, 5, "/r".into());
        ws.set_marked(leaf, true);
        assert!(ws.session_seen(&PaneKey::local(5), "after-clear"));
        assert!(ws.is_marked(leaf));
    }

    #[test]
    fn closing_a_marked_pane_drops_the_mark() {
        let mut ws = Workspace::default();
        let keep = ws.new_tab(shell("/r"));
        let leaf = ws.split(Axis::Vertical, PaneLaunch::claude("/r".into())).unwrap();
        ws.set_marked(leaf, true);
        ws.close(leaf);
        assert!(!ws.is_marked(leaf));
        assert!(ws.leaves.values().all(|found| !found.marked));
        assert!(!ws.is_marked(keep));
    }

    #[test]
    fn a_leaf_saved_without_the_mark_loads_as_read() {
        let leaf: Leaf =
            serde_json::from_str(r#"{"pane":null,"launch":{"program":"claude","args":[],"cwd":"/r"}}"#).unwrap();
        assert!(!leaf.unread);
    }

    #[test]
    fn rename_leaf_trims_clears_and_refuses_claude() {
        let mut ws = Workspace::default();
        let shell_leaf = ws.new_tab(shell("/repo"));
        let claude = ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into())).unwrap();
        assert!(ws.rename_leaf(shell_leaf, "  build box "));
        assert_eq!(ws.leaf_name(shell_leaf), Some("build box"));
        assert!(ws.rename_leaf(shell_leaf, "   "));
        assert_eq!(ws.leaf_name(shell_leaf), None);
        assert!(!ws.rename_leaf(claude, "nope"));
        assert_eq!(ws.leaf_name(claude), None);
        assert!(!ws.rename_leaf(999, "x"));
        ws.leaves.get_mut(&claude).unwrap().name = Some("hand edited".into());
        assert_eq!(ws.leaf_name(claude), None);
    }

    #[test]
    fn rename_tab_trims_clears_and_refuses_settings() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/repo"));
        assert!(ws.rename_tab(0, " Test cleanup "));
        assert_eq!(ws.tab_name(0), Some("Test cleanup"));
        assert!(ws.rename_tab(0, ""));
        assert_eq!(ws.tab_name(0), None);
        assert!(!ws.rename_tab(5, "x"));
        let settings = ws.open_settings();
        assert!(!ws.rename_tab(settings, "x"));
    }

    #[test]
    fn pane_exited_for_an_unknown_pane_is_ignored() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/a"));
        assert_eq!(ws.pane_exited(&PaneKey::local(42)), None);
    }

    fn claude_leaf(session: Option<&str>) -> Leaf {
        Leaf {
            color: None,
            pane: None,
            host: HostId::local(),
            launch: PaneLaunch {
                program: "claude".into(),
                args: vec![],
                cwd: "/r".into(),
                container: None,
                claude: false,
                claude_dir: None,
                env: Vec::new(),
            },
            session: session.map(Into::into),
            name: None,
            unread: false,
            marked: false,
            paused: false,
            project: None,
            preview: None,
        }
    }

    #[test]
    fn new_claude_launches_get_a_fresh_session_id() {
        let (a, b) = (PaneLaunch::claude("/r".into()), PaneLaunch::claude("/r".into()));
        assert_eq!(a.args[0], "--session-id");
        assert_ne!(a.session(), b.session());
        assert!(uuid::Uuid::parse_str(a.session().unwrap()).is_ok());
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(a.clone());
        assert_eq!(ws.leaves[&leaf].session.as_deref(), a.session());
        assert_eq!(PaneLaunch::claude("/home/me/repo".into()).label(), "claude · repo");
    }

    #[test]
    fn resume_launches_name_their_session() {
        let launch = PaneLaunch::resume("abc", "/r".into(), None);
        assert_eq!(
            (launch.args.clone(), launch.session()),
            (vec!["--resume".to_string(), "abc".to_string()], Some("abc"))
        );
        assert_eq!(shell("/r").session(), None);
    }

    #[test]
    fn a_name_is_added_once_and_dropped_on_rerun() {
        let named = claude_leaf(Some("abc")).rerun(true).with_name("Review bot");
        assert_eq!(named.args, ["--resume", "abc", "--name", "Review bot"]);
        assert_eq!(named.session(), Some("abc"));
        let later = Leaf::new(named);
        assert_eq!(later.rerun(true).args, ["--resume", "abc"]);
    }

    #[test]
    fn rerun_resumes_the_leafs_session() {
        assert_eq!(claude_leaf(Some("abc")).rerun(true).args, vec!["--resume".to_string(), "abc".to_string()]);
        // No transcript (nothing was said): start the same session id afresh.
        assert_eq!(claude_leaf(Some("abc")).rerun(false).args, vec!["--session-id".to_string(), "abc".to_string()]);
        // Layouts from before session tracking.
        assert_eq!(claude_leaf(None).rerun(true).args, vec!["--continue".to_string()]);
        assert_eq!(claude_leaf(None).rerun(true).cwd, PathBuf::from("/r"));
        let sh = Leaf::new(shell("/r"));
        assert_eq!(sh.rerun(true), sh.launch);
    }

    fn session_info(id: &str, state: protocol::message::SessionState) -> protocol::message::SessionInfo {
        protocol::message::SessionInfo {
            sent_files: Vec::new(),
            shell: false,
            id: id.into(),
            cwd: "/r".into(),
            title: String::new(),
            last_active_ms: 0,
            state,
            cwd_exists: true,
            status: None,
            status_since_ms: 0,
            container: None,
            claude_dir: None,
            last_prompt: None,
            permission_mode: None,
            host: protocol::host::HostId::local(),
        }
    }

    #[test]
    fn restart_launch_without_name_has_no_name_flag() {
        let leaf = claude_leaf(Some("x"));
        let dirs = ClaudeDirs::from_settings(&Settings::default(), Some(Path::new("/d/.claude")), None);
        let titled = SessionInfo { title: "T".into(), ..session_info("x", SessionState::Managed { pane: 1 }) };
        let args = leaf.restart_launch(Some(&titled), None, &dirs, Some(Path::new("/d/.claude"))).args;
        assert!(!args.iter().any(|arg| arg == "--name"), "{args:?}");
        assert_eq!(args[args.len() - 2..], ["--resume", "x"]);
    }

    #[test]
    fn a_rename_resumes_only_a_session_with_a_transcript() {
        let leaf = claude_leaf(Some("x"));
        let dirs = ClaudeDirs::from_settings(&Settings::default(), Some(Path::new("/d/.claude")), None);
        let daemon = Some(Path::new("/d/.claude"));
        let tail = |known: Option<&SessionInfo>| {
            let args = leaf.restart_launch(known, Some("N"), &dirs, daemon).args;
            args[args.len() - 4..].to_vec()
        };
        let untitled = session_info("x", SessionState::Managed { pane: 1 });
        assert_eq!(tail(Some(&untitled)), ["--session-id", "x", "--name", "N"], "listed from its pid file only");
        let titled = SessionInfo { title: "Fix the build".into(), ..untitled };
        assert_eq!(tail(Some(&titled)), ["--resume", "x", "--name", "N"]);
        assert_eq!(tail(None), ["--session-id", "x", "--name", "N"]);
    }

    #[test]
    fn a_container_rename_waits_until_the_old_claude_is_gone() {
        assert!(claude_leaf(Some("x")).rename_can_restart(Some(&session_info("x", SessionState::Managed { pane: 1 }))));
        let mut boxed = claude_leaf(Some("x"));
        boxed.launch.container = Some("/r".into());
        assert!(!boxed.rename_can_restart(Some(&session_info("x", SessionState::Managed { pane: 1 }))));
        assert!(!boxed.rename_can_restart(Some(&session_info("x", SessionState::External { pid: Some(9) }))));
        assert!(boxed.rename_can_restart(Some(&session_info("x", SessionState::Closed))));
        assert!(boxed.rename_can_restart(None));
    }

    #[test]
    fn rerun_never_runs_a_session_twice() {
        use protocol::message::SessionState;
        let leaf = claude_leaf(Some("x"));
        let dirs = ClaudeDirs::from_settings(&Settings::default(), Some(Path::new("/d/.claude")), None);
        let daemon = Some(Path::new("/d/.claude"));
        let again = |resumable| leaf.rerun_resolved(resumable, None, &dirs, daemon);
        let mut store = SessionStore::default();
        // Before the first list: assume it may exist and resume.
        assert_eq!(leaf.rerun_with(&store, &dirs, daemon), Rerun::Start(again(true)));
        store.replace(&HostId::local(), vec![]);
        assert_eq!(leaf.rerun_with(&store, &dirs, daemon), Rerun::Start(again(false)));
        store.replace(&HostId::local(), vec![session_info("x", SessionState::Closed)]);
        assert_eq!(leaf.rerun_with(&store, &dirs, daemon), Rerun::Start(again(true)));
        store.replace(&HostId::local(), vec![session_info("x", SessionState::Managed { pane: 4 })]);
        assert_eq!(leaf.rerun_with(&store, &dirs, daemon), Rerun::Focus(PaneKey::local(4)));
        store.replace(&HostId::local(), vec![session_info("x", SessionState::External { pid: Some(9) })]);
        assert_eq!(leaf.rerun_with(&store, &dirs, daemon), Rerun::Busy);
        let sh = Leaf::new(shell("/r"));
        assert_eq!(sh.rerun_with(&store, &dirs, daemon), Rerun::Start(sh.launch.clone()));
    }

    // Unix-style paths: Windows joins them with `\`.
    #[cfg(unix)]
    #[test]
    fn continue_uses_the_dirs_current_command() {
        let daemon = Some(Path::new("/home/me/.claude"));
        let old = ClaudeDirs::from_settings(&two_dirs_settings(), daemon, Some(Path::new("/home/me")));
        let mut leaf = Leaf::new(PaneLaunch::claude_with("/r".into(), &old.dirs[1], daemon, None));
        leaf.session = Some("sid".into());
        let mut settings = two_dirs_settings();
        settings.claude_dirs[1].command = "claude-new".into();
        settings.claude_dirs[1].args = vec!["--model".into(), "sonnet".into()];
        let dirs = ClaudeDirs::from_settings(&settings, daemon, Some(Path::new("/home/me")));
        let mut store = SessionStore::default();
        store.replace(&HostId::local(), vec![]);
        let Rerun::Start(restart) = leaf.rerun_with(&store, &dirs, daemon) else { panic!("starts") };
        assert_eq!(
            (restart.program.as_str(), restart.args.clone()),
            ("claude-new", vec!["--model".to_string(), "sonnet".into(), "--session-id".into(), "sid".into()])
        );
        store.replace(&HostId::local(), vec![session_info("sid", protocol::message::SessionState::Closed)]);
        let Rerun::Start(resume) = leaf.rerun_with(&store, &dirs, daemon) else { panic!("starts") };
        assert_eq!(
            (resume.program.as_str(), resume.args.clone()),
            ("claude-new", vec!["--model".to_string(), "sonnet".into(), "--resume".into(), "sid".into()])
        );
        assert_eq!(resume.env, vec![("CLAUDE_CONFIG_DIR".to_string(), "/home/me/.claude-work".to_string())]);
    }

    #[test]
    fn continue_of_an_orphan_follows_the_sessions_tagged_dir() {
        let daemon = Some(Path::new("/home/me/.claude"));
        let dirs = ClaudeDirs::from_settings(&two_dirs_settings(), daemon, Some(Path::new("/home/me")));
        let mut leaf = claude_leaf(Some("sid"));
        assert!(leaf.launch.env.is_empty() && leaf.launch.claude_dir.is_none());
        let mut info = session_info("sid", protocol::message::SessionState::Closed);
        info.claude_dir = Some("/home/me/.claude-work".into());
        let mut store = SessionStore::default();
        store.replace(&HostId::local(), vec![info]);
        let Rerun::Start(launch) = leaf.rerun_with(&store, &dirs, daemon) else { panic!("starts") };
        assert_eq!(launch.env, vec![("CLAUDE_CONFIG_DIR".to_string(), "/home/me/.claude-work".to_string())]);
        assert_eq!(launch.claude_dir, Some(PathBuf::from("/home/me/.claude-work")));
        leaf.launch.claude_dir = Some("/home/me/.claude-work".into());
        store.replace(&HostId::local(), vec![]);
        let Rerun::Start(launch) = leaf.rerun_with(&store, &dirs, daemon) else { panic!("starts") };
        assert_eq!(launch.env.len(), 1, "falls back to the leaf's own dir when the session is unknown");
    }

    #[test]
    fn a_leaf_shows_the_last_prompt_of_the_session_its_pane_runs() {
        use protocol::message::{SessionInfo, SessionState};
        let mut ws = Workspace::default();
        let a = ws.new_tab(PaneLaunch::resume("a", "/r".into(), None));
        ws.pane_started(a, 1, "/r".into());
        let sh = ws.new_tab(shell("/r"));
        ws.pane_started(sh, 2, "/r".into());
        let with = |pane, prompt: Option<&str>| SessionInfo {
            last_prompt: prompt.map(Into::into),
            permission_mode: None,
            host: protocol::host::HostId::local(),
            ..session_info("a", SessionState::Managed { pane })
        };
        let mut store = SessionStore::default();
        store.replace(&HostId::local(), vec![with(1, Some("what next"))]);
        assert_eq!(ws.leaf_last_prompt(a, &store), Some("what next"));
        assert_eq!(ws.leaf_last_prompt(sh, &store), None, "a shell has no session");
        store.replace(&HostId::local(), vec![with(1, None)]);
        assert_eq!(ws.leaf_last_prompt(a, &store), None, "nothing yet");
        store.replace(&HostId::local(), vec![with(1, Some(""))]);
        assert_eq!(ws.leaf_last_prompt(a, &store), None, "empty text is nothing");
        store.replace(&HostId::local(), vec![with(9, Some("old"))]);
        assert_eq!(ws.leaf_last_prompt(a, &store), None, "the session moved to another pane");
        store.replace(
            &HostId::local(),
            vec![SessionInfo { last_prompt: Some("old".into()), ..session_info("a", SessionState::Closed) }],
        );
        assert_eq!(ws.leaf_last_prompt(a, &store), None, "an ended pane shows Continue, not a prompt");
    }

    #[test]
    fn leaves_and_tabs_show_the_status_of_the_session_their_pane_runs() {
        use protocol::message::{SessionInfo, SessionState, SessionStatus};
        let mut ws = Workspace::default();
        let a = ws.new_tab(PaneLaunch::resume("a", "/r".into(), None));
        ws.pane_started(a, 1, "/r".into());
        let b = ws.split(Axis::Horizontal, PaneLaunch::resume("b", "/r".into(), None)).unwrap();
        ws.pane_started(b, 2, "/r".into());
        let other = ws.new_tab(shell("/r"));
        let mut store = SessionStore::default();
        let with = |id: &str, pane, status| SessionInfo {
            status: Some(status),
            ..session_info(id, SessionState::Managed { pane })
        };
        store.replace(
            &HostId::local(),
            vec![with("a", 1, SessionStatus::Idle), with("b", 2, SessionStatus::NeedsInput { reason: None })],
        );
        assert_eq!(ws.leaf_status(a, &store), Some(&SessionStatus::Idle));
        assert_eq!(ws.tab_status(0, &store), Some(&SessionStatus::NeedsInput { reason: None }));
        assert_eq!((ws.leaf_status(other, &store), ws.tab_status(1, &store)), (None, None));
        // A stale entry for another pane (the leaf's process ended, the session moved) is not this leaf's status.
        store.replace(&HostId::local(), vec![with("a", 9, SessionStatus::Busy)]);
        assert_eq!(ws.leaf_status(a, &store), None);
        // The visible tab is the second one (opened last).
        assert_eq!((ws.is_visible(other), ws.is_visible(a)), (true, false));
    }

    #[test]
    fn leaves_are_found_by_session() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(PaneLaunch::resume("x", "/r".into(), None));
        ws.new_tab(shell("/r"));
        let local = HostId::local();
        assert_eq!((ws.leaf_for_session(&local, "x"), ws.leaf_for_session(&local, "y")), (Some(a), None));
        // The same session id on another host is another leaf.
        let b = ws.new_tab(PaneLaunch::resume("x", "/r".into(), None));
        ws.leaves.get_mut(&b).unwrap().host = HostId::named("box");
        assert_eq!(ws.leaf_for_session(&HostId::named("box"), "x"), Some(b));
        assert_eq!(ws.leaf_for_session(&local, "x"), Some(a));
    }

    #[test]
    fn leaves_follow_the_session_their_pane_reports() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(PaneLaunch::claude("/r".into()));
        ws.pane_started(leaf, 5, "/r".into());
        assert!(ws.session_seen(&PaneKey::local(5), "after-clear"));
        assert!(!ws.session_seen(&PaneKey::local(5), "after-clear"));
        assert!(!ws.session_seen(&PaneKey::local(99), "x"));
        assert_eq!(ws.leaves[&leaf].session.as_deref(), Some("after-clear"));
        assert_eq!(ws.leaves[&leaf].rerun(true).args, vec!["--resume".to_string(), "after-clear".to_string()]);
    }

    #[test]
    fn restore_adopted_claude_panes_know_their_session() {
        let live = [PaneInfo {
            pane: 4,
            program: "claude".into(),
            args: vec!["--resume".into(), "xyz".into()],
            cwd: "/srv".into(),
            last_focused: 1,
            container: None,
            claude: false,
        }];
        let restored = restore_local(None, "i", &live, &launch(), true, &HashSet::new());
        let leaf = restored.attach[0].0;
        assert_eq!(restored.workspace.leaves[&leaf].session.as_deref(), Some("xyz"));
    }

    #[test]
    fn the_sidebar_defaults_to_visible() {
        let state = Workspace::default().sidebar;
        assert_eq!((state.compact, state.width), (false, SIDEBAR_WIDTH));
    }

    #[test]
    fn layouts_saved_with_a_sidebar_view_still_load() {
        let state: SidebarState = serde_json::from_str(r#"{"visible":false,"width":300.0,"view":"Status"}"#).unwrap();
        assert_eq!((state.compact, state.width), (true, 300.0));
    }

    #[test]
    fn a_sidebar_state_without_hosts_collapsed_loads_expanded() {
        let state: SidebarState = serde_json::from_str(r#"{"visible":false,"width":300.0,"view":"Status"}"#).unwrap();
        assert!(!state.hosts_collapsed);
    }

    #[test]
    fn hosts_collapsed_is_written_only_when_true() {
        let mut state = SidebarState::default();
        assert!(!serde_json::to_string(&state).unwrap().contains("hosts_collapsed"));
        state.hosts_collapsed = true;
        let text = serde_json::to_string(&state).unwrap();
        assert!(text.contains("hosts_collapsed"));
        assert_eq!(serde_json::from_str::<SidebarState>(&text).unwrap(), state);
    }

    #[test]
    fn spawn_requests_carry_the_focused_pane() {
        let request = shell("/a").request(Some(3), 100, 30, 10_000, false);
        assert_eq!(
            (request.cwd_from, request.cols, request.rows, request.program.as_str()),
            (Some(3), 100, 30, "/bin/bash")
        );
    }

    fn launch() -> Launch {
        Launch { explicit: None, default: shell("/home") }
    }

    fn workspace_on(instance: &str) -> Workspace {
        let mut ws = Workspace::default();
        ws.set_instance(&HostId::local(), instance);
        ws
    }

    fn on_host(ws: &mut Workspace, leaf: NodeId, host: &str) {
        ws.leaves.get_mut(&leaf).unwrap().host = HostId::named(host);
    }

    fn restore_local(
        saved: Option<Workspace>,
        instance: &str,
        live: &[PaneInfo],
        launch: &Launch,
        restore_layout: bool,
        keep: &HashSet<NodeId>,
    ) -> Restored {
        let hosts = [HostLive { host: HostId::local(), instance, panes: live }];
        restore(saved, &hosts, launch, restore_layout, keep)
    }

    #[test]
    fn leaves_of_two_hosts_with_the_same_pane_id_stay_apart() {
        let mut ws = Workspace::default();
        let local = ws.new_tab(shell("/a"));
        let remote = ws.new_tab(shell("/b"));
        on_host(&mut ws, remote, "devbox");
        ws.pane_started(local, 1, "/a".into());
        ws.pane_started(remote, 1, "/b".into());
        let devbox = |pane| PaneKey::new(HostId::named("devbox"), pane);
        assert_eq!(ws.leaf_for_pane(&PaneKey::local(1)), Some(local));
        assert_eq!(ws.leaf_for_pane(&devbox(1)), Some(remote));
        assert_eq!(ws.pane_exited(&PaneKey::local(1)), Some(local));
        assert_eq!(ws.leaves[&remote].pane, Some(1), "the other host's pane 1 is untouched");
        assert_eq!(ws.leaves[&remote].key(), Some(devbox(1)));
        ws.leaves.get_mut(&remote).unwrap().session = None;
        assert!(ws.session_seen(&devbox(1), "s"));
        assert_eq!(ws.leaves[&local].session, None, "a session seen on one host never lands on the other's leaf");
    }

    #[test]
    fn splitting_a_pane_with_its_host_runs_there() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        on_host(&mut ws, a, "devbox");
        let b = ws.split_on(Axis::Vertical, shell("/b"), HostId::named("devbox")).unwrap();
        assert_eq!(ws.leaves[&b].host, HostId::named("devbox"));
        let c = ws.new_tab(shell("/c"));
        assert!(ws.leaves[&c].host.is_local(), "a new tab opens on this machine");
    }

    #[test]
    fn a_split_is_local_unless_given_a_host() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        on_host(&mut ws, a, "devbox");
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        assert!(ws.leaves[&b].host.is_local());
    }

    #[test]
    fn restore_decides_per_host_which_leaves_are_still_live() {
        let mut saved = workspace_on("i1");
        saved.set_instance(&HostId::named("devbox"), "r1");
        let local = saved.new_tab(shell("/a"));
        saved.pane_started(local, 1, "/a".into());
        let remote = saved.new_tab(shell("/b"));
        on_host(&mut saved, remote, "devbox");
        saved.pane_started(remote, 1, "/b".into());
        // The local daemon is the same instance; devbox restarted (new instance) and has a pane 1 of its own.
        let devbox_panes = [info(1, "zsh", 9)];
        let hosts = [
            HostLive { host: HostId::local(), instance: "i1", panes: &[info(1, "bash", 5)] },
            HostLive { host: HostId::named("devbox"), instance: "r2", panes: &devbox_panes },
        ];
        let restored = restore(Some(saved), &hosts, &launch(), true, &HashSet::new());
        let ws = &restored.workspace;
        assert_eq!(ws.leaves[&local].pane, Some(1), "the local leaf keeps its live pane");
        assert_eq!(ws.leaves[&remote].pane, None, "devbox restarted: its old pane ids mean nothing");
        assert_eq!(ws.instances[&HostId::named("devbox")], "r2");
        let adopted: Vec<_> = restored.attach.iter().filter(|(_, key)| !key.host.is_local()).collect();
        assert_eq!(adopted.len(), 1, "devbox's live pane 1 is adopted as a tab of its own");
        assert_eq!(ws.leaves[&adopted[0].0].host, HostId::named("devbox"));
        assert_ne!(adopted[0].0, remote);
    }

    fn saved_with_a_remote_leaf() -> (Workspace, NodeId) {
        let mut saved = workspace_on("i1");
        saved.set_instance(&HostId::named("devbox"), "r1");
        let remote = saved.new_tab(shell("/b"));
        on_host(&mut saved, remote, "devbox");
        saved.pane_started(remote, 3, "/b".into());
        (saved, remote)
    }

    #[test]
    fn restore_without_a_connection_keeps_a_hosts_leaves_and_their_panes_for_when_it_connects() {
        let (saved, remote) = saved_with_a_remote_leaf();
        let restored = restore_local(Some(saved), "i1", &[], &launch(), true, &HashSet::new());
        let ws = &restored.workspace;
        assert_eq!(ws.leaves[&remote].pane, Some(3), "the remote pane may still run: reconcile decides");
        assert!(restored.spawn.is_empty(), "nothing is started in place of a remote leaf");
        assert!(restored.attach.is_empty(), "nothing is attached to a host that is not connected");
        assert_eq!(ws.instances[&HostId::named("devbox")], "r1", "kept for when the host is back");
        assert!(ws.finished_leaves().is_empty(), "a remote leaf waiting for its host is not finished");
    }

    #[test]
    fn a_mixed_host_tab_is_kept_whole_by_restore_while_one_host_is_away() {
        let mut saved = workspace_on("i1");
        saved.set_instance(&HostId::named("devbox"), "r1");
        let local = saved.new_tab(shell("/a"));
        saved.pane_started(local, 1, "/a".into());
        let remote = saved.new_tab(shell("/b"));
        on_host(&mut saved, remote, "devbox");
        saved.pane_started(remote, 3, "/b".into());
        assert!(saved.move_leaf(local, remote, DropZone::Edge(Direction::Right)));
        let restored = restore_local(Some(saved), "i1", &[info(1, "bash", 5)], &launch(), true, &HashSet::new());
        let ws = &restored.workspace;
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].root.leaves(), vec![remote, local]);
        assert_eq!(ws.leaves[&local].pane, Some(1));
        assert_eq!(ws.leaves[&remote].pane, Some(3), "the away host's pane waits for its host");
        assert!(ws.is_consistent());
    }

    #[test]
    fn a_pane_closed_while_offline_is_killed_and_left_out_when_the_host_connects() {
        let (devbox, lab) = (HostId::named("devbox"), HostId::named("lab"));
        let mut killed = vec![
            (devbox.clone(), "r1".to_string(), 3),
            (devbox.clone(), "r0".to_string(), 4),
            (lab.clone(), "l1".to_string(), 3),
        ];
        let panes = [info(3, "bash", 1), info(4, "bash", 2), info(5, "bash", 3)];
        let (kept, to_kill) = without_killed_offline(&mut killed, &devbox, "r1", &panes);
        assert_eq!(kept.iter().map(|info| info.pane).collect::<Vec<_>>(), vec![4, 5], "only the same instance counts");
        assert_eq!(to_kill, vec![3]);
        assert_eq!(killed, vec![(lab, "l1".to_string(), 3)], "the host's entries are used up, the other host's stay");
    }

    #[test]
    fn restore_then_reconcile_with_the_same_instance_reattaches_the_same_leaf() {
        let (saved, remote) = saved_with_a_remote_leaf();
        let mut ws = restore_local(Some(saved), "i1", &[], &launch(), true, &HashSet::new()).workspace;
        let tabs = ws.tabs.len();
        let panes = [info(3, "bash", 5)];
        let devbox = HostId::named("devbox");
        let attach = reconcile(&mut ws, &HostLive { host: devbox.clone(), instance: "r1", panes: &panes });
        assert_eq!(attach, vec![(remote, PaneKey::new(devbox, 3))]);
        assert_eq!(ws.tabs.len(), tabs, "no duplicate tab");
    }

    #[test]
    fn restore_then_reconcile_with_a_new_instance_makes_the_leaf_dead_and_adopts_the_live_panes() {
        let (saved, remote) = saved_with_a_remote_leaf();
        let mut ws = restore_local(Some(saved), "i1", &[], &launch(), true, &HashSet::new()).workspace;
        let panes = [info(3, "zsh", 5)];
        let devbox = HostId::named("devbox");
        let attach = reconcile(&mut ws, &HostLive { host: devbox, instance: "r2", panes: &panes });
        assert_eq!(ws.leaves[&remote].pane, None);
        assert_eq!(ws.finished_leaves(), vec![remote]);
        assert_eq!(attach.len(), 1);
        assert_ne!(attach[0].0, remote, "the live pane became a tab of its own");
    }

    #[test]
    fn restore_without_the_layout_keeps_the_leaves_of_hosts_that_are_not_connected() {
        let (mut saved, remote) = saved_with_a_remote_leaf();
        let dead = saved.new_tab(shell("/c"));
        on_host(&mut saved, dead, "devbox");
        let restored = restore_local(Some(saved), "i1", &[], &launch(), false, &HashSet::new());
        let ws = &restored.workspace;
        assert!(ws.leaves.contains_key(&remote), "a live-looking remote leaf stays");
        assert!(ws.leaves.contains_key(&dead), "so does a finished one: its host is simply not connected yet");
        assert!(ws.is_consistent());
    }

    #[test]
    fn restore_with_nothing_stays_empty() {
        let restored = restore_local(None, "i1", &[], &launch(), true, &HashSet::new());
        assert!(restored.workspace.tabs.is_empty());
        assert!(restored.spawn.is_empty());
        assert!(restored.attach.is_empty());
        assert_eq!(restored.workspace.instances[&HostId::local()], "i1");
    }

    #[test]
    fn restore_reattaches_live_panes_and_marks_missing_ones_dead() {
        let mut saved = workspace_on("i1");
        let a = saved.new_tab(shell("/a"));
        saved.pane_started(a, 1, "/a".into());
        let b = saved.split(Axis::Vertical, shell("/b")).unwrap();
        saved.pane_started(b, 2, "/b".into());
        let restored = restore_local(Some(saved), "i1", &[info(1, "bash", 5)], &launch(), true, &HashSet::new());
        assert_eq!(restored.attach, vec![(a, PaneKey::local(1))]);
        assert_eq!(restored.workspace.leaves[&b].pane, None, "pane 2 is gone");
        assert!(restored.spawn.is_empty(), "dead panes wait for Continue/Restart");
        assert_eq!(restored.workspace.tabs.len(), 1);
    }

    #[test]
    fn finished_leaves_are_the_ones_without_a_pane_in_screen_order() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        let c = ws.new_tab(shell("/c"));
        ws.pane_started(b, 2, "/b".into());
        assert_eq!(ws.finished_leaves(), vec![a, c]);
    }

    #[test]
    fn paused_is_written_only_when_true() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        let plain = serde_json::to_string(&ws.leaves[&a]).unwrap();
        assert!(!plain.contains("paused"), "{plain}");
        ws.set_paused(a, true);
        let json = serde_json::to_string(&ws.leaves[&a]).unwrap();
        assert!(json.contains("\"paused\":true"), "{json}");
        assert_eq!(serde_json::from_str::<Leaf>(&json).unwrap(), ws.leaves[&a]);
    }

    #[test]
    fn a_paused_leaf_is_not_finished_work_to_resume() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        let b = ws.new_tab(shell("/b"));
        assert!(ws.set_paused(a, true));
        assert!(!ws.set_paused(a, true), "unchanged");
        assert_eq!(ws.finished_leaves(), vec![b]);
    }

    #[test]
    fn pausing_drops_the_unread_mark() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        ws.set_unread(a, true);
        ws.set_paused(a, true);
        assert!(!ws.is_unread(a), "a paused pane has nothing new to read");
    }

    #[test]
    fn with_chrome_adds_the_flag_once() {
        let launch = PaneLaunch::resume("s", "/r".into(), None).with_chrome().with_chrome();
        assert_eq!(launch.args, ["--resume", "s", "--chrome"]);
    }

    #[test]
    fn spawn_launch_adds_chrome_for_listed_sessions() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(PaneLaunch::resume("s1", "/r".into(), None));
        assert_eq!(ws.spawn_launch(a).unwrap().args, ["--resume", "s1"]);
        ws.set_chrome("s1", true);
        assert_eq!(ws.spawn_launch(a).unwrap().args, ["--resume", "s1", "--chrome"]);
        assert_eq!(ws.leaves[&a].launch.args, ["--resume", "s1"], "never stored in the leaf");
        assert_eq!(ws.spawn_launch(999), None);
    }

    #[test]
    fn spawn_launch_covers_session_id_and_containers() {
        let mut ws = workspace_on("i1");
        let fresh =
            PaneLaunch { args: vec!["--session-id".into(), "s2".into()], ..PaneLaunch::resume("x", "/r".into(), None) };
        let a = ws.new_tab(fresh);
        let b = ws.new_tab(PaneLaunch::resume("s3", "/r".into(), None).in_container(Some("/h".into())));
        ws.set_chrome("s2", true);
        ws.set_chrome("s3", true);
        assert_eq!(ws.spawn_launch(a).unwrap().args.last().map(String::as_str), Some("--chrome"));
        assert_eq!(ws.spawn_launch(b).unwrap().args.last().map(String::as_str), Some("--chrome"));
    }

    #[test]
    fn spawn_launch_never_chrome_for_shells() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        ws.leaves.get_mut(&a).unwrap().session = Some("s1".into());
        ws.set_chrome("s1", true);
        assert!(!ws.spawn_launch(a).unwrap().args.iter().any(|arg| arg == "--chrome"));
    }

    #[test]
    fn spawn_launch_after_clear_drops_chrome() {
        let mut ws = workspace_on("i1");
        let fresh =
            PaneLaunch { args: vec!["--session-id".into(), "A".into()], ..PaneLaunch::resume("x", "/r".into(), None) };
        let a = ws.new_tab(fresh);
        ws.set_chrome("A", true);
        let leaf = ws.leaves.get_mut(&a).unwrap();
        leaf.session = Some("B".into());
        leaf.launch = leaf.rerun(true);
        assert_eq!(ws.spawn_launch(a).unwrap().args, ["--resume", "B"]);
    }

    #[test]
    fn set_chrome_reports_changes() {
        let mut ws = workspace_on("i1");
        assert!(ws.set_chrome("s", true));
        assert!(!ws.set_chrome("s", true));
        assert!(ws.has_chrome("s"));
        assert!(ws.set_chrome("s", false));
        assert!(!ws.has_chrome("s"));
    }

    #[test]
    fn pane_started_clears_paused() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        ws.set_paused(a, true);
        assert!(ws.is_paused(a));
        ws.pane_started(a, 1, "/a".into());
        assert!(!ws.leaves[&a].paused && !ws.is_paused(a));
    }

    #[test]
    fn is_paused_needs_the_pane_gone() {
        let mut ws = workspace_on("i1");
        let a = ws.new_tab(shell("/a"));
        ws.pane_started(a, 1, "/a".into());
        ws.set_paused(a, true);
        assert!(!ws.is_paused(a), "still stopping");
        ws.pane_exited(&PaneKey::local(1));
        assert!(ws.is_paused(a));
    }

    #[test]
    fn running_only_keeps_paused_leaves() {
        let mut saved = workspace_on("i1");
        let a = saved.new_tab(shell("/a"));
        let b = saved.new_tab(shell("/b"));
        saved.set_paused(a, true);
        let restored = restore_local(Some(saved), "i1", &[], &launch(), false, &HashSet::new());
        assert!(restored.workspace.leaves.contains_key(&a));
        assert!(!restored.workspace.leaves.contains_key(&b));
    }

    #[test]
    fn restore_from_another_daemon_instance_attaches_nothing() {
        let mut saved = workspace_on("old");
        let a = saved.new_tab(shell("/a"));
        saved.pane_started(a, 1, "/a".into());
        let restored = restore_local(Some(saved), "new", &[info(1, "zsh", 1)], &launch(), true, &HashSet::new());
        assert_eq!(restored.workspace.leaves[&a].pane, None);
        assert_eq!(restored.workspace.tabs.len(), 2, "the new daemon's pane 1 is adopted as its own tab");
        let (adopted, pane) = restored.attach[0].clone();
        assert_ne!(adopted, a);
        assert_eq!((pane.pane, restored.workspace.leaves[&adopted].launch.program.as_str()), (1, "zsh"));
    }

    #[test]
    fn restore_adopts_live_panes_missing_from_the_layout_most_recent_last() {
        let restored = restore_local(None, "i", &[info(5, "a", 9), info(4, "b", 2)], &launch(), true, &HashSet::new());
        let ws = &restored.workspace;
        assert_eq!(restored.attach.iter().map(|(_, key)| key.pane).collect::<Vec<_>>(), vec![4, 5]);
        assert_eq!(ws.leaves[&ws.focused().unwrap()].pane, Some(5));
        assert_eq!(ws.leaves[&ws.focused().unwrap()].launch.args, vec!["-l".to_string()]);
        assert!(restored.spawn.is_empty());
    }

    #[test]
    fn restore_with_an_explicit_launch_opens_it_in_a_new_focused_tab() {
        let mut saved = Workspace::default();
        saved.new_tab(shell("/a"));
        let launch = Launch { explicit: Some(PaneLaunch::claude("/x".into())), default: shell("/home") };
        let restored = restore_local(Some(saved), "i", &[], &launch, true, &HashSet::new());
        let focused = restored.workspace.focused().unwrap();
        assert_eq!(restored.spawn, vec![focused]);
        assert!(restored.workspace.leaves[&focused].launch.is_claude());
        assert_eq!(restored.workspace.tabs.len(), 2);
    }

    fn two_dirs_settings() -> Settings {
        use crate::settings::ClaudeDir;
        Settings {
            claude_dirs: vec![
                ClaudeDir {
                    name: "Personal".into(),
                    path: "~/.claude".into(),
                    command: "claude".into(),
                    args: vec![],
                    color: None,
                },
                ClaudeDir {
                    name: "Work".into(),
                    path: "~/.claude-work".into(),
                    command: "claude-w".into(),
                    args: vec!["--model".into(), "opus".into()],
                    color: None,
                },
            ],
            ..Settings::default()
        }
    }

    fn two_dirs() -> ClaudeDirs {
        ClaudeDirs::from_settings(
            &two_dirs_settings(),
            Some(Path::new("/home/me/.claude")),
            Some(Path::new("/home/me")),
        )
    }

    #[test]
    fn implicit_default_when_no_dirs() {
        let dirs =
            ClaudeDirs::from_settings(&Settings::default(), Some(Path::new("/d/.claude")), Some(Path::new("/d")));
        assert_eq!(
            dirs.dirs,
            vec![ResolvedDir {
                name: "Default".into(),
                path: "/d/.claude".into(),
                command: "claude".into(),
                args: vec![],
                color: None
            }]
        );
        let launch = PaneLaunch::claude_with("/r".into(), &dirs.dirs[0], Some(Path::new("/d/.claude")), None);
        assert_eq!((launch.program.as_str(), launch.env.is_empty(), launch.claude_dir), ("claude", true, None));
    }

    #[test]
    fn resolution_pick_then_memory_then_default() {
        let mut settings = two_dirs_settings();
        settings.default_claude_dir = Some("Work".into());
        let dirs = ClaudeDirs::from_settings(&settings, None, Some(Path::new("/home/me")));
        assert_eq!(dirs.dirs[1].path, PathBuf::from("/home/me/.claude-work"));
        let memory = BTreeMap::from([(PathBuf::from("/r/a"), "Personal".to_string())]);
        assert_eq!(dirs.for_folder(Path::new("/r/b"), None, &memory).name, "Work");
        assert_eq!(dirs.for_folder(Path::new("/r/a"), None, &memory).name, "Personal");
        assert_eq!(dirs.for_folder(Path::new("/r/a"), Some("Work"), &memory).name, "Work");
    }

    #[test]
    fn memory_is_exact_folder_not_parent() {
        let dirs = two_dirs();
        let memory = BTreeMap::from([(PathBuf::from("/r/a"), "Work".to_string())]);
        assert_eq!(dirs.for_folder(Path::new("/r/a/sub"), None, &memory).name, "Personal");
    }

    #[test]
    fn memory_for_unknown_dir_uses_default() {
        let dirs = two_dirs();
        let memory = BTreeMap::from([(PathBuf::from("/r/a"), "Gone".to_string())]);
        assert_eq!(dirs.for_folder(Path::new("/r/a"), None, &memory).name, "Personal");
        assert_eq!(dirs.for_folder(Path::new("/r/a"), Some("Nope"), &memory).name, "Personal");
    }

    // Unix-style paths: Windows joins them with `\`.
    #[cfg(unix)]
    #[test]
    fn claude_with_sets_env_only_for_non_daemon_dir() {
        let dirs = two_dirs();
        let daemon = Some(Path::new("/home/me/.claude"));
        let own = PaneLaunch::claude_with("/r".into(), &dirs.dirs[0], daemon, None);
        assert_eq!((own.env.is_empty(), own.claude_dir.clone(), own.claude), (true, None, true));
        let work = PaneLaunch::claude_with("/r".into(), &dirs.dirs[1], daemon, None);
        assert_eq!(work.program, "claude-w");
        assert_eq!(&work.args[..2], ["--model", "opus"]);
        assert_eq!(work.args[2], "--session-id");
        assert_eq!(work.env, vec![("CLAUDE_CONFIG_DIR".to_string(), "/home/me/.claude-work".to_string())]);
        assert_eq!(work.claude_dir, Some(PathBuf::from("/home/me/.claude-work")));
        assert!(work.session().is_some(), "the wrapper program is still tracked");
    }

    #[test]
    fn container_launch_keeps_claude_and_dir_args() {
        let dirs = two_dirs();
        let launch =
            PaneLaunch::claude_with("/r".into(), &dirs.dirs[1], Some(Path::new("/home/me/.claude")), Some("/r".into()));
        assert_eq!(
            (launch.program.as_str(), launch.container.clone(), launch.env.is_empty(), launch.claude_dir.clone()),
            ("claude", Some(PathBuf::from("/r")), true, None)
        );
        assert_eq!(&launch.args[..2], ["--model", "opus"]);
    }

    #[test]
    fn resume_uses_session_dir_command() {
        let dirs = two_dirs();
        let daemon = Some(Path::new("/home/me/.claude"));
        let launch =
            PaneLaunch::resume_with("s1", "/r".into(), None, Some(Path::new("/home/me/.claude-work")), &dirs, daemon);
        assert_eq!(launch.program, "claude-w");
        assert_eq!(launch.args, ["--model", "opus", "--resume", "s1"]);
        assert_eq!(launch.env, vec![("CLAUDE_CONFIG_DIR".to_string(), "/home/me/.claude-work".to_string())]);
        let default =
            PaneLaunch::resume_with("s1", "/r".into(), None, Some(Path::new("/home/me/.claude")), &dirs, daemon);
        assert_eq!((default.program.as_str(), default.env.is_empty()), ("claude", true));
    }

    #[test]
    fn a_remote_leaf_resumes_with_plain_claude() {
        let dirs = two_dirs();
        let daemon = Some(Path::new("/home/me/.claude"));
        let mut leaf = claude_leaf(Some("s1"));
        leaf.host = HostId::named("box");
        leaf.launch.claude_dir = Some("/home/me/.claude-work".into());
        leaf.launch.container = Some("/r".into());
        let resume = leaf.rerun_resolved(true, Some(Path::new("/home/me/.claude-work")), &dirs, daemon);
        assert_eq!(resume, PaneLaunch::resume("s1", "/r".into(), None));
        let restart = leaf.rerun_resolved(false, None, &dirs, daemon);
        assert_eq!(restart.args, ["--session-id", "s1"]);
        assert_eq!((restart.program.as_str(), restart.container, restart.env.is_empty()), ("claude", None, true));
    }

    #[test]
    fn resume_unconfigured_dir_keeps_its_path() {
        let dirs = two_dirs();
        let launch = PaneLaunch::resume_with(
            "s1",
            "/r".into(),
            None,
            Some(Path::new("/old/.claude-removed")),
            &dirs,
            Some(Path::new("/home/me/.claude")),
        );
        assert_eq!(
            (launch.program.as_str(), launch.args.clone()),
            ("claude", vec!["--resume".to_string(), "s1".to_string()])
        );
        assert_eq!(launch.env, vec![("CLAUDE_CONFIG_DIR".to_string(), "/old/.claude-removed".to_string())]);
    }

    #[test]
    fn old_layout_claude_flag_falls_back_to_name() {
        let json = r#"{"program":"claude","args":["--resume","s"],"cwd":"/r"}"#;
        let launch: PaneLaunch = serde_json::from_str(json).unwrap();
        assert!(!launch.claude && launch.is_claude());
        assert_eq!(launch.session(), Some("s"));
        let wrapper: PaneLaunch =
            serde_json::from_str(r#"{"program":"claude-w","args":["--resume","s"],"cwd":"/r","claude":true}"#).unwrap();
        assert_eq!(wrapper.session(), Some("s"));
        let other: PaneLaunch =
            serde_json::from_str(r#"{"program":"claude-w","args":["--resume","s"],"cwd":"/r"}"#).unwrap();
        assert_eq!(other.session(), None);
    }

    #[test]
    fn shell_launch_program_and_args() {
        let launch =
            PaneLaunch::shell("/r".into(), &ShellSettings { program: "/bin/zsh".into(), args: vec!["-l".into()] });
        assert_eq!(
            (launch.program.as_str(), launch.args.clone(), launch.is_claude()),
            ("/bin/zsh", vec!["-l".to_string()], false)
        );
        let default = PaneLaunch::shell("/r".into(), &ShellSettings::default());
        assert_eq!(default.program, "");
        assert_eq!(default.label(), "terminal · r");
    }

    #[test]
    fn restore_without_layout_drops_dead_leaves_keeps_live() {
        let mut saved = workspace_on("i1");
        let a = saved.new_tab(shell("/a"));
        saved.pane_started(a, 1, "/a".into());
        let b = saved.split(Axis::Vertical, shell("/b")).unwrap();
        saved.pane_started(b, 2, "/b".into());
        let c = saved.new_tab(shell("/c"));
        saved.pane_started(c, 3, "/c".into());
        let restored = restore_local(Some(saved), "i1", &[info(1, "bash", 5)], &launch(), false, &HashSet::new());
        assert_eq!(restored.attach, vec![(a, PaneKey::local(1))]);
        assert_eq!(restored.workspace.leaves.keys().copied().collect::<Vec<_>>(), vec![a]);
        assert_eq!(restored.workspace.tabs.len(), 1);
        assert!(restored.spawn.is_empty() && restored.workspace.is_consistent());
        let none = restore_local(Some(workspace_on("i1")), "i1", &[], &launch(), false, &HashSet::new());
        assert!(none.spawn.is_empty() && none.workspace.tabs.is_empty(), "no tab left: stays empty");
    }

    #[test]
    fn restore_keep_holds_the_listed_finished_leaves_when_the_layout_is_off() {
        let mut saved = workspace_on("i1");
        let a = saved.new_tab(shell("/a"));
        saved.pane_started(a, 1, "/a".into());
        saved.new_tab(shell("/b"));
        let keep = HashSet::from([a]);
        // A new daemon: every pane id is stale, so `a` is finished too.
        let restored = restore_local(Some(saved.clone()), "i2", &[], &launch(), false, &keep);
        assert_eq!(restored.workspace.leaves.keys().copied().collect::<Vec<_>>(), vec![a]);
        assert_eq!(restored.workspace.finished_leaves(), vec![a]);
        assert!(restored.spawn.is_empty() && restored.workspace.is_consistent());
        let saved_back = restored.workspace.saveable();
        assert_eq!(saved_back.leaves.keys().copied().collect::<Vec<_>>(), vec![a], "the other tab is gone for good");
        // With the layout on, nothing changes.
        let on = restore_local(Some(saved.clone()), "i2", &[], &launch(), true, &keep);
        let plain = restore_local(Some(saved), "i2", &[], &launch(), true, &HashSet::new());
        assert_eq!(on.workspace.leaves.len(), 2);
        assert_eq!(on.workspace.tabs, plain.workspace.tabs);
    }

    #[test]
    fn restore_without_layout_drops_dead_leaves_for_good_and_keeps_live_launches() {
        let mut saved = workspace_on("i1");
        let a = saved.new_tab(PaneLaunch {
            claude_dir: Some("/w".into()),
            env: vec![("CLAUDE_CONFIG_DIR".into(), "/w".into())],
            ..shell("/a")
        });
        saved.pane_started(a, 1, "/a".into());
        let b = saved.split(Axis::Vertical, shell("/b")).unwrap();
        saved.pane_started(b, 2, "/b".into());
        let c = saved.new_tab(shell("/c"));
        saved.pane_started(c, 3, "/c".into());
        let d = saved.split(Axis::Vertical, shell("/d")).unwrap();
        saved.pane_started(d, 4, "/d".into());
        saved.sidebar.compact = true;
        let mut restored =
            restore_local(Some(saved), "i1", &[info(1, "bash", 5)], &launch(), false, &HashSet::new()).workspace;
        restored.sidebar.width = 300.0;
        let kept = restored.saveable();
        assert!(kept.is_consistent());
        assert_eq!(kept.leaves.keys().copied().collect::<Vec<_>>(), vec![a]);
        assert_eq!(kept.tabs.len(), 1, "only the live tab is saved");
        assert_eq!(
            (kept.leaves[&a].launch.claude_dir.clone(), kept.leaves[&a].launch.env.len()),
            (Some("/w".into()), 1)
        );
        assert_eq!((kept.sidebar.compact, kept.sidebar.width), (true, 300.0));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("layout.json");
        crate::layout_store::save(&file, &restored).unwrap();
        let back = restore_local(
            crate::layout_store::load(&file).unwrap(),
            "i1",
            &[info(1, "bash", 5)],
            &launch(),
            true,
            &HashSet::new(),
        );
        assert_eq!(back.workspace.leaves.len(), 1, "switching back does not restore the finished leaves");
        assert!(back.workspace.sidebar.compact);
    }

    #[test]
    fn sidebar_loads_old_visible_false_as_compact() {
        let state: SidebarState = serde_json::from_str(r#"{"visible": false, "width": 300.0}"#).unwrap();
        assert_eq!((state.compact, state.width), (true, 300.0));
    }

    #[test]
    fn sidebar_loads_old_visible_true_as_expanded() {
        let state: SidebarState = serde_json::from_str(r#"{"visible": true, "width": 300.0}"#).unwrap();
        assert!(!state.compact);
    }

    #[test]
    fn sidebar_without_the_key_is_expanded() {
        let state: SidebarState = serde_json::from_str(r#"{"width": 300.0}"#).unwrap();
        assert!(!state.compact);
    }

    #[test]
    fn sidebar_saves_compact_only_when_true() {
        let expanded = serde_json::to_string(&SidebarState::default()).unwrap();
        assert!(!expanded.contains("compact") && !expanded.contains("visible"), "{expanded}");
        let compact = serde_json::to_string(&SidebarState { compact: true, ..SidebarState::default() }).unwrap();
        assert!(compact.contains(r#""compact":true"#), "{compact}");
        let back: SidebarState = serde_json::from_str(&compact).unwrap();
        assert!(back.compact);
    }

    #[test]
    fn rerun_keeps_dir_and_env() {
        let dirs = two_dirs();
        let launch = PaneLaunch::claude_with("/r".into(), &dirs.dirs[1], Some(Path::new("/home/me/.claude")), None);
        let mut leaf = Leaf::new(launch.clone());
        leaf.session = Some("sid".into());
        let rerun = leaf.rerun(true);
        assert_eq!(rerun.args, ["--model", "opus", "--resume", "sid"]);
        assert_eq!(
            (rerun.program, rerun.env, rerun.claude_dir, rerun.claude),
            (launch.program, launch.env, launch.claude_dir, true)
        );
        assert_eq!(leaf.rerun(false).args, ["--model", "opus", "--session-id", "sid"]);
    }

    #[test]
    fn requests_carry_flag_env_and_scrollback() {
        let dirs = two_dirs();
        let launch = PaneLaunch::claude_with("/r".into(), &dirs.dirs[1], None, None);
        let request = launch.request(None, 80, 24, 2_000, false);
        assert_eq!((request.claude, request.scrollback, request.env.len()), (true, Some(2_000), 1));
    }

    #[test]
    fn request_asks_for_preview_only_for_host_claude_panes() {
        let claude = PaneLaunch::claude("/r".into());
        assert!(claude.request(None, 80, 24, 1_000, true).preview);
        assert!(!claude.request(None, 80, 24, 1_000, false).preview);
        assert!(!shell("/r").request(None, 80, 24, 1_000, true).preview);
        let container = claude.in_container(Some("/r".into()));
        assert!(!container.request(None, 80, 24, 1_000, true).preview);
    }

    #[test]
    fn split_stops_at_four_panes_per_tab() {
        let mut ws = Workspace::default();
        ws.new_tab(PaneLaunch::claude("/repo".into()));
        for _ in 0..3 {
            assert!(ws.can_split());
            assert!(ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into())).is_some());
        }
        assert!(!ws.can_split());
        assert_eq!(ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into())), None);
        assert_eq!(ws.leaves.len(), 4);
    }

    #[test]
    fn closing_a_pane_allows_splitting_again() {
        let mut ws = Workspace::default();
        ws.new_tab(PaneLaunch::claude("/repo".into()));
        for _ in 0..3 {
            ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into()));
        }
        let last = ws.focused().unwrap();
        ws.close(last);
        assert!(ws.can_split());
    }

    #[test]
    fn the_limit_is_per_tab() {
        let mut ws = Workspace::default();
        ws.new_tab(PaneLaunch::claude("/repo".into()));
        for _ in 0..3 {
            ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into()));
        }
        ws.new_tab(PaneLaunch::claude("/repo".into()));
        assert!(ws.can_split());
    }

    #[test]
    fn a_saved_tab_over_the_limit_loads_and_stays_full_until_two_close() {
        let mut ws = Workspace::default();
        ws.new_tab(PaneLaunch::claude("/repo".into()));
        for _ in 0..3 {
            ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into()));
        }
        let (split_id, extra) = (ws.alloc(), ws.alloc());
        let target = ws.focused().unwrap();
        ws.tabs[0].root.split(target, Axis::Vertical, split_id, extra);
        ws.leaves.insert(extra, Leaf::new(PaneLaunch::claude("/repo".into())));
        let mut ws: Workspace = serde_json::from_str(&serde_json::to_string(&ws).unwrap()).unwrap();
        assert_eq!(ws.tabs[0].root.leaves().len(), 5);
        assert!(!ws.can_split());
        assert_eq!(ws.split(Axis::Vertical, PaneLaunch::claude("/repo".into())), None);
        ws.close(extra);
        assert_eq!(ws.tabs[0].root.leaves().len(), 4);
        assert!(!ws.can_split());
    }

    #[test]
    fn no_split_without_tabs_or_on_the_settings_tab() {
        let mut ws = Workspace::default();
        assert!(!ws.can_split());
        ws.new_tab(PaneLaunch::claude("/repo".into()));
        assert!(ws.can_split());
        let settings = ws.open_settings();
        ws.select_tab(settings);
        assert!(!ws.can_split());
    }

    #[test]
    fn a_new_tab_can_open_on_a_host() {
        let mut ws = Workspace::default();
        let remote = ws.new_tab_on(shell("/home/me"), HostId::named("devbox"));
        let local = ws.new_tab(shell("/a"));
        assert_eq!(ws.leaves[&remote].host, HostId::named("devbox"));
        assert!(ws.leaves[&local].host.is_local());
        assert!(ws.is_consistent());
    }

    #[test]
    fn reconcile_reattaches_a_hosts_leaves_when_its_daemon_is_the_same_instance() {
        let devbox = HostId::named("devbox");
        let mut ws = Workspace::default();
        ws.set_instance(&devbox, "r1");
        let a = ws.new_tab_on(shell("/a"), devbox.clone());
        ws.pane_started(a, 4, "/a".into());
        let panes = [info(4, "bash", 5)];
        let attach = reconcile(&mut ws, &HostLive { host: devbox.clone(), instance: "r1", panes: &panes });
        assert_eq!(attach, vec![(a, PaneKey::new(devbox, 4))]);
        assert_eq!(ws.leaves[&a].pane, Some(4));
        assert_eq!(ws.tabs.len(), 1, "nothing was adopted");
    }

    #[test]
    fn reconcile_kills_the_leaves_of_a_restarted_daemon_and_adopts_its_live_panes() {
        let devbox = HostId::named("devbox");
        let mut ws = Workspace::default();
        ws.set_instance(&devbox, "r1");
        let old = ws.new_tab_on(shell("/a"), devbox.clone());
        ws.pane_started(old, 4, "/a".into());
        let panes = [info(4, "zsh", 9)];
        let attach = reconcile(&mut ws, &HostLive { host: devbox.clone(), instance: "r2", panes: &panes });
        assert_eq!(ws.leaves[&old].pane, None, "pane 4 of the old instance means nothing now");
        assert_eq!(ws.instances[&devbox], "r2");
        assert_eq!(attach.len(), 1);
        let (adopted, key) = &attach[0];
        assert_ne!(*adopted, old);
        assert_eq!(key.pane, 4);
        assert_eq!(ws.leaves[adopted].host, devbox);
        assert_eq!(ws.leaves[adopted].launch.program, "zsh");
    }

    #[test]
    fn reconcile_leaves_the_other_hosts_alone() {
        let (devbox, lab) = (HostId::named("devbox"), HostId::named("lab"));
        let mut ws = workspace_on("i1");
        ws.set_instance(&lab, "l1");
        let local = ws.new_tab(shell("/a"));
        ws.pane_started(local, 1, "/a".into());
        let other = ws.new_tab_on(shell("/b"), lab.clone());
        ws.pane_started(other, 1, "/b".into());
        // devbox connects with a pane 1 of its own and a new instance.
        let panes = [info(1, "bash", 1)];
        let attach = reconcile(&mut ws, &HostLive { host: devbox.clone(), instance: "r1", panes: &panes });
        assert_eq!(ws.leaves[&local].pane, Some(1));
        assert_eq!(ws.leaves[&other].pane, Some(1), "lab is not connected now but its leaf is not touched");
        assert!(attach.iter().all(|(_, key)| key.host == devbox));
        assert_eq!(ws.instances[&lab], "l1");
    }

    #[test]
    fn rename_host_moves_leaves_and_the_instance_key() {
        let (dev, main_pc) = (HostId::named("dev"), HostId::named("MainPC"));
        let mut ws = Workspace::default();
        ws.set_instance(&dev, "r1");
        ws.set_instance(&HostId::local(), "i1");
        let a = ws.new_tab_on(shell("/a"), dev.clone());
        let b = ws.new_tab_on(shell("/b"), dev.clone());
        let local = ws.new_tab(shell("/c"));
        ws.rename_host(&dev, &main_pc).unwrap();
        assert_eq!((ws.leaves[&a].host.clone(), ws.leaves[&b].host.clone()), (main_pc.clone(), main_pc.clone()));
        assert!(ws.leaves[&local].host.is_local());
        assert_eq!(ws.instances[&main_pc], "r1");
        assert!(!ws.instances.contains_key(&dev));
        assert_eq!(ws.instances[&HostId::local()], "i1");
    }

    #[test]
    fn remove_host_drops_its_leaves_and_empty_tabs_keeping_other_hosts() {
        let dev = HostId::named("dev");
        let mut ws = Workspace::default();
        ws.set_instance(&dev, "r1");
        let only = ws.new_tab_on(shell("/a"), dev.clone());
        ws.pane_started(only, 4, "/a".into());
        let mixed_local = ws.new_tab(shell("/b"));
        let mixed_dev = ws.split_on(Axis::Horizontal, shell("/c"), dev.clone()).unwrap();
        ws.pane_started(mixed_dev, 5, "/c".into());
        let unstarted = ws.new_tab_on(shell("/d"), dev.clone());
        let removed = ws.remove_host(&dev);
        assert_eq!(removed.len(), 2, "only started panes have keys: {removed:?}");
        for pane in [4, 5] {
            assert!(removed.contains(&PaneKey::new(dev.clone(), pane)));
        }
        assert_eq!(ws.tabs.len(), 1, "the dev-only tabs are gone");
        assert!(ws.leaves.contains_key(&mixed_local));
        for gone in [only, mixed_dev, unstarted] {
            assert!(!ws.leaves.contains_key(&gone));
        }
        assert_eq!(ws.tabs[0].root.leaves(), vec![mixed_local]);
        assert!(!ws.instances.contains_key(&dev));
    }

    #[test]
    fn removing_a_host_from_the_list_and_the_workspace_leaves_no_key_of_it() {
        use crate::settings::{SshHost, add_ssh_host, remove_ssh_host};
        let dev = HostId::named("dev");
        let mut hosts = Vec::new();
        let entry = SshHost {
            name: "dev".into(),
            target: "me@dev".into(),
            command: "~/.local/bin/gantry".into(),
            auth: Default::default(),
            port: None,
        };
        add_ssh_host(&mut hosts, entry).unwrap();
        let mut ws = Workspace::default();
        ws.set_instance(&dev, "r1");
        ws.new_tab_on(shell("/a"), dev.clone());
        ws.new_tab(shell("/b"));
        assert!(remove_ssh_host(&mut hosts, "dev"));
        ws.remove_host(&dev);
        assert!(hosts.is_empty());
        assert!(!ws.instances.contains_key(&dev));
        assert!(ws.leaves.values().all(|leaf| leaf.host != dev));
        assert_eq!(ws.tabs.len(), 1);
    }

    #[test]
    fn rename_host_refuses_a_name_that_still_has_leaves_or_an_instance() {
        let (dev, lab) = (HostId::named("dev"), HostId::named("lab"));
        let mut ws = Workspace::default();
        ws.set_instance(&dev, "r1");
        ws.new_tab_on(shell("/a"), dev.clone());
        ws.new_tab_on(shell("/b"), lab.clone());
        assert!(ws.rename_host(&dev, &lab).unwrap_err().contains("lab"), "lab has a leaf");
        ws.set_instance(&HostId::named("ghost"), "g1");
        assert!(ws.rename_host(&dev, &HostId::named("ghost")).is_err(), "ghost has an instance");
        assert!(ws.rename_host(&dev, &dev).is_ok(), "the same name is a no-op");
        assert_eq!(ws.instances[&dev], "r1");
        assert!(ws.leaves.values().any(|leaf| leaf.host == dev));
    }

    fn folder_session(cwd: &str, last_active_ms: u64, cwd_exists: bool) -> SessionInfo {
        SessionInfo { cwd: cwd.into(), last_active_ms, cwd_exists, ..session_info(cwd, SessionState::Closed) }
    }

    #[test]
    fn remembers_the_newest_folders_of_a_remote_host() {
        let dev = HostId::named("dev");
        let mut sessions: Vec<SessionInfo> =
            (0..22).map(|n| folder_session(&format!("/f{n}"), 100 + n, true)).collect();
        sessions.extend((0..3).map(|n| folder_session("/f0", 1 + n, true)));
        let refs: Vec<&SessionInfo> = sessions.iter().collect();
        let mut ws = Workspace::default();
        assert!(ws.remember_host_folders(&dev, &refs));
        let kept = &ws.host_folders[&dev];
        assert_eq!(kept.len(), HOST_FOLDERS_KEPT);
        assert_eq!((kept[0].path.clone(), kept[0].last_active_ms), (PathBuf::from("/f21"), 121));
        assert!(kept.windows(2).all(|pair| pair[0].last_active_ms >= pair[1].last_active_ms));
        assert!(!ws.remember_host_folders(&dev, &refs), "the same input changes nothing");
    }

    #[test]
    fn newer_times_alone_are_stored_without_reporting_a_change() {
        let dev = HostId::named("dev");
        let mut ws = Workspace::default();
        let first = [folder_session("/a", 5, true), folder_session("/b", 3, true)];
        assert!(ws.remember_host_folders(&dev, &first.iter().collect::<Vec<_>>()));
        let later = [folder_session("/a", 50, true), folder_session("/b", 3, true)];
        assert!(!ws.remember_host_folders(&dev, &later.iter().collect::<Vec<_>>()));
        assert_eq!(ws.host_folders[&dev][0].last_active_ms, 50);
        let reordered = [folder_session("/a", 50, true), folder_session("/b", 60, true)];
        assert!(ws.remember_host_folders(&dev, &reordered.iter().collect::<Vec<_>>()), "the order changed");
    }

    #[test]
    fn a_rename_replaces_a_stale_entry_under_the_new_name() {
        let (dev, box2) = (HostId::named("dev"), HostId::named("box2"));
        let mut ws = Workspace::default();
        let old = [folder_session("/stale", 1, true)];
        ws.remember_host_folders(&box2, &old.iter().collect::<Vec<_>>());
        ws.host_folders.remove(&dev);
        ws.rename_host(&dev, &box2).unwrap();
        assert!(ws.host_folders.is_empty(), "no entry for dev: the stale one under box2 goes too");
    }

    #[test]
    fn a_folder_is_remembered_once_with_its_newest_time() {
        let mut ws = Workspace::default();
        let sessions = [folder_session("/a", 5, true), folder_session("/a", 9, true)];
        let refs: Vec<&SessionInfo> = sessions.iter().collect();
        ws.remember_host_folders(&HostId::named("dev"), &refs);
        assert_eq!(ws.host_folders[&HostId::named("dev")], vec![HostFolder { path: "/a".into(), last_active_ms: 9 }]);
    }

    #[test]
    fn this_machine_is_never_remembered() {
        let sessions = [folder_session("/a", 5, true)];
        let refs: Vec<&SessionInfo> = sessions.iter().collect();
        let mut ws = Workspace::default();
        assert!(!ws.remember_host_folders(&HostId::local(), &refs));
        assert!(ws.host_folders.is_empty());
    }

    #[test]
    fn only_existing_folders_are_remembered() {
        let dev = HostId::named("dev");
        let sessions = [folder_session("/gone", 9, false), folder_session("/here", 5, true)];
        let refs: Vec<&SessionInfo> = sessions.iter().collect();
        let mut ws = Workspace::default();
        assert!(ws.remember_host_folders(&dev, &refs));
        assert_eq!(ws.host_folders[&dev].len(), 1);
        let none: Vec<&SessionInfo> = Vec::new();
        assert!(!ws.remember_host_folders(&dev, &none), "an empty list does not wipe the memory");
        assert_eq!(ws.host_folders[&dev].len(), 1);
    }

    #[test]
    fn host_folders_follow_a_rename_and_go_with_a_removal() {
        let (dev, box2) = (HostId::named("dev"), HostId::named("box2"));
        let sessions = [folder_session("/a", 5, true)];
        let refs: Vec<&SessionInfo> = sessions.iter().collect();
        let mut ws = Workspace::default();
        ws.remember_host_folders(&dev, &refs);
        ws.rename_host(&dev, &box2).unwrap();
        assert!(!ws.host_folders.contains_key(&dev));
        assert_eq!(ws.host_folders[&box2].len(), 1);
        ws.remove_host(&box2);
        assert!(ws.host_folders.is_empty());
    }

    #[test]
    fn create_project_refuses_duplicates_ignoring_case() {
        let mut ws = Workspace::default();
        assert_eq!(ws.create_project("  Billing "), Ok("Billing".into()));
        assert_eq!(ws.create_project("BILLING"), Err(ProjectError::Exists));
        assert_eq!(ws.create_project("  billing"), Err(ProjectError::Exists));
        assert_eq!(ws.create_project("   "), Err(ProjectError::Empty));
        assert_eq!(ws.gantry_projects, vec!["Billing".to_string()]);
    }

    #[test]
    fn create_puts_new_project_first() {
        let mut ws = Workspace::default();
        ws.create_project("A").unwrap();
        ws.create_project("B").unwrap();
        assert_eq!(ws.gantry_projects, vec!["B".to_string(), "A".to_string()]);
    }

    #[test]
    fn rename_updates_leaves_and_session_map() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(shell("/a"));
        ws.leaves.get_mut(&leaf).unwrap().session = Some("s1".into());
        ws.set_leaf_project(leaf, Some("Billing"));
        ws.session_projects.insert("s2".into(), "billing".into());
        assert_eq!(ws.rename_project("billing", " Invoices "), Ok("Invoices".into()));
        assert_eq!(ws.gantry_projects, vec!["Invoices".to_string()]);
        assert_eq!(ws.leaves[&leaf].project.as_deref(), Some("Invoices"));
        assert_eq!(ws.session_projects["s1"], "Invoices");
        assert_eq!(ws.session_projects["s2"], "Invoices");
    }

    #[test]
    fn rename_moves_the_saved_order_key() {
        let mut ws = Workspace::default();
        ws.create_project("Billing").unwrap();
        ws.sidebar_order.projects = vec!["/a".into(), "gantry://billing".into()];
        ws.rename_project("Billing", "Invoices").unwrap();
        assert_eq!(ws.sidebar_order.projects, vec![std::path::PathBuf::from("/a"), "gantry://invoices".into()]);
    }

    #[test]
    fn rename_to_own_name_in_other_case_is_allowed() {
        let mut ws = Workspace::default();
        ws.create_project("billing").unwrap();
        assert_eq!(ws.rename_project("billing", "BILLING"), Ok("BILLING".into()));
        assert_eq!(ws.gantry_projects, vec!["BILLING".to_string()]);
    }

    #[test]
    fn rename_onto_another_project_is_refused() {
        let mut ws = Workspace::default();
        ws.create_project("A").unwrap();
        ws.create_project("B").unwrap();
        assert_eq!(ws.rename_project("A", "b"), Err(ProjectError::Exists));
        assert_eq!(ws.rename_project("A", " "), Err(ProjectError::Empty));
        assert_eq!(ws.gantry_projects, vec!["B".to_string(), "A".to_string()]);
    }

    #[test]
    fn set_leaf_project_creates_missing_project_and_records_session() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(shell("/a"));
        ws.leaves.get_mut(&leaf).unwrap().session = Some("s1".into());
        assert!(ws.set_leaf_project(leaf, Some("  Billing ")));
        assert_eq!(ws.gantry_projects, vec!["Billing".to_string()]);
        assert_eq!(ws.leaves[&leaf].project.as_deref(), Some("Billing"));
        assert_eq!(ws.session_projects["s1"], "Billing");
        // The same name in another case joins the project instead of making a second one.
        assert!(ws.set_leaf_project(leaf, Some("BILLING")));
        assert_eq!(ws.gantry_projects.len(), 1);
        assert_eq!(ws.leaves[&leaf].project.as_deref(), Some("Billing"));
        assert!(ws.set_leaf_project(leaf, None));
        assert_eq!(ws.leaves[&leaf].project, None);
        assert!(ws.session_projects.is_empty());
        assert!(!ws.set_leaf_project(99, Some("x")));
        assert!(!ws.set_leaf_project(leaf, Some("  ")));
    }

    #[test]
    fn leaf_project_falls_back_to_its_sessions_label_while_the_project_exists() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(shell("/a"));
        ws.leaves.get_mut(&leaf).unwrap().session = Some("s1".into());
        assert_eq!(ws.leaf_project(leaf), None);
        ws.gantry_projects.push("Billing".into());
        ws.session_projects.insert("s1".into(), "billing".into());
        assert_eq!(ws.leaf_project(leaf), Some("Billing"));
        ws.leaves.get_mut(&leaf).unwrap().project = Some("Own".into());
        assert_eq!(ws.leaf_project(leaf), Some("Own"));
        ws.leaves.get_mut(&leaf).unwrap().project = None;
        ws.gantry_projects.clear();
        assert_eq!(ws.leaf_project(leaf), None);
    }

    #[test]
    fn set_tab_project_labels_every_leaf() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        assert!(ws.set_tab_project(0, Some("P")));
        assert_eq!(ws.leaves[&a].project.as_deref(), Some("P"));
        assert_eq!(ws.leaves[&b].project.as_deref(), Some("P"));
        assert!(!ws.set_tab_project(5, Some("P")));
    }

    #[test]
    fn session_seen_labels_the_new_session_and_keeps_the_old_one() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(shell("/a"));
        ws.pane_started(leaf, 1, "/a".into());
        let key = PaneKey::local(1);
        ws.session_seen(&key, "old");
        ws.set_leaf_project(leaf, Some("Billing"));
        assert!(ws.session_seen(&key, "new"));
        assert_eq!(ws.session_projects["old"], "Billing");
        assert_eq!(ws.session_projects["new"], "Billing");
    }

    #[test]
    fn layout_without_new_fields_loads_and_resaves_unchanged() {
        let mut ws = Workspace::default();
        ws.new_tab(shell("/a"));
        let json = serde_json::to_string(&ws).unwrap();
        for key in ["gantry_projects", "session_projects", "project"] {
            assert!(!json.contains(key), "{key} must not be written when empty");
        }
        let loaded: Workspace = serde_json::from_str(&json).unwrap();
        assert!(loaded.gantry_projects.is_empty());
        assert_eq!(serde_json::to_string(&loaded).unwrap(), json);
    }

    #[test]
    fn leaf_project_missing_from_list_is_recreated_on_load() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(shell("/a"));
        ws.leaves.get_mut(&leaf).unwrap().project = Some("Billing".into());
        ws.session_projects.insert("old".into(), "Deleted".into());
        let restored = restore(Some(ws), &[], &launch(), true, &HashSet::new()).workspace;
        assert_eq!(restored.gantry_projects, vec!["Billing".to_string()]);
        assert_eq!(restored.leaves[&leaf].project.as_deref(), Some("Billing"));
        assert!(restored.project_exists("Deleted").is_none());
    }

    #[test]
    fn drop_pane_of_split_tab_on_gantry_heading_pulls_it_out_and_labels_it() {
        use gantry_project::Assign;
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        assert!(ws.assign_to_project(&Assign::Leaf(b), Some("Billing")));
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tab_of(a), Some(0));
        assert_eq!(ws.tab_of(b), Some(1));
        assert_eq!(ws.leaves[&b].project.as_deref(), Some("Billing"));
        assert_eq!(ws.leaves[&a].project, None);
        assert!(ws.is_consistent());
    }

    #[test]
    fn drop_tab_heading_labels_every_pane() {
        use gantry_project::Assign;
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        assert!(ws.assign_to_project(&Assign::Tab(a), Some("Billing")));
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.leaves[&a].project.as_deref(), Some("Billing"));
        assert_eq!(ws.leaves[&b].project.as_deref(), Some("Billing"));
    }

    #[test]
    fn drop_on_folder_heading_removes_membership() {
        use gantry_project::Assign;
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        ws.leaves.get_mut(&a).unwrap().session = Some("s".into());
        ws.set_leaf_project(a, Some("Billing"));
        assert!(ws.assign_to_project(&Assign::Leaf(a), None));
        assert_eq!(ws.leaves[&a].project, None);
        assert!(ws.session_projects.is_empty());
        assert_eq!(ws.gantry_projects, vec!["Billing".to_string()], "the project stays");
    }

    #[test]
    fn drop_on_own_project_changes_nothing() {
        use gantry_project::Assign;
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        ws.set_leaf_project(b, Some("Billing"));
        let before = ws.clone();
        assert!(!ws.assign_to_project(&Assign::Leaf(b), Some("BILLING")), "no pull out either");
        assert!(!ws.assign_to_project(&Assign::Leaf(a), None));
        assert_eq!(ws, before);
    }

    #[test]
    fn split_inherits_project_and_host() {
        let mut ws = Workspace::default();
        let a = ws.new_tab_on(shell("/a"), HostId::named("devbox"));
        ws.set_leaf_project(a, Some("Billing"));
        let b = ws.split_on(Axis::Vertical, shell("/b"), HostId::named("devbox")).unwrap();
        assert_eq!(ws.leaves[&b].project.as_deref(), Some("Billing"));
        assert_eq!(ws.leaves[&b].host, HostId::named("devbox"));
        let c = ws.split(Axis::Horizontal, shell("/c")).unwrap();
        assert_eq!(ws.leaves[&c].project.as_deref(), Some("Billing"));
        assert!(ws.leaves[&c].host.is_local(), "the host is the caller's choice, as before");
    }

    #[test]
    fn delete_plan_lists_running_and_dead_leaves_of_the_project_only() {
        let mut ws = Workspace::default();
        let a = ws.new_tab(shell("/a"));
        let b = ws.split(Axis::Vertical, shell("/b")).unwrap();
        let c = ws.split(Axis::Vertical, shell("/c")).unwrap();
        let d = ws.new_tab(shell("/d"));
        for leaf in [a, c, d] {
            ws.pane_started(leaf, leaf + 100, "/x".into());
        }
        ws.set_leaf_project(a, Some("Billing"));
        ws.set_leaf_project(b, Some("billing"));
        ws.set_leaf_project(c, Some("Other"));
        ws.set_leaf_project(d, Some("Other"));
        let plan = ws.delete_plan("BILLING");
        assert_eq!(plan, DeletePlan { running: vec![a], dead: vec![b] });
        // Closing only those leaves keeps the rest of the shared tab.
        for leaf in plan.running.into_iter().chain(plan.dead) {
            ws.close(leaf);
        }
        ws.remove_project("Billing");
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tabs[0].root.leaves(), vec![c]);
        assert_eq!(ws.gantry_projects, vec!["Other".to_string()]);
        assert!(ws.is_consistent());
    }

    #[test]
    fn remove_keeps_closed_session_names() {
        let mut ws = Workspace::default();
        ws.create_project("Billing").unwrap();
        ws.session_projects.insert("old".into(), "Billing".into());
        ws.sidebar_order.projects = vec!["gantry://billing".into(), "/a".into()];
        ws.remove_project("billing");
        assert!(ws.gantry_projects.is_empty());
        assert_eq!(ws.session_projects["old"], "Billing");
        assert_eq!(ws.sidebar_order.projects, vec![std::path::PathBuf::from("/a")]);
    }

    #[test]
    fn resume_recreates_a_deleted_project_fresh() {
        let mut ws = Workspace::default();
        ws.create_project("Other").unwrap();
        ws.session_projects.insert("old".into(), "Billing".into());
        assert_eq!(ws.resume_project_for("old"), Some("Billing".into()));
        assert_eq!(ws.gantry_projects, vec!["Billing".to_string(), "Other".to_string()]);
        assert_eq!(ws.resume_project_for("unlabeled"), None);
    }

    #[test]
    fn resume_joins_an_existing_project_of_that_name_ignoring_case() {
        let mut ws = Workspace::default();
        ws.create_project("Billing").unwrap();
        ws.session_projects.insert("old".into(), "BILLING".into());
        assert_eq!(ws.resume_project_for("old"), Some("Billing".into()));
        assert_eq!(ws.gantry_projects.len(), 1);
    }

    #[test]
    fn clear_keeps_the_leaf_in_its_project_and_labels_both_sessions() {
        let mut ws = Workspace::default();
        let leaf = ws.new_tab(shell("/a"));
        ws.pane_started(leaf, 1, "/a".into());
        let key = PaneKey::local(1);
        ws.session_seen(&key, "old");
        ws.set_leaf_project(leaf, Some("Billing"));
        ws.session_seen(&key, "new");
        assert_eq!(ws.leaves[&leaf].project.as_deref(), Some("Billing"));
        assert_eq!(ws.session_projects["old"], "Billing", "the old one stays labeled for Recents");
        assert_eq!(ws.session_projects["new"], "Billing");
    }

    fn sent(id: &str, sent_ms: u64) -> SentFile {
        SentFile { id: id.into(), path: format!("/r/{id}.md").into(), sent_ms, caption: None, backlog: false }
    }

    fn store_with(session: &str, ids: &[&str]) -> SessionStore {
        let files = ids.iter().zip(1u64..).map(|(id, ms)| sent(id, ms)).collect();
        let mut store = SessionStore::default();
        store.replace(
            &HostId::local(),
            vec![SessionInfo { sent_files: files, ..session_info(session, SessionState::Closed) }],
        );
        store
    }

    /// A Claude leaf running session `session` as pane `pane`, in a new tab.
    fn claude_with(ws: &mut Workspace, pane: PaneId, session: &str) -> NodeId {
        let leaf = ws.new_tab(PaneLaunch::claude("/r".into()));
        ws.pane_started(leaf, pane, "/r".into());
        ws.session_seen(&PaneKey::local(pane), session);
        leaf
    }

    #[test]
    fn open_preview_splits_right_of_the_claude_leaf_and_copies_its_project() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.set_leaf_project(claude, Some("Billing"));
        let other = ws.new_tab(shell("/b"));
        assert_eq!(ws.focused(), Some(other));
        let Some(PreviewPlace::Split { leaf, beside }) = ws.open_preview(claude) else { panic!("expected a split") };
        assert_eq!(beside, claude);
        assert_eq!(ws.tab_of(leaf), ws.tab_of(claude));
        assert_eq!(ws.active, ws.tab_of(claude).unwrap());
        assert_eq!(ws.focused(), Some(leaf));
        let Node::Split { axis, first, second, .. } = &ws.tabs[ws.active].root else { panic!("expected a split tab") };
        assert_eq!(*axis, Axis::Horizontal);
        assert_eq!((first.leaves(), second.leaves()), (vec![claude], vec![leaf]));
        let preview = &ws.leaves[&leaf];
        assert_eq!(preview.project.as_deref(), Some("Billing"));
        assert_eq!(preview.pane, None);
        assert_eq!(preview.session, None);
        assert_eq!(preview.launch, PaneLaunch::preview("/r".into()));
        assert_eq!(
            preview.preview,
            Some(PreviewLeaf {
                follows: Some(claude),
                held: None,
                session: Some("s1".into()),
                active: None,
                linked: Vec::new()
            })
        );
        assert!(ws.is_preview(leaf) && !ws.is_preview(claude));
        assert_eq!(ws.preview_of(claude), Some(leaf));
        assert!(ws.is_consistent());
    }

    #[test]
    fn open_preview_again_focuses_the_same_pane() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        ws.focus(claude);
        assert_eq!(ws.open_preview(claude), Some(PreviewPlace::Existing(leaf)));
        assert_eq!(ws.focused(), Some(leaf));
        assert_eq!(ws.leaves.len(), 2);
    }

    #[test]
    fn open_preview_in_a_full_tab_opens_a_new_tab() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.set_leaf_project(claude, Some("Billing"));
        while ws.can_split() {
            ws.split(Axis::Vertical, shell("/x")).unwrap();
        }
        let tabs = ws.tabs.len();
        let Some(PreviewPlace::NewTab(leaf)) = ws.open_preview(claude) else { panic!("expected a new tab") };
        assert_eq!(ws.tabs.len(), tabs + 1);
        assert_eq!(ws.focused(), Some(leaf));
        assert_eq!(ws.leaves[&leaf].project.as_deref(), Some("Billing"));
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().follows, Some(claude));
        assert!(ws.is_consistent());
    }

    #[test]
    fn open_preview_refuses_ended_and_dev_container_claude_panes() {
        let mut ws = Workspace::default();
        let ended = claude_with(&mut ws, 1, "s1");
        ws.pane_exited(&PaneKey::local(1));
        assert_eq!(ws.open_preview(ended), None);
        let container = ws.new_tab(PaneLaunch::claude("/r".into()).in_container(Some("/r".into())));
        ws.pane_started(container, 2, "/r".into());
        assert_eq!(ws.open_preview(container), None);
        assert!(ws.leaves.values().all(|leaf| leaf.preview.is_none()));
    }

    #[test]
    fn open_preview_refuses_shells_and_previews() {
        let mut ws = Workspace::default();
        let shell_leaf = ws.new_tab(shell("/a"));
        assert_eq!(ws.open_preview(shell_leaf), None);
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        assert_eq!(ws.open_preview(leaf), None);
        assert_eq!(ws.open_preview(999), None);
    }

    #[test]
    fn preview_claude_maps_previews_to_their_claude_leaf() {
        let mut ws = Workspace::default();
        let shell_leaf = ws.new_tab(shell("/a"));
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        assert_eq!(ws.preview_claude(claude), Some(claude));
        assert_eq!(ws.preview_claude(leaf), Some(claude));
        assert_eq!(ws.preview_claude(shell_leaf), None);
        assert_eq!(ws.preview_claude(999), None);
        let store = store_with("s1", &["a"]);
        let file = drop_of(HostId::local(), Some("s1"), "a");
        let held = ws.drop_file(&file, claude, DropZone::Edge(Direction::Right), &store).unwrap();
        assert!(ws.is_holding(held));
        assert_eq!(ws.preview_claude(held), None);
    }

    #[test]
    fn can_open_preview_refuses_ended_and_container_panes() {
        let mut ws = Workspace::default();
        let live = claude_with(&mut ws, 1, "s1");
        assert!(ws.can_open_preview(live));
        let shell_leaf = ws.new_tab(shell("/a"));
        assert!(!ws.can_open_preview(shell_leaf));
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(live) else { panic!() };
        assert!(!ws.can_open_preview(leaf));
        let ended = claude_with(&mut ws, 2, "s2");
        ws.pane_exited(&PaneKey::local(2));
        assert!(!ws.can_open_preview(ended));
        let container = ws.new_tab(PaneLaunch::claude("/r".into()).in_container(Some("/r".into())));
        ws.pane_started(container, 3, "/r".into());
        assert!(!ws.can_open_preview(container));
        assert!(!ws.can_open_preview(999));
    }

    #[test]
    fn preview_of_finds_a_preview_in_another_tab() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        while ws.can_split() {
            ws.split(Axis::Vertical, shell("/x")).unwrap();
        }
        let Some(PreviewPlace::NewTab(leaf)) = ws.open_preview(claude) else { panic!("expected a new tab") };
        assert_ne!(ws.tab_of(leaf), ws.tab_of(claude));
        assert_eq!(ws.preview_of(claude), Some(leaf));
    }

    #[test]
    fn a_new_session_in_the_followed_leaf_empties_the_tabs() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        let store = store_with("s1", &["a", "b"]);
        assert!(ws.set_preview_active(leaf, "a"));
        assert_eq!(ws.preview_files(leaf, &store).len(), 2);
        assert!(ws.session_seen(&PaneKey::local(1), "s2"));
        let view = ws.leaves[&leaf].preview.clone().unwrap();
        assert_eq!((view.session.as_deref(), view.active), (Some("s2"), None));
        assert!(ws.preview_files(leaf, &store).is_empty());
        assert!(ws.preview_active(leaf, &store).is_none());
        // A resume that keeps the id changes nothing.
        ws.set_preview_active(leaf, "x");
        assert!(!ws.session_seen(&PaneKey::local(1), "s2"));
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().active.as_deref(), Some("x"));
    }

    #[test]
    fn the_model_keeps_the_session_when_the_claude_leaf_closes() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        let store = store_with("s1", &["a", "b"]);
        ws.close(claude);
        assert_eq!(ws.preview_session(leaf), Some((&HostId::local(), "s1")));
        let ids: Vec<&str> = ws.preview_files(leaf, &store).iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert!(ws.is_consistent());
    }

    #[test]
    fn remove_hides_the_file_and_moves_the_active_tab() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        let store = store_with("s1", &["a", "b", "c"]);
        let ids = |ws: &Workspace, store: &SessionStore| -> Vec<String> {
            ws.preview_files(leaf, store).iter().map(|f| f.id.clone()).collect()
        };
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "c");
        assert!(!ws.remove_sent(leaf, "c", &store).is_empty());
        assert_eq!(ids(&ws, &store), ["a", "b"]);
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "b");
        assert!(ws.remove_sent(leaf, "c", &store).is_empty(), "already hidden");
        // A resend under a new id lists again.
        let again = store_with("s1", &["a", "b", "c", "d"]);
        assert_eq!(ids(&ws, &again), ["a", "b", "d"]);
        // Removing a tab that is not the active one leaves the active one alone.
        assert!(ws.set_preview_active(leaf, "d"));
        assert!(!ws.remove_sent(leaf, "a", &again).is_empty());
        assert_eq!(ws.preview_active(leaf, &again).unwrap().id, "d");
    }

    #[test]
    fn clear_removes_every_listed_file() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        let store = store_with("s1", &["a", "b"]);
        ws.set_preview_active(leaf, "a");
        assert!(!ws.clear_sent(leaf, &store).is_empty());
        assert!(ws.preview_files(leaf, &store).is_empty());
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().active, None);
        assert_eq!(ws.sent_removed["s1"], BTreeSet::from(["a".to_string(), "b".to_string()]));
        assert!(ws.clear_sent(leaf, &store).is_empty(), "nothing left to clear");
    }

    #[test]
    fn remove_then_reopen_brings_a_file_back_active() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a", "b", "c"]);
        let removed = ws.remove_sent(leaf, "c", &store);
        assert_eq!(removed.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["c"]);
        assert!(ws.reopen_sent(leaf, &removed, &store));
        assert!(ws.sent_removed.get("s1").is_none_or(|ids| ids.is_empty()));
        let ids: Vec<&str> = ws.preview_files(leaf, &store).iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "c");
        assert!(!ws.reopen_sent(leaf, &removed, &store), "nothing left to change");
        assert!(!ws.reopen_sent(999, &removed, &store), "not a preview");
    }

    #[test]
    fn clear_then_reopen_brings_all_back() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a", "b"]);
        let cleared = ws.clear_sent(leaf, &store);
        assert_eq!(cleared.len(), 2);
        assert!(ws.reopen_sent(leaf, &cleared, &store));
        let ids: Vec<&str> = ws.preview_files(leaf, &store).iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "b");
    }

    #[test]
    fn reopen_re_adds_a_linked_tab() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a"]);
        let link = ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        let removed = ws.remove_sent(leaf, &link, &store);
        assert_eq!(removed.len(), 1);
        assert!(ws.reopen_sent(leaf, &removed, &store));
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.len(), 1);
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, link);
        // Already linked: not added twice.
        ws.reopen_sent(leaf, &removed, &store);
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.len(), 1);
    }

    #[test]
    fn reopen_in_refuses_after_the_session_changed() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        let store = store_with("s1", &["a"]);
        let link = ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        let removed = ws.remove_sent(leaf, &link, &store);
        assert_eq!(removed.len(), 1);
        assert!(ws.session_seen(&PaneKey::local(1), "s2"));
        assert!(!ws.reopen_sent_in(leaf, "s1", &removed, &store), "another session now");
        assert!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.is_empty());
        assert!(ws.reopen_sent_in(leaf, "s2", &removed, &store), "the same session still works");
    }

    #[test]
    fn closed_files_are_newest_first_and_skip_links() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a", "b", "c"]);
        assert!(ws.closed_files(leaf, &store).is_empty());
        let link = ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        ws.remove_sent(leaf, &link, &store);
        ws.remove_sent(leaf, "a", &store);
        ws.remove_sent(leaf, "c", &store);
        let ids: Vec<&str> = ws.closed_files(leaf, &store).iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["c", "a"]);
    }

    /// A preview of Claude leaf running session "s1", and its leaf id.
    fn preview_of_s1(ws: &mut Workspace) -> NodeId {
        let claude = claude_with(ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        leaf
    }

    fn ids(ws: &Workspace, leaf: NodeId, store: &SessionStore) -> Vec<String> {
        ws.preview_files(leaf, store).iter().map(|f| f.id.clone()).collect()
    }

    #[test]
    fn a_link_opens_a_tab_once() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a", "b"]);
        let id = ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        assert_eq!(id, "link:/r/x.md");
        assert_eq!(ws.open_link(leaf, Path::new("/r/x.md"), 20, &store), Some(id.clone()));
        let view = ws.leaves[&leaf].preview.as_ref().unwrap();
        assert_eq!(view.linked.len(), 1);
        assert_eq!(view.linked[0].sent_ms, 10);
        assert!(view.linked[0].backlog && view.linked[0].caption.is_none());
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, id);
        // A path equal to a sent file's activates that file, with no linked tab.
        assert_eq!(ws.open_link(leaf, Path::new("/r/a.md"), 30, &store), Some("a".into()));
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.len(), 1);
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "a");
    }

    #[test]
    fn linked_tabs_sort_after_older_files() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let files = vec![sent("a", 1), sent("b", 3)];
        let mut store = SessionStore::default();
        store.replace(
            &HostId::local(),
            vec![SessionInfo { sent_files: files, ..session_info("s1", SessionState::Closed) }],
        );
        ws.open_link(leaf, Path::new("/r/x.md"), 2, &store).unwrap();
        assert_eq!(ids(&ws, leaf, &store), ["a", "link:/r/x.md", "b"]);
    }

    #[test]
    fn removing_a_link_tab_does_not_mark_it_removed() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a", "b"]);
        let id = ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        assert!(!ws.remove_sent(leaf, &id, &store).is_empty());
        assert!(ws.sent_removed.is_empty());
        assert!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.is_empty());
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "b");
        assert!(ws.remove_sent(leaf, &id, &store).is_empty(), "already gone");
    }

    #[test]
    fn linked_tabs_are_capped() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &[]);
        for n in 0..21u64 {
            ws.open_link(leaf, Path::new(&format!("/r/{n}.md")), n, &store).unwrap();
        }
        let linked = &ws.leaves[&leaf].preview.as_ref().unwrap().linked;
        assert_eq!(linked.len(), preview::MAX_LINKED);
        assert_eq!(linked[0].id, "link:/r/1.md");
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "link:/r/20.md");
    }

    #[test]
    fn a_new_session_drops_linked_tabs() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a"]);
        ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        assert!(ws.session_seen(&PaneKey::local(1), "s2"));
        assert!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.is_empty());
    }

    #[test]
    fn clear_drops_linked_tabs() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a"]);
        ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        assert!(!ws.clear_sent(leaf, &store).is_empty());
        assert!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.is_empty());
        assert!(ws.preview_files(leaf, &store).is_empty());
        assert_eq!(ws.sent_removed["s1"], BTreeSet::from(["a".to_string()]));
    }

    #[test]
    fn open_link_refuses_other_leaves() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let store = store_with("s1", &["a"]);
        assert_eq!(ws.open_link(claude, Path::new("/r/x.md"), 1, &store), None);
        assert_eq!(ws.open_link(999, Path::new("/r/x.md"), 1, &store), None);
    }

    #[test]
    fn seen_ids_are_per_session() {
        let mut ws = Workspace::default();
        assert!(ws.mark_seen("s1", "a"));
        assert!(!ws.mark_seen("s1", "a"));
        assert!(ws.is_seen("s1", "a"));
        assert!(!ws.is_seen("s2", "a"));
        assert!(!ws.is_seen("s1", "b"));
    }

    #[test]
    fn watched_sessions_groups_preview_sessions_by_host() {
        let mut ws = Workspace::default();
        let one = claude_with(&mut ws, 1, "s2");
        let two = claude_with(&mut ws, 2, "s1");
        let remote = claude_with(&mut ws, 3, "r1");
        on_host(&mut ws, remote, "devbox");
        for claude in [one, two, remote] {
            ws.open_preview(claude).unwrap();
        }
        // A second preview of the same session on this machine adds nothing.
        let twin = ws.new_tab(PaneLaunch::preview("/r".into()));
        ws.leaves.get_mut(&twin).unwrap().preview = Some(PreviewLeaf {
            follows: Some(one),
            held: None,
            session: Some("s2".into()),
            active: None,
            linked: Vec::new(),
        });
        let watched = ws.watched_sessions();
        assert_eq!(watched[&HostId::local()], ["s1", "s2"]);
        assert_eq!(watched[&HostId::named("devbox")], ["r1"]);
        assert_eq!(watched.len(), 2);
        assert!(Workspace::default().watched_sessions().is_empty());
    }

    #[test]
    fn previews_never_count_as_finished() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let Some(PreviewPlace::Split { leaf, .. }) = ws.open_preview(claude) else { panic!() };
        assert_eq!(ws.finished_leaves(), Vec::<NodeId>::new());
        ws.pane_exited(&PaneKey::local(1));
        assert_eq!(ws.finished_leaves(), vec![claude]);
        assert!(!ws.finished_leaves().contains(&leaf));
    }

    #[test]
    fn running_only_keeps_a_preview_exactly_when_its_claude_leaf_stays() {
        let mut saved = workspace_on("i1");
        let live = claude_with(&mut saved, 1, "s1");
        let Some(PreviewPlace::Split { leaf: live_preview, .. }) = saved.open_preview(live) else { panic!() };
        let dead = claude_with(&mut saved, 2, "s2");
        let Some(PreviewPlace::Split { leaf: dead_preview, .. }) = saved.open_preview(dead) else { panic!() };
        let restored = restore_local(Some(saved), "i1", &[info(1, "claude", 5)], &launch(), false, &HashSet::new());
        let ws = restored.workspace;
        assert_eq!(ws.leaves.keys().copied().collect::<Vec<_>>(), vec![live, live_preview]);
        assert!(!ws.leaves.contains_key(&dead_preview));
        assert!(ws.is_consistent());
        assert_eq!(ws.tabs.len(), 1);
    }

    #[test]
    fn leaf_for_session_never_finds_a_preview() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.open_preview(claude).unwrap();
        assert_eq!(ws.leaf_for_session(&HostId::local(), "s1"), Some(claude));
        ws.close(claude);
        assert_eq!(ws.leaf_for_session(&HostId::local(), "s1"), None);
    }

    fn drop_of(host: HostId, session: Option<&str>, id: &str) -> DropFile {
        DropFile { host, session: session.map(String::from), file: sent(id, 5) }
    }

    fn right() -> DropZone {
        DropZone::Edge(Direction::Right)
    }

    #[test]
    fn a_file_dropped_on_an_edge_makes_a_holding_pane() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.set_leaf_project(claude, Some("Billing"));
        let store = store_with("s1", &["a"]);
        let file = drop_of(HostId::local(), Some("s1"), "a");
        assert_eq!(ws.file_drop_check(&file, claude, right(), &store), DropCheck::Allowed);
        let leaf = ws.drop_file(&file, claude, right(), &store).unwrap();
        assert!(ws.is_holding(leaf) && ws.is_consistent());
        let made = &ws.leaves[&leaf];
        let view = made.preview.as_ref().unwrap();
        assert_eq!((view.follows, view.held.as_ref()), (None, Some(&file.file)));
        assert_eq!((made.session.clone(), view.active.clone(), view.linked.len()), (None, None, 0));
        assert_eq!(made.launch, PaneLaunch::preview("/r".into()));
        assert_eq!(made.project.as_deref(), Some("Billing"));
        assert_eq!(ws.focused(), Some(leaf));
        let Node::Split { first, second, .. } = &ws.tabs[ws.active].root else { panic!("expected a split") };
        assert_eq!((first.leaves(), second.leaves()), (vec![claude], vec![leaf]));
        assert_eq!(ws.preview_files(leaf, &store), vec![&file.file]);
        assert_eq!(ws.preview_active(leaf, &store), Some(&file.file));
    }

    #[test]
    fn open_held_splits_a_holding_pane_right_of_the_clicked_pane() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let file = drop_of(HostId::local(), None, "a");
        let leaf = ws.open_held(&file, claude, &SessionStore::default()).unwrap();
        assert!(ws.is_holding(leaf) && ws.is_consistent());
        assert_eq!(ws.focused(), Some(leaf));
        let Node::Split { first, second, .. } = &ws.tabs[ws.active].root else { panic!("expected a split") };
        assert_eq!((first.leaves(), second.leaves()), (vec![claude], vec![leaf]));
    }

    #[test]
    fn open_held_switches_the_tabs_holding_pane() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let store = SessionStore::default();
        let leaf = ws.open_held(&drop_of(HostId::local(), None, "a"), claude, &store).unwrap();
        ws.focus(claude);
        let other = drop_of(HostId::named("build-box"), None, "b");
        assert_eq!(ws.open_held(&other, claude, &store), Some(leaf));
        assert_eq!(ws.tabs[ws.active].root.leaves().len(), 2);
        assert_eq!(ws.leaves[&leaf].preview.as_ref().unwrap().held.as_ref(), Some(&other.file));
        assert_eq!(ws.leaves[&leaf].host, HostId::named("build-box"));
        assert_eq!(ws.focused(), Some(leaf));
    }

    #[test]
    fn open_held_of_the_held_file_focuses_its_pane() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let store = SessionStore::default();
        let file = drop_of(HostId::local(), None, "a");
        let leaf = ws.open_held(&file, claude, &store).unwrap();
        ws.focus(claude);
        assert_eq!(ws.open_held(&file, claude, &store), Some(leaf));
        assert_eq!(ws.focused(), Some(leaf));
    }

    #[test]
    fn open_held_in_a_full_tab_opens_a_new_tab() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        for _ in 0..3 {
            ws.split(Axis::Vertical, shell("/r")).unwrap();
        }
        ws.focus(claude);
        let file = drop_of(HostId::named("build-box"), None, "a");
        let leaf = ws.open_held(&file, claude, &SessionStore::default()).unwrap();
        assert!(ws.is_holding(leaf) && ws.is_consistent());
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tabs[ws.active].root.leaves(), vec![leaf]);
        assert_eq!(ws.leaves[&leaf].host, HostId::named("build-box"));
    }

    #[test]
    fn a_remote_file_makes_a_pane_on_its_host() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let file = drop_of(HostId::named("build-box"), None, "a");
        let leaf = ws.drop_file(&file, claude, right(), &SessionStore::default()).unwrap();
        assert_eq!(ws.leaves[&leaf].host, HostId::named("build-box"));
    }

    #[test]
    fn edge_drops_in_a_full_tab_are_refused() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.open_preview(claude).unwrap();
        ws.split(Axis::Vertical, shell("/r")).unwrap();
        ws.split(Axis::Vertical, shell("/r")).unwrap();
        assert_eq!(ws.tabs[ws.active].root.leaves().len(), MAX_PANES_PER_TAB);
        let store = SessionStore::default();
        let file = drop_of(HostId::local(), None, "a");
        let before = ws.clone();
        assert_eq!(ws.file_drop_check(&file, claude, right(), &store), DropCheck::Full);
        assert_eq!(ws.drop_file(&file, claude, right(), &store), None);
        assert_eq!(ws, before);
    }

    #[test]
    fn the_middle_switches_only_its_own_following_pane() {
        let mut ws = Workspace::default();
        let leaf = preview_of_s1(&mut ws);
        let store = store_with("s1", &["a", "b"]);
        let mid = DropZone::Center;
        let file = drop_of(HostId::local(), Some("s1"), "a");
        assert_eq!(ws.file_drop_check(&file, leaf, mid, &store), DropCheck::Allowed);
        ws.set_preview_active(leaf, "b");
        assert_eq!(ws.drop_file(&file, leaf, mid, &store), Some(leaf));
        assert_eq!(ws.preview_active(leaf, &store).unwrap().id, "a");
        let other_session = drop_of(HostId::local(), Some("s2"), "a");
        assert_eq!(ws.file_drop_check(&other_session, leaf, mid, &store), DropCheck::Nothing);
        let other_host = drop_of(HostId::named("box"), Some("s1"), "a");
        assert_eq!(ws.file_drop_check(&other_host, leaf, mid, &store), DropCheck::Nothing);
        let unlisted = drop_of(HostId::local(), Some("s1"), "zz");
        assert_eq!(ws.file_drop_check(&unlisted, leaf, mid, &store), DropCheck::Nothing);
        ws.remove_sent(leaf, "a", &store);
        assert_eq!(ws.file_drop_check(&file, leaf, mid, &store), DropCheck::Nothing, "a removed file");
        let claude = ws.leaves[&leaf].preview.as_ref().unwrap().follows.unwrap();
        let sent_to_terminal = drop_of(HostId::local(), Some("s1"), "b");
        assert_eq!(ws.file_drop_check(&sent_to_terminal, claude, mid, &store), DropCheck::Nothing);
        assert_eq!(ws.drop_file(&sent_to_terminal, claude, mid, &store), None);
    }

    #[test]
    fn a_holding_pane_sits_in_the_targets_folder_not_the_files() {
        let mut ws = Workspace::default();
        let target = ws.new_tab(shell("/b"));
        let store = SessionStore::default();
        let mut file = drop_of(HostId::local(), None, "a");
        file.file.path = "/elsewhere/doc.md".into();
        let held = ws.drop_file(&file, target, right(), &store).unwrap();
        assert_eq!(ws.leaves[&held].launch.cwd, PathBuf::from("/b"));
        // Dropping another file on its middle keeps the folder.
        let mut second = drop_of(HostId::local(), None, "b");
        second.file.path = "/other/x.md".into();
        ws.drop_file(&second, held, DropZone::Center, &store).unwrap();
        assert_eq!(ws.leaves[&held].launch.cwd, PathBuf::from("/b"));
    }

    #[test]
    fn a_file_from_another_host_keeps_its_own_folder() {
        let mut ws = Workspace::default();
        let target = ws.new_tab(shell("/b"));
        let store = SessionStore::default();
        let mut file = drop_of(HostId::named("box"), None, "a");
        file.file.path = "/srv/doc.md".into();
        let held = ws.drop_file(&file, target, right(), &store).unwrap();
        assert_eq!(ws.leaves[&held].host, HostId::named("box"));
        assert_eq!(ws.leaves[&held].launch.cwd, PathBuf::from("/srv"));
        // The middle: another host switches the folder, the same host keeps it.
        let mut back = drop_of(HostId::local(), None, "b");
        back.file.path = "/loc/y.md".into();
        ws.drop_file(&back, held, DropZone::Center, &store).unwrap();
        assert_eq!(ws.leaves[&held].launch.cwd, PathBuf::from("/loc"));
        let mut again = drop_of(HostId::local(), None, "c");
        again.file.path = "/other/z.md".into();
        ws.drop_file(&again, held, DropZone::Center, &store).unwrap();
        assert_eq!(ws.leaves[&held].launch.cwd, PathBuf::from("/loc"));
    }

    #[test]
    fn the_middle_of_a_holding_pane_takes_any_file() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let store = SessionStore::default();
        let first = drop_of(HostId::local(), Some("s1"), "a");
        let leaf = ws.drop_file(&first, claude, right(), &store).unwrap();
        let second = drop_of(HostId::named("box"), Some("s9"), "q");
        assert_eq!(ws.file_drop_check(&second, leaf, DropZone::Center, &store), DropCheck::Allowed);
        assert_eq!(ws.drop_file(&second, leaf, DropZone::Center, &store), Some(leaf));
        assert_eq!(ws.leaves[&leaf].host, HostId::named("box"));
        assert_eq!(ws.leaves[&leaf].launch.cwd, PathBuf::from("/r"));
        assert_eq!(ws.preview_active(leaf, &store), Some(&second.file));
        assert_eq!(ws.file_drop_check(&second, leaf, DropZone::Center, &store), DropCheck::Nothing, "already held");
        let same_path_elsewhere = drop_of(HostId::local(), None, "q");
        assert_eq!(ws.file_drop_check(&same_path_elsewhere, leaf, DropZone::Center, &store), DropCheck::Allowed);
    }

    #[test]
    fn drops_outside_the_visible_tab_do_nothing() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.new_tab(shell("/b"));
        let store = SessionStore::default();
        let file = drop_of(HostId::local(), None, "a");
        assert_eq!(ws.file_drop_check(&file, claude, right(), &store), DropCheck::Nothing);
        assert_eq!(ws.file_drop_check(&file, 999, right(), &store), DropCheck::Nothing);
        ws.open_settings();
        let settings_leaf = ws.tabs[ws.active].root.leaves().first().copied().unwrap_or(0);
        assert_eq!(ws.file_drop_check(&file, settings_leaf, right(), &store), DropCheck::Nothing);
    }

    #[test]
    fn holding_panes_outlive_their_session() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let follower = ws.open_preview(claude).map(|p| match p {
            PreviewPlace::Split { leaf, .. } | PreviewPlace::NewTab(leaf) | PreviewPlace::Existing(leaf) => leaf,
        });
        let follower = follower.unwrap();
        let store = SessionStore::default();
        let held = ws.drop_file(&drop_of(HostId::local(), None, "a"), claude, right(), &store).unwrap();
        assert_eq!(ws.preview_of(claude), Some(follower));
        ws.close(claude);
        // The window closes the follower of a closed Claude pane (`preview_of` still names it); the holding pane stays.
        assert_eq!(ws.preview_of(claude), Some(follower));
        ws.close(follower);
        assert_eq!(ws.preview_of(claude), None);
        assert!(ws.leaves.contains_key(&held));
        // A session change in the pane that is gone does nothing to a holding pane.
        ws.session_seen(&PaneKey::local(2), "s3");
        let view = ws.leaves[&held].preview.as_ref().unwrap();
        assert!(view.held.is_some() && view.session.is_none());
    }

    #[test]
    fn holding_panes_ignore_tab_edits() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let store = store_with("s1", &["a"]);
        let leaf = ws.drop_file(&drop_of(HostId::local(), Some("s1"), "a"), claude, right(), &store).unwrap();
        let before = ws.clone();
        assert!(ws.remove_sent(leaf, "a", &store).is_empty());
        assert!(ws.clear_sent(leaf, &store).is_empty());
        assert!(!ws.set_preview_active(leaf, "other"));
        assert_eq!(ws, before);
    }

    #[test]
    fn a_link_in_a_holding_pane_switches_its_file() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let store = SessionStore::default();
        let leaf = ws.drop_file(&drop_of(HostId::local(), None, "a"), claude, right(), &store).unwrap();
        let id = ws.open_link(leaf, Path::new("/r/x.md"), 10, &store).unwrap();
        assert!(id.starts_with("link:"));
        assert_eq!(ws.preview_files(leaf, &store).len(), 1);
        assert_eq!(ws.preview_active(leaf, &store).unwrap().path, PathBuf::from("/r/x.md"));
        assert_eq!(ws.open_link(leaf, Path::new("/r/x.md"), 20, &store), Some(id));
        assert!(ws.leaves[&leaf].preview.as_ref().unwrap().linked.is_empty());
    }

    #[test]
    fn holding_panes_are_not_watched() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.drop_file(&drop_of(HostId::named("box"), Some("s1"), "a"), claude, right(), &SessionStore::default())
            .unwrap();
        assert!(ws.watched_sessions().is_empty());
    }

    #[test]
    fn following_preview_in_view_checks_the_visible_tab() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        ws.open_preview(claude).unwrap();
        let local = HostId::local();
        assert!(ws.following_preview_in_view(&local, "s1"));
        assert!(!ws.following_preview_in_view(&local, "s2"));
        assert!(!ws.following_preview_in_view(&HostId::named("box"), "s1"));
        ws.new_tab(shell("/b"));
        assert!(!ws.following_preview_in_view(&local, "s1"));
        // A holding pane of that file is not a following preview.
        let mut other = Workspace::default();
        let c = claude_with(&mut other, 1, "s1");
        other.drop_file(&drop_of(local.clone(), Some("s1"), "a"), c, right(), &SessionStore::default()).unwrap();
        assert!(!other.following_preview_in_view(&local, "s1"));
    }

    #[test]
    fn running_only_keeps_holding_panes() {
        let mut saved = workspace_on("i1");
        let live = claude_with(&mut saved, 1, "s1");
        let held =
            saved.drop_file(&drop_of(HostId::local(), None, "a"), live, right(), &SessionStore::default()).unwrap();
        let dead = claude_with(&mut saved, 2, "s2");
        let Some(PreviewPlace::Split { leaf: dead_preview, .. }) = saved.open_preview(dead) else { panic!() };
        let restored = restore_local(Some(saved), "i1", &[info(1, "claude", 5)], &launch(), false, &HashSet::new());
        let ws = restored.workspace;
        assert!(ws.leaves.contains_key(&held));
        assert!(!ws.leaves.contains_key(&dead_preview));
        assert!(ws.is_consistent());
    }

    #[test]
    fn bad_follows_are_dropped_on_load() {
        let mut ws = Workspace::default();
        let claude = claude_with(&mut ws, 1, "s1");
        let shell_leaf = ws.new_tab(shell("/b"));
        let file = sent("a", 1);
        let mk = |ws: &mut Workspace, follows, held: Option<SentFile>| {
            let leaf = ws.new_tab(PaneLaunch::preview("/r".into()));
            ws.leaves.get_mut(&leaf).unwrap().preview =
                Some(PreviewLeaf { follows, held, session: None, active: None, linked: Vec::new() });
            leaf
        };
        let missing = mk(&mut ws, Some(999), None);
        let on_shell = mk(&mut ws, Some(shell_leaf), None);
        let neither = mk(&mut ws, None, None);
        let both = mk(&mut ws, Some(claude), Some(file.clone()));
        let on_preview = mk(&mut ws, Some(both), None);
        let fine = mk(&mut ws, None, Some(file));
        ws.normalize_previews();
        for gone in [missing, on_shell, neither, on_preview] {
            assert!(!ws.leaves.contains_key(&gone), "{gone}");
        }
        assert_eq!(ws.leaves[&both].preview.as_ref().unwrap().held, None);
        assert_eq!(ws.leaves[&both].preview.as_ref().unwrap().follows, Some(claude));
        assert!(ws.leaves.contains_key(&fine));
        assert!(ws.is_consistent());
    }
}
