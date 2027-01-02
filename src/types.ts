export interface Profile {
  id: string;
  label: string;
  command: string;
  args: string[];
  /** contains {sid} => Tyotor preassigns the session id */
  newArgs: string[];
  resumeArgs: string[];
  resumeLastArgs: string[];
  /** branch off an existing conversation: {fork} = source id, {sid} = preassigned id of the branch */
  forkArgs?: string[];
}

import type { LNode } from "./layout";

export interface Workspace {
  id: string;
  name: string;
  /** the drop-down quick terminal's workspace (`tyotor --quick`) */
  quick?: boolean;
  /** legacy grid hint; layout tree wins */
  cols: number;
  /** Terminator-style split tree (saved => exact layout restored) */
  layout?: LNode;
  /** new agents here get their own git worktree by default (unset = the global setting) */
  worktree?: boolean;
}

export type Broadcast = "off" | "group" | "project" | "workspace" | "all";

/**
 * Hierarchy: Workspace (tab, owns the split layout) → Project → Group → Session.
 * Every workspace has exactly one default project ("Default"), which can't be deleted.
 */
export interface Project {
  id: string;
  name: string;
  workspaceId: string;
  isDefault?: boolean;
  /** default directory for new agents in this project */
  cwd: string;
  /** defaults for new agents created in this project */
  profile?: string;
  args?: string[];
  rooms?: string[];
  /** new agents here get their own git worktree by default (unset = the workspace's choice) */
  worktree?: boolean;
  /** no desktop or phone notifications for this project's agents (unread marks and the inbox still show them) */
  mute?: boolean;
  /** the same per group of this project (unset = the project's choice) */
  groupWorktree?: Record<string, boolean>;
  order: number;
  /** split tree used when the project has its own window */
  layout?: LNode;
}

/** A pop-out window: one workspace, or one project, in its own OS window. */
export interface WinView {
  label: string;
  kind: "workspace" | "project";
  target: string;
  x?: number;
  y?: number;
  w?: number;
  h?: number;
  /** X11 virtual desktop index */
  desktop?: number;
  /** split view or one-session-per-tab view */
  mode?: ViewMode;
  /** drop-down quick terminal: borderless, always on top, shown/hidden by `tyotor --quick` */
  quick?: boolean;
}

export type ViewMode = "split" | "tabs";

export interface Session {
  id: string;
  /** display name, also the tmux session base and the default Parley handle */
  name: string;
  /** Parley handle (PARLEY_AGENT); defaults to name */
  agent?: string;
  /** previous Parley handle after a rename — sent once to Parley (legacy_handle) so the
   *  new identity inherits the old one's rooms */
  legacyHandle?: string;
  /** stable Parley identity claimed at check-in; unset = `agent` without its #N badge
   *  (set only when Parley negotiated a different one, e.g. "<id>-2") */
  realId?: string;
  /** the handle Parley issued at the last check-in ("<realId>#<badge>"): what the running
   *  process has in PARLEY_AGENT */
  liveHandle?: string;
  /** profile id, or "shell" / "attach" */
  profile: string;
  workspaceId: string;
  /** project within the workspace (always set; default project if none chosen) */
  projectId: string;
  /** group within the project */
  group: string;
  cwd: string;
  args: string[];
  /** the agent's own conversation id (claude/codex/pi …) */
  sessionId?: string;
  launchedBefore?: boolean;
  /** record everything the pane prints (asciicast files; tmux backend only) */
  record?: boolean;
  /** tmux mouse on for this agent: the wheel scrolls its tmux history (tmux backend only) */
  mouse?: boolean;
  /** the agent works in its own git worktree (folder = cwd) on its own branch */
  worktree?: { repo: string; path: string; branch: string; base: string };
  /** a tmux session on another box, shown over ssh (profile "attach"; nothing of it runs here) */
  remote?: { host: string; socket?: string; tmux: string; /** transport plugin id; none = ssh */ via?: string };
  /** conversation this agent was forked from (used until it has a transcript of its own) */
  forkOf?: string;
  autostart: boolean;
  tmuxName?: string;
  /** role brief; sent only when the agent has to start fresh */
  job?: string;
  /** rooms this agent is MEANT to be in (deck-side intent; Parley holds actual membership) */
  rooms: string[];
  startup?: string;
  order: number;
  /** stopped to save memory; Restore all leaves it asleep, ▶ wakes it (resume) */
  hibernated?: boolean;
  /** the agent's side shell: a terminal in the agent's folder, in a drawer at the bottom of its pane */
  side?: { open?: boolean; size?: number; tmuxName?: string };
  /** "watch rooms": Tyotor nudges the agent when its rooms get new messages while it's idle */
  watch?: Watch;
  /** scheduled prompts (cron) */
  schedules?: Schedule[];
  /** recent schedule runs, newest last (kept short) */
  schedLog?: { at: number; key: string; label: string; result: string }[];
  /** per-session backend override (e.g. moved under tmux for remote access) */
  backend?: "tmux" | "pty";
}

/** `room:<conv>` = every deck agent that is a member of that Parley room */
export interface Schedule {
  id: string;
  on: boolean;
  /** 5-field cron: "m h dom mon dow" */
  cron: string;
  /** IANA zone, e.g. Australia/Sydney; empty = local */
  tz?: string;
  /** typed into the agent; {name} {date} {time} substituted */
  prompt: string;
  /** start (resume) the agent if it isn't running */
  wake?: boolean;
  /** minutes to wait for a busy agent before counting the run as missed */
  graceMin?: number;
  /** last firing handled (minute key in tz) — prevents double firing across restarts */
  lastKey?: string;
}

export interface Watch {
  on: boolean;
  /** rooms to watch; empty = every room the agent is actually in */
  rooms: string[];
  /** override of settings.watchPrompt */
  prompt?: string;
}

export type Target = "focused" | "selected" | "group" | "project" | "workspace" | "all" | `room:${string}`;

export interface ToolButton {
  label: string;
  /** text to type; {input} prompts, {name} {agent} {group} {room} are substituted */
  text: string;
  ask?: string;
  submit: boolean;
  /** special actions instead of typing */
  action?: "join-intended" | "interrupt" | "watch-on" | "watch-off";
  target?: Target;
}

/** Output trigger: a regex matched against each line an agent shows → notify / highlight / Parley. */
export interface Trigger {
  id: string;
  on: boolean;
  label: string;
  /** regex (case-insensitive), matched per visible line */
  pattern: string;
  /** project name; empty = every project */
  project?: string;
  /** desktop notification */
  notify?: boolean;
  /** mark the pane (attention + a ⚡ chip in its header) */
  highlight?: boolean;
  /** post the matched line to this Parley room (as the box's "tyotor" identity) */
  room?: string;
  /** seconds before the same trigger may fire again for the same agent (default 60) */
  cooldownSec?: number;
}

export interface Settings {
  backend: "tmux" | "pty";
  tmuxSocket: string;
  shell: string;
  keepShell: boolean;
  restoreOnLaunch: boolean;
  staggerMs: number;
  joinTemplate: string;
  /** Parley gateway + box token; empty = read the env file `parley enroll` wrote (~/.config/parley/) */
  parleyGw: string;
  parleyToken: string;
  /** claim each agent's identity from Parley (check-in/lease) before starting it */
  parleyCheckin?: boolean;
  /** the first-run "Set up Parley" dialog was shown once (it is not pushed again) */
  parleySetupSeen?: boolean;
  /** typed into an idle agent when a watched room has unread; {rooms} {name} {agent} */
  /** command that hears "this session needs you": run with one JSON event on stdin (e.g. `tyoreach attention`); empty = off */
  attentionCommand?: string;
  /** give Claude agents Tyotor starts a silent status-line command that reports the plan limits (5-hour / weekly) for the status bar */
  claudeLimits?: boolean;
  /** status glyphs (spinner = working, ? = needs you, green = finished and unread); false = the plain coloured dots */
  glyphs?: boolean;
  /** new agents get their own git worktree by default (workspace / project / group can override) */
  worktreeDefault?: boolean;
  watchPrompt: string;
  /** minimum seconds between two nudges to the same agent (doubles while unread isn't consumed) */
  watchMinSec: number;
  /** loop guard: max nudges per agent per hour, then watching pauses for that agent */
  watchMaxPerHour: number;
  /** regexes matched against an agent's visible screen: a match = it is waiting for a human */
  waitPatterns: string[];
  /** recordings: folder (empty = ~/.local/share/tyotor/recordings) and days to keep (0 = forever, default 14) */
  recordDir?: string;
  recordKeepDays?: number;
  /** boxes used in the Remote box dialog, most recent first */
  remoteHosts?: string[];
  /** output triggers (regex → notify / highlight / Parley) */
  triggers?: Trigger[];
  /** args every NEW agent of a profile starts with (project args override) */
  defaultArgs: Record<string, string[]>;
  fontSize: number;
  fontFamily: string;
  /** xterm lines per pane; keep small — tmux / agent resume hold the real history */
  scrollback: number;
  /** stop agents idle this many minutes (0 = never); they resume on demand */
  autoHibernateMin: number;
}

/** One agent of a team template. Text fields may contain {team} and {slug}. */
export interface TemplateAgent {
  name: string;
  handle?: string;
  profile: string;
  group: string;
  args: string[];
  job?: string;
  rooms: string[];
  watch?: Watch;
  schedules?: Schedule[];
}

/** A reusable team ("new market"): a project's agents with their jobs, rooms, watches and schedules. */
export interface TeamTemplate {
  id: string;
  name: string;
  /** project defaults */
  profile?: string;
  args?: string[];
  rooms?: string[];
  agents: TemplateAgent[];
}

export interface AppState {
  version: 1;
  /** team templates (optional; older state files have none) */
  templates?: TeamTemplate[];
  workspaces: Workspace[];
  projects: Project[];
  /** pop-out windows (the main window is implicit) */
  windows: WinView[];
  sessions: Session[];
  profiles: Profile[];
  toolbar: ToolButton[];
  settings: Settings;
  activeWorkspace?: string;
  /** one-time state upgrades already applied */
  migrations?: string[];
  ui: { toolbarX: number; toolbarY: number; toolbarTarget: Target; toolbarCollapsed: boolean; broadcast: Broadcast; sidebar: boolean; sideView: "tabs" | "rooms";
    mainGeom?: { x?: number; y?: number; w?: number; h?: number; desktop?: number };
    /** main window's view mode (pop-outs keep theirs in WinView.mode) */
    viewMode?: ViewMode };
}

export interface LiveAgent {
  id: string;
  agentPid: number;
  kind?: string;
  sessionId?: string;
  status?: string;
  title?: string;
  cwd: string;
  /** resident memory of the agent's process tree, KiB */
  rssKb?: number;
  /** token / cost / context meters from the agent's transcript */
  usage?: { model: string; effort?: string; ctxTokens: number; ctxWindow: number; ctxPct: number; todayTokens: number; todayCost?: number | null };
}

export interface Imported {
  pid: number;
  kind: string;
  sessionId?: string;
  cwd: string;
  title?: string;
  agent?: string;
  args: string[];
  status?: string;
  tmuxSession?: string;
  hostTerminal?: string;
  terminatorUuid?: string;
}

export interface Peek {
  found: boolean;
  title?: string;
  first?: string;
  last: string[];
  prompts: number;
  path?: string;
}

export interface TLayout {
  name: string;
  items: Record<string, Record<string, string>>;
}

export interface TmuxSession {
  name: string;
  windows: number;
  attached: boolean;
  cwd: string;
  tyotorId?: string;
}

export interface RoomsSnapshot {
  ok: boolean;
  error?: string;
  gw?: string;
  agents: Record<string, { conv: string; unread: number }[]>;
  rooms: { conv: string; title?: string; members: number; messages: number }[];
  box?: string;
  /** handle -> matched; false = Parley downgraded it to the bare box id */
  identity: Record<string, boolean>;
  batched: boolean;
}

export interface RemoteSession { socket?: string; tmux: string; attached: boolean; cwd: string; command: string; name?: string; agent?: string; host?: string }
export interface RemoteBox { host: string; sessions: RemoteSession[]; error?: string }
