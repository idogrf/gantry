# Pause Session Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A pause button on live Gantry Claude rows that stops Claude after a confirm and keeps the pane and row, paused across restarts, until the user resumes it.

**Architecture:** GUI and layout only. A `paused` flag on `Leaf` (layout), the existing `Kill` request to stop the pane, a new `Tone::Paused` for the row / chip / header look, a new `BarState::Paused` for the pane bar. Resume is the existing `rerun_leaf`; the flag clears when a pane starts in the leaf. No protocol or daemon change.

**Tech Stack:** Rust, GPUI (`ui-gpui` only), serde.

**Spec:** `docs/superpowers/specs/2026-12-08-gantry-pause-session-design.md`

## Global Constraints

- Every cargo command that compiles goes through `scripts/cargo` (from this worktree: `scripts/cargo` exists on the branch). Never two at once, never in the background.
- `gpui` only in `ui-gpui`. Colors, radii and fonts from `ui-gpui::theme`; never hard-coded in views.
- Public items get `///` docs. `cargo fmt --all`, `scripts/cargo clippy --workspace --all-targets -- -D warnings`, `scripts/cargo test --workspace` before each commit of a task.
- Claude panes only; no button on shells, preview panes, External sessions, ended / Closed / away rows, compact tiles.
- Dialog copy, verbatim: title `Pause "<session title>"?`; detail `Claude and anything it started will be stopped. Resume it any time from the sidebar.`; warning (Busy or Needs input only) `Claude is working right now. Its current turn will be cut off.`; choices `Cancel`, `Pause session` (focus on Pause session; Esc = Cancel).
- Pane bar copy: title `Paused`, status `Turned off to save memory`, rerun `Resume conversation`, plus Close pane.
- Tooltips: `Pause session`, `Resume session`.
- Commits in this personal repo carry no Claude attribution (no `Co-Authored-By`, no `Claude-Session`).
- Old layouts load unchanged: `paused` is written only when true.

## Review Focus

1. **Pause then Gantry quits before `Exited` arrives** → the leaf was saved `paused` before the kill, so next start shows it Paused and does not resume it. (Task 1 test: `a_paused_leaf_is_not_finished_work_to_resume`, flag saved before kill in Task 3.)
2. **Resume refused** (session runs elsewhere → take over offered, or spawn fails) → stays paused; only a pane actually starting clears it. (Task 1 test: `pane_started_clears_paused`; nothing else clears it.)
3. **Paused leaf on an SSH host that is away** → still the Paused look, not Closed. (Task 2 test: `paused_wins_over_offline`.)
4. **Killing a Busy Claude raises a Finished alert** → `attention::alert` only fires for `Managed` sessions, and a killed one turns Closed; verify in the Task 4 live check that no pop-up/chime/unread mark appears.
5. **"Tabs at start: Running only"** → keeps paused leaves (and a preview following one). (Task 1 test: `running_only_keeps_paused_leaves`.)

---

### Task 1: The paused flag in the layout

**Files:**
- Modify: `crates/app-core/src/workspace.rs` (`Leaf`, `Workspace`, `finished_leaves`, `pane_started`, `restore`)

**Interfaces:**
- Produces: `Leaf.paused: bool`; `Workspace::set_paused(&mut self, leaf: NodeId, paused: bool) -> bool` (true when changed); `Workspace::is_paused(&self, leaf: NodeId) -> bool` (= `paused && pane.is_none()`, so a leaf being stopped still counts as live until it exits).

- [ ] **Step 1: Write the failing tests** in `workspace.rs` `mod tests`:
  - `paused_is_written_only_when_true`: a default leaf serializes without `"paused"`; with `paused = true` the JSON has `"paused":true` and round-trips.
  - `a_paused_leaf_is_not_finished_work_to_resume`: two finished leaves, one `set_paused(.., true)`; `finished_leaves()` lists only the other.
  - `pane_started_clears_paused`: paused finished leaf; `pane_started(leaf, pane, cwd)` → `!leaves[&leaf].paused`, `!is_paused(leaf)`.
  - `is_paused_needs_the_pane_gone`: leaf with `pane: Some(_)` and `paused = true` → `is_paused` false; after `pane_exited` → true.
  - `running_only_keeps_paused_leaves`: `restore(.., restore_layout = false, ..)` with a connected host: a dead paused leaf stays, a dead unpaused one is closed (follow `restore_without_layout_drops_dead_leaves_keeps_live` for setup).
- [ ] **Step 2: Run** `scripts/cargo test -p app-core workspace::tests::paus` → FAIL (no field / method).
- [ ] **Step 3: Implement.** `paused` field after `unread`, with `#[serde(default, skip_serializing_if = "std::ops::Not::not")]` and a doc line. `set_paused` / `is_paused` beside `set_unread` / `is_unread`. `finished_leaves` adds `&& !leaf.paused`. `pane_started` sets `paused = false`. In `restore`'s `!restore_layout` dead filter add `&& !leaf.paused`. Fix every `Leaf { .. }` literal the compiler flags with `paused: false`.
- [ ] **Step 4: Run** `scripts/cargo test -p app-core` → PASS.
- [ ] **Step 5: Commit** `feat: paused flag on layout leaves`.

### Task 2: Paused tone, row actions, dialog and pane bar (pure side)

**Files:**
- Modify: `crates/app-core/src/session_tree.rs` (`Tone`, `PaneEntry`, `entry_row`, `tone_word`, `most_urgent`, `leaf_tone`)
- Modify: `crates/app-core/src/theme_colors.rs` (`default_tone_colors`, `tone_colors`)
- Modify: `crates/app-core/src/menus.rs` (`MenuAction`, new `hover_action`, `row_menu`)
- Modify: `crates/app-core/src/dialogs.rs` (new `pause_session`, `BarState::Paused`, `pane_bar`)

**Interfaces:**
- Consumes: nothing from Task 1 (the GUI fills `PaneEntry.paused` from `Workspace::is_paused`).
- Produces:
  - `Tone::Paused` (doc: "Paused by the user: not running, kept on purpose"). Colors = Closed's (`None` fill, muted ink, Closed's dot) in both presets; no custom fill; `tone_word` = `"Paused"`; not ranked in `most_urgent`.
  - `PaneEntry.paused: bool` ("Paused by the user and not running").
  - `leaf_tone(status, unseen, offline, paused: bool) -> Option<Tone>`: `paused` → `Some(Tone::Paused)` first, then the current rules.
  - `entry_row`: a session or pane entry whose pane is `paused` → `(Tone::Paused, "Paused")`, checked before offline / ended.
  - `MenuAction::Pause(NodeId)`.
  - `menus::hover_action(row: &Row) -> Option<MenuAction>`: `Pause(leaf)` for a live Gantry Claude row (Session: `leaf` is `Some`, state `Managed`, tone neither `Closed` nor `Paused`; Pane: `claude && !ended && !offline && !preview`); `Continue(leaf)` for a row with `Tone::Paused`; `None` otherwise (shells, previews, External, Closed, tabs, headings).
  - `row_menu`: a Session row with `Tone::Paused` gets the accented `Resume conversation` like Closed (the Pane row already does through `ended`).
  - `dialogs::pause_session(title: &str, busy: bool) -> DialogSpec`: copy from Global Constraints; `Layout::Pills`; actions `[Cancel (Secondary), Pause session (Primary, focus)]`; `escape` 0; `warning` set only when `busy`. Answer index 1 = pause.
  - `BarState::Paused`; `pane_bar(&BarState::Paused, _)` → title `Paused`, status `Turned off to save memory`, `BarTone::Neutral`, rerun `Resume conversation`, close true.

- [ ] **Step 1: Write the failing tests:**
  - session_tree: `paused_wins_over_offline` (`leaf_tone(Some(&Busy), Unseen::No, true, true) == Some(Tone::Paused)`; existing `leaf_tone` asserts gain `false`); `a_paused_pane_row_reads_paused` (Pane entry `claude, ended, paused` → `Tone::Paused`, note `"Paused"`); same for a Session entry whose leaf pane is paused and whose session is Closed.
  - theme_colors: `paused_looks_like_closed` (both presets, `tone_colors(.., Tone::Paused) == tone_colors(.., Tone::Closed)`).
  - menus: `hover_action_pauses_only_live_gantry_claude_rows` (Managed Idle session with leaf → `Pause(4)`; Closed → None; External → None; shell Pane → None; preview Pane → None; offline Claude Pane → None; ended Claude Pane → None) and `a_paused_row_hovers_resume` (`Tone::Paused` session row → `Continue(4)`; its `row_menu` has `Resume conversation`).
  - dialogs: `pause_session_copy` (title `Pause "Fix CI"?`, detail exact, `warning == None` when not busy and the exact sentence when busy, labels `["Cancel", "Pause session"]`, focus on index 1, escape 0); `paused_pane_bar` (exact title / status / rerun, `close`).
- [ ] **Step 2: Run** `scripts/cargo test -p app-core` → FAIL to compile on the new names.
- [ ] **Step 3: Implement** per Interfaces. Handle every exhaustive `match` on `Tone` the compiler flags in `app-core` as Closed does.
- [ ] **Step 4: Run** `scripts/cargo test -p app-core` → PASS.
- [ ] **Step 5: Commit** `feat: paused tone, hover action, pause dialog and pane bar`.

### Task 3: The GUI

**Files:**
- Create: `crates/ui-gpui/assets/icons/pause.svg`, `crates/ui-gpui/assets/icons/play.svg` (16x16 viewBox, `currentColor`-free single-color shapes like `close.svg`: two rounded bars; a right-pointing triangle)
- Modify: `crates/ui-gpui/src/assets.rs` (`PAUSE_ICON`, `PLAY_ICON`, embedded like `CLOSE_ICON`)
- Modify: `crates/ui-gpui/src/hover_card.rs` (`Lead::Pause`, `lead(Tone::Paused)`)
- Modify: `crates/ui-gpui/src/sidebar_view.rs` (`close_slot`, `lead_mark`, compact `corner_marks`, row outline)
- Modify: `crates/ui-gpui/src/terminal_view.rs` (`PaneState::Paused`, `paused()`, `has_ended`)
- Modify: `crates/ui-gpui/src/workspace_view/{mod.rs, overlays.rs, sidebar_menus.rs, events.rs, hosts.rs, panes.rs, title_bar.rs, tab_content.rs}`
- Modify: `CHANGELOG.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: Task 1 `set_paused`, `is_paused`; Task 2 `Tone::Paused`, `PaneEntry.paused`, `leaf_tone(.., paused)`, `menus::hover_action`, `MenuAction::Pause`, `dialogs::pause_session`, `BarState::Paused`.
- Produces: `DialogAction::Pause { leaf: NodeId }`; `TerminalView::paused(&mut self, cx)`; `WorkspaceView::show_ended(&mut self, leaf: NodeId, code: Option<u32>, cx)` (calls `paused` when `workspace.is_paused(leaf)`, else `exited(code)`).

- [ ] **Step 1: Terminal view.** `PaneState::Paused` → `Some(BarState::Paused)`; `paused()` mirrors `exited` but sets `Paused`; `has_ended` includes `Paused` (so Ctrl+D and the ended-pane paths work). Replace the three `view.exited(..)` calls (`events.rs` Exited, `mod.rs` startup loop, `hosts.rs`) with `show_ended`.
- [ ] **Step 2: Pause flow.** `MenuAction::Pause(leaf)` in the sidebar menu handler → `confirm_pause(leaf)` in `sidebar_menus.rs`: title from `self.sidebar.read(cx).leaf_title(leaf)`, `busy` = `leaf_status` is `Busy` or `NeedsInput`, open `dialogs::pause_session` with `DialogAction::Pause { leaf }`. Answer (overlays.rs) index 1: needs `entry.key()` and a client; `set_paused(leaf, true)`, `save(cx)`, then `client.kill(key.pane)`.
- [ ] **Step 3: Tones.** `sync_panes` fills `PaneEntry.paused = workspace.is_paused(id)`; `title_bar.rs` and `tab_content.rs` pass `workspace.is_paused(leaf)` to `leaf_tone`. Handle every exhaustive `Tone` match the compiler flags in `ui-gpui` as Closed does.
- [ ] **Step 4: Sidebar.** In `close_slot`, when `menus::hover_action(&self.rows[index])` is `Some`, put a button before the × with the same size, radius and hover-only reveal: `Pause` → `PAUSE_ICON` in the row's ink at the ×'s opacity, tooltip `Pause session`; `Continue` → `PLAY_ICON` in `theme.tokens.accent`, accent hover fill, tooltip `Resume session`. Click emits `SidebarEvent::Menu(action)` and stops propagation, like the ×. Not on compact tiles (`close_slot_shown`). `lead_mark` / hover card: `Lead::Pause` = `PAUSE_ICON` at the ring's size in `colors.dot`; compact `corner_marks` shows it top right like the ring. A `Tone::Paused` row draws a 1 px dashed border (`border_dashed`) in `colors.dot` on its pill.
- [ ] **Step 5: Docs.** CHANGELOG `## [Unreleased]` → `### Added` → `- **Pause a session** - Hover a Claude session in the sidebar and press pause to turn it off and free its memory. It stays in the sidebar and in its tab, marked Paused, and does not start again when Gantry restarts; press play or Resume conversation to continue it.` CLAUDE.md: `Leaf.paused` in the Layout bullet, `Tone::Paused` / `hover_action` / `pause_session` in the module lists.
- [ ] **Step 6: Checks.** `cargo fmt --all`, `scripts/cargo clippy --workspace --all-targets -- -D warnings`, `scripts/cargo test --workspace` → clean.
- [ ] **Step 7: Commit** `feat: pause and resume Claude sessions from the sidebar`.

### Task 4: Live check (headless, isolated)

- [ ] **Step 1:** `scripts/cargo build -p gantry`; run it in the nested headless GNOME shell with a scratch `HOME`, `GANTRY_PROFILE`, `CLAUDE_CONFIG_DIR` and the fake `claude` script (CLAUDE.md > Live check). Never a real Claude, never the user's daemon.
- [ ] **Step 2:** Screenshot each: hover on a live row (pause + ×), the dialog while the fake Claude is busy (amber line) and idle (none), the paused row, hover on it (play + ×), the paused pane's bar, the compact tile.
- [ ] **Step 3:** Quit and start again with `window.resumeSessions` on: the paused leaf stays Paused, the other ended one resumes. Press play: a pane starts with `--resume <id>` and the row is live again. No Finished pop-up, sound or unread mark at any point.
- [ ] **Step 4:** Stop only what the check started. Show the screenshots to the user.
