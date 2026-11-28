//! MCP: each agent is a tool whose inputs are the agent's inputs, plus `status`, `resume`,
//! `deliver` and `batch`. Spoken over stdio (newline-delimited JSON-RPC) for Claude Code, and over
//! HTTP at POST /mcp by `rgw serve`.

use crate::engine::{Answer, Engine};
use crate::env::Environment;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

const BUILT_IN: [&str; 6] = ["status", "resume", "rerun", "deliver", "batch", "agents"];
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn tools(env: &Environment) -> Result<Vec<Value>> {
    let mut out = vec![];
    for (_, a) in crate::config::load_lenient(&env.agents_dir)?.0 {
        if BUILT_IN.contains(&a.name.as_str()) {
            continue;
        }
        out.push(json!({
            "name": a.name,
            "title": format!("{} (agent {})", a.name, a.version),
            "description": format!("{}\n\nRuns the '{}' agent (version {}). It may pause for review: then it returns a run_id and the files to check; answer with the resume tool.", a.description, a.name, a.version),
            "inputSchema": a.input_schema(),
        }));
    }
    out.push(json!({
        "name": "status",
        "description": "Show one run (give run_id), or list recent runs. waiting=true lists only runs waiting for review.",
        "inputSchema": {"type": "object", "properties": {
            "run_id": {"type": "string"},
            "waiting": {"type": "boolean", "description": "Only runs waiting for an answer."},
            "limit": {"type": "integer", "default": 20}}},
    }));
    out.push(json!({
        "name": "resume",
        "description": "Answer a run that is waiting for review. approve keeps the version (and marks it chosen in the library); retry makes another version, using text as feedback; edit gives replacement text or prompt in text; stop ends the run. The answer is recorded as feedback on that asset version.",
        "inputSchema": {"type": "object", "required": ["run_id", "decision"], "properties": {
            "run_id": {"type": "string"},
            "decision": {"type": "string", "enum": crate::config::DECISIONS},
            "text": {"type": "string", "description": "Feedback (retry), the edited text (edit), or a note (approve, stop)."},
            "pick": {"type": "string", "description": "Which version to approve when there are several, e.g. v2 or <id>@v2."}}},
    }));
    out.push(json!({
        "name": "rerun",
        "description": "Run a failed run's failed step again, e.g. after a network error or once its cause is fixed. The run carries on from there.",
        "inputSchema": {"type": "object", "required": ["run_id"], "properties": {"run_id": {"type": "string"}}},
    }));
    out.push(json!({
        "name": "deliver",
        "description": "Copy a chosen library asset (id, or id@vN) into a delivery target such as a game's folder. A separate, deliberate step; generating never delivers.",
        "inputSchema": {"type": "object", "required": ["asset", "target"], "properties": {
            "asset": {"type": "string"},
            "target": {"type": "string", "enum": env.deliver.keys().collect::<Vec<_>>()},
            "name": {"type": "string", "description": "File name to use there, without extension. Defaults to the asset id."}}},
    }));
    out.push(json!({
        "name": "batch",
        "description": "Run a prep list: one item per line as '<agent>: key=value | key=value', or '<agent>: free description' to have a model fill in the inputs. Each item runs until done or waiting for review.",
        "inputSchema": {"type": "object", "required": ["list"], "properties": {"list": {"type": "string"}}},
    }));
    out.push(json!({
        "name": "agents",
        "description": "List the agents, their versions and changelogs, and draw one as a Mermaid diagram (give name).",
        "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}},
    }));
    Ok(out)
}

pub fn call(env: &Environment, name: &str, args: &Value) -> Result<Value> {
    let eng = Engine::new(env);
    let s = |k: &str| args[k].as_str().map(String::from);
    match name {
        "status" => match s("run_id") {
            Some(id) => eng.status(&id),
            None => Ok(json!({"runs": eng.list(args["limit"].as_u64().unwrap_or(20) as usize, args["waiting"].as_bool().unwrap_or(false))?})),
        },
        "resume" => eng.resume(
            &s("run_id").unwrap_or_default(),
            Answer { decision: s("decision").unwrap_or_default(), text: s("text"), pick: s("pick"), by: env.asked_by.clone() },
        ),
        "rerun" => eng.rerun(&s("run_id").unwrap_or_default()),
        "deliver" => crate::deliver::deliver(&eng, &s("asset").unwrap_or_default(), &s("target").unwrap_or_default(), s("name").as_deref()),
        "batch" => crate::batch::run(&eng, &s("list").unwrap_or_default()),
        "agents" => agents(env, s("name").as_deref()),
        agent => {
            let inputs = args.as_object().cloned().unwrap_or_default();
            eng.start(agent, &inputs, None)
        }
    }
}

pub fn agents(env: &Environment, name: Option<&str>) -> Result<Value> {
    let all = crate::config::load_lenient(&env.agents_dir)?.0;
    if let Some(n) = name {
        let (path, a) = all.iter().find(|(_, a)| a.name == n).ok_or_else(|| anyhow::anyhow!("no agent '{n}'"))?;
        return Ok(json!({"name": a.name, "version": a.version, "file": path.display().to_string(),
            "description": a.description, "changelog": a.changelog, "inputs": a.input_schema(), "mermaid": a.mermaid()}));
    }
    Ok(json!({"agents": all.iter().map(|(p, a)| json!({"name": a.name, "version": a.version, "description": a.description,
        "file": p.display().to_string(), "latest_change": a.changelog.last()})).collect::<Vec<_>>()}))
}

/// Handle one JSON-RPC message. Returns None for notifications.
pub fn handle(env: &Environment, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg["method"].as_str().unwrap_or("");
    let id = id?; // notifications get no reply
    let result: Result<Value, (i64, String)> = match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOLS[1]);
            let v = if PROTOCOLS.contains(&asked) { asked } else { PROTOCOLS[1] };
            Ok(json!({
                "protocolVersion": v,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": crate::library::TOOL_NAME, "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Agents defined in config files. Each agent tool runs one agent; runs that make assets usually pause for review and return a run_id, the files and how to answer. Answer with resume. Assets go into the library; copy chosen ones into a project only with deliver.",
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => tools(env).map(|t| json!({"tools": t})).map_err(|e| (-32603, format!("{e:#}"))),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"]["arguments"].clone();
            let args = if args.is_null() { json!({}) } else { args };
            Ok(match call(env, name, &args) {
                Ok(v) => json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&v).unwrap()}], "structuredContent": v, "isError": false}),
                Err(e) => json!({"content": [{"type": "text", "text": env.scrub(&format!("{e:#}"))}], "isError": true}),
            })
        }
        "resources/list" => Ok(json!({"resources": []})),
        "prompts/list" => Ok(json!({"prompts": []})),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, m)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}),
    })
}

pub fn stdio(env: &Environment) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => {
                let r: Vec<Value> = batch.iter().filter_map(|m| handle(env, m)).collect();
                if r.is_empty() { None } else { Some(Value::Array(r)) }
            }
            Ok(m) => handle(env, &m),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})),
        };
        if let Some(r) = reply {
            writeln!(stdout, "{}", serde_json::to_string(&r)?)?;
            stdout.flush()?;
        }
    }
    Ok(())
}
