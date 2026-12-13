# Tyotor — Design & Architecture

Status: MVP code exists (builds, unit tests pass). GUI smoke test still to do. See §9.

## 1. Stack (and why)

| Layer | Choice | Licence | Why |
|---|---|---|---|
| Shell/app | **Tauri 2** (Rust) | MIT/Apache | Uses the OS webview (WebKitGTK); a few MB backend vs ~150 MB+ per Electron app. |
| Terminal emulator | **xterm.js 5** (+fit, web-links) | MIT | VS Code's terminal; mature with agent TUIs (Claude Code/Codex are Ink/ratatui). DOM renderer: no GPU context per pane. |
| PTY | **portable-pty** (WezTerm) | MIT | Cross-platform PTYs (Linux/macOS/Windows ConPTY). |
| Persistence of processes | **tmux** (optional backend) | ISC | Agents outlive the GUI; SSH attach; zero code of ours to keep processes alive. |
| UI code | Vanilla TypeScript, ~1 k lines, no framework | — | Memory + simplicity. Vite only at build time. |

Rejected: Electron (memory), a framework (not needed), a custom daemon (tmux already does this),
forking Terminator (Python/GTK3/VTE, hard to add a floating web-style UI, no agent concepts), and
WezTerm/Kitty plugins (good terminals, but the sidebar/command bar/restore UX would be bolted on).
Prior art worth knowing: Claude Squad (tmux TUI), Conductor/Crystal (agent orchestrators),
tmux-resurrect (layout restore without agent resume).

## 2. Process model

```
Tyotor (Tauri, 1 process + 1 WebKit web process)
 ├─ Rust core
 │   ├─ PtyManager: id → {pty master, writer, child, tmux name}
 │   ├─ reader thread per pane (256 KiB stack) → Tauri Channel<String> (UTF-8-safe chunks)
 │   └─ watcher thread (2 s): process table → which agent runs in which pane, its session id,
 │      status, RSS → event "agent-info"
 └─ WebView UI: sidebar · tabs · split tree of panes · floating command bar · dialogs

backend=pty :  pane pty → $SHELL -lic "<agent cmd>; exec $SHELL -l"
backend=tmux:  pane pty → tmux attach  ⇢  tmux server → session ad-<name> → $SHELL -lic "<agent cmd>…"
```

- `-lic` makes `~/.bashrc` run, so nvm-installed CLIs (`claude`, `codex`…) are on PATH.
- `keepShell`: when the agent exits, the pane drops to a shell instead of vanishing.
- On tmux, Tyotor sets `status off`, `mouse on`, `history-limit 5000` and tags the session with
  `@tyotor_id`. If `ad-<name>` already exists on launch, we **reattach** (mode `reattach`) instead of
  starting a second agent.

## 2b. tmux backend — trade-offs and mitigations

Default, on a dedicated server `tmux -L tyotor -f ~/.config/tyotor/tmux.conf` (generated, rewritten on
start; user additions go in `tmux.local.conf`). Agent sessions are named after the agent, so
`tmux -L tyotor ls` reads like the roster.

| Downside | Mitigation |
|---|---|
| User's `~/.tmux.conf` / prefix (Ctrl+B) would eat agent keys (Claude uses Ctrl+B) | own server + own config, `prefix None` |
| Escape sequences pass through one more layer (truecolor, extended keys like Shift+Enter, OSC 52 clipboard, OSC 8 links, focus, sync output) | `terminal-features …:RGB:extkeys:hyperlinks:clipboard:sync:focus`, `extended-keys on`, `allow-passthrough`, `escape-time 0`; tmux ≥ 3.4 recommended |
| Scrollback/selection belong to tmux (wheel → copy-mode, drag selects in tmux) | `mouse on`; Shift+drag for native xterm selection; `set-clipboard on` (TODO: `@xterm/addon-clipboard` for OSC 52) |
| Agents outlive the GUI, so forgotten agents keep eating RAM | RSS shown everywhere, 💤 hibernate, auto-hibernate, "Stop" vs "Detach view" |
| Two clients (desk + phone) with different sizes | `window-size latest` |
| Not available on Windows | pty backend stays available |
| One more process, slight latency | negligible next to Node agents |

## 2c. Remote control: supervisor console, headless mode, ctl socket

```
tmux -L tyotor
 ├─ supervisor   : sh -c 'while :; do tyotor console; sleep 1; done'   (status line on)
 ├─ trader-asx   : $SHELL -lic "claude --resume … -n trader-asx; exec $SHELL -l"
 └─ …
ssh work3 -t tyotor remote  → attach supervisor → "3⏎" → switch-client to agent → F12/Alt+0 back
```

- `pty::plan()` + `pty::tmux_create()` are shared by the GUI (create detached, then attach a pty client)
  and by headless mode (`restore`, console). One code path builds every command line.
- **ctl socket** `$XDG_RUNTIME_DIR/tyotor-$USER.sock` (0600, one JSON line each way). While the GUI
  runs it owns `state.json`, so the console delegates `to-tmux / restart / hibernate / wake / send / watch /
  restore` to it (the GUI receives them as `ctl` events). Without the GUI, the console acts and writes
  state itself.
- "Move under tmux": the GUI stops the pty agent, sets `session.backend = "tmux"` and starts it again
  (resume). The console waits for `has-session`, then switches in.
- Status in the console comes from scanning agent processes for the `TYOTOR_SESSION` env we inject,
  so it covers both backends.

## 2d. Parley integration (read-only + watch)

- Credentials: Settings, or `~/.config/parley/hook.env` (`PARLEY_GW`, `PARLEY_TOKEN`; box token).
- Every 30 s (15 s while anything is watched): `GET /rooms-all` + `GET /rooms` per handle
  (`X-Parley-Agent`). Read-only for cursors (confirmed by the maintainer). Will move to the batched
  `GET /box/rooms` once Parley ships it (+ `GET /whoami` identity self-check).
- UI: room chips per pane (joined / ⚠ missing / extra, unread counts, stable per-room colour), a Rooms
  sidebar view, and a `→ #room` command-bar target.
- **Watch** (`watchTick`): for each watching, running agent → unread in watched rooms → idle? human not
  typing for 20 s? past `watchMinSec · 2^backoff`? under `watchMaxPerHour`? → type `watchPrompt`.
  Backoff rises while unread messages stay unread; the loop guard pauses the watch and flags the 👁. Planned: tyomq
  per-room nudge subscription for push, keeping polling as the reconcile step.
- Identity (in negotiation): Parley real id `<box>-agent-<slug>` + per-pane badge `#N` + lease. Tyotor
  will check in at launch (name + job, Tyotor authoritative) and export the returned handle.

## 2e. Prior art & licences: what we borrow

Tyotor is MIT. **No code is copied from GPL projects**; we reimplement behaviour.

| Project | Licence | Borrowed (behaviour / ideas) |
|---|---|---|
| Terminator | GPL-2.0 | keybindings, split semantics, groups + broadcast typing, custom-commands → command bar; **layout import** (we parse its saved `[layouts]`: Window/Notebook/HPaned/VPaned/Terminal, `labels`, `ratio`, `uuid`, `directory`, `command`) |
| Kitty | GPL-3.0 | remote-control protocol → our ctl socket / planned JSON API; session files → restore; OSC 99 notifications; keyboard protocol passthrough |
| Ghostty | MIT | OSC 777 notifications, OSC 133 shell integration; libghostty is a candidate future core (native, MIT) |
| WezTerm | MIT | **code reused**: `portable-pty` |
| iTerm2 / VS Code | — | OSC 9 notifications; OSC 133 prompt marks |

Implemented from these:
- **Notifications**: OSC 9 / 777 / 99 + bell in xterm.js, plus `tyotor notify` for agent hooks
  (`TYOTOR_SESSION` → ctl socket; works under tmux). Attention marker, desktop notification
  (`notify-send`/`osascript`, no plugin), turn-finished ⇒ idle. See NOTIFICATIONS.md.
- **Shell integration**: bash shell panes start with `--rcfile ~/.config/tyotor/bash-integration.sh`
  (sources `~/.bashrc`, then emits OSC 133 A/B/C/D). `Alt+Shift+↑/↓` jumps between prompts: xterm
  markers on the pty backend, tmux `previous-prompt`/`next-prompt` on the tmux backend (tmux ≥ 3.4
  consumes OSC 133; a passthrough copy of `D` gives the pane header ✓ / ✗ exit status).
- **Terminator layout import**: Import dialog → "Terminator layouts". Each tab becomes a workspace
  with the same split tree and ratios. Terminals running an agent are matched to live processes by
  `TERMINATOR_UUID` = layout `uuid`, so they come in with session id, handle and args. Other terminals
  become shell panes with their saved `directory` / `command`.

## 3. Data model (`~/.config/tyotor/state.json`)

```ts
AppState {
  workspaces: [{ id, name, layout: LNode }]           // tab = Terminator tab; owns the split tree
  projects:   [{ id, name, workspaceId, isDefault?, cwd, profile?, args?, rooms?, order }]  // one default per workspace
  sessions:   [{ id, name, agent?, profile, workspaceId, projectId, group, cwd, args[],
                 sessionId?, launchedBefore, tmuxName?, job?, rooms[] /*intended*/, autostart, hibernated?,
                 backend? /*per-session override*/, watch?: {on, rooms[], prompt?} }]
  profiles:   [{ id, command, args[], newArgs[], resumeArgs[], resumeLastArgs[] }]
  toolbar:    [{ label, text, ask?, submit, action?, target? }]
  settings:   { backend, tmuxSocket, restoreOnLaunch, staggerMs, scrollback, autoHibernateMin, … }
  ui:         { toolbar position, target, broadcast, sidebar }
}
LNode = {t:"leaf", sid} | {t:"split", dir:"row"|"column", sizes:number[], kids:LNode[]}
```

Saved debounced (400 ms) via a Rust command: write `.tmp`, copy the old file to `.bak`, then rename.
`migrate()` fills new fields so old files keep loading.

## 4. Agent profiles: resume without per-agent code

Templates with `{sid}` `{name}` `{agent}` `{cwd}`. Decision in `build_agent_line`:

1. Known sid, profile can preassign, **no transcript yet** → `newArgs` with the same sid (the agent never
   saved anything; start it under the id we already recorded).
2. Known sid → `resumeArgs`.
3. Unknown sid, but it ran before → `resumeLastArgs` (cwd-scoped "continue"; correct only with one
   agent per directory. Six traders sharing `tyostocks/` show why step 2 matters).
4. Otherwise `newArgs`. If it contains `{sid}`, a UUID is generated **before** launch, so name ↔ id is
   known from second zero.

| Profile | new | resume | continue | sid source |
|---|---|---|---|---|
| claude | `--session-id {sid} -n {name}` | `--resume {sid} -n {name}` | `--continue` | preassigned + `~/.claude/sessions/<pid>.json` |
| pi | `--session-id {sid} -n {name}` | same (create-or-open) | `--continue` | preassigned |
| gemini | `--session-id {sid}` | `--resume {sid}` (⚠ verify) | `--resume latest` | preassigned |
| codex | — | `resume {sid}` | `resume --last` | open `rollout-…-<uuid>.jsonl` fd |
| opencode | — | `--session {sid}` | `--continue` | (TODO: discover) |
| kimi | — | `--session {sid}` | `--continue` | (TODO: discover) |
| aider | — | — | `--restore-chat-history` | n/a |

## 5. Discovery (`discover.rs`), agent-agnostic, cheapest first

1. **Preassigned id** (above).
2. **Claude pid files** `~/.claude/sessions/<pid>.json` → sessionId (follows `/clear`), cwd, title,
   `status` idle/busy.
3. **Open transcript fds**: `/proc/<pid>/fd` of the agent's process tree, matching
   `…/sessions/…<uuid>.jsonl` or `rollout-…-<uuid>.jsonl`.
4. Else fall back to `resumeLastArgs`.

Pane → agent mapping: the pane's root pid (the pty child, or for tmux the `#{pane_pid}` from one
`tmux list-panes -a` call per tick). Then the agent is found as a descendant in a single `/proc`
ppid snapshot. Known agents are recognised by the argv[0]/argv[1] basename (handles `node …/bin/codex`).
Status for agents without a status file comes from output activity (busy if output < 2.5 s ago).

**Import** uses the same code over *all* processes: top-most agent processes only (shim → native
child counted once), plus env (`PARLEY_AGENT`, `TERMINATOR_UUID`), cwd and args with managed flags
stripped. Tested against the live work3 fleet: all 9 Claude agents resolved with exact ids and handles.
Terminator's DBus (`remotinator get_tab`) returned nothing here, so tab mapping uses the handle
(`…-trader#2` → `trader`) and is editable in the dialog.

## 6. UI

- **Tabs** across the top (Terminator) **and** a collapsible **sidebar** (tabs → groups → agents, status
  dot, RSS, multi-select checkboxes). `Ctrl+Shift+B` toggles the sidebar.
- **Split tree** per tab (`layout.ts`): split, remove, reconcile (adds missing / drops stale panes),
  resize, swap, normalize (flattens same-direction nesting). Panes are DOM nodes that are *moved*, never
  recreated, so terminals keep their state when the layout changes.
- **Zoom** renders a single leaf temporarily; the layout isn't modified.
- **Pane header**: status, name, @handle, group, profile · mode (new/resume/reattach…), RSS, 💤, zoom,
  restart/start, menu. Drag the header to swap panes or drop it on a tab.
- **Broadcast**: keystrokes from `term.onData` fan out to the scope's running panes; the focused border
  turns red while broadcasting.
- **Command bar**: floating, draggable, collapsible. Target select, broadcast select, data-driven buttons,
  ✎ free text. Text and `\r` are written separately (120 ms apart), and targets are staggered by 150 ms.
- **Job/rooms after start**: wait until the TUI has drawn and been quiet for 1.5 s, then type.

## 7. Memory budget

| Item | Approach | Rough cost |
|---|---|---|
| App + webview | Tauri/WebKitGTK, no framework | ~80–150 MB total |
| Per running pane | xterm.js buffer at 1,500 lines × ~200 cols | ~1–4 MB |
| Per stopped/hibernated pane | placeholder DOM only, terminal disposed | ~0 |
| Per pane reader thread | 256 KiB stack, 16 KiB buffer | negligible RSS |
| tmux | server + 5,000-line history per session | a few MB |
| **Agents themselves** | **Hibernate / auto-hibernate**, RSS shown so hogs are visible | 300–500 MB each |

Ideas not done yet: suspend xterm rendering for hidden tabs (parse only), or with tmux drop the xterm
of an inactive tab entirely and re-attach on focus (tmux redraws). That's a much bigger saving with
40 panes; measure first.

## 8. Security notes
- The state file holds cwd/args/handles, but no tokens. Parley tokens stay in the agents' own config.
- Broadcast and "all" targets can type into every agent: visible warning, off by default.
- `csp: null` in the MVP: tighten before release.

## 9. Status & next steps

Done since: rename to Tyotor; isolated tmux server; Parley room associations; watch rooms;
supervisor console, headless `restore`/`remote`/`attach`, ctl socket; memory work (lazy terminals,
hibernate, RSS). Headless path tested end to end with a throwaway state and socket.

Done (MVP): Rust core (pty, tmux backend, discovery, import, CLI `list`/`attach`/`import`), 7 unit
tests; TS UI (tabs, split tree, sidebar, command bar, broadcast, keybindings, dialogs, hibernate);
both `cargo build` and `tsc` are clean.

Next:
1. GUI smoke test under Xvfb with a throwaway state + separate tmux socket (Xvfb now installed).
2. Real restore test with 2–3 throwaway Claude/Codex sessions, then a reboot test.
3. Search in scrollback (`@xterm/addon-search`), Terminator `Ctrl+Shift+F`.
4. Lazy terminals for inactive tabs (§7).
5. opencode/kimi sid discovery; verify the gemini resume form.
6. macOS: replace `/proc` with `sysinfo`/`libproc`; signing; Homebrew cask.
7. Parley integration beyond slash commands: show room unread counts per agent via the Parley REST
   API (`/agent/convs`), with click-to-catch-up.
8. Packaging: `.deb`/AppImage via `tauri build`; GitHub Actions; README screenshots; pick the final name.

## 10. Code map
```
src-tauri/src/lib.rs       commands, state load/save, watcher thread, CLI
src-tauri/src/pty.rs       spawn/write/resize/kill, profiles → command line, tmux backend
src-tauri/src/discover.rs  /proc scan, Claude pid files, transcript fds, import, RSS, TYOTOR_SESSION map
src-tauri/src/headless.rs  restore / console / remote / attach without the GUI
src-tauri/src/ctl.rs       local control socket (console → GUI)
src-tauri/src/parley.rs    read-only Parley rooms snapshot
src/main.ts                app state, panes, restore, status, sidebar, tabs, toolbar, dialogs, keys
src/layout.ts              split tree model + renderer with draggable dividers
src/defaults.ts            default profiles, toolbar, settings, migrate()
src/ui.ts                  tiny DOM helpers (h, modal, ask, toast)
```
