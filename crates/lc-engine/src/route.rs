// Adapted from DSH Live Compact for Pi's projected AssistantMessage blocks.
//! Environment-driven settings and the append-only cache guard
//! (port of penro-route.js + the env halves of plan.mjs).

use crate::presets::{resolve_default_lambda, Preset, DEFAULT_ACTIVE_WORK_HYSTERESIS};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GuardMode {
    On,
    Off,
    Auto,
}

#[derive(Clone, Debug)]
pub enum FoldConservatism {
    Light,
    Standard,
    Auto,
    Explicit(f64),
}

/// Every PI_LIVE_COMPACT_* knob, mirroring route.settings() and the env reads
/// spread across plan.mjs / shadow.mjs / telemetry.mjs / penro-ingress.js.
#[derive(Clone, Debug)]
pub struct EnvSettings {
    pub preset: Preset,
    pub statusbar: bool,
    pub active_work_hysteresis: f64,
    pub local_cut: bool,
    pub ingress_offload: bool,
    pub ingress_min_tokens: u64,
    pub stage_fold: bool,
    pub fold_conservatism: FoldConservatism,
    pub append_only_guard: GuardMode,
    // plan.mjs
    pub start: Option<String>,
    pub pressure: Option<String>,
    pub guard_user_spans: Option<String>,
    pub keep_rounds: Option<String>,
    pub keep_tokens: Option<i64>,
    pub chunk_min: Option<i64>,
    pub cut_failed: bool,
    pub failed_min: Option<i64>,
    // shadow.mjs / telemetry.mjs
    pub require_backup: Option<bool>,
    pub shadow: Option<String>,
    pub shadow_max_mb: Option<f64>,
    pub log: Option<String>,
    pub log_max_kb: Option<f64>,
    // extension.js
    pub recall: bool,
    pub settle_sweep: bool,
}

fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_enabled(key: &str) -> bool {
    // !/^(0|false|off)$/i.test(env[...]) — unset counts as enabled.
    match std::env::var(format!("PI_LIVE_COMPACT_{key}")) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        ),
        Err(_) => true,
    }
}

fn parse_positive_finite(v: &str) -> Option<f64> {
    let n: f64 = v.parse().ok()?;
    if n.is_finite() && n > 0.0 {
        Some(n)
    } else {
        None
    }
}

fn parse_safe_int(v: &str, min: i64) -> Option<i64> {
    let n: i64 = v.parse().ok()?;
    if n >= min {
        Some(n)
    } else {
        None
    }
}

impl EnvSettings {
    pub fn from_env() -> Self {
        let preset_raw = env_trimmed("PI_LIVE_COMPACT_PRESET")
            .or_else(|| env_trimmed("PENRO_PRESET"))
            .unwrap_or_else(|| "latest".into());
        let preset = Preset::resolve(&preset_raw).unwrap_or(Preset::Latest);
        let hysteresis = env_trimmed("PI_LIVE_COMPACT_HYSTERESIS")
            .and_then(|v| parse_positive_finite(&v))
            .unwrap_or(DEFAULT_ACTIVE_WORK_HYSTERESIS);
        let level =
            env_trimmed("PI_LIVE_COMPACT_FOLD_CONSERVATISM").map(|v| v.to_ascii_lowercase());
        let fold_conservatism = match level.as_deref() {
            Some("light") => FoldConservatism::Light,
            Some("standard") => FoldConservatism::Standard,
            Some(v) => {
                parse_positive_finite(v).map_or(FoldConservatism::Auto, FoldConservatism::Explicit)
            }
            None => FoldConservatism::Auto,
        };
        let mode = env_trimmed("PI_LIVE_COMPACT_APPEND_ONLY_GUARD").map(|v| v.to_ascii_lowercase());
        let append_only_guard = match mode.as_deref() {
            Some("on") => GuardMode::On,
            Some("off") => GuardMode::Off,
            _ => GuardMode::Auto,
        };
        let ingress_min = env_trimmed("PI_LIVE_COMPACT_INGRESS_MIN_TOKENS")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(0);
        let require_backup = env_trimmed("PI_LIVE_COMPACT_REQUIRE_BACKUP").map(|v| v == "1");
        let shadow_max_mb = env_trimmed("PI_LIVE_COMPACT_SHADOW_MAX_MB")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 1.0);
        let log_max_kb = env_trimmed("PI_LIVE_COMPACT_LOG_MAX_KB")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 1.0);
        Self {
            preset,
            statusbar: env_enabled("STATUS"),
            active_work_hysteresis: hysteresis,
            local_cut: env_enabled("LOCAL_CUT"),
            ingress_offload: env_enabled("INGRESS_OFFLOAD"),
            ingress_min_tokens: ingress_min,
            stage_fold: env_enabled("STAGE_FOLD"),
            fold_conservatism,
            append_only_guard,
            start: env_trimmed("PI_LIVE_COMPACT_START"),
            pressure: env_trimmed("PI_LIVE_COMPACT_PRESSURE"),
            guard_user_spans: env_trimmed("PI_LIVE_COMPACT_GUARD_USER_SPANS"),
            keep_rounds: env_trimmed("PI_LIVE_COMPACT_KEEP_ROUNDS"),
            keep_tokens: env_trimmed("PI_LIVE_COMPACT_KEEP_TOKENS")
                .and_then(|v| parse_safe_int(&v, 0)),
            chunk_min: env_trimmed("PI_LIVE_COMPACT_CHUNK_MIN").and_then(|v| parse_safe_int(&v, 1)),
            cut_failed: std::env::var("PI_LIVE_COMPACT_CUT_FAILED")
                .map(|v| v == "1")
                .unwrap_or(false),
            failed_min: env_trimmed("PI_LIVE_COMPACT_FAILED_MIN")
                .and_then(|v| parse_safe_int(&v, 1)),
            require_backup,
            shadow: env_trimmed("PI_LIVE_COMPACT_SHADOW"),
            shadow_max_mb,
            log: env_trimmed("PI_LIVE_COMPACT_LOG"),
            log_max_kb,
            recall: std::env::var("PI_LIVE_COMPACT_RECALL")
                .map(|v| v == "1")
                .unwrap_or(false),
            settle_sweep: std::env::var("PI_LIVE_COMPACT_SETTLE_SWEEP")
                .map(|v| v == "1")
                .unwrap_or(false),
        }
    }

    /// Default lambda for the current model name (route/policy defaulting).
    pub fn default_lambda(&self, model: &str) -> u32 {
        resolve_default_lambda(model)
    }
}

pub fn session_paused(state_enabled: Option<bool>, frozen: bool) -> bool {
    state_enabled == Some(false) || frozen
}

fn present(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

fn responses_api(api: &str) -> bool {
    regex::Regex::new(r"(?i)(?:^|-)responses$")
        .unwrap()
        .is_match(api)
}

// @earendil-works/pi-ai stores plain OpenAI-completions reasoning field names
// in thinkingSignature so replay re-emits the same plain text field.
fn plain_reasoning_field(value: &str) -> bool {
    matches!(value, "reasoning_content" | "reasoning" | "reasoning_text")
}

fn signed_thinking_signature(value: Option<&serde_json::Value>, api: &str) -> bool {
    let Some(value) = value.and_then(|v| v.as_str()) else {
        return false;
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if api != "openai-completions" {
        return true;
    }
    if plain_reasoning_field(trimmed) {
        return false;
    }
    // pi-ai encodes OpenRouter reasoning_details as a JSON array and Copilot
    // reasoning_opaque as a JSON object inside thinkingSignature.
    if trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(items) = parsed.as_array() {
                if !items.is_empty() {
                    return protected_details(&serde_json::json!({"reasoning_details": items}));
                }
            }
        }
        return true;
    }
    true
}

fn protected_details(value: &serde_json::Value) -> bool {
    if present(value.get("reasoning_opaque")) {
        return true;
    }
    let details = value
        .get("reasoning_details")
        .or_else(|| value.get("reasoningDetails"));
    if let Some(arr) = details.and_then(|v| v.as_array()) {
        return arr.iter().any(|item| {
            [
                "data",
                "signature",
                "encrypted_content",
                "encryptedContent",
                "thinkingSignature",
                "thoughtSignature",
            ]
            .iter()
            .any(|key| present(item.get(*key)))
        });
    }
    false
}

fn signed_block(block: &serde_json::Value, api: &str) -> bool {
    let Some(block) = block.as_object() else {
        return false;
    };
    let ty = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if ty == "redacted_thinking" {
        return true;
    }
    // Pi can bind a thought signature to the subsequent tool call or text block.
    if present(block.get("thoughtSignature"))
        || protected_details(&serde_json::Value::Object(block.clone()))
    {
        return true;
    }
    matches!(ty, "thinking" | "reasoning" | "reasoning.encrypted")
        && (block.get("redacted").and_then(|v| v.as_bool()) == Some(true)
            || signed_thinking_signature(block.get("thinkingSignature"), api)
            || ["signature", "encrypted_content", "encryptedContent", "data"]
                .iter()
                .any(|key| present(block.get(*key))))
}

// Some adapters carry pi-ai v2 replay metadata outside the visible blocks.
// Trust it only when the recorded model and every block match the envelope.
fn protected_replay(message: &serde_json::Value) -> bool {
    let Some(source) = message.get("source") else {
        return false;
    };
    let Some(replay) = source.get("replayState") else {
        return false;
    };
    let Some(response) = replay.get("response") else {
        return false;
    };
    if source.get("kind").and_then(|v| v.as_str()) != Some("model")
        || response.get("kind").and_then(|v| v.as_str()) != Some("pi-ai")
        || response.get("version").and_then(|v| v.as_u64()) != Some(2)
    {
        return false;
    }
    let api = response.get("api").and_then(|v| v.as_str()).unwrap_or("");
    if api != "anthropic-messages" && !responses_api(api) {
        return false;
    }
    if !present(source.get("provider")) || !present(source.get("model")) {
        return false;
    }
    if response.get("provider") != source.get("provider")
        || response.get("model") != source.get("model")
    {
        return false;
    }
    let Some(blocks) = replay.get("blocks").and_then(|v| v.as_array()) else {
        return false;
    };
    let Some(content) = message.get("content").and_then(|v| v.as_array()) else {
        return false;
    };
    if blocks.len() != content.len() {
        return false;
    }
    let mut any_reasoning_signed = false;
    for (b, c) in blocks.iter().zip(content) {
        let bt = b.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if Some(bt) != c.get("type").and_then(|v| v.as_str()) {
            return false;
        }
        if bt == "reasoning" && signed_block(b, api) {
            any_reasoning_signed = true;
        }
    }
    any_reasoning_signed
}

fn protected_message(message: &serde_json::Value) -> bool {
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return false;
    }
    if protected_details(message) {
        return true;
    }
    let Some(content) = message.get("content").and_then(|v| v.as_array()) else {
        return false;
    };
    let api = message.get("api").and_then(|v| v.as_str()).unwrap_or("");
    let google = api == "google-generative-ai" || api == "google-vertex";
    content.iter().any(|block| {
        if signed_block(block, api) {
            return true;
        }
        // Google stores a thought signature here. Other APIs use textSignature for ordinary IDs.
        google
            && block.get("type").and_then(|v| v.as_str()) == Some("text")
            && present(block.get("textSignature"))
    }) || protected_replay(message)
}

/// Port of appendOnlyReason. Returns the guard reason when history rewriting
/// must be paused for this projection.
pub fn append_only_reason(
    mode: GuardMode,
    model_id: &str,
    api: &str,
    messages: &[serde_json::Value],
) -> Option<&'static str> {
    if mode == GuardMode::On {
        return Some("forced");
    }
    if mode == GuardMode::Off {
        return None;
    }
    if messages.iter().any(protected_message) {
        return Some("protected-replay");
    }
    let name = model_id.rsplit('/').next().unwrap_or("");
    let re = regex::Regex::new(r"(?i)^gpt-(\d+)(?:\.(\d+))?").unwrap();
    let o_match = regex::Regex::new(r"(?i)^(?:o3|o4)\b")
        .unwrap()
        .is_match(name);
    let gpt_high = if let Some(caps) = re.captures(name) {
        let major: u32 = caps
            .get(1)
            .map(|m| m.as_str().parse().unwrap_or(0))
            .unwrap_or(0);
        let minor: u32 = caps
            .get(2)
            .map(|m| m.as_str().parse().unwrap_or(0))
            .unwrap_or(0);
        major > 6 || (major == 6 && minor >= 2)
    } else {
        false
    };
    if (o_match || gpt_high) && responses_api(api) {
        return Some("responses");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guard_modes() {
        assert_eq!(
            append_only_reason(GuardMode::On, "m", "anthropic-messages", &[]),
            Some("forced")
        );
        assert_eq!(
            append_only_reason(GuardMode::Off, "m", "anthropic-messages", &[]),
            None
        );
        assert_eq!(
            append_only_reason(GuardMode::Auto, "gpt-6.5", "openai-responses", &[]),
            Some("responses")
        );
        assert_eq!(
            append_only_reason(GuardMode::Auto, "gpt-6.1", "openai-responses", &[]),
            None
        );
        assert_eq!(
            append_only_reason(GuardMode::Auto, "o3", "openai-responses", &[]),
            Some("responses")
        );
        assert_eq!(
            append_only_reason(GuardMode::Auto, "gpt-5.4", "openai-responses", &[]),
            None
        );
    }

    #[test]
    fn signed_thinking_protects() {
        let msgs = vec![json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "x", "signature": "sig123"}
        ]})];
        assert_eq!(
            append_only_reason(GuardMode::Auto, "m", "anthropic-messages", &msgs),
            Some("protected-replay")
        );
        let redacted = vec![json!({"role": "assistant", "content": [
            {"type": "redacted_thinking", "data": "abc"}
        ]})];
        assert_eq!(
            append_only_reason(GuardMode::Auto, "m", "anthropic-messages", &redacted),
            Some("protected-replay")
        );
        let plain = vec![json!({"role": "assistant", "content": [
            {"type": "text", "text": "hello"}
        ]})];
        assert_eq!(
            append_only_reason(GuardMode::Auto, "m", "anthropic-messages", &plain),
            None
        );
    }

    #[test]
    fn google_text_signature() {
        let msgs = vec![
            json!({"role": "assistant", "api": "google-generative-ai", "content": [
                {"type": "text", "text": "hi", "textSignature": "sig"}
            ]}),
        ];
        assert_eq!(
            append_only_reason(GuardMode::Auto, "m", "google-generative-ai", &msgs),
            Some("protected-replay")
        );
    }

    #[test]
    fn openai_completions_plain_reasoning_fields_are_not_protected() {
        let check = |block: serde_json::Value, api: &str| {
            let mut message = json!({"role": "assistant", "content": [block]});
            if !api.is_empty() {
                message["api"] = json!(api);
            }
            append_only_reason(GuardMode::Auto, "", api, &[message])
        };
        for field in [
            "reasoning_content",
            "reasoning",
            "reasoning_text",
            " reasoning_content ",
        ] {
            let block = json!({
                "type": "thinking",
                "thinking": "plain chain of thought",
                "thinkingSignature": field
            });
            assert_eq!(
                check(block.clone(), "openai-completions"),
                None,
                "field {field:?} should be plain"
            );
            assert_eq!(
                check(block.clone(), "anthropic-messages"),
                Some("protected-replay")
            );
            assert_eq!(check(block, ""), Some("protected-replay"));
        }
        let plain_details = json!([
            {"type": "reasoning.text", "text": "plain"},
            {"type": "reasoning.summary", "summary": "ok"}
        ])
        .to_string();
        assert_eq!(
            check(
                json!({"type": "thinking", "thinking": "x", "thinkingSignature": plain_details}),
                "openai-completions"
            ),
            None
        );
        let encrypted_details =
            json!([{"type": "reasoning.encrypted", "data": "ciphertext"}]).to_string();
        assert_eq!(
            check(
                json!({"type": "thinking", "thinking": "x", "thinkingSignature": encrypted_details}),
                "openai-completions"
            ),
            Some("protected-replay")
        );
        let signed_details = json!([
            {"type": "reasoning.text", "text": "x", "signature": "sig-1"}
        ])
        .to_string();
        assert_eq!(
            check(
                json!({"type": "thinking", "thinking": "x", "thinkingSignature": signed_details}),
                "openai-completions"
            ),
            Some("protected-replay")
        );
        let opaque_object = json!({
            "field": "reasoning_content",
            "reasoning_opaque": "opaque-token"
        })
        .to_string();
        for signature in [
            opaque_object,
            "[broken".to_string(),
            "[]".to_string(),
            "opaque-blob".to_string(),
        ] {
            assert_eq!(
                check(
                    json!({"type": "thinking", "thinking": "x", "thinkingSignature": signature}),
                    "openai-completions"
                ),
                Some("protected-replay")
            );
        }
    }

    #[test]
    fn paused() {
        assert!(session_paused(Some(false), false));
        assert!(session_paused(Some(true), true));
        assert!(!session_paused(None, false));
    }
}
