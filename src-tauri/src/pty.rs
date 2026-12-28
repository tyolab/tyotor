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

/// Where a pane's output goes. Windows come and go (pop-out / close), so the channel is
/// swappable; while no window owns the pane, output is kept in a bounded buffer and
/// flushed to the next owner (no restart, no lost screen).
pub struct Sink {
    chan: Option<Channel<String>>,
    buf: String,
}
const SINK_CAP: usize = 256 * 1024;

impl Sink {
    fn push(&mut self, s: String) {
        if let Some(c) = &self.chan {
            if c.send(s.clone()).is_ok() {
                return;
            }
            self.chan = None; // owner window went away
        }
        self.buf.push_str(&s);
        if self.buf.len() > SINK_CAP {
            let mut cut = self.buf.len() - SINK_CAP;
            while !self.buf.is_char_boundary(cut) {
                cut += 1;
            }
            self.buf.drain(..cut);
        }
    }
}

pub struct Pty {
    sink: Arc<Mutex<Sink>>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    pub pid: Option<u32>,
    pub tmux: Option<String>,
    pub tmux_socket: Option<String>,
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
    /// Args to branch a new conversation off an existing one: {fork} = the source id,
    /// {sid} (optional) = the preassigned id of the branch.
    pub fork_args: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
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
    /// Parley gateway / box token; empty = ~/.config/parley/hook.env
    #[serde(default)]
    pub parley_gw: Option<String>,
    #[serde(default)]
    pub parley_token: Option<String>,
    /// claim identities from Parley before starting agents (off until the user opts in)
    #[serde(default)]
    pub parley_checkin: bool,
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
    /// stable Parley identity to claim (default: the handle without its #N badge)
    #[serde(default)]
    pub real_id: Option<String>,
    /// role brief, mirrored to Parley as job_description
    #[serde(default)]
    pub job: Option<String>,
    /// previous handle after a rename: sent once so the new identity inherits its rooms
    #[serde(default)]
    pub legacy_handle: Option<String>,
    pub cwd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// conversation this one branches from; used until the branch has a transcript of its own
    #[serde(default)]
    pub fork_of: Option<String>,
    #[serde(default)]
    pub launched_before: bool,
    #[serde(default)]
    pub fresh: bool,
    #[serde(default)]
    pub startup: Option<String>,
    #[serde(default)]
    pub tmux_name: Option<String>,
    /// a tmux session on another box, shown over ssh (nothing of it runs here)
    #[serde(default)]
    pub remote: Option<crate::remote::Remote>,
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
    /// Parley check-in result (agents only, when Parley is configured and a process was started)
    pub identity: Option<crate::parley::Identity>,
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

/// Session names usable everywhere: tmux forbids '.' and ':', and Reach Sessions accepts
/// `^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$` — so: ASCII alnum, '_' and '-', alnum first, <= 64.
pub fn tmux_safe(s: &str) -> String {
    let mut out: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if !out.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false) {
        out.insert(0, 'a');
    }
    out.truncate(64);
    out
}

/// Tyotor's own tmux config, used when running on a dedicated socket (the default).
/// Isolated from ~/.tmux.conf so the user's prefix/bindings can't swallow agent keys
/// (e.g. Claude Code's Ctrl+B) and so we get the terminal features agent TUIs need.
const TMUX_CONF: &str = r#"# generated by Tyotor — overwritten on start; put your own lines in tmux.local.conf
set -g prefix None
unbind C-b
# Remote control: F12 or Alt+0 jumps to the `supervisor` console; pressed in the
# console itself it detaches. The Tyotor GUI never sends these keys.
bind -n F12 if-shell -F '#{==:#{session_name},supervisor}' 'detach-client' 'switch-client -t =supervisor'
bind -n M-0 if-shell -F '#{==:#{session_name},supervisor}' 'detach-client' 'switch-client -t =supervisor'
# typeable fallback for phone keyboards (Ctrl is on every mobile key bar): Ctrl+] = back to console
bind -n C-] switch-client -t =supervisor
# size windows to whichever client (desk or phone) was used last
set -g window-size latest
set -g status off
set -g mouse on
set -g history-limit 5000
set -s escape-time 0
set -g focus-events on
set -g set-clipboard on
set -g allow-passthrough on
set -s extended-keys on
set -g default-terminal "tmux-256color"
set -as terminal-features ",xterm-256color:RGB:extkeys:hyperlinks:clipboard:sync:focus:strikethrough:usstyle:sixel"
set -g aggressive-resize on
# right-click goes to the app (Claude Code uses it) instead of tmux's own popup menu;
# mouse selections copy to the system clipboard via OSC 52 (set-clipboard on)
unbind -n MouseDown3Pane
bind -n MouseDown3Pane if-shell -F '#{||:#{mouse_any_flag},#{pane_in_mode}}' 'select-pane -t= ; send-keys -M' 'select-pane -t='
unbind -n M-MouseDown3Pane
set -g exit-empty off
source-file -q ~/.config/tyotor/tmux.local.conf
"#;

pub fn tmux_conf_path() -> std::path::PathBuf {
    dirs::config_dir().unwrap_or_default().join("tyotor").join("tmux.conf")
}

/// argv prefix for every tmux call: `-L <socket> -f <conf>` for a dedicated server,
/// nothing for the user's default server.
pub fn tmux_base(socket: &Option<String>) -> Vec<String> {
    match socket.as_ref().filter(|s| !s.is_empty()) {
        Some(s) => {
            let conf = tmux_conf_path();
            if std::fs::read_to_string(&conf).ok().as_deref() != Some(TMUX_CONF) {
                if let Some(d) = conf.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = std::fs::write(&conf, TMUX_CONF);
                // a running server keeps its old settings: reload so changes apply now
                let _ = Command::new("tmux").args(["-L", s, "source-file", &conf.display().to_string()]).stderr(Stdio::null()).status();
            }
            vec!["-L".into(), s.clone(), "-f".into(), conf.display().to_string()]
        }
        None => vec![],
    }
}

pub fn tmux_cmd(socket: &Option<String>) -> Command {
    let mut c = Command::new("tmux");
    c.args(tmux_base(socket));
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
    let fork = req.fork_of.clone().filter(|f| !f.is_empty() && !req.fresh && !p.fork_args.is_empty());
    let fork_pre = p.fork_args.iter().any(|a| a.contains("{sid}"));
    let (tmpl, sid, mode): (&Vec<String>, Option<String>, &str) = match known {
        // a branch that never got a transcript of its own: fork again (under the same id if it has one)
        Some(id) if fork.is_some() && fork_pre && !discover::transcript_exists(&p.id, &id) => (&p.fork_args, Some(id), "fork"),
        None if fork.is_some() && !req.launched_before => (&p.fork_args, fork_pre.then(|| uuid::Uuid::new_v4().to_string()), "fork"),
        // A preassigned id whose transcript was never written: start it again under the same id.
        Some(id) if preassign && !discover::transcript_exists(&p.id, &id) => (&p.new_args, Some(id), "new"),
        Some(id) if !p.resume_args.is_empty() => (&p.resume_args, Some(id), "resume"),
        _ if !req.fresh && req.launched_before && !p.resume_last_args.is_empty() => (&p.resume_last_args, None, "resume-last"),
        _ => (&p.new_args, preassign.then(|| uuid::Uuid::new_v4().to_string()), "new"),
    };
    let agent = req.agent.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| req.name.clone());
    let sub = |a: &str| {
        a.replace("{sid}", sid.as_deref().unwrap_or(""))
            .replace("{fork}", req.fork_of.as_deref().unwrap_or(""))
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

/// Everything needed to run a session, independent of who runs it (GUI pty, GUI+tmux,
/// or the headless `tyotor restore` / console).
pub struct Plan {
    pub cwd: String,
    pub shell: String,
    /// shell line to run (None = interactive login shell)
    pub inner: Option<String>,
    pub sid: Option<String>,
    pub mode: String,
    pub env: Vec<(String, String)>,
    pub tmux_name: Option<String>,
}

pub fn own_socket(settings: &Settings) -> bool {
    settings.tmux_socket.as_ref().map(|s| !s.is_empty()).unwrap_or(false)
}

pub fn default_tmux_name(name: &str, settings: &Settings) -> String {
    // own socket: the session is simply the agent's name (`tmux -L tyotor ls` reads like the roster)
    tmux_safe(&if own_socket(settings) { name.to_string() } else { format!("ty-{name}") })
}

pub fn plan(req: &SpawnReq, settings: &Settings, use_tmux: bool) -> Result<Plan, String> {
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
    let tmux_name = if req.kind == "attach" {
        Some(req.tmux_name.clone().ok_or("attach needs tmuxName")?)
    } else if use_tmux {
        Some(req.tmux_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| default_tmux_name(&req.name, settings)))
    } else {
        None
    };
    // A live tmux session means the agent survived (GUI restart, headless restore): reattach.
    if let Some(t) = &tmux_name {
        if req.kind == "attach" || tmux_has(&settings.tmux_socket, t) {
            let mode = if req.kind == "attach" { "attach" } else { "reattach" };
            return Ok(Plan { cwd, shell, inner: None, sid: req.session_id.clone(), mode: mode.into(), env: vec![], tmux_name });
        }
    }
    let (line, sid, mode) = match (req.kind.as_str(), &req.profile) {
        ("agent", Some(p)) => build_agent_line(req, p),
        _ => (req.startup.clone().unwrap_or_default(), None, "shell".into()),
    };
    // Never open one conversation twice (e.g. still running in Terminator): two writers corrupt it.
    if let Some(id) = sid.as_ref().filter(|_| mode.starts_with("resume")) {
        if let Some(f) = discover::claude_pid_files().into_values().find(|f| &f.session_id == id) {
            return Err(format!(
                "conversation {} is already open in another process (pid {}, {}). Close it there first (e.g. its Terminator tab), then start again.",
                &id[..8.min(id.len())], f.pid, f.cwd
            ));
        }
    }
    // -i so ~/.bashrc runs (nvm etc. put agent CLIs on PATH there).
    // Plain bash shells get OSC 133 prompt marks via our rcfile (sources ~/.bashrc first).
    let bash_int = shell.ends_with("/bash") || shell == "bash";
    let inner = match (line.is_empty(), settings.keep_shell) {
        (true, _) if bash_int && req.kind == "shell" => {
            Some(format!("exec {} --rcfile {} -i", sh_quote(&shell), sh_quote(&crate::extras::bash_rcfile().display().to_string())))
        }
        (true, _) => None,
        (false, true) => Some(format!("{line}; exec {} -l", sh_quote(&shell))),
        (false, false) => Some(line.clone()),
    };
    let agent = req.agent.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| req.name.clone());
    let mut env: Vec<(String, String)> = vec![
        ("TERM".into(), "xterm-256color".into()),
        ("COLORTERM".into(), "truecolor".into()),
        ("TYOTOR_SESSION".into(), req.id.clone()),
        ("TYOTOR_NAME".into(), req.name.clone()),
        ("PARLEY_AGENT".into(), agent),
    ];
    env.extend(req.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    Ok(Plan { cwd, shell, inner, sid, mode, env, tmux_name })
}

/// Parley identity for a planned launch. A new process claims its real_id first and runs
/// under the handle Parley returns; an agent that is already running (reattach) keeps its
/// handle and only has its lease kept alive. On failure the stored handle stays in the
/// plan and the caller flags the pane "identity unverified".
pub fn identify(req: &SpawnReq, settings: &Settings, plan: &mut Plan) -> Option<crate::parley::Identity> {
    use crate::parley;
    if !settings.parley_checkin || req.kind != "agent" || !parley::configured(&settings.parley_gw, &settings.parley_token) {
        return None;
    }
    let wanted = req.agent.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| req.name.clone());
    let real = req.real_id.clone().filter(|r| !r.is_empty()).unwrap_or_else(|| parley::strip_badge(&wanted).to_string());
    if plan.mode == "reattach" || plan.mode == "attach" {
        parley::track(&req.id, &real, &req.name, req.job.as_deref(), &settings.parley_gw, &settings.parley_token);
        return None;
    }
    let id = parley::checkin(&parley::Claim {
        pane_id: &req.id,
        real_id: &real,
        name: &req.name,
        job: req.job.as_deref(),
        legacy_handle: req.legacy_handle.as_deref(),
        gw: &settings.parley_gw,
        token: &settings.parley_token,
    });
    if let Some(h) = &id.handle {
        for (k, v) in plan.env.iter_mut() {
            if k == "PARLEY_AGENT" {
                *v = h.clone();
            }
        }
    }
    Some(id)
}

/// Start the plan as a *detached* tmux session (no client). Used by the GUI before it
/// attaches, and by headless restore / the console.
pub fn tmux_create(plan: &Plan, settings: &Settings, id: &str, cols: u16, rows: u16) -> Result<(), String> {
    let t = plan.tmux_name.as_ref().ok_or("no tmux name")?;
    let mut c = Command::new("tmux");
    c.args(tmux_base(&settings.tmux_socket));
    c.args(["new-session", "-d", "-s", t, "-c", &plan.cwd, "-x", &cols.max(20).to_string(), "-y", &rows.max(5).to_string()]);
    for (k, v) in &plan.env {
        c.args(["-e", &format!("{k}={v}")]);
    }
    c.arg(match &plan.inner {
        Some(i) => format!("{} -lic {}", sh_quote(&plan.shell), sh_quote(i)),
        None => format!("{} -l", sh_quote(&plan.shell)),
    });
    if !own_socket(settings) {
        // the user's server doesn't load our conf: set the essentials per session
        for opt in [["status", "off"], ["mouse", "on"], ["history-limit", "5000"]] {
            c.args([";", "set-option", "-t", t, opt[0], opt[1]]);
        }
    }
    c.args([";", "set-option", "-t", t, "@tyotor_id", id]);
    // friendly labels for other tools (e.g. Reach): #{@tyotor_name} / #{@tyotor_agent}
    for (k, v) in &plan.env {
        if k == "TYOTOR_NAME" || k == "PARLEY_AGENT" {
            let opt = if k == "TYOTOR_NAME" { "@tyotor_name" } else { "@tyotor_agent" };
            c.args([";", "set-option", "-t", t, opt, v]);
        }
    }
    for k in ["TERMINATOR_UUID", "TERMINATOR_DBUS_NAME", "TERMINATOR_DBUS_PATH", "TMUX", "TMUX_PANE"] {
        c.env_remove(k);
    }
    let out = c.stderr(Stdio::piped()).output().map_err(|e| format!("tmux: {e}"))?;
    if !out.status.success() {
        return Err(format!("tmux new-session failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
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
    let use_tmux = settings.backend == "tmux" || req.kind == "attach";
    let mut p = match &req.remote {
        // remote pane: no local tmux, no local process besides ssh
        Some(_) => Plan {
            cwd: dirs::home_dir().unwrap_or_default().display().to_string(),
            shell: String::new(),
            inner: None,
            sid: None,
            mode: "remote".into(),
            env: vec![],
            tmux_name: None,
        },
        None => plan(&req, &settings, use_tmux)?,
    };
    let identity = if req.remote.is_some() { None } else { identify(&req, &settings, &mut p) };
    let mut cmd;
    if let Some(r) = &req.remote {
        let (prog, args) = crate::remote::attach_cmd(r)?;
        cmd = CommandBuilder::new(prog);
        cmd.args(args);
    } else if let Some(t) = &p.tmux_name {
        if p.mode != "reattach" && p.mode != "attach" {
            tmux_create(&p, &settings, &req.id, req.cols, req.rows)?;
        }
        cmd = CommandBuilder::new("tmux");
        cmd.args(tmux_base(&settings.tmux_socket));
        cmd.args(["attach-session", "-t", &format!("={t}")]);
    } else {
        cmd = CommandBuilder::new(&p.shell);
        match &p.inner {
            Some(i) => cmd.args(["-lic", i]),
            None => cmd.arg("-l"),
        }
        for (k, v) in &p.env {
            cmd.env(k, v);
        }
    }
    cmd.cwd(&p.cwd);
    cmd.env("TERM", "xterm-256color");
    for k in ["TERMINATOR_UUID", "TERMINATOR_DBUS_NAME", "TERMINATOR_DBUS_PATH", "TMUX", "TMUX_PANE"] {
        cmd.env_remove(k);
    }
    let (sid, mode, tmux_name, inner) = (p.sid.clone(), p.mode.clone(), p.tmux_name.clone(), p.inner.clone());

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
    let sink = Arc::new(Mutex::new(Sink { chan: Some(on_data), buf: String::new() }));
    let sink2 = sink.clone();
    mgr.ptys.lock().insert(req.id.clone(), Pty { sink, master: pty.master, writer, child, pid, tmux: tmux_name.clone(), tmux_socket: settings.tmux_socket.clone().filter(|s| !s.is_empty()), gen });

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
                    sink2.lock().push(s);
                }
            }
        }
        let mut map = mgr2.ptys.lock();
        let code = match map.get(&id) {
            Some(p) if p.gen == gen => map.remove(&id).and_then(|mut p| p.child.wait().ok()).map(|s| s.exit_code()),
            _ => return, // replaced by a respawn or killed on purpose
        };
        drop(map);
        crate::parley::release(&id);
        let _ = app.emit("pty-exit", serde_json::json!({ "id": id, "code": code }));
    });

    Ok(SpawnRes { pid, session_id: sid, mode, command: inner.unwrap_or_default(), tmux_name, identity })
}

#[tauri::command]
pub fn pty_write(mgr: tauri::State<'_, Arc<PtyManager>>, id: String, data: String) -> Result<(), String> {
    let mut map = mgr.ptys.lock();
    let p = map.get_mut(&id).ok_or("session not running")?;
    p.writer.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    p.writer.flush().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn pty_resize(mgr: tauri::State<'_, Arc<PtyManager>>, id: String, cols: u16, rows: u16, px_w: Option<u16>, px_h: Option<u16>) -> Result<(), String> {
    let map = mgr.ptys.lock();
    let p = map.get(&id).ok_or("session not running")?;
    // the pixel size lets tmux and the apps scale inline images (Sixel) to the real cell size
    p.master
        .resize(PtySize { rows: rows.max(2), cols: cols.max(2), pixel_width: px_w.unwrap_or(0), pixel_height: px_h.unwrap_or(0) })
        .map_err(|e| e.to_string())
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
    let mut direct = false; // no tmux: killing the pty child kills the agent itself
    if let Some(mut p) = mgr.ptys.lock().remove(&id) {
        direct = p.tmux.is_none();
        let _ = p.child.kill();
    }
    if terminate || direct {
        crate::parley::release(&id);
    }
    if terminate {
        if let Some(t) = tmux_name {
            let _ = tmux_cmd(&tmux_socket).args(["kill-session", "-t", &format!("={t}")]).status();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- Reach Sessions labels
//
// Reach reads three generic tmux user options (it knows nothing about Tyotor):
//   @reach_label     what to show
//   @reach_path      "Workspace/Project/Group" (<= 4 segments, no '/', <= 64 chars each)
//   @reach_activity  unix seconds of the last real activity (busy/idle change, not repaints)
// and @reach_pin on the console sessions.

/// Segments -> a valid @reach_path (empty segments dropped).
pub fn reach_path<S: AsRef<str>>(segs: &[S]) -> String {
    segs.iter()
        .map(|s| s.as_ref().replace('/', "-").trim().chars().take(64).collect::<String>().trim().to_string())
        .filter(|s| !s.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ReachOpt {
    pub tmux_name: String,
    pub label: Option<String>,
    pub path: Option<Vec<String>>,
    pub activity: Option<u64>,
}

/// Set the options on every listed session that exists, in ONE tmux process.
pub fn reach_set(socket: &Option<String>, items: &[ReachOpt]) {
    let live: std::collections::HashSet<String> = tmux_cmd(socket)
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(String::from).collect())
        .unwrap_or_default();
    let mut c = tmux_cmd(socket);
    let mut n = 0;
    for it in items.iter().filter(|it| live.contains(&it.tmux_name)) {
        let t = format!("={}:", it.tmux_name);
        let mut set = |k: &str, v: String| {
            if n > 0 {
                c.arg(";");
            }
            c.args(["set-option", "-t", &t, k, &v]);
            n += 1;
        };
        if let Some(l) = &it.label {
            set("@reach_label", l.clone());
        }
        if let Some(p) = &it.path {
            set("@reach_path", reach_path(p));
        }
        if let Some(a) = it.activity {
            set("@reach_activity", a.to_string());
        }
    }
    if n > 0 {
        let _ = c.status();
    }
}

#[tauri::command]
pub async fn reach_sync(items: Vec<ReachOpt>, tmux_socket: Option<String>) {
    let _ = tauri::async_runtime::spawn_blocking(move || reach_set(&tmux_socket, &items)).await;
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
    tyotor_id: Option<String>,
}

#[tauri::command]
pub fn tmux_list(tmux_socket: Option<String>) -> Vec<TmuxSession> {
    let Ok(o) = tmux_cmd(&tmux_socket)
        .args(["list-sessions", "-F", "#{session_name}|#{session_windows}|#{session_attached}|#{pane_current_path}|#{@tyotor_id}"])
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
                tyotor_id: Some(f[4].to_string()).filter(|s| !s.is_empty()),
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
    #[test]
    fn reach_path_is_sanitized() {
        assert_eq!(reach_path(&["Trading", "FX / Gold", "", " desk "]), "Trading/FX - Gold/desk");
        assert_eq!(reach_path(&["a", "b", "c", "d", "e"]), "a/b/c/d");
        assert_eq!(reach_path(&["x".repeat(80)]).len(), 64);
        assert_eq!(reach_path::<&str>(&[]), "");
    }
    fn req(sid: Option<&str>, before: bool) -> SpawnReq {
        SpawnReq {
            id: "s1".into(), kind: "agent".into(), profile: None, name: "trader asx".into(), agent: Some("work3-agent-asx#1".into()),
            real_id: None, job: None, legacy_handle: None,
            cwd: "/tmp".into(), args: v(&["--dangerously-skip-permissions"]), session_id: sid.map(Into::into), fork_of: None, launched_before: before,
            fresh: false, startup: None, tmux_name: None, remote: None, env: Default::default(), cols: 80, rows: 24,
        }
    }
    fn claude() -> Profile {
        Profile { id: "claude".into(), command: "claude".into(), args: vec![],
            new_args: v(&["--session-id", "{sid}", "-n", "{name}"]), resume_args: v(&["--resume", "{sid}", "-n", "{name}"]),
            resume_last_args: v(&["--continue"]), fork_args: v(&["--resume", "{fork}", "--fork-session", "--session-id", "{sid}", "-n", "{name}"]) }
    }
    fn codex() -> Profile {
        Profile { id: "codex".into(), command: "codex".into(), args: vec![], new_args: vec![],
            resume_args: v(&["resume", "{sid}"]), resume_last_args: v(&["resume", "--last"]), fork_args: v(&["fork", "{fork}"]) }
    }

    #[test]
    fn claude_new_preassigns_id() {
        let (line, sid, mode) = build_agent_line(&req(None, false), &claude());
        let sid = sid.unwrap();
        assert_eq!(mode, "new");
        assert_eq!(line, format!("claude --session-id {sid} -n 'trader asx' --dangerously-skip-permissions"));
    }
    #[test]
    fn fork_branches_until_it_has_its_own_transcript() {
        let mut r = req(None, false);
        r.fork_of = Some("src-id".into());
        let (line, sid, mode) = build_agent_line(&r, &claude());
        let sid = sid.unwrap();
        assert_eq!(mode, "fork");
        assert_eq!(line, format!("claude --resume src-id --fork-session --session-id {sid} -n 'trader asx' --dangerously-skip-permissions"));
        // started once but no transcript was written: fork again under the same id
        r.session_id = Some("00000000-0000-0000-0000-000000000000".into());
        r.launched_before = true;
        let (line, sid, mode) = build_agent_line(&r, &claude());
        assert_eq!((mode.as_str(), sid.as_deref()), ("fork", Some("00000000-0000-0000-0000-000000000000")));
        assert!(line.contains("--resume src-id --fork-session"));
        // codex has no preassigned id: fork on the first start, resume-last afterwards
        let mut c = req(None, false);
        c.fork_of = Some("src-id".into());
        assert_eq!(build_agent_line(&c, &codex()).0, "codex fork src-id --dangerously-skip-permissions");
        c.launched_before = true;
        assert_eq!(build_agent_line(&c, &codex()).2, "resume-last");
        // a profile without a fork command starts new
        let mut np = claude();
        np.fork_args.clear();
        r.session_id = None;
        r.launched_before = false;
        assert_eq!(build_agent_line(&r, &np).2, "new");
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
        assert_eq!(tmux_safe("work3-agent.asx:1"), "work3-agent_asx_1");
        assert_eq!(tmux_safe("work3-agent-ai#5"), "work3-agent-ai_5");
        assert_eq!(tmux_safe("_x"), "a_x");
    }
}


/// Hand an existing pane to another window: new output channel, flush what was buffered,
/// and nudge a redraw. Returns false if the pane isn't running (caller spawns instead).
#[tauri::command]
pub fn pty_rebind(mgr: tauri::State<'_, Arc<PtyManager>>, id: String, on_data: Channel<String>, cols: u16, rows: u16) -> bool {
    let map = mgr.ptys.lock();
    let Some(p) = map.get(&id) else { return false };
    {
        let mut sk = p.sink.lock();
        let buf = std::mem::take(&mut sk.buf);
        if !buf.is_empty() {
            let _ = on_data.send(buf);
        }
        sk.chan = Some(on_data);
    }
    // size change => SIGWINCH => TUIs (and tmux) repaint for the new owner
    let sz = |r: u16| PtySize { rows: r.max(2), cols: cols.max(2), pixel_width: 0, pixel_height: 0 };
    let _ = p.master.resize(sz(rows.saturating_sub(1)));
    let _ = p.master.resize(sz(rows));
    true
}

/// Release a pane from its window without stopping it (it keeps buffering).
#[tauri::command]
pub fn pty_unbind(mgr: tauri::State<'_, Arc<PtyManager>>, id: String) {
    if let Some(p) = mgr.ptys.lock().get(&id) {
        p.sink.lock().chan = None;
    }
}
