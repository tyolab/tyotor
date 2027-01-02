import "@xterm/xterm/css/xterm.css";
import "./style.css";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { ImageAddon } from "@xterm/addon-image";
import { SearchAddon } from "@xterm/addon-search";
import { Channel, invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { cursorPosition, getCurrentWindow, LogicalPosition, LogicalSize, monitorFromPoint, primaryMonitor } from "@tauri-apps/api/window";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import type { TeamTemplate, TemplateAgent, AppState, Broadcast, Imported, LiveAgent, Peek, Project, ViewMode, WinView, RoomsSnapshot, Session, Target, TLayout, TmuxSession, ToolButton, Workspace } from "./types";
import * as L from "./layout";
import * as Cron from "./cron";
import type { Schedule, Trigger, RemoteSession, RemoteBox } from "./types";
import { baseName, defaultState, ensureDefaultProject, groupFromHandle, migrate } from "./defaults";
import { h, modal, ask, toast } from "./ui";

// ---------------------------------------------------------------- state

let S: AppState = defaultState();
let HOME = "";
const uid = (p: string) => `${p}-${Math.random().toString(36).slice(2, 10)}`;

interface Runtime {
  /** created on start, disposed on stop/hibernate — stopped panes cost ~nothing */
  term?: Terminal;
  fit?: FitAddon;
  search?: SearchAddon;
  pane: HTMLElement;
  body: HTMLElement;
  running: boolean;
  status: "idle" | "busy" | "exited" | "stopped" | "starting" | "hibernated" | "waiting";
  /** Parley didn't confirm this pane's identity (gateway down / refused); retried every 90 s */
  unverified?: boolean;
  /** output triggers: lines already handled, last firing per trigger, the chip shown */
  trigSeen?: Map<string, number>;
  trigAt?: number;
  trigLast?: Record<string, number>;
  trigHit?: { label: string; line: string; at: number };
  /** a prompt on screen is waiting for a human (permission dialog, y/n…) */
  waiting?: boolean;
  idleSince: number;
  /** when the current output-based busy spell began */
  busySince?: number;
  /** last time the user typed into this pane — watch never types over a human */
  lastInput: number;
  /** watch bookkeeping */
  wakes: number[];
  wakeUnread: number;
  backoff: number;
  watchPaused?: string;
  /** OSC 133 prompt marks (pty backend; tmux handles its own) + last exit status */
  prompts: import("@xterm/xterm").IMarker[];
  lastExit?: number;
  lastNotify: number;
  /** an attention event went out and has not been cleared yet */
  attnOpen?: boolean;
  lastOut: number;
  mode?: string;
  attention: boolean;
  live?: LiveAgent;
}
const RT = new Map<string, Runtime>();
const selected = new Set<string>();
let focusedId: string | undefined;
let zoomedId: string | undefined;

// ---------------------------------------------------------------- windows
// One process, several OS windows: "main" plus pop-outs that each show one workspace or one
// project. Every session is shown (and its pty owned) by exactly one window.

const ME = getCurrentWindow();
const LABEL = ME.label;
const VIEW: { kind: "main" | "workspace" | "project"; target?: string } = (() => {
  const v = new URLSearchParams(location.search).get("view");
  const [kind, target] = (v || "").split(":");
  return kind === "workspace" || kind === "project" ? { kind, target } : { kind: "main" };
})();

function ownerOf(s: Session): string {
  const wins = S.windows || [];
  return (
    wins.find((w) => w.kind === "project" && w.target === s.projectId)?.label ||
    wins.find((w) => w.kind === "workspace" && w.target === s.workspaceId)?.label ||
    "main"
  );
}
const mine = (s: Session) => ownerOf(s) === LABEL;

/** whose split tree holds this session: its project's (if popped out) or its workspace's */
function host(s: Session): { layout?: L.LNode } | undefined {
  return (S.windows || []).some((w) => w.kind === "project" && w.target === s.projectId) ? proj(s.projectId) : ws(s.workspaceId);
}

let saveTimer: number | undefined;
function save() {
  clearTimeout(saveTimer);
  saveTimer = window.setTimeout(saveNow, 400);
}
/** The "Default" workspace always sits last; new workspaces land before it. */
function keepDefaultLast() {
  const i = S.workspaces.findIndex((w) => w.name.toLowerCase() === "default");
  if (i >= 0 && i !== S.workspaces.length - 1) S.workspaces.push(...S.workspaces.splice(i, 1));
}

/** persist + tell the other windows (they merge in place) */
function saveNow() {
  clearTimeout(saveTimer);
  keepDefaultLast();
  reachSoon();
  invoke("save_state", { state: S }).catch((e) => toast(`save failed: ${e}`));
  emit("state-sync", { from: LABEL, state: S });
}

// Reach Sessions reads @reach_label / @reach_path / @reach_activity from each tmux session.
// Only changes are sent, batched into one tmux call.
const reachSent = new Map<string, string>();
const reachAct = new Map<string, number>();
let reachTimer = 0;
function reachSoon() {
  clearTimeout(reachTimer);
  reachTimer = window.setTimeout(reachFlush, 1500);
}
/** the agent did something real (started, or went busy/idle): not a repaint */
function reachTouch(id: string) {
  reachAct.set(id, Math.floor(Date.now() / 1000));
  reachSoon();
}
/** A busy/idle change. `real` = from the agent's own status file. Without one, output is all
 *  we have, and a repaint (attach, resize) is a short burst: only a busy spell of 6 s or
 *  more counts as activity. */
function reachStatus(id: string, rt: Runtime, was: string, real: boolean) {
  if (rt.status === "busy") {
    if (was !== "busy") rt.busySince = Date.now();
    if (real) reachTouch(id);
  } else if (was === "busy") {
    if (real || (rt.busySince && Date.now() - rt.busySince >= 6000)) reachTouch(id);
    rt.busySince = undefined;
  }
}
function reachFlush() {
  const items: { tmuxName: string; label?: string; path?: string[]; activity?: number }[] = [];
  for (const s of S.sessions) {
    // only sessions this window runs: their tmux session exists and isn't someone else's to label
    if (!s.tmuxName || s.profile === "attach" || !RT.get(s.id)?.running) continue;
    const path = [S.workspaces.find((w) => w.id === s.workspaceId)?.name ?? "", S.projects.find((p) => p.id === s.projectId)?.name ?? "", s.group ?? ""];
    const key = `${s.tmuxName}\n${s.name}\n${path.join("\n")}`;
    const activity = reachAct.get(s.id);
    const changed = reachSent.get(s.id) !== key;
    if (!changed && activity == null) continue;
    items.push({ tmuxName: s.tmuxName, ...(changed ? { label: s.name, path } : {}), ...(activity != null ? { activity } : {}) });
    reachSent.set(s.id, key);
  }
  reachAct.clear();
  if (items.length) invoke("reach_sync", { items, tmuxSocket: S.settings.tmuxSocket }).catch(() => {});
}

/** Merge another window's state into ours, keeping object identity (closures hold refs). */
function applyRemote(r: AppState, from?: string) {
  const merge = <T extends { id: string }>(cur: T[], next: T[]): T[] =>
    next.map((n) => {
      const o = cur.find((c) => c.id === n.id);
      if (!o) return n;
      for (const k of Object.keys(o)) if (!(k in n)) delete (o as any)[k];
      return Object.assign(o, n);
    });
  S.workspaces = merge(S.workspaces, r.workspaces);
  S.projects = merge(S.projects, r.projects);
  S.sessions = merge(S.sessions, r.sessions);
  const { toolbarX, toolbarY } = S.ui;
  Object.assign(S, { profiles: r.profiles, toolbar: r.toolbar, settings: r.settings, windows: r.windows, ui: { ...r.ui, toolbarX, toolbarY } });
  // The active tab belongs to the main window: it never takes another window's idea of it
  // (that made the main window jump to its first tab whenever another window saved), and
  // the other windows only mirror it so that what they save to disk stays the main one's.
  if (VIEW.kind !== "main" && from === "main") S.activeWorkspace = r.activeWorkspace;
  releaseForeign();
  renderAll();
  adoptMine();
}

/** Drop panes that now belong to another window — without stopping them. */
function releaseForeign() {
  for (const [id, rt] of RT) {
    const s = sess(id);
    if (s && mine(s)) continue;
    if (rt.running) invoke("pty_unbind", { id }).catch(() => {});
    rt.term?.dispose();
    rt.pane.remove();
    RT.delete(id);
  }
}

/** Take over panes of ours that are already running in Rust (pop-out / window closed). */
async function adoptMine() {
  for (const s of S.sessions.filter(mine)) if (!RT.get(s.id)?.running) await start(s, { adoptOnly: true });
}

function winTitle(w: WinView) {
  if (w.kind === "project") {
    const p = proj(w.target);
    return `Tyotor · ${ws(p?.workspaceId)?.name ?? ""} / ${p?.name ?? ""}`;
  }
  return `Tyotor · ${ws(w.target)?.name ?? ""}`;
}

async function placeOnDesktop(title: string, desktop?: number) {
  if (desktop == null) return;
  for (let i = 0; i < 10; i++) {
    await new Promise((r) => setTimeout(r, 400));
    if (await invoke<boolean>("win_desktop_set", { title, desktop })) return;
  }
}

function openWindow(w: WinView) {
  const title = winTitle(w);
  const ww = new WebviewWindow(w.label, {
    url: `index.html?view=${w.kind}:${w.target}`, title,
    width: w.w ?? 1400, height: w.h ?? 900, ...(w.x != null && w.y != null ? { x: w.x, y: w.y } : {}),
    ...(w.quick ? { decorations: false, alwaysOnTop: true, skipTaskbar: true } : {}),
  });
  ww.once("tauri://error", (e) => toast(`window: ${JSON.stringify(e.payload)}`));
  placeOnDesktop(title, w.desktop);
}

/** Give a workspace or a project its own window (agents move without restarting). */
async function popOut(kind: "workspace" | "project", target: string, desktop?: number) {
  S.windows = S.windows || [];
  const ex = S.windows.find((w) => w.kind === kind && w.target === target);
  if (ex) return emit("focus-window", { label: ex.label });
  if (kind === "project" && proj(target)?.isDefault && inProject(target).length === 0) return toast("project is empty");
  const label = `w-${kind}-${target}`.replace(/[^a-zA-Z0-9_-]/g, "_");
  const entry: WinView = { label, kind, target, ...(desktop != null ? { desktop } : {}) };
  if (kind === "project") {
    const p = proj(target)!;
    p.layout = L.reconcile(p.layout, inProject(p.id).map((x) => x.id));
  }
  S.windows.push(entry);
  releaseForeign();
  saveNow();
  renderAll();
  openWindow(entry);
}

// ---- drop-down quick terminal (`tyotor --quick`, bound to a global hotkey in the desktop's settings)

/** top of the monitor the pointer is on: full width, 45% of its height (logical pixels) */
async function quickGeom() {
  let m = null;
  try { const c = await cursorPosition(); m = await monitorFromPoint(c.x, c.y); } catch { /* fall through */ }
  m = m || (await primaryMonitor().catch(() => null));
  if (!m) return { x: 0, y: 0, w: 1400, h: 420 };
  const f = m.scaleFactor || 1;
  return { x: Math.round(m.position.x / f), y: Math.round(m.position.y / f), w: Math.round(m.size.width / f), h: Math.round((m.size.height / f) * 0.45) };
}

/** Show the quick terminal (created on first use: its own workspace with one shell), or hide it if it has the focus. */
async function toggleQuick(desktop?: number) {
  if (VIEW.kind !== "main") return;
  let w = S.workspaces.find((x) => x.quick);
  if (!w) {
    w = { id: uid("ws"), name: "Quick", cols: 0, quick: true };
    S.workspaces.push(w);
    defProject(w.id);
  }
  if (!inWs(w.id).length) {
    const sh: Session = { id: uid("s"), name: "quick", profile: "shell", workspaceId: w.id, projectId: defProject(w.id).id, group: "", cwd: HOME, args: [], autostart: true, rooms: [], order: Date.now() };
    S.sessions.push(sh);
    w.layout = L.split(w.layout, undefined, sh.id, "row");
  }
  S.windows = S.windows || [];
  let entry = S.windows.find((x) => x.kind === "workspace" && x.target === w!.id);
  const win = entry ? await WebviewWindow.getByLabel(entry.label) : null;
  const g = await quickGeom();
  if (win && entry) {
    if ((await win.isVisible()) && (await win.isFocused())) return void win.hide();
    await win.setPosition(new LogicalPosition(g.x, g.y));
    await win.setSize(new LogicalSize(g.w, entry.h ?? g.h)); // keeps the height you dragged it to
    await win.show();
    if (desktop != null) await invoke("win_desktop_set", { title: winTitle(entry), desktop }).catch(() => {});
    return void win.setFocus();
  }
  if (!entry) {
    entry = { label: `w-workspace-${w.id}`.replace(/[^a-zA-Z0-9_-]/g, "_"), kind: "workspace", target: w.id, quick: true, mode: "split" };
    S.windows.push(entry);
  }
  Object.assign(entry, { quick: true, x: g.x, y: g.y, w: g.w, h: entry.h ?? g.h, ...(desktop != null ? { desktop } : {}) });
  releaseForeign();
  saveNow();
  renderAll();
  openWindow(entry);
}

// ---- second launch of `tyotor` (single instance): a window on the desktop it was launched on
interface OpenReq { workspace?: string; project?: string; new?: boolean; quick?: boolean; desktop?: number }

async function openOrMove(kind: "workspace" | "project", target: string, desktop?: number) {
  const ex = (S.windows || []).find((w) => w.kind === kind && w.target === target);
  if (ex) {
    if (desktop != null && ex.desktop !== desktop) {
      ex.desktop = desktop;
      await invoke("win_desktop_set", { title: winTitle(ex), desktop });
      save();
    }
    return void emit("focus-window", { label: ex.label });
  }
  await popOut(kind, target, desktop);
}

async function handleOpenWindow(r: OpenReq, firstLaunch: boolean) {
  if (VIEW.kind !== "main") return; // the main window coordinates
  if (r.quick) return toggleQuick(r.desktop);
  const find = <T extends { id: string; name: string }>(xs: T[], n: string) =>
    xs.find((x) => x.id === n) || xs.find((x) => x.name.toLowerCase() === n.toLowerCase());
  if (r.project) {
    let p = find(S.projects, r.project);
    if (!p) {
      // new project: its own workspace, directory found on disk (e.g. ~/code/website)
      const cwd = (await invoke<string | null>("find_project_dir", { name: r.project })) || "";
      // --workspace given: the project goes there (made if new); else its own workspace
      let w = r.workspace ? find(S.workspaces, r.workspace) : undefined;
      if (!w) {
        w = { id: uid("ws"), name: r.workspace || r.project, cols: 0 };
        S.workspaces.push(w);
        defProject(w.id);
      }
      p = { id: uid("pj"), name: r.project, workspaceId: w.id, cwd, profile: "claude", order: Date.now() };
      S.projects.push(p);
      invoke("desktop_notify", { title: "Tyotor", body: `New project "${r.project}"${cwd ? " in " + cwd : ""}. Add agents with + Agent.` });
    }
    return openOrMove("project", p.id, r.desktop);
  }
  if (r.workspace) {
    let w = find(S.workspaces, r.workspace);
    if (!w) (w = { id: uid("ws"), name: r.workspace, cols: 0 }), S.workspaces.push(w), defProject(w.id);
    return openOrMove("workspace", w.id, r.desktop);
  }
  if (firstLaunch && !r.new) return; // a plain first launch *is* the main window
  // plain second launch: a new, empty workspace in its own window on that desktop
  let n = (r.desktop ?? 0) + 1, name = `Desktop ${n}`;
  while (S.workspaces.some((w) => w.name === name)) name = `Desktop ${n}-${Math.random().toString(36).slice(2, 4)}`;
  const w: Workspace = { id: uid("ws"), name, cols: 0 };
  S.workspaces.push(w);
  defProject(w.id);
  await popOut("workspace", w.id, r.desktop);
}

// ---- `tyotor add`: an existing conversation onto the deck (main window coordinates)
interface AddReq { project: string; workspace?: string; name: string; sid?: string; handle?: string; cwd?: string; projectDir?: string;
  group?: string; profile?: string; rooms?: string; args?: string; job?: string; start?: boolean; hibernated?: boolean }

async function addSessionReq(r: AddReq) {
  if (VIEW.kind !== "main") return;
  let p = S.projects.find((x) => x.name.toLowerCase() === r.project.toLowerCase() && !x.isDefault);
  if (!p) {
    const cwd = r.projectDir || (await invoke<string | null>("find_project_dir", { name: r.project })) || "";
    let w = S.workspaces.find((x) => x.name.toLowerCase() === (r.workspace || r.project).toLowerCase());
    if (!w) (w = { id: uid("ws"), name: r.workspace || r.project, cols: 0 }), S.workspaces.push(w), defProject(w.id);
    p = { id: uid("pj"), name: r.project, workspaceId: w.id, cwd, profile: "claude", order: Date.now() };
    S.projects.push(p);
  }
  if (r.projectDir) p.cwd = r.projectDir;
  const fields = {
    name: r.name, agent: r.handle || undefined, profile: r.profile || "claude", workspaceId: p.workspaceId, projectId: p.id,
    group: r.group || "", cwd: r.cwd || p.cwd || HOME,
    // new agent without explicit args → the profile's default args (dangerous mode by default)
    args: (r.args || (!r.sid ? (S.settings.defaultArgs?.[r.profile || "claude"] ?? []).join(" ") : "")).split(/\s+/).filter(Boolean),
    rooms: (r.rooms || "").split(",").map((x) => x.trim()).filter(Boolean), job: r.job || undefined,
  };
  // with a sid: that conversation; without: a new agent, matched by name within the project
  let s = r.sid ? S.sessions.find((x) => x.sessionId === r.sid) : S.sessions.find((x) => x.name === r.name && x.projectId === p!.id);
  // an agent that prints inline keeps its history in tmux: the wheel has to reach tmux
  if (!s && fields.args.includes("--no-alt-screen")) (fields as Partial<Session>).mouse = true;
  if (s) Object.assign(s, fields);
  else {
    // imported asleep (💤): listed and resumable, but not started — saves memory
    // no --handle: derive one in this machine's Parley namespace, or start() refuses the agent
    s = { id: uid("s"), ...fields, agent: fields.agent || (fields.profile === "shell" ? undefined : handleFor(r.name)), sessionId: r.sid || undefined, launchedBefore: !!r.sid, autostart: true, order: Date.now(), hibernated: !!r.hibernated };
    S.sessions.push(s);
  }
  saveNow();
  renderAll();
  toast(`added ${r.name} to ${p.name}`);
  if (r.start) emit("start-session", { id: s.id });
}
/** create a project (in its own workspace) if missing, set its folder */
async function addProjectReq(r: { project: string; projectDir?: string; workspace?: string }) {
  if (VIEW.kind !== "main") return;
  let p = S.projects.find((x) => x.name.toLowerCase() === r.project.toLowerCase() && !x.isDefault);
  if (!p) {
    let w = S.workspaces.find((x) => x.name.toLowerCase() === (r.workspace || r.project).toLowerCase());
    if (!w) (w = { id: uid("ws"), name: r.workspace || r.project, cols: 0 }), S.workspaces.push(w), defProject(w.id);
    p = { id: uid("pj"), name: r.project, workspaceId: w.id, cwd: r.projectDir || "", profile: "claude", order: Date.now() };
    S.projects.push(p);
  } else if (r.projectDir) p.cwd = r.projectDir;
  saveNow();
  renderAll();
}

listen<{ id: string }>("start-session", (ev) => {
  const s = sess(ev.payload.id);
  if (s && mine(s) && !RT.get(s.id)?.running) start(s);
});

/** Move a whole project (and its agents) into another workspace. */
function moveProject(p: Project, wid: string) {
  p.workspaceId = wid;
  for (const x of inProject(p.id)) {
    const from = ws(x.workspaceId);
    if (from) from.layout = L.remove(from.layout, x.id);
    x.workspaceId = wid;
  }
  save();
  renderAll();
  adoptMine();
}

function bringProjectMenu(e: MouseEvent, wid: string) {
  const others = S.projects.filter((p) => p.workspaceId !== wid && (!p.isDefault || inProject(p.id).length));
  if (!others.length) return toast("no other projects");
  menu(e, others.map((p) => [`${ws(p.workspaceId)?.name} / ${p.name} (${inProject(p.id).length})`, () =>
    p.isDefault ? bringAgents(inProject(p.id), wid) : moveProject(p, wid)] as [string, () => void]));
}

/** default projects can't move (every workspace keeps one), so bring their agents instead */
function bringAgents(list: Session[], wid: string) {
  list.forEach((x) => moveTo(x, wid));
  save();
  renderAll();
  adoptMine();
}

listen<{ from: string; state: AppState }>("state-sync", (ev) => {
  if (ev.payload.from !== LABEL) applyRemote(ev.payload.state, ev.payload.from);
});
listen<{ label: string }>("focus-window", async (ev) => {
  if (ev.payload.label === LABEL) await ME.unminimize(), await ME.show(), await ME.setFocus();
});
listen<{ id: string }>("focus-session", async (ev) => {
  const s = sess(ev.payload.id);
  if (s && mine(s)) setFocus(s.id), await ME.unminimize(), await ME.show(), await ME.setFocus();
});
listen("restore-all", () => restoreAll());

const ws = (id?: string) => S.workspaces.find((w) => w.id === id);
const sess = (id?: string) => S.sessions.find((s) => s.id === id);
const inWs = (wid: string) => S.sessions.filter((s) => s.workspaceId === wid).sort((a, b) => a.order - b.order);
/** the handle typed in the dialog (what the user wants this agent to be called) */
const wanted = (s: Session) => s.agent || s.name;
/** the handle the agent actually runs under: Parley's last check-in answer, else `wanted` */
const handle = (s: Session) => s.liveHandle || wanted(s);
/** stable Parley identity: no #N badge */
const realId = (s: Session) => s.realId || wanted(s).replace(/#\d+$/, "");
const parleyAuth = () => ({ gw: S.settings.parleyGw || null, token: S.settings.parleyToken || null });

/** Parley real-id shape for a name: "<box>-agent-<slug>" ("Backend API" → "mybox-agent-backend-api"). */
function handleFor(name: string): string {
  const slug = name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
  const box = ROOMS.box || "";
  if (!box) return slug;
  return slug.startsWith(`${box}-`) ? slug : `${box}-agent-${slug.replace(/^agent-/, "")}`;
}

// ---- hierarchy helpers: Workspace → Project → Group → Session
const proj = (id?: string) => S.projects.find((p) => p.id === id);
const projectsIn = (wid: string) =>
  S.projects.filter((p) => p.workspaceId === wid).sort((a, b) => (a.isDefault ? -1 : b.isDefault ? 1 : a.order - b.order));
const inProject = (pid: string) => S.sessions.filter((s) => s.projectId === pid).sort((a, b) => a.order - b.order);
const defProject = (wid: string) => ensureDefaultProject(S, wid);
/** project in `wid` for this directory, created (named after the dir) if `create` */
function projectByCwd(wid: string, cwd: string, create = true): Project {
  const hit = S.projects.find((p) => p.workspaceId === wid && p.cwd && p.cwd === cwd);
  if (hit || !create || !cwd) return hit || defProject(wid);
  const p: Project = { id: uid("pj"), name: baseName(cwd), workspaceId: wid, cwd, order: Date.now() };
  S.projects.push(p);
  return p;
}

// ---------------------------------------------------------------- terminals

function ensureRuntime(s: Session): Runtime {
  let rt = RT.get(s.id);
  if (rt) return rt;
  const body = h("div", { class: "pane-body" });
  const head = h("header", { class: "pane-head", draggable: "true" });
  head.addEventListener("dragstart", (e) => ((dragType = DT.s), e.dataTransfer!.setData("text/tyotor", s.id)));
  head.addEventListener("dragend", endDrag);
  const pane = h("section", { class: "pane", "data-id": s.id }, [head, body]);
  pane.addEventListener("mousedown", (e) => {
    const sd = SIDE.get(s.id);
    if (sd) sd.keys = !!(e.target as HTMLElement).closest(".side-body");
    setFocus(s.id);
  }, true);
  // dropping a pane on the middle swaps the two; on an edge it splits this pane on that side
  const EDGES = ["drop", "drop-l", "drop-r", "drop-t", "drop-b"];
  const edgeOf = (e: DragEvent) => {
    const r = pane.getBoundingClientRect();
    const x = (e.clientX - r.left) / r.width, y = (e.clientY - r.top) / r.height;
    const d = Math.min(x, 1 - x, y, 1 - y);
    return d > 0.25 ? "" : d === x ? "l" : d === 1 - x ? "r" : d === y ? "t" : "b";
  };
  pane.addEventListener("dragover", (e) => {
    if (!e.dataTransfer!.types.includes("text/tyotor")) return;
    e.preventDefault();
    const edge = edgeOf(e), want = edge ? `drop-${edge}` : "drop";
    if (!pane.classList.contains(want)) pane.classList.remove(...EDGES), pane.classList.add(want);
  });
  pane.addEventListener("dragleave", () => pane.classList.remove(...EDGES));
  pane.addEventListener("drop", (e) => {
    pane.classList.remove(...EDGES);
    const other = sess(e.dataTransfer!.getData("text/tyotor"));
    if (!other || other.id === s.id) return;
    const edge = edgeOf(e);
    if (edge) {
      if (other.workspaceId !== s.workspaceId) moveTo(other, s.workspaceId, s.id);
      const w = host(s);
      if (w) w.layout = L.split(L.remove(w.layout, other.id), s.id, other.id, edge === "l" || edge === "r" ? "row" : "column", edge === "l" || edge === "t");
    } else if (other.workspaceId !== s.workspaceId) moveTo(other, s.workspaceId, s.id);
    else L.swap(host(s)?.layout, other.id, s.id);
    save();
    renderStage();
  });
  new ResizeObserver(() => fitSoon(s.id)).observe(body);
  rt = { pane, body, running: false, status: s.hibernated ? "hibernated" : "stopped", lastOut: 0, idleSince: 0, attention: false, lastInput: 0, wakes: [], wakeUnread: 0, backoff: 0, prompts: [], lastNotify: 0 };
  RT.set(s.id, rt);
  placeholder(s);
  return rt;
}

/** Lightweight stand-in for a pane with no live terminal. */
function placeholder(s: Session) {
  const rt = RT.get(s.id)!;
  const msg = s.hibernated ? "💤 hibernated — memory freed" : rt.status === "exited" ? "process exited" : "not running";
  rt.body.replaceChildren(h("div", { class: "ph-body" }, [
    h("div", { class: "ph-name" }, [s.name]),
    h("div", { class: "hint" }, [`${msg} · ${s.profile}${s.sessionId ? " · " + s.sessionId.slice(0, 8) : ""}`]),
    h("button", { class: "primary", onclick: () => start(s) }, [s.sessionId ? "▶ Resume" : "▶ Start"]),
  ]));
}

/** Tell the pty its size in cells and in pixels (the pixel size is what inline images are scaled by). */
function ptyResize(id: string, term: Terminal) {
  const scr = term.element?.querySelector(".xterm-screen") as HTMLElement | null;
  invoke("pty_resize", { id, cols: term.cols, rows: term.rows, pxW: Math.min(65535, Math.round(scr?.clientWidth || 0)), pxH: Math.min(65535, Math.round(scr?.clientHeight || 0)) }).catch(() => {});
}
/** Inline images (Sixel, iTerm2): what agents use for image previews. Stored pixels are capped per terminal. */
const imageAddon = () => new ImageAddon({ storageLimit: 48, sixelSizeLimit: 25000000 });

function ensureTerm(s: Session): Terminal {
  const rt = RT.get(s.id)!;
  if (rt.term) return rt.term;
  const term = new Terminal({
    fontSize: S.settings.fontSize,
    fontFamily: S.settings.fontFamily,
    scrollback: S.settings.scrollback,
    cursorBlink: false, // a blinking cursor in 40 panes is 40 timers
    theme: { background: "#0f1218", foreground: "#d8dee9", cursor: "#5fd7af", selectionBackground: "#33415580" },
  });
  const fit = new FitAddon();
  term.loadAddon(fit);
  term.loadAddon(new WebLinksAddon());
  term.loadAddon(imageAddon());
  const search = new SearchAddon();
  term.loadAddon(search);
  rt.search = search;
  rt.body.replaceChildren();
  term.open(rt.body);
  term.onData((d) => {
    rt.lastInput = Date.now();
    for (const t of broadcastTargets(s)) invoke("pty_write", { id: t.id, data: d }).catch(() => {});
  });
  term.onResize(() => rt.running && ptyResize(s.id, term));
  term.attachCustomKeyEventHandler((e) => {
    if (e.type !== "keydown") return true;
    // our tmux server's console keys — never send them from the GUI
    if (e.code === "F12" || (e.altKey && e.code === "Digit0") || (e.ctrlKey && e.code === "BracketRight")) return false;
    if (e.ctrlKey && e.shiftKey && e.code === "KeyC") {
      e.preventDefault();
      copyText(cleanCopy(term.getSelection()));
      return false;
    }
    // Ctrl+V / Ctrl+Shift+V: an image on the clipboard (screenshot) is saved to /tmp/tyotor-paste
    // and its path pasted — Claude Code attaches images from pasted paths. Otherwise
    // Ctrl+Shift+V pastes text and plain Ctrl+V goes to the app as usual (^V).
    if (e.ctrlKey && !e.altKey && e.code === "KeyV") {
      e.preventDefault(); // stop WebKit's own paste too, or the text lands twice
      const shift = e.shiftKey;
      invoke<string | null>("clipboard_image_save").then((p) => {
        if (p) {
          term.paste(p);
          flashCopied(rt.pane, "image pasted");
        } else if (shift) {
          invoke<string>("clipboard_read").then((t) => term.paste(cleanPaste(t))).catch(() => toast("clipboard is empty"));
        } else {
          invoke("pty_write", { id: s.id, data: "\x16" }).catch(() => {});
        }
      });
      return false;
    }
    return !globalKey(e);
  });
  // Plain right-click belongs to the terminal / the agent (Claude Code uses it); Shift (or Alt)
  // + right-click opens Tyotor's pane menu. With a selection, right-click copies it.
  term.element?.addEventListener("contextmenu", (e) => {
    if (e.shiftKey || e.altKey) return paneMenu(e, s);
    e.preventDefault(); // no WebKit menu; the click itself already reached the terminal/app
    if (term.hasSelection()) {
      copyText(cleanCopy(term.getSelection()));
      term.clearSelection();
      flashCopied(rt.pane);
    }
  });
  // native pastes (middle-click primary selection, Ctrl+V) go through xterm's textarea: clean them
  term.element?.addEventListener("paste", (e) => {
    const t = (e as ClipboardEvent).clipboardData?.getData("text/plain");
    if (t == null) return;
    const c = cleanPaste(t);
    if (c === t) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    term.paste(c);
  }, true);
  // OSC 52: apps (and tmux on copy) put text on the clipboard through the terminal
  term.parser.registerOscHandler(52, (data) => {
    const b64 = data.slice(data.indexOf(";") + 1);
    if (b64 && b64 !== "?") {
      try {
        const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
        const txt = cleanCopy(new TextDecoder().decode(bytes));
        copyText(txt);
        flashCopied(rt.pane);
      } catch { /* malformed */ }
    }
    return true;
  });
  // Terminal notifications as Ghostty/Kitty/iTerm2 do them: OSC 9, OSC 777;notify, OSC 99, bell.
  term.parser.registerOscHandler(9, (d) => (d.startsWith("4;") || notifyPane(s, s.name, d, "osc9"), true));
  term.parser.registerOscHandler(777, (d) => {
    const [k, title, ...body] = d.split(";");
    if (k === "notify") notifyPane(s, title || s.name, body.join(";") || title, "osc777");
    return true;
  });
  term.parser.registerOscHandler(99, (d) => (notifyPane(s, s.name, d.slice(d.indexOf(";") + 1), "osc99"), true));
  term.onBell(() => notifyPane(s, s.name, "🔔", "bell"));
  // Shell integration (OSC 133): prompt marks for jumping + last exit status.
  term.parser.registerOscHandler(133, (d) => {
    if (d.startsWith("A")) {
      const m = term.registerMarker(0);
      if (m) rt.prompts.push(m), rt.prompts.length > 500 && rt.prompts.shift()?.dispose();
    } else if (d.startsWith("D")) {
      const code = parseInt(d.split(";")[1] ?? "", 10);
      if (!isNaN(code) && code !== rt.lastExit) (rt.lastExit = code), renderHeads();
    }
    return true;
  });
  rt.term = term;
  rt.fit = fit;
  return term;
}

function disposeTerm(s: Session) {
  const rt = RT.get(s.id);
  if (!rt?.term) return;
  rt.term.dispose();
  rt.term = rt.fit = rt.search = undefined;
  placeholder(s);
}

const fitTimers = new Map<string, number>();
function fitSoon(id: string) {
  clearTimeout(fitTimers.get(id));
  fitTimers.set(id, window.setTimeout(() => {
    const rt = RT.get(id);
    if (rt?.fit && rt.body.clientWidth > 20 && rt.body.clientHeight > 20) {
      try { rt.fit.fit(); } catch { /* not laid out yet */ }
    }
  }, 30));
}

/** No known conversation id, and another agent of the same kind lives in the same folder: "resume the last
 *  conversation here" would pick up the neighbour's conversation, so such an agent starts a new one instead. */
const sharesDirBlind = (s: Session) =>
  !s.sessionId && S.sessions.some((x) => x.id !== s.id && x.profile === s.profile && (x.cwd || "") === (s.cwd || ""));

async function start(s: Session, opts: { fresh?: boolean; adoptOnly?: boolean } = {}) {
  if (!mine(s)) return emit("focus-session", { id: s.id });
  const rt = ensureRuntime(s);
  const profile = S.profiles.find((p) => p.id === s.profile);
  const kind = s.profile === "shell" ? "shell" : s.profile === "attach" ? "attach" : "agent";
  if (kind === "agent" && !profile) return toast(`${s.name}: unknown profile "${s.profile}"`);
  // Parley anti-spoof: a handle outside the box namespace is silently downgraded to the box id.
  const bx = ROOMS.box;
  if (!opts.adoptOnly && kind === "agent" && bx && !(wanted(s) === bx || wanted(s).startsWith(`${bx}-`))) {
    toast(`${s.name}: Parley handle "${wanted(s)}" must be "${bx}" or start with "${bx}-" — edit the agent`);
    return;
  }
  if (s.hibernated && !opts.adoptOnly) (s.hibernated = false), save();
  const term = ensureTerm(s);
  fitSoon(s.id);
  await new Promise((r) => setTimeout(r, 40));
  // one Channel per invoke: Tauri closes a channel when its Rust side is dropped
  const mkChan = () => {
    const c = new Channel<string>();
    c.onmessage = (d) => {
      term.write(d);
      rt.lastOut = Date.now();
    };
    return c;
  };
  // Already running in Rust (owned by another window a moment ago)? Just take it over.
  if (!opts.fresh && (await invoke<boolean>("pty_rebind", { id: s.id, onData: mkChan(), cols: term.cols, rows: term.rows }))) {
    rt.running = true;
    rt.status = "busy";
    rt.mode = rt.mode || "adopted";
    renderAll();
    if (s.side?.open) sideOpen(s, false);
    return;
  }
  if (opts.adoptOnly) return disposeTerm(s);
  rt.status = "starting";
  if (S.settings.claudeLimits && !LIMITS) await refreshLimits(); // the status-line command needs this program's path
  try {
    const res = await invoke<{ pid?: number; sessionId?: string; mode: string; command: string; tmuxName?: string; identity?: Identity }>("pty_spawn", {
      req: {
        id: s.id, kind, profile, name: s.name, agent: handle(s), realId: realId(s), job: s.job, legacyHandle: s.legacyHandle,
        cwd: s.cwd || HOME, args: [...s.args, ...limitArgs(s, profile)],
        sessionId: s.sessionId, forkOf: s.forkOf, launchedBefore: !!s.launchedBefore && !sharesDirBlind(s), fresh: !!opts.fresh,
        startup: s.startup, tmuxName: s.tmuxName, remote: s.remote, cols: term.cols, rows: term.rows,
        // one waker per pane: if Tyotor watches it, Parley's Stop-hook stays quiet
        env: s.watch?.on ? { PARLEY_STOP_MODE: "off" } : {},
      },
      settings: { ...S.settings, backend: s.backend || S.settings.backend },
      onData: mkChan(),
    });
    rt.running = true;
    rt.mode = res.mode;
    // the pane may have been laid out while the spawn was in flight; that resize was dropped (not running yet)
    ptyResize(s.id, term);
    rt.status = "busy";
    if (res.sessionId) s.sessionId = res.sessionId;
    if (res.tmuxName) s.tmuxName = res.tmuxName;
    applyIdentity(s, rt, res.identity);
    reachSent.delete(s.id); // (re)created or reattached: send label + path again
    if (res.mode !== "reattach" && res.mode !== "attach") reachTouch(s.id);
    if (s.record) recordApply(s, true);
    if (s.mouse) mouseApply(s);
    s.launchedBefore = true;
    save();
    renderAll();
    // Jobs / rooms only matter when the agent didn't come back with its memory.
    if (kind === "agent" && res.mode !== "reattach") afterStart(s, res.mode);
    if (s.side?.open) sideOpen(s, false);
  } catch (e) {
    rt.status = "exited";
    term.writeln(`\r\n\x1b[31m[tyotor] failed to start: ${e}\x1b[0m`);
    renderAll();
  }
}

interface Identity { verified: boolean; handle?: string; realId: string; negotiated: boolean; legacySent: boolean; error?: string }

/** Parley's answer to the check-in made just before the process started. */
function applyIdentity(s: Session, rt: Runtime, id?: Identity) {
  if (!id) return; // not an agent, Parley not configured, or the agent was already running
  rt.unverified = !id.verified;
  if (!id.verified) {
    invoke("debug_log", { msg: `checkin ${s.name}: ${id.error}` });
    return;
  }
  s.liveHandle = id.handle;
  if (id.negotiated) {
    s.realId = id.realId;
    toast(`${s.name}: "${realId(s)}" is the Parley id now (the requested one is held by another pane)`);
  }
  if (id.legacySent) delete s.legacyHandle;
  refreshRoomsSoon();
}
listen<{ id: string; verified: boolean }[]>("parley-identity", (ev) => {
  for (const c of ev.payload) {
    const rt = RT.get(c.id);
    if (rt) rt.unverified = !c.verified;
  }
  renderHeads();
});

/** Wait until the agent's TUI has drawn and gone quiet. */
async function waitReady(id: string, quietMs = 1500, maxMs = 25000) {
  const t0 = Date.now();
  while (Date.now() - t0 < maxMs) {
    await new Promise((r) => setTimeout(r, 300));
    const rt = RT.get(id);
    if (!rt?.running) return false;
    if (rt.lastOut && Date.now() - rt.lastOut > quietMs) return true;
  }
  return true;
}

/** A brand-new conversation gets its job brief. Rooms are NOT auto-joined: the agent
 *  (or Parley's own settings) decides; use "Join intended rooms" to nudge it. */
async function afterStart(s: Session, mode: string) {
  if (mode !== "new" || !s.job) return;
  if (await waitReady(s.id)) await typeInto(s, s.job, true);
}

/** Type text into a session and (optionally) press Enter separately, so TUIs
 *  don't treat the newline as part of a paste. */
async function typeInto(s: Session, text: string, submit: boolean) {
  if (!RT.get(s.id)?.running) return;
  if (text) await invoke("pty_write", { id: s.id, data: text });
  if (submit) {
    await new Promise((r) => setTimeout(r, 120));
    await invoke("pty_write", { id: s.id, data: "\r" });
  }
}

async function stop(s: Session, terminate: boolean) {
  const rt = RT.get(s.id);
  attentionClear(s.id);
  await invoke("pty_kill", { id: s.id, terminate, tmuxName: s.tmuxName, tmuxSocket: S.settings.tmuxSocket });
  if (rt) {
    rt.running = false;
    rt.status = s.hibernated ? "hibernated" : "stopped";
    rt.live = undefined;
  }
  disposeTerm(s);
  renderAll();
}

/** Free the agent's memory; its conversation is on disk and resumes on ▶. */
async function hibernate(s: Session) {
  if (s.profile === "shell" || s.profile === "attach") return;
  s.hibernated = true;
  save();
  await sideClose(s);
  await stop(s, true);
}

// ---------------------------------------------------------------- side shell

/** A plain terminal in the agent's folder, in a drawer at the bottom of the agent's pane. It is not a deck
 *  entry: hiding it keeps the shell alive, closing it ends the shell, and it opens again on demand. */
interface Side { el: HTMLElement; box: HTMLElement; term?: Terminal; fit?: FitAddon; running: boolean; /** the keyboard goes here, not to the agent */ keys?: boolean }
const SIDE = new Map<string, Side>();
const sideId = (id: string) => `${id}~sh`;
const canSide = (s: Session) => s.profile !== "shell" && s.profile !== "attach";
const sideShown = (id: string) => !!SIDE.get(id)?.el.classList.contains("open");

/** Give the keyboard to the pane's agent, or to its side shell when that was used last. */
function focusTerm(id: string) {
  const sd = SIDE.get(id);
  if (sd?.keys && sd.term && sideShown(id)) sd.term.focus();
  else RT.get(id)?.term?.focus();
}

function sideEl(s: Session): Side {
  let sd = SIDE.get(s.id);
  if (sd) return sd;
  const rt = ensureRuntime(s);
  const box = h("div", { class: "side-body" });
  const grip = h("div", { class: "side-grip", title: "drag to resize" });
  const el = h("div", { class: "side" }, [
    grip,
    h("div", { class: "side-bar" }, [
      h("span", { class: "side-t" }, ["shell"]),
      h("span", { class: "side-cwd" }, [(s.cwd || HOME).replace(HOME, "~")]),
      h("span", { class: "sp" }),
      h("button", { title: "hide (the shell keeps running) · Ctrl+Shift+J", onclick: () => sideToggle(s) }, ["▾"]),
      h("button", { title: "close: end the shell and free its memory", onclick: () => sideClose(s) }, ["✕"]),
    ]),
    box,
  ]);
  el.style.height = `${s.side?.size || 260}px`;
  grip.addEventListener("mousedown", (e) => {
    e.preventDefault();
    const y0 = e.clientY, h0 = el.offsetHeight;
    const move = (ev: MouseEvent) => (el.style.height = `${Math.max(80, Math.min(rt.pane.clientHeight - 120, h0 + y0 - ev.clientY))}px`);
    const up = () => {
      removeEventListener("mousemove", move);
      removeEventListener("mouseup", up);
      s.side = { ...s.side, size: el.offsetHeight };
      save();
    };
    addEventListener("mousemove", move);
    addEventListener("mouseup", up);
  });
  sd = { el, box, running: false };
  const me = sd;
  new ResizeObserver(() => {
    if (me.fit && box.clientWidth > 20 && box.clientHeight > 20) try { me.fit.fit(); } catch { /* not laid out yet */ }
  }).observe(box);
  rt.pane.appendChild(el);
  SIDE.set(s.id, sd);
  return sd;
}

async function sideOpen(s: Session, focus = true) {
  if (!canSide(s) || !mine(s)) return;
  const sd = sideEl(s), id = sideId(s.id);
  if (!s.side?.open) (s.side = { ...s.side, open: true }), save();
  sd.el.classList.add("open");
  if (!sd.term) {
    const term = new Terminal({
      fontSize: S.settings.fontSize, fontFamily: S.settings.fontFamily, scrollback: S.settings.scrollback, cursorBlink: false,
      theme: { background: "#0c0f14", foreground: "#d8dee9", cursor: "#5fd7af", selectionBackground: "#33415580" },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.loadAddon(new WebLinksAddon());
    term.loadAddon(imageAddon());
    term.open(sd.box);
    term.onData((d) => invoke("pty_write", { id, data: d }).catch(() => {}));
    term.onResize(() => sd.running && ptyResize(id, term));
    term.attachCustomKeyEventHandler((e) => {
      if (e.type !== "keydown") return true;
      if (e.code === "F12" || (e.altKey && e.code === "Digit0") || (e.ctrlKey && e.code === "BracketRight")) return false;
      if (e.ctrlKey && e.shiftKey && e.code === "KeyC") return e.preventDefault(), copyText(cleanCopy(term.getSelection())), false;
      if (e.ctrlKey && e.shiftKey && e.code === "KeyV") {
        e.preventDefault();
        invoke<string>("clipboard_read").then((t) => term.paste(cleanPaste(t))).catch(() => toast("clipboard is empty"));
        return false;
      }
      return !globalKey(e);
    });
    term.element?.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      if (term.hasSelection()) (copyText(cleanCopy(term.getSelection())), term.clearSelection(), flashCopied(sd.el));
    });
    sd.term = term;
    sd.fit = fit;
  }
  const term = sd.term;
  try { sd.fit!.fit(); } catch { /* hidden tab: sized when it shows */ }
  await new Promise((r) => setTimeout(r, 40));
  if (!sd.running) {
    const mkChan = () => {
      const c = new Channel<string>();
      c.onmessage = (d) => term.write(d);
      return c;
    };
    try {
      if (!(await invoke<boolean>("pty_rebind", { id, onData: mkChan(), cols: term.cols, rows: term.rows }))) {
        const res = await invoke<{ tmuxName?: string }>("pty_spawn", {
          req: { id, kind: "shell", name: `${s.name} shell`, cwd: s.cwd || HOME, args: [], tmuxName: s.side?.tmuxName, cols: term.cols, rows: term.rows, env: {} },
          settings: { ...S.settings, backend: s.backend || S.settings.backend },
          onData: mkChan(),
        });
        if (res.tmuxName && res.tmuxName !== s.side?.tmuxName) (s.side = { ...s.side, tmuxName: res.tmuxName }), save();
      }
      sd.running = true;
      ptyResize(id, term);
    } catch (e) {
      term.writeln(`\r\n\x1b[31m[tyotor] shell failed to start: ${e}\x1b[0m`);
    }
  }
  if (focus) (sd.keys = true), focusedId === s.id ? term.focus() : setFocus(s.id);
  renderHeads();
}

/** Show or hide the drawer; a hidden shell keeps running. */
function sideToggle(s: Session) {
  const sd = SIDE.get(s.id);
  if (!sd || !sideShown(s.id)) return void sideOpen(s);
  sd.el.classList.remove("open");
  sd.keys = false;
  s.side = { ...s.side, open: false };
  save();
  renderHeads();
  fitSoon(s.id);
  if (focusedId === s.id) RT.get(s.id)?.term?.focus();
}

/** End the shell and free what it used; the drawer can be opened again later (a new shell). */
async function sideClose(s: Session) {
  const sd = SIDE.get(s.id);
  if (!sd && !s.side?.tmuxName) return;
  await invoke("pty_kill", { id: sideId(s.id), terminate: true, tmuxName: s.side?.tmuxName, tmuxSocket: S.settings.tmuxSocket }).catch(() => {});
  if (sd) {
    sd.term?.dispose();
    sd.term = sd.fit = undefined;
    sd.running = sd.keys = false;
    sd.el.classList.remove("open");
  }
  s.side = s.side?.size ? { size: s.side.size } : undefined;
  save();
  renderHeads();
  fitSoon(s.id);
  if (focusedId === s.id) RT.get(s.id)?.term?.focus();
}

async function restart(s: Session, fresh = false) {
  await stop(s, true);
  await start(s, { fresh });
}

/** Bring every autostart session back — the whole point of the app. */
async function restoreAll(onlyWs?: string) {
  return restoreList(S.workspaces.flatMap((w) => (onlyWs && w.id !== onlyWs ? [] : inWs(w.id))));
}

async function restoreList(all: Session[]) {
  const list = all.filter((s) => s.autostart && !s.hibernated && mine(s));
  let n = 0;
  for (const s of list) {
    if (RT.get(s.id)?.running) continue;
    ensureRuntime(s);
    renderStage();
    start(s);
    n++;
    await new Promise((r) => setTimeout(r, S.settings.staggerMs));
  }
  toast(`restored ${n} session${n === 1 ? "" : "s"}`);
}

// ---------------------------------------------------------------- live status

listen<LiveAgent[]>("agent-info", (ev) => {
  let dirty = false;
  for (const li of ev.payload) {
    const s = sess(li.id), rt = RT.get(li.id);
    if (!s || !rt) continue;
    if (modelLabel(li.usage) !== modelLabel(rt.live?.usage)) dirty = true;
    rt.live = li;
    if (li.sessionId && li.sessionId !== s.sessionId) {
      s.sessionId = li.sessionId; // e.g. after /clear — resume the *current* conversation next time
      save();
    }
  }
  for (const [id, rt] of RT) {
    if (!rt.running) continue;
    const was = rt.status;
    const st = rt.live?.status;
    rt.status = rt.waiting ? "waiting" : st === "busy" || st === "idle" ? st : Date.now() - rt.lastOut < 2500 ? "busy" : "idle";
    if (was === "busy" && rt.status === "idle" && id !== focusedId) (rt.attention = true), finishedUnseen(id);
    if (was !== rt.status) {
      dirty = true;
      rt.idleSince = Date.now();
      reachStatus(id, rt, was, !!st);
    }
  }
  renderMem();
  if (dirty) renderSidebar(), renderHeads();
});

// Activity-based status for agents with no status file (everything but claude).
setInterval(() => {
  let dirty = false;
  for (const [id, rt] of RT) {
    checkWaiting(id, rt);
    checkTriggers(id, rt);
    if (rt.waiting) {
      if (rt.status !== "waiting") (rt.status = "waiting"), (dirty = true);
      continue;
    }
    if (rt.status === "waiting") (rt.status = "idle"), (dirty = true);
    if (!rt.running || rt.live?.status) continue;
    const st = Date.now() - rt.lastOut < 2500 ? "busy" : "idle";
    if (st !== rt.status) {
      if (rt.status === "busy" && st === "idle" && id !== focusedId) (rt.attention = true), finishedUnseen(id);
      const was = rt.status;
      rt.status = st;
      rt.idleSince = Date.now();
      dirty = true;
      reachStatus(id, rt, was, false);
    }
  }
  if (dirty) renderSidebar(), renderHeads();
}, 1000);

// Optional auto-hibernate of long-idle, unfocused agents.
setInterval(() => {
  const min = S.settings.autoHibernateMin;
  if (!min) return;
  for (const [id, rt] of RT) {
    const s = sess(id);
    if (s && rt.running && rt.status === "idle" && id !== focusedId && rt.idleSince && Date.now() - rt.idleSince > min * 60000) hibernate(s);
  }
}, 30000);

const fmtTok = (n: number) => (n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${Math.round(n / 1e3)}k` : `${n}`);
/** "ctx 63% · ≈$4.20" chip for a pane header / tooltip text */
function meter(rt?: Runtime, compact = false): HTMLElement | "" {
  const u = rt?.running ? rt.live?.usage : undefined;
  if (!u) return "";
  const lvl = u.ctxPct >= 92 ? "crit" : u.ctxPct >= 80 ? "warn" : "";
  if (compact && !lvl) return "";
  const cost = u.todayCost == null ? "" : ` · ≈$${u.todayCost.toFixed(u.todayCost < 10 ? 2 : 0)}`;
  return h("span", {
    class: `meter ${lvl}`,
    title: `${u.model}\ncontext ${fmtTok(u.ctxTokens)} / ${fmtTok(u.ctxWindow)} (${u.ctxPct.toFixed(0)}%)\ntoday ${fmtTok(u.todayTokens)} tokens incl. cache` +
      (u.todayCost == null ? "\ncost: unknown model family (Settings → prices)" : `\n≈ $${u.todayCost.toFixed(2)} today (API-price estimate)`),
  }, [compact ? `${u.ctxPct.toFixed(0)}%` : `ctx ${u.ctxPct.toFixed(0)}%${cost}`]);
}

const fmtMem = (kb?: number) => (kb == null ? "" : kb > 1048576 ? `${(kb / 1048576).toFixed(1)}G` : `${Math.round(kb / 1024)}M`);
/** Bottom status bar: what the agents are doing, their memory and cost, and the build.
 *  Counts cover every window (other windows report through `remoteStatus`). */
// ---------------------------------------------------------------- plan limits (5-hour / weekly) in the status bar

interface LimWin { pct: number; resetsAt?: number | null }
interface Lim { five?: LimWin | null; week?: LimWin | null; at: number }
let LIMITS: { claude?: Lim | null; codex?: Lim | null; exe: string } | undefined;
const refreshLimits = () => invoke<typeof LIMITS>("limits").then((l) => ((LIMITS = l), renderMem())).catch(() => {});
refreshLimits();
setInterval(refreshLimits, 60000);

/** Extra launch args: a silent status line that reports Claude's limits (only if the user has none of their own in args). */
function limitArgs(s: Session, profile?: { command: string }): string[] {
  if (!S.settings.claudeLimits || !LIMITS?.exe || !profile || !/(^|\/)claude$/.test(profile.command) || s.args.includes("--settings")) return [];
  return ["--settings", JSON.stringify({ statusLine: { type: "command", command: `${LIMITS.exe} statusline` } })];
}

function limitParts(name: string, l?: Lim | null): HTMLElement[] {
  if (!l) return [];
  const now = Date.now() / 1000;
  const until = (t?: number | null) => { if (!t) return ""; const m = Math.max(0, Math.round((t - now) / 60)); return m < 60 ? `${m}m` : m < 1440 ? `${Math.floor(m / 60)}h ${m % 60}m` : `${Math.floor(m / 1440)}d ${Math.floor((m % 1440) / 60)}h`; };
  // a window whose reset time has passed has started again: the saved figure no longer applies
  const live = (w?: LimWin | null) => (w && !(w.resetsAt && w.resetsAt < now) ? w : undefined);
  const five = live(l.five), week = live(l.week);
  if (!five && !week) return [];
  const txt = [five ? `5h ${Math.round(five.pct)}%` : "", week ? `wk ${Math.round(week.pct)}%` : ""].filter(Boolean).join(" · ");
  const hot = Math.max(five?.pct ?? 0, week?.pct ?? 0) >= 80;
  const tip = [five ? `5-hour limit: ${Math.round(five.pct)}% used${five.resetsAt ? `, resets in ${until(five.resetsAt)}` : ""}` : "", week ? `Weekly limit: ${Math.round(week.pct)}% used${week.resetsAt ? `, resets in ${until(week.resetsAt)}` : ""}` : "",
    `as reported ${ago(l.at * 1000)} ago`.replace("now ago", "just now")].filter(Boolean).join("\n");
  return [h("span", { class: `sb lim ${hot ? "hot" : ""}`, title: tip }, [`${name} ${txt}`])];
}

function renderMem() {
  const bar = document.getElementById("statusbar");
  if (!bar) return;
  let busy = 0, waiting = 0, idle = 0, mem = 0, cost = 0;
  for (const s of S.sessions) {
    const rt = RT.get(s.id), o = remoteStatus.get(s.id);
    const running = rt?.running ?? o?.running ?? false;
    if (!running) continue;
    mem += rt?.live?.rssKb ?? o?.rssKb ?? 0;
    cost += rt?.live?.usage?.todayCost ?? o?.cost ?? 0;
    if (s.profile === "shell" || s.profile === "attach") continue;
    const st = rt ? rt.status : o?.status;
    if (rt?.waiting || o?.waiting || st === "waiting") waiting++;
    else if (st === "busy" || st === "starting") busy++;
    else idle++;
  }
  const part = (cls: string, text: string, title: string) => h("span", { class: `sb ${cls}`, title }, [text]);
  // everything sits on the left: the floating toolbar usually rests in the bottom right corner
  bar.replaceChildren(
    APP?.stale ? h("button", { class: "upd", title: "A newer build is installed. Restart closes every Tyotor window and starts it; agents under tmux keep running.", onclick: () => quitApp(true) }, ["⟳ update ready: restart"]) : "",
    part(busy ? "busy on" : "busy", `● ${busy} busy`, "agents working right now"),
    part(waiting ? "waiting on" : "waiting", `● ${waiting} waiting`, "agents showing a question or permission prompt"),
    part("idle", `● ${idle} idle`, "agents at their prompt"),
    part("", `memory ${fmtMem(mem) || "0M"}`, "resident memory of all running agents"),
    cost ? part("", `≈$${cost.toFixed(0)} today`, "API-price estimate for today, all running agents") : "",
    ...limitParts("Claude", LIMITS?.claude), ...limitParts("Codex", LIMITS?.codex),
    APP ? part("ver", `Tyotor ${APP.version} · ${APP.build}`, 'version · commit ("+" = built with uncommitted changes) · build time') : "",
  );
}

listen<{ id: string; code?: number }>("pty-exit", (ev) => {
  if (ev.payload.id.endsWith("~sh")) {
    const owner = sess(ev.payload.id.slice(0, -3));
    if (owner && SIDE.get(owner.id)?.running) sideClose(owner);
    return;
  }
  const rt = RT.get(ev.payload.id);
  if (!rt) return;
  rt.running = false;
  rt.status = "exited";
  rt.live = undefined;
  // keep the dead terminal visible so the last output can be read; ▶ restarts
  rt.term?.writeln(`\r\n\x1b[33m[tyotor] process exited (${ev.payload.code ?? "?"}) — ▶ to restart\x1b[0m`);
  renderAll();
});

// ---------------------------------------------------------------- remote control (from `tyotor console` via ctl socket)

/** Restart an agent under tmux (resuming its conversation) so it can be reached remotely. */
async function toTmux(s: Session) {
  if ((s.backend || S.settings.backend) === "tmux" && RT.get(s.id)?.running) return;
  if (RT.get(s.id)?.running) await stop(s, true);
  s.backend = "tmux";
  s.hibernated = false;
  save();
  await start(s);
}

let pokeTimer: number | undefined;
listen<{ cmd: string; id?: string; text?: string }>("ctl", async (ev) => {
  const { cmd, id, text } = ev.payload;
  const s = sess(id);
  if (cmd === "restore") return restoreAll();
  if (cmd === "open-window") return handleOpenWindow(ev.payload as unknown as OpenReq, false);
  if (cmd === "add-session") return addSessionReq(ev.payload as unknown as AddReq);
  if (cmd === "remove-session") {
    // deck entry only: never stops a process, never deletes the conversation
    const p = ev.payload as unknown as { sid?: string; name?: string };
    const gone = S.sessions.filter((x) => (p.sid && x.sessionId?.startsWith(p.sid)) || (p.name && x.name === p.name));
    if (VIEW.kind !== "main" || !gone.length) return;
    for (const x of gone) {
      if (RT.get(x.id)?.running) { toast(`${x.name} is running in Tyotor — stop it first`); continue; }
      const hh = host(x);
      if (hh) hh.layout = L.remove(hh.layout, x.id);
      S.sessions = S.sessions.filter((y) => y.id !== x.id);
    }
    return void (saveNow(), renderAll());
  }
  if (cmd === "default-last") return void (keepDefaultLast(), saveNow(), renderAll());
  if (cmd === "add-project") return addProjectReq(ev.payload as unknown as { project: string; projectDir?: string; workspace?: string });
  if (cmd === "rooms-changed") return void (clearTimeout(pokeTimer), (pokeTimer = window.setTimeout(refreshRooms, 1500)));
  if (!s) return;
  if (!mine(s)) return; // the owning window handles it
  if (cmd === "notify") return notifyPane(s, (ev.payload as any).title || s.name, (ev.payload as any).body || "", (ev.payload as any).kind || "notify");
  if (cmd === "to-tmux") await toTmux(s);
  else if (cmd === "restart") await restart(s);
  else if (cmd === "hibernate") await hibernate(s);
  else if (cmd === "wake") await start(s);
  else if (cmd === "send" && text) await typeInto(s, text, true);
  else if (cmd === "watch") setWatch(s, !s.watch?.on);
  toast(`remote: ${cmd} ${s.name}`);
});

// ---------------------------------------------------------------- Parley rooms (read-only)

let ROOMS: RoomsSnapshot = { ok: false, agents: {}, rooms: [], identity: {}, batched: false };
let roomsBusy = false;

async function refreshRooms() {
  if (roomsBusy) return;
  roomsBusy = true;
  try {
    const handles = [...new Set(S.sessions.filter((s) => s.profile !== "shell" && s.profile !== "attach").map(handle))];
    ROOMS = await invoke<RoomsSnapshot>("parley_rooms", { handles, gw: S.settings.parleyGw, token: S.settings.parleyToken });
  } catch (e) {
    ROOMS = { ok: false, error: String(e), agents: {}, rooms: [], identity: {}, batched: false };
  }
  roomsBusy = false;
  watchTick();
  renderSidebar();
  renderHeads();
  renderToolbar();
}
// 15s while anything is watched (responsiveness), else 30s
let roomTick = 0;
setInterval(() => {
  roomTick++;
  if (S.sessions.some((s) => s.watch?.on) || roomTick % 2 === 0) refreshRooms();
}, 15000);
const refreshRoomsSoon = () => setTimeout(refreshRooms, 6000);

/** actual membership (Parley) for a session */
const actualRooms = (s: Session) => ROOMS.agents[handle(s)] ?? [];
/** deck agents that are actually in a room */
const roomMembers = (conv: string) => S.sessions.filter((s) => actualRooms(s).some((r) => r.conv === conv));

/** Stable colour per room so the same room looks the same everywhere. */
function roomColor(conv: string) {
  let x = 0;
  for (const c of conv) x = (x * 31 + c.charCodeAt(0)) >>> 0;
  return `hsl(${x % 360} 55% 62%)`;
}

/**
 * Room chips: joined (solid, unread count) · intended but not joined (dashed, ⚠, click = /join)
 * · joined but not intended (outlined; click = make intended).
 */
function roomChips(s: Session, max = 6): HTMLElement {
  const actual = actualRooms(s);
  const names = [...new Set([...s.rooms, ...actual.map((r) => r.conv)])];
  const box = h("span", { class: "chips" });
  for (const conv of names.slice(0, max)) {
    const a = actual.find((r) => r.conv === conv);
    const intended = s.rooms.includes(conv);
    const state = a ? (intended ? "joined" : "extra") : "missing";
    const tip = state === "joined" ? `${conv}: member${a!.unread ? `, ${a!.unread} unread` : ""} — click to target this room`
      : state === "extra" ? `${conv}: member, but not in this agent's intended rooms — click to add`
      : ROOMS.ok ? `${conv}: intended but NOT a member — click to send /join` : `${conv}: intended (Parley unreachable)`;
    const watched = s.watch?.on && watchedRooms(s).includes(conv);
    box.appendChild(h("span", {
      class: `chip ${state} ${watched ? "watched" : ""}`, style: `--rc:${roomColor(conv)}`, title: tip + (watched ? " · 👁 watched" : ""),
      onclick: (e: MouseEvent) => {
        e.stopPropagation();
        if (state === "missing" && ROOMS.ok) typeInto(s, S.settings.joinTemplate.replace("{room}", conv), true).then(refreshRoomsSoon);
        else if (state === "extra") (s.rooms.push(conv), save(), renderHeads(), renderSidebar());
        else (S.ui.toolbarTarget = `room:${conv}`), save(), renderToolbar();
      },
    }, [state === "missing" && ROOMS.ok ? `⚠${conv}` : conv, a?.unread ? h("b", {}, [String(a.unread)]) : ""]));
  }
  if (names.length > max) box.appendChild(h("span", { class: "chip more", title: names.slice(max).join(", ") }, [`+${names.length - max}`]));
  return box;
}

// ---------------------------------------------------------------- command palette (Ctrl+Shift+P)

interface PItem { kind: "agent" | "workspace" | "project" | "action"; label: string; hint: string; run: () => void }

/** subsequence fuzzy score (higher = better), null = no match */
function fuzzy(q: string, text: string): number | null {
  if (!q) return 0;
  const t = text.toLowerCase();
  let score = 0, ti = 0, run = 0;
  for (const ch of q.toLowerCase()) {
    const i = t.indexOf(ch, ti);
    if (i < 0) return null;
    run = i === ti ? run + 1 : 0;
    score += 1 + run * 2 + (i === 0 || /[\s\-_/.#@]/.test(t[i - 1]) ? 3 : 0);
    ti = i + 1;
  }
  return score - t.length * 0.01;
}

function paletteItems(): PItem[] {
  const f = sess(focusedId);
  const items: PItem[] = [];
  for (const s of S.sessions) {
    const st = s.hibernated ? "asleep" : RT.get(s.id)?.status ?? (mine(s) ? "stopped" : "other window");
    const u = RT.get(s.id)?.live?.usage;
    items.push({ kind: "agent", label: s.name, hint: `${handle(s)} · ${proj(s.projectId)?.name ?? ""} / ${ws(s.workspaceId)?.name ?? ""} · ${st}${u ? ` · ctx ${u.ctxPct.toFixed(0)}%` : ""}`, run: () => setFocus(s.id) });
  }
  for (const j of bgJobs) items.push({ kind: "action", label: `bg: ${j.name}`, hint: `Claude background job · ${j.state ?? ""} · attach`, run: () => attachBgJob(j) });
  for (const w of S.workspaces) items.push({ kind: "workspace", label: w.name, hint: `${inWs(w.id).length} agents`, run: () => activate(w.id) });
  for (const p of S.projects.filter((x) => !x.isDefault))
    items.push({ kind: "project", label: p.name, hint: `${ws(p.workspaceId)?.name ?? ""} · ${p.cwd}`, run: () => { const first = inProject(p.id)[0]; first ? setFocus(first.id) : activate(p.workspaceId); } });
  const act = (label: string, hint: string, run: () => void) => items.push({ kind: "action", label, hint, run });
  act("Set up Parley", "install it and connect this machine to a gateway", () => parleySetupDialog());
  act("Mission control", "Ctrl+Shift+M — every agent at a glance", () => toggleBoard(true));
  act("Quick terminal (drop-down)", "bind `tyotor --quick` to a global hotkey", () => (VIEW.kind === "main" ? toggleQuick() : emit("ctl", { cmd: "open-window", quick: true })));
  act("Restore all", "start every autostart agent (all windows)", () => (emit("restore-all"), restoreAll()));
  act("New agent…", "Ctrl+Shift+A", () => editSession());
  act("New shell (split right)", "Ctrl+Shift+E", () => newShell(focusedId, "row"));
  act("New shell (split down)", "Ctrl+Shift+O", () => newShell(focusedId, "column"));
  act("Toggle tab view / split view", "Ctrl+Shift+L", () => setViewMode(viewMode() === "tabs" ? "split" : "tabs"));
  act("Toggle sidebar", "Ctrl+Shift+B", toggleSidebar);
  act("Search scrollback", "Ctrl+Shift+F", () => f && openSearch(f));
  act("Search all conversations…", "Ctrl+Shift+S — full text, every agent on this machine", openConvSearch);
  act("Import running agents…", "", importDialog);
  act("New team from template…", "a project with its agents, jobs, rooms and schedules", () => newTeamDialog());
  act("Settings…", "", settingsDialog);
  act("Restart Tyotor", "close every window and start the installed build (agents keep running in tmux)", () => quitApp(true));
  act("Quit Tyotor", "close every window (agents keep running in tmux)", () => quitApp(false));
  act("Remote box… (ssh / Reach)", "show tmux sessions / Tyotor agents of another machine as panes: over ssh or a transport plugin", () => remoteDialog());
  act("⚡ Output triggers…", "regex on agent output → highlight / notify / Parley", triggersDialog);
  act("New workspace…", "Ctrl+Shift+T", addWorkspace);
  act("Broadcast: off", "Alt+O", () => setBroadcast("off"));
  if (CLOSED.length) act(`Reopen closed agent: ${CLOSED[CLOSED.length - 1].name}`, "back on the deck with its conversation", reopenClosed);
  act("Broadcast: group", "Alt+G", () => setBroadcast("group"));
  act("Broadcast: all", "Alt+A", () => setBroadcast("all"));
  if (f) {
    act(`Restart ${f.name}`, "resume the same conversation", () => restart(f));
    act(`Hibernate ${f.name}`, "free its memory", () => hibernate(f));
    act(`${f.watch?.on ? "Stop watching" : "Watch"} rooms: ${f.name}`, "", () => setWatch(f, !f.watch?.on));
    act(`Edit ${f.name}…`, "rename, rooms, job", () => editSession(f));
    if (canSide(f) && !f.remote && !f.worktree) act(`✎ Review changes of ${f.name}…`, "uncommitted diff, line notes sent back as one prompt", () => reviewDialog(f));
    if (f.worktree) act(`⎇ Worktree of ${f.name}: diff / merge…`, `${f.worktree.branch} → ${f.worktree.base}`, () => worktreeDialog(f));
    act(f.record ? `⏹ Stop recording ${f.name}` : `⏺ Record ${f.name}`, "everything the pane prints, as asciicast files (tyotor play)", () => toggleRecord(f));
    act(`⑂ Fork ${f.name}…`, "a sibling agent that starts from this conversation", () => forkSession(f));
    act(`Move ${f.name} to group…`, "", () => moveToGroupDialog(f));
    act(`⏰ Schedules for ${f.name}…`, "cron prompts", () => schedulesDialog(f));
    act(`Save project ${proj(f.projectId)?.name} as team template…`, "reuse its agents, jobs, rooms and schedules", () => saveTeamTemplate(proj(f.projectId)!));
    act(`Open project ${proj(f.projectId)?.name} in its own window`, "", () => popOut("project", f.projectId));
  }
  return items;
}

function openPalette() {
  document.querySelector(".palette-wrap")?.remove();
  const all = paletteItems();
  const input = h("input", { placeholder: "jump to an agent, project, workspace — or run an action…" }) as HTMLInputElement;
  const list = h("div", { class: "pal-list" });
  let shown: PItem[] = [], sel = 0;
  const icon = { agent: "●", workspace: "▤", project: "▸", action: "›" } as const;
  const draw = () => {
    const q = input.value.trim();
    shown = all
      .map((it) => ({ it, sc: Math.max(fuzzy(q, it.label) ?? -1e9, (fuzzy(q, it.hint) ?? -1e9) - 5) }))
      .filter((x) => x.sc > -1e8)
      .sort((a, b) => b.sc - a.sc || (a.it.kind === "agent" ? -1 : 1))
      .slice(0, 40)
      .map((x) => x.it);
    sel = Math.min(sel, Math.max(0, shown.length - 1));
    list.replaceChildren(...shown.map((it, i) => h("div", { class: `pal-item ${i === sel ? "sel" : ""}`, onmousedown: (e: MouseEvent) => (e.preventDefault(), pick(i)) }, [
      h("span", { class: `pal-ic ${it.kind}` }, [icon[it.kind]]), h("span", { class: "pal-label" }, [it.label]), h("span", { class: "pal-hint" }, [it.hint]),
    ])));
    list.querySelector(".sel")?.scrollIntoView({ block: "nearest" });
  };
  const close = () => wrap.remove();
  const pick = (i: number) => { const it = shown[i]; close(); it?.run(); };
  input.addEventListener("input", () => ((sel = 0), draw()));
  input.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "ArrowDown") (sel = Math.min(sel + 1, shown.length - 1)), draw(), e.preventDefault();
    else if (e.key === "ArrowUp") (sel = Math.max(sel - 1, 0)), draw(), e.preventDefault();
    else if (e.key === "Enter") (e.preventDefault(), pick(sel));
    else if (e.key === "Escape") close(), RT.get(focusedId || "")?.term?.focus();
  });
  const wrap = h("div", { class: "palette-wrap", onmousedown: (e: MouseEvent) => e.target === wrap && close() }, [h("div", { class: "palette" }, [input, list])]);
  document.body.appendChild(wrap);
  draw();
  input.focus();
}

// ---------------------------------------------------------------- search across all conversations (Ctrl+Shift+S)

interface ConvHit { kind: string; sid: string; cwd: string; title: string; mtime: number; matches: number; snippets: { role: string; text: string; ts: string }[]; path: string }
interface ConvFound { hits: ConvHit[]; files: number; total: number; cancelled: boolean; ms: number; indexed: number }
const convSearch = { q: "", days: 0, tools: false };

const agoShort = (secs: number) => {
  const d = Math.max(0, Date.now() / 1000 - secs);
  return d < 3600 ? `${Math.floor(d / 60)}m` : d < 172800 ? `${Math.floor(d / 3600)}h` : `${Math.floor(d / 86400)}d`;
};

/** snippet with the query marked (literal, case-insensitive) */
function marked(text: string, q: string): (Node | string)[] {
  const out: (Node | string)[] = [];
  const lt = text.toLowerCase(), lq = q.toLowerCase();
  let i = 0;
  for (let j = lq ? lt.indexOf(lq) : -1; j >= 0; j = lt.indexOf(lq, i)) {
    out.push(text.slice(i, j), h("mark", {}, [text.slice(j, j + q.length)]));
    i = j + q.length;
  }
  out.push(text.slice(i));
  return out;
}

/** jump to the conversation if it is on the deck; otherwise put it on the deck and resume it */
function openConv(hit: ConvHit) {
  const on = S.sessions.find((x) => x.sessionId === hit.sid);
  if (on) {
    setFocus(on.id);
    if (on.hibernated || (mine(on) && !RT.get(on.id)?.running)) toast(`${on.name} is not running: ▶ Resume to continue`);
    return;
  }
  const profile = S.profiles.some((p) => p.id === hit.kind) ? hit.kind : "claude";
  const pj = S.projects.find((p) => p.cwd && p.cwd === hit.cwd) ?? projectByCwd(S.activeWorkspace || S.workspaces[0].id, hit.cwd);
  const base = (hit.title || hit.cwd.split("/").filter(Boolean).pop() || "conversation").slice(0, 36);
  let name = base;
  if (S.sessions.some((x) => x.name === name)) name = `${base} ${hit.sid.slice(0, 4)}`;
  const s: Session = {
    id: uid("s"), name, profile, workspaceId: pj.workspaceId, projectId: pj.id, group: "", cwd: hit.cwd || pj.cwd || HOME,
    args: [...(S.settings.defaultArgs?.[profile] ?? [])], sessionId: hit.sid, launchedBefore: true,
    // found by search: resumed now, but not started again on every restore (memory)
    autostart: false, rooms: [], order: Date.now(),
  };
  S.sessions.push(s);
  saveNow();
  renderAll();
  toast(`added ${name} to ${pj.name} (not auto-started on restore; edit it to change)`);
  setFocus(s.id);
  start(s);
}

function openConvSearch() {
  document.querySelector(".palette-wrap")?.remove();
  const input = h("input", { value: convSearch.q, placeholder: "search every conversation on this machine…" }) as HTMLInputElement;
  const days = h("select", { title: "how far back" }, [[0, "all time"], [7, "7 days"], [30, "30 days"], [90, "90 days"]].map(([v, l]) => h("option", { value: String(v), selected: convSearch.days === v }, [String(l)]))) as HTMLSelectElement;
  const tools = h("input", { type: "checkbox", checked: convSearch.tools }) as HTMLInputElement;
  const info = h("span", { class: "cs-info" }, ["what you and the agents said"]);
  const list = h("div", { class: "pal-list" });
  let shown: ConvHit[] = [], sel = 0, seq = 0, timer = 0;
  const draw = () => {
    const q = input.value.trim();
    list.replaceChildren(...shown.map((hit, i) => {
      const on = S.sessions.find((x) => x.sessionId === hit.sid);
      const st = on ? (on.hibernated ? "asleep" : RT.get(on.id)?.status ?? (mine(on) ? "stopped" : "other window")) : "";
      return h("div", { class: `pal-item cs-item ${i === sel ? "sel" : ""}`, onmousedown: (e: MouseEvent) => (e.preventDefault(), pick(i)) }, [
        h("div", { class: "cs-head" }, [
          h("span", { class: "cs-age" }, [agoShort(hit.mtime)]),
          h("span", { class: "pal-label" }, [on ? on.name : hit.title || hit.cwd.split("/").pop() || hit.sid.slice(0, 8)]),
          h("span", { class: `cs-tag ${on ? "on" : ""}` }, [on ? st : "not on the deck: Enter adds + resumes"]),
          h("span", { class: "pal-hint" }, [`${hit.matches > 1 ? `×${hit.matches} · ` : ""}${hit.kind} · ${hit.cwd.replace(HOME, "~")}`]),
        ]),
        ...hit.snippets.map((sn) => h("div", { class: "cs-snip" }, [h("b", { class: sn.role }, [sn.role]), ...marked(sn.text, q)])),
      ]);
    }));
    list.querySelector(".sel")?.scrollIntoView({ block: "nearest" });
  };
  const run = async () => {
    const my = ++seq;
    const q = input.value.trim();
    Object.assign(convSearch, { q, days: Number(days.value), tools: tools.checked });
    if (q.length < 2) return (shown = []), draw(), void (info.textContent = "type at least 2 characters");
    info.textContent = tools.checked ? "reading every transcript (slow)…" : "searching…";
    try {
      const f = await invoke<ConvFound>("search_conversations", { opts: { query: q, sinceDays: convSearch.days, tools: convSearch.tools, limit: 60 } });
      if (my !== seq || f.cancelled) return;
      shown = f.hits;
      sel = 0;
      info.textContent = `${f.total} conversation${f.total === 1 ? "" : "s"}${f.total > f.hits.length ? ` (newest ${f.hits.length})` : ""} of ${f.files} · ${f.ms} ms`;
      draw();
    } catch (e) {
      if (my === seq) info.textContent = String(e);
    }
  };
  const soon = () => (clearTimeout(timer), (timer = window.setTimeout(run, tools.checked ? 600 : 180)));
  const close = () => (clearTimeout(timer), seq++, wrap.remove());
  const pick = (i: number) => { const hit = shown[i]; if (!hit) return; close(); openConv(hit); };
  input.addEventListener("input", soon);
  days.addEventListener("change", run);
  tools.addEventListener("change", run);
  const wrap = h("div", { class: "palette-wrap", onmousedown: (e: MouseEvent) => e.target === wrap && close() }, [
    h("div", { class: "palette convsearch" }, [input, h("div", { class: "cs-opts" }, [days, h("label", { title: "also search tool calls and tool output; reads every transcript, takes several seconds" }, [tools, " include tool output"]), info]), list]),
  ]);
  wrap.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "ArrowDown") (sel = Math.min(sel + 1, shown.length - 1)), draw(), e.preventDefault();
    else if (e.key === "ArrowUp") (sel = Math.max(sel - 1, 0)), draw(), e.preventDefault();
    // preventDefault: otherwise the keypress lands in the terminal that gets focus next
    else if (e.key === "Enter") (e.preventDefault(), clearTimeout(timer), shown.length && e.target === input ? pick(sel) : run());
    else if (e.key === "Escape") close(), RT.get(focusedId || "")?.term?.focus();
  });
  document.body.appendChild(wrap);
  input.focus();
  input.select();
  if (convSearch.q) run();
}

/** system clipboard via the native side (WebKit blocks writes not tied to a user gesture) */
function copyText(t: string) {
  invoke("clipboard_write", { text: t }).catch((e) => toast(`copy failed: ${e}`));
}

/** terminal selections end with newlines / padding; never carry those onto the clipboard */
const cleanCopy = (t: string) => t.replace(/[ \t]+$/gm, "").replace(/\n+$/, "");
/** pasting trailing newlines into an agent leaves blank lines before the cursor */
const cleanPaste = (t: string) => t.replace(/[\r\n]+$/, "");

function flashCopied(pane: HTMLElement, label = "copied") {
  const t = h("div", { class: "copied" }, [label]);
  pane.appendChild(t);
  setTimeout(() => t.remove(), 900);
}

// ---------------------------------------------------------------- scrollback search (Ctrl+Shift+F)

function openSearch(s: Session) {
  const rt = RT.get(s.id);
  if (!rt?.term) return;
  const tm = !!s.tmuxName && (s.backend || S.settings.backend) === "tmux";
  let bar = rt.pane.querySelector<HTMLElement>(".searchbar");
  if (bar) return void bar.querySelector("input")!.focus();
  const opts = { decorations: { matchOverviewRuler: "#f0b45a", activeMatchColorOverviewRuler: "#5fd7af", matchBackground: "#f0b45a55", activeMatchBackground: "#5fd7af88" } };
  const input = h("input", { placeholder: tm ? "search history (tmux)…" : "search scrollback…" }) as HTMLInputElement;
  const info = h("span", { class: "hint" }, [""]);
  let started = false;
  const go = (dir: "next" | "prev") => {
    const q = input.value;
    if (!q) return;
    if (tm) {
      // tmux keeps the history: drive its copy-mode search (older = next)
      invoke("tmux_search", { name: s.tmuxName, tmuxSocket: S.settings.tmuxSocket, op: started ? dir : "find", text: q });
      started = true;
    } else {
      const ok = dir === "next" ? rt.search!.findPrevious(q, opts) : rt.search!.findNext(q, opts);
      info.textContent = ok ? "" : "no match";
    }
  };
  const close = () => {
    if (tm && started) invoke("tmux_search", { name: s.tmuxName, tmuxSocket: S.settings.tmuxSocket, op: "close" });
    rt.search?.clearDecorations();
    bar!.remove();
    rt.term?.focus();
  };
  input.addEventListener("input", () => (started = false, tm || go("next")));
  input.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "Enter") go(e.shiftKey ? "prev" : "next");
    if (e.key === "Escape") close();
  });
  bar = h("div", { class: "searchbar" }, [
    input,
    h("button", { title: "older (Enter)", onclick: () => go("next") }, ["↑"]),
    h("button", { title: "newer (Shift+Enter)", onclick: () => go("prev") }, ["↓"]),
    info,
    h("button", { title: "close (Esc)", onclick: close }, ["✕"]),
  ]);
  rt.pane.appendChild(bar);
  input.focus();
}

// ---------------------------------------------------------------- "needs you" detection

let waitRe: RegExp[] = [], waitSrc = "";
function waitRegexes(): RegExp[] {
  const src = S.settings.waitPatterns.join("\n");
  if (src !== waitSrc) {
    waitSrc = src;
    waitRe = S.settings.waitPatterns.flatMap((p) => { try { return [new RegExp(p, "i")]; } catch { return []; } });
  }
  return waitRe;
}

/** visible screen text (what a human would be looking at) */
function screenText(rt: Runtime): string {
  const t = rt.term;
  if (!t) return "";
  const b = t.buffer.active;
  const out: string[] = [];
  for (let y = b.viewportY; y < b.viewportY + t.rows; y++) out.push(b.getLine(y)?.translateToString(true) ?? "");
  return out.join("\n");
}

function checkWaiting(id: string, rt: Runtime) {
  if (!rt.running || !rt.term) return void (rt.waiting = false);
  const res = waitRegexes();
  const w = res.length > 0 && res.some((r) => r.test(screenText(rt)));
  if (w && !rt.waiting) {
    const s = sess(id);
    if (s) notifyPane(s, `${s.name} needs you`, "waiting for your answer on screen", "waiting");
  }
  if (!w && rt.waiting) attentionClear(id); // the prompt left the screen
  rt.waiting = w;
}

// ---------------------------------------------------------------- output triggers (regex → notify / highlight / Parley)

let trigRe: { t: Trigger; re: RegExp }[] = [], trigSrc = "";
function triggerRules() {
  const src = JSON.stringify(S.settings.triggers ?? []);
  if (src !== trigSrc) {
    trigSrc = src;
    trigRe = (S.settings.triggers ?? []).filter((t) => t.on && t.pattern.trim()).flatMap((t) => { try { return [{ t, re: new RegExp(t.pattern, "i") }]; } catch { return []; } });
  }
  return trigRe;
}

/**
 * Runs from the 1 s status tick, only for panes that printed something since the last look.
 * A line fires a trigger once (remembered while it stays on screen and after), and a trigger
 * fires at most once per cooldown per agent. What is on screen when a pane is first seen
 * (reattach, restart) never fires.
 */
function checkTriggers(id: string, rt: Runtime) {
  const rules = triggerRules();
  if (!rules.length || !rt.running || !rt.term || rt.lastOut <= (rt.trigAt ?? 0)) return;
  const s = sess(id);
  if (!s || s.profile === "shell" || s.profile === "attach") return;
  const first = !rt.trigSeen;
  rt.trigAt = Date.now();
  const seen = (rt.trigSeen ??= new Map());
  const pname = proj(s.projectId)?.name ?? "";
  const lines = screenText(rt).split("\n").map((l) => l.trim()).filter(Boolean);
  for (const { t, re } of rules) {
    if (t.project && t.project !== pname) continue;
    for (const line of lines) {
      if (!re.test(line)) continue;
      const key = `${t.id}|${line}`;
      const known = seen.has(key);
      seen.set(key, Date.now());
      if (known || first) continue;
      const last = (rt.trigLast ??= {})[t.id] ?? 0;
      if (Date.now() - last < (t.cooldownSec ?? 60) * 1000) continue;
      rt.trigLast[t.id] = Date.now();
      fireTrigger(s, rt, t, line);
    }
  }
  if (seen.size > 300) for (const [k, at] of seen) if (Date.now() - at > 600000 || seen.size > 300) seen.delete(k);
}

function fireTrigger(s: Session, rt: Runtime, t: Trigger, line: string) {
  const label = t.label || t.pattern;
  if (t.highlight) {
    rt.trigHit = { label, line, at: Date.now() };
    if (!(document.hasFocus() && focusedId === s.id)) rt.attention = true;
    renderSidebar();
    renderHeads();
  }
  if (t.notify) invoke("desktop_notify", { title: `⚡ ${label} · ${s.name}`, body: line.slice(0, 200) }).catch(() => {});
  if (t.room) {
    const { gw, token } = parleyAuth();
    invoke("parley_say", { room: t.room, body: `⚡ ${label}: ${s.name} (@${handle(s)}): ${line.slice(0, 400)}`, gw, token })
      .catch((e) => toast(`trigger "${label}": could not post to ${t.room}: ${e}`));
  }
}

function triggersDialog() {
  const list: Trigger[] = JSON.parse(JSON.stringify(S.settings.triggers ?? []));
  const box = h("div", { class: "scheds" });
  const projects = [...new Set(S.projects.filter((p) => !p.isDefault).map((p) => p.name))].sort();
  const cb = (t: Trigger, k: "on" | "notify" | "highlight", label: string, title: string) =>
    h("label", { class: "follow", title }, [h("input", { type: "checkbox", checked: !!t[k], onchange: (e: Event) => (t[k] = (e.target as HTMLInputElement).checked) }), label]);
  const draw = () => box.replaceChildren(...list.map((t, i) => h("div", { class: "sched" }, [
    h("div", { class: "fr" }, [
      cb(t, "on", "", "enabled"),
      h("input", { value: t.label, placeholder: "label, e.g. build failed", oninput: (e: Event) => (t.label = (e.target as HTMLInputElement).value) }),
      h("select", { title: "which agents", onchange: (e: Event) => (t.project = (e.target as HTMLSelectElement).value || undefined) },
        [h("option", { value: "" }, ["every project"]), ...[...new Set([...projects, ...(t.project ? [t.project] : [])])].map((p) => h("option", { value: p, selected: t.project === p }, [p]))]),
      h("button", { title: "remove", onclick: () => (list.splice(i, 1), draw()) }, ["✕"]),
    ]),
    h("input", { value: t.pattern, class: "mono", placeholder: "regex, matched against each line the agent shows — e.g. error\\[E\\d+\\]|FAILED|rate limit", oninput: (e: Event) => (t.pattern = (e.target as HTMLInputElement).value) }),
    h("div", { class: "fr" }, [
      cb(t, "highlight", "highlight pane", "mark the pane and show a ⚡ chip in its header"),
      cb(t, "notify", "desktop notification", ""),
      h("input", { value: t.room ?? "", placeholder: "post to Parley room (optional)", oninput: (e: Event) => (t.room = (e.target as HTMLInputElement).value.trim() || undefined) }),
      h("input", { value: String(t.cooldownSec ?? 60), class: "mono", style: "width:64px;flex:none", title: "seconds before this trigger may fire again for the same agent", oninput: (e: Event) => (t.cooldownSec = Math.max(0, Number((e.target as HTMLInputElement).value) || 0)) }),
    ]),
  ])));
  draw();
  modal("⚡ Output triggers", [
    h("p", { class: "hint" }, ["When a line an agent shows matches the regex: highlight its pane, send a desktop notification, and/or post the line to a Parley room. A line fires once; each trigger waits its cooldown (seconds, last box) per agent. Shells are ignored."]),
    box,
    h("div", { class: "fr" }, [h("button", { onclick: () => (list.push({ id: uid("tg"), on: true, label: "", pattern: "", highlight: true, notify: true }), draw()) }, ["＋ add trigger"])]),
  ], () => {
    for (const t of list) { try { new RegExp(t.pattern); } catch { return toast(`invalid regex: ${t.pattern}`), false; } }
    S.settings.triggers = list.filter((t) => t.pattern.trim());
    save();
    return true;
  }, "Save");
}

// ---------------------------------------------------------------- notifications & prompt jumps

/** An agent says "done / needs input" (OSC 9/777/99, bell, or `tyotor notify` from a hook). */
/** An agent went from working to idle while you were elsewhere: one inbox row with its last line. */
function finishedUnseen(id: string) {
  const s = sess(id);
  if (s) inboxAdd(s, "finished");
}

function notifyPane(s: Session, title: string, body: string, kind: string) {
  const rt = RT.get(s.id);
  if (!rt) return;
  const looking = document.hasFocus() && focusedId === s.id;
  const k = /waiting|notification/i.test(kind) ? "waiting" : /stop|idle|agent-turn-complete/i.test(kind) ? "finished" : "notify";
  if (!looking) (rt.attention = true), kind !== "bell" && inboxAdd(s, k, body === kind || k === "finished" ? undefined : body);
  // hook events that mean "turn finished" also make the agent idle immediately (helps watch)
  if (/stop|idle|agent-turn-complete/i.test(kind) && rt.running && !rt.live?.status) (rt.status = "idle"), (rt.idleSince = Date.now());
  renderSidebar();
  renderHeads();
  if (looking || Date.now() - rt.lastNotify < 10000 || proj(s.projectId)?.mute) return;
  rt.lastNotify = Date.now();
  if (kind !== "bell") invoke("desktop_notify", { title: `${title} · ${ws(s.workspaceId)?.name ?? ""}`, body }).catch(() => {});
  if (attention(s, k, body === kind ? undefined : body) && k !== "finished") rt.attnOpen = true;
}

/** Session attention: tell an outside program (Settings → Attention command, e.g. `tyoreach attention`) that this
 *  session needs the user, as one JSON event on its stdin. Off unless the command is set. */
function attention(s: Session, kind: "waiting" | "finished" | "notify" | "cleared", detail?: string): boolean {
  const command = (S.settings.attentionCommand || "").trim();
  // a pane attached from another machine has no session here, and without tmux there is nothing to open
  if (!command || s.remote || s.profile === "attach" || !s.tmuxName || !mine(s)) return false;
  const event = { session: s.tmuxName, tmux_socket: S.settings.tmuxSocket || "", kind, label: s.name.slice(0, 60), ...(detail ? { detail: detail.slice(0, 120) } : {}), at: Math.floor(Date.now() / 1000) };
  invoke("attention_emit", { command, event }).catch(() => {});
  return true;
}
/** The session stopped needing the user (prompt gone, pane looked at, agent stopped): withdraw the notification. */
function attentionClear(id: string) {
  const rt = RT.get(id), s = sess(id);
  if (!rt?.attnOpen || !s) return;
  rt.attnOpen = false;
  attention(s, "cleared");
}

// ---------------------------------------------------------------- inbox (Ctrl+Shift+I): what happened while you were elsewhere

interface InboxItem { id: string; sid: string; kind: "waiting" | "finished" | "notify"; text: string; at: number; read: boolean }
/** newest first; this window's agents only, kept in memory (a restart empties it) */
let INBOX: InboxItem[] = [];
let inboxOpen = false, inboxAll = false;
const inboxEl = h("div", { class: "inbox-wrap" });
const inboxUnread = () => INBOX.filter((i) => !i.read).length;

function inboxAdd(s: Session, kind: InboxItem["kind"], text?: string) {
  if (s.profile === "shell") return;
  const rt = RT.get(s.id);
  // one unread row per agent: a newer event replaces it, but "finished" never hides a question still on screen
  const cur = INBOX.find((i) => i.sid === s.id && !i.read);
  if (cur && cur.kind === "waiting" && kind === "finished" && rt?.waiting) return;
  const item: InboxItem = cur ?? { id: uid("in"), sid: s.id, kind, text: "", at: 0, read: false };
  Object.assign(item, { kind, text: (text || (rt?.term ? lastSaid(rt) : "")).slice(0, 200), at: Date.now() });
  INBOX = [item, ...INBOX.filter((i) => i !== item)].slice(0, 200);
  inboxChanged();
  // a finished turn: show the agent's own last reply once its transcript has it
  if (kind === "finished" && !text && s.sessionId)
    setTimeout(() => invoke<string | null>("session_last_reply", { sessionId: s.sessionId }).then((r) => { if (r && item.kind === "finished") (item.text = r.slice(0, 200)), inboxChanged(); }).catch(() => {}), 1500);
}
/** Last line on screen that says something (not an empty shell prompt or an input box). */
function lastSaid(rt: Runtime): string {
  const lines = screenText(rt).split("\n").map((x) => x.trim()).filter((x) => x && !/^[─━═╭╮╰╯│┃\-\s]+$/.test(x) && !/^\S*[$#>❯%]$/.test(x) && !/^[>❯│]\s*$/.test(x));
  return (lines[lines.length - 1] ?? "").slice(0, 160);
}
function inboxRead(sid: string) {
  let n = 0;
  for (const i of INBOX) if (i.sid === sid && !i.read) (i.read = true), n++;
  if (n) inboxChanged();
}
function inboxChanged() {
  const b = document.querySelector(".inbox-btn");
  const n = inboxUnread();
  if (b) (b.textContent = n ? `✉ ${n}` : "✉"), b.classList.toggle("on", n > 0);
  if (inboxOpen) renderInbox();
}
function toggleInbox(on = !inboxOpen) {
  inboxOpen = on;
  if (on) document.body.appendChild(inboxEl), renderInbox(), inboxEl.focus();
  else inboxEl.remove(), RT.get(focusedId || "")?.term?.focus();
}
const ago = (at: number) => { const m = Math.floor((Date.now() - at) / 60000); return m < 1 ? "now" : m < 60 ? `${m}m` : m < 1440 ? `${Math.floor(m / 60)}h` : `${Math.floor(m / 1440)}d`; };
function renderInbox() {
  const rows = INBOX.filter((i) => (inboxAll || !i.read) && sess(i.sid));
  const label = { waiting: "needs you", finished: "finished", notify: "notice" };
  inboxEl.tabIndex = -1;
  inboxEl.replaceChildren(h("div", { class: "inbox", onmousedown: (e: MouseEvent) => e.stopPropagation() }, [
    h("div", { class: "inbox-head" }, [
      h("b", {}, ["Inbox"]),
      h("button", { class: inboxAll ? "" : "sel", onclick: () => ((inboxAll = false), renderInbox()) }, [`Unread ${inboxUnread() || ""}`]),
      h("button", { class: inboxAll ? "sel" : "", onclick: () => ((inboxAll = true), renderInbox()) }, ["All"]),
      h("span", { class: "sp" }),
      h("button", { onclick: () => { for (const i of INBOX) { i.read = true; const rt = RT.get(i.sid); if (rt) rt.attention = false; } inboxChanged(); renderSidebar(); renderHeads(); renderTabs(); } }, ["Mark all read"]),
      h("button", { onclick: () => { INBOX = INBOX.filter((i) => !i.read); inboxChanged(); } }, ["Clear read"]),
    ]),
    h("div", { class: "inbox-list" }, rows.length ? rows.map((i) => {
      const s = sess(i.sid)!;
      return h("div", { class: `inbox-row ${i.kind} ${i.read ? "read" : ""}`, title: "click: go to this agent", onclick: () => (toggleInbox(false), setFocus(s.id)) }, [
        dot(s.id),
        h("div", { class: "inbox-main" }, [
          h("div", { class: "inbox-top" }, [h("b", {}, [s.name]), h("span", { class: "inbox-kind" }, [label[i.kind]]), h("span", { class: "sp" }), h("span", { class: "inbox-meta" }, [`${proj(s.projectId)?.name ?? ""} · ${ago(i.at)}`])]),
          i.text ? h("div", { class: "inbox-text" }, [i.text]) : "",
        ]),
      ]);
    }) : [h("div", { class: "inbox-empty" }, [inboxAll ? "Nothing yet. Finished turns and questions from agents you are not looking at appear here." : "No unread items."])]),
  ]));
}
inboxEl.addEventListener("mousedown", () => toggleInbox(false));
inboxEl.addEventListener("keydown", (e) => { if (e.key === "Escape") toggleInbox(false); e.stopPropagation(); });

/** Alt+Shift+Up/Down: previous/next shell prompt. tmux panes use tmux's own OSC 133 support. */
function jumpPrompt(up: boolean) {
  const s = sess(focusedId), rt = RT.get(focusedId || "");
  if (!s || !rt?.term) return;
  if (s.tmuxName && (s.backend || S.settings.backend) === "tmux") {
    invoke("tmux_prompt_jump", { name: s.tmuxName, tmuxSocket: S.settings.tmuxSocket, up });
    return;
  }
  const top = rt.term.buffer.active.viewportY;
  const lines = rt.prompts.filter((m) => !m.isDisposed).map((m) => m.line);
  const target = up ? lines.filter((l) => l < top).pop() : lines.find((l) => l > top);
  if (target != null) rt.term.scrollToLine(target);
}

// ---------------------------------------------------------------- shared status across windows

interface Shared { status: string; waiting?: boolean; running: boolean; ctxPct?: number; cost?: number | null; rssKb?: number; line?: string; attention?: boolean; at: number }
/** status of agents shown in OTHER windows (each window broadcasts its own every 2s) */
const remoteStatus = new Map<string, Shared>();

function lastLine(rt: Runtime): string {
  const lines = screenText(rt).split("\n").map((x) => x.trim()).filter((x) => x && !/^[─━═╭╮╰╯│┃\-\s]+$/.test(x));
  return (lines[lines.length - 1] ?? "").slice(0, 160);
}

function localShared(id: string): Shared | undefined {
  const rt = RT.get(id);
  if (!rt) return undefined;
  const u = rt.live?.usage;
  return { status: rt.waiting ? "waiting" : rt.status, waiting: rt.waiting, running: rt.running, ctxPct: u?.ctxPct, cost: u?.todayCost, rssKb: rt.live?.rssKb, line: rt.running ? lastLine(rt) : "", attention: rt.attention, at: Date.now() };
}

/** best-known status for any agent, whichever window owns it */
function statusOf(s: Session): Shared {
  if (s.hibernated) return { status: "hibernated", running: false, at: Date.now() };
  if (mine(s)) return localShared(s.id) ?? { status: "stopped", running: false, at: Date.now() };
  const r = remoteStatus.get(s.id);
  return r && Date.now() - r.at < 10000 ? r : { status: "stopped", running: false, at: 0 };
}

setInterval(() => {
  const items: Record<string, Shared> = {};
  for (const id of RT.keys()) { const x = localShared(id); if (x) items[id] = x; }
  emit("status-share", { from: LABEL, items });
}, 2000);
listen<{ from: string; items: Record<string, Shared> }>("status-share", (ev) => {
  if (ev.payload.from === LABEL) return;
  let changed = false;
  for (const [id, v] of Object.entries(ev.payload.items)) {
    const old = remoteStatus.get(id);
    if (!old || old.status !== v.status) changed = true;
    remoteStatus.set(id, v);
  }
  if (changed) renderSidebar(), renderMem();
  if (boardOpen) renderBoard();
});

// ---------------------------------------------------------------- mission control (Ctrl+Shift+M)

let boardOpen = false;
let boardFilter = { q: "", ws: "", st: "all" };
const boardEl = h("div", { class: "board-wrap" });

function toggleBoard(on = !boardOpen) {
  boardOpen = on;
  if (on) refreshBgJobs();
  if (on) document.body.appendChild(boardEl), renderBoard(true);
  else boardEl.remove(), RT.get(focusedId || "")?.term?.focus();
}

const ST_ORDER: Record<string, number> = { waiting: 0, busy: 1, starting: 2, idle: 3, exited: 4, stopped: 5, hibernated: 6 };

function renderBoard(focusSearch = false) {
  if (!boardOpen) return;
  const q = boardFilter.q.toLowerCase();
  const all = S.sessions.filter((s) => s.profile !== "shell").map((s) => ({ s, st: statusOf(s) }));
  const counts: Record<string, number> = {};
  for (const x of all) counts[x.st.status] = (counts[x.st.status] ?? 0) + 1;
  const shown = all
    .filter(({ s, st }) => (!boardFilter.ws || s.workspaceId === boardFilter.ws) && (boardFilter.st === "all" || st.status === boardFilter.st || (boardFilter.st === "asleep" && st.status === "hibernated")))
    .filter(({ s }) => !q || `${s.name} ${handle(s)} ${proj(s.projectId)?.name} ${ws(s.workspaceId)?.name}`.toLowerCase().includes(q))
    .sort((a, b) => (ST_ORDER[a.st.status] ?? 9) - (ST_ORDER[b.st.status] ?? 9) || (proj(a.s.projectId)?.name ?? "").localeCompare(proj(b.s.projectId)?.name ?? "") || a.s.name.localeCompare(b.s.name));
  const totalCost = all.reduce((t, x) => t + (x.st.running ? x.st.cost ?? 0 : 0), 0);
  const search = h("input", { value: boardFilter.q, placeholder: "filter agents…", oninput: (e: Event) => ((boardFilter.q = (e.target as HTMLInputElement).value), renderBoard(true)) }) as HTMLInputElement;
  const chip = (st: string, label: string) => h("button", { class: `bchip ${boardFilter.st === st ? "on" : ""} ${st}`, onclick: () => ((boardFilter.st = st), renderBoard()) }, [label]);
  const card = ({ s, st }: { s: Session; st: Shared }) => {
    const unread = actualRooms(s).reduce((t, r) => t + r.unread, 0);
    const next = (s.schedules ?? []).filter((x) => x.on).map(nextRunText)[0];
    const ctx = st.ctxPct != null ? h("span", { class: `meter ${st.ctxPct >= 92 ? "crit" : st.ctxPct >= 80 ? "warn" : ""}` }, [`ctx ${st.ctxPct.toFixed(0)}%`]) : "";
    return h("div", { class: `bcard ${st.status}`, onclick: () => (toggleBoard(false), setFocus(s.id)), title: "click to jump" }, [
      h("div", { class: "bc-top" }, [h("span", { class: `dot ${st.status}` }), h("b", {}, [s.name]), h("span", { class: "bc-st" }, [st.status === "hibernated" ? "asleep" : st.status]), h("span", { class: "sp" }), ctx,
        st.cost != null && st.running ? h("span", { class: "meter" }, [`≈$${st.cost.toFixed(st.cost < 10 ? 2 : 0)}`]) : ""]),
      h("div", { class: "bc-sub" }, [`${proj(s.projectId)?.name ?? ""} / ${ws(s.workspaceId)?.name ?? ""} · ${handle(s)}`]),
      h("div", { class: "bc-line mono" }, [st.line || (st.running ? "" : "—")]),
      h("div", { class: "bc-foot" }, [
        s.watch?.on ? h("span", { title: "watching rooms" }, ["👁"]) : "",
        next ? h("span", { title: "next scheduled prompt" }, [`⏰ ${next}`]) : "",
        unread ? h("span", { class: "unread", title: "unread in its Parley rooms" }, [String(unread)]) : "",
        h("span", { class: "sp" }),
        !st.running ? h("button", { onclick: (e: MouseEvent) => (e.stopPropagation(), emit("start-session", { id: s.id })), title: "resume its conversation" }, ["▶"]) : "",
      ]),
    ]);
  };
  boardEl.replaceChildren(h("div", { class: "board" }, [
    h("div", { class: "board-head" }, [
      h("b", {}, ["Mission control"]), search,
      h("select", { onchange: (e: Event) => ((boardFilter.ws = (e.target as HTMLSelectElement).value), renderBoard()) },
        [h("option", { value: "" }, ["all workspaces"]), ...S.workspaces.map((w) => h("option", { value: w.id, selected: boardFilter.ws === w.id }, [w.name]))]),
      chip("all", `all ${all.length}`), chip("waiting", `⏳ waiting ${counts.waiting ?? 0}`), chip("busy", `busy ${counts.busy ?? 0}`), chip("idle", `idle ${counts.idle ?? 0}`),
      chip("asleep", `💤 ${counts.hibernated ?? 0}`), chip("stopped", `stopped ${(counts.stopped ?? 0) + (counts.exited ?? 0)}`),
      h("span", { class: "sp" }), h("span", { class: "hint" }, [totalCost ? `≈$${totalCost.toFixed(0)} today` : ""]),
      h("button", { onclick: () => toggleBoard(false), title: "close (Esc / Ctrl+Shift+M)" }, ["✕"]),
    ]),
    h("div", { class: "board-grid" }, shown.map(card)),
    bgJobs.length ? h("div", { class: "board-bg" }, [
      h("div", { class: "hint" }, [h("b", {}, [`Claude background jobs (${bgJobs.length})`]), " — Claude's own scheduled/cron sessions; read-only here. Attach opens a pane; leaving it detaches, the job keeps running."]),
      h("div", { class: "board-grid" }, bgJobs.map((j) => h("div", { class: `bcard bg ${j.state ?? ""}` }, [
        h("div", { class: "bc-top" }, [h("span", { class: `dot ${j.state === "working" ? "busy" : j.state === "blocked" ? "waiting" : "idle"}` }), h("b", {}, [j.name]), h("span", { class: "bc-st" }, [j.state ?? j.status ?? ""])]),
        h("div", { class: "bc-sub" }, [`${j.cwd.replace(HOME, "~")} · ${j.id}`]),
        h("div", { class: "bc-foot" }, [h("span", { class: "sp" }), h("button", { onclick: () => (toggleBoard(false), attachBgJob(j)) }, ["attach"])]),
      ]))),
    ]) : "",
  ]));
  if (focusSearch) (search.focus(), search.setSelectionRange(search.value.length, search.value.length));
}
setInterval(() => boardOpen && !document.activeElement?.closest(".board-head") && renderBoard(), 2000);
boardEl.addEventListener("keydown", (e) => { if (e.key === "Escape") toggleBoard(false); e.stopPropagation(); });

// ---------------------------------------------------------------- Claude background jobs (read-only)

interface BgJob { id: string; name: string; state?: string; status?: string; cwd: string; sessionId?: string; pid?: number }
let bgJobs: BgJob[] = [];
async function refreshBgJobs() {
  bgJobs = await invoke<BgJob[]>("claude_bg_jobs").catch((e) => (invoke("debug_log", { msg: `bg jobs error: ${e}` }), []));
  if (boardOpen) renderBoard();
}
if (VIEW.kind === "main") setTimeout(refreshBgJobs, 8000), setInterval(refreshBgJobs, 60000);

/** open a pane that attaches to a background job (exiting detaches; the job keeps running) */
function attachBgJob(j: BgJob) {
  const ex = S.sessions.find((x) => x.startup === `claude attach ${j.id}`);
  if (ex) return setFocus(ex.id), void start(ex);
  const p = S.projects.filter((x) => !x.isDefault && x.cwd && (j.cwd === x.cwd || j.cwd.startsWith(x.cwd + "/"))).sort((a, b) => b.cwd.length - a.cwd.length)[0]
    ?? defProject(S.workspaces.find((w) => w.name.toLowerCase() === "default")?.id ?? S.activeWorkspace!);
  const s: Session = { id: uid("s"), name: `bg: ${j.name}`, profile: "shell", workspaceId: p.workspaceId, projectId: p.id, group: "background",
    cwd: j.cwd, args: [], startup: `claude attach ${j.id}`, autostart: false, rooms: [], order: Date.now() };
  S.sessions.push(s);
  const hh = host(s)!;
  hh.layout = L.split(hh.layout, undefined, s.id, "row");
  saveNow();
  renderAll();
  start(s).then(() => setFocus(s.id));
}

// ---------------------------------------------------------------- remote boxes (ssh)

/** "Where on the deck?" rows for a dialog: workspace and project (existing or a new one, named
 *  here) and an optional group. `suggest()` names the project when the field is left empty. */
function placePicker(suggest: () => string) {
  const NEW = "\u0000new";
  const wsSel = h("select", {}, []) as HTMLSelectElement;
  const wsNew = h("input", { type: "text", placeholder: "name of the new workspace" }) as HTMLInputElement;
  const pjSel = h("select", {}, []) as HTMLSelectElement;
  const pjNew = h("input", { type: "text" }) as HTMLInputElement;
  const group = h("input", { type: "text", placeholder: "optional" }) as HTMLInputElement;
  // a project / workspace window offers itself first
  const own = VIEW.kind === "project" ? proj(VIEW.target) : undefined;
  const homeWs = own?.workspaceId || (VIEW.kind === "workspace" ? VIEW.target : S.activeWorkspace);
  wsSel.replaceChildren(...S.workspaces.filter((w) => !w.quick).map((w) => h("option", { value: w.id, selected: w.id === homeWs }, [w.name])), h("option", { value: NEW }, ["＋ new workspace…"]));
  const fillProjects = () => {
    const want = suggest();
    const list = wsSel.value === NEW ? [] : S.projects.filter((p) => p.workspaceId === wsSel.value);
    const hit = list.find((p) => p.id === own?.id) || list.find((p) => !p.isDefault && p.name === want);
    pjSel.replaceChildren(...list.map((p) => h("option", { value: p.id, selected: p === hit }, [p.name])), h("option", { value: NEW, selected: !hit }, ["＋ new project…"]));
    sync();
  };
  const sync = () => {
    wsNew.style.display = wsSel.value === NEW ? "" : "none";
    pjNew.style.display = pjSel.value === NEW ? "" : "none";
    pjNew.placeholder = `name of the new project (empty = ${suggest() || "…"})`;
  };
  wsSel.onchange = fillProjects;
  pjSel.onchange = sync;
  fillProjects();
  return {
    rows: [
      h("div", { class: "fr" }, [h("span", {}, ["Workspace"]), wsSel, wsNew]),
      h("div", { class: "fr" }, [h("span", {}, ["Project"]), pjSel, pjNew]),
      h("div", { class: "fr" }, [h("span", {}, ["Group"]), group]),
    ],
    /** call when what `suggest()` returns has changed */
    refresh: () => { const keep = pjSel.value; fillProjects(); if (keep !== NEW && [...pjSel.options].some((o) => o.value === keep)) pjSel.value = keep; sync(); },
    /** creates what is new; undefined (with a toast) when a name is missing */
    resolve(): { wid: string; pj: Project; group: string } | undefined {
      let wid = wsSel.value;
      if (wid === NEW) {
        const name = wsNew.value.trim();
        if (!name) return void toast("name the new workspace");
        const ex = S.workspaces.find((w) => w.name.toLowerCase() === name.toLowerCase());
        if (ex) wid = ex.id;
        else { const w = { id: uid("ws"), name, cols: 0 }; S.workspaces.push(w); defProject(w.id); wid = w.id; }
      }
      let pj = S.projects.find((p) => p.id === pjSel.value && p.workspaceId === wid);
      if (!pj) {
        const name = pjNew.value.trim() || suggest();
        if (!name) return void toast("name the new project");
        pj = S.projects.find((p) => p.workspaceId === wid && !p.isDefault && p.name === name);
        if (!pj) (pj = { id: uid("pj"), name, workspaceId: wid, cwd: "", order: Date.now() }), S.projects.push(pj);
      }
      return { wid, pj, group: group.value.trim() };
    },
  };
}

/** Pick tmux sessions of another machine and show them as panes (ssh attach). */
function remoteDialog(preset?: string) {
  const known = [...new Set([...(S.settings.remoteHosts ?? []), ...S.sessions.flatMap((x) => (x.remote && !x.remote.via ? [x.remote.host] : []))])];
  const hostIn = h("input", { type: "text", placeholder: "host or user@host (as in ~/.ssh/config)", value: preset ?? known[0] ?? "" }) as HTMLInputElement;
  // dropdown: hosts used before first, then the rest of ~/.ssh/config
  const hostSel = h("select", { class: "hostsel", title: "hosts used before, and hosts from ~/.ssh/config" }, [
    h("option", { value: "" }, ["saved hosts…"]),
    ...known.map((x) => h("option", { value: x }, [x])),
  ]) as HTMLSelectElement;
  hostSel.onchange = () => { if (!hostSel.value) return; hostIn.value = hostSel.value; hostSel.value = ""; void load(); };
  invoke<string[]>("remote_hosts").then((hs) => {
    const more = hs.filter((x) => !known.includes(x));
    if (more.length) hostSel.append(h("optgroup", { label: "~/.ssh/config" }, more.map((x) => h("option", { value: x }, [x]))));
  }).catch(() => {});
  // how to get there: ssh, or a transport plugin (a file in ~/.config/tyotor/transports/)
  const viaSel = h("select", { class: "hostsel", title: "ssh, or a transport plugin from the transports folder (e.g. reach)" }, [h("option", { value: "" }, ["ssh"])]) as HTMLSelectElement;
  const via = () => viaSel.value;
  invoke<string[]>("remote_transports").then((ts) => ts.forEach((t) => viaSel.append(h("option", { value: t }, [`via ${t}`])))).catch(() => {});
  viaSel.onchange = () => {
    hostSel.style.display = via() ? "none" : "";
    hostIn.placeholder = via() ? "machine name (empty = every machine it can see)" : "host or user@host (as in ~/.ssh/config)";
    if (via()) hostIn.value = "";
    rows = []; listed = ""; out.replaceChildren();
    if (via()) void load();
  };
  const out = h("div", { class: "rlist" }, []);
  let rows: { r: RemoteSession; on: HTMLInputElement }[] = [];
  let listed = "";
  const place = placePicker(() => (listed || hostIn.value.trim() || via()).replace(/^.*@/, ""));
  const have = (hn: string, r: RemoteSession) => S.sessions.some((x) => x.remote && x.remote.host === (r.host || hn) && x.remote.tmux === r.tmux && (x.remote.socket || "") === (r.socket || "") && (x.remote.via || "") === via());
  const load = async () => {
    const hn = hostIn.value.trim(), v = via();
    if (!hn && !v) return;
    out.replaceChildren(h("p", { class: "hint" }, [`asking ${hn || v}…`]));
    rows = [];
    const b = await invoke<RemoteBox>("remote_list", { host: hn, via: v || null }).catch((e) => ({ host: hn, sessions: [], error: String(e) } as RemoteBox));
    if (hostIn.value.trim() !== hn || via() !== v) return;
    listed = hn;
    if (v) {
      place.refresh();
      if (b.error) return out.replaceChildren(h("p", { class: "err" }, [`${v}: ${b.error}`]));
      if (!b.sessions.length) return out.replaceChildren(h("p", {}, [`${v}: no sessions${hn ? " on " + hn : ""}. The other machine must be online and hosting its sessions.`]));
      rows = b.sessions.map((r) => ({ r, on: h("input", { type: "checkbox", disabled: have(hn, r) }) as HTMLInputElement }));
      return out.replaceChildren(h("table", { class: "imp" }, [
        h("tr", {}, ["", "name", "machine", "session", ""].map((x) => h("th", {}, [x]))),
        ...rows.map(({ r, on }) => h("tr", {}, [h("td", {}, [on]), h("td", {}, [r.name || r.tmux]), h("td", { class: "mono" }, [r.host || hn]), h("td", { class: "mono" }, [r.tmux]),
          h("td", { class: "hint" }, [have(hn, r) ? "on the deck" : r.attached ? "attached elsewhere" : ""])])),
      ]));
    }
    place.refresh();
    if (b.error) return out.replaceChildren(h("p", { class: "err" }, [`${hn}: ${b.error}`]), h("p", { class: "hint" }, ["Listing needs key-based login: `ssh ", hn, "` must work in a terminal without a password prompt."]));
    if (!b.sessions.length) return out.replaceChildren(h("p", {}, [`${hn}: no tmux sessions.`]));
    rows = b.sessions.map((r) => ({ r, on: h("input", { type: "checkbox", disabled: have(hn, r) }) as HTMLInputElement }));
    out.replaceChildren(h("table", { class: "imp" }, [
      h("tr", {}, ["", "name", "server", "running", "dir", ""].map((x) => h("th", {}, [x]))),
      ...rows.map(({ r, on }) => h("tr", {}, [h("td", {}, [on]), h("td", {}, [r.name || r.tmux, r.agent && r.agent !== r.name ? h("span", { class: "ph" }, [` @${r.agent}`]) : ""]),
        h("td", { class: "mono" }, [r.socket ? `tmux -L ${r.socket}` : "tmux"]), h("td", { class: "mono" }, [r.command]), h("td", { class: "mono" }, [r.cwd]),
        h("td", { class: "hint" }, [have(hn, r) ? "on the deck" : r.attached ? "attached elsewhere" : ""])])),
    ]));
  };
  hostIn.addEventListener("keydown", (e) => { if (e.key === "Enter") (e.preventDefault(), e.stopPropagation(), void load()); });
  modal("Remote box", [
    h("p", { class: "hint" }, ["Shows tmux sessions of another machine as panes: view and type, like sitting in front of it. The agent keeps running there; closing the pane only disconnects. A box that runs Tyotor lists its agents by name. No status, meter, hibernate or schedules for remote panes."]),
    h("div", { class: "fr" }, [viaSel, hostIn, hostSel, h("button", { onclick: () => void load() }, ["List sessions"])]),
    out,
    h("h4", {}, ["Add the ticked sessions to"]),
    ...place.rows,
  ], () => {
    const picked = rows.filter((x) => x.on.checked);
    if (!picked.length) return toast("tick at least one session (press List sessions first)"), false;
    const at = place.resolve();
    if (!at) return false;
    const { wid, pj } = at;
    const v = via();
    let first: Session | undefined;
    picked.forEach(({ r }, i) => {
      const hn = r.host || listed;
      const s: Session = { id: uid("s"), name: `${r.name || r.tmux} @${hn.replace(/^.*@/, "")}`, profile: "attach", workspaceId: wid, projectId: pj.id, group: at.group, cwd: "", args: [],
        remote: { host: hn, socket: r.socket || undefined, tmux: r.tmux, ...(v ? { via: v } : {}) }, autostart: true, rooms: [], order: Date.now() + i };
      S.sessions.push(s);
      const hh = host(s)!;
      hh.layout = L.split(hh.layout, undefined, s.id, "row");
      first ??= s;
      void start(s);
    });
    if (!v) S.settings.remoteHosts = [listed, ...(S.settings.remoteHosts ?? []).filter((x) => x !== listed)].slice(0, 12);
    saveNow();
    renderAll();
    if (first) setFocus(first.id);
    return true;
  }, "Add to deck");
  if (hostIn.value) void load();
}

// ---------------------------------------------------------------- ⏰ scheduled prompts

const cronCache = new Map<string, Cron.Cron | null>();
const cronOf = (e: string) => (cronCache.has(e) ? cronCache.get(e)! : (cronCache.set(e, Cron.parseCron(e)), cronCache.get(e)!));
/** due firings waiting for an idle agent: "<session>:<schedule>" → {key, since} */
const pendingRuns = new Map<string, { key: string; since: number }>();

function schedLog(s: Session, key: string, label: string, result: string) {
  s.schedLog = [...(s.schedLog ?? []), { at: Date.now(), key, label, result }].slice(-20);
}

function schedulerTick() {
  const now = new Date();
  for (const s of S.sessions.filter(mine)) {
    for (const sc of s.schedules ?? []) {
      if (!sc.on) continue;
      const c = cronOf(sc.cron);
      if (!c) continue;
      const z = Cron.zoned(now, sc.tz || undefined);
      const key = Cron.minuteKey(z);
      const pk = `${s.id}:${sc.id}`;
      if (Cron.matches(c, z) && sc.lastKey !== key && !pendingRuns.has(pk)) pendingRuns.set(pk, { key, since: Date.now() });
      const p = pendingRuns.get(pk);
      if (!p) continue;
      const rt = RT.get(s.id);
      const label = sc.prompt.slice(0, 40);
      if (!rt?.running) {
        if (sc.wake && rt?.status !== "starting") { start(s); continue; } // resume, deliver once idle
        if (!sc.wake) { schedLog(s, p.key, label, s.hibernated ? "skipped (asleep)" : "skipped (not running)"); sc.lastKey = p.key; pendingRuns.delete(pk); save(); }
        continue;
      }
      if (Date.now() - p.since > (sc.graceMin ?? 15) * 60000) {
        schedLog(s, p.key, label, "missed (stayed busy)");
        sc.lastKey = p.key;
        pendingRuns.delete(pk);
        save();
        continue;
      }
      // same rules as watch rooms: idle, not waiting on a prompt, nobody typing
      if (rt.status !== "idle" || rt.waiting || Date.now() - rt.lastInput < 20000) continue;
      const t = Cron.zoned(now, sc.tz || undefined);
      const text = sc.prompt.replace(/\{name\}/g, s.name).replace(/\{date\}/g, p.key.slice(0, 10)).replace(/\{time\}/g, `${String(t.h).padStart(2, "0")}:${String(t.mi).padStart(2, "0")}`);
      typeInto(s, text, true);
      schedLog(s, p.key, label, "sent");
      sc.lastKey = p.key;
      pendingRuns.delete(pk);
      save();
      renderHeads();
    }
  }
}
setInterval(schedulerTick, 15000);

function nextRunText(sc: Schedule): string {
  const c = cronOf(sc.cron);
  if (!c) return "invalid cron";
  const n = Cron.nextRun(c, sc.tz || undefined);
  return n ? n.toLocaleString(undefined, { weekday: "short", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }) : "none within 8 days";
}

function schedulesDialog(s: Session) {
  const list: Schedule[] = JSON.parse(JSON.stringify(s.schedules ?? []));
  const box = h("div", { class: "scheds" });
  const zones = ["", "Australia/Sydney", "Australia/Perth", "Asia/Hong_Kong", "Asia/Tokyo", "Europe/London", "America/New_York", "America/Chicago", "UTC"];
  const draw = () => box.replaceChildren(...list.map((sc, i) => {
    const cron = h("input", { value: sc.cron, class: "mono", placeholder: "m h dom mon dow", oninput: (e: Event) => ((sc.cron = (e.target as HTMLInputElement).value), (nx.textContent = `next: ${nextRunText(sc)}`)) }) as HTMLInputElement;
    const tz = h("select", { onchange: (e: Event) => ((sc.tz = (e.target as HTMLSelectElement).value), (nx.textContent = `next: ${nextRunText(sc)}`)) },
      zones.map((z) => h("option", { value: z, selected: (sc.tz || "") === z }, [z || "local time"])));
    const nx = h("span", { class: "hint" }, [`next: ${nextRunText(sc)}`]);
    return h("div", { class: "sched" }, [
      h("div", { class: "fr" }, [
        h("input", { type: "checkbox", checked: sc.on, title: "enabled", onchange: (e: Event) => (sc.on = (e.target as HTMLInputElement).checked) }),
        cron, tz,
        h("label", { class: "follow", title: "resume the agent if it isn't running" }, [h("input", { type: "checkbox", checked: !!sc.wake, onchange: (e: Event) => (sc.wake = (e.target as HTMLInputElement).checked) }), "wake"]),
        h("button", { title: "remove", onclick: () => (list.splice(i, 1), draw()) }, ["✕"]),
      ]),
      h("textarea", { rows: 2, placeholder: "prompt — {name} {date} {time}", oninput: (e: Event) => (sc.prompt = (e.target as HTMLTextAreaElement).value) }, [sc.prompt]),
      nx,
    ]);
  }));
  draw();
  const preset = h("select", { onchange: (e: Event) => {
    const el = e.target as HTMLSelectElement;
    const p = el.value === "custom" ? { cron: "0 9 * * 1-5", tz: undefined } : Cron.PRESETS[+el.value];
    if (el.value !== "" && p) list.push({ id: uid("sc"), on: true, cron: p.cron, tz: p.tz, prompt: "" }), draw();
    el.value = "";
  } }, [h("option", { value: "" }, ["＋ add schedule…"]), ...Cron.PRESETS.map((p, i) => h("option", { value: String(i) }, [p.label])), h("option", { value: "custom" }, ["custom cron"])]);
  const copyTo = (scope: "group" | "project") => {
    const peers = S.sessions.filter((x) => x.id !== s.id && x.projectId === s.projectId && (scope === "project" || x.group === s.group) && x.profile !== "shell");
    for (const x of peers) x.schedules = [...(x.schedules ?? []).filter((y) => !list.some((z) => z.cron === y.cron && z.prompt === y.prompt)), ...list.map((y) => ({ ...y, id: uid("sc"), lastKey: undefined }))];
    toast(`copied ${list.length} schedule(s) to ${peers.length} agent(s) in this ${scope}`);
  };
  const log = (s.schedLog ?? []).slice(-8).reverse();
  modal(`⏰ Schedules — ${s.name}`, [
    h("p", { class: "hint" }, ["Delivered only when the agent is idle and nobody is typing in it; a busy agent gets up to 15 min, then the run counts as missed (never stacked). Times use the zone shown (daylight saving handled)."]),
    box,
    h("div", { class: "fr" }, [preset,
      h("button", { onclick: () => copyTo("group"), disabled: !s.group, title: s.group ? `every agent in group ${s.group}` : "no group" }, ["Copy to group"]),
      h("button", { onclick: () => copyTo("project") }, ["Copy to project"])]),
    log.length ? h("div", { class: "hint" }, [h("b", {}, ["Recent runs"]), ...log.map((l) => h("div", { class: "mono" }, [`${l.key}  ${l.result}  — ${l.label}`]))]) : "",
  ], () => {
    const bad = list.find((x) => !Cron.parseCron(x.cron));
    if (bad) return toast(`invalid cron: ${bad.cron}`), false;
    s.schedules = list.filter((x) => x.prompt.trim());
    save();
    renderHeads();
    return true;
  }, "Save");
}

// ---------------------------------------------------------------- watch rooms

const watchedRooms = (s: Session) => (s.watch?.rooms.length ? s.watch.rooms : actualRooms(s).map((r) => r.conv));

/**
 * For each watching agent: if its watched rooms have unread, it is idle, and the human
 * isn't typing in it, type the watch prompt. Backs off while unread isn't consumed and
 * pauses after watchMaxPerHour nudges (agents replying to each other forever).
 */
function watchTick() {
  if (!ROOMS.ok) return;
  const now = Date.now();
  for (const s of S.sessions) {
    const rt = RT.get(s.id);
    if (!s.watch?.on || !rt?.running || rt.watchPaused) continue;
    const want = new Set(watchedRooms(s));
    const hot = actualRooms(s).filter((r) => want.has(r.conv) && r.unread > 0);
    const unread = hot.reduce((a, r) => a + r.unread, 0);
    if (!unread) {
      rt.backoff = 0;
      continue;
    }
    if (rt.status !== "idle" || now - rt.lastInput < 20000) continue; // queue until idle & untouched
    const last = rt.wakes[rt.wakes.length - 1] || 0;
    if (now - last < S.settings.watchMinSec * 1000 * 2 ** rt.backoff) continue;
    rt.wakes = rt.wakes.filter((t) => now - t < 3600000);
    if (rt.wakes.length >= S.settings.watchMaxPerHour) {
      rt.watchPaused = `loop guard: ${rt.wakes.length} nudges in the last hour`;
      toast(`${s.name}: watch paused (${rt.watchPaused}) — click 👁 to resume`);
      renderHeads();
      continue;
    }
    if (last && unread >= rt.wakeUnread) rt.backoff = Math.min(rt.backoff + 1, 5); // last nudge didn't consume
    rt.wakes.push(now);
    rt.wakeUnread = unread;
    const prompt = (s.watch.prompt || S.settings.watchPrompt)
      .replace(/\{rooms\}/g, hot.map((r) => `#${r.conv} (${r.unread})`).join(", "))
      .replace(/\{name\}/g, s.name).replace(/\{agent\}/g, handle(s));
    typeInto(s, prompt, true).then(refreshRoomsSoon);
  }
}

function setWatch(s: Session, on: boolean) {
  const was = !!s.watch?.on;
  s.watch = { rooms: [], ...s.watch, on };
  if (was !== on && RT.get(s.id)?.running && s.profile !== "shell")
    toast(`${s.name}: Parley's Stop-hook mode changes on next restart (${on ? "off while watched" : "back on"})`);
  const rt = RT.get(s.id);
  if (rt) (rt.watchPaused = undefined), (rt.backoff = 0), (rt.wakes = []);
  save();
  renderHeads();
  renderSidebar();
  if (on) refreshRooms();
}

function watchDialog(s: Session) {
  const all = [...new Set([...s.rooms, ...actualRooms(s).map((r) => r.conv)])].sort();
  const w = s.watch ?? { on: true, rooms: [] };
  const allBox = h("input", { type: "checkbox", checked: !w.rooms.length }) as HTMLInputElement;
  const boxes = all.map((c) => [c, h("input", { type: "checkbox", checked: w.rooms.includes(c) }) as HTMLInputElement] as const);
  const prompt = h("textarea", { rows: 4, placeholder: S.settings.watchPrompt }, [w.prompt || ""]) as HTMLTextAreaElement;
  modal(`Watch rooms — ${s.name}`, [
    h("p", { class: "hint" }, ["When a watched room gets new messages and this agent is idle (and you're not typing in it), Tyotor types the prompt below. Busy agents are never interrupted; nudges back off and pause after the hourly limit."]),
    h("label", { class: "fr" }, [allBox, h("span", {}, ["all rooms it is in (follows membership)"])]),
    ...boxes.map(([c, b]) => h("label", { class: "fr" }, [b, h("span", { class: "chip joined", style: `--rc:${roomColor(c)}` }, [c])])),
    h("p", { class: "hint" }, ["Prompt (empty = default; {rooms} {name} {agent}):"]), prompt,
  ], () => {
    s.watch = { on: true, rooms: allBox.checked ? [] : boxes.filter(([, b]) => b.checked).map(([c]) => c), prompt: prompt.value.trim() || undefined };
    setWatch(s, true);
    return true;
  }, "Watch");
}

// ---------------------------------------------------------------- focus / selection

function setFocus(id: string) {
  const s = sess(id);
  if (!s) return;
  if (!mine(s)) return void emit("focus-session", { id });
  focusedId = id;
  lastFocus.set(s.workspaceId, id);
  const rt = RT.get(id);
  if (rt) rt.attention = false;
  inboxRead(id);
  attentionClear(id);
  if (VIEW.kind === "main" && S.activeWorkspace !== s.workspaceId) {
    S.activeWorkspace = s.workspaceId;
    zoomedId = undefined;
    save();
    renderStage();
  }
  if (S.ui.broadcast !== "off") renderHeads();
  if (viewMode() === "tabs" && rt && !rt.pane.isConnected) renderStage();
  else if (viewMode() === "tabs") renderSessionTabs();
  document.querySelectorAll(".pane").forEach((p) => p.classList.toggle("focused", (p as HTMLElement).dataset.id === id));
  focusTerm(id);
  // a tab pressed with the mouse takes the focus back right after this handler: focus the terminal again once the press is done
  setTimeout(() => focusedId === id && !(/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName || "") && !document.activeElement?.closest(".xterm")) && focusTerm(id), 0);
  renderSidebar();
}

/** Terminator-style broadcast: keystrokes in one pane go to every pane in scope. */
function broadcastTargets(src: Session): Session[] {
  const b = S.ui.broadcast;
  const pool = b === "off" ? [src]
    : b === "group" ? S.sessions.filter((x) => x.projectId === src.projectId && x.group === src.group)
    : b === "project" ? S.sessions.filter((x) => x.projectId === src.projectId)
    : b === "workspace" ? inWs(src.workspaceId)
    : S.sessions;
  return pool.filter((x) => x.id === src.id || RT.get(x.id)?.running);
}

function setBroadcast(b: Broadcast) {
  S.ui.broadcast = b;
  save();
  renderToolbar();
  renderHeads();
  document.body.classList.toggle("broadcasting", b !== "off");
  toast(b === "off" ? "broadcast off" : `broadcasting keystrokes → ${b}`);
}

function moveTo(s: Session, wid: string, near?: string, projectId?: string) {
  const from = host(s);
  if (from) from.layout = L.remove(from.layout, s.id);
  s.workspaceId = wid;
  s.projectId = projectId && proj(projectId)?.workspaceId === wid ? projectId : defProject(wid).id;
  const to = host(s);
  if (to) to.layout = L.split(to.layout, near, s.id, "row");
}

function targets(t: Target): Session[] {
  const f = sess(focusedId);
  switch (t) {
    case "focused": return f ? [f] : [];
    case "selected": return S.sessions.filter((s) => selected.has(s.id));
    case "group": return f ? S.sessions.filter((s) => s.projectId === f.projectId && s.group === f.group) : [];
    case "project": return f ? S.sessions.filter((s) => s.projectId === f.projectId) : [];
    case "workspace": return inWs(S.activeWorkspace || "");
    case "all": return S.sessions;
    default: return t.startsWith("room:") ? roomMembers(t.slice(5)) : [];
  }
}

// ---------------------------------------------------------------- rendering

const sidebar = document.getElementById("sidebar")!;
const stage = document.getElementById("stage")!;
const toolbar = document.getElementById("toolbar")!;

function renderAll() {
  document.body.classList.toggle("glyphs", S.settings.glyphs !== false);
  renderSidebar();
  renderStage();
  renderToolbar();
}

function dot(id: string) {
  const rt = RT.get(id);
  const s = sess(id);
  const sh = !rt && s ? statusOf(s) : undefined;
  const st = rt ? (rt.waiting ? "waiting" : rt.status) : sh?.status ?? "stopped";
  return h("span", { class: `dot ${st} ${(rt?.attention ?? sh?.attention) ? "attention" : ""}`, title: (st === "waiting" ? "needs you" : st === "busy" ? "working" : st === "idle" && (rt?.attention ?? sh?.attention) ? "finished, not looked at yet" : st) + (rt?.mode ? ` (${rt.mode})` : sh && st !== "stopped" ? " (in another window)" : "") });
}

// ---- drag & drop: reorder workspaces/projects/sessions, move projects & sessions around
const DT = { s: "text/tyotor", p: "text/tyotor-proj", w: "text/tyotor-ws" } as const;
let dragType = ""; // dataTransfer types are visible during dragover, values only on drop

/** where the mouse went down: drags that start within a few px are just shaky clicks */
let downAt = { x: 0, y: 0 }, moveAt = { x: 0, y: 0 };
addEventListener("mousedown", (e) => (downAt = moveAt = { x: e.clientX, y: e.clientY }), true);
// WebKit reports dragstart at the press point, so measure the last real movement instead
addEventListener("mousemove", (e) => e.buttons && (moveAt = { x: e.clientX, y: e.clientY }), true);

function dragSrc(el: HTMLElement, type: string, id: string) {
  el.setAttribute("draggable", "true");
  el.addEventListener("dragstart", (e) => {
    e.stopPropagation();
    const moved = Math.hypot(moveAt.x - downAt.x, moveAt.y - downAt.y);
    if (moved < 8) return void e.preventDefault(); // shaky click, not a drag
    invoke("debug_log", { msg: `dragstart ${type} ${id}` });
    dragType = type;
    e.dataTransfer!.setData(type, id);
    e.dataTransfer!.effectAllowed = "move";
  });
  el.addEventListener("dragend", endDrag);
}
/** Re-rendering replaces the dragged element and cancels the drag, so status updates
 *  are held while dragging and flushed once at the end. */
let renderHeld = false;
function endDrag() {
  dragType = "";
  document.querySelectorAll(".dropok").forEach((el) => el.classList.remove("dropok"));
  if (renderHeld) (renderHeld = false), renderSidebar(), renderHeads();
}
// Self-healing: a cancelled drag whose source was replaced never fires dragend. Any plain mouse
// movement (no button held — impossible during a real drag) or losing focus ends it.
addEventListener("mousemove", (e) => dragType && e.buttons === 0 && endDrag(), true);
addEventListener("blur", () => dragType && endDrag());
document.addEventListener("dragend", () => dragType && endDrag(), true);
document.addEventListener("drop", () => setTimeout(() => dragType && endDrag(), 0), true);
function dropOn(el: HTMLElement, types: string[], fn: (type: string, id: string) => void) {
  el.addEventListener("dragover", (e) => {
    const t = types.find((x) => e.dataTransfer!.types.includes(x));
    if (!t) return;
    e.preventDefault();
    e.stopPropagation();
    el.classList.add("dropok");
  });
  el.addEventListener("dragleave", () => el.classList.remove("dropok"));
  el.addEventListener("drop", (e) => {
    el.classList.remove("dropok");
    invoke("debug_log", { msg: `drop on ${el.className} types=${[...e.dataTransfer!.types].join(",")}` });
    const t = types.find((x) => e.dataTransfer!.types.includes(x));
    if (!t) return;
    e.preventDefault();
    e.stopPropagation();
    fn(t, e.dataTransfer!.getData(t));
  });
}

/** Move a session into project/group (any workspace), optionally just before another session. */
function placeSession(s: Session, pid: string, group: string, before?: Session) {
  const p = proj(pid);
  if (!p || s.id === before?.id) return;
  if (s.workspaceId !== p.workspaceId) moveTo(s, p.workspaceId, before?.id, p.id);
  s.projectId = p.id;
  s.group = group;
  const peers = inProject(p.id).filter((x) => (x.group || "") === group && x.id !== s.id);
  const at = before ? peers.findIndex((x) => x.id === before.id) : peers.length;
  peers.splice(at < 0 ? peers.length : at, 0, s);
  peers.forEach((x, i) => (x.order = i));
  // keep the split tree's leaf order in step (matters for tab view)
  const hh = host(s);
  if (hh?.layout && before && L.leaves(hh.layout).includes(before.id)) {
    const order = L.leaves(hh.layout).filter((x) => x !== s.id);
    order.splice(order.indexOf(before.id), 0, s.id);
    hh.layout = L.permute(hh.layout, order);
  }
  save();
  renderAll();
  adoptMine();
}

function reorderWorkspace(id: string, beforeId: string) {
  if (id === beforeId) return;
  const w = ws(id);
  if (!w) return;
  S.workspaces = S.workspaces.filter((x) => x.id !== id);
  S.workspaces.splice(Math.max(0, S.workspaces.findIndex((x) => x.id === beforeId)), 0, w);
  save();
  renderAll();
}

function reorderProject(id: string, beforeId: string) {
  const p = proj(id), b = proj(beforeId);
  if (!p || !b || p.id === b.id || b.isDefault) return;
  if (p.workspaceId !== b.workspaceId) return moveProject(p, b.workspaceId);
  const list = projectsIn(p.workspaceId).filter((x) => !x.isDefault && x.id !== p.id);
  list.splice(list.indexOf(b), 0, p);
  list.forEach((x, i) => (x.order = i + 1));
  save();
  renderSidebar();
}

/** session tab reorder: same tree shape, leaves permuted */
function reorderTab(id: string, beforeId: string) {
  const s = sess(id), b = sess(beforeId);
  if (!s || !b || s.id === b.id) return;
  const hh = host(b);
  if (!hh?.layout) return;
  if (host(s) !== hh) return placeSession(s, b.projectId, b.group || "", b);
  const order = L.leaves(hh.layout).filter((x) => x !== s.id);
  order.splice(order.indexOf(b.id), 0, s.id);
  hh.layout = L.permute(hh.layout, order);
  save();
  renderAll();
}

async function moveToGroupDialog(s: Session) {
  const groups = [...new Set(inProject(s.projectId).map((x) => x.group).filter(Boolean))];
  const g = await ask(`Group for ${s.name}`, groups.length ? `existing: ${groups.join(", ")} · empty = no group` : "empty = no group", s.group || "");
  if (g == null) return;
  placeSession(s, s.projectId, g.trim());
}

// ---- sidebar folding + scope (per window, UI-only → localStorage keyed by window label)
const uiKey = (k: string) => `tyotor.${LABEL}.${k}`;
const foldSet = new Set<string>(JSON.parse(localStorage.getItem(uiKey("folds")) || "[]"));
const folded = (k: string) => foldSet.has(k);
function caret(k: string) {
  return h("span", {
    class: "caret", title: folded(k) ? "expand" : "collapse",
    onclick: (e: MouseEvent) => {
      e.stopPropagation();
      folded(k) ? foldSet.delete(k) : foldSet.add(k);
      localStorage.setItem(uiKey("folds"), JSON.stringify([...foldSet]));
      renderSidebar();
    },
  }, [folded(k) ? "▸" : "▾"]);
}
/** pop-outs default to showing only their own project/workspace; main shows everything */
function sideScope(): "window" | "all" {
  return (localStorage.getItem(uiKey("scope")) as "window" | "all") || (VIEW.kind === "main" ? "all" : "window");
}
function setSideScope(v: "window" | "all") {
  localStorage.setItem(uiKey("scope"), v);
  renderSidebar();
}
/** is this project shown in this window? */
function projectHere(p: Project): boolean {
  const wins = S.windows || [];
  if (VIEW.kind === "project") return p.id === VIEW.target;
  const poppedP = wins.some((x) => x.kind === "project" && x.target === p.id);
  if (VIEW.kind === "workspace") return p.workspaceId === VIEW.target && !poppedP;
  return !poppedP && !wins.some((x) => x.kind === "workspace" && x.target === p.workspaceId);
}

/** this build, and whether a newer one has been installed since the window started */
let APP: { version: string; build: string; stale: boolean } | undefined;
const refreshApp = () => invoke<typeof APP>("app_info").then((a) => {
  const changed = !APP || APP.stale !== a!.stale;
  APP = a;
  if (changed) renderSidebar();
}).catch(() => {});
refreshApp();
setInterval(refreshApp, 60000);

/** Leave Tyotor (every window). Agents under tmux keep running and come back on the next start. */
function quitApp(restart: boolean) {
  const direct = S.sessions.filter((x) => RT.get(x.id)?.running && !x.remote && !x.tmuxName);
  const warn = direct.length ? `\n\n${direct.length} pane(s) run without tmux and will STOP: ${direct.slice(0, 5).map((x) => x.name).join(", ")}` : "";
  modal(restart ? "Restart Tyotor" : "Quit Tyotor", [h("p", {}, [`${restart ? "Close every Tyotor window and start it again" : "Close every Tyotor window"}. Agents under tmux keep running.${warn}`])], () => {
    saveNow();
    setTimeout(() => invoke("app_quit", { restart }), 300);
    return true;
  }, restart ? "Restart" : "Quit");
}

function renderSidebar() {
  if (dragType) return void (renderHeld = true);
  renderTabs();
  sidebar.replaceChildren(
    h("div", { class: "brand" }, ["Tyotor ",
      APP ? h("span", { class: "ver", title: `version ${APP.version}\nbuild ${APP.build}` }, [`v${APP.version} · ${APP.build.split(" ")[0]}`]) : ""]),
    h("div", { class: "actions" }, [
      h("button", { onclick: () => editSession() }, ["+ Agent"]),
      h("button", { onclick: () => (emit("restore-all"), restoreAll()), title: "Start every autostart session (all windows)" }, ["⟳ Restore all"]),
      h("button", { onclick: importDialog }, ["Import"]),
      h("button", { onclick: settingsDialog, title: "Settings" }, ["⚙"]),
    ]),
    ...S.workspaces.map((w, wi) => {
      // "This window" scope: only what this window shows
      const projs = projectsIn(w.id).filter((p) => sideScope() === "all" || projectHere(p));
      if (sideScope() === "window" && !projs.length) return "";
      const list = inWs(w.id).filter((x) => projs.some((p) => p.id === x.projectId));
      const running = list.filter((s) => RT.get(s.id)?.running).length;
      const wFold = folded(`w:${w.id}`);
      const wHead = h("div", { class: "ws-head", onclick: () => activate(w.id), ondblclick: () => renameWorkspace(w), oncontextmenu: (e: MouseEvent) => wsMenu(e, w) }, [
          caret(`w:${w.id}`),
          h("span", { class: "ws-key" }, [wi < 9 ? `${wi + 1}` : ""]),
          h("span", { class: "ws-name" }, [w.name]),
          h("span", { class: "ws-count" }, [`${running}/${list.length}`]),
        ]);
      dragSrc(wHead, DT.w, w.id);
      dropOn(wHead, [DT.w, DT.p, DT.s], (t, id) => {
        if (t === DT.w) reorderWorkspace(id, w.id);
        else if (t === DT.p) { const p = proj(id); if (p && p.workspaceId !== w.id) moveProject(p, w.id); }
        else { const x = sess(id); if (x) placeSession(x, defProject(w.id).id, ""); }
      });
      return h("div", { class: `ws ${w.id === S.activeWorkspace ? "active" : ""}` }, [
        wHead,
        ...(wFold ? [] : projs.flatMap((p, _pi, all) => {
          const ps = inProject(p.id);
          // a workspace with only its default project shows groups directly (no extra level)
          const showHead = all.length > 1 && (!p.isDefault || ps.length);
          if (!showHead && !ps.length) return [];
          const groups = [...new Set(ps.map((x) => x.group || ""))];
          const prun = ps.filter((x) => RT.get(x.id)?.running).length;
          const pFold = showHead && folded(`p:${p.id}`);
          return [h("div", { class: "proj" }, [
            showHead ? projHead(p, ps, prun) : "",
            ...(pFold ? [] : groups.map((g) => {
              const gk = `g:${p.id}:${g}`;
              return h("div", { class: "grp" }, [
                g ? grpHead(p, g, gk, ps) : "",
                ...(g && folded(gk) ? [] : ps.filter((x) => (x.group || "") === g).map((s) => sessionRow(s))),
              ]);
            })),
          ])];
        })),
      ]);
    }),
    h("button", { class: "add-ws", onclick: addWorkspace }, ["+ workspace"]),
  );
  if (S.ui.sideView === "rooms") sidebar.replaceChildren(...[...sidebar.children].slice(0, 2), viewToggle(), ...roomsView());
  else sidebar.insertBefore(viewToggle(), sidebar.children[2]);
}

/** Should a new agent here get its own git worktree? group → project → workspace → global setting. */
function wtDefault(wid: string, pid?: string, group?: string): boolean {
  const p = proj(pid);
  return (group ? p?.groupWorktree?.[group] : undefined) ?? p?.worktree ?? ws(wid)?.worktree ?? !!S.settings.worktreeDefault;
}

/** Menu entry "Own worktree for new agents": inherit / on / off for one level. */
function wtMenu(cur: boolean | undefined, inherited: boolean, set: (v: boolean | undefined) => void): MenuItem {
  const mark = (on: boolean, l: string) => (on ? "✓ " : "   ") + l;
  const pick = (v: boolean | undefined) => () => (set(v), save());
  return ["Own worktree for new agents", [
    [mark(cur === undefined, `Inherit (${inherited ? "on" : "off"})`), pick(undefined)],
    [mark(cur === true, "On"), pick(true)],
    [mark(cur === false, "Off"), pick(false)],
  ]];
}

function grpMenu(e: MouseEvent, p: Project, g: string) {
  menu(e, [
    ["+ Agent in group", () => editSession(undefined, p.workspaceId, undefined, p.id, g)],
    wtMenu(p.groupWorktree?.[g], wtDefault(p.workspaceId, p.id), (v) => {
      const m = (p.groupWorktree ||= {});
      if (v === undefined) delete m[g]; else m[g] = v;
    }),
  ]);
}

function projHead(p: Project, ps: Session[], prun: number) {
  const el = h("div", { class: "proj-head", title: `${p.cwd || "(no default dir)"}\nclick: select project · drag: move/reorder · right-click: menu`,
    onclick: () => (ps.forEach((x) => selected.add(x.id)), renderSidebar()), oncontextmenu: (e: MouseEvent) => projectMenu(e, p) }, [
    caret(`p:${p.id}`), h("span", { class: "ws-name" }, [p.name]),
    p.mute ? h("span", { class: "muted-ic", title: "notifications muted for this project" }, ["🔕"]) : "",
    ps.some((x) => RT.get(x.id)?.attention ?? statusOf(x)?.attention) ? h("span", { class: "unread-dot", title: "unread: an agent here finished or needs you" }) : "",
    h("span", { class: "ws-count" }, [`${prun}/${ps.length}`]),
  ]);
  if (!p.isDefault) dragSrc(el, DT.p, p.id);
  dropOn(el, [DT.p, DT.s], (t, id) => {
    if (t === DT.p) reorderProject(id, p.id);
    else { const x = sess(id); if (x) placeSession(x, p.id, ""); }
  });
  return el;
}

function grpHead(p: Project, g: string, gk: string, ps: Session[]) {
  const el = h("div", { class: "grp-name", oncontextmenu: (e: MouseEvent) => grpMenu(e, p, g), onclick: () => (ps.filter((x) => x.group === g).forEach((x) => selected.add(x.id)), renderSidebar()), title: "click: select whole group · drop an agent here to move it into this group · right-click: menu" }, [caret(gk), g]);
  dropOn(el, [DT.s], (_t, id) => { const x = sess(id); if (x) placeSession(x, p.id, g); });
  return el;
}

function sessionRow(s: Session): HTMLElement {
  const el = sessionRowEl(s);
  dragSrc(el, DT.s, s.id);
  dropOn(el, [DT.s], (_t, id) => { const x = sess(id); if (x) placeSession(x, s.projectId, s.group || "", s); });
  return el;
}

function sessionRowEl(s: Session): HTMLElement {
  return (
              h("div", { class: `row ${s.id === focusedId ? "focused" : ""} ${mine(s) ? "" : "elsewhere"}`, title: mine(s) ? "" : "in another window — click to go there",
                onmousedown: (e: MouseEvent) => e.button === 0 && !(e.target as HTMLElement).closest("input,button") && setFocus(s.id), oncontextmenu: (e: MouseEvent) => sessMenu(e, s) }, [
                h("input", { type: "checkbox", checked: selected.has(s.id), onclick: (e: Event) => { e.stopPropagation(); (e.target as HTMLInputElement).checked ? selected.add(s.id) : selected.delete(s.id); } }),
                dot(s.id),
                s.watch?.on ? h("span", { class: "eye-s", title: "watching rooms" }, ["👁"]) : "",
                h("span", { class: "nm", title: `${s.name}\n@${handle(s)}\n${proj(s.projectId)?.name ?? ""}${s.group ? " / " + s.group : ""} · ${s.profile}\n${s.cwd}${s.sessionId ? "\n" + s.sessionId : ""}` }, [s.hibernated ? `💤 ${s.name}` : s.name]),
                ...[...new Set([...s.rooms, ...actualRooms(s).map((r) => r.conv)])].slice(0, 4).map((c) => {
                  const ok = actualRooms(s).some((r) => r.conv === c);
                  return h("span", { class: `rdot ${ok ? "" : "missing"}`, style: `--rc:${roomColor(c)}`, title: `${c}${ok ? "" : " (intended, not joined)"}` });
                }),
                meter(RT.get(s.id), true),
                h("span", { class: "mem" }, [fmtMem(RT.get(s.id)?.running ? RT.get(s.id)?.live?.rssKb : undefined)]),
                h("span", { class: "badge" }, [s.profile]),
              ]));
}

function projectMenu(e: MouseEvent, p: Project) {
  const others = S.workspaces.filter((w) => w.id !== p.workspaceId);
  menu(e, [
    ["+ Agent in project", () => editSession(undefined, p.workspaceId, undefined, p.id)],
    ...(VIEW.kind !== "project" ? [["⧉ Open project in its own window", () => popOut("project", p.id)] as [string, () => void]] : []),
    ["+ Shell in project", () => newShell(undefined, "row", p.workspaceId, p.id)],
    ["⟳ Restore project", () => restoreList(inProject(p.id))],
    ["💤 Hibernate idle agents", () => inProject(p.id).filter((x) => RT.get(x.id)?.status === "idle").forEach(hibernate)],
    ["-", () => {}],
    ["Rename…", async () => { const v = await ask("Project name", "", p.name); if (v) (p.name = v.trim()), save(), renderSidebar(); }],
    ["Default directory…", async () => { const v = await ask("Default directory for new agents", "", p.cwd || HOME); if (v != null) (p.cwd = v.trim()), save(), renderSidebar(); }],
    wtMenu(p.worktree, ws(p.workspaceId)?.worktree ?? !!S.settings.worktreeDefault, (v) => (p.worktree = v)),
    [p.mute ? "🔔 Unmute notifications" : "🔕 Mute notifications", () => ((p.mute = !p.mute || undefined), save(), renderSidebar())],
    ["Save as team template…", () => saveTeamTemplate(p)],
    ["New team from template…", () => newTeamDialog(p.workspaceId)],
    ["Default rooms…", async () => { const v = await ask("Intended rooms for new agents (comma separated)", "", (p.rooms || []).join(", ")); if (v != null) (p.rooms = v.split(",").map((x) => x.trim()).filter(Boolean)), save(); }],
    ...others.map((w) => [`Move project to ${w.name}`, () => moveProject(p, w.id)] as [string, () => void]),
    ...(p.isDefault ? [] : [["Delete project (agents move to Default)", () => {
      const d = defProject(p.workspaceId);
      for (const x of inProject(p.id)) x.projectId = d.id;
      S.projects = S.projects.filter((x) => x.id !== p.id);
      save(); renderAll();
    }] as [string, () => void]]),
  ]);
}

// ---------------------------------------------------------------- session recording (asciicast via tmux pipe-pane)

const recDirs = new Map<string, string>();
/** tell tmux to (stop) copy(ing) the pane's output into `tyotor rec`; safe to repeat */
function mouseApply(s: Session) {
  if (s.tmuxName && (s.backend || S.settings.backend) === "tmux") invoke("tmux_mouse", { name: s.tmuxName, on: !!s.mouse, tmuxSocket: S.settings.tmuxSocket });
}
async function recordApply(s: Session, on: boolean, say = false) {
  if (!s.tmuxName || (s.backend || S.settings.backend) !== "tmux") return say ? toast("recording needs the tmux backend") : undefined;
  try {
    const dir = await invoke<string>("record_set", { tmuxName: s.tmuxName, name: s.name, on, tmuxSocket: S.settings.tmuxSocket });
    recDirs.set(s.id, dir);
    if (say) toast(on ? `recording ${s.name} → ${dir.replace(HOME, "~")} · replay: tyotor play "${s.name}"` : `recording of ${s.name} stopped (files kept)`);
  } catch (e) {
    if (say) toast(`recording: ${e}`);
  }
}
function toggleRecord(s: Session) {
  s.record = !s.record;
  save();
  renderHeads();
  if (RT.get(s.id)?.running) recordApply(s, s.record, true);
  else toast(s.record ? `${s.name} will be recorded from its next start` : `${s.name} will not be recorded`);
}

// ---------------------------------------------------------------- git worktree per agent: diff / merge panel

interface WtStatus { exists: boolean; dirty: string; ahead: number; behind: number; log: string; stat: string; diff: string; truncated: boolean; repoBranch: string; repoDirty: boolean }

// Review notes: click a line of the diff, write a note; all notes go to the agent as one prompt.
interface RNote { file: string; line: number; side: string; code: string; text: string }
const NOTES = new Map<string, RNote[]>(); // session id → notes not sent yet (memory only)

function notesPrompt(notes: RNote[]): string {
  const sorted = [...notes].sort((x, y) => x.file.localeCompare(y.file) || x.line - y.line);
  return `Review notes on your changes (${sorted.length}):\n\n` + sorted.map((n, i) => `${i + 1}. ${n.file}:${n.line}${n.side === "-" ? " (removed line)" : ""}  \`${n.code.trim().slice(0, 160)}\`\n   ${n.text.replace(/\n/g, "\n   ")}`).join("\n\n") + "\n\nPlease address each note.";
}

/** The diff with clickable lines and the notes bar. `done` runs after the notes were sent. */
function reviewView(s: Session, diff: string, done?: () => void): HTMLElement {
  const notes = NOTES.get(s.id) ?? [];
  NOTES.set(s.id, notes);
  const lines = diff.split("\n");
  const pre = h("pre", { class: "diff mono review" });
  const bar = h("div", { class: "fr rbar" });
  const files = h("div", { class: "rfiles" });
  const key = (f: string, l: number, sd: string) => `${f}\n${l}\n${sd}`;
  const rows = new Map<string, HTMLElement>();
  const paintBar = () => {
    const n = notes.length;
    bar.replaceChildren(
      h("span", { class: "hint" }, [n ? `${n} note${n === 1 ? "" : "s"}` : "Click a line to leave a note for the agent."]),
      h("button", { class: n ? "primary" : "", disabled: !n, title: "types all notes into the agent as one prompt and presses Enter", onclick: async () => {
        if (!RT.get(s.id)?.running) return toast(`${s.name} is not running: start it first (the notes are kept)`);
        // as a paste, so a TUI takes the line breaks as text and not as Enter
        const text = notesPrompt(notes).replace(/\n/g, "\r");
        await typeInto(s, RT.get(s.id)?.term?.modes.bracketedPasteMode ? `\x1b[200~${text}\x1b[201~` : text, true);
        notes.length = 0;
        toast(`notes sent to ${s.name}`);
        document.querySelector(".modal-wrap:last-child")?.remove();
        done?.();
      } }, [`Send to ${s.name}`]),
      h("button", { disabled: !n, onclick: () => (copyText(notesPrompt(notes)), toast("notes copied")) }, ["Copy notes"]),
      h("button", { disabled: !n, onclick: () => { notes.length = 0; pre.querySelectorAll(".rnote").forEach((x) => x.remove()); paintBar(); } }, ["Clear notes"]),
    );
  };
  const show = (n: RNote) => {
    const row = rows.get(key(n.file, n.line, n.side));
    if (!row) return;
    const el = h("span", { class: "rnote", title: "click to edit", onclick: (e: MouseEvent) => (e.stopPropagation(), el.remove(), edit(row, n.file, n.line, n.side, row.dataset.code || "")) }, [`✎ ${n.text}\n`]);
    row.after(el);
  };
  const edit = (row: HTMLElement, file: string, line: number, side: string, code: string) => {
    pre.querySelector(".redit")?.remove();
    const at = notes.findIndex((n) => n.file === file && n.line === line && n.side === side);
    const ta = h("textarea", { rows: 2, placeholder: `note on ${file}:${line} — Ctrl+Enter saves, Esc cancels` }) as HTMLTextAreaElement;
    ta.value = at >= 0 ? notes[at].text : "";
    const close = () => { box.remove(); if (at >= 0 && notes[at]) show(notes[at]); };
    const saveNote = () => {
      const text = ta.value.trim();
      if (at >= 0) notes.splice(at, 1);
      box.remove();
      if (text) { const n = { file, line, side, code, text }; notes.push(n); show(n); }
      paintBar();
    };
    ta.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && e.ctrlKey) { e.preventDefault(); e.stopPropagation(); saveNote(); }
      else if (e.key === "Escape") { e.stopPropagation(); close(); }
    });
    const box = h("span", { class: "redit" }, [ta, h("span", { class: "fr" }, [h("button", { class: "primary", onclick: saveNote }, ["Save note"]), h("button", { onclick: close }, ["Cancel"]), at >= 0 ? h("button", { onclick: () => { notes.splice(at, 1); box.remove(); paintBar(); } }, ["Delete"]) : ""])]);
    row.after(box);
    ta.focus();
  };
  let file = "", oldN = 0, newN = 0, inHunk = false, shown = 0;
  const fileNames: string[] = [];
  for (const l of lines) {
    if (shown++ >= 4000) { pre.append(`… ${lines.length - 4000} more lines (Copy diff has all of it)`); break; }
    if (l.startsWith("diff ")) inHunk = false;
    if (!inHunk || l.startsWith("@@")) {
      const m = /^@@ -(\d+)(?:,\d+)? \+(\d+)/.exec(l);
      if (m) { oldN = +m[1]; newN = +m[2]; inHunk = true; }
      else if (l.startsWith("+++ ") && l !== "+++ /dev/null") file = l.slice(4).replace(/^b\//, "");
      else if (l.startsWith("--- ") && l !== "--- /dev/null") file = l.slice(4).replace(/^a\//, "");
      const head = h("span", { class: m ? "dh" : "df" }, [l + "\n"]);
      const d = l.startsWith("diff ") ? / b\/(.+)$/.exec(l) : null;
      if (d) { file = d[1]; head.dataset.file = "1"; fileNames.push(file); }
      pre.append(head);
      continue;
    }
    if (l.startsWith("\\")) { pre.append(h("span", { class: "df" }, [l + "\n"])); continue; }
    const side = l[0] === "+" ? "+" : l[0] === "-" ? "-" : " ";
    const line = side === "-" ? oldN : newN;
    if (side !== "+") oldN++;
    if (side !== "-") newN++;
    const f = file;
    const row = h("span", { class: `cl ${side === "+" ? "da" : side === "-" ? "dd" : ""}`, onclick: () => { if (!String(getSelection())) edit(row, f, line, side, l.slice(1)); } }, [h("i", { class: "ln" }, [String(line).padStart(5) + " "]), l + "\n"]);
    row.dataset.code = l.slice(1);
    rows.set(key(f, line, side), row);
    pre.append(row);
  }
  if (fileNames.length > 1) files.replaceChildren(...fileNames.map((f, i) => h("a", { class: "chip", onclick: () => (pre.querySelectorAll("[data-file]")[i] as HTMLElement | undefined)?.scrollIntoView({ block: "start" }) }, [f])));
  for (const n of notes) show(n);
  paintBar();
  return h("div", {}, [bar, files, pre]);
}

/** Uncommitted changes in the folder an agent works in, with notes for the agent. */
async function reviewDialog(s: Session) {
  if (s.worktree) return worktreeDialog(s);
  if (s.remote) return toast("review works for agents on this machine only");
  const body = h("div", { class: "wt" }, ["reading…"]);
  const load = async () => {
    const c = await invoke<{ repo: boolean; branch: string; dirty: string; diff: string; truncated: boolean }>("git_changes", { cwd: s.cwd });
    if (!c.repo) return body.replaceChildren(h("p", { class: "hint" }, [`${s.cwd.replace(HOME, "~")} is not in a git repository.`]));
    const nd = c.dirty ? c.dirty.split("\n").length : 0;
    body.replaceChildren(
      h("p", { class: "hint" }, [h("b", {}, [c.branch]), ` · ${nd ? `${nd} uncommitted file${nd === 1 ? "" : "s"}` : "nothing uncommitted"} · ${s.cwd.replace(HOME, "~")}`]),
      h("div", { class: "fr" }, [h("button", { onclick: load }, ["↻ Refresh"]), h("button", { disabled: !c.diff, onclick: () => (copyText(c.diff), toast("diff copied")) }, ["Copy diff"])]),
      c.dirty ? h("pre", { class: "mono wt-log" }, [c.dirty]) : "",
      c.diff ? reviewView(s, c.diff) : h("p", { class: "hint" }, ["No uncommitted changes. Work the agent already committed is not shown here."]),
      c.truncated ? h("p", { class: "hint" }, ["diff cut at 300 kB"]) : "",
    );
  };
  modal(`✎ ${s.name} — review changes`, [body], () => true, "Close");
  document.querySelector(".modal-wrap:last-child .modal")?.classList.add("wide");
  document.querySelector(".modal-wrap:last-child .modal-foot button:not(.primary)")?.remove();
  load();
}

async function worktreeDialog(s: Session) {
  const wt = s.worktree;
  if (!wt) return;
  const body = h("div", { class: "wt" }, ["reading…"]);
  let st: WtStatus | undefined;
  const load = async () => {
    st = await invoke<WtStatus>("worktree_status", { repo: wt.repo, path: wt.path, branch: wt.branch, base: wt.base });
    if (!st.exists) return body.replaceChildren(h("p", { class: "hint" }, [`The worktree folder ${wt.path} is gone. The branch ${wt.branch} may still exist in ${wt.repo}.`]));
    const nd = st.dirty ? st.dirty.split("\n").length : 0;
    const canMerge = st.ahead > 0 && !nd && st.repoBranch === wt.base && !st.repoDirty;
    const why = !st.ahead ? "nothing committed on the branch yet" : nd ? "the agent has uncommitted changes: have it commit first" : st.repoBranch !== wt.base ? `${wt.repo} is on ${st.repoBranch}, not ${wt.base}` : st.repoDirty ? `${wt.repo} has uncommitted changes` : "";
    body.replaceChildren(
      h("p", { class: "hint" }, [h("b", {}, [wt.branch]), ` → ${wt.base} · ${st.ahead} commit${st.ahead === 1 ? "" : "s"} ahead, ${st.behind} behind · ${nd ? `${nd} uncommitted file${nd === 1 ? "" : "s"}` : "clean"}`, h("br"), wt.path.replace(HOME, "~")]),
      h("div", { class: "fr" }, [
        h("button", { onclick: load }, ["↻ Refresh"]),
        h("button", { onclick: () => (copyText(st!.diff), toast("diff copied")) }, ["Copy diff"]),
        h("button", { class: canMerge ? "primary" : "", disabled: !canMerge, title: canMerge ? `git merge --no-ff ${wt.branch} in ${wt.repo}` : why, onclick: async () => {
          try { await invoke("worktree_merge", { repo: wt.repo, branch: wt.branch, base: wt.base }); toast(`merged ${wt.branch} into ${wt.base}`); } catch (e) { toast(String(e)); }
          load();
        } }, [`Merge into ${wt.base}`]),
        h("button", { title: "removes the folder (git refuses if it holds uncommitted work); the branch is kept", onclick: async () => {
          if (RT.get(s.id)?.running) return toast(`stop ${s.name} first: it is working in that folder`);
          try { await invoke("worktree_remove", { repo: wt.repo, path: wt.path }); toast(`worktree removed; branch ${wt.branch} kept`); } catch (e) { toast(String(e)); }
          load();
        } }, ["Remove worktree"]),
      ]),
      !canMerge && why ? h("p", { class: "hint" }, [`Merge is off: ${why}.`]) : "",
      st.log ? h("pre", { class: "mono wt-log" }, [st.log]) : "",
      st.dirty ? h("pre", { class: "mono wt-log" }, [`uncommitted:\n${st.dirty}`]) : "",
      st.stat ? h("pre", { class: "mono wt-log" }, [st.stat]) : "",
      st.diff ? reviewView(s, st.diff) : h("p", { class: "hint" }, ["no changes against the base yet"]),
      st.truncated ? h("p", { class: "hint" }, ["diff cut at 300 kB"]) : "",
    );
  };
  modal(`⎇ ${s.name} — worktree`, [body], () => true, "Close");
  document.querySelector(".modal-wrap:last-child .modal")?.classList.add("wide");
  load();
}

// ---------------------------------------------------------------- fork a conversation (a sibling agent that starts from the same history)

async function forkSession(s: Session) {
  const p = S.profiles.find((x) => x.id === s.profile);
  if (!p?.forkArgs?.length) return toast(`${s.profile} has no fork command (profile.forkArgs)`);
  if (!s.sessionId) return toast(`${s.name} has no conversation yet`);
  const name = (await ask(`Fork ${s.name}`, "name of the new agent: it starts with this conversation's history and goes its own way", `${s.name} fork`))?.trim();
  if (!name) return;
  if (S.sessions.some((x) => x.name === name)) return toast(`"${name}" is already on the deck`);
  // its own Parley handle: the source's (no badge) + a suffix nobody uses yet
  let agent: string | undefined;
  if (s.agent) {
    const base = `${realId(s)}-fork`;
    agent = base;
    for (let n = 2; S.sessions.some((x) => realId(x) === agent); n++) agent = `${base}${n}`;
  }
  const f: Session = {
    id: uid("s"), name, agent, profile: s.profile, workspaceId: s.workspaceId, projectId: s.projectId, group: s.group, cwd: s.cwd, args: [...s.args],
    job: s.job, rooms: [...s.rooms], forkOf: s.sessionId, autostart: true, order: Date.now(),
  };
  S.sessions.push(f);
  const hh = host(s);
  if (hh) hh.layout = L.split(hh.layout, s.id, f.id, "row");
  saveNow();
  renderAll();
  setFocus(f.id);
  start(f);
}

// ---------------------------------------------------------------- team templates ("new market")

const slugOf = (t: string) => t.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
const escRe = (t: string) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** replace the team's name (and its slug) by {team} / {slug}, so the template fits any team.
 *  Identifiers (handles, rooms) only ever get {slug}. */
function generalise(text: string, team: string, ident = false): string {
  const sl = slugOf(team);
  let out = team.length >= 2 ? text.replace(new RegExp(escRe(team), "gi"), ident ? "{slug}" : "{team}") : text;
  if (sl.length >= 2) out = out.replace(new RegExp(escRe(sl), "gi"), "{slug}");
  return out;
}
const fillTeam = (text: string, team: string) => text.replace(/\{team\}/g, team).replace(/\{slug\}/g, slugOf(team));
const fillIdent = (text: string, team: string) => text.replace(/\{team\}|\{slug\}/g, slugOf(team));

async function saveTeamTemplate(p: Project) {
  const agents = inProject(p.id).filter((x) => x.profile !== "shell" && x.profile !== "attach");
  if (!agents.length) return toast(`${p.name} has no agents to save`);
  const name = (await ask("Save as team template", `template name · ${agents.length} agents · "${p.name}" in names, handles, rooms and jobs becomes {team} / {slug}`, p.name))?.trim();
  if (!name) return;
  const g = (t: string) => generalise(t, p.name), gi = (t: string) => generalise(t, p.name, true);
  const t: TeamTemplate = {
    id: uid("tt"), name, profile: p.profile, args: p.args, rooms: (p.rooms || []).map(gi),
    agents: agents.map((x): TemplateAgent => ({
      name: g(x.name), handle: x.agent ? gi(x.agent.replace(/#\d+$/, "")) : undefined, profile: x.profile, group: g(x.group || ""), args: [...x.args],
      job: x.job ? g(x.job) : undefined, rooms: x.rooms.map(gi),
      watch: x.watch ? { ...x.watch, rooms: x.watch.rooms.map(gi) } : undefined,
      schedules: x.schedules?.map((sc) => ({ id: sc.id, on: sc.on, cron: sc.cron, tz: sc.tz, prompt: g(sc.prompt), wake: sc.wake, graceMin: sc.graceMin })),
    })),
  };
  S.templates = [...(S.templates || []).filter((x) => x.name !== name), t];
  save();
  toast(`template "${name}" saved (${agents.length} agents)`);
}

/** agents a template would create for a team name; names/handles already on the deck are flagged */
function teamPreview(t: TeamTemplate, team: string) {
  const names = new Set(S.sessions.map((x) => x.name)), handles = new Set(S.sessions.map((x) => realId(x)));
  return t.agents.map((a) => {
    const name = fillTeam(a.name, team), hd = a.handle ? fillIdent(a.handle, team) : undefined;
    return { a, name, handle: hd, clash: names.has(name) || handles.has(hd || name) };
  });
}

function newTeamDialog(wid?: string) {
  const list = S.templates || [];
  if (!list.length) return toast("no team templates yet: right-click a project → Save as team template");
  const row = (l: string, el: HTMLElement) => h("label", { class: "fr" }, [h("span", {}, [l]), el]);
  const tsel = h("select", {}, list.map((t) => h("option", { value: t.id }, [`${t.name} (${t.agents.length} agents)`]))) as HTMLSelectElement;
  const team = h("input", { placeholder: "team name, e.g. FX - Silver" }) as HTMLInputElement;
  const dir = h("input", { placeholder: "folder for its agents", value: proj(sess(focusedId)?.projectId || "")?.cwd || HOME }) as HTMLInputElement;
  const wsel = h("select", {}, [...S.workspaces.map((w) => h("option", { value: w.id, selected: w.id === (wid || S.activeWorkspace) }, [w.name])), h("option", { value: "" }, ["new workspace (named after the team)"])]) as HTMLSelectElement;
  const go = h("input", { type: "checkbox" }) as HTMLInputElement;
  const prev = h("div", { class: "hint team-prev" });
  const cur = () => list.find((t) => t.id === tsel.value)!;
  const draw = () => {
    const tn = team.value.trim() || "{team}";
    prev.replaceChildren(...teamPreview(cur(), tn).map((r) => h("div", { class: r.clash ? "bad" : "" }, [
      `${r.clash ? "⚠ already on the deck: " : ""}${r.name}${r.handle ? ` @${r.handle}` : ""} · ${r.a.profile}${r.a.group ? ` · ${fillTeam(r.a.group, tn)}` : ""}${r.a.rooms.length ? ` · rooms ${r.a.rooms.map((x) => fillIdent(x, tn)).join(", ")}` : ""}${r.a.schedules?.length ? ` · ⏰${r.a.schedules.length}` : ""}${r.a.watch?.on ? " · 👁" : ""}`,
    ])));
  };
  tsel.addEventListener("change", draw);
  team.addEventListener("input", draw);
  const del = h("button", { onclick: (e: MouseEvent) => {
    e.preventDefault();
    const t = cur();
    S.templates = list.filter((x) => x.id !== t.id);
    save();
    toast(`template "${t.name}" deleted`);
    document.querySelector(".modal-wrap")?.remove();
  } }, ["Delete this template"]);
  draw();
  modal("New team from template", [
    row("Template", tsel), row("Team name", team), row("Folder", dir), row("Workspace", wsel),
    row("Start the agents now", go), h("div", { class: "hint" }, ["Unticked: they are added asleep (💤) and start when you resume them."]),
    prev, del,
  ], () => {
    const tn = team.value.trim();
    if (!tn) return toast("give the team a name"), false;
    const t = cur(), rows = teamPreview(t, tn);
    if (rows.some((r) => r.clash)) return toast("some of these names or handles are already on the deck: pick another team name"), false;
    let w = S.workspaces.find((x) => x.id === wsel.value);
    if (!w) (w = { id: uid("ws"), name: tn, cols: 0 }), S.workspaces.push(w), defProject(w.id);
    const f = (x: string) => fillTeam(x, tn), fi = (x: string) => fillIdent(x, tn);
    const p: Project = { id: uid("pj"), name: tn, workspaceId: w.id, cwd: dir.value.trim(), profile: t.profile, args: t.args, rooms: (t.rooms || []).map(fi), order: Date.now() };
    S.projects.push(p);
    const made: Session[] = rows.map((r, i) => ({
      id: uid("s"), name: r.name, agent: r.handle, profile: r.a.profile, workspaceId: w!.id, projectId: p.id, group: f(r.a.group), cwd: p.cwd || HOME,
      args: [...r.a.args], job: r.a.job ? f(r.a.job) : undefined, rooms: r.a.rooms.map(fi), autostart: true, order: Date.now() + i, hibernated: !go.checked,
      watch: r.a.watch ? { ...r.a.watch, rooms: r.a.watch.rooms.map(fi) } : undefined,
      schedules: r.a.schedules?.map((sc) => ({ ...sc, id: uid("sc"), prompt: f(sc.prompt), lastKey: undefined })),
    }));
    S.sessions.push(...made);
    saveNow();
    renderAll();
    toast(`team "${tn}": ${made.length} agents added${go.checked ? ", starting" : " asleep"}`);
    if (go.checked) restoreList(made);
    return true;
  }, "Create team");
}

async function newProject(wid: string): Promise<Project | undefined> {
  const name = await ask("New project", "name, e.g. website / mobile-app");
  if (!name?.trim()) return;
  const cwd = await ask("Default directory for its agents", "", HOME);
  const p: Project = { id: uid("pj"), name: name.trim(), workspaceId: wid, cwd: (cwd || "").trim(), order: Date.now() };
  S.projects.push(p);
  save();
  renderSidebar();
  return p;
}

function viewToggle() {
  const b = (v: "tabs" | "rooms", l: string) => h("button", { class: S.ui.sideView === v ? "on" : "", onclick: () => { S.ui.sideView = v; save(); renderSidebar(); if (v === "rooms") refreshRooms(); } }, [l]);
  const sc = sideScope();
  return h("div", { class: "viewtoggle" }, [
    b("tabs", "Tabs"), b("rooms", "Rooms"),
    h("button", { class: `scope ${sc === "window" ? "on" : ""}`, title: sc === "window" ? "showing this window only — click to show everything" : "showing everything — click to show this window only",
      onclick: () => setSideScope(sc === "window" ? "all" : "window") }, [sc === "window" ? "◉ This window" : "◎ All"]),
  ]);
}

/** Room-centric view: room → deck agents in it (and intended-but-missing ones). */
function roomsView(): HTMLElement[] {
  if (!ROOMS.ok && /not set up/.test(ROOMS.error || "")) return [
    h("p", { class: "hint" }, ["Rooms come from Parley, the messaging layer agents use to talk to each other. It is optional and not set up on this machine yet."]),
    h("button", { onclick: () => parleySetupDialog() }, ["Set up Parley…"]),
  ];
  if (!ROOMS.ok) return [h("p", { class: "hint" }, [ROOMS.error ? `Parley: ${ROOMS.error}` : "loading Parley rooms…"])];
  const convs = new Set<string>();
  for (const s of S.sessions) [...s.rooms, ...actualRooms(s).map((r) => r.conv)].forEach((c) => convs.add(c));
  const info = new Map(ROOMS.rooms.map((r) => [r.conv, r]));
  const rows = [...convs].sort().map((conv) => {
    const inIt = roomMembers(conv);
    const missing = S.sessions.filter((s) => s.rooms.includes(conv) && !inIt.includes(s));
    const tot = info.get(conv)?.members ?? inIt.length;
    return h("div", { class: "room" }, [
      h("div", { class: "room-head", style: `--rc:${roomColor(conv)}`, title: info.get(conv)?.title || conv, onclick: () => { S.ui.toolbarTarget = `room:${conv}`; save(); renderToolbar(); } }, [
        h("span", { class: "rdot" }), h("span", { class: "ws-name" }, [conv]),
        h("span", { class: "ws-count", title: "deck agents in room / all members (incl. other boxes)" }, [`${inIt.length}/${tot}`]),
      ]),
      ...inIt.map((s) => {
        const u = actualRooms(s).find((r) => r.conv === conv)?.unread || 0;
        return h("div", { class: "row", onclick: () => setFocus(s.id) }, [dot(s.id), h("span", { class: "nm" }, [s.name]), u ? h("span", { class: "unread" }, [String(u)]) : "", h("span", { class: "badge" }, [ws(s.workspaceId)?.name || ""])]);
      }),
      ...missing.map((s) => h("div", { class: "row missing", title: "intended but not a member", onclick: () => setFocus(s.id) }, [h("span", {}, ["⚠"]), h("span", { class: "nm" }, [s.name]), h("span", { class: "badge" }, ["not joined"])])),
    ]);
  });
  const orphan = S.sessions.filter((s) => s.profile !== "shell" && s.profile !== "attach" && !actualRooms(s).length && !s.rooms.length);
  if (orphan.length) rows.push(h("div", { class: "room" }, [h("div", { class: "room-head" }, [h("span", { class: "ws-name" }, ["(no room)"])]), ...orphan.map((s) => h("div", { class: "row", onclick: () => setFocus(s.id) }, [dot(s.id), h("span", { class: "nm" }, [s.name])]))]));
  rows.push(h("p", { class: "hint" }, [`Parley ${ROOMS.gw ?? ""} · box ${ROOMS.box ?? "?"} · ${ROOMS.batched ? "/box/rooms" : "per-handle"} · push via parley notify when available · read-only`]));
  return rows;
}

const wsEls = new Map<string, HTMLElement>();
const tabsEl = h("nav", { id: "tabs" });
/** second row in tab view: one tab per session */
const stabsEl = h("nav", { id: "stabs" });
const areaEl = h("div", { id: "wsarea" });
stage.append(tabsEl, stabsEl, areaEl);
// mouse wheel scrolls overflowing tab rows sideways (there is no visible scrollbar)
for (const el of [tabsEl, stabsEl])
  el.addEventListener("wheel", (e) => {
    if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) (el.scrollLeft += e.deltaY), e.preventDefault();
  }, { passive: false });

// ---- view mode: split tree, or one session per tab (sidebar can be hidden; all from the top bar)
function viewMode(): ViewMode {
  return (VIEW.kind === "main" ? S.ui.viewMode : S.windows.find((w) => w.label === LABEL)?.mode) || "split";
}
function setViewMode(m: ViewMode) {
  if (VIEW.kind === "main") S.ui.viewMode = m;
  else { const e = S.windows.find((w) => w.label === LABEL); if (e) e.mode = m; }
  zoomedId = undefined;
  save();
  renderAll();
  if (focusedId) setFocus(focusedId);
}
/** the session shown full-size in tab view: focused one if it's in this tab, else last/first */
function soloOf(vt: VTab): string | undefined {
  const ids = L.leaves(vt.host.layout);
  if (focusedId && ids.includes(focusedId)) return focusedId;
  const last = lastFocus.get(vt.wid);
  return last && ids.includes(last) ? last : ids[0];
}
function cycleSession(d: number) {
  const vt = activeTab();
  if (!vt) return;
  const ids = L.leaves(vt.host.layout);
  const i = ids.indexOf(focusedId || "");
  const n = ids[(i + d + ids.length) % ids.length];
  if (n) setFocus(n);
}

function renderSessionTabs() {
  const vt = activeTab();
  const on = viewMode() === "tabs" && !!vt;
  document.body.classList.toggle("tabview", on);
  if (!on) return void stabsEl.replaceChildren();
  const solo = soloOf(vt!);
  stabsEl.replaceChildren(
    ...L.leaves(vt!.host.layout).map((id) => {
      const s = sess(id);
      if (!s) return "";
      const rt = RT.get(id);
      const t = h("div", {
        class: `stab ${id === solo ? "active" : ""} ${rt?.attention ? "attention" : ""}`,
        onmousedown: (e: MouseEvent) => e.button === 0 && setFocus(id), oncontextmenu: (e: MouseEvent) => sessMenu(e, s),
        onauxclick: (e: MouseEvent) => e.button === 1 && s.profile === "shell" && closePane(s),
      }, [dot(id), h("span", { class: "stab-n" }, [s.hibernated ? `💤 ${s.name}` : s.name]), s.watch?.on ? h("span", { class: "eye-s" }, ["👁"]) : ""]);
      dragSrc(t, DT.s, id);
      dropOn(t, [DT.s], (_ty, from) => reorderTab(from, id));
      return t;
    }),
    h("button", { class: "tab-add", title: "new agent (Ctrl+Shift+A)", onclick: () => editSession(undefined, vt!.wid, undefined, VIEW.kind === "project" ? vt!.key : undefined) }, ["+"]),
    h("button", { class: "tab-add", title: "new shell", onclick: () => newShell(focusedId, "row", vt!.wid) }, ["$"]),
  );
  stabsEl.querySelector(".stab.active")?.scrollIntoView({ block: "nearest", inline: "nearest" });
}

interface VTab { key: string; name: string; host: { layout?: L.LNode }; sessions: Session[]; wid: string; w?: Workspace }

/** What this window shows: main = every workspace not popped out; pop-outs = their one target. */
function viewTabs(): VTab[] {
  if (VIEW.kind === "project") {
    const p = proj(VIEW.target);
    return p ? [{ key: p.id, name: `${ws(p.workspaceId)?.name ?? ""} / ${p.name}`, host: p, sessions: inProject(p.id).filter(mine), wid: p.workspaceId }] : [];
  }
  const wins = S.windows || [];
  const list = VIEW.kind === "workspace" ? S.workspaces.filter((w) => w.id === VIEW.target) : S.workspaces.filter((w) => !wins.some((x) => x.kind === "workspace" && x.target === w.id));
  return list.map((w) => ({ key: w.id, name: w.name, host: w, sessions: inWs(w.id).filter(mine), wid: w.id, w }));
}
function activeTab(): VTab | undefined {
  const t = viewTabs();
  return t.find((x) => x.key === S.activeWorkspace) || t[0];
}

function renderTabs() {
  if (dragType) return void (renderHeld = true); // never replace a tab while it is being dragged
  const tabs = viewTabs();
  const act = activeTab();
  tabsEl.replaceChildren(
    h("button", { class: "tb-side", title: "toggle sidebar (Ctrl+Shift+B)", onclick: toggleSidebar }, ["☰"]),
    h("button", { class: "tb-side", title: "command palette (Ctrl+Shift+P)", onclick: openPalette }, ["⌘"]),
    h("button", { class: "tb-side", title: "mission control: every agent at a glance (Ctrl+Shift+M)", onclick: () => toggleBoard() }, ["◎"]),
    h("button", { class: `tb-side inbox-btn ${inboxUnread() ? "on" : ""}`, title: "inbox: finished turns and questions from agents you were not looking at (Ctrl+Shift+I)", onclick: () => toggleInbox() }, [inboxUnread() ? `✉ ${inboxUnread()}` : "✉"]),
    h("button", { class: "tb-side", title: viewMode() === "tabs" ? "switch to split view (Ctrl+Shift+L)" : "switch to tab view: one session per tab (Ctrl+Shift+L)",
      onclick: () => setViewMode(viewMode() === "tabs" ? "split" : "tabs") }, [viewMode() === "tabs" ? "▦" : "▭"]),
    ...tabs.map((vt, i) => {
      const list = vt.sessions;
      const busy = list.filter((x) => RT.get(x.id)?.status === "busy").length;
      const waiting = list.filter((x) => RT.get(x.id)?.waiting).length;
      const att = list.some((x) => RT.get(x.id)?.attention);
      const t = h("div", {
        class: `tab ${vt.key === act?.key ? "active" : ""} ${att ? "attention" : ""} ${waiting ? "waiting" : ""}`,
        // activate on press (like browser tabs): a slightly shaky click on a draggable tab
        // turns into a drag and never produces "click"
        onmousedown: (e: MouseEvent) => e.button === 0 && activate(vt.key), ondblclick: () => vt.w && renameWorkspace(vt.w),
        oncontextmenu: (e: MouseEvent) => (vt.w ? wsMenu(e, vt.w) : projectMenu(e, proj(vt.key)!)),
      }, [vt.name, h("span", { class: "tab-n" }, [waiting ? `⏳${waiting} ` : "", busy ? `${busy}⚡/${list.length}` : `${list.length}`])]);
      if (vt.w) {
        const w = vt.w;
        dragSrc(t, DT.w, w.id);
        dropOn(t, [DT.w, DT.p, DT.s], (ty, id) => {
          if (ty === DT.w) reorderWorkspace(id, w.id);
          else if (ty === DT.p) { const p = proj(id); if (p && p.workspaceId !== w.id) moveProject(p, w.id); }
          else { const x = sess(id); if (x && x.workspaceId !== w.id) placeSession(x, defProject(w.id).id, ""); }
        });
      }
      return t;
    }),
    VIEW.kind === "main" ? h("button", { class: "tab-add", title: "new tab (Ctrl+Shift+T)", onclick: addWorkspace }, ["+"]) : "",
    VIEW.kind !== "main" ? h("span", { class: "tab-hint" }, ["own window · close it to hand its agents back to the main window"]) : "",
  );
  renderSessionTabs();
}

function activate(key: string) {
  const vt = viewTabs().find((t) => t.key === key);
  if (!vt) {
    // a workspace shown in another window → bring that window forward
    const w = (S.windows || []).find((x) => x.target === key);
    if (w) emit("focus-window", { label: w.label });
    return;
  }
  if (activeTab()?.key === key) return;
  S.activeWorkspace = key;
  zoomedId = undefined;
  save();
  renderAll();
  const f = vt.sessions.find((x) => x.id === lastFocus.get(vt.wid)) || vt.sessions[0];
  if (f) setFocus(f.id);
}
const lastFocus = new Map<string, string>();

function toggleSidebar() {
  if (document.body.classList.contains("quick")) {
    document.body.classList.toggle("quick-side"); // the quick terminal's sidebar is its own, off by default
    for (const id of RT.keys()) fitSoon(id);
    return;
  }
  S.ui.sidebar = !S.ui.sidebar;
  document.body.classList.toggle("no-sidebar", !S.ui.sidebar);
  save();
  for (const id of RT.keys()) fitSoon(id);
}

function renderStage() {
  renderTabs();
  const tabs = viewTabs();
  const act = activeTab();
  for (const vt of tabs) {
    let el = wsEls.get(vt.key);
    if (!el) {
      el = h("div", { class: "ws-view" });
      wsEls.set(vt.key, el);
      areaEl.appendChild(el);
    }
    const list = vt.sessions;
    list.forEach(ensureRuntime);
    vt.host.layout = L.reconcile(vt.host.layout, list.map((x) => x.id));
    const active = vt.key === act?.key;
    el.classList.toggle("active", active);
    const solo = viewMode() === "tabs" ? soloOf(vt) : zoomedId && active && list.some((x) => x.id === zoomedId) ? zoomedId : undefined;
    const tree = solo ? L.leaf(solo) : vt.host.layout;
    if (tree) L.render(el, tree, (sid) => RT.get(sid)?.pane, () => (save(), RT.forEach((_, id) => fitSoon(id))));
    else el.replaceChildren(h("div", { class: "empty" }, [
      h("p", {}, [`${vt.name} is empty.`]),
      h("button", { onclick: () => editSession(undefined, vt.wid, undefined, VIEW.kind === "project" ? vt.key : undefined) }, ["+ Agent"]), " ",
      h("button", { onclick: () => newShell(undefined, "row", vt.wid, VIEW.kind === "project" ? vt.key : undefined) }, ["+ Shell"]), " ",
      h("button", { onclick: () => restoreList(list) }, ["⟳ Restore"]), " ",
      h("button", { onclick: (e: MouseEvent) => bringProjectMenu(e, vt.wid), title: "move an existing project (with its agents) into this workspace" }, ["⇲ Bring a project here…"]),
    ]));
  }
  for (const [key, el] of wsEls) if (!tabs.some((t) => t.key === key)) (el.remove(), wsEls.delete(key));
  for (const [id, rt] of RT) if (!sess(id)) (rt.term?.dispose(), rt.pane.remove(), RT.delete(id), SIDE.get(id)?.term?.dispose(), SIDE.delete(id));
  renderHeads();
  for (const id of RT.keys()) fitSoon(id);
  if (focusedId) document.querySelector(`.pane[data-id="${focusedId}"]`)?.classList.add("focused");
}

/** Terminator Ctrl+Shift+O / Ctrl+Shift+E: split the focused pane with a shell in the same dir. */
function newShell(at: string | undefined, dir: "row" | "column", wid?: string, projectId?: string) {
  const base = sess(at);
  const w = wid || base?.workspaceId || S.activeWorkspace!;
  const pj = proj(projectId) || proj(base?.projectId) || defProject(w);
  const n = S.sessions.filter((x) => x.profile === "shell").length + 1;
  const s: Session = {
    id: uid("s"), name: `${base ? base.name : "shell"}-sh${n}`, profile: "shell", workspaceId: w, projectId: pj.id, group: base?.group || "",
    cwd: base?.cwd || pj.cwd || HOME, args: [], autostart: true, rooms: [], order: Date.now(),
  };
  S.sessions.push(s);
  const ww = host(s)!;
  ww.layout = L.split(ww.layout, at, s.id, dir);
  save();
  renderAll();
  start(s).then(() => setFocus(s.id));
}

/** Agents closed in this window since it opened, newest last: "Reopen closed agent" puts one back. */
const CLOSED: Session[] = [];
function reopenClosed() {
  const s = CLOSED.pop();
  if (!s) return toast("nothing closed in this window to reopen");
  if (!ws(s.workspaceId)) s.workspaceId = S.workspaces[0].id;
  if (!proj(s.projectId) || proj(s.projectId)?.workspaceId !== s.workspaceId) s.projectId = defProject(s.workspaceId).id;
  S.sessions.push(s);
  const w = host(s);
  if (w) w.layout = L.split(w.layout, undefined, s.id, "row");
  save();
  renderAll();
  setFocus(s.id);
  toast(`${s.name} is back on the deck: ▶ resumes its conversation`);
}

async function closePane(s: Session) {
  if (s.profile !== "shell" && (await ask(`Close agent "${s.name}"? It is stopped and removed from the deck (its conversation stays on disk). Type yes`, "")) !== "yes") return;
  await sideClose(s);
  await stop(s, true);
  const w = host(s);
  if (w) w.layout = L.remove(w.layout, s.id);
  S.sessions = S.sessions.filter((x) => x.id !== s.id);
  if (s.profile !== "shell" && s.profile !== "attach") CLOSED.push(s), CLOSED.length > 10 && CLOSED.shift();
  const next = w && L.leaves(w.layout)[0];
  save();
  renderAll();
  if (next) setFocus(next);
}

/** Alt+Arrow: move focus to the nearest visible pane in that direction. */
function focusDir(dx: number, dy: number) {
  const cur = RT.get(focusedId || "")?.pane.getBoundingClientRect();
  if (!cur) return;
  const cx = cur.left + cur.width / 2, cy = cur.top + cur.height / 2;
  let best: [number, string] | undefined;
  for (const s of activeTab()?.sessions ?? []) {
    const r = RT.get(s.id)?.pane;
    if (!r || s.id === focusedId || !r.isConnected) continue;
    const b = r.getBoundingClientRect();
    const x = b.left + b.width / 2, y = b.top + b.height / 2;
    const along = (x - cx) * dx + (y - cy) * dy;
    if (along <= 5) continue;
    const across = Math.abs((x - cx) * dy) + Math.abs((y - cy) * dx);
    const score = along + across * 2;
    if (!best || score < best[0]) best = [score, s.id];
  }
  if (best) setFocus(best[1]);
}

function renderHeads() {
  if (dragType) return void (renderHeld = true);
  for (const [, rt] of RT) rt.pane.classList.toggle("waiting", !!rt.waiting);
  for (const [id, rt] of RT) {
    const s = sess(id);
    if (!s) continue;
    const head = rt.pane.querySelector(".pane-head")!;
    head.replaceChildren(
      dot(id),
      h("span", { class: "pn", ondblclick: () => editSession(s) }, [s.name]),
      handle(s) !== s.name ? h("span", { class: "ph" }, [`@${handle(s)}`]) : "",
      s.group ? h("span", { class: "pg" }, [s.group]) : "",
      rt.lastExit != null && s.profile === "shell" ? h("span", { class: rt.lastExit ? "exit bad" : "exit", title: "last command exit status" }, [rt.lastExit ? `✗ ${rt.lastExit}` : "✓"]) : "",
      s.remote ? h("span", { class: "chip rbox", title: `on ${s.remote.host} ${s.remote.via ? "via " + s.remote.via : "over ssh"} · tmux ${s.remote.socket ? "-L " + s.remote.socket + " " : ""}${s.remote.tmux}\nthe agent runs there: closing this pane only disconnects` }, [`⇄ ${s.remote.host}`]) : "",
      s.record ? h("span", { class: "rec", title: `recording to ${(recDirs.get(id) || "~/.local/share/tyotor/recordings").replace(HOME, "~")}\nclick: copy the replay command`, onclick: (e: MouseEvent) => (e.stopPropagation(), copyText(`tyotor play "${s.name}"`), toast("replay command copied")) }, ["⏺"]) : "",
      s.worktree ? h("span", { class: "chip wtc", title: `own git worktree: ${s.worktree.branch} → ${s.worktree.base}\nclick: diff / merge`, onclick: (e: MouseEvent) => (e.stopPropagation(), worktreeDialog(s)) }, [`⎇ ${s.worktree.branch.replace(/^tyotor\//, "")}`]) : "",
      rt.trigHit ? h("span", { class: "chip trig", title: `${rt.trigHit.line}\n${new Date(rt.trigHit.at).toLocaleTimeString()} · click to clear`, onclick: (e: MouseEvent) => (e.stopPropagation(), (rt.trigHit = undefined), renderHeads()) }, [`⚡ ${rt.trigHit.label}`]) : "",
      rt.unverified && rt.running ? h("span", { class: "chip missing", title: `Parley hasn't confirmed "${realId(s)}" for this pane (gateway unreachable or the id was refused). It runs as "${handle(s)}"; Tyotor retries every 90 s.` }, ["⚠ identity unverified"]) : "",
      ROOMS.identity[handle(s)] === false ? h("span", { class: "chip missing", title: `Parley downgraded "${handle(s)}" to the box id — handle must be "${ROOMS.box}" or "${ROOMS.box}-…"` }, ["⚠ identity"]) : "",
      s.profile !== "shell" && s.profile !== "attach" ? roomChips(s) : "",
      h("span", { class: "pm", title: rt.running && rt.live?.usage?.model ? `model: ${rt.live.usage.model}${rt.live.usage.effort ? "\neffort: " + rt.live.usage.effort : ""}\n(from the agent's transcript: updates after each reply)` : "" }, [`${s.profile}${rt.running ? modelLabel(rt.live?.usage) : ""}${rt.mode ? " · " + rt.mode : ""}`]),
      S.ui.broadcast !== "off" && focusedId && broadcastTargets(sess(focusedId)!).some((x) => x.id === id) ? h("span", { class: "bc", title: `broadcast: ${S.ui.broadcast}` }, ["📡"]) : "",
      h("span", { class: "sp" }),
      (s.schedules ?? []).some((x) => x.on) ? h("button", { class: "clock", title: `scheduled: ${(s.schedules ?? []).filter((x) => x.on).map((x) => `${x.cron}${x.tz ? " " + x.tz : ""} → next ${nextRunText(x)}`).join("\n")}`, onclick: () => schedulesDialog(s) }, ["⏰"]) : "",
      meter(rt),
      rt.running && rt.live?.rssKb ? h("span", { class: "mem" }, [fmtMem(rt.live.rssKb)]) : "",
      s.profile !== "shell" && s.profile !== "attach"
        ? h("button", {
            class: `eye ${s.watch?.on ? (rt.watchPaused ? "paused" : "on") : ""}`,
            title: s.watch?.on ? (rt.watchPaused ? `watch paused: ${rt.watchPaused} — click to resume` : `watching ${s.watch.rooms.length ? s.watch.rooms.join(", ") : "all its rooms"} — click to stop, right-click to configure`) : "watch rooms: nudge this agent when its rooms get messages (right-click to configure)",
            onclick: () => setWatch(s, !s.watch?.on || !!rt.watchPaused),
            oncontextmenu: (e: MouseEvent) => (e.preventDefault(), watchDialog(s)),
          }, ["👁"])
        : "",
      rt.running && s.profile !== "shell" && s.profile !== "attach" ? h("button", { title: "hibernate: stop & free memory, resume later", onclick: () => hibernate(s) }, ["💤"]) : "",
      canSide(s) ? h("button", { class: sideShown(id) ? "side-btn on" : "side-btn", title: "shell in this agent's folder, at the bottom of the pane (Ctrl+Shift+J)", onclick: () => sideToggle(s) }, [">_"]) : "",
      h("button", { title: "zoom (Ctrl+Shift+Z)", onclick: () => toggleZoom(id) }, [zoomedId === id ? "▣" : "⤢"]),
      rt.running
        ? h("button", { title: "restart", onclick: () => restart(s) }, ["↻"])
        : h("button", { title: "start", onclick: () => start(s) }, ["▶"]),
      h("button", { title: "menu", onclick: (e: MouseEvent) => sessMenu(e, s) }, ["⋯"]),
    );
  }
}

/** " · opus 5.5 · high" from a transcript's model id + effort ("" when not known yet) */
function modelLabel(u?: { model: string; effort?: string }): string {
  if (!u?.model) return "";
  const m = u.model.replace(/^claude-/, "").replace(/-\d{8}$/, "").replace(/-(\d+)-(\d+)$/, " $1.$2");
  return ` · ${m}${u.effort ? " · " + u.effort : ""}`;
}

function toggleZoom(id: string) {
  zoomedId = zoomedId === id ? undefined : id;
  renderStage();
  setFocus(id);
}

// ---------------------------------------------------------------- floating command bar

function renderToolbar() {
  const u = S.ui;
  // default: bottom-right, clear of pane headers
  if (u.toolbarX < 0) (u.toolbarX = window.innerWidth - 640), (u.toolbarY = window.innerHeight - 56);
  toolbar.style.left = `${Math.min(u.toolbarX, window.innerWidth - 80)}px`;
  toolbar.style.top = `${Math.min(u.toolbarY, window.innerHeight - 40)}px`;
  const grip = h("span", { class: "grip", title: "drag" }, ["⠿"]);
  grip.addEventListener("mousedown", (e) => {
    const ox = e.clientX - u.toolbarX, oy = e.clientY - u.toolbarY;
    const mv = (m: MouseEvent) => { u.toolbarX = m.clientX - ox; u.toolbarY = m.clientY - oy; toolbar.style.left = `${u.toolbarX}px`; toolbar.style.top = `${u.toolbarY}px`; };
    const up = () => { removeEventListener("mousemove", mv); removeEventListener("mouseup", up); save(); };
    addEventListener("mousemove", mv);
    addEventListener("mouseup", up);
  });
  const roomOpts = [...new Set(S.sessions.flatMap((s) => actualRooms(s).map((r) => r.conv)))].sort();
  if (u.toolbarTarget.startsWith("room:") && !roomOpts.includes(u.toolbarTarget.slice(5))) roomOpts.unshift(u.toolbarTarget.slice(5));
  const sel = h("select", { title: "who the buttons type into", onchange: (e: Event) => { u.toolbarTarget = (e.target as HTMLSelectElement).value as Target; save(); } }, [
    ...(["focused", "selected", "group", "project", "workspace", "all"] as Target[]).map((t) => h("option", { value: t, selected: u.toolbarTarget === t }, [`→ ${t}`])),
    ...(roomOpts.length ? [h("optgroup", { label: "Parley room members" }, roomOpts.map((c) => h("option", { value: `room:${c}`, selected: u.toolbarTarget === `room:${c}` }, [`→ #${c}`])))] : []),
  ]);
  const bc = h("select", { class: `bcast ${u.broadcast !== "off" ? "on" : ""}`, title: "broadcast keystrokes (Alt+A all · Alt+G group · Alt+O off)", onchange: (e: Event) => setBroadcast((e.target as HTMLSelectElement).value as Broadcast) },
    (["off", "group", "project", "workspace", "all"] as Broadcast[]).map((b) => h("option", { value: b, selected: u.broadcast === b }, [b === "off" ? "📡 off" : `📡 ${b}`])));
  toolbar.replaceChildren(
    grip,
    h("button", { class: "collapse", onclick: () => { u.toolbarCollapsed = !u.toolbarCollapsed; save(); renderToolbar(); } }, [u.toolbarCollapsed ? "▸" : "▾"]),
    ...(u.toolbarCollapsed ? [] : [
      sel,
      ...S.toolbar.map((b) => h("button", { onclick: () => runButton(b), title: b.text || b.action || "" }, [b.label])),
      bc,
      h("button", { class: "free", title: "type anything to the targets", onclick: () => runButton({ label: "Send", text: "{input}", ask: "Send to targets", submit: true }) }, ["✎"]),
    ]),
  );
}

async function runButton(b: ToolButton) {
  const list = targets(b.target || S.ui.toolbarTarget).filter((s) => RT.get(s.id)?.running);
  if (!list.length) return toast("no running target sessions");
  let input = "";
  if (b.text.includes("{input}")) {
    const v = await ask(b.ask || b.label, `${list.length} target${list.length > 1 ? "s" : ""}: ${list.map((s) => s.name).join(", ")}`);
    if (v == null) return;
    input = v;
  }
  for (const s of list) {
    if (b.action === "watch-on" || b.action === "watch-off") {
      setWatch(s, b.action === "watch-on");
      continue;
    }
    if (b.action === "interrupt") await invoke("pty_write", { id: s.id, data: "\x1b" });
    else if (b.action === "join-intended") {
      const have = new Set(actualRooms(s).map((r) => r.conv));
      for (const r of s.rooms.filter((r) => !ROOMS.ok || !have.has(r)))
        await typeInto(s, S.settings.joinTemplate.replace("{room}", r), true), await waitReady(s.id, 1200, 30000);
    } else {
      const text = b.text.replace(/\{input\}/g, input).replace(/\{name\}/g, s.name).replace(/\{agent\}/g, handle(s)).replace(/\{group\}/g, s.group);
      await typeInto(s, text, b.submit);
    }
    await new Promise((r) => setTimeout(r, 150));
  }
  if (/\/(join|leave)\b/.test(b.text) || b.action === "join-intended") refreshRoomsSoon();
  RT.get(focusedId || "")?.term?.focus();
}

// ---------------------------------------------------------------- menus & dialogs

type MenuItem = [string, (() => void) | MenuItem[]];
function menu(e: MouseEvent, items: MenuItem[]) {
  e.preventDefault();
  e.stopPropagation();
  document.querySelector(".menu")?.remove();
  const build = (list: MenuItem[], sub = false): HTMLElement => h("div", { class: sub ? "menu sub" : "menu" }, list.map(([l, f]) => {
    if (l === "-") return h("hr");
    if (typeof f === "function") return h("div", { class: "mi", onclick: () => { m.remove(); f(); } }, [l]);
    // an array instead of an action: a submenu that opens beside the row
    const child = build(f, true);
    const row = h("div", { class: "mi has-sub" }, [l, h("span", { class: "sub-arrow" }, ["▸"]), child]);
    const open = () => {
      row.parentElement?.querySelectorAll(":scope > .mi.open").forEach((x) => x !== row && x.classList.remove("open"));
      row.classList.add("open");
      const r = row.getBoundingClientRect(), w = child.offsetWidth, ht = child.offsetHeight;
      child.style.left = `${r.right + w > innerWidth ? Math.max(0, r.left - w) : r.right}px`;
      child.style.top = `${Math.max(4, Math.min(r.top - 4, innerHeight - ht - 4))}px`;
    };
    row.addEventListener("mouseenter", open);
    row.addEventListener("click", (ev) => { if (!child.contains(ev.target as Node)) open(); });
    return row;
  }));
  const m = build(items);
  m.addEventListener("mouseover", (ev) => {
    const mi = (ev.target as HTMLElement).closest(".mi");
    if (mi && mi.parentElement === m && !mi.classList.contains("has-sub")) m.querySelectorAll(":scope > .mi.open").forEach((x) => x.classList.remove("open"));
  });
  m.style.left = `${Math.min(e.clientX, innerWidth - 220)}px`;
  m.style.top = `${Math.max(0, Math.min(e.clientY, innerHeight - items.length * 28))}px`;
  document.body.appendChild(m);
  setTimeout(() => addEventListener("mousedown", function off(ev) { if (!m.contains(ev.target as Node)) (m.remove(), removeEventListener("mousedown", off)); }), 0);
}

function sessMenu(e: MouseEvent, s: Session) {
  const running = RT.get(s.id)?.running;
  menu(e, [
    ["Edit…", () => editSession(s)],
    ...(s.profile !== "shell" ? [["Mark unread", () => { const rt = RT.get(s.id); if (!rt) return; rt.attention = true; const i = INBOX.find((x) => x.sid === s.id); if (i) (i.read = false), inboxChanged(); else inboxAdd(s, "notify", "marked unread"); renderSidebar(); renderHeads(); renderTabs(); }] as [string, () => void]] : []),
    [running ? "Restart (resume)" : "Start", () => (running ? restart(s) : start(s))],
    ["Restart fresh (new conversation)", () => restart(s, true)],
    ...(running && s.profile !== "shell" ? [["💤 Hibernate (free memory)", () => hibernate(s)] as [string, () => void]] : []),
    ...(s.profile !== "shell" && s.profile !== "attach" ? [
      [s.watch?.on ? "👁 Stop watching rooms" : "👁 Watch rooms", () => setWatch(s, !s.watch?.on)] as [string, () => void],
      ["👁 Watch settings…", () => watchDialog(s)] as [string, () => void],
    ] : []),
    ...((s.backend || S.settings.backend) !== "tmux" ? [["Move under tmux (remote access)", () => toTmux(s)] as [string, () => void]] : []),
    ...(S.settings.backend === "tmux" && running ? [["Detach view (agent keeps running)", () => stop(s, false)] as [string, () => void]] : []),
    ["Stop", () => stop(s, true)],
    ["-", () => {}],
    ...(canSide(s) && mine(s) ? [[sideShown(s.id) ? "Hide side shell (Ctrl+Shift+J)" : "Side shell in the agent's folder (Ctrl+Shift+J)", () => sideToggle(s)] as MenuItem] : []),
    ["Split ⇣ shell (Ctrl+Shift+O)", () => newShell(s.id, "column")],
    ["Split ⇢ shell (Ctrl+Shift+E)", () => newShell(s.id, "row")],
    ["Split ⇢ new agent…", () => editSession(undefined, s.workspaceId, { at: s.id, dir: "row" })],
    ["-", () => {}],
    ["⏰ Schedules…", () => schedulesDialog(s)],
    ["Move to group…", () => moveToGroupDialog(s)],
    ...(projectsIn(s.workspaceId).length > 1 ? [["Move to project", projectsIn(s.workspaceId).filter((p) => p.id !== s.projectId).map((p) => [p.name, () => { s.projectId = p.id; save(); renderSidebar(); }] as MenuItem)] as MenuItem] : []),
    ...(S.workspaces.length > 1 ? [["Move to tab", S.workspaces.filter((w) => w.id !== s.workspaceId).map((w) => [w.name, () => { moveTo(s, w.id); save(); renderAll(); }] as MenuItem)] as MenuItem] : []),
    ...(s.sessionId && S.profiles.find((x) => x.id === s.profile)?.forkArgs?.length ? [["⑂ Fork conversation…", () => forkSession(s)] as [string, () => void]] : []),
    ...(s.worktree ? [["⎇ Worktree: diff / merge…", () => worktreeDialog(s)] as [string, () => void]] : canSide(s) && !s.remote ? [["✎ Review changes…", () => reviewDialog(s)] as [string, () => void]] : []),
    ...(s.profile !== "attach" ? [[s.record ? "⏹ Stop recording" : "⏺ Record session", () => toggleRecord(s)] as [string, () => void]] : []),
    ["Copy session id", () => copyText(s.sessionId || "")],
    ["-", () => {}],
    ["Close pane / remove (Ctrl+Shift+W)", () => closePane(s)],
  ]);
}
const paneMenu = sessMenu;

function wsMenu(e: MouseEvent, w: Workspace) {
  menu(e, [
    ["Restore this workspace", () => restoreAll(w.id)],
    ...(VIEW.kind === "main" ? [["⧉ Open in its own window", () => popOut("workspace", w.id)] as [string, () => void]] : []),
    ["+ New project…", () => newProject(w.id)],
    ["Rename…", () => renameWorkspace(w)],
    wtMenu(w.worktree, !!S.settings.worktreeDefault, (v) => (w.worktree = v)),
    ["Re-tile as grid", () => { w.layout = L.gridOf(inWs(w.id).map((x) => x.id)); save(); renderStage(); }],
    ["Close all shells", () => inWs(w.id).filter((x) => x.profile === "shell").forEach(closePane)],
    ["💤 Hibernate all idle agents in tab", () => inWs(w.id).filter((x) => RT.get(x.id)?.status === "idle").forEach(hibernate)],
    ["Delete (must be empty)", () => {
      if (inWs(w.id).length) return toast("move or remove its sessions first");
      S.workspaces = S.workspaces.filter((x) => x.id !== w.id);
      S.projects = S.projects.filter((p) => p.workspaceId !== w.id);
      if (S.activeWorkspace === w.id) S.activeWorkspace = S.workspaces[0]?.id;
      save();
      renderAll();
    }],
  ]);
}

async function renameWorkspace(w: Workspace) {
  const v = await ask("Workspace name", "", w.name);
  if (v) (w.name = v), save(), renderAll();
}

async function addWorkspace() {
  const v = await ask("New workspace", "e.g. Work, Personal, Client A…");
  if (!v) return;
  const w = { id: uid("ws"), name: v, cols: 0 };
  S.workspaces.push(w);
  defProject(w.id);
  S.activeWorkspace = w.id;
  save();
  renderAll();
}

function editSession(s?: Session, wsId?: string, place?: { at: string; dir: "row" | "column" }, projectId?: string, group?: string) {
  const isNew = !s;
  // a project / workspace window adds to itself by default (S.activeWorkspace is the MAIN window's tab)
  const own = VIEW.kind === "project" ? proj(VIEW.target) : undefined;
  const wid0 = wsId || own?.workspaceId || (VIEW.kind === "workspace" ? VIEW.target : S.activeWorkspace) || S.workspaces[0].id;
  const pj0 = proj(projectId) || (own && own.workspaceId === wid0 ? own : undefined) || proj(sess(focusedId)?.workspaceId === wid0 ? sess(focusedId)?.projectId : undefined) || defProject(wid0);
  const cur: Session = s ?? {
    id: uid("s"), name: "", profile: pj0.profile || "claude", workspaceId: wid0, projectId: pj0.id,
    group: group || "", cwd: pj0.cwd || HOME, args: [...(pj0.args?.length ? pj0.args : S.settings.defaultArgs?.[pj0.profile || "claude"] ?? [])], autostart: true, rooms: [...(pj0.rooms || [])], order: Date.now(),
  };
  const f = {
    name: h("input", { value: cur.name, placeholder: "e.g. backend-api" }) as HTMLInputElement,
    agent: h("input", { value: cur.agent || "", placeholder: `Parley handle (defaults to name), e.g. ${ROOMS.box || "mybox"}-agent-backend` }) as HTMLInputElement,
    profile: h("select", {}, [...S.profiles.map((p) => h("option", { value: p.id, selected: p.id === cur.profile }, [p.label])), h("option", { value: "shell", selected: cur.profile === "shell" }, ["Plain shell"])]) as HTMLSelectElement,
    ws: h("select", {}, S.workspaces.map((w) => h("option", { value: w.id, selected: w.id === cur.workspaceId }, [w.name]))) as HTMLSelectElement,
    project: h("select") as HTMLSelectElement,
    group: h("input", { value: cur.group, placeholder: "optional group within the project" }) as HTMLInputElement,
    cwd: h("input", { value: cur.cwd }) as HTMLInputElement,
    args: h("input", { value: cur.args.join(" "), placeholder: "extra args, e.g. --dangerously-skip-permissions" }) as HTMLInputElement,
    sid: h("input", { value: cur.sessionId || "", placeholder: "agent session id (auto)" }) as HTMLInputElement,
    rooms: h("input", { value: cur.rooms.join(", "), placeholder: "rooms this agent belongs to, comma separated (shown vs. actual Parley membership)" }) as HTMLInputElement,
    job: h("textarea", { rows: 4, placeholder: "Role brief, sent only when this agent has to start a NEW conversation. e.g. You are the backend reviewer…" }, [cur.job || ""]) as HTMLTextAreaElement,
    auto: h("input", { type: "checkbox", checked: cur.autostart }) as HTMLInputElement,
    mouse: h("input", { type: "checkbox", checked: isNew ? cur.args.includes("--no-alt-screen") : !!cur.mouse, style: "flex:none;width:auto" }) as HTMLInputElement,
    follow: h("input", { type: "checkbox", checked: isNew || (!!cur.agent && cur.agent === handleFor(cur.name)), title: "keep the Parley handle in step with the name" }) as HTMLInputElement,
  };
  // own git worktree (new agents only: an agent's conversation is tied to its folder)
  const wtBox = h("input", { type: "checkbox", disabled: true, style: "flex:none;width:auto" }) as HTMLInputElement;
  const wtHint = h("span", { class: "hint" }, [""]);
  // ticked by default where the group / project / workspace / global setting says so, until the user touches it
  let wtTouched = false;
  wtBox.addEventListener("change", () => (wtTouched = true));
  const wtProbe = () => invoke<{ repo?: string; branch?: string }>("git_info", { cwd: f.cwd.value.trim() }).then((g) => {
    wtBox.disabled = !g.repo;
    if (!g.repo) wtBox.checked = false;
    else if (!wtTouched) wtBox.checked = wtDefault(f.ws.value, f.project.value, f.group.value.trim());
    wtHint.textContent = g.repo ? ` its own branch and folder off ${g.branch} (several agents in ${baseName(g.repo)} without stepping on each other)` : " not a git repository";
  }).catch(() => {});
  if (isNew) (f.cwd.addEventListener("change", wtProbe), f.group.addEventListener("change", wtProbe));
  if (isNew) {
    let lastDefault = cur.args.join(" ");
    f.profile.addEventListener("change", () => {
      const d = (S.settings.defaultArgs?.[f.profile.value] ?? []).join(" ");
      if (f.args.value.trim() === lastDefault) (f.args.value = d), (f.mouse.checked = d.includes("--no-alt-screen")); // only replace untouched defaults
      lastDefault = d;
    });
  }
  const syncHandle = () => { if (f.follow.checked && f.name.value.trim() && f.profile.value !== "shell") f.agent.value = handleFor(f.name.value.trim()); };
  f.name.addEventListener("input", syncHandle);
  f.follow.addEventListener("change", syncHandle);
  // "what is this conversation about?" — so generic agents can be given real names
  const peekBox = h("div", { class: "peek hint" }, [cur.sessionId ? "reading transcript…" : ""]);
  if (cur.sessionId)
    invoke<Peek>("session_peek", { sessionId: cur.sessionId }).then((p) => {
      const live = RT.get(cur.id)?.live?.title;
      peekBox.replaceChildren(...(!p.found ? ["no transcript found"] : [
        h("div", {}, [h("b", {}, [live || p.title || "(untitled)"]), ` · ${p.prompts} prompts`]),
        p.first ? h("div", {}, ["first: ", p.first]) : "",
        ...p.last.map((l) => h("div", {}, ["last: ", l])),
      ]));
    });
  const fillProjects = (sel?: string) => f.project.replaceChildren(
    ...projectsIn(f.ws.value).map((p) => h("option", { value: p.id, selected: p.id === (sel ?? cur.projectId) }, [p.isDefault ? `${p.name} (default)` : p.name])),
    h("option", { value: "__new" }, ["＋ New project…"]));
  fillProjects();
  if (isNew) wtProbe();
  f.ws.addEventListener("change", () => (fillProjects(defProject(f.ws.value).id), isNew && wtProbe()));
  f.project.addEventListener("change", async () => {
    if (f.project.value === "__new") {
      const p = await newProject(f.ws.value);
      fillProjects(p?.id ?? defProject(f.ws.value).id);
    }
    const p = proj(f.project.value);
    if (isNew && p) {
      if (p.cwd) f.cwd.value = p.cwd;
      wtProbe();
      if (p.rooms?.length && !f.rooms.value.trim()) f.rooms.value = p.rooms.join(", ");
    }
  });
  const row = (l: string, el: HTMLElement) => h("label", { class: "fr" }, [h("span", {}, [l]), el]);
  modal(isNew ? "New agent" : `Edit ${cur.name}`, [
    ...(cur.sessionId ? [row("Conversation", peekBox)] : []),
    row("Name", f.name), row("Parley handle", h("span", { class: "hrow" }, [f.agent, h("label", { class: "follow", title: "handle follows name: <box>-agent-<slug>" }, [f.follow, "follows name"])])), row("Agent", f.profile), row("Workspace", f.ws), row("Project", f.project), row("Group", f.group),
    row("Directory", f.cwd), row("Args", f.args), row("Session id", f.sid), row("Rooms", f.rooms), row("Job", f.job), row("Restore on launch", f.auto),
    row("Mouse wheel", h("span", { class: "hrow" }, [f.mouse, h("span", { class: "hint" }, [" scrolls this agent's history (tmux mouse on; select text with Shift+drag)"])])),
    ...(isNew ? [row("Git worktree", h("span", { class: "hrow" }, [wtBox, wtHint]))] : []),
  ], async () => {
    const name = f.name.value.trim();
    if (!name) return toast("name required"), false;
    if (isNew && wtBox.checked && f.profile.value !== "shell") {
      try {
        const a = await invoke<{ path: string; branch: string; base: string; repo: string }>("worktree_add", { cwd: f.cwd.value.trim(), name });
        cur.worktree = a;
        f.cwd.value = a.path;
      } catch (e) { return toast(`worktree: ${e}`), false; }
    }
    const renamed = !isNew && name !== cur.name;
    const hadMouse = !!cur.mouse;
    const oldHandle = wanted(cur);
    const newHandle = f.agent.value.trim() || name;
    const handleChanged = !isNew && cur.profile !== "shell" && newHandle !== oldHandle;
    const metaChanged = !isNew && cur.profile !== "shell" && (name !== cur.name || (f.job.value.trim() || undefined) !== cur.job);
    if (handleChanged) {
      if (!cur.legacyHandle) cur.legacyHandle = handle(cur); // first rename: remember the original
      // a new identity: claimed at the next start, which then inherits the old one's rooms
      delete cur.liveHandle;
      delete cur.realId;
    }
    if (!isNew && f.ws.value !== cur.workspaceId) { const from = ws(cur.workspaceId); if (from) from.layout = L.remove(from.layout, cur.id); }
    Object.assign(cur, {
      name, agent: f.agent.value.trim() || undefined, profile: f.profile.value, workspaceId: f.ws.value,
      projectId: proj(f.project.value)?.workspaceId === f.ws.value ? f.project.value : defProject(f.ws.value).id, group: f.group.value.trim(),
      cwd: f.cwd.value.trim() || HOME, args: f.args.value.trim() ? f.args.value.trim().split(/\s+/) : [],
      sessionId: f.sid.value.trim() || undefined, rooms: f.rooms.value.split(",").map((x) => x.trim()).filter(Boolean),
      job: f.job.value.trim() || undefined, autostart: f.auto.checked, mouse: f.mouse.checked || undefined,
    });
    if (!isNew && hadMouse !== f.mouse.checked && RT.get(cur.id)?.running) mouseApply(cur);
    if (renamed && cur.tmuxName)
      cur.tmuxName = await invoke<string>("tmux_rename", { old: cur.tmuxName, new: S.settings.tmuxSocket ? name : `ty-${name}`, tmuxSocket: S.settings.tmuxSocket });
    if (isNew) {
      S.sessions.push(cur);
      const w = host(cur)!;
      const f = sess(focusedId);
      w.layout = L.split(w.layout, place?.at ?? (f && host(f) === w ? f.id : undefined), cur.id, place?.dir ?? "row");
    } else if (cur.workspaceId !== (s as Session).workspaceId) { /* handled by reconcile */ }
    save();
    ensureRuntime(cur);
    renderAll();
    // Tyotor is authoritative for name/job; a changed handle is mirrored by its next check-in
    if (S.settings.parleyCheckin && metaChanged && !handleChanged && cur.launchedBefore)
      invoke("parley_agent_meta", { id: cur.id, realId: realId(cur), name: cur.name, job: cur.job ?? null, ...parleyAuth() }).catch((e) => invoke("debug_log", { msg: `parley meta ${cur.name}: ${e}` }));
    if (isNew && !mine(cur)) toast(`${cur.name} added to ${proj(cur.projectId)?.name ?? "another project"}: it opens in that project's window`);
    if (isNew) start(cur).then(() => setFocus(cur.id));
    else if ((renamed || handleChanged) && RT.get(cur.id)?.running) {
      // the handle is the agent's env, so it needs a restart; resume keeps the conversation
      if (RT.get(cur.id)?.status === "idle") restart(cur).then(() => toast(`${cur.name}: restarted as ${handle(cur)} (same conversation)`));
      else toast(`${cur.name} is busy — restart it when idle to apply the new name/handle (↻ resumes the same conversation)`);
    }
    return true;
  }, isNew ? "Create & start" : "Save");
}

async function importDialog() {
  const [found, tmux, tlayouts] = await Promise.all([
    invoke<Imported[]>("import_running"),
    invoke<TmuxSession[]>("tmux_list", { tmuxSocket: S.settings.tmuxSocket }),
    invoke<TLayout[]>("terminator_layouts"),
  ]);
  const known = new Set(S.sessions.map((s) => s.sessionId).filter(Boolean));
  const knownTmux = new Set(S.sessions.map((s) => s.tmuxName).filter(Boolean));
  const rows = found.filter((f) => !f.sessionId || !known.has(f.sessionId)).map((f) => {
    const name = f.agent || f.title || `${f.kind}-${f.pid}`;
    return {
      f,
      on: h("input", { type: "checkbox", checked: true }) as HTMLInputElement,
      name: h("input", { value: name }) as HTMLInputElement,
      ws: h("input", { value: groupFromHandle(f.agent), title: "workspace (created if new)" }) as HTMLInputElement,
      peek: h("div", { class: "peek hint" }, [f.title || ""]) as HTMLElement,
    };
  });
  // fill "what is it about" lines asynchronously (title + last prompt)
  for (const r of rows)
    if (r.f.sessionId)
      invoke<Peek>("session_peek", { sessionId: r.f.sessionId }).then((p) => {
        if (p.found) r.peek.textContent = `${r.f.title || p.title || ""}${p.last.length ? " — last: " + p.last[p.last.length - 1] : ""}`;
      });
  const trows = tmux.filter((t) => !t.tyotorId && !knownTmux.has(t.name)).map((t) => ({ t, on: h("input", { type: "checkbox" }) as HTMLInputElement }));
  modal("Import running agents", [
    h("p", { class: "hint" }, ["Agents found running on this machine (e.g. in Terminator). Each becomes a deck entry that resumes the same conversation with the same name and handle. ",
      h("b", {}, ["Close the originals before restoring"]), " so two processes don't share one conversation. Workspace defaults to the handle's group (mybox-agent-", h("i", {}, ["backend"]), "#2 → backend)."]),
    rows.length ? h("table", { class: "imp" }, [
      h("tr", {}, ["", "name / handle", "workspace", "agent", "session", "dir", "args"].map((x) => h("th", {}, [x]))),
      ...rows.flatMap((r) => [h("tr", {}, [h("td", {}, [r.on]), h("td", {}, [r.name]), h("td", {}, [r.ws]), h("td", {}, [r.f.kind]),
        h("td", { class: "mono" }, [r.f.sessionId ? r.f.sessionId.slice(0, 8) : "— (will use continue)"]), h("td", { class: "mono" }, [r.f.cwd.replace(HOME, "~")]), h("td", { class: "mono" }, [r.f.args.join(" ")])]),
        h("tr", { class: "peekrow" }, [h("td"), h("td", { colspan: "6" }, [r.peek])])]),
    ]) : h("p", {}, ["No new running agents found."]),
    h("div", {}, [
      h("h4", {}, ["Terminator layouts (tabs & splits exactly as saved)"]),
      h("p", { class: "hint" }, ["In Terminator: Preferences → Layouts → Add (saves the current window with every tab and split). Terminals running an agent are matched by their Terminator uuid, so each agent lands in its own tab/position with its session id."]),
      ...tlayouts.filter((l) => Object.keys(l.items).length > 2).map((l) => {
        const plan = planTerminator(l, found);
        return h("div", { class: "fr" }, [
          h("button", { onclick: () => { applyTerminator(plan); document.querySelector(".modal-wrap")?.remove(); } }, [`Import "${l.name}"`]),
          h("span", { class: "hint" }, [`${plan.tabs.length} tab(s) · ${plan.panes} pane(s) · ${plan.matched} running agent(s) matched`]),
        ]);
      }),
      tlayouts.filter((l) => Object.keys(l.items).length > 2).length ? "" : h("p", { class: "hint" }, ["No saved multi-terminal layouts found in ~/.config/terminator/config."]),
    ]),
    trows.length ? h("div", {}, [h("h4", {}, ["Existing tmux sessions (attach as-is)"]),
      ...trows.map((r) => h("label", { class: "fr" }, [r.on, h("span", { class: "mono" }, [`${r.t.name}  ${r.t.cwd.replace(HOME, "~")}${r.t.attached ? "  (attached elsewhere)" : ""}`])]))]) : "",
  ], () => {
    let n = 0;
    const wsByName = (name: string) => {
      let w = S.workspaces.find((x) => x.name.toLowerCase() === name.toLowerCase());
      if (!w) (w = { id: uid("ws"), name, cols: 0 }), S.workspaces.push(w), defProject(w.id);
      return w;
    };
    for (const r of rows) {
      if (!r.on.checked) continue;
      const w = wsByName(r.ws.value.trim() || "imported");
      const name = r.name.value.trim();
      S.sessions.push({
        id: uid("s"), name, agent: r.f.agent || name, profile: S.profiles.some((p) => p.id === r.f.kind) ? r.f.kind : "shell",
        workspaceId: w.id, projectId: projectByCwd(w.id, r.f.cwd).id, group: "", cwd: r.f.cwd, args: r.f.args, sessionId: r.f.sessionId, launchedBefore: true,
        autostart: true, rooms: [], order: n++, tmuxName: r.f.tmuxSession,
      });
    }
    for (const r of trows) {
      if (!r.on.checked) continue;
      const w = wsByName("tmux");
      S.sessions.push({ id: uid("s"), name: r.t.name, profile: "attach", workspaceId: w.id, projectId: defProject(w.id).id, group: "", cwd: r.t.cwd, args: [], tmuxName: r.t.name, autostart: true, rooms: [], order: n++ });
    }
    save();
    renderAll();
    toast(`imported ${n} — close the originals, then ⟳ Restore all`);
    return true;
  }, "Import");
}

// ---------------------------------------------------------------- Terminator layout import

interface TPlan { tabs: { name: string; tree: L.LNode; sessions: Session[] }[]; panes: number; matched: number }

const unq = (v?: string) => (v ?? "").trim().replace(/^["']|["']$/g, "");

function planTerminator(l: TLayout, running: Imported[]): TPlan {
  const items = Object.entries(l.items).map(([name, p]) => ({ name, p: Object.fromEntries(Object.entries(p).map(([k, v]) => [k, unq(v)])) }));
  const kids = (parent: string) => items.filter((i) => i.p.parent === parent).sort((a, b) => +(a.p.order || 0) - +(b.p.order || 0));
  const known = new Set(S.sessions.map((s) => s.sessionId).filter(Boolean));
  let panes = 0, matched = 0, n = 0;
  const plan: TPlan = { tabs: [], panes: 0, matched: 0 };
  const build = (it: { name: string; p: Record<string, string> }, out: Session[]): L.LNode | undefined => {
    const t = it.p.type;
    if (t === "Terminal") {
      panes++;
      const uuid = it.p.uuid?.replace(/^urn:uuid:/, "");
      const r = running.find((x) => x.terminatorUuid && x.terminatorUuid === uuid);
      if (r?.sessionId && known.has(r.sessionId)) return undefined; // already on the deck
      const id = uid("s");
      if (r) {
        matched++;
        const name = r.agent || r.title || it.p.title || `${r.kind}-${r.pid}`;
        out.push({ id, name, agent: r.agent || name, profile: S.profiles.some((p) => p.id === r.kind) ? r.kind : "shell", workspaceId: "", projectId: "", group: groupFromHandle(r.agent) === "imported" ? "" : groupFromHandle(r.agent),
          cwd: r.cwd, args: r.args, sessionId: r.sessionId, launchedBefore: true, autostart: true, rooms: [], order: n++ });
      } else {
        out.push({ id, name: it.p.title || `shell-${++n}`, profile: "shell", workspaceId: "", projectId: "", group: "", cwd: it.p.directory || HOME,
          args: [], startup: it.p.command || undefined, autostart: true, rooms: [], order: n++ });
      }
      return L.leaf(id);
    }
    const cs = kids(it.name).map((c) => build(c, out)).filter(Boolean) as L.LNode[];
    if (t === "HPaned" || t === "VPaned") {
      if (cs.length < 2) return cs[0];
      const r = Math.min(0.9, Math.max(0.1, parseFloat(it.p.ratio) || 0.5));
      return { t: "split", dir: t === "HPaned" ? "row" : "column", sizes: [r, 1 - r], kids: cs };
    }
    return cs[0];
  };
  for (const win of items.filter((i) => i.p.type === "Window")) {
    const top = kids(win.name)[0];
    if (!top) continue;
    if (top.p.type === "Notebook") {
      const labels = (top.p.labels || "").split(",").map(unq);
      kids(top.name).forEach((tab, i) => {
        const sessions: Session[] = [];
        const tree = build(tab, sessions);
        if (!tree) return;
        const lbl = labels[i] && labels[i] !== "None" ? labels[i] : groupFromHandle(sessions.find((x) => x.agent)?.agent) || `Tab ${i + 1}`;
        plan.tabs.push({ name: lbl, tree, sessions });
      });
    } else {
      const sessions: Session[] = [];
      const tree = build(top, sessions);
      if (tree) plan.tabs.push({ name: win.p.title || l.name, tree, sessions });
    }
  }
  plan.panes = panes;
  plan.matched = matched;
  return plan;
}

function applyTerminator(plan: TPlan) {
  for (const t of plan.tabs) {
    const w: Workspace = { id: uid("ws"), name: t.name, cols: 0, layout: t.tree };
    S.workspaces.push(w);
    defProject(w.id);
    // projects by directory (e.g. every agent in website/ → project "website")
    for (const s of t.sessions) (s.workspaceId = w.id), (s.projectId = projectByCwd(w.id, s.cwd).id), S.sessions.push(s);
  }
  save();
  renderAll();
  toast(`imported ${plan.tabs.length} tab(s), ${plan.matched} agent(s) — close Terminator, then ⟳ Restore all`);
}

function settingsDialog() {
  const st = S.settings;
  const be = h("select", {}, ["tmux", "pty"].map((b) => h("option", { value: b, selected: st.backend === b }, [b === "tmux" ? "tmux (agents survive app restart; ssh attach)" : "direct pty"]))) as HTMLSelectElement;
  const sock = h("input", { value: st.tmuxSocket, placeholder: "tmux -L socket (empty = your default server)" }) as HTMLInputElement;
  const restore = h("input", { type: "checkbox", checked: st.restoreOnLaunch }) as HTMLInputElement;
  const pgw = h("input", { value: st.parleyGw, placeholder: "Parley gateway (empty = what Set up Parley / parley enroll saved)" }) as HTMLInputElement;
  const pcheck = h("input", { type: "checkbox", checked: !!st.parleyCheckin, title: "Before an agent starts, claim its stable id from Parley (lease) and run it under the handle Parley returns. Needs Parley >= 0.3.1." }) as HTMLInputElement;
  const wmin = h("input", { type: "number", value: String(st.watchMinSec) }) as HTMLInputElement;
  const wmax = h("input", { type: "number", value: String(st.watchMaxPerHour) }) as HTMLInputElement;
  const wprompt = h("textarea", { rows: 3 }, [st.watchPrompt]) as HTMLTextAreaElement;
  const dargs = h("textarea", { rows: 2, class: "mono", title: "one line per agent type: profile: args" },
    [Object.entries(st.defaultArgs ?? {}).map(([k, v]) => `${k}: ${v.join(" ")}`).join("\n")]) as HTMLTextAreaElement;
  const wpat = h("textarea", { rows: 4, class: "mono", title: "one regex per line, matched against the visible screen" }, [st.waitPatterns.join("\n")]) as HTMLTextAreaElement;
  const ptok = h("input", { value: st.parleyToken, type: "password", placeholder: "box token (empty = what Set up Parley / parley enroll saved)" }) as HTMLInputElement;
  const attn = h("input", { value: st.attentionCommand || "", placeholder: "off · e.g. tyoreach attention", title: "Run when an agent needs you, finishes a turn or sends a notification, with one JSON event on stdin (session, kind, label, detail). Reach uses it to notify your phone." }) as HTMLInputElement;
  const wtd = h("input", { type: "checkbox", checked: !!st.worktreeDefault, title: "Tick 'Git worktree' by default in the New agent dialog when the folder is a git repository. A workspace, project or group can override this from its right-click menu." }) as HTMLInputElement;
  const gly = h("input", { type: "checkbox", checked: st.glyphs !== false, title: "Spinner = working, amber ? = needs you, green dot = finished and not looked at yet, grey = idle. Untick for the plain coloured dots." }) as HTMLInputElement;
  const clim = h("input", { type: "checkbox", checked: !!st.claudeLimits, title: "Claude agents that Tyotor starts get a silent status-line command (--settings) that saves the 5-hour and weekly limit figures Claude Code reports. Nothing is fetched from the network. Applies the next time an agent is started or restarted. Codex limits need no setting." }) as HTMLInputElement;
  const stagger = h("input", { type: "number", value: String(st.staggerMs) }) as HTMLInputElement;
  const font = h("input", { type: "number", value: String(st.fontSize) }) as HTMLInputElement;
  const sb = h("input", { type: "number", value: String(st.scrollback) }) as HTMLInputElement;
  const hib = h("input", { type: "number", value: String(st.autoHibernateMin), title: "0 = never" }) as HTMLInputElement;
  const json = h("textarea", { rows: 16, class: "mono" }, [JSON.stringify({ profiles: S.profiles, toolbar: S.toolbar }, null, 2)]) as HTMLTextAreaElement;
  const row = (l: string, el: HTMLElement) => h("label", { class: "fr" }, [h("span", {}, [l]), el]);
  modal("Settings", [
    row("Backend", be), row("tmux socket", sock), row("Restore on launch", restore), row("Stagger (ms)", stagger),
    row("Parley", h("button", { onclick: () => parleySetupDialog() }, ["Set up Parley…"])),
    row("Parley gateway", pgw), row("Parley token", ptok), row("Parley identity check-in", pcheck),
    row("Attention command", attn),
    row("Own worktree for new agents", wtd),
    row("Status glyphs", gly),
    row("Claude limit meter", clim),
    row("New agent default args", dargs),
    row("Needs-you patterns", wpat),
    row("Watch: min interval (s)", wmin), row("Watch: max nudges / hour", wmax), row("Watch prompt", wprompt), row("Font size", font),
    row("Scrollback lines", sb), row("Auto-hibernate idle (min)", hib),
    h("p", { class: "hint" }, ["Agent profiles & command bar (placeholders: {sid} {name} {agent} {cwd} · {input} {room} {group})"]), json,
  ], () => {
    try {
      const j = JSON.parse(json.value);
      S.profiles = j.profiles;
      S.toolbar = j.toolbar;
    } catch (e) {
      toast(`invalid JSON: ${e}`);
      return false;
    }
    Object.assign(st, { backend: be.value, tmuxSocket: sock.value.trim(), restoreOnLaunch: restore.checked, parleyGw: pgw.value.trim(), parleyToken: ptok.value.trim(), parleyCheckin: pcheck.checked, attentionCommand: attn.value.trim(), worktreeDefault: wtd.checked, glyphs: gly.checked, claudeLimits: clim.checked,
      watchMinSec: Math.max(15, +wmin.value || 60), watchMaxPerHour: Math.max(1, +wmax.value || 12), watchPrompt: wprompt.value.trim() || st.watchPrompt,
      waitPatterns: wpat.value.split("\n").map((x) => x.trim()).filter(Boolean),
      defaultArgs: Object.fromEntries(dargs.value.split("\n").map((l) => l.split(":")).filter((p) => p.length >= 2 && p[0].trim())
        .map(([k, ...v]) => [k.trim(), v.join(":").trim().split(/\s+/).filter(Boolean)])), staggerMs: +stagger.value || 400, fontSize: +font.value || 13,
      scrollback: Math.max(100, +sb.value || 1500), autoHibernateMin: Math.max(0, +hib.value || 0) });
    for (const rt of RT.values()) if (rt.term) (rt.term.options.fontSize = st.fontSize), (rt.term.options.scrollback = st.scrollback);
    save();
    renderAll();
    return true;
  });
}

// ---------------------------------------------------------------- Parley setup

interface ParleySetup { cli?: string; configured: boolean; gw?: string; boxName: string; installer?: string }

/** Install the parley command and connect this machine to a gateway, without leaving Tyotor. */
function parleySetupDialog() {
  const body = h("div", { class: "psetup" });
  const out = h("pre", { class: "psetup-out" });
  const say = (t: string, bad = false) => ((out.textContent = t), out.classList.toggle("bad", bad), (out.style.display = t ? "" : "none"));
  say("");
  const gw = h("input", { placeholder: "gateway address, e.g. http://192.168.1.10:8790" }) as HTMLInputElement;
  const code = h("input", { type: "password", placeholder: "join code (from whoever runs the gateway)" }) as HTMLInputElement;
  const bx = h("input", { placeholder: "this machine's name on Parley" }) as HTMLInputElement;
  const row = (l: string, el: HTMLElement) => h("label", { class: "fr" }, [h("span", {}, [l]), el]);
  const busy = (b: HTMLButtonElement, label: string) => ((b.disabled = true), (b.textContent = label));
  const render = async () => {
    const st = await invoke<ParleySetup>("parley_setup_status", parleyAuth());
    if (!bx.value) bx.value = st.boxName;
    const install = h("button", { class: "primary" }, [`Install (${st.installer})`]) as HTMLButtonElement;
    install.onclick = async () => {
      busy(install, "Installing…");
      say("installing parley-agents, this can take a minute…");
      try { say(await invoke<string>("parley_install")); } catch (e) { say(String(e), true); }
      render();
    };
    const connect = h("button", { class: "primary", disabled: !st.cli }, ["Connect"]) as HTMLButtonElement;
    connect.onclick = async () => {
      if (!/^https?:\/\/\S+$/.test(gw.value.trim())) return say("The gateway address must start with http:// or https://", true);
      if (!code.value.trim() || !bx.value.trim()) return say("Fill in the join code and the machine name.", true);
      busy(connect, "Connecting…");
      try {
        // parley's own "next: set a per-session handle" advice does not apply here: Tyotor gives each agent its handle
        say((await invoke<string>("parley_enroll", { gw: gw.value, joinCode: code.value, boxName: bx.value })).replace(/\n\s*next:[\s\S]*$/, "") + "\n\nTyotor gives each agent its own Parley handle. Restart running agents so they pick Parley up.");
        code.value = "";
        refreshRoomsSoon();
      } catch (e) { say(String(e), true); }
      render();
    };
    body.replaceChildren(
      h("p", { class: "hint" }, ["Parley lets your agents talk to each other in named rooms, across machines. It is optional: Tyotor works without it, only the room features stay empty."]),
      h("h4", {}, ["1 · The parley command"]),
      st.cli ? h("p", { class: "ok" }, [`✓ installed: ${st.cli.replace(HOME, "~")}`])
        : st.installer ? h("div", { class: "psetup-row" }, [h("span", {}, ["✗ not installed"]), install])
        : h("p", { class: "bad" }, ["✗ not installed, and no installer found. Install pipx (or uv, or python3 with pip), then open this again."]),
      h("h4", {}, ["2 · Connect this machine to a gateway"]),
      ...(st.configured ? [h("p", { class: "ok" }, [`✓ connected: ${st.gw}`]), h("p", { class: "hint" }, ["To connect to a different gateway, fill this in again."])] : []),
      row("Gateway", gw), row("Join code", code), row("Machine name", bx),
      h("div", { class: "psetup-row" }, [h("span", { class: "hint" }, [st.cli ? "" : "install the parley command first"]), connect]),
      h("p", { class: "hint" }, ["No gateway yet? On a machine that stays on, install parley-agents and run:  PARLEY_JOIN_CODE=<a code you pick> parley serve --host 0.0.0.0 --token <an admin secret>  Then use http://<that machine>:8790 and the same code here."]),
      h("p", { class: "hint" }, ["Connecting adds the Parley tools and a Stop hook to Claude Code's settings for this user. Agents that are already running pick Parley up after a restart. Other agent types (Codex and so on) need the Parley MCP server added to their own config."]),
      out,
    );
  };
  modal("Set up Parley", [body], () => true, "Close");
  document.querySelector(".modal-wrap:last-child .modal-foot button:not(.primary)")?.remove(); // one way out is enough
  render();
}

/** First run on a machine without Parley: offer the setup once, never again by itself. */
async function parleyFirstRun() {
  if (VIEW.kind !== "main" || S.settings.parleySetupSeen) return;
  const st = await invoke<ParleySetup>("parley_setup_status", parleyAuth()).catch(() => undefined);
  if (!st || st.configured) return;
  S.settings.parleySetupSeen = true;
  save();
  if (!document.querySelector(".modal-wrap")) parleySetupDialog();
}

// ---------------------------------------------------------------- keys

/** Each key event is handled once, whether it arrives via xterm's key handler or the
 *  window listener (it reaches both when a terminal has focus). */
const keySeen = new WeakMap<KeyboardEvent, boolean>();
function globalKey(e: KeyboardEvent): boolean {
  const prev = keySeen.get(e);
  if (prev !== undefined) return prev;
  const r = globalKeyImpl(e);
  keySeen.set(e, r);
  return r;
}

/** Terminator-compatible keybindings (plus a few Tyotor ones). */
function globalKeyImpl(e: KeyboardEvent): boolean {
  const cs = e.ctrlKey && e.shiftKey && !e.altKey;
  const f = sess(focusedId);
  const arrows: Record<string, [number, number]> = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
  if (e.ctrlKey && e.altKey && /^Digit[1-9]$/.test(e.code)) {
    const t = viewTabs()[+e.code.slice(5) - 1];
    if (t) activate(t.key);
    return true;
  }
  if (e.ctrlKey && !e.shiftKey && (e.code === "PageDown" || e.code === "PageUp")) {
    const tabs = viewTabs();
    const i = tabs.findIndex((t) => t.key === activeTab()?.key);
    const n = tabs[(i + (e.code === "PageDown" ? 1 : -1) + tabs.length) % tabs.length];
    if (n) activate(n.key);
    return true;
  }
  if (e.altKey && e.shiftKey && !e.ctrlKey && (e.code === "ArrowUp" || e.code === "ArrowDown")) return jumpPrompt(e.code === "ArrowUp"), true;
  if (e.ctrlKey && !e.altKey && e.code === "Tab") return cycleSession(e.shiftKey ? -1 : 1), true;
  if (e.altKey && !e.ctrlKey && !e.shiftKey && arrows[e.code]) return focusDir(...arrows[e.code]), true;
  if (e.altKey && !e.ctrlKey && !e.shiftKey && e.code === "KeyA") return setBroadcast("all"), true;
  if (e.altKey && !e.ctrlKey && !e.shiftKey && e.code === "KeyG") return setBroadcast("group"), true;
  if (e.altKey && !e.ctrlKey && !e.shiftKey && e.code === "KeyO") return setBroadcast("off"), true;
  if (!cs) return false;
  if (arrows[e.code] && f) {
    const [dx, dy] = arrows[e.code];
    L.resize(host(f)?.layout, f.id, dx ? "row" : "column", (dx || dy) * 0.04);
    save();
    renderStage();
    return true;
  }
  switch (e.code) {
    case "KeyO": return newShell(focusedId, "column"), true;
    case "KeyE": return newShell(focusedId, "row"), true;
    case "KeyJ": return f && sideToggle(f), true;
    case "KeyW": return f && closePane(f), true;
    case "KeyT": return addWorkspace(), true;
    case "KeyX": case "KeyZ": return focusedId && toggleZoom(focusedId), true;
    case "KeyP": return openPalette(), true; // VS Code / Ghostty / Warp convention
    case "KeyM": return toggleBoard(), true;
    case "KeyI": return toggleInbox(), true;
    case "KeyN": {
      const list = L.leaves(activeTab()?.host.layout);
      const i = list.indexOf(focusedId || "");
      const n = list[(i + 1 + list.length) % list.length];
      if (n) setFocus(n);
      return true;
    }
    case "KeyA": return editSession(undefined, undefined, focusedId ? { at: focusedId, dir: "row" } : undefined), true;
    case "KeyB": return toggleSidebar(), true;
    case "KeyF": { const f2 = sess(focusedId); if (f2) openSearch(f2); return true; }
    case "KeyS": return openConvSearch(), true;
    case "KeyL": return setViewMode(viewMode() === "tabs" ? "split" : "tabs"), true;
    case "KeyR": return restoreAll(S.activeWorkspace), true;
  }
  return false;
}
addEventListener("keydown", (e) => globalKey(e) && e.preventDefault());
addEventListener("resize", () => renderToolbar());

// ---------------------------------------------------------------- boot

(async () => {
  HOME = await invoke<string>("home_dir");
  const saved = await invoke<AppState | null>("load_state").catch((e) => (toast(String(e)), null));
  S = saved ? migrate(saved) : defaultState();
  keepDefaultLast();
  if (VIEW.kind !== "main" && !(S.windows || []).some((w) => w.label === LABEL)) return void ME.close(); // stale pop-out
  if (!ws(S.activeWorkspace)) S.activeWorkspace = S.workspaces[0].id;
  document.body.classList.toggle("no-sidebar", !S.ui.sidebar);
  document.body.classList.toggle("broadcasting", S.ui.broadcast !== "off");
  document.body.classList.toggle("popout", VIEW.kind !== "main");
  // the drop-down quick terminal: just the terminal, and the keyboard goes to it whenever it is shown
  if (VIEW.kind === "workspace" && ws(VIEW.target || "")?.quick) {
    document.body.classList.add("quick");
    ME.onFocusChanged(({ payload: on }) => {
      if (!on || document.querySelector(".modal-wrap, .palette-wrap")) return;
      const id = focusedId || L.leaves(activeTab()?.host.layout)[0];
      if (id) (setFocus(id), RT.get(id)?.term?.focus());
    });
  }
  const myEntry = () => (VIEW.kind === "main" ? (S.ui.mainGeom ??= {}) : S.windows.find((w) => w.label === LABEL));

  if (VIEW.kind === "main") {
    const g = S.ui.mainGeom;
    if (g?.w && g?.h) await ME.setSize(new LogicalSize(g.w, g.h));
    if (g?.x != null && g?.y != null) await ME.setPosition(new LogicalPosition(g.x, g.y));
    placeOnDesktop(await ME.title(), g?.desktop);
    // reopen pop-outs where they were
    // (the quick terminal stays away until its hotkey asks for it)
    for (const w of S.windows || []) if (!w.quick && !(await WebviewWindow.getByLabel(w.label))) openWindow(w);
  } else {
    // closing a pop-out hands its agents back to the main window (they keep running)
    ME.onCloseRequested(() => {
      S.windows = S.windows.filter((w) => w.label !== LABEL);
      saveNow();
    });
  }

  // remember geometry + virtual desktop per window
  const geom = async () => {
    const e = myEntry();
    if (!e) return;
    const k = await ME.scaleFactor();
    const p = (await ME.outerPosition()).toLogical(k), z = (await ME.outerSize()).toLogical(k);
    Object.assign(e, { x: Math.round(p.x), y: Math.round(p.y), w: Math.round(z.width), h: Math.round(z.height) });
    save();
  };
  let gt: number | undefined;
  const geomSoon = () => (clearTimeout(gt), (gt = window.setTimeout(geom, 800)));
  ME.onMoved(geomSoon);
  ME.onResized(geomSoon);
  setInterval(async () => {
    const e = myEntry();
    const d = await invoke<number | null>("win_desktop_get", { title: await ME.title() });
    if (e && d != null && e.desktop !== d) (e.desktop = d), save();
  }, 5000);

  for (const s of S.sessions) if (s.autostart && mine(s)) ensureRuntime(s);
  renderAll();
  refreshRooms();
  await adoptMine();
  if (S.settings.restoreOnLaunch) await restoreList(S.sessions);
  handleOpenWindow(await invoke<OpenReq>("launch_request"), true);
  const first = activeTab()?.sessions[0];
  if (first) setFocus(first.id);
  parleyFirstRun();
})();
