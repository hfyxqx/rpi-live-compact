// Derived from Penro Loop by Xiangjin Xie. Apache-2.0, see NOTICE and LICENSE-PENRO.
//! Line-mapped fold directories (port of penro-directory.js).

use crate::ids::valid_archive_id;
use crate::plan::{estimate_tokens, is_card, safe_slice_start, text_of};
use crate::structure::readable;

pub fn checkpoint_id(message: &serde_json::Value) -> Option<String> {
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return None;
    }
    let text = text_of(message.get("content").unwrap_or(&serde_json::Value::Null));
    let re = regex::Regex::new(r"\n\[shadow:fold:([a-f0-9-]+)\]\n<penro_directory>\n").unwrap();
    re.captures(&text).map(|c| c[1].to_string())
}

#[derive(Clone, Debug)]
pub struct DirectoryPages {
    pub transcript: String,
    pub catalog: String,
    pub text: String,
}

/// Compute the same line map at write and read from the verified messages.
/// Keep only direct edges to older directories, never flatten their descendants.
pub fn directory(messages: &[serde_json::Value], target: &str, structured: bool) -> DirectoryPages {
    let mut links: Vec<String> = Vec::new();
    let mut spans: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut first = 1usize;
    let mut tokens = 0.0f64;
    let mut label = String::new();

    let flush = |spans: &mut Vec<String>,
                 lines: &mut Vec<String>,
                 first: &mut usize,
                 tokens: &mut f64,
                 label: &String| {
        if *tokens == 0.0 {
            return;
        }
        spans.push(format!(
            "- {label} [~{tokens} tok] → {target}#L{first}-L{}",
            lines.len()
        ));
        *first = lines.len() + 1;
        *tokens = 0.0;
    };

    for message in messages {
        if let Some(child) = checkpoint_id(message) {
            let link = format!("- Earlier stage → fold:{child}:catalog");
            if !links.contains(&link) {
                links.push(link);
            }
        }
        let id = message
            .get("toolCallId")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if message.get("role").and_then(|v| v.as_str()) == Some("toolResult")
            && valid_archive_id("ingress", id)
        {
            let pointer = format!("[shadow:ingress:{id}]");
            let text = text_of(message.get("content").unwrap_or(&serde_json::Value::Null));
            if text.contains(&pointer) {
                let link = format!("- {pointer}");
                if !links.contains(&link) {
                    links.push(link);
                }
            }
            if is_card(message.get("content").unwrap_or(&serde_json::Value::Null)) {
                let link = format!("- [shadow:cut:{id}]");
                if !links.contains(&link) {
                    links.push(link);
                }
            }
        }
        let content = message
            .get("content")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let body = if structured {
            readable(&content)
        } else {
            let mut parts = Vec::new();
            if let Some(blocks) = content.as_array() {
                for b in blocks {
                    if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                        if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                            parts.push(t.to_string());
                        }
                    } else {
                        parts.push(b.to_string());
                    }
                }
            }
            parts.join("\n")
        };
        let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let mut line_parts: Vec<String> = vec![if id.is_empty() {
            role.to_string()
        } else {
            format!("{role} {id}")
        }];
        line_parts.extend(body.split('\n').map(|s| s.to_string()));
        for mut line in line_parts {
            loop {
                let mut part = safe_slice_start(&line, 6000);
                while estimate_tokens(&part) > 1950.0 {
                    let next = safe_slice_start(&part, (part.chars().count() / 2).max(1));
                    if next.is_empty() || next.len() >= part.len() {
                        break;
                    }
                    part = next;
                }
                let cost = estimate_tokens(&part) + 1.0;
                if tokens + cost > 2000.0 {
                    flush(&mut spans, &mut lines, &mut first, &mut tokens, &label);
                }
                if tokens == 0.0 {
                    label = if valid_archive_id("ingress", id) {
                        format!("{role} {id}")
                    } else {
                        role.to_string()
                    };
                }
                tokens += cost;
                lines.push(part.clone());
                let consumed = part.chars().count();
                let chars: Vec<char> = line.chars().collect();
                line = if consumed < chars.len() {
                    chars[consumed..].iter().collect()
                } else {
                    String::new()
                };
                if line.is_empty() {
                    break;
                }
            }
        }
    }
    flush(&mut spans, &mut lines, &mut first, &mut tokens, &label);

    let mut entries: Vec<String> = links.clone();
    entries.extend(spans.iter().cloned());
    let mut inline = vec![format!("- {target}:catalog")];
    for entry in &entries {
        let mut probe = inline.clone();
        probe.push(entry.clone());
        let joined = probe.join("\n");
        if estimate_tokens(&joined) > 760.0 {
            break;
        }
        inline.push(entry.clone());
    }
    DirectoryPages {
        transcript: lines.join("\n"),
        catalog: entries.join("\n"),
        text: format!(
            "<penro_directory>\n{}\n</penro_directory>",
            inline.join("\n")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checkpoint_detection() {
        let m = json!({"role": "assistant", "content": [
            {"type": "text", "text": "summary\n[shadow:fold:11111111-2222-3333-4444-555555555555]\n<penro_directory>\n- x:catalog\n</penro_directory>"}
        ]});
        assert_eq!(
            checkpoint_id(&m).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        let plain = json!({"role": "assistant", "content": [{"type": "text", "text": "hi"}]});
        assert!(checkpoint_id(&plain).is_none());
    }

    #[test]
    fn directory_line_map() {
        let messages = vec![
            json!({"role": "user", "content": "do the thing"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "working"}]}),
            json!({"role": "toolResult", "toolCallId": "call1", "content": [{"type": "text", "text": "result body"}]}),
        ];
        let pages = directory(&messages, "fold:abc", true);
        assert!(pages.transcript.contains("user"));
        assert!(pages.text.contains("- fold:abc:catalog"));
        assert!(pages.text.starts_with("<penro_directory>"));
        assert!(pages.text.ends_with("</penro_directory>"));
    }

    #[test]
    fn long_lines_chunk() {
        let long = "y".repeat(12000); // > 6000 chars and > 1950 tokens per chunk
        let messages = vec![json!({"role": "user", "content": [{"type": "text", "text": long}]})];
        let pages = directory(&messages, "fold:x", false);
        assert!(pages.transcript.lines().count() > 1);
    }
}
