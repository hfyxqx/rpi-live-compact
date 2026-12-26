// Port of recall.mjs.
//! Archived-output recall: exact toolCallId paging and pattern search.

use crate::directory::directory;
use crate::ids::archive_target;
use crate::plan::{safe_slice_start, utf16_len, utf16_slice};
use crate::shadow::ShadowStore;

pub const RECALL_SCAN_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TEXT: usize = 20000; // UTF-16 code units
const MAX_MATCHES: usize = 100;
const MAX_HIT_LINES: usize = 5;
const MAX_PREVIEW_CHARS: usize = 160;

type ReadCallback<'a> = &'a dyn Fn(&str, Option<&str>);
type MatcherFn = Box<dyn Fn(&str) -> Option<serde_json::Value>>;

fn positive_integer(value: Option<f64>, fallback: f64) -> f64 {
    match value {
        Some(v) if v.is_finite() && v > 0.0 && v.fract() == 0.0 => v,
        _ => fallback,
    }
}

#[derive(Clone, Debug)]
pub struct RecordInfo {
    pub tool_call_id: String,
    pub tool_name: String,
    pub lines: f64,
    pub bytes: f64,
    pub full_output_path: Option<String>,
}

fn temporary_output_path(path: &Option<String>) -> Option<String> {
    let path = path.as_deref()?;
    crate::plan::temporary_output_path(path, &std::env::temp_dir().to_string_lossy())
}

fn record_info(record: &crate::shadow::Record) -> serde_json::Value {
    let full = temporary_output_path(&record.full_output_path);
    let mut value = serde_json::json!({
        "toolCallId": record.tool_call_id,
        "toolName": record.tool_name,
        "lines": record.lines,
        "bytes": record.bytes,
    });
    if let Some(full) = full {
        value["fullOutputPath"] = serde_json::json!(full);
    }
    value
}

fn fold_index(store: &ShadowStore, session_id: &str) -> serde_json::Value {
    let mut rows = Vec::new();
    let fold_id = regex::Regex::new(r"^fold:[a-f0-9-]+$").unwrap();
    for reference in store.records(session_id) {
        if reference.version != "v3" {
            continue;
        }
        let opts = crate::shadow::ReadOpts {
            metadata_only: true,
            ..Default::default()
        };
        let meta = store
            .read_shadow_record(&reference.dir, &reference.key, "v3", session_id, &opts)
            .ok()
            .flatten();
        if let Some(meta) = meta {
            if meta.archive_kind.as_deref() == Some("fold") && fold_id.is_match(&meta.target_id) {
                rows.push(format!(
                    "{} {}:catalog ({} bytes)",
                    meta.ts, meta.target_id, meta.bytes
                ));
            }
        }
    }
    rows.sort();
    rows.reverse();
    let text = rows.join("\n");
    serde_json::json!({
        "toolCallId": "fold:index",
        "text": text,
        "lines": rows.len(),
        "bytes": text.len(),
    })
}

fn render_archive(record: &crate::shadow::Record, catalog: bool) -> crate::shadow::Record {
    if record.archive_kind.as_deref() != Some("fold") {
        return record.clone();
    }
    let messages: Vec<serde_json::Value> = serde_json::from_str(&record.text).unwrap_or_default();
    let pages = directory(
        &messages,
        &record.target_id,
        record.transcript_version == Some(2),
    );
    let text = if catalog {
        pages.catalog
    } else {
        pages.transcript
    };
    let mut out = record.clone();
    out.text = text.clone();
    out.lines = text.split('\n').count() as u64;
    out
}

fn read_target(
    store: &ShadowStore,
    session_id: &str,
    args: &RecallArgs,
    on_read: Option<ReadCallback<'_>>,
) -> serde_json::Value {
    let raw_target = args.tool_call_id.clone().unwrap_or_default();
    let parsed = archive_target(&raw_target)
        .map(|t| (t.key.clone(), t.first.clone(), t.last.clone(), t.result_seq));
    let Some((key, first, last, result_seq)) = parsed else {
        return serde_json::json!({"error": "Invalid archive target"});
    };
    if result_seq.is_some() {
        return serde_json::json!({"error": "Invalid archive target"});
    }
    let start = first
        .as_deref()
        .map(|f| f.parse::<f64>().unwrap_or(0.0))
        .unwrap_or_else(|| positive_integer(args.offset, 1.0));
    let end = last
        .as_deref()
        .map(|l| l.parse::<f64>().unwrap_or(0.0))
        .or_else(|| first.as_deref().map(|_| start));
    if start < 1.0 || start.fract() != 0.0 || end.map(|e| e < start).unwrap_or(false) {
        return serde_json::json!({"error": "Invalid line range"});
    }
    let catalog = key.starts_with("fold:") && key.ends_with(":catalog");
    let base = if catalog {
        key.trim_end_matches(":catalog").to_string()
    } else {
        key.clone()
    };
    let candidates: Vec<String> = if let Some(cut) = base.strip_prefix("cut:") {
        vec![cut.to_string()]
    } else if base.starts_with("ingress:") || base.starts_with("fold:") {
        vec![base.clone()]
    } else {
        vec![format!("ingress:{base}"), base.clone()]
    };
    let mut record: Option<serde_json::Value> = None;
    let mut source: Option<String> = None;
    let mut skipped = 0usize;
    if key == "fold:index" {
        record = Some(fold_index(store, session_id));
    }
    if record.is_none() {
        'outer: for reference in store.records(session_id) {
            // Iterate candidates in order for this record.
            for candidate in &candidates {
                let candidate_owned = candidate.clone();
                let opts = crate::shadow::ReadOpts {
                    tool_call_id: if base.starts_with("cut:") {
                        None
                    } else {
                        Some(candidate.as_str())
                    },
                    cut_id: if base.starts_with("cut:") {
                        Some(candidate_owned.as_str())
                    } else {
                        None
                    },
                    ..Default::default()
                };
                match store.read_shadow_record(
                    &reference.dir,
                    &reference.key,
                    reference.version,
                    session_id,
                    &opts,
                ) {
                    Ok(Some(found)) => {
                        let rendered = render_archive(&found, catalog);
                        // Store the text/lines/bytes explicitly for the excerpt path.
                        if !catalog {
                            source = Some(if found.archive_kind.as_deref() == Some("ingress") {
                                found.target_id.clone()
                            } else {
                                format!("{}.txt", reference.key)
                            });
                        }
                        record = Some(serde_json::json!({
                            "toolCallId": rendered.tool_call_id,
                            "toolName": rendered.tool_name,
                            "lines": rendered.lines,
                            "bytes": rendered.bytes,
                            "text": rendered.text,
                            "archiveKind": rendered.archive_kind,
                            "fullOutputPath": rendered.full_output_path,
                        }));
                        break 'outer;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if error.to_string() == "invalid_record" {
                            return serde_json::json!({"error": format!("备份校验失败（{error}）。")});
                        }
                        skipped += 1;
                    }
                }
            }
        }
    }
    let Some(record_value) = record else {
        return serde_json::json!({"error": "当前会话中没有该工具调用的可读备份。", "skipped": skipped});
    };
    let text = record_value["text"].as_str().unwrap_or("").to_string();
    let lines: Vec<&str> = text.split('\n').collect();
    if let Some(query) = &args.query {
        if query.is_empty() || utf16_len(query) > 512 {
            return serde_json::json!({"error": "Invalid query"});
        }
        let mut hits = Vec::new();
        let range_end = end
            .map(|e| (e as usize).min(lines.len()))
            .unwrap_or(lines.len());
        for (i, line) in lines
            .iter()
            .enumerate()
            .take(range_end)
            .skip((start as usize).saturating_sub(1))
        {
            if let Some(byte_at) = line.find(query.as_str()) {
                let at = line[..byte_at].encode_utf16().count();
                let from = at.saturating_sub(60);
                let end_unit = at.saturating_add(160);
                hits.push(serde_json::json!({
                    "line": i + 1,
                    "text": utf16_slice(line, from, end_unit),
                }));
                if hits.len() >= positive_integer(args.limit, 20.0).min(MAX_MATCHES as f64) as usize
                {
                    break;
                }
            }
        }
        let tool_call_id = record_value["toolCallId"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if !hits.is_empty() && !query.trim().is_empty() {
            if let Some(cb) = on_read {
                cb(&tool_call_id, source.as_deref());
            }
        }
        let mut value = serde_json::json!({"hits": hits});
        for key in ["toolCallId", "toolName", "lines", "bytes", "fullOutputPath"] {
            if let Some(v) = record_value.get(key) {
                value[key] = v.clone();
            }
        }
        return value;
    }
    let page = excerpt_record(&record_value, start, end, args.char_offset, args.limit);
    if page.get("error").is_none() {
        let tool_call_id = record_value["toolCallId"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let has_text = page["text"]
            .as_str()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);
        if let Some(cb) = on_read {
            cb(
                &tool_call_id,
                if has_text { source.as_deref() } else { None },
            );
        }
    }
    page
}

/// excerpt() over a pre-materialized record JSON (used by read_target).
fn excerpt_record(
    record: &serde_json::Value,
    start: f64,
    end: Option<f64>,
    char_offset: Option<f64>,
    limit: Option<f64>,
) -> serde_json::Value {
    let text = record["text"].as_str().unwrap_or("");
    let lines: Vec<&str> = text.split('\n').collect();
    let start_idx = (start - 1.0) as usize;
    let want = end
        .map(|e| (e - start + 1.0) as usize)
        .or_else(|| limit.map(|l| l as usize))
        .unwrap_or(usize::MAX);
    let end_idx = (start_idx + want).min(lines.len());
    let selected = lines[start_idx..end_idx].join("\n");
    let char_position = char_offset.unwrap_or(1.0);
    if !char_position.is_finite() || char_position.fract() != 0.0 || char_position < 1.0 {
        return serde_json::json!({"error": "字符位置无效，请使用上次返回的 nextCharOffset。"});
    }
    let from = char_position - 1.0;
    let units: Vec<u16> = selected.encode_utf16().collect();
    if from < 0.0 || (from as usize) > units.len() {
        return serde_json::json!({"error": "字符位置无效，请使用上次返回的 nextCharOffset。"});
    }
    let from_idx = from as usize;
    if from_idx > 0 && from_idx < units.len() {
        let prev = units[from_idx - 1];
        let cur = units[from_idx];
        if (0xdc00..0xe000).contains(&cur) && (0xd800..0xdc00).contains(&prev) {
            return serde_json::json!({"error": "字符位置无效，请使用上次返回的 nextCharOffset。"});
        }
    }
    let take = (MAX_TEXT as u64).min(units.len() as u64 - from_idx as u64);
    let end_units = (from_idx + take as usize).min(units.len());
    let mut slice_units = units[from_idx..end_units].to_vec();
    if end_units < units.len() && (0xd800..0xdc00).contains(&slice_units[slice_units.len() - 1]) {
        slice_units.pop();
    }
    let text_out = crate::plan::utf16_decode(&slice_units);
    let text_len = text_out.encode_utf16().count();
    let truncated =
        from_idx > 0 || from_idx + text_len < units.len() || start_idx > 0 || end_idx < lines.len();
    let mut value = serde_json::json!({
        "toolCallId": record["toolCallId"],
        "toolName": record["toolName"],
        "lines": record["lines"],
        "bytes": record["bytes"],
        "text": text_out,
        "offset": start_idx + 1,
        "linesReturned": if start_idx < end_idx { text_out.split('\n').count() } else { 0 },
        "truncated": truncated,
    });
    if let Some(full) = record.get("fullOutputPath") {
        if !full.is_null() {
            value["fullOutputPath"] = full.clone();
        }
    }
    if from_idx + text_len < units.len() {
        value["nextCharOffset"] = serde_json::json!(from_idx + text_len + 1);
    }
    value
}

#[derive(Clone, Debug, Default)]
pub struct RecallArgs {
    pub tool_call_id: Option<String>,
    pub pattern: Option<String>,
    pub query: Option<String>,
    pub offset: Option<f64>,
    pub limit: Option<f64>,
    pub char_offset: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct RecallOut {
    pub details: serde_json::Value,
    pub text: Option<String>,
}

struct Matcher(MatcherFn);

fn compile_matcher(pattern: &str) -> Result<Matcher, ()> {
    if let Some(caps) = regex::Regex::new(r"(?s)^/(.*)/([a-z]*)$")
        .unwrap()
        .captures(pattern)
    {
        let body = &caps[1];
        let flags = &caps[2];
        let mut pattern_str = String::new();
        if flags.contains('i') {
            pattern_str.push_str("(?i)");
        }
        if flags.contains('m') {
            pattern_str.push_str("(?m)");
        }
        if flags.contains('s') {
            pattern_str.push_str("(?s)");
        }
        pattern_str.push_str(body);
        let re = regex::Regex::new(&pattern_str).map_err(|_| ())?;
        return Ok(Matcher(Box::new(move |text: &str| {
            if !re.is_match(text) {
                return None;
            }
            let mut match_lines = Vec::new();
            let mut more = false;
            for (i, line) in text.split('\n').enumerate() {
                if !re.is_match(line) {
                    continue;
                }
                if match_lines.len() < MAX_HIT_LINES {
                    match_lines.push(serde_json::json!({
                        "line": i + 1,
                        "preview": safe_slice_start(line, MAX_PREVIEW_CHARS),
                    }));
                } else {
                    more = true;
                    break;
                }
            }
            let mut value = serde_json::json!({"matchLines": match_lines});
            if more {
                value["moreMatches"] = serde_json::json!(true);
            }
            Some(value)
        })));
    }
    let pattern = pattern.to_string();
    Ok(Matcher(Box::new(move |text: &str| {
        if !text.contains(pattern.as_str()) {
            return None;
        }
        let mut match_lines = Vec::new();
        let mut more = false;
        for (i, line) in text.split('\n').enumerate() {
            if !line.contains(pattern.as_str()) {
                continue;
            }
            if match_lines.len() < MAX_HIT_LINES {
                match_lines.push(serde_json::json!({
                    "line": i + 1,
                    "preview": safe_slice_start(line, MAX_PREVIEW_CHARS),
                }));
            } else {
                more = true;
                break;
            }
        }
        let mut value = serde_json::json!({"matchLines": match_lines});
        if more {
            value["moreMatches"] = serde_json::json!(true);
        }
        Some(value)
    })))
}

pub fn recall_shadow(
    args: &RecallArgs,
    session_id: Option<&str>,
    store: &ShadowStore,
    on_read: Option<ReadCallback<'_>>,
) -> RecallOut {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return RecallOut {
            details: serde_json::json!({"error": "无可召回的持久化会话。"}),
            text: None,
        };
    };
    if args.tool_call_id.is_some() && args.pattern.is_some() {
        return RecallOut {
            details: serde_json::json!({"error": "请只指定 toolCallId 或 pattern 中的一项。"}),
            text: None,
        };
    }
    if args.tool_call_id.is_some() {
        let details = read_target(store, session_id, args, on_read);
        return split_text(details);
    }
    if args.char_offset.is_some() {
        return RecallOut {
            details: serde_json::json!({"error": "charOffset 仅用于按 toolCallId 取回原文。"}),
            text: None,
        };
    }
    let Some(pattern) = &args.pattern else {
        return RecallOut {
            details: serde_json::json!({"error": "pattern 必须为 1–200 个字符。"}),
            text: None,
        };
    };
    if pattern.is_empty() || utf16_len(pattern) > 200 {
        return RecallOut {
            details: serde_json::json!({"error": "pattern 必须为 1–200 个字符。"}),
            text: None,
        };
    }
    let matcher = match compile_matcher(pattern) {
        Ok(m) => m,
        Err(_) => {
            return RecallOut {
                details: serde_json::json!({"error": "无效的正则表达式。"}),
                text: None,
            }
        }
    };
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let max_matches = positive_integer(args.limit, 20.0).min(MAX_MATCHES as f64) as usize;
    let max_scan_bytes = RECALL_SCAN_MAX_BYTES;
    let mut skipped = 0usize;
    let mut scanned_bytes = 0u64;
    let mut scan_truncated = false;
    for reference in store.records(session_id) {
        if !seen.insert(reference.key.clone()) {
            continue;
        }
        if scanned_bytes >= max_scan_bytes {
            scan_truncated = true;
            break;
        }
        let record = match store.read_shadow_record(
            &reference.dir,
            &reference.key,
            reference.version,
            session_id,
            &Default::default(),
        ) {
            Ok(Some(record)) => render_archive(&record, false),
            Ok(None) => continue,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        scanned_bytes += record.bytes;
        let Some(found) = (matcher.0)(record.text.as_str()) else {
            continue;
        };
        let mut value = record_info(&record);
        if let Some(obj) = value.as_object_mut() {
            if let serde_json::Value::Object(found_obj) = found {
                for (k, v) in found_obj {
                    obj.insert(k, v);
                }
            }
        }
        hits.push(value);
        if hits.len() >= max_matches {
            break;
        }
    }
    let mut details = serde_json::json!({"hits": hits, "skipped": skipped});
    if scan_truncated {
        details["scanTruncated"] = serde_json::json!(true);
        details["scannedBytes"] = serde_json::json!(scanned_bytes);
    }
    RecallOut {
        details,
        text: None,
    }
}

fn split_text(details: serde_json::Value) -> RecallOut {
    let text = details
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut rest = details.clone();
    if rest.as_object().is_some() {
        rest.as_object_mut().unwrap().remove("text");
    }
    RecallOut {
        details: rest,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow::{RememberCut, ShadowStore};

    fn temp_store() -> (tempfile::TempDir, ShadowStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ShadowStore::new(dir.path().to_path_buf());
        (dir, store)
    }

    fn archive(store: &ShadowStore, session: &str, target: &str, tool_call_id: &str, text: &str) {
        let cut = crate::plan::Cut {
            target_id: target.into(),
            tool_call_id: tool_call_id.into(),
            tool_name: "bash".into(),
            tokens: 0.0,
            card_text: String::new(),
            card_tokens: 0.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: text.into(),
            call_arguments: None,
            pointer: false,
        };
        let info = store.remember_original(
            &cut,
            &RememberCut {
                target_id: target.into(),
                tool_call_id: tool_call_id.into(),
                tool_name: "bash".into(),
                text: text.into(),
                archive_kind: Some("ingress"),
                full_output_path: None,
            },
            session,
            None,
            false,
        );
        assert_eq!(info.status, crate::plan::BackupStatusKind::Stored);
    }

    #[test]
    fn reads_by_tool_call_id_with_paging() {
        let (_dir, store) = temp_store();
        let text = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        archive(&store, "s1", "ingress:call9", "ingress:call9", &text);
        let out = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("ingress:call9".into()),
                offset: Some(2.0),
                limit: Some(3.0),
                ..Default::default()
            },
            Some("s1"),
            &store,
            None,
        );
        assert_eq!(out.details["offset"], 2);
        assert_eq!(out.text.as_deref().unwrap(), "line 2\nline 3\nline 4");
        assert_eq!(out.details["linesReturned"], 3);
        assert_eq!(out.details["truncated"], true);
    }

    #[test]
    fn char_offset_continuation() {
        let (_dir, store) = temp_store();
        let long = "y".repeat(30000); // exceeds MAX_TEXT (20000 UTF-16 units)
        archive(&store, "s2", "ingress:callL", "ingress:callL", &long);
        let out = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("callL".into()),
                ..Default::default()
            },
            Some("s2"),
            &store,
            None,
        );
        let text = out.text.as_deref().unwrap();
        assert_eq!(text.encode_utf16().count(), MAX_TEXT);
        assert_eq!(out.details["truncated"], true);
        let next = out.details["nextCharOffset"].as_u64().unwrap();
        let out2 = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("callL".into()),
                char_offset: Some(next as f64),
                ..Default::default()
            },
            Some("s2"),
            &store,
            None,
        );
        assert_eq!(out2.text.as_deref().unwrap().len(), 10000);
    }

    #[test]
    fn pattern_search_with_regex() {
        let (_dir, store) = temp_store();
        archive(
            &store,
            "s3",
            "ingress:a",
            "ingress:a",
            "alpha\nbeta gamma\nALPHA delta",
        );
        let out = recall_shadow(
            &RecallArgs {
                pattern: Some("/al+pha/i".into()),
                ..Default::default()
            },
            Some("s3"),
            &store,
            None,
        );
        // One archived record yields one hit carrying both matching lines.
        let hits = out.details["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["matchLines"].as_array().unwrap().len(), 2);
        assert_eq!(hits[0]["matchLines"][0]["line"], 1);
        assert_eq!(hits[0]["matchLines"][1]["line"], 3);
    }

    #[test]
    fn missing_session_and_bad_args() {
        let (_dir, store) = temp_store();
        let out = recall_shadow(&RecallArgs::default(), None, &store, None);
        assert_eq!(out.details["error"], "无可召回的持久化会话。");
        let out = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("x".into()),
                pattern: Some("y".into()),
                ..Default::default()
            },
            Some("s"),
            &store,
            None,
        );
        assert_eq!(
            out.details["error"],
            "请只指定 toolCallId 或 pattern 中的一项。"
        );
    }

    #[test]
    fn fold_index_lists_folds() {
        let (_dir, store) = temp_store();
        // A fold record: JSON messages array under target fold:<uuid>.
        let messages = serde_json::json!([{"role": "user", "content": "hi"}]);
        let text = serde_json::to_string(&messages).unwrap();
        let target = "fold:11111111-2222-3333-4444-555555555555";
        let cut = crate::plan::Cut {
            target_id: target.into(),
            tool_call_id: target.into(),
            tool_name: "live_compact_context".into(),
            tokens: 0.0,
            card_text: String::new(),
            card_tokens: 0.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: text.clone(),
            call_arguments: None,
            pointer: false,
        };
        store.remember_original(
            &cut,
            &RememberCut {
                target_id: target.into(),
                tool_call_id: target.into(),
                tool_name: "live_compact_context".into(),
                text,
                archive_kind: Some("fold"),
                full_output_path: None,
            },
            "s4",
            None,
            false,
        );
        let out = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("fold:index".into()),
                ..Default::default()
            },
            Some("s4"),
            &store,
            None,
        );
        let text = out
            .text
            .as_deref()
            .unwrap_or_else(|| out.details["text"].as_str().unwrap_or(""));
        assert!(text.contains(&format!("{target}:catalog")));
    }
}
#[cfg(test)]
mod plugin_parity_tests {
    use super::*;
    use crate::ingress::tests::{ctx as _ingress_ctx, temp_store};
    use crate::route::EnvSettings;
    use crate::shadow::{RememberCut, ShadowStore};

    fn archive(store: &ShadowStore, session: &str, target: &str, tool_call_id: &str, text: &str) {
        let cut = crate::plan::Cut {
            target_id: target.into(),
            tool_call_id: tool_call_id.into(),
            tool_name: "bash".into(),
            tokens: 0.0,
            card_text: String::new(),
            card_tokens: 0.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: text.into(),
            call_arguments: None,
            pointer: false,
        };
        let info = store.remember_original(
            &cut,
            &RememberCut {
                target_id: target.into(),
                tool_call_id: tool_call_id.into(),
                tool_name: "bash".into(),
                text: text.into(),
                archive_kind: Some("ingress"),
                full_output_path: None,
            },
            session,
            None,
            false,
        );
        assert_eq!(info.status, crate::plan::BackupStatusKind::Stored);
    }

    #[test]
    fn recall_after_plugin_ingress() {
        // Mirrors the live probe: ingress archives under target
        // "ingress:call_x" with toolCallId equal to the full target string;
        // a later recall by "ingress:call_x#L1-L3" must find the record.
        let (_dir, store) = temp_store();
        let settings = EnvSettings::from_env();
        let big = "N".repeat(81000);
        let ev = serde_json::json!({});
        let _ = ev;
        let ingress_event = crate::ingress::IngressEvent {
            tool_name: "bash".into(),
            tool_call_id: "call_836cc451cf0c4586b0a19b5f".into(),
            input: serde_json::json!({"command": "python -c ..."}),
            content: vec![serde_json::json!({"type": "text", "text": big.clone()})],
            details: serde_json::json!({}),
            is_error: false,
            parent_tool_call_id: None,
            structured_content: None,
        };
        let c = _ingress_ctx(&settings, store.root.as_path());
        let (res, _saved, _path) =
            crate::ingress::offload(&ingress_event, &c, &store).expect("ingress offload");
        assert!(res.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("[shadow:ingress:call_836cc451cf0c4586b0a19b5f]"));

        let args = RecallArgs {
            tool_call_id: Some("ingress:call_836cc451cf0c4586b0a19b5f#L1-L3".into()),
            ..Default::default()
        };
        let out = recall_shadow(&args, Some("sess-1"), &store, None);
        assert!(
            out.text.is_some(),
            "recall should return archived text, details: {}",
            out.details
        );
        let text = out.text.unwrap();
        assert!(
            text.contains("NNNN"),
            "archived body should contain the N run"
        );
    }

    fn remember_cut_record(
        store: &ShadowStore,
        session: &str,
        target: &str,
        call_id: &str,
        text: &str,
    ) {
        let cut = crate::plan::Cut {
            target_id: target.into(),
            tool_call_id: call_id.into(),
            tool_name: "bash".into(),
            tokens: 5000.0,
            card_text: String::new(),
            card_tokens: 100.0,
            replacement_content: vec![],
            is_error: false,
            full_output_path: None,
            text: text.into(),
            call_arguments: None,
            pointer: false,
        };
        let info = store.remember_original(
            &cut,
            &RememberCut {
                target_id: target.into(),
                tool_call_id: call_id.into(),
                tool_name: "bash".into(),
                text: text.into(),
                archive_kind: None,
                full_output_path: None,
            },
            session,
            None,
            true,
        );
        assert_eq!(info.status, crate::plan::BackupStatusKind::Stored);
    }

    #[test]
    fn cut_lookup_requires_matching_plain_cut_id() {
        let (_dir, store) = temp_store();
        remember_cut_record(&store, "s", "cut-a", "call-a", "CUT-A-BODY");
        remember_cut_record(&store, "s", "cut-b", "call-b", "CUT-B-BODY");
        archive(
            &store,
            "s",
            "ingress:call-a",
            "ingress:call-a",
            "INGRESS-BODY",
        );

        let wrong = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("cut:missing".into()),
                ..Default::default()
            },
            Some("s"),
            &store,
            None,
        );
        assert!(
            wrong.details.get("error").is_some(),
            "wrong cut id must not return another cut"
        );
        assert!(wrong.text.is_none());

        let right = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("cut:call-a".into()),
                ..Default::default()
            },
            Some("s"),
            &store,
            None,
        );
        assert_eq!(right.text.as_deref(), Some("CUT-A-BODY"));
    }

    #[test]
    fn query_cjk_line_uses_utf16_slice_without_panic() {
        let (_dir, store) = temp_store();
        let line = format!("error{}", "中文内容".repeat(30));
        archive(&store, "s", "ingress:cjk", "ingress:cjk", &line);
        let out = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("cjk".into()),
                query: Some("error".into()),
                ..Default::default()
            },
            Some("s"),
            &store,
            None,
        );
        let hits = out.details["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        let text = hits[0]["text"].as_str().unwrap();
        assert!(text.contains("error"));
        assert!(text.contains("中文"));
        assert!(text.encode_utf16().count() <= 220);
    }

    #[test]
    fn char_offset_boundaries_do_not_panic() {
        let (_dir, store) = temp_store();
        let text = "a".repeat(130);
        archive(&store, "s", "ingress:c1", "ingress:c1", &text);
        let at_end = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("c1".into()),
                char_offset: Some(131.0),
                ..Default::default()
            },
            Some("s"),
            &store,
            None,
        );
        assert!(at_end.details.get("error").is_none());
        assert_eq!(at_end.text.as_deref(), Some(""));
        let zero = recall_shadow(
            &RecallArgs {
                tool_call_id: Some("c1".into()),
                char_offset: Some(0.0),
                ..Default::default()
            },
            Some("s"),
            &store,
            None,
        );
        assert!(zero.details["error"]
            .as_str()
            .unwrap()
            .contains("字符位置无效"));
    }
}
