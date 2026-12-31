# Changelog

User-facing changes to Gantry. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the version follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html) (`0.MINOR.PATCH`).

## [Unreleased]

### Added
- **Copy comments** - Copy all open comments on a previewed file from the comment bar and paste them into any session, such as one in a dev container.
- **Delete one comment from the list** - Each open or resolved comment in the comment bar's list has an × that deletes it, also when its text is no longer in the file.

### Fixed
- **Session status with a new Claude folder** - The first sessions in a Claude config folder that was just created no longer show their status up to 5 seconds late. Needs a daemon restart.

## [0.18.0] - 2026-12-26

**TL;DR** Two new ways to work with files in Gantry:

- **Comment on previews** - Select text in a markdown file Claude shows you, write a comment and send it straight to Claude.
- **Open file paths** - Ctrl+click (Cmd+click on macOS) a file path in a pane to open it beside your session.

Also fixes Hebrew mixed with English in markdown previews. Needs a daemon restart.

### Added
- **Open file paths** - Ctrl+click (Cmd+click on macOS) a file path in a pane, such as `/home/me/project/report.md` or `~/notes.md:12`, to open it in a preview pane beside it. Works for SSH hosts and dev containers too.
  - Types the preview can't show open in their default app, and a folder on this machine opens in the file manager; a short pop-up says so.
  - A path that doesn't exist, or a folder on an SSH host or in a dev container, shows a pop-up saying it can't be opened.
- **Comments on previews** - Select text in a previewed markdown file and comment on it (the chip, or Ctrl+M; Cmd+M on macOS); send a comment to Claude at once, or add several and send them together from the bar at the bottom. Claude gets each comment with its line and resolves it with a note. SSH hosts need the new gantryd. Needs a daemon restart.
  - Comments are highlighted in the text with a marker in the margin; open one to see its state and Claude's note, edit or delete it before it is sent, reopen or delete it once resolved.
  - The bar's count opens a list of the file's comments: a row scrolls to its passage and opens it; Delete all removes the open and resolved ones.
  - A pop-up says when Claude resolved comments, or when a send or change failed.

### Fixed
- **Hebrew in markdown previews** - A line where Hebrew and English or punctuation meet inside one word, such as `("שמרתי", "בדקתי")`, no longer shows its words jumbled together.

## [0.17.0] - 2026-12-17

**TL;DR** Pause a session to free its memory, read PDFs in the preview, mark the session you're working on, and restart a session with Claude in Chrome. Sessions waiting on a background shell now look different, and the sidebar icons are tidier. Needs a daemon restart.

### Added
- **Pause a session** - Hover a Claude session in the sidebar and press pause to turn it off and free its memory. It stays in the sidebar, marked Paused, and does not start again when Gantry restarts; press play or Resume conversation to continue it.
- **PDF in the preview** - PDFs Claude sends now open in the preview pane, with zoom and a page counter.
- **Mark what you're working on** - Double-click a session's row (or use Mark as working on in its right-click menu) to give it a bold title and a border. Double-click again to remove it. The mark stays after a restart.
- **Restart with Chrome** - Right-click a running Claude session and choose Restart with Chrome to continue the same conversation with Claude in Chrome on. It keeps Chrome when resumed and shows a globe icon.

### Changed
- **Waiting on a shell** - A session that finished its turn but still runs a background shell now shows a dim version of the Working color, and Finished waits until the shell is done. SSH hosts need the new gantryd. Needs a daemon restart.
- **Sidebar row icons** - The icons after a session's title are now one row of same-size squares, and the file chip stands out on every row.

### Fixed
- **Close button on sidebar rows** - The × now shows when you hover a row without a config folder badge (with a single Claude config folder, it never appeared). It and the pause button open right after the title, so the icons, file chip and config folder badge on a row no longer move when you point at it, and the badge stays visible.

## [0.16.0] - 2026-11-29

### Added
- **Preview pane** - Claude can show you files. Documents, screenshots and charts it sends open in a pane beside its session: markdown, code and images with zoom, reloaded as they change, on SSH hosts too. A chip and a pop-up tell you when a file arrives, and the Files button in the title bar opens it. Needs Claude Code 2.1.332 or newer. Needs a daemon restart; SSH hosts need the new gantryd.

![The preview pane showing a guide Claude sent, beside its session](https://github.com/idogrf/gantry/raw/v0.16.0/docs/images/preview-pane.png)

## [0.15.0] - 2026-11-22

**TL;DR** Gantry can now install new versions by itself (turn it on in Settings > Window > Updates), and you finish with one click on Restart and update. You can also rename a Claude session from the side panel and change how unread sessions look.

### Added
- **Rename Claude sessions** - Rename… in a running Claude session's right-click menu in the sidebar renames it: Gantry restarts it in its pane with Claude's own `--name`, so the conversation goes on under the new name. Works on SSH hosts too (they need a Claude that knows `--name`).
- **Update from the title bar** - When a new release is out, Download and install fetches it, checks it and installs it; Restart and update then finishes the job. Also in Settings > Window > Updates.
  - Linux: works for installs in `~/.local/bin` (the tarball's `install.sh`); elsewhere (an RPM or any system install) the card says why and keeps Open release page.
  - Mac: replaces `Gantry.app` in place. The first install still needs Open Anyway; a Mac app still on its disk image has to be dragged to Applications first.
  - Settings > Window > Updates > Install updates automatically (off by default) downloads and installs a new release as soon as a check finds one; Restart and update stays your click.
- **Unread color** - Settings > Appearance > Status colors has an Unread row for sessions you marked as unread. Pick any fill, or Transparent to show only the pin.

### Changed
- **Status color picker** - "Custom color…" in a status color's pop-up opens the same color picker as a tab's or project's color, in place of the hex field. Status colors also take an opacity: the picker has an opacity bar, and a see-through color is blended over the sidebar.
- **Alerts stay until you look** - A finished or waiting session stays marked until its pane has been on screen for 2 seconds, so skipping past it with `Ctrl+Tab` no longer marks it as read. Change the delay in Settings > Alerts > Visibility > Mark as read after (0 = at once).

## [0.14.0] - 2026-11-10

### Added
- **Gantry projects** - Make your own projects, independent of any folder, and drag sessions into them.
  - Add one with the new project button beside the sidebar filter. Rename or delete it from the heading.
  - Drag a pane or a split tab onto a project to move it in. Drag it back to its folder, or use "Remove from project", to take it out.
  - "New Claude here" and "New terminal here" on the heading start a session in the project.
  - Closed sessions keep their project in Recent sessions.
- **Sort and filter recent sessions** - The Recent sessions pop-up (`Ctrl+Shift+R`) can sort by recency, name or project, and filter by project, host and config dir.

### Changed
- **Project status at a glance** - The dot on a project heading is now a pill in the color of its most urgent session.

### Fixed
- **Unread marks are kept** - A session you marked as unread is still marked after Gantry restarts.

## [0.13.0] - 2026-11-03

### Added
- **Compact sidebar** - A small tab on the sidebar's edge, halfway down, shown while the pointer is over the sidebar (and `Ctrl+Shift+B`), collapses the sidebar to a thin icon column and expands it again, with a short animation. The compact column still shows every session's status color and the first letter of its title, the project dots, split tabs (their pane count in a box around their panes), the tab colors, the unread, closed and elsewhere marks, the SSH hosts count, Recent sessions and the New Claude / New terminal buttons. Hover a tile for its details.
- **Cmd+Left / Cmd+Right on macOS** - At a shell or Claude prompt, Cmd+Left jumps to the start of the line and Cmd+Right to the end, like in iTerm2.

### Changed
- **Sidebar shortcut** - `Ctrl+Shift+B` no longer hides the sidebar; it switches between the full sidebar and the compact column. "Sidebar at start" in Settings > Window is now Remember / Expanded / Compact (an old "Hidden" counts as Compact).
- **Pane focus on macOS** - Focus left / right / up / down moved from Cmd+arrows to Cmd+Option+arrows, to free Cmd+Left / Right for the line start and end. Linux and Windows are unchanged; a binding you set yourself is kept.
- **New session: host first** - "New Claude session" and "New terminal" ask which machine to use first, connect an SSH host right there, then list only that host's folders. Browse… opens a folder browser on an SSH host, with an Open here button; on this machine it still opens the system folder dialog.

### Fixed
- **Dev container panes** - A Claude pane in a dev container could keep an older, taller size than the pane, so Claude's status line and rule were drawn over the prompt, most often after reopening Gantry. The size is now forwarded to the container again once the session has started. Needs a daemon restart.
- **Sessions moved with /cd** - A session that Claude Code moved to another folder with `/cd` is listed under its new project, and Resume conversation starts it in the new folder (it used to use the folder it started in, loading that folder's CLAUDE.md and memory). Needs a daemon restart.
- **SSH host rows no longer jump** - A host's projects and sessions appear in the sidebar once it has connected, and stay through a dropped connection, retries, a sign-in question or another Gantry taking it over. They are gone when you disconnect or cancel, or when the host turns out unusable (failed, Gantry not installed, update needed); a host that has not connected yet shows none, even while it connects.
- **Disconnecting an SSH host** - The tab on screen no longer stays behind with a Not connected card (Connect / Close) once its host is disconnected, drops or is opened from another Gantry: Gantry shows the tab you were on before, else the first one in the sidebar, else the welcome screen. Gantry also starts on another tab when the last one was on an SSH host. A connect that failed or needs you (sign in, install, update) keeps its tab on screen with the reason.

## [0.12.1] - 2026-10-29

### Fixed
- **Project color on SSH hosts** - A remote project heading's right-click menu now has Color, so its color can be changed like a local project's. It is saved in `projectColors` under `ssh://<host>/<folder>`.
- **Tab switching skips collapsed projects** - Ctrl+Tab, Ctrl+Shift+Tab and Back / Forward no longer land on a tab that a collapsed project heading hides in the sidebar.
- **Dropping files on a pane** - A file dragged in from the file manager reaches the terminal again, instead of being caught by the overlay for moving panes.
- **Claude's status line over the prompt** - A Claude pane could keep a different height than the program inside it thought it had, most often after reopening Gantry with the last prompt card shown, so Claude's status line and rule were drawn on the prompt row. The pane's size now always reaches the program.

## [0.12.0] - 2026-10-26

### Added
- **Collapsible SSH hosts** - Click the SSH hosts heading to fold the card into one line with the number of connected hosts and a status dot. It also folds by itself when the sessions list starts to scroll. This replaces the automatic collapse above four hosts.
- **Tab colors** - Right-click a pane > Tab color to give it its own color, shown next to the project line on its sidebar row, title-bar chip and pane header. It stays with the pane when you move it between tabs.
- **Custom colors** - Tab and project colors can be any color from a color picker. `projectColors` in settings.json also accepts `#rrggbb`.
- **Close button on tabs** - Hover a tab, pane or split tab in the sidebar for a red × that closes it.
- **Reorder tabs** - Drag a tab or a split tab's heading up or down inside its project. The order of projects and tabs is now kept when Gantry restarts.

### Changed
- **Clearer dialogs** - Every pop-up is now a Gantry dialog that says what is running and what each button does. Quit offers Keep sessions running or Stop all and quit. Esc cancels, Tab and the arrow keys move between buttons, and the safe choice has the focus.
- **Process-ended bar** - When a pane's process ends, a slim bar at the bottom of the pane shows the exit status and the buttons, instead of a card in the middle.
- **Resume** - "Continue" is now "Resume" in the menus, the welcome screen and Settings, and "Resume conversation" in the pane bar.
- **Project headings** - The project name sits at the left edge, with the project dot and fold chevron at the right.
- **Split tab names** - A split tab without a name of its own is titled with its first pane's name instead of the project's.
- **Leaner sidebar menus** - Session and pane rows no longer offer New Claude here or New terminal here (use the project heading, or split the tab), and Pin as favorite moved out of the project menu (favorites stay in Settings and the launcher).
- **Selected row** - The selected sidebar row's fill now sits a little inside its selection ring.
- **Notifications on macOS** - Settings > Alerts notes that macOS needs Gantry allowed in System Settings > Notifications.

### Fixed
- **Running only no longer piles up tabs** - With "Tabs at start" set to Running only, finished tabs are now closed for good instead of coming back all at once after switching to Restore. Their conversations stay in recent sessions.
- **Tab switching and SSH hosts** - Ctrl+Tab and Back/Forward no longer stop on tabs of an SSH host that is not connected; they come back once the host connects.
- **Bold in release notes** - The release notes card under the ↑ Update pill shows `**bold**` text in bold instead of the asterisks.

## [0.11.0] - 2026-10-25

### Added
- **Install SSH hosts from a Mac** - The Add SSH host wizard and the ↑ update now upload gantryd from the macOS app too, which ships the Linux binary inside; no more installing it by hand.
- **Guides in Settings** - Settings > Sessions has links (an i in a circle, then the guide's name) to the config dirs and dev containers guides under the Claude config dirs note, and Settings > SSH hosts one to the SSH hosts guide.

### Changed
- **Claude typed into a terminal pane** - A Claude you start in a Gantry terminal pane is now that pane's session: the row shows its status colors and alerts instead of a second "Running outside Gantry" row, and turns back into a plain terminal when Claude exits. Needs a daemon restart.
- **Tighter terminal lines** - The default terminal line height is 1.2 (was 1.3), so the Claude logo no longer splits; a line height you set yourself is kept.

### Fixed
- **Wrapped Claude launchers** - A Claude started through a wrapper (a launcher that starts the real `claude` as a child) is now recognized as the pane's session: it shows its status colors and no longer appears a second time as "Running outside Gantry" (on macOS it was shown as closed). Needs a daemon restart.
- **"No viable candidates found in PATH" on macOS** - Claude panes start again when Gantry is opened from Finder or the Dock and your shell takes a few seconds to start: Gantry now waits up to 20 s for your shell's environment (was 5 s), and if it still can't read it, it adds `~/.local/bin`, Homebrew and the system folders to the PATH. Needs a daemon restart.
- **gantryd on older Linux** - The gantryd that the SSH wizard uploads is now a static build, so it runs on older Linux hosts too (Amazon Linux 2, CentOS 7 and others with an older glibc).

## [0.10.0] - 2026-10-22

### Added
- **Welcome screen** - With no tabs open, Gantry shows what a session is and your recent folders from every host; one click starts Claude in one, or continue a past conversation, or open a terminal.
- **Update remote Gantry** - A connected SSH host that runs an older Gantry than this one shows `↑ <version>` in the SSH hosts list; one click uploads the new `gantryd` and restarts the host's daemon, after asking when sessions are running there.
- **Paste images on SSH hosts and in dev containers** - Ctrl+V with an image on the clipboard now works in a Claude pane on an SSH host or in a dev container, as it does on this machine. Needs a daemon restart; SSH hosts need the new `gantryd`.

### Changed
- **Terminal, not shell** - Buttons, menus and shortcut names say "terminal"; every sidebar row with New Claude here also has New terminal here, and the `>_` button says what it does.
- **One launcher for every host** - The launcher lists your folders from this machine and every SSH host in one list, with the host's name on remote folders; type a path (`~/…`, `/…`, or `devbox:~/…` for a host) to open any folder, even one you never used; New Claude session and the terminal button open it straight away.
  - The Claude config dir is a small badge on the highlighted folder (Tab / Shift+Tab or a click changes it), shown only with two or more config dirs.
- **"One new tab" is now "Running only"** - Same behavior, a name that says it.

### Removed
- **Title-bar +** - Ctrl+Shift+T still opens a new session in the current folder.

### Fixed
- **New tab from an SSH pane** - Ctrl+Shift+T on a pane of an SSH host opens the new session on that host, not on this machine.
- **`gantry -- claude`** - A Claude started from the command line is a tracked session with Continue, like one started in Gantry.
- **Continue that can't continue** - Says why instead of doing nothing.

## [0.9.1] - 2026-10-19

### Fixed
- **Git filters in untrusted repos** - A repo's own git filters (and a signed commit's `gpg.program`) can no longer run a program when Gantry reads its status, diffs or commits. Every filter the repo's own config sets is skipped on every call, and the panel notes that filters are not run in a repo that has them; filters you set up yourself, like git-lfs, still run. Needs a daemon restart.
- **SSH sign-in prompts** - Every sign-in question except the host-key one is now masked, so codes and passwords in other languages (Passwort, Mot de passe, one-time codes) are never shown while typed.

## [0.9.0] - 2026-10-19

First public release.

### Added
- **License notices** - Every download now includes `NOTICE` and `THIRD_PARTY_LICENSES.html`, the license texts of everything Gantry is built from.
- **Checksums** - Each release lists a `SHA256SUMS` file for its downloads.

### Changed
- **macOS install** - The README opens the app with one `xattr` command instead of the long Privacy & Security steps.
- **Empty start** - When there is nothing to restore (the first start, or after every pane was closed), Gantry opens on its empty screen with the New Claude session and New shell buttons, not a shell in the folder it was started from. `gantry --cwd DIR` and `gantry -- program` still open their tab.
- **Sessions outside Gantry on macOS** - On macOS and Windows a Claude running outside Gantry shows as a closed session, not as "running elsewhere", since those systems cannot yet check whether its process still runs. Take over is not offered there. Needs a daemon restart.

## [0.8.0] - 2026-10-19

### Added
- **Animations** - Splitting a pane slides the new pane in, and overlays, menus and cards fade in; Settings > Appearance > Interface turns it off.
- **Drag panes** - Drag panes to rearrange them. Drag a pane by its header (in a split tab), or by its row in the sidebar, onto another pane: the middle swaps the two, an edge splits that pane on that side, and a preview shows what will happen. A tab you drag from the sidebar joins the pane as a new pane (dropped on the middle, the pane it lands on becomes a tab of its own). An edge drop that would make a fifth pane in a tab is refused and the preview turns red. Drag a pane of a split tab into the sidebar to make it a tab of its own. Local and SSH panes can share a tab, and the pane you drop gets focus. Esc, or letting go anywhere else, cancels the drag.
- **Pane scrollbar** - Panes have a scrollbar at their right edge. It shows where the view sits in the pane's scrollback; drag it, or click the track to jump. It turns blue while the view scrolls and greys out when idle. A "Jump to bottom" chip appears when you scroll up, fades out a second and a half after you stop, and scrolls back to the live output in a quarter of a second. Shell panes always have it; for Claude panes it is a switch in Settings > Appearance > Panes (on by default), and it shows something only while Claude runs in its classic renderer (`/tui default`), since in fullscreen mode Claude scrolls inside the app. It is hidden for programs on the alternate screen (vim, less).
- **Tab history** - Back and Forward through the tabs you have visited, like a browser: the mouse side buttons (anywhere in the window, over a terminal pane too) or the new "Previous tab in history" / "Next tab in history" shortcuts (`Ctrl+Shift+PageUp` / `Ctrl+Shift+PageDown`, `Cmd+[` / `Cmd+]` on macOS, rebindable in Settings > Shortcuts). Showing a tab any other way drops the forward history; tabs you closed are skipped. The history is not saved between runs.
- **Git view** - Every session whose folder is in a git repo shows a branch chip (branch, a dot and the number of changed files, ahead/behind) in the title bar and in the header of each pane of a split tab, with a card on hover. Gantry only reads: it never stages, commits or switches branches. Needs a daemon restart.
  - Click the chip, or press `Ctrl+Shift+G` (`Cmd+Shift+G` on macOS, rebindable), to slide in a panel with the branch, the changed files (+/- counts) and the commits of the branch (those it has beyond the default branch; the latest ones on the default branch itself). An × closes the panel.
  - Click a commit to see its message and the files it changed, and a file to see its diff on a page of its own (a red × closes it). The diff marks changed words, has line numbers, scrollbars like the panes' and sideways scrolling for long lines, a "Show anyway" button for very large files, and shows Hebrew or Arabic lines in display order when right-to-left display is on. Select rows with a click (Shift extends) and copy them with `Ctrl+C`.
  - A repo where git fails shows a red "git error" chip with git's message, and a broken filter (such as nbstripout pointing at a missing python) is skipped so the view still works.
  - It works on this machine and on SSH hosts (they need the updated `gantryd`). It asks git every 5 seconds while Claude is busy in the repo or the panel is open, and once a minute otherwise.

### Fixed
- **Window size** - Gantry opens at the size (and maximized state) the window had when you closed it, instead of always 1000×700. The position is left to the window manager.
- **SSH sessions** - Sessions on SSH hosts no longer show a Claude config dir badge (they always run the remote's own `claude`); before, a pane could show this machine's default dir.

## [0.7.1] - 2026-10-16

### Changed
- The last prompt card's settings (show, text size, background) moved from Settings > Window to Settings > Appearance > Panes. In `settings.json` they are now `lastPrompt.enabled`, `lastPrompt.size` and `lastPrompt.color` instead of `window.lastPrompt`, `window.lastPromptSize` and `window.lastPromptColor`; values saved under the old keys are not carried over.

## [0.7.0] - 2026-10-16

### Added
- Gantry checks GitHub once a day for a newer release. A newer one shows as `↑ Update to x.y.z` in the title bar, with its release notes and an Open release page button; Settings > Window > Updates turns the check off and has a Check now button that asks right away and says what it found.

### Fixed
- Copying inside Claude or a shell running in a dev container or on an SSH host now reaches this machine's clipboard. Programs there copy with the terminal's clipboard escape sequence (OSC 52), which Gantry ignored.

## [0.6.2] - 2026-10-12

### Fixed
- After the daemon restarted, sessions of a Claude folder other than the daemon's own came back with "Session ID … is already in use" instead of resuming. Resuming now waits until the daemon has read every configured Claude folder. Needs a daemon restart.

## [0.6.1] - 2026-10-12

### Changed
- A listed SSH host that is not connected no longer shows its panes or sessions in the sidebar (only what is live is listed); they come back when the host connects. A host that is connecting or reconnecting keeps its rows.

## [0.6.0] - 2026-10-12

### Added
- SSH hosts can have a port: a Port field in the Add SSH host wizard (under Advanced) and in Settings > SSH hosts. Empty uses what ssh and `~/.ssh/config` say.
- An SSH hosts block in the sidebar, above Recent sessions: a card with every configured host and its state (green dot = connected). Click a host that is not connected to connect it (or to open Install or Update when it needs one); "Add SSH host…" sits at its end, so it is there even before any host exists. The × on a connected host asks Detach (leave its sessions running) or Close all sessions (ends them and stops the host's Gantry) when sessions run there, stops an idle host's Gantry at once, and cancels a connection that is still starting. With more than 4 hosts the card starts collapsed to its heading and the connected hosts; click the heading to expand it.

### Changed
- The Add SSH host wizard now installs `gantryd`, Gantry without its window, instead of the full app: it is smaller, uploads faster and needs no system libraries on the host. New hosts default to `~/.local/bin/gantryd`; hosts you added before keep their own command (an Update there replaces that file with `gantryd`). `install.sh` and the RPM install `gantryd` beside `gantry`.
- When Gantry is installed on a host but cannot start for missing system libraries, the wizard now lists every missing library at once with one install command, instead of one library per try.

## [0.5.0] - 2026-10-08

### Added
- SSH hosts have a sign-in method: Automatic, Password (only a password, keys are not tried) or SSH key (no password). Pick it in the Add SSH host wizard or from the host's row in Settings > SSH hosts. A server that hangs up after too many failed tries now says so and points at this setting.

### Fixed
- SSH hosts that need a password: the sign-in dialog now appears. Real ssh calls the helper with just the prompt, which Gantry did not recognise, so ssh gave up with "Permission denied" and no question.
- A host where Gantry is installed but cannot start because a system library is missing (for example `libasound2` or `libxkbcommon-x11-0`) now says which library and package, instead of "A command was not found on the host".

## [0.4.0] - 2026-10-08

### Added
- SSH hosts: list remote machines in `sshHosts` in settings.json (name and ssh target); the New buttons then offer Local and the hosts, connect on first use with sign-in dialogs, and reconnect by themselves. Gantry can be installed on the remote from the app (see the SSH host wizard below). A connecting host can be cancelled, a host taken over by another Gantry says so instead of reconnecting, and Stop all sessions on quit only stops this machine's sessions. The remote needs lingering (`loginctl enable-linger`) to keep sessions after the last ssh session ends.
- Add SSH host wizard: pick a host from your ssh config or type one, and Gantry installs itself there (Linux x86_64 hosts, from a Linux x86_64 Gantry), checks it, offers to turn on lingering, then saves and connects the host. The upload checks its size (and hash) before it replaces anything, so a dropped connection never leaves a broken Gantry; if turning lingering on fails the wizard shows the command to run and lets you save anyway.
- Update and restart for remote hosts, and Install on a host without Gantry, from the host's card.
- Settings > SSH hosts: see each host's state, rename it, edit its target, remove it, or add one.
- Launcher host chip with remote folders and path completion: pick an SSH host in Ctrl+Shift+O, see its open folders, favorites and recent folders, and type a path that completes from the host.
- Remote sessions in recent sessions and conversation search; hosts that are not connected get a line with a Connect button.
- Take over works on SSH hosts.

### Changed
- Remote sessions no longer offer menu actions that only work on this machine (open folder, VS Code, project color, Claude config dir choice; pinning a remote project heading as a favorite works and is saved as `ssh://<host>/<folder>`).
- Needs a daemon restart (protocol 8, also needed on every SSH host): new panes starting in `~` now open in the home folder.

## [0.3.0] - 2026-10-07

### Added
- Settings shows which version of Gantry is running, at the bottom of its menu.
- When a newer Gantry is installed while it is open, the title bar offers to restart into it; your sessions resume after the restart.
- `gantry --version`.

### Changed
- Rows marked as unread now look different from Done rows: a quieter green fill and a pin before the title, also on the title-bar chip and the pane header, and "Unread" in the hover card.

Needs a daemon restart (the daemon now reports its version).

## [0.2.0] - 2026-10-05

First versioned state: everything built up to this point.
