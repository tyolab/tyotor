# Tyotor — Requirements

> Name: **Tyotor** (TYO + Terminator). Repo: https://github.com/tyolab/tyotor. Status: draft for review. Owner: Eric (tyolab). Will be open-sourced (MIT).

## 1. Problem

A typical day runs **tens of AI coding-agent sessions at once** (mostly Claude Code, plus Codex, pi and
others). They are spread over **6 workspaces**: today that's a Terminator window with 6 tabs, e.g. one tab
per market for the trading agents. Each agent has a **name** and a **Parley handle**
(`PARLEY_AGENT`, e.g. `work3-agent-trader#2`) that it uses to join rooms in Parley, the agent chat.

Pain points today:

1. **Restarting the machine loses everything.** Every session has to be relaunched by hand, one at a
   time, in the right directory, with the right flags, handle and conversation.
2. **Names don't map to sessions.** Nothing ties "trader-asx" to Claude session `7f007402-…`, so it's
   hard to resume the right conversation under the right name and handle.
3. **Repetitive commands.** `/join <room>`, `/catchup`, `/say …` and "continue" are typed into many
   agents by hand.
4. **Memory.** Tens of agents already use most of the RAM; the terminal must not add much on top.

## 2. Goals

A Terminator-class terminal built for fleets of named agents: **a better Terminator**, not a toy.

### G1. Session restore (must)
- R1.1 One action ("Restore all", or automatically at launch) brings back **every** agent in **every**
  workspace, in the same tab, the same split layout, the same cwd, with the same name, Parley handle,
  CLI args and **the same conversation** (resume by session id).
- R1.2 Restore is **staggered** (configurable) so 40 Node processes don't start in the same instant.
- R1.3 An agent's own session id is **tracked live**. If it changes (e.g. Claude `/clear`), the new
  id is what gets resumed next time.
- R1.4 State is saved continuously and atomically (with a `.bak`), so a crash or power loss loses nothing.
- R1.5 Restoring must **never put two processes on one conversation** (warn when importing agents that
  are still running elsewhere).

### G1b. Hierarchy (must)
**Workspace → Project → Group → Session.**
- R1b.1 A **Workspace** is a tab and owns the split layout. On first run there's one workspace called "Default".
- R1b.2 Every workspace has exactly one **Default project**, which can't be deleted (it can be renamed).
  More **Projects** can be added. Each has a default directory, plus optional default agent profile, args and
  intended rooms, which pre-fill new agents created in it.
- R1b.3 **Groups** live inside a project, and **Sessions** (agents/shells) inside a group (group optional).
- R1b.4 Every level is a target: command bar and broadcast can address group / project / workspace / all.
  Project menu: add agent/shell, restore, hibernate idle, rename, default dir/rooms, move to another
  workspace, delete (its sessions move to Default).
- R1b.5 Imports place agents in projects by working directory (e.g. all traders in `tyostocks/` → project
  "tyostocks"), and the group comes from the Parley handle.
- R1b.6 The sidebar hides the project level when a workspace only has its Default project.
- R1b.8 **Drag & drop**: reorder workspace tabs and sidebar headers; reorder session tabs (tab view);
  drag a project onto a workspace (tab or header) to move it with its agents (no restart); drag an agent
  (sidebar row or pane header) onto a group / project / workspace / another agent to move it there.
  Right-click → "Move to group…" for keyboard users.
- R1b.7 Workspaces, projects and groups fold (▾/▸) in the sidebar. The sidebar scope is **This window** (default
  for pop-outs, e.g. a tyoman window shows only tyoman) or **All** (default for the main window). Folds and
  scope are remembered per window.

### G1d. Tab view (must)
- R1d.1 Per window, toggle between **split view** (the split tree) and **tab view** (one session per tab
  in a second top-bar row: status dot, name, 👁, attention marker; right-click for the session menu).
  ▦/▭ button or `Ctrl+Shift+L`. The split layout is kept while in tab view.
- R1d.2 `Ctrl+Tab` / `Ctrl+Shift+Tab` cycle sessions, `Ctrl+PgUp/PgDn` cycle workspaces, so with the sidebar
  hidden everything is reachable from the top bar.

### G1c. Multiple windows (must)
- R1c.1 Any workspace or project can be opened in **its own OS window** ("⧉ Open in its own window").
  The main window shows everything that isn't popped out.
- R1c.2 Each agent is shown by exactly one window. Popping out or closing a window **moves agents
  without restarting them**: the PTY output is re-routed to the new window and buffered in between.
- R1c.3 Each window's position, size and **virtual desktop** (X11, via xdotool) are remembered and
  restored on the next launch, so e.g. tyostocks reopens on desktop 2.
- R1c.5 **Single instance.** Launching `tyotor` again (menu, launcher, terminal on another desktop)
  doesn't start a second process; the running one opens a window **on the desktop it was launched
  from**: plain → a new empty workspace window (with "Bring a project here…"); `--project NAME` /
  `--workspace NAME` → open (or move here) that window. One process means one state and less memory.
- R1c.4 The sidebar in every window shows the whole hierarchy; clicking an agent in another window
  brings that window forward. State changes sync between windows.

### G2. Naming & identity (must)
- R2.1 Every session has a **display name** and a **Parley handle** (defaults to the name). The handle
  is exported as `PARLEY_AGENT`, plus `TYOTOR_NAME` and `TYOTOR_SESSION`.
- R2.2 Name ↔ agent session id ↔ tmux session is a single persisted record, queryable from the CLI
  (`tyotor list`).
- R2.3 Renaming updates the tmux session name and says when a restart is needed for the agent to pick
  up the new handle.
- R2.4 Optional **job** (role brief), sent **only** when an agent has to start a *new* conversation
  (a resumed agent already knows its job). **Jobs live in Tyotor, and Tyotor overrides Parley**: Parley
  may mirror name and job for display, but Tyotor's values are authoritative (decided 2026-12-13).
- R2.5 **Intended rooms** per agent, kept in Tyotor. Tyotor **never auto-joins**; joining is the agent's
  call or Parley's (decided). There's a manual "Join intended rooms" action.
- R2.6 (pending, with the Parley maintainer) identity is assigned by Parley: at launch Tyotor checks in
  with the real id + name + job and exports the negotiated handle. Handles must be the box or
  `<box>-…`, validated before launch (otherwise Parley silently downgrades them to the box id).

### G3. Agent-agnostic (must)
- R3.1 Not Claude-specific. Claude Code, Codex, Gemini CLI, opencode, Kimi, pi and aider ship as
  profiles, and anything else can be added **as data** (command plus new/resume/continue templates)
  without code changes.
- R3.2 Plain shells are first-class panes too (restored with their cwd).

### G4. tmux support (must) — default backend (decided)
- R4.0 Runs on Tyotor's **own tmux server** (`-L tyotor`) with its own generated config, isolated
  from `~/.tmux.conf` (no prefix key, so Claude's Ctrl+B etc. pass through). Extra lines go in
  `~/.config/tyotor/tmux.local.conf`.
- R4.1 tmux backend (default): each agent lives in a named tmux session (`ad-<name>`). Closing or
  crashing the GUI doesn't kill agents. Reopening reattaches.
- R4.2 Any agent can be reached from any terminal or over SSH: `tyotor attach <name>` or plain `tmux attach`.
- R4.3 Existing (non-Tyotor) tmux sessions can be **adopted**/attached as panes.
- R4.4 Optional dedicated tmux socket (`-L`); the default is the user's own server.
- R4.5 A plain-PTY backend is still available for people who don't want tmux.

### G4b. Remote control / supervisor (must)
- R4b.1 A **supervisor** tmux session runs `tyotor console`, a numbered, phone-friendly menu: tabs →
  agents, with status, 👁 watch, RAM and rooms. Actions: attach, restart, sleep/wake, watch, send text, restore all.
- R4b.2 `ssh box -t tyotor remote` (e.g. from the **Reach** app) lands in the supervisor. Typing a number
  switches into that agent; **F12 / Alt+0** returns to the console (F12 in the console detaches).
- R4b.3 If the chosen agent isn't under tmux (pty backend, or stopped), the console gets it running
  under tmux, **resuming the same conversation**. If the GUI is running it's asked to do this over a local
  socket (the GUI owns state); otherwise the console does it itself.
- R4b.4 `tyotor restore` brings every autostart agent back under tmux **without the GUI** (for a
  login/boot hook), so agents return after a reboot even when nobody is at the desk. The GUI later
  just reattaches.
- R4b.5 Windows are sized to the most recently active client (phone vs desk).

### G5. Terminator parity (must) — "a better Terminator"
- R5.1 Tabs (= workspaces) and arbitrary **split trees** (horizontal/vertical, nested) with draggable
  dividers; the exact layout is persisted.
- R5.2 Terminator keybindings: `Ctrl+Shift+O/E` split, `Ctrl+Shift+W` close, `Ctrl+Shift+T` new tab,
  `Ctrl+PgUp/PgDn` switch tab, `Alt+Arrows` move focus, `Ctrl+Shift+Arrows` resize,
  `Ctrl+Shift+X/Z` zoom, `Ctrl+Shift+N/P` next/prev pane, `Ctrl+Shift+C/V` copy/paste.
- R5.3 **Broadcast typing**: off / group / tab / all (`Alt+O`, `Alt+G`, `Alt+A`), as in Terminator,
  with a clear visual warning while it's on.
- R5.3b **Right-click belongs to the agent**: plain right-click in a terminal goes to the app (Claude Code
  uses it) and copies a selection; Shift (or Alt) + right-click opens Tyotor's pane menu. tmux's own
  right-click menu is disabled; OSC 52 (app / tmux copy) reaches the system clipboard.
- R5.4 Drag a pane onto another pane to swap them, or onto a tab to move it there.
- R5.5 Groups within a tab (Terminator-style grouping), selectable as a unit.

### G6. Floating command bar (must)
- R6.1 Draggable, collapsible bar floating over the terminals.
- R6.2 Buttons are **data** (label, text template, optional prompt, submit-or-not, special actions).
  The defaults are Parley commands (Join, Say, Catch up, Rejoin rooms), plus Continue and Esc.
- R6.3 Each button targets: **focused / selected / group / tab / all**.
- R6.4 Text and Enter are sent separately, so agent TUIs submit instead of treating it as a paste.
- R6.5 Free-text "send to targets".

### G7. Overview & status (should)
- R7.1 Sidebar: tabs → groups → agents, with a status dot (starting / busy / idle / exited / hibernated).
- R7.2 Claude status comes from its own status file; other agents use output activity.
- R7.3 "Needs attention" marker when an agent goes busy → idle while you're looking elsewhere.
- R7.4 Per-agent and total **RSS memory** shown.

### G7b. Parley room associations (must)
- R7b.1 For every agent, show **actual** room membership (read from Parley) next to its **intended**
  rooms, as colour-coded chips: joined (+unread) · intended-but-not-joined ⚠ · joined-but-not-intended.
- R7b.2 A sidebar **Rooms view**: room → deck agents in it, plus the agents meant to be in it but missing.
- R7b.3 The command bar can target **"all deck agents in #room"**.
- R7b.4 Parley access is read-only and never moves an agent's read cursor.

### G7c. Watch rooms (must)
- R7c.1 Per agent, "👁 watch rooms": all of its rooms (following membership) or a chosen subset, with an
  optional custom prompt.
- R7c.2 When a watched room has unread messages and the agent is **idle** and the human hasn't typed in that
  pane for 20 s, Tyotor types a catch-up-and-respond prompt into the agent. Busy agents are never interrupted;
  the nudge waits until they're idle.
- R7c.3 Safety: a minimum interval between nudges, doubling while unread messages go unread, and a **loop guard**
  (default 12 nudges/hour) that pauses the watch so agents can't ping-pong forever.
- R7c.4 Toggle from the pane header, the menu, the command bar (for any target, e.g. a whole room) and the console.
- R7c.5 (planned) Driven by push (Parley's tyomq nudges) instead of polling; avoid double-waking alongside
  Parley's own Stop-hook / `parley notify`.

### G7d. Notifications & shell integration (should)
- R7d.1 Agent "done / needs input" → attention marker + desktop notification, from hooks (`tyotor notify`),
  OSC 9/777/99 or the bell. A turn-finished event marks the agent idle.
- R7d.2 Shell panes: prompt marks (`Alt+Shift+↑/↓` to jump) and last exit status.

### G8. Memory discipline (must)
- R8.1 The GUI stays small: no Electron, no UI framework, no WebGL context per pane.
- R8.2 Stopped or hibernated panes hold **no terminal object** (placeholder only).
- R8.3 Small scrollback by default (xterm 1,500 / tmux 5,000 lines); the real history lives in the
  agents' transcripts.
- R8.4 **Hibernate**: stop an idle agent to free its memory and resume the same conversation later.
  Optional auto-hibernate after N idle minutes (off by default). "Restore all" leaves hibernated agents
  asleep.

### G9. Migration (should)
- R9.1 **Import** running agents (e.g. from Terminator) by reading the live process table: kind, cwd,
  session id, Parley handle, args. Each becomes a deck entry; the tab is guessed from the handle
  (`work3-agent-trader#2` → `trader`) and is editable.

- R9.3 **`tyotor scan --dir D --project P`**: find agent conversations (Claude transcripts, Codex rollouts)
  under a folder, name them (Claude `ai-title` → first prompt), infer Parley handles (exact for live
  processes; otherwise best-first matching on evidence: handles that look like the project, minus
  ones the session received from, weighted by @-mentions; otherwise a new badge on the project's
  identity so it inherits its rooms), fill intended rooms from Parley. Dry run by default; `--apply`
  creates the project (own workspace) and adds them. Idempotent.
- R9.5 **`tyotor scan --all`**: every resumable Claude conversation on the machine (Codex with `--codex`):
  automated runs (`sdk-cli`), sub-agents, temp folders and <3-prompt sessions skipped; each goes to the
  existing project whose folder contains it, else to the **Default** workspace as one project per git
  repository; handles unique across the deck; original permission mode reproduced; `--hibernate`
  imports them asleep (listed + resumable, not started). The Default workspace is always last.
- R9.4 **`tyotor add`**: put one known conversation on the deck (via the running GUI, or headless).
- R9.2 **Import a saved Terminator layout**: tabs and splits as saved, with running agents matched by
  Terminator uuid.

### G10. Open source (must)
- R10.1 MIT licence; reuse permissive OSS (Tauri, xterm.js, portable-pty, tmux).
- R10.2 Linux first (X11/Wayland); macOS next; Windows later (no tmux there).

## 3. Non-goals (for now)
- Being an agent orchestrator or planner (Parley, Conductor, Claude Squad and others cover that).
- Cloud sync of state; multi-machine control (later maybe via Parley).
- Replacing the agents' own UIs: Tyotor hosts their TUIs unchanged.

## 4. Acceptance scenario (the one that matters)
1. 6 tabs (ASX, US, FX, …), ~40 agents with names, handles, rooms, some split with shells.
2. Reboot the machine.
3. Open Tyotor. Within ~40 × stagger seconds every agent is back in its tab and position, on its
   own conversation, with the same `PARLEY_AGENT`. The sidebar shows them going busy → idle.
4. Click "Catch up" → "all": every agent catches up on Parley.
5. Total GUI overhead stays well under the memory of a single agent.

## 5. Decisions log
- 2026-12-13 Name: **Tyotor**.
- 2026-12-13 tmux is the default backend, on its own isolated server.
- 2026-12-13 Rooms: no auto-join. Agents or Parley decide. Tyotor shows the intended-vs-actual association.
- 2026-12-13 Gemini resume form: not a concern.
- 2026-12-13 Jobs and intended rooms live in Tyotor. **Tyotor overrides Parley** for name and job.
- 2026-12-13 Watch rooms is a per-session feature.
- 2026-12-13 Borrow from Terminator/Kitty/Ghostty: notifications, shell integration, Terminator layout import (behaviour only; no GPL code).
- 2026-12-13 Hierarchy: Workspace → (Default) Project → Group → Session.
- 2026-12-13 A separate window per project/workspace, placed on its own virtual desktop.
- 2026-12-13 Reach option 2 (Reach broker supports `tmux -L tyotor`, so every agent is its own Reach session): approved by Eric.

## 6. Open questions
- Q1 Parley identity handshake (checkin → negotiated handle, lease refresh, endpoint on :8890 vs :8790):
  waiting on the Parley maintainer's spec in room `tyotor`.
- Q2 How watch interacts with Parley's Stop-hook delivery / `parley notify` (avoid double wakes).
- Q3 Should `tyotor restore` be installed as a systemd user unit by default?
