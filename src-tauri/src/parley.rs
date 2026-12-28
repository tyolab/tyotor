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

/// What `parley enroll` wrote for this box: `hook.env` (older setups), else `parley.env`
/// (the file a plain `parley enroll` writes today).
pub fn hook_env() -> HashMap<String, String> {
    let env = read_env_file("hook.env");
    if env.contains_key("PARLEY_GW") { env } else { read_env_file("parley.env") }
}

/// gw/token from explicit settings, else the box's Parley env file (written by `parley enroll`).
fn creds(gw: Option<String>, token: Option<String>) -> Option<(String, String)> {
    let env = hook_env();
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
            return RoomsSnapshot { error: Some("Parley is not set up on this machine".into()), ..Default::default() };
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
                    let rooms = v["agents"][h].as_array().cloned().unwrap_or_else(|| sibling_rooms(&v["agents"], h));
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
    let hook = hook_env();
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
    let path = std::env::var_os("PATH").and_then(|p| p.into_string().ok()).unwrap_or_default();
    path.split(':')
        .map(std::path::PathBuf::from)
        // a desktop launcher's PATH often lacks the per-user bin folders that pipx / uv / pip install into
        .chain(dirs::home_dir().into_iter().flat_map(|h| [h.join(".local/bin"), h.join(".cargo/bin")]))
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

// ---- first-time setup (the "Set up Parley" dialog)

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatus {
    /// path of the `parley` command, if installed
    cli: Option<String>,
    /// this machine has gateway credentials (settings or the env file `parley enroll` writes)
    configured: bool,
    gw: Option<String>,
    /// suggested machine id: the host name
    box_name: String,
    /// what "Install" would run, e.g. "pipx install parley-agents"; none = no installer found
    installer: Option<String>,
}

fn installer() -> Option<Vec<String>> {
    let v = |a: &[&str]| Some(a.iter().map(|s| s.to_string()).collect());
    if let Some(p) = which("pipx") {
        return v(&[&p.display().to_string(), "install", "parley-agents"]);
    }
    if let Some(p) = which("uv") {
        return v(&[&p.display().to_string(), "tool", "install", "parley-agents"]);
    }
    let py = which("python3")?.display().to_string();
    v(&[&py, "-m", "pip", "install", "--user", "parley-agents"])
}

fn host_name() -> String {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()))
        .unwrap_or_default();
    let short = raw.trim().split('.').next().unwrap_or("").to_lowercase();
    short.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect()
}

fn run_captured(mut c: std::process::Command) -> Result<String, String> {
    let out = c.stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string();
    if out.status.success() { Ok(text) } else { Err(if text.is_empty() { format!("failed ({})", out.status) } else { text }) }
}

#[tauri::command]
pub fn parley_setup_status(gw: Option<String>, token: Option<String>) -> SetupStatus {
    let cr = creds(gw, token);
    SetupStatus {
        cli: which("parley").map(|p| p.display().to_string()),
        configured: cr.is_some(),
        gw: cr.map(|c| c.0),
        box_name: host_name(),
        installer: installer().map(|v| {
            let mut v = v;
            v[0] = std::path::Path::new(&v[0]).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            v.join(" ")
        }),
    }
}

/// Install the `parley` command for this user (pipx, else uv, else pip --user).
#[tauri::command]
pub async fn parley_install() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let argv = installer().ok_or("no installer found: install pipx (or uv, or python3 with pip) first")?;
        let mut c = std::process::Command::new(&argv[0]);
        c.args(&argv[1..]);
        let out = run_captured(c)?;
        if which("parley").is_none() {
            return Err(format!("{out}\n\nthe install finished but no `parley` command was found in PATH or ~/.local/bin"));
        }
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Enrol this machine at a gateway with its join code (`parley enroll`): writes the env file Tyotor
/// reads, the Parley tools into Claude Code's config, and Claude Code's Stop hook.
#[tauri::command]
pub async fn parley_enroll(gw: String, join_code: String, box_name: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let cli = which("parley").ok_or("the parley command is not installed")?;
        let mut c = std::process::Command::new(cli);
        // the join code goes through the environment so it never shows in the process list
        c.args(["enroll", "--gw", gw.trim().trim_end_matches('/'), "--box", box_name.trim()]).env("PARLEY_JOIN_CODE", join_code.trim());
        run_captured(c)
    })
    .await
    .map_err(|e| e.to_string())?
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

// ---------------------------------------------------------------- identity check-in (Parley >= 0.3.1)
//
// Parley is the identity authority: before an agent process starts, Tyotor claims its
// stable `real_id` (lease, ~10 min) and gets the per-run handle `<real_id>#<badge>` to
// export as PARLEY_AGENT. Leases are kept alive by `heartbeat_tick` and dropped on stop.

/// 'work3-agent-ai#6' -> 'work3-agent-ai' (a slug never contains '#').
pub fn strip_badge(handle: &str) -> &str {
    match handle.rsplit_once('#') {
        Some((base, n)) if !base.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => handle,
    }
}

/// A fresh badge has no membership rows until its first contact with Parley (it then
/// inherits its real_id's rooms). Until then show the newest sibling badge's rooms.
fn sibling_rooms(agents: &serde_json::Value, handle: &str) -> Vec<serde_json::Value> {
    let rid = strip_badge(handle);
    agents
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| strip_badge(k) == rid)
        .max_by_key(|(k, _)| k.rsplit_once('#').and_then(|(_, n)| n.parse::<u64>().ok()).unwrap_or(0))
        .and_then(|(_, v)| v.as_array().cloned())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    /// Parley confirmed the claim (false = gateway unreachable/refused; stored handle used)
    pub verified: bool,
    /// handle to export as PARLEY_AGENT (set when verified)
    pub handle: Option<String>,
    pub real_id: String,
    pub negotiated: bool,
    /// legacy_handle was delivered: the caller clears it
    pub legacy_sent: bool,
    pub error: Option<String>,
}

#[derive(Clone)]
struct Lease {
    real_id: String,
    name: String,
    job: Option<String>,
    verified: bool,
    gw: Option<String>,
    token: Option<String>,
}

/// pane id (session id) -> lease, for the heartbeat
static LEASES: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, Lease>>> = std::sync::OnceLock::new();
/// After a failed call, skip check-ins until this instant: restoring 40 agents must not
/// wait 40 timeouts when the gateway is down.
static DOWN_UNTIL: parking_lot::Mutex<Option<std::time::Instant>> = parking_lot::Mutex::new(None);
const CHECKIN_TIMEOUT: Duration = Duration::from_secs(2);
const DOWN_BACKOFF: Duration = Duration::from_secs(30);

fn leases() -> &'static parking_lot::Mutex<HashMap<String, Lease>> {
    LEASES.get_or_init(Default::default)
}

fn send(method: &str, path: &str, body: serde_json::Value, gw: &Option<String>, token: &Option<String>) -> Result<serde_json::Value, String> {
    let (gw, token) = creds(gw.clone(), token.clone()).ok_or("no Parley credentials")?;
    if DOWN_UNTIL.lock().map(|t| std::time::Instant::now() < t).unwrap_or(false) {
        return Err("Parley unreachable (backing off)".into());
    }
    let http = ureq::AgentBuilder::new().timeout(CHECKIN_TIMEOUT).build();
    let res = http.request(method, &format!("{gw}{path}")).set("Authorization", &format!("Bearer {token}")).send_json(body);
    match res {
        Ok(r) => {
            *DOWN_UNTIL.lock() = None;
            r.into_json().map_err(|e| e.to_string())
        }
        // the gateway answered: it's up, it just refused this request
        Err(ureq::Error::Status(code, r)) => Err(format!("{code}: {}", r.into_string().unwrap_or_default().trim())),
        Err(e) => {
            *DOWN_UNTIL.lock() = Some(std::time::Instant::now() + DOWN_BACKOFF);
            Err(e.to_string())
        }
    }
}

/// Post to a room as this box's own "tyotor" identity (output triggers). Joins if needed.
#[tauri::command]
pub async fn parley_say(room: String, body: String, gw: Option<String>, token: Option<String>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (gw, token) = creds(gw, token).ok_or("no Parley credentials")?;
        let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).build();
        let res = http
            .post(&format!("{gw}/rooms/{room}/messages"))
            .set("Authorization", &format!("Bearer {token}"))
            .set("X-Parley-Agent", "tyotor")
            .send_json(serde_json::json!({"body": body, "join": true}));
        match res {
            Ok(r) => {
                let v: serde_json::Value = r.into_json().map_err(|e| e.to_string())?;
                if v["ok"] == serde_json::Value::Bool(false) { Err(v["reason"].as_str().unwrap_or("refused").to_string()) } else { Ok(()) }
            }
            Err(ureq::Error::Status(code, r)) => Err(format!("{code}: {}", r.into_string().unwrap_or_default().trim())),
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Is Parley configured on this box at all? (No credentials = no check-in, no chip.)
pub fn configured(gw: &Option<String>, token: &Option<String>) -> bool {
    creds(gw.clone(), token.clone()).is_some()
}

pub struct Claim<'a> {
    pub pane_id: &'a str,
    pub real_id: &'a str,
    pub name: &'a str,
    pub job: Option<&'a str>,
    pub legacy_handle: Option<&'a str>,
    pub gw: &'a Option<String>,
    pub token: &'a Option<String>,
}

/// Blocking (<= 2 s). Claims the real_id for this pane and records the lease for heartbeats.
pub fn checkin(c: &Claim) -> Identity {
    let mut body = serde_json::json!({"real_id": c.real_id, "name": c.name, "pane_id": c.pane_id});
    if let Some(j) = c.job.filter(|j| !j.is_empty()) {
        body["job_description"] = j.into();
    }
    if let Some(l) = c.legacy_handle.filter(|l| !l.is_empty()) {
        body["legacy_handle"] = l.into();
    }
    let mut id = Identity { real_id: c.real_id.to_string(), ..Default::default() };
    match send("POST", "/checkin", body, c.gw, c.token) {
        Ok(v) => match (v["handle"].as_str(), v["real_id"].as_str()) {
            (Some(h), Some(r)) => {
                id.verified = true;
                id.handle = Some(h.to_string());
                id.real_id = r.to_string();
                id.negotiated = v["negotiated"].as_bool().unwrap_or(false);
                id.legacy_sent = c.legacy_handle.is_some_and(|l| !l.is_empty());
            }
            _ => id.error = Some(format!("unexpected /checkin reply: {v}")),
        },
        Err(e) => id.error = Some(e),
    }
    leases().lock().insert(
        c.pane_id.to_string(),
        Lease { real_id: id.real_id.clone(), name: c.name.to_string(), job: c.job.map(String::from), verified: id.verified, gw: c.gw.clone(), token: c.token.clone() },
    );
    id
}

/// A pane whose agent is already running (reattach): keep its lease alive from now on.
/// The first heartbeat registers it with Parley if it isn't known there yet.
pub fn track(pane_id: &str, real_id: &str, name: &str, job: Option<&str>, gw: &Option<String>, token: &Option<String>) {
    leases().lock().entry(pane_id.to_string()).or_insert(Lease {
        real_id: real_id.to_string(),
        name: name.to_string(),
        job: job.map(String::from),
        verified: true,
        gw: gw.clone(),
        token: token.clone(),
    });
}

/// Give the lease back (agent stopped / hibernated). Never blocks the caller.
pub fn release(pane_id: &str) {
    if let Some(l) = leases().lock().remove(pane_id) {
        let pane = pane_id.to_string();
        std::thread::spawn(move || {
            let _ = send("POST", "/release", serde_json::json!({"real_id": l.real_id, "pane_id": pane}), &l.gw, &l.token);
        });
    }
}

/// Headless release: no lease table in a one-shot CLI process.
pub fn release_blocking(real_id: &str, pane_id: &str, gw: &Option<String>, token: &Option<String>) {
    if configured(gw, token) {
        let _ = send("POST", "/release", serde_json::json!({"real_id": real_id, "pane_id": pane_id}), gw, token);
    }
}

/// Renew every lease (call every ~90 s; TTL is 600 s). Returns panes whose verified
/// state changed: (pane id, verified).
pub fn heartbeat_tick() -> Vec<(String, bool)> {
    let snap: Vec<(String, Lease)> = leases().lock().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut changed = vec![];
    for (pane, l) in snap {
        let beat = if l.verified {
            send("POST", "/heartbeat", serde_json::json!({"real_id": l.real_id, "pane_id": pane}), &l.gw, &l.token)
                .map(|v| v["ok"].as_bool().unwrap_or(false))
        } else {
            Ok(false)
        };
        let ok = match beat {
            Ok(true) => true,
            // unknown to Parley, lease lost, or never verified: claim it again. The agent keeps
            // the handle it was started with (same real_id), so only the lease matters here.
            Ok(false) => {
                let mut body = serde_json::json!({"real_id": l.real_id, "name": l.name, "pane_id": pane});
                if let Some(j) = l.job.as_deref().filter(|j| !j.is_empty()) {
                    body["job_description"] = j.into();
                }
                // a negotiated answer means another pane holds this real_id: not ours
                matches!(send("POST", "/checkin", body, &l.gw, &l.token), Ok(v) if v["real_id"].as_str() == Some(l.real_id.as_str()))
            }
            // gateway unreachable: a held lease is good for its TTL and the agent's identity
            // doesn't change, so don't flag every pane on a network blip
            Err(_) => l.verified,
        };
        if ok != l.verified {
            if let Some(cur) = leases().lock().get_mut(&pane) {
                cur.verified = ok;
                changed.push((pane, ok));
            }
        }
    }
    changed
}

/// Name / job edited in Tyotor (authoritative): mirror to Parley.
#[tauri::command]
pub async fn parley_agent_meta(id: String, real_id: String, name: String, job: Option<String>, gw: Option<String>, token: Option<String>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(l) = leases().lock().get_mut(&id) {
            l.name = name.clone();
            l.job = job.clone();
        }
        let mut body = serde_json::json!({"name": name});
        if let Some(j) = job.filter(|j| !j.is_empty()) {
            body["job_description"] = j.into();
        }
        send("PUT", &format!("/agents/{real_id}"), body, &gw, &token).map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_is_stripped_only_when_numeric() {
        assert_eq!(strip_badge("work3-agent-ai#6"), "work3-agent-ai");
        assert_eq!(strip_badge("work3-agent-ai"), "work3-agent-ai");
        assert_eq!(strip_badge("work3"), "work3");
        assert_eq!(strip_badge("odd#name"), "odd#name");
        assert_eq!(strip_badge("x#"), "x#");
    }

    #[test]
    fn fresh_badge_borrows_newest_sibling_rooms() {
        let agents = serde_json::json!({
            "work3-agent-ai#2": [{"conv": "old", "unread": 0}],
            "work3-agent-ai#6": [{"conv": "tyotor", "unread": 3}],
            "work3-agent-air#9": [{"conv": "other", "unread": 0}],
        });
        let r = sibling_rooms(&agents, "work3-agent-ai#7");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["conv"], "tyotor");
        assert!(sibling_rooms(&agents, "work3-agent-zz#1").is_empty());
    }
}
