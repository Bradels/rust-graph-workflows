//! rgw: run agents defined as graphs of pieces in config files.

mod batch;
mod browse;
mod bucket;
mod config;
mod deliver;
mod engine;
mod env;
mod library;
mod mcp;
mod pieces;
mod providers;
mod records;
mod review;
mod serve;
mod template;
mod util;
mod view;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{Map, Value, json};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "rgw", version, about = "Run agents defined as graphs of pieces in config files.")]
struct Cli {
    /// The environment file (keys, library, agents folder). Or set RGW_ENV.
    #[arg(long, global = true)]
    env: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List agents, or show one (with its Mermaid diagram).
    Agents { name: Option<String> },
    /// Check every agent config and the environment without running anything.
    Check,
    /// Start a run: rgw run voice-line id=game-x line="Hello" voice=game-x-voice name="X"
    Run {
        agent: String,
        /// Inputs as key=value.
        inputs: Vec<String>,
        /// Inputs from a JSON file.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Answer a paused run.
    Resume {
        run_id: String,
        /// approve, edit, retry or stop.
        decision: String,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        pick: Option<String>,
    },
    /// Run a failed run's failed piece again.
    Rerun { run_id: String },
    /// Show a run, or list recent runs.
    Status {
        run_id: Option<String>,
        #[arg(long)]
        waiting: bool,
    },
    /// Copy a chosen library asset into a delivery target.
    Deliver {
        asset: String,
        target: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Run a prep list file through the right agents.
    Batch { file: PathBuf },
    /// Apply answers given on review forms.
    Reviews,
    /// Sync this machine's library folder with the library bucket: pull or push.
    Library {
        #[command(subcommand)]
        action: LibraryAction,
    },
    /// List the generators a generator piece can use.
    Generators,
    /// Speak MCP over stdio (for Claude Code).
    Mcp,
    /// Run the HTTP server (JSON API and MCP at /mcp) on 127.0.0.1.
    Serve {
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Subcommand)]
enum LibraryAction {
    /// Bring the bucket's records, keys, stories and tools into this folder. Stored files come
    /// down only when used. Local edits that were never pushed are kept and reported.
    Pull,
    /// Send this folder's new and changed files up. Stored files are only ever added.
    Push,
    /// Keep a folder in the store as one set: assets/store/<id>/[<into>/]..., with its manifest.
    Store {
        id: String,
        folder: PathBuf,
        /// A subfolder inside the set to put these files in.
        #[arg(long)]
        into: Option<String>,
        /// Only these file extensions (comma separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Leave out these file extensions (comma separated).
        #[arg(long, value_delimiter = ',')]
        skip: Vec<String>,
    },
}

fn print(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap());
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    if let Cmd::Generators = cli.cmd {
        for (n, d) in pieces::GENERATORS {
            println!("{n}\n    {d}\n");
        }
        return Ok(());
    }
    let env = env::Environment::load(&env::Environment::locate(cli.env.as_deref())?)?;
    let eng = engine::Engine::new(&env);
    match cli.cmd {
        Cmd::Agents { name } => {
            let v = mcp::agents(&env, name.as_deref())?;
            if let Some(m) = v["mermaid"].as_str() {
                println!("{}\n", serde_json::to_string_pretty(&json!({"name": v["name"], "version": v["version"], "changelog": v["changelog"], "inputs": v["inputs"]}))?);
                println!("```mermaid\n{m}```");
            } else {
                print(&v);
            }
        }
        Cmd::Check => {
            let (agents, broken) = config::load_lenient(&env.agents_dir)?;
            let names: Vec<&str> = agents.iter().map(|(_, a)| a.name.as_str()).collect();
            let mut report = vec![];
            for (p, a) in &agents {
                // Agents that map and call pieces run must exist.
                let missing: Vec<String> = a.pieces.iter().filter_map(|pc| match &pc.kind {
                    config::PieceKind::Map(m) if !names.contains(&m.agent.as_str()) => Some(format!("{} runs '{}', which is not loaded", pc.id, m.agent)),
                    config::PieceKind::Call(c) if !names.contains(&c.agent.as_str()) => Some(format!("{} runs '{}', which is not loaded", pc.id, c.agent)),
                    _ => None,
                }).collect();
                report.push(json!({"agent": a.name, "version": a.version, "file": p.display().to_string(), "problems": missing}));
            }
            let broken: Vec<Value> = broken.iter().map(|(p, e)| json!({"file": p.display().to_string(), "error": e})).collect();
            let keys: Vec<Value> = ["anthropic", "openrouter", "elevenlabs", "openai", "freesound"]
                .iter()
                .map(|k| json!({"role": k, "loaded": env.has_key(k)}))
                .collect();
            print(&json!({
                "environment": env.name, "file": env.file.display().to_string(),
                "agents": report, "broken_configs": broken, "keys": keys,
                "claude_code": env.claude_code.program(),
                "concurrent": env.limits.concurrent,
                "budget": {"run_usd": env.limits.run_usd, "max_budget_usd": env.limits.max_budget_usd},
                "library": env.library.display().to_string(),
                "library_bucket": eng.lib.bucket_check(),
                "library_check": eng.lib.check(&[]).unwrap_or_else(|e| json!(format!("{e:#}"))),
                "runs_dir": env.runs_dir.display().to_string(),
                "deliver_targets": env.deliver.iter().map(|(k, (p, _))| json!({"name": k, "path": p.display().to_string()})).collect::<Vec<_>>(),
                "review_forms": env.review.is_some(),
                "engine": library::tool_string(),
            }));
        }
        Cmd::Run { agent, inputs, json: file } => {
            let mut m = Map::new();
            if let Some(f) = file {
                let v: Value = serde_json::from_str(&std::fs::read_to_string(&f)?)?;
                m = v.as_object().cloned().context("inputs file must hold a JSON object")?;
            }
            for kv in inputs {
                let (k, v) = kv.split_once('=').with_context(|| format!("input '{kv}' should be key=value"))?;
                m.insert(k.to_string(), Value::String(v.to_string()));
            }
            print(&eng.start(&agent, &m, None)?);
        }
        Cmd::Resume { run_id, decision, text, pick } => {
            print(&eng.resume(&run_id, engine::Answer { decision, text, pick, by: env.asked_by.clone() })?);
        }
        Cmd::Rerun { run_id } => print(&eng.rerun(&run_id)?),
        Cmd::Status { run_id, waiting } => match run_id {
            Some(id) => print(&eng.status(&id)?),
            None => print(&json!({"runs": eng.list(30, waiting)?})),
        },
        Cmd::Deliver { asset, target, name } => print(&deliver::deliver(&eng, &asset, &target, name.as_deref())?),
        Cmd::Batch { file } => print(&batch::run(&eng, &std::fs::read_to_string(&file)?)?),
        Cmd::Reviews => print(&json!({"applied": review::poll(&eng)?})),
        Cmd::Library { action } => print(&match action {
            LibraryAction::Pull => eng.lib.pull()?,
            LibraryAction::Push => eng.lib.push()?,
            LibraryAction::Store { id, folder, into, only, skip } => {
                let low = |v: Vec<String>| v.into_iter().map(|x| x.trim().trim_start_matches('.').to_lowercase()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
                eng.lib.store_folder(&id, &folder, into.as_deref(), &low(only), &low(skip))?
            }
        }),
        Cmd::Mcp => mcp::stdio(&env)?,
        Cmd::Serve { port } => serve::run(env.clone(), port)?,
        Cmd::Generators => unreachable!(),
    }
    Ok(())
}
