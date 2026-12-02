//! Port of sandbox.py: OS-level write confinement (macOS sandbox-exec) for runtimes that cannot enforce a mandate
//! themselves. Writes are denied everywhere except the mandate's workdir (write mandates only), the runtime's own
//! state directories, per-user temp/caches and a few device nodes. Network stays available. Paths are resolved
//! first: /tmp is a symlink and SBPL matches real paths.
use crate::config::{home_dir, realpath};
use std::path::Path;

/// `STATE_DIRS.get(runtime, [])`
pub fn state_dirs(runtime: &str) -> &'static [&'static str] {
    match runtime {
        "opencode" => &[".local/share/opencode", ".local/state/opencode", ".cache/opencode", ".config/opencode"],
        "agy" => &[".gemini", ".antigravity", "Library/Application Support/Antigravity", ".cache"],
        _ => &[],
    }
}

/// toolchain caches a check may fill (uv, npm, swiftpm/Xcode, cargo, go, gradle/maven); not dotfiles, keys or LaunchAgents
pub const CHECK_WRITABLE: [&str; 14] = ["Library/Caches", ".cache", "Library/Developer", ".npm", ".swiftpm", ".cargo", ".rustup", "go",
                                         ".gradle", ".m2", ".local/share/uv", ".bun", ".pnpm-store", ".yarn"];

/// `shutil.which`: first executable regular file named `cmd` on PATH.
pub fn which(cmd: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

pub fn available() -> bool {
    which("sandbox-exec").is_some()
}

fn q(p: &str) -> String {
    format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""))
}

fn real_home(d: &str) -> String {
    realpath(&home_dir().join(d)).to_string_lossy().into_owned()
}

fn real(p: &Path) -> String {
    realpath(p).to_string_lossy().into_owned()
}

pub fn profile(runtime: &str, workdir: Option<&Path>, write: bool) -> String {
    let mut allow: Vec<String> = state_dirs(runtime).iter().map(|d| real_home(d)).collect();
    allow.push("/private/var/folders".into());
    allow.push(real_home("Library/Caches"));
    if let (true, Some(w)) = (write, workdir) {
        allow.push(real(w));
    }
    sbpl(&allow)
}

/// Host verification runs code the worker wrote (tests, conftest, build scripts): writes are confined to the
/// worktree, the check's temp dir and toolchain caches. INTENTOCRACY_SANDBOX_CHECKS=0 revokes it.
pub fn check_argv(argv: &[String], workdir: &Path, tmp: &str) -> Vec<String> {
    if std::env::var("INTENTOCRACY_SANDBOX_CHECKS").as_deref() == Ok("0") || !available() {
        return argv.to_vec();
    }
    let mut allow: Vec<String> = CHECK_WRITABLE.iter().map(|d| real_home(d)).collect();
    allow.push("/private/var/folders".into());
    allow.push(real(Path::new(tmp)));
    allow.push(real(workdir));
    let mut out = vec!["sandbox-exec".to_string(), "-p".into(), sbpl(&allow)];
    out.extend(argv.iter().cloned());
    out
}

fn sbpl(allow: &[String]) -> String {
    let subpaths: Vec<String> = allow.iter().map(|p| format!("(subpath {})", q(p))).collect();
    [
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        r#"(deny file-write* (subpath "/"))"#.to_string(), // default-deny: a project outside $HOME is no loophole
        format!("(allow file-write* {} (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\") (regex #\"^/dev/fd/\"))", subpaths.join(" ")),
    ]
    .join("\n")
}

pub fn wrap(cmd: &[String], runtime: &str, workdir: &Path, write: bool) -> Vec<String> {
    let mut out = vec!["sandbox-exec".to_string(), "-p".into(), profile(runtime, Some(workdir), write)];
    out.extend(cmd.iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(cmd: &str, workdir: &Path, write: bool) -> bool {
        let argv = wrap(&["/bin/sh".into(), "-c".into(), cmd.into()], "opencode", workdir, write);
        Command::new(&argv[0]).args(&argv[1..]).output().unwrap().status.success()
    }

    fn rm(p: &Path) {
        let _ = std::fs::remove_dir_all(p);
    }

    #[test]
    fn profile_uses_real_paths() {
        assert!(profile("agy", Some(Path::new("/tmp/x")), true).contains("/private/tmp"));
    }

    #[test]
    fn profile_shape_matches_python() {
        let p = profile("none", None, true);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(&lines[..3], &["(version 1)", "(allow default)", r#"(deny file-write* (subpath "/"))"#]);
        assert!(lines[3].starts_with("(allow file-write* (subpath \"/private/var/folders\") (subpath \""));
        assert!(lines[3].ends_with(r##"(literal "/dev/null") (literal "/dev/tty") (literal "/dev/dtracehelper") (regex #"^/dev/fd/"))"##));
        assert_eq!(q(r#"a"b\c"#), r#""a\"b\\c""#);
        // a read mandate never allows its workdir
        assert!(!profile("opencode", Some(Path::new("/Users/Shared/zz")), false).contains("/Users/Shared/zz"));
    }

    #[test]
    fn check_argv_honours_kill_switch_via_prefix() {
        let argv = vec!["true".to_string()];
        if available() && std::env::var("INTENTOCRACY_SANDBOX_CHECKS").as_deref() != Ok("0") {
            let w = check_argv(&argv, Path::new("/tmp/w"), "/tmp/t");
            assert_eq!((w[0].as_str(), w[1].as_str(), w.last().unwrap().as_str()), ("sandbox-exec", "-p", "true"));
            assert!(w[2].contains("/private/tmp/w") && w[2].contains("/private/tmp/t"));
        }
    }

    #[test]
    fn write_mandate_confined_to_workdir() {
        if !available() { return; }
        let work = home_dir().join(".intentocracy-sbx-test-rs/work");
        std::fs::create_dir_all(&work).unwrap();
        assert!(sh(&format!("echo ok > {}/a.txt", work.display()), &work, true));
        assert!(!sh(&format!("echo x > {}/escape.txt", work.parent().unwrap().display()), &work, true));
        assert!(!sh("echo x > /tmp/intentocracy-sbx-escape-rs.txt", &work, true));
        assert!(!Path::new("/tmp/intentocracy-sbx-escape-rs.txt").exists());
        rm(work.parent().unwrap());
    }

    #[test]
    fn read_mandate_cannot_write_workdir() {
        if !available() { return; }
        let work = home_dir().join(".intentocracy-sbx-test2-rs");
        std::fs::create_dir_all(&work).unwrap();
        assert!(!sh(&format!("echo x > {}/a.txt", work.display()), &work, false));
        assert!(sh("cat /etc/hosts > /dev/null", &work, false)); // reading is fine
        rm(&work);
    }

    #[test]
    fn default_deny_outside_home() {
        if !available() { return; }
        let shared = Path::new("/Users/Shared/itc-sbx-test-rs");
        std::fs::create_dir_all(shared).unwrap();
        assert!(!sh(&format!("echo x > {}/a.txt", shared.display()), shared, false)); // read mandate, project outside $HOME
        assert!(sh(&format!("echo x > {}/a.txt", shared.display()), shared, true));
        assert!(!sh("echo x > /Users/Shared/itc-escape-rs.txt", shared, true));
        rm(shared);
        let _ = std::fs::remove_file("/Users/Shared/itc-escape-rs.txt");
    }
}
