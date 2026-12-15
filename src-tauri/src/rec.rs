//! Session recording (audit trail) in asciicast v2, without asciinema.
//!
//! tmux copies everything an agent's pane prints into `tyotor rec` (`pipe-pane`), which
//! timestamps it into `~/.local/share/tyotor/recordings/<agent>/<start>.cast`. Because the
//! pipe belongs to the tmux server, recording continues with every Tyotor window closed.
//! `tyotor play <agent|file>` replays; `asciinema play` and the web player read the same files.

use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ROLL_BYTES: u64 = 100 * 1024 * 1024;

fn slug(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).collect();
    let s = s.trim_matches(['-', '.']).to_string();
    if s.is_empty() { "agent".into() } else { s }
}

pub fn root(settings: &Value) -> PathBuf {
    match settings["recordDir"].as_str().filter(|s| !s.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("tyotor/recordings"),
    }
}

fn stamp() -> String {
    std::process::Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs().to_string()).unwrap_or_default())
}

fn prune(dir: &Path, keep_days: u64) {
    if keep_days == 0 {
        return;
    }
    let limit = SystemTime::now() - Duration::from_secs(keep_days * 86400);
    for d in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let old = f.metadata().and_then(|m| m.modified()).map(|t| t < limit).unwrap_or(false);
            if old && f.path().extension().map_or(false, |e| e == "cast") {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

struct Cast {
    f: std::io::BufWriter<std::fs::File>,
    t0: Instant,
    bytes: u64,
}

fn open(dir: &Path, name: &str, cols: u32, rows: u32) -> std::io::Result<Cast> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)); // output can hold secrets
    }
    let mut path = dir.join(format!("{}.cast", stamp()));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{}-{n}.cast", stamp()));
        n += 1;
    }
    let mut oo = std::fs::OpenOptions::new();
    oo.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(0o600);
    }
    let mut f = std::io::BufWriter::new(oo.open(&path)?);
    let head = json!({"version": 2, "width": cols, "height": rows, "title": name,
        "timestamp": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)});
    writeln!(f, "{head}")?;
    f.flush()?;
    Ok(Cast { f, t0: Instant::now(), bytes: 0 })
}

/// stdin → asciicast. Ends when tmux closes the pipe (pane gone, or recording switched off).
pub fn record(mut input: impl Read, dir: &Path, name: &str, cols: u32, rows: u32) -> std::io::Result<()> {
    let mut cast = open(dir, name, cols, rows)?;
    let mut buf = [0u8; 16 * 1024];
    let mut carry: Vec<u8> = vec![]; // a UTF-8 sequence cut by a read boundary
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let good = match std::str::from_utf8(&carry) {
            Ok(_) => carry.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(), // incomplete tail: wait for the rest
            Err(_) => carry.len(),                                 // real garbage: record it lossily
        };
        if good == 0 {
            continue;
        }
        let text = String::from_utf8_lossy(&carry[..good]).into_owned();
        carry.drain(..good);
        let line = json!([(cast.t0.elapsed().as_secs_f64() * 1e6).round() / 1e6, "o", text]).to_string();
        writeln!(cast.f, "{line}")?;
        cast.f.flush()?;
        cast.bytes += line.len() as u64 + 1;
        if cast.bytes > ROLL_BYTES {
            cast = open(dir, name, cols, rows)?;
        }
    }
    Ok(())
}

/// `tyotor rec --name N [--cols W --rows H]` (run by tmux pipe-pane, not by people)
pub fn rec_cli(args: &[String]) {
    let (mut name, mut cols, mut rows) = (String::from("agent"), 120u32, 40u32);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--name" => name = it.next().cloned().unwrap_or(name),
            "--cols" => cols = it.next().and_then(|s| s.parse().ok()).unwrap_or(cols),
            "--rows" => rows = it.next().and_then(|s| s.parse().ok()).unwrap_or(rows),
            _ => {}
        }
    }
    let set = crate::headless::load()["settings"].clone();
    let base = root(&set);
    prune(&base, set["recordKeepDays"].as_u64().unwrap_or(14));
    if let Err(e) = record(std::io::stdin().lock(), &base.join(slug(&name)), &name, cols, rows) {
        eprintln!("tyotor rec: {e}");
    }
}

/// Switch recording of one tmux session on or off. Safe to call at every (re)start: a pane
/// that is already piped is left alone (`pipe-pane -o` would *close* the running pipe).
pub fn set(socket: &Option<String>, tmux_name: &str, name: &str, on: bool) -> Result<String, String> {
    let dir = root(&crate::headless::load()["settings"]).join(slug(name));
    let t = format!("={tmux_name}:");
    let piped = crate::pty::tmux_cmd(socket)
        .args(["display-message", "-p", "-t", &t, "#{pane_pipe}"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
        .unwrap_or(false);
    if on == piped {
        return Ok(dir.display().to_string());
    }
    let mut c = crate::pty::tmux_cmd(socket);
    if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        // the state file is passed along: the tmux server's environment may not have it
        let cmd = format!("TYOTOR_STATE={} {} rec --name {} --cols #{{pane_width}} --rows #{{pane_height}}", q(&crate::state_path().display().to_string()), q(&exe.display().to_string()), q(name));
        c.args(["pipe-pane", "-t", &t, &cmd]);
    } else {
        c.args(["pipe-pane", "-t", &t]);
    }
    let out = c.output().map_err(|e| format!("tmux: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(dir.display().to_string())
}

#[tauri::command]
pub async fn record_set(tmux_name: String, name: String, on: bool, tmux_socket: Option<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || set(&tmux_socket, &tmux_name, &name, on)).await.map_err(|e| e.to_string())?
}

fn casts(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |e| e == "cast")).collect();
    v.sort();
    v
}

/// Replay to `out`; idle gaps longer than `max_idle` seconds are shortened.
pub fn play(path: &Path, speed: f64, max_idle: f64, mut out: impl Write, sleep: bool) -> std::io::Result<f64> {
    let rd = std::io::BufReader::new(std::fs::File::open(path)?);
    let (mut last, mut total) = (0.0f64, 0.0f64);
    for line in rd.lines().skip(1) {
        let Ok(v) = serde_json::from_str::<Value>(&line?) else { continue };
        let (Some(t), Some("o"), Some(data)) = (v[0].as_f64(), v[1].as_str(), v[2].as_str()) else { continue };
        let gap = (t - last).clamp(0.0, max_idle) / speed.max(0.01);
        last = t;
        total += gap;
        if sleep {
            std::thread::sleep(Duration::from_secs_f64(gap));
        }
        out.write_all(data.as_bytes())?;
        out.flush()?;
    }
    Ok(total)
}

/// `tyotor play <agent|file.cast> [--speed 2] [--max-idle 2] [--list]`
pub fn play_cli(args: &[String]) {
    let (mut what, mut speed, mut idle, mut list) = (String::new(), 1.0, 2.0, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--speed" => speed = it.next().and_then(|s| s.parse().ok()).unwrap_or(1.0),
            "--max-idle" => idle = it.next().and_then(|s| s.parse().ok()).unwrap_or(2.0),
            "--list" => list = true,
            _ => what = a.clone(),
        }
    }
    let base = root(&crate::headless::load()["settings"]);
    if what.is_empty() {
        println!("recordings in {}:", base.display());
        for d in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let c = casts(&d.path());
            let size: u64 = c.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum();
            println!("  {:<32} {:>3} file(s) {:>8.1} MB", d.file_name().to_string_lossy(), c.len(), size as f64 / 1e6);
        }
        println!("usage: tyotor play <agent|file.cast> [--speed 2] [--max-idle 2] [--list]");
        return;
    }
    let file = if Path::new(&what).is_file() {
        PathBuf::from(&what)
    } else {
        let c = casts(&base.join(slug(&what)));
        if list {
            for p in &c {
                println!("{}  {:.1} MB", p.display(), p.metadata().map(|m| m.len()).unwrap_or(0) as f64 / 1e6);
            }
            return;
        }
        match c.last() {
            Some(p) => p.clone(),
            None => return eprintln!("tyotor play: no recording for '{what}' in {}", base.display()),
        }
    };
    eprintln!("playing {} (Ctrl+C stops)", file.display());
    if let Err(e) = play(&file, speed, idle, std::io::stdout().lock(), true) {
        eprintln!("tyotor play: {e}");
    }
    print!("\x1b[0m\x1b[?25h\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hands the bytes over in small pieces, cutting UTF-8 sequences
    struct Chunks(Vec<u8>, usize);
    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = 2.min(self.0.len() - self.1).min(buf.len());
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        }
    }

    #[test]
    fn record_then_play_round_trip() {
        let dir = std::env::temp_dir().join(format!("tyotor-rec-{}", std::process::id()));
        let text = "hello \x1b[32m金价\x1b[0m ✓\r\n";
        record(Chunks(text.as_bytes().to_vec(), 0), &dir, "t", 80, 24).unwrap();
        let files = casts(&dir);
        assert_eq!(files.len(), 1);
        let raw = std::fs::read_to_string(&files[0]).unwrap();
        let head: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert_eq!((head["version"].as_u64(), head["width"].as_u64(), head["height"].as_u64()), (Some(2), Some(80), Some(24)));
        assert!(!raw.contains('\u{fffd}')); // no sequence was broken at a read boundary
        let mut out = vec![];
        play(&files[0], 1.0, 2.0, &mut out, false).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), text);
        assert_eq!(slug("FX / Gold trader"), "FX---Gold-trader");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
