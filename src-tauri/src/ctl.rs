//! Tiny local control channel between the headless console and a running GUI.
//! Unix socket, one JSON line in, one JSON line out. The GUI owns state.json while it
//! runs, so state-changing actions from the console are delegated to it.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::Duration;

/// What this instance understands over ctl (bump when adding commands).
pub const CAPS: &[&str] = &["open-window", "open-window-create", "add-session", "add-project", "default-last", "hibernated-add", "remove-session", "quick", "quit"];

pub fn sock_path() -> PathBuf {
    let base = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    base.join(format!("tyotor-{}.sock", whoami()))
}

fn whoami() -> String {
    std::env::var("USER").unwrap_or_else(|_| "user".into())
}

/// Send a request to the GUI. Err = GUI not running.
pub fn request(req: Value) -> Result<Value, String> {
    #[cfg(unix)]
    {
        let mut s = std::os::unix::net::UnixStream::connect(sock_path()).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(3))).ok();
        writeln!(s, "{req}").map_err(|e| e.to_string())?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
        serde_json::from_str(&line).map_err(|e| e.to_string())
    }
    #[cfg(not(unix))]
    {
        let _ = req;
        Err("not supported".into())
    }
}

pub fn gui_running() -> bool {
    request(json!({"cmd": "ping"})).is_ok()
}

/// GUI side: accept requests and forward them to the webview as `ctl` events.
#[cfg(unix)]
pub fn serve(app: tauri::AppHandle) {
    use tauri::Emitter;
    let path = sock_path();
    if request(json!({"cmd": "ping"})).is_ok() {
        eprintln!("tyotor: another GUI already owns {}", path.display());
        return;
    }
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = std::os::unix::net::UnixListener::bind(&path) else { return };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    std::thread::Builder::new()
        .name("tyotor-ctl".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut line = String::new();
                let mut r = BufReader::new(&conn);
                if r.read_line(&mut line).is_err() {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap_or(json!({}));
                let reply = if req["cmd"] == "ping" {
                    // caps let a newer launcher detect an older running instance
                    json!({"ok": true, "gui": true, "caps": CAPS, "build": crate::BUILD, "stale": crate::stale()})
                } else if req["cmd"] == "quit" || req["cmd"] == "restart" {
                    let mut w = &conn;
                    let _ = writeln!(w, "{}", json!({"ok": true}));
                    crate::quit(&app, req["cmd"] == "restart");
                    continue;
                } else {
                    let _ = app.emit("ctl", req);
                    json!({"ok": true, "queued": true})
                };
                let mut w = &conn;
                let _ = writeln!(w, "{reply}");
            }
        })
        .ok();
}

#[cfg(not(unix))]
pub fn serve(_app: tauri::AppHandle) {}
