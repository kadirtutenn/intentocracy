//! Small Python-behaviour helpers shared by the U2 modules (str(), round(), dict(row), timestamps, loadavg).
use crate::error::Result;
use rusqlite::Connection;
use serde_json::{Map, Value};

/// Python `str(x)` for a JSON-decoded value (None/True/False spelled the Python way; floats via repr).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => match n.as_u64() {
                Some(u) => u.to_string(),
                None => crate::db::py_float_repr(n.as_f64().unwrap_or(f64::NAN)),
            },
        },
        Value::String(s) => s.clone(),
        other => crate::db::dumps(other),
    }
}

/// Python `repr(str)`: single quotes unless the text has a `'` and no `"`; backslash/control characters escaped.
pub fn py_repr_str(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

/// Python `repr(x)` of a JSON-decoded value (strings quoted, lists `[a, b]`, dicts `{k: v}` in key order).
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v))).collect::<Vec<_>>().join(", ")),
        other => py_str(other),
    }
}

/// `repr(list_of_str)`.
pub fn py_repr_list<S: AsRef<str>>(items: &[S]) -> String {
    format!("[{}]", items.iter().map(|s| py_repr_str(s.as_ref())).collect::<Vec<_>>().join(", "))
}

/// Python `round(x, nd)` (correctly rounded decimal, ties to even on the exact value).
pub fn round_to(x: f64, nd: usize) -> f64 {
    format!("{x:.nd$}").parse().unwrap_or(x)
}

/// Python `round(x)` -> int (banker's rounding).
pub fn round_int(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `s[:n]` on characters, like Python.
pub fn prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `a or b` for JSON values (Python truthiness).
pub fn or_value(a: Option<&Value>, b: Option<&Value>) -> Value {
    match a {
        Some(x) if crate::security::truthy(x) => x.clone(),
        _ => b.cloned().unwrap_or(Value::Null),
    }
}

/// `datetime.now(utc) + offset` in the project's `%Y-%m-%dT%H:%M:%S.%fZ` format.
pub fn iso_in(minutes: f64) -> String {
    let d = chrono::Duration::milliseconds((minutes * 60_000.0) as i64);
    (chrono::Utc::now() + d).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// `os.getloadavg()`.
pub fn loadavg() -> (f64, f64, f64) {
    let mut a = [0f64; 3];
    // SAFETY: getloadavg writes at most 3 doubles into the buffer we own.
    let n = unsafe { libc::getloadavg(a.as_mut_ptr(), 3) };
    if n == 3 { (a[0], a[1], a[2]) } else { (0.0, 0.0, 0.0) }
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// `[dict(r) for r in conn.execute(sql, params)]`.
pub fn query_maps(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Map<String, Value>>> {
    let mut st = conn.prepare_cached(sql)?;
    let names: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
    let rows = st.query_map(params, |r| {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            m.insert(n.clone(), crate::security::col_value(r, i)?);
        }
        Ok(m)
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Optional first row, `fetchone()` style.
pub fn query_map(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Option<Map<String, Value>>> {
    Ok(query_maps(conn, sql, params)?.into_iter().next())
}

/// Numeric `db.get_config(key, default)` for tunables.
pub fn cfg_f64(conn: &Connection, key: &str, default: f64) -> Result<f64> {
    Ok(crate::db::get_config(conn, key)?.and_then(|v| v.as_f64()).unwrap_or(default))
}

/// `"{x}"` for a number that was an int in Python when it is integral here.
pub fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 { format!("{}", x as i64) } else { crate::db::py_float_repr(x) }
}

/// Python `a + b` on JSON numbers: int + int stays int, anything else is float.
pub fn py_add(a: &Value, b: &Value) -> Value {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        if let Some(s) = x.checked_add(y) {
            return Value::from(s);
        }
    }
    Value::from(a.as_f64().unwrap_or(0.0) + b.as_f64().unwrap_or(0.0))
}

/// Python `a - b` on JSON numbers.
pub fn py_sub(a: &Value, b: &Value) -> Value {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        if let Some(s) = x.checked_sub(y) {
            return Value::from(s);
        }
    }
    Value::from(a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0))
}

/// Python `sum(values)` (start 0).
pub fn py_sum<'a>(it: impl IntoIterator<Item = &'a Value>) -> Value {
    it.into_iter().fold(Value::from(0), |acc, v| py_add(&acc, v))
}

/// Python `x or 0` on an optional JSON value.
pub fn or_zero(v: Option<&Value>) -> Value {
    match v {
        Some(x) if crate::security::truthy(x) => x.clone(),
        _ => Value::from(0),
    }
}

/// `v` is a JSON number (Python int/float, not bool).
pub fn is_num(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(_)))
}

/// A temp directory removed on drop (`tempfile.TemporaryDirectory` / `mkdtemp`).
pub struct TempDir(pub std::path::PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> std::io::Result<TempDir> {
        let p = std::env::temp_dir().join(format!("{prefix}{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        std::fs::create_dir(&p)?;
        Ok(TempDir(p))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `s[a:b]` on characters.
pub fn char_slice(s: &str, a: usize, n: usize) -> String {
    s.chars().skip(a).take(n).collect()
}

/// `s[-n:]` on characters.
pub fn suffix(s: &str, n: usize) -> String {
    let len = s.chars().count();
    s.chars().skip(len.saturating_sub(n)).collect()
}

// --- PurePosixPath pieces (git hands us posix relative paths) ----------------------------------------------------------
/// `PurePosixPath(p).name`
pub fn posix_name(p: &str) -> &str {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// `PurePosixPath(p).suffix` (last dot of the name, not a leading dot, not a trailing dot).
pub fn posix_suffix(p: &str) -> &str {
    let n = posix_name(p);
    match n.rfind('.') {
        Some(i) if i > 0 && i < n.len() - 1 => &n[i..],
        _ => "",
    }
}

/// `PurePosixPath(p).stem`
pub fn posix_stem(p: &str) -> &str {
    let n = posix_name(p);
    &n[..n.len() - posix_suffix(p).len()]
}

/// `PurePosixPath(p).parts`
pub fn posix_parts(p: &str) -> Vec<&str> {
    let mut v: Vec<&str> = vec![];
    if p.starts_with('/') {
        v.push("/");
    }
    v.extend(p.split('/').filter(|c| !c.is_empty() && *c != "."));
    v
}

/// Python `str.splitlines()` (no line ends kept): \n, \r\n, \r, \v, \f, \x1c-\x1e, \x85,  ,  .
pub fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let (mut start, mut it) = (0, s.char_indices().peekable());
    while let Some((i, c)) = it.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' && it.peek().is_some_and(|(_, n)| *n == '\n') {
                it.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Python `fnmatch.fnmatch(name, pat)` on POSIX (case-sensitive): `*`, `?`, `[seq]`, `[!seq]`.
pub fn fnmatch(name: &str, pat: &str) -> bool {
    let mut re = String::from("(?s)^");
    let p: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < p.len() {
        let c = p[i];
        i += 1;
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => {
                let mut j = i;
                if j < p.len() && p[j] == '!' {
                    j += 1;
                }
                if j < p.len() && p[j] == ']' {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    re.push_str("\\[");
                } else {
                    let mut stuff: String = p[i..j].iter().collect::<String>().replace('\\', "\\\\");
                    if let Some(rest) = stuff.strip_prefix('!') {
                        stuff = format!("^{rest}");
                    } else if stuff.starts_with('^') {
                        stuff = format!("\\{stuff}");
                    }
                    re.push_str(&format!("[{stuff}]"));
                    i = j + 1;
                }
            }
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    regex::Regex::new(&re).is_ok_and(|r| r.is_match(name))
}
