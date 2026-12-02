//! Port of workspace.py: workspace isolation by mutation risk. Read-only work may use the project; everything else
//! gets a worktree.
use crate::config::realpath;
use crate::error::{Error, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

// ponytail: one worktree add/remove at a time process-wide (git ref/lock contention); per-repo locks if it ever shows
static WT: Mutex<()> = Mutex::new(());
/// worktree -> its `.git` file exactly as git wrote it
static POINTERS: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run `f` holding the worktree lock (merges move refs while sibling threads add worktrees).
pub fn with_wt<R>(f: impl FnOnce() -> R) -> R {
    let _g = WT.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// The project row fields workspace needs (Python passes a dict).
#[derive(Debug, Clone, Default)]
pub struct Project {
    pub path: String,
    pub is_git: bool,
    pub git_sha: Option<String>,
}

impl Project {
    /// From a project dict/row as JSON (`is_git` may be 0/1; empty `git_sha` is falsy).
    pub fn from_value(v: &Value) -> Project {
        Project {
            path: v.get("path").and_then(Value::as_str).unwrap_or_default().to_string(),
            is_git: v.get("is_git").is_some_and(crate::security::truthy),
            git_sha: v.get("git_sha").and_then(Value::as_str).map(str::to_string),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<GitOut> {
    let mut cmd = Command::new("git");
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    let mut child = cmd.spawn()?;
    let drain = |mut r: Box<dyn Read + Send>| std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = r.read_to_end(&mut b);
        b
    });
    let so = drain(Box::new(child.stdout.take().unwrap()));
    let se = drain(Box::new(child.stderr.take().unwrap()));
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("git {args:?} timed out after 60 seconds"))));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(GitOut {
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&so.join().unwrap_or_default()).into_owned(),
        stderr: String::from_utf8_lossy(&se.join().unwrap_or_default()).into_owned(),
    })
}

/// Every host git call inside a worktree goes through here. The worker can write that worktree, including its
/// `.git` pointer file: redirected to a gitdir it made (core.fsmonitor, filter drivers), the host's own
/// unsandboxed git would run its code. A pointer that differs from the one git wrote is refused (fail closed).
pub fn git(args: &[&str], cwd: Option<&Path>) -> Result<GitOut> {
    if let Some(c) = cwd {
        let want = POINTERS.lock().unwrap_or_else(|e| e.into_inner()).get(&realpath(c)).cloned();
        if let Some(want) = want {
            let have = std::fs::read_to_string(c.join(".git")).ok();
            if have.as_deref() != Some(want.as_str()) {
                return Err(Error::Workspace(format!("{}/.git was changed inside the worktree; refusing to run git there", c.display())));
            }
        }
    }
    run_git(args, cwd)
}

/// `branch=false` gives a detached worktree: work happens but can never be applied (shadow/replay).
pub fn prepare(project: &Project, run_id: &str, write: bool, isolation: &str, root: &Path, branch: bool, base: &str) -> Result<PathBuf> {
    if isolation == "native" && !write && base == "HEAD" {
        return Ok(PathBuf::from(&project.path));
    }
    if !project.is_git || project.git_sha.as_deref().is_none_or(str::is_empty) {
        return Err(Error::Workspace("isolated execution needs a git repository with at least one commit".into()));
    }
    let dest = root.join(run_id);
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let dest_s = dest.to_string_lossy().into_owned();
    let branch_name = format!("intentocracy/{run_id}");
    let mut args: Vec<&str> = vec!["-C", &project.path, "worktree", "add"];
    if write && branch {
        args.extend(["-b", &branch_name]);
    } else {
        args.push("--detach");
    }
    args.extend([dest_s.as_str(), base]);
    let out = {
        let _g = WT.lock().unwrap_or_else(|e| e.into_inner());
        git(&args, None)?
    };
    if out.code != 0 {
        return Err(Error::Workspace(out.stderr.trim().to_string()));
    }
    let ptr = std::fs::read_to_string(dest.join(".git"))?;
    POINTERS.lock().unwrap_or_else(|e| e.into_inner()).insert(realpath(&dest), ptr);
    Ok(dest)
}

pub const GENERATED: [&str; 9] = ["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".DS_Store", "node_modules", ".venv", ".build", "DerivedData"];

pub fn exclude() -> Vec<String> {
    let mut v: Vec<String> = GENERATED.iter().map(|g| format!(":(exclude,glob)**/{g}/**")).collect();
    v.extend(GENERATED.iter().map(|g| format!(":(exclude,glob)**/{g}")));
    v.push(":(exclude,glob)**/*.pyc".into());
    v
}

fn generated(path: &str) -> bool {
    path.trim_matches('"').split('/').any(|p| GENERATED.contains(&p)) || path.ends_with(".pyc")
}

/// Paths the agent changed (staged, unstaged, untracked), ignoring caches and build products.
pub fn changes(workdir: &Path) -> Result<Vec<String>> {
    let out = git(&["status", "--porcelain", "--untracked-files=all"], Some(workdir))?;
    if out.code != 0 {
        return Ok(vec![]);
    }
    Ok(out.stdout.lines().map(|l| l.chars().skip(3).collect::<String>()).filter(|p| !generated(p)).collect())
}

pub fn commit_all(workdir: &Path, message: &str) -> Result<Option<String>> {
    if changes(workdir)?.is_empty() {
        return Ok(None);
    }
    let ex = exclude();
    let mut add: Vec<&str> = vec!["add", "-A", "--", "."];
    add.extend(ex.iter().map(String::as_str));
    git(&add, Some(workdir))?;
    let out = git(&["-c", "user.name=Intentocracy", "-c", "user.email=intentocracy@localhost", "commit", "-qm", message], Some(workdir))?;
    if out.code != 0 {
        return Ok(None);
    }
    Ok(Some(git(&["rev-parse", "HEAD"], Some(workdir))?.stdout.trim().to_string()))
}

/// Remove a worktree directory; branches (the evidence) are kept.
pub fn release(project: &Project, workdir: &Path) -> Result<()> {
    if workdir != Path::new(&project.path) {
        {
            let _g = WT.lock().unwrap_or_else(|e| e.into_inner());
            git(&["-C", &project.path, "worktree", "remove", "--force", &workdir.to_string_lossy()], None)?;
        }
        POINTERS.lock().unwrap_or_else(|e| e.into_inner()).remove(&realpath(workdir));
    }
    Ok(())
}

pub fn has_commit(project_path: &str, sha: &str) -> Result<bool> {
    Ok(git(&["-C", project_path, "cat-file", "-e", &format!("{sha}^{{commit}}")], None)?.code == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::git_repo;

    fn proj(path: &Path) -> Project {
        let sha = git(&["rev-parse", "HEAD"], Some(path)).unwrap().stdout.trim().to_string();
        Project { path: path.to_string_lossy().into_owned(), is_git: true, git_sha: Some(sha) }
    }
    fn prep(p: &Project, id: &str, root: &Path) -> Result<PathBuf> {
        prepare(p, id, true, "worktree", root, true, "HEAD")
    }

    #[test]
    fn worktree_isolated_from_project_tree() {
        let d = tempfile::tempdir().unwrap();
        let repo = git_repo(&d.path().join("proj"));
        let p = proj(&repo);
        assert_eq!(p.git_sha.as_ref().unwrap().len(), 40);
        let wd = prep(&p, "run_1", &d.path().join("wt")).unwrap();
        std::fs::write(wd.join("app.py"), "print('changed')\n").unwrap();
        assert_eq!(changes(&wd).unwrap(), vec!["app.py"]);
        assert_eq!(std::fs::read_to_string(repo.join("app.py")).unwrap(), "print('hi')\n");
        assert!(commit_all(&wd, "work").unwrap().is_some());
        assert_eq!(commit_all(&wd, "again").unwrap(), None);
        release(&p, &wd).unwrap();
        assert!(!wd.exists());
        assert!(git(&["rev-parse", "--verify", "-q", "intentocracy/run_1"], Some(&repo)).unwrap().code == 0, "branch is kept");
    }

    #[test]
    fn write_on_non_git_blocked() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("plain")).unwrap();
        let p = Project { path: d.path().join("plain").to_string_lossy().into_owned(), is_git: false, git_sha: None };
        assert!(matches!(prep(&p, "run_2", &d.path().join("wt")), Err(Error::Workspace(m)) if m.contains("at least one commit")));
    }

    #[test]
    fn read_native_uses_project() {
        let d = tempfile::tempdir().unwrap();
        let repo = git_repo(&d.path().join("proj"));
        let p = proj(&repo);
        assert_eq!(prepare(&p, "r", false, "native", d.path(), true, "HEAD").unwrap(), repo);
        // a non-HEAD base needs a real worktree even for reads; detached when no branch is wanted
        let wd = prepare(&p, "r2", false, "native", &d.path().join("wt"), true, "HEAD~0").unwrap();
        assert_ne!(wd, repo);
        let head = git(&["symbolic-ref", "-q", "HEAD"], Some(&wd)).unwrap();
        assert_ne!(head.code, 0, "detached");
        release(&p, &wd).unwrap();
    }

    #[test]
    fn generated_files_never_committed() {
        let d = tempfile::tempdir().unwrap();
        let repo = git_repo(&d.path().join("proj"));
        let p = proj(&repo);
        let wd = prep(&p, "run_g", &d.path().join("wt")).unwrap();
        std::fs::create_dir(wd.join("__pycache__")).unwrap();
        std::fs::write(wd.join("__pycache__/app.cpython-311.pyc"), b"x").unwrap();
        std::fs::create_dir(wd.join(".pytest_cache")).unwrap();
        std::fs::write(wd.join(".pytest_cache/v"), "x").unwrap();
        assert!(changes(&wd).unwrap().is_empty());
        std::fs::write(wd.join("app.py"), "print('new')\n").unwrap();
        let sha = commit_all(&wd, "work").unwrap().unwrap();
        let files = git(&["show", "--name-only", "--format=", &sha], Some(&wd)).unwrap().stdout;
        assert_eq!(files.split_whitespace().collect::<Vec<_>>(), vec!["app.py"]);
        assert!(has_commit(&p.path, &sha).unwrap() && !has_commit(&p.path, &"0".repeat(40)).unwrap());
    }

    #[test]
    fn host_git_refuses_a_redirected_worktree_pointer() {
        let d = tempfile::tempdir().unwrap();
        let repo = git_repo(&d.path().join("p"));
        let p = proj(&repo);
        let wd = prep(&p, "run_t", &d.path().join("wt")).unwrap();
        assert!(changes(&wd).unwrap().is_empty());
        std::fs::write(wd.join(".git"), format!("gitdir: {}/evil\n", d.path().display())).unwrap(); // what a worker could write
        assert!(matches!(changes(&wd), Err(Error::Workspace(_))));
    }

    #[test]
    fn generated_filter_and_project_from_value() {
        assert!(generated("a/__pycache__/x") && generated("\"node_modules/x\"") && generated("a/b.pyc") && generated(".DS_Store"));
        assert!(!generated("src/app.py") && !generated("my_pycache/x"));
        let p = Project::from_value(&serde_json::json!({"path": "/x", "is_git": 1, "git_sha": ""}));
        assert!(p.is_git && p.path == "/x");
        assert_eq!(exclude().len(), 19);
    }
}
