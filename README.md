# AgentDeck (working name)

A Terminator-style terminal for running **fleets of named AI coding agents**: Claude Code, Codex,
Gemini, opencode, Kimi, pi, aider or anything else.

- **Restore everything** after a reboot: every tab, split, cwd, name, Parley handle and *the same
  conversation* (resume by session id), started in staggered order.
- **Names that stick**: name ↔ agent session id ↔ tmux session, exported as `PARLEY_AGENT`.
- **tmux backend**: agents survive GUI restarts; `agentdeck attach <name>` over SSH.
- **Better Terminator**: split trees, Terminator keybindings, broadcast typing, groups, drag to swap.
- **Floating command bar**: Parley `/join`, `/say`, `/catchup`… to focused / selected / group / tab / all.
- **Memory-aware**: Tauri (no Electron), small scrollback, no terminal objects for stopped panes,
  hibernate idle agents, RSS per agent.
- **Import** agents already running in Terminator (or anywhere) with their ids and handles.

Docs: [requirements](docs/REQUIREMENTS.md) · [design & architecture](docs/ARCHITECTURE.md)

## Dev

```bash
npm install
npm run tauri dev          # needs Rust + webkit2gtk-4.1 dev libs on Linux
cd src-tauri && cargo test
```

CLI (no GUI): `agentdeck list`, `agentdeck attach <name>`, `agentdeck import`.

MIT licensed.
