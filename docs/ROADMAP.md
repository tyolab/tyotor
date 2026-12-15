# Tyotor — Roadmap (borrowed features)

Status legend: ☐ planned · ◐ in progress · ☑ done

Ideas taken (as behaviour, not code) from terminals (Terminator, WezTerm, Ghostty, Kitty, iTerm2,
Guake), launchers (VS Code, Warp, Raycast), and agent orchestrators (Claude Squad, Conductor,
Crystal, vibe-kanban, ccusage). Ranked by value for a fleet of ~40 agents over ~10 projects.

## Batch 1 — daily navigation & awareness (small, high value)

| # | Feature | From | Design |
|---|---|---|---|
| 1 | ☑ **Command palette** `Ctrl+Shift+P` | VS Code / Warp | Fuzzy list of every agent (name, handle, project, status), workspace, project and action (restore, split, hibernate, watch, view mode…). Enter = jump (focuses the owning window) / run. Works across windows. |
| 3 | ☑ **Scrollback search** `Ctrl+Shift+F` | Terminator / WezTerm | `@xterm/addon-search` (MIT). Small find bar in the pane header: next/prev, case toggle, match highlight. tmux-backed panes: falls back to tmux copy-mode search (`search-backward`). |
| 5 | ☑ **"Needs you" detection** | Claude Squad / Conductor | Watch the visible screen of each running agent for prompts that wait on a human (Claude permission dialogs "Do you want to…", numbered choices, "(y/n)", Codex approval prompts). Status `waiting` (amber ⏳): pane border, sidebar, tab, desktop notification. Cleared when the screen changes. Rule set is data (settings) so other agents can be added. |
| 7 | ☑ **Cost / token / context meters** | ccusage / `/cost` | Rust reads the agent's transcript usage records (Claude `message.usage`, Codex `token_count`) incrementally (tail offset per file). Per agent: tokens today, est. cost today (model price table in settings), context used % of window (last turn's input + cache tokens). Shown in pane header + sidebar tooltip + palette; totals per project. Warn at 80% context. |

Batch 1 notes: palette is `Ctrl+Shift+P` (took Terminator's "previous pane"; use Ctrl+Shift+Tab / Alt+←);
`tyotor usage` prints the meters for every live conversation; prices are an API-equivalent estimate,
per model family, editable as `settings.prices`.

## Batch 2 — routines & overview

| # | Feature | From | Design |
|---|---|---|---|
| 9 | ☑ **Scheduled prompts** | cron / Claude `/loop` | Per agent (or project/group): cron-like schedule + timezone (e.g. 09:45 Australia/Sydney Mon–Fri) + prompt. Delivered like watch-rooms: only when idle, never over a human typing, loop-guarded; missed runs logged, not stacked. Headless too (`tyotor restore` daemon mode) so it works with the GUI closed. |
| 6 | ☑ **Mission control board** | vibe-kanban / Conductor | Full-window grid of cards (one per agent): status (busy/idle/waiting/asleep), last human prompt, last agent line, context %, cost today, unread rooms, project. Filters by workspace/project/status. Click → jump. Same data as a JSON endpoint for Reach's native view. |

| 16 | ☑ **Claude background jobs** (read-only) | Claude Code `--bg` | Listed on mission control and in the palette via `claude agents --json`; *attach* opens `claude attach <id>` in a pane (leaving detaches; the job keeps running). Tyotor never stops/resumes them; `scan` skips their conversations. |

Batch 2 notes: scheduled prompts run in the GUI (each window for its own agents); headless
scheduling (GUI closed) is still open. Windows now share live status every 2 s (mission control and
sidebars see agents in other windows).

## Batch 3 — later

| # | Feature | From | Notes |
|---|---|---|---|
| 2 | ☑ Search across all conversations `Ctrl+Shift+S` | Warp / Raycast | `tyotor search <text>` and an overlay: full text over every Claude/Codex conversation on the machine. Enter jumps to the agent, or adds the conversation to the deck and resumes it. What people and agents said is kept in a small incremental text cache (`~/.cache/tyotor/search`, ~1% of the transcripts) so a search takes tens of ms; "include tool output" reads the transcripts themselves (seconds). |
| 4 | ☑ Drop-down quick terminal (global hotkey) | Guake / Ghostty | `tyotor --quick` (bind it in the desktop's keyboard settings, e.g. XFCE → Keyboard → Application Shortcuts → F12) shows a borderless, always-on-top window across the top 45% of the monitor under the pointer; again while it has the focus hides it. It is a normal workspace named *Quick* (one shell to start with; split it or add agents like any other), terminal only (Ctrl+Shift+B shows its sidebar). Its shell keeps running while hidden. Also starts Tyotor if it isn't running. |
| 8 | ☑ Output triggers (regex → notify / highlight / Parley) | iTerm2 | Palette → *⚡ Output triggers…*. Each rule: regex (per visible line), every project or one, actions *highlight pane* (attention + ⚡ chip in the header, click clears), *desktop notification*, *post to a Parley room* (as the box's `tyotor` identity), cooldown per agent. A line fires once; what is on screen at (re)attach never fires; shells are ignored. Rules are data: `settings.triggers`. GUI only (needs the screen). |
| 10 | ☑ Git worktree per coding agent + diff/merge panel | Claude Squad / Crystal | New agent → tick *Git worktree* (folder must be in a git repo): branch `tyotor/<name>` off the repo's current branch, checked out under `~/.local/share/tyotor/worktrees/<repo>/<name>`; the agent works there. Header chip `⎇ name` → panel: commits ahead/behind, uncommitted files, stat, coloured diff, *Copy diff*, *Merge into <base>* (only when the agent has committed everything and the main checkout is clean and on the base; a conflicting merge is undone), *Remove worktree* (branch kept; git refuses if work is uncommitted). New agents only: a conversation is tied to its folder. |
| 11 | ☑ Team templates ("new market") | Terminator layouts / tmuxinator | Right-click a project → *Save as team template*: its agents with profile, args, group, job, rooms, watch and schedules; the project name becomes `{team}` (text) / `{slug}` (handles, rooms). *New team from template…* (palette or project menu): team name, folder, workspace → a new project with those agents, asleep unless "start now". Names or handles already on the deck block the create. Stored in `state.templates`. |
| 12 | ☑ Fork conversation (`--fork-session`) | Claude Code | Agent menu / palette → *⑂ Fork…*: a sibling agent (same project, group, folder, args, job, rooms; its own handle `<id>-fork`) that starts from the source conversation and goes its own way. Per profile `forkArgs` (Claude: `--resume {fork} --fork-session --session-id {sid}`; Codex: `fork {fork}`). The source is never changed. |
| 13 | ☑ Multi-machine deck (ssh) | — | Palette → *Remote box… (ssh)*: lists the tmux sessions of another machine (one `ssh` call; needs key-based login) and shows the ticked ones as panes (`ssh -t host tmux attach`). A box that runs Tyotor lists its agents by deck name. View and type only: the agent runs there; no status, meters, hibernate or schedules for remote panes. ☐ Later: remote status and commands over Parley / tyoman. |
| 14 | ☑ Session recording (asciinema format) | asciinema | Agent menu / palette → *⏺ Record*: tmux copies everything the pane prints into `tyotor rec`, which writes asciicast v2 files under `~/.local/share/tyotor/recordings/<agent>/<start>.cast` (0600; new file per start and every 100 MB; pruned after `settings.recordKeepDays`, default 14). Recording belongs to the tmux server, so it continues with every window closed and after `tyotor restore`. Replay: `tyotor play <agent>` (`--speed`, `--list`), or `asciinema play`. tmux backend only. |
| 15 | ☑ Image paste into agents, OSC 52 clipboard | Ghostty / Kitty | Ctrl+V with an image on the clipboard → saved to /tmp/tyotor-paste (7-day prune) and its path pasted; Claude Code attaches it as [Image #N]. xclip / wl-paste, no image library. |

## Principles (unchanged)
- Memory first: no per-agent polling loops; one Rust watcher; incremental file reads.
- Never type into an agent that is busy or that a human is typing into.
- Everything works across windows and, where it makes sense, headless.
- Rules and price tables are data (settings), not code.
