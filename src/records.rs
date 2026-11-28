//! Step records, kept forever: one JSON line per event, one file per run.
//!
//! `runs/<yyyymm>/<run id>.jsonl` holds the run's start (agent, config version, inputs), a record
//! after every step (resolved prompt, inputs, outputs, model, cost, time, assets made), pauses,
//! answers and the finish. Replaying the file rebuilds the run, which is how a paused run resumes.
//! `configs/<sha256>.toml` keeps the exact config text each run used.

use crate::util::now;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct RunLog {
    pub path: PathBuf,
}

pub fn runs_root(dir: &Path) -> PathBuf {
    dir.join("runs")
}

fn month_dir(dir: &Path, run_id: &str) -> PathBuf {
    runs_root(dir).join(run_id.get(..6).unwrap_or("other"))
}

impl RunLog {
    pub fn create(dir: &Path, run_id: &str) -> Result<RunLog> {
        let d = month_dir(dir, run_id);
        std::fs::create_dir_all(&d)?;
        let path = d.join(format!("{run_id}.jsonl"));
        if path.exists() {
            bail!("run {run_id} already exists");
        }
        Ok(RunLog { path })
    }

    pub fn open(dir: &Path, run_id: &str) -> Result<RunLog> {
        if run_id.contains(['/', '\\', '.']) {
            bail!("bad run id '{run_id}'");
        }
        let path = month_dir(dir, run_id).join(format!("{run_id}.jsonl"));
        if !path.exists() {
            bail!("no run '{run_id}' (looked in {})", path.display());
        }
        Ok(RunLog { path })
    }

    /// `<runs_dir>/blobs`: long texts kept once, by sha256.
    fn blobs(&self) -> PathBuf {
        let runs_dir = self.path.parent().and_then(|p| p.parent()).and_then(|p| p.parent()).unwrap_or(Path::new("."));
        runs_dir.join("blobs")
    }

    pub fn append(&self, mut event: Value) -> Result<()> {
        if event.get("ts").is_none() {
            event["ts"] = json!(now());
        }
        externalize(&mut event, &self.blobs())?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
        let mut line = serde_json::to_string(&event)?;
        line.push('\n');
        f.write_all(line.as_bytes())?;
        f.sync_data()?;
        Ok(())
    }

    /// Every event, with long texts read back from the blobs.
    pub fn events(&self) -> Result<Vec<Value>> {
        let text = std::fs::read_to_string(&self.path)?;
        let blobs = self.blobs();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let mut v: Value = serde_json::from_str(l).with_context(|| format!("bad line in {}", self.path.display()))?;
                internalize(&mut v, &blobs)?;
                Ok(v)
            })
            .collect()
    }

    /// The first event only (the start), without reading the rest of the file.
    pub fn first_event(&self) -> Result<Value> {
        use std::io::BufRead;
        let f = std::fs::File::open(&self.path)?;
        let mut line = String::new();
        std::io::BufReader::new(f).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }

    /// Only one process advances a run at a time.
    pub fn lock(&self) -> Result<RunLock> {
        let p = self.path.with_extension("lock");
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => Ok(RunLock(p)),
            Err(_) => bail!("run is busy (another process is advancing it). If nothing is, delete {}", p.display()),
        }
    }
}

pub struct RunLock(PathBuf);
impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Texts this long or longer are kept once in `blobs/<sha256>.txt` and recorded as
/// `{"$blob": sha256, "bytes": n}`. A text used by many runs (a long prompt) is stored once.
pub const BLOB_MIN_BYTES: usize = 8 * 1024;

fn externalize(v: &mut Value, dir: &Path) -> Result<()> {
    match v {
        Value::String(s) if s.len() >= BLOB_MIN_BYTES => {
            let sha = crate::util::sha256_hex(s.as_bytes());
            let p = dir.join(format!("{sha}.txt"));
            if !p.exists() {
                std::fs::create_dir_all(dir)?;
                let tmp = dir.join(format!("{sha}.{}.tmp", uuid::Uuid::new_v4().simple()));
                std::fs::write(&tmp, s.as_bytes())?;
                if std::fs::rename(&tmp, &p).is_err() {
                    let _ = std::fs::remove_file(&tmp); // another run wrote the same text first
                }
            }
            *v = json!({"$blob": sha, "bytes": s.len()});
        }
        Value::Array(a) => {
            for x in a {
                externalize(x, dir)?;
            }
        }
        Value::Object(o) => {
            for (_, x) in o.iter_mut() {
                externalize(x, dir)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn internalize(v: &mut Value, dir: &Path) -> Result<()> {
    match v {
        Value::Object(o) if o.len() == 2 && o.contains_key("$blob") && o.contains_key("bytes") => {
            let sha = o["$blob"].as_str().unwrap_or("").to_string();
            if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("bad blob reference {sha:?}");
            }
            let p = dir.join(format!("{sha}.txt"));
            let text = std::fs::read_to_string(&p).with_context(|| format!("blob {} is missing", p.display()))?;
            *v = Value::String(text);
        }
        Value::Array(a) => {
            for x in a {
                internalize(x, dir)?;
            }
        }
        Value::Object(o) => {
            for (_, x) in o.iter_mut() {
                internalize(x, dir)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn save_config(dir: &Path, sha: &str, text: &str) -> Result<()> {
    let d = dir.join("configs");
    std::fs::create_dir_all(&d)?;
    let p = d.join(format!("{sha}.toml"));
    if !p.exists() {
        std::fs::write(p, text)?;
    }
    Ok(())
}

pub fn load_config(dir: &Path, sha: &str) -> Result<String> {
    let p = dir.join("configs").join(format!("{sha}.toml"));
    std::fs::read_to_string(&p).with_context(|| format!("config snapshot {} is missing", p.display()))
}

/// Every run file, newest first.
pub fn all_runs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    let root = runs_root(dir);
    if !root.exists() {
        return Ok(out);
    }
    for m in std::fs::read_dir(root)? {
        let m = m?.path();
        if m.is_dir() {
            for f in std::fs::read_dir(m)? {
                let f = f?.path();
                if f.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    out.push(f);
                }
            }
        }
    }
    out.sort();
    out.reverse();
    Ok(out)
}
