//! Multi-machine deck: tmux sessions on other boxes, shown as panes over ssh.
//!
//! A remote pane is a local pty running `ssh -t <host> tmux [-L <socket>] attach -t <name>`.
//! The agent lives on the other box: nothing of it runs here, so there is no status file,
//! meter, hibernate or schedule for it. A box that runs Tyotor itself (`tyotor restore`)
//! shows its agents by their deck names, because Tyotor labels its tmux sessions.
//!
//! ssh runs with BatchMode for listing (never hangs on a password prompt); key-based login
//! must already work. `TYOTOR_SSH` replaces the `ssh` binary (tests).

use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Remote {
    pub host: String,
    /// tmux socket name on the remote box (`tmux -L <socket>`); None = its default server
    #[serde(default)]
    pub socket: Option<String>,
    pub tmux: String,
    /// transport plugin id (a file in `transports/`); None = ssh
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSession {
    pub socket: Option<String>,
    pub tmux: String,
    pub attached: bool,
    pub cwd: String,
    pub command: String,
    /// deck name / Parley handle when the remote box runs Tyotor
    pub name: Option<String>,
    pub agent: Option<String>,
    /// set by transports that list several machines at once
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteBox {
    pub host: String,
    pub sessions: Vec<RemoteSession>,
    pub error: Option<String>,
}

pub fn ssh_bin() -> String {
    std::env::var("TYOTOR_SSH").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "ssh".into())
}

/// A host we are willing to hand to ssh: `[user@]name[:port-less]`, never an option.
pub fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 255
        && !h.starts_with('-')
        && h.chars().all(|c| c.is_ascii_alphanumeric() || "._-@:[]".contains(c))
}

fn valid_socket(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// `Host` aliases from an ssh config (patterns and negations left out).
pub fn parse_hosts(cfg: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for l in cfg.lines() {
        let l = l.trim();
        let Some((k, rest)) = l.split_once(|c: char| c.is_whitespace() || c == '=') else { continue };
        if !k.eq_ignore_ascii_case("host") {
            continue;
        }
        for h in rest.split_whitespace() {
            let h = h.trim_matches('"');
            if !h.contains(['*', '?', '!']) && valid_host(h) && !out.iter().any(|o| o == h) {
                out.push(h.to_string());
            }
        }
    }
    out
}

#[tauri::command]
pub fn remote_hosts() -> Vec<String> {
    let p = dirs::home_dir().unwrap_or_default().join(".ssh/config");
    parse_hosts(&std::fs::read_to_string(p).unwrap_or_default())
}

/// Field separator: we send 0x1f; tmux >= 3.4 prints control characters escaped (`\037`),
/// older ones print them raw. Both are accepted.
const SEP: &str = "\\037";

/// The remote shell line that lists both servers (Tyotor's own socket first).
fn list_script() -> String {
    let fmt = "#{session_name}\u{1f}#{session_attached}\u{1f}#{pane_current_path}\u{1f}#{pane_current_command}\u{1f}#{@tyotor_name}\u{1f}#{@tyotor_agent}";
    let q = crate::pty::sh_quote(fmt);
    format!(
        "PATH=\"$PATH:/usr/local/bin:/opt/homebrew/bin\"; command -v tmux >/dev/null 2>&1 || {{ echo TYT-NOTMUX; exit 0; }}; echo TYT-OK; \
         tmux -L tyotor list-sessions -F {q} 2>/dev/null | sed 's/^/TYT-S tyotor\u{1f}/'; \
         tmux list-sessions -F {q} 2>/dev/null | sed 's/^/TYT-S \u{1f}/'"
    )
}

pub fn parse_list(out: &str) -> Vec<RemoteSession> {
    out.lines()
        .filter_map(|l| {
            let l = l.strip_prefix("TYT-S ")?.replace('\u{1f}', SEP);
            let f: Vec<&str> = l.split(SEP).collect();
            if f.len() < 7 || f[1].is_empty() {
                return None;
            }
            let opt = |s: &str| Some(s.to_string()).filter(|s| !s.is_empty());
            Some(RemoteSession {
                socket: opt(f[0]),
                tmux: f[1].into(),
                attached: f[2] != "0",
                cwd: f[3].into(),
                command: f[4].into(),
                name: opt(f[5]),
                agent: opt(f[6]),
                host: None,
            })
        })
        // the remote box's own console sessions are not agents
        .filter(|s| !(s.socket.as_deref() == Some("tyotor") && (s.tmux == "supervisor" || s.tmux == "scheduler")))
        .collect()
}

pub fn list(host: &str) -> RemoteBox {
    let fail = |e: String| RemoteBox { host: host.into(), sessions: vec![], error: Some(e) };
    if !valid_host(host) {
        return fail("not a valid host name".into());
    }
    let out = Command::new(ssh_bin())
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=6", "-T", "--", host, &list_script()])
        .stdin(Stdio::null())
        .output();
    let o = match out {
        Ok(o) => o,
        Err(e) => return fail(format!("ssh: {e}")),
    };
    let txt = String::from_utf8_lossy(&o.stdout);
    if txt.contains("TYT-NOTMUX") {
        return fail("tmux is not installed on that box".into());
    }
    if !txt.contains("TYT-OK") {
        let err = String::from_utf8_lossy(&o.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no answer").trim().to_string();
        return fail(last);
    }
    RemoteBox { host: host.into(), sessions: parse_list(&txt), error: None }
}

// ---------------------------------------------------------------- transport plugins
//
// Besides ssh, a pane can reach another machine through a *transport*: any executable in
// `<config dir>/transports/`, named by its file name. Protocol (see plugins/transports/reach):
//   <plugin> list [host]              lines "host\tsession\tattached(0/1)\tlabel"
//   <plugin> attach <host> <session>  runs in the pane's terminal
// Tyotor knows nothing else about the transport.

/// The Reach transport ships with Tyotor as a plugin file, not as code paths.
const REACH_PLUGIN: &str = include_str!("../../plugins/transports/reach");

pub fn transports_dir() -> std::path::PathBuf {
    crate::state_path().parent().map(|p| p.to_path_buf()).unwrap_or_default().join("transports")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Write the bundled plugins that are missing (never overwrites: the user may edit them).
pub fn install_bundled(reach: bool) {
    let dir = transports_dir();
    let f = dir.join("reach");
    if !reach || f.exists() || std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if std::fs::write(&f, REACH_PLUGIN).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755));
        }
    }
}

fn plugin(id: &str) -> Result<std::path::PathBuf, String> {
    if !valid_id(id) {
        return Err(format!("not a valid transport name: {id}"));
    }
    let f = transports_dir().join(id);
    if f.is_file() { Ok(f) } else { Err(format!("no transport plugin '{id}' in {}", transports_dir().display())) }
}

/// ids of the installed transport plugins
pub fn transports() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(transports_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_id(n))
        .collect();
    v.sort();
    v
}

#[tauri::command]
pub fn remote_transports() -> Vec<String> {
    transports()
}

/// "host\tsession\tattached\tlabel" lines of a transport's `list`
pub fn parse_plugin_list(out: &str) -> Vec<RemoteSession> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 2 || f[0].trim().is_empty() || f[1].trim().is_empty() {
                return None;
            }
            Some(RemoteSession {
                socket: None,
                tmux: f[1].trim().into(),
                attached: f.get(2).map(|x| x.trim() == "1").unwrap_or(false),
                cwd: String::new(),
                command: String::new(),
                name: f.get(3).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()),
                agent: None,
                host: Some(f[0].trim().into()),
            })
        })
        .collect()
}

/// Sessions a transport can reach; `host` empty = every machine it knows.
pub fn list_via(via: &str, host: &str) -> RemoteBox {
    let fail = |e: String| RemoteBox { host: host.into(), sessions: vec![], error: Some(e) };
    if !host.is_empty() && !valid_host(host) {
        return fail("not a valid host name".into());
    }
    let exe = match plugin(via) {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let mut c = Command::new(exe);
    c.arg("list");
    if !host.is_empty() {
        c.arg(host);
    }
    let mut child = match c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return fail(format!("{via}: {e}")),
    };
    // a plugin that hangs must not hang the dialog
    let t0 = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed().as_secs() >= 30 => {
                let _ = child.kill();
                let _ = child.wait();
                return fail(format!("{via}: no answer after 30 s"));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => return fail(format!("{via}: {e}")),
        }
    }
    let o = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return fail(format!("{via}: {e}")),
    };
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        return fail(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the transport failed").trim().to_string());
    }
    RemoteBox { host: host.into(), sessions: parse_plugin_list(&String::from_utf8_lossy(&o.stdout)), error: None }
}

/// program + argv of a pane's process
pub fn attach_cmd(r: &Remote) -> Result<(String, Vec<String>), String> {
    match r.via.as_deref().filter(|v| !v.is_empty()) {
        None => Ok((ssh_bin(), attach_args(r)?)),
        Some(via) => {
            if !valid_host(&r.host) {
                return Err(format!("not a valid host name: {}", r.host));
            }
            if r.tmux.is_empty() || r.tmux.starts_with('-') {
                return Err("remote pane has no session name".into());
            }
            Ok((plugin(via)?.display().to_string(), vec!["attach".into(), r.host.clone(), r.tmux.clone()]))
        }
    }
}

/// `tyotor boxes <host>`: what the Remote box dialog would list.
pub fn boxes_cli(args: &[String]) {
    // `tyotor boxes --via reach [host]`: through a transport plugin
    if args.first().map(String::as_str) == Some("--via") {
        let via = args.get(1).cloned().unwrap_or_default();
        install_bundled(true);
        let b = list_via(&via, args.get(2).map(String::as_str).unwrap_or(""));
        match &b.error {
            Some(e) => println!("{via}: {e}"),
            None => {
                println!("{via}: {} session(s)", b.sessions.len());
                for s in &b.sessions {
                    println!("  {:<12} {:<34} {}{}", s.host.clone().unwrap_or_default(), s.tmux, s.name.clone().unwrap_or_default(), if s.attached { "  (attached)" } else { "" });
                }
            }
        }
        return;
    }
    for h in args {
        let b = list(h);
        match &b.error {
            Some(e) => println!("{h}: {e}"),
            None => {
                println!("{h}: {} session(s)", b.sessions.len());
                for s in &b.sessions {
                    println!("  {:<28} {:<16} {:<12} {}{}", s.name.clone().unwrap_or_else(|| s.tmux.clone()), s.socket.as_deref().map(|x| format!("tmux -L {x}")).unwrap_or_else(|| "tmux".into()), s.command, s.cwd, if s.attached { "  (attached)" } else { "" });
                }
            }
        }
    }
}

#[tauri::command]
pub async fn remote_list(host: String, via: Option<String>) -> RemoteBox {
    let h = host.clone();
    tauri::async_runtime::spawn_blocking(move || match via.as_deref().filter(|v| !v.is_empty()) {
        Some(v) => list_via(v, &h),
        None => list(&h),
    })
        .await
        .unwrap_or_else(|e| RemoteBox { host, sessions: vec![], error: Some(e.to_string()) })
}

/// argv (after the ssh binary) of the pane's process.
pub fn attach_args(r: &Remote) -> Result<Vec<String>, String> {
    if !valid_host(&r.host) {
        return Err(format!("not a valid host name: {}", r.host));
    }
    if r.tmux.is_empty() {
        return Err("remote pane has no tmux session name".into());
    }
    let sock = match r.socket.as_deref().filter(|s| !s.is_empty()) {
        Some(s) if valid_socket(s) => format!(" -L {s}"),
        Some(s) => return Err(format!("not a valid tmux socket name: {s}")),
        None => String::new(),
    };
    // TERM travels with ssh -t; unset TMUX in case the login shell sits in tmux itself
    // a Mac's non-login ssh shell has no Homebrew on PATH; the target is always quoted because an
    // unquoted word starting with "=" is a command lookup in zsh ("zsh: Reach_Mac not found")
    let line = format!("PATH=\"$PATH:/usr/local/bin:/opt/homebrew/bin\" exec env -u TMUX tmux{sock} attach-session -t {}", format!("'={}'", r.tmux.replace('\'', "'\\''")));
    Ok(["-t", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "--", &r.host, &line].iter().map(|s| s.to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_list_lines() {
        let v = parse_plugin_list("work3\ttyotor.trader-asx\t1\ttrader-asx\nwatch1\tmain\n\nbroken\n\tx\n");
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].host.as_deref(), v[0].tmux.as_str(), v[0].attached, v[0].name.as_deref()), (Some("work3"), "tyotor.trader-asx", true, Some("trader-asx")));
        assert_eq!((v[1].host.as_deref(), v[1].tmux.as_str(), v[1].attached, v[1].name.as_deref()), (Some("watch1"), "main", false, None));
        assert!(valid_id("reach") && !valid_id("../x") && !valid_id(""));
    }

    #[test]
    fn hosts_from_ssh_config() {
        let cfg = "Host *\n  User x\nHost alpha beta\n\tHostName 10.0.0.1\nhost=gamma\nHost !bad web-?.x\nHost -oProxyCommand=evil\nHost alpha\n";
        assert_eq!(parse_hosts(cfg), vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn host_validation() {
        for ok in ["oldnuc", "dev@10.0.0.4", "a.b-c", "[::1]"] {
            assert!(valid_host(ok), "{ok}");
        }
        for bad in ["", "-oProxyCommand=x", "a b", "a;b", "a$(x)", "a'b"] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn list_parsing() {
        let s = "\u{1f}";
        let out = format!(
            "motd noise\nTYT-OK\nTYT-S tyotor{s}trader\\0371\\037/data/t{s}claude{s}Trader{s}box-trader\nTYT-S tyotor{s}supervisor{s}0{s}/{s}tyotor{s}{s}\nTYT-S {s}main{s}0{s}/home/u{s}bash{s}{s}\n"
        );
        let v = parse_list(&out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].socket.as_deref(), Some("tyotor"));
        assert_eq!(v[0].name.as_deref(), Some("Trader"));
        assert!(v[0].attached);
        assert_eq!(v[1].socket, None);
        assert_eq!(v[1].tmux, "main");
        assert_eq!(v[1].name, None);
    }

    #[test]
    fn attach_command() {
        let r = Remote { host: "oldnuc".into(), socket: Some("tyotor".into()), tmux: "it's".into(), via: None };
        let a = attach_args(&r).unwrap();
        assert_eq!(a[a.len() - 2], "oldnuc");
        assert_eq!(a[a.len() - 1], "PATH=\"$PATH:/usr/local/bin:/opt/homebrew/bin\" exec env -u TMUX tmux -L tyotor attach-session -t '=it'\\''s'");
        let plain = attach_args(&Remote { host: "devmac".into(), socket: None, tmux: "Reach_Mac".into(), via: None }).unwrap();
        assert!(plain[plain.len() - 1].ends_with("attach-session -t '=Reach_Mac'"));
        assert!(attach_args(&Remote { host: "-x".into(), socket: None, tmux: "a".into(), via: None }).is_err());
        assert!(attach_args(&Remote { host: "h".into(), socket: Some("a b".into()), tmux: "a".into(), via: None }).is_err());
    }
}
