//! Headless scheduler: `tyotor daemon`.
//!
//! Scheduled prompts are normally run by the GUI. When no GUI owns the control socket this
//! process does it instead, with the same rules (see `schedulerTick` in src/main.ts): a due
//! firing waits for the agent to be idle, is typed in through tmux, and is recorded in the
//! session's `schedLog`. It runs in the `scheduler` tmux session next to the supervisor, so
//! it survives the GUI. It sleeps to the next minute unless a firing is waiting.

use crate::{ctl, discover, headless, pty};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------- cron (same rules as src/cron.ts)

type Field = HashSet<u32>;

#[derive(Debug)]
pub struct Cron {
    m: Field,
    h: Field,
    dom: Field,
    mon: Field,
    dow: Field,
    dom_star: bool,
    dow_star: bool,
}

fn parse_field(src: &str, min: u32, max: u32) -> Option<Field> {
    let mut out = Field::new();
    for part in src.split(',') {
        let (range, step_s) = match part.split_once('/') {
            Some((r, s)) => (r, Some(s)),
            None => (part, None),
        };
        let step: u32 = match step_s {
            Some(s) => s.parse().ok().filter(|n| *n >= 1)?,
            None => 1,
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (a.parse().ok()?, b.parse().ok()?)
        } else {
            let lo: u32 = range.parse().ok()?;
            (lo, if step_s.is_some() { max } else { lo })
        };
        if lo < min || hi > max || lo > hi {
            return None;
        }
        let mut v = lo;
        while v <= hi {
            out.insert(v);
            v += step;
        }
    }
    Some(out)
}

/// 5 fields: "m h dom mon dow". Supports *, lists, ranges, steps; dow 0-7 (0/7 = Sunday).
pub fn parse_cron(expr: &str) -> Option<Cron> {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return None;
    }
    let mut dow = parse_field(f[4], 0, 7)?;
    if dow.contains(&7) {
        dow.insert(0);
    }
    Some(Cron {
        m: parse_field(f[0], 0, 59)?,
        h: parse_field(f[1], 0, 23)?,
        dom: parse_field(f[2], 1, 31)?,
        mon: parse_field(f[3], 1, 12)?,
        dow,
        dom_star: f[2] == "*",
        dow_star: f[4] == "*",
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Zoned {
    pub y: u32,
    pub mo: u32,
    pub d: u32,
    pub h: u32,
    pub mi: u32,
    pub dow: u32,
}

impl Zoned {
    /// "2026-12-14 09:45" in the schedule's zone: identifies one firing
    pub fn minute_key(&self) -> String {
        format!("{:04}-{:02}-{:02} {:02}:{:02}", self.y, self.mo, self.d, self.h, self.mi)
    }
}

pub fn matches(c: &Cron, z: &Zoned) -> bool {
    if !c.m.contains(&z.mi) || !c.h.contains(&z.h) || !c.mon.contains(&z.mo) {
        return false;
    }
    // classic cron: if both dom and dow are restricted, either may match
    let (dom_ok, dow_ok) = (c.dom.contains(&z.d), c.dow.contains(&z.dow));
    if !c.dom_star && !c.dow_star {
        return dom_ok || dow_ok;
    }
    dom_ok && dow_ok
}

/// Wall-clock time of `epoch` in an IANA zone ("" = local). The system's `date` does the
/// zone and DST arithmetic, so there is no tz database in the binary. None = unknown zone.
pub fn zoned(epoch: u64, tz: &str) -> Option<Zoned> {
    let mut c = Command::new("date");
    if !tz.is_empty() {
        // an unknown TZ silently means UTC to libc: refuse instead of firing at the wrong hour
        if tz.contains("..") || !["/usr/share/zoneinfo", "/var/db/timezone/zoneinfo"].iter().any(|d| std::path::Path::new(d).join(tz).is_file()) {
            return None;
        }
        c.env("TZ", tz);
    }
    #[cfg(target_os = "macos")]
    c.args(["-r", &epoch.to_string()]);
    #[cfg(not(target_os = "macos"))]
    c.args(["-d", &format!("@{epoch}")]);
    let out = c.arg("+%Y %m %d %H %M %w").stderr(Stdio::null()).output().ok()?;
    let n: Vec<u32> = String::from_utf8_lossy(&out.stdout).split_whitespace().filter_map(|x| x.parse().ok()).collect();
    (n.len() == 6).then(|| Zoned { y: n[0], mo: n[1], d: n[2], h: n[3], mi: n[4], dow: n[5] })
}

// ---------------------------------------------------------------- daemon

/// A due firing waiting for its agent to be idle.
struct Pending {
    key: String,
    since: Instant,
    /// screen at the previous tick (agents without a status file: unchanged = idle)
    screen: Option<String>,
}

fn now_epoch() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn log(msg: &str) {
    let z = zoned(now_epoch(), "").map(|z| z.minute_key()).unwrap_or_default();
    println!("{z}  {msg}");
}

fn tmux(set: &pty::Settings) -> Command {
    let mut c = Command::new("tmux");
    c.args(pty::tmux_base(&set.tmux_socket)).stderr(Stdio::null());
    c
}

fn capture(set: &pty::Settings, name: &str) -> String {
    tmux(set)
        .args(["capture-pane", "-p", "-t", &format!("={name}:")])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

/// Somebody attached to this session pressed a key in the last 20 s: never type over a human.
fn human_typing(set: &pty::Settings, name: &str, now: u64) -> bool {
    tmux(set)
        .args(["list-clients", "-t", &format!("={name}:"), "-F", "#{client_activity}"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.trim().parse::<u64>().ok()).any(|t| now.saturating_sub(t) < 20))
        .unwrap_or(false)
}

fn push_log(s: &mut Value, key: &str, label: &str, result: &str) {
    let mut l: Vec<Value> = s["schedLog"].as_array().cloned().unwrap_or_default();
    l.push(json!({"at": now_epoch() * 1000, "key": key, "label": label, "result": result}));
    let n = l.len().saturating_sub(20);
    s["schedLog"] = json!(l[n..]);
}

fn label_of(prompt: &str) -> String {
    prompt.chars().take(40).collect()
}

/// One pass over every schedule. Returns true if a firing is still waiting.
fn tick(pending: &mut HashMap<String, Pending>) -> bool {
    let mut st = headless::load();
    let set = headless::settings(&st);
    let now = now_epoch();
    let mut zones: HashMap<String, Option<Zoned>> = HashMap::new();
    let mut dirty = false;
    // looked up only when something is due
    let mut live: Option<HashSet<String>> = None;
    let mut agents: Option<HashMap<String, Option<String>>> = None; // tmux name -> claude status
    let waits: Vec<regex::Regex> = st["settings"]["waitPatterns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().and_then(|p| regex::Regex::new(p).ok()))
        .collect();
    let mut seen = HashSet::new();

    let count = st["sessions"].as_array().map(|a| a.len()).unwrap_or(0);
    for i in 0..count {
        let n_sched = st["sessions"][i]["schedules"].as_array().map(|a| a.len()).unwrap_or(0);
        for j in 0..n_sched {
            let s = st["sessions"][i].clone();
            let sc = s["schedules"][j].clone();
            if sc["on"] != json!(true) {
                continue;
            }
            let Some(cron) = sc["cron"].as_str().and_then(parse_cron) else { continue };
            let tz = sc["tz"].as_str().unwrap_or("").to_string();
            let Some(z) = zones.entry(tz.clone()).or_insert_with(|| zoned(now, &tz)).clone() else { continue };
            let key = z.minute_key();
            let pk = format!("{}:{}", s["id"].as_str().unwrap_or(""), sc["id"].as_str().unwrap_or(""));
            seen.insert(pk.clone());
            if matches(&cron, &z) && sc["lastKey"].as_str() != Some(&key) && !pending.contains_key(&pk) {
                pending.insert(pk.clone(), Pending { key, since: Instant::now(), screen: None });
            }
            let Some(p) = pending.get_mut(&pk) else { continue };
            let name = s["name"].as_str().unwrap_or("").to_string();
            let prompt = sc["prompt"].as_str().unwrap_or("").to_string();
            let label = label_of(&prompt);
            let tname = headless::tmux_name_of(&s, &set);
            let done = |st: &mut Value, result: &str, key: &str| {
                push_log(&mut st["sessions"][i], key, &label, result);
                st["sessions"][i]["schedules"][j]["lastKey"] = json!(key);
                log(&format!("{name}: {result}  [{label}]"));
            };

            let running = live.get_or_insert_with(|| headless::tmux_sessions(&set).into_iter().collect()).contains(&tname);
            if !running {
                let pkey = p.key.clone();
                if sc["wake"] == json!(true) && s["profile"] != json!("attach") {
                    // resume it; the prompt is delivered on a later tick, once it is idle
                    match headless::start_one(&mut st, i) {
                        Ok((mode, _brief)) => {
                            log(&format!("{name}: woken for a schedule ({mode})"));
                            live = None;
                            agents = None;
                        }
                        Err(e) => {
                            done(&mut st, &format!("wake failed: {e}"), &pkey);
                            pending.remove(&pk);
                        }
                    }
                } else {
                    let r = if s["hibernated"] == json!(true) { "skipped (asleep)" } else { "skipped (not running)" };
                    done(&mut st, r, &pkey);
                    pending.remove(&pk);
                }
                dirty = true;
                continue;
            }
            let grace = sc["graceMin"].as_u64().unwrap_or(15);
            if p.since.elapsed() > Duration::from_secs(grace * 60) {
                let pkey = p.key.clone();
                done(&mut st, "missed (stayed busy)", &pkey);
                pending.remove(&pk);
                dirty = true;
                continue;
            }
            // same rules as the GUI: idle, not waiting on a prompt, nobody typing
            let screen = capture(&set, &tname);
            let prev = p.screen.replace(screen.clone());
            if human_typing(&set, &tname, now) || waits.iter().any(|r| r.is_match(&screen)) {
                continue;
            }
            let status = agents
                .get_or_insert_with(|| {
                    let procs = discover::ProcTable::snapshot();
                    let claude = discover::claude_pid_files();
                    discover::tmux_pane_pids(&set.tmux_socket)
                        .into_iter()
                        .map(|(pid, n)| (n, discover::live_agent_under(pid, &procs, &claude).and_then(|a| a.status)))
                        .collect()
                })
                .get(&tname)
                .cloned()
                .flatten();
            let idle = match status.as_deref() {
                Some("idle") => true,
                Some(_) => false,
                // no status file: the screen has not changed since the previous tick
                None => prev.as_deref() == Some(screen.as_str()) && !screen.trim().is_empty(),
            };
            if !idle {
                continue;
            }
            let text = prompt
                .replace("{name}", &name)
                .replace("{date}", &p.key[..10.min(p.key.len())])
                .replace("{time}", &format!("{:02}:{:02}", z.h, z.mi));
            headless::send_keys(&set, &tname, &text, true);
            let pkey = p.key.clone();
            done(&mut st, "sent (no GUI)", &pkey);
            pending.remove(&pk);
            dirty = true;
        }
    }
    // schedules that were deleted or switched off while waiting
    pending.retain(|k, _| seen.contains(k));
    if dirty {
        // the GUI may have started while we worked: it owns the state then
        if ctl::gui_running() {
            pending.clear();
        } else {
            headless::save_state(&st);
        }
    }
    !pending.is_empty()
}

fn lock_path() -> std::path::PathBuf {
    let mut p = ctl::sock_path();
    p.set_extension("sched.pid");
    p
}

/// `tyotor daemon`: run schedules while no GUI is open. One per state file.
pub fn daemon() {
    let lock = lock_path();
    if let Some(pid) = std::fs::read_to_string(&lock).ok().and_then(|t| t.trim().parse::<u32>().ok()) {
        if pid != std::process::id() && discover::pid_alive(pid) && discover::proc_cmdline(pid).iter().any(|a| a == "daemon") {
            eprintln!("tyotor: the scheduler is already running (pid {pid})");
            return;
        }
    }
    let _ = std::fs::write(&lock, std::process::id().to_string());
    log("scheduler started: runs scheduled prompts while the Tyotor window is closed");
    let mut pending: HashMap<String, Pending> = HashMap::new();
    let mut gui = false;
    loop {
        let g = ctl::gui_running();
        if g != gui {
            gui = g;
            log(if g { "Tyotor window is open: it runs the schedules now" } else { "Tyotor window closed: running the schedules here" });
        }
        let waiting = if gui {
            pending.clear();
            false
        } else {
            tick(&mut pending)
        };
        // a waiting firing is re-checked every 15 s; otherwise sleep to just past the next minute
        let secs = if waiting { 15 } else { 61 - now_epoch() % 60 };
        std::thread::sleep(Duration::from_secs(secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(y: u32, mo: u32, d: u32, h: u32, mi: u32, dow: u32) -> Zoned {
        Zoned { y, mo, d, h, mi, dow }
    }

    #[test]
    fn cron_fields() {
        let c = parse_cron("45 9 * * 1-5").unwrap();
        assert!(matches(&c, &z(2026, 12, 14, 9, 45, 1)));
        assert!(!matches(&c, &z(2026, 12, 13, 9, 45, 0))); // Sunday
        assert!(!matches(&c, &z(2026, 12, 14, 9, 46, 1)));
        let c = parse_cron("*/30 * * * *").unwrap();
        assert!(matches(&c, &z(2026, 1, 1, 3, 0, 4)) && matches(&c, &z(2026, 1, 1, 3, 30, 4)) && !matches(&c, &z(2026, 1, 1, 3, 15, 4)));
        let c = parse_cron("0 8 * * 7").unwrap(); // 7 = Sunday
        assert!(matches(&c, &z(2026, 12, 13, 8, 0, 0)));
        let c = parse_cron("0 0 1,15 * 1").unwrap(); // dom OR dow when both are restricted
        assert!(matches(&c, &z(2026, 12, 15, 0, 0, 2)) && matches(&c, &z(2026, 12, 14, 0, 0, 1)) && !matches(&c, &z(2026, 12, 16, 0, 0, 3)));
        let c = parse_cron("5-20/5 10/6 * * *").unwrap();
        assert!(matches(&c, &z(2026, 1, 1, 16, 15, 4)) && !matches(&c, &z(2026, 1, 1, 12, 15, 4)) && !matches(&c, &z(2026, 1, 1, 16, 25, 4)));
        for bad in ["", "* * * *", "60 * * * *", "* 24 * * *", "*/0 * * * *", "5-1 * * * *", "a * * * *", "* * 0 * *"] {
            assert!(parse_cron(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn zones_and_dst() {
        if !std::path::Path::new("/usr/share/zoneinfo/Australia/Sydney").is_file() {
            return;
        }
        // 2026-12-14 22:45:00 UTC = Tue 15 Dec 09:45 in Sydney (AEDT, UTC+11)
        assert_eq!(zoned(1797288300, "Australia/Sydney"), Some(z(2026, 12, 15, 9, 45, 2)));
        // 2026-06-14 23:45:00 UTC = Mon 15 Jun 09:45 in Sydney (AEST, UTC+10)
        assert_eq!(zoned(1781480700, "Australia/Sydney"), Some(z(2026, 6, 15, 9, 45, 1)));
        // same instants in New York: EST (UTC-5) and EDT (UTC-4)
        assert_eq!(zoned(1797288300, "America/New_York"), Some(z(2026, 12, 14, 17, 45, 1)));
        assert_eq!(zoned(1781480700, "America/New_York"), Some(z(2026, 6, 14, 19, 45, 0)));
        assert_eq!(zoned(1797288300, "UTC").unwrap().minute_key(), "2026-12-14 22:45");
        assert_eq!(zoned(1797288300, "Mars/Olympus"), None);
        assert_eq!(zoned(1797288300, "../../etc/passwd"), None);
        assert!(zoned(1797288300, "").is_some());
    }
}
