mod discover;
mod pty;

use pty::PtyManager;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{Emitter, Manager};

pub fn state_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGENTDECK_STATE") {
        return PathBuf::from(p);
    }
    dirs::config_dir().unwrap_or_default().join("agentdeck").join("state.json")
}

#[tauri::command]
fn load_state() -> Result<Option<serde_json::Value>, String> {
    let p = state_path();
    if !p.exists() {
        return Ok(None);
    }
    let txt = std::fs::read_to_string(&p).map_err(|e| e.to_string())?;
    serde_json::from_str(&txt).map(Some).map_err(|e| format!("{}: {e}", p.display()))
}

/// Atomic write + rolling backup, so a crash mid-save never loses the roster.
#[tauri::command]
fn save_state(state: serde_json::Value) -> Result<(), String> {
    let p = state_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let txt = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, txt).map_err(|e| e.to_string())?;
    if p.exists() {
        let _ = std::fs::copy(&p, p.with_extension("json.bak"));
    }
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

#[tauri::command]
fn import_running() -> Vec<discover::Imported> {
    discover::import_running()
}

#[tauri::command]
fn home_dir() -> String {
    dirs::home_dir().unwrap_or_default().display().to_string()
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct AgentInfo {
    id: String,
    #[serde(flatten)]
    live: discover::LiveAgent,
}

/// Every 2s, map each AgentDeck session to the agent process running inside it
/// (directly under our pty, or under its tmux pane) and report kind, session id
/// (which can change, e.g. claude `/clear`) and idle/busy where known.
fn spawn_watcher(app: tauri::AppHandle, mgr: Arc<PtyManager>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let roots: Vec<(String, Option<u32>, Option<String>)> =
            mgr.ptys.lock().iter().map(|(id, p)| (id.clone(), p.pid, p.tmux.clone())).collect();
        if roots.is_empty() {
            continue;
        }
        let procs = discover::ProcTable::snapshot();
        let claude = discover::claude_pid_files();
        let panes = if roots.iter().any(|r| r.2.is_some()) { discover::tmux_pane_pids() } else { Default::default() };
        let out: Vec<AgentInfo> = roots
            .into_iter()
            .filter_map(|(id, pid, tmux)| {
                let root = match tmux {
                    Some(t) => panes.iter().find(|(_, s)| **s == t).map(|(p, _)| *p),
                    None => pid,
                }?;
                discover::live_agent_under(root, &procs, &claude).map(|live| AgentInfo { id, live })
            })
            .collect();
        let _ = app.emit("agent-info", out);
    });
}

/// Headless helpers: `agentdeck list` prints the name <-> session map,
/// `agentdeck import` prints running Claude sessions as JSON.
pub fn cli() -> bool {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("list") => {
            let Ok(txt) = std::fs::read_to_string(state_path()) else {
                eprintln!("no state at {}", state_path().display());
                return true;
            };
            let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
            let ws: std::collections::HashMap<String, String> = v["workspaces"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| (w["id"].as_str().unwrap_or("").into(), w["name"].as_str().unwrap_or("").into()))
                .collect();
            println!("{:<14} {:<12} {:<26} {:<9} {:<38} {:<24} {}", "WORKSPACE", "GROUP", "NAME", "PROFILE", "SESSION ID", "TMUX", "CWD");
            for s in v["sessions"].as_array().into_iter().flatten() {
                let g = |k: &str| s[k].as_str().unwrap_or("").to_string();
                println!(
                    "{:<14} {:<12} {:<26} {:<9} {:<38} {:<24} {}",
                    ws.get(&g("workspaceId")).cloned().unwrap_or_default(),
                    g("group"),
                    g("name"),
                    g("profile"),
                    g("sessionId"),
                    g("tmuxName"),
                    g("cwd")
                );
            }
            true
        }
        Some("import") => {
            println!("{}", serde_json::to_string_pretty(&discover::import_running()).unwrap());
            true
        }
        Some("attach") => {
            // agentdeck attach <name>: jump into an agent's tmux session from any terminal / ssh
            let want = args.get(2).cloned().unwrap_or_default();
            let txt = std::fs::read_to_string(state_path()).unwrap_or_default();
            let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
            let sock = v["settings"]["tmuxSocket"].as_str().unwrap_or("").to_string();
            let hit = v["sessions"].as_array().into_iter().flatten().find(|s| {
                s["name"].as_str() == Some(&want) || s["agent"].as_str() == Some(&want) || s["tmuxName"].as_str() == Some(&want)
            });
            match hit.and_then(|s| s["tmuxName"].as_str()) {
                Some(t) => {
                    let mut c = std::process::Command::new("tmux");
                    if !sock.is_empty() { c.args(["-L", &sock]); }
                    let _ = c.args(["attach-session", "-t", &format!("={t}")]).status();
                }
                None => eprintln!("no tmux-backed session named '{want}' (try `agentdeck list`)"),
            }
            true
        }
        Some("--help") | Some("-h") => {
            println!("agentdeck            launch the GUI\nagentdeck list           print workspace/group/name/session table\nagentdeck attach <name>  attach to an agent's tmux session (ssh-friendly)\nagentdeck import         print running agent sessions (JSON)\n\nstate: {}", state_path().display());
            true
        }
        _ => false,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if cli() {
        return;
    }
    let mgr = Arc::new(PtyManager::default());
    tauri::Builder::default()
        .manage(mgr.clone())
        .setup(move |app| {
            spawn_watcher(app.handle().clone(), mgr.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_state,
            save_state,
            import_running,
            home_dir,
            pty::pty_spawn,
            pty::pty_write,
            pty::pty_resize,
            pty::pty_kill,
            pty::tmux_rename,
            pty::tmux_list,
        ])
        .on_window_event(|win, ev| {
            if let tauri::WindowEvent::Destroyed = ev {
                let mgr = win.state::<Arc<PtyManager>>();
                // pty-backed agents die with us (transcripts are on disk, resume restores them);
                // tmux-backed agents keep running — only our attached clients go away.
                mgr.ptys.lock().clear();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running AgentDeck");
}
