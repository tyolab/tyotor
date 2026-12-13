//! Read-only Parley integration: which rooms each deck agent is actually in, with
//! unread counts. Uses `GET /rooms` (per agent handle) and `GET /rooms-all`; both are
//! pure SELECTs on the gateway and never advance anyone's read cursor.
//! Joining/leaving is left to the agents themselves (or Parley's own settings).

use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RoomsSnapshot {
    pub ok: bool,
    pub error: Option<String>,
    pub gw: Option<String>,
    /// handle -> [{conv, unread}]
    pub agents: HashMap<String, Vec<serde_json::Value>>,
    /// every room: {conv, title, members, messages}
    pub rooms: Vec<serde_json::Value>,
    /// the box this token belongs to (from /box/rooms or /whoami)
    #[serde(rename = "box")]
    pub box_id: Option<String>,
    /// handle -> matched (false = Parley downgraded it to the bare box id)
    pub identity: HashMap<String, bool>,
    /// true when the batched GET /box/rooms was used
    pub batched: bool,
}

/// handle -> matched, cached: identity can't change for a given handle+token.
static WHOAMI: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, bool>>> = std::sync::OnceLock::new();

pub fn read_env_file(name: &str) -> HashMap<String, String> {
    let mut env = HashMap::new();
    if let Some(d) = dirs::config_dir() {
        if let Ok(t) = std::fs::read_to_string(d.join("parley").join(name)) {
            for l in t.lines() {
                if let Some((k, v)) = l.trim().trim_start_matches("export ").split_once('=') {
                    env.insert(k.trim().to_string(), v.trim().trim_matches(|c| c == '"' || c == '\'').to_string());
                }
            }
        }
    }
    env
}

/// gw/token from explicit settings, else the box's `~/.config/parley/hook.env`
/// (written by `parley enroll`).
fn creds(gw: Option<String>, token: Option<String>) -> Option<(String, String)> {
    let env = read_env_file("hook.env");
    let gw = gw.filter(|s| !s.is_empty()).or_else(|| env.get("PARLEY_GW").cloned())?;
    let token = token.filter(|s| !s.is_empty()).or_else(|| env.get("PARLEY_TOKEN").cloned())?;
    Some((gw.trim_end_matches('/').to_string(), token))
}

fn get(agent: &ureq::Agent, url: &str, token: &str, handle: &str) -> Result<serde_json::Value, String> {
    agent
        .get(url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-Parley-Agent", handle)
        .call()
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn parley_rooms(handles: Vec<String>, gw: Option<String>, token: Option<String>) -> RoomsSnapshot {
    tauri::async_runtime::spawn_blocking(move || {
        let Some((gw, token)) = creds(gw, token) else {
            return RoomsSnapshot { error: Some("no Parley credentials (settings or ~/.config/parley/hook.env)".into()), ..Default::default() };
        };
        let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).build();
        let mut snap = RoomsSnapshot { gw: Some(gw.clone()), ..Default::default() };
        let probe = handles.first().cloned().unwrap_or_else(|| "tyotor".into());
        match get(&http, &format!("{gw}/rooms-all"), &token, &probe) {
            Ok(v) => snap.rooms = v["conversations"].as_array().cloned().unwrap_or_default(),
            Err(e) => {
                snap.error = Some(e);
                return snap;
            }
        }
        // Parley >= 0.3.0: one read-only call for the whole box; else per handle.
        match get(&http, &format!("{gw}/box/rooms"), &token, &probe) {
            Ok(v) if v["agents"].is_object() => {
                snap.batched = true;
                snap.box_id = v["box"].as_str().map(String::from);
                for h in &handles {
                    let rooms = v["agents"][h].as_array().cloned().unwrap_or_default();
                    snap.agents.insert(h.clone(), rooms);
                }
            }
            _ => {
                for h in &handles {
                    if let Ok(v) = get(&http, &format!("{gw}/rooms"), &token, h) {
                        snap.agents.insert(h.clone(), v["conversations"].as_array().cloned().unwrap_or_default());
                    }
                }
            }
        }
        // identity self-check, once per handle
        let cache = WHOAMI.get_or_init(Default::default);
        for h in &handles {
            let known = cache.lock().get(h).copied();
            let m = match known {
                Some(m) => Some(m),
                None => get(&http, &format!("{gw}/whoami"), &token, h).ok().and_then(|v| {
                    if snap.box_id.is_none() {
                        snap.box_id = v["box"].as_str().map(String::from);
                    }
                    v["matched"].as_bool()
                }),
            };
            if let Some(m) = m {
                cache.lock().insert(h.clone(), m);
                snap.identity.insert(h.clone(), m);
            }
        }
        snap.ok = true;
        snap
    })
    .await
    .unwrap_or_default()
}


/// Live push: run Parley's reference subscriber (`parley notify`, tyomq) as a sidecar
/// whose wake command pokes the GUI, which then refreshes rooms immediately (the 30s
/// poll stays as reconcile). Needs the `parley` CLI and ~/.config/parley/notify.env.
pub fn start_push_sidecar() -> Option<std::process::Child> {
    let env = read_env_file("notify.env");
    if env.get("PARLEY_TRANSPORT").map(String::as_str).unwrap_or("") == "" {
        return None;
    }
    let parley = which("parley")?;
    let exe = std::env::current_exe().ok()?.display().to_string();
    let hook = read_env_file("hook.env");
    let mut c = std::process::Command::new(parley);
    c.args(["notify", "--all-rooms", "--debounce", "2", "--wake-cmd", &format!("{} poke {{room}}", crate::pty::sh_quote(&exe))]);
    if let Some(b) = hook.get("PARLEY_AGENT").filter(|b| !b.is_empty()) {
        c.args(["--box", b]);
    }
    c.envs(hook.iter().chain(env.iter()));
    c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // die with Tyotor even if it's killed (no orphaned subscribers)
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::process::CommandExt;
        extern "C" {
            fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
        }
        c.pre_exec(|| {
            prctl(1 /* PR_SET_PDEATHSIG */, 15 /* SIGTERM */, 0, 0, 0);
            Ok(())
        });
    }
    c.spawn().ok()
}

fn which(bin: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")?.to_str()?.split(':').map(|d| std::path::Path::new(d).join(bin)).find(|p| p.is_file())
}


/// Blocking: every handle on this box → its rooms (GET /box/rooms). Empty if unreachable.
pub fn box_rooms_blocking() -> (Option<String>, HashMap<String, Vec<String>>) {
    let Some((gw, token)) = creds(None, None) else { return (None, HashMap::new()) };
    let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).build();
    let Ok(v) = get(&http, &format!("{gw}/box/rooms"), &token, "tyotor") else { return (None, HashMap::new()) };
    let map = v["agents"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(h, rs)| (h.clone(), rs.as_array().into_iter().flatten().filter_map(|r| r["conv"].as_str().map(String::from)).collect()))
                .collect()
        })
        .unwrap_or_default();
    (v["box"].as_str().map(String::from), map)
}
