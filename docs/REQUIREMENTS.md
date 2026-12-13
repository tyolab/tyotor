# AgentDeck — Requirements

> Working name. Status: draft for review. Owner: Eric (tyolab). Will be open-sourced (MIT).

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

### G2. Naming & identity (must)
- R2.1 Every session has a **display name** and a **Parley handle** (defaults to the name). The handle
  is exported as `PARLEY_AGENT`, plus `AGENTDECK_NAME` and `AGENTDECK_SESSION`.
- R2.2 Name ↔ agent session id ↔ tmux session is a single persisted record, queryable from the CLI
  (`agentdeck list`).
- R2.3 Renaming updates the tmux session name and says when a restart is needed for the agent to pick
  up the new handle.
- R2.4 Optional **job** (role brief), sent **only** when an agent has to start a *new* conversation
  (a resumed agent already knows its job).
- R2.5 Optional **rooms** per agent: joined on fresh start, optionally re-joined on every resume, and
  on demand from the command bar.

### G3. Agent-agnostic (must)
- R3.1 Not Claude-specific. Claude Code, Codex, Gemini CLI, opencode, Kimi, pi and aider ship as
  profiles, and anything else can be added **as data** (command plus new/resume/continue templates)
  without code changes.
- R3.2 Plain shells are first-class panes too (restored with their cwd).

### G4. tmux support (must)
- R4.1 tmux backend (default): each agent lives in a named tmux session (`ad-<name>`). Closing or
  crashing the GUI doesn't kill agents. Reopening reattaches.
- R4.2 Any agent can be reached from any terminal or over SSH: `agentdeck attach <name>` or plain `tmux attach`.
- R4.3 Existing (non-AgentDeck) tmux sessions can be **adopted**/attached as panes.
- R4.4 Optional dedicated tmux socket (`-L`); the default is the user's own server.
- R4.5 A plain-PTY backend is still available for people who don't want tmux.

### G5. Terminator parity (must) — "a better Terminator"
- R5.1 Tabs (= workspaces) and arbitrary **split trees** (horizontal/vertical, nested) with draggable
  dividers; the exact layout is persisted.
- R5.2 Terminator keybindings: `Ctrl+Shift+O/E` split, `Ctrl+Shift+W` close, `Ctrl+Shift+T` new tab,
  `Ctrl+PgUp/PgDn` switch tab, `Alt+Arrows` move focus, `Ctrl+Shift+Arrows` resize,
  `Ctrl+Shift+X/Z` zoom, `Ctrl+Shift+N/P` next/prev pane, `Ctrl+Shift+C/V` copy/paste.
- R5.3 **Broadcast typing**: off / group / tab / all (`Alt+O`, `Alt+G`, `Alt+A`), as in Terminator,
  with a clear visual warning while it's on.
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

### G10. Open source (must)
- R10.1 MIT licence; reuse permissive OSS (Tauri, xterm.js, portable-pty, tmux).
- R10.2 Linux first (X11/Wayland); macOS next; Windows later (no tmux there).

## 3. Non-goals (for now)
- Being an agent orchestrator or planner (Parley, Conductor, Claude Squad and others cover that).
- Cloud sync of state; multi-machine control (later maybe via Parley).
- Replacing the agents' own UIs: AgentDeck hosts their TUIs unchanged.

## 4. Acceptance scenario (the one that matters)
1. 6 tabs (ASX, US, FX, …), ~40 agents with names, handles, rooms, some split with shells.
2. Reboot the machine.
3. Open AgentDeck. Within ~40 × stagger seconds every agent is back in its tab and position, on its
   own conversation, with the same `PARLEY_AGENT`. The sidebar shows them going busy → idle.
4. Click "Catch up" → "all": every agent catches up on Parley.
5. Total GUI overhead stays well under the memory of a single agent.

## 5. Open questions for review
- Q1 Name: "AgentDeck" is a placeholder (check for clashes before publishing).
- Q2 Default backend: tmux (survives GUI restarts, SSH attach) or pty (simpler)? Currently tmux.
- Q3 Should rooms be re-joined on every resume by default? Parley membership now survives a reboot,
  so currently it's off.
- Q4 Should broadcast typing exclude the command bar's targets, or share one "target" concept?
- Q5 Gemini resume-by-uuid needs verifying; its `--resume` documents only `latest` / index.
- Q6 Per-agent job/rooms: should they live in the deck, or in a project file (`.agentdeck.toml`) that can
  be committed alongside the repo?
