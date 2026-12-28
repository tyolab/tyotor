# Tyotor (working name)

A Terminator-style terminal for running **fleets of named AI coding agents**: Claude Code, Codex,
Gemini, opencode, Kimi, pi, aider or anything else.

![Split view: agents and shells side by side, grouped by workspace and project](docs/screenshots/split-view.png)

More screenshots (a demo deck; the running panes are plain shells standing in for agents):
[tabs view with a side shell](docs/screenshots/tabs-view-side-shell.png) ·
[mission control](docs/screenshots/mission-control.png) ·
[pane menu](docs/screenshots/context-menu.png)

- **Restore everything** after a reboot: every tab, split, cwd, name, Parley handle and *the same
  conversation* (resume by session id), started in staggered order.
- **Names that stick**: name ↔ agent session id ↔ tmux session, exported as `PARLEY_AGENT`.
- **tmux backend**: agents survive GUI restarts; `tyotor attach <name>` over SSH.
- **Better Terminator**: split trees, Terminator keybindings, broadcast typing, groups, drag to swap.
- **Floating command bar**: Parley `/join`, `/say`, `/catchup`… to focused / selected / group / tab / all.
- **Memory-aware**: Tauri (no Electron), small scrollback, no terminal objects for stopped panes,
  hibernate idle agents, RSS per agent.
- **Parley rooms**: see which rooms each agent is in vs. meant to be in; target a whole room.
- **👁 Watch rooms**: nudge an idle agent when its rooms get messages (never interrupts, loop-guarded).
- **Remote control**: `ssh box -t tyotor remote` → supervisor console → jump into any agent (F12 back).
- **Headless restore**: `tyotor restore` brings every agent back under tmux, no GUI needed.
- **Notifications**: agent hooks (`tyotor notify`), OSC 9/777/99 and bell → attention + desktop notification ([setup](docs/NOTIFICATIONS.md)).
- **Shell integration**: prompt marks (Alt+Shift+↑/↓), last exit status.
- **Import a Terminator layout**: tabs and splits exactly as saved; running agents matched by uuid.
- **Command palette** (`Ctrl+Shift+P`), **scrollback search** (`Ctrl+Shift+F`), **search across every conversation** (`Ctrl+Shift+S`, `tyotor search <text>`).
- **Needs-you detection**: agents waiting on a permission prompt / y-n question turn amber ⏳ and notify.
- **Meters**: context % (warns before auto-compact) and ≈$ today per agent; `tyotor usage`.
- **⏰ Scheduled prompts**: cron + time zone per agent (e.g. weekdays 09:45 Sydney), idle-only, copy to group/project.
- **Team templates** (a project's agents, jobs, rooms and schedules, reusable for the next team), **fork a
  conversation** into a sibling agent, **git worktree per agent** with a diff/merge panel.
- **Remote boxes**: palette → *Remote box… (ssh)* shows tmux sessions (or Tyotor agents) of another machine
  as panes over ssh.
- **Output triggers** (regex → highlight / notify / Parley room), **session recording** (`tyotor play`),
  **drop-down quick terminal** (`tyotor --quick` on a global hotkey).
- **Mission control** (`Ctrl+Shift+M`): every agent at a glance, plus Claude's own background jobs.
- **Paste screenshots**: `Ctrl+V` with an image on the clipboard saves it and hands the path to the agent (Claude shows `[Image #1]`).
- **Import** agents already running in Terminator (or anywhere) with their ids and handles.

Docs: [requirements](docs/REQUIREMENTS.md) · [design & architecture](docs/ARCHITECTURE.md) · [roadmap](docs/ROADMAP.md) · [handover](docs/HANDOVER.md)

## Parley (optional)

Rooms, watch and the Join / Say bar use [Parley](https://github.com/tyolab/parley). Tyotor works without it.
On a machine where Parley is not set up, Tyotor offers **Set up Parley** once at first start (later: Settings,
the Rooms view or the command palette). It installs the `parley` command (pipx, uv or pip) and connects the
machine to a gateway with a join code (`parley enroll`). No gateway yet? On a machine that stays on:
`PARLEY_JOIN_CODE=<code> parley serve --host 0.0.0.0 --token <admin secret>`.

## Dev

```bash
npm install
npm run tauri dev          # needs Rust + webkit2gtk-4.1 dev libs on Linux
cd src-tauri && cargo test
```

Windows: launching `tyotor` again opens a window on the current desktop (single instance);
`tyotor --project website` / `tyotor --workspace Work` open or move that window here.

CLI (no GUI): `tyotor list`, `tyotor restore`, `tyotor remote`, `tyotor console`, `tyotor attach <name>`, `tyotor import`.

MIT licensed.
