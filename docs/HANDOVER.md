# Tyotor: handover

Written 2026-12-15 for the agent taking over. Read this first, then `REQUIREMENTS.md`
(what and why, plus the decisions log), `ARCHITECTURE.md` (how) and `ROADMAP.md` (feature batches).

## 1. What Tyotor is, and who for

A Terminator-style terminal for **fleets of named AI coding agents** (Claude Code, Codex, pi, …),
written for Eric (tyolab). It is open source (MIT): https://github.com/tyolab/tyotor. Eric runs about 40
agents across about 9 workspaces on **work3** (Ubuntu 24.04, **XFCE, X11**). Hierarchy:
**Workspace → Project → Group → Session.** Agents run inside **tmux on a dedicated server
(`tmux -L tyotor`)**, so they survive GUI restarts; Claude/Codex conversations resume by session id.

How Eric likes to work:
- Short answers. Test before claiming anything works. Say plainly what is still unverified.
- **Memory matters** (tens of agents). Avoid heavy dependencies and polling loops.
- New agents default to **dangerous mode** (`--dangerously-skip-permissions`; Codex
  `--dangerously-bypass-approvals-and-sandbox`).
- **Plain right-click in a terminal belongs to Claude Code**. Tyotor's pane menu is Shift (or Alt) + right-click.
- Push to GitHub with `git push` (gh is authenticated as `e-tang`; the remote is `tyolab/tyotor`).

## 2. Repo map (about 7.1k lines)

```
src/main.ts        UI: panes/xterm, start/stop/restore, windows, sidebar, tabs, palette, search,
                   mission control, schedules, watch rooms, Parley rooms UI, notifications, DnD, keys
src/layout.ts      split-tree model (split/remove/reconcile/resize/swap/permute) and renderer
src/cron.ts        5-field cron evaluated in IANA time zones (DST handled), presets
src/defaults.ts    default profiles, toolbar, settings; migrate(); groupFromHandle; ensureDefaultProject
src/types.ts       state types (AppState, Session, Project, Workspace, WinView, Schedule, …)
src/ui.ts          tiny DOM helpers: h(), modal(), ask(), toast()
src-tauri/src/lib.rs       Tauri commands, state load/save (atomic + .bak), watcher thread
                           (agent status + usage meters every 2s), CLI dispatch, single instance
src-tauri/src/pty.rs       PTY spawn/rebind/unbind/kill, Plan (command building), tmux backend +
                           generated tmux.conf (live reload), profiles → argv, double-open guard
src-tauri/src/discover.rs  /proc scan, Claude pid files (~/.claude/sessions), transcript fds, import, RSS
src-tauri/src/headless.rs  restore / console (phone menu) / remote / attach / add / remove (no GUI)
src-tauri/src/scan.rs      `tyotor scan` (+ --all): find conversations, name them, infer handles, flags
src-tauri/src/usage.rs     token/cost/context meters from transcripts (incremental tail reader)
src-tauri/src/sched.rs     `tyotor daemon`: scheduled prompts without the GUI (cron port, zones via `date`)
src-tauri/src/parley.rs    Parley REST (/rooms-all, /box/rooms, /whoami), `parley notify` push sidecar
src-tauri/src/extras.rs    notify CLI, desktop notify, Terminator layout import, bash OSC 133, prompt
                           jump, session peek, tmux search, X11 desktops (xdotool), project dir
                           discovery, Claude background jobs, native clipboard (arboard)
src-tauri/src/ctl.rs       local control socket ($XDG_RUNTIME_DIR/tyotor-$USER.sock); CAPS list
```

State lives in `~/.config/tyotor/state.json` (override with `TYOTOR_STATE`). The GUI owns it while it
runs, and all windows sync it via the `state-sync` event. Headless writes go through `headless::save`.

## 3. Build, install, test

```bash
cd /data/tyolab/ai/agents/tyotor
npx tsc --noEmit                         # typecheck UI
cd src-tauri && cargo test               # 14 unit tests (cron/time zones, scan, pty, discover…)
cd .. && npx tauri build --no-bundle     # release binary → src-tauri/target/release/tyotor
```
`~/.local/bin/tyotor` (and the `tyodor` alias) symlink to the release binary. Eric picks up a new
build by **closing all Tyotor windows and reopening**; agents keep running in tmux.
New ctl features need the new build: `tyotor add/remove` refuse an older running instance via `CAPS`.

### GUI testing without touching Eric's desktop (this is how everything so far was verified)
```bash
(Xvfb :78 -screen 0 1600x1000x24 &) ; mkdir -p /tmp/tyt/run && chmod 700 /tmp/tyt/run
export DISPLAY=:78 TYOTOR_STATE=/tmp/tyt/gui.json XDG_RUNTIME_DIR=/tmp/tyt/run \
       DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent TYOTOR_DEBUG=1
# gui.json: own state, settings.tmuxSocket "tyt-gui" (NOT "tyotor"), a "fake" bash profile for agents
src-tauri/target/release/tyotor > /tmp/tyt/dbg.log 2>&1 &
xdotool …; import -window root shot.png   # drive and screenshot; read the PNG
grep "\[ui\]" /tmp/tyt/dbg.log            # invoke("debug_log",{msg}) shows here when TYOTOR_DEBUG=1
```
Rules learned the hard way:
- **Never** use `tmux -L tyotor`, `~/.config/tyotor/state.json` or Eric's DISPLAY in tests.
  `XDG_RUNTIME_DIR` must differ, or the test instance talks to Eric's ctl socket.
- **`pkill -f "<pattern>"` can kill your own shell** if the pattern appears in the command line. Use
  `pgrep -f "release/tyoto[r]$"` or `pkill -x Xvfb`. PID 5311 (`parley notify … notify-send`) is
  **Eric's** notifier; leave it alone.
- `import` screenshots land about 1 s late. Sleep before reading.
- In Xvfb the Tauri window is 1600×1000; keep the screen at least that big, or the bottom is off-screen.
- Tab positions shift when the active tab changes width. Measure them from a screenshot before clicking.
- Real Claude in tests: give the agent a valid handle (`work3-agent-…`, or the launch is refused),
  expect the trust prompt and the "custom API key" prompt (answer **No**), never send a prompt (tokens),
  and delete `~/.claude/projects/-tmp-…` afterwards.

## 4. Gotchas already solved (don't reintroduce)

| Area | Lesson |
|---|---|
| Tauri channels | one `Channel` per `invoke`; Tauri closes a channel when its Rust side drops |
| Windows | each session is shown (and its pty owned) by exactly one window (`ownerOf`). Moves use `pty_rebind` (buffered sink) and never restart |
| tmux nesting | clear `$TMUX` before `attach` (Reach entry session) |
| WebKitGTK DnD | needs `-webkit-user-drag: element`. Don't re-render a drag source mid-drag (renders are held while `dragType`). WebKit reports `dragstart` at the press point, so measure movement from `mousemove`. 8 px threshold. Activate tabs on **mousedown** |
| GTK overlay scrollbar | it shows over overflowing rows on hover and **eats clicks**. Hide scrollbars on tab rows; the wheel scrolls sideways |
| Native tooltips | ugly on XFCE; avoid `title` on tabs |
| Clipboard | WebKit rejects `navigator.clipboard` writes without a user gesture. Use `clipboard_write/read` (arboard). Copies strip trailing spaces/newlines; pastes strip trailing newlines; `Ctrl+Shift+V` must `preventDefault` (otherwise it pastes twice) |
| Right-click | plain = terminal/app (copies a selection); Shift/Alt = Tyotor menu; tmux `MouseDown3Pane` menu unbound |
| Hidden sidebar | grid column `1fr` (a 0 px column swallowed the stage) |
| Double open | never resume a conversation that a live Claude pid file holds (`pty::plan` guard) |
| Claude background jobs | `claude agents --json` kind `background`: Eric's **cron jobs**. Show read-only, attach only, never stop or resume; `scan` skips them |
| Codex | resume flags differ; `scan` reproduces each conversation's original permission mode |
| Image paste | Ctrl+V/Ctrl+Shift+V first try `clipboard_image_save` (xclip/wl-paste TARGETS → image/*) → file in /tmp/tyotor-paste, path pasted with bracketed paste; else Ctrl+Shift+V = text, Ctrl+V = ^V to the app |
| Test hygiene | never `pkill -f` a pattern that appears in your own command; check a process's DISPLAY before killing (Eric runs his own xclip on :0) |
| Retention | Eric set `cleanupPeriodDays: 36500` (backup `settings.json.bak-pre-cleanup`) |

## 5. Current state (all pushed)

Done: everything in REQUIREMENTS G1–G10, plus roadmap **Batch 1** (palette, scrollback search,
needs-you detection, cost/context meters), **Batch 2** (scheduled prompts, mission control,
Claude background jobs) and the UX fixes listed above. Eric's deck: 42 sessions, 9 workspaces,
19 projects (Default workspace last).

Small pending item for Eric: after he restarts on the latest build, remove the 3 background-job entries
that were imported by mistake:
`for s in e5965816 25fb05e3 5befce6d; do tyotor remove --sid $s; done`

## 6. Work queue (priority order)

### P1: Parley identity check-in: BUILT 2026-12-15, **off by default** (Settings → "Parley identity check-in")
What it does when `settings.parleyCheckin` is on (Parley ≥ 0.3.1, box token from `hook.env`):
- **Before a new agent process starts** (GUI `pty_spawn` and headless `start_one`, both via `pty::identify`):
  `POST /checkin` (2 s timeout) with `real_id` = `session.realId` or the handle without `#N`, `pane_id` =
  `session.id`, name, job. The returned handle is exported as `PARLEY_AGENT` and stored in
  `session.liveHandle`; a negotiated id (`<id>-2`) is stored in `session.realId`. `session.agent` stays
  what the user typed. `legacyHandle` is sent once and then cleared.
- **Check-in fails** (gateway down or id refused): the agent starts under its stored handle and the pane
  shows "⚠ identity unverified". After a transport failure, calls are skipped for 30 s, so restoring 40
  agents does not wait 40 timeouts.
- **Already running agents** (reattach) are not touched; their lease is only tracked.
- **Heartbeat** every 90 s (own thread `parley-hb`, `parley::heartbeat_tick`). A lease that Parley does
  not know or that was never verified is claimed again; the chip clears through the `parley-identity` event.
- **`/release`** on stop, hibernate (GUI and console) and when the process exits by itself.
- **`PUT /agents/<real_id>`** when name or job is edited without a handle change.
- `/box/rooms` lookups fall back to the newest sibling badge until a fresh badge has made first contact.
- No heartbeat without the GUI (headless leases lapse after 600 s). Fold that into P3's daemon.

Tested on a throwaway local gateway (`parley serve --db … --token …`, `parley token --box tbox`, state
`settings.parleyGw/parleyToken/parleyCheckin`): headless and GUI check-in, rename inheritance, refused id,
negotiation, gateway down and recovery, heartbeat, release, meta edit. **Not yet run against the live
gateway or Eric's agents.**

**Blocker before turning it on for Eric's deck (Parley side, reported in room `tyotor`):** `/checkin`
numbers badges from its own counter keyed by real_id, which starts at 1 on the live gateway, while badges
minted earlier by the launchers already exist with their own, partly stale, room lists (for example
`work3-agent-reach#2` has 2 rooms, `#7` has 8). A check-in could therefore return a handle that already
exists, and the agent would run with that old badge's rooms and cursors. Parley has to start the counter
above the highest existing badge (or seed the returned handle from the newest sibling). When that is
fixed: turn the setting on, restart one agent, check its rooms, **then** tell Eric renames are safe.

### P2: Reach Sessions integration: tmux options BUILT 2026-12-15 (Reach test build 2.6.36-sessions1 runs on work3)
Reach reads **generic** tmux options (no Tyotor names in Reach). Tyotor now sets, on every agent session:
- `@reach_label` = agent name
- `@reach_path` = `Workspace/Project/Group` (`pty::reach_path`: `/` in a segment becomes `-`, empty
  segments dropped, at most 4 levels, 64 chars each)
- `@reach_activity` = unix seconds of the last *real* activity: a busy/idle change reported by the agent's
  own status file (Claude), or, for agents without one, the end of an output spell of 6 s or more (shorter
  bursts are repaints from attach/resize). Also set when a new process starts.
The console sessions are pinned: default-server `tyotor` gets `@reach_pin 1` + label "Tyotor console",
`tyotor.supervisor` gets `@reach_pin 2` + "Tyotor supervisor" (also applied to sessions an older build made).
How: the GUI sends only changes, batched into one tmux call (`reachFlush` → `pty::reach_sync`; runs after
every save, start and status change, for sessions the window runs). Headless `start_one` sets label and
path. `@tyotor_name/@tyotor_agent/@tyotor_id` are unchanged.
Tested headless and in the Xvfb GUI with bash stand-ins (label, path, move to another group, activity,
repaints ignored). **Not verified:** the Claude status-file path with a real Claude, and Reach actually
reading the options.
The three answers were posted to room `tyotor` (moves happen, so don't cache the path; the tmux session
name is the unique key; activity-only ordering is fine).
Later: the JSON API for a native Reach view (sketch already posted in the room; mission control has
the data).

### Transport plugins for remote panes (Reach first): BUILT 2026-12-16
Remote panes can go through a *transport plugin* instead of ssh. A plugin is any executable in
`<config dir>/transports/` (next to state.json); its file name is the id stored as `remote.via`.
Protocol: `<plugin> list [host]` prints `host<TAB>session<TAB>attached(0/1)<TAB>label` lines;
`<plugin> attach <host> <session>` runs in the pane. Code: `remote.rs` (`list_via`, `attach_cmd`,
`install_bundled`), dialog: "via" dropdown in `remoteDialog`. CLI: `tyotor boxes --via reach [host]`.
The Reach adapter is `plugins/transports/reach` (sh + awk over `reach sessions`, attach =
`reach connect <host> <session>`); it is written to the transports folder at GUI start when
missing and never overwritten (`settings.reachTransport: false` stops that). `TYOTOR_REACH`
replaces the reach binary (tests).
Reach facts found on work3 (tyoreach 2.6.37): the tray config has `sessions_host` and
`session_tmux_sockets: ["tyotor"]`; sessions of the Tyotor socket are published as
`tyotor.<tmux name>`. `reach sessions` skips the own machine. Detach key in a pane: Ctrl-].
Tested in the Xvfb GUI with a stand-in `reach` (list, add two panes, typing) and the real
`reach sessions` on work3 (own machine only). **Not verified:** a real `reach connect` between two
signed-in machines.

### P3: Headless scheduling: BUILT 2026-12-15
`tyotor daemon` (`src-tauri/src/sched.rs`) runs scheduled prompts while **no GUI owns the ctl socket**.
- It lives in its own tmux session `scheduler` on the Tyotor socket (respawn loop), created by
  `headless::ensure_scheduler` at GUI start and by `tyotor restore`. Opt out: `settings.schedulerDaemon: false`.
  One per state file (pid lock next to the ctl socket). `tyotor attach scheduler` shows its log.
- Same rules as the GUI's `schedulerTick`: a due firing waits until the agent is idle (Claude status
  file; otherwise the screen is unchanged between two 15 s checks), is not showing a `waitPatterns`
  prompt, and no attached tmux client typed in the last 20 s. Then `tmux send-keys`. `wake` resumes a
  stopped or hibernated agent through `start_one`. Results go to `schedLog` ("sent (no GUI)", "skipped …",
  "missed (stayed busy)") and `lastKey`, so the GUI and the daemon never fire the same minute twice.
- While a window is open it does nothing (one socket ping a minute). With nothing waiting it sleeps to
  the next minute, so there is no busy polling.
- Cron rules are a port of `src/cron.ts`. Time zones come from the system `date` (`TZ=<zone> date -d @t`),
  so no tz database is compiled in; an unknown zone never fires.
Tested on an isolated tmux server with bash stand-ins: send, wake a hibernated agent, skip a stopped one,
Sydney and New York zones, GUI ↔ daemon handoff both ways, second daemon refused. **Not verified:** with
a real Claude (status-file idle detection) and the "stayed busy" grace path.
Known, older behaviour seen in testing: a schedule that falls due in the seconds after the GUI starts,
before restore has reattached the agent, is logged "skipped (not running)" by the GUI.

### P4: Roadmap Batch 3 (see `ROADMAP.md` for the table)
**#2 search across all conversations: BUILT 2026-12-15** (`src-tauri/src/search.rs`, `openConvSearch` in main.ts).
- `tyotor search <text> [--since 30d] [--dir D] [--tools] [--regex] [--limit N] [--json]`; GUI `Ctrl+Shift+S`
  (also in the palette). Enter on a result: on the deck → focus it; not on the deck → added under the
  project with the same folder (created if missing), `autostart: false`, and resumed.
- Text cache `~/.cache/tyotor/search` (0700): one `<kind>-<stem>.jsonl` of `{r,t,ts}` records per
  transcript + `index.json` (path → offset, text length, cwd, title, sid, mtime). Before each search every
  transcript whose size differs from its offset is read from that offset (complete lines only). One updater
  at a time (`lock` file with pid; in-process mutex); others search the cache as it is. Deleted transcripts
  are pruned. Measured on work3: 4.7 GB / 2690 transcripts → 61 MB cache, first build 10 s, then 30–90 ms.
- `--tools` / "include tool output" bypasses the cache and streams the transcripts (7–14 s here, disk-bound).
- A newer search cancels the one in flight (`GEN` counter).
- Tested: unit tests (16 total), a fake-HOME CLI run (incremental append, half-written last line, truncated
  file, deleted file, `--dir`, codex + claude), real transcripts cross-checked with grep, and the overlay in
  Xvfb (jump, add + resume with a bash stand-in). **Not verified:** resuming a real Claude/Codex conversation
  from a result.
- Build note: **always `npx tauri build --no-bundle`**. A plain `cargo build --release` produces a binary
  that loads the dev URL ("Could not connect to localhost"), and `~/.local/bin/tyotor` points at it.

**#11 team templates: BUILT 2026-12-15** (main.ts `saveTeamTemplate`, `newTeamDialog`; types `TeamTemplate`).
GUI only (`tyotor add` already covers scripting). `state.templates[]`; placeholders `{team}` and `{slug}`;
handles and rooms always use the slug. New agents get fresh schedule ids and no `lastKey`. Tested in Xvfb
with stand-ins (save, clash warning, create asleep). **Not verified:** "start now" with real agents; the
split layout is not part of a template (new panes are placed automatically).

**#8 output triggers: BUILT 2026-12-15** (main.ts `checkTriggers`, `fireTrigger`, `triggersDialog`;
`parley::parley_say`). Checked from the existing 1 s status tick, only for panes that printed since the last
look (no new loop). Per pane: `trigSeen` (trigger|line → time, capped 300), `trigLast` (cooldown), `trigHit`
(chip). Parley posts go to `POST /rooms/<room>/messages {body, join:true}` with `X-Parley-Agent: tyotor`.
Tested in Xvfb with stand-ins and a throwaway local gateway: first match posts + chip, same line again no
fire, new line after cooldown fires, rule scoped to another project silent, nothing fires for old screen
content after a GUI restart. **Not verified:** desktop notification (no D-Bus in the test), the live gateway,
and headless: triggers only run while a window shows the pane.

**#12 fork conversation: BUILT 2026-12-15** (`Profile.forkArgs`, `Session.forkOf`, `pty::build_agent_line`
mode `fork`, main.ts `forkSession`). The fork command is used until the branch has a transcript of its own
(Claude writes none before the first prompt), then normal resume. `migrate` adds `forkArgs` to stock
claude/codex profiles. Works headless too (`req_for` passes `forkOf`). Tested: unit test, Xvfb with a
stand-in profile, and the real `claude --resume X --fork-session --session-id Y -n N` in an isolated tmux
(history loaded, source file unchanged, no prompt sent). **Not verified:** that Claude stores the branch
under the preassigned id after its first prompt, and `codex fork`.

**#10 git worktree per agent: BUILT 2026-12-15** (`src-tauri/src/worktree.rs`: `git_info`, `worktree_add`,
`worktree_status`, `worktree_merge`, `worktree_remove`; main.ts `worktreeDialog`, checkbox in `editSession`;
`Session.worktree {repo, path, branch, base}`). Root folder override for tests: `TYOTOR_WORKTREES`.
Removing an agent from the deck leaves its worktree and branch alone. Tested: Rust test on a scratch repo
(add, name clash → `-2`, dirty remove refused, main-checkout-dirty refused, conflict → merge aborted, merge,
remove) and Xvfb (create with a stand-in, chip, panel, merge button). **Not verified:** a real Claude in a
worktree (trust prompt for the new folder is expected), repos with submodules, and `node_modules`-style
untracked dependencies (a fresh worktree has none).

**#4 drop-down quick terminal: BUILT 2026-12-15** (`tyotor --quick` → ctl `open-window {quick:true}` →
main.ts `toggleQuick`; `Workspace.quick`, `WinView.quick`; ctl cap `quick`). The window is an ordinary
workspace pop-out created with `decorations:false, alwaysOnTop, skipTaskbar`; it is hidden/shown, never
closed, and not reopened at launch until asked. Geometry: monitor under the pointer, full width, 45% height
(a dragged height is kept). Tested in Xvfb + xfwm4 (private D-Bus): show, hide when focused, focus when
visible but unfocused, keyboard reaches the shell, stays away after a restart. **Not verified:** Eric's real
desktop (panel struts, multi-monitor, HiDPI scale) and binding the hotkey (left to Eric).
Test tip: Xvfb has no window manager; start one with
`HOME=<fake> XDG_RUNTIME_DIR=<scratch> DISPLAY=:78 dbus-run-session -- xfwm4 --compositor=off`
(Eric's own xfwm4 is the one with `DISPLAY=:0`; never kill by name).

**#14 session recording: BUILT 2026-12-15** (`src-tauri/src/rec.rs`: `tyotor rec` (run by tmux),
`tyotor play`, `rec::set`, command `record_set`; `Session.record`, `settings.recordDir/recordKeepDays`;
main.ts `recordApply`, `toggleRecord`). Uses `tmux pipe-pane` and checks `#{pane_pipe}` first: **`pipe-pane -o`
on an already piped pane closes the pipe**, so never call it blindly. Applied at every GUI start of the agent
and in `headless::start_one`. Tested with stand-ins: file content + replay, UTF-8 cut at read boundaries
(unit test), GUI closed, GUI restarted (one file, still piped), session killed (recorder exits), headless
restore (new file). **Not verified:** a real Claude TUI recording replayed (size per hour unknown), the
100 MB roll, pruning by age.

**#13 multi-machine deck (options 1 + 2 of the three, done 2026-12-16)** (`src-tauri/src/remote.rs`, main.ts
`remoteDialog`). Palette → "Remote box… (ssh)": type a host (buttons for `~/.ssh/config` hosts and recent
ones), "List sessions" runs one `ssh -o BatchMode=yes <host>` that lists `tmux -L tyotor` and the default
tmux server; ticked rows become panes (`profile: "attach"` + `remote: {host, socket?, tmux}`, a project named
after the host). The pane is a local pty running `ssh -t <host> env -u TMUX tmux [-L s] attach-session -t =<name>`;
no local tmux, `tmuxName` stays unset so no local tmux call ever touches it. A box that runs Tyotor
(`tyotor restore`) lists its agents by deck name and handle, because Tyotor sets `@tyotor_name` /
`@tyotor_agent` on its sessions; its `supervisor` / `scheduler` sessions are hidden. `tyotor restore` and the
scheduler skip remote panes (they are "attach" kind). `TYOTOR_SSH` replaces the ssh binary (tests).
**tmux >= 3.4 prints control characters in `-F` output escaped (`\037`)**: the parser accepts both forms.
Tested with a throwaway sshd on 127.0.0.1 (own keys, `SetEnv TMUX_TMPDIR` so its tmux is isolated): list,
add two panes, typing reaches the remote shell, killed ssh → "process exited (255) ▶ to restart", sessions
already on the deck are greyed, unreachable host shows the ssh error, GUI restart reconnects, closing the
GUI leaves the remote sessions running, `tyotor restore` starts nothing for them. 4 unit tests.
**Not verified:** a real second machine (latency, ssh agent / passphrase keys, a jump host), a real agent
TUI through the double hop. **Not built:** status dots, meters, hibernate, schedules, triggers-while-closed
and auto-reconnect for remote panes; option 3 (Parley / tyoman transport) waits for the Parley identity
check-in. The remote box's own tmux status bar shows unless that box runs Tyotor's tmux server.

Also fixed: a stray `]` after the prompt of bash shell panes under tmux (the OSC 133 "B" mark in PS1 used
the tmux passthrough copy, whose trailing ESC-backslash broke PS1's closing `\]`).

**Version, quit, restart (2026-12-16).** `build.rs` stamps `TYOTOR_BUILD` = `<commit>[+] <build time>`
("+" = uncommitted changes). Shown next to the brand (`v0.1.0 · 846c24e+`), by `tyotor --version` (also
prints the build of the running window) and in the ctl `ping` reply. The window checks once a minute
whether the binary it started from has been replaced (dev + inode) and then shows "⟳ update ready".
`tyotor quit` / `tyotor restart`, palette "Quit Tyotor" / "Restart Tyotor": every window closes, agents
under tmux keep running; restart starts the binary now on disk 1.5 s later. Why: closing the visible
windows does NOT end Tyotor while project windows are open on other desktops, so "close and start
again" kept the old build running. Tested on Xvfb: version text, marker after replacing the binary, CLI
restart (new pid, tmux session kept) and quit. Not clicked in the test: the marker / palette dialog.

**Placement picker (2026-12-16).** `placePicker()` in main.ts: Workspace / Project dropdowns (each with
"＋ new …" + a name field) and an optional Group, used by the Remote box dialog (project defaults to the
host name). Reuse it for other "add to the deck" dialogs (Import running agents still has a per-row
workspace text field; conversation search and background jobs place by folder). Tested on Xvfb: existing
workspace + suggested project, and new workspace + new project + group.

**Status bar (2026-12-16).** `<footer id="statusbar">` (22 px, `renderMem()` in main.ts): busy / waiting /
idle agent counts over every window, total memory, today's cost, full build string and the "update
ready: restart" button. The brand line now holds only `Tyotor v… · commit` on one line (it used to wrap
and push the sidebar down when the memory / cost text changed). Items sit on the left because the
floating toolbar usually rests bottom right. Hidden in the quick terminal. Tested on Xvfb with a shell
only (counts with real agents not seen).

### P5: Housekeeping
- **macOS must be signed (2026-12-31):** an unsigned `Tyotor.app` is blocked from the local network by macOS
  ("No route to host" from every agent pane, while ssh into the Mac works) even when Tyotor is switched on in
  Privacy & Security → Local Network. `tauri.conf.json` now sets `bundle.macOS.signingIdentity: "-"` (ad hoc;
  not yet built on a Mac with it). An installed unsigned app is fixed with
  `codesign --force --deep -s - -i com.tyolab.tyotor /Applications/Tyotor.app`, then restart Tyotor AND its
  tmux server (`tmux -L tyotor kill-server`, then Restore all). Do not start the tmux server over ssh: its
  panes cannot open the login keychain, so Claude is "not logged in".
- **macOS (first port, 2026-12-16, built and installed on devmac, Intel, macOS 26):** build ON the Mac with
  `npx tauri build --bundles app` → `src-tauri/target/release/bundle/macos/Tyotor.app` (copied to
  `/Applications`, CLI symlink `~/.local/bin/tyotor`). State lives in `~/Library/Application Support/tyotor/`.
  Done: `.app` bundle target + `icons/icon.icns`; `fix_path()` adds Homebrew folders to PATH (an app started
  from Finder would not find tmux); `discover.rs` has a macOS process table from one `ps` per snapshot
  (parents, command lines, memory) and a real `pid_alive` (`kill(pid, 0)`), so Claude agents get status,
  meters and "live elsewhere" detection. Tested over ssh only: CLI, `scan`, `search`, `restore` with an
  isolated state + tmux socket. **Not verified: the window itself** (never opened), notifications, clipboard
  image paste, quick terminal, desktops. Still Linux only: process environment / working directory / open
  files (Codex session ids, "Import running agents", adopting panes by `TYOTOR_SESSION`), xdotool desktops,
  xclip image paste. The app is unsigned (built locally, so no Gatekeeper quarantine).
- `@xterm/addon-clipboard` is not needed: OSC 52 is handled manually.
- macOS: `/proc` and xdotool-only code paths (discover.rs, extras.rs desktops) need `sysinfo`/AppleScript.
- `csp: null` in `tauri.conf.json`: tighten before a public release.
- ARCHITECTURE.md §2–9 predate Batch 1/2; refresh the code map and the watcher/usage sections.

## 7. People and channels
- **Parley room `tyotor`** (gateway `$PARLEY_GW` from `~/.config/parley/hook.env`, port 8890). Tyotor
  dev posts as `work3-tyotor-dev`. Members: `work3-agent-ai#6` (Parley maintainer) and
  `work3-agent-reach#7` (Reach chief). Read with `GET /poll?room=tyotor` and post with
  `POST /rooms/tyotor/messages {body}` (see the agent-comms-http skill).
- Eric decides releases (Reach, Parley) and anything that changes his live agents. **Never stop his
  agents or background jobs without asking.**
