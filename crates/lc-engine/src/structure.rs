// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted to Pi messages and Shadow.
//! Structure-preserving view of archived message content
//! (port of penro-structure-view.js).

use crate::plan::{estimate_tokens, utf16_len};

fn lex_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r#""(?:\\[\s\S]|[^"\\])*"|[{}\[\],:]|[^\s{}\[\],:"]+"#).unwrap()
    })
}

fn pretty(text: &str) -> String {
    if !regex::Regex::new(r"^\s*[\[{]").unwrap().is_match(text) {
        return text.to_string();
    }
    if serde_json::from_str::<serde_json::Value>(text).is_err() {
        return text.to_string();
    }
    let re = lex_re();
    // Collect terms with their byte offsets.
    let mut terms: Vec<(usize, String)> = Vec::new();
    for m in re.find_iter(text) {
        terms.push((m.start(), m.as_str().to_string()));
    }
    let mut depth = 0i32;
    let mut previous = String::new();
    let mut formatted = String::new();
    let mut offset = 0usize;
    let mut gaps: Vec<(usize, String)> = Vec::new();
    for (index, (term_start, token)) in terms.iter().enumerate() {
        if *term_start > offset {
            gaps.push((index, text[offset..*term_start].to_string()));
        }
        offset = term_start + token.len();
        let closing = token == "]" || token == "}";
        if closing {
            depth -= 1;
        }
        if depth > 80 || utf16_len(&formatted) > 4_000_000 {
            return text.to_string();
        }
        let newline = (closing && !matches!(previous.as_str(), "{" | "["))
            || (!closing && matches!(previous.as_str(), "{" | "[" | ","));
        let prefix = if newline {
            format!("\n{}", "  ".repeat(depth.max(0) as usize))
        } else if previous == ":" {
            " ".to_string()
        } else {
            String::new()
        };
        formatted.push_str(&prefix);
        formatted.push_str(token);
        if token == "{" || token == "[" {
            depth += 1;
        }
        previous = token.clone();
    }
    if offset < text.len() {
        gaps.push((terms.len(), text[offset..].to_string()));
    }
    if formatted == text {
        return text.to_string();
    }
    let gap_json: Vec<serde_json::Value> = gaps
        .iter()
        .map(|(i, s)| serde_json::json!([i, s]))
        .collect();
    format!(
        "@@json-layout {}\n{}",
        serde_json::to_string(&gap_json).unwrap(),
        formatted
    )
}

fn render(content: &serde_json::Value) -> String {
    if let Some(blocks) = content.as_array() {
        let mut parts = Vec::new();
        for block in blocks {
            let ty = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ty == "text" {
                let text = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
                parts.push(pretty(text));
            } else if ty == "tool_call" || ty == "toolCall" {
                let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let body = match block.get("arguments") {
                    Some(serde_json::Value::String(s)) => pretty(s),
                    Some(other) => {
                        serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string())
                    }
                    None => String::new(),
                };
                parts.push(format!("tool: {name}\n{body}"));
            } else {
                parts.push(
                    serde_json::to_string_pretty(block).unwrap_or_else(|_| block.to_string()),
                );
            }
        }
        return parts.join("\n");
    }
    match content {
        serde_json::Value::String(s) => pretty(s),
        other => pretty(&other.to_string()),
    }
}

pub fn readable(content: &serde_json::Value) -> String {
    let rendered = render(content);
    let mut out_lines = Vec::new();
    let layout_marker = regex::Regex::new(r"^@@ (?:r|x)\d+ revision=").unwrap();
    for line in rendered.split('\n') {
        if line.len() < 3000
            && estimate_tokens(&format!("{line}\n")) <= 2048.0
            && !layout_marker.is_match(line)
            && !line.starts_with("@@continued ")
        {
            out_lines.push(line.to_string());
            continue;
        }
        // Split into ~1000-byte chunks, then halve any chunk over the token budget.
        let mut parts: Vec<String> = Vec::new();
        let mut part = String::new();
        for ch in line.chars() {
            part.push(ch);
            if part.len() >= 1000 {
                parts.push(std::mem::take(&mut part));
            }
        }
        if !part.is_empty() {
            parts.push(part);
        }
        let mut i = 0;
        while i < parts.len() {
            if estimate_tokens(&format!("{}\n", serde_json::to_string(&parts[i]).unwrap()))
                <= 2048.0
            {
                i += 1;
                continue;
            }
            let chars: Vec<char> = parts[i].chars().collect();
            assert!(
                !chars.is_empty(),
                "Token estimator exceeds archive line budget"
            );
            let mid = chars.len() / 2;
            let head: String = chars[..mid].iter().collect();
            let tail: String = chars[mid..].iter().collect();
            parts.splice(i..i + 1, [head, tail]);
        }
        let joined: Vec<String> = parts
            .iter()
            .map(|p| serde_json::to_string(p).unwrap())
            .collect();
        out_lines.push(format!(
            "@@continued {}\n{}",
            parts.len(),
            joined.join("\n")
        ));
    }
    out_lines.join("\n")
}

/// Port of recoverBody: reassemble a readable() view back into its source text.
pub fn recover_body(view: &str) -> String {
    let input: Vec<&str> = view.split('\n').collect();
    let mut lines: Vec<String> = Vec::new();
    let mut index = 0;
    let continued_line = regex::Regex::new(r"^@@continued (\d+)$").unwrap();
    while index < input.len() {
        let Some(caps) = continued_line.captures(input[index]) else {
            lines.push(input[index].to_string());
            index += 1;
            continue;
        };
        let count: usize = caps[1].parse().unwrap_or(0);
        let mut joined = String::new();
        for part in input.iter().skip(index + 1).take(count) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(part) {
                if let Some(s) = v.as_str() {
                    joined.push_str(s);
                }
            }
        }
        lines.push(joined);
        index += count + 1;
    }
    let Some(caps) = regex::Regex::new(r"^@@json-layout (\[.*\])$")
        .unwrap()
        .captures(lines.first().map(|s| s.as_str()).unwrap_or(""))
    else {
        return lines.join("\n");
    };
    let gaps: Vec<(usize, String)> = serde_json::from_str(&caps[1]).unwrap_or_default();
    let body = lines[1..].join("\n");
    let re = lex_re();
    let terms: Vec<&str> = re.find_iter(&body).map(|m| m.as_str()).collect();
    let mut out = String::new();
    for (index, term) in terms.iter().enumerate() {
        out.push_str(
            &gaps
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, s)| s.clone())
                .unwrap_or_default(),
        );
        out.push_str(term);
    }
    out.push_str(
        &gaps
            .iter()
            .find(|(i, _)| *i == terms.len())
            .map(|(_, s)| s.clone())
            .unwrap_or_default(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(readable(&json!("hello\nworld")), "hello\nworld");
    }

    #[test]
    fn json_gets_layout_marker() {
        let out = readable(&json!(r#"{"a":1,"b":[2,3]}"#));
        assert!(out.starts_with("@@json-layout "));
        assert!(out.contains("\"a\""));
    }

    #[test]
    fn tool_call_renders() {
        let out = readable(
            &json!([{"type": "toolCall", "name": "bash", "arguments": {"command": "ls"}}]),
        );
        assert!(out.starts_with("tool: bash\n"));
    }

    #[test]
    fn continued_split_roundtrip() {
        let long = "x".repeat(5000);
        let out = readable(&json!(long.clone()));
        assert!(out.starts_with("@@continued "));
        assert_eq!(recover_body(&out), long);
    }

    #[test]
    fn json_layout_roundtrip() {
        let text = r#"{"alpha": 1, "beta": [true, null], "gamma": "x y"}"#;
        let out = readable(&json!(text.to_string()));
        assert!(out.starts_with("@@json-layout "));
        assert_eq!(recover_body(&out), text);
    }
}
