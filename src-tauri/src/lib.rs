mod ctl;
mod discover;
mod extras;
mod headless;
mod parley;
mod pty;
mod rec;
mod remote;
mod scan;
mod sched;
mod search;
mod usage;
mod worktree;
mod limits;

use pty::PtyManager;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

pub fn state_path() -> PathBuf {
    if let Ok(p) = std::env::var("TYOTOR_STATE") {
        return PathBuf::from(p);
    }
    dirs::config_dir().unwrap_or_default().join("tyotor").join("state.json")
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

#[tauri::command]
fn save_state(state: serde_json::Value) -> Result<(), String> {
    write_state(state)
}

/// Atomic write + rolling backup, so a crash mid-save never loses the roster.
pub fn write_state(state: serde_json::Value) -> Result<(), String> {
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

/// frontend debug logging (TYOTOR_DEBUG=1)
#[tauri::command]
fn debug_log(msg: String) {
    if std::env::var("TYOTOR_DEBUG").is_ok() {
        eprintln!("[ui] {msg}");
    }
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
    usage: Option<usage::Usage>,
}

/// Every 2s, map each Tyotor session to the agent process running inside it
/// (directly under our pty, or under its tmux pane) and report kind, session id
/// (which can change, e.g. claude `/clear`) and idle/busy where known.
fn spawn_watcher(app: tauri::AppHandle, mgr: Arc<PtyManager>) {
    std::thread::spawn(move || {
      let mut tracker = usage::Tracker::new();
      let mut prices = usage::prices(&serde_json::Value::Null);
      let mut tick: u64 = 0;
      loop {
        std::thread::sleep(Duration::from_secs(2));
        tick += 1;
        if tick % 30 == 1 {
            // pick up edits to the price table
            prices = usage::prices(&headless::load()["settings"]);
        }
        let roots: Vec<(String, Option<u32>, Option<String>, Option<String>)> =
            mgr.ptys.lock().iter().map(|(id, p)| (id.clone(), p.pid, p.tmux.clone(), p.tmux_socket.clone())).collect();
        if roots.is_empty() {
            continue;
        }
        let procs = discover::ProcTable::snapshot();
        let claude = discover::claude_pid_files();
        // one `tmux list-panes -a` per distinct server in use
        let mut panes: std::collections::HashMap<(Option<String>, String), u32> = Default::default();
        let mut sockets: Vec<Option<String>> = roots.iter().filter(|r| r.2.is_some()).map(|r| r.3.clone()).collect();
        sockets.sort();
        sockets.dedup();
        for sock in sockets {
            for (pid, name) in discover::tmux_pane_pids(&sock) {
                panes.insert((sock.clone(), name), pid);
            }
        }
        let out: Vec<AgentInfo> = roots
            .into_iter()
            .filter_map(|(id, pid, tmux, sock)| {
                let root = match tmux {
                    Some(t) => panes.get(&(sock, t)).copied(),
                    None => pid,
                }?;
                discover::live_agent_under(root, &procs, &claude).map(|live| AgentInfo { id, live, usage: None })
            })
            .collect();
        let mut out = out;
        let mut live_sids = std::collections::HashSet::new();
        for a in out.iter_mut() {
            if let (Some(sid), Some(kind)) = (a.live.session_id.clone(), a.live.kind.clone()) {
                a.usage = tracker.update(&kind, &sid, &prices);
                live_sids.insert(sid);
            }
        }
        tracker.retain(&live_sids);
        let _ = app.emit("agent-info", out);
      }
    });
}

/// Headless helpers: `tyotor list` prints the name <-> session map,
/// `tyotor import` prints running Claude sessions as JSON.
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
            println!("{:<14} {:<14} {:<12} {:<26} {:<9} {:<38} {:<24} {}", "WORKSPACE", "PROJECT", "GROUP", "NAME", "PROFILE", "SESSION ID", "TMUX", "CWD");
            for i in headless::ordered(&v) {
                let s = &v["sessions"][i];
                let g = |k: &str| s[k].as_str().unwrap_or("").to_string();
                println!(
                    "{:<14} {:<14} {:<12} {:<26} {:<9} {:<38} {:<24} {}",
                    ws.get(&g("workspaceId")).cloned().unwrap_or_default(),
                    headless::project_name(&v, &g("projectId")),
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
            headless::attach_by_name(args.get(2).map(String::as_str).unwrap_or(""));
            true
        }
        Some("restore") => {
            headless::restore();
            true
        }
        Some("scan") => {
            scan::scan_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("remove") => {
            headless::remove_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("add") => {
            headless::add_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("usage") => {
            // meters for every live agent conversation (Claude + Codex), read-only
            let mut tr = usage::Tracker::new();
            let pr = usage::prices(&headless::load()["settings"]);
            let st = headless::load();
            let names: std::collections::HashMap<String, String> = st["sessions"].as_array().into_iter().flatten()
                .filter_map(|s| Some((s["sessionId"].as_str()?.to_string(), s["name"].as_str()?.to_string()))).collect();
            println!("{:<34} {:<18} {:>7} {:>10} {:>9}", "AGENT", "MODEL", "CTX", "TODAY TOK", "≈$ TODAY");
            let mut tot = 0.0;
            for f in discover::claude_pid_files().values() {
                if let Some(u) = tr.update("claude", &f.session_id, &pr) {
                    tot += u.today_cost.unwrap_or(0.0);
                    println!("{:<34} {:<18} {:>6.0}% {:>10} {:>9}", names.get(&f.session_id).cloned().unwrap_or_else(|| f.session_id[..8].to_string()),
                        u.model, u.ctx_pct, u.today_tokens, u.today_cost.map(|c| format!("{c:.2}")).unwrap_or("?".into()));
                }
            }
            println!("total ≈ ${tot:.2} today (API-equivalent estimate; edit settings.prices)");
            true
        }
        Some("peek") => {
            extras::peek_cli(args.get(2).map(String::as_str).unwrap_or(""));
            true
        }
        Some("poke") => {
            // wake command of the `parley notify` sidecar: refresh rooms now
            let _ = ctl::request(serde_json::json!({"cmd": "rooms-changed", "room": args.get(2)}));
            true
        }
        Some("send") => {
            if !headless::send_cli(args.get(2..).unwrap_or(&[])) {
                std::process::exit(1);
            }
            true
        }
        Some("statusline") => {
            limits::statusline_cli();
            true
        }
        Some("notify") => {
            extras::notify_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("search") => {
            search::search_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("rec") => {
            rec::rec_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("play") => {
            rec::play_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("--version") | Some("-V") | Some("version") => {
            println!("tyotor {VERSION} ({BUILD})");
            if let Ok(p) = ctl::request(serde_json::json!({"cmd": "ping"})) {
                let b = p["build"].as_str().unwrap_or("an older build without a version");
                println!("running window: {b}{}", if b == BUILD { "" } else { "  <- not this build; run `tyotor restart`" });
            }
            true
        }
        Some(c @ ("quit" | "restart")) => {
            match ctl::request(serde_json::json!({"cmd": "ping"})) {
                Err(_) => println!("Tyotor is not running"),
                Ok(p) => {
                    let caps: Vec<String> = serde_json::from_value(p["caps"].clone()).unwrap_or_default();
                    if caps.iter().any(|x| x == "quit") {
                        let _ = ctl::request(serde_json::json!({"cmd": c}));
                        println!("asked Tyotor to {c} (agents under tmux keep running)");
                    } else {
                        println!("the running Tyotor is an older build without `{c}`: stop it once with  pkill -x tyotor  (agents under tmux keep running), then start it again");
                    }
                }
            }
            true
        }
        Some("boxes") => {
            remote::boxes_cli(args.get(2..).unwrap_or(&[]));
            true
        }
        Some("daemon") => {
            sched::daemon();
            true
        }
        Some("console") => {
            headless::console();
            true
        }
        Some("remote") => {
            headless::remote();
            true
        }
        Some("--help") | Some("-h") => {
            println!("tyotor                   launch the GUI\ntyotor --quick           show / hide the drop-down quick terminal (bind it to a global hotkey in your desktop's keyboard settings)\ntyotor --version         this build, and the build of the running window\ntyotor quit | restart    close every window of the running Tyotor (agents under tmux keep running) / and start the build on disk\ntyotor restore           start every autostart agent under tmux (no GUI; e.g. at login)\ntyotor daemon            run scheduled prompts while no window is open (started for you in the `scheduler` tmux session)\ntyotor remote            open the supervisor console (use over ssh / Reach)\ntyotor console           the console itself (numbered menu)\ntyotor add --project P --name N [--sid ID] [--handle H] [--cwd D] [--group G] [--rooms a,b] [--args '...'] [--job '…'] [--start]\n                         put an agent on the deck: with --sid an existing conversation, without it a new agent (--job is its first prompt)\ntyotor send <agent> <text…>   type a prompt into a running agent and press Enter (name, handle or session id)\ntyotor scan --all [--hibernate] [--apply]   every conversation on this machine (unmatched → Default workspace)\ntyotor scan --dir D --project P [--since 14d] [--rooms a,b] [--args '…'] [--apply]\n                         find agent conversations under D, name them, infer handles, add to P\ntyotor remove --sid ID | --name N    take an entry off the deck (no process stopped, conversation kept)\ntyotor search <text> [--since 30d] [--dir D] [--tools] [--regex] [--json]\n                         full-text search over every conversation on this machine\ntyotor boxes <host>…     tmux sessions / Tyotor agents on other machines (what 'Remote box… (ssh)' lists)\ntyotor play [agent|file] [--speed 2] [--list]   replay a recorded session (agents with ⏺ Record on)\ntyotor peek <name|sid>   what a conversation is about (title, first/last prompts)\ntyotor notify [msg]      from an agent hook: flag this pane + desktop notification\ntyotor list           print workspace/group/name/session table\ntyotor attach <name>  attach to an agent's tmux session (ssh-friendly)\ntyotor import         print running agent sessions (JSON)\n\nstate: {}", state_path().display());
            true
        }
        // a mistyped or not-yet-existing command must never fall through to "open a window"
        Some(x) if !x.starts_with('-') => {
            eprintln!("tyotor: unknown command '{x}' (tyotor --help lists them)");
            std::process::exit(2);
        }
        _ => false,
    }
}

/// `tyotor [--workspace NAME | --project NAME | --new]` window request, from argv.
fn window_request() -> serde_json::Value {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut req = serde_json::json!({"cmd": "open-window"});
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--workspace" | "-w" => req["workspace"] = serde_json::json!(it.next()),
            "--project" | "-p" => req["project"] = serde_json::json!(it.next()),
            "--new" => req["new"] = serde_json::json!(true),
            "--quick" => req["quick"] = serde_json::json!(true),
            _ => {}
        }
    }
    // the desktop we were launched on (X11), so the window opens here
    if let Some(d) = std::process::Command::new("xdotool")
        .arg("get_desktop")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<i64>().ok())
    {
        req["desktop"] = serde_json::json!(d);
    }
    req
}

static LAUNCH_REQ: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();

/// The window request this process was started with (handled by the main window on boot).
#[tauri::command]
fn launch_request() -> serde_json::Value {
    LAUNCH_REQ.get().cloned().unwrap_or_default()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// An app started from Finder / the Dock gets a minimal PATH (no Homebrew): tmux would not be found.
#[cfg(target_os = "macos")]
fn fix_path() {
    let cur = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<String> = cur.split(':').filter(|s| !s.is_empty()).map(String::from).collect();
    let home = dirs::home_dir().unwrap_or_default();
    for extra in ["/opt/homebrew/bin".to_string(), "/usr/local/bin".to_string(), home.join(".local/bin").display().to_string()] {
        if !parts.contains(&extra) && std::path::Path::new(&extra).is_dir() {
            parts.push(extra);
        }
    }
    std::env::set_var("PATH", parts.join(":"));
}
#[cfg(not(target_os = "macos"))]
fn fix_path() {}

// ---------------------------------------------------------------- version / quit / restart

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD: &str = env!("TYOTOR_BUILD");

#[cfg(unix)]
fn file_id(p: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}
#[cfg(not(unix))]
fn file_id(p: &std::path::Path) -> Option<(u64, u64)> {
    std::fs::metadata(p).ok().map(|m| (m.len(), 0))
}

/// The binary this process was started from, and what file that was at the time.
static STARTED_FROM: std::sync::OnceLock<(std::path::PathBuf, Option<(u64, u64)>)> = std::sync::OnceLock::new();

fn started_from() -> &'static (std::path::PathBuf, Option<(u64, u64)>) {
    STARTED_FROM.get_or_init(|| {
        let p = std::env::current_exe().unwrap_or_default();
        let id = file_id(&p);
        (p, id)
    })
}

/// A newer build has replaced the binary on disk since this process started.
pub fn stale() -> bool {
    let (p, id) = started_from();
    id.is_some() && file_id(p) != *id
}

#[tauri::command]
fn app_info() -> serde_json::Value {
    serde_json::json!({ "version": VERSION, "build": BUILD, "stale": stale() })
}

/// Leave (agents under tmux keep running). With `restart`, the binary now on disk starts
/// a moment later, once this instance has released the control socket.
pub fn quit(app: &AppHandle, restart: bool) {
    if restart {
        let exe = started_from().0.display().to_string();
        let _ = std::process::Command::new("sh")
            .args(["-c", "sleep 1.5; exec \"$0\"", &exe])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    app.exit(0);
}

#[tauri::command]
fn app_quit(app: AppHandle, restart: bool) {
    quit(&app, restart);
}

pub fn run() {
    fix_path();
    started_from();
    if cli() {
        return;
    }
    // Single instance: if Tyotor is already running, ask it for a window on this desktop.
    let req = window_request();
    if let Ok(pong) = ctl::request(serde_json::json!({"cmd": "ping"})) {
        let caps: Vec<String> = serde_json::from_value(pong["caps"].clone()).unwrap_or_default();
        if !caps.iter().any(|c| c == "open-window") {
            let msg = "Tyotor is already running, but it's an older build that can't open windows on request. Close all Tyotor windows (agents keep running in tmux) and start it again.";
            eprintln!("tyotor: {msg}");
            extras::desktop_notify("Tyotor".into(), msg.into());
            return;
        }
        match ctl::request(req.clone()) {
            Ok(_) => {
                eprintln!("tyotor: asked the running instance for a window on this desktop");
                return;
            }
            Err(e) => eprintln!("tyotor: running instance didn't answer ({e}); starting anyway"),
        }
    }
    let _ = LAUNCH_REQ.set(req);
    let mgr = Arc::new(PtyManager::default());
    tauri::Builder::default()
        .manage(mgr.clone())
        .setup(move |app| {
            spawn_watcher(app.handle().clone(), mgr.clone());
            // Parley leases (TTL 600 s): renew every 90 s, tell the UI when a pane's
            // identity becomes (un)verified
            let hb = app.handle().clone();
            let _ = std::thread::Builder::new().name("parley-hb".into()).stack_size(256 * 1024).spawn(move || loop {
                std::thread::sleep(Duration::from_secs(90));
                let changed = parley::heartbeat_tick();
                if !changed.is_empty() {
                    let _ = hb.emit("parley-identity", changed.into_iter().map(|(id, verified)| serde_json::json!({"id": id, "verified": verified})).collect::<Vec<_>>());
                }
            });
            ctl::serve(app.handle().clone());
            // live Parley pushes (best-effort); killed when the window closes
            if let Some(child) = parley::start_push_sidecar() {
                app.manage(parking_lot::Mutex::new(Some(child)));
            }
            // the supervisor console session, so remote access is always one `tyotor remote` away
            let st = headless::load();
            remote::install_bundled(st["settings"]["reachTransport"] != serde_json::json!(false));
            if st["settings"]["backend"].as_str().unwrap_or("tmux") == "tmux" {
                let set = headless::settings(&st);
                headless::ensure_supervisor(&set);
                headless::ensure_scheduler(&st, &set);
                headless::ensure_reach_entry(&st, &set);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_state,
            save_state,
            launch_request,
            extras::find_project_dir,
            import_running,
            home_dir,
            debug_log,
            pty::pty_spawn,
            pty::pty_write,
            pty::pty_resize,
            pty::pty_kill,
            pty::pty_rebind,
            pty::pty_unbind,
            extras::win_desktop_get,
            extras::win_desktop_set,
            extras::desktop_count,
            pty::tmux_rename,
            pty::reach_sync,
            pty::tmux_list,
            parley::parley_rooms,
            parley::parley_setup_status,
            parley::parley_install,
            parley::parley_enroll,
            parley::parley_agent_meta,
            parley::parley_say,
            extras::desktop_notify,
            extras::attention_emit,
            extras::terminator_layouts,
            extras::tmux_prompt_jump,
            extras::session_peek,
            extras::session_last_reply,
            limits::limits,
            search::search_conversations,
            rec::record_set,
            app_info,
            app_quit,
            remote::remote_hosts,
            remote::remote_list,
            remote::remote_transports,
            worktree::git_info,
            worktree::git_changes,
            worktree::worktree_add,
            worktree::worktree_status,
            worktree::worktree_merge,
            worktree::worktree_remove,
            extras::tmux_search,
            extras::tmux_mouse,
            extras::claude_bg_jobs,
            extras::clipboard_write,
            extras::clipboard_read,
            extras::clipboard_image_save,
        ])
        .on_window_event(|win, ev| {
            // Pop-out windows come and go; only the main window ends the app.
            if let (tauri::WindowEvent::Destroyed, "main") = (ev, win.label()) {
                let mgr = win.state::<Arc<PtyManager>>();
                // pty-backed agents die with us (transcripts are on disk, resume restores them);
                // tmux-backed agents keep running — only our attached clients go away.
                mgr.ptys.lock().clear();
                if let Some(m) = win.try_state::<parking_lot::Mutex<Option<std::process::Child>>>() {
                    if let Some(mut c) = m.lock().take() {
                        let _ = c.kill();
                    }
                }
                win.app_handle().exit(0);
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Tyotor");
}
