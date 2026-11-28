//! A read-only page of every agent: its graph (drawn by Mermaid in the browser), inputs,
//! pieces and the config itself. Read fresh from the agent configs on every request.

use crate::config::{Agent, PieceKind};
use crate::env::Environment;
use serde_json::Value;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn short(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn piece_rows(a: &Agent) -> String {
    let mut out = String::new();
    for p in &a.pieces {
        let (kind, what, body) = match &p.kind {
            PieceKind::Model(m) => (
                "model",
                format!("{} via {}{}", m.model, m.provider, m.effort.as_ref().map(|e| format!(", effort {e}")).unwrap_or_default()),
                format!(
                    "{}{}",
                    m.system.as_ref().map(|s| format!("<p class=mute>System</p><pre>{}</pre>", esc(s))).unwrap_or_default(),
                    format!("<p class=mute>Prompt</p><pre>{}</pre>", esc(&m.prompt))
                ),
            ),
            PieceKind::Agent(m) => (
                "agent",
                format!("{} via {} with tools from {}", m.model, m.provider, m.tools.mcp),
                format!(
                    "{}<p class=mute>Prompt</p><pre>{}</pre>",
                    m.system.as_ref().map(|s| format!("<p class=mute>System</p><pre>{}</pre>", esc(s))).unwrap_or_default(),
                    esc(&m.prompt)
                ),
            ),
            PieceKind::Generator(g) => {
                let params: String = g.params.iter().map(|(k, v)| format!("{k} = {}\n", short(v))).collect();
                let asset = g.asset.as_ref().map(|s| format!("<p class=mute>Writes library asset</p><pre>id = {}\nkind = {}\nproject = {}</pre>", esc(&s.id), esc(&s.kind), esc(&s.project))).unwrap_or_default();
                ("generator", g.generator.clone(), format!("{asset}<p class=mute>Params</p><pre>{}</pre>", esc(&params)))
            }
            PieceKind::Script(s) => ("script", s.command.join(" "), String::new()),
            PieceKind::Call(c) => ("call", format!("runs {}", c.agent), String::new()),
            PieceKind::Map(m) => (
                "map",
                format!("runs {} for each of {}, {} at a time", m.agent, m.over, m.concurrency.unwrap_or(4)),
                String::new(),
            ),
            PieceKind::File(f) => ("file", format!("{} {} ({})", f.action, f.path, f.format), String::new()),
            PieceKind::Approval(r) => (
                "approval",
                format!("reviews {}", r.review.list().join(", ")),
                r.message.as_ref().map(|m| format!("<p class=mute>Message</p><pre>{}</pre>", esc(m))).unwrap_or_default(),
            ),
        };
        out.push_str(&format!(
            "<details class=piece><summary><b>{}</b> <span class=\"tag {kind}\">{kind}</span> <span class=mute>{}</span></summary>{body}</details>",
            esc(&p.id),
            esc(&what)
        ));
    }
    out
}

pub fn page(env: &Environment) -> String {
    let agents = match crate::config::load_lenient(&env.agents_dir).map(|(a, _)| a) {
        Ok(a) => a,
        Err(e) => return format!("<!doctype html><meta charset=utf-8><p>Could not load the agents: {}</p>", esc(&format!("{e:#}"))),
    };
    let mut nav = String::new();
    let mut body = String::new();
    for (path, a) in &agents {
        nav.push_str(&format!("<a href=\"#{0}\">{0}</a>", esc(&a.name)));
        let inputs: String = a
            .inputs
            .iter()
            .map(|i| {
                let opt = if i.required && i.default.is_none() { "" } else { " (optional)" };
                let def = i.default.as_ref().map(|d| format!(", default {}", short(d))).unwrap_or_default();
                format!("<li><b>{}</b>{opt} <span class=mute>{}{}</span> {}</li>", esc(&i.name), esc(&i.ty), esc(&def), esc(&i.description))
            })
            .collect();
        let changelog: String = a.changelog.iter().map(|c| format!("<li>{}</li>", esc(c))).collect();
        let source = std::fs::read_to_string(path).unwrap_or_default();
        body.push_str(&format!(
            r#"<section id="{name}"><h2>{name} <span class=mute>v{version}</span></h2>
<p>{desc}</p>
<div class=graph><pre class=mermaid>{graph}</pre></div>
<h3>Inputs</h3><ul>{inputs}</ul>
<h3>Pieces</h3>{pieces}
<details><summary class=mute>Changelog</summary><ul>{changelog}</ul></details>
<details><summary class=mute>The config file</summary><pre>{source}</pre></details>
</section>"#,
            name = esc(&a.name),
            version = esc(&a.version),
            desc = esc(&a.description),
            graph = esc(&a.mermaid()),
            pieces = piece_rows(a),
            source = esc(&source),
        ));
    }
    format!(
        r#"<!doctype html><html lang=en><head><meta charset=utf-8><meta name=viewport content="width=device-width, initial-scale=1">
<title>Agents</title>
<style>
body{{font:16px/1.5 system-ui,sans-serif;margin:0 auto;padding:14px;max-width:900px;background:#14161a;color:#e8e6e1;overflow-wrap:anywhere;box-sizing:border-box}}
a{{color:#9cc4ff}} h1{{font-size:1.4em;margin:.2em 0}} h2{{margin:1.8em 0 .2em;font-size:1.25em}} h3{{font-size:1em;margin:1em 0 .3em}}
nav{{display:flex;flex-wrap:wrap;gap:8px;margin:10px 0}} nav a{{background:#1e2127;padding:6px 10px;border-radius:8px;text-decoration:none}}
section{{border-top:1px solid #2a2d33}} .mute{{color:#9a9890;font-size:.9em}}
html{{overflow-x:hidden}} .graph{{background:#f4f1ea;border-radius:10px;padding:10px;overflow-x:auto;max-width:100%;box-sizing:border-box}} .graph svg{{max-width:100%!important;height:auto}} .graph pre{{margin:0;background:none;color:#222}}
pre{{white-space:pre-wrap;word-break:break-word;background:#1e2127;padding:8px;border-radius:8px;font-size:.85em}}
details{{margin:6px 0}} summary{{cursor:pointer}} .piece{{background:#1a1c21;border-radius:8px;padding:6px 10px}}
.tag{{font-size:.75em;padding:1px 6px;border-radius:6px;background:#333}} .model{{background:#2c4a7a}} .generator{{background:#2f6b45}} .script{{background:#6b5a2f}} .approval{{background:#7a2c4a}}
ul{{padding-left:20px}}
</style></head><body>
<p><a href="/">← RIDGE</a></p>
<h1>Agents</h1>
<p class=mute>Read from {dir} each time this page loads ({n} agents). View only. Six-sided boxes are approvals, where a run waits for you. Labels on arrows are the conditions.</p>
<nav>{nav}</nav>
{body}
<script type=module>
import mermaid from "https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs";
mermaid.initialize({{startOnLoad:false, theme:"default", securityLevel:"antiscript", flowchart:{{htmlLabels:true}}}});
// One at a time, each with its own id, so diagrams never draw into each other.
const els = [...document.querySelectorAll("pre.mermaid")];
for (let i = 0; i < els.length; i++) {{
  const text = els[i].textContent;
  try {{ const {{ svg }} = await mermaid.render("agent-graph-" + i, text); els[i].innerHTML = svg; }}
  catch (e) {{ els[i].textContent = "Could not draw this graph: " + e.message; }}
}}
</script>
</body></html>"#,
        dir = esc(&env.agents_dir.display().to_string()),
        n = agents.len(),
    )
}
