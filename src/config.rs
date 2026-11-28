//! Agent config files: pieces joined by edges.
//!
//! An agent is one TOML file. It has a version and a changelog, a list of inputs, a list of
//! pieces (each one step) and a list of edges. Edges out of a piece are tried in order; the
//! first whose condition holds is taken. An edge back to an earlier piece makes a loop.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const END: &str = "end";
/// Edges from `start` choose the first piece by condition.
pub const START: &str = "start";
pub const DEFAULT_MAX_VISITS: u32 = 6;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub changelog: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<InputSpec>,
    /// The first piece. Defaults to the first one listed.
    pub start: Option<String>,
    pub pieces: Vec<Piece>,
    #[serde(default)]
    pub edges: Vec<Edge>,
    /// What the run hands back when it finishes: name -> template.
    #[serde(default)]
    pub outputs: Map<String, Value>,
    /// The most a run of this agent (with every run it starts) may spend, in known USD. Without it
    /// the environment's `limits.run_usd` applies; with it, it may not go above `limits.max_budget_usd`.
    pub budget_usd: Option<f64>,
}

/// Input types a run accepts. `array`, `object` and `any` take JSON as it is.
pub const INPUT_TYPES: [&str; 7] = ["string", "number", "integer", "boolean", "array", "object", "any"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputSpec {
    pub name: String,
    #[serde(rename = "type", default = "default_type")]
    pub ty: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "yes")]
    pub required: bool,
    pub default: Option<Value>,
    /// Allowed values, for a choice.
    #[serde(default)]
    pub options: Vec<String>,
}

fn default_type() -> String {
    "string".into()
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub from: String,
    pub to: String,
    /// A template expression, e.g. `steps.review.decision == "retry"`.
    pub when: Option<String>,
    /// Shorthand for an approval's answer: `on = "retry"`.
    pub on: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Piece {
    pub id: String,
    #[serde(default)]
    pub max_visits: Option<u32>,
    /// A note for people reading the config.
    #[serde(default)]
    #[allow(dead_code)]
    pub note: Option<String>,
    #[serde(flatten)]
    pub kind: PieceKind,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PieceKind {
    /// A text model call.
    Model(ModelPiece),
    /// Makes or fetches an asset and writes it into the library.
    Generator(GeneratorPiece),
    /// Runs a command.
    Script(ScriptPiece),
    /// Pauses the run until a person answers.
    Approval(ApprovalPiece),
    /// A model that uses tools, in a loop, until it is done. The tools come from an MCP server.
    Agent(AgentPiece),
    /// Runs another agent once and hands back its outputs.
    Call(CallPiece),
    /// Runs another agent once for each item of a list, several at a time, and collects the outputs.
    Map(MapPiece),
    /// Reads or writes a file: text, JSON or JSON lines.
    File(FilePiece),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallPiece {
    /// The agent to run (by name).
    pub agent: String,
    /// Its inputs: name -> template.
    #[serde(default)]
    pub inputs: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapPiece {
    /// The agent each item runs through (by name).
    pub agent: String,
    /// An expression for the list, e.g. `steps.load.json.turns`.
    pub over: String,
    /// The child's inputs: name -> template. Templates also read `item` and `index`.
    #[serde(default)]
    pub inputs: Map<String, Value>,
    /// How many children run at once (4 by default).
    pub concurrency: Option<usize>,
    /// `keep` (default): a failed child is recorded and the rest go on. `fail`: the piece fails.
    #[serde(default = "keep")]
    pub on_error: String,
}

fn keep() -> String {
    "keep".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePiece {
    /// `read`, `write` or `append`.
    pub action: String,
    /// A template. Relative paths are relative to the environment file's folder.
    pub path: String,
    /// `text` (default), `json` or `jsonl`.
    #[serde(default = "text_format")]
    pub format: String,
    /// What to write: a template (text) or any value whose strings are templates (json, jsonl).
    pub content: Option<Value>,
    /// Reading a file that is not there: `fail` (default) or `null`.
    #[serde(default = "fail_word")]
    pub missing: String,
}

fn text_format() -> String {
    "text".into()
}
fn fail_word() -> String {
    "fail".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPiece {
    /// Only `anthropic` for now.
    pub provider: String,
    pub model: String,
    pub system: Option<String>,
    pub prompt: String,
    /// Per model turn.
    pub max_tokens: Option<u32>,
    /// low, medium, high, xhigh, max.
    pub effort: Option<String>,
    /// How many model turns before the piece gives up (12 by default).
    pub max_turns: Option<u32>,
    pub tools: ToolSource,
}

/// Where an agent piece's tools come from: an MCP server over HTTP (JSON-RPC: tools/list, tools/call).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSource {
    /// The server's URL (a template).
    pub mcp: String,
    /// Sent as `Authorization: Bearer <token>` (a template). Never recorded.
    pub token: Option<String>,
    /// Only these tools, if given.
    #[serde(default)]
    pub allow: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPiece {
    /// `anthropic`, `openrouter`, or `claude-code` (the local `claude` program, on its own login).
    pub provider: String,
    pub model: String,
    pub system: Option<String>,
    pub prompt: String,
    /// Parse the reply as JSON (code fences are stripped).
    #[serde(default)]
    pub json: bool,
    /// A JSON schema the reply must follow (structured output). Implies `json`.
    pub schema: Option<Value>,
    /// A reply that is not the JSON asked for: `fail` (default) or `null` (output.json is null and
    /// output.json_error says why, so a list of runs can count it instead of stopping).
    #[serde(default = "fail_word")]
    pub on_bad_json: String,
    pub max_tokens: Option<u32>,
    /// low, medium, high, xhigh, max (anthropic and claude-code).
    pub effort: Option<String>,
    /// Cache the system prompt (anthropic; on by default). claude-code caches on its own.
    #[serde(default = "yes")]
    pub cache: bool,
    /// How long one call may take (600 s by default).
    pub timeout_secs: Option<u64>,
}

pub const MODEL_PROVIDERS: [&str; 3] = ["anthropic", "openrouter", "claude-code"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorPiece {
    /// e.g. `elevenlabs.tts`, `elevenlabs.sfx`, `image`. See `rgw generators`.
    pub generator: String,
    /// The library asset this writes to. Not needed by generators that only search.
    pub asset: Option<AssetSpec>,
    #[serde(default)]
    pub params: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetSpec {
    pub id: String,
    pub name: String,
    pub what: String,
    pub kind: String,
    pub project: String,
    #[serde(rename = "use")]
    pub use_: Option<String>,
    pub style: Option<String>,
    pub engine: Option<String>,
    /// File name inside the version folder, without extension. Defaults to the id.
    pub file: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptPiece {
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub timeout_secs: Option<u64>,
    #[serde(default = "yes")]
    pub fail_on_error: bool,
    /// Text sent to the command's standard input (a template; a value is sent as JSON). Use it for
    /// data too big for the command line.
    pub stdin: Option<Value>,
    /// Parse standard output as JSON into output.json.
    #[serde(default)]
    pub json: bool,
    /// Keep at most this many bytes of standard output in the record (20,000 by default; with
    /// `json` the whole output is parsed and kept).
    pub max_output: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPiece {
    /// The generator piece (or pieces) whose assets are being reviewed.
    pub review: OneOrMany,
    /// What to ask, shown with the files.
    pub message: Option<String>,
    /// With several pieces listed, review only the one that ran last.
    #[serde(default)]
    pub latest: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    pub fn list(&self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s.clone()],
            OneOrMany::Many(v) => v.clone(),
        }
    }
}

pub const DECISIONS: [&str; 4] = ["approve", "edit", "retry", "stop"];

impl Agent {
    pub fn load(path: &Path) -> Result<(Agent, String)> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading agent config {}", path.display()))?;
        let agent = Self::parse(&text).with_context(|| format!("in {}", path.display()))?;
        Ok((agent, text))
    }

    pub fn parse(text: &str) -> Result<Agent> {
        let agent: Agent = toml::from_str(text)?;
        agent.validate()?;
        Ok(agent)
    }

    pub fn start(&self) -> &str {
        self.start.as_deref().unwrap_or(&self.pieces[0].id)
    }

    pub fn piece(&self, id: &str) -> Option<&Piece> {
        self.pieces.iter().find(|p| p.id == id)
    }

    pub fn edges_from<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Edge> + 'a {
        self.edges.iter().filter(move |e| e.from == id)
    }

    fn validate(&self) -> Result<()> {
        if !valid_name(&self.name) {
            bail!("agent name '{}' must be lowercase words joined by hyphens", self.name);
        }
        if self.pieces.is_empty() {
            bail!("agent '{}' has no pieces", self.name);
        }
        let mut ids = BTreeSet::new();
        for p in &self.pieces {
            if p.id == END || p.id == START || !ids.insert(p.id.as_str()) {
                bail!("piece id '{}' is repeated or reserved", p.id);
            }
        }
        if !ids.contains(self.start()) {
            bail!("start piece '{}' does not exist", self.start());
        }
        let mut inputs = BTreeSet::new();
        for i in &self.inputs {
            if !inputs.insert(i.name.as_str()) {
                bail!("input '{}' is listed twice", i.name);
            }
            if !INPUT_TYPES.contains(&i.ty.as_str()) {
                bail!("input '{}' has unknown type '{}' (one of {:?})", i.name, i.ty, INPUT_TYPES);
            }
        }
        for e in &self.edges {
            if e.from == START {
                if e.on.is_some() {
                    bail!("edges from start can use 'when', not 'on'");
                }
            } else if !ids.contains(e.from.as_str()) {
                bail!("edge from unknown piece '{}'", e.from);
            }
            if e.to != END && !ids.contains(e.to.as_str()) {
                bail!("edge to unknown piece '{}'", e.to);
            }
            if e.when.is_some() && e.on.is_some() {
                bail!("edge {} -> {} has both 'when' and 'on'; use one", e.from, e.to);
            }
            if let Some(on) = &e.on {
                let from = self.piece(&e.from).context("edge from start")?;
                if !matches!(from.kind, PieceKind::Approval(_)) {
                    bail!("edge {} -> {} uses 'on', which only fits approvals", e.from, e.to);
                }
                if !DECISIONS.contains(&on.as_str()) {
                    bail!("edge {} -> {}: 'on' must be one of {:?}", e.from, e.to, DECISIONS);
                }
            }
        }
        for p in &self.pieces {
            if let PieceKind::Approval(a) = &p.kind {
                for r in a.review.list() {
                    match self.piece(&r).map(|r| &r.kind) {
                        Some(PieceKind::Generator(_)) => {}
                        _ => bail!("approval '{}' reviews '{}', which is not a generator", p.id, r),
                    }
                }
            }
            if let PieceKind::Model(m) = &p.kind {
                if !MODEL_PROVIDERS.contains(&m.provider.as_str()) {
                    bail!("model piece '{}': provider must be one of {:?}", p.id, MODEL_PROVIDERS);
                }
                if !["fail", "null"].contains(&m.on_bad_json.as_str()) {
                    bail!("model piece '{}': on_bad_json must be fail or null", p.id);
                }
            }
            if let PieceKind::Map(m) = &p.kind {
                if !["keep", "fail"].contains(&m.on_error.as_str()) {
                    bail!("map piece '{}': on_error must be keep or fail", p.id);
                }
                if m.concurrency == Some(0) {
                    bail!("map piece '{}': concurrency must be at least 1", p.id);
                }
                if !valid_name(&m.agent) {
                    bail!("map piece '{}': '{}' is not an agent name", p.id, m.agent);
                }
            }
            if let PieceKind::Call(c) = &p.kind {
                if !valid_name(&c.agent) {
                    bail!("call piece '{}': '{}' is not an agent name", p.id, c.agent);
                }
            }
            if let PieceKind::File(f) = &p.kind {
                if !["read", "write", "append"].contains(&f.action.as_str()) {
                    bail!("file piece '{}': action must be read, write or append", p.id);
                }
                if !["text", "json", "jsonl"].contains(&f.format.as_str()) {
                    bail!("file piece '{}': format must be text, json or jsonl", p.id);
                }
                if !["fail", "null"].contains(&f.missing.as_str()) {
                    bail!("file piece '{}': missing must be fail or null", p.id);
                }
                if f.action != "read" && f.content.is_none() {
                    bail!("file piece '{}': {} needs content", p.id, f.action);
                }
            }
            if let PieceKind::Agent(a) = &p.kind {
                if a.provider != "anthropic" {
                    bail!("agent piece '{}': provider must be anthropic", p.id);
                }
            }
            if let PieceKind::Script(s) = &p.kind {
                if s.command.is_empty() {
                    bail!("script piece '{}' has an empty command", p.id);
                }
            }
        }
        Ok(())
    }

    /// The agent's inputs as a JSON schema, for MCP tools and the HTTP API.
    pub fn input_schema(&self) -> Value {
        let mut props = Map::new();
        let mut required = vec![];
        for i in &self.inputs {
            let mut p = Map::new();
            if i.ty != "any" {
                p.insert("type".into(), Value::String(i.ty.clone()));
            }
            if !i.description.is_empty() {
                p.insert("description".into(), Value::String(i.description.clone()));
            }
            if !i.options.is_empty() {
                p.insert("enum".into(), i.options.iter().map(|o| Value::String(o.clone())).collect());
            }
            if let Some(d) = &i.default {
                p.insert("default".into(), d.clone());
            }
            props.insert(i.name.clone(), Value::Object(p));
            if i.required && i.default.is_none() {
                required.push(Value::String(i.name.clone()));
            }
        }
        serde_json::json!({"type": "object", "properties": props, "required": required})
    }

    /// Check and fill the inputs given for a run.
    pub fn resolve_inputs(&self, given: &Map<String, Value>) -> Result<Map<String, Value>> {
        let mut out = Map::new();
        for k in given.keys() {
            if !self.inputs.iter().any(|i| &i.name == k) {
                bail!("agent '{}' has no input '{}'", self.name, k);
            }
        }
        for i in &self.inputs {
            let v = match given.get(&i.name) {
                Some(v) if !v.is_null() => coerce(v, &i.ty)
                    .with_context(|| format!("input '{}' should be a {}", i.name, i.ty))?,
                _ => match &i.default {
                    Some(d) => d.clone(),
                    None if i.required => bail!("input '{}' is required", i.name),
                    None => Value::Null,
                },
            };
            if !i.options.is_empty() {
                if let Some(s) = v.as_str() {
                    if !i.options.iter().any(|o| o == s) {
                        bail!("input '{}' must be one of {:?}", i.name, i.options);
                    }
                }
            }
            out.insert(i.name.clone(), v);
        }
        Ok(out)
    }

    /// A Mermaid flowchart of the agent, drawn from its config.
    pub fn mermaid(&self) -> String {
        let mut s = String::from("flowchart TD\n");
        if self.edges_from(START).next().is_none() {
            s.push_str(&format!("    start((start)) --> {}\n", self.start()));
        } else {
            for e in self.edges_from(START) {
                match &e.when {
                    Some(c) => s.push_str(&format!("    start((start)) -- \"{}\" --> {}\n", mermaid_text(&c), e.to)),
                    None => s.push_str(&format!("    start((start)) --> {}\n", e.to)),
                }
            }
        }
        for p in &self.pieces {
            let (kind, detail) = match &p.kind {
                PieceKind::Model(m) => ("model", m.model.clone()),
                PieceKind::Generator(g) => ("generator", g.generator.clone()),
                PieceKind::Script(s) => ("script", s.command[0].clone()),
                PieceKind::Approval(_) => ("approval", "wait for review".to_string()),
                PieceKind::Agent(a) => ("agent", format!("{} with tools", a.model)),
                PieceKind::Call(c) => ("call", format!("runs {}", c.agent)),
                PieceKind::Map(m) => ("map", format!("runs {} for each of {}", m.agent, m.over)),
                PieceKind::File(f) => ("file", format!("{} {}", f.action, f.path)),
            };
            let label = format!("{}<br/>{}: {}", p.id, kind, mermaid_text(&detail));
            match p.kind {
                PieceKind::Approval(_) => s.push_str(&format!("    {}{{{{\"{}\"}}}}\n", p.id, label)),
                _ => s.push_str(&format!("    {}[\"{}\"]\n", p.id, label)),
            }
        }
        let mut has_end = false;
        for p in &self.pieces {
            let mut any = false;
            for e in self.edges_from(&p.id) {
                any = true;
                let to = if e.to == END { has_end = true; "done" } else { e.to.as_str() };
                let cond = e.on.clone().or_else(|| e.when.clone());
                match cond {
                    Some(c) => s.push_str(&format!("    {} -- \"{}\" --> {}\n", p.id, mermaid_text(&c), to)),
                    None => s.push_str(&format!("    {} --> {}\n", p.id, to)),
                }
            }
            if !any {
                has_end = true;
                s.push_str(&format!("    {} --> done\n", p.id));
            }
        }
        if has_end {
            s.push_str("    done((done))\n");
        }
        s
    }
}

/// Text safe inside a quoted Mermaid label.
fn mermaid_text(s: &str) -> String {
    s.replace('"', "'").replace('<', "#lt;").replace('>', "#gt;")
}

fn coerce(v: &Value, ty: &str) -> Result<Value> {
    Ok(match (ty, v) {
        ("string", Value::String(_)) => v.clone(),
        ("string", Value::Number(n)) => Value::String(n.to_string()),
        ("number", Value::Number(_)) | ("integer", Value::Number(_)) | ("boolean", Value::Bool(_)) => v.clone(),
        ("number", Value::String(s)) => serde_json::json!(s.trim().parse::<f64>()?),
        ("integer", Value::String(s)) => serde_json::json!(s.trim().parse::<i64>()?),
        ("boolean", Value::String(s)) => Value::Bool(matches!(s.trim(), "true" | "yes" | "1")),
        ("any", _) | ("array", Value::Array(_)) | ("object", Value::Object(_)) => v.clone(),
        // From the command line or a form, JSON arrives as text.
        ("array" | "object", Value::String(s)) => {
            let parsed: Value = serde_json::from_str(s).context("not JSON")?;
            match (ty, &parsed) {
                ("array", Value::Array(_)) | ("object", Value::Object(_)) => parsed,
                _ => bail!("got {}", parsed),
            }
        }
        _ => bail!("got {}", v),
    })
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

/// Every agent config that loads, and the ones that don't with why. One broken file does not stop
/// the others from running.
pub fn load_lenient(dir: &Path) -> Result<(Vec<(PathBuf, Agent)>, Vec<(PathBuf, String)>)> {
    let mut out: Vec<(PathBuf, Agent)> = vec![];
    let mut broken = vec![];
    if !dir.exists() {
        return Ok((out, broken));
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.extension().and_then(|e| e.to_str()) == Some("toml") {
            match Agent::load(&p) {
                Ok((a, _)) => {
                    if out.iter().any(|(_, b)| b.name == a.name) {
                        broken.push((p, format!("a second agent config named '{}'", a.name)));
                        continue;
                    }
                    out.push((p, a));
                }
                Err(e) => broken.push((p, format!("{e:#}"))),
            }
        }
    }
    Ok((out, broken))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_agents_parse_and_draw() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("agents");
        let (all, broken) = load_lenient(&dir).unwrap();
        assert!(broken.is_empty(), "{broken:?}");
        assert!(all.len() >= 4);
        for (_, a) in &all {
            assert!(a.mermaid().starts_with("flowchart TD"));
            assert_eq!(a.input_schema()["type"], "object");
        }
    }

    #[test]
    fn inputs_are_checked_and_filled() {
        let a = Agent::parse(r#"
            name = "t"
            version = "1"
            description = "d"
            [[inputs]]
            name = "n"
            type = "integer"
            [[inputs]]
            name = "k"
            default = "x"
            options = ["x", "y"]
            [[pieces]]
            id = "s"
            kind = "script"
            command = ["echo"]
        "#).unwrap();
        let mut given = Map::new();
        given.insert("n".into(), Value::String("3".into()));
        let r = a.resolve_inputs(&given).unwrap();
        assert_eq!(r["n"], 3);
        assert_eq!(r["k"], "x");
        given.insert("k".into(), Value::String("z".into()));
        assert!(a.resolve_inputs(&given).is_err());
        assert!(a.resolve_inputs(&Map::new()).is_err());
    }

    #[test]
    fn bad_graphs_are_refused() {
        let base = "name = \"t\"\nversion = \"1\"\ndescription = \"d\"\n[[pieces]]\nid = \"s\"\nkind = \"script\"\ncommand = [\"echo\"]\n";
        assert!(Agent::parse(&format!("{base}[[edges]]\nfrom = \"s\"\nto = \"nowhere\"\n")).is_err());
        assert!(Agent::parse(&format!("{base}[[edges]]\nfrom = \"s\"\non = \"retry\"\nto = \"s\"\n")).is_err());
        assert!(Agent::parse(&format!("{base}[[pieces]]\nid = \"r\"\nkind = \"approval\"\nreview = \"s\"\n")).is_err());
        assert!(Agent::parse(base).is_ok());
    }
}
