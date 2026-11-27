//! Delivering to a project is its own deliberate step: copy chosen versions out of the
//! library store into a named target. Never done as a side effect of generating.

use crate::engine::Engine;
use crate::library::parse_ref;
use crate::util::{now, sha256_hex};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Write;

pub fn deliver(eng: &Engine, asset: &str, target: &str, name: Option<&str>) -> Result<Value> {
    let (dir, by_kind) = eng.env.deliver.get(target).with_context(|| {
        format!("no delivery target '{target}'. Known: {:?}. Add one under [deliver.{target}] in the environment", eng.env.deliver.keys().collect::<Vec<_>>())
    })?;
    let (id, asked_v) = parse_ref(asset)?;
    let (ver, src, v) = eng.lib.version(asset)?;
    let rec = eng.lib.read(&id)?.context("no record")?;
    if asked_v.is_none() && rec["chosen"].as_u64() != Some(v) {
        bail!("'{id}' has no chosen version; approve one first or name it as {id}@v<N>");
    }
    let bytes = std::fs::read(&src).with_context(|| format!("reading {}", src.display()))?;
    let sha = sha256_hex(&bytes);
    if ver["sha256"].as_str() != Some(sha.as_str()) {
        bail!("{} does not match its recorded sha256; run `library.py verify`", src.display());
    }
    let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("bin");
    let kind = eng.lib.record_kind(&id)?;
    let mut out_dir = dir.clone();
    if *by_kind {
        out_dir = out_dir.join(&kind);
    }
    std::fs::create_dir_all(&out_dir)?;
    let file = format!("{}.{}", name.unwrap_or(&id), ext);
    let dest = out_dir.join(&file);
    std::fs::copy(&src, &dest)?;
    let entry = json!({
        "ts": now(), "asset": format!("{id}@v{v}"), "target": target,
        "to": dest.display().to_string(), "sha256": sha, "bytes": bytes.len(),
        "credit": ver["credit"],
    });
    let log = eng.env.runs_dir.join("deliveries.jsonl");
    std::fs::create_dir_all(&eng.env.runs_dir)?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&log)?;
    writeln!(f, "{}", serde_json::to_string(&entry)?)?;
    Ok(entry)
}
