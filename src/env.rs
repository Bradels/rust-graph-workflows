//! The environment: the keys, tools and data an agent runs with, and which agents are loaded.
//!
//! One TOML file, kept outside this repository with the person's own agent configs. Paths in it
//! are relative to the file's folder unless absolute. Key values are read from `.env` files and
//! never written anywhere.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvFile {
    name: String,
    #[serde(default = "default_agents")]
    agents_dir: String,
    #[serde(default = "default_runs")]
    runs_dir: String,
    library: String,
    /// Optional: an S3 bucket that holds the library, so every machine shares it.
    #[serde(default)]
    library_bucket: Option<LibraryBucket>,
    #[serde(default)]
    library_python: Option<String>,
    /// Who asks for things and answers reviews, for library records.
    #[serde(default = "default_asked_by")]
    asked_by: String,
    #[serde(default)]
    key_files: Vec<String>,
    /// Role -> key name, e.g. elevenlabs = "ELEVENLABS_API_KEY". Only these keys are loaded.
    #[serde(default)]
    keys: BTreeMap<String, String>,
    /// Values every template can read as `vars.<name>`.
    #[serde(default)]
    vars: Map<String, Value>,
    /// Text files every template can read as `vars.<name>`.
    #[serde(default)]
    var_files: BTreeMap<String, String>,
    #[serde(default)]
    limits: Limits,
    /// Provider -> words for `origin.terms` in library records.
    #[serde(default)]
    terms: BTreeMap<String, String>,
    /// Model id -> USD per million tokens, for providers that do not report cost.
    #[serde(default)]
    prices: BTreeMap<String, Price>,
    /// Named places that chosen assets can be delivered to.
    #[serde(default)]
    deliver: BTreeMap<String, DeliverTarget>,
    #[serde(default)]
    serve: Serve,
    /// Default model for turning a free-text prep line into agent inputs.
    #[serde(default)]
    batch_model: Option<BatchModel>,
    /// Review from a phone through a folder-based form server: a form per paused run.
    #[serde(default)]
    review: Option<ReviewFile>,
}

/// The library in an S3 bucket. The bucket's `<prefix>/` mirrors the library folder, and the
/// folder named by `library` becomes this machine's working copy of it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryBucket {
    pub name: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    /// The bucket's region; otherwise AWS's usual settings decide.
    #[serde(default)]
    pub region: Option<String>,
    /// A named AWS profile; otherwise AWS's usual credential chain (env, login, SSO, EC2 role).
    #[serde(default)]
    pub profile: Option<String>,
}
fn default_prefix() -> String {
    "library".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewFile {
    /// The form server's data folder (forms/, answers/, downloads/).
    forms_data: String,
    /// The form server's address, e.g. https://my-pc.example.net
    base_url: String,
}

#[derive(Debug, Clone)]
pub struct Review {
    pub forms_data: PathBuf,
    pub base_url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Refuse ElevenLabs calls once this environment has spent this many characters (its ledger).
    pub elevenlabs_budget_characters: Option<u64>,
    /// Count the budget from this time (RFC 3339), using ElevenLabs' usage statistics.
    pub elevenlabs_budget_since: Option<String>,
    /// Also refuse once the account's own count for the period reaches this.
    pub elevenlabs_stop_at_characters: Option<u64>,
    /// Refuse to start a model or generator call once a run has spent this much (known USD).
    pub run_usd: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverTarget {
    pub path: String,
    /// Put each kind in its own subfolder (sound/, voice/, image/...).
    #[serde(default = "yes")]
    pub by_kind: bool,
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Serve {
    #[serde(default = "default_port")]
    pub port: u16,
}
impl Default for Serve {
    fn default() -> Self {
        Serve { port: default_port() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchModel {
    pub provider: String,
    pub model: String,
}

fn default_agents() -> String {
    "agents".into()
}
fn default_runs() -> String {
    "runs".into()
}
fn default_asked_by() -> String {
    "owner".into()
}
fn default_port() -> u16 {
    7310
}

#[derive(Debug, Clone)]
pub struct Environment {
    pub name: String,
    pub file: PathBuf,
    pub dir: PathBuf,
    pub agents_dir: PathBuf,
    pub runs_dir: PathBuf,
    pub library: PathBuf,
    pub library_bucket: Option<LibraryBucket>,
    pub library_python: String,
    pub asked_by: String,
    pub vars: Map<String, Value>,
    pub limits: Limits,
    pub terms: BTreeMap<String, String>,
    pub prices: BTreeMap<String, Price>,
    pub deliver: BTreeMap<String, (PathBuf, bool)>,
    pub serve: Serve,
    pub batch_model: Option<BatchModel>,
    pub review: Option<Review>,
    keys: BTreeMap<String, String>,
}

impl Environment {
    pub fn load(file: &Path) -> Result<Environment> {
        let file = std::path::absolute(file)?;
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("reading environment {}", file.display()))?;
        let f: EnvFile = toml::from_str(&text).with_context(|| format!("in {}", file.display()))?;
        let dir = file.parent().unwrap().to_path_buf();
        let rel = |p: &str| -> PathBuf {
            let p = PathBuf::from(if cfg!(windows) { p.replace('/', "\\") } else { p.to_string() });
            if p.is_absolute() { p } else { dir.join(p) }
        };

        // Keys: read only the names the environment asks for, from the files it lists.
        let mut found = BTreeMap::new();
        for kf in &f.key_files {
            let path = rel(kf);
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading key file {}", path.display()))?;
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    found.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
                }
            }
        }
        let mut keys = BTreeMap::new();
        for (role, name) in &f.keys {
            match found.get(name).or(std::env::var(name).ok().as_ref()) {
                Some(v) if !v.is_empty() => {
                    keys.insert(role.clone(), v.clone());
                }
                _ => {} // reported when a piece needs it
            }
        }

        let mut vars = f.vars.clone();
        for (name, path) in &f.var_files {
            let p = rel(path);
            let t = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
            vars.insert(name.clone(), Value::String(t.trim().to_string()));
        }

        Ok(Environment {
            name: f.name,
            agents_dir: rel(&f.agents_dir),
            runs_dir: rel(&f.runs_dir),
            library: rel(&f.library),
            library_bucket: f.library_bucket.map(|mut b| {
                b.prefix = b.prefix.trim_matches('/').to_string();
                b
            }),
            library_python: f.library_python.unwrap_or_else(|| "python".into()),
            asked_by: f.asked_by,
            vars,
            limits: f.limits,
            terms: f.terms,
            prices: f.prices,
            deliver: f.deliver.into_iter().map(|(k, t)| (k, (rel(&t.path), t.by_kind))).collect(),
            serve: f.serve,
            batch_model: f.batch_model,
            review: f.review.map(|r| Review { forms_data: rel(&r.forms_data), base_url: r.base_url.trim_end_matches('/').to_string() }),
            keys,
            dir,
            file,
        })
    }

    /// Find the environment file: the flag, then RGW_ENV, then ./environment.toml.
    pub fn locate(flag: Option<&Path>) -> Result<PathBuf> {
        if let Some(p) = flag {
            return Ok(p.to_path_buf());
        }
        if let Ok(p) = std::env::var("RGW_ENV") {
            return Ok(PathBuf::from(p));
        }
        let here = PathBuf::from("environment.toml");
        if here.exists() {
            return Ok(here);
        }
        bail!("no environment: pass --env <file>, set RGW_ENV, or run where environment.toml is")
    }

    pub fn key(&self, role: &str) -> Result<&str> {
        match self.keys.get(role) {
            Some(k) => Ok(k),
            None => bail!(
                "no key for '{role}': add `{role} = \"<KEY NAME>\"` under [keys] in {} and make sure a key file has it",
                self.file.display()
            ),
        }
    }

    pub fn has_key(&self, role: &str) -> bool {
        self.keys.contains_key(role)
    }

    /// Every key value, so error text can be scrubbed before it is shown or recorded.
    pub fn scrub(&self, text: &str) -> String {
        let mut t = text.to_string();
        for v in self.keys.values() {
            if v.len() >= 8 {
                t = t.replace(v.as_str(), "<key>");
            }
        }
        t
    }
}
