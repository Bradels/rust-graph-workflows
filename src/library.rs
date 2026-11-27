//! Writing into the asset library: one id per thing, one folder per version, append only.
//!
//! Layout: `assets/store/<id>/v001/<file>` for files and `assets/records/<id>.json` for the
//! record. The tag words allowed are in `keys/tags.json`. This tool edits only records whose
//! `origin.tool` names it.
//!
//! With a library bucket (`[library_bucket]` in the environment), the bucket's `<prefix>/` holds
//! the library with exactly the same layout, and it is the truth: records and files are written
//! there first, under conditions that stop two machines overwriting each other, and then copied
//! into the local folder, which is this machine's working copy. `rgw library pull` and `push`
//! keep the rest of the folder in step. `.well-sync.json` in the folder remembers what was last
//! synced, so a local edit that has not been pushed is never overwritten.

use crate::bucket::{Bucket, Cond, Put};
use crate::env::LibraryBucket;
use crate::util::{now, sha256_hex};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const TOOL_NAME: &str = env!("CARGO_PKG_NAME");
const SYNC_FILE: &str = ".well-sync.json";

pub struct Library {
    pub root: PathBuf,
    pub python: String,
    well: Option<Well>,
}

/// The library's bucket and the prefix its library folder sits under.
struct Well {
    bucket: Bucket,
    prefix: String,
}

impl Well {
    fn key(&self, rel: &str) -> String {
        if self.prefix.is_empty() { rel.to_string() } else { format!("{}/{}", self.prefix, rel) }
    }
    fn rel<'a>(&self, key: &'a str) -> Option<&'a str> {
        if self.prefix.is_empty() { Some(key) } else { key.strip_prefix(self.prefix.as_str())?.strip_prefix('/') }
    }
    fn url(&self, rel: &str) -> String {
        format!("s3://{}/{}", self.bucket.name, self.key(rel))
    }
    fn meta(&self, sha: &str) -> Vec<(&'static str, String)> {
        vec![("sha256", sha.to_string()), ("written-by", tool_string()), ("host", crate::bucket::host())]
    }
}

/// What the working copy last agreed with the bucket on.
#[derive(Default, Serialize, Deserialize)]
struct SyncState {
    #[serde(default)]
    about: String,
    /// path in the library -> sha256 of the content both sides had at the last sync.
    #[serde(default)]
    synced: BTreeMap<String, String>,
    /// Stored files known to be in the bucket (path -> bytes), downloaded here or not.
    #[serde(default)]
    in_well: BTreeMap<String, u64>,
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

fn record_rel(id: &str) -> String {
    format!("assets/records/{id}.json")
}
fn store_rel(id: &str, file: &str) -> String {
    format!("assets/store/{id}/{file}")
}
const TAGS_REL: &str = "keys/tags.json";

/// Files that are part of the shared library. Generated views and catalogue, sync state, locks
/// and temporary files stay on each machine.
fn shared(rel: &str) -> bool {
    !(rel.starts_with("views/")
        || rel == "assets/catalog.md"
        || rel.split('/').any(|part| part.starts_with('.') || part == "__pycache__")
        || rel.ends_with(".lock")
        || rel.ends_with(".tmp")
        || rel.ends_with(".pyc"))
}

fn is_store(rel: &str) -> bool {
    rel.starts_with("assets/store/")
}

fn mime_for(rel: &str) -> &'static str {
    match rel.rsplit('.').next().unwrap_or("") {
        "json" => "application/json",
        "md" => "text/markdown; charset=utf-8",
        "py" | "txt" | "toml" | "jsonl" => "text/plain; charset=utf-8",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

/// Replace a file without ever leaving half of it.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn record_text(rec: &Value) -> Result<Vec<u8>> {
    let mut text = serde_json::to_string_pretty(rec)?;
    text.push('\n');
    Ok(text.into_bytes())
}

fn lock_file(p: PathBuf, what: &str) -> Result<LockGuard> {
    let start = Instant::now();
    loop {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => return Ok(LockGuard(p)),
            Err(_) if start.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => bail!("{what} is locked ({}): {e}", p.display()),
        }
    }
}

impl Library {
    pub fn new(root: &Path, python: &str, bucket: Option<&LibraryBucket>) -> Self {
        let well = bucket.map(|b| Well {
            bucket: Bucket::connect(&b.name, b.region.as_deref(), b.profile.as_deref()),
            prefix: b.prefix.clone(),
        });
        Library { root: root.to_path_buf(), python: python.to_string(), well }
    }

    fn local(&self, rel: &str) -> PathBuf {
        rel.split('/').fold(self.root.clone(), |p, part| p.join(part))
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.local(&record_rel(id))
    }

    pub fn store_dir(&self, id: &str, v: u64) -> PathBuf {
        self.local(&store_rel(id, &format!("v{v:03}")))
    }

    // ---- sync state ------------------------------------------------------------------------

    fn with_state<T>(&self, f: impl FnOnce(&mut SyncState) -> Result<T>) -> Result<T> {
        let p = self.root.join(SYNC_FILE);
        let _lock = lock_file(self.root.join(format!("{SYNC_FILE}.lock")), "the library's sync state")?;
        let mut st: SyncState = match std::fs::read_to_string(&p) {
            Ok(t) => serde_json::from_str(&t).with_context(|| format!("reading {}", p.display()))?,
            Err(_) => SyncState::default(),
        };
        let out = f(&mut st)?;
        st.about = "What this working copy last agreed with the library bucket on: path -> sha256 (synced), \
                    and stored files known to be in the bucket (in_well, path -> bytes). Written by rgw; \
                    read by tools/library.py. If deleted, the next pull rebuilds it, but local edits made \
                    since the last sync are then reported as conflicts instead of pushed."
            .into();
        write_atomic(&p, &serde_json::to_vec_pretty(&st)?)?;
        Ok(out)
    }

    /// Copy a bucket file into the working copy, unless the local file has edits that were never
    /// synced. Returns false when it left the local file alone for that reason.
    fn mirror(&self, rel: &str, bytes: &[u8]) -> Result<bool> {
        let sha = sha256_hex(bytes);
        let p = self.local(rel);
        self.with_state(|st| {
            if let Ok(old) = std::fs::read(&p) {
                let local = sha256_hex(&old);
                if local != sha {
                    if st.synced.get(rel) != Some(&local) {
                        return Ok(false);
                    }
                    write_atomic(&p, bytes)?;
                }
            } else {
                write_atomic(&p, bytes)?;
            }
            st.synced.insert(rel.to_string(), sha.clone());
            if is_store(rel) {
                st.in_well.insert(rel.to_string(), bytes.len() as u64);
            }
            Ok(true)
        })
    }

    // ---- reading ---------------------------------------------------------------------------

    fn read_well(&self, w: &Well, id: &str) -> Result<Option<(Value, String)>> {
        let rel = record_rel(id);
        match w.bucket.get(&w.key(&rel))? {
            None => Ok(None),
            Some(o) => {
                let rec: Value = serde_json::from_slice(&o.bytes).with_context(|| format!("reading {}", w.url(&rel)))?;
                self.mirror(&rel, &o.bytes)?;
                Ok(Some((rec, o.etag)))
            }
        }
    }

    fn read_local(&self, id: &str) -> Result<Option<Value>> {
        let p = self.record_path(id);
        if !p.exists() {
            return Ok(None);
        }
        let t = std::fs::read_to_string(&p)?;
        Ok(Some(serde_json::from_str(&t).with_context(|| format!("reading {}", p.display()))?))
    }

    /// The record: from the bucket when there is one (falling back to a record only this machine
    /// has, for reading), otherwise from the folder.
    pub fn read(&self, id: &str) -> Result<Option<Value>> {
        if let Some(w) = &self.well {
            if let Some((rec, _)) = self.read_well(w, id)? {
                return Ok(Some(rec));
            }
        }
        self.read_local(id)
    }

    /// The version entry and its file path on this machine (downloaded from the bucket if needed).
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
        let rel = store_rel(&id, file);
        let path = self.local(&rel);
        if let Some(w) = &self.well {
            let size_ok = std::fs::metadata(&path).map(|m| Some(m.len()) == ver["bytes"].as_u64()).unwrap_or(false);
            if !size_ok {
                if path.exists() {
                    bail!("{} differs from its record; the library never overwrites a stored file. Look at it, then move it aside", path.display());
                }
                let o = w.bucket.get(&w.key(&rel))?.with_context(|| format!("{id}@v{v}: {} is missing", w.url(&rel)))?;
                if ver["sha256"].as_str() != Some(sha256_hex(&o.bytes).as_str()) {
                    bail!("{} does not match the sha256 in its record", w.url(&rel));
                }
                self.mirror(&rel, &o.bytes)?;
            }
        }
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

    /// The tag vocabulary: the bucket's when there is one, so every machine uses the same words.
    fn tags_vocabulary(&self) -> Result<(Value, String)> {
        if let Some(w) = &self.well {
            let o = w.bucket.get(&w.key(TAGS_REL))?.with_context(|| {
                format!("{} is missing: run `rgw library push` from a machine whose library has it", w.url(TAGS_REL))
            })?;
            self.mirror(TAGS_REL, &o.bytes)?;
            return Ok((serde_json::from_slice(&o.bytes)?, w.url(TAGS_REL)));
        }
        let p = self.local(TAGS_REL);
        Ok((serde_json::from_str(&std::fs::read_to_string(&p)?)?, p.display().to_string()))
    }

    pub fn check_tags(&self, tags: &[String]) -> Result<()> {
        let (t, from) = self.tags_vocabulary()?;
        for tag in tags {
            let (f, v) = tag.split_once(':').with_context(|| format!("tag '{tag}' is not facet:value"))?;
            let facet = &t["facets"][f];
            if facet.is_null() {
                bail!("tag '{tag}': unknown facet '{f}' (see {from})");
            }
            if facet["values"][v].is_null() {
                if facet["open"].as_bool() == Some(true) {
                    bail!("tag '{tag}': '{v}' is not in {from} yet. Add it there, with what it means, before using it");
                }
                bail!("tag '{tag}': '{v}' is not allowed (the '{f}' facet is closed)");
            }
        }
        Ok(())
    }

    // ---- writing ---------------------------------------------------------------------------

    fn lock(&self, id: &str) -> Result<LockGuard> {
        std::fs::create_dir_all(self.local("assets/records"))?;
        lock_file(self.record_path(id).with_extension("json.lock"), &format!("record '{id}'"))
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
        let _lock = self.lock(&asset.id)?;
        match &self.well {
            Some(w) => self.add_version_well(w, asset, nv, &tags),
            None => self.add_version_local(asset, nv, &tags),
        }
    }

    fn add_version_local(&self, asset: &Asset, nv: NewVersion, tags: &[String]) -> Result<Written> {
        let mut rec = match self.read_local(&asset.id)? {
            Some(r) => {
                self.ensure_ours(&r, &asset.id)?;
                r
            }
            None => new_record(asset, tags),
        };
        merge_asset(&mut rec, asset, tags)?;
        let v = next_version(&rec);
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
        push_version(&mut rec, v, &file_name, &sha, &nv, nv.fields.clone());
        write_atomic(&self.record_path(&asset.id), &record_text(&rec)?)?;
        Ok(Written { id: asset.id.clone(), v, path, sha256: sha, bytes: nv.bytes.len() as u64 })
    }

    /// The bucket is the truth. Claim the version by writing its file only if nothing is there
    /// yet, then write the record only if it is unchanged since it was read; retry on a clash.
    fn add_version_well(&self, w: &Well, asset: &Asset, nv: NewVersion, tags: &[String]) -> Result<Written> {
        let id = &asset.id;
        let file_name = format!("{}.{}", asset.file_stem, nv.ext);
        let sha = sha256_hex(nv.bytes);
        let file_rel = |v: u64| store_rel(id, &format!("v{v:03}/{file_name}"));
        let mut claimed: Option<u64> = None;
        let start = Instant::now();
        let rec = loop {
            if start.elapsed() > Duration::from_secs(60) {
                bail!(
                    "gave up adding a version to '{id}' after a minute of clashes with another writer{}",
                    claimed.map(|v| format!("; v{v:03} was stored at {} but is not in the record", w.url(&file_rel(v)))).unwrap_or_default()
                );
            }
            let (mut rec, cond) = match self.read_well(w, id)? {
                Some((r, etag)) => {
                    self.ensure_ours(&r, id)?;
                    (r, Cond::Match(etag))
                }
                None => {
                    if self.record_path(id).exists() {
                        bail!("'{id}' has a record in this machine's library but not in the bucket. Run `rgw library push` first, so nothing is lost");
                    }
                    (new_record(asset, tags), Cond::New)
                }
            };
            merge_asset(&mut rec, asset, tags)?;
            let v = match claimed {
                Some(v) => {
                    if next_version(&rec) != v {
                        bail!("'{id}' changed under this write: v{v:03} is stored at {} but the record now expects v{:03}", w.url(&file_rel(v)), next_version(&rec));
                    }
                    v
                }
                None => {
                    let v = next_version(&rec);
                    match w.bucket.put(&w.key(&file_rel(v)), nv.bytes.to_vec(), nv.mime, Cond::New, &w.meta(&sha))? {
                        Put::Written => {
                            claimed = Some(v);
                            v
                        }
                        Put::Conflict => {
                            // Another machine is writing this version; wait for its record.
                            std::thread::sleep(Duration::from_millis(800));
                            continue;
                        }
                    }
                }
            };
            push_version(&mut rec, v, &file_name, &sha, &nv, nv.fields.clone());
            let text = record_text(&rec)?;
            let text_sha = sha256_hex(&text);
            match w.bucket.put(&w.key(&record_rel(id)), text, "application/json", cond, &w.meta(&text_sha))? {
                Put::Written => break rec,
                Put::Conflict => continue,
            }
        };
        let v = claimed.expect("a version was claimed");
        // The working copy: the file (for reviews and delivery here) and the record.
        self.mirror(&file_rel(v), nv.bytes)?;
        self.mirror(&record_rel(id), &record_text(&rec)?)?;
        Ok(Written { id: id.clone(), v, path: self.local(&file_rel(v)), sha256: sha, bytes: nv.bytes.len() as u64 })
    }

    /// Change one of this tool's records: in the bucket (retrying if another writer got there
    /// first), or in the folder.
    fn update(&self, id: &str, f: impl Fn(&mut Value) -> Result<()>) -> Result<()> {
        let _lock = self.lock(id)?;
        let Some(w) = &self.well else {
            let mut rec = self.read_local(id)?.with_context(|| format!("no record '{id}'"))?;
            self.ensure_ours(&rec, id)?;
            f(&mut rec)?;
            return write_atomic(&self.record_path(id), &record_text(&rec)?);
        };
        for _ in 0..20 {
            let (mut rec, etag) = self.read_well(w, id)?.with_context(|| format!("no record '{id}' in {}", w.url(&record_rel(id))))?;
            self.ensure_ours(&rec, id)?;
            f(&mut rec)?;
            let text = record_text(&rec)?;
            let sha = sha256_hex(&text);
            if let Put::Written = w.bucket.put(&w.key(&record_rel(id)), text.clone(), "application/json", Cond::Match(etag), &w.meta(&sha))? {
                self.mirror(&record_rel(id), &text)?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        bail!("record '{id}' kept changing under this write; try again")
    }

    /// Put the reviewer's answer on the version it is about.
    pub fn add_feedback(&self, id: &str, v: u64, by: &str, verdict: &str, text: Option<&str>) -> Result<()> {
        let fb_text = text.map(str::trim).filter(|t| !t.is_empty()).map(String::from);
        let ts = now();
        self.update(id, |rec| {
            let ver = rec["versions"]
                .as_array_mut()
                .and_then(|vs| vs.iter_mut().find(|x| x["v"].as_u64() == Some(v)))
                .with_context(|| format!("'{id}' has no v{v}"))?;
            let mut fb = json!({"ts": ts, "by": by, "verdict": verdict});
            if let Some(t) = &fb_text {
                fb["text"] = json!(t);
            }
            match ver["feedback"].as_array_mut() {
                Some(a) => a.push(fb),
                None => ver["feedback"] = json!([fb]),
            }
            Ok(())
        })
    }

    /// The reviewer picked this version: chosen, state:kept, care:keep.
    pub fn choose(&self, id: &str, v: u64) -> Result<()> {
        self.update(id, |rec| {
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
            Ok(())
        })
    }

    // ---- the library's own tool --------------------------------------------------------------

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

    // ---- the bucket: check, pull, push ---------------------------------------------------------

    /// For `rgw check`: the bucket, and whether this machine can read it.
    pub fn bucket_check(&self) -> Value {
        let Some(w) = &self.well else { return Value::Null };
        let reachable = match w.bucket.head(&w.key(TAGS_REL)) {
            Ok(Some(_)) => json!(true),
            Ok(None) => json!(format!("reachable, but {} is missing: run `rgw library push`", w.url(TAGS_REL))),
            Err(e) => json!(format!("{e:#}")),
        };
        json!({"bucket": w.bucket.name, "prefix": w.prefix, "reachable": reachable})
    }

    fn need_well(&self) -> Result<&Well> {
        self.well.as_ref().context("this environment has no [library_bucket]")
    }

    fn listing(&self, w: &Well) -> Result<BTreeMap<String, u64>> {
        let prefix = if w.prefix.is_empty() { String::new() } else { format!("{}/", w.prefix) };
        Ok(w.bucket
            .list(&prefix)?
            .into_iter()
            .filter_map(|o| w.rel(&o.key).map(|r| (r.to_string(), o.bytes)))
            .filter(|(r, _)| shared(r))
            .collect())
    }

    /// Bring the bucket's library into this working copy: every record, key, story and tool.
    /// Stored files are only noted (they come down when used). A local file with edits that were
    /// never pushed is left alone and reported.
    pub fn pull(&self) -> Result<Value> {
        let w = self.need_well()?;
        let listing = self.listing(w)?;
        let synced = self.with_state(|st| {
            for (rel, bytes) in listing.iter().filter(|(r, _)| is_store(r)) {
                st.in_well.insert(rel.clone(), *bytes);
            }
            Ok(st.synced.clone())
        })?;
        let (mut fetched, mut same, mut kept_local, mut conflicts) = (vec![], 0, vec![], vec![]);
        for rel in listing.keys().filter(|r| !is_store(r)) {
            let o = w.bucket.get(&w.key(rel))?.with_context(|| format!("{} vanished while pulling", w.url(rel)))?;
            let theirs = sha256_hex(&o.bytes);
            let local = std::fs::read(self.local(rel)).ok().map(|b| sha256_hex(&b));
            match local {
                None => {
                    self.mirror(rel, &o.bytes)?;
                    fetched.push(rel.clone());
                }
                Some(l) if l == theirs => {
                    self.mirror(rel, &o.bytes)?;
                    same += 1;
                }
                Some(l) if synced.get(rel) == Some(&l) => {
                    self.mirror(rel, &o.bytes)?;
                    fetched.push(rel.clone());
                }
                Some(_) if synced.get(rel) == Some(&theirs) => kept_local.push(rel.clone()),
                Some(_) => conflicts.push(json!({"path": rel, "why": "differs here and in the bucket, and neither matches the last sync; nothing was overwritten"})),
            }
        }
        Ok(json!({
            "bucket": format!("s3://{}/{}", w.bucket.name, w.prefix),
            "fetched": fetched, "already_the_same": same,
            "changed_here_not_pushed": kept_local, "conflicts": conflicts,
            "stored_files_in_bucket": listing.keys().filter(|r| is_store(r)).count(),
        }))
    }

    /// Send this working copy's changes up: new files, and files changed here since the last
    /// sync. Stored files are only ever added, never replaced.
    pub fn push(&self) -> Result<Value> {
        let w = self.need_well()?;
        let listing = self.listing(w)?;
        let synced = self.with_state(|st| Ok(st.synced.clone()))?;
        let (mut sent, mut same, mut newer, mut conflicts) = (vec![], 0, vec![], vec![]);
        for rel in self.local_files()? {
            let bytes = std::fs::read(self.local(&rel))?;
            let mine = sha256_hex(&bytes);
            let cond = if is_store(&rel) {
                match listing.get(&rel) {
                    Some(n) if *n == bytes.len() as u64 => {
                        self.mirror(&rel, &bytes)?;
                        same += 1;
                        continue;
                    }
                    Some(_) => {
                        conflicts.push(json!({"path": rel, "why": "differs from the bucket's copy; stored files are never replaced"}));
                        continue;
                    }
                    None => Cond::New,
                }
            } else {
                match listing.get(&rel) {
                    None => Cond::New,
                    Some(_) => {
                        let o = w.bucket.get(&w.key(&rel))?.with_context(|| format!("{} vanished while pushing", w.url(&rel)))?;
                        let theirs = sha256_hex(&o.bytes);
                        if theirs == mine {
                            self.mirror(&rel, &bytes)?;
                            same += 1;
                            continue;
                        }
                        match synced.get(&rel) {
                            Some(s) if *s == theirs => Cond::Match(o.etag),
                            Some(s) if *s == mine => {
                                newer.push(rel);
                                continue;
                            }
                            _ => {
                                conflicts.push(json!({"path": rel, "why": "differs here and in the bucket, and neither matches the last sync; nothing was overwritten"}));
                                continue;
                            }
                        }
                    }
                }
            };
            match w.bucket.put(&w.key(&rel), bytes.clone(), mime_for(&rel), cond, &w.meta(&mine))? {
                Put::Written => {
                    self.mirror(&rel, &bytes)?;
                    sent.push(rel);
                }
                Put::Conflict => conflicts.push(json!({"path": rel, "why": "changed in the bucket while pushing; pull, then push again"})),
            }
        }
        Ok(json!({
            "bucket": format!("s3://{}/{}", w.bucket.name, w.prefix),
            "sent": sent, "already_the_same": same,
            "newer_in_bucket_pull_first": newer, "conflicts": conflicts,
        }))
    }

    // ---- reading for the browser -------------------------------------------------------------

    /// Where the library's truth is: the bucket's address, or this folder.
    pub fn home(&self) -> String {
        match &self.well {
            Some(w) => format!("s3://{}/{}", w.bucket.name, w.prefix),
            None => self.root.display().to_string(),
        }
    }

    /// Every shared file in the library (path -> bytes): the bucket's, or this folder's.
    pub fn all_files(&self) -> Result<BTreeMap<String, u64>> {
        if let Some(w) = &self.well {
            return self.listing(w);
        }
        let mut out = BTreeMap::new();
        for rel in self.local_files()? {
            out.insert(rel.clone(), std::fs::metadata(self.local(&rel))?.len());
        }
        Ok(out)
    }

    /// A small file's bytes (a record, a key), from the bucket when there is one.
    pub fn read_shared(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        if let Some(w) = &self.well {
            return Ok(w.bucket.get(&w.key(rel))?.map(|o| o.bytes));
        }
        Ok(std::fs::read(self.local(rel)).ok())
    }

    /// A path on this machine holding the file: the working copy if it has it at this size,
    /// otherwise a browsing cache (`.cache/files/`, outside the synced library), filled once.
    pub fn file_on_disk(&self, rel: &str, bytes: u64) -> Result<PathBuf> {
        if !shared(rel) || rel.split('/').any(|p| p == ".." || p.is_empty()) {
            bail!("not a library file: {rel}");
        }
        let local = self.local(rel);
        if std::fs::metadata(&local).map(|m| m.len() == bytes).unwrap_or(false) {
            return Ok(local);
        }
        let cached = self.local(&format!(".cache/files/{rel}"));
        if std::fs::metadata(&cached).map(|m| m.len() == bytes).unwrap_or(false) {
            return Ok(cached);
        }
        let w = self.well.as_ref().with_context(|| format!("{rel} is not in this library"))?;
        let o = w.bucket.get(&w.key(rel))?.with_context(|| format!("{} is missing", w.url(rel)))?;
        write_atomic(&cached, &o.bytes)?;
        Ok(cached)
    }

    /// Where the browser keeps its preview pictures.
    pub fn thumb_path(&self, rel: &str) -> PathBuf {
        self.local(&format!(".cache/thumbs/{rel}.jpg"))
    }

    /// Keep a folder in the store as (part of) one set: `assets/store/<id>/[<into>/]<path>`,
    /// keeping its inner structure. Files are only ever added: one already there with the same
    /// size is skipped (so a stopped upload can simply be run again), a different one is a
    /// conflict. The set's `MANIFEST.json` (path -> sha256, bytes) gains every file. Records are
    /// not touched: the keeper updates them.
    pub fn store_folder(&self, id: &str, folder: &Path, into: Option<&str>, only: &[String], skip: &[String]) -> Result<Value> {
        let w = self.need_well()?;
        if !crate::config::valid_name(id) {
            bail!("asset id '{id}' must be lowercase words joined by hyphens");
        }
        let into = into.map(|s| s.trim_matches('/').to_string()).filter(|s| !s.is_empty());
        let ext_of = |p: &str| p.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        // The files, as paths inside the set.
        let mut files: Vec<(PathBuf, String)> = vec![];
        let mut dirs = vec![folder.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
                let e = e?;
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name == "__pycache__" || name.eq_ignore_ascii_case("thumbs.db") || name.eq_ignore_ascii_case("desktop.ini") {
                    continue;
                }
                if e.file_type()?.is_dir() {
                    dirs.push(e.path());
                    continue;
                }
                let inner = e.path().strip_prefix(folder)?.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join("/");
                let ext = ext_of(&name);
                if (!only.is_empty() && !only.contains(&ext)) || skip.contains(&ext) {
                    continue;
                }
                let in_set = match &into { Some(i) => format!("{i}/{inner}"), None => inner };
                if in_set == "MANIFEST.json" {
                    continue;
                }
                files.push((e.path(), in_set));
            }
        }
        files.sort_by(|a, b| a.1.cmp(&b.1));
        let set_prefix = store_rel(id, "");
        let existing: BTreeMap<String, u64> = self.listing(w)?.into_iter().filter(|(r, _)| r.starts_with(&set_prefix)).collect();

        let queue = std::sync::Mutex::new(files.clone());
        let done = std::sync::Mutex::new((BTreeMap::<String, Value>::new(), vec![], 0usize, 0usize, vec![]));
        let total = files.len();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| loop {
                    let Some((path, in_set)) = queue.lock().unwrap().pop() else { break };
                    let rel = store_rel(id, &in_set);
                    let r = (|| -> Result<(String, u64, &'static str)> {
                        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                        let sha = sha256_hex(&bytes);
                        let n = bytes.len() as u64;
                        if let Some(have) = existing.get(&rel) {
                            return Ok((sha, n, if *have == n { "same" } else { "conflict" }));
                        }
                        Ok(match w.bucket.put(&w.key(&rel), bytes, mime_for(&rel), Cond::New, &w.meta(&sha))? {
                            Put::Written => (sha, n, "sent"),
                            Put::Conflict => (sha, n, "conflict"),
                        })
                    })();
                    let mut d = done.lock().unwrap();
                    match r {
                        Ok((sha, n, how)) => {
                            match how {
                                "sent" => d.2 += 1,
                                "same" => d.3 += 1,
                                _ => d.4.push(json!({"path": rel, "why": "a different file is already stored there; nothing was replaced"})),
                            }
                            if how != "conflict" {
                                d.0.insert(in_set, json!({"sha256": sha, "bytes": n}));
                            }
                        }
                        Err(e) => d.1.push(json!({"path": rel, "error": format!("{e:#}")})),
                    }
                    let finished = d.0.len() + d.1.len() + d.4.len();
                    if finished % 50 == 0 || finished == total {
                        eprintln!("{id}: {finished}/{total} files");
                    }
                });
            }
        });
        let (stored, failed, sent, same, conflicts) = done.into_inner().unwrap();

        // The manifest: merge with what the bucket has, written only if unchanged since read.
        let man_rel = store_rel(id, "MANIFEST.json");
        let mut manifest_written = false;
        for _ in 0..10 {
            let (mut man, cond) = match w.bucket.get(&w.key(&man_rel))? {
                Some(o) => (serde_json::from_slice::<Value>(&o.bytes)?, Cond::Match(o.etag)),
                None => (json!({"id": id, "made": now(), "files": {}}), Cond::New),
            };
            for (k, v) in &stored {
                man["files"][k] = v.clone();
            }
            man["updated"] = json!(now());
            let text = record_text(&man)?;
            if let Put::Written = w.bucket.put(&w.key(&man_rel), text.clone(), "application/json", cond, &w.meta(&sha256_hex(&text)))? {
                self.mirror(&man_rel, &text)?;
                manifest_written = true;
                break;
            }
        }
        self.with_state(|st| {
            for (k, v) in &stored {
                st.in_well.insert(store_rel(id, k), v["bytes"].as_u64().unwrap_or(0));
            }
            Ok(())
        })?;
        let bytes: u64 = stored.values().filter_map(|v| v["bytes"].as_u64()).sum();
        Ok(json!({
            "set": id, "into": w.url(&set_prefix), "files": total, "sent": sent, "already_there": same,
            "mb": (bytes as f64 / 1e6 * 10.0).round() / 10.0,
            "failed": failed, "conflicts": conflicts, "manifest_written": manifest_written,
        }))
    }

    /// Every shared file in the working copy, as library paths with forward slashes.
    fn local_files(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut dirs = vec![self.root.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d)? {
                let e = e?;
                let p = e.path();
                let rel = p
                    .strip_prefix(&self.root)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("/");
                if e.file_type()?.is_dir() {
                    if shared(&format!("{rel}/x")) {
                        dirs.push(p);
                    }
                } else if shared(&rel) {
                    out.push(rel);
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

fn new_record(asset: &Asset, tags: &[String]) -> Value {
    let mut all = tags.to_vec();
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

/// New source or licence words join the record's tags (a sourced v1, a generated v2).
fn merge_asset(rec: &mut Value, asset: &Asset, tags: &[String]) -> Result<()> {
    let rec_tags = rec["tags"].as_array_mut().context("record tags")?;
    for t in tags {
        if !rec_tags.iter().any(|x| x.as_str() == Some(t)) {
            rec_tags.push(json!(t));
        }
    }
    if asset.credit.is_some() && rec["origin"]["credit"].is_null() {
        rec["origin"]["credit"] = json!(asset.credit);
    }
    Ok(())
}

fn next_version(rec: &Value) -> u64 {
    rec["versions"].as_array().into_iter().flatten().filter_map(|x| x["v"].as_u64()).max().unwrap_or(0) + 1
}

fn push_version(rec: &mut Value, v: u64, file_name: &str, sha: &str, nv: &NewVersion, fields: Map<String, Value>) {
    let versions = rec["versions"].as_array().cloned().unwrap_or_default();
    let mut entry = Map::new();
    entry.insert("v".into(), json!(v));
    entry.insert("file".into(), json!(format!("v{v:03}/{file_name}")));
    entry.insert("sha256".into(), json!(sha));
    entry.insert("bytes".into(), json!(nv.bytes.len()));
    entry.insert("mime".into(), json!(nv.mime));
    entry.insert("created".into(), json!(now()));
    entry.insert("source".into(), json!(nv.source));
    for (k, x) in fields {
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
    match rec["versions"].as_array_mut() {
        Some(a) => a.push(Value::Object(entry)),
        None => rec["versions"] = json!([Value::Object(entry)]),
    }
}

struct LockGuard(PathBuf);
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Against a real bucket, only when `RGW_TEST_BUCKET` names one (and `RGW_TEST_REGION` its
/// region). Everything goes under `_test/<random>/`.
#[cfg(test)]
mod bucket_tests {
    use super::*;

    fn setup() -> Option<(LibraryBucket, PathBuf)> {
        let name = std::env::var("RGW_TEST_BUCKET").ok()?;
        let prefix = format!("_test/{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let b = LibraryBucket { name, prefix, region: std::env::var("RGW_TEST_REGION").ok(), profile: None };
        let base = std::env::temp_dir().join(format!("rgw-test-{}", uuid::Uuid::new_v4().simple()));
        Some((b, base))
    }

    fn machine(base: &Path, name: &str, b: &LibraryBucket) -> Library {
        let root = base.join(name);
        std::fs::create_dir_all(root.join("keys")).unwrap();
        Library::new(&root, "python", Some(b))
    }

    fn tags() -> &'static str {
        r#"{"facets": {"kind": {"open": true, "values": {"sound": ""}}, "project": {"open": true, "values": {"test": ""}},
             "source": {"open": false, "values": {"ai-generated": ""}}, "license": {"open": false, "values": {"provider-terms": ""}},
             "state": {"open": false, "values": {"draft": "", "kept": ""}}, "care": {"open": false, "values": {"undecided": "", "keep": ""}}}}"#
    }

    fn asset(id: &str) -> Asset {
        Asset { id: id.into(), name: "Test".into(), what: "A test".into(), tags: vec!["kind:sound".into(), "project:test".into()],
                made_by: "test".into(), terms: None, credit: None, file_stem: "t".into(), asked_by: "test".into() }
    }

    fn nv(bytes: &[u8]) -> NewVersion<'_> {
        let mut fields = Map::new();
        fields.insert("provider".into(), json!("test"));
        fields.insert("model".into(), json!("test"));
        NewVersion { ext: "bin", bytes, mime: "application/octet-stream", source: "ai-generated", license: "provider-terms", fields }
    }

    #[test]
    fn two_machines_share_one_library() {
        let Some((b, base)) = setup() else { return };
        let pc = machine(&base, "pc", &b);
        let cloud = machine(&base, "cloud", &b);

        // The PC pushes its vocabulary; the cloud machine has none locally and reads the bucket's.
        std::fs::write(pc.root.join("keys/tags.json"), tags()).unwrap();
        let r = pc.push().unwrap();
        assert_eq!(r["sent"], json!(["keys/tags.json"]), "{r}");

        // Both machines write versions of the same asset at the same time: none may be lost.
        let payloads: Vec<Vec<u8>> = (0..6).map(|i| format!("take {i}").into_bytes()).collect();
        std::thread::scope(|s| {
            for (i, p) in payloads.iter().enumerate() {
                let lib = if i % 2 == 0 { &pc } else { &cloud };
                s.spawn(move || lib.add_version(&asset("test-clash"), nv(p)).unwrap());
            }
        });
        let rec = pc.read("test-clash").unwrap().unwrap();
        let vs: Vec<u64> = rec["versions"].as_array().unwrap().iter().map(|v| v["v"].as_u64().unwrap()).collect();
        assert_eq!(vs, vec![1, 2, 3, 4, 5, 6], "{rec:#}");
        let mut shas: Vec<String> = rec["versions"].as_array().unwrap().iter().map(|v| v["sha256"].as_str().unwrap().to_string()).collect();
        shas.sort();
        let mut want: Vec<String> = payloads.iter().map(|p| sha256_hex(p)).collect();
        want.sort();
        assert_eq!(shas, want);

        // Feedback and choosing from one machine; the other sees it and downloads the file.
        pc.add_feedback("test-clash", 2, "brad", "works", Some("this one")).unwrap();
        cloud.choose("test-clash", 2).unwrap();
        let (ver, path, v) = cloud.version("test-clash").unwrap();
        assert_eq!(v, 2);
        assert_eq!(ver["feedback"][0]["text"], json!("this one"));
        assert_eq!(sha256_hex(&std::fs::read(&path).unwrap()), ver["sha256"].as_str().unwrap());

        // A record only one machine has can't be silently replaced by a new one.
        std::fs::create_dir_all(pc.root.join("assets/records")).unwrap();
        std::fs::write(pc.record_path("test-local-only"), r#"{"id": "test-local-only", "origin": {"tool": "rust-graph-workflows x"}, "tags": [], "versions": []}"#).unwrap();
        let e = pc.add_version(&asset("test-local-only"), nv(b"x")).unwrap_err().to_string();
        assert!(e.contains("rgw library push"), "{e}");

        // Hand edits: a story written on the PC reaches the cloud machine; an unpushed edit there
        // survives a pull; an edit on both sides is a conflict and nothing is overwritten.
        std::fs::create_dir_all(pc.root.join("stories")).unwrap();
        std::fs::write(pc.root.join("stories/a.md"), "one").unwrap();
        pc.push().unwrap();
        cloud.pull().unwrap();
        assert_eq!(std::fs::read_to_string(cloud.root.join("stories/a.md")).unwrap(), "one");
        std::fs::write(cloud.root.join("stories/a.md"), "two (cloud)").unwrap();
        let r = cloud.pull().unwrap();
        assert_eq!(r["changed_here_not_pushed"], json!(["stories/a.md"]), "{r}");
        std::fs::write(pc.root.join("stories/a.md"), "three (pc)").unwrap();
        pc.push().unwrap();
        let r = cloud.push().unwrap();
        assert_eq!(r["conflicts"][0]["path"], json!("stories/a.md"), "{r}");
        assert_eq!(std::fs::read_to_string(cloud.root.join("stories/a.md")).unwrap(), "two (cloud)");
        let r = cloud.pull().unwrap();
        assert_eq!(r["conflicts"][0]["path"], json!("stories/a.md"), "{r}");

        // Views and sync state stay on each machine.
        std::fs::create_dir_all(pc.root.join("views")).unwrap();
        std::fs::write(pc.root.join("views/by-kind.md"), "x").unwrap();
        let r = pc.push().unwrap();
        assert!(!r.to_string().contains("views/"), "{r}");
        assert!(!r.to_string().contains(".well-sync"), "{r}");
        eprintln!("test prefix: s3://{}/{}", b.name, b.prefix);
        let _ = std::fs::remove_dir_all(&base);
    }
}
