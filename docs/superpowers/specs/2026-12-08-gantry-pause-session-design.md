# Pause a Claude session

## Why
Some sessions are work to come back to "at some point". They should stay in the sidebar as a reminder without their
Claude process holding memory and CPU in the meantime.

## Goals
- A pause button on a live Gantry Claude row, shown on hover just left of the red ×.
- Pausing always asks first, then stops Claude and everything it started; the pane and its row stay where they are.
- A paused session stays paused across Gantry restarts until the user resumes it.
- Resume continues the same conversation (`claude --resume <id>`).

## Non-goals
- Shell panes (nothing to resume), sessions running outside Gantry, ended or away panes: no pause button.
- Freezing the process (SIGSTOP): it frees CPU but not memory, and can break Claude's API connection mid-turn.
- A separate "Paused" list: paused sessions stay in their tab and project.

## Anti-goals
- A paused session that starts again by itself (startup resume, "Tabs at start: Running only" pruning it away).
- Stopping a session without the confirm.

## Approaches
1. **GUI-only `paused` flag on the leaf** (picked). Pause = the existing `Kill` request (it already stops dev
   container processes too); the leaf ends as any pane does and carries `paused` in the layout. Startup resume and
   Running only skip it; Resume runs the existing `rerun_leaf` and clears it. No protocol or daemon change, so no
   daemon restart; works the same on SSH hosts.
2. SIGSTOP the process: rejected, keeps the memory.
3. Move paused sessions out of their tabs into their own list: rejected, the user wants them in place.

## Design (as decided, see the mock)
- **Hover (row):** a live Gantry Claude row (`RowKind::Session` with a leaf, or a `RowKind::Pane` that runs Claude)
  shows a pause button left of the ×, same size and hover look as the ×, tooltip "Pause session". Not on compact tiles
  (follows `close_slot_shown`).
- **Confirm:** a `dialog_view` dialog, every time, built by `app-core::dialogs::pause_session(title, busy)`:
  - title `Pause "<session title>"?`
  - body `Claude and anything it started will be stopped. Resume it any time from the sidebar.`
  - an amber note `Claude is working right now. Its current turn will be cut off.` only while the session is Busy or
    Needs input
  - Cancel / Pause session; focus on Pause session (Enter confirms, Esc cancels).
- **On confirm:** set `Leaf.paused = true`, save the layout, send `Kill` for the pane. The `Exited` handling stays as is.
- **Layout:** `Leaf.paused: bool`, `#[serde(default, skip_serializing_if = "is_false")]` like `unread`; old layouts
  load unchanged.
- **Startup:** `resume_finished` (and the `--resume-sessions` restart) skips paused leaves; "Tabs at start: Running
  only" keeps them.
- **Paused row:** no status fill, muted text, a dashed outline and a pause mark where the Closed ring would be; keeps
  its place in its project. On hover the pause button becomes Resume (▶, accent), tooltip "Resume session"; × still
  closes the pane for good. Compact tile: the pause mark in the top-right corner, like the Closed ring.
- **Paused pane:** stays in its tab and place (still counts toward the 4-pane limit); the old output stays visible;
  the ended-pane bar (`dialogs::pane_bar`) reads title `Paused`, status `Turned off to save memory`, buttons Resume
  conversation and Close pane.
- **Resume** (row ▶, the bar's button, or any existing path that reruns the leaf): clears `paused`, then the usual
  `rerun_leaf` (which also handles "runs elsewhere" / take over).
- **Alerts:** the stop must not raise a Finished alert or an unread mark.

## Left to the builder
- Where exactly `paused` is cleared if the rerun is refused (e.g. the session runs elsewhere): keep it paused until a
  pane actually starts.
- Title-bar chip and pane header for a paused leaf: same muted look as the row.
- CHANGELOG line under `## [Unreleased]` (Added).
