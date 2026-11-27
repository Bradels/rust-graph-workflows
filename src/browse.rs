//! A read-only browser for the asset library: how it is stored, every asset and its record, and
//! a preview of every file (pictures, sound, 3D models). Served by `rgw serve` at `/library/`
//! (and `/apps/library/`, for RIDGE). Files come from the working copy when it has them, and
//! otherwise from the bucket into a browsing cache, once per machine.

use crate::env::Environment;
use crate::library::Library;
use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;

type Shared = Arc<Environment>;

const INDEX_HTML: &str = include_str!("browse/index.html");
const VIEWER_HTML: &str = include_str!("browse/viewer.html");

fn lib(env: &Environment) -> Library {
    Library::new(&env.library, &env.library_python, env.library_bucket.as_ref())
}

/// The bucket listing, kept for a little while: a page view makes several requests.
fn files(env: &Environment) -> Result<Arc<BTreeMap<String, u64>>> {
    static CACHE: Mutex<Option<(Instant, Arc<BTreeMap<String, u64>>)>> = Mutex::new(None);
    if let Some((t, f)) = CACHE.lock().unwrap().as_ref() {
        if t.elapsed() < Duration::from_secs(20) {
            return Ok(f.clone());
        }
    }
    let f = Arc::new(lib(env).all_files()?);
    *CACHE.lock().unwrap() = Some((Instant::now(), f.clone()));
    Ok(f)
}

fn json_file(l: &Library, rel: &str) -> Value {
    l.read_shared(rel).ok().flatten().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

/// Everything the front page needs: where the library is, its parts, its tag words, and every
/// record with a summary of its stored files.
fn index(env: &Environment) -> Result<Value> {
    let l = lib(env);
    let all = files(env)?;
    // Parts of the library, by top folder (assets/records and assets/store apart).
    let mut parts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut sets: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for (rel, n) in all.iter() {
        let segs: Vec<&str> = rel.split('/').collect();
        let part = if segs[0] == "assets" && segs.len() > 2 { format!("assets/{}/", segs[1]) } else if segs.len() > 1 { format!("{}/", segs[0]) } else { rel.clone() };
        let e = parts.entry(part).or_default();
        e.0 += 1;
        e.1 += n;
        if segs.len() > 3 && segs[0] == "assets" && segs[1] == "store" {
            let s = sets.entry(segs[2].to_string()).or_default();
            if segs.last() != Some(&"MANIFEST.json") {
                s.0 += 1;
                s.1 += n;
            }
        }
    }
    let ids: Vec<String> = all
        .keys()
        .filter_map(|r| r.strip_prefix("assets/records/").and_then(|x| x.strip_suffix(".json")).map(String::from))
        .collect();
    // Read every record, a few at a time.
    let records: Vec<Value> = std::thread::scope(|s| {
        let hs: Vec<_> = ids
            .chunks(6)
            .map(|chunk| {
                let l = &l;
                s.spawn(move || chunk.iter().map(|id| json_file(l, &format!("assets/records/{id}.json"))).collect::<Vec<_>>())
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    let records: Vec<Value> = records
        .into_iter()
        .filter(|r| r.is_object())
        .map(|mut r| {
            let id = r["id"].as_str().unwrap_or("").to_string();
            let (n, b) = sets.get(&id).copied().unwrap_or((0, 0));
            r["_stored"] = json!({"files": n, "bytes": b, "preview": preview_for(&r, &all, &id)});
            r
        })
        .collect();
    let stories: Vec<&String> = all.keys().filter(|r| r.starts_with("stories/")).collect();
    Ok(json!({
        "machine": crate::bucket::host(),
        "home": l.home(),
        "working_copy": l.root.display().to_string(),
        "tool": crate::library::tool_string(),
        "parts": parts.into_iter().map(|(k, (n, b))| json!({"path": k, "files": n, "bytes": b})).collect::<Vec<_>>(),
        "tags": json_file(&l, "keys/tags.json"),
        "records": records,
        "stories": stories,
    }))
}

fn is_picture(rel: &str) -> bool {
    matches!(rel.rsplit('.').next().map(|e| e.to_lowercase()).as_deref(), Some("png" | "jpg" | "jpeg" | "webp"))
}

/// A picture to show on an asset's card: the chosen (or newest) version's, else the set's first.
fn preview_for(rec: &Value, all: &BTreeMap<String, u64>, id: &str) -> Value {
    if let Some(vs) = rec["versions"].as_array().filter(|v| !v.is_empty()) {
        let pick = rec["chosen"].as_u64().and_then(|c| vs.iter().find(|v| v["v"].as_u64() == Some(c))).or(vs.last());
        if let Some(f) = pick.and_then(|v| v["file"].as_str()) {
            return json!(format!("assets/store/{id}/{f}"));
        }
    }
    let prefix = format!("assets/store/{id}/");
    let mut pics = all.iter().filter(|(r, n)| r.starts_with(&prefix) && is_picture(r) && **n > 2000);
    // Prefer something that looks like a picture of the thing over a texture map.
    let looks = |r: &str| {
        let l = r.to_lowercase();
        ["moodboard", "preview", "thumb", "render", "sketch", "concept", "_gui.", "refs/", "sprites/", "icon"].iter().any(|w| l.contains(w))
    };
    let first = pics.clone().find(|(r, _)| looks(r)).or_else(|| pics.next());
    first.map(|(r, _)| json!(r)).unwrap_or(Value::Null)
}

/// One asset: its record and every stored file.
fn asset(env: &Environment, id: &str) -> Result<Value> {
    let l = lib(env);
    let all = files(env)?;
    let rec = json_file(&l, &format!("assets/records/{id}.json"));
    if rec.is_null() {
        anyhow::bail!("no record '{id}'");
    }
    let prefix = format!("assets/store/{id}/");
    let files: Vec<Value> = all
        .iter()
        .filter_map(|(r, n)| r.strip_prefix(&prefix).map(|p| json!({"path": p, "bytes": n})))
        .collect();
    let manifest = json_file(&l, &format!("{prefix}MANIFEST.json"));
    Ok(json!({"record": rec, "files": files, "store": format!("{}/{}", l.home(), prefix),
              "record_at": format!("{}/assets/records/{id}.json", l.home()), "manifest": manifest}))
}

async fn json_reply(env: Shared, f: impl FnOnce(&Environment) -> Result<Value> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(move || f(&env)).await {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, axum::Json(json!({"error": format!("{e:#}")}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn size_of(env: &Environment, rel: &str) -> Result<u64> {
    files(env)?.get(rel).copied().with_context(|| format!("no library file {rel}"))
}

/// Serve a library file (with byte ranges, which phones need for sound and video).
async fn file(State(env): State<Shared>, Path(rel): Path<String>, req: Request) -> Response {
    let e = env.clone();
    let r2 = rel.clone();
    let path = tokio::task::spawn_blocking(move || -> Result<std::path::PathBuf> {
        let n = size_of(&e, &r2)?;
        lib(&e).file_on_disk(&r2, n)
    })
    .await;
    match path {
        Ok(Ok(p)) => {
            let mut res = tower_http::services::ServeFile::new(p).oneshot(req).await.into_response();
            let ext = rel.rsplit('.').next().unwrap_or("").to_lowercase();
            if matches!(ext.as_str(), "fbx" | "obj" | "mtl" | "glb" | "gltf" | "blend" | "uasset" | "umap") {
                res.headers_mut().insert(header::CONTENT_TYPE, "application/octet-stream".parse().unwrap());
            }
            res.headers_mut().insert(header::CACHE_CONTROL, "private, max-age=86400".parse().unwrap());
            res
        }
        Ok(Err(e)) => (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// A small JPEG of a picture, made once and kept.
fn thumb_for(env: &Environment, rel: &str) -> Result<std::path::PathBuf> {
    let l = lib(env);
    let out = l.thumb_path(rel);
    if out.exists() {
        return Ok(out);
    }
    let src = l.file_on_disk(rel, size_of(env, rel)?)?;
    let img = image::ImageReader::open(&src)?.with_guessed_format()?.decode().with_context(|| format!("decoding {rel}"))?;
    let small = img.thumbnail(360, 360).to_rgba8();
    // Transparent parts go on a mid grey, so sprites and masks stay readable.
    let mut rgb = image::RgbImage::new(small.width(), small.height());
    for (x, y, p) in small.enumerate_pixels() {
        let a = p[3] as u32;
        let bg = 128u32;
        rgb.put_pixel(x, y, image::Rgb([0, 1, 2].map(|i| ((p[i] as u32 * a + bg * (255 - a)) / 255) as u8)));
    }
    std::fs::create_dir_all(out.parent().unwrap())?;
    let tmp = out.with_extension("jpg.tmp");
    rgb.save_with_format(&tmp, image::ImageFormat::Jpeg)?;
    std::fs::rename(&tmp, &out)?;
    Ok(out)
}

async fn thumb(State(env): State<Shared>, Path(rel): Path<String>, req: Request) -> Response {
    let e = env.clone();
    match tokio::task::spawn_blocking(move || thumb_for(&e, &rel)).await {
        Ok(Ok(p)) => {
            let mut res = tower_http::services::ServeFile::new(p).oneshot(req).await.into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, "private, max-age=604800".parse().unwrap());
            res
        }
        Ok(Err(e)) => (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn page(html: &'static str) -> Response {
    let mut r = Html(html).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    r
}

/// Add the browser's routes under `base` (e.g. `/library`). Its pages use relative links, so
/// the same routes work wherever a proxy puts them.
pub fn add(r: Router<Shared>, base: &str) -> Router<Shared> {
    r.route(base, get(|| async { axum::response::Redirect::permanent("library/") }))
        .route(&format!("{base}/"), get(|| async { page(INDEX_HTML) }))
        .route(&format!("{base}/viewer"), get(|| async { page(VIEWER_HTML) }))
        .route(&format!("{base}/api/index"), get(|State(env): State<Shared>| async move { json_reply(env, index).await }))
        .route(&format!("{base}/api/asset/{{id}}"), get(|State(env): State<Shared>, Path(id): Path<String>| async move {
            json_reply(env, move |e| asset(e, &id)).await
        }))
        .route(&format!("{base}/file/{{*rel}}"), get(file))
        .route(&format!("{base}/thumb/{{*rel}}"), get(thumb))
}
