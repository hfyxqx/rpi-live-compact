// Adapted from Penro Loop v1.2.0 integrations/pi.ts by Xiangjin Xie.
//! Compaction reserve/room helpers (port of pi-compaction.js).

use crate::plan::estimate_tokens;

fn valid_reserve(n: Option<f64>) -> bool {
    n.map(|v| v.is_finite() && v >= 0.0 && v.fract() == 0.0)
        .unwrap_or(false)
}

pub fn reserve_tokens(provider: &str, model_id: &str, settings: &serde_json::Value) -> f64 {
    let config = settings.get("compaction");
    let key = format!("{provider}/{model_id}");
    let override_reserve = config
        .and_then(|c| c.get("modelOverrides"))
        .and_then(|m| m.get(key))
        .and_then(|m| m.get("reserveTokens"))
        .and_then(|v| v.as_f64());
    if valid_reserve(override_reserve) {
        return override_reserve.unwrap();
    }
    let general = config
        .and_then(|c| c.get("reserveTokens"))
        .and_then(|v| v.as_f64());
    if valid_reserve(general) {
        return general.unwrap();
    }
    16384.0
}

// Pi checks the projected token count against window minus the active reserve.
// Never substitute a stale usage reading or the policy's fallback window.
#[allow(clippy::too_many_arguments)]
pub fn compaction_room(
    provider: &str,
    model_id: Option<&str>,
    settings: &serde_json::Value,
    usage_tokens: Option<f64>,
    usage_window: Option<f64>,
    model_window: Option<f64>,
) -> f64 {
    let config = settings.get("compaction");
    let enabled = config
        .and_then(|c| c.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let Some(model_id) = model_id else { return 0.0 };
    let Some(window) = usage_window else {
        return 0.0;
    };
    if !enabled || window <= 0.0 || !window.is_finite() {
        return 0.0;
    }
    if let Some(mw) = model_window {
        if mw != window {
            return 0.0;
        }
    }
    let Some(tokens) = usage_tokens else {
        return 0.0;
    };
    if tokens < 0.0 || !tokens.is_finite() {
        return 0.0;
    }
    // Any configured reserve must be a valid non-negative integer.
    let key = format!("{provider}/{model_id}");
    let override_reserve = config
        .and_then(|c| c.get("modelOverrides"))
        .and_then(|m| m.get(&key));
    let invalid = config
        .and_then(|c| c.get("reserveTokens"))
        .map(|v| !valid_reserve(Some(v.as_f64().unwrap_or(f64::NAN))))
        .unwrap_or(false)
        || override_reserve
            .and_then(|m| m.get("reserveTokens"))
            .map(|v| !valid_reserve(Some(v.as_f64().unwrap_or(f64::NAN))))
            .unwrap_or(false);
    if invalid {
        return 0.0;
    }
    let reserve = reserve_tokens(provider, model_id, settings);
    0.0f64.max(window - reserve - tokens)
}

pub fn defer_stale_threshold(
    reason: &str,
    branch_entries: &[serde_json::Value],
    receipts: &std::collections::HashSet<String>,
) -> bool {
    if reason != "threshold" {
        return false;
    }
    for entry in branch_entries.iter().rev() {
        if entry.get("type").and_then(|v| v.as_str()) == Some("compaction") {
            return false;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        if message.get("usage").is_none() {
            continue;
        }
        if matches!(
            message.get("stopReason").and_then(|v| v.as_str()),
            Some("error") | Some("aborted")
        ) {
            continue;
        }
        let has_receipted_call = message
            .get("content")
            .and_then(|v| v.as_array())
            .map(|blocks| {
                blocks.iter().any(|b| {
                    b.get("type").and_then(|v| v.as_str()) == Some("toolCall")
                        && b.get("name").and_then(|v| v.as_str()) == Some("live_compact_context")
                        && b.get("id")
                            .and_then(|v| v.as_str())
                            .map(|id| receipts.contains(id))
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        return has_receipted_call;
    }
    false
}

pub fn has_room(messages: &[serde_json::Value], window: f64) -> bool {
    let mut tokens = 8000.0f64.min((0.08 * window).round());
    for message in messages {
        let content = message
            .get("content")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        tokens += estimate_tokens(&serde_json::to_string(&content).unwrap_or_default());
        if tokens >= 0.85 * window {
            return false;
        }
    }
    tokens < 0.85 * window
}

pub fn phantom_length_threshold(messages: &[serde_json::Value], window: f64) -> bool {
    let Some(last) = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("assistant"))
    else {
        return false;
    };
    if last.get("stopReason").and_then(|v| v.as_str()) != Some("length") {
        return false;
    }
    let blocks = last.get("content").and_then(|v| v.as_array());
    let text: String = blocks
        .map(|bs| {
            bs.iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("")
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    let thinking: String = blocks
        .map(|bs| {
            bs.iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("thinking"))
                .filter_map(|b| b.get("thinking").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    thinking.chars().count() < 1000 && text.chars().count() < 64 && has_room(messages, window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reserve_defaults_and_overrides() {
        let settings = json!({});
        assert_eq!(reserve_tokens("openai", "gpt-5.4", &settings), 16384.0);
        let settings = json!({"compaction": {"reserveTokens": 20000}});
        assert_eq!(reserve_tokens("openai", "gpt-5.4", &settings), 20000.0);
        let settings = json!({"compaction": {"reserveTokens": 20000, "modelOverrides": {"openai/gpt-5.4": {"reserveTokens": 30000}}}});
        assert_eq!(reserve_tokens("openai", "gpt-5.4", &settings), 30000.0);
        // Invalid override falls through to the general reserve.
        let settings = json!({"compaction": {"reserveTokens": 20000, "modelOverrides": {"openai/gpt-5.4": {"reserveTokens": -5}}}});
        assert_eq!(reserve_tokens("openai", "gpt-5.4", &settings), 20000.0);
    }

    #[test]
    fn room_math() {
        let settings = json!({"compaction": {"reserveTokens": 16384}});
        assert_eq!(
            compaction_room(
                "openai",
                Some("gpt-5.4"),
                &settings,
                Some(50000.0),
                Some(200000.0),
                None
            ),
            200000.0 - 16384.0 - 50000.0
        );
        assert_eq!(
            compaction_room("openai", None, &settings, Some(1.0), Some(100.0), None),
            0.0
        );
        // Model window mismatch zeroes the room.
        assert_eq!(
            compaction_room(
                "openai",
                Some("m"),
                &settings,
                Some(1.0),
                Some(100.0),
                Some(200.0)
            ),
            0.0
        );
    }

    #[test]
    fn phantom_length() {
        let messages = vec![json!({
            "role": "assistant", "stopReason": "length",
            "usage": {"input": 1},
            "content": [{"type": "text", "text": "hi"}]
        })];
        assert!(phantom_length_threshold(&messages, 100000.0));
        let long = vec![json!({
            "role": "assistant", "stopReason": "length",
            "content": [{"type": "text", "text": "x".repeat(100)}]
        })];
        assert!(!phantom_length_threshold(&long, 100000.0));
    }

    #[test]
    fn defer_stale_threshold_receipts() {
        let receipts: std::collections::HashSet<String> =
            ["c1"].iter().map(|s| s.to_string()).collect();
        let entries = vec![json!({
            "message": {
                "role": "assistant", "stopReason": "stop", "usage": {"input": 1},
                "content": [{"type": "toolCall", "id": "c1", "name": "live_compact_context", "arguments": {}}]
            }
        })];
        assert!(defer_stale_threshold("threshold", &entries, &receipts));
        assert!(!defer_stale_threshold("manual", &entries, &receipts));
        let other: std::collections::HashSet<String> =
            ["cz"].iter().map(|s| s.to_string()).collect();
        assert!(!defer_stale_threshold("threshold", &entries, &other));
    }
}
