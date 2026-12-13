export interface Profile {
  id: string;
  label: string;
  command: string;
  args: string[];
  /** contains {sid} => AgentDeck preassigns the session id */
  newArgs: string[];
  resumeArgs: string[];
  resumeLastArgs: string[];
}

import type { LNode } from "./layout";

export interface Workspace {
  id: string;
  name: string;
  /** legacy grid hint; layout tree wins */
  cols: number;
  /** Terminator-style split tree (saved => exact layout restored) */
  layout?: LNode;
}

export type Broadcast = "off" | "group" | "workspace" | "all";

export interface Session {
  id: string;
  /** display name, also the tmux session base and the default Parley handle */
  name: string;
  /** Parley handle (PARLEY_AGENT); defaults to name */
  agent?: string;
  /** profile id, or "shell" / "attach" */
  profile: string;
  workspaceId: string;
  group: string;
  cwd: string;
  args: string[];
  /** the agent's own conversation id (claude/codex/pi …) */
  sessionId?: string;
  launchedBefore?: boolean;
  autostart: boolean;
  tmuxName?: string;
  /** role brief; sent only when the agent has to start fresh */
  job?: string;
  rooms: string[];
  startup?: string;
  order: number;
  /** stopped to save memory; Restore all leaves it asleep, ▶ wakes it (resume) */
  hibernated?: boolean;
}

export type Target = "focused" | "selected" | "group" | "workspace" | "all";

export interface ToolButton {
  label: string;
  /** text to type; {input} prompts, {name} {agent} {group} {room} are substituted */
  text: string;
  ask?: string;
  submit: boolean;
  /** special actions instead of typing */
  action?: "rejoin-rooms" | "interrupt";
  target?: Target;
}

export interface Settings {
  backend: "tmux" | "pty";
  tmuxSocket: string;
  shell: string;
  keepShell: boolean;
  restoreOnLaunch: boolean;
  staggerMs: number;
  autoJoinRooms: boolean;
  joinTemplate: string;
  fontSize: number;
  fontFamily: string;
  /** xterm lines per pane; keep small — tmux / agent resume hold the real history */
  scrollback: number;
  /** stop agents idle this many minutes (0 = never); they resume on demand */
  autoHibernateMin: number;
}

export interface AppState {
  version: 1;
  workspaces: Workspace[];
  sessions: Session[];
  profiles: Profile[];
  toolbar: ToolButton[];
  settings: Settings;
  activeWorkspace?: string;
  ui: { toolbarX: number; toolbarY: number; toolbarTarget: Target; toolbarCollapsed: boolean; broadcast: Broadcast; sidebar: boolean };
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
}

export interface TmuxSession {
  name: string;
  windows: number;
  attached: boolean;
  cwd: string;
  agentdeckId?: string;
}
