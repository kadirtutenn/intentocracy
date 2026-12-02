//! Port of config.py: environment-derived settings, plus the small path helpers Python gets from os/pathlib.
use crate::error::{Error, Result};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub home: PathBuf,
    pub host: String,
    pub port: u16,
    pub ollaya_url: String,
    pub ollaya_model: String,
    pub embed_backend: String,
    pub embed_url: String,
    pub embed_model: String,
    pub embed_timeout: f64,
    pub run_timeout_s: i64,
    pub spec_dir: PathBuf,
}

impl Settings {
    pub fn db_path(&self) -> PathBuf {
        self.home.join("intentocracy.db")
    }
    pub fn worktrees(&self) -> PathBuf {
        self.home.join("worktrees")
    }
    pub fn artifacts(&self) -> PathBuf {
        self.home.join("artifacts")
    }
}

/// Repo root (Python `Path(__file__).resolve().parents[2]`): this crate lives in `<root>/rust/core`.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default()
}

/// Python `Path.home()`.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Python `os.path.expanduser` (only the bare `~` form).
pub fn expanduser(p: &str) -> PathBuf {
    if p == "~" {
        home_dir()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(p)
    }
}

/// Python `os.path.realpath` (non-strict): symlinks resolved as far as the path exists, `..` and `.` collapsed.
pub fn realpath(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut todo: VecDeque<OsString> = VecDeque::new();
    let mut out = PathBuf::from("/");
    for c in abs.components() {
        match c {
            Component::Normal(n) => todo.push_back(n.to_os_string()),
            Component::ParentDir => todo.push_back("..".into()),
            _ => {}
        }
    }
    let mut links = 0;
    while let Some(c) = todo.pop_front() {
        if c == ".." {
            out.pop();
            continue;
        }
        let cand = out.join(&c);
        match std::fs::symlink_metadata(&cand) {
            Ok(m) if m.file_type().is_symlink() && links < 40 => {
                links += 1;
                if let Ok(t) = std::fs::read_link(&cand) {
                    if t.is_absolute() {
                        out = PathBuf::from("/");
                    }
                    let comps: Vec<OsString> = t
                        .components()
                        .filter_map(|c| match c {
                            Component::Normal(n) => Some(n.to_os_string()),
                            Component::ParentDir => Some("..".into()),
                            _ => None,
                        })
                        .collect();
                    for n in comps.into_iter().rev() {
                        todo.push_front(n);
                    }
                    continue;
                }
                out = cand;
            }
            _ => out = cand,
        }
    }
    out
}

fn parse<T: std::str::FromStr>(key: &str, raw: &str) -> Result<T> {
    raw.trim().parse().map_err(|_| Error::Value(format!("invalid value for {key}: {raw:?}")))
}

/// Python `load_settings(env)` with an explicit lookup (the Python default is `os.environ`).
pub fn load_settings_from(get: impl Fn(&str) -> Option<String>) -> Result<Settings> {
    let g = |k: &str, d: &str| get(k).unwrap_or_else(|| d.to_string());
    Ok(Settings {
        home: expanduser(&g("INTENTOCRACY_HOME", "~/.intentocracy")),
        host: g("INTENTOCRACY_HOST", "127.0.0.1"),
        port: parse("INTENTOCRACY_PORT", &g("INTENTOCRACY_PORT", "7341"))?,
        ollaya_url: g("OLLAYA_BASE_URL", "http://127.0.0.1:11435"),
        ollaya_model: g("OLLAYA_MODEL", "laya"),
        embed_backend: g("INTENTOCRACY_EMBEDDING_BACKEND", "ollama"),
        embed_url: g("INTENTOCRACY_EMBEDDING_BASE_URL", "http://127.0.0.1:11434"),
        embed_model: g("INTENTOCRACY_EMBEDDING_MODEL", "nomic-embed-text"),
        embed_timeout: parse("INTENTOCRACY_EMBEDDING_TIMEOUT_SECONDS", &g("INTENTOCRACY_EMBEDDING_TIMEOUT_SECONDS", "30"))?,
        run_timeout_s: parse("INTENTOCRACY_RUN_TIMEOUT_SECONDS", &g("INTENTOCRACY_RUN_TIMEOUT_SECONDS", "900"))?,
        spec_dir: match get("INTENTOCRACY_SPEC_DIR") {
            Some(s) => PathBuf::from(s),
            None => repo_root().join("Intentocracy_base_schema"),
        },
    })
}

pub fn load_settings() -> Result<Settings> {
    load_settings_from(|k| std::env::var(k).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn defaults() {
        let s = load_settings_from(env(&[])).unwrap();
        assert_eq!(s.home, home_dir().join(".intentocracy"));
        assert_eq!((s.host.as_str(), s.port, s.run_timeout_s), ("127.0.0.1", 7341, 900));
        assert_eq!(s.embed_backend, "ollama");
        assert_eq!(s.embed_timeout, 30.0);
        assert_eq!(s.db_path(), s.home.join("intentocracy.db"));
        assert_eq!(s.worktrees(), s.home.join("worktrees"));
        assert_eq!(s.artifacts(), s.home.join("artifacts"));
        assert!(s.spec_dir.ends_with("Intentocracy_base_schema") && s.spec_dir.is_absolute());
    }

    #[test]
    fn overrides_and_errors() {
        let s = load_settings_from(env(&[("INTENTOCRACY_HOME", "/x/h"), ("INTENTOCRACY_PORT", "9"), ("INTENTOCRACY_EMBEDDING_TIMEOUT_SECONDS", "1.5"),
                                         ("INTENTOCRACY_SPEC_DIR", "/spec")])).unwrap();
        assert_eq!((s.home, s.port, s.embed_timeout, s.spec_dir), (PathBuf::from("/x/h"), 9, 1.5, PathBuf::from("/spec")));
        assert!(load_settings_from(env(&[("INTENTOCRACY_PORT", "abc")])).is_err());
    }

    #[test]
    fn realpath_resolves_symlinks_and_missing_tails() {
        let d = tempfile::tempdir().unwrap();
        let real = realpath(d.path());
        std::fs::create_dir(real.join("real")).unwrap();
        std::os::unix::fs::symlink(real.join("real"), real.join("link")).unwrap();
        assert_eq!(realpath(&real.join("link/sub/../x")), real.join("real/x"));
        assert_eq!(realpath(Path::new("/")), PathBuf::from("/"));
    }
}
