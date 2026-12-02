//! A tiny HTTP/1.x server over `std::net`, thread per connection, `Connection: close` (what Python's
//! `ThreadingHTTPServer` + `BaseHTTPRequestHandler` does). No dependency: the daemon needs one loopback listener, JSON bodies
//! bounded by Content-Length and two server-sent-event streams; a framework would only add surface to a security boundary.
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_HEAD: usize = 64 * 1024;
/// a client that opens a socket and goes quiet must not pin a thread forever
const IO_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Req {
    pub method: String,
    /// the raw request target: path plus query
    pub target: String,
    /// lower-cased names
    pub headers: HashMap<String, String>,
    pub stream: TcpStream,
    rest: Vec<u8>,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    /// Exactly `n` body bytes (the part read together with the head first).
    pub fn body(&mut self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut buf = std::mem::take(&mut self.rest);
        buf.truncate(n);
        let have = buf.len();
        buf.resize(n, 0);
        self.stream.read_exact(&mut buf[have..])?;
        Ok(buf)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Read the request line and headers. None = not a request (closed, garbage, oversized head).
pub fn read_head(mut stream: TcpStream) -> Option<Req> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let rest = buf[end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let (method, target) = (first.next()?.to_string(), first.next()?.to_string());
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.entry(k.trim().to_ascii_lowercase()).or_insert_with(|| v.trim().to_string()); // first wins, like Python's headers.get
        }
    }
    Some(Req { method, target, headers, stream, rest })
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        501 => "Not Implemented",
        _ => "Internal Server Error",
    }
}

pub fn send_bytes(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reason(code), body.len());
    let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body)).and_then(|_| stream.flush());
}

/// `json.dumps(obj, ensure_ascii=False)`: compact separators and ryu float spelling (the same JSON values; text differs only in whitespace/exponent spelling)
pub fn send_json(stream: &mut TcpStream, code: u16, obj: &Value) {
    send_bytes(stream, code, "application/json", &serde_json::to_vec(obj).unwrap_or_default());
}

/// Start an event stream; the caller writes events and returns when the client goes away or the plane stops.
pub fn start_sse(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(None)?;
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n")?;
    stream.flush()
}

pub struct Httpd {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Httpd {
    /// Stop accepting (in-flight requests finish). Like `httpd.shutdown()`.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)); // wake the accept loop
    }
}

/// Bind `host:port` (port 0 = any) and serve every connection on its own thread.
pub fn serve(host: &str, port: u16, handler: Arc<dyn Fn(Req) + Send + Sync>) -> std::io::Result<Httpd> {
    let host = if host == "localhost" { "127.0.0.1" } else { host };
    let listener = TcpListener::bind((host, port))?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    std::thread::Builder::new().name("http".into()).spawn(move || {
        for conn in listener.incoming() {
            if flag.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = conn else { continue };
            let h = handler.clone();
            let _ = std::thread::Builder::new().name("http-conn".into()).spawn(move || {
                if let Some(req) = read_head(stream) {
                    h(req);
                }
            });
        }
    })?;
    Ok(Httpd { addr, stop })
}

/// `urllib.parse.parse_qs` first values: percent-decoded, `+` is a space, blank values dropped.
pub fn parse_query(q: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in q.split(['&', ';']) {
        let Some((k, v)) = pair.split_once('=') else { continue };
        if v.is_empty() {
            continue;
        }
        out.entry(unquote(k)).or_insert_with(|| unquote(v));
    }
    out
}

fn unquote(s: &str) -> String {
    let b = s.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&String::from_utf8_lossy(&b[i + 1..i + 3]), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
