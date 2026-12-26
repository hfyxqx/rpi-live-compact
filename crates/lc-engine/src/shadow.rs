// Derived from DSH Live Compact shadow storage. Port of shadow.mjs.
//! Private per-session backup vault: v3 (`<key>.txt` + `<key>.meta.json`) and
//! legacy v2 (`<key>.json` with embedded text), sha256-verified, quota-pruned,
//! with cross-process pin/evict activity markers.

use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::plan::BackupInfo;

pub const RECALL_MAX_BYTES: u64 = 8 * 1024 * 1024;
const META_MAX_BYTES: u64 = 64 * 1024;
const VERSIONS: [&str; 2] = ["v3", "v2"];
const DEFAULT_MAX_MB: f64 = 512.0;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub fn session_key(session_id: &str) -> String {
    let h = sha256_hex(session_id.as_bytes());
    h[..32].to_string()
}

pub fn target_key(session_id: &str, target_id: &str) -> String {
    let mut input = session_id.as_bytes().to_vec();
    input.push(0);
    input.extend_from_slice(target_id.as_bytes());
    let h = sha256_hex(&input);
    h[..32].to_string()
}

fn key_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[0-9a-f]{32}$").unwrap())
}

fn activity_marker_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^([0-9a-f]{32})\.(pin|evict)\.([1-9]\d{0,9})\.[0-9a-f-]{36}$").unwrap()
    })
}

fn directory_info(path: &Path) -> Option<std::fs::Metadata> {
    match std::fs::symlink_metadata(path) {
        Ok(info) => {
            if !info.is_dir() {
                // unsafe_shadow_directory: caller treats any error as failure.
                return None;
            }
            Some(info)
        }
        Err(_) => None,
    }
}

fn set_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn make_private_dir(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(info) => {
            if !info.is_dir() {
                return Err("unsafe_shadow_directory".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if info.permissions().mode() & 0o777 != 0o700 {
                    return Err("unprotected_shadow_directory".into());
                }
            }
            #[cfg(not(unix))]
            let _ = info;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
            set_private(path);
            let info = directory_info(path).ok_or("unprotected_shadow_directory")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if info.permissions().mode() & 0o777 != 0o700 {
                    return Err("unprotected_shadow_directory".into());
                }
            }
            #[cfg(not(unix))]
            let _ = info;
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(())
}

/// A live activity marker; dropping it removes the file.
pub struct PinGuard {
    path: PathBuf,
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(not(unix))]
    let _ = pid;
    #[cfg(unix)]
    {
        // kill(pid, 0): ESRCH means dead.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        err.raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        // No cheap liveness probe; be conservative and treat markers as alive.
        true
    }
}

fn activity_marker(dir: &Path, key: &str, kind: &str) -> Option<PinGuard> {
    let marker = dir.join(format!(
        "{key}.{kind}.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600));
    }
    Some(PinGuard { path: marker })
}

fn active_keys(dir: &Path, kind: &str, key: Option<&str>) -> std::collections::HashSet<String> {
    let mut keys = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return keys;
    };
    let re = activity_marker_re();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(caps) = re.captures(&name) else {
            continue;
        };
        if caps.get(2).map(|m| m.as_str()) != Some(kind) {
            continue;
        }
        let marker_key = caps[1].to_string();
        if let Some(key) = key {
            if marker_key != key {
                continue;
            }
        }
        let pid: u32 = caps
            .get(3)
            .map(|m| m.as_str())
            .unwrap_or("")
            .parse()
            .unwrap_or(0);
        if pid == 0 || pid > 0x7fffffff {
            continue;
        }
        if pid != std::process::id() && !pid_alive(pid) {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        keys.insert(marker_key);
    }
    keys
}

/// Port of pinShadowSession. Returns a guard whose lifetime marks the session
/// active for eviction purposes.
pub fn pin_shadow_session(root: &Path, session_id: &str) -> Option<PinGuard> {
    if session_id.is_empty() {
        return None;
    }
    let base = root.to_path_buf();
    make_private_dir(&base).ok()?;
    let dir = base.join(".active");
    make_private_dir(&dir).ok()?;
    let key = session_key(session_id);
    let guard = activity_marker(&dir, &key, "pin")?;
    // A new session pins before it checks for eviction, so either it sees the
    // evictor or the evictor sees this live session before removing files.
    if !active_keys(&dir, "evict", Some(&key)).is_empty() {
        return None;
    }
    Some(guard)
}

pub fn session_dir(root: &Path, version: &str, key: &str) -> Option<PathBuf> {
    let version_path = root.join(version);
    let path = version_path.join(key);
    if directory_info(root).is_some()
        && directory_info(&version_path).is_some()
        && directory_info(&path).is_some()
    {
        Some(path)
    } else {
        None
    }
}

pub fn has_shadow_session(root: &Path, session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    let key = session_key(session_id);
    VERSIONS
        .iter()
        .any(|v| session_dir(root, v, &key).is_some())
}

pub fn vault_directory(root: &Path, session_id: &str) -> PathBuf {
    root.join("v3").join(session_key(session_id))
}

fn read_regular_file(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, ShadowErr> {
    let info = match std::fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(_) => return Ok(None),
    };
    if !info.is_file() || info.len() > limit {
        return Err(ShadowErr::InvalidRecord("invalid_record".into()));
    }
    let bytes =
        std::fs::read(path).map_err(|_| ShadowErr::InvalidRecord("invalid_record".into()))?;
    if bytes.len() as u64 > limit {
        return Err(ShadowErr::InvalidRecord("invalid_record".into()));
    }
    Ok(Some(bytes))
}

#[derive(Debug)]
pub enum ShadowErr {
    /// Message is the JS error `message` (e.g. "invalid_record", "changed_body").
    InvalidRecord(String),
    BytesMismatch,
    Sha256Mismatch,
    LinesMismatch,
}

impl From<String> for ShadowErr {
    fn from(m: String) -> Self {
        ShadowErr::InvalidRecord(m)
    }
}

impl std::fmt::Display for ShadowErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShadowErr::InvalidRecord(m) => write!(f, "{m}"),
            ShadowErr::BytesMismatch => write!(f, "bytes_mismatch"),
            ShadowErr::Sha256Mismatch => write!(f, "sha256_mismatch"),
            ShadowErr::LinesMismatch => write!(f, "lines_mismatch"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Meta {
    pub target_id: String,
    pub archive_kind: Option<String>,
    pub transcript_version: Option<u64>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub sha256: String,
    pub bytes: u64,
    pub lines: u64,
    pub ts: String,
    pub full_output_path: Option<String>,
    pub text: Option<String>, // v2 only
}

fn parse_record(data: &[u8], session_id: &str, key: &str) -> Result<Meta, ShadowErr> {
    let text =
        std::str::from_utf8(data).map_err(|_| ShadowErr::InvalidRecord("invalid_record".into()))?;
    let meta: Value = serde_json::from_str(text)
        .map_err(|_| ShadowErr::InvalidRecord("invalid_record".into()))?;
    let target_id = meta
        .get("targetId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ShadowErr::InvalidRecord("invalid_record".into()))?;
    if target_key(session_id, target_id) != key {
        return Err(ShadowErr::InvalidRecord("invalid_record".into()));
    }
    let sha = meta.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
    if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ShadowErr::InvalidRecord("invalid_record".into()));
    }
    Ok(Meta {
        target_id: target_id.to_string(),
        archive_kind: meta
            .get("archiveKind")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        transcript_version: meta.get("transcriptVersion").and_then(|v| v.as_u64()),
        tool_call_id: meta
            .get("toolCallId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        tool_name: meta
            .get("toolName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        sha256: sha.to_string(),
        bytes: meta.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0),
        lines: meta.get("lines").and_then(|v| v.as_u64()).unwrap_or(0),
        ts: meta
            .get("ts")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        full_output_path: meta
            .get("fullOutputPath")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        text: meta
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

#[derive(Clone, Debug)]
pub struct RecordRef {
    pub dir: PathBuf,
    pub key: String,
    pub version: &'static str,
}

pub struct ReadOpts<'a> {
    pub max_bytes: u64,
    pub tool_call_id: Option<&'a str>,
    pub cut_id: Option<&'a str>,
    pub metadata_only: bool,
}

impl Default for ReadOpts<'_> {
    fn default() -> Self {
        Self {
            max_bytes: RECALL_MAX_BYTES,
            tool_call_id: None,
            cut_id: None,
            metadata_only: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Record {
    pub target_id: String,
    pub archive_kind: Option<String>,
    pub transcript_version: Option<u64>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub sha256: String,
    pub bytes: u64,
    pub lines: u64,
    pub ts: String,
    pub full_output_path: Option<String>,
    pub text: String,
    pub path: Option<String>,
}

pub struct ShadowStore {
    pub root: PathBuf,
    pub max_bytes: u64,
}

impl ShadowStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            max_bytes: (DEFAULT_MAX_MB * 1024.0 * 1024.0) as u64,
        }
    }

    pub fn with_max_mb(mut self, max_mb: f64) -> Self {
        if max_mb.is_finite() && max_mb >= 1.0 {
            self.max_bytes = (max_mb * 1024.0 * 1024.0) as u64;
        }
        self
    }

    pub fn session_dir(&self, version: &str, session_id: &str) -> Option<PathBuf> {
        session_dir(&self.root, version, &session_key(session_id))
    }

    pub fn records(&self, session_id: &str) -> Vec<RecordRef> {
        let mut out = Vec::new();
        let key = session_key(session_id);
        for version in VERSIONS {
            let Some(dir) = session_dir(&self.root, version, &key) else {
                continue;
            };
            let suffix = if version == "v3" {
                ".meta.json"
            } else {
                ".json"
            };
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(suffix))
                .collect();
            names.sort();
            for name in names {
                let target = &name[..name.len() - suffix.len()];
                if key_re().is_match(target) {
                    out.push(RecordRef {
                        dir: dir.clone(),
                        key: target.to_string(),
                        version,
                    });
                }
            }
        }
        out
    }

    pub fn read_shadow_record(
        &self,
        dir: &Path,
        key: &str,
        version: &str,
        session_id: &str,
        opts: &ReadOpts,
    ) -> Result<Option<Record>, ShadowErr> {
        let legacy = version == "v2";
        let file = dir.join(format!(
            "{key}{}",
            if legacy { ".json" } else { ".meta.json" }
        ));
        let limit = if legacy {
            opts.max_bytes
        } else {
            META_MAX_BYTES.min(opts.max_bytes)
        };
        let Some(data) = read_regular_file(&file, limit)? else {
            return Ok(None);
        };
        let meta = parse_record(&data, session_id, key)?;
        if let Some(want) = opts.tool_call_id {
            if meta.tool_call_id != want {
                return Ok(None);
            }
        }
        if let Some(cut_id) = opts.cut_id {
            // `cut:` must never match archive-bearing records; for plain cut
            // records either id field must match the requested cut id.
            if meta.archive_kind.is_some()
                || (meta.target_id != cut_id && meta.tool_call_id != cut_id)
            {
                return Ok(None);
            }
        }
        if opts.metadata_only {
            return Ok(Some(Record {
                target_id: meta.target_id.clone(),
                archive_kind: meta.archive_kind.clone(),
                transcript_version: meta.transcript_version,
                tool_call_id: meta.tool_call_id.clone(),
                tool_name: meta.tool_name.clone(),
                sha256: meta.sha256.clone(),
                bytes: meta.bytes,
                lines: meta.lines,
                ts: meta.ts.clone(),
                full_output_path: meta.full_output_path.clone(),
                text: String::new(),
                path: None,
            }));
        }
        let (body, text) = if legacy {
            let text = meta
                .text
                .clone()
                .ok_or_else(|| ShadowErr::InvalidRecord("invalid_record".into()))?;
            (text.as_bytes().to_vec(), text)
        } else {
            let body_path = dir.join(format!("{key}.txt"));
            let body = read_regular_file(&body_path, opts.max_bytes)?
                .ok_or_else(|| ShadowErr::InvalidRecord("invalid_record".into()))?;
            if meta.bytes != body.len() as u64 {
                return Err(ShadowErr::BytesMismatch);
            }
            let text = String::from_utf8_lossy(&body).into_owned();
            (body, text.clone())
        };
        if sha256_hex(&body) != meta.sha256 {
            return Err(ShadowErr::Sha256Mismatch);
        }
        let lines = text.split('\n').count() as u64;
        if !legacy && lines != meta.lines {
            return Err(ShadowErr::LinesMismatch);
        }
        Ok(Some(Record {
            target_id: meta.target_id,
            archive_kind: meta.archive_kind,
            transcript_version: meta.transcript_version,
            tool_call_id: meta.tool_call_id,
            tool_name: meta.tool_name,
            sha256: meta.sha256,
            bytes: body.len() as u64,
            lines,
            ts: meta.ts,
            full_output_path: meta.full_output_path,
            text,
            path: if legacy {
                None
            } else {
                Some(
                    dir.join(format!("{key}.txt"))
                        .to_string_lossy()
                        .into_owned(),
                )
            },
        }))
    }

    /// Direct, session-scoped lookup for a queued fold at commit time.
    pub fn verify_fold(&self, target: &str, checksum: &str, session_id: &str) -> bool {
        let Some(dir) = self.session_dir("v3", session_id) else {
            return false;
        };
        let key = target_key(session_id, target);
        let opts = ReadOpts {
            tool_call_id: Some(target),
            ..Default::default()
        };
        match self.read_shadow_record(&dir, &key, "v3", session_id, &opts) {
            Ok(Some(record)) => {
                record.archive_kind.as_deref() == Some("fold") && record.sha256 == checksum
            }
            _ => false,
        }
    }

    fn dir_bytes(&self, path: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    }

    /// Port of pruneShadow: evict oldest inactive session directories over the
    /// quota, skipping pinned sessions.
    pub fn prune(&self, session_id: &str, turn_index: Option<i64>) {
        let current_key = session_key(session_id);
        let mut total_bytes = 0u64;
        let mut directories: Vec<(PathBuf, String, std::time::SystemTime, u64)> = Vec::new();
        for version in VERSIONS {
            let folder = self.root.join(version);
            if directory_info(&folder).is_none() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !key_re().is_match(&name) {
                    continue;
                }
                let path = entry.path();
                let Some(info) = directory_info(&path) else {
                    continue;
                };
                let bytes = self.dir_bytes(&path);
                total_bytes += bytes;
                if name != current_key {
                    let mtime = info
                        .accessed()
                        .and_then(|_| info.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    directories.push((path, name, mtime, bytes));
                }
            }
        }
        if total_bytes <= self.max_bytes {
            return;
        }
        directories.sort_by_key(|(_, _, mtime, _)| *mtime);
        let activity_dir = self.root.join(".active");
        if make_private_dir(&activity_dir).is_err() {
            return;
        }
        let pinned = active_keys(&activity_dir, "pin", None);
        for (path, key, _mtime, bytes) in directories {
            if total_bytes <= self.max_bytes {
                break;
            }
            if pinned.contains(&key) {
                continue;
            }
            let Some(_release) = activity_marker(&activity_dir, &key, "evict") else {
                continue;
            };
            if !active_keys(&activity_dir, "pin", Some(&key)).is_empty() {
                continue;
            }
            match std::fs::remove_dir_all(&path) {
                Ok(()) => {
                    total_bytes -= bytes;
                    crate::telemetry::log_event(
                        &self.root,
                        crate::telemetry::VERSION,
                        json!({
                            "event": "shadow_eviction", "result": "removed", "bytes": bytes,
                            "totalBytes": total_bytes, "turnIndex": turn_index,
                        }),
                    );
                }
                Err(_) => {
                    crate::telemetry::log_event(
                        &self.root,
                        crate::telemetry::VERSION,
                        json!({
                            "event": "shadow_eviction", "result": "failed", "turnIndex": turn_index,
                        }),
                    );
                }
            }
        }
        if total_bytes > self.max_bytes {
            crate::telemetry::log_event(
                &self.root,
                crate::telemetry::VERSION,
                json!({
                    "event": "shadow_eviction", "result": "over_limit", "totalBytes": total_bytes,
                    "maxBytes": self.max_bytes, "turnIndex": turn_index,
                }),
            );
        }
    }

    /// Port of rememberOriginal.
    pub fn remember_original(
        &self,
        _cut: &crate::plan::Cut,
        remember: &RememberCut,
        session_id: &str,
        turn_index: Option<i64>,
        defer_prune: bool,
    ) -> BackupInfo {
        let target_id = if !remember.target_id.is_empty() {
            remember.target_id.clone()
        } else {
            remember.tool_call_id.clone()
        };
        let unavailable = |status: BackupStatus, reason: Option<&str>| {
            crate::telemetry::log_event(
                &self.root,
                crate::telemetry::VERSION,
                json!({
                    "event": "shadow", "result": status.as_str(), "targetId": target_id,
                    "reason": reason, "turnIndex": turn_index,
                }),
            );
            BackupInfo {
                status: status.kind(),
                path: None,
                reason: reason.map(|s| s.to_string()),
            }
        };
        if target_id.is_empty() || session_id.is_empty() {
            return unavailable(
                BackupStatus::Unavailable,
                Some(if target_id.is_empty() {
                    "missing_target"
                } else {
                    "missing_session"
                }),
            );
        }
        let base = self.root.clone();
        let session = session_key(session_id);
        let key = target_key(session_id, &target_id);
        let body = remember.text.as_bytes().to_vec();
        let checksum = sha256_hex(&body);
        let result = (|| -> Result<BackupInfo, ShadowErr> {
            make_private_dir(&base)?;
            let folder = base.join("v3");
            make_private_dir(&folder)?;
            let dir = folder.join(&session);
            make_private_dir(&dir)?;
            let max_bytes = META_MAX_BYTES.max(body.len() as u64);
            let opts = ReadOpts {
                max_bytes,
                ..Default::default()
            };
            if let Some(prior) = self.read_shadow_record(&dir, &key, "v3", session_id, &opts)? {
                if prior.sha256 != checksum {
                    return Err(ShadowErr::InvalidRecord("changed_body".into()));
                }
                return Ok(BackupInfo {
                    status: BackupStatus::Exists.kind(),
                    path: prior.path,
                    reason: None,
                });
            }
            // Legacy v2 cross-check.
            if let Some(old_dir) = session_dir(&base, "v2", &session) {
                let old_opts = ReadOpts {
                    max_bytes: (RECALL_MAX_BYTES.max(body.len() as u64 * 6 + META_MAX_BYTES)),
                    ..Default::default()
                };
                if let Some(old) =
                    self.read_shadow_record(&old_dir, &key, "v2", session_id, &old_opts)?
                {
                    if old.sha256 != checksum {
                        return Err(ShadowErr::InvalidRecord("changed_body".into()));
                    }
                }
            }
            if remember.archive_kind.is_some()
                && (body.len() as u64 > RECALL_MAX_BYTES
                    || self.dir_bytes(&dir) + body.len() as u64 + 2048 > self.max_bytes)
            {
                return Ok(unavailable(BackupStatus::Full, Some("archive_limit")));
            }
            let body_path = dir.join(format!("{key}.txt"));
            let meta_path = dir.join(format!("{key}.meta.json"));
            if std::env::var("PI_LIVE_COMPACT_DEBUG").is_ok() {
                let body_exists = body_path.exists();
                let prior_sha = std::fs::read(&body_path)
                    .map(|b| sha256_hex(&b))
                    .unwrap_or_default();
                eprintln!(
                    "[live-compact] remember body_path={} exists={} body_sha={} want_sha={} len={}",
                    body_path.display(),
                    body_exists,
                    &prior_sha[..16.min(prior_sha.len())],
                    &checksum[..16.min(checksum.len())],
                    body.len()
                );
            }
            if !write_new_file(&body_path, &body)? {
                let existing = read_regular_file(&body_path, body.len() as u64)?
                    .ok_or_else(|| ShadowErr::InvalidRecord("changed_body".into()))?;
                if sha256_hex(&existing) != checksum {
                    return Err(ShadowErr::InvalidRecord("changed_body".into()));
                }
            }
            let mut meta = json!({
                "targetId": target_id,
                "toolCallId": remember.tool_call_id,
                "toolName": remember.tool_name,
                "sha256": checksum,
                "bytes": body.len(),
                "lines": remember.text.split('\n').count(),
                "ts": crate::telemetry::now_rfc3339(),
            });
            if let Some(kind) = remember.archive_kind {
                meta["archiveKind"] = json!(kind);
                if kind == "fold" {
                    meta["transcriptVersion"] = json!(2);
                }
            }
            if let Some(p) = &remember.full_output_path {
                if p.len() <= 4096 {
                    meta["fullOutputPath"] = json!(p);
                }
            }
            let stored =
                write_new_file(&meta_path, serde_json::to_string(&meta).unwrap().as_bytes())?;
            if !stored {
                let check = self.read_shadow_record(
                    &dir,
                    &key,
                    "v3",
                    session_id,
                    &ReadOpts {
                        max_bytes,
                        ..Default::default()
                    },
                )?;
                if check.map(|c| c.sha256).as_deref() != Some(checksum.as_str()) {
                    return Err(ShadowErr::InvalidRecord("changed_body".into()));
                }
            }
            if !defer_prune {
                self.prune(session_id, turn_index);
            }
            Ok(BackupInfo {
                status: if stored {
                    BackupStatus::Stored.kind()
                } else {
                    BackupStatus::Exists.kind()
                },
                path: Some(body_path.to_string_lossy().into_owned()),
                reason: None,
            })
        })();
        match result {
            Ok(info) => info,
            Err(ShadowErr::InvalidRecord(m)) => unavailable(BackupStatus::Mismatch, Some(&m)),
            Err(e) => unavailable(BackupStatus::Unavailable, Some(&e.to_string())),
        }
    }

    pub fn load_preferences(&self, session_id: &str) -> Option<Preferences> {
        if session_id.is_empty() {
            return None;
        }
        let dir = self.root.join(".settings");
        if directory_info(&self.root).is_none() || directory_info(&dir).is_none() {
            return None;
        }
        let _ = make_private_dir(&self.root);
        let _ = make_private_dir(&dir);
        let file = dir.join(format!("{}.json", session_key(session_id)));
        let bytes = read_regular_file(&file, 1024).ok().flatten()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        let preset = value.get("preset").and_then(|v| v.as_str())?;
        if !matches!(preset, "latest" | "experimental" | "paper-v1") {
            return None;
        }
        let frozen = value.get("frozen").and_then(|v| v.as_bool())?;
        Some(Preferences {
            preset: preset.to_string(),
            frozen,
            enabled: value.get("enabled").and_then(|v| v.as_bool()),
            panel: value.get("panel").and_then(|v| v.as_bool()),
            statusbar: value.get("statusbar").and_then(|v| v.as_bool()),
        })
    }

    pub fn save_preferences(&self, session_id: &str, prefs: &Preferences) -> bool {
        if session_id.is_empty() {
            return false;
        }
        let dir = self.root.join(".settings");
        let _ = make_private_dir(&self.root);
        let _ = make_private_dir(&dir);
        let target = dir.join(format!("{}.json", session_key(session_id)));
        let staging = target.with_file_name(format!(
            "{}.{}",
            session_key(session_id),
            uuid::Uuid::new_v4()
        ));
        let value = json!({
            "preset": prefs.preset, "frozen": prefs.frozen,
            "enabled": prefs.enabled, "panel": prefs.panel, "statusbar": prefs.statusbar,
        });
        if std::fs::write(&staging, serde_json::to_string(&value).unwrap()).is_err() {
            let _ = std::fs::remove_file(&staging);
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600));
        }
        let ok = std::fs::rename(&staging, &target).is_ok();
        let _ = std::fs::remove_file(&staging);
        ok
    }
}

#[derive(Clone, Debug)]
pub enum BackupStatus {
    Stored,
    Exists,
    Mismatch,
    Unavailable,
    Full,
}

impl BackupStatus {
    fn as_str(&self) -> &'static str {
        match self {
            BackupStatus::Stored => "stored",
            BackupStatus::Exists => "exists",
            BackupStatus::Mismatch => "mismatch",
            BackupStatus::Unavailable => "unavailable",
            BackupStatus::Full => "full",
        }
    }
    fn kind(&self) -> crate::plan::BackupStatusKind {
        match self {
            BackupStatus::Stored => crate::plan::BackupStatusKind::Stored,
            BackupStatus::Exists => crate::plan::BackupStatusKind::Exists,
            BackupStatus::Mismatch => crate::plan::BackupStatusKind::Mismatch,
            BackupStatus::Unavailable => crate::plan::BackupStatusKind::Unavailable,
            BackupStatus::Full => crate::plan::BackupStatusKind::Full,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RememberCut {
    pub target_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub text: String,
    pub archive_kind: Option<&'static str>,
    pub full_output_path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Preferences {
    pub preset: String,
    pub frozen: bool,
    pub enabled: Option<bool>,
    pub panel: Option<bool>,
    pub statusbar: Option<bool>,
}

/// Port of writeNewFile: stage + fsync + rename publish, hard-link into place,
/// falling back to exclusive direct write when hard links are unavailable.
fn write_new_file(path: &Path, data: &[u8]) -> Result<bool, ShadowErr> {
    let token = uuid::Uuid::new_v4();
    let staging = PathBuf::from(format!("{}.{}", path.to_string_lossy(), token));
    let temp = PathBuf::from(format!("{}.{}.tmp", path.to_string_lossy(), token));
    if std::env::var("PI_LIVE_COMPACT_DEBUG").is_ok() {
        eprintln!(
            "[live-compact] write_new_file path={} temp={} staging={}",
            path.display(),
            temp.display(),
            staging.display()
        );
    }
    let result = (|| -> Result<bool, ShadowErr> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| ShadowErr::InvalidRecord(e.to_string()))?;
        #[cfg(unix)]
        {
            let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
        }
        std::io::Write::write_all(&mut file, data)
            .map_err(|e| ShadowErr::InvalidRecord(e.to_string()))?;
        file.sync_all()
            .map_err(|e| ShadowErr::InvalidRecord(e.to_string()))?;
        drop(file);
        std::fs::rename(&temp, &staging).map_err(|e| ShadowErr::InvalidRecord(e.to_string()))?;
        match std::fs::hard_link(&staging, path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            // No hard-link support (or cross-device): exclusive direct write.
            Err(_) => {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map_err(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            ShadowErr::InvalidRecord("eexist".into())
                        } else {
                            ShadowErr::InvalidRecord(e.to_string())
                        }
                    })?;
                #[cfg(unix)]
                {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
                }
                std::io::Write::write_all(&mut file, data)
                    .map_err(|e| ShadowErr::InvalidRecord(e.to_string()))?;
                file.sync_all()
                    .map_err(|e| ShadowErr::InvalidRecord(e.to_string()))?;
                Ok(true)
            }
        }
    })();
    let _ = std::fs::remove_file(&temp);
    let _ = std::fs::remove_file(&staging);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, ShadowStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ShadowStore::new(dir.path());
        (dir, store)
    }

    #[test]
    fn remember_and_read_roundtrip() {
        let (_dir, store) = temp_store();
        let cut = crate::plan::Cut {
            target_id: "ingress:call1".into(),
            tool_call_id: "ingress:call1".into(),
            tool_name: "bash".into(),
            tokens: 5000.0,
            card_text: String::new(),
            card_tokens: 500.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: "hello\nworld\n".into(),
            call_arguments: None,
            pointer: false,
        };
        let remember = RememberCut {
            target_id: "ingress:call1".into(),
            tool_call_id: "ingress:call1".into(),
            tool_name: "bash".into(),
            text: "hello\nworld\n".into(),
            archive_kind: Some("ingress"),
            full_output_path: None,
        };
        let info = store.remember_original(&cut, &remember, "sess-1", None, false);
        assert_eq!(info.status, crate::plan::BackupStatusKind::Stored);
        let dir = store.session_dir("v3", "sess-1").unwrap();
        let key = target_key("sess-1", "ingress:call1");
        let record = store
            .read_shadow_record(&dir, &key, "v3", "sess-1", &ReadOpts::default())
            .unwrap()
            .unwrap();
        assert_eq!(record.text, "hello\nworld\n");
        assert_eq!(record.lines, 3);
        assert_eq!(record.archive_kind.as_deref(), Some("ingress"));
        // Second write is a no-op "exists".
        let info2 = store.remember_original(&cut, &remember, "sess-1", None, false);
        assert_eq!(info2.status, crate::plan::BackupStatusKind::Exists);
    }

    #[test]
    fn changed_body_is_mismatch() {
        let (_dir, store) = temp_store();
        let mk = |text: &str| RememberCut {
            target_id: "ingress:c1".into(),
            tool_call_id: "ingress:c1".into(),
            tool_name: "bash".into(),
            text: text.into(),
            archive_kind: Some("ingress"),
            full_output_path: None,
        };
        let cut = crate::plan::Cut {
            target_id: String::new(),
            tool_call_id: "ingress:c1".into(),
            tool_name: "bash".into(),
            tokens: 0.0,
            card_text: String::new(),
            card_tokens: 0.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: String::new(),
            call_arguments: None,
            pointer: false,
        };
        assert_eq!(
            store
                .remember_original(&cut, &mk("first"), "s", None, false)
                .status,
            crate::plan::BackupStatusKind::Stored
        );
        let info = store.remember_original(&cut, &mk("second"), "s", None, false);
        assert_eq!(info.status, crate::plan::BackupStatusKind::Mismatch);
    }

    #[test]
    fn sessions_are_isolated() {
        let (_dir, store) = temp_store();
        assert!(!has_shadow_session(&store.root, "nope"));
        assert!(session_key("x") != session_key("y"));
    }

    #[test]
    fn preferences_roundtrip() {
        let (_dir, store) = temp_store();
        let prefs = Preferences {
            preset: "latest".into(),
            frozen: true,
            enabled: Some(false),
            panel: None,
            statusbar: Some(true),
        };
        assert!(store.save_preferences("s1", &prefs));
        let loaded = store.load_preferences("s1").unwrap();
        assert_eq!(loaded.preset, "latest");
        assert!(loaded.frozen);
        assert_eq!(loaded.enabled, Some(false));
        assert!(store.load_preferences("other").is_none());
    }

    #[test]
    fn quota_prunes_oldest_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ShadowStore::new(dir.path());
        store.max_bytes = 4096; // tiny quota
        let mk = |text: String| RememberCut {
            target_id: "ingress:c".into(),
            tool_call_id: "ingress:c".into(),
            tool_name: "bash".into(),
            text,
            archive_kind: None,
            full_output_path: None,
        };
        let cut = crate::plan::Cut {
            target_id: String::new(),
            tool_call_id: "ingress:c".into(),
            tool_name: "bash".into(),
            tokens: 0.0,
            card_text: String::new(),
            card_tokens: 0.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: String::new(),
            call_arguments: None,
            pointer: false,
        };
        // Two old sessions plus the current one.
        store.remember_original(&cut, &mk("a".repeat(3000)), "old-1", None, true);
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.remember_original(&cut, &mk("b".repeat(3000)), "old-2", None, true);
        store.remember_original(&cut, &mk("c".repeat(100)), "cur", None, true);
        store.prune("cur", None);
        assert!(has_shadow_session(&store.root, "cur"));
        assert!(!has_shadow_session(&store.root, "old-1"));
    }
}
#[cfg(test)]
mod windows_tests {
    use super::*;

    #[test]
    fn write_new_file_hardlink_fallback_on_windows() {
        // On Windows, hard_link from a staging name with a .<uuid> suffix then
        // .tmp can fail with a non-AlreadyExists error; the fallback must do an
        // exclusive direct write. This reproduces the live "Mismatch" bug where
        // the body file never landed.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.txt");
        let data = b"hello-window-shadow".to_vec();
        let first = write_new_file(&path, &data).expect("first write ok");
        assert!(first, "first write should report new file");
        assert_eq!(std::fs::read(&path).unwrap(), data);
        // Second write of identical data: staging renamed, hard_link hits
        // AlreadyExists -> Ok(false), then the caller re-reads and checksums.
        let second = write_new_file(&path, &data).expect("second write ok");
        assert!(!second, "existing file should report false");
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }
}

#[cfg(test)]
mod remember_live_tests {
    use super::*;

    #[test]
    fn remember_81000_fresh_session_stores() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShadowStore::new(dir.path().to_path_buf());
        let body = "M".repeat(81000);
        let info = store.remember_original(
            &crate::plan::Cut {
                target_id: "ingress:call_live".into(),
                tool_call_id: "ingress:call_live".into(),
                tool_name: "bash".into(),
                tokens: 20250.0,
                card_text: String::new(),
                card_tokens: 100.0,
                replacement_content: vec![],
                is_error: false,
                full_output_path: None,
                text: body.clone(),
                call_arguments: None,
                pointer: false,
            },
            &RememberCut {
                target_id: "ingress:call_live".into(),
                tool_call_id: "ingress:call_live".into(),
                tool_name: "bash".into(),
                text: body.clone(),
                archive_kind: Some("ingress"),
                full_output_path: None,
            },
            "live-session-1",
            None,
            false,
        );
        assert!(
            matches!(info.status, crate::plan::BackupStatusKind::Stored)
                || matches!(info.status, crate::plan::BackupStatusKind::Exists),
            "fresh 81000-byte ingress should store, got {:?} reason {:?}",
            info.status,
            info.reason
        );
    }

    #[test]
    fn private_directory_rejects_existing_non_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            make_private_dir(&file).unwrap_err(),
            "unsafe_shadow_directory"
        );
    }

    #[test]
    fn write_new_file_does_not_reuse_fixed_temp_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        // A stale temp created by peers or an earlier crash must not block the
        // write: each attempt uses `<path>.<uuid>.tmp`.
        std::fs::write(format!("{}.tmp", path.to_string_lossy()), b"stale").unwrap();
        assert!(write_new_file(&path, b"fresh").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"fresh");
    }
}
