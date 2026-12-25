//! `lamasery mcp-bridge`: a stdio MCP server that forwards to an HTTP
//! one, since llama-server only starts stdio servers itself.
//!
//! llama-server writes one JSON-RPC message per line on stdin; each is POSTed
//! to the URL (MCP's Streamable HTTP transport) and the replies, plain JSON
//! or a server-sent event stream, go back as lines on stdout. The URL and
//! headers, which may hold a key, come from the environment rather than the
//! command line, and headers are never printed.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub const URL_ENV: &str = "LAMASERY_MCP_URL";
pub const HEADERS_ENV: &str = "LAMASERY_MCP_HEADERS";

pub fn run() -> Result<()> {
    let url = std::env::var(URL_ENV).with_context(|| format!("{URL_ENV} is not set"))?;
    let headers: BTreeMap<String, String> = match std::env::var(HEADERS_ENV) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("{HEADERS_ENV} is not valid"))?,
        Err(_) => BTreeMap::new(),
    };
    let mut bridge = Bridge {
        url,
        headers,
        session: None,
        protocol: None,
        agent: ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            // The system's trust store, so a local CA works.
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .into(),
    };
    let stdin = std::io::stdin().lock();
    for line in stdin.lines() {
        let line = line.context("cannot read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mcp-bridge: ignoring a line that isn't JSON: {e}");
                continue;
            }
        };
        bridge.forward(&msg)?;
    }
    bridge.close();
    Ok(())
}

struct Bridge {
    url: String,
    headers: BTreeMap<String, String>,
    session: Option<String>,
    protocol: Option<String>,
    agent: ureq::Agent,
}

impl Bridge {
    fn request<B>(&self, mut req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(s) = &self.session {
            req = req.header("Mcp-Session-Id", s);
        }
        if let Some(p) = &self.protocol {
            req = req.header("MCP-Protocol-Version", p);
        }
        req
    }

    /// Send one message; a request always gets a reply on stdout, an error
    /// one if the HTTP side fails, so llama-server never waits for nothing.
    fn forward(&mut self, msg: &Value) -> Result<()> {
        let id = msg.get("method").and(msg.get("id")).cloned();
        let is_init = msg["method"] == "initialize";
        if let Err(e) = self.post(msg, id.as_ref(), is_init) {
            eprintln!("mcp-bridge: {e:#}");
            if let Some(id) = id {
                emit(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": format!("{e:#}") },
                }))?;
            }
        }
        Ok(())
    }

    fn post(&mut self, msg: &Value, id: Option<&Value>, is_init: bool) -> Result<()> {
        let req = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        let resp = self
            .request(req)
            .send(msg.to_string())
            .with_context(|| format!("cannot reach {}", self.url))?;
        let status = resp.status().as_u16();
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session = Some(s.to_string());
        }
        if status == 404 && self.session.is_some() && !is_init {
            self.session = None;
            anyhow::bail!("{}: session expired (HTTP 404)", self.url);
        }
        if !(200..300).contains(&status) {
            anyhow::bail!("{} answered HTTP {status}", self.url);
        }
        if status == 202 || id.is_none() {
            return Ok(());
        }
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("text/event-stream"));
        let reader = BufReader::new(resp.into_body().into_reader());
        if sse {
            read_events(reader, |m| self.reply(m, id, is_init))
        } else {
            let v: Value = serde_json::from_reader(reader).context("reply is not JSON")?;
            match v {
                Value::Array(items) => items.into_iter().try_for_each(|m| {
                    self.reply(m, id, is_init)?;
                    Ok(())
                }),
                m => self.reply(m, id, is_init).map(|_| ()),
            }
        }
    }

    /// Pass a message from the server on; true once it's the reply to `id`.
    fn reply(&mut self, m: Value, id: Option<&Value>, is_init: bool) -> Result<bool> {
        let done = m.get("method").is_none() && m.get("id") == id;
        if done && is_init {
            self.protocol = m["result"]["protocolVersion"].as_str().map(String::from);
        }
        emit(&m)?;
        Ok(done)
    }

    /// End the session politely when llama-server stops the bridge.
    fn close(&self) {
        if self.session.is_some() {
            let _ = self.request(self.agent.delete(&self.url)).call();
        }
    }
}

/// Read server-sent events until `on` sees the reply it waits for (some
/// servers keep the stream open) or the stream ends.
fn read_events(reader: impl BufRead, mut on: impl FnMut(Value) -> Result<bool>) -> Result<()> {
    let mut data = String::new();
    for line in reader.lines() {
        let line = line.context("event stream broke off")?;
        if line.is_empty() {
            if !data.is_empty() {
                let m = serde_json::from_str(&data).context("event is not JSON")?;
                data.clear();
                if on(m)? {
                    return Ok(());
                }
            }
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    anyhow::bail!("event stream ended without a reply")
}

fn emit(m: &Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{m}")
        .and_then(|()| out.flush())
        .context("cannot write stdout")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_events() {
        let stream = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n",
            "\n",
            ": comment\n",
            "data: {\"jsonrpc\":\"2.0\",\n",
            "data:\"id\":7,\"result\":{}}\n",
            "\n",
            "data: {\"never\":1}\n",
            "\n",
        );
        let mut got = Vec::new();
        read_events(stream.as_bytes(), |m| {
            let done = m["id"] == 7;
            got.push(m);
            Ok(done)
        })
        .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1]["result"], json!({}));
        assert!(read_events("data: {}\n\n".as_bytes(), |_| Ok(false)).is_err());
    }
}
