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

/// `tyotor boxes <host>`: what the Remote box dialog would list.
pub fn boxes_cli(args: &[String]) {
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
pub async fn remote_list(host: String) -> RemoteBox {
    let h = host.clone();
    tauri::async_runtime::spawn_blocking(move || list(&h))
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
        let r = Remote { host: "oldnuc".into(), socket: Some("tyotor".into()), tmux: "it's".into() };
        let a = attach_args(&r).unwrap();
        assert_eq!(a[a.len() - 2], "oldnuc");
        assert_eq!(a[a.len() - 1], "PATH=\"$PATH:/usr/local/bin:/opt/homebrew/bin\" exec env -u TMUX tmux -L tyotor attach-session -t '=it'\\''s'");
        let plain = attach_args(&Remote { host: "devmac".into(), socket: None, tmux: "Reach_Mac".into() }).unwrap();
        assert!(plain[plain.len() - 1].ends_with("attach-session -t '=Reach_Mac'"));
        assert!(attach_args(&Remote { host: "-x".into(), socket: None, tmux: "a".into() }).is_err());
        assert!(attach_args(&Remote { host: "h".into(), socket: Some("a b".into()), tmux: "a".into() }).is_err());
    }
}
