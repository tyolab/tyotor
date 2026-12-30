//! Git worktree per coding agent: several agents in one repository, each on its own branch
//! and folder, plus what the diff/merge panel needs. Plain `git` calls; nothing is cached.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git").arg("-C").arg(dir).args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").output().map_err(|e| format!("git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim_end().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

fn slug(s: &str) -> String {
    let s: String = s.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    s.split('-').filter(|x| !x.is_empty()).collect::<Vec<_>>().join("-")
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GitInfo {
    pub repo: Option<String>,
    pub branch: Option<String>,
}

/// The repository a folder belongs to (its main checkout, even from inside a worktree).
pub fn info(cwd: &str) -> GitInfo {
    let Ok(common) = git(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else { return GitInfo::default() };
    let repo = Path::new(&common).parent().map(|p| p.display().to_string());
    GitInfo { repo, branch: git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).ok() }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Added {
    pub path: String,
    pub branch: String,
    pub base: String,
    pub repo: String,
}

fn root() -> PathBuf {
    std::env::var_os("TYOTOR_WORKTREES").map(PathBuf::from).unwrap_or_else(|| dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("tyotor/worktrees"))
}

/// New branch `tyotor/<name>` off the repo's current branch, checked out in its own folder.
pub fn add(cwd: &str, name: &str) -> Result<Added, String> {
    let repo = info(cwd).repo.ok_or("not a git repository")?;
    let base = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if base == "HEAD" {
        return Err("the repository is on a detached HEAD: check out a branch first".into());
    }
    let sl = slug(name);
    if sl.is_empty() {
        return Err("name needed".into());
    }
    let rname = Path::new(&repo).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into());
    let (mut branch, mut path) = (format!("tyotor/{sl}"), root().join(&rname).join(&sl));
    let mut n = 2;
    while path.exists() || git(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok() {
        branch = format!("tyotor/{sl}-{n}");
        path = root().join(&rname).join(format!("{sl}-{n}"));
        n += 1;
    }
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    git(&repo, &["worktree", "add", "-b", &branch, &path.display().to_string()])?;
    Ok(Added { path: path.display().to_string(), branch, base, repo })
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub exists: bool,
    /// `git status --short` of the worktree (uncommitted work)
    pub dirty: String,
    /// commits on the branch that the base doesn't have
    pub ahead: usize,
    /// commits on the base that the branch doesn't have
    pub behind: usize,
    pub log: String,
    pub stat: String,
    /// committed + uncommitted changes against the merge base (capped)
    pub diff: String,
    pub truncated: bool,
    /// the main checkout: its branch and whether it has uncommitted changes
    pub repo_branch: String,
    pub repo_dirty: bool,
}

pub fn status(repo: &str, path: &str, branch: &str, base: &str) -> Status {
    if !Path::new(path).join(".git").exists() {
        return Status::default();
    }
    let count = |range: &str| git(repo, &["rev-list", "--count", range]).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    let mb = git(repo, &["merge-base", base, branch]).unwrap_or_else(|_| base.to_string());
    let mut diff = git(path, &["diff", "--no-color", &mb]).unwrap_or_default();
    const CAP: usize = 300_000;
    let truncated = diff.len() > CAP;
    if truncated {
        let mut cut = CAP;
        while !diff.is_char_boundary(cut) {
            cut -= 1;
        }
        diff.truncate(cut);
    }
    Status {
        exists: true,
        dirty: git(path, &["status", "--short"]).unwrap_or_default(),
        ahead: count(&format!("{base}..{branch}")),
        behind: count(&format!("{branch}..{base}")),
        log: git(repo, &["log", "--oneline", "-n", "30", &format!("{base}..{branch}")]).unwrap_or_default(),
        stat: git(path, &["diff", "--stat", "--no-color", &mb]).unwrap_or_default(),
        diff,
        truncated,
        repo_branch: git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default(),
        repo_dirty: !git(repo, &["status", "--short", "--untracked-files=no"]).unwrap_or_default().is_empty(),
    }
}

/// Merge the agent's branch into the base, in the main checkout. Refuses unless the main
/// checkout is on the base branch and clean; a conflicting merge is aborted, never left half done.
pub fn merge(repo: &str, branch: &str, base: &str) -> Result<String, String> {
    let cur = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if cur != base {
        return Err(format!("{repo} is on '{cur}', not '{base}': check out {base} there first"));
    }
    if !git(repo, &["status", "--short", "--untracked-files=no"])?.is_empty() {
        return Err(format!("{repo} has uncommitted changes: commit or stash them first"));
    }
    match git(repo, &["merge", "--no-ff", "--no-edit", branch]) {
        Ok(out) => Ok(out),
        Err(e) => {
            let _ = git(repo, &["merge", "--abort"]);
            Err(format!("merge stopped and was undone (conflicts?): {e}"))
        }
    }
}

/// Remove the folder (git refuses if it holds uncommitted work). The branch is kept.
pub fn remove(repo: &str, path: &str) -> Result<(), String> {
    git(repo, &["worktree", "remove", path]).map(|_| ())
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Changes {
    pub repo: bool,
    pub branch: String,
    /// `git status --short`
    pub dirty: String,
    /// uncommitted changes against HEAD, new (untracked) text files included
    pub diff: String,
    pub truncated: bool,
}

/// What is uncommitted in the folder an agent works in, for the review panel. Read-only:
/// the index is not touched (untracked files are diffed against /dev/null one by one).
pub fn changes(cwd: &str) -> Changes {
    let Ok(top) = git(cwd, &["rev-parse", "--show-toplevel"]) else { return Changes::default() };
    const CAP: usize = 300_000;
    let mut diff = git(&top, &["diff", "--no-color", "HEAD"]).or_else(|_| git(&top, &["diff", "--no-color"])).unwrap_or_default();
    let untracked = git(&top, &["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
    for f in untracked.lines().take(40) {
        if diff.len() > CAP {
            break;
        }
        if std::fs::metadata(Path::new(&top).join(f)).map(|m| m.len() > 100_000).unwrap_or(true) {
            continue;
        }
        // exits 1 when the files differ, which is always: take stdout whatever the status
        if let Ok(o) = Command::new("git").arg("-C").arg(&top).args(["diff", "--no-color", "--no-index", "--", "/dev/null", f]).output() {
            let d = String::from_utf8_lossy(&o.stdout);
            if !d.contains("\nBinary files ") && !d.is_empty() {
                if !diff.is_empty() {
                    diff.push('\n');
                }
                diff.push_str(d.trim_end());
            }
        }
    }
    let truncated = diff.len() > CAP;
    if truncated {
        let mut cut = CAP;
        while !diff.is_char_boundary(cut) {
            cut -= 1;
        }
        diff.truncate(cut);
    }
    Changes { repo: true, branch: git(&top, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default(), dirty: git(&top, &["status", "--short"]).unwrap_or_default(), diff, truncated }
}

#[tauri::command]
pub async fn git_changes(cwd: String) -> Changes {
    tauri::async_runtime::spawn_blocking(move || changes(&cwd)).await.unwrap_or_default()
}

#[tauri::command]
pub async fn git_info(cwd: String) -> GitInfo {
    tauri::async_runtime::spawn_blocking(move || info(&cwd)).await.unwrap_or_default()
}
#[tauri::command]
pub async fn worktree_add(cwd: String, name: String) -> Result<Added, String> {
    tauri::async_runtime::spawn_blocking(move || add(&cwd, &name)).await.map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn worktree_status(repo: String, path: String, branch: String, base: String) -> Status {
    tauri::async_runtime::spawn_blocking(move || status(&repo, &path, &branch, &base)).await.unwrap_or_default()
}
#[tauri::command]
pub async fn worktree_merge(repo: String, branch: String, base: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || merge(&repo, &branch, &base)).await.map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn worktree_remove(repo: String, path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || remove(&repo, &path)).await.map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_status_merge_remove() {
        let tmp = std::env::temp_dir().join(format!("tyotor-wt-{}", std::process::id()));
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::env::set_var("TYOTOR_WORKTREES", tmp.join("wt"));
        let r = repo.display().to_string();
        let g = |args: &[&str]| git(&r, args).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.email", "t@example.invalid"]);
        g(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "first"]);
        assert!(info(tmp.to_str().unwrap()).repo.is_none());

        let a = add(&r, "Fix Importer").unwrap();
        assert_eq!((a.branch.as_str(), a.base.as_str()), ("tyotor/fix-importer", "main"));
        assert_eq!(info(&a.path).repo.as_deref(), Some(r.as_str())); // from inside the worktree
        assert_eq!(add(&r, "fix importer").unwrap().branch, "tyotor/fix-importer-2");

        std::fs::write(Path::new(&a.path).join("a.txt"), "one\ntwo\n").unwrap();
        let st = status(&r, &a.path, &a.branch, &a.base);
        assert!(st.exists && st.dirty.contains("a.txt") && st.ahead == 0 && st.diff.contains("+two"));
        assert!(remove(&r, &a.path).is_err()); // uncommitted work is never thrown away

        git(&a.path, &["commit", "-qam", "two"]).unwrap();
        let st = status(&r, &a.path, &a.branch, &a.base);
        assert!(st.dirty.is_empty() && st.ahead == 1 && st.log.contains("two"));

        // main checkout dirty → refuse; conflicting change → merge undone
        std::fs::write(repo.join("a.txt"), "ONE\n").unwrap();
        assert!(merge(&r, &a.branch, "main").unwrap_err().contains("uncommitted"));
        g(&["commit", "-qam", "conflict"]);
        assert!(merge(&r, &a.branch, "main").unwrap_err().contains("undone"));
        assert!(g(&["status", "--short"]).is_empty());
        g(&["reset", "-q", "--hard", "HEAD~1"]);
        merge(&r, &a.branch, "main").unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "one\ntwo\n");
        assert!(merge(&r, &a.branch, "other").unwrap_err().contains("not 'other'"));

        // review panel: uncommitted edit + a new file, index untouched
        std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(repo.join("new.txt"), "hello\n").unwrap();
        let c = changes(&r);
        assert!(c.repo && c.branch == "main" && c.diff.contains("+three") && c.diff.contains("+hello") && c.diff.contains("b/new.txt"));
        assert!(g(&["status", "--short"]).contains("?? new.txt"));
        assert!(!changes(tmp.to_str().unwrap()).repo);
        g(&["checkout", "-q", "a.txt"]);
        std::fs::remove_file(repo.join("new.txt")).unwrap();

        remove(&r, &a.path).unwrap();
        assert!(!Path::new(&a.path).exists() && !status(&r, &a.path, &a.branch, "main").exists);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
