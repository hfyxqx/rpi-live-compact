// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted for Pi Live Compact from DSH Live Compact.
//! L1 ingress archiving (port of penro-ingress.js).

use crate::estimators::priors;
use crate::ids::valid_archive_id;
use crate::plan::{estimate_tokens, safe_slice_end, safe_slice_start, utf16_len};
use crate::policy::{
    compute_bash_ingress_threshold, measured_preview_floor_base, should_offload_measured_ingress,
};
use crate::presets::Preset;
use crate::route::EnvSettings;
use crate::shadow::{RememberCut, ShadowStore};

const EXCLUDED: &[&str] = &[
    "live_compact_context",
    "live_compact_recall",
    "edit",
    "write",
    "todo_write",
    "subagent_run",
    "job_kill",
    "job_list",
];
const READS: &[&str] = &["read", "read_file", "view", "fs_read", "str_replace_editor"];
const PRESSURE_TOOLS: &[&str] = &[
    "bash",
    "powershell",
    "grep",
    "find",
    "ls",
    "glob",
    "fs_search",
];

fn diagnostic_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)error\b|exception\b|\b(?:fail(?:ed)?|fatal|panic:|traceback|TS\d+|HTTP [45]\d\d)",
        )
        .unwrap()
    })
}

fn resolve_path(base: &str, path: &str) -> String {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        return p.to_string_lossy().into_owned();
    }
    std::path::Path::new(base)
        .join(p)
        .to_string_lossy()
        .into_owned()
}

fn touches_vault(args: &serde_json::Value, path: &str, cwd: &str) -> bool {
    let root = std::path::Path::new(path).to_string_lossy().into_owned();
    let root_norm = root.replace('\\', "/").to_lowercase();
    let input = serde_json::to_string(args).unwrap_or_default();
    let input_norm = input.replace("\\\\", "/").to_lowercase();
    if input_norm.contains(&root_norm) {
        return true;
    }
    if regex::Regex::new(r"(?i)live-compact[\\/]?shadow|compaction-spine[\\/]?shadow|spine-shadow")
        .unwrap()
        .is_match(&input)
    {
        return true;
    }
    for key in ["path", "file_path", "file", "directory"] {
        let Some(value) = args.get(key).and_then(|v| v.as_str()) else {
            continue;
        };
        let full = resolve_path(cwd, value);
        if full == root
            || full.starts_with(&format!("{root}/"))
            || full.starts_with(&format!("{root}\\"))
        {
            return true;
        }
        if let Ok(canonical) = std::fs::canonicalize(&full) {
            let full = canonical.to_string_lossy().into_owned();
            if full == root
                || full.starts_with(&format!("{root}/"))
                || full.starts_with(&format!("{root}\\"))
            {
                return true;
            }
        }
    }
    false
}

fn sample(v: &serde_json::Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_default();
    let chars: Vec<char> = s.chars().take(500).collect();
    chars.into_iter().collect()
}

fn keys_of(v: &serde_json::Value) -> String {
    let Some(obj) = v.as_object() else {
        return String::new();
    };
    let joined: Vec<&str> = obj.keys().take(32).map(|k| k.as_str()).collect();
    let s = joined.join(", ");
    let chars: Vec<char> = s.chars().take(500).collect();
    chars.into_iter().collect()
}

fn structured(text: &str, lines: &[&str]) -> Option<String> {
    if !regex::Regex::new(r"^\s*[\[{]").unwrap().is_match(text) {
        return None;
    }
    if let Ok(obj) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(arr) = obj.as_array() {
            let first = sample(arr.first()?);
            let last = sample(arr.last()?);
            return Some(format!(
                "JSON array ({})\nFirst: {first}\nLast: {last}",
                arr.len()
            ));
        }
        let sample_text: String = text.trim_start().chars().take(1000).collect();
        return Some(format!(
            "JSON object keys: {}\nSample: {sample_text}",
            keys_of(&obj)
        ));
    }
    let records: Vec<&str> = lines
        .iter()
        .filter(|s| !s.trim().is_empty())
        .copied()
        .collect();
    if records.len() < 2 {
        return None;
    }
    let first: serde_json::Value = serde_json::from_str(records[0]).ok()?;
    let edge: Vec<&str> = records
        .iter()
        .take(16)
        .chain(records.iter().skip(records.len().saturating_sub(16)))
        .copied()
        .collect();
    if !edge.iter().all(|s| {
        s.trim_start().starts_with('{') && serde_json::from_str::<serde_json::Value>(s).is_ok()
    }) {
        return None;
    }
    let head: String = records[0].chars().take(700).collect();
    let tail: String = records[records.len() - 1].chars().take(700).collect();
    Some(format!(
        "NDJSON ({} records) keys: {}\nFirst: {head}\nLast: {tail}",
        records.len(),
        keys_of(&first)
    ))
}

fn excerpt(lines: &[&str]) -> String {
    let head = safe_slice_start(
        &lines
            .iter()
            .take(30)
            .copied()
            .collect::<Vec<_>>()
            .join("\n"),
        1500,
    );
    let tail_src: Vec<&str> = if lines.len() > 35 {
        lines[lines.len() - 35..].to_vec()
    } else {
        lines.to_vec()
    };
    let tail = safe_slice_end(&tail_src.join("\n"), 1750);
    let re = diagnostic_re();
    let error_at = lines.iter().position(|line| re.is_match(line));
    let mut parts = vec![head];
    if let Some(at) = error_at {
        let line = lines[at];
        if let Some(m) = re.find(line) {
            let col = line[..m.start()].encode_utf16().count();
            let start = col.saturating_sub(150);
            let end = col.saturating_add(450);
            let slice = crate::plan::utf16_slice(line, start, end);
            parts.push(format!("[first error @ line {}] {slice}", at + 1));
        }
    }
    parts.push(if lines.len() > 65 {
        format!(
            "[omitted lines 31–{}, edges may be clipped]",
            lines.len() - 35
        )
    } else {
        "[middle omitted]".to_string()
    });
    parts.push(tail);
    parts.join("\n")
}

pub(crate) fn allow_structured_content(
    name: &str,
    structured_content: Option<&serde_json::Value>,
) -> bool {
    let Some(value) = structured_content else {
        return true;
    };
    match name {
        "read" => value.is_string(),
        "bash" | "powershell" => value
            .as_object()
            .and_then(|object| object.get("output"))
            .is_some_and(serde_json::Value::is_string),
        _ => false,
    }
}

fn pressure_candidate(ev: &IngressEvent) -> bool {
    if !PRESSURE_TOOLS.contains(&ev.tool_name.as_str()) || ev.content.len() != 1 || ev.is_error {
        return false;
    }
    let details = &ev.details;
    for key in ["timedOut", "aborted", "error"] {
        if details.get(key).and_then(|v| v.as_bool()) == Some(true) {
            return false;
        }
    }
    let exit = details
        .get("exitCode")
        .or_else(|| details.get("exit_code"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    exit == 0
}

#[derive(Clone, Debug)]
pub struct IngressEvent {
    pub tool_name: String,
    pub tool_call_id: String,
    pub input: serde_json::Value,
    pub content: Vec<serde_json::Value>,
    pub details: serde_json::Value,
    pub is_error: bool,
    pub parent_tool_call_id: Option<String>,
    pub structured_content: Option<serde_json::Value>,
}

#[derive(Clone, Copy)]
pub struct IngressCtx<'a> {
    pub cwd: &'a str,
    pub shadow_path: Option<&'a std::path::Path>,
    pub session_id: Option<&'a str>,
    pub paused: bool,
    pub settings: &'a EnvSettings,
    pub cache_write_multiplier: f64,
    pub latest_tokens: f64,
    pub carry_steps: f64,
    pub rates: [f64; 3],
    pub offload_prior: f64,
    pub room: f64,
    pub preset: Preset,
    /// The append-only guard callback: true when pressure archiving is allowed.
    pub guarded: bool,
}

#[derive(Clone, Debug)]
pub struct IngressResult {
    pub content: Vec<serde_json::Value>,
    pub details: serde_json::Value,
    pub structured_content: Option<serde_json::Value>,
}

pub fn compute_bash_ingress_threshold_dbg(
    rates: &[f64; 3],
    cw: f64,
    latest: f64,
    carry: f64,
    preview: f64,
    q: Option<f64>,
    cap: f64,
) -> f64 {
    crate::policy::compute_bash_ingress_threshold(rates, cw, latest, carry, preview, q, cap)
}

#[allow(clippy::too_many_arguments)]
pub fn should_offload_measured_ingress_dbg(
    rates: &[f64; 3],
    cw: f64,
    latest: f64,
    carry: f64,
    total: f64,
    preview: f64,
    q: f64,
    cap: f64,
    body: Option<f64>,
) -> bool {
    crate::policy::should_offload_measured_ingress(
        rates, cw, latest, carry, total, preview, q, cap, body,
    )
}

pub fn structured_dbg(text: &str, lines: &[&str]) -> Option<String> {
    structured(text, lines)
}
pub fn excerpt_dbg(lines: &[&str]) -> String {
    excerpt(lines)
}

pub fn offload(
    ev: &IngressEvent,
    ctx: &IngressCtx,
    store: &ShadowStore,
) -> Option<(IngressResult, f64, String)> {
    if ctx.paused || !ctx.settings.ingress_offload {
        return None;
    }
    let shadow_path = ctx.shadow_path?;
    if !valid_archive_id("ingress", &ev.tool_call_id) || ev.parent_tool_call_id.is_some() {
        return None;
    }
    if !allow_structured_content(&ev.tool_name, ev.structured_content.as_ref()) {
        return None;
    }
    if EXCLUDED.contains(&ev.tool_name.as_str()) {
        return None;
    }
    if ev.tool_name == "str_replace_editor"
        && ev.input.get("command").and_then(|v| v.as_str()) != Some("view")
    {
        return None;
    }
    if ev.content.is_empty() {
        return None;
    }
    if !ev.content.iter().all(|b| {
        b.get("type").and_then(|v| v.as_str()) == Some("text")
            && b.get("text").and_then(|v| v.as_str()).is_some()
    }) {
        return None;
    }
    if touches_vault(&ev.input, &shadow_path.to_string_lossy(), ctx.cwd) {
        return None;
    }
    let is_read = READS.contains(&ev.tool_name.as_str());
    let text: String = ev
        .content
        .iter()
        .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let cw = ctx.cache_write_multiplier;
    let read_cap = priors::DEFAULT_READ_HARD_CAP;
    let base = if is_read {
        read_cap
    } else {
        compute_bash_ingress_threshold(
            &ctx.rates,
            cw,
            ctx.latest_tokens,
            ctx.carry_steps,
            priors::DEFAULT_PREVIEW_TOKENS,
            Some(ctx.offload_prior),
            read_cap,
        )
    };
    let dynamic_threshold = if ev.is_error {
        base.max(priors::ERROR_INGRESS_FLOOR_TOKENS)
    } else {
        base
    };
    let threshold = if ctx.settings.ingress_min_tokens > 0 {
        dynamic_threshold.max(ctx.settings.ingress_min_tokens as f64)
    } else {
        dynamic_threshold
    };
    let large = utf16_len(&text) > 200000;
    // Pi estimates plain text tool results as ceil(chars / 4). The current
    // usage excludes this result, so compare the two possible appends once.
    let pressure = !large
        && ctx.preset == Preset::Latest
        && ctx.room > 0.0
        && (utf16_len(&text) as f64 / 4.0).ceil() >= ctx.room
        && pressure_candidate(ev);
    let floor = if pressure {
        threshold
            .min((2.0 * priors::DEFAULT_PREVIEW_TOKENS).max(ctx.settings.ingress_min_tokens as f64))
    } else {
        threshold
    };
    if !large && (text.len() as f64) * 2.0 < floor {
        return None;
    }
    let total = estimate_tokens(&text);
    if !large && total <= floor {
        return None;
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let body = (if !ev.is_error {
        structured(&text, &lines)
    } else {
        None
    })
    .unwrap_or_else(|| excerpt(&lines));
    let target = format!("ingress:{}", ev.tool_call_id);
    let preview = format!(
        "{body}\n[shadow:{target}]\n[Live Compact ingress preview: {} lines, ~{} tokens. Use live_compact_context read {target}#L1-L120 or find with query.]",
        lines.len(),
        total
    );
    let cost = estimate_tokens(&preview);
    let body_tokens = estimate_tokens(&body);
    if cost >= total {
        return None;
    }
    let priced = large
        || is_read
        || (total > threshold
            && should_offload_measured_ingress(
                &ctx.rates,
                cw,
                ctx.latest_tokens,
                ctx.carry_steps,
                total,
                cost,
                ctx.offload_prior,
                read_cap,
                Some(body_tokens),
            ));
    if !priced
        && (!pressure
            || (utf16_len(&preview) as f64 / 4.0).ceil() >= ctx.room
            || total < 2.0 * measured_preview_floor_base(cost, Some(body_tokens))
            || !ctx.guarded)
    {
        return None;
    }
    let session_id = ctx.session_id?;
    let full_output_path = ev
        .details
        .get("fullOutputPath")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let backup = store.remember_original(
        &crate::plan::Cut {
            target_id: target.clone(),
            tool_call_id: target.clone(),
            tool_name: ev.tool_name.clone(),
            tokens: total,
            card_text: String::new(),
            card_tokens: cost,
            replacement_content: vec![],
            is_error: ev.is_error,
            full_output_path: full_output_path.clone(),
            text: text.clone(),
            call_arguments: None,
            pointer: false,
        },
        &RememberCut {
            target_id: target.clone(),
            tool_call_id: target.clone(),
            tool_name: ev.tool_name.clone(),
            text: text.clone(),
            archive_kind: Some("ingress"),
            full_output_path,
        },
        session_id,
        None,
        false,
    );
    if backup.status != crate::plan::BackupStatusKind::Stored
        && backup.status != crate::plan::BackupStatusKind::Exists
    {
        return None;
    }
    let saved = total - cost;
    Some((
        IngressResult {
            content: vec![serde_json::json!({"type": "text", "text": preview})],
            details: ev.details.clone(),
            structured_content: ev.structured_content.clone(),
        },
        saved,
        backup.path.unwrap_or_default(),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn temp_store() -> (tempfile::TempDir, ShadowStore) {
        let dir = crate::test_tempdir();
        let store = ShadowStore::new(dir.path().to_path_buf());
        (dir, store)
    }

    pub(crate) fn ctx<'a>(
        settings: &'a EnvSettings,
        shadow: &'a std::path::Path,
    ) -> IngressCtx<'a> {
        IngressCtx {
            cwd: Box::leak(
                std::env::temp_dir()
                    .to_string_lossy()
                    .into_owned()
                    .into_boxed_str(),
            ),
            shadow_path: Some(shadow),
            session_id: Some("sess-1"),
            paused: false,
            settings,
            cache_write_multiplier: 1.25,
            latest_tokens: 50000.0,
            carry_steps: 10.0,
            rates: [10.0, 1.0, 50.0],
            offload_prior: 0.1,
            room: 0.0,
            preset: Preset::Latest,
            guarded: true,
        }
    }

    #[test]
    fn offloads_large_read() {
        let (_dir, store) = temp_store();
        let settings = EnvSettings::from_env();
        let big = "x".repeat(60000); // ~15000 tokens > read cap threshold
        let ev = IngressEvent {
            tool_name: "read".into(),
            tool_call_id: "call1".into(),
            input: json!({"path": "some/file.txt"}),
            content: vec![json!({"type": "text", "text": big.clone()})],
            details: json!({}),
            is_error: false,
            parent_tool_call_id: None,
            structured_content: None,
        };
        let result = offload(&ev, &ctx(&settings, store.root.as_path()), &store);
        let (res, saved, _path) = result.expect("large read should offload");
        assert!(saved > 0.0);
        assert!(res.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("[shadow:ingress:call1]"));
        // The archived body is retrievable.
        let dir = store.session_dir("v3", "sess-1").unwrap();
        let key = crate::shadow::target_key("sess-1", "ingress:call1");
        let record = store
            .read_shadow_record(
                &dir,
                &key,
                "v3",
                "sess-1",
                &crate::shadow::ReadOpts::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(record.text, big);
    }

    #[test]
    fn small_results_pass_through() {
        let (_dir, store) = temp_store();
        let settings = EnvSettings::from_env();
        let ev = IngressEvent {
            tool_name: "bash".into(),
            tool_call_id: "call2".into(),
            input: json!({"command": "ls"}),
            content: vec![json!({"type": "text", "text": "file1\nfile2"})],
            details: json!({}),
            is_error: false,
            parent_tool_call_id: None,
            structured_content: None,
        };
        assert!(offload(&ev, &ctx(&settings, store.root.as_path()), &store).is_none());
    }

    #[test]
    fn excluded_tools_skip() {
        let (_dir, store) = temp_store();
        let settings = EnvSettings::from_env();
        let big = "x".repeat(60000);
        let ev = IngressEvent {
            tool_name: "write".into(),
            tool_call_id: "call3".into(),
            input: json!({"path": "f.txt"}),
            content: vec![json!({"type": "text", "text": big})],
            details: json!({}),
            is_error: false,
            parent_tool_call_id: None,
            structured_content: None,
        };
        assert!(offload(&ev, &ctx(&settings, store.root.as_path()), &store).is_none());
    }

    #[test]
    fn structured_json_summary() {
        let text = serde_json::to_string(&vec![json!({"a": 1}), json!({"b": 2})]).unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        let out = structured(&text, &lines).unwrap();
        assert!(out.starts_with("JSON array (2)"));
    }

    #[test]
    fn excerpt_handles_cjk_diagnostic_lines() {
        let line = format!("{}error: 中文失败", "前缀".repeat(200));
        let lines = vec![line.as_str(), "tail line"];
        let text = excerpt(&lines);
        assert!(text.contains("[first error @ line 1]"));
        assert!(text.contains("error"));
        assert!(text.is_char_boundary(text.len()));
    }
}
#[cfg(test)]
mod plugin_parity_tests {
    use super::*;
    use crate::ingress::tests::{ctx, temp_store};
    use serde_json::json;

    #[test]
    fn builtin_text_structured_content_offloads_and_preserves_payload() {
        let (_dir, store) = temp_store();
        let settings = EnvSettings::from_env();
        let raw = "A1B2c3".repeat(13654);
        let long_read = "z".repeat(60000);
        let cases = [
            (
                "pi111-bash",
                "bash",
                raw.clone(),
                json!({"output": raw.clone(), "truncated": false, "exit_code": 0, "wall_time_seconds": 0.1}),
            ),
            (
                "pi111-ps",
                "powershell",
                raw.clone(),
                json!({"output": raw.clone(), "truncated": false, "exit_code": 0}),
            ),
            (
                "pi111-read",
                "read",
                long_read.clone(),
                json!(long_read.clone()),
            ),
        ];
        for (id, tool, body, structured) in cases {
            let ev = IngressEvent {
                tool_name: tool.into(),
                tool_call_id: id.into(),
                input: json!({"command": "cat file"}),
                content: vec![json!({"type": "text", "text": body})],
                details: json!({"exitCode": 0}),
                is_error: false,
                parent_tool_call_id: None,
                structured_content: Some(structured.clone()),
            };
            let (res, _saved, _path) = offload(&ev, &ctx(&settings, store.root.as_path()), &store)
                .unwrap_or_else(|| panic!("{tool} should offload"));
            assert!(
                res.content[0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("[shadow:ingress:{id}]")),
                "{tool} should produce preview"
            );
            assert_eq!(
                res.structured_content,
                Some(structured),
                "{tool} preserves payload"
            );
        }
        let skip_cases = [
            (
                "skip-custom",
                "custom_mcp",
                raw.clone(),
                json!({"output": raw.clone()}),
            ),
            (
                "skip-read-obj",
                "read",
                long_read.clone(),
                json!({"lines": []}),
            ),
            ("skip-bash-num", "bash", raw.clone(), json!({"output": 123})),
        ];
        for (id, tool, body, structured) in skip_cases {
            let ev = IngressEvent {
                tool_name: tool.into(),
                tool_call_id: id.into(),
                input: json!({"command": "cat file"}),
                content: vec![json!({"type": "text", "text": body})],
                details: json!({"exitCode": 0}),
                is_error: false,
                parent_tool_call_id: None,
                structured_content: Some(structured),
            };
            assert!(
                offload(&ev, &ctx(&settings, store.root.as_path()), &store).is_none(),
                "{id} must stay skipped"
            );
        }
    }

    #[test]
    fn bash_head_output_offloads_like_plugin() {
        // Mirrors the live rpi probe: `head -c 81920 big2one.txt` → one
        // 81920-char base64 line via the bash tool. The plugin passes
        // envelope content/details verbatim; offload must archive it.
        let (_dir, store) = temp_store();
        let settings = EnvSettings::from_env();
        let big = "A1B2c3".repeat(13654); // 81924 chars, single line
        assert_eq!(big.len(), 81924);
        let ev = IngressEvent {
            tool_name: "bash".into(),
            tool_call_id: "call_probe".into(),
            input: json!({"command": "cat big2one.txt"}),
            content: vec![json!({"type": "text", "text": big.clone()})],
            details: json!({"exitCode": 0}),
            is_error: false,
            parent_tool_call_id: None,
            structured_content: None,
        };
        let result = offload(&ev, &ctx(&settings, store.root.as_path()), &store);
        let (res, saved, _path) = result.expect("81924-char bash output should offload");
        assert!(saved > 0.0);
        assert!(res.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("[shadow:ingress:call_probe]"));
    }
}
