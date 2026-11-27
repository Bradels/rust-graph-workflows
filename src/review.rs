//! Review from a phone: when a run pauses, write a form (for a folder-based form server) with links to the files; when the
//! form is answered, resume the run with that answer. Only used when the environment has
//! a [review] table.

use crate::engine::{Answer, Engine, State};
use crate::env::Environment;
use anyhow::Result;
use serde_json::{Value, json};
use std::path::PathBuf;

fn form_id(run_id: &str) -> String {
    format!("rgw-{run_id}")
}

pub fn link(env: &Environment, run_id: &str) -> Option<String> {
    env.review.as_ref().map(|r| format!("{}/forms/{}", r.base_url, form_id(run_id)))
}

fn download_name(run_id: &str, asset: &str, file: &str) -> String {
    let ext = std::path::Path::new(file).extension().and_then(|e| e.to_str()).unwrap_or("bin");
    format!("review-{}-{}.{}", run_id, asset.replace('@', "-"), ext)
}

pub fn publish(env: &Environment, st: &State) -> Result<()> {
    let Some(r) = &env.review else { return Ok(()) };
    clear(env, &st.run_id);
    let downloads = r.forms_data.join("downloads");
    std::fs::create_dir_all(&downloads)?;
    std::fs::create_dir_all(r.forms_data.join("forms"))?;
    let mut intro = String::new();
    if let Some(m) = &st.message {
        intro.push_str(m);
        intro.push_str("\n\n");
    }
    let mut options = vec![];
    for item in st.review.as_array().into_iter().flatten() {
        let asset = item["asset"].as_str().unwrap_or("");
        let file = item["file"].as_str().unwrap_or("");
        let name = download_name(&st.run_id, asset, file);
        std::fs::copy(file, downloads.join(&name))?;
        let what = item["request"]["text"].as_str()
            .or(item["request"]["prompt"].as_str())
            .or(item["request"]["voice_description"].as_str())
            .or(item["request"]["name"].as_str())
            .unwrap_or("");
        intro.push_str(&format!("- [{asset}](/downloads/{name}): {}\n", what.replace('\n', " ")));
        if let Some(fb) = item["from_feedback"].as_str() {
            intro.push_str(&format!("  - answers: {fb}\n"));
        }
        if let Some(c) = item["credit"].as_str() {
            intro.push_str(&format!("  - credit: {c}\n"));
        }
        // Pictures and sounds show on the form itself (RIDGE draws ![..](..) as an image or audio player).
        let lower = name.to_ascii_lowercase();
        if [".png", ".jpg", ".jpeg", ".webp", ".gif", ".mp3", ".wav", ".ogg", ".m4a", ".flac"].iter().any(|e| lower.ends_with(e)) {
            intro.push_str(&format!("\n![{asset}](/downloads/{name})\n\n"));
        }
        options.push(asset.to_string());
    }
    intro.push_str(&format!("\nRun `{}`, agent {} {}.", st.run_id, st.agent.name, st.agent.version));
    let mut questions = vec![json!({"id": "decision", "label": "Your answer", "type": "choice",
        "options": ["approve", "retry", "edit", "stop"],
        "help": "approve keeps it; retry makes another version using your notes; edit replaces the text or prompt with yours; stop ends the run."})];
    if options.len() > 1 {
        questions.push(json!({"id": "pick", "label": "Which one? (for approve)", "type": "choice", "options": options}));
    }
    questions.push(json!({"id": "text", "label": "Notes, or the edited text", "type": "long", "help": "Optional for approve."}));
    let form = json!({"title": format!("Review: {}", st.agent.name), "intro": intro, "questions": questions,
                      "rgw": {"run_id": st.run_id, "seq": st.seq}});
    let path = r.forms_data.join("forms").join(format!("{}.json", form_id(&st.run_id)));
    std::fs::write(path, serde_json::to_string_pretty(&form)?)?;
    Ok(())
}

pub fn clear(env: &Environment, run_id: &str) {
    let Some(r) = &env.review else { return };
    let _ = std::fs::remove_file(r.forms_data.join("forms").join(format!("{}.json", form_id(run_id))));
    if let Ok(dir) = std::fs::read_dir(r.forms_data.join("downloads")) {
        let prefix = format!("review-{run_id}-");
        for f in dir.flatten() {
            if f.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

/// Resume every run whose review form has a new answer. Returns what happened.
pub fn poll(eng: &Engine) -> Result<Vec<Value>> {
    let Some(r) = &eng.env.review else { return Ok(vec![]) };
    let forms: PathBuf = r.forms_data.join("forms");
    let mut out = vec![];
    let Ok(dir) = std::fs::read_dir(&forms) else { return Ok(out) };
    for f in dir.flatten() {
        let name = f.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_prefix("rgw-").and_then(|n| n.strip_suffix(".json")) else { continue };
        let answers_file = r.forms_data.join("answers").join(&name);
        let Ok(text) = std::fs::read_to_string(&answers_file) else { continue };
        let answers: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let Some(last) = answers.as_array().and_then(|a| a.last()) else { continue };
        let a = &last["answers"];
        let decision = a["decision"].as_str().unwrap_or("").to_string();
        if decision.is_empty() {
            continue;
        }
        // Answers are consumed: move them aside so the same answer is never applied twice.
        let used = r.forms_data.join("answers").join(format!("{name}.used-{}", last["submittedAt"]));
        std::fs::rename(&answers_file, &used)?;
        let answer = Answer {
            decision,
            text: a["text"].as_str().filter(|t| !t.trim().is_empty()).map(String::from),
            pick: a["pick"].as_str().filter(|t| !t.is_empty()).map(String::from),
            by: eng.env.asked_by.clone(),
        };
        let res = eng.resume(id, answer).unwrap_or_else(|e| json!({"run_id": id, "error": format!("{e:#}")}));
        out.push(res);
    }
    Ok(out)
}
