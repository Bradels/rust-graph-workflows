//! The kinds of piece: model, agent, generator, script (approval is handled by the engine).

use crate::config::{AgentPiece, AssetSpec, CallPiece, FilePiece, GeneratorPiece, MapPiece, ModelPiece, Piece, PieceKind, ScriptPiece};
use crate::engine::{Engine, Parent, State, StepOut};
use crate::library::{Asset, NewVersion, Written};
use crate::providers::{self, cost, eleven, freesound};
use crate::util::{sha256_hex, truncate};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};

pub fn run(eng: &Engine, st: &State, piece: &Piece, ctx: &Value) -> Result<StepOut> {
    match &piece.kind {
        PieceKind::Model(m) => model(eng, m, ctx),
        PieceKind::Generator(g) => generator(eng, st, g, ctx),
        PieceKind::Script(s) => script(eng, s, ctx),
        PieceKind::Approval(_) => unreachable!("approvals are handled by the engine"),
        PieceKind::Agent(a) => agent(eng, a, ctx),
        PieceKind::Call(c) => call(eng, st, &piece.id, c, ctx),
        PieceKind::Map(m) => map(eng, st, &piece.id, m, ctx),
        PieceKind::File(f) => file(eng, f, ctx),
    }
}

// ---------------------------------------------------------------- model

fn model(eng: &Engine, m: &ModelPiece, ctx: &Value) -> Result<StepOut> {
    let system = match &m.system {
        Some(s) => Some(eng.tpl.render(s, ctx)?),
        None => None,
    };
    let prompt = eng.tpl.render(&m.prompt, ctx)?;
    let schema = match &m.schema {
        Some(s) => Some(eng.tpl.render_value(s, ctx)?),
        None => None,
    };
    let max = m.max_tokens.unwrap_or(4000);
    // The model and effort may come from the run's inputs.
    let model_id = eng.tpl.render(&m.model, ctx)?;
    let effort = match &m.effort {
        Some(e) => Some(eng.tpl.render(e, ctx)?).filter(|e| !e.trim().is_empty()),
        None => None,
    };
    let req = providers::TextRequest {
        model: &model_id,
        system: system.as_deref(),
        prompt: &prompt,
        max_tokens: max,
        effort: effort.as_deref(),
        schema: schema.as_ref(),
        cache: m.cache,
        timeout_secs: m.timeout_secs.unwrap_or(600),
    };
    let reply = providers::text(eng.env, &m.provider, &req)?;
    let mut output = json!({"text": reply.text.trim(), "model": reply.model});
    if m.json || schema.is_some() {
        let parsed = match reply.structured.clone() {
            Some(v) => Ok(v),
            None => parse_json_reply(&reply.text),
        };
        match parsed {
            Ok(v) => output["json"] = v,
            Err(e) if m.on_bad_json == "null" => {
                output["json"] = Value::Null;
                output["json_error"] = json!(format!("{e:#}"));
            }
            Err(e) => {
                return Err(providers::SpentError {
                    cost: reply.cost.clone(),
                    message: format!("the model was asked for JSON but replied: {} ({e:#})", truncate(&reply.text, 400)),
                }
                .into());
            }
        }
    }
    let hashed = format!("{}\n---\n{}", system.clone().unwrap_or_default(), prompt);
    Ok(StepOut {
        output,
        resolved: json!({"provider": m.provider, "model": model_id, "system": system, "prompt": prompt, "schema": schema, "max_tokens": max, "effort": effort, "usage": reply.usage}),
        prompt_sha256: Some(sha256_hex(hashed.as_bytes())),
        model: Some(reply.model),
        cost: reply.cost,
        assets: vec![],
    })
}

// ---------------------------------------------------------------- call and map
//
// A run of another agent, started from this one. Each child is a run of its own, with its own
// record, that names this run as its parent. Children share this run's budget, so a map cannot
// spend past it; each child's cost is counted as it runs.

/// What a child run hands back to its parent.
fn child_result(r: &Result<Value>) -> Value {
    match r {
        Ok(s) => json!({"run_id": s["run_id"], "status": s["status"], "error": s["error"], "cost": s["cost"]["usd"], "outputs": s["outputs"]}),
        Err(e) => json!({"run_id": null, "status": "not started", "error": format!("{e:#}"), "cost": 0.0, "outputs": null}),
    }
}

fn call(eng: &Engine, st: &State, piece_id: &str, c: &CallPiece, ctx: &Value) -> Result<StepOut> {
    let inputs = match eng.tpl.render_value(&Value::Object(c.inputs.clone()), ctx)? {
        Value::Object(m) => m,
        _ => unreachable!(),
    };
    let parent = Parent { run_id: st.run_id.clone(), piece: piece_id.to_string(), index: 0, budget: st.budget.clone(), depth: st.depth };
    let r = child_result(&eng.start_child(&c.agent, &inputs, &parent));
    if r["status"] != "done" {
        bail!("{} run {} {}: {}", c.agent, r["run_id"].as_str().unwrap_or("-"), r["status"].as_str().unwrap_or(""), r["error"].as_str().unwrap_or(""));
    }
    let usd = r["cost"].as_f64();
    Ok(StepOut {
        output: json!({"run_id": r["run_id"], "outputs": r["outputs"]}),
        resolved: json!({"agent": c.agent, "inputs": inputs}),
        prompt_sha256: None,
        model: None,
        cost: cost(usd, None, "none", false),
        assets: vec![],
    })
}

fn map(eng: &Engine, st: &State, piece_id: &str, m: &MapPiece, ctx: &Value) -> Result<StepOut> {
    let list = match eng.tpl.eval(&m.over, ctx)? {
        Value::Array(a) => a,
        Value::Null => bail!("'{}' is empty (null); a map needs a list", m.over),
        other => bail!("'{}' is not a list: {}", m.over, truncate(&other.to_string(), 200)),
    };
    // Every child's inputs, made before any runs, so a bad template stops the piece at once.
    let mut all_inputs = vec![];
    for (i, item) in list.iter().enumerate() {
        let mut c = ctx.clone();
        c["item"] = item.clone();
        c["index"] = json!(i);
        match eng.tpl.render_value(&Value::Object(m.inputs.clone()), &c)? {
            Value::Object(o) => all_inputs.push(o),
            _ => unreachable!(),
        }
    }
    let n = all_inputs.len();
    let workers = m.concurrency.unwrap_or(4).clamp(1, n.max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let results: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(vec![Value::Null; n]);
    let started = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let child_eng = Engine::new(eng.env);
                loop {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if i >= n {
                        break;
                    }
                    let parent = Parent { run_id: st.run_id.clone(), piece: piece_id.to_string(), index: i, budget: st.budget.clone(), depth: st.depth };
                    let r = child_result(&child_eng.start_child(&m.agent, &all_inputs[i], &parent));
                    if r["status"] != "done" && m.on_error == "fail" {
                        stop.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    // Once the shared budget is spent, start no more children.
                    if st.budget.reached().is_some() {
                        stop.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    results.lock().unwrap()[i] = r;
                }
            });
        }
    });
    let results = results.into_inner().unwrap();
    let done = results.iter().filter(|r| r["status"] == "done").count();
    let not_run = results.iter().filter(|r| r.is_null()).count();
    let usd: f64 = results.iter().filter_map(|r| r["cost"].as_f64()).sum();
    if m.on_error == "fail" && done < n {
        let first = results.iter().find(|r| !r.is_null() && r["status"] != "done").cloned().unwrap_or(Value::Null);
        bail!("{} of {n} runs of {} did not finish; the first: {} {}", n - done, m.agent, first["status"], first["error"]);
    }
    let output = json!({
        "count": n,
        "done": done,
        "failed": n - done - not_run,
        "not_run": not_run,
        "stopped_by_budget": not_run > 0 && st.budget.reached().is_some(),
        "seconds": started.elapsed().as_secs_f64(),
        "outputs": results.iter().map(|r| if r["status"] == "done" { r["outputs"].clone() } else { Value::Null }).collect::<Vec<_>>(),
        "runs": results.iter().map(|r| json!({"run_id": r["run_id"], "status": if r.is_null() { json!("not run") } else { r["status"].clone() }, "error": r["error"], "cost": r["cost"]})).collect::<Vec<_>>(),
    });
    Ok(StepOut {
        output,
        resolved: json!({"agent": m.agent, "over": m.over, "items": n, "concurrency": workers, "inputs": all_inputs}),
        prompt_sha256: None,
        model: None,
        cost: cost(Some(usd), None, "none", false),
        assets: vec![],
    })
}

// ---------------------------------------------------------------- file

fn file(eng: &Engine, f: &FilePiece, ctx: &Value) -> Result<StepOut> {
    let path = eng.env.path(&eng.tpl.render(&f.path, ctx)?);
    let resolved = json!({"action": f.action, "path": path.display().to_string(), "format": f.format});
    let none = || cost(Some(0.0), None, "none", false);
    if f.action == "read" {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && f.missing == "null" => None,
            Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
        };
        let output = match (&text, f.format.as_str()) {
            (None, _) => json!({"exists": false, "text": null, "json": null}),
            (Some(t), "text") => json!({"exists": true, "text": t, "sha256": sha256_hex(t.as_bytes())}),
            (Some(t), "json") => json!({"exists": true, "json": serde_json::from_str::<Value>(t).with_context(|| format!("{} is not JSON", path.display()))?, "sha256": sha256_hex(t.as_bytes())}),
            (Some(t), _) => {
                let rows: Vec<Value> = t.lines().filter(|l| !l.trim().is_empty()).map(serde_json::from_str).collect::<std::result::Result<_, _>>()
                    .with_context(|| format!("{} is not JSON lines", path.display()))?;
                json!({"exists": true, "json": rows, "count": rows.len(), "sha256": sha256_hex(t.as_bytes())})
            }
        };
        return Ok(StepOut { output, resolved, prompt_sha256: None, model: None, cost: none(), assets: vec![] });
    }
    let content = f.content.as_ref().context("no content")?;
    let text = match f.format.as_str() {
        "text" => match eng.tpl.render_value(content, ctx)? {
            Value::String(s) => s,
            other => serde_json::to_string_pretty(&other)?,
        },
        "json" => serde_json::to_string_pretty(&eng.tpl.render_value(content, ctx)?)? + "\n",
        _ => match eng.tpl.render_value(content, ctx)? {
            Value::Array(rows) => rows.iter().map(|r| serde_json::to_string(r).map(|s| s + "\n")).collect::<std::result::Result<String, _>>()?,
            one => serde_json::to_string(&one)? + "\n",
        },
    };
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    if f.action == "append" {
        use std::io::Write;
        let mut fh = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        fh.write_all(text.as_bytes())?;
    } else {
        // Write beside it and rename, so a reader never sees half a file.
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(StepOut {
        output: json!({"path": path.display().to_string(), "bytes": text.len(), "sha256": sha256_hex(text.as_bytes())}),
        resolved,
        prompt_sha256: None,
        model: None,
        cost: none(),
        assets: vec![],
    })
}

// ---------------------------------------------------------------- agent
//
// A model that uses tools in a loop. The tools live in an MCP server reached over HTTP, so the app
// that owns the state (a game, a library) defines what the agent may do, and the Crew runs the loop,
// keeps the record and counts the cost.

struct Mcp {
    url: String,
    token: Option<String>,
    session: Option<String>,
    next_id: u64,
}

impl Mcp {
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let body = json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        let mut req = providers::client(120)
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(s) = &self.session {
            req = req.header("mcp-session-id", s);
        }
        let resp = req.send().with_context(|| format!("calling the tool server for {method}"))?;
        if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            self.session = Some(s.to_string());
        }
        let status = resp.status();
        let is_sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.starts_with("text/event-stream"));
        let text = resp.text()?;
        if !status.is_success() {
            bail!("tool server {method} -> HTTP {}: {}", status.as_u16(), truncate(&text, 400));
        }
        // A streamable-HTTP server may answer as one SSE event; take the last data line that parses.
        let j: Value = if is_sse {
            text.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
                .last()
                .context("the tool server sent no data")?
        } else {
            serde_json::from_str(&text).with_context(|| format!("tool server {method}: not JSON"))?
        };
        if !j["error"].is_null() {
            bail!("tool server {method}: {}", j["error"]["message"].as_str().unwrap_or("error"));
        }
        Ok(j["result"].clone())
    }
}

fn agent(eng: &Engine, a: &AgentPiece, ctx: &Value) -> Result<StepOut> {
    let system = match &a.system {
        Some(s) => Some(eng.tpl.render(s, ctx)?),
        None => None,
    };
    let prompt = eng.tpl.render(&a.prompt, ctx)?;
    let url = eng.tpl.render(&a.tools.mcp, ctx)?;
    let token = match &a.tools.token {
        Some(t) => Some(eng.tpl.render(t, ctx)?).filter(|t| !t.is_empty()),
        None => None,
    };
    let max = a.max_tokens.unwrap_or(8000);
    let max_turns = a.max_turns.unwrap_or(12);
    let started = Instant::now();

    let mut mcp = Mcp { url: url.clone(), token, session: None, next_id: 0 };
    mcp.call("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "rust-graph-workflows", "version": env!("CARGO_PKG_VERSION")}}))?;
    let listed = mcp.call("tools/list", json!({}))?;
    let mut tools: Vec<Value> = listed["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| a.tools.allow.is_empty() || a.tools.allow.iter().any(|n| t["name"] == n.as_str()))
        .map(|t| json!({"name": t["name"], "description": t["description"], "input_schema": t["inputSchema"]}))
        .collect();
    if tools.is_empty() {
        bail!("the tool server at {url} offered no tools");
    }
    // The tools and the system prompt are the same every turn: cache them.
    if let Some(last) = tools.last_mut() {
        last["cache_control"] = json!({"type": "ephemeral"});
    }

    let mut messages = vec![json!({"role": "user", "content": prompt})];
    let mut calls: Vec<Value> = vec![];
    let mut usd = 0.0;
    let mut usd_known = true;
    let mut tokens = 0.0;
    let mut served: String;
    let mut text = String::new();
    let mut turns = 0;
    loop {
        if turns >= max_turns {
            bail!("the agent used all {max_turns} turns without finishing (max_turns); {} tool calls made", calls.len());
        }
        turns += 1;
        let mut body = json!({"model": a.model, "max_tokens": max, "tools": tools, "messages": messages});
        if let Some(s) = &system {
            body["system"] = json!([{"type": "text", "text": s, "cache_control": {"type": "ephemeral"}}]);
        }
        if let Some(e) = &a.effort {
            body["output_config"] = json!({"effort": e});
        }
        let (j, c) = providers::anthropic_messages(eng.env, &a.model, body)?;
        served = j["model"].as_str().unwrap_or(&a.model).to_string();
        match c["usd"].as_f64() {
            Some(u) => usd += u,
            None => usd_known = false,
        }
        tokens += c["units"].as_f64().unwrap_or(0.0);
        let content = j["content"].clone();
        // The assistant turn goes back unchanged, thinking blocks included.
        messages.push(json!({"role": "assistant", "content": content}));
        let said: String = content.as_array().into_iter().flatten().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("");
        if !said.trim().is_empty() {
            text = said.trim().to_string();
        }
        match j["stop_reason"].as_str().unwrap_or("") {
            "tool_use" => {}
            "pause_turn" => continue,
            "max_tokens" => bail!("a model turn was cut off at max_tokens ({max}); raise max_tokens on this piece"),
            "refusal" => bail!("the model declined: {}", j["stop_details"]),
            _ => break,
        }
        let mut results = vec![];
        for b in content.as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            let name = b["name"].as_str().unwrap_or("");
            let input = b["input"].clone();
            let (out, is_error) = match mcp.call("tools/call", json!({"name": name, "arguments": input})) {
                Ok(r) => {
                    let t: String = r["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
                    (t, r["isError"].as_bool().unwrap_or(false))
                }
                Err(e) => (format!("{e:#}"), true),
            };
            calls.push(json!({"tool": name, "input": input, "result": truncate(&out, 2000), "error": is_error}));
            results.push(json!({"type": "tool_result", "tool_use_id": b["id"], "content": out, "is_error": is_error}));
        }
        messages.push(json!({"role": "user", "content": results}));
    }

    let hashed = format!("{}\n---\n{}", system.clone().unwrap_or_default(), prompt);
    Ok(StepOut {
        output: json!({"text": text, "model": served, "calls": calls, "turns": turns, "seconds": started.elapsed().as_secs_f64()}),
        resolved: json!({"provider": a.provider, "model": a.model, "system": system, "prompt": prompt, "max_tokens": max, "effort": a.effort, "tools_from": url, "tools": tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>()}),
        prompt_sha256: Some(sha256_hex(hashed.as_bytes())),
        model: Some(served),
        cost: cost(usd_known.then_some(usd), Some(tokens), "tokens", true),
        assets: vec![],
    })
}

pub fn parse_json_reply(text: &str) -> Result<Value> {
    let t = text.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    if let Ok(v) = serde_json::from_str(t) {
        return Ok(v);
    }
    let start = t.find(['{', '[']).context("no JSON in the reply")?;
    let end = t.rfind(['}', ']']).context("no JSON in the reply")?;
    Ok(serde_json::from_str(&t[start..=end])?)
}

// ---------------------------------------------------------------- script

fn script(eng: &Engine, s: &ScriptPiece, ctx: &Value) -> Result<StepOut> {
    let args: Vec<String> = s.command.iter().map(|a| eng.tpl.render(a, ctx)).collect::<Result<_>>()?;
    let cwd = match &s.cwd {
        Some(c) => Some(eng.tpl.render(c, ctx)?),
        None => None,
    };
    let stdin = match &s.stdin {
        Some(v) => Some(match eng.tpl.render_value(v, ctx)? {
            Value::String(t) => t,
            other => serde_json::to_string(&other)?,
        }),
        None => None,
    };
    let mut cmd = std::process::Command::new(&args[0]);
    cmd.args(&args[1..]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    cmd.stdin(if stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() });
    cmd.current_dir(cwd.as_deref().map(|c| eng.env.path(c)).unwrap_or_else(|| eng.env.dir.clone()));
    let mut child = cmd.spawn().with_context(|| format!("starting {}", args[0]))?;
    let writer = match (stdin.clone(), child.stdin.take()) {
        (Some(t), Some(mut pipe)) => Some(std::thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(t.as_bytes());
        })),
        _ => None,
    };
    let timeout = Duration::from_secs(s.timeout_secs.unwrap_or(300));
    let (code, stdout, stderr) = crate::util::wait_with_timeout(child, timeout).with_context(|| args[0].clone())?;
    if let Some(w) = writer {
        let _ = w.join();
    }
    if s.fail_on_error && code != Some(0) {
        bail!("{} exited with {:?}: {}", args[0], code, truncate(stderr.trim(), 800));
    }
    let mut output = json!({"stderr": truncate(stderr.trim(), 4000), "code": code});
    if s.json {
        output["json"] = parse_json_reply(&stdout).with_context(|| format!("{} was to print JSON but printed: {}", args[0], truncate(stdout.trim(), 400)))?;
        output["stdout"] = json!(truncate(stdout.trim(), s.max_output.unwrap_or(2000)));
    } else {
        output["stdout"] = json!(truncate(stdout.trim(), s.max_output.unwrap_or(20000)));
    }
    Ok(StepOut {
        output,
        resolved: json!({"command": args, "cwd": cwd, "stdin": stdin}),
        prompt_sha256: None,
        model: None,
        cost: json!({"usd": 0.0, "unit": "none"}),
        assets: vec![],
    })
}

// ---------------------------------------------------------------- generators

pub const GENERATORS: &[(&str, &str)] = &[
    ("elevenlabs.tts", "Text to speech. params: text, voice (a voice asset id@vN or an ElevenLabs voice id), model (eleven_v4), voice_settings, seed, output_format. Audio tags like [whispering] work on eleven_v4 and eleven_v3."),
    ("elevenlabs.voice_design", "Design a voice from a description; writes each preview as a version. params: description, text (100-1000 chars, optional), model (eleven_ttv_v3), seed, guidance_scale, loudness."),
    ("elevenlabs.voice_save", "Save a chosen design preview as a permanent voice; writes a new version holding the voice id. params: from (id@vN of the preview), name. asset is optional (taken from the preview's record)."),
    ("elevenlabs.sfx", "Sound effect. params: text, seconds (0.5-30, optional), loop (bool), prompt_influence (0-1), model (eleven_text_to_sound_v2)."),
    ("elevenlabs.music", "Music. params: prompt, seconds (3-300), instrumental (default true), model (music_v2_5)."),
    ("freesound.search", "Search Freesound (CC0 and CC BY only). params: query, max_seconds, count. Writes nothing; output.candidates."),
    ("freesound.fetch", "Save a Freesound clip (its HQ preview) into the library as sourced, with its licence and credit. params: sound (Freesound id)."),
    ("image", "Image. params: prompt, provider (openrouter or openai), model, size and quality (openai), aspect_ratio (openrouter)."),
];

struct Gen<'a> {
    eng: &'a Engine<'a>,
    st: &'a State,
    params: Map<String, Value>,
    spec: Option<AssetSpec>,
}

impl<'a> Gen<'a> {
    fn str(&self, k: &str) -> Option<String> {
        match self.params.get(k) {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    }
    fn need(&self, k: &str) -> Result<String> {
        self.str(k).with_context(|| format!("param '{k}' is required"))
    }
    fn num(&self, k: &str) -> Option<f64> {
        match self.params.get(k) {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn flag(&self, k: &str, default: bool) -> bool {
        match self.params.get(k) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => matches!(s.trim(), "true" | "yes" | "1"),
            _ => default,
        }
    }

    fn asset(&self, made_by: &str, provider: &str) -> Result<Asset> {
        let s = self.spec.as_ref().context("this generator needs an [pieces.asset] table (id, name, what, kind, project)")?;
        let mut tags = vec![format!("kind:{}", s.kind), format!("project:{}", s.project)];
        if let Some(u) = s.use_.as_ref().filter(|u| !u.is_empty()) {
            tags.push(format!("use:{u}"));
        }
        if let Some(x) = s.style.as_ref().filter(|u| !u.is_empty()) {
            tags.push(format!("style:{x}"));
        }
        tags.push(format!("engine:{}", s.engine.clone().filter(|e| !e.is_empty()).unwrap_or_else(|| "any".into())));
        tags.extend(s.tags.iter().cloned());
        Ok(Asset {
            id: s.id.trim().to_string(),
            name: s.name.trim().to_string(),
            what: s.what.trim().to_string(),
            tags,
            made_by: format!("{made_by}, through {} agent {}", crate::library::TOOL_NAME, self.st.agent.name),
            terms: self.eng.env.terms.get(provider).cloned(),
            credit: None,
            file_stem: s.file.clone().filter(|f| !f.is_empty()).unwrap_or_else(|| s.id.trim().to_string()),
            asked_by: self.eng.env.asked_by.clone(),
        })
    }

    fn base_fields(&self, provider: &str, model: &str, request: Value, inputs: Vec<String>, cost: Value) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("provider".into(), json!(provider));
        m.insert("model".into(), json!(model));
        m.insert("request".into(), request);
        m.insert("inputs".into(), json!(inputs));
        m.insert("cost".into(), cost);
        m.insert("run".into(), json!(self.st.run_id));
        m.insert("agent".into(), json!(format!("{}@{}", self.st.agent.name, self.st.agent.version)));
        m
    }
}

fn written_output(w: &[Written], extra: Value) -> Value {
    let last = w.last();
    let mut o = json!({
        "asset": last.map(|x| x.reference()),
        "asset_id": last.map(|x| x.id.clone()),
        "version": last.map(|x| x.v),
        "file": last.map(|x| x.path.display().to_string()),
        "sha256": last.map(|x| x.sha256.clone()),
        "bytes": last.map(|x| x.bytes),
        "assets": w.iter().map(|x| x.reference()).collect::<Vec<_>>(),
        "files": w.iter().map(|x| x.path.display().to_string()).collect::<Vec<_>>(),
    });
    if let (Some(o), Some(e)) = (o.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            o.insert(k.clone(), v.clone());
        }
    }
    o
}

fn generator(eng: &Engine, st: &State, g: &GeneratorPiece, ctx: &Value) -> Result<StepOut> {
    let params = match eng.tpl.render_value(&Value::Object(g.params.clone()), ctx)? {
        Value::Object(m) => m,
        _ => unreachable!(),
    };
    let spec = match &g.asset {
        Some(a) => {
            let v = eng.tpl.render_value(&serde_json::to_value(a)?, ctx)?;
            Some(serde_json::from_value::<AssetSpec>(v).context("asset after templating")?)
        }
        None => None,
    };
    let gn = Gen { eng, st, params, spec };
    let mut out = match g.generator.as_str() {
        "elevenlabs.tts" => tts(&gn)?,
        "elevenlabs.voice_design" => voice_design(&gn)?,
        "elevenlabs.voice_save" => voice_save(&gn)?,
        "elevenlabs.sfx" => sfx(&gn)?,
        "elevenlabs.music" => music(&gn)?,
        "freesound.search" => fs_search(&gn)?,
        "freesound.fetch" => fs_fetch(&gn)?,
        "image" => image(&gn)?,
        other => bail!("unknown generator '{other}'. Known: {}", GENERATORS.iter().map(|g| g.0).collect::<Vec<_>>().join(", ")),
    };
    if !out.assets.is_empty() {
        let ids: Vec<String> = out.assets.iter().filter_map(|r| r.split('@').next().map(String::from)).collect();
        out.output["library_check"] = eng.lib.check(&ids).unwrap_or_else(|e| json!(format!("check failed to run: {e:#}")));
    }
    Ok(out)
}

fn main_text_hash(v: &Value) -> Option<String> {
    for k in ["text", "prompt", "voice_description", "query"] {
        if let Some(s) = v[k].as_str() {
            return Some(sha256_hex(s.as_bytes()));
        }
    }
    None
}

/// A voice given as a library asset (`id@vN` or an id with a chosen version) or a raw voice id.
fn resolve_voice(g: &Gen, voice: &str) -> Result<(String, Option<String>, Vec<String>)> {
    let (id, v) = crate::library::parse_ref(voice)?;
    if v.is_some() || g.eng.lib.read(&id)?.is_some() {
        let (ver, _, n) = g.eng.lib.version(voice)?;
        let vid = ver["request"]["voice_id"].as_str().with_context(|| {
            format!("{id}@v{n} holds no saved voice_id (a design preview?). Save the chosen preview with elevenlabs.voice_save first")
        })?;
        let name = ver["request"]["voice_name"].as_str().map(String::from);
        return Ok((vid.to_string(), name, vec![format!("{id}@v{n}")]));
    }
    Ok((voice.to_string(), None, vec![]))
}

fn tts(g: &Gen) -> Result<StepOut> {
    let text = g.need("text")?;
    let (voice_id, voice_name, inputs) = resolve_voice(g, &g.need("voice")?)?;
    let model = g.str("model").unwrap_or_else(|| "eleven_v4".into());
    let format = g.str("output_format").unwrap_or_else(|| "mp3_44100_128".into());
    let mut body = json!({"text": text, "model_id": model});
    for k in ["voice_settings", "seed", "language_code", "previous_text", "next_text"] {
        if let Some(v) = g.params.get(k).filter(|v| !v.is_null()) {
            body[k] = v.clone();
        }
    }
    let before = eleven::guard(g.eng.env)?;
    let (audio, cc) = eleven::tts(g.eng.env, &voice_id, &body, &format)?;
    let c = eleven::record(g.eng.env, "text-to-speech", cc, before, &g.st.run_id);
    let mut request = body.clone();
    request["voice_id"] = json!(voice_id);
    if let Some(n) = &voice_name {
        request["voice_name"] = json!(n);
    }
    request["output_format"] = json!(format);
    let asset = g.asset("ElevenLabs text to speech", "elevenlabs")?;
    let w = g.eng.lib.add_version(&asset, NewVersion {
        ext: "mp3", bytes: &audio, mime: "audio/mpeg", source: "ai-generated", license: "provider-terms",
        fields: g.base_fields("elevenlabs", &model, request.clone(), inputs, c.clone()),
    })?;
    Ok(StepOut {
        output: written_output(&[w.clone()], json!({"voice_id": voice_id, "text": request["text"]})),
        prompt_sha256: main_text_hash(&request),
        resolved: request,
        model: Some(model),
        cost: c,
        assets: vec![w.reference()],
    })
}

fn voice_design(g: &Gen) -> Result<StepOut> {
    let description = g.need("description")?;
    let model = g.str("model").unwrap_or_else(|| "eleven_ttv_v3".into());
    let format = g.str("output_format").unwrap_or_else(|| "mp3_44100_128".into());
    let mut body = json!({"voice_description": description, "model_id": model});
    match g.str("text") {
        Some(t) => {
            let n = t.chars().count();
            if !(100..=1000).contains(&n) {
                bail!("voice design text must be 100 to 1000 characters (it is {n}); leave it out to let ElevenLabs write one");
            }
            body["text"] = json!(t);
        }
        None => body["auto_generate_text"] = json!(true),
    }
    for k in ["seed", "guidance_scale", "loudness", "should_enhance"] {
        if let Some(v) = g.params.get(k).filter(|v| !v.is_null()) {
            body[k] = v.clone();
        }
    }
    let before = eleven::guard(g.eng.env)?;
    let (resp, cc) = eleven::design(g.eng.env, &body, &format)?;
    let c = eleven::record(g.eng.env, "voice-design", cc, before, &g.st.run_id);
    let previews = resp["previews"].as_array().cloned().unwrap_or_default();
    if previews.is_empty() {
        bail!("ElevenLabs voice design returned no previews");
    }
    let asset = g.asset("ElevenLabs voice design", "elevenlabs")?;
    let mut written = vec![];
    let n = previews.len();
    for (i, p) in previews.iter().enumerate() {
        let audio = base64::engine::general_purpose::STANDARD.decode(p["audio_base_64"].as_str().unwrap_or(""))?;
        let mut request = body.clone();
        request["text"] = resp["text"].clone();
        request["generated_voice_id"] = p["generated_voice_id"].clone();
        request["preview"] = json!(format!("{} of {}", i + 1, n));
        request["output_format"] = json!(format);
        // The call's cost goes on the first preview only, so it is counted once.
        let vc = if i == 0 { c.clone() } else { cost(None, Some(0.0), "elevenlabs-characters", false) };
        let mut fields = g.base_fields("elevenlabs", &model, request, vec![], vc);
        fields.insert("duration_secs".into(), p["duration_secs"].clone());
        let w = g.eng.lib.add_version(&asset, NewVersion {
            ext: "mp3", bytes: &audio, mime: p["media_type"].as_str().unwrap_or("audio/mpeg"), source: "ai-generated",
            license: "provider-terms", fields,
        })?;
        written.push(w);
    }
    Ok(StepOut {
        output: written_output(&written, json!({"sample_text": resp["text"]})),
        prompt_sha256: Some(sha256_hex(description.as_bytes())),
        resolved: body,
        model: Some(model),
        cost: c,
        assets: written.iter().map(|w| w.reference()).collect(),
    })
}

fn voice_save(g: &Gen) -> Result<StepOut> {
    let from = g.need("from")?;
    let (ver, path, n) = g.eng.lib.version(&from)?;
    let (id, _) = crate::library::parse_ref(&from)?;
    let gen_id = ver["request"]["generated_voice_id"].as_str().context("that version is not a voice design preview")?;
    let description = g.str("description").or_else(|| ver["request"]["voice_description"].as_str().map(String::from)).unwrap_or_default();
    let rec = g.eng.lib.read(&id)?.context("no record")?;
    let name = g.str("name").unwrap_or_else(|| rec["name"].as_str().unwrap_or(&id).to_string());
    let body = json!({"voice_name": name, "voice_description": description, "generated_voice_id": gen_id});
    let saved = eleven::save_voice(g.eng.env, &body)?;
    let voice_id = saved["voice_id"].as_str().context("ElevenLabs returned no voice_id")?.to_string();
    let audio = std::fs::read(&path)?;
    let asset = match &g.spec {
        Some(_) => g.asset("ElevenLabs voice design", "elevenlabs")?,
        None => Asset {
            id: id.clone(),
            name: rec["name"].as_str().unwrap_or(&id).to_string(),
            what: rec["what"].as_str().unwrap_or("").to_string(),
            tags: rec["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str())
                .filter(|t| !t.starts_with("state:") && !t.starts_with("care:")).map(String::from).collect(),
            made_by: rec["origin"]["made_by"].as_str().unwrap_or("").to_string(),
            terms: None, credit: None,
            file_stem: std::path::Path::new(ver["file"].as_str().unwrap_or("voice.mp3")).file_stem().unwrap().to_string_lossy().to_string(),
            asked_by: g.eng.env.asked_by.clone(),
        },
    };
    let mut request = body.clone();
    request["voice_id"] = json!(voice_id);
    request["from_preview"] = json!(format!("{id}@v{n}"));
    let mut fields = g.base_fields("elevenlabs", ver["model"].as_str().unwrap_or("eleven_ttv_v3"), request.clone(), vec![format!("{id}@v{n}")], cost(Some(0.0), None, "none", false));
    fields.insert("from_feedback".into(), json!(format!("v{n:03}: chosen preview, saved as a voice")));
    let w = g.eng.lib.add_version(&asset, NewVersion {
        ext: path.extension().and_then(|e| e.to_str()).unwrap_or("mp3"),
        bytes: &audio, mime: ver["mime"].as_str().unwrap_or("audio/mpeg"), source: "ai-generated", license: "provider-terms",
        fields,
    })?;
    // The reviewer already picked this one; the saved voice becomes the chosen version.
    if g.flag("choose", true) {
        g.eng.lib.choose(&w.id, w.v)?;
    }
    Ok(StepOut {
        output: written_output(&[w.clone()], json!({"voice_id": voice_id, "voice": w.reference()})),
        prompt_sha256: None,
        resolved: request,
        model: None,
        cost: cost(Some(0.0), None, "none", false),
        assets: vec![w.reference()],
    })
}

fn sfx(g: &Gen) -> Result<StepOut> {
    let text = g.need("text")?;
    let model = g.str("model").unwrap_or_else(|| "eleven_text_to_sound_v2".into());
    let format = g.str("output_format").unwrap_or_else(|| "mp3_44100_128".into());
    let mut body = json!({"text": text, "model_id": model, "loop": g.flag("loop", false)});
    if let Some(s) = g.num("seconds") {
        body["duration_seconds"] = json!((s.clamp(0.5, 30.0) * 100.0).round() / 100.0);
    }
    if let Some(p) = g.num("prompt_influence") {
        body["prompt_influence"] = json!(p.clamp(0.0, 1.0));
    }
    let before = eleven::guard(g.eng.env)?;
    let (audio, cc) = eleven::sfx(g.eng.env, &body, &format)?;
    let c = eleven::record(g.eng.env, "sound-generation", cc, before, &g.st.run_id);
    let mut request = body.clone();
    request["output_format"] = json!(format);
    let asset = g.asset("ElevenLabs sound effects", "elevenlabs")?;
    let w = g.eng.lib.add_version(&asset, NewVersion {
        ext: "mp3", bytes: &audio, mime: "audio/mpeg", source: "ai-generated", license: "provider-terms",
        fields: g.base_fields("elevenlabs", &model, request.clone(), vec![], c.clone()),
    })?;
    Ok(StepOut {
        output: written_output(&[w.clone()], json!({"text": request["text"], "prompt": request["prompt"]})),
        prompt_sha256: main_text_hash(&request),
        resolved: request,
        model: Some(model),
        cost: c,
        assets: vec![w.reference()],
    })
}

fn music(g: &Gen) -> Result<StepOut> {
    let prompt = g.need("prompt")?;
    let model = g.str("model").unwrap_or_else(|| "music_v2_5".into());
    let format = g.str("output_format").unwrap_or_else(|| "mp3_44100_128".into());
    let secs = g.num("seconds").unwrap_or(60.0).clamp(3.0, 300.0);
    let body = json!({
        "prompt": prompt, "model_id": model,
        "music_length_ms": (secs * 1000.0) as u64,
        "force_instrumental": g.flag("instrumental", true),
    });
    let before = eleven::guard(g.eng.env)?;
    let (audio, cc) = eleven::music(g.eng.env, &body, &format)?;
    let c = eleven::record(g.eng.env, "music", cc, before, &g.st.run_id);
    let mut request = body.clone();
    request["output_format"] = json!(format);
    let asset = g.asset("ElevenLabs music", "elevenlabs")?;
    let w = g.eng.lib.add_version(&asset, NewVersion {
        ext: "mp3", bytes: &audio, mime: "audio/mpeg", source: "ai-generated", license: "provider-terms",
        fields: g.base_fields("elevenlabs", &model, request.clone(), vec![], c.clone()),
    })?;
    Ok(StepOut {
        output: written_output(&[w.clone()], json!({"text": request["text"], "prompt": request["prompt"]})),
        prompt_sha256: main_text_hash(&request),
        resolved: request,
        model: Some(model),
        cost: c,
        assets: vec![w.reference()],
    })
}

fn fs_search(g: &Gen) -> Result<StepOut> {
    // One query, or several tried in order (specific to broad) until enough are found.
    let queries: Vec<String> = match g.params.get("query") {
        Some(Value::Array(a)) => a.iter().filter_map(|q| q.as_str().map(String::from)).filter(|q| !q.trim().is_empty()).collect(),
        _ => vec![g.need("query")?],
    };
    if queries.is_empty() {
        bail!("param 'query' is empty");
    }
    let count = g.num("count").unwrap_or(8.0) as u32;
    let max = g.num("max_seconds");
    let mut results: Vec<Value> = vec![];
    let mut tried = vec![];
    for q in &queries {
        tried.push(q.clone());
        for r in freesound::search(g.eng.env, q, max, count)? {
            if !results.iter().any(|x| x["id"] == r["id"]) {
                results.push(r);
            }
        }
        if results.len() >= count as usize {
            break;
        }
    }
    results.truncate(count as usize);
    let query = tried.join(" / ");
    let candidates: Vec<Value> = results
        .iter()
        .map(|r| {
            let lic = r["license"].as_str().unwrap_or("");
            json!({
                "id": r["id"], "name": r["name"], "by": r["username"],
                "licence": freesound::licence(lic).map(|l| l.1).unwrap_or(lic),
                "seconds": r["duration"].as_f64().map(|d| (d * 10.0).round() / 10.0),
                "description": truncate(r["description"].as_str().unwrap_or("").trim(), 300),
                "tags": r["tags"].as_array().map(|t| t.iter().take(12).cloned().collect::<Vec<_>>()),
                "rating": r["avg_rating"], "downloads": r["num_downloads"], "url": r["url"],
                "preview": r["previews"]["preview-hq-mp3"],
            })
        })
        .collect();
    let request = json!({"query": query, "max_seconds": max, "count": count, "licences": ["CC0", "CC BY"]});
    Ok(StepOut {
        output: json!({"count": candidates.len(), "candidates": candidates}),
        prompt_sha256: main_text_hash(&request),
        resolved: request,
        model: None,
        cost: cost(Some(0.0), None, "none", false),
        assets: vec![],
    })
}

fn fs_fetch(g: &Gen) -> Result<StepOut> {
    let sound: u64 = g.need("sound")?.trim().parse().context("param 'sound' must be a Freesound id (a number)")?;
    let s = freesound::sound(g.eng.env, sound)?;
    let lic_url = s["license"].as_str().unwrap_or("");
    let (lic_tag, lic_words) = freesound::licence(lic_url)
        .with_context(|| format!("Freesound {sound} is under {lic_url}, which the library cannot record (CC0 or CC BY only)"))?;
    let preview = s["previews"]["preview-hq-mp3"].as_str().context("no HQ preview")?;
    let audio = freesound::download(preview)?;
    let credit = format!("\"{}\" by {} (freesound.org/s/{}), {}", s["name"].as_str().unwrap_or(""), s["username"].as_str().unwrap_or(""), sound, lic_words);
    let mut asset = g.asset("Freesound (sourced, not generated)", "freesound")?;
    asset.terms = None;
    if lic_tag == "cc-by" {
        asset.credit = Some(credit.clone());
    }
    let request = json!({
        "freesound_id": sound, "name": s["name"], "by": s["username"], "url": s["url"],
        "license_url": lic_url, "file": "preview-hq-mp3 (about 128 kbps; the original needs OAuth2)",
        "seconds": s["duration"],
    });
    let mut fields = g.base_fields("freesound", "none", request.clone(), vec![], cost(Some(0.0), None, "none", false));
    fields.insert("credit".into(), json!(credit));
    let w = g.eng.lib.add_version(&asset, NewVersion {
        ext: "mp3", bytes: &audio, mime: "audio/mpeg", source: "downloaded", license: lic_tag, fields,
    })?;
    Ok(StepOut {
        output: written_output(&[w.clone()], json!({"credit": credit, "licence": lic_words})),
        prompt_sha256: None,
        resolved: request,
        model: None,
        cost: cost(Some(0.0), None, "none", false),
        assets: vec![w.reference()],
    })
}

fn image(g: &Gen) -> Result<StepOut> {
    let prompt = g.need("prompt")?;
    let provider = g.str("provider").unwrap_or_else(|| "openrouter".into());
    let (img, request) = match provider.as_str() {
        "openai" => {
            let model = g.str("model").unwrap_or_else(|| "gpt-image-2".into());
            let size = g.str("size").unwrap_or_else(|| "1536x1024".into());
            let quality = g.str("quality").unwrap_or_else(|| "medium".into());
            let img = providers::image_openai(g.eng.env, &model, &prompt, &size, &quality)?;
            (img, json!({"prompt": prompt, "model": model, "size": size, "quality": quality, "n": 1}))
        }
        "openrouter" => {
            let model = g.need("model")?;
            let aspect = g.str("aspect_ratio");
            let img = providers::image_openrouter(g.eng.env, &model, &prompt, aspect.as_deref())?;
            (img, json!({"prompt": prompt, "model": model, "aspect_ratio": aspect}))
        }
        p => bail!("image provider must be openrouter or openai, not '{p}'"),
    };
    let asset = g.asset(&format!("{} image model {}", provider, img.model), &provider)?;
    let mut fields = g.base_fields(&provider, &img.model, request.clone(), vec![], img.cost.clone());
    fields.insert("usage".into(), img.usage.clone());
    let w = g.eng.lib.add_version(&asset, NewVersion {
        ext: &img.ext, bytes: &img.bytes, mime: &img.mime, source: "ai-generated", license: "provider-terms", fields,
    })?;
    Ok(StepOut {
        output: written_output(&[w.clone()], json!({"text": request["text"], "prompt": request["prompt"]})),
        prompt_sha256: main_text_hash(&request),
        resolved: request,
        model: Some(img.model.clone()),
        cost: img.cost,
        assets: vec![w.reference()],
    })
}
