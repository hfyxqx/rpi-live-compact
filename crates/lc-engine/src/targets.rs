// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted to Pi messages and Shadow.
//! Read-target extraction from tool calls, including a literal shell
//! tokenizer (port of penro-read-targets.js).

use std::collections::HashSet;

fn to_posix(p: &str) -> String {
    p.replace('\\', "/")
}

fn ch_at(command: &[char], i: i64) -> Option<char> {
    if i < 0 {
        return None;
    }
    command.get(i as usize).copied()
}

pub fn failed_calls(results: &[serde_json::Value]) -> HashSet<String> {
    let mut failed = HashSet::new();
    for message in results {
        if message.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(id) = message.get("toolCallId").and_then(|v| v.as_str()) {
                failed.insert(id.to_string());
            }
            if let Some(id) = message.get("resultFor").and_then(|v| v.as_str()) {
                failed.insert(id.to_string());
            }
            if let Some(map) = message.get("resultContents").and_then(|v| v.as_object()) {
                for id in map.keys() {
                    failed.insert(id.clone());
                }
            }
        }
        if let Some(map) = message.get("resultErrors").and_then(|v| v.as_object()) {
            for (id, error) in map {
                if !error.is_null() && error.as_bool() != Some(false) {
                    failed.insert(id.clone());
                }
            }
        }
    }
    failed
}

const NON_READ_TOOLS: &[&str] = &[
    "write",
    "write_file",
    "edit",
    "edit_file",
    "replace_file",
    "delete",
    "delete_file",
    "remove",
    "rm",
    "mv",
    "move",
    "mkdir",
];
const SHELLS: &[&str] = &[
    "bash",
    "sh",
    "shell",
    "zsh",
    "exec",
    "exec_command",
    "run_command",
];
const NON_READ_COMMANDS: &[&str] = &[
    ":", "echo", "printf", "tee", "ls", "ll", "la", "dir", "rm", "rmdir", "mv", "cp", "touch",
    "stat", "mkdir", "chmod", "chown", "ln", "test", "[", "[[", "true", "false", "cd", "pwd",
    "export", "unset", "basename", "dirname", "realpath", "readlink", "find", "git",
];

fn option_values(tool: &str) -> &'static [&'static str] {
    match tool {
        "head" | "tail" => &["-n", "-c", "--lines", "--bytes"],
        "cut" => &[
            "-d",
            "-f",
            "-b",
            "-c",
            "--delimiter",
            "--fields",
            "--bytes",
            "--characters",
        ],
        "grep" => &["-A", "-B", "-C", "-m", "--include", "--exclude"],
        "rg" => &["-A", "-B", "-C", "-m", "-g", "--glob", "-t", "--type"],
        "awk" => &["-F", "-v"],
        "jq" => &["-L"],
        _ => &[],
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Take only input operands. A grep pattern, sed program or output destination
/// may itself name an archive.
fn inputs(words: &[String]) -> Vec<String> {
    let Some(command) = words.first() else {
        return Vec::new();
    };
    let tool = basename(command);
    if NON_READ_COMMANDS.contains(&tool) || tool.contains('=') {
        return Vec::new();
    }
    let takes_program = matches!(tool, "grep" | "rg" | "sed" | "awk" | "jq");
    let mut needs_program = takes_program;
    let mut options = true;
    let mut files = Vec::new();
    let mut i = 1; // JS iterates the operand list, not the command itself.
    let sed_in_place = regex::Regex::new(r"^-[^-]*i").unwrap();
    let program_flag = regex::Regex::new(r"^(-[ef]|--(regexp|expression|file)(=|$))").unwrap();
    let program_exact = regex::Regex::new(r"^(-[ef]|--(regexp|expression|file))$").unwrap();
    while i < words.len() {
        let arg = &words[i];
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with('-') && arg != "-" {
            if tool == "sed" && (sed_in_place.is_match(arg) || arg.starts_with("--in-place")) {
                return Vec::new();
            }
            if tool == "rg" && (arg == "--files" || arg == "--type-list") {
                return Vec::new();
            }
            if takes_program && program_flag.is_match(arg) {
                if program_exact.is_match(arg) {
                    i += 1;
                }
                needs_program = false;
            } else if tool == "jq" && (arg == "--arg" || arg == "--argjson") {
                i += 2;
            } else if option_values(tool).contains(&arg.as_str()) {
                i += 1;
            } else if !takes_program && arg.contains('=') {
                files.push(arg.split_once('=').unwrap().1.to_string());
            }
        } else if needs_program {
            needs_program = false;
        } else {
            files.push(arg.clone());
        }
        i += 1;
    }
    files
}

fn command_args(words: &[String]) -> Vec<String> {
    let assignment = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap();
    let mut start = 0;
    while start < words.len() {
        while start < words.len() && assignment.is_match(&words[start]) {
            start += 1;
        }
        let name = if start < words.len() {
            basename(&words[start])
        } else {
            ""
        };
        if name == "env" {
            start += 1;
            while start < words.len() && words[start].starts_with('-') {
                start += 1;
            }
            continue;
        }
        if name == "command" {
            start += 1;
            while start < words.len() && words[start].starts_with('-') {
                if words[start] == "--" {
                    start += 1;
                    break;
                }
                start += 1;
            }
            continue;
        }
        break;
    }
    words[start.min(words.len())..].to_vec()
}

/// A heredoc belongs to the command that declares it, even in a pipeline.
fn heredoc(command: &[char], start: usize, delimiter: &str, strip_tabs: bool) -> (String, usize) {
    let mut line = start;
    while line < command.len() {
        let mut newline = None;
        for (offset, c) in command.iter().enumerate().skip(line) {
            if *c == '\n' {
                newline = Some(offset);
                break;
            }
        }
        let end = newline.unwrap_or(command.len());
        let text: String = command[line..end].iter().collect();
        let compared = if strip_tabs {
            text.trim_start_matches('\t').to_string()
        } else {
            text.clone()
        };
        if compared == delimiter {
            let body: String = command[start..line].iter().collect();
            return (body, end);
        }
        line = end + 1;
    }
    (command[start..].iter().collect(), command.len())
}

fn is_word_char(c: char) -> bool {
    c.is_alphabetic() || c.is_numeric() || matches!(c, '_' | '.' | '-')
}

/// Tokenize literal commands only. Quoted operators stay in their word.
/// Never evaluate shell input.
/// Tokenize literal commands only. Quoted operators stay in their word.
/// Never evaluate shell input.
/// Tokenize literal commands only. Quoted operators stay in their word.
/// Never evaluate shell input.
/// Tokenize literal commands only. Quoted operators stay in their word.
/// Never evaluate shell input.
/// Tokenize literal commands only. Quoted operators stay in their word.
/// Never evaluate shell input.
struct ShellState {
    files: Vec<String>,
    args: Vec<String>,
    redirected: Option<String>,
    heredoc_end: i64,
    word: Option<String>,
    quoted_word: bool,
    quote: Option<char>,
    redirect: String,
    skip: bool,
    success: Option<bool>,
}

fn finish_word(state: &mut ShellState, command: &[char], i: i64) {
    if let Some(w) = state.word.take() {
        if state.redirect == "<<" || state.redirect == "<<-" {
            let start = if state.heredoc_end >= 0 {
                state.heredoc_end as usize
            } else {
                let mut s = i.max(0) as usize;
                while s < command.len() && command[s] != '\n' {
                    s += 1;
                }
                (s + 1).min(command.len())
            };
            if start > 0 {
                let (body, end) = heredoc(command, start, &w, state.redirect == "<<-");
                state.redirected = Some(body);
                state.heredoc_end = end as i64;
            }
        }
        if state.redirect.is_empty() {
            state.args.push(w);
        } else if state.redirect == "<" {
            state.redirected = Some(w);
        }
    }
    state.redirect.clear();
    state.quoted_word = false;
}

fn finish_command(state: &mut ShellState, command: &[char], operator: &str, i: &mut i64) {
    finish_word(state, command, *i);
    if operator == "\n" && state.heredoc_end >= 0 {
        *i = state.heredoc_end;
        state.heredoc_end = -1;
    }
    if let Some(r) = state.redirected.take() {
        state.args.push("--".to_string());
        state.args.push(r);
    }
    if !state.skip {
        let resolved = command_args(&state.args);
        state.files.extend(inputs(&resolved));
        let first = resolved.first().map(|s| s.as_str()).unwrap_or("");
        state.success = if first == "false" {
            Some(false)
        } else if matches!(first, "true" | ":" | "echo") {
            Some(true)
        } else {
            None
        };
    }
    state.skip = (operator == "&&" && state.success == Some(false))
        || (operator == "||" && state.success == Some(true));
    state.args.clear();
    state.redirected = None;
}

pub fn shell_inputs(command: &str) -> Vec<String> {
    let command: Vec<char> = command.chars().collect();
    let n = command.len() as i64;
    let mut state = ShellState {
        files: Vec::new(),
        args: Vec::new(),
        redirected: None,
        heredoc_end: -1,
        word: None,
        quoted_word: false,
        quote: None,
        redirect: String::new(),
        skip: false,
        success: None,
    };
    let rooted_re = regex::Regex::new(r#"^\[^\s"';&|<>]*\\"#).unwrap();
    let mut i: i64 = 0;
    while i <= n {
        let c = if (i as usize) < command.len() {
            command[i as usize]
        } else {
            '\n'
        };
        if c == '\\' && state.quote != Some('\'') {
            let next = if (i + 1) < n {
                command[(i + 1) as usize]
            } else {
                '\0'
            };
            // Double quotes only escape shell-special characters. Unquoted words
            // preserve `\` as a Windows path separator before ordinary path
            // characters while keeping POSIX escapes intact.
            let is_unc_lead = state.word.is_none()
                && next == '\\'
                && command
                    .get((i + 2) as usize)
                    .map(|c2| is_word_char(*c2))
                    .unwrap_or(false);
            let is_path_char = next != '\0' && is_word_char(next);
            let separator = if state.quote == Some('"') {
                next != '\0' && !matches!(next, '"' | '\\' | '$' | '`' | '\n')
            } else {
                let rest: String = command[i as usize..].iter().collect();
                is_unc_lead || (is_path_char && (state.word.is_some() || rooted_re.is_match(&rest)))
            };
            if separator {
                state.word.get_or_insert_with(String::new).push(c);
                i += 1;
                continue;
            }
            i += 1;
            if i > n {
                return state.files;
            }
            if command[i as usize] != '\n' {
                state.quoted_word = true;
                state
                    .word
                    .get_or_insert_with(String::new)
                    .push(command[i as usize]);
            }
        } else if let Some(q) = state.quote {
            if c == q {
                state.quote = None;
            } else {
                state.word.get_or_insert_with(String::new).push(c);
            }
        } else if c == '"' || c == '\'' {
            state.quote = Some(c);
            state.quoted_word = true;
            state.word.get_or_insert_with(String::new);
        } else if c == '#' && state.word.is_none() {
            while i < n && command[i as usize] != '\n' {
                i += 1;
            }
            finish_command(&mut state, &command, "\n", &mut i);
        } else if c == '&' && ch_at(&command, i + 1) == Some('>') {
            finish_word(&mut state, &command, i);
            state.redirect = ">".into();
            i += if ch_at(&command, i + 2) == Some('>') {
                2
            } else {
                1
            };
        } else if c == '>' || c == '<' {
            // An adjacent descriptor belongs to the redirection, not the command's operands.
            if !state.quoted_word {
                if let Some(w) = &state.word {
                    if !w.is_empty() && w.chars().all(|ch| ch.is_ascii_digit()) {
                        state.word = None;
                    }
                }
            }
            finish_word(&mut state, &command, i);
            if c == '<' && ch_at(&command, i + 1) == Some('<') {
                state.redirect = match command.get((i + 2) as usize) {
                    Some('<') => "<<<".to_string(),
                    Some('-') => "<<-".to_string(),
                    _ => "<<".to_string(),
                };
                i += state.redirect.chars().count() as i64 - 1;
            } else if ch_at(&command, i + 1) == Some('&') {
                state.redirect = format!("{c}&");
                i += 1;
            } else {
                state.redirect = c.to_string();
            }
        } else if ";&|\n".contains(c) {
            let double = (c == '&' || c == '|') && command.get((i + 1) as usize) == Some(&c);
            let op = if double {
                format!("{c}{c}")
            } else {
                c.to_string()
            };
            finish_command(&mut state, &command, &op, &mut i);
            if double {
                i += 1;
            }
        } else if c.is_whitespace() {
            finish_word(&mut state, &command, i);
        } else {
            state.word.get_or_insert_with(String::new).push(c);
        }
        i += 1;
    }
    state.files
}

const DIRECT_READS: &[&str] = &[
    "read",
    "read_file",
    "read_lines",
    "view",
    "view_file",
    "grep",
    "rg",
    "search",
];

pub fn is_direct_read(tool: &str) -> bool {
    DIRECT_READS.contains(&tool)
}

pub fn read_targets(
    tool: &str,
    raw_args: &str,
    root: Option<&str>,
    files: &mut HashSet<String>,
) -> Vec<String> {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(raw_args) else {
        return Vec::new();
    };
    if !args.is_object() {
        return Vec::new();
    }
    if tool == "penro_context" {
        if args.get("action").and_then(|v| v.as_str()) == Some("read") {
            return vec!["history.txt".to_string()];
        }
        return Vec::new();
    }
    if NON_READ_TOOLS.contains(&tool)
        || (tool == "str_replace_editor"
            && args.get("command").and_then(|v| v.as_str()) != Some("view"))
    {
        return Vec::new();
    }
    // Live Compact tools report verified reads directly, including errors.
    if tool == "live_compact_context" || tool == "live_compact_recall" {
        return Vec::new();
    }

    let mut paths: Vec<serde_json::Value> = Vec::new();
    if SHELLS.contains(&tool) {
        let command = args.get("command").or_else(|| args.get("cmd"));
        let Some(command) = command.and_then(|v| v.as_str()) else {
            return Vec::new();
        };
        paths.extend(
            shell_inputs(command)
                .into_iter()
                .map(serde_json::Value::String),
        );
    } else {
        // Custom tools may nest paths or use their own argument names.
        if let Some(obj) = args.as_object() {
            for (key, value) in obj {
                if matches!(tool, "search" | "grep" | "rg")
                    && matches!(key.as_str(), "query" | "pattern" | "regexp")
                {
                    continue;
                }
                // `!files` is never true (the set is always provided), so the
                // JS condition reduces to: not a direct read, or a path-ish key.
                if !is_direct_read(tool)
                    || matches!(
                        key.as_str(),
                        "path" | "file" | "file_path" | "paths" | "files" | "filename"
                    )
                {
                    paths.push(value.clone());
                }
            }
        }
    }

    let norm_root = root.map(|r| {
        let mut p = to_posix(r);
        // posix.normalize approximation: collapse . and .., strip trailing slash.
        p = normalize_posix(&p);
        p.trim_end_matches('/').to_string()
    });
    let own_session = norm_root.as_deref().map(basename).map(|s| s.to_string());
    let mut targets = Vec::new();
    let mut index = 0;
    let random_name_re = regex::Regex::new(r"^[a-f0-9]{32}\.txt$").unwrap();
    let vault_path_re = regex::Regex::new(r"(?:^|/)(?:\.penro|tool-out)/").unwrap();
    let pathish_re = regex::Regex::new(r"[\\/]|\.\w+$").unwrap();
    let offload_prefixed_re = regex::Regex::new(r"^(?:\.penro/)?(tool-out/[^/]+)$").unwrap();
    let offload_bare_re = regex::Regex::new(r"^(tool-out/[^/]+)$").unwrap();
    let offload_anywhere_re = regex::Regex::new(r"(?:^|/)(tool-out/[^/]+)$").unwrap();
    let archive_re =
        regex::Regex::new(r"(?:^|/)\.penro/(?:[^/]+/)?(history\.txt|catalog(?:/.*)?)$").unwrap();
    while index < paths.len() {
        let path = paths[index].clone();
        if path.is_object() {
            if let Some(obj) = path.as_object() {
                for value in obj.values() {
                    paths.push(value.clone());
                }
            }
            index += 1;
            continue;
        }
        let Some(path_str) = path.as_str() else {
            index += 1;
            continue;
        };
        if path_str.is_empty() {
            index += 1;
            continue;
        }
        let normalized = normalize_posix(to_posix(path_str).trim_start_matches('@'));
        if let Some(nr) = &norm_root {
            if normalized.starts_with(&format!("{nr}/")) {
                let name = &normalized[nr.len() + 1..];
                if random_name_re.is_match(name) {
                    targets.push(name.to_string());
                    index += 1;
                    continue;
                }
            }
        }
        if !vault_path_re.is_match(&normalized)
            && (is_direct_read(tool) || SHELLS.contains(&tool) || pathish_re.is_match(path_str))
        {
            files.insert(normalized.clone());
        }
        for raw_token in path_str.split([
            ' ', '"', '\'', '`', '(', ')', '[', ']', '{', '}', ',', ';', '=', '<', '>', '|', '&',
        ]) {
            let token = to_posix(raw_token);
            if token.contains(".penro/")
                || token.contains("tool-out/")
                || norm_root
                    .as_deref()
                    .map(|nr| token.contains(&nr.to_string()))
                    .unwrap_or(false)
            {
                let mut full = normalize_posix(token.trim_start_matches('@'));
                if let Some(nr) = &norm_root {
                    if full.starts_with(&format!("{nr}/")) {
                        full = format!(".penro/{}", &full[nr.len() + 1..]);
                    }
                }
                let mut offload: Option<String> = None;
                if norm_root.is_some() {
                    let caps = offload_prefixed_re.captures(&full);
                    if let Some(c) = caps {
                        offload = Some(c[1].to_string());
                    } else if let Some(session) = &own_session {
                        let prefix = format!(".penro/{session}/");
                        if let Some(rest) = full.strip_prefix(&prefix) {
                            if let Some(c) = offload_bare_re.captures(rest) {
                                offload = Some(c[1].to_string());
                            }
                        }
                    }
                } else if let Some(c) = offload_anywhere_re.captures(&full) {
                    offload = Some(c[1].to_string());
                }
                let archive = archive_re.captures(&full).map(|c| c[1].to_string());
                if let Some(o) = offload {
                    targets.push(o);
                } else if let Some(a) = archive {
                    targets.push(a);
                }
            }
        }
        index += 1;
    }
    targets
}

fn normalize_posix(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let absolute = p.starts_with('/');
    let joined = out.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_inputs() {
        let files = shell_inputs("cat foo.txt bar.log");
        assert_eq!(files, vec!["foo.txt", "bar.log"]);
        // grep pattern is not a file operand.
        let files = shell_inputs("grep ERROR src/main.rs");
        assert_eq!(files, vec!["src/main.rs"]);
        // Non-read command yields nothing.
        assert!(shell_inputs("ls -la").is_empty());
        // Redirection target counts as an input operand.
        let files = shell_inputs("cat data.csv > out.txt");
        assert_eq!(files, vec!["data.csv", "out.txt"]);
    }

    #[test]
    fn quoted_and_chained() {
        let files = shell_inputs("cat \"my file.txt\" && head -n 5 other.txt || echo done");
        assert!(files.contains(&"my file.txt".to_string()));
        assert!(files.contains(&"other.txt".to_string()));
    }

    #[test]
    fn heredoc_belongs_to_command() {
        let files = shell_inputs("cat <<EOF\nhello\nEOF");
        assert_eq!(files, vec!["hello\n"]);
    }

    #[test]
    fn windows_paths_preserved() {
        let files = shell_inputs(r#"type C:\Users\me\file.txt"#);
        assert!(files.iter().any(|f| f.contains("file.txt")));
    }

    #[test]
    fn read_targets_basic() {
        let mut files = HashSet::new();
        let targets = read_targets("read", r#"{"path":"src/lib.rs"}"#, None, &mut files);
        assert!(targets.is_empty());
        assert!(files.contains("src/lib.rs"));
        let targets = read_targets(
            "bash",
            r#"{"command":"cat .penro/sess1/tool-out/abc123.txt"}"#,
            None,
            &mut files,
        );
        assert!(targets.contains(&"tool-out/abc123.txt".to_string()));
    }

    #[test]
    fn failed_calls_collects() {
        let results = vec![
            serde_json::json!({"isError": true, "toolCallId": "c1"}),
            serde_json::json!({"isError": false, "toolCallId": "c2"}),
        ];
        let failed = failed_calls(&results);
        assert!(failed.contains("c1"));
        assert!(!failed.contains("c2"));
    }

    #[test]
    fn archive_under_root() {
        let mut files = HashSet::new();
        let root = "/home/user/.pi/agent/sessions/abc";
        let targets = read_targets(
            "read",
            &format!(r#"{{"path":"{root}/deadbeefdeadbeefdeadbeefdeadbeef.txt"}}"#),
            Some(root),
            &mut files,
        );
        assert!(targets.contains(&"deadbeefdeadbeefdeadbeefdeadbeef.txt".to_string()));
    }
}
