use sha2::{Digest, Sha256};
use std::path::Path;

pub fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A run id that sorts by time and says which agent it was: 20261127-153012-voice-line-3f9a.
pub fn new_run_id(agent: &str) -> String {
    let u = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"), agent, &u[..4])
}

/// The last commit that touched a file, and whether the file has changes since.
pub fn git_version(file: &Path) -> serde_json::Value {
    let dir = file.parent().unwrap_or(Path::new("."));
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let name = file.file_name().unwrap().to_string_lossy().to_string();
    let commit = run(&["log", "-1", "--format=%H", "--", &name]).filter(|s| !s.is_empty());
    let dirty = run(&["status", "--porcelain", "--", &name]).map(|s| !s.is_empty());
    serde_json::json!({"commit": commit, "uncommitted_changes": dirty})
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [{} more bytes]", &s[..end], s.len() - end)
}
