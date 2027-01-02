//! Per-agent token / cost / context meters, read incrementally from the agent's own
//! transcript (Claude `message.usage`, Codex `token_count` events). Only new bytes are
//! read each tick; the first read of a large transcript starts near the end.

use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub model: String,
    /// reasoning effort of the last turn (Claude `effort`, Codex turn_context `effort`); "" when unknown
    pub effort: String,
    pub ctx_tokens: u64,
    pub ctx_window: u64,
    pub ctx_pct: f64,
    pub today_tokens: u64,
    /// estimate from the editable price table; None when the model family is unknown
    pub today_cost: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Price {
    pat: String,
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

/// USD per million tokens, matched by substring of the model id. Editable via
/// settings.prices = [{pattern,input,output,cacheRead,cacheWrite}].
pub fn prices(settings: &Value) -> Vec<Price> {
    let custom: Vec<Price> = settings["prices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(Price {
                pat: p["pattern"].as_str()?.to_lowercase(),
                input: p["input"].as_f64()?,
                output: p["output"].as_f64()?,
                cache_read: p["cacheRead"].as_f64().unwrap_or(0.0),
                cache_write: p["cacheWrite"].as_f64().unwrap_or(0.0),
            })
        })
        .collect();
    if !custom.is_empty() {
        return custom;
    }
    [("opus", 5.0, 25.0, 0.5, 6.25), ("sonnet", 3.0, 15.0, 0.3, 3.75), ("haiku", 1.0, 5.0, 0.1, 1.25), ("gpt", 1.25, 10.0, 0.125, 1.25)]
        .iter()
        .map(|(p, i, o, r, w)| Price { pat: p.to_string(), input: *i, output: *o, cache_read: *r, cache_write: *w })
        .collect()
}

struct FileState {
    path: PathBuf,
    kind: String,
    offset: u64,
    model: String,
    effort: String,
    ctx_tokens: u64,
    ctx_window: u64,
    /// today's messages: id -> (tokens, cost); re-written as a message streams
    today: HashMap<String, (u64, Option<f64>)>,
    day: String,
    seq: u64,
}

#[derive(Default)]
pub struct Tracker {
    files: HashMap<String, FileState>,
    tz_offset_s: i64,
}

const FIRST_READ_MAX: u64 = 24 * 1024 * 1024;

impl Tracker {
    pub fn new() -> Self {
        // local UTC offset (e.g. +1000) so "today" is the user's day
        let off = std::process::Command::new("date")
            .arg("+%z")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .and_then(|z| {
                let sign = if z.starts_with('-') { -1 } else { 1 };
                let d: String = z.chars().filter(|c| c.is_ascii_digit()).collect();
                Some(sign * (d.get(0..2)?.parse::<i64>().ok()? * 3600 + d.get(2..4)?.parse::<i64>().ok()? * 60))
            })
            .unwrap_or(0);
        Tracker { files: HashMap::new(), tz_offset_s: off }
    }

    fn local_day(&self, ts: &str) -> String {
        // ts: 2026-12-10T23:26:41.339Z → local date
        let parse = || -> Option<i64> {
            let (d, t) = ts.split_once('T')?;
            let mut dp = d.split('-').map(|x| x.parse::<i64>().ok());
            let (y, m, dd) = (dp.next()??, dp.next()??, dp.next()??);
            let mut tp = t.trim_end_matches('Z').split(':');
            let (hh, mm) = (tp.next()?.parse::<i64>().ok()?, tp.next()?.parse::<i64>().ok()?);
            // days from civil (Howard Hinnant)
            let y2 = if m <= 2 { y - 1 } else { y };
            let era = y2.div_euclid(400);
            let yoe = y2 - era * 400;
            let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + dd - 1;
            let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
            Some((era * 146097 + doe - 719468) * 86400 + hh * 3600 + mm * 60)
        };
        match parse() {
            Some(secs) => day_of(secs + self.tz_offset_s),
            None => String::new(),
        }
    }

    fn today(&self) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        day_of(now + self.tz_offset_s)
    }

    /// Update and return the meters for one live conversation.
    pub fn update(&mut self, kind: &str, sid: &str, prices: &[Price]) -> Option<Usage> {
        if sid.is_empty() {
            return None;
        }
        if !self.files.contains_key(sid) {
            let path = find_transcript(kind, sid)?;
            let len = std::fs::metadata(&path).ok()?.len();
            self.files.insert(sid.to_string(), FileState {
                path, kind: kind.into(), offset: len.saturating_sub(FIRST_READ_MAX), model: String::new(), effort: String::new(),
                ctx_tokens: 0, ctx_window: 0, today: HashMap::new(), day: String::new(), seq: 0,
            });
        }
        let today = self.today();
        let (tz, f) = (self.tz_offset_s, self.files.get_mut(sid)?);
        if f.day != today {
            f.today.clear();
            f.day = today.clone();
        }
        let len = std::fs::metadata(&f.path).ok()?.len();
        if len < f.offset {
            f.offset = 0; // rewritten
        }
        if len > f.offset {
            let mut fh = std::fs::File::open(&f.path).ok()?;
            fh.seek(SeekFrom::Start(f.offset)).ok()?;
            let mut buf = Vec::with_capacity((len - f.offset) as usize);
            fh.take(len - f.offset).read_to_end(&mut buf).ok()?;
            // only complete lines; a partial last line is re-read next tick
            let end = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
            let start_skip = if f.offset > 0 && f.seq == 0 { buf.iter().position(|&b| b == b'\n').map(|i| i + 1).unwrap_or(end) } else { 0 };
            let text = String::from_utf8_lossy(&buf[start_skip.min(end)..end]).to_string();
            f.offset += end as u64;
            let tk = Tracker { files: HashMap::new(), tz_offset_s: tz };
            for line in text.lines() {
                if !line.contains("usage") && !line.contains("token_count") && !line.contains("turn_context") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                ingest(f, &v, &tk, &today, prices);
            }
            f.seq += 1;
        }
        let win = if f.ctx_window > 0 { f.ctx_window } else if f.ctx_tokens > 200_000 { 1_000_000 } else { 200_000 };
        let cost: Option<f64> = f.today.values().map(|(_, c)| *c).collect::<Option<Vec<f64>>>().map(|v| v.iter().sum());
        Some(Usage {
            model: f.model.clone(),
            effort: f.effort.clone(),
            ctx_tokens: f.ctx_tokens,
            ctx_window: win,
            ctx_pct: (f.ctx_tokens as f64 / win as f64 * 100.0).min(100.0),
            today_tokens: f.today.values().map(|(t, _)| t).sum(),
            today_cost: if f.today.is_empty() { Some(0.0) } else { cost },
        })
    }

    /// forget conversations that are no longer live
    pub fn retain(&mut self, live: &std::collections::HashSet<String>) {
        self.files.retain(|k, _| live.contains(k));
    }
}

fn day_of(secs: i64) -> String {
    let z = secs.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

fn price_for<'a>(model: &str, prices: &'a [Price]) -> Option<&'a Price> {
    let m = model.to_lowercase();
    prices.iter().find(|p| m.contains(&p.pat))
}

fn ingest(f: &mut FileState, v: &Value, tk: &Tracker, today: &str, prices: &[Price]) {
    let ts = v["timestamp"].as_str().unwrap_or("");
    if f.kind == "claude" {
        let m = &v["message"];
        let u = &m["usage"];
        if !u.is_object() {
            return;
        }
        // a subagent's reply (sidechain) can use another model: keep the agent's own
        if v["isSidechain"].as_bool() != Some(true) {
            if let Some(model) = m["model"].as_str() {
                f.model = model.to_string();
            }
            if let Some(e) = v["effort"].as_str() {
                f.effort = e.to_string();
            }
        }
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        let (inp, cr, cw, out) = (n("input_tokens"), n("cache_read_input_tokens"), n("cache_creation_input_tokens"), n("output_tokens"));
        if inp + cr + cw > 0 {
            f.ctx_tokens = inp + cr + cw; // the prompt the model just saw = context in use
        }
        if tk.local_day(ts) == today {
            let id = m["id"].as_str().unwrap_or(ts).to_string();
            let cost = price_for(&f.model, prices).map(|p| (inp as f64 * p.input + out as f64 * p.output + cr as f64 * p.cache_read + cw as f64 * p.cache_write) / 1e6);
            f.today.insert(id, (inp + cr + cw + out, cost));
        }
    } else {
        // codex
        match (v["type"].as_str(), v["payload"]["type"].as_str()) {
            (Some("turn_context"), _) => {
                if let Some(model) = v["payload"]["model"].as_str() {
                    f.model = model.to_string();
                }
                if let Some(e) = v["payload"]["effort"].as_str() {
                    f.effort = e.to_string();
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                let info = &v["payload"]["info"];
                let last = &info["last_token_usage"];
                let n = |k: &str| last[k].as_u64().unwrap_or(0);
                let (inp, cached, out) = (n("input_tokens"), n("cached_input_tokens"), n("output_tokens"));
                if inp > 0 {
                    f.ctx_tokens = inp;
                }
                if let Some(w) = info["model_context_window"].as_u64() {
                    f.ctx_window = w;
                }
                if tk.local_day(ts) == today {
                    let id = format!("{}#{}", ts, v["ordinal"]);
                    let cost = price_for(&f.model, prices).map(|p| ((inp - cached.min(inp)) as f64 * p.input + cached as f64 * p.cache_read + out as f64 * p.output) / 1e6);
                    f.today.insert(id, (inp + out, cost));
                }
            }
            _ => {}
        }
    }
}

fn find_transcript(kind: &str, sid: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    if kind == "codex" {
        fn walk(d: &std::path::Path, sid: &str, depth: u8) -> Option<PathBuf> {
            let mut entries: Vec<_> = std::fs::read_dir(d).ok()?.flatten().collect();
            entries.sort_by_key(|e| std::cmp::Reverse(e.file_name())); // newest dates first
            for e in entries {
                let p = e.path();
                if p.is_dir() && depth > 0 {
                    if let Some(f) = walk(&p, sid, depth - 1) {
                        return Some(f);
                    }
                } else if p.file_name()?.to_string_lossy().contains(sid) {
                    return Some(p);
                }
            }
            None
        }
        return walk(&home.join(".codex/sessions"), sid, 4);
    }
    let file = format!("{sid}.jsonl");
    std::fs::read_dir(home.join(".claude/projects")).ok()?.flatten().map(|d| d.path().join(&file)).find(|p| p.exists())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn days() {
        let t = Tracker { files: HashMap::new(), tz_offset_s: 36000 };
        assert_eq!(t.local_day("2026-12-10T23:26:41.339Z"), "2026-12-11"); // +10:00
        assert_eq!(t.local_day("2026-12-10T05:00:00Z"), "2026-12-10");
        assert_eq!(day_of(0), "1970-01-01");
    }

    fn state(kind: &str) -> FileState {
        FileState { path: PathBuf::new(), kind: kind.into(), offset: 0, model: String::new(), effort: String::new(), ctx_tokens: 0, ctx_window: 0, today: HashMap::new(), day: String::new(), seq: 0 }
    }

    #[test]
    fn model_and_effort() {
        let tk = Tracker { files: HashMap::new(), tz_offset_s: 0 };
        let mut c = state("claude");
        let main = serde_json::json!({"type":"assistant","effort":"medium","message":{"model":"claude-opus-5-5","usage":{"input_tokens":5}}});
        let side = serde_json::json!({"type":"assistant","isSidechain":true,"effort":"low","message":{"model":"claude-haiku-5-5","usage":{"input_tokens":5}}});
        ingest(&mut c, &main, &tk, "x", &[]);
        ingest(&mut c, &side, &tk, "x", &[]);
        assert_eq!((c.model.as_str(), c.effort.as_str()), ("claude-opus-5-5", "medium"));
        let mut x = state("codex");
        ingest(&mut x, &serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6.3-astra","effort":"xhigh"}}), &tk, "x", &[]);
        assert_eq!((x.model.as_str(), x.effort.as_str()), ("gpt-6.3-astra", "xhigh"));
    }
}
