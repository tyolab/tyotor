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
}

/// gw/token from explicit settings, else the box's `~/.config/parley/hook.env`
/// (written by `parley enroll`).
fn creds(gw: Option<String>, token: Option<String>) -> Option<(String, String)> {
    let mut env: HashMap<String, String> = HashMap::new();
    if let Ok(t) = std::fs::read_to_string(dirs::config_dir()?.join("parley").join("hook.env")) {
        for l in t.lines() {
            if let Some((k, v)) = l.trim().trim_start_matches("export ").split_once('=') {
                env.insert(k.trim().into(), v.trim().trim_matches(|c| c == '"' || c == '\'').into());
            }
        }
    }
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
        for h in handles {
            if let Ok(v) = get(&http, &format!("{gw}/rooms"), &token, &h) {
                snap.agents.insert(h, v["conversations"].as_array().cloned().unwrap_or_default());
            }
        }
        snap.ok = true;
        snap
    })
    .await
    .unwrap_or_default()
}
