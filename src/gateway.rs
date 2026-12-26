//! The proxy in front of basalt when `mcp_servers` is set.
//!
//! basalt can't run MCP servers, and llama.cpp's web UI (Llama Chat) looks for
//! their tools at `/tools` on its own address. So basalt moves to a private
//! port, a llama-server without a model serves the UI and runs the MCP
//! servers on another, and this listens on the model's port and hands each
//! request to one of the two.
//!
//! One request per connection: the `Connection` header is replaced by
//! `close` on both sides and everything after the headers is copied as it
//! comes. So streams aren't delayed, and a client hanging up closes the
//! connection to the server, which is how both notice a cancelled request.
//! `Host` and `Origin` are passed on unchanged: both servers check them
//! against DNS rebinding and requests from other sites.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

const MAX_HEAD: usize = 64 * 1024;
/// Browsers open connections ahead of time; one that stays silent is closed.
const HEAD_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a UI or tool request waits for the tools server, which only
/// listens once its MCP servers have answered.
const UI_START_WAIT: Duration = Duration::from_secs(30);
/// How long a client may take to close after its reply is complete.
const LINGER: Duration = Duration::from_secs(2);

/// Where requests go.
#[derive(Clone)]
pub struct Routes {
    pub model: SocketAddr,
    pub ui: SocketAddr,
    /// False once the tools server is gone: basalt then gets everything, and
    /// serves its own page.
    pub ui_alive: Arc<AtomicBool>,
}

pub struct Gateway {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Gateway {
    pub fn start(host: &str, port: u16, routes: Routes) -> Result<Self> {
        let name = host.trim_start_matches('[').trim_end_matches(']');
        let listener = TcpListener::bind((name, port))
            .with_context(|| format!("cannot listen on {host}:{port}"))?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("gateway".into())
            .spawn(move || {
                for client in listener.incoming() {
                    if stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(client) = client else {
                        // Out of file descriptors, for one: don't spin.
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    };
                    let routes = routes.clone();
                    // If no thread can start, the connection is just closed.
                    let _ = thread::Builder::new().spawn(move || {
                        let _ = serve(client, &routes);
                    });
                }
            })?;
        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Gateway {
    /// Stop listening, so a restart can bind the port again. Requests still
    /// running end with the servers behind them.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake up accept().
        if TcpStream::connect_timeout(&self.addr, CONNECT_TIMEOUT).is_ok()
            && let Some(t) = self.thread.take()
        {
            let _ = t.join();
        }
    }
}

/// Two different free ports on 127.0.0.1.
pub fn free_ports() -> Result<(u16, u16)> {
    // Both held until both are known, or they could be the same one.
    let bind = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("no free port");
    let (a, b) = (bind()?, bind()?);
    Ok((a.local_addr()?.port(), b.local_addr()?.port()))
}

/// Whether only this machine can reach a server bound to `host`.
pub fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Whether the tools server answers this request rather than basalt: the
/// tools, and the files of the UI, which are `/_app/...` and names with an
/// extension at the top level. basalt has one such name, `/openapi.json`.
fn is_ui(method: &str, target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or("");
    if path == "/tools" || path.starts_with("/tools/") || path == "/cors-proxy" {
        return true;
    }
    if !matches!(method, "GET" | "HEAD") {
        return false;
    }
    let name = path.strip_prefix('/').unwrap_or(path);
    name.is_empty()
        || name.starts_with("_app/")
        || name.starts_with("recommended-mcp/")
        || (!name.contains('/') && name.contains('.') && name != "openapi.json")
}

fn serve(mut client: TcpStream, routes: &Routes) -> io::Result<()> {
    client.set_nodelay(true)?;
    client.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let (head, rest) = match read_head(&mut client, Vec::new()) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            return refuse(&mut client, "400 Bad Request", "bad request");
        }
        Err(e) => return Err(e),
    };
    client.set_read_timeout(None)?;

    let (method, target) = request_line(&head);
    let ui = is_ui(method, target) && routes.ui_alive.load(Ordering::Relaxed);
    let server = if ui {
        connect_ui(routes)
    } else {
        TcpStream::connect_timeout(&routes.model, CONNECT_TIMEOUT)
    };
    let Ok(mut server) = server else {
        let what = if ui {
            "the MCP tools server isn't ready"
        } else {
            "Loading model"
        };
        return refuse(&mut client, "503 Service Unavailable", what);
    };
    server.set_nodelay(true)?;
    server.write_all(&with_close(&head))?;

    // The request body, then nothing until the client hangs up.
    let (mut from, mut to) = (client.try_clone()?, server.try_clone()?);
    let (done, copied) = mpsc::channel::<()>();
    thread::Builder::new().spawn(move || {
        let _done = done;
        if to.write_all(&rest).is_ok() && io::copy(&mut from, &mut to).is_ok() {
            let _ = to.shutdown(Shutdown::Write);
        } else {
            // The server stopped reading, perhaps after an early reply, or
            // the client's connection broke. Take in what the client still
            // sends: closing with data unread would lose it the reply.
            let _ = to.shutdown(Shutdown::Write);
            let _ = io::copy(&mut from, &mut io::sink());
        }
    })?;

    let sent = send_reply(&mut server, &mut client);
    if sent.is_ok() {
        let _ = client.shutdown(Shutdown::Write);
        let _ = copied.recv_timeout(LINGER);
    }
    // Both ends, so the copying thread stops too.
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    sent
}

fn connect_ui(routes: &Routes) -> io::Result<TcpStream> {
    let start = Instant::now();
    loop {
        match TcpStream::connect_timeout(&routes.ui, CONNECT_TIMEOUT) {
            Err(_)
                if start.elapsed() < UI_START_WAIT && routes.ui_alive.load(Ordering::Relaxed) =>
            {
                thread::sleep(Duration::from_millis(100));
            }
            r => return r,
        }
    }
}

fn send_reply(server: &mut TcpStream, client: &mut TcpStream) -> io::Result<()> {
    let mut rest = Vec::new();
    loop {
        let head = match read_head(server, rest) {
            Ok(Some((head, after))) => {
                rest = after;
                head
            }
            _ => return refuse(client, "502 Bad Gateway", "the server hung up"),
        };
        // `100 Continue` and the like come before the real reply.
        let interim = head
            .split(|&b| b == b' ')
            .nth(1)
            .is_some_and(|code| code.starts_with(b"1"));
        if interim {
            client.write_all(&head)?;
            continue;
        }
        client.write_all(&with_close(&head))?;
        client.write_all(&rest)?;
        io::copy(server, client)?;
        return Ok(());
    }
}

fn refuse(client: &mut TcpStream, status: &str, message: &str) -> io::Result<()> {
    let code: u16 = status[..3].parse().unwrap_or(500);
    // The shape both servers use for errors.
    let body = serde_json::json!({
        "error": { "code": code, "message": message, "type": "unavailable_error" }
    })
    .to_string();
    write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Retry-After: 1\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Read up to the blank line that ends the headers, given what was `read`
/// already. Returns the head with that line, and what came after it; `None`
/// if the connection closes first.
fn read_head(stream: &mut impl Read, read: Vec<u8>) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = read;
    let mut searched = 0;
    loop {
        if let Some(i) = buf[searched..].windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(searched + i + 4);
            return Ok(Some((buf, rest)));
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers too long",
            ));
        }
        searched = buf.len().saturating_sub(3);
        let mut chunk = [0; 8192];
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn request_line(head: &[u8]) -> (&str, &str) {
    let line = head.split(|&b| b == b'\r').next().unwrap_or_default();
    let mut words = std::str::from_utf8(line).unwrap_or("").split(' ');
    (words.next().unwrap_or(""), words.next().unwrap_or(""))
}

/// The head with its connection headers replaced by `Connection: close`.
fn with_close(head: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(head.len() + 24);
    let body = head.strip_suffix(b"\r\n\r\n").unwrap_or(head);
    for (i, line) in body.split(|&b| b == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let name = line.split(|&b| b == b':').next().unwrap_or_default();
        let hop = [
            &b"connection"[..],
            b"keep-alive",
            b"proxy-connection",
            b"upgrade",
        ]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h));
        if i == 0 || !hop {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_by_path() {
        for ui in [
            "/",
            "/?x=1",
            "/index.html",
            "/_app/immutable/a.js",
            "/service-worker.js",
            "/tools",
            "/tools/tasks/events?conv_ids=a",
        ] {
            assert!(is_ui("GET", ui), "{ui}");
        }
        assert!(is_ui("POST", "/tools"));
        for model in [
            "/v1/models",
            "/v1/models/a.gguf",
            "/props",
            "/health",
            "/openapi.json",
            "/web/app.js",
            "/toolsmith",
        ] {
            assert!(!is_ui("GET", model), "{model}");
        }
        assert!(!is_ui("POST", "/"));
        assert!(!is_ui("POST", "/v1/chat/completions"));
    }

    #[test]
    fn loopback_hosts() {
        for h in ["127.0.0.1", "127.1.2.3", "localhost", "::1", "[::1]"] {
            assert!(is_loopback(h), "{h}");
        }
        for h in ["0.0.0.0", "", "::", "192.168.1.5", "127.evil.example"] {
            assert!(!is_loopback(h), "{h}");
        }
    }

    #[test]
    fn replaces_connection_headers() {
        let head = b"GET / HTTP/1.1\r\nHost: a\r\nconnection: keep-alive\r\nKeep-Alive: x\r\n\r\n";
        assert_eq!(
            with_close(head),
            b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"
        );
    }

    /// Accept one connection and read its request's head.
    fn accept(l: &TcpListener) -> (TcpStream, String, Vec<u8>) {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (head, rest) = read_head(&mut s, Vec::new()).unwrap().unwrap();
        (s, String::from_utf8(head).unwrap(), rest)
    }

    fn setup() -> (Gateway, TcpListener, TcpListener, Arc<AtomicBool>) {
        let model = TcpListener::bind("127.0.0.1:0").unwrap();
        let ui = TcpListener::bind("127.0.0.1:0").unwrap();
        let ui_alive = Arc::new(AtomicBool::new(true));
        let routes = Routes {
            model: model.local_addr().unwrap(),
            ui: ui.local_addr().unwrap(),
            ui_alive: ui_alive.clone(),
        };
        (
            Gateway::start("127.0.0.1", 0, routes).unwrap(),
            model,
            ui,
            ui_alive,
        )
    }

    fn connect(g: &Gateway) -> TcpStream {
        let c = TcpStream::connect(g.addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c
    }

    #[test]
    fn streams_and_passes_a_hang_up_on() {
        let (g, model, _ui, _) = setup();
        let mut c = connect(&g);
        c.write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: h:1\r\nOrigin: http://h:1\r\nContent-Length: 4\r\n\r\nab")
            .unwrap();
        let (mut s, head, mut body) = accept(&model);
        assert!(
            head.contains("Host: h:1\r\nOrigin: http://h:1\r\n"),
            "{head}"
        );
        c.write_all(b"cd").unwrap();
        while body.len() < 4 {
            let mut b = [0; 4];
            let n = s.read(&mut b).unwrap();
            assert!(n > 0);
            body.extend_from_slice(&b[..n]);
        }
        assert_eq!(body, b"abcd");

        // The first event arrives while the reply is still open.
        s.write_all(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.0 200 OK\r\n\r\ndata: 1\n\n")
            .unwrap();
        let mut got = Vec::new();
        while !got.ends_with(b"data: 1\n\n") {
            let mut b = [0; 256];
            let n = c.read(&mut b).unwrap();
            assert!(n > 0);
            got.extend_from_slice(&b[..n]);
        }
        assert!(got.starts_with(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.0 200 OK\r\n"));

        // Nothing is being sent now, and the server still sees the client go.
        drop(c);
        assert_eq!(s.read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn tools_go_to_the_ui_server_while_it_lives() {
        let (g, model, ui, ui_alive) = setup();
        let ask = |from: &TcpListener| {
            let mut c = connect(&g);
            c.write_all(b"GET /tools HTTP/1.1\r\n\r\n").unwrap();
            let (mut s, ..) = accept(from);
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\r\n[]")
                .unwrap();
            drop(s);
            let mut got = String::new();
            c.read_to_string(&mut got).unwrap();
            assert_eq!(got, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n[]");
        };
        ask(&ui);
        ui_alive.store(false, Ordering::Relaxed);
        ask(&model);
    }

    #[test]
    fn says_loading_while_the_model_server_is_down_and_frees_the_port() {
        let (g, model, ..) = setup();
        drop(model);
        let mut c = connect(&g);
        c.write_all(b"GET /health HTTP/1.1\r\n\r\n").unwrap();
        let mut got = String::new();
        c.read_to_string(&mut got).unwrap();
        assert!(got.starts_with("HTTP/1.1 503 "), "{got}");
        let addr = g.addr;
        drop(g);
        TcpListener::bind(addr).unwrap();
    }
}
