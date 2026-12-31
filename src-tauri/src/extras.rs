//! Borrowed-behaviour features (ideas from Terminator / Kitty / Ghostty, no code copied):
//!  - `tyotor notify`: agent "done / needs input" hooks -> attention + desktop notification
//!  - desktop notifications (notify-send / osascript; no plugin)
//!  - Terminator layout import (parse ~/.config/terminator/config [layouts])
//!  - shell integration (OSC 133 prompt marks) + tmux prompt jumping

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::{Command, Stdio};

// ---------------------------------------------------------------- notify

/// `tyotor notify [--title T] [message…]` — call from an agent hook. Identifies the pane by
/// the TYOTOR_SESSION env we inject (hooks inherit it), so it works for any agent and
/// under tmux, where terminal OSC notifications are often swallowed.
///   Claude Code:  settings.json hooks  Notification/Stop -> `tyotor notify`
///   Codex:        config.toml  notify = ["tyotor", "notify"]   (gets a JSON arg)
/// JSON args/stdin are summarised (codex: type + last-assistant-message).
pub fn notify_cli(args: &[String]) {
    let Ok(id) = std::env::var("TYOTOR_SESSION") else {
        eprintln!("tyotor notify: not inside a Tyotor session (TYOTOR_SESSION unset)");
        return;
    };
    let mut title = std::env::var("TYOTOR_NAME").unwrap_or_else(|_| "agent".into());
    let mut words = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--title" {
            if let Some(t) = it.next() {
                title = t.clone();
            }
        } else {
            words.push(a.clone());
        }
    }
    let mut body = words.join(" ");
    // Claude hooks send JSON on stdin; codex passes JSON as the argument.
    let mut kind = "notify".to_string();
    let raw = if body.trim_start().starts_with('{') {
        Some(body.clone())
    } else if !atty_stdin() {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s);
        Some(s).filter(|s| s.trim_start().starts_with('{'))
    } else {
        None
    };
    if let Some(v) = raw.and_then(|r| serde_json::from_str::<Value>(&r).ok()) {
        kind = v["hook_event_name"].as_str().or(v["type"].as_str()).unwrap_or("notify").to_string();
        body = v["message"]
            .as_str()
            .or(v["last-assistant-message"].as_str())
            .map(|m| m.chars().take(160).collect())
            .unwrap_or_else(|| kind.clone());
    }
    if body.is_empty() {
        body = "needs your attention".into();
    }
    let req = json!({"cmd": "notify", "id": id, "title": title, "body": body, "kind": kind});
    if crate::ctl::request(req).is_err() {
        // no GUI: still tell the human, here and (when configured) through the attention command
        attention_headless(&id, &kind, &body);
        desktop_notify(title, body);
    }
}

// ---------------------------------------------------------------- session attention (an outside program hears "this session needs you")

/// Which of the contract's kinds a notification is: an agent asking for input, a finished turn, or unknown.
pub fn attention_kind(kind: &str) -> &'static str {
    let k = kind.to_lowercase();
    if k.contains("waiting") || k.contains("notification") {
        "waiting"
    } else if k.contains("stop") || k.contains("agent-turn-complete") || k.contains("idle") {
        "finished"
    } else {
        "notify"
    }
}

/// Run the configured attention command with one JSON event on stdin. Never waits for it.
pub fn attention_run(command: &str, event: &Value) {
    if command.trim().is_empty() {
        return;
    }
    let Ok(mut child) = Command::new("sh").args(["-c", command]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return;
    };
    if let Some(mut si) = child.stdin.take() {
        let _ = std::io::Write::write_all(&mut si, event.to_string().as_bytes());
    }
    std::thread::spawn(move || {
        let _ = child.wait(); // reap it; the command itself returns within seconds
    });
}

#[tauri::command]
pub fn attention_emit(command: String, event: Value) {
    attention_run(&command, &event)
}

/// The hook path with the GUI closed: `tyotor notify` sends the event itself.
fn attention_headless(id: &str, kind: &str, body: &str) {
    let st = crate::headless::load();
    let cmd = st["settings"]["attentionCommand"].as_str().unwrap_or("").to_string();
    if cmd.trim().is_empty() {
        return;
    }
    let Some(s) = st["sessions"].as_array().and_then(|a| a.iter().find(|s| s["id"].as_str() == Some(id))) else { return };
    // a pane attached from another machine has no session here; without tmux there is nothing to open
    let Some(tmux) = s["tmuxName"].as_str().filter(|t| !t.is_empty() && s["remote"].is_null()) else { return };
    // at most one event per session per 10 s (the GUI keeps the same limit)
    let stamp = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir).join(format!("tyotor-attn-{id}"));
    if std::fs::metadata(&stamp).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_some_and(|e| e.as_secs() < 10) {
        return;
    }
    let _ = std::fs::write(&stamp, b"");
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let label: String = s["name"].as_str().unwrap_or(tmux).chars().take(60).collect();
    let mut ev = json!({
        "session": tmux, "tmux_socket": st["settings"]["tmuxSocket"].as_str().unwrap_or(""),
        "kind": attention_kind(kind), "label": label, "at": at,
    });
    if body != kind {
        // a hook without a message only has its event name: that is not worth sending as detail
        ev["detail"] = json!(body.chars().take(120).collect::<String>());
    }
    attention_run(&cmd, &ev);
    // the child must get its stdin before this short-lived process exits
    std::thread::sleep(std::time::Duration::from_millis(150));
}

fn atty_stdin() -> bool {
    #[cfg(unix)]
    {
        extern "C" {
            fn isatty(fd: i32) -> i32;
        }
        unsafe { isatty(0) == 1 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[tauri::command]
pub fn desktop_notify(title: String, body: String) {
    #[cfg(target_os = "linux")]
    let _ = Command::new("notify-send").args(["-a", "Tyotor", &title, &body]).stderr(Stdio::null()).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("osascript")
        .args(["-e", &format!("display notification {:?} with title {:?}", body, title)])
        .spawn();
}

// ---------------------------------------------------------------- Terminator layouts

#[derive(Serialize)]
pub struct TLayout {
    name: String,
    /// section name -> key/values (type, parent, order, ratio, labels, uuid, directory, command, title…)
    items: HashMap<String, HashMap<String, String>>,
}

/// Minimal ConfigObj reader for the `[layouts]` section of Terminator's config.
pub fn parse_terminator(text: &str) -> Vec<TLayout> {
    let mut out: Vec<TLayout> = vec![];
    let mut in_layouts = false;
    let mut cur_item: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let depth = line.chars().take_while(|&c| c == '[').count();
            let name = line.trim_matches(|c| c == '[' || c == ']').trim().to_string();
            match depth {
                1 => {
                    in_layouts = name == "layouts";
                    cur_item = None;
                }
                2 if in_layouts => {
                    out.push(TLayout { name, items: HashMap::new() });
                    cur_item = None;
                }
                3 if in_layouts => {
                    if let Some(l) = out.last_mut() {
                        l.items.insert(name.clone(), HashMap::new());
                    }
                    cur_item = Some(name);
                }
                _ => {}
            }
            continue;
        }
        if let (true, Some(item), Some((k, v))) = (in_layouts, &cur_item, line.split_once('=')) {
            if let Some(l) = out.last_mut() {
                l.items.get_mut(item).map(|m| m.insert(k.trim().to_string(), v.trim().to_string()));
            }
        }
    }
    out
}

#[tauri::command]
pub fn terminator_layouts() -> Vec<TLayout> {
    let p = dirs::config_dir().unwrap_or_default().join("terminator").join("config");
    std::fs::read_to_string(p).map(|t| parse_terminator(&t)).unwrap_or_default()
}

// ---------------------------------------------------------------- shell integration

/// bash snippet: sources ~/.bashrc, then emits OSC 133 prompt marks (A prompt, B input,
/// C output, D;exit). Under tmux, tmux ≥ 3.4 consumes them for prompt navigation; we also
/// send a passthrough copy of D so Tyotor's pane header can show the last exit status.
const BASH_INTEGRATION: &str = r#"# generated by Tyotor
[ -f ~/.bashrc ] && . ~/.bashrc
__ty_osc() { if [ -n "$TMUX" ]; then printf '\e]133;%s\a' "$1"; printf '\ePtmux;\e\e]133;%s\a\e\\' "$1"; else printf '\e]133;%s\a' "$1"; fi; }
# PS0 runs in a subshell, so keep it stateless: C on every exec, D before every prompt but the first
__ty_pre() { local s=$?; [ -n "$__ty_up" ] && __ty_osc "D;$s"; __ty_up=1; __ty_osc A; return $s; }
PROMPT_COMMAND="__ty_pre${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
# B goes in plain: the tmux passthrough copy ends in ESC-backslash, which swallowed the closing escape of PS1 (a stray "]" after the prompt)
PS1="$PS1\[\e]133;B\a\]"
PS0="${PS0}\$(__ty_osc C)"
"#;

pub fn bash_rcfile() -> std::path::PathBuf {
    let p = dirs::config_dir().unwrap_or_default().join("tyotor").join("bash-integration.sh");
    if std::fs::read_to_string(&p).ok().as_deref() != Some(BASH_INTEGRATION) {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&p, BASH_INTEGRATION);
    }
    p
}

/// Jump to the previous/next shell prompt inside a tmux-backed pane (tmux copy-mode
/// understands OSC 133 since 3.4).
#[tauri::command]
pub fn tmux_prompt_jump(name: String, tmux_socket: Option<String>, up: bool) {
    let t = format!("={name}:");
    let mut c = Command::new("tmux");
    c.args(crate::pty::tmux_base(&tmux_socket));
    c.args(["copy-mode", "-t", &t, ";", "send-keys", "-X", "-t", &t, if up { "previous-prompt" } else { "next-prompt" }]);
    let _ = c.stderr(Stdio::null()).status();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminator_config() {
        let cfg = "[global_config]\n[layouts]\n  [[agents]]\n    [[[window0]]]\n      type = Window\n      parent = \"\"\n    [[[child1]]]\n      type = Notebook\n      parent = window0\n      labels = ASX, US\n    [[[terminal2]]]\n      type = Terminal\n      parent = child1\n      order = 0\n      uuid = urn:uuid:07b6d195-c4d2-483a-8eaa-74491bf4130a\n      directory = /tmp\n[plugins]\n";
        let l = parse_terminator(cfg);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].name, "agents");
        assert_eq!(l[0].items["child1"]["labels"], "ASX, US");
        assert_eq!(l[0].items["terminal2"]["uuid"], "urn:uuid:07b6d195-c4d2-483a-8eaa-74491bf4130a");
    }
}

// ---------------------------------------------------------------- session peek

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Peek {
    pub found: bool,
    pub title: Option<String>,
    pub first: Option<String>,
    /// last few human prompts, oldest first
    pub last: Vec<String>,
    pub prompts: usize,
    pub path: Option<String>,
}

fn content_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter(|x| x["type"] == "text" || x["type"] == "input_text" || x["type"] == "output_text")
            .filter_map(|x| x["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn find_file(dir: &std::path::Path, needle: &str, depth: u8) -> Option<std::path::PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_file() && p.file_name()?.to_str()?.contains(needle) && p.extension()?.to_str()? == "jsonl" {
            return Some(p);
        }
        if p.is_dir() && depth > 0 {
            if let Some(f) = find_file(&p, needle, depth - 1) {
                return Some(f);
            }
        }
    }
    None
}

/// What is this conversation about? Title + first/last human prompts, read-only from the
/// agent's own transcript (Claude Code `~/.claude/projects`, Codex `~/.codex/sessions`).
/// Helps name agents that were started with generic handles.
#[tauri::command]
pub fn session_peek(session_id: String) -> Peek {
    let home = dirs::home_dir().unwrap_or_default();
    let file = find_file(&home.join(".claude/projects"), &session_id, 1).or_else(|| find_file(&home.join(".codex/sessions"), &session_id, 4));
    let Some(f) = file else { return Peek::default() };
    let mut pk = Peek { found: true, path: Some(f.display().to_string()), ..Default::default() };
    let Ok(txt) = std::fs::read_to_string(&f) else { return pk };
    let mut users: Vec<String> = vec![];
    for line in txt.lines() {
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        match d["type"].as_str() {
            Some("summary") => pk.title = d["summary"].as_str().map(String::from).or(pk.title.take()),
            Some("custom-title") => pk.title = d["customTitle"].as_str().map(String::from).or(pk.title.take()),
            Some("user") if d["isMeta"] != Value::Bool(true) => users.push(content_text(&d["message"]["content"])),
            // codex rollout: {"type":"response_item","payload":{"type":"message","role":"user","content":[…]}}
            Some("response_item") if d["payload"]["role"] == "user" => users.push(content_text(&d["payload"]["content"])),
            _ => {}
        }
    }
    let users: Vec<String> = users
        .into_iter()
        .map(|u| u.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|u| !u.is_empty() && !u.starts_with('<') && !u.starts_with("[{") && !u.contains("continued from a previous conversation"))
        .collect();
    let cut = |s: &String| s.chars().take(220).collect::<String>();
    pk.prompts = users.len();
    pk.first = users.first().map(cut);
    pk.last = users.iter().rev().take(3).rev().map(cut).collect();
    pk
}

/// The agent's most recent reply, for the inbox preview. Reads only the tail of the transcript
/// (transcripts grow to many MB), so it stays cheap however long the conversation is.
#[tauri::command]
pub fn session_last_reply(session_id: String) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let home = dirs::home_dir().unwrap_or_default();
    let f = find_file(&home.join(".claude/projects"), &session_id, 1).or_else(|| find_file(&home.join(".codex/sessions"), &session_id, 4))?;
    let mut file = std::fs::File::open(&f).ok()?;
    let len = file.metadata().ok()?.len();
    const TAIL: u64 = 256 * 1024;
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut buf = Vec::new();
    file.take(TAIL).read_to_end(&mut buf).ok()?;
    let txt = String::from_utf8_lossy(&buf);
    for line in txt.lines().rev() {
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        let content = match d["type"].as_str() {
            Some("assistant") => &d["message"]["content"],
            Some("response_item") if d["payload"]["role"] == "assistant" => &d["payload"]["content"],
            _ => continue,
        };
        let s = content_text(content).split_whitespace().collect::<Vec<_>>().join(" ");
        if !s.is_empty() {
            return Some(s.chars().take(220).collect());
        }
    }
    None
}

pub fn peek_cli(arg: &str) {
    let st = crate::headless::load();
    // accept a session id, or a deck name/handle
    let sid = st["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["name"] == json!(arg) || s["agent"] == json!(arg))
        .and_then(|s| s["sessionId"].as_str().map(String::from))
        .unwrap_or_else(|| arg.to_string());
    let p = session_peek(sid.clone());
    if !p.found {
        println!("no transcript found for {sid}");
        return;
    }
    println!("{sid}\n  title : {}\n  prompts: {}\n  first : {}", p.title.unwrap_or_default(), p.prompts, p.first.unwrap_or_default());
    for l in p.last {
        println!("  last  : {l}");
    }
}


// ---------------------------------------------------------------- virtual desktops (X11)

fn xdo(args: &[&str]) -> Option<String> {
    let o = Command::new("xdotool").args(args).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn xwin(title: &str) -> Option<String> {
    // exact title match (regex-escaped)
    let re = format!("^{}$", regex_escape(title));
    xdo(&["search", "--name", &re])?.lines().last().map(String::from)
}

fn regex_escape(s: &str) -> String {
    s.chars().map(|c| if "\\.^$|?*+()[]{}".contains(c) { format!("\\{c}") } else { c.to_string() }).collect()
}

/// Which virtual desktop is the window with this title on? (X11; None elsewhere)
#[tauri::command]
pub fn win_desktop_get(title: String) -> Option<i64> {
    xdo(&["get_desktop_for_window", &xwin(&title)?])?.parse().ok()
}

#[tauri::command]
pub fn win_desktop_set(title: String, desktop: i64) -> bool {
    let Some(w) = xwin(&title) else { return false };
    xdo(&["set_desktop_for_window", &w, &desktop.to_string()]).is_some()
}

#[tauri::command]
pub fn desktop_count() -> i64 {
    xdo(&["get_num_desktops"]).and_then(|s| s.parse().ok()).unwrap_or(0)
}


// ---------------------------------------------------------------- project directory discovery

/// Find a directory called `name` (case-insensitive) under the usual roots, for
/// `tyotor --project NAME` on a project that doesn't exist yet. Prefers git repos, then
/// the shortest path. Bounded depth; skips heavy dirs.
#[tauri::command]
pub fn find_project_dir(name: String) -> Option<String> {
    let want = name.to_lowercase();
    let mut roots = vec![dirs::home_dir().unwrap_or_default()];
    for r in ["/data", "/srv", "/opt/src"] {
        if std::path::Path::new(r).is_dir() {
            roots.push(r.into());
        }
    }
    let mut hits: Vec<std::path::PathBuf> = vec![];
    fn walk(d: &std::path::Path, want: &str, depth: u8, hits: &mut Vec<std::path::PathBuf>) {
        if depth == 0 || hits.len() > 20 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let n = e.file_name().to_string_lossy().to_lowercase();
            if n.starts_with('.') || ["node_modules", "target", "dist", "build", "venv", "__pycache__", "snap"].contains(&n.as_str()) {
                continue;
            }
            if n == want {
                hits.push(p.clone());
            }
            walk(&p, want, depth - 1, hits);
        }
    }
    for r in &roots {
        walk(r, &want, 5, &mut hits);
    }
    // rank: has agent history (Claude ran there) > most recently active repo > shorter path
    let claude = dirs::home_dir().unwrap_or_default().join(".claude/projects");
    let enc = |p: &std::path::Path| p.display().to_string().replace(['/', '.'], "-");
    let active = |p: &std::path::Path| -> u64 {
        ["index", "HEAD", "FETCH_HEAD"]
            .iter()
            .filter_map(|f| std::fs::metadata(p.join(".git").join(f)).ok()?.modified().ok())
            .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .max()
            .unwrap_or(0)
    };
    hits.sort_by_key(|p| (!claude.join(enc(p)).exists(), std::cmp::Reverse(active(p)), p.components().count()));
    hits.first().map(|p| p.display().to_string())
}

// ---------------------------------------------------------------- scrollback search (tmux)

/// Search a tmux-backed pane's history (tmux owns the scrollback there).
/// op: "find" (start, backward from the bottom), "next" (older), "prev" (newer), "close".
#[tauri::command]
pub fn tmux_search(name: String, tmux_socket: Option<String>, op: String, text: Option<String>) {
    let t = format!("={name}:");
    let mut c = Command::new("tmux");
    c.args(crate::pty::tmux_base(&tmux_socket));
    match op.as_str() {
        "find" => c.args(["copy-mode", "-t", &t, ";", "send-keys", "-X", "-t", &t, "search-backward-text", text.as_deref().unwrap_or("")]),
        "next" => c.args(["send-keys", "-X", "-t", &t, "search-again"]),
        "prev" => c.args(["send-keys", "-X", "-t", &t, "search-reverse"]),
        _ => c.args(["send-keys", "-X", "-t", &t, "cancel"]),
    };
    let _ = c.stderr(Stdio::null()).status();
}

/// Per-agent tmux mouse: on = the wheel scrolls tmux's history of this pane (needed for
/// agents that print inline, e.g. `codex --no-alt-screen`); off = back to the server's setting.
pub fn mouse_set(socket: &Option<String>, name: &str, on: bool) {
    let t = format!("={name}:");
    let mut c = crate::pty::tmux_cmd(socket);
    if on {
        c.args(["set-option", "-t", &t, "mouse", "on"]);
    } else {
        c.args(["set-option", "-u", "-t", &t, "mouse"]);
    }
    let _ = c.stderr(Stdio::null()).status();
}

#[tauri::command]
pub fn tmux_mouse(name: String, on: bool, tmux_socket: Option<String>) {
    mouse_set(&tmux_socket, &name, on);
}

// ---------------------------------------------------------------- Claude background jobs

/// Claude Code's own background sessions (scheduled / cron work), read-only.
/// Uses `claude agents --json`; Tyotor never stops or resumes these itself.
#[tauri::command]
pub async fn claude_bg_jobs() -> Vec<Value> {
    tauri::async_runtime::spawn_blocking(|| {
        let out = Command::new("bash")
            .args(["-lic", "timeout 20 claude agents --json 2>/dev/null"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(o) = out else { return vec![] };
        let txt = String::from_utf8_lossy(&o.stdout);
        // tolerate shell noise before the JSON
        let start = txt.find(['[', '{']).unwrap_or(0);
        let v: Value = serde_json::from_str(&txt[start..]).unwrap_or(Value::Null);
        let items = v.as_array().cloned().or_else(|| v["sessions"].as_array().cloned()).or_else(|| v["agents"].as_array().cloned()).unwrap_or_default();
        items.into_iter().filter(|x| x["kind"] == "background").collect()
    })
    .await
    .unwrap_or_default()
}

// ---------------------------------------------------------------- system clipboard

/// One long-lived clipboard owner: on X11 the copied text is served by this process,
/// so it must outlive the call. (WebKit's navigator.clipboard refuses writes that
/// don't come straight from a user gesture — e.g. OSC 52 from tmux/agents.)
static CLIP: std::sync::OnceLock<parking_lot::Mutex<Option<arboard::Clipboard>>> = std::sync::OnceLock::new();

fn with_clip<T>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>) -> Result<T, String> {
    let m = CLIP.get_or_init(|| parking_lot::Mutex::new(arboard::Clipboard::new().ok()));
    let mut g = m.lock();
    if g.is_none() {
        *g = arboard::Clipboard::new().ok();
    }
    let c = g.as_mut().ok_or("no clipboard available")?;
    f(c).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clipboard_write(text: String) -> Result<(), String> {
    with_clip(|c| c.set_text(text))
}

#[tauri::command]
pub fn clipboard_read() -> Result<String, String> {
    with_clip(|c| c.get_text())
}

// ---------------------------------------------------------------- paste images into agents

const PASTE_DIR: &str = "/tmp/tyotor-paste";

fn run_bytes(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let o = Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    (o.status.success() && !o.stdout.is_empty()).then_some(o.stdout)
}

/// If the clipboard holds an image (e.g. a screenshot), save it under /tmp/tyotor-paste and
/// return the file path — agents like Claude Code attach an image when its path is pasted.
/// Uses xclip (X11) / wl-paste (Wayland) so the original PNG/JPEG bytes are kept as-is.
#[tauri::command]
pub fn clipboard_image_save() -> Option<String> {
    let wayland = std::env::var("WAYLAND_DISPLAY").is_ok() && run_bytes("which", &["wl-paste"]).is_some();
    let types = if wayland {
        run_bytes("wl-paste", &["--list-types"])
    } else {
        run_bytes("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
    }?;
    let types = String::from_utf8_lossy(&types);
    let mime = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/bmp"].into_iter().find(|m| types.lines().any(|l| l.trim() == *m))?;
    let bytes = if wayland {
        run_bytes("wl-paste", &["--no-newline", "--type", mime])
    } else {
        run_bytes("xclip", &["-selection", "clipboard", "-t", mime, "-o"])
    }?;
    let dir = std::path::Path::new(PASTE_DIR);
    let _ = std::fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    // prune pastes older than 7 days
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs() > 7 * 86400).unwrap_or(false);
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let ext = mime.rsplit('/').next().unwrap_or("png").replace("jpeg", "jpg");
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let path = dir.join(format!("paste-{stamp}.{ext}"));
    std::fs::write(&path, bytes).ok()?;
    Some(path.display().to_string())
}
