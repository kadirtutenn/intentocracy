//! Port of service.py: macOS LaunchAgent for the control plane (loopback only).
//! Deviation: Python launches `python -m intentocracy.cli daemon run`; here `ProgramArguments` is the running
//! Rust binary with `daemon run` (the Rust CLI arrives in U9).
use crate::error::Result;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const LABEL: &str = "com.intentocracy.daemon";

pub fn plist_path() -> PathBuf {
    crate::config::expanduser("~/Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

/// The LaunchAgent definition. `program` is the executable launchd starts (followed by `daemon run`).
pub fn plist_for(home: &Path, program: &str) -> Value {
    let logs = home.join("logs");
    let mut env = Map::new();
    env.insert("PATH".into(), json!(std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())));
    env.insert("INTENTOCRACY_HOME".into(), json!(home.to_string_lossy()));
    // launchd starts with a minimal PATH; agent CLIs live in Homebrew and ~/.local/bin
    for k in ["INTENTOCRACY_OPENCODE_MODELS", "INTENTOCRACY_OPENCODE_PROVIDERS"] {
        if let Ok(v) = std::env::var(k) {
            env.insert(k.into(), json!(v));
        }
    }
    json!({
        "Label": LABEL,
        "ProgramArguments": [program, "daemon", "run"],
        "RunAtLoad": true,
        "KeepAlive": {"SuccessfulExit": false},
        "ThrottleInterval": 10,
        "WorkingDirectory": home.to_string_lossy(),
        "EnvironmentVariables": env,
        "StandardOutPath": logs.join("daemon.out.log").to_string_lossy(),
        "StandardErrorPath": logs.join("daemon.err.log").to_string_lossy(),
    })
}

pub fn plist(home: &Path) -> Value {
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "intentocracy".into());
    plist_for(home, &exe)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn xml(v: &Value, ind: usize, out: &mut String) {
    let t = "\t".repeat(ind);
    match v {
        Value::Object(o) => {
            out.push_str(&format!("{t}<dict>\n"));
            for (k, x) in o { // BTreeMap: sorted keys, like plistlib's sort_keys=True
                out.push_str(&format!("{t}\t<key>{}</key>\n", esc(k)));
                xml(x, ind + 1, out);
            }
            out.push_str(&format!("{t}</dict>\n"));
        }
        Value::Array(a) => {
            out.push_str(&format!("{t}<array>\n"));
            for x in a {
                xml(x, ind + 1, out);
            }
            out.push_str(&format!("{t}</array>\n"));
        }
        Value::String(s) => out.push_str(&format!("{t}<string>{}</string>\n", esc(s))),
        Value::Bool(b) => out.push_str(&format!("{t}<{b}/>\n")),
        Value::Number(n) if n.is_f64() => out.push_str(&format!("{t}<real>{}</real>\n", n.as_f64().unwrap())),
        Value::Number(n) => out.push_str(&format!("{t}<integer>{n}</integer>\n")),
        Value::Null => {}
    }
}

/// `plistlib.dumps` (XML format) of a JSON-shaped value.
pub fn plist_xml(v: &Value) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n");
    xml(v, 0, &mut out);
    out.push_str("</plist>\n");
    out
}

fn uid() -> u32 {
    // `id -u`: avoids a libc dependency
    Command::new("id").arg("-u").output().ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok()).unwrap_or(501)
}

fn launchctl(args: &[&str]) -> (bool, String) {
    match Command::new("launchctl").args(args).stdin(Stdio::null()).output() {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stderr).into_owned()),
        Err(e) => (false, e.to_string()),
    }
}

pub fn install(home: &Path) -> Result<String> {
    std::fs::create_dir_all(home.join("logs"))?;
    let path = plist_path();
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&path, plist_xml(&plist(home)))?;
    let domain = format!("gui/{}", uid());
    launchctl(&["bootout", &format!("{domain}/{LABEL}")]);
    let (_, err) = launchctl(&["bootstrap", &domain, &path.to_string_lossy()]);
    let err = err.trim();
    Ok(if err.is_empty() { format!("installed {}", path.display()) } else { err.to_string() })
}

pub fn uninstall() -> Result<String> {
    launchctl(&["bootout", &format!("gui/{}/{LABEL}", uid())]);
    let path = plist_path();
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(format!("removed {LABEL}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_shape() {
        let p = plist_for(Path::new("/h"), "/bin/itc");
        assert_eq!(p["Label"], "com.intentocracy.daemon");
        assert_eq!(p["ProgramArguments"], json!(["/bin/itc", "daemon", "run"]));
        assert_eq!(p["KeepAlive"], json!({"SuccessfulExit": false}));
        assert_eq!((p["ThrottleInterval"].clone(), p["WorkingDirectory"].clone()), (json!(10), json!("/h")));
        assert_eq!(p["StandardOutPath"], "/h/logs/daemon.out.log");
        assert_eq!(p["StandardErrorPath"], "/h/logs/daemon.err.log");
        assert_eq!(p["EnvironmentVariables"]["INTENTOCRACY_HOME"], "/h");
        assert!(p["EnvironmentVariables"]["PATH"].is_string());
    }

    #[test]
    fn xml_matches_plistlib() {
        // python3: plistlib.dumps({"b": True, "a": [1, "x&y"], "c": {"k": False}}).decode()
        let x = plist_xml(&json!({"b": true, "a": [1, "x&y"], "c": {"k": false}}));
        let want = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>a</key>\n\t<array>\n\t\t<integer>1</integer>\n\t\t<string>x&amp;y</string>\n\t</array>\n\t<key>b</key>\n\t<true/>\n\t<key>c</key>\n\t<dict>\n\t\t<key>k</key>\n\t\t<false/>\n\t</dict>\n</dict>\n</plist>\n";
        assert_eq!(x, want);
    }
}
