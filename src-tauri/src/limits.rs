//! Plan limits (5-hour and weekly windows) of Claude Code and Codex, for the status bar.
//!  - Claude Code hands its status-line command a JSON that includes `rate_limits`; `tyotor statusline`
//!    is such a command: it saves those numbers and prints nothing. Nothing is fetched from the network.
//!  - Codex writes `rate_limits` into its rollout files; the newest one is read (tail only).
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

#[derive(Serialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Win {
    pub pct: f64,
    /// unix seconds
    pub resets_at: Option<u64>,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Lim {
    pub five: Option<Win>,
    pub week: Option<Win>,
    /// when these numbers were reported, unix seconds
    pub at: u64,
}

#[derive(Serialize, Default)]
pub struct Limits {
    pub claude: Option<Lim>,
    pub codex: Option<Lim>,
    /// this program, for the status-line command
    pub exe: String,
}

fn claude_file() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("tyotor/limits-claude.json")
}

fn win(v: &Value, pct_keys: &[&str]) -> Option<Win> {
    let pct = pct_keys.iter().find_map(|k| v[*k].as_f64())?;
    let resets_at = v["resets_at"].as_u64().or_else(|| v["resets_at"].as_f64().map(|f| f as u64));
    Some(Win { pct, resets_at })
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `tyotor statusline`: Claude Code's status-line command. Saves the limits, prints nothing.
pub fn statusline_cli() {
    use std::io::Read;
    let mut s = String::new();
    if std::io::stdin().take(1 << 20).read_to_string(&mut s).is_err() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return };
    let rl = &v["rate_limits"];
    let keys = ["used_percentage", "utilization"];
    let (five, week) = (win(&rl["five_hour"], &keys), win(&rl["seven_day"], &keys));
    if five.is_none() && week.is_none() {
        return;
    }
    let out = serde_json::json!({ "five": five, "week": week, "at": now() });
    let f = claude_file();
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = f.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, out.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &f);
    }
}

fn claude() -> Option<Lim> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(claude_file()).ok()?).ok()?;
    Some(Lim { five: win(&v["five"], &["pct"]).map(|w| Win { resets_at: v["five"]["resetsAt"].as_u64(), ..w }), week: win(&v["week"], &["pct"]).map(|w| Win { resets_at: v["week"]["resetsAt"].as_u64(), ..w }), at: v["at"].as_u64().unwrap_or(0) })
}

fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).filter(|x| x.is_object()).or_else(|| m.values().find_map(|x| find_key(x, key))),
        _ => None,
    }
}

/// Newest sub-folders first (names are zero-padded dates).
fn subdirs_desc(d: &std::path::Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    v.sort();
    v.reverse();
    v
}

pub fn codex_in(root: &std::path::Path) -> Option<Lim> {
    use std::io::{Read, Seek, SeekFrom};
    // rollouts of the two most recent days, newest file first
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = vec![];
    'days: for y in subdirs_desc(root) {
        for m in subdirs_desc(&y) {
            for d in subdirs_desc(&m) {
                for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                        files.push((e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), p));
                    }
                }
                if files.len() >= 4 {
                    break 'days;
                }
            }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (mtime, p) in files.into_iter().take(4) {
        let Ok(mut file) = std::fs::File::open(&p) else { continue };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        const TAIL: u64 = 256 * 1024;
        if file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).is_err() {
            continue;
        }
        let mut buf = Vec::new();
        let _ = file.take(TAIL).read_to_end(&mut buf);
        let txt = String::from_utf8_lossy(&buf);
        for line in txt.lines().rev().filter(|l| l.contains("\"rate_limits\":{")) {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            let Some(rl) = find_key(&v, "rate_limits") else { continue };
            let (five, week) = (win(&rl["primary"], &["used_percent"]), win(&rl["secondary"], &["used_percent"]));
            if five.is_some() || week.is_some() {
                let at = mtime.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                return Some(Lim { five, week, at });
            }
        }
    }
    None
}

#[tauri::command]
pub async fn limits() -> Limits {
    let home = dirs::home_dir().unwrap_or_default();
    Limits { claude: claude(), codex: codex_in(&home.join(".codex/sessions")), exe: std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "tyotor".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_limits_from_newest_rollout() {
        let root = std::env::temp_dir().join(format!("tyotor-lim-{}", std::process::id()));
        let day = root.join("2026/12/30");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-a.jsonl"), "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":8.0,\"window_minutes\":300,\"resets_at\":1798519292},\"secondary\":{\"used_percent\":1.5,\"window_minutes\":10080,\"resets_at\":1799106092}}}}\n{\"type\":\"other\"}\n").unwrap();
        let l = codex_in(&root).unwrap();
        assert_eq!(l.five.as_ref().unwrap().pct, 8.0);
        assert_eq!(l.week.as_ref().unwrap().resets_at, Some(1799106092));
        let _ = std::fs::remove_dir_all(&root);
    }
}
