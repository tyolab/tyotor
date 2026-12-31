import type { AppState, Profile, Project, ToolButton } from "./types";

/**
 * Agent profiles: pure data, editable in Settings. Placeholders {sid} {name} {agent} {cwd}.
 * Verified against: claude 2.1, codex 0.177, gemini, opencode, kimi, pi (see docs/ARCHITECTURE.md §4).
 */
export const DEFAULT_PROFILES: Profile[] = [
  {
    id: "claude", label: "Claude Code", command: "claude", args: [],
    newArgs: ["--session-id", "{sid}", "-n", "{name}"],
    resumeArgs: ["--resume", "{sid}", "-n", "{name}"],
    resumeLastArgs: ["--continue", "-n", "{name}"],
    forkArgs: ["--resume", "{fork}", "--fork-session", "--session-id", "{sid}", "-n", "{name}"],
  },
  {
    id: "codex", label: "Codex", command: "codex", args: [],
    newArgs: [],
    resumeArgs: ["resume", "{sid}"],
    resumeLastArgs: ["resume", "--last"],
    forkArgs: ["fork", "{fork}"],
  },
  {
    id: "gemini", label: "Gemini CLI", command: "gemini", args: [],
    newArgs: ["--session-id", "{sid}"],
    resumeArgs: ["--resume", "{sid}"],
    resumeLastArgs: ["--resume", "latest"],
  },
  {
    id: "opencode", label: "opencode", command: "opencode", args: [],
    newArgs: [], resumeArgs: ["--session", "{sid}"], resumeLastArgs: ["--continue"],
  },
  {
    id: "kimi", label: "Kimi", command: "kimi", args: [],
    newArgs: [], resumeArgs: ["--session", "{sid}"], resumeLastArgs: ["--continue"],
  },
  {
    id: "pi", label: "pi", command: "pi", args: [],
    newArgs: ["--session-id", "{sid}", "-n", "{name}"],
    resumeArgs: ["--session-id", "{sid}", "-n", "{name}"],
    resumeLastArgs: ["--continue"],
  },
  {
    id: "aider", label: "aider", command: "aider", args: [],
    newArgs: [], resumeArgs: [], resumeLastArgs: ["--restore-chat-history"],
  },
];

/** Floating command bar. Parley slash commands first; edit freely in Settings. */
export const DEFAULT_TOOLBAR: ToolButton[] = [
  { label: "Join", text: "/join {input}", ask: "Room to join", submit: true },
  { label: "Say", text: "/say {input}", ask: "room message…", submit: true },
  { label: "Catch up", text: "/catchup", submit: true },
  { label: "Join intended rooms", text: "", action: "join-intended", submit: true },
  { label: "👁 Watch", text: "", action: "watch-on", submit: false },
  { label: "Unwatch", text: "", action: "watch-off", submit: false },
  { label: "Who am I", text: "Your Parley handle is {agent} and your name is {name}. Confirm in one line.", submit: true },
  { label: "Continue", text: "continue", submit: true },
  { label: "Esc", text: "", action: "interrupt", submit: false },
];

export function defaultState(): AppState {
  return {
    version: 1,
    workspaces: [{ id: "ws-1", name: "Default", cols: 0 }],
    projects: [{ id: "pj-1", name: "Default", workspaceId: "ws-1", isDefault: true, cwd: "", order: 0 }],
    sessions: [],
    windows: [],
    profiles: DEFAULT_PROFILES,
    toolbar: DEFAULT_TOOLBAR,
    settings: {
      backend: "tmux",
      tmuxSocket: "tyotor",
      shell: "",
      keepShell: true,
      restoreOnLaunch: true,
      staggerMs: 400,
      joinTemplate: "/join {room}",
      parleyGw: "",
      parleyToken: "",
      parleyCheckin: false,
      watchPrompt:
        "[tyotor watch] New Parley message(s) in {rooms}. Catch up on those rooms now (newest first) and reply in the room only where you are addressed or your role is needed. If nothing needs you, do not post — just say \"nothing for me\".",
      watchMinSec: 60,
      watchMaxPerHour: 12,
      waitPatterns: [
        "Do you want to (proceed|make this edit|create|run|allow|overwrite|delete)",
        "❯\\s*1\\.\\s*Yes",
        "\\((y/n|Y/n|y/N)\\)|\\[(y/N|Y/n)\\]",
        "Allow (this )?command\\?|Approve (this|the) (command|change|action)",
        "Press Enter to (confirm|continue|approve)",
        "Waiting for (your )?(approval|confirmation|input)",
      ],
      defaultArgs: {
        claude: ["--dangerously-skip-permissions"],
        codex: ["--dangerously-bypass-approvals-and-sandbox", "--no-alt-screen"],
      },
      fontSize: 13,
      scrollback: 1500,
      autoHibernateMin: 0,
      fontFamily: "'JetBrains Mono', 'DejaVu Sans Mono', monospace",
    },
    activeWorkspace: "ws-1",
    ui: { toolbarX: -1, toolbarY: -1, toolbarTarget: "focused", toolbarCollapsed: false, broadcast: "off", sidebar: true, sideView: "tabs" },
  };
}

/** Fill in fields added in newer versions without clobbering user edits. */
export function migrate(s: Partial<AppState>): AppState {
  const d = defaultState();
  const out: AppState = { ...d, ...s, settings: { ...d.settings, ...(s.settings || {}) }, ui: { ...d.ui, ...(s.ui || {}) } } as AppState;
  const have = new Set(out.profiles.map((p) => p.id));
  for (const p of DEFAULT_PROFILES) if (!have.has(p.id)) out.profiles.push(p);
  // fork templates arrived later: give them to the stock profiles the user still has unchanged commands for
  for (const p of out.profiles) {
    const d0 = DEFAULT_PROFILES.find((x) => x.id === p.id);
    if (d0?.forkArgs && !p.forkArgs && p.command === d0.command) p.forkArgs = d0.forkArgs;
  }
  if (!out.toolbar.some((b) => b.action === "watch-on"))
    out.toolbar.push(...DEFAULT_TOOLBAR.filter((b) => b.action === "watch-on" || b.action === "watch-off"));
  for (const b of out.toolbar) if ((b.action as string) === "rejoin-rooms") (b.action = "join-intended"), (b.label = "Join intended rooms");
  if (!out.workspaces.length) out.workspaces = d.workspaces;
  if (!out.settings.defaultArgs) out.settings.defaultArgs = d.settings.defaultArgs;
  // codex prints inline (keeps its history in the terminal / tmux scrollback): new codex agents get --no-alt-screen, once
  const done = new Set(out.migrations ?? []);
  if (!done.has("codex-inline")) {
    const c = out.settings.defaultArgs.codex;
    if (c && !c.includes("--no-alt-screen")) c.push("--no-alt-screen");
    out.migrations = [...done, "codex-inline"];
  }
  if (!out.settings.waitPatterns?.length) out.settings.waitPatterns = d.settings.waitPatterns;
  out.sessions = out.sessions.map((x, i) => Object.assign({ rooms: [], args: [], autostart: true, order: i }, x));
  // hierarchy: every workspace has a default project; every session belongs to a project
  out.projects = out.projects ?? [];
  for (const w of out.workspaces) ensureDefaultProject(out, w.id);
  for (const s of out.sessions) {
    const p = out.projects.find((x) => x.id === s.projectId);
    if (!p || p.workspaceId !== s.workspaceId) s.projectId = ensureDefaultProject(out, s.workspaceId).id;
  }
  out.projects = out.projects.filter((p) => out.workspaces.some((w) => w.id === p.workspaceId));
  out.windows = (out.windows ?? []).filter((w) => (w.kind === "project" ? out.projects : out.workspaces).some((x) => x.id === w.target));
  return out;
}

/** "mybox-agent-backend#2" -> "backend"; "alice" -> "alice". */
export function groupFromHandle(h?: string): string {
  if (!h) return "imported";
  const base = h.replace(/#\d+$/, "");
  const parts = base.split("-").filter(Boolean);
  return parts[parts.length - 1] || "imported";
}

export function ensureDefaultProject(st: AppState, workspaceId: string): Project {
  let p = st.projects.find((x) => x.workspaceId === workspaceId && x.isDefault);
  if (!p) {
    p = { id: `pj-${Math.random().toString(36).slice(2, 10)}`, name: "Default", workspaceId, isDefault: true, cwd: "", order: -1 };
    st.projects.push(p);
  }
  return p;
}

/** "/home/me/code/website" -> "website" */
export const baseName = (p: string) => p.replace(/\/+$/, "").split("/").pop() || p;
