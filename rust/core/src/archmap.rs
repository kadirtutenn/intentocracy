//! Port of archmap.py: project architecture / working diagram (not a mission tree): nodes are a project's real
//! components, edges are what depends on what. A curated `docs/architecture.json` wins (source "curated"); otherwise it is
//! derived from the code: Python packages by import graph (top-level modules of the package), other stacks by top-level
//! source directories. Pure filesystem reads, bounded, generated on request.
//!
//! Deviation: Python parses modules with `ast`; here a small lexer blanks strings/comments and a statement scanner reads
//! `import` / `from ... import` statements (anywhere in the file, as `ast.walk` does). A file with a syntax error is still
//! scanned, where Python yields no imports for it.
use crate::db;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const MAX_NODES: usize = 80;
pub const MAX_EDGES: usize = 240;
pub const MAX_FILES: usize = 400;
const SKIP: [&str; 12] = [".git", "node_modules", ".venv", "venv", "__pycache__", "build", "dist", ".build", "DerivedData", "Pods", "tests", "test"];
const SOURCE_DIRS: [&str; 5] = ["src", "Sources", "lib", "app", "packages"];

fn skipped(name: &str) -> bool {
    SKIP.contains(&name)
}

/// The curated diagram from `docs/architecture.json`, or None when absent/invalid.
pub fn curated(root: &Path) -> Option<Value> {
    let d: Value = serde_json::from_str(&std::fs::read_to_string(root.join("docs").join("architecture.json")).ok()?).ok()?;
    let nodes_in = d.get("nodes")?.as_array()?;
    let ids: Vec<Value> = nodes_in.iter().map(|n| n.as_object().and_then(|o| o.get("id")).cloned()).collect::<Option<_>>()?;
    let nodes: Vec<Value> = nodes_in
        .iter()
        .map(|n| {
            let id = n["id"].clone();
            Some(json!({"id": id, "label": n.get("label").cloned().unwrap_or_else(|| id.clone()),
                        "group": n.get("group").cloned().unwrap_or(json!("core")), "kind": n.get("kind").cloned().unwrap_or(json!("component"))}))
        })
        .collect::<Option<_>>()?;
    let edges_in = d.get("edges")?.as_array()?;
    let mut edges = Vec::new();
    for e in edges_in {
        let o = e.as_object()?;
        let (f, t) = (o.get("from")?, o.get("to")?);
        if ids.contains(f) && ids.contains(t) {
            edges.push(json!({"from": f, "to": t, "label": o.get("label").cloned().unwrap_or(json!(""))}));
        }
    }
    Some(json!({"nodes": nodes.into_iter().take(MAX_NODES).collect::<Vec<_>>(), "edges": edges.into_iter().take(MAX_EDGES).collect::<Vec<_>>()}))
}

fn py_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "py")).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    v.sort();
    v
}

fn name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The main package: the directory under src/ (or the root) with the most .py files that has an __init__.py.
fn py_package(root: &Path) -> Option<PathBuf> {
    let (mut best, mut n) = (None, 0);
    for base in [root.join("src"), root.to_path_buf()] {
        if !base.is_dir() {
            continue;
        }
        for d in subdirs(&base).into_iter().filter(|d| d.join("__init__.py").exists()) {
            let c = py_files(&d).len();
            if !skipped(&name_of(&d)) && c > n {
                best = Some(d);
                n = c;
            }
        }
    }
    best
}

/// Replace string contents and comments with spaces (newlines kept), so statement scanning cannot see code in them.
fn blank_strings(src: &str) -> String {
    let c: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '#' {
            while i < c.len() && c[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if ch == '"' || ch == '\'' {
            let triple = i + 2 < c.len() && c[i + 1] == ch && c[i + 2] == ch;
            let q = if triple { 3 } else { 1 };
            out.push_str(&" ".repeat(q));
            i += q;
            while i < c.len() {
                if c[i] == '\\' {
                    out.push(' ');
                    if i + 1 < c.len() {
                        out.push(if c[i + 1] == '\n' { '\n' } else { ' ' });
                    }
                    i += 2;
                } else if c[i] == ch && (!triple || (i + 2 < c.len() && c[i + 1] == ch && c[i + 2] == ch)) {
                    out.push_str(&" ".repeat(q));
                    i += q;
                    break;
                } else if c[i] == '\n' && !triple {
                    break; // unterminated single-line string: stop at the line end
                } else {
                    out.push(if c[i] == '\n' { '\n' } else { ' ' });
                    i += 1;
                }
            }
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

/// Logical statements of blanked source: physical lines joined across brackets and backslashes, split on `;`.
fn statements(blanked: &str) -> Vec<String> {
    let (mut out, mut cur, mut depth) = (Vec::new(), String::new(), 0i32);
    for line in blanked.lines() {
        let l = line.trim_end();
        let (cont, body) = match l.strip_suffix('\\') {
            Some(b) => (true, b),
            None => (false, l),
        };
        cur.push(' ');
        for ch in body.chars() {
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            }
            if ch == ';' && depth <= 0 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(ch);
            }
        }
        if depth <= 0 && !cont {
            out.push(std::mem::take(&mut cur));
            depth = 0;
        }
    }
    out.push(cur);
    out
}

/// Which sibling modules `mod_src` imports (names filtered to `names`, minus the module itself).
fn imports(pkg_name: &str, mod_stem: &str, src: &str, names: &BTreeSet<String>) -> BTreeSet<String> {
    static FROM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^from\s+(\.*)\s*([\w.]*)\s+import\s+(.+)$").unwrap());
    static IMPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^import\s+(.+)$").unwrap());
    static LEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:try|else|finally)\s*:\s*").unwrap());
    let first_word = |s: &str| s.split_whitespace().next().unwrap_or("").to_string();
    let mut out: BTreeSet<String> = BTreeSet::new();
    for st in statements(&blank_strings(src)) {
        let st = st.trim();
        let st = LEAD.replace(st, "");
        if let Some(m) = FROM.captures(&st) {
            let (level, module, rest) = (m[1].len(), m[2].to_string(), m[3].replace(['(', ')'], " "));
            if level >= 1 {
                if !module.is_empty() {
                    out.insert(module.split('.').next().unwrap_or_default().to_string());
                } else {
                    out.extend(rest.split(',').map(first_word).filter(|n| !n.is_empty()));
                }
            } else if module.split('.').next() == Some(pkg_name) && module.contains('.') {
                out.insert(module.split('.').nth(1).unwrap_or_default().to_string());
            }
        } else if let Some(m) = IMPORT.captures(&st) {
            for part in m[1].split(',') {
                let n = first_word(part);
                if let Some(rest) = n.strip_prefix(&format!("{pkg_name}.")) {
                    out.insert(rest.split('.').next().unwrap_or_default().to_string());
                }
            }
        }
    }
    out.into_iter().filter(|n| names.contains(n) && n != mod_stem).collect()
}

fn derive_python(pkg: &Path) -> Value {
    let pkg_name = name_of(pkg);
    let stem = |f: &Path| f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mods: Vec<PathBuf> = py_files(pkg).into_iter().filter(|f| stem(f) != "__init__").take(MAX_FILES).collect();
    let subs: Vec<PathBuf> = subdirs(pkg).into_iter().filter(|d| d.join("__init__.py").exists() && !skipped(&name_of(d))).collect();
    let sub_names: BTreeSet<String> = subs.iter().map(|d| name_of(d)).collect();
    let names: BTreeSet<String> = mods.iter().map(|m| stem(m)).chain(sub_names.iter().cloned()).collect();
    let entry: BTreeSet<String> = mods.iter().map(|m| stem(m)).filter(|s| ["cli", "main", "__main__", "app", "daemon", "server"].contains(&s.as_str())).collect();
    let mut deg: BTreeMap<String, i64> = names.iter().map(|n| (n.clone(), 0)).collect();
    let mut edges: Vec<(String, String)> = Vec::new();
    for m in &mods {
        let src = String::from_utf8_lossy(&std::fs::read(m).unwrap_or_default()).into_owned();
        for t in imports(&pkg_name, &stem(m), &src, &names) {
            edges.push((stem(m), t.clone()));
            *deg.get_mut(&t).unwrap() += 1;
            *deg.get_mut(&stem(m)).unwrap() += 1;
        }
    }
    let mut ranked: Vec<&String> = names.iter().collect();
    ranked.sort_by(|a, b| deg[*b].cmp(&deg[*a]).then(a.cmp(b)));
    let keep: BTreeSet<String> = ranked.into_iter().take(MAX_NODES).cloned().collect();
    let nodes: Vec<Value> = keep
        .iter()
        .map(|n| {
            let kind = if entry.contains(n) { "entry" } else if sub_names.contains(n) { "package" } else { "module" };
            json!({"id": n, "label": n, "group": pkg_name, "kind": kind})
        })
        .collect();
    let edges: Vec<Value> = edges.into_iter().filter(|(f, t)| keep.contains(f) && keep.contains(t)).take(MAX_EDGES)
        .map(|(f, t)| json!({"from": f, "to": t, "label": "imports"})).collect();
    json!({"nodes": nodes, "edges": edges})
}

/// Non-Python stacks: each source directory (two levels under Sources/src/...) is a component, grouped by its parent.
fn derive_dirs(root: &Path) -> Value {
    let mut nodes: Vec<Value> = Vec::new();
    for d in SOURCE_DIRS {
        let base = root.join(d);
        if !base.is_dir() {
            continue;
        }
        for top in subdirs(&base).into_iter().filter(|x| !skipped(&name_of(x))) {
            let tn = name_of(&top);
            let subs: Vec<PathBuf> = subdirs(&top).into_iter().filter(|x| !skipped(&name_of(x))).collect();
            if subs.is_empty() {
                nodes.push(json!({"id": tn, "label": tn, "group": tn, "kind": "directory"}));
            } else {
                nodes.extend(subs.iter().map(|s| json!({"id": format!("{tn}/{}", name_of(s)), "label": name_of(s), "group": tn, "kind": "directory"})));
            }
        }
    }
    if nodes.is_empty() {
        nodes = subdirs(root).iter().filter(|d| !name_of(d).starts_with('.') && !skipped(&name_of(d)))
            .map(|d| json!({"id": name_of(d), "label": name_of(d), "group": "root", "kind": "directory"})).collect();
    }
    // ponytail: no edges for non-Python stacks; add a per-language import scan when needed
    json!({"nodes": nodes.into_iter().take(MAX_NODES).collect::<Vec<_>>(), "edges": []})
}

/// `project`: an object with `path`, `project_id`, `name`.
pub fn diagram(project: &Value) -> Value {
    let root = PathBuf::from(project["path"].as_str().unwrap_or_default());
    let base = curated(&root);
    let source = if base.is_some() { "curated" } else { "derived" };
    let base = base.unwrap_or_else(|| {
        if !root.is_dir() {
            return json!({"nodes": [], "edges": []});
        }
        match py_package(&root) {
            Some(pkg) => derive_python(&pkg),
            None => derive_dirs(&root),
        }
    });
    let mut out = json!({"project_id": project["project_id"], "name": project["name"], "generated_at": db::now(), "source": source});
    out["nodes"] = base["nodes"].clone();
    out["edges"] = base["edges"].clone();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }
    fn project(dir: &Path) -> Value {
        json!({"path": dir.to_str().unwrap(), "project_id": "p", "name": "demo"})
    }

    #[test]
    fn diagram_is_derived_from_imports_and_a_curated_file_overrides() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        let pkg = t.join("src/demo");
        write(&pkg.join("__init__.py"), "");
        write(&pkg.join("cli.py"), "from . import core\n");
        write(&pkg.join("core.py"), "from .store import save\n");
        write(&pkg.join("store.py"), "x = 1\n");
        let dg = diagram(&project(t));
        assert_eq!(dg["source"], "derived");
        let ids: HashSet<&str> = dg["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
        assert_eq!(ids, HashSet::from(["cli", "core", "store"]));
        let edges: HashSet<(&str, &str)> = dg["edges"].as_array().unwrap().iter().map(|e| (e["from"].as_str().unwrap(), e["to"].as_str().unwrap())).collect();
        assert_eq!(edges, HashSet::from([("cli", "core"), ("core", "store")]));
        let cli = dg["nodes"].as_array().unwrap().iter().find(|n| n["id"] == "cli").unwrap();
        assert_eq!(cli["kind"], "entry");
        assert!(dg["generated_at"].as_str().is_some_and(|s| !s.is_empty()));
        write(&t.join("docs/architecture.json"), r#"{"nodes": [{"id": "a"}, {"id": "b", "label": "B"}], "edges": [{"from": "a", "to": "b"}, {"from": "a", "to": "zz"}]}"#);
        let dg = diagram(&project(t));
        assert_eq!((dg["source"].as_str(), dg["edges"].as_array().unwrap().len(), dg["nodes"][1]["label"].as_str()), (Some("curated"), 1, Some("B")));
        assert_eq!(dg["nodes"][0], json!({"id": "a", "label": "a", "group": "core", "kind": "component"}));
    }

    #[test]
    fn import_scanner_matches_ast_cases() {
        let names: BTreeSet<String> = ["core", "store", "util", "sub", "me"].iter().map(|s| s.to_string()).collect();
        let src = r#"
"""docstring: from util import nothing"""
import os, sys
from . import core, (store)
from .util import helper  # from .sub import x
from demo.sub import y
import demo.store as s, json
from demo import me
def f():
    from .core import z
    s = "import demo.util"
    try: import demo.util
    except ImportError: pass
from . import (
    store,
    util as u,
)
from .me import self_ref
"#;
        let got = imports("demo", "me", src, &names);
        assert_eq!(got, ["core", "store", "sub", "util"].iter().map(|s| s.to_string()).collect());
    }

    #[test]
    fn non_python_stacks_use_source_directories() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        std::fs::create_dir_all(t.join("Sources/App/Views")).unwrap();
        std::fs::create_dir_all(t.join("Sources/App/Models")).unwrap();
        std::fs::create_dir_all(t.join("Sources/Core")).unwrap();
        std::fs::create_dir_all(t.join("Sources/Tests")).unwrap();
        let dg = diagram(&project(t));
        let ids: Vec<&str> = dg["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["App/Models", "App/Views", "Core", "Tests"]);
        assert!(dg["edges"].as_array().unwrap().is_empty());
        let empty = diagram(&json!({"path": "/nonexistent/x", "project_id": "p", "name": "n"}));
        assert_eq!((empty["nodes"].as_array().unwrap().len(), empty["source"].as_str()), (0, Some("derived")));
    }

    #[test]
    fn this_repos_curated_architecture_is_valid() {
        let root = crate::config::repo_root();
        let d = curated(&root).expect("docs/architecture.json");
        assert!(d["nodes"].as_array().unwrap().len() > 15 && d["edges"].as_array().unwrap().len() > 20);
    }
}
