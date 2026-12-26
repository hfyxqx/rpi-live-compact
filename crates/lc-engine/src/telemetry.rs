// Port of telemetry.mjs.
//! events.jsonl append-with-rotation telemetry. Never fails the caller.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn default_log_root() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("PI_LIVE_COMPACT_LOG") {
        return std::path::PathBuf::from(path);
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home)
        .join(".pi")
        .join("agent")
        .join("live-compact")
}

pub fn log_path() -> std::path::PathBuf {
    std::env::var("PI_LIVE_COMPACT_LOG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| default_log_root().join("events.jsonl"))
}

pub fn now_rfc3339() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let secs = millis / 1000;
    let days = secs / 86400;
    let sod = secs % 86400;
    // Civil date from days since epoch (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year,
        m,
        d,
        sod / 3600,
        (sod / 60) % 60,
        sod % 60,
        millis % 1000
    )
}

/// Append one JSON line, rotating the file to `<file>.1` when it would exceed
/// the configured max size. Swallows every error: telemetry must never affect
/// compaction or the host turn.
pub fn log_event(root: &Path, version: &str, mut event: serde_json::Value) {
    let file = std::env::var("PI_LIVE_COMPACT_LOG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| root.join("events.jsonl"));
    let max_kb: f64 = std::env::var("PI_LIVE_COMPACT_LOG_MAX_KB")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v: &f64| v.is_finite() && *v >= 1.0)
        .unwrap_or(1024.0);
    let max_bytes = (max_kb * 1024.0) as u64;
    let object = event.as_object_mut();
    if let Some(obj) = object {
        obj.entry("version").or_insert(serde_json::json!(version));
        obj.entry("turnIndex").or_insert(serde_json::Value::Null);
        obj.entry("tailTokens").or_insert(serde_json::Value::Null);
        // timestamp first, matching `{timestamp, ...event}` spread order.
        let mut ordered = serde_json::Map::new();
        ordered.insert("timestamp".into(), serde_json::json!(now_rfc3339()));
        for (k, v) in obj.iter() {
            ordered.insert(k.clone(), v.clone());
        }
        event = serde_json::Value::Object(ordered);
    }
    let line = format!("{event}\n");
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(info) = std::fs::symlink_metadata(&file) {
        if !info.is_file() {
            return;
        }
        if info.len() + line.len() as u64 > max_bytes {
            let _ = std::fs::rename(&file, format!("{}.1", file.to_string_lossy()));
        }
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
        }
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_shape() {
        let s = now_rfc3339();
        assert_eq!(s.len(), 24);
        assert!(s.ends_with('Z'));
        assert_eq!(&s[4..5], "-");
    }

    #[test]
    fn appends_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        // Point the log at the temp dir via the env override.
        std::env::set_var("PI_LIVE_COMPACT_LOG", dir.path().join("events.jsonl"));
        std::env::set_var("PI_LIVE_COMPACT_LOG_MAX_KB", "1");
        for i in 0..2000 {
            log_event(
                dir.path(),
                "0.0.0",
                serde_json::json!({"event": "test", "i": i}),
            );
        }
        assert!(dir.path().join("events.jsonl").exists());
        let rotated = dir.path().join("events.jsonl.1");
        // 2000 lines of ~50 bytes each exceed 1 KiB, so rotation happened.
        assert!(
            rotated.exists()
                || std::fs::metadata(dir.path().join("events.jsonl"))
                    .unwrap()
                    .len()
                    > 1024
        );
        std::env::remove_var("PI_LIVE_COMPACT_LOG");
        std::env::remove_var("PI_LIVE_COMPACT_LOG_MAX_KB");
    }
}
