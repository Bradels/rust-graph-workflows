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

    pub fn append(&self, mut event: Value) -> Result<()> {
        if event.get("ts").is_none() {
            event["ts"] = json!(now());
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
        let mut line = serde_json::to_string(&event)?;
        line.push('\n');
        f.write_all(line.as_bytes())?;
        f.sync_data()?;
        Ok(())
    }

    pub fn events(&self) -> Result<Vec<Value>> {
        let text = std::fs::read_to_string(&self.path)?;
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).with_context(|| format!("bad line in {}", self.path.display())))
            .collect()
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
