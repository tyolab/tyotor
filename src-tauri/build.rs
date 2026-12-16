use std::process::Command;

fn out(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd).args(args).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

fn main() {
    // "<commit>[+] <build time>": shown next to the brand and by `tyotor --version`
    let mut git = out("git", &["rev-parse", "--short", "HEAD"]);
    if !git.is_empty() && !out("git", &["status", "--porcelain", "--untracked-files=no"]).is_empty() {
        git.push('+');
    }
    let when = out("date", &["+%Y-%m-%d %H:%M"]);
    println!("cargo:rustc-env=TYOTOR_BUILD={} {}", if git.is_empty() { "nogit".into() } else { git }, when);
    println!("cargo:rerun-if-changed=../.git/HEAD");
    println!("cargo:rerun-if-changed=../.git/index");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../src");
    tauri_build::build()
}
