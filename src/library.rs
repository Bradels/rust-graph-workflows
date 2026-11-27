//! Writing into the asset library: one id per thing, one folder per version, append only.
//!
//! Layout: `assets/store/<id>/v001/<file>` for files and `assets/records/<id>.json` for the
//! record. The tag words allowed are in `keys/tags.json`. This tool edits only records whose
//! `origin.tool` names it.

use crate::util::{now, sha256_hex};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const TOOL_NAME: &str = env!("CARGO_PKG_NAME");

pub struct Library {
    pub root: PathBuf,
    pub python: String,
}

/// What to write for one new version.
pub struct NewVersion<'a> {
    pub ext: &'a str,
    pub bytes: &'a [u8],
    pub mime: &'a str,
    /// ai-generated, downloaded, claude...
    pub source: &'a str,
    /// The record-level licence tag value: provider-terms, cc0, cc-by.
    pub license: &'a str,
    /// Everything else for the version entry: provider, model, request, inputs, cost, credit...
    pub fields: Map<String, Value>,
}

pub struct Asset {
    pub id: String,
    pub name: String,
    pub what: String,
    pub tags: Vec<String>,
    pub made_by: String,
    pub terms: Option<String>,
    pub credit: Option<String>,
    pub file_stem: String,
    pub asked_by: String,
}

#[derive(Debug, Clone)]
pub struct Written {
    pub id: String,
    pub v: u64,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

impl Written {
    pub fn reference(&self) -> String {
        format!("{}@v{}", self.id, self.v)
    }
}

pub fn tool_string() -> String {
    format!("{} {} (git {})", TOOL_NAME, env!("CARGO_PKG_VERSION"), env!("RGW_GIT"))
}

/// `id@v3` -> (id, Some(3)); `id` -> (id, None).
pub fn parse_ref(r: &str) -> Result<(String, Option<u64>)> {
    match r.split_once('@') {
        Some((id, v)) => {
            let n: u64 = v.trim_start_matches('v').parse().with_context(|| format!("bad version in '{r}'"))?;
            Ok((id.to_string(), Some(n)))
        }
        None => Ok((r.to_string(), None)),
    }
}

impl Library {
    pub fn new(root: &Path, python: &str) -> Self {
        Library { root: root.to_path_buf(), python: python.to_string() }
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.root.join("assets").join("records").join(format!("{id}.json"))
    }

    pub fn store_dir(&self, id: &str, v: u64) -> PathBuf {
        self.root.join("assets").join("store").join(id).join(format!("v{v:03}"))
    }

    pub fn read(&self, id: &str) -> Result<Option<Value>> {
        let p = self.record_path(id);
        if !p.exists() {
            return Ok(None);
        }
        let t = std::fs::read_to_string(&p)?;
        Ok(Some(serde_json::from_str(&t).with_context(|| format!("reading {}", p.display()))?))
    }

    /// The version entry and its file path.
    pub fn version(&self, reference: &str) -> Result<(Value, PathBuf, u64)> {
        let (id, v) = parse_ref(reference)?;
        let rec = self.read(&id)?.with_context(|| format!("no library record '{id}'"))?;
        let v = match v {
            Some(v) => v,
            None => rec["chosen"].as_u64().with_context(|| format!("'{id}' has no chosen version yet; name one as {id}@v<N>"))?,
        };
        let ver = rec["versions"]
            .as_array()
            .and_then(|vs| vs.iter().find(|x| x["v"].as_u64() == Some(v)))
            .with_context(|| format!("'{id}' has no v{v}"))?
            .clone();
        let file = ver["file"].as_str().context("version has no file")?;
        let path = self.root.join("assets").join("store").join(&id).join(file);
        Ok((ver, path, v))
    }

    pub fn record_kind(&self, id: &str) -> Result<String> {
        let rec = self.read(id)?.with_context(|| format!("no library record '{id}'"))?;
        Ok(rec["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str())
            .find_map(|t| t.strip_prefix("kind:").map(String::from))
            .unwrap_or_else(|| "other".into()))
    }

    pub fn check_tags(&self, tags: &[String]) -> Result<()> {
        let p = self.root.join("keys").join("tags.json");
        let t: Value = serde_json::from_str(&std::fs::read_to_string(&p)?)?;
        for tag in tags {
            let (f, v) = tag.split_once(':').with_context(|| format!("tag '{tag}' is not facet:value"))?;
            let facet = &t["facets"][f];
            if facet.is_null() {
                bail!("tag '{tag}': unknown facet '{f}' (see {})", p.display());
            }
            if facet["values"][v].is_null() {
                if facet["open"].as_bool() == Some(true) {
                    bail!("tag '{tag}': '{v}' is not in {} yet. Add it there, with what it means, before using it", p.display());
                }
                bail!("tag '{tag}': '{v}' is not allowed (the '{f}' facet is closed)");
            }
        }
        Ok(())
    }

    fn lock(&self, id: &str) -> Result<LockGuard> {
        let p = self.record_path(id).with_extension("json.lock");
        let start = Instant::now();
        loop {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(_) => return Ok(LockGuard(p)),
                Err(_) if start.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => bail!("record '{id}' is locked ({}): {e}", p.display()),
            }
        }
    }

    fn write_record(&self, id: &str, rec: &Value) -> Result<()> {
        let p = self.record_path(id);
        let tmp = p.with_extension("json.tmp");
        let mut text = serde_json::to_string_pretty(rec)?;
        text.push('\n');
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &p).with_context(|| format!("replacing {}", p.display()))?;
        Ok(())
    }

    fn ensure_ours(&self, rec: &Value, id: &str) -> Result<()> {
        let tool = rec["origin"]["tool"].as_str().unwrap_or("");
        if !tool.starts_with(TOOL_NAME) {
            bail!("library record '{id}' was not made by {TOOL_NAME} (origin.tool is {tool:?}); it is read only. Use a new id.");
        }
        Ok(())
    }

    /// Write the file, then add a version to the record (creating it if new).
    pub fn add_version(&self, asset: &Asset, nv: NewVersion) -> Result<Written> {
        if !crate::config::valid_name(&asset.id) {
            bail!("asset id '{}' must be lowercase words joined by hyphens", asset.id);
        }
        let mut tags = asset.tags.clone();
        for t in [format!("source:{}", nv.source), format!("license:{}", nv.license)] {
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        self.check_tags(&tags)?;
        std::fs::create_dir_all(self.root.join("assets").join("records"))?;
        let _lock = self.lock(&asset.id)?;

        let mut rec = match self.read(&asset.id)? {
            Some(r) => {
                self.ensure_ours(&r, &asset.id)?;
                r
            }
            None => {
                let mut all = tags.clone();
                all.push("state:draft".into());
                all.push("care:undecided".into());
                let mut origin = json!({
                    "made_by": asset.made_by,
                    "tool": tool_string(),
                    "asked_by": asset.asked_by,
                });
                if let Some(t) = &asset.terms {
                    origin["terms"] = json!(t);
                }
                if let Some(c) = &asset.credit {
                    origin["credit"] = json!(c);
                }
                json!({"id": asset.id, "name": asset.name, "what": asset.what, "tags": all,
                       "origin": origin, "versions": [], "chosen": null})
            }
        };
        // New source or licence words join the record's tags (a sourced v1, a generated v2).
        let rec_tags = rec["tags"].as_array_mut().context("record tags")?;
        for t in &tags {
            if !rec_tags.iter().any(|x| x.as_str() == Some(t)) {
                rec_tags.push(json!(t));
            }
        }
        if asset.credit.is_some() && rec["origin"]["credit"].is_null() {
            rec["origin"]["credit"] = json!(asset.credit);
        }

        let versions = rec["versions"].as_array().cloned().unwrap_or_default();
        let v = versions.iter().filter_map(|x| x["v"].as_u64()).max().unwrap_or(0) + 1;
        let file_name = format!("{}.{}", asset.file_stem, nv.ext);
        let dir = self.store_dir(&asset.id, v);
        if dir.exists() && std::fs::read_dir(&dir)?.next().is_some() {
            bail!("{} already has files; the library is append only", dir.display());
        }
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(&file_name);
        // create_new: never overwrite.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)
                .with_context(|| format!("writing {}", path.display()))?;
            f.write_all(nv.bytes)?;
        }
        let sha = sha256_hex(nv.bytes);
        let mut entry = Map::new();
        entry.insert("v".into(), json!(v));
        entry.insert("file".into(), json!(format!("v{v:03}/{file_name}")));
        entry.insert("sha256".into(), json!(sha));
        entry.insert("bytes".into(), json!(nv.bytes.len()));
        entry.insert("mime".into(), json!(nv.mime));
        entry.insert("created".into(), json!(now()));
        entry.insert("source".into(), json!(nv.source));
        for (k, x) in nv.fields {
            entry.insert(k, x);
        }
        // Say what feedback this answers: the newest feedback with words, on the version before.
        if !entry.contains_key("from_feedback") {
            if let Some(prev) = versions.iter().rev().find(|x| x["feedback"].as_array().map(|f| !f.is_empty()).unwrap_or(false)) {
                let fb = prev["feedback"].as_array().unwrap();
                if let Some(last) = fb.iter().rev().find(|f| f["text"].as_str().map(|t| !t.is_empty()).unwrap_or(false)) {
                    entry.insert("from_feedback".into(), json!(format!("v{:03}: {}", prev["v"].as_u64().unwrap_or(0), last["text"].as_str().unwrap())));
                }
            }
        }
        rec["versions"].as_array_mut().unwrap().push(Value::Object(entry));
        self.write_record(&asset.id, &rec)?;
        Ok(Written { id: asset.id.clone(), v, path, sha256: sha, bytes: nv.bytes.len() as u64 })
    }

    /// Put the reviewer's answer on the version it is about.
    pub fn add_feedback(&self, id: &str, v: u64, by: &str, verdict: &str, text: Option<&str>) -> Result<()> {
        let _lock = self.lock(id)?;
        let mut rec = self.read(id)?.with_context(|| format!("no record '{id}'"))?;
        self.ensure_ours(&rec, id)?;
        let ver = rec["versions"]
            .as_array_mut()
            .and_then(|vs| vs.iter_mut().find(|x| x["v"].as_u64() == Some(v)))
            .with_context(|| format!("'{id}' has no v{v}"))?;
        let mut fb = json!({"ts": now(), "by": by, "verdict": verdict});
        if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
            fb["text"] = json!(t.trim());
        }
        match ver["feedback"].as_array_mut() {
            Some(a) => a.push(fb),
            None => ver["feedback"] = json!([fb]),
        }
        self.write_record(id, &rec)
    }

    /// The reviewer picked this version: chosen, state:kept, care:keep.
    pub fn choose(&self, id: &str, v: u64) -> Result<()> {
        let _lock = self.lock(id)?;
        let mut rec = self.read(id)?.with_context(|| format!("no record '{id}'"))?;
        self.ensure_ours(&rec, id)?;
        rec["chosen"] = json!(v);
        let tags: Vec<Value> = rec["tags"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|t| {
                let s = t.as_str().unwrap_or("");
                !s.starts_with("state:") && !s.starts_with("care:")
            })
            .chain([json!("state:kept"), json!("care:keep")])
            .collect();
        rec["tags"] = Value::Array(tags);
        self.write_record(id, &rec)
    }

    fn run_tool(&self, cmd: &str) -> Result<(bool, String)> {
        let script = self.root.join("tools").join("library.py");
        let out = std::process::Command::new(&self.python)
            .arg(&script)
            .arg(cmd)
            .output()
            .with_context(|| format!("running {} {}", self.python, script.display()))?;
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        Ok((out.status.success(), text.trim().to_string()))
    }

    /// The library's own check. Returns its last line and any problems that mention these ids.
    pub fn check(&self, ids: &[String]) -> Result<Value> {
        let (ok, text) = self.run_tool("check")?;
        let summary = text.lines().last().unwrap_or("").to_string();
        let ours: Vec<&str> = text
            .lines()
            .filter(|l| ids.iter().any(|id| l.contains(id.as_str())))
            .collect();
        Ok(json!({"ok": ok, "summary": summary, "problems_with_these_assets": ours}))
    }

    pub fn build(&self) -> Result<String> {
        let (_, text) = self.run_tool("build")?;
        Ok(text.lines().last().unwrap_or("").to_string())
    }
}

struct LockGuard(PathBuf);
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
