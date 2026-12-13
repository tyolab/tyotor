//! PTYs (portable-pty, from WezTerm) + agent command construction + tmux backend.

use parking_lot::Mutex;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tauri::{ipc::Channel, AppHandle, Emitter};

use crate::discover;

pub struct Pty {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    pub pid: Option<u32>,
    pub tmux: Option<String>,
    gen: u64,
}

#[derive(Default)]
pub struct PtyManager {
    pub ptys: Mutex<HashMap<String, Pty>>,
    gen: Mutex<u64>,
}

/// How to launch / resume one kind of agent. Pure data so users can add their own
/// in settings. Placeholders: {sid} {name} {agent} {cwd}.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Profile {
    pub id: String,
    pub command: String,
    pub args: Vec<String>,
    /// Args for a brand new session. If it contains {sid} we preassign a uuid.
    pub new_args: Vec<String>,
    /// Args to resume a known session id.
    pub resume_args: Vec<String>,
    /// Fallback when the id is unknown but the agent ran before (cwd-scoped "continue").
    pub resume_last_args: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default = "yes")]
    pub keep_shell: bool,
    /// "tmux" | "pty"
    #[serde(default = "default_backend")]
    pub backend: String,
    /// optional `tmux -L <socket>`; empty = the user's default server (attachable via ssh)
    #[serde(default)]
    pub tmux_socket: Option<String>,
}
fn yes() -> bool {
    true
}
fn default_backend() -> String {
    "pty".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnReq {
    pub id: String,
    /// "agent" (uses profile) | "shell" | "attach" (attach an existing tmux session)
    pub kind: String,
    #[serde(default)]
    pub profile: Option<Profile>,
    pub name: String,
    #[serde(default)]
    pub agent: Option<String>,
    pub cwd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub launched_before: bool,
    #[serde(default)]
    pub fresh: bool,
    #[serde(default)]
    pub startup: Option<String>,
    #[serde(default)]
    pub tmux_name: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnRes {
    pub pid: Option<u32>,
    pub session_id: Option<String>,
    /// resume | resume-last | new | shell | attach | reattach
    pub mode: String,
    pub command: String,
    pub tmux_name: Option<String>,
}

pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn expand_home(p: &str) -> String {
    match (p.strip_prefix('~'), dirs::home_dir()) {
        (Some(rest), Some(h)) => format!("{}{}", h.display(), rest),
        _ => p.to_string(),
    }
}

/// tmux session names may not contain '.' or ':'.
pub fn tmux_safe(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || "-_#@+=".contains(c) { c } else { '_' }).collect()
}

fn tmux_cmd(socket: &Option<String>) -> Command {
    let mut c = Command::new("tmux");
    if let Some(s) = socket.as_ref().filter(|s| !s.is_empty()) {
        c.args(["-L", s]);
    }
    c.stderr(Stdio::null());
    c
}

pub fn tmux_has(socket: &Option<String>, name: &str) -> bool {
    tmux_cmd(socket).args(["has-session", "-t", &format!("={name}")]).status().map(|s| s.success()).unwrap_or(false)
}

/// Decide new / resume / resume-last and render the agent command line.
pub fn build_agent_line(req: &SpawnReq, p: &Profile) -> (String, Option<String>, String) {
    let known = req.session_id.clone().filter(|s| !s.is_empty() && !req.fresh);
    let preassign = p.new_args.iter().any(|a| a.contains("{sid}"));
    let (tmpl, sid, mode): (&Vec<String>, Option<String>, &str) = match known {
        // A preassigned id whose transcript was never written: start it again under the same id.
        Some(id) if preassign && !discover::transcript_exists(&p.id, &id) => (&p.new_args, Some(id), "new"),
        Some(id) if !p.resume_args.is_empty() => (&p.resume_args, Some(id), "resume"),
        _ if !req.fresh && req.launched_before && !p.resume_last_args.is_empty() => (&p.resume_last_args, None, "resume-last"),
        _ => (&p.new_args, preassign.then(|| uuid::Uuid::new_v4().to_string()), "new"),
    };
    let agent = req.agent.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| req.name.clone());
    let sub = |a: &str| {
        a.replace("{sid}", sid.as_deref().unwrap_or(""))
            .replace("{name}", &req.name)
            .replace("{agent}", &agent)
            .replace("{cwd}", &req.cwd)
    };
    let mut parts = vec![sh_quote(&p.command)];
    // resume templates may be subcommands (`codex resume {sid}`) so they go first
    for a in tmpl.iter().map(|a| sub(a)) {
        parts.push(sh_quote(&a));
    }
    for a in p.args.iter().chain(req.args.iter()) {
        let q = sh_quote(a);
        if !parts.contains(&q) {
            parts.push(q);
        }
    }
    (parts.join(" "), sid, mode.into())
}

#[tauri::command]
pub fn pty_spawn(
    app: AppHandle,
    mgr: tauri::State<'_, Arc<PtyManager>>,
    req: SpawnReq,
    settings: Settings,
    on_data: Channel<String>,
) -> Result<SpawnRes, String> {
    if let Some(mut old) = mgr.ptys.lock().remove(&req.id) {
        let _ = old.child.kill();
    }
    let shell = settings
        .shell
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("SHELL").ok())
        .unwrap_or_else(|| "/bin/bash".into());
    let cwd = {
        let c = expand_home(&req.cwd);
        if std::path::Path::new(&c).is_dir() { c } else { dirs::home_dir().unwrap_or_default().display().to_string() }
    };

    let (line, mut sid, mut mode) = match (req.kind.as_str(), &req.profile) {
        ("agent", Some(p)) => build_agent_line(&req, p),
        ("attach", _) => (String::new(), req.session_id.clone(), "attach".into()),
        _ => (req.startup.clone().unwrap_or_default(), None, "shell".into()),
    };
    // -i so ~/.bashrc runs (nvm etc. put agent CLIs on PATH there).
    let inner = match (line.is_empty(), settings.keep_shell) {
        (true, _) => None,
        (false, true) => Some(format!("{line}; exec {} -l", sh_quote(&shell))),
        (false, false) => Some(line.clone()),
    };

    let agent = req.agent.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| req.name.clone());
    let mut env: Vec<(String, String)> = vec![
        ("TERM".into(), "xterm-256color".into()),
        ("COLORTERM".into(), "truecolor".into()),
        ("AGENTDECK_SESSION".into(), req.id.clone()),
        ("AGENTDECK_NAME".into(), req.name.clone()),
        ("PARLEY_AGENT".into(), agent),
    ];
    env.extend(req.env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let use_tmux = settings.backend == "tmux" || req.kind == "attach";
    let mut tmux_name = None;
    let mut cmd;
    if use_tmux {
        let tname = if req.kind == "attach" {
            req.tmux_name.clone().ok_or("attach needs tmuxName")?
        } else {
            req.tmux_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| tmux_safe(&format!("ad-{}", req.name)))
        };
        let exists = tmux_has(&settings.tmux_socket, &tname);
        if exists && req.kind != "attach" {
            // Agent survived (AgentDeck restart / crash): just reattach, keep its sid.
            mode = "reattach".into();
            sid = req.session_id.clone();
        }
        cmd = CommandBuilder::new("tmux");
        if let Some(s) = settings.tmux_socket.as_ref().filter(|s| !s.is_empty()) {
            cmd.args(["-L", s]);
        }
        if exists || req.kind == "attach" {
            cmd.args(["attach-session", "-t", &format!("={tname}")]);
        } else {
            cmd.args(["new-session", "-s", &tname, "-c", &cwd]);
            for (k, v) in &env {
                cmd.args(["-e", &format!("{k}={v}")]);
            }
            cmd.arg(match &inner {
                Some(i) => format!("{} -lic {}", sh_quote(&shell), sh_quote(i)),
                None => format!("{} -l", sh_quote(&shell)),
            });
            // Let xterm.js own the chrome; tmux just keeps the process alive.
            for opt in [["status", "off"], ["mouse", "on"], ["history-limit", "5000"]] {
                cmd.args([";", "set-option", "-t", &tname, opt[0], opt[1]]);
            }
            cmd.args([";", "set-option", "-t", &tname, "@agentdeck_id", &req.id]);
        }
        tmux_name = Some(tname);
    } else {
        cmd = CommandBuilder::new(&shell);
        match &inner {
            Some(i) => cmd.args(["-lic", i]),
            None => cmd.arg("-l"),
        }
    }
    cmd.cwd(&cwd);
    for (k, v) in &env {
        cmd.env(k, v);
    }
    for k in ["TERMINATOR_UUID", "TERMINATOR_DBUS_NAME", "TERMINATOR_DBUS_PATH", "TMUX", "TMUX_PANE"] {
        cmd.env_remove(k);
    }

    let pty = native_pty_system()
        .openpty(PtySize { rows: req.rows.max(2), cols: req.cols.max(2), pixel_width: 0, pixel_height: 0 })
        .map_err(|e| e.to_string())?;
    let child = pty.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pty.slave);
    let pid = child.process_id();
    let mut reader = pty.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pty.master.take_writer().map_err(|e| e.to_string())?;
    let gen = {
        let mut g = mgr.gen.lock();
        *g += 1;
        *g
    };
    mgr.ptys.lock().insert(req.id.clone(), Pty { master: pty.master, writer, child, pid, tmux: tmux_name.clone(), gen });

    let id = req.id.clone();
    let mgr2 = mgr.inner().clone();
    // one small-stack reader thread per pane (default 8 MiB stacks add up over 40 panes)
    let _ = std::thread::Builder::new().name(format!("pty-{}", req.id)).stack_size(256 * 1024).spawn(move || {
        let mut buf = [0u8; 16384];
        let mut pending: Vec<u8> = vec![];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    let cut = match std::str::from_utf8(&pending) {
                        Ok(_) => pending.len(),
                        Err(e) if e.error_len().is_none() => e.valid_up_to(),
                        Err(_) => pending.len(),
                    };
                    let s = String::from_utf8_lossy(&pending[..cut]).to_string();
                    pending.drain(..cut);
                    if on_data.send(s).is_err() {
                        break;
                    }
                }
            }
        }
        let mut map = mgr2.ptys.lock();
        let code = match map.get(&id) {
            Some(p) if p.gen == gen => map.remove(&id).and_then(|mut p| p.child.wait().ok()).map(|s| s.exit_code()),
            _ => return, // replaced by a respawn or killed on purpose
        };
        drop(map);
        let _ = app.emit("pty-exit", serde_json::json!({ "id": id, "code": code }));
    });

    Ok(SpawnRes { pid, session_id: sid, mode, command: inner.unwrap_or_default(), tmux_name })
}

#[tauri::command]
pub fn pty_write(mgr: tauri::State<'_, Arc<PtyManager>>, id: String, data: String) -> Result<(), String> {
    let mut map = mgr.ptys.lock();
    let p = map.get_mut(&id).ok_or("session not running")?;
    p.writer.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    p.writer.flush().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn pty_resize(mgr: tauri::State<'_, Arc<PtyManager>>, id: String, cols: u16, rows: u16) -> Result<(), String> {
    let map = mgr.ptys.lock();
    let p = map.get(&id).ok_or("session not running")?;
    p.master.resize(PtySize { rows: rows.max(2), cols: cols.max(2), pixel_width: 0, pixel_height: 0 }).map_err(|e| e.to_string())
}

/// Close the view. With `terminate`, also kill the tmux session (i.e. the agent).
#[tauri::command]
pub fn pty_kill(
    mgr: tauri::State<'_, Arc<PtyManager>>,
    id: String,
    terminate: bool,
    tmux_name: Option<String>,
    tmux_socket: Option<String>,
) -> Result<(), String> {
    if let Some(mut p) = mgr.ptys.lock().remove(&id) {
        let _ = p.child.kill();
    }
    if terminate {
        if let Some(t) = tmux_name {
            let _ = tmux_cmd(&tmux_socket).args(["kill-session", "-t", &format!("={t}")]).status();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn tmux_rename(old: String, new: String, tmux_socket: Option<String>) -> Result<String, String> {
    let new = tmux_safe(&new);
    if tmux_has(&tmux_socket, &old) {
        tmux_cmd(&tmux_socket).args(["rename-session", "-t", &format!("={old}"), &new]).status().map_err(|e| e.to_string())?;
    }
    Ok(new)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxSession {
    name: String,
    windows: u32,
    attached: bool,
    cwd: String,
    agentdeck_id: Option<String>,
}

#[tauri::command]
pub fn tmux_list(tmux_socket: Option<String>) -> Vec<TmuxSession> {
    let Ok(o) = tmux_cmd(&tmux_socket)
        .args(["list-sessions", "-F", "#{session_name}|#{session_windows}|#{session_attached}|#{pane_current_path}|#{@agentdeck_id}"])
        .output()
    else {
        return vec![];
    };
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('|').collect();
            (f.len() >= 5).then(|| TmuxSession {
                name: f[0].into(),
                windows: f[1].parse().unwrap_or(1),
                attached: f[2] != "0",
                cwd: f[3].into(),
                agentdeck_id: Some(f[4].to_string()).filter(|s| !s.is_empty()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }
    fn req(sid: Option<&str>, before: bool) -> SpawnReq {
        SpawnReq {
            id: "s1".into(), kind: "agent".into(), profile: None, name: "trader asx".into(), agent: Some("work3-agent-asx#1".into()),
            cwd: "/tmp".into(), args: v(&["--dangerously-skip-permissions"]), session_id: sid.map(Into::into), launched_before: before,
            fresh: false, startup: None, tmux_name: None, env: Default::default(), cols: 80, rows: 24,
        }
    }
    fn claude() -> Profile {
        Profile { id: "claude".into(), command: "claude".into(), args: vec![],
            new_args: v(&["--session-id", "{sid}", "-n", "{name}"]), resume_args: v(&["--resume", "{sid}", "-n", "{name}"]),
            resume_last_args: v(&["--continue"]) }
    }
    fn codex() -> Profile {
        Profile { id: "codex".into(), command: "codex".into(), args: vec![], new_args: vec![],
            resume_args: v(&["resume", "{sid}"]), resume_last_args: v(&["resume", "--last"]) }
    }

    #[test]
    fn claude_new_preassigns_id() {
        let (line, sid, mode) = build_agent_line(&req(None, false), &claude());
        let sid = sid.unwrap();
        assert_eq!(mode, "new");
        assert_eq!(line, format!("claude --session-id {sid} -n 'trader asx' --dangerously-skip-permissions"));
    }
    #[test]
    fn claude_unknown_transcript_restarts_same_id() {
        let (_, sid, mode) = build_agent_line(&req(Some("00000000-0000-0000-0000-000000000000"), true), &claude());
        assert_eq!((mode.as_str(), sid.as_deref()), ("new", Some("00000000-0000-0000-0000-000000000000")));
    }
    #[test]
    fn codex_resume_and_last() {
        let (line, _, mode) = build_agent_line(&req(Some("abc"), true), &codex());
        assert_eq!((mode.as_str(), line.as_str()), ("resume", "codex resume abc --dangerously-skip-permissions"));
        let (line, sid, mode) = build_agent_line(&req(None, true), &codex());
        assert_eq!((mode.as_str(), line.as_str(), sid), ("resume-last", "codex resume --last --dangerously-skip-permissions", None));
        let (line, _, mode) = build_agent_line(&req(None, false), &codex());
        assert_eq!((mode.as_str(), line.as_str()), ("new", "codex --dangerously-skip-permissions"));
    }
    #[test]
    fn tmux_names() {
        assert_eq!(tmux_safe("ad-work3-agent.asx:1"), "ad-work3-agent_asx_1");
    }
}
