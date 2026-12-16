//! `tyotor scan --dir DIR --project NAME [--since 14d] [--min-prompts 3] [--apply] [--rooms a,b]`
//!
//! Find agent conversations (Claude Code transcripts, Codex rollouts) whose working
//! directory is DIR or below, name them, infer their Parley handles, and (with --apply)
//! put them on the deck under PROJECT. Dry run by default.

use crate::{discover, headless, parley};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Handles already in use: everything on the deck plus everything assigned earlier in this run.
static TAKEN: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> = std::sync::OnceLock::new();
fn taken_global() -> std::sync::MutexGuard<'static, HashSet<String>> {
    TAKEN
        .get_or_init(|| {
            let st = headless::load();
            std::sync::Mutex::new(st["sessions"].as_array().into_iter().flatten().filter_map(|s| s["agent"].as_str().map(String::from)).collect())
        })
        .lock()
        .unwrap()
}

#[derive(Debug, Clone)]
pub struct Found {
    pub kind: &'static str,
    pub sid: String,
    pub cwd: String,
    pub title: String,
    pub prompts: usize,
    pub last: String,
    pub first: String,
    pub age_h: f64,
    froms: HashSet<String>,
    mentions: HashMap<String, usize>,
    pub live: Option<u32>,
    pub name: String,
    pub handle: String,
    pub handle_why: String,
    /// intended rooms: the handle's current Parley rooms (or its real id's)
    pub rooms: Vec<String>,
    /// CLI flags reproducing the conversation's original permission mode
    pub args: Vec<String>,
}

fn slug(s: &str) -> String {
    let s: String = s.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    s.split('-').filter(|x| !x.is_empty()).collect::<Vec<_>>().join("-")
}

fn under(cwd: &str, dir: &str) -> bool {
    let d = dir.trim_end_matches('/');
    cwd == d || cwd.starts_with(&format!("{d}/"))
}

fn text_of(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter(|x| x["type"] == "text").filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

fn is_human(t: &str) -> bool {
    let t = t.trim();
    !t.is_empty()
        && !t.starts_with('<')
        && !t.starts_with("[{")
        && !t.starts_with("# AGENTS.md instructions") // injected by Codex, not typed by a human
        && !t.contains("continued from a previous conversation")
        && !t.contains("[Request interrupted")
}

/// The folder that defines a project: nearest ancestor with a .git, else the folder itself.
fn repo_root(cwd: &str) -> String {
    let mut p = std::path::Path::new(cwd);
    loop {
        if p.join(".git").exists() {
            return p.display().to_string();
        }
        match p.parent() {
            Some(q) if q.as_os_str().len() > 1 => p = q,
            _ => return cwd.to_string(),
        }
    }
}

fn claude_transcripts(dir: &str, since: SystemTime) -> Vec<PathBuf> {
    let root = dirs::home_dir().unwrap_or_default().join(".claude/projects");
    let enc = dir.trim_end_matches('/').replace(['/', '.'], "-");
    let mut out = vec![];
    for d in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        if !d.file_name().to_string_lossy().starts_with(&enc) {
            continue; // prefix also matches siblings (tyo-mq-x); the cwd check below filters them
        }
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let p = f.path();
            let recent = f.metadata().and_then(|m| m.modified()).map(|t| t >= since).unwrap_or(false);
            if recent && p.extension().map(|e| e == "jsonl").unwrap_or(false) {
                out.push(p);
            }
        }
    }
    out
}

fn codex_rollouts(since: SystemTime) -> Vec<PathBuf> {
    let root = dirs::home_dir().unwrap_or_default().join(".codex/sessions");
    let mut out = vec![];
    fn walk(d: &Path, since: SystemTime, depth: u8, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() && depth > 0 {
                walk(&p, since, depth - 1, out);
            } else if p.extension().map(|x| x == "jsonl").unwrap_or(false)
                && e.metadata().and_then(|m| m.modified()).map(|t| t >= since).unwrap_or(false)
            {
                out.push(p);
            }
        }
    }
    walk(&root, since, 3, &mut out);
    out
}

fn parse(path: &Path, dir: &str, kind: &'static str, re_from: &Regex, re_at: &Regex) -> Option<Found> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (mut sid, mut cwd, mut title, mut prompts, mut last) = (String::new(), String::new(), String::new(), 0, String::new());
    let mut first = String::new();
    let (mut perm, mut approval, mut sandbox) = (String::new(), String::new(), String::new());
    let mut entry = String::new();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match (kind, v["type"].as_str()) {
            ("claude", Some("ai-title")) => title = v["aiTitle"].as_str().unwrap_or("").into(),
            ("claude", Some("custom-title")) => title = v["customTitle"].as_str().unwrap_or("").into(),
            ("claude", Some("user")) if v["isMeta"] != Value::Bool(true) => {
                let t = text_of(&v["message"]["content"]);
                if is_human(&t) {
                    prompts += 1;
                    last = t.split_whitespace().collect::<Vec<_>>().join(" ");
                    if first.is_empty() && !last.starts_with('/') {
                        first = last.clone();
                    }
                }
            }
            ("claude", Some("permission-mode")) => perm = v["permissionMode"].as_str().unwrap_or("").into(),
            ("codex", Some("turn_context")) => {
                approval = v["payload"]["approval_policy"].as_str().unwrap_or(&approval).to_string();
                sandbox = v["payload"]["sandbox_policy"]["type"].as_str().unwrap_or(&sandbox).to_string();
            }
            ("codex", Some("session_meta")) => {
                sid = v["payload"]["id"].as_str().unwrap_or("").into();
                cwd = v["payload"]["cwd"].as_str().unwrap_or("").into();
            }
            ("codex", Some("response_item")) if v["payload"]["role"] == "user" => {
                let t = v["payload"]["content"].as_array().into_iter().flatten().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join(" ");
                if is_human(&t) {
                    prompts += 1;
                    last = t.split_whitespace().collect::<Vec<_>>().join(" ");
                    if first.is_empty() && !last.starts_with('/') {
                        first = last.clone();
                    }
                }
            }
            _ => {}
        }
        if kind == "claude" {
            if entry.is_empty() {
                entry = v["entrypoint"].as_str().unwrap_or("").into();
            }
            if cwd.is_empty() {
                cwd = v["cwd"].as_str().unwrap_or("").into();
            }
            if sid.is_empty() {
                sid = v["sessionId"].as_str().unwrap_or("").into();
            }
        }
    }
    if sid.is_empty() || !under(&cwd, dir) {
        return None;
    }
    // automated one-shot runs (claude -p / SDK) aren't conversations to resume
    if kind == "claude" && !entry.is_empty() && entry != "cli" {
        return None;
    }
    if cwd.starts_with("/tmp") || path.file_name()?.to_string_lossy().starts_with("agent-") {
        return None;
    }
    // reproduce the original permission mode (Claude: permissionMode; Codex: approval + sandbox)
    let perm_args: Vec<String> = match kind {
        "claude" => match perm.as_str() {
            "bypassPermissions" => vec!["--dangerously-skip-permissions".into()],
            "acceptEdits" | "plan" => vec!["--permission-mode".into(), perm.clone()],
            _ => vec![],
        },
        _ => match (approval.as_str(), sandbox.as_str()) {
            ("never", "danger-full-access") => vec!["--dangerously-bypass-approvals-and-sandbox".into()],
            ("", "") => vec![],
            (a, sb) => {
                let mut v = vec![];
                if !a.is_empty() { v.extend(["--ask-for-approval".to_string(), a.to_string()]); }
                if !sb.is_empty() { v.extend(["--sandbox".to_string(), sb.to_string()]); }
                v
            }
        },
    };
    if kind == "claude" {
        sid = path.file_stem()?.to_string_lossy().to_string(); // the file name is the resumable id
    }
    let froms: HashSet<String> = re_from.captures_iter(&raw).map(|c| c[1].to_string()).collect();
    let mut mentions: HashMap<String, usize> = HashMap::new();
    for c in re_at.captures_iter(&raw) {
        *mentions.entry(c[1].to_string()).or_default() += 1;
    }
    let age_h = std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs_f64() / 3600.0).unwrap_or(0.0);
    Some(Found {
        kind, sid, cwd, title, prompts, last: last.chars().take(120).collect(), first: first.chars().take(200).collect(), age_h, froms, mentions,
        live: None, name: String::new(), handle: String::new(), handle_why: String::new(), rooms: vec![], args: perm_args,
    })
}

fn codex_titles() -> HashMap<String, String> {
    let p = dirs::home_dir().unwrap_or_default().join(".codex/session_index.jsonl");
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| Some((v["id"].as_str()?.to_string(), v["thread_name"].as_str()?.to_string())))
        .collect()
}

pub fn scan_kinds(dir: &str, project: &str, since_days: u64, min_prompts: usize, with_codex: bool) -> Vec<Found> {
    let since = SystemTime::now() - Duration::from_secs(since_days * 86400);
    let re_from = Regex::new(r#"\\?"from\\?":\s*\\?"([A-Za-z0-9][A-Za-z0-9_#.-]*)\\?""#).unwrap();
    let re_at = Regex::new(r"@([a-z0-9][a-z0-9-]*-agent[a-z0-9-]*#\d+)").unwrap();
    let mut found: Vec<Found> = vec![];
    for p in claude_transcripts(dir, since) {
        if let Some(f) = parse(&p, dir, "claude", &re_from, &re_at) {
            found.push(f);
        }
    }
    let titles = if with_codex { codex_titles() } else { HashMap::new() };
    for p in if with_codex { codex_rollouts(since) } else { vec![] } {
        if let Some(mut f) = parse(&p, dir, "codex", &re_from, &re_at) {
            f.title = titles.get(&f.sid).cloned().unwrap_or_default();
            found.push(f);
        }
    }
    found.retain(|f| f.prompts >= min_prompts);
    found.sort_by(|a, b| a.age_h.partial_cmp(&b.age_h).unwrap());
    let mut seen: HashSet<String> = HashSet::new();
    found.retain(|f| seen.insert(f.sid.clone()));
    found.sort_by(|a, b| a.age_h.partial_cmp(&b.age_h).unwrap());

    // live elsewhere?
    let live = discover::claude_pid_files();
    // conversations owned by Claude background jobs (scheduled/cron work) are not deck agents
    let bg: HashSet<String> = live.values().filter(|l| l.kind.as_deref() == Some("background")).map(|l| l.session_id.clone()).collect();
    found.retain(|f| !bg.contains(&f.sid));
    let running = discover::import_running();
    for f in &mut found {
        f.live = live.values().find(|l| l.session_id == f.sid).map(|l| l.pid);
        if f.title.is_empty() {
            f.title = live.values().find(|l| l.session_id == f.sid).and_then(|l| l.name.clone()).unwrap_or_default();
        }
    }
    let exact: HashMap<String, String> = running.iter().filter_map(|r| Some((r.session_id.clone()?, r.agent.clone()?))).collect();

    // names: <project>-<title slug>, unique
    // "store.tyo.com.au" → "store"
    let p = slug(project.split('.').next().unwrap_or(project));
    let mut used: HashSet<String> = HashSet::new();
    for f in &mut found {
        let src = if f.title.is_empty() { f.first.clone() } else { f.title.clone() };
        let t = slug(&src);
        let t = t.strip_prefix(&format!("{p}-")).unwrap_or(&t).to_string();
        const STOP: &[&str] = &["the", "a", "an", "and", "for", "of", "to", "in", "on", "with", "pls", "please", "we", "i", "our", "is", "it", "that", "this", "can", "you", "check", "need", "should", "be", "are", "at", "as", "s"];
        let words: Vec<&str> = t.split('-').filter(|w| !STOP.contains(w) && w.len() > 1).take(3).collect();
        let mut n = if words.is_empty() { format!("{p}-{}", &f.sid[..6]) } else { format!("{p}-{}", words.join("-")) };
        let base = n.clone();
        let mut k = 2;
        while !used.insert(n.clone()) {
            n = format!("{base}-{k}");
            k += 1;
        }
        f.name = n;
    }

    // handles: candidates = box handles that look like this project, or are @-addressed
    let (bx, rooms) = parley::box_rooms_blocking();
    // no Parley on this machine: its own name, never another box's
    let bx = bx.unwrap_or_else(|| {
        let h = std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_lowercase()).unwrap_or_default();
        let h = h.split('.').next().unwrap_or("").to_string();
        if h.is_empty() { "box".into() } else { h }
    });
    const GENERIC: &[&str] = &["tyo", "com", "net", "org", "www", "web", "app", "api", "the", "projects", "src"];
    let full = slug(project);
    let mut tokens: Vec<String> = full.split('-').filter(|t| t.len() >= 3 && !GENERIC.contains(t)).map(String::from).collect();
    if full.contains('-') {
        tokens.push(full.clone()); // "tyo-mq"
        tokens.push(full.replace('-', "")); // "tyomq"
    }
    let looks_like = |h: &str| tokens.iter().any(|t| h.contains(t.as_str()));
    let known_sids: HashSet<String> = headless::load()["sessions"].as_array().into_iter().flatten().filter_map(|s| s["sessionId"].as_str().map(String::from)).collect();
    // sessions already on the deck keep their handles; everyone else avoids them
    let mut taken: HashSet<String> = taken_global().clone();
    let cands = |f: &Found| -> Vec<(String, usize)> {
        let mut c: Vec<(String, usize)> = rooms
            .keys()
            .chain(f.mentions.keys())
            .filter(|h| h.starts_with(&format!("{bx}-")) && !f.froms.contains(*h))
            // a handle that looks like the project, or one this conversation was addressed as a lot
            .filter(|h| looks_like(h) || f.mentions.get(*h).copied().unwrap_or(0) >= 10)
            .map(|h| (h.clone(), f.mentions.get(h).copied().unwrap_or(0) + if looks_like(h) { 1 } else { 0 }))
            .collect();
        c.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        c.dedup_by(|a, b| a.0 == b.0);
        c
    };
    // live sessions: their real PARLEY_AGENT, no guessing
    for f in found.iter_mut() {
        if let Some(h) = exact.get(&f.sid) {
            taken.insert(h.clone());
            f.handle = h.clone();
            f.handle_why = "exact (running process)".into();
        }
    }
    // global best-first matching: strongest (session, handle) evidence wins
    let mut pairs: Vec<(usize, String, usize, usize)> = vec![];
    for (i, f) in found.iter().enumerate() {
        if !f.handle.is_empty() {
            continue;
        }
        let c = cands(f);
        let n = c.len();
        pairs.extend(c.into_iter().map(|(h, sc)| (i, h, sc, n)));
    }
    pairs.sort_by(|a, b| b.2.cmp(&a.2));
    for (i, h, sc, n) in pairs {
        if sc < 2 || !found[i].handle.is_empty() || taken.contains(&h) {
            continue;
        }
        taken.insert(h.clone());
        found[i].handle = h;
        found[i].handle_why = format!("inferred (score {sc}, {n} candidate{})", if n == 1 { "" } else { "s" });
    }
    // no evidence: a new badge on the project's existing identity (Parley lets a new badge
    // inherit its real id's rooms), else a fresh handle
    let mut real: HashMap<String, (usize, u32)> = HashMap::new(); // real id -> (count, max badge)
    for h in rooms.keys().filter(|h| looks_like(h)) {
        if let Some((r, n)) = h.rsplit_once('#') {
            let e = real.entry(r.to_string()).or_default();
            e.0 += 1;
            e.1 = e.1.max(n.parse().unwrap_or(0));
        }
    }
    let mut base: Option<(String, u32)> = real.into_iter().max_by_key(|(r, (c, _))| (*c, std::cmp::Reverse(r.len()))).map(|(r, (_, m))| (r, m));
    for f in found.iter_mut().filter(|f| f.handle.is_empty()) {
        match base.as_mut() {
            Some((r, m)) => {
                *m += 1;
                while taken.contains(&format!("{r}#{m}")) {
                    *m += 1;
                }
                f.handle = format!("{r}#{m}");
                taken.insert(f.handle.clone());
                f.handle_why = format!("new badge on {r} (inherits its rooms)");
            }
            None => {
                f.handle = format!("{bx}-agent-{}", f.name);
                f.handle_why = "new (no evidence)".into();
            }
        }
    }
    {
        let mut g = taken_global();
        for f in found.iter().filter(|f| !known_sids.contains(&f.sid)) {
            g.insert(f.handle.clone());
        }
    }
    for f in found.iter_mut() {
        let real = f.handle.split('#').next().unwrap_or("").to_string();
        let mut rs: Vec<String> = rooms.get(&f.handle).cloned().unwrap_or_else(|| {
            rooms.iter().filter(|(h, _)| h.split('#').next() == Some(real.as_str())).flat_map(|(_, r)| r.clone()).collect()
        });
        rs.retain(|r| r != "parley-feedback");
        rs.sort();
        rs.dedup();
        f.rooms = rs;
    }
    found
}

pub fn scan_cli(args: &[String]) {
    let (mut dir, mut project, mut since, mut minp, mut apply, mut rooms, mut a) = (String::new(), String::new(), 14u64, 3usize, false, String::new(), String::new());
    let (mut all, mut hib, mut wsname, mut codex) = (false, false, String::new(), true);
    let mut all_codex = false;
    let mut it = args.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--dir" | "-d" => dir = it.next().cloned().unwrap_or_default(),
            "--project" | "-p" => project = it.next().cloned().unwrap_or_default(),
            "--since" => since = it.next().map(|s| s.trim_end_matches('d').parse().unwrap_or(14)).unwrap_or(14),
            "--min-prompts" => minp = it.next().and_then(|s| s.parse().ok()).unwrap_or(3),
            "--rooms" => rooms = it.next().cloned().unwrap_or_default(),
            "--args" => a = it.next().cloned().unwrap_or_default(),
            "--apply" => apply = true,
            "--all" => all = true,
            "--codex" => all_codex = true,
            "--claude-only" => codex = false,
            "--hibernate" | "--asleep" => hib = true,
            "--workspace" | "-w" => wsname = it.next().cloned().unwrap_or_default(),
            o => return eprintln!("tyotor scan: unknown option {o}"),
        }
    }
    if all {
        return scan_all(since.max(3650), minp, apply, hib, &a, all_codex);
    }
    let dir = dir.trim_end_matches('/').to_string();
    if dir.is_empty() || project.is_empty() {
        return eprintln!("usage: tyotor scan --dir DIR --project NAME [--since 14d] [--min-prompts 3] [--rooms a,b] [--args '…'] [--apply]");
    }
    let found = scan_kinds(&dir, &project, since, minp, codex);
    let st = headless::load();
    let known: HashSet<String> = st["sessions"].as_array().into_iter().flatten().filter_map(|s| s["sessionId"].as_str().map(String::from)).collect();
    println!("project {project}  dir {dir}  ({} conversation{} in the last {since}d)", found.len(), if found.len() == 1 { "" } else { "s" });
    for f in &found {
        let rel = f.cwd.strip_prefix(&dir).filter(|r| !r.is_empty()).unwrap_or("/");
        let flag = if known.contains(&f.sid) { " [already on deck]" } else if let Some(p) = f.live { &*Box::leak(format!(" [LIVE pid {p}: close it before resuming]").into_boxed_str()) } else { "" };
        println!(
            "  {:<34} {:<6} {} {:>5}h  {:>4} prompts  {:<34} {}{flag}\n      “{}” rooms: {:?} flags: {:?} — last: {}",
            f.name, f.kind, &f.sid[..8], f.age_h as u64, f.prompts, f.handle, f.handle_why, f.title, f.rooms, f.args, f.last
        );
        let _ = rel;
    }
    if !apply {
        println!("\n(dry run — add --apply to create the project and put these on the deck)");
        return;
    }
    apply_found(&project, &dir, &wsname, &found, &known, hib, &a, &rooms);
}


/// `tyotor scan --all`: every resumable conversation on this machine. Each goes to the
/// existing project whose folder contains it (longest match); the rest go to the Default
/// workspace, one project per folder (named after it).
fn scan_all(since_days: u64, minp: usize, apply: bool, hib: bool, fallback_args: &str, with_codex: bool) {
    let st = headless::load();
    let known: HashSet<String> = st["sessions"].as_array().into_iter().flatten().filter_map(|s| s["sessionId"].as_str().map(String::from)).collect();
    let projects: Vec<(String, String)> = st["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["isDefault"] != json!(true))
        .filter_map(|p| Some((p["cwd"].as_str().filter(|c| !c.is_empty())?.trim_end_matches('/').to_string(), p["name"].as_str()?.to_string())))
        .collect();
    // every candidate conversation's cwd (cheap pass: first cwd in each transcript)
    let since = SystemTime::now() - Duration::from_secs(since_days * 86400);
    let mut cwds: HashSet<String> = HashSet::new();
    let root = dirs::home_dir().unwrap_or_default().join(".claude/projects");
    for d in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let p = f.path();
            if p.extension().map(|e| e != "jsonl").unwrap_or(true) || p.file_name().unwrap().to_string_lossy().starts_with("agent-") {
                continue;
            }
            if !f.metadata().and_then(|m| m.modified()).map(|t| t >= since).unwrap_or(false) {
                continue;
            }
            if let Ok(fh) = std::fs::File::open(&p) {
                use std::io::BufRead;
                for line in std::io::BufReader::new(fh).lines().take(50).flatten() {
                    if let Some(c) = serde_json::from_str::<Value>(&line).ok().and_then(|v| v["cwd"].as_str().map(String::from)) {
                        cwds.insert(c);
                        break;
                    }
                }
            }
        }
    }
    for p in if with_codex { codex_rollouts(since) } else { vec![] } {
        if let Some(c) = std::fs::read_to_string(&p).ok().and_then(|t| t.lines().next().and_then(|l| serde_json::from_str::<Value>(l).ok())).and_then(|v| v["payload"]["cwd"].as_str().map(String::from)) {
            cwds.insert(c);
        }
    }
    // group: existing project (longest prefix) or a new project per folder in Default
    let mut groups: HashMap<String, (String, String)> = HashMap::new(); // dir -> (project, workspace)
    let mut names: HashSet<String> = projects.iter().map(|(_, n)| n.to_lowercase()).collect();
    let mut cw: Vec<String> = cwds.into_iter().filter(|c| !c.starts_with("/tmp")).collect();
    cw.sort();
    for c in cw {
        if let Some((d, n)) = projects.iter().filter(|(d, _)| under(&c, d)).max_by_key(|(d, _)| d.len()) {
            groups.entry(d.clone()).or_insert((n.clone(), String::new()));
            continue;
        }
        let c = repo_root(&c); // one project per repository
        if groups.contains_key(&c) {
            continue;
        }
        let base = c.rsplit('/').next().unwrap_or(&c).to_string();
        let mut name = base.clone();
        if names.contains(&name.to_lowercase()) {
            let parent = c.rsplit('/').nth(1).unwrap_or("x");
            name = format!("{parent}-{base}");
        }
        names.insert(name.to_lowercase());
        groups.insert(c.clone(), (name, "Default".into()));
    }
    let mut keys: Vec<&String> = groups.keys().collect();
    keys.sort();
    let mut total = 0;
    for d in keys {
        let (name, ws) = &groups[d];
        // other groups nested inside this dir own their conversations
        let nested: Vec<&String> = groups.keys().filter(|o| *o != d && under(o, d)).collect();
        let found: Vec<Found> = scan_kinds(d, name, since_days, minp, with_codex)
            .into_iter()
            .filter(|f| !known.contains(&f.sid) && !nested.iter().any(|o| under(&f.cwd, o)))
            .collect();
        if found.is_empty() {
            continue;
        }
        total += found.len();
        println!("\n{} → {} / {}", d, if ws.is_empty() { "(existing)" } else { ws }, name);
        for f in &found {
            println!("   {:<36} {:<6} {}  {:<34} {}{}", f.name, f.kind, &f.sid[..8], f.handle, f.args.join(" "), if f.live.is_some() { "  [LIVE elsewhere]" } else { "" });
        }
        if apply {
            apply_found(name, d, ws, &found, &known, hib, fallback_args, "");
        }
    }
    println!("\n{total} conversation(s){}", if apply { " added" } else { " found — add --apply to import" });
    if apply {
        let _ = crate::ctl::request(json!({"cmd": "default-last"}));
    }
}


/// Create the project (if needed) and put `found` on the deck — exactly the plan that was shown.
fn apply_found(project: &str, dir: &str, wsname: &str, found: &[Found], known: &HashSet<String>, hib: bool, a: &str, rooms: &str) {
    let (project, dir, wsname, a, rooms) = (project.to_string(), dir.to_string(), wsname.to_string(), a.to_string(), rooms.to_string());
    // ensure the project exists even with nothing found
    let preq = json!({"cmd": "add-project", "project": project, "projectDir": dir, "workspace": if wsname.is_empty() { Value::Null } else { json!(wsname) }});
    if crate::ctl::request(json!({"cmd":"ping"})).is_ok() {
        if let Err(e) = crate::ctl::request(preq) {
            eprintln!("{e}");
        }
    } else {
        headless::ensure_project_in(&project, &dir, &wsname);
    }
    for f in found.iter().filter(|f| !known.contains(&f.sid)) {
        let mut v = vec!["--project", &project, "--project-dir", &dir, "--name", &f.name, "--sid", &f.sid, "--handle", &f.handle, "--cwd", &f.cwd, "--profile", f.kind];
        if hib {
            v.push("--hibernated");
        }
        if !wsname.is_empty() {
            v.extend(["--workspace", &wsname]);
        }
        let auto = f.rooms.join(",");
        let r = if rooms.is_empty() { &auto } else { &rooms };
        if !r.is_empty() {
            v.extend(["--rooms", r]);
        }
        // detected flags win; --args is only a fallback for Claude sessions with no recorded mode
        let detected = f.args.join(" ");
        let use_args = if !detected.is_empty() { detected.as_str() } else if f.kind == "claude" { a.as_str() } else { "" };
        if !use_args.is_empty() {
            v.extend(["--args", use_args]);
        }
        headless::add_cli(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        std::thread::sleep(Duration::from_millis(150));
    }
}
