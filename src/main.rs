//! lamasery: pick a llama.cpp model, run it, and point your tools at it.

mod config;
mod gateway;
mod install;
mod mcp;
mod mcp_http;
mod mem;
mod pty;
mod server;
mod session;
mod supervise;
mod term;
mod workdir;

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use crossterm::style::{Color, Stylize};

use config::{Config, WebTools};
use term::{ACCENT, ACCENT2, BAD, DIM, Item, Pick};

#[derive(Parser)]
#[command(
    version,
    about = "Pick a llama.cpp model, run it, and point your tools at it"
)]
struct Cli {
    /// Config file. Defaults to lamasery.yaml next to the binary.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Start this model right away (name or alias, any unique part of it).
    model: Option<String>,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write an example config (next to the binary unless --config is given).
    Init {
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Validate the config and print the server command for each model.
    Check,
    /// Forward stdio MCP to an HTTP server; llama-server runs this for
    /// `mcp_servers` entries with a url.
    #[command(hide = true)]
    McpBridge,
    /// Run a tool and stop whatever it leaves running when it ends;
    /// lamasery starts tools through this.
    #[command(hide = true)]
    Supervise {
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Cmd::Init { force }) => init(cli.config, force),
        Some(Cmd::Check) => check(cli.config),
        Some(Cmd::McpBridge) => mcp_http::run(),
        Some(Cmd::Supervise { argv }) => supervise::run(&argv),
        None => run(cli.config, cli.model),
    }
}

fn init(path: Option<PathBuf>, force: bool) -> Result<()> {
    let path = match path {
        Some(p) => p,
        None => std::env::current_exe()?
            .parent()
            .context("executable has no parent directory")?
            .join(config::CONFIG_NAMES[0]),
    };
    if path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            path.display()
        );
    }
    std::fs::write(&path, config::EXAMPLE_CONFIG)
        .with_context(|| format!("cannot write {}", path.display()))?;
    println!("{} wrote {}", "✔".with(term::OK), path.display());
    Ok(())
}

fn check(path: Option<PathBuf>) -> Result<()> {
    let path = config::locate(path.as_deref())?;
    let cfg = config::load(&path)?;
    println!("{} {}", "config".with(DIM), cfg.path.display());
    let mut problems = 0;
    for (backend, program) in missing_programs(&cfg) {
        println!(
            "{} {} not found: {}",
            "✘".with(BAD),
            backend.label(),
            program.display()
        );
        problems += 1;
    }
    for m in &cfg.models {
        println!(
            "\n{} {}",
            m.name.clone().with(ACCENT).bold(),
            format!(":{}", m.port).with(DIM)
        );
        if !m.model.is_file() {
            println!("  {} model not found: {}", "✘".with(BAD), m.model.display());
            problems += 1;
        }
        println!(
            "  {}",
            format!(
                "cd {}",
                shell_words::quote(&m.working_dir.to_string_lossy())
            )
            .with(DIM)
        );
        let (host, port) = match cfg.web_tools(m) {
            WebTools::Gateway => {
                println!(
                    "  {}",
                    "llama-server adds the web UI and MCP tools; basalt gets a free port".with(DIM)
                );
                ("127.0.0.1", "<free port>".to_string())
            }
            WebTools::Unavailable(why) => {
                println!(
                    "  {} no MCP tools in the web UI: {why}",
                    "!".with(term::WARN)
                );
                (cfg.host.as_str(), m.port.to_string())
            }
            WebTools::NotNeeded => (cfg.host.as_str(), m.port.to_string()),
        };
        println!("  {}", server::command_line(m, host, &port));
    }
    if let Some(mcp) = &cfg.mcp {
        // Names and commands only: args and env may hold keys.
        println!(
            "\n{} {}",
            "mcp servers, config written at start to".with(DIM),
            mcp.path.display()
        );
        for (name, command) in &mcp.servers {
            println!("  {}  {}", name.clone().bold(), command.clone().with(DIM));
        }
        if !cfg.env_file.is_file() {
            println!(
                "  {}",
                format!("no env file at {}", cfg.env_file.display()).with(DIM)
            );
        } else if mcp::env_file_is_shared(&cfg.env_file) {
            println!(
                "  {} {} is readable by others; run chmod 600 on it",
                "!".with(term::WARN),
                cfg.env_file.display()
            );
        } else {
            println!(
                "  {}",
                format!("keys from {}", cfg.env_file.display()).with(DIM)
            );
        }
    }
    if !cfg.tools.is_empty() {
        println!("\n{} {}", "tools in".with(DIM), cfg.tools_dir.display());
    }
    for t in &cfg.tools {
        print!("  {}", t.name.clone().bold());
        match &t.download {
            Some(d) if install::is_current(&t.dir, d) => {
                print!("  {}", format!("downloaded: {}", d.url).with(DIM))
            }
            Some(d) => print!(
                "  {}",
                format!("downloads on first launch: {}", d.url).with(term::WARN)
            ),
            None => {}
        }
        println!();
        for path in t.files.keys() {
            println!("    {}", t.dir.join(path).display().to_string().with(DIM));
        }
    }
    if problems > 0 {
        bail!("{problems} problem(s) found");
    }
    println!("{} looks good", "✔".with(term::OK));
    Ok(())
}

fn find_model(cfg: &Config, query: &str) -> Result<usize> {
    let q = query.to_lowercase();
    let exact = cfg.models.iter().position(|m| {
        m.name.to_lowercase() == q || m.alias.as_deref().is_some_and(|a| a.to_lowercase() == q)
    });
    if let Some(i) = exact {
        return Ok(i);
    }
    let hits: Vec<usize> = (0..cfg.models.len())
        .filter(|&i| {
            let m = &cfg.models[i];
            m.name.to_lowercase().contains(&q) || m.model_id().to_lowercase().contains(&q)
        })
        .collect();
    match hits.as_slice() {
        [i] => Ok(*i),
        [] => bail!("no model matches {query:?}"),
        _ => bail!(
            "{query:?} matches several models: {}",
            hits.iter()
                .map(|&i| cfg.models[i].name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Backends that models use but whose executable isn't there.
fn missing_programs(cfg: &Config) -> Vec<(config::Backend, &Path)> {
    let mut out = Vec::new();
    for m in &cfg.models {
        let entry = (m.backend, m.program.as_path());
        if !m.program.is_file() && !out.contains(&entry) {
            out.push(entry);
        }
    }
    out
}

fn banner(cfg: &Config) {
    term::line("");
    term::line(format!(
        "  {}{}  {}",
        "lama".with(ACCENT).bold(),
        "sery".with(ACCENT2).bold(),
        "· local model launcher".with(DIM)
    ));
    term::line(format!("  {}", cfg.path.display().to_string().with(DIM)));
    for (backend, program) in missing_programs(cfg) {
        term::line(format!(
            "  {} {} not found at {}",
            "✘".with(BAD),
            backend.label(),
            program.display()
        ));
    }
    term::line("");
}

fn run(path: Option<PathBuf>, model: Option<String>) -> Result<()> {
    let path = config::locate(path.as_deref())?;
    let mut cfg = config::load(&path)?;
    let first = model.map(|q| find_model(&cfg, &q)).transpose()?;

    mem::start();
    let _raw = term::RawGuard::new()?;
    banner(&cfg);
    let mut selected = first.unwrap_or(0);
    if let Some(i) = first {
        session::run(&cfg, &cfg.models[i])?;
    }

    loop {
        let mut items: Vec<Item> = cfg
            .models
            .iter()
            .map(|m| {
                let mut hint = format!(":{}  {}", m.port, m.model_id());
                let color = if m.model.is_file() {
                    Color::Reset
                } else {
                    hint.push_str("  (model file missing)");
                    BAD
                };
                Item::new(&m.name, hint, color)
            })
            .collect();
        let n = items.len();
        items.push(Item::new(
            "Edit config",
            "opens $EDITOR, reloads on save",
            DIM,
        ));
        items.push(Item::new("Quit", "", DIM));

        let pick = term::select(
            "Pick a model to run",
            &items,
            selected,
            "e",
            "  ↑↓ move · enter start · e edit config · q quit",
        )?;
        match pick {
            Pick::Index(i) if i < n => {
                selected = i;
                session::run(&cfg, &cfg.models[i])?;
            }
            Pick::Index(i) if i == n => selected = edit_config(&mut cfg, selected),
            Pick::Key('e') => selected = edit_config(&mut cfg, selected),
            _ => break,
        }
    }
    term::line(format!("{}", "bye 🦙".with(DIM)));
    Ok(())
}

/// Open the config in $VISUAL/$EDITOR and reload it. Returns the selection
/// to show next.
fn edit_config(cfg: &mut Config, selected: usize) -> usize {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let argv = shell_words::split(&editor).unwrap_or_default();
    let Some((prog, args)) = argv.split_first() else {
        term::line(format!("{} cannot parse editor {editor:?}", "✘".with(BAD)));
        return selected;
    };
    let status = term::cooked(|| Command::new(prog).args(args).arg(&cfg.path).status());
    if let Err(e) = status {
        term::line(format!("{} cannot run {prog}: {e}", "✘".with(BAD)));
        return selected;
    }
    match config::load(&cfg.path) {
        Ok(new) => {
            *cfg = new;
            term::line(format!("{} config reloaded", "✔".with(term::OK)));
            selected.min(cfg.models.len().saturating_sub(1))
        }
        Err(e) => {
            term::line(format!(
                "{} config has errors, keeping the old one:",
                "✘".with(BAD)
            ));
            for l in format!("{e:#}").lines() {
                term::line(format!("  {}", l.to_string().with(BAD)));
            }
            selected
        }
    }
}
