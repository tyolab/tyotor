//! Agent-agnostic process & session discovery.
//!
//! Strategy, cheapest first:
//!  1. Preassigned id: the profile passed `{sid}` on the command line (claude, pi, gemini).
//!  2. Claude Code pid files: `~/.claude/sessions/<pid>.json` (also gives idle/busy and
//!     tracks the new id after `/clear`).
//!  3. Open transcript files: scan `/proc/<pid>/fd` of the agent's process tree for a
//!     known transcript pattern (Codex `rollout-…-<uuid>.jsonl`, generic `<uuid>.jsonl`).
//!  4. Nothing found: the profile's `resumeLast` args (`--continue`, `resume --last`) are
//!     used on restore, which is cwd-scoped and fine for one agent per directory.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_default()
}

// ---------- process table (Linux /proc; macOS: one `ps` per snapshot) ----------
//
// macOS has no /proc. One `ps -axo pid=,ppid=,rss=,command=` per snapshot fills the parent
// map and a cache of command lines and memory, which is enough for Claude agents (their pid
// files carry id and status). Not available on macOS: a process's environment, working
// directory and open files, so Codex session ids and "import running agents" are Linux only.

#[cfg(not(target_os = "linux"))]
#[derive(Default)]
struct PsCache {
    cmd: HashMap<u32, Vec<String>>,
    rss: HashMap<u32, u64>,
    filled: bool,
}
#[cfg(not(target_os = "linux"))]
static PS: std::sync::LazyLock<std::sync::Mutex<PsCache>> = std::sync::LazyLock::new(Default::default);

#[cfg(not(target_os = "linux"))]
fn ps_snapshot() -> HashMap<u32, u32> {
    let mut ppid = HashMap::new();
    let mut c = PsCache { filled: true, ..Default::default() };
    if let Ok(o) = std::process::Command::new("ps").args(["-axo", "pid=,ppid=,rss=,command="]).output() {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            let mut it = l.split_whitespace();
            let (Some(pid), Some(pp), Some(rss)) = (it.next().and_then(|x| x.parse::<u32>().ok()), it.next().and_then(|x| x.parse::<u32>().ok()), it.next().and_then(|x| x.parse::<u64>().ok())) else { continue };
            ppid.insert(pid, pp);
            c.rss.insert(pid, rss);
            c.cmd.insert(pid, it.map(String::from).collect());
        }
    }
    *PS.lock().unwrap() = c;
    ppid
}

#[derive(Default)]
pub struct ProcTable {
    pub ppid: HashMap<u32, u32>,
}

impl ProcTable {
    pub fn snapshot() -> Self {
        #[cfg(not(target_os = "linux"))]
        let ppid = ps_snapshot();
        #[cfg(target_os = "linux")]
        let mut ppid = HashMap::new();
        #[cfg(target_os = "linux")]
        if let Ok(rd) = fs::read_dir("/proc") {
            for e in rd.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
                let Ok(stat) = fs::read_to_string(e.path().join("stat")) else { continue };
                if let Some(rp) = stat.rfind(')') {
                    let mut it = stat[rp + 1..].split_whitespace();
                    let _state = it.next();
                    if let Some(pp) = it.next().and_then(|s| s.parse().ok()) {
                        ppid.insert(pid, pp);
                    }
                }
            }
        }
        Self { ppid }
    }

    pub fn is_descendant(&self, pid: u32, root: u32) -> bool {
        let mut cur = pid;
        for _ in 0..64 {
            if cur == root {
                return true;
            }
            match self.ppid.get(&cur) {
                Some(&p) if p > 1 => cur = p,
                _ => return false,
            }
        }
        false
    }

    /// root and all its descendants
    pub fn tree(&self, root: u32) -> Vec<u32> {
        let mut out: Vec<u32> = self.ppid.keys().copied().filter(|&p| self.is_descendant(p, root)).collect();
        if !out.contains(&root) {
            out.push(root);
        }
        out
    }
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // signal 0 = existence check; EPERM (1) = it exists but belongs to someone else
        pid != 0 && (unsafe { kill(pid as i32, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1))
    }
}

#[cfg(not(target_os = "linux"))]
pub fn proc_cmdline(pid: u32) -> Vec<String> {
    if !PS.lock().unwrap().filled {
        ps_snapshot();
    }
    PS.lock().unwrap().cmd.get(&pid).cloned().unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn proc_cmdline(pid: u32) -> Vec<String> {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|raw| {
            raw.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).to_string()).collect()
        })
        .unwrap_or_default()
}

pub fn proc_environ(pid: u32) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) {
        for kv in raw.split(|b| *b == 0) {
            let s = String::from_utf8_lossy(kv);
            if let Some((k, v)) = s.split_once('=') {
                m.insert(k.to_string(), v.to_string());
            }
        }
    }
    m
}

pub fn proc_cwd(pid: u32) -> String {
    fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.display().to_string()).unwrap_or_default()
}

fn proc_open_files(pid: u32) -> Vec<String> {
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) else { return vec![] };
    rd.flatten().filter_map(|e| fs::read_link(e.path()).ok()).map(|p| p.display().to_string()).collect()
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// Pull a session uuid out of an open transcript path. Handles
/// `rollout-2026-08-19T12-10-53-<uuid>.jsonl` (codex) and `<uuid>.jsonl` (claude, pi, …).
fn sid_from_path(path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?;
    let stem = file.strip_suffix(".jsonl").or_else(|| file.strip_suffix(".json"))?;
    if stem.len() >= 36 {
        let tail = &stem[stem.len() - 36..];
        if is_uuid(tail) {
            return Some(tail.to_string());
        }
    }
    None
}

// ---------- which agent is this process? ----------

/// Map a process to a known agent kind by argv[0] / argv[1] basename (node shims put
/// the script in argv[1]).
pub fn agent_kind(cmd: &[String]) -> Option<&'static str> {
    const KNOWN: &[(&str, &str)] = &[
        ("claude", "claude"),
        ("codex", "codex"),
        ("gemini", "gemini"),
        ("opencode", "opencode"),
        ("kimi", "kimi"),
        ("pi", "pi"),
        ("aider", "aider"),
        ("goose", "goose"),
        ("amp", "amp"),
        ("cursor-agent", "cursor-agent"),
        ("qwen", "qwen"),
    ];
    for a in cmd.iter().take(2) {
        let base = a.rsplit('/').next().unwrap_or(a);
        for (bin, kind) in KNOWN {
            if base == *bin {
                return Some(kind);
            }
        }
    }
    None
}

// ---------- Claude Code pid files ----------

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ClaudePidFile {
    pub pid: u32,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    /// "interactive" | "background" (Claude Code background jobs)
    #[serde(default)]
    pub kind: Option<String>,
}

pub fn claude_pid_files() -> HashMap<u32, ClaudePidFile> {
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(home().join(".claude/sessions")) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(txt) = fs::read_to_string(&p) else { continue };
        let Ok(f) = serde_json::from_str::<ClaudePidFile>(&txt) else { continue };
        if f.pid != 0 && !f.session_id.is_empty() && pid_alive(f.pid) {
            out.insert(f.pid, f);
        }
    }
    out
}

/// Does a transcript exist for this session id? Used to choose between "new with
/// preassigned id" and "resume". Only meaningful for agents with a known layout;
/// unknown agents return true (trust the stored id).
pub fn transcript_exists(kind: &str, sid: &str) -> bool {
    if sid.is_empty() {
        return false;
    }
    let glob_dirs: Vec<PathBuf> = match kind {
        "claude" => vec![home().join(".claude/projects")],
        "gemini" => vec![home().join(".gemini/tmp")],
        _ => return true,
    };
    let file = format!("{sid}.jsonl");
    glob_dirs.iter().any(|d| {
        fs::read_dir(d).map(|rd| rd.flatten().any(|x| x.path().join(&file).exists())).unwrap_or(false)
            || walk_find(d, sid, 3)
    })
}

fn walk_find(dir: &PathBuf, needle: &str, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    let Ok(rd) = fs::read_dir(dir) else { return false };
    for e in rd.flatten() {
        let p = e.path();
        if p.file_name().and_then(|s| s.to_str()).map(|s| s.contains(needle)).unwrap_or(false) {
            return true;
        }
        if p.is_dir() && walk_find(&p, needle, depth - 1) {
            return true;
        }
    }
    false
}

// ---------- live info for a process tree ----------

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LiveAgent {
    pub agent_pid: u32,
    pub kind: Option<String>,
    pub session_id: Option<String>,
    pub status: Option<String>, // idle | busy (claude only; others use output activity)
    pub title: Option<String>,
    pub cwd: String,
    /// resident memory of the agent's whole process tree (KiB)
    pub rss_kb: u64,
}

/// RSS of a process tree via /proc/<pid>/statm (cheap: one small read per process).
#[cfg(not(target_os = "linux"))]
pub fn tree_rss_kb(root: u32, procs: &ProcTable) -> u64 {
    let c = PS.lock().unwrap();
    procs.tree(root).into_iter().filter_map(|p| c.rss.get(&p)).sum()
}

#[cfg(target_os = "linux")]
pub fn tree_rss_kb(root: u32, procs: &ProcTable) -> u64 {
    procs
        .tree(root)
        .into_iter()
        .filter_map(|p| fs::read_to_string(format!("/proc/{p}/statm")).ok())
        .filter_map(|t| t.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok()))
        .sum::<u64>()
        * 4 // pages -> KiB (4 KiB pages on x86_64/aarch64 Linux)
}

/// Find the agent running somewhere under `root` and what session it is on.
pub fn live_agent_under(root: u32, procs: &ProcTable, claude: &HashMap<u32, ClaudePidFile>) -> Option<LiveAgent> {
    let tree = procs.tree(root);
    // Claude pid files win: authoritative id + status.
    if let Some(f) = claude.values().find(|f| tree.contains(&f.pid)) {
        return Some(LiveAgent {
            agent_pid: f.pid,
            kind: Some("claude".into()),
            session_id: Some(f.session_id.clone()),
            status: f.status.clone(),
            title: f.name.clone(),
            cwd: f.cwd.clone(),
            rss_kb: tree_rss_kb(f.pid, procs),
        });
    }
    // Otherwise: the shallowest known-agent process, then its open transcripts.
    let mut agents: Vec<(u32, &'static str)> =
        tree.iter().filter_map(|&p| agent_kind(&proc_cmdline(p)).map(|k| (p, k))).collect();
    agents.sort_by_key(|(p, _)| tree.iter().filter(|&&q| procs.is_descendant(*p, q)).count());
    let (apid, kind) = *agents.first()?;
    let sid = procs
        .tree(apid)
        .into_iter()
        .flat_map(proc_open_files)
        .find_map(|f| if f.contains("/sessions/") || f.contains("rollout-") { sid_from_path(&f) } else { None });
    Some(LiveAgent {
        agent_pid: apid,
        kind: Some(kind.into()),
        session_id: sid,
        status: None,
        title: None,
        cwd: proc_cwd(apid),
        rss_kb: tree_rss_kb(apid, procs),
    })
}

// ---------- import running agents (e.g. from Terminator) ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Imported {
    pub pid: u32,
    pub kind: String,
    pub session_id: Option<String>,
    pub cwd: String,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub args: Vec<String>,
    pub status: Option<String>,
    pub tmux_session: Option<String>,
    pub host_terminal: Option<String>,
    /// Terminator terminal uuid (matches `uuid` in saved Terminator layouts)
    pub terminator_uuid: Option<String>,
}

/// Flags each profile manages itself; strip them so a relaunch doesn't duplicate them.
fn strip_managed_args(kind: &str, args: &[String]) -> Vec<String> {
    let with_val: &[&str] = match kind {
        "claude" => &["-r", "--resume", "--session-id", "-n", "--name"],
        "pi" => &["--session", "--session-id", "-n", "--name", "--fork"],
        "gemini" => &["-r", "--resume", "--session-id"],
        "opencode" => &["-s", "--session"],
        "kimi" => &["-S", "--session"],
        _ => &[],
    };
    let flags: &[&str] = &["-c", "--continue", "-C", "--last"];
    let mut out = vec![];
    let mut it = args.iter().peekable();
    // codex: drop the `resume <id>` subcommand
    if kind == "codex" && it.peek().map(|s| s.as_str()) == Some("resume") {
        it.next();
        if it.peek().map(|s| !s.starts_with('-')).unwrap_or(false) {
            it.next();
        }
    }
    while let Some(a) = it.next() {
        if with_val.contains(&a.as_str()) {
            it.next();
        } else if flags.contains(&a.as_str()) || with_val.iter().any(|f| a.starts_with(&format!("{f}="))) {
        } else {
            out.push(a.clone());
        }
    }
    out
}

pub fn tmux_pane_pids(socket: &Option<String>) -> HashMap<u32, String> {
    let mut m = HashMap::new();
    if let Ok(o) = std::process::Command::new("tmux")
        .args(crate::pty::tmux_base(socket))
        .args(["list-panes", "-a", "-F", "#{pane_pid}|#{session_name}"])
        .stderr(std::process::Stdio::null())
        .output()
    {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some((p, s)) = l.split_once('|') {
                if let Ok(p) = p.parse() {
                    m.insert(p, s.to_string());
                }
            }
        }
    }
    m
}

pub fn import_running() -> Vec<Imported> {
    let procs = ProcTable::snapshot();
    let claude = claude_pid_files();
    // agents may live on the user's server (adopted) or Tyotor's own
    let mut panes = tmux_pane_pids(&None);
    panes.extend(tmux_pane_pids(&Some("tyotor".into())));
    let mut found: Vec<(u32, &'static str)> = procs
        .ppid
        .keys()
        .filter_map(|&p| agent_kind(&proc_cmdline(p)).map(|k| (p, k)))
        .collect();
    // keep only top-most agent processes (node shim -> native binary counts once)
    let pids: Vec<u32> = found.iter().map(|(p, _)| *p).collect();
    found.retain(|(p, _)| !pids.iter().any(|q| q != p && procs.is_descendant(*p, *q)));

    let mut out: Vec<Imported> = found
        .into_iter()
        .map(|(pid, kind)| {
            let cmd = proc_cmdline(pid);
            let env = proc_environ(pid);
            let live = live_agent_under(pid, &procs, &claude);
            // argv after the agent binary (skip `node /path/bin/x`)
            let skip = cmd.iter().position(|a| agent_kind(std::slice::from_ref(a)).is_some()).map(|i| i + 1).unwrap_or(1);
            let tmux_session = panes.iter().find(|(pp, _)| procs.is_descendant(pid, **pp)).map(|(_, s)| s.clone());
            let host_terminal = if env.contains_key("TERMINATOR_UUID") {
                Some("terminator".into())
            } else {
                env.get("TERM_PROGRAM").cloned()
            };
            Imported {
                pid,
                kind: kind.into(),
                session_id: live.as_ref().and_then(|l| l.session_id.clone()),
                cwd: live.as_ref().map(|l| l.cwd.clone()).filter(|c| !c.is_empty()).unwrap_or_else(|| proc_cwd(pid)),
                title: live.as_ref().and_then(|l| l.title.clone()),
                agent: env.get("PARLEY_AGENT").cloned().filter(|x| !x.is_empty()),
                args: strip_managed_args(kind, cmd.get(skip..).unwrap_or(&[])),
                status: live.and_then(|l| l.status),
                tmux_session,
                host_terminal,
                terminator_uuid: env.get("TERMINATOR_UUID").map(|u| u.trim_start_matches("urn:uuid:").to_string()),
            }
        })
        .collect();
    out.sort_by(|a, b| a.agent.cmp(&b.agent).then(a.pid.cmp(&b.pid)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sid_paths() {
        assert_eq!(
            sid_from_path("/h/.codex/sessions/2026/08/19/rollout-2026-08-19T12-10-53-01a017c9-271a-74f3-97b4-6c428ff82664.jsonl").as_deref(),
            Some("01a017c9-271a-74f3-97b4-6c428ff82664")
        );
        assert_eq!(sid_from_path("/x/c64be5e1-a483-4143-8b8d-f213c8c0c0ad.jsonl").as_deref(), Some("c64be5e1-a483-4143-8b8d-f213c8c0c0ad"));
        assert_eq!(sid_from_path("/x/notes.jsonl"), None);
    }
    #[test]
    fn kinds() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(agent_kind(&v(&["node", "/home/u/.nvm/bin/codex", "resume"])), Some("codex"));
        assert_eq!(agent_kind(&v(&["claude", "--dangerously-skip-permissions"])), Some("claude"));
        assert_eq!(agent_kind(&v(&["bash", "-l"])), None);
    }
    #[test]
    fn strip() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(strip_managed_args("claude", &v(&["--dangerously-skip-permissions", "--resume", "abc", "-n", "x"])), v(&["--dangerously-skip-permissions"]));
        assert_eq!(strip_managed_args("codex", &v(&["resume", "abc", "--yolo"])), v(&["--yolo"]));
    }
}

/// Live agents keyed by the `TYOTOR_SESSION` env we inject — works for both backends
/// (direct pty and tmux), so the headless console sees GUI-owned agents too.
pub fn by_tyotor_id() -> HashMap<String, LiveAgent> {
    let procs = ProcTable::snapshot();
    let claude = claude_pid_files();
    let mut out = HashMap::new();
    let agents: Vec<u32> = procs.ppid.keys().copied().filter(|&p| agent_kind(&proc_cmdline(p)).is_some()).collect();
    for &pid in &agents {
        // top-most agent process only
        if agents.iter().any(|&q| q != pid && procs.is_descendant(pid, q)) {
            continue;
        }
        let Some(id) = proc_environ(pid).remove("TYOTOR_SESSION") else { continue };
        if let Some(l) = live_agent_under(pid, &procs, &claude) {
            out.insert(id, l);
        }
    }
    out
}
