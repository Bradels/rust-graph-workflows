//! Raw HTTP clients for the providers the pieces use. Keys come from the environment and are
//! never put into requests that get recorded: each call returns the request it made, minus keys.

use crate::env::Environment;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::time::Duration;

pub fn client(timeout_secs: u64) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent(concat!("rust-graph-workflows/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

fn fail(env: &Environment, what: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    anyhow::anyhow!("{what} -> HTTP {}: {}", status.as_u16(), env.scrub(&crate::util::truncate(body, 600)))
}

/// A cost, as recorded on steps and library versions.
pub fn cost(usd: Option<f64>, units: Option<f64>, unit: &str, estimated: bool) -> Value {
    json!({"usd": usd, "units": units, "unit": unit, "estimated": estimated})
}

pub struct TextReply {
    pub text: String,
    pub model: String,
    pub usage: Value,
    pub cost: Value,
}

// ---------------------------------------------------------------- text models

pub fn anthropic(env: &Environment, model: &str, system: Option<&str>, prompt: &str, max_tokens: u32, effort: Option<&str>) -> Result<TextReply> {
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": prompt}],
    });
    if let Some(s) = system {
        body["system"] = json!(s);
    }
    if let Some(e) = effort {
        body["output_config"] = json!({"effort": e});
    }
    // On a policy decline, let the API re-run the request on a fallback model it picks.
    let fallback = ["claude-fable-5-2", "claude-fable-5-1", "claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5"].contains(&model);
    if fallback {
        body["fallbacks"] = json!("default");
    }
    let mut req = client(600)
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", env.key("anthropic")?)
        .header("anthropic-version", "2023-06-01")
        .json(&body);
    if fallback {
        req = req.header("anthropic-beta", "server-side-fallback-2026-07-01");
    }
    let resp = req.send().context("calling Anthropic")?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        return Err(fail(env, "Anthropic messages", status, &text));
    }
    let j: Value = serde_json::from_str(&text)?;
    if j["stop_reason"] == "refusal" {
        bail!("the model declined: {}", j["stop_details"]);
    }
    let out: String = j["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("");
    if j["stop_reason"] == "max_tokens" {
        bail!("the reply was cut off at max_tokens ({max_tokens}); raise max_tokens on this piece");
    }
    let served = j["model"].as_str().unwrap_or(model).to_string();
    let usage = j["usage"].clone();
    let (i, o) = (usage["input_tokens"].as_f64().unwrap_or(0.0), usage["output_tokens"].as_f64().unwrap_or(0.0));
    let cr = usage["cache_read_input_tokens"].as_f64().unwrap_or(0.0);
    let cw = usage["cache_creation_input_tokens"].as_f64().unwrap_or(0.0);
    let usd = env.prices.get(&served).or(env.prices.get(model)).map(|p| {
        (i * p.input_per_mtok + cw * p.input_per_mtok * 1.25 + cr * p.input_per_mtok * 0.1 + o * p.output_per_mtok) / 1e6
    });
    Ok(TextReply {
        text: out,
        model: served,
        cost: cost(usd, Some(i + o + cr + cw), "tokens", true),
        usage,
    })
}

/// One raw Messages API call (tools, multi-turn). Returns the reply and its cost.
pub fn anthropic_messages(env: &Environment, model: &str, mut body: Value) -> Result<(Value, Value)> {
    let fallback = ["claude-fable-5-2", "claude-fable-5-1", "claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5"].contains(&model);
    if fallback {
        body["fallbacks"] = json!("default");
    }
    let mut req = client(600)
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", env.key("anthropic")?)
        .header("anthropic-version", "2023-06-01")
        .json(&body);
    if fallback {
        req = req.header("anthropic-beta", "server-side-fallback-2026-07-01");
    }
    let resp = req.send().context("calling Anthropic")?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        return Err(fail(env, "Anthropic messages", status, &text));
    }
    let j: Value = serde_json::from_str(&text)?;
    let served = j["model"].as_str().unwrap_or(model).to_string();
    let usage = &j["usage"];
    let (i, o) = (usage["input_tokens"].as_f64().unwrap_or(0.0), usage["output_tokens"].as_f64().unwrap_or(0.0));
    let cr = usage["cache_read_input_tokens"].as_f64().unwrap_or(0.0);
    let cw = usage["cache_creation_input_tokens"].as_f64().unwrap_or(0.0);
    let usd = env.prices.get(&served).or(env.prices.get(model)).map(|p| {
        (i * p.input_per_mtok + cw * p.input_per_mtok * 1.25 + cr * p.input_per_mtok * 0.1 + o * p.output_per_mtok) / 1e6
    });
    Ok((j, cost(usd, Some(i + o + cr + cw), "tokens", true)))
}

pub fn openrouter(env: &Environment, model: &str, system: Option<&str>, prompt: &str, max_tokens: u32) -> Result<TextReply> {
    let mut messages = vec![];
    if let Some(s) = system {
        messages.push(json!({"role": "system", "content": s}));
    }
    messages.push(json!({"role": "user", "content": prompt}));
    let body = json!({"model": model, "messages": messages, "max_tokens": max_tokens});
    let resp = client(600)
        .post("https://openrouter.ai/api/v1/chat/completions")
        .bearer_auth(env.key("openrouter")?)
        .json(&body)
        .send()
        .context("calling OpenRouter")?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        return Err(fail(env, "OpenRouter chat", status, &text));
    }
    let j: Value = serde_json::from_str(&text)?;
    if !j["error"].is_null() {
        bail!("OpenRouter error: {}", env.scrub(&j["error"].to_string()));
    }
    let out = j["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
    let usage = j["usage"].clone();
    Ok(TextReply {
        text: out,
        model: j["model"].as_str().unwrap_or(model).to_string(),
        cost: cost(usage["cost"].as_f64(), usage["total_tokens"].as_f64(), "tokens", false),
        usage,
    })
}

pub fn text(env: &Environment, provider: &str, model: &str, system: Option<&str>, prompt: &str, max_tokens: u32, effort: Option<&str>) -> Result<TextReply> {
    match provider {
        "anthropic" => anthropic(env, model, system, prompt, max_tokens, effort),
        "openrouter" => openrouter(env, model, system, prompt, max_tokens),
        p => bail!("unknown text provider '{p}'"),
    }
}

// ---------------------------------------------------------------- ElevenLabs

pub mod eleven {
    use super::*;

    const BASE: &str = "https://api.elevenlabs.io";

    /// Characters used this period and the period's limit.
    pub fn usage(env: &Environment) -> Result<(u64, u64)> {
        let resp = client(30)
            .get(format!("{BASE}/v1/user/subscription"))
            .header("xi-api-key", env.key("elevenlabs")?)
            .send()?;
        let status = resp.status();
        let text = resp.text()?;
        if !status.is_success() {
            return Err(fail(env, "ElevenLabs subscription", status, &text));
        }
        let j: Value = serde_json::from_str(&text)?;
        Ok((j["character_count"].as_u64().unwrap_or(0), j["character_limit"].as_u64().unwrap_or(0)))
    }

    fn ledger(env: &Environment) -> std::path::PathBuf {
        env.runs_dir.join("elevenlabs-ledger.jsonl")
    }

    /// Characters this environment has spent, from its own ledger (the account's own count
    /// does not update promptly on every plan, so the ledger is what the budget uses).
    pub fn ledger_total(env: &Environment) -> f64 {
        std::fs::read_to_string(ledger(env))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v["characters"].as_f64())
            .sum()
    }

    /// Characters the account has used since a time, by ElevenLabs' own usage statistics
    /// (every product: speech, sound effects, music, voice design).
    pub fn usage_since(env: &Environment, since: &str) -> Result<f64> {
        let start = chrono::DateTime::parse_from_rfc3339(since)
            .with_context(|| format!("limits.elevenlabs_budget_since '{since}' is not a time like 2026-11-27T00:00:00Z"))?
            .timestamp_millis();
        let end = chrono::Utc::now().timestamp_millis() + 86_400_000;
        let resp = client(30)
            .get(format!("{BASE}/v1/usage/character-stats"))
            .query(&[("start_unix", start.to_string()), ("end_unix", end.to_string()), ("aggregation_interval", "day".to_string())])
            .header("xi-api-key", env.key("elevenlabs")?)
            .send()?;
        let status = resp.status();
        let text = resp.text()?;
        if !status.is_success() {
            return Err(fail(env, "ElevenLabs usage", status, &text));
        }
        let j: Value = serde_json::from_str(&text)?;
        Ok(j["usage"]["All"].as_array().into_iter().flatten().filter_map(|v| v.as_f64()).sum())
    }

    /// Stop before spending past the environment's limits. Returns usage so far, if known.
    pub fn guard(env: &Environment) -> Result<Option<f64>> {
        let mut used = None;
        if let Some(budget) = env.limits.elevenlabs_budget_characters {
            let (spent, how) = match env.limits.elevenlabs_budget_since.as_deref().map(|s| usage_since(env, s)) {
                Some(Ok(n)) => {
                    used = Some(n);
                    (n, "by ElevenLabs' usage statistics since limits.elevenlabs_budget_since")
                }
                _ => (ledger_total(env), "by this environment's ledger"),
            };
            if spent >= budget as f64 {
                bail!(
                    "ElevenLabs budget reached: {spent} characters used ({how}), budget {budget}. Raise limits.elevenlabs_budget_characters in {} to go on.",
                    env.file.display()
                );
            }
        }
        if let Some(stop) = env.limits.elevenlabs_stop_at_characters {
            let (used, limit) = usage(env)?;
            if used >= stop {
                bail!(
                    "ElevenLabs account at {used} of {limit} characters this period; this environment stops at {stop}. Raise limits.elevenlabs_stop_at_characters in {} to go on.",
                    env.file.display()
                );
            }
        }
        Ok(used)
    }

    /// Record what a call cost in the ledger: ElevenLabs' character-cost header when it sends
    /// one, otherwise the change in its usage statistics across the call.
    pub fn record(env: &Environment, endpoint: &str, header: Option<f64>, before: Option<f64>, run: &str) -> Value {
        let mut characters = header;
        if characters.is_none() {
            if let (Some(b), Some(since)) = (before, env.limits.elevenlabs_budget_since.as_deref()) {
                for wait in [1u64, 3, 6] {
                    std::thread::sleep(std::time::Duration::from_secs(wait));
                    if let Ok(after) = usage_since(env, since) {
                        if after > b {
                            characters = Some(after - b);
                            break;
                        }
                    }
                }
            }
        }
        let line = serde_json::json!({"ts": crate::util::now(), "run": run, "endpoint": endpoint, "characters": characters});
        let _ = std::fs::create_dir_all(&env.runs_dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(ledger(env)) {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
        cost(None, characters, "elevenlabs-characters", characters.is_none())
    }

    fn char_cost(h: &reqwest::header::HeaderMap) -> Option<f64> {
        h.get("character-cost").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok())
    }

    fn post_audio(env: &Environment, path: &str, format: &str, body: &Value, timeout: u64) -> Result<(Vec<u8>, Option<f64>)> {
        let resp = client(timeout)
            .post(format!("{BASE}{path}"))
            .query(&[("output_format", format)])
            .header("xi-api-key", env.key("elevenlabs")?)
            .json(body)
            .send()
            .with_context(|| format!("calling ElevenLabs {path}"))?;
        let status = resp.status();
        let cc = char_cost(resp.headers());
        let bytes = resp.bytes()?.to_vec();
        if !status.is_success() {
            return Err(fail(env, &format!("ElevenLabs {path}"), status, &String::from_utf8_lossy(&bytes)));
        }
        if bytes.is_empty() {
            bail!("ElevenLabs {path} returned no audio");
        }
        Ok((bytes, cc))
    }

    pub fn tts(env: &Environment, voice_id: &str, body: &Value, format: &str) -> Result<(Vec<u8>, Option<f64>)> {
        post_audio(env, &format!("/v1/text-to-speech/{voice_id}"), format, body, 300)
    }

    pub fn sfx(env: &Environment, body: &Value, format: &str) -> Result<(Vec<u8>, Option<f64>)> {
        post_audio(env, "/v1/sound-generation", format, body, 300)
    }

    pub fn music(env: &Environment, body: &Value, format: &str) -> Result<(Vec<u8>, Option<f64>)> {
        post_audio(env, "/v1/music", format, body, 900)
    }

    /// Voice design: a few previews, each with audio and a generated voice id.
    pub fn design(env: &Environment, body: &Value, format: &str) -> Result<(Value, Option<f64>)> {
        let resp = client(300)
            .post(format!("{BASE}/v1/text-to-voice/design"))
            .query(&[("output_format", format)])
            .header("xi-api-key", env.key("elevenlabs")?)
            .json(body)
            .send()
            .context("calling ElevenLabs voice design")?;
        let status = resp.status();
        let cc = char_cost(resp.headers());
        let text = resp.text()?;
        if !status.is_success() {
            return Err(fail(env, "ElevenLabs voice design", status, &text));
        }
        Ok((serde_json::from_str(&text)?, cc))
    }

    /// Save a designed preview as a permanent voice; returns the voice id.
    pub fn save_voice(env: &Environment, body: &Value) -> Result<Value> {
        let resp = client(120)
            .post(format!("{BASE}/v1/text-to-voice"))
            .header("xi-api-key", env.key("elevenlabs")?)
            .json(body)
            .send()
            .context("calling ElevenLabs create voice")?;
        let status = resp.status();
        let text = resp.text()?;
        if !status.is_success() {
            return Err(fail(env, "ElevenLabs create voice", status, &text));
        }
        Ok(serde_json::from_str(&text)?)
    }
}

// ---------------------------------------------------------------- images

pub struct Image {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub ext: String,
    pub model: String,
    pub cost: Value,
    pub usage: Value,
}

fn ext_for(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    }
}

pub fn image_openai(env: &Environment, model: &str, prompt: &str, size: &str, quality: &str) -> Result<Image> {
    let body = json!({"model": model, "prompt": prompt, "size": size, "quality": quality, "n": 1, "output_format": "png"});
    let resp = client(600)
        .post("https://api.openai.com/v1/images/generations")
        .bearer_auth(env.key("openai")?)
        .json(&body)
        .send()
        .context("calling OpenAI images")?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        return Err(fail(env, "OpenAI images", status, &text));
    }
    let j: Value = serde_json::from_str(&text)?;
    let b64 = j["data"][0]["b64_json"].as_str().context("OpenAI returned no image")?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
    let usage = j["usage"].clone();
    let usd = env.prices.get(model).map(|p| {
        (usage["input_tokens"].as_f64().unwrap_or(0.0) * p.input_per_mtok
            + usage["output_tokens"].as_f64().unwrap_or(0.0) * p.output_per_mtok)
            / 1e6
    });
    Ok(Image {
        bytes,
        mime: "image/png".into(),
        ext: "png".into(),
        model: model.into(),
        cost: cost(usd, usage["total_tokens"].as_f64(), "tokens", true),
        usage,
    })
}

/// OpenRouter: image-output chat models answer in `message.images`; image-only models need
/// the images endpoint. Try chat first, then the images endpoint.
pub fn image_openrouter(env: &Environment, model: &str, prompt: &str, aspect_ratio: Option<&str>) -> Result<Image> {
    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "modalities": ["image", "text"],
    });
    if let Some(a) = aspect_ratio {
        body["image_config"] = json!({"aspect_ratio": a});
    }
    let resp = client(600)
        .post("https://openrouter.ai/api/v1/chat/completions")
        .bearer_auth(env.key("openrouter")?)
        .json(&body)
        .send()
        .context("calling OpenRouter")?;
    let status = resp.status();
    let text = resp.text()?;
    if status.is_success() {
        let j: Value = serde_json::from_str(&text)?;
        if let Some(url) = j["choices"][0]["message"]["images"][0]["image_url"]["url"].as_str() {
            let (mime, bytes) = decode_data_url(url)?;
            let usage = j["usage"].clone();
            return Ok(Image {
                ext: ext_for(&mime).into(),
                mime,
                bytes,
                model: j["model"].as_str().unwrap_or(model).into(),
                cost: cost(usage["cost"].as_f64(), usage["total_tokens"].as_f64(), "tokens", false),
                usage,
            });
        }
    }
    // The images endpoint.
    let mut body = json!({"model": model, "prompt": prompt, "n": 1, "response_format": "b64_json"});
    if let Some(a) = aspect_ratio {
        body["aspect_ratio"] = json!(a);
    }
    let resp = client(600)
        .post("https://openrouter.ai/api/v1/images")
        .bearer_auth(env.key("openrouter")?)
        .json(&body)
        .send()
        .context("calling OpenRouter images")?;
    let status2 = resp.status();
    let text2 = resp.text()?;
    if !status2.is_success() {
        return Err(anyhow::anyhow!(
            "OpenRouter gave no image. Chat: HTTP {} {}. Images: HTTP {} {}",
            status.as_u16(),
            env.scrub(&crate::util::truncate(&text, 300)),
            status2.as_u16(),
            env.scrub(&crate::util::truncate(&text2, 300))
        ));
    }
    let j: Value = serde_json::from_str(&text2)?;
    let b64 = j["data"][0]["b64_json"].as_str().context("OpenRouter images returned no b64_json")?;
    let mime = j["data"][0]["media_type"].as_str().unwrap_or("image/png").to_string();
    let usage = j["usage"].clone();
    Ok(Image {
        bytes: base64::engine::general_purpose::STANDARD.decode(b64)?,
        ext: ext_for(&mime).into(),
        mime,
        model: model.into(),
        cost: cost(usage["cost"].as_f64(), usage["total_tokens"].as_f64(), "tokens", false),
        usage,
    })
}

fn decode_data_url(url: &str) -> Result<(String, Vec<u8>)> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',').context("bad data url")?;
        let mime = meta.split(';').next().unwrap_or("image/png").to_string();
        return Ok((mime, base64::engine::general_purpose::STANDARD.decode(data)?));
    }
    let resp = client(120).get(url).send()?;
    let mime = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/png")
        .to_string();
    Ok((mime, resp.bytes()?.to_vec()))
}

// ---------------------------------------------------------------- Freesound

pub mod freesound {
    use super::*;

    const FIELDS: &str = "id,name,username,license,duration,description,tags,previews,url,avg_rating,num_downloads";

    /// Text search, limited to licences the library can record (CC0 and CC BY).
    pub fn search(env: &Environment, query: &str, max_seconds: Option<f64>, count: u32) -> Result<Vec<Value>> {
        let mut filter = String::from("license:(\"Creative Commons 0\" OR \"Attribution\")");
        if let Some(m) = max_seconds {
            filter.push_str(&format!(" duration:[0 TO {m}]"));
        }
        let count = count.clamp(1, 30).to_string();
        let resp = client(60)
            .get("https://freesound.org/apiv2/search/")
            .query(&[
                ("query", query),
                ("filter", filter.as_str()),
                ("fields", FIELDS),
                ("page_size", count.as_str()),
                ("token", env.key("freesound")?),
            ])
            .send()
            .context("calling Freesound")?;
        let status = resp.status();
        let text = resp.text()?;
        if !status.is_success() {
            return Err(fail(env, "Freesound search", status, &text));
        }
        let j: Value = serde_json::from_str(&text)?;
        Ok(j["results"].as_array().cloned().unwrap_or_default())
    }

    pub fn sound(env: &Environment, id: u64) -> Result<Value> {
        let resp = client(60)
            .get(format!("https://freesound.org/apiv2/sounds/{id}/"))
            .query(&[("fields", FIELDS), ("token", env.key("freesound")?)])
            .send()?;
        let status = resp.status();
        let text = resp.text()?;
        if !status.is_success() {
            return Err(fail(env, "Freesound sound", status, &text));
        }
        Ok(serde_json::from_str(&text)?)
    }

    pub fn download(url: &str) -> Result<Vec<u8>> {
        let resp = client(120).get(url).send()?;
        if !resp.status().is_success() {
            bail!("Freesound preview download -> HTTP {}", resp.status().as_u16());
        }
        Ok(resp.bytes()?.to_vec())
    }

    /// Freesound licence URL -> (library licence tag value, words for the credit).
    pub fn licence(url: &str) -> Option<(&'static str, &'static str)> {
        if url.contains("publicdomain/zero") {
            Some(("cc0", "CC0"))
        } else if url.contains("licenses/by/") {
            Some(("cc-by", "CC BY"))
        } else {
            None
        }
    }
}
