//! Running an agent: walk the graph one piece at a time, record every step, pause at approvals.

use crate::config::{Agent, DECISIONS, DEFAULT_MAX_VISITS, END, PieceKind};
use crate::env::Environment;
use crate::library::{Library, parse_ref};
use crate::records::{self, RunLog};
use crate::template::Templates;
use crate::util::{new_run_id, sha256_hex};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Instant;

pub struct Engine<'a> {
    pub env: &'a Environment,
    pub lib: Library,
    pub tpl: Templates,
}

/// What a piece hands back to the engine.
pub struct StepOut {
    pub output: Value,
    pub resolved: Value,
    pub prompt_sha256: Option<String>,
    pub model: Option<String>,
    pub cost: Value,
    pub assets: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Answer {
    pub decision: String,
    pub text: Option<String>,
    pub pick: Option<String>,
    pub by: String,
}

/// A run rebuilt from its records.
pub struct State {
    pub run_id: String,
    pub agent: Agent,
    pub agent_file: String,
    pub config_sha: String,
    pub inputs: Map<String, Value>,
    pub steps: Map<String, Value>,
    pub visits: BTreeMap<String, u32>,
    pub seq: u64,
    pub status: String,
    pub current: Option<String>,
    pub review: Value,
    pub message: Option<String>,
    pub usd: f64,
    pub usd_unknown: u32,
    pub units: BTreeMap<String, f64>,
    pub assets: Vec<String>,
    pub started: String,
    pub parent: Option<String>,
    pub error: Option<String>,
    pub outputs: Value,
}

impl State {
    pub fn add_cost(&mut self, c: &Value) {
        match c["usd"].as_f64() {
            Some(u) => self.usd += u,
            None => {
                let unit = c["unit"].as_str().unwrap_or("");
                if unit != "none" && (unit != "elevenlabs-characters" || c["units"].is_null()) {
                    self.usd_unknown += 1;
                }
            }
        }
        if let (Some(n), Some(unit)) = (c["units"].as_f64(), c["unit"].as_str()) {
            if unit != "tokens" && unit != "none" {
                *self.units.entry(unit.to_string()).or_default() += n;
            }
        }
    }

    pub fn context(&self, env: &Environment) -> Value {
        json!({
            "inputs": self.inputs,
            "steps": self.steps,
            "vars": env.vars,
            "visits": self.visits,
            "run": {"id": self.run_id, "agent": self.agent.name, "version": self.agent.version},
        })
    }

    pub fn cost_summary(&self) -> Value {
        let mut line = format!("${:.4}", self.usd);
        for (u, n) in &self.units {
            line.push_str(&format!(" + {} {}", n.round(), u.replace('-', " ")));
        }
        if self.usd_unknown > 0 {
            line.push_str(&format!(" (+ {} call(s) with no price on record)", self.usd_unknown));
        }
        json!({"usd": (self.usd * 1e6).round() / 1e6, "units": self.units, "unpriced_calls": self.usd_unknown, "line": line})
    }
}

impl<'a> Engine<'a> {
    pub fn new(env: &'a Environment) -> Self {
        Engine { env, lib: Library::new(&env.library, &env.library_python, env.library_bucket.as_ref()), tpl: Templates::new() }
    }

    pub fn find_agent(&self, name: &str) -> Result<(std::path::PathBuf, Agent, String)> {
        for (path, a) in crate::config::load_all(&self.env.agents_dir)? {
            if a.name == name {
                let text = std::fs::read_to_string(&path)?;
                return Ok((path, a, text));
            }
        }
        bail!("no agent named '{name}' in {}", self.env.agents_dir.display())
    }

    /// Start a run. Returns when it finishes or pauses.
    pub fn start(&self, agent_name: &str, given: &Map<String, Value>, parent: Option<&str>) -> Result<Value> {
        let (path, agent, text) = self.find_agent(agent_name)?;
        let inputs = agent.resolve_inputs(given)?;
        let sha = sha256_hex(text.as_bytes());
        records::save_config(&self.env.runs_dir, &sha, &text)?;
        let run_id = new_run_id(&agent.name);
        let log = RunLog::create(&self.env.runs_dir, &run_id)?;
        let _lock = log.lock()?;
        log.append(json!({
            "type": "run_started",
            "run_id": run_id,
            "agent": agent.name,
            "agent_version": agent.version,
            "agent_file": path.display().to_string(),
            "config_sha256": sha,
            "config_git": crate::util::git_version(&path),
            "engine": crate::library::tool_string(),
            "environment": self.env.name,
            "parent": parent,
            "inputs": inputs,
        }))?;
        let mut st = self.replay(&log)?;
        let first = if st.agent.edges_from(crate::config::START).next().is_some() {
            match self.next_piece(&st, crate::config::START)? {
                Some(f) => f,
                None => return self.finish(&log, &mut st, "failed", Some("no edge from start matched the inputs".into())),
            }
        } else {
            st.agent.start().to_string()
        };
        self.advance(&log, &mut st, Some(first))
    }

    pub fn replay(&self, log: &RunLog) -> Result<State> {
        let events = log.events()?;
        let first = events.first().context("empty run file")?;
        if first["type"] != "run_started" {
            bail!("run file does not start with run_started");
        }
        let sha = first["config_sha256"].as_str().unwrap_or("").to_string();
        let agent = Agent::parse(&records::load_config(&self.env.runs_dir, &sha)?)?;
        let mut st = State {
            run_id: first["run_id"].as_str().unwrap_or("").to_string(),
            agent,
            agent_file: first["agent_file"].as_str().unwrap_or("").to_string(),
            config_sha: sha,
            inputs: first["inputs"].as_object().cloned().unwrap_or_default(),
            steps: Map::new(),
            visits: BTreeMap::new(),
            seq: 0,
            status: "running".into(),
            current: None,
            review: Value::Null,
            message: None,
            usd: 0.0,
            usd_unknown: 0,
            units: BTreeMap::new(),
            assets: vec![],
            started: first["ts"].as_str().unwrap_or("").to_string(),
            parent: first["parent"].as_str().map(String::from),
            error: None,
            outputs: Value::Null,
        };
        for e in &events[1..] {
            st.seq = st.seq.max(e["seq"].as_u64().unwrap_or(0));
            match e["type"].as_str().unwrap_or("") {
                "step" => {
                    let piece = e["piece"].as_str().unwrap_or("").to_string();
                    if let Some(v) = e["visit"].as_u64() {
                        st.visits.insert(piece.clone(), v as u32);
                    }
                    st.steps.insert(piece, e["output"].clone());
                    st.add_cost(&e["cost"]);
                    for a in e["assets"].as_array().into_iter().flatten() {
                        if let Some(s) = a.as_str() {
                            st.assets.push(s.to_string());
                        }
                    }
                    st.current = e["next"].as_str().map(String::from);
                    st.status = "running".into();
                    if let Some(err) = e["error"].as_str() {
                        st.error = Some(err.to_string());
                    }
                }
                "paused" => {
                    let piece = e["piece"].as_str().unwrap_or("").to_string();
                    if let Some(v) = e["visit"].as_u64() {
                        st.visits.insert(piece.clone(), v as u32);
                    }
                    st.current = Some(piece);
                    st.status = "waiting".into();
                    st.review = e["review"].clone();
                    st.message = e["message"].as_str().map(String::from);
                }
                "rerun" => {
                    st.status = "running".into();
                    st.error = None;
                    st.outputs = Value::Null;
                }
                "finished" => {
                    st.status = e["status"].as_str().unwrap_or("done").to_string();
                    st.current = None;
                    st.outputs = e["outputs"].clone();
                    if let Some(err) = e["error"].as_str() {
                        st.error = Some(err.to_string());
                    }
                }
                _ => {}
            }
        }
        Ok(st)
    }

    /// Answer a paused run and carry on.
    pub fn resume(&self, run_id: &str, answer: Answer) -> Result<Value> {
        let log = RunLog::open(&self.env.runs_dir, run_id)?;
        let _lock = log.lock()?;
        let mut st = self.replay(&log)?;
        if st.status != "waiting" {
            bail!("run {run_id} is not waiting for an answer (it is {})", st.status);
        }
        if !DECISIONS.contains(&answer.decision.as_str()) {
            bail!("decision must be one of {:?}", DECISIONS);
        }
        let piece_id = st.current.clone().context("waiting run has no current piece")?;
        let review: Vec<String> = st.review.as_array().into_iter().flatten()
            .filter_map(|r| r["asset"].as_str().map(String::from)).collect();

        // Which version(s) the answer is about.
        let picked: Option<String> = match &answer.pick {
            Some(p) => {
                let p = p.trim();
                let found = review.iter().find(|r| {
                    *r == p || parse_ref(r).ok().and_then(|(_, v)| v).map(|v| {
                        let n = p.trim_start_matches(|c: char| !c.is_ascii_digit());
                        n.parse::<u64>().ok() == Some(v)
                    }).unwrap_or(false)
                });
                Some(found.cloned().with_context(|| format!("pick '{p}' is not one of {review:?}"))?)
            }
            None if review.len() == 1 => Some(review[0].clone()),
            None => None,
        };
        if answer.decision == "approve" && picked.is_none() {
            bail!("there are {} options to choose from; say which with pick (one of {:?})", review.len(), review);
        }
        let targets: Vec<String> = match &picked {
            Some(p) => vec![p.clone()],
            None => review.clone(),
        };
        let text = answer.text.as_deref();
        for t in &targets {
            let (id, v) = parse_ref(t)?;
            let v = v.context("review entry without a version")?;
            match answer.decision.as_str() {
                "approve" => {
                    self.lib.add_feedback(&id, v, &answer.by, "works", text)?;
                    self.lib.choose(&id, v)?;
                }
                "retry" => self.lib.add_feedback(&id, v, &answer.by, "doesnt", text)?,
                "edit" => self.lib.add_feedback(&id, v, &answer.by, "note", text.map(|t| format!("edited: {t}")).as_deref())?,
                _ => self.lib.add_feedback(&id, v, &answer.by, if text.is_some() { "doesnt" } else { "note" }, Some(text.unwrap_or("stopped here")))?,
            }
        }

        let picked_v = picked.as_deref().and_then(|p| parse_ref(p).ok()).and_then(|(_, v)| v);
        let output = json!({
            "decision": answer.decision,
            "text": answer.text.clone().unwrap_or_default(),
            "pick": picked_v,
            "asset": picked,
            "reviewed": review,
            "by": answer.by,
        });
        st.steps.insert(piece_id.clone(), output.clone());
        let next = if answer.decision == "stop" && !st.agent.edges_from(&piece_id).any(|e| e.on.as_deref() == Some("stop")) {
            None
        } else {
            self.next_piece(&st, &piece_id)?
        };
        st.seq += 1;
        log.append(json!({
            "type": "step", "seq": st.seq, "piece": piece_id, "kind": "approval",
            "visit": st.visits.get(&piece_id).copied().unwrap_or(1),
            "output": output, "cost": {"usd": 0.0, "unit": "none"}, "assets": [],
            "next": next,
        }))?;
        if answer.decision == "stop" && next.is_none() {
            return self.finish(&log, &mut st, "stopped", None);
        }
        self.advance(&log, &mut st, next)
    }

    /// Run a failed run's failed piece again (after a network error, or once the cause is fixed).
    pub fn rerun(&self, run_id: &str) -> Result<Value> {
        let log = RunLog::open(&self.env.runs_dir, run_id)?;
        let _lock = log.lock()?;
        let events = log.events()?;
        let mut st = self.replay(&log)?;
        if st.status != "failed" {
            bail!("run {run_id} has not failed (it is {}); only a failed run can be rerun", st.status);
        }
        let failed = events.iter().rev()
            .find(|e| e["type"] == "step" && !e["error"].is_null())
            .and_then(|e| e["piece"].as_str().map(String::from))
            .context("no failed step to rerun (the run failed between steps)")?;
        st.seq += 1;
        log.append(json!({"type": "rerun", "seq": st.seq, "piece": failed}))?;
        st.status = "running".into();
        st.error = None;
        self.advance(&log, &mut st, Some(failed))
    }

    fn next_piece(&self, st: &State, from: &str) -> Result<Option<String>> {
        let ctx = st.context(self.env);
        for e in st.agent.edges_from(from) {
            let ok = if let Some(on) = &e.on {
                st.steps.get(from).and_then(|s| s["decision"].as_str()) == Some(on.as_str())
            } else if let Some(w) = &e.when {
                self.tpl.truthy(w, &ctx).with_context(|| format!("edge {} -> {}", e.from, e.to))?
            } else {
                true
            };
            if ok {
                return Ok(if e.to == END { None } else { Some(e.to.clone()) });
            }
        }
        Ok(None)
    }

    fn advance(&self, log: &RunLog, st: &mut State, mut next: Option<String>) -> Result<Value> {
        while let Some(id) = next.take() {
            let piece = st.agent.piece(&id).with_context(|| format!("no piece '{id}'"))?.clone();
            let visit = st.visits.get(&id).copied().unwrap_or(0) + 1;
            let max = piece.max_visits.unwrap_or(DEFAULT_MAX_VISITS);
            if visit > max {
                let msg = format!("piece '{id}' would run a {}th time; its limit is {max} (max_visits)", visit);
                return self.finish(log, st, "failed", Some(msg));
            }
            st.visits.insert(id.clone(), visit);

            if let PieceKind::Approval(a) = &piece.kind {
                let ctx = st.context(self.env);
                let mut refs: Vec<String> = vec![];
                let mut pieces = a.review.list();
                if a.latest {
                    pieces.sort_by_key(|p| st.steps.get(p).and_then(|s| s["_seq"].as_u64()).unwrap_or(0));
                    pieces = pieces.into_iter().rev().take(1).collect();
                }
                for piece_id in pieces {
                    let reviewed = st.steps.get(&piece_id).cloned().unwrap_or(Value::Null);
                    refs.extend(reviewed["assets"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(String::from)));
                }
                let mut review = vec![];
                for r in refs.iter().map(String::as_str) {
                    let (ver, path, _) = self.lib.version(r)?;
                    let mut item = json!({"asset": r, "file": path.display().to_string()});
                    for k in ["request", "provider", "model", "credit", "from_feedback"] {
                        if !ver[k].is_null() {
                            item[k] = ver[k].clone();
                        }
                    }
                    if let Some(req) = item.get_mut("request").and_then(|r| r.as_object_mut()) {
                        req.remove("audio_base_64");
                    }
                    review.push(item);
                }
                if review.is_empty() {
                    let msg = format!("approval '{id}' has nothing to review: {:?} made no assets", a.review.list());
                    return self.finish(log, st, "failed", Some(msg));
                }
                let message = match &a.message {
                    Some(m) => Some(self.tpl.render(m, &ctx)?),
                    None => None,
                };
                st.seq += 1;
                log.append(json!({
                    "type": "paused", "seq": st.seq, "piece": id, "visit": visit,
                    "review": review, "message": message,
                }))?;
                st.status = "waiting".into();
                st.current = Some(id);
                st.review = Value::Array(review);
                st.message = message;
                if let Err(e) = crate::review::publish(self.env, st) {
                    eprintln!("review page not written: {e:#}");
                }
                return Ok(self.summary(st));
            }

            if let Some(limit) = self.env.limits.run_usd {
                if st.usd >= limit && !matches!(piece.kind, PieceKind::Script(_)) {
                    let msg = format!("run budget reached: ${:.4} spent, limit ${limit} (limits.run_usd)", st.usd);
                    return self.finish(log, st, "failed", Some(msg));
                }
            }

            let started = Instant::now();
            let ctx = st.context(self.env);
            let result = crate::pieces::run(self, st, &piece, &ctx);
            let ms = started.elapsed().as_millis() as u64;
            st.seq += 1;
            match result {
                Ok(mut out) => {
                    if let Some(o) = out.output.as_object_mut() {
                        o.insert("_seq".into(), json!(st.seq));
                    }
                    st.steps.insert(id.clone(), out.output.clone());
                    st.add_cost(&out.cost);
                    st.assets.extend(out.assets.iter().cloned());
                    let n = self.next_piece(st, &id);
                    let n = match n {
                        Ok(n) => n,
                        Err(e) => {
                            log.append(json!({"type": "step", "seq": st.seq, "piece": id, "kind": kind_name(&piece.kind),
                                "visit": visit, "duration_ms": ms, "resolved": out.resolved, "output": out.output,
                                "cost": out.cost, "assets": out.assets, "next": null}))?;
                            return self.finish(log, st, "failed", Some(format!("{e:#}")));
                        }
                    };
                    log.append(json!({
                        "type": "step", "seq": st.seq, "piece": id, "kind": kind_name(&piece.kind),
                        "visit": visit, "duration_ms": ms,
                        "resolved": out.resolved, "prompt_sha256": out.prompt_sha256,
                        "model": out.model, "cost": out.cost, "assets": out.assets,
                        "output": out.output, "next": n,
                    }))?;
                    next = n;
                }
                Err(e) => {
                    let msg = self.env.scrub(&format!("{e:#}"));
                    log.append(json!({
                        "type": "step", "seq": st.seq, "piece": id, "kind": kind_name(&piece.kind),
                        "visit": visit, "duration_ms": ms, "error": msg, "output": null,
                        "cost": {"usd": null, "unit": "none"}, "assets": [], "next": null,
                    }))?;
                    return self.finish(log, st, "failed", Some(format!("piece '{id}': {msg}")));
                }
            }
        }
        self.finish(log, st, "done", None)
    }

    fn finish(&self, log: &RunLog, st: &mut State, status: &str, error: Option<String>) -> Result<Value> {
        let ctx = st.context(self.env);
        let outputs = if status == "done" {
            self.tpl.render_value(&Value::Object(st.agent.outputs.clone()), &ctx).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let mut library_build = Value::Null;
        if !st.assets.is_empty() && st.parent.is_none() {
            library_build = match self.lib.build() {
                Ok(s) => json!(s),
                Err(e) => json!(format!("library build failed: {e:#}")),
            };
        }
        st.seq += 1;
        st.status = status.into();
        st.error = error.clone();
        st.outputs = outputs.clone();
        st.current = None;
        log.append(json!({
            "type": "finished", "seq": st.seq, "status": status, "error": error,
            "cost": st.cost_summary(), "assets": st.assets, "outputs": outputs,
            "library_build": library_build,
        }))?;
        crate::review::clear(self.env, &st.run_id);
        Ok(self.summary(st))
    }

    pub fn summary(&self, st: &State) -> Value {
        let mut s = json!({
            "run_id": st.run_id,
            "agent": format!("{}@{}", st.agent.name, st.agent.version),
            "status": st.status,
            "cost": st.cost_summary(),
            "assets": st.assets,
        });
        if st.status == "waiting" {
            s["waiting_at"] = json!(st.current);
            s["review"] = st.review.clone();
            if let Some(m) = &st.message {
                s["message"] = json!(m);
            }
            let many = st.review.as_array().map(|a| a.len() > 1).unwrap_or(false);
            s["answer_with"] = json!(format!(
                "resume run_id={} decision=approve|edit|retry|stop{} text=<feedback or edited text>",
                st.run_id,
                if many { " pick=<v number to approve>" } else { "" }
            ));
            if let Some(link) = crate::review::link(self.env, &st.run_id) {
                s["review_link"] = json!(link);
            }
        }
        if let Some(e) = &st.error {
            if st.status == "failed" {
                s["error"] = json!(e);
            }
        }
        if !st.outputs.is_null() {
            s["outputs"] = st.outputs.clone();
        }
        if let Some(p) = &st.parent {
            s["batch"] = json!(p);
        }
        s
    }

    pub fn status(&self, run_id: &str) -> Result<Value> {
        let log = RunLog::open(&self.env.runs_dir, run_id)?;
        let st = self.replay(&log)?;
        let mut s = self.summary(&st);
        s["started"] = json!(st.started);
        s["inputs"] = json!(st.inputs);
        s["record_file"] = json!(log.path.display().to_string());
        s["agent_file"] = json!(st.agent_file);
        s["config_sha256"] = json!(st.config_sha);
        Ok(s)
    }

    /// Recent runs, newest first. `waiting` keeps only those waiting on an answer.
    pub fn list(&self, limit: usize, waiting: bool) -> Result<Vec<Value>> {
        let mut out = vec![];
        for p in records::all_runs(&self.env.runs_dir)? {
            if out.len() >= limit {
                break;
            }
            let id = p.file_stem().unwrap().to_string_lossy().to_string();
            if id.starts_with("batch-") {
                continue;
            }
            let log = RunLog { path: p };
            let st = match self.replay(&log) {
                Ok(s) => s,
                Err(_) => continue,
            };
            if waiting && st.status != "waiting" {
                continue;
            }
            out.push(json!({
                "run_id": st.run_id, "agent": st.agent.name, "status": st.status,
                "started": st.started, "assets": st.assets, "cost": st.cost_summary()["line"],
                "waiting_at": st.current,
            }));
        }
        Ok(out)
    }
}

pub fn kind_name(k: &PieceKind) -> &'static str {
    match k {
        PieceKind::Model(_) => "model",
        PieceKind::Generator(_) => "generator",
        PieceKind::Script(_) => "script",
        PieceKind::Approval(_) => "approval",
        PieceKind::Agent(_) => "agent",
    }
}
