//! Headless Tyotor: no GUI, just tmux.
//!
//!   tyotor restore            start every autostart agent in tmux (e.g. at boot / login)
//!   tyotor console            numbered, phone-friendly control menu
//!   tyotor remote             ensure the `supervisor` tmux session (running the console) and attach;
//!                             what you run over ssh (e.g. from the Reach app)
//!   tyotor attach <name>      jump straight into one agent (starting it under tmux if needed)
//!
//! While the GUI runs it owns state.json, so state-changing actions are delegated to it
//! over the ctl socket; otherwise we act directly and write state ourselves.

use crate::{ctl, discover, pty};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const SUPERVISOR: &str = "supervisor";

/// tmux `-e` args so sessions we create see the same state file (custom TYOTOR_STATE).
fn state_env() -> Vec<String> {
    std::env::var("TYOTOR_STATE").map(|v| vec!["-e".into(), format!("TYOTOR_STATE={v}")]).unwrap_or_default()
}

pub fn load() -> Value {
    std::fs::read_to_string(crate::state_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({"workspaces": [], "sessions": [], "profiles": [], "settings": {}}))
}

pub fn save_state(st: &Value) {
    save(st)
}

fn save(st: &Value) {
    // the "Default" workspace always sits last (same rule as the GUI)
    let mut st = st.clone();
    if let Some(ws) = st["workspaces"].as_array_mut() {
        if let Some(i) = ws.iter().position(|w| w["name"].as_str().map(|n| n.eq_ignore_ascii_case("default")).unwrap_or(false)) {
            let d = ws.remove(i);
            ws.push(d);
        }
    }
    if let Err(e) = crate::write_state(st) {
        eprintln!("tyotor: failed to save state: {e}");
    }
}

/// Settings for headless work: always tmux, default to our own socket.
pub fn settings(st: &Value) -> pty::Settings {
    let mut s: pty::Settings = serde_json::from_value(st["settings"].clone()).unwrap_or_else(|_| {
        serde_json::from_value(json!({})).expect("defaults")
    });
    s.backend = "tmux".into();
    if st["settings"].get("tmuxSocket").is_none() {
        s.tmux_socket = Some("tyotor".into());
    }
    s
}

fn str_(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

fn kind_of(s: &Value) -> &'static str {
    match s["profile"].as_str() {
        Some("shell") => "shell",
        Some("attach") => "attach",
        _ => "agent",
    }
}

pub fn project_name(st: &Value, id: &str) -> String {
    st["projects"].as_array().into_iter().flatten().find(|p| p["id"] == json!(id)).map(|p| str_(p, "name")).unwrap_or_default()
}

pub fn tmux_name_of(s: &Value, set: &pty::Settings) -> String {
    s["tmuxName"].as_str().filter(|x| !x.is_empty()).map(String::from).unwrap_or_else(|| pty::default_tmux_name(&str_(s, "name"), set))
}

/// Sessions in display order: by workspace order, then session order.
pub fn ordered(st: &Value) -> Vec<usize> {
    let ws: Vec<String> = st["workspaces"].as_array().into_iter().flatten().map(|w| str_(w, "id")).collect();
    let ss = st["sessions"].as_array().cloned().unwrap_or_default();
    let pj = st["projects"].as_array().cloned().unwrap_or_default();
    // default project first, then project order
    let prank = |id: &str| -> (i64, i64) {
        pj.iter()
            .find(|p| p["id"] == json!(id))
            .map(|p| (if p["isDefault"] == json!(true) { 0 } else { 1 }, p["order"].as_f64().unwrap_or(0.0) as i64))
            .unwrap_or((2, 0))
    };
    let mut idx: Vec<usize> = (0..ss.len()).collect();
    idx.sort_by_key(|&i| {
        let w = ws.iter().position(|x| *x == str_(&ss[i], "workspaceId")).unwrap_or(usize::MAX);
        (w, prank(&str_(&ss[i], "projectId")), str_(&ss[i], "projectId"), ss[i]["order"].as_f64().unwrap_or(0.0) as i64)
    });
    idx
}

/// A deck made only from the command line (`tyotor add`, no window opened yet) has no
/// profiles in its state: without these the agent would start as a plain shell.
/// Mirrors src/defaults.ts.
fn builtin_profile(id: &str) -> Option<pty::Profile> {
    let v = match id {
        "claude" => json!({"id": "claude", "command": "claude", "args": [],
            "newArgs": ["--session-id", "{sid}", "-n", "{name}"], "resumeArgs": ["--resume", "{sid}", "-n", "{name}"],
            "resumeLastArgs": ["--continue", "-n", "{name}"],
            "forkArgs": ["--resume", "{fork}", "--fork-session", "--session-id", "{sid}", "-n", "{name}"]}),
        "codex" => json!({"id": "codex", "command": "codex", "args": [], "newArgs": [],
            "resumeArgs": ["resume", "{sid}"], "resumeLastArgs": ["resume", "--last"], "forkArgs": ["fork", "{fork}"]}),
        _ => return None,
    };
    serde_json::from_value(v).ok()
}

fn req_for(st: &Value, s: &Value) -> pty::SpawnReq {
    let profile = st["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["id"] == s["profile"])
        .and_then(|p| serde_json::from_value::<pty::Profile>(p.clone()).ok())
        .or_else(|| builtin_profile(s["profile"].as_str().unwrap_or("")));
    pty::SpawnReq {
        id: str_(s, "id"),
        kind: kind_of(s).into(),
        profile,
        name: str_(s, "name"),
        // the handle Parley issued last time (a valid badge) beats the one typed in the dialog
        agent: s["liveHandle"].as_str().or(s["agent"].as_str()).map(String::from),
        real_id: s["realId"].as_str().map(String::from),
        job: s["job"].as_str().map(String::from),
        legacy_handle: s["legacyHandle"].as_str().map(String::from),
        cwd: str_(s, "cwd"),
        args: s["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect(),
        session_id: s["sessionId"].as_str().map(String::from),
        fork_of: s["forkOf"].as_str().map(String::from),
        launched_before: s["launchedBefore"].as_bool().unwrap_or(false),
        fresh: false,
        startup: s["startup"].as_str().map(String::from),
        tmux_name: s["tmuxName"].as_str().map(String::from),
        remote: None, // remote panes are ssh clients of the GUI; headless never starts them
        env: HashMap::new(),
        cols: 200,
        rows: 50,
    }
}

fn tmux(set: &pty::Settings) -> Command {
    let mut c = Command::new("tmux");
    c.args(pty::tmux_base(&set.tmux_socket));
    c
}

pub fn tmux_sessions(set: &pty::Settings) -> Vec<String> {
    tmux(set)
        .args(["list-sessions", "-F", "#{session_name}"])
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(String::from).collect())
        .unwrap_or_default()
}

/// Type text into a tmux session, Enter sent separately (so TUIs submit, not paste).
pub fn send_keys(set: &pty::Settings, name: &str, text: &str, submit: bool) {
    let t = format!("={name}:");
    if !text.is_empty() {
        let _ = tmux(set).args(["send-keys", "-t", &t, "-l", text]).status();
    }
    if submit {
        std::thread::sleep(Duration::from_millis(150));
        let _ = tmux(set).args(["send-keys", "-t", &t, "Enter"]).status();
    }
}

/// Wait until a pane has drawn something and stopped changing.
fn wait_quiet(set: &pty::Settings, name: &str) {
    let t0 = Instant::now();
    let (mut last, mut same) = (String::new(), 0);
    while t0.elapsed() < Duration::from_secs(40) {
        std::thread::sleep(Duration::from_millis(500));
        let cur = tmux(set)
            .args(["capture-pane", "-p", "-t", &format!("={name}:")])
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        same = if cur == last && !cur.trim().is_empty() { same + 1 } else { 0 };
        last = cur;
        if same >= 3 {
            return;
        }
    }
}

/// Start (or find) one session under tmux. Mutates `st` (sid, tmuxName, backend) — caller saves.
/// Returns the mode and an optional thread that delivers the job brief.
pub fn start_one(st: &mut Value, i: usize) -> Result<(String, Option<std::thread::JoinHandle<()>>), String> {
    let set = settings(st);
    let s = st["sessions"][i].clone();
    let req = req_for(st, &s);
    let mut req = req;
    req.tmux_name = Some(tmux_name_of(&s, &set));
    let mut plan = pty::plan(&req, &set, true)?;
    // No heartbeat without the GUI: the lease simply lapses after its TTL (the agent keeps
    // its handle; the GUI renews the lease when it next opens).
    let identity = if plan.mode != "reattach" && plan.mode != "attach" { pty::identify(&req, &set, &mut plan) } else { None };
    if plan.mode != "reattach" && plan.mode != "attach" {
        pty::tmux_create(&plan, &set, &req.id, req.cols, req.rows)?;
    }
    // label + path for Reach Sessions (activity needs the GUI's busy/idle watcher)
    if let Some(t) = &plan.tmux_name {
        let ws = st["workspaces"].as_array().into_iter().flatten().find(|w| w["id"] == s["workspaceId"]).map(|w| str_(w, "name")).unwrap_or_default();
        let opt = pty::ReachOpt {
            tmux_name: t.clone(),
            label: Some(str_(&s, "name")),
            path: Some(vec![ws, project_name(st, &str_(&s, "projectId")), str_(&s, "group")]),
            activity: (plan.mode != "reattach" && plan.mode != "attach").then(now_secs),
        };
        pty::reach_set(&set.tmux_socket, &[opt]);
        if s["mouse"] == json!(true) {
            crate::extras::mouse_set(&set.tmux_socket, t, true);
        }
        if s["record"] == json!(true) {
            let _ = crate::rec::set(&set.tmux_socket, t, &str_(&s, "name"), true);
        }
    }
    let ss = &mut st["sessions"][i];
    if let Some(id) = &identity {
        apply_identity(ss, id);
    }
    if let Some(sid) = &plan.sid {
        ss["sessionId"] = json!(sid);
    }
    ss["tmuxName"] = json!(plan.tmux_name);
    ss["launchedBefore"] = json!(true);
    ss["backend"] = json!("tmux");
    ss["hibernated"] = json!(false);
    let job = (plan.mode == "new").then(|| str_(&s, "job")).filter(|j| !j.is_empty());
    let th = job.map(|job| {
        let (set, name) = (set.clone(), plan.tmux_name.clone().unwrap_or_default());
        std::thread::spawn(move || {
            wait_quiet(&set, &name);
            send_keys(&set, &name, &job, true);
        })
    });
    Ok((plan.mode, th))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Record a check-in on the session (same fields the GUI writes).
fn apply_identity(ss: &mut Value, id: &crate::parley::Identity) {
    if !id.verified {
        eprintln!("tyotor: {}: Parley identity unverified ({})", str_(ss, "name"), id.error.clone().unwrap_or_default());
        return;
    }
    ss["liveHandle"] = json!(id.handle);
    if id.negotiated {
        ss["realId"] = json!(id.real_id);
    }
    if id.legacy_sent {
        if let Some(o) = ss.as_object_mut() {
            o.remove("legacyHandle");
        }
    }
}

/// The stable Parley id of a session, as `identify` derives it.
fn real_id_of(s: &Value) -> String {
    match s["realId"].as_str().filter(|r| !r.is_empty()) {
        Some(r) => r.to_string(),
        None => crate::parley::strip_badge(s["agent"].as_str().filter(|a| !a.is_empty()).unwrap_or(s["name"].as_str().unwrap_or(""))).to_string(),
    }
}

/// `tyotor restore`: bring back every autostart, non-hibernated session under tmux.
pub fn restore() {
    if ctl::gui_running() {
        let _ = ctl::request(json!({"cmd": "restore"}));
        println!("GUI is running — asked it to restore.");
        return;
    }
    let mut st = load();
    let set = settings(&st);
    let stagger = st["settings"]["staggerMs"].as_u64().unwrap_or(400);
    let mut jobs = vec![];
    for i in ordered(&st) {
        let s = &st["sessions"][i];
        if s["autostart"] == json!(false) || s["hibernated"] == json!(true) || kind_of(s) == "attach" {
            continue;
        }
        let name = str_(s, "name");
        match start_one(&mut st, i) {
            Ok((mode, th)) => {
                println!("{:<28} {mode}", name);
                jobs.extend(th);
                if mode != "reattach" {
                    std::thread::sleep(Duration::from_millis(stagger));
                }
            }
            Err(e) => println!("{:<28} FAILED: {e}", name),
        }
    }
    save(&st);
    ensure_supervisor(&set);
    ensure_scheduler(&st, &set);
    ensure_reach_entry(&st, &set);
    for j in jobs {
        let _ = j.join();
    }
}

/// Reach Sessions: pin + label a console session (idempotent; also fixes up one that an
/// older build created).
fn reach_pin(socket: &Option<String>, name: &str, pin: &str, label: &str) {
    let t = format!("={name}:");
    let mut c = Command::new("tmux");
    c.env_remove("TMUX").args(pty::tmux_base(socket));
    let _ = c.args(["set-option", "-t", &t, "@reach_pin", pin, ";", "set-option", "-t", &t, "@reach_label", label]).stderr(Stdio::null()).status();
}

pub fn ensure_supervisor(set: &pty::Settings) {
    if !pty::own_socket(set) {
        return;
    }
    if pty::tmux_has(&set.tmux_socket, SUPERVISOR) {
        reach_pin(&set.tmux_socket, SUPERVISOR, "2", "Tyotor supervisor");
        return;
    }
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "tyotor".into());
    // respawn loop: the console never stays dead
    let cmd = format!("while :; do {} console; sleep 1; done", pty::sh_quote(&exe));
    let _ = tmux(set)
        .args(["new-session", "-d", "-s", SUPERVISOR, "-x", "80", "-y", "30"])
        .args(state_env())
        .args(["sh", "-c", &cmd])
        .args([";", "set-option", "-t", SUPERVISOR, "status", "on"])
        .args([";", "set-option", "-t", SUPERVISOR, "status-left", " Tyotor supervisor "])
        .args([";", "set-option", "-t", SUPERVISOR, "status-right", "F12/Alt+0: back here · F12 here: detach "])
        .stderr(Stdio::null())
        .status();
    reach_pin(&set.tmux_socket, SUPERVISOR, "2", "Tyotor supervisor");
}

pub const SCHEDULER: &str = "scheduler";

/// The headless scheduler (`tyotor daemon`) in its own tmux session, so scheduled prompts
/// keep running when no window is open. Opt out with settings.schedulerDaemon = false.
pub fn ensure_scheduler(st: &Value, set: &pty::Settings) {
    if st["settings"]["schedulerDaemon"] == json!(false) || !pty::own_socket(set) || pty::tmux_has(&set.tmux_socket, SCHEDULER) {
        return;
    }
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "tyotor".into());
    let cmd = format!("while :; do {} daemon; sleep 5; done", pty::sh_quote(&exe));
    let _ = tmux(set)
        .args(["new-session", "-d", "-s", SCHEDULER, "-x", "100", "-y", "30"])
        .args(state_env())
        .args(["sh", "-c", &cmd])
        .args([";", "set-option", "-t", SCHEDULER, "@reach_label", "Tyotor scheduler"])
        .stderr(Stdio::null())
        .status();
}

pub const REACH_ENTRY: &str = "tyotor";

/// One session on the user's DEFAULT tmux server, named `tyotor`, running `tyotor remote`.
/// Tools that only see the default server (Reach Sessions today) list it, so one tap opens
/// the supervisor console. The outer session is made transparent: no prefix (Claude's
/// Ctrl+B and friends reach the agent), no status line, no mouse capture.
pub fn ensure_reach_entry(st: &Value, set: &pty::Settings) {
    if st["settings"]["reachEntry"] == json!(false) || !pty::own_socket(set) {
        return;
    }
    if pty::tmux_has(&None, REACH_ENTRY) {
        reach_pin(&None, REACH_ENTRY, "1", "Tyotor console");
        return;
    }
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "tyotor".into());
    let cmd = format!("while :; do {} remote; sleep 1; done", pty::sh_quote(&exe));
    let _ = Command::new("tmux")
        .env_remove("TMUX")
        .args(["new-session", "-d", "-s", REACH_ENTRY, "-x", "80", "-y", "30"])
        .args(state_env())
        .args(["sh", "-c", &cmd])
        .args([";", "set-option", "-t", REACH_ENTRY, "prefix", "None"])
        .args([";", "set-option", "-t", REACH_ENTRY, "prefix2", "None"])
        .args([";", "set-option", "-t", REACH_ENTRY, "status", "off"])
        .args([";", "set-option", "-t", REACH_ENTRY, "mouse", "off"])
        .stderr(Stdio::null())
        .status();
    reach_pin(&None, REACH_ENTRY, "1", "Tyotor console");
}

fn in_our_tmux(set: &pty::Settings) -> bool {
    let sock = set.tmux_socket.clone().unwrap_or_default();
    std::env::var("TMUX").map(|t| !sock.is_empty() && t.contains(&format!("/{sock},"))).unwrap_or(false)
}

/// Switch this client to `name` (inside tmux) or attach to it (plain terminal).
fn switch_to(set: &pty::Settings, name: &str) {
    if in_our_tmux(set) {
        let _ = tmux(set).args(["switch-client", "-t", &format!("={name}")]).status();
    } else {
        // may be nested inside another tmux server (e.g. the Reach entry session): tmux
        // refuses to attach while $TMUX is set
        let _ = tmux(set).env_remove("TMUX").args(["attach-session", "-t", &format!("={name}")]).status();
    }
}

/// `tyotor remote`: what you run over ssh. Ensures the supervisor and attaches to it.
pub fn remote() {
    let st = load();
    let set = settings(&st);
    if !pty::own_socket(&set) {
        eprintln!("remote needs Tyotor's own tmux server (Settings → tmux socket, e.g. 'tyotor')");
        return;
    }
    ensure_supervisor(&set);
    #[cfg(unix)]
    if !in_our_tmux(&set) {
        use std::os::unix::process::CommandExt;
        let err = tmux(&set).env_remove("TMUX").args(["attach-session", "-t", &format!("={SUPERVISOR}")]).exec();
        eprintln!("tmux: {err}");
        return;
    }
    switch_to(&set, SUPERVISOR);
}

/// Make sure a session is running under tmux, then return its tmux name.
fn ensure_tmux(st: &mut Value, i: usize, gui: bool) -> Result<String, String> {
    let set = settings(st);
    let s = st["sessions"][i].clone();
    let name = tmux_name_of(&s, &set);
    if pty::tmux_has(&set.tmux_socket, &name) {
        return Ok(name);
    }
    if gui {
        // GUI owns it (maybe on a plain pty): ask it to restart under tmux, resuming.
        ctl::request(json!({"cmd": "to-tmux", "id": str_(&s, "id")}))?;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(500));
            let fresh = load();
            let n = fresh["sessions"].as_array().into_iter().flatten().find(|x| x["id"] == s["id"]).map(|x| tmux_name_of(x, &set)).unwrap_or(name.clone());
            if pty::tmux_has(&set.tmux_socket, &n) {
                return Ok(n);
            }
        }
        return Err("GUI did not bring it up under tmux within 30s".into());
    }
    let (_, th) = start_one(st, i)?;
    save(st);
    drop(th); // job thread keeps running detached
    Ok(tmux_name_of(&st["sessions"][i], &set))
}

pub fn attach_by_name(want: &str) {
    let mut st = load();
    let gui = ctl::gui_running();
    let hit = ordered(&st).into_iter().find(|&i| {
        let s = &st["sessions"][i];
        [str_(s, "name"), str_(s, "agent"), str_(s, "tmuxName")].iter().any(|x| x == want)
    });
    match hit {
        Some(i) => match ensure_tmux(&mut st, i, gui) {
            Ok(n) => {
                let set = settings(&st);
                eprintln!("attaching to '{n}' — F12 / Alt+0 for the supervisor console");
                ensure_supervisor(&set);
                switch_to(&set, &n);
            }
            Err(e) => eprintln!("{want}: {e}"),
        },
        None => eprintln!("no session named '{want}' (try `tyotor list`)"),
    }
}

fn fmt_mem(kb: u64) -> String {
    if kb > 1_048_576 { format!("{:.1}G", kb as f64 / 1_048_576.0) } else { format!("{}M", kb / 1024) }
}

/// `tyotor console`: numbered menu sized for a phone. Type a number to jump in.
pub fn console() {
    let stdin = std::io::stdin();
    let mut msg = String::new();
    loop {
        let mut st = load();
        let set = settings(&st);
        let gui = ctl::gui_running();
        let live = discover::by_tyotor_id();
        let tm: std::collections::HashSet<String> = tmux_sessions(&set).into_iter().collect();
        let order = ordered(&st);
        let ws: HashMap<String, String> = st["workspaces"].as_array().into_iter().flatten().map(|w| (str_(w, "id"), str_(w, "name"))).collect();
        let total: u64 = live.values().map(|l| l.rss_kb).sum();

        let mut o = String::from("\x1b[2J\x1b[H");
        o += &format!("\x1b[1;36mTyotor\x1b[0m · {} sessions · agents {} · GUI {}\n", order.len(), fmt_mem(total), if gui { "\x1b[32mon\x1b[0m" } else { "off" });
        let mut cur_ws = String::new();
        let mut cur_pj = String::new();
        for (n, &i) in order.iter().enumerate() {
            let s = &st["sessions"][i];
            let w = ws.get(&str_(s, "workspaceId")).cloned().unwrap_or_default();
            if w != cur_ws {
                o += &format!("\x1b[2m── {w} ──\x1b[0m\n");
                cur_ws = w;
                cur_pj.clear();
            }
            let pjn = project_name(&st, &str_(s, "projectId"));
            if pjn != cur_pj {
                if !pjn.is_empty() && pjn != "Default" {
                    o += &format!("\x1b[2m   ▸ {pjn}\x1b[0m\n");
                }
                cur_pj = pjn;
            }
            let id = str_(s, "id");
            let tname = tmux_name_of(s, &set);
            let l = live.get(&id);
            let in_tmux = tm.contains(&tname);
            let (sym, st_txt) = if s["hibernated"] == json!(true) {
                ("💤", "sleep".to_string())
            } else if let Some(l) = l {
                (if in_tmux { "\x1b[32m●\x1b[0m" } else { "\x1b[33m◐\x1b[0m" }, l.status.clone().unwrap_or_else(|| "run".into()))
            } else if in_tmux {
                ("\x1b[32m●\x1b[0m", "shell".into())
            } else {
                ("\x1b[2m○\x1b[0m", "stop".into())
            };
            let rooms: Vec<String> = s["rooms"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(|r| format!("#{r}"))).collect();
            let eye = if s["watch"]["on"] == json!(true) { "👁" } else { " " };
            o += &format!(
                "{:>3} {sym}{eye}{:<22.22} {:<5} {:>5} {}\n",
                n + 1,
                str_(s, "name"),
                st_txt,
                l.map(|l| fmt_mem(l.rss_kb)).unwrap_or_default(),
                rooms.join(" ")
            );
        }
        o += "\x1b[2m● tmux  ◐ GUI-only (n = move under tmux)  ○ stopped\x1b[0m\n";
        o += "\x1b[2mn attach · rn restart · hn sleep · wn wake · vn watch on/off · sn <text> send · R restore all · q detach\x1b[0m\n";
        if !msg.is_empty() {
            o += &format!("\x1b[33m{msg}\x1b[0m\n");
            msg.clear();
        }
        o += "> ";
        print!("{o}");
        let _ = std::io::stdout().flush();

        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            return; // EOF
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "q" {
            if in_our_tmux(&set) {
                let _ = tmux(&set).args(["detach-client"]).status();
                continue;
            }
            return;
        }
        if line == "R" {
            if gui {
                let _ = ctl::request(json!({"cmd": "restore"}));
                msg = "asked GUI to restore all".into();
            } else {
                restore();
            }
            continue;
        }
        let (verb, rest) = match line.chars().next() {
            Some(c) if c.is_ascii_alphabetic() => (c, &line[1..]),
            _ => ('a', line),
        };
        let (num, text) = rest.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
        let Some(&i) = num.trim().parse::<usize>().ok().and_then(|n| order.get(n.wrapping_sub(1))) else {
            msg = format!("? {line}");
            continue;
        };
        let s = st["sessions"][i].clone();
        let id = str_(&s, "id");
        let tname = tmux_name_of(&s, &set);
        let r: Result<String, String> = match verb {
            'a' | 't' => ensure_tmux(&mut st, i, gui).map(|n| {
                if verb == 'a' {
                    switch_to(&set, &n);
                }
                format!("{} under tmux as '{n}'", str_(&s, "name"))
            }),
            's' if !text.is_empty() => {
                if tm.contains(&tname) {
                    send_keys(&set, &tname, text, true);
                    Ok("sent".into())
                } else if gui {
                    ctl::request(json!({"cmd": "send", "id": id, "text": text})).map(|_| "sent via GUI".into())
                } else {
                    Err("not running".into())
                }
            }
            'v' if gui => ctl::request(json!({"cmd": "watch", "id": id})).map(|_| "watch toggled".into()),
            'v' => Err("watching runs in the GUI (it needs to see idle/busy and type safely)".into()),
            'r' | 'h' | 'w' if gui => {
                let cmd = match verb { 'r' => "restart", 'h' => "hibernate", _ => "wake" };
                ctl::request(json!({"cmd": cmd, "id": id})).map(|_| format!("{cmd}: asked GUI"))
            }
            'h' => {
                let _ = tmux(&set).args(["kill-session", "-t", &format!("={tname}")]).status();
                crate::parley::release_blocking(&real_id_of(&s), &id, &set.parley_gw, &set.parley_token);
                st["sessions"][i]["hibernated"] = json!(true);
                save(&st);
                Ok("hibernated".into())
            }
            'r' | 'w' => {
                if verb == 'r' {
                    let _ = tmux(&set).args(["kill-session", "-t", &format!("={tname}")]).status();
                }
                start_one(&mut st, i).map(|(m, _)| {
                    save(&st);
                    m
                })
            }
            _ => Err(format!("? {line}")),
        };
        msg = r.unwrap_or_else(|e| format!("error: {e}"));
    }
}


/// `tyotor add …`: put an existing agent conversation on the deck under a project (created
/// if missing). With a running GUI it's handed over (the GUI owns state, and `--start`
/// resumes it in the owning window); without one, state is written directly.
/// `tyotor send <agent> <text…>`: type a prompt into a running agent and press Enter.
/// For agents handing work to each other; exit code 1 when nothing was sent.
pub fn send_cli(args: &[String]) -> bool {
    let (Some(want), text) = (args.first(), args.get(1..).unwrap_or(&[]).join(" ")) else {
        eprintln!("usage: tyotor send <name | handle | session id> <text…>");
        return false;
    };
    if text.trim().is_empty() {
        eprintln!("usage: tyotor send <name | handle | session id> <text…>");
        return false;
    }
    let st = load();
    let set = settings(&st);
    let hits: Vec<usize> = ordered(&st).into_iter().filter(|&i| {
        let s = &st["sessions"][i];
        [str_(s, "name"), str_(s, "agent"), str_(s, "tmuxName"), str_(s, "id"), str_(s, "sessionId")].iter().any(|x| x == want)
    }).collect();
    let i = match hits.as_slice() {
        [i] => *i,
        [] => {
            eprintln!("tyotor send: no agent called '{want}' on the deck (tyotor list shows them)");
            return false;
        }
        _ => {
            eprintln!("tyotor send: '{want}' matches {} agents: use the session id (tyotor list)", hits.len());
            return false;
        }
    };
    let s = &st["sessions"][i];
    let tname = tmux_name_of(s, &set);
    if tmux_sessions(&set).contains(&tname) {
        send_keys(&set, &tname, &text, true);
        println!("sent to {}", str_(s, "name"));
        return true;
    }
    if ctl::gui_running() && ctl::request(json!({"cmd": "send", "id": str_(s, "id"), "text": text})).is_ok() {
        println!("sent to {} (via the running Tyotor)", str_(s, "name"));
        return true;
    }
    eprintln!("tyotor send: {} is not running", str_(s, "name"));
    false
}

pub fn add_cli(args: &[String]) {
    let mut req = json!({"cmd": "add-session", "profile": "claude"});
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let key = match a.as_str() {
            "--project" | "-p" => "project",
            "--workspace" | "-w" => "workspace",
            "--name" | "-n" => "name",
            "--sid" | "--session-id" => "sid",
            "--handle" | "--agent" => "handle",
            "--cwd" | "--dir" => "cwd",
            "--project-dir" => "projectDir",
            "--group" | "-g" => "group",
            "--profile" => "profile",
            "--rooms" => "rooms",
            "--args" => "args",
            "--job" => "job",
            "--start" => {
                req["start"] = json!(true);
                continue;
            }
            "--hibernated" => {
                req["hibernated"] = json!(true);
                continue;
            }
            other => {
                eprintln!("tyotor add: unknown option {other}");
                return;
            }
        };
        req[key] = json!(it.next().cloned().unwrap_or_default());
    }
    // --sid is optional: without it this is a NEW agent (Tyotor preassigns its session id on first start)
    for k in ["project", "name"] {
        if req[k].as_str().unwrap_or("").is_empty() {
            eprintln!("tyotor add: --{k} is required");
            return;
        }
    }
    if let Ok(pong) = ctl::request(json!({"cmd": "ping"})) {
        if !pong["caps"].as_array().map(|c| c.iter().any(|x| x == "add-session")).unwrap_or(false) {
            eprintln!("tyotor add: the running Tyotor is an older build. Close all its windows (agents keep running) and run this again.");
            return;
        }
        match ctl::request(req.clone()) {
            Ok(_) => println!("added '{}' to project '{}' (via the running Tyotor)", str_(&req, "name"), str_(&req, "project")),
            Err(e) => eprintln!("tyotor add: {e}"),
        }
        return;
    }
    // headless: edit state directly
    let mut st = load();
    let pname = str_(&req, "project");
    let pid = st["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| str_(p, "name").eq_ignore_ascii_case(&pname))
        .map(|p| (str_(p, "id"), str_(p, "workspaceId")));
    let wsn = str_(&req, "workspace");
    if pid.is_none() && !wsn.is_empty() {
        save(&st);
        ensure_project_in(&pname, &str_(&req, "projectDir"), &wsn);
        st = load();
    }
    let pid = pid.or_else(|| st["projects"].as_array().into_iter().flatten().find(|p| str_(p, "name").eq_ignore_ascii_case(&pname)).map(|p| (str_(p, "id"), str_(p, "workspaceId"))));
    let (pid, wid) = pid.unwrap_or_else(|| {
        let wid = format!("ws-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let pid = format!("pj-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let dir = crate::extras::find_project_dir(pname.clone()).unwrap_or_default();
        if !st["workspaces"].is_array() {
            st["workspaces"] = json!([]);
        }
        if !st["projects"].is_array() {
            st["projects"] = json!([]);
        }
        st["workspaces"].as_array_mut().unwrap().push(json!({"id": wid, "name": pname, "cols": 0}));
        let projs = st["projects"].as_array_mut().unwrap();
        projs.push(json!({"id": format!("{pid}-d"), "name": "Default", "workspaceId": wid, "isDefault": true, "cwd": "", "order": 0}));
        projs.push(json!({"id": pid, "name": pname, "workspaceId": wid, "cwd": dir, "order": 1}));
        (pid, wid)
    });
    let rooms: Vec<String> = str_(&req, "rooms").split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
    // a NEW agent (no --sid) without --args gets the profile's default args (dangerous mode by default)
    if str_(&req, "sid").is_empty() && str_(&req, "args").is_empty() {
        let prof = str_(&req, "profile");
        let def = st["settings"]["defaultArgs"][&prof].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "));
        req["args"] = json!(def.unwrap_or_else(|| match prof.as_str() {
            "claude" => "--dangerously-skip-permissions".into(),
            "codex" => "--dangerously-bypass-approvals-and-sandbox --no-alt-screen".into(),
            _ => String::new(),
        }));
    }
    let mut sess = json!({
        "id": format!("s-{}", &uuid::Uuid::new_v4().to_string()[..8]),
        "name": str_(&req, "name"), "agent": req["handle"], "profile": str_(&req, "profile"),
        "workspaceId": wid, "projectId": pid, "group": str_(&req, "group"), "cwd": str_(&req, "cwd"),
        "args": str_(&req, "args").split_whitespace().collect::<Vec<_>>(), "sessionId": str_(&req, "sid"),
        "launchedBefore": !str_(&req, "sid").is_empty(), "autostart": true, "rooms": rooms, "order": 0,
        "hibernated": req["hibernated"] == json!(true),
    });
    if str_(&req, "args").split_whitespace().any(|a| a == "--no-alt-screen") {
        sess["mouse"] = json!(true); // prints inline: the wheel has to reach tmux's history
    }
    if !st["sessions"].is_array() {
        st["sessions"] = json!([]);
    }
    let list = st["sessions"].as_array_mut().unwrap();
    // idempotent: the same conversation is updated, never added twice
    let has_sid = !str_(&sess, "sessionId").is_empty();
    match list.iter_mut().find(|s| if has_sid { s["sessionId"] == sess["sessionId"] } else { s["name"] == sess["name"] && s["projectId"] == sess["projectId"] }) {
        Some(existing) => {
            for k in ["name", "agent", "profile", "workspaceId", "projectId", "group", "cwd", "args", "rooms"] {
                existing[k] = sess[k].clone();
            }
        }
        None => list.push(sess),
    }
    save(&st);
    println!("added '{}' to project '{}' (state written; start Tyotor or `tyotor restore`)", str_(&req, "name"), pname);
}


/// Headless: make sure a project exists, in workspace `ws` (or its own workspace if empty).
pub fn ensure_project_in(name: &str, dir: &str, ws: &str) {
    if ws.is_empty() {
        return ensure_project(name, dir);
    }
    let mut st = load();
    if st["projects"].as_array().into_iter().flatten().any(|p| str_(p, "name").eq_ignore_ascii_case(name) && p["isDefault"] != json!(true)) {
        return;
    }
    let wid = st["workspaces"].as_array().into_iter().flatten().find(|w| str_(w, "name").eq_ignore_ascii_case(ws)).map(|w| str_(w, "id"));
    let wid = wid.unwrap_or_else(|| {
        let id = format!("ws-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        st["workspaces"].as_array_mut().unwrap().push(json!({"id": id, "name": ws, "cols": 0}));
        id
    });
    let pid = format!("pj-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    st["projects"].as_array_mut().unwrap().push(json!({"id": pid, "name": name, "workspaceId": wid, "cwd": dir, "profile": "claude", "order": 1}));
    save(&st);
}

/// Headless: make sure a project (with its own workspace) exists.
pub fn ensure_project(name: &str, dir: &str) {
    let mut st = load();
    let exists = st["projects"].as_array().into_iter().flatten().any(|p| str_(p, "name").eq_ignore_ascii_case(name) && p["isDefault"] != json!(true));
    if exists {
        return;
    }
    let wid = format!("ws-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    let pid = format!("pj-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    for k in ["workspaces", "projects"] {
        if !st[k].is_array() {
            st[k] = json!([]);
        }
    }
    st["workspaces"].as_array_mut().unwrap().push(json!({"id": wid, "name": name, "cols": 0}));
    let projs = st["projects"].as_array_mut().unwrap();
    projs.push(json!({"id": format!("{pid}-d"), "name": "Default", "workspaceId": wid, "isDefault": true, "cwd": "", "order": 0}));
    projs.push(json!({"id": pid, "name": name, "workspaceId": wid, "cwd": dir, "profile": "claude", "order": 1}));
    save(&st);
}


/// `tyotor remove --sid ID | --name NAME`: take an entry off the deck. Never stops a
/// process and never deletes the conversation (it stays resumable / re-importable).
pub fn remove_cli(args: &[String]) {
    let mut req = json!({"cmd": "remove-session"});
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--sid" => req["sid"] = json!(it.next()),
            "--name" => req["name"] = json!(it.next()),
            o => return eprintln!("tyotor remove: unknown option {o}"),
        }
    }
    if let Ok(pong) = ctl::request(json!({"cmd": "ping"})) {
        if !pong["caps"].as_array().map(|c| c.iter().any(|x| x == "remove-session")).unwrap_or(false) {
            return eprintln!("tyotor remove: the running Tyotor is an older build; restart it and retry");
        }
        match ctl::request(req.clone()) {
            Ok(_) => println!("removed from deck (via the running Tyotor)"),
            Err(e) => eprintln!("{e}"),
        }
        return;
    }
    let mut st = load();
    let (sid, name) = (str_(&req, "sid"), str_(&req, "name"));
    let before = st["sessions"].as_array().map(|a| a.len()).unwrap_or(0);
    if let Some(a) = st["sessions"].as_array_mut() {
        a.retain(|s| !((!sid.is_empty() && str_(s, "sessionId").starts_with(&sid)) || (!name.is_empty() && str_(s, "name") == name)));
    }
    let n = before - st["sessions"].as_array().map(|a| a.len()).unwrap_or(0);
    save(&st);
    println!("removed {n} from deck");
}
