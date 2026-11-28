//! Batch: take a prep list, one item per line with its agent, and run each through that agent.
//!
//! A line is `<agent>: key=value | key=value`, e.g.
//!   `voice-line: id=game-steward-greeting | voice=game-steward-voice | text=Welcome, travellers.`
//! A line with no `key=value` pairs (`sound-effect: heavy crypt door grinding open`) is turned into
//! the agent's inputs by a text model, if the environment names one under [batch_model].
//! Lines starting with # are notes. Each item runs until it finishes or pauses for review, so a
//! batch ends with a queue of runs waiting for review.

use crate::engine::Engine;
use crate::pieces::parse_json_reply;
use crate::records::RunLog;
use crate::util::now;
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

pub fn parse_line(line: &str) -> Option<Result<(String, Option<Map<String, Value>>, String)>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let Some((agent, rest)) = line.split_once(':') else {
        return Some(Err(anyhow::anyhow!("no agent name before ':' in {line:?}")));
    };
    let agent = agent.trim().to_string();
    let rest = rest.trim().to_string();
    let parts: Vec<&str> = rest.split(" | ").collect();
    let pairs: Vec<(&str, &str)> = parts.iter().filter_map(|p| p.split_once('=')).collect();
    let looks_like_pairs = !pairs.is_empty()
        && pairs.len() == parts.len()
        && pairs.iter().all(|(k, _)| !k.trim().is_empty() && k.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    if looks_like_pairs {
        let m = pairs.into_iter().map(|(k, v)| (k.trim().to_string(), Value::String(v.trim().to_string()))).collect();
        Some(Ok((agent, Some(m), rest)))
    } else {
        Some(Ok((agent, None, rest)))
    }
}

fn infer_inputs(eng: &Engine, agent: &str, text: &str) -> Result<Map<String, Value>> {
    let bm = eng.env.batch_model.as_ref().context("this line has no key=value pairs and the environment names no [batch_model] to read it")?;
    let (_, a, _) = eng.find_agent(agent)?;
    let schema = serde_json::to_string_pretty(&a.input_schema())?;
    let vars = serde_json::to_string_pretty(&eng.env.vars)?;
    let prompt = format!(
        "Turn one line of a prep list into the inputs for the agent '{agent}' ({}).\n\nInput schema:\n{schema}\n\nShared values (use these for project words and naming):\n{vars}\n\nThe line:\n{text}\n\nAsset ids are lowercase words joined by hyphens, starting with the project word. Reply with only a JSON object of inputs.",
        a.description
    );
    let mut req = crate::providers::TextRequest::new(&bm.model, None, &prompt);
    req.max_tokens = 2000;
    req.effort = Some("low");
    let r = crate::providers::text(eng.env, &bm.provider, &req)?;
    match parse_json_reply(&r.text)? {
        Value::Object(m) => Ok(m),
        _ => bail!("the model did not return an object"),
    }
}

pub fn run(eng: &Engine, list: &str) -> Result<Value> {
    let batch_id = format!("batch-{}", crate::util::new_run_id("prep"));
    let log = RunLog::create(&eng.env.runs_dir, &batch_id)?;
    log.append(json!({"type": "batch_started", "batch_id": batch_id, "list": list}))?;
    let mut items = vec![];
    for (n, line) in list.lines().enumerate() {
        let Some(parsed) = parse_line(line) else { continue };
        let item = match parsed.and_then(|(agent, pairs, text)| {
            let inputs = match pairs {
                Some(p) => p,
                None => infer_inputs(eng, &agent, &text)?,
            };
            Ok((agent, inputs))
        }) {
            Ok((agent, inputs)) => match eng.start(&agent, &inputs, Some(&batch_id)) {
                Ok(s) => json!({"line": n + 1, "agent": agent, "run_id": s["run_id"], "status": s["status"],
                                "assets": s["assets"], "cost": s["cost"]["line"], "review_link": s["review_link"], "error": s["error"]}),
                Err(e) => json!({"line": n + 1, "agent": agent, "status": "not started", "error": format!("{e:#}"), "inputs": inputs}),
            },
            Err(e) => json!({"line": n + 1, "status": "not started", "error": format!("{e:#}"), "text": line}),
        };
        log.append(json!({"type": "item", "item": item}))?;
        items.push(item);
    }
    let build = eng.lib.build().unwrap_or_else(|e| format!("library build failed: {e:#}"));
    let waiting = items.iter().filter(|i| i["status"] == "waiting").count();
    let summary = json!({"batch_id": batch_id, "items": items, "waiting_for_review": waiting, "library_build": build, "finished": now()});
    log.append(json!({"type": "batch_finished", "summary": summary}))?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert!(parse_line("# note").is_none());
        assert!(parse_line("   ").is_none());
        let (a, p, _) = parse_line("voice-line: id=g-x | text=Hello, there. | voice=v").unwrap().unwrap();
        assert_eq!(a, "voice-line");
        let p = p.unwrap();
        assert_eq!(p["text"], "Hello, there.");
        let (_, p, t) = parse_line("sound-effect: a door slams = loud").unwrap().unwrap();
        assert!(p.is_none());
        assert_eq!(t, "a door slams = loud");
        assert!(parse_line("no colon here").unwrap().is_err());
    }
}
