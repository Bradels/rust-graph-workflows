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
}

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
    /// `anthropic` or `openrouter`.
    pub provider: String,
    pub model: String,
    pub system: Option<String>,
    pub prompt: String,
    /// Parse the reply as JSON (code fences are stripped).
    #[serde(default)]
    pub json: bool,
    pub max_tokens: Option<u32>,
    /// Anthropic only: low, medium, high, xhigh, max.
    pub effort: Option<String>,
}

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
            if !["string", "number", "integer", "boolean"].contains(&i.ty.as_str()) {
                bail!("input '{}' has unknown type '{}'", i.name, i.ty);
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
                if !["anthropic", "openrouter"].contains(&m.provider.as_str()) {
                    bail!("model piece '{}': provider must be anthropic or openrouter", p.id);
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
            p.insert("type".into(), Value::String(i.ty.clone()));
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
        _ => bail!("got {}", v),
    })
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

/// Every agent config in a folder, by name.
pub fn load_all(dir: &Path) -> Result<Vec<(PathBuf, Agent)>> {
    let mut out = vec![];
    if !dir.exists() {
        return Ok(out);
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.extension().and_then(|e| e.to_str()) == Some("toml") {
            let (a, _) = Agent::load(&p)?;
            if out.iter().any(|(_, b): &(PathBuf, Agent)| b.name == a.name) {
                bail!("two agent configs are named '{}'", a.name);
            }
            out.push((p, a));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_agents_parse_and_draw() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("agents");
        let all = load_all(&dir).unwrap();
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
