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

/// Wait for a child process, reading its output as it comes (so a large output never stalls it),
/// and kill it after `timeout`. Returns the exit code, standard output and standard error.
pub fn wait_with_timeout(mut child: std::process::Child, timeout: std::time::Duration) -> anyhow::Result<(Option<i32>, String, String)> {
    use std::io::Read;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut b = vec![];
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_end(&mut b);
        }
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = vec![];
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_end(&mut b);
        }
        b
    });
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).to_string();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).to_string();
    Ok((status.code(), stdout, stderr))
}

/// The last commit that touched a file, and whether the file has changes since. Asked of git
/// once per file and modification time, so a run that starts many runs does not ask each time.
pub fn git_version(file: &Path) -> serde_json::Value {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<(std::path::PathBuf, Option<std::time::SystemTime>), serde_json::Value>>> = OnceLock::new();
    let key = (file.to_path_buf(), std::fs::metadata(file).and_then(|m| m.modified()).ok());
    if let Some(v) = SEEN.get_or_init(Default::default).lock().unwrap().get(&key) {
        return v.clone();
    }
    let v = git_version_now(file);
    SEEN.get_or_init(Default::default).lock().unwrap().insert(key, v.clone());
    v
}

fn git_version_now(file: &Path) -> serde_json::Value {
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
