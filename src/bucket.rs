//! An S3 bucket that holds the library, so every machine reads and writes the same one.
//!
//! Credentials come from the machine through AWS's usual chain (environment variables,
//! `aws login`, SSO or a profile, or an EC2 instance role). None are kept or written here.
//! Calls are blocking: each runs on this module's own small runtime, so they work from plain
//! threads and from inside `spawn_blocking` alike.

use anyhow::{Result, anyhow};
use aws_sdk_s3::Client;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::ChecksumAlgorithm;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock, mpsc};
use tokio::runtime::Runtime;

fn rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("rgw-bucket")
            .enable_all()
            .build()
            .expect("starting the bucket runtime")
    })
}

/// Run a future on the bucket runtime and wait for its answer.
fn wait<T: Send + 'static>(fut: impl Future<Output = T> + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    rt().spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv().expect("a bucket call ended without an answer")
}

#[derive(Clone)]
pub struct Bucket {
    pub name: String,
    client: Client,
}

pub struct Object {
    pub bytes: Vec<u8>,
    pub etag: String,
}

pub struct Listed {
    pub key: String,
    pub bytes: u64,
}

/// What a conditional write found.
pub enum Put {
    Written,
    /// The condition failed: the key already exists (`New`) or changed since it was read (`Match`).
    Conflict,
}

pub enum Cond {
    /// Only if nothing is at this key yet.
    New,
    /// Only if the object is still the one with this ETag.
    Match(String),
}

impl Bucket {
    pub fn connect(name: &str, region: Option<&str>, profile: Option<&str>) -> Bucket {
        static CLIENTS: OnceLock<Mutex<HashMap<(Option<String>, Option<String>), Client>>> = OnceLock::new();
        let k = (region.map(String::from), profile.map(String::from));
        let mut clients = CLIENTS.get_or_init(Default::default).lock().unwrap();
        let client = clients
            .entry(k.clone())
            .or_insert_with(|| {
                wait(async move {
                    let mut l = aws_config::defaults(aws_config::BehaviorVersion::latest());
                    if let Some(r) = k.0 {
                        l = l.region(aws_config::Region::new(r));
                    }
                    if let Some(p) = k.1 {
                        l = l.profile_name(p);
                    }
                    Client::new(&l.load().await)
                })
            })
            .clone();
        Bucket { name: name.to_string(), client }
    }

    fn url(&self, key: &str) -> String {
        format!("s3://{}/{}", self.name, key)
    }

    pub fn get(&self, key: &str) -> Result<Option<Object>> {
        let (c, b, k, url) = (self.client.clone(), self.name.clone(), key.to_string(), self.url(key));
        wait(async move {
            match c.get_object().bucket(b).key(k).send().await {
                Ok(o) => {
                    let etag = o.e_tag().unwrap_or_default().to_string();
                    let bytes = o.body.collect().await.map_err(|e| anyhow!("reading {url}: {e}"))?.into_bytes().to_vec();
                    Ok(Some(Object { bytes, etag }))
                }
                Err(e) if e.as_service_error().map(|s| s.is_no_such_key()).unwrap_or(false) => Ok(None),
                Err(e) => Err(anyhow!("reading {url}: {}", DisplayErrorContext(&e))),
            }
        })
    }

    /// The object's size and metadata, or None if there is nothing at the key.
    pub fn head(&self, key: &str) -> Result<Option<(u64, BTreeMap<String, String>)>> {
        let (c, b, k, url) = (self.client.clone(), self.name.clone(), key.to_string(), self.url(key));
        wait(async move {
            match c.head_object().bucket(b).key(k).send().await {
                Ok(o) => {
                    let meta = o.metadata().cloned().unwrap_or_default().into_iter().collect();
                    Ok(Some((o.content_length().unwrap_or(0).max(0) as u64, meta)))
                }
                Err(e) if e.as_service_error().map(|s| s.is_not_found()).unwrap_or(false) => Ok(None),
                Err(e) => Err(anyhow!("looking at {url}: {}", DisplayErrorContext(&e))),
            }
        })
    }

    /// Write an object under a condition. S3 checks a SHA-256 of the body on arrival.
    pub fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str, cond: Cond, meta: &[(&str, String)]) -> Result<Put> {
        let (c, b, k, url) = (self.client.clone(), self.name.clone(), key.to_string(), self.url(key));
        let ct = content_type.to_string();
        let meta: Vec<(String, String)> = meta.iter().map(|(k, v)| (k.to_string(), ascii(v))).collect();
        wait(async move {
            let mut req = c
                .put_object()
                .bucket(b)
                .key(k)
                .content_type(ct)
                .checksum_algorithm(ChecksumAlgorithm::Sha256)
                .body(ByteStream::from(bytes));
            req = match cond {
                Cond::New => req.if_none_match("*"),
                Cond::Match(etag) => req.if_match(etag),
            };
            for (mk, mv) in meta {
                req = req.metadata(mk, mv);
            }
            match req.send().await {
                Ok(_) => Ok(Put::Written),
                Err(e) => match e.raw_response().map(|r| r.status().as_u16()) {
                    // 412: the condition failed. 409: another conditional write to this key was in flight.
                    Some(412) | Some(409) => Ok(Put::Conflict),
                    _ => Err(anyhow!("writing {url}: {}", DisplayErrorContext(&e))),
                },
            }
        })
    }

    /// Every key under a prefix, with its size.
    pub fn list(&self, prefix: &str) -> Result<Vec<Listed>> {
        let (c, b, p, url) = (self.client.clone(), self.name.clone(), prefix.to_string(), self.url(prefix));
        wait(async move {
            let mut out = vec![];
            let mut token: Option<String> = None;
            loop {
                let r = c
                    .list_objects_v2()
                    .bucket(&b)
                    .prefix(&p)
                    .set_continuation_token(token.take())
                    .send()
                    .await
                    .map_err(|e| anyhow!("listing {url}: {}", DisplayErrorContext(&e)))?;
                for o in r.contents() {
                    if let Some(k) = o.key() {
                        out.push(Listed { key: k.to_string(), bytes: o.size().unwrap_or(0).max(0) as u64 });
                    }
                }
                match r.next_continuation_token() {
                    Some(t) if r.is_truncated() == Some(true) => token = Some(t.to_string()),
                    _ => break,
                }
            }
            Ok(out)
        })
    }
}

/// S3 metadata must be ASCII.
fn ascii(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '?' }).collect()
}

/// This machine's name, for "who wrote it".
pub fn host() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}
