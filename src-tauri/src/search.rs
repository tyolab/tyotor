//! Full-text search over every agent conversation on this machine (Claude Code transcripts,
//! Codex rollouts). `tyotor search <text>` and the GUI's Ctrl+Shift+S overlay.
//!
//! Transcripts are mostly tool output (gigabytes), so what people and agents *said* is kept in
//! a small text cache (`~/.cache/tyotor/search`), extended incrementally from each transcript's
//! last offset before every search. Searching the cache takes well under a second; `--tools`
//! reads the transcripts themselves (slow, disk-bound).
//!
//! Memory first: files are streamed line by line (never loaded whole), a byte regex rejects
//! almost every line before any JSON is parsed, and a few worker threads share the file list.
//! A newer search cancels the one in flight.

use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Opts {
    pub query: String,
    /// only conversations touched in the last N days (0 = all)
    pub since_days: u64,
    /// only conversations whose working directory is this folder or below
    pub dir: Option<String>,
    /// also look inside tool calls and tool output (default: what people and agents said)
    pub tools: bool,
    /// the query is a regular expression (default: literal text, case-insensitive)
    pub regex: bool,
    pub limit: usize,
}

#[derive(Serialize, Clone, Debug)]
pub struct Snip {
    /// "you" | "agent" | "tool"
    pub role: &'static str,
    pub text: String,
    pub ts: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub kind: &'static str,
    pub sid: String,
    pub cwd: String,
    pub title: String,
    /// last change of the transcript, epoch seconds
    pub mtime: u64,
    /// messages that match
    pub matches: usize,
    /// the most recent few, oldest first
    pub snippets: Vec<Snip>,
    pub path: String,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    pub hits: Vec<Hit>,
    pub files: usize,
    pub total: usize,
    /// a newer search replaced this one
    pub cancelled: bool,
    pub ms: u64,
    /// transcripts read to bring the text cache up to date
    pub indexed: usize,
}

fn files(since: Option<SystemTime>) -> Vec<(PathBuf, &'static str, SystemTime)> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut out = vec![];
    let fresh = |m: &std::fs::Metadata| m.modified().ok().filter(|t| since.map_or(true, |s| *t >= s));
    for d in std::fs::read_dir(home.join(".claude/projects")).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let p = f.path();
            // sub-agent transcripts live deeper (and as agent-*.jsonl): not resumable conversations
            if p.extension().map_or(true, |e| e != "jsonl") || f.file_name().to_string_lossy().starts_with("agent-") {
                continue;
            }
            if let Some(t) = f.metadata().ok().and_then(|m| fresh(&m)) {
                out.push((p, "claude", t));
            }
        }
    }
    fn walk(d: &Path, depth: u8, out: &mut Vec<(PathBuf, &'static str, SystemTime)>, fresh: &dyn Fn(&std::fs::Metadata) -> Option<SystemTime>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                if depth > 0 {
                    walk(&p, depth - 1, out, fresh);
                }
            } else if p.extension().map_or(false, |x| x == "jsonl") {
                if let Some(t) = e.metadata().ok().and_then(|m| fresh(&m)) {
                    out.push((p, "codex", t));
                }
            }
        }
    }
    walk(&home.join(".codex/sessions"), 4, &mut out, &fresh);
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out
}

/// the query as it appears inside a JSON string (quotes, backslashes, newlines escaped)
fn json_escaped(q: &str) -> String {
    let s = serde_json::to_string(q).unwrap_or_default();
    s[1..s.len().saturating_sub(1)].to_string()
}

fn build(pat: &str) -> Result<Regex, String> {
    RegexBuilder::new(pat).case_insensitive(true).unicode(false).build().map_err(|e| e.to_string())
}

fn human(t: &str) -> bool {
    let t = t.trim_start();
    !t.is_empty() && !t.starts_with('<') && !t.starts_with("[{") && !t.starts_with("# AGENTS.md instructions") && !t.contains("continued from a previous conversation")
}

/// (role, text) pieces of one transcript line
fn pieces(kind: &str, v: &Value, tools: bool, out: &mut Vec<(&'static str, String)>) {
    let flat = |c: &Value| match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    };
    if kind == "claude" {
        let role = match v["type"].as_str() {
            Some("user") => "you",
            Some("assistant") => "agent",
            _ => return,
        };
        let meta = v["isMeta"] == Value::Bool(true);
        let say = |t: &str, out: &mut Vec<(&'static str, String)>| {
            if role == "agent" {
                out.push(("agent", t.to_string()));
            } else if !meta && human(t) {
                out.push(("you", t.to_string()));
            } else if tools {
                out.push(("tool", t.to_string()));
            }
        };
        match &v["message"]["content"] {
            Value::String(s) => say(s, out),
            Value::Array(a) => {
                for x in a {
                    match x["type"].as_str() {
                        Some("text") => say(x["text"].as_str().unwrap_or(""), out),
                        Some("tool_use") if tools => out.push(("tool", format!("{} {}", x["name"].as_str().unwrap_or(""), x["input"]))),
                        Some("tool_result") if tools => out.push(("tool", flat(&x["content"]))),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    } else {
        if v["type"] != "response_item" {
            return;
        }
        let p = &v["payload"];
        match p["type"].as_str() {
            Some("message") => {
                let t = flat(&p["content"]);
                match p["role"].as_str() {
                    Some("assistant") => out.push(("agent", t)),
                    Some("user") if human(&t) => out.push(("you", t)),
                    Some("user") if tools => out.push(("tool", t)),
                    _ => {}
                }
            }
            Some("function_call") | Some("custom_tool_call") if tools => {
                out.push(("tool", format!("{} {}{}", p["name"].as_str().unwrap_or(""), p["arguments"].as_str().unwrap_or(""), p["input"].as_str().unwrap_or(""))))
            }
            Some("function_call_output") | Some("custom_tool_call_output") if tools => {
                out.push(("tool", p["output"].as_str().map(String::from).unwrap_or_else(|| p["output"].to_string())))
            }
            _ => {}
        }
    }
}

/// ~60 characters before the match and ~140 after, on one line
fn snippet(text: &str, start: usize, end: usize) -> String {
    let mut a = start.saturating_sub(80);
    while !text.is_char_boundary(a) {
        a -= 1;
    }
    let mut b = (end + 160).min(text.len());
    while !text.is_char_boundary(b) {
        b += 1;
    }
    let mid = text[a..b].split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{}{}", if a > 0 { "…" } else { "" }, mid, if b < text.len() { "…" } else { "" })
}

fn scan_file(path: &Path, kind: &'static str, mtime: SystemTime, pre: &Regex, q: &Regex, o: &Opts, gen: u64) -> Option<Hit> {
    let mut rd = BufReader::with_capacity(256 * 1024, std::fs::File::open(path).ok()?);
    let mut line: Vec<u8> = Vec::with_capacity(64 * 1024);
    let (mut sid, mut cwd, mut title) = (String::new(), String::new(), String::new());
    let mut snips: VecDeque<Snip> = VecDeque::new();
    let mut matches = 0;
    let mut parts = vec![];
    let mut n = 0u32;
    loop {
        line.clear();
        if rd.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        n += 1;
        if n % 256 == 0 && GEN.load(Ordering::Relaxed) != gen {
            return None;
        }
        // the first lines carry the working directory; after that only lines that can matter
        let head = cwd.is_empty() && n <= 40;
        if !head && !pre.is_match(&line) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        if cwd.is_empty() {
            cwd = v["cwd"].as_str().or(v["payload"]["cwd"].as_str()).unwrap_or("").to_string();
        }
        match v["type"].as_str() {
            Some("ai-title") => title = v["aiTitle"].as_str().unwrap_or(&title).to_string(),
            Some("custom-title") => title = v["customTitle"].as_str().unwrap_or(&title).to_string(),
            Some("session_meta") => sid = v["payload"]["id"].as_str().unwrap_or("").to_string(),
            _ => {}
        }
        parts.clear();
        pieces(kind, &v, o.tools, &mut parts);
        for (role, text) in parts.drain(..) {
            if let Some(m) = q.find(text.as_bytes()) {
                matches += 1;
                if snips.len() == 3 {
                    snips.pop_front();
                }
                snips.push_back(Snip { role, text: snippet(&text, m.start(), m.end()), ts: v["timestamp"].as_str().unwrap_or("").to_string() });
            }
        }
    }
    if matches == 0 {
        return None;
    }
    if let Some(d) = o.dir.as_deref().map(|d| d.trim_end_matches('/')).filter(|d| !d.is_empty()) {
        if cwd != d && !cwd.starts_with(&format!("{d}/")) {
            return None;
        }
    }
    if kind == "claude" || sid.is_empty() {
        sid = path.file_stem()?.to_string_lossy().to_string(); // the file name is the resumable id
    }
    Some(Hit {
        kind, sid, cwd, title, matches, snippets: snips.into(),
        mtime: mtime.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        path: path.display().to_string(),
    })
}

// ---------------------------------------------------------------- text cache

#[derive(Serialize, Deserialize, Default, Clone)]
struct Entry {
    kind: String,
    sid: String,
    cwd: String,
    title: String,
    /// bytes of the transcript already read
    off: u64,
    /// bytes of the text file that belong to `off`
    tlen: u64,
    mtime: u64,
}

#[derive(Serialize, Deserialize)]
struct Rec {
    r: String,
    t: String,
    ts: String,
}

fn cache_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("tyotor/search")
}

fn text_file(dir: &Path, kind: &str, src: &Path) -> PathBuf {
    dir.join(format!("{kind}-{}.jsonl", src.file_stem().unwrap_or_default().to_string_lossy()))
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Read what was appended to one transcript since last time; append its messages to the text file.
fn extend(dir: &Path, src: &Path, kind: &'static str, mtime: SystemTime, mut e: Entry) -> Option<Entry> {
    let size = std::fs::metadata(src).ok()?.len();
    if size < e.off {
        e = Entry::default(); // rewritten: start over
    }
    e.kind = kind.into();
    e.mtime = secs(mtime);
    let mut f = std::fs::File::open(src).ok()?;
    f.seek(SeekFrom::Start(e.off)).ok()?;
    let mut rd = BufReader::with_capacity(256 * 1024, f);
    let tf = std::fs::OpenOptions::new().create(true).write(true).open(text_file(dir, kind, src)).ok()?;
    tf.set_len(e.tlen).ok()?; // drop anything a cancelled run left behind
    let mut wr = std::io::BufWriter::new(tf);
    wr.seek(SeekFrom::End(0)).ok()?;
    let mut line: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut parts = vec![];
    loop {
        line.clear();
        let n = rd.read_until(b'\n', &mut line).ok()?;
        if n == 0 || line.last() != Some(&b'\n') {
            break; // a line still being written: next time
        }
        e.off += n as u64;
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        if e.cwd.is_empty() {
            e.cwd = v["cwd"].as_str().or(v["payload"]["cwd"].as_str()).unwrap_or("").to_string();
        }
        match v["type"].as_str() {
            Some("ai-title") => e.title = v["aiTitle"].as_str().unwrap_or(&e.title).to_string(),
            Some("custom-title") => e.title = v["customTitle"].as_str().unwrap_or(&e.title).to_string(),
            Some("session_meta") => e.sid = v["payload"]["id"].as_str().unwrap_or("").to_string(),
            _ => {}
        }
        pieces(kind, &v, false, &mut parts);
        for (role, text) in parts.drain(..) {
            let rec = Rec { r: role.into(), t: text, ts: v["timestamp"].as_str().unwrap_or("").into() };
            let mut out = serde_json::to_vec(&rec).ok()?;
            out.push(b'\n');
            wr.write_all(&out).ok()?;
            e.tlen += out.len() as u64;
        }
    }
    wr.flush().ok()?;
    if kind == "claude" || e.sid.is_empty() {
        e.sid = src.file_stem()?.to_string_lossy().to_string();
    }
    Some(e)
}

static UPDATING: Mutex<()> = Mutex::new(());

/// one updater at a time, across processes too (a stale lock from a dead process is taken over)
fn lock_file(dir: &Path) -> Option<PathBuf> {
    let p = dir.join("lock");
    if let Some(pid) = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
        if pid != std::process::id() && crate::discover::pid_alive(pid) {
            return None;
        }
    }
    std::fs::write(&p, std::process::id().to_string()).ok()?;
    Some(p)
}

fn load_index(dir: &Path) -> BTreeMap<String, Entry> {
    std::fs::read(dir.join("index.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Bring the cache up to date. Returns the index and how many transcripts were read.
/// If someone else is updating, the cache is used as it is.
fn refresh(dir: &Path) -> (BTreeMap<String, Entry>, usize) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir); // conversation text: owner only
    }
    #[cfg(not(unix))]
    let _ = std::fs::create_dir_all(dir);
    let Ok(_guard) = UPDATING.try_lock() else { return (load_index(dir), 0) };
    let Some(lock) = lock_file(dir) else { return (load_index(dir), 0) };
    let mut index = load_index(dir);
    let list = files(None);
    // transcripts that are gone
    let live: std::collections::HashSet<String> = list.iter().map(|(p, _, _)| p.display().to_string()).collect();
    let gone: Vec<String> = index.keys().filter(|k| !live.contains(*k)).cloned().collect();
    for k in &gone {
        if let Some(e) = index.remove(k) {
            let _ = std::fs::remove_file(text_file(dir, &e.kind, Path::new(k)));
        }
    }
    let todo: Vec<(PathBuf, &'static str, SystemTime, Entry)> = list
        .into_iter()
        .filter_map(|(p, kind, mt)| {
            let e = index.get(&p.display().to_string()).cloned().unwrap_or_default();
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            (size != e.off).then_some((p, kind, mt, e))
        })
        .collect();
    let n = todo.len();
    if n > 0 {
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::<(String, Entry)>::new());
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((p, kind, mt, e)) = todo.get(i) else { break };
                    if let Some(e) = extend(dir, p, kind, *mt, e.clone()) {
                        done.lock().unwrap().push((p.display().to_string(), e));
                    }
                });
            }
        });
        index.extend(done.into_inner().unwrap());
    }
    if n > 0 || !gone.is_empty() {
        let tmp = dir.join("index.json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&index).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join("index.json"));
        }
    }
    let _ = std::fs::remove_file(lock);
    (index, n)
}

fn scan_cache(dir: &Path, src: &str, e: &Entry, pre: &Regex, q: &Regex, gen: u64) -> Option<Hit> {
    let kind: &'static str = if e.kind == "codex" { "codex" } else { "claude" };
    let f = std::fs::File::open(text_file(dir, kind, Path::new(src))).ok()?;
    let mut rd = BufReader::with_capacity(256 * 1024, std::io::Read::take(f, e.tlen));
    let mut line: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut snips: VecDeque<Snip> = VecDeque::new();
    let (mut matches, mut n) = (0, 0u32);
    loop {
        line.clear();
        if rd.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        n += 1;
        if n % 1024 == 0 && GEN.load(Ordering::Relaxed) != gen {
            return None;
        }
        if !pre.is_match(&line) {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<Rec>(&line) else { continue };
        if let Some(m) = q.find(rec.t.as_bytes()) {
            matches += 1;
            if snips.len() == 3 {
                snips.pop_front();
            }
            snips.push_back(Snip { role: if rec.r == "you" { "you" } else { "agent" }, text: snippet(&rec.t, m.start(), m.end()), ts: rec.ts });
        }
    }
    (matches > 0).then(|| Hit { kind, sid: e.sid.clone(), cwd: e.cwd.clone(), title: e.title.clone(), mtime: e.mtime, matches, snippets: snips.into(), path: src.to_string() })
}

pub fn search(o: &Opts) -> Result<Found, String> {
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let t0 = std::time::Instant::now();
    let text = o.query.trim();
    if text.chars().count() < 2 {
        return Ok(Found::default());
    }
    let (qpat, raw) = if o.regex { (text.to_string(), text.to_string()) } else { (regex::escape(text), regex::escape(&json_escaped(text))) };
    let q = build(&qpat)?;
    let since = (o.since_days > 0).then(|| SystemTime::now() - Duration::from_secs(o.since_days * 86400));
    let next = AtomicUsize::new(0);
    let hits = Mutex::new(Vec::<Hit>::new());
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
    let (files_n, indexed);
    if o.tools {
        // one pass per line: the query as it sits in the raw JSON, or a title record
        let pre = build(&format!(r#"(?:{raw})|(?-i:"aiTitle"|"customTitle"|"session_meta")"#))?;
        let list = files(since);
        (files_n, indexed) = (list.len(), 0);
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= list.len() || GEN.load(Ordering::Relaxed) != gen {
                        break;
                    }
                    let (p, kind, mt) = &list[i];
                    if let Some(h) = scan_file(p, kind, *mt, &pre, &q, o, gen) {
                        hits.lock().unwrap().push(h);
                    }
                });
            }
        });
    } else {
        let dir = cache_dir();
        let (index, n) = refresh(&dir);
        let pre = build(&raw)?;
        let min = since.map(secs).unwrap_or(0);
        let want = o.dir.as_deref().map(|d| d.trim_end_matches('/')).filter(|d| !d.is_empty());
        let list: Vec<(&String, &Entry)> = index
            .iter()
            .filter(|(_, e)| e.mtime >= min && e.tlen > 0 && want.map_or(true, |d| e.cwd == d || e.cwd.starts_with(&format!("{d}/"))))
            .collect();
        (files_n, indexed) = (list.len(), n);
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= list.len() || GEN.load(Ordering::Relaxed) != gen {
                        break;
                    }
                    if let Some(h) = scan_cache(&dir, list[i].0, list[i].1, &pre, &q, gen) {
                        hits.lock().unwrap().push(h);
                    }
                });
            }
        });
    }
    let cancelled = GEN.load(Ordering::Relaxed) != gen;
    let mut hits = hits.into_inner().unwrap();
    hits.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    let total = hits.len();
    hits.truncate(if o.limit == 0 { 60 } else { o.limit });
    Ok(Found { hits, files: files_n, total, cancelled, ms: t0.elapsed().as_millis() as u64, indexed })
}

#[tauri::command]
pub async fn search_conversations(opts: Opts) -> Result<Found, String> {
    tauri::async_runtime::spawn_blocking(move || search(&opts)).await.map_err(|e| e.to_string())?
}

fn age(secs: u64) -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0).saturating_sub(secs);
    match d {
        0..=3599 => format!("{}m", d / 60),
        3600..=172_799 => format!("{}h", d / 3600),
        _ => format!("{}d", d / 86400),
    }
}

/// `tyotor search <text…> [--since 30d] [--dir D] [--tools] [--regex] [--limit N] [--json]`
pub fn search_cli(args: &[String]) {
    let mut o = Opts::default();
    let (mut words, mut json) = (vec![], false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--since" => o.since_days = it.next().map(|s| s.trim_end_matches('d').parse().unwrap_or(0)).unwrap_or(0),
            "--dir" => o.dir = it.next().cloned(),
            "--limit" => o.limit = it.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            "--tools" => o.tools = true,
            "--regex" => o.regex = true,
            "--json" => json = true,
            _ => words.push(a.clone()),
        }
    }
    o.query = words.join(" ");
    if o.query.trim().chars().count() < 2 {
        eprintln!("usage: tyotor search <text> [--since 30d] [--dir D] [--tools] [--regex] [--limit N] [--json]");
        return;
    }
    let found = match search(&o) {
        Ok(f) => f,
        Err(e) => return eprintln!("tyotor search: {e}"),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&found).unwrap());
        return;
    }
    let st = crate::headless::load();
    let on_deck = |sid: &str| st["sessions"].as_array().into_iter().flatten().find(|s| s["sessionId"] == sid).and_then(|s| s["name"].as_str().map(String::from));
    for h in &found.hits {
        let name = on_deck(&h.sid);
        println!(
            "{:>4}  {:<6} {}  {}  {}{}",
            age(h.mtime), h.kind, &h.sid[..h.sid.len().min(8)],
            name.as_deref().map(|n| format!("[{n}]")).unwrap_or_else(|| "(not on the deck)".into()),
            if h.title.is_empty() { &h.cwd } else { &h.title },
            if h.matches > 1 { format!("  ×{}", h.matches) } else { String::new() },
        );
        if !h.title.is_empty() {
            println!("        {}", h.cwd);
        }
        for s in &h.snippets {
            println!("        {:<5} {}", s.role, s.text);
        }
    }
    eprintln!(
        "{} conversation{} of {} searched, {} ms{}{}",
        found.total, if found.total == 1 { "" } else { "s" }, found.files, found.ms,
        if found.indexed > 0 { format!(" ({} transcripts read into the search cache)", found.indexed) } else { String::new() },
        if found.total > found.hits.len() { format!(" (showing the newest {})", found.hits.len()) } else { String::new() }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_and_codex_pieces() {
        let mut out = vec![];
        let v: Value = serde_json::from_str(r#"{"type":"user","message":{"content":[{"type":"text","text":"deploy the gateway"},{"type":"tool_result","content":"exit 0 gateway"}]}}"#).unwrap();
        pieces("claude", &v, false, &mut out);
        assert_eq!(out, vec![("you", "deploy the gateway".to_string())]);
        out.clear();
        pieces("claude", &v, true, &mut out);
        assert_eq!(out.len(), 2);
        out.clear();
        let v: Value = serde_json::from_str(r#"{"type":"user","message":{"content":"<system-reminder>gateway</system-reminder>"}}"#).unwrap();
        pieces("claude", &v, false, &mut out);
        assert!(out.is_empty());
        let v: Value = serde_json::from_str(r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}}"#).unwrap();
        pieces("codex", &v, false, &mut out);
        assert_eq!(out, vec![("agent", "done".to_string())]);
    }

    #[test]
    fn literal_query_matches_raw_json_and_text() {
        let text = "he said \"Go\" to 金价 now";
        let q = build(&regex::escape("\"go\" to 金价")).unwrap();
        let m = q.find(text.as_bytes()).unwrap();
        assert!(snippet(text, m.start(), m.end()).contains("金价"));
        let raw = serde_json::to_string(text).unwrap();
        assert!(build(&regex::escape(&json_escaped("\"go\" to 金价"))).unwrap().is_match(raw.as_bytes()));
    }
}
