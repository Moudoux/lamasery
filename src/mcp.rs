//! MCP servers given to every llama-server (`--mcp-servers-config`), and the
//! env file holding the keys they need.
//!
//! Keys from the env file are only filled into `mcp_servers`, never into
//! llama-server's own arguments, so they don't show up in `check`, in the
//! logged command line or in `ps`. The filled-in JSON goes to a file only
//! the user can read, in `$XDG_RUNTIME_DIR` when there is one.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::{Args, expand};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMcpServer {
    /// `stdio` or `http`; optional, since `command` or `url` says which.
    #[serde(rename = "type")]
    kind: Option<String>,
    command: Option<String>,
    /// An HTTP server, reached through `lamasery mcp-bridge`.
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    args: Args,
    #[serde(default)]
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
}

/// The filled-in MCP config and where it's written before each start.
#[derive(Clone)]
pub struct Mcp {
    pub path: PathBuf,
    /// Each server's name and its command or url as written in the config.
    pub servers: Vec<(String, String)>,
    /// For llama-server. May hold keys from the env file: never print it.
    json: String,
    /// The same servers for MCP clients such as pi or Claude Code, with
    /// HTTP servers as `url` + `headers` rather than through the bridge.
    /// May hold keys too.
    pub client_json: String,
}

impl std::fmt::Debug for Mcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mcp")
            .field("path", &self.path)
            .field("servers", &self.servers)
            .finish_non_exhaustive()
    }
}

impl Mcp {
    /// Fill in `servers` with `vars`, the env file's keys and the
    /// environment, in that order of precedence. HTTP servers run `bridge`
    /// (this binary) as `bridge mcp-bridge`.
    pub fn build(
        servers: &BTreeMap<String, RawMcpServer>,
        vars: &BTreeMap<String, String>,
        secrets: &BTreeMap<String, String>,
        config_path: &Path,
        env_file: &Path,
        bridge: &Path,
    ) -> Result<Self> {
        let base = config_path.parent().unwrap_or(Path::new("."));
        let mut all = secrets.clone();
        all.extend(vars.iter().map(|(k, v)| (k.clone(), v.clone())));

        let mut out = serde_json::Map::new();
        let mut clients = serde_json::Map::new();
        for (name, s) in servers {
            let fail = |what: &str| {
                format!(
                    "mcp server {name:?}: {what} is not set; add it to {} or to vars",
                    env_file.display()
                )
            };
            let check = |s: &str| -> Result<()> {
                match unfilled(s) {
                    Some(p) => bail!(fail(&p)),
                    None => Ok(()),
                }
            };
            let mut env = serde_json::Map::new();
            for (k, v) in &s.env {
                let v = expand(v, &all);
                check(&v)?;
                env.insert(k.clone(), v.into());
            }
            let (command, args, mut client) = match (s.kind.as_deref(), &s.command, &s.url) {
                (None | Some("stdio"), Some(command), None) => {
                    if !s.headers.is_empty() {
                        bail!("mcp server {name:?}: headers only go with a url");
                    }
                    let mut command = expand(command, &all);
                    check(&command)?;
                    if command.contains('/') {
                        command = resolve(&command, base);
                    }
                    let args = s
                        .args
                        .to_argv(&all)
                        .with_context(|| format!("in mcp server {name:?}"))?;
                    args.iter().try_for_each(|a| check(a))?;
                    let client =
                        serde_json::json!({ "command": command, "args": args, "env": env });
                    (command, args, client)
                }
                (None | Some("http" | "streamable-http"), None, Some(url)) => {
                    // URL and headers go in the env, not on the command line
                    // where `ps` shows them.
                    let url = expand(url, &all);
                    check(&url)?;
                    let mut headers = BTreeMap::new();
                    for (k, v) in &s.headers {
                        let v = expand(v, &all);
                        check(&v)?;
                        headers.insert(k.clone(), v);
                    }
                    let client =
                        serde_json::json!({ "type": "http", "url": url, "headers": headers });
                    env.insert(crate::mcp_http::URL_ENV.into(), url.into());
                    env.insert(
                        crate::mcp_http::HEADERS_ENV.into(),
                        serde_json::to_string(&headers)?.into(),
                    );
                    let bridge = bridge.to_string_lossy().into_owned();
                    (bridge, vec!["mcp-bridge".to_string()], client)
                }
                (Some("sse"), ..) => {
                    bail!("mcp server {name:?}: the old SSE transport isn't supported, only http")
                }
                (Some(t), ..) if !matches!(t, "stdio" | "http" | "streamable-http") => {
                    bail!("mcp server {name:?}: type must be stdio or http")
                }
                _ => bail!("mcp server {name:?}: give either a command or a url"),
            };
            let mut entry = serde_json::json!({ "command": command, "args": args, "env": env });
            if let Some(cwd) = &s.cwd {
                let cwd = expand(cwd, &all);
                check(&cwd)?;
                let cwd = resolve(&cwd, base);
                if s.command.is_some() {
                    client["cwd"] = cwd.clone().into();
                }
                entry["cwd"] = cwd.into();
            }
            if let Some(t) = s.timeout_ms {
                entry["timeout_ms"] = t.into();
            }
            out.insert(name.clone(), entry);
            clients.insert(name.clone(), client);
        }
        let json = serde_json::json!({ "mcpServers": out }).to_string();
        let client_json =
            serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": clients }))?;
        Ok(Self {
            path: runtime_path(config_path),
            servers: servers
                .iter()
                .map(|(n, s)| {
                    let what = s.command.as_ref().or(s.url.as_ref());
                    (n.clone(), what.cloned().unwrap_or_default())
                })
                .collect(),
            json,
            client_json,
        })
    }

    /// Write the config for llama-server, readable by this user only.
    pub fn write(&self) -> Result<()> {
        let dir = self
            .path
            .parent()
            .context("MCP config path has no folder")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let tmp = self
            .path
            .with_extension(format!("tmp{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("cannot write {}", tmp.display()))?;
        f.write_all(self.json.as_bytes())
            .and_then(|()| f.sync_all())
            .with_context(|| format!("cannot write {}", tmp.display()))?;
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("cannot write {}", self.path.display()))
    }
}

/// `$XDG_RUNTIME_DIR/lamasery/mcp-<hash of the config path>.json`, so two
/// configs don't share a file. Without a runtime dir, `run/` next to the
/// config.
fn runtime_path(config_path: &Path) -> PathBuf {
    let hash = Sha256::digest(config_path.as_os_str().as_encoded_bytes());
    let hex: String = hash[..6].iter().map(|b| format!("{b:02x}")).collect();
    let dir = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("lamasery"),
        _ => config_path.parent().unwrap_or(Path::new(".")).join("run"),
    };
    dir.join(format!("mcp-{hex}.json"))
}

fn resolve(s: &str, base: &Path) -> String {
    let p = Path::new(s);
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    p.components()
        .collect::<PathBuf>()
        .to_string_lossy()
        .into_owned()
}

/// The first `${name}` left in `s`, if any.
fn unfilled(s: &str) -> Option<String> {
    let start = s.find("${")?;
    let end = s[start..].find('}')?;
    Some(s[start..start + end + 1].to_string())
}

/// Read `KEY=value` lines. A missing file is an empty one unless `required`.
pub fn read_env_file(path: &Path, required: bool) -> Result<BTreeMap<String, String>> {
    match fs::read_to_string(path) {
        Ok(text) => parse_env(&text).with_context(|| format!("in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Whether anyone but the owner can read the env file.
pub fn env_file_is_shared(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
}

/// dotenv-style lines: `KEY=value`, `export KEY=value`, `# comments`.
/// `"double"` quotes allow `\n`, `\"` and `\\`; `'single'` quotes are
/// literal; an unquoted value ends at ` #`. Values aren't expanded.
/// Errors name the line, never its content, which may be a key.
fn parse_env(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            bail!("line {}: expected NAME=value", i + 1);
        };
        let key = key.trim();
        let valid = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            bail!("line {}: a name may only hold letters, digits and _", i + 1);
        }
        let value = value.trim();
        let value = if let Some(v) = value.strip_prefix('"') {
            let Some(v) = v.strip_suffix('"') else {
                bail!("line {}: missing closing \"", i + 1);
            };
            let mut s = String::with_capacity(v.len());
            let mut chars = v.chars();
            while let Some(c) = chars.next() {
                if c != '\\' {
                    s.push(c);
                    continue;
                }
                match chars.next() {
                    Some('n') => s.push('\n'),
                    Some(c) => s.push(c),
                    None => s.push('\\'),
                }
            }
            s
        } else if let Some(v) = value.strip_prefix('\'') {
            let Some(v) = v.strip_suffix('\'') else {
                bail!("line {}: missing closing '", i + 1);
            };
            v.to_string()
        } else {
            match value.find(" #") {
                Some(n) => value[..n].trim_end().to_string(),
                None => value.to_string(),
            }
        };
        out.insert(key.to_string(), value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env() {
        let env = parse_env(
            "# keys\nA=1\nexport B = two words # note\nC=\"x\\\"y\\nz\"\nD='$raw #x'\n\nE=\n",
        )
        .unwrap();
        assert_eq!(env["A"], "1");
        assert_eq!(env["B"], "two words");
        assert_eq!(env["C"], "x\"y\nz");
        assert_eq!(env["D"], "$raw #x");
        assert_eq!(env["E"], "");
        let err = parse_env("A=1\nnot a line\n").unwrap_err().to_string();
        assert_eq!(err, "line 2: expected NAME=value");
        assert!(parse_env("SECRET=\"abc\n").is_err_and(|e| !e.to_string().contains("abc")));
    }

    #[test]
    fn builds_and_writes() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/mcp");
        let _ = fs::remove_dir_all(&dir);
        let yaml = r#"
gh:
  command: ./bin/gh-mcp
  args: [stdio, "--header 'Authorization: Bearer ${TOKEN}'"]
  env: {GITHUB_TOKEN: "${TOKEN}", WHERE: "${place}"}
  cwd: work
  timeout_ms: 5000
"#;
        let servers: BTreeMap<String, RawMcpServer> = serde_norway::from_str(yaml).unwrap();
        let vars = BTreeMap::from([("place".into(), "here".into())]);
        let secrets = BTreeMap::from([("TOKEN".into(), "s3cret value".into())]);
        let cfg = dir.join("lamasery.yaml");
        let env_file = dir.join("lamasery.env");
        let bridge = Path::new("/bin/lamasery");
        let mut mcp = Mcp::build(&servers, &vars, &secrets, &cfg, &env_file, bridge).unwrap();
        assert!(!format!("{mcp:?}").contains("s3cret"));
        assert_eq!(mcp.servers, vec![("gh".into(), "./bin/gh-mcp".into())]);

        let json: serde_json::Value = serde_json::from_str(&mcp.json).unwrap();
        let gh = &json["mcpServers"]["gh"];
        assert_eq!(gh["command"], dir.join("bin/gh-mcp").to_str().unwrap());
        assert_eq!(gh["args"][1], "--header");
        assert_eq!(gh["args"][2], "Authorization: Bearer s3cret value");
        assert_eq!(gh["env"]["GITHUB_TOKEN"], "s3cret value");
        assert_eq!(gh["env"]["WHERE"], "here");
        assert_eq!(gh["cwd"], dir.join("work").to_str().unwrap());
        assert_eq!(gh["timeout_ms"], 5000);
        let client: serde_json::Value = serde_json::from_str(&mcp.client_json).unwrap();
        let c = &client["mcpServers"]["gh"];
        assert_eq!(c["command"], gh["command"]);
        assert_eq!(c["args"], gh["args"]);
        assert_eq!(c["env"], gh["env"]);
        assert_eq!(c["cwd"], gh["cwd"]);
        assert!(c.get("timeout_ms").is_none());

        mcp.path = dir.join("run/mcp.json");
        mcp.write().unwrap();
        mcp.write().unwrap();
        let meta = fs::metadata(&mcp.path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&mcp.path).unwrap(), mcp.json);

        let err = Mcp::build(&servers, &vars, &BTreeMap::new(), &cfg, &env_file, bridge)
            .unwrap_err()
            .to_string();
        assert!(err.contains("${TOKEN} is not set"), "{err}");
    }

    #[test]
    fn http_servers_use_the_bridge() {
        let yaml = r#"
ferrofluid:
  type: http
  url: https://mail.example/mcp
  headers: {Authorization: "Bearer ${TOKEN}"}
"#;
        let servers: BTreeMap<String, RawMcpServer> = serde_norway::from_str(yaml).unwrap();
        let secrets = BTreeMap::from([("TOKEN".into(), "s3cret".into())]);
        let p = Path::new("/c/lamasery.yaml");
        let bridge = Path::new("/bin/lamasery");
        let mcp = Mcp::build(&servers, &BTreeMap::new(), &secrets, p, p, bridge).unwrap();
        let json: serde_json::Value = serde_json::from_str(&mcp.json).unwrap();
        let f = &json["mcpServers"]["ferrofluid"];
        assert_eq!(f["command"], "/bin/lamasery");
        assert_eq!(f["args"], serde_json::json!(["mcp-bridge"]));
        assert_eq!(
            f["env"][crate::mcp_http::URL_ENV],
            "https://mail.example/mcp"
        );
        let headers: BTreeMap<String, String> =
            serde_json::from_str(f["env"][crate::mcp_http::HEADERS_ENV].as_str().unwrap()).unwrap();
        assert_eq!(headers["Authorization"], "Bearer s3cret");
        assert_eq!(mcp.servers[0].1, "https://mail.example/mcp");
        let client: serde_json::Value = serde_json::from_str(&mcp.client_json).unwrap();
        assert_eq!(
            client["mcpServers"]["ferrofluid"],
            serde_json::json!({
                "type": "http",
                "url": "https://mail.example/mcp",
                "headers": {"Authorization": "Bearer s3cret"},
            })
        );

        for bad in [
            "x: {command: a, url: b}",
            "x: {type: stdio, url: b}",
            "x: {type: sse, url: b}",
            "x: {command: a, headers: {A: b}}",
            "x: {}",
        ] {
            let servers: BTreeMap<String, RawMcpServer> = serde_norway::from_str(bad).unwrap();
            let r = Mcp::build(&servers, &BTreeMap::new(), &secrets, p, p, bridge);
            assert!(r.is_err(), "{bad}");
        }
    }
}
