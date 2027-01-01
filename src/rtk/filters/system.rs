//! System/file/search output filters adapted from Apache-2.0 RTK.
//!
//! Pure string transforms only: no process launch, no file writes, and no
//! global configuration or telemetry.

use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

const MAX_SCHEMA_KEYS: usize = 16;
const NOISE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    ".next",
    "dist",
    "build",
];

static SEARCH_MATCH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?)(?::(\d+))?:\s?(.*)$").expect("valid search match regex"));

fn strip_ansi(input: &str) -> String {
    crate::rtk::filters::git::strip_ansi(input)
}

fn truncate(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ── JSON ────────────────────────────────────────────────────────────────

/// Compact JSON while preserving values and truncating long strings/arrays.
pub(crate) fn filter_json_compact(json_str: &str, max_depth: usize) -> Option<String> {
    let value: Value = serde_json::from_str(json_str.trim_start_matches('\u{feff}')).ok()?;
    Some(compact_json(&value, 0, max_depth))
}

fn compact_json(value: &Value, depth: usize, max_depth: usize) -> String {
    let indent = "  ".repeat(depth);
    if depth > max_depth {
        return format!("{indent}...");
    }
    match value {
        Value::Null => format!("{indent}null"),
        Value::Bool(flag) => format!("{indent}{flag}"),
        Value::Number(number) => format!("{indent}{number}"),
        Value::String(text) => {
            if text.chars().count() > 80 {
                let truncated: String = text.chars().take(77).collect();
                format!("{indent}\"{truncated}...\"")
            } else {
                format!("{indent}\"{text}\"")
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                format!("{indent}[]")
            } else if items.len() > 5 {
                let first = compact_json(&items[0], depth + 1, max_depth);
                format!("{indent}[{}, ... +{} more]", first.trim(), items.len() - 1)
            } else {
                let rendered: Vec<String> = items
                    .iter()
                    .map(|item| compact_json(item, depth + 1, max_depth))
                    .collect();
                let all_simple = items.iter().all(|item| {
                    matches!(
                        item,
                        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
                    )
                });
                if all_simple {
                    let inline: Vec<&str> = rendered.iter().map(|item| item.trim()).collect();
                    format!("{indent}[{}]", inline.join(", "))
                } else {
                    let mut lines = vec![format!("{indent}[")];
                    for item in &rendered {
                        lines.push(format!("{item},"));
                    }
                    lines.push(format!("{indent}]"));
                    lines.join("\n")
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                format!("{indent}{{}}")
            } else {
                let mut lines = vec![format!("{indent}{{")];
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                for (index, key) in keys.iter().enumerate() {
                    if index >= 20 {
                        lines.push(format!("{indent}  ... +{} more keys", keys.len() - index));
                        break;
                    }
                    let val = &map[*key];
                    let simple = matches!(
                        val,
                        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
                    );
                    if simple {
                        let val_str = compact_json(val, 0, max_depth);
                        lines.push(format!("{indent}  {key}: {}", val_str.trim()));
                    } else {
                        lines.push(format!("{indent}  {key}:"));
                        lines.push(compact_json(val, depth + 1, max_depth));
                    }
                }
                lines.push(format!("{indent}}}"));
                lines.join("\n")
            }
        }
    }
}

/// Render JSON as a type-only schema (`{a:int,b:string}`), optionally bounded.
pub(crate) fn filter_json_schema(json_str: &str, max_depth: usize) -> Option<String> {
    let value: Value = serde_json::from_str(json_str.trim_start_matches('\u{feff}')).ok()?;
    Some(extract_schema(&value, 0, max_depth))
}

fn extract_schema(value: &Value, depth: usize, max_depth: usize) -> String {
    if depth > max_depth {
        return "...".to_string();
    }
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(_) => "bool".to_string(),
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                "int".to_string()
            } else {
                "float".to_string()
            }
        }
        Value::String(text) => {
            if text.chars().count() > 50 {
                format!("string[{}]", text.len())
            } else if text.starts_with("http") {
                "url".to_string()
            } else if text.len() == 10 && text.contains('-') {
                "date?".to_string()
            } else {
                "string".to_string()
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                "[]".to_string()
            } else {
                let first = extract_schema(&items[0], depth + 1, max_depth);
                if items.len() == 1 {
                    format!("[{first}]")
                } else {
                    format!("[{first}] ({})", items.len())
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                "{}".to_string()
            } else {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                let mut parts = Vec::new();
                for (index, key) in keys.iter().enumerate() {
                    if index >= MAX_SCHEMA_KEYS {
                        parts.push(format!("...+{}", keys.len() - index));
                        break;
                    }
                    parts.push(format!(
                        "{}:{}",
                        schema_key(key),
                        extract_schema(&map[*key], depth + 1, max_depth)
                    ));
                }
                format!("{{{}}}", parts.join(","))
            }
        }
    }
}

fn schema_key(key: &str) -> String {
    let bare = !key.is_empty()
        && !key.starts_with("...")
        && !key.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, ',' | ':' | '{' | '}' | '[' | ']' | '"' | '\\')
        });
    if bare {
        key.to_string()
    } else {
        Value::from(key).to_string()
    }
}

/// Filter `jq` output by compacting JSON if it parses.
pub(crate) fn filter_jq_output(command: &str, output: &str) -> String {
    if command.split_whitespace().any(|arg| arg == "--keys-only") {
        if let Some(schema) = filter_json_schema(output, 5) {
            return schema;
        }
    }
    match filter_json_compact(output, 5) {
        Some(compact) if compact.len() < output.len() => compact,
        _ => output.trim().to_string(),
    }
}

// ── tree ────────────────────────────────────────────────────────────────

/// Remove the trailing summary and blank lines from `tree` output.
pub(crate) fn filter_tree_output(raw: &str) -> String {
    let mut lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    lines.retain(|line| !(line.contains("director") && line.contains("file")));
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

// ── wc ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WcMode {
    Full,
    Lines,
    Words,
    Bytes,
    Chars,
    Mixed,
}

fn wc_mode(command: &str) -> WcMode {
    let mut flags = String::new();
    for token in command.split_whitespace().skip(1) {
        if token.starts_with('-') && !token.starts_with("--") {
            flags.push_str(&token[1..]);
        }
    }
    let mut count = 0;
    let mut has_l = false;
    let mut has_w = false;
    let mut has_c = false;
    let mut has_m = false;
    for ch in flags.chars() {
        match ch {
            'l' => {
                has_l = true;
                count += 1;
            }
            'w' => {
                has_w = true;
                count += 1;
            }
            'c' => {
                has_c = true;
                count += 1;
            }
            'm' => {
                has_m = true;
                count += 1;
            }
            _ => {}
        }
    }
    if count == 0 {
        return WcMode::Full;
    }
    if count > 1 {
        return WcMode::Mixed;
    }
    if has_l {
        WcMode::Lines
    } else if has_w {
        WcMode::Words
    } else if has_c {
        WcMode::Bytes
    } else if has_m {
        WcMode::Chars
    } else {
        WcMode::Full
    }
}

/// Format `wc` output as a compact table based on the flags in `command`.
pub(crate) fn filter_wc_output(command: &str, raw: &str) -> String {
    let lines: Vec<&str> = raw.trim().lines().filter(|line| !line.is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let mode = wc_mode(command);
    if lines.len() == 1 {
        return format_wc_single(lines[0], mode);
    }
    format_wc_multi(&lines, mode)
}

fn format_wc_single(line: &str, mode: WcMode) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    match mode {
        WcMode::Lines | WcMode::Words | WcMode::Bytes | WcMode::Chars => {
            parts.first().copied().unwrap_or("").to_string()
        }
        WcMode::Full => {
            if parts.len() >= 3 {
                format!("{}L {}W {}B", parts[0], parts[1], parts[2])
            } else {
                line.trim().to_string()
            }
        }
        WcMode::Mixed => {
            if parts.len() >= 2
                && parts
                    .last()
                    .is_some_and(|part| part.parse::<u64>().is_err())
            {
                parts[..parts.len() - 1].join(" ")
            } else {
                parts.join(" ")
            }
        }
    }
}

fn format_wc_multi(lines: &[&str], mode: WcMode) -> String {
    let paths: Vec<&str> = lines
        .iter()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            parts.last().copied()
        })
        .filter(|path| *path != "total")
        .collect();
    let common = find_common_prefix(&paths);
    let mut result = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        let is_total = parts.last().is_some_and(|part| *part == "total");
        match mode {
            WcMode::Lines | WcMode::Words | WcMode::Bytes | WcMode::Chars => {
                if is_total {
                    result.push(format!("Σ {}", parts.first().unwrap_or(&"0")));
                } else {
                    let name = strip_prefix(parts.last().unwrap_or(&""), &common);
                    result.push(format!("{} {}", parts.first().unwrap_or(&"0"), name));
                }
            }
            WcMode::Full => {
                if is_total {
                    result.push(format!(
                        "Σ {}L {}W {}B",
                        parts.first().unwrap_or(&"0"),
                        parts.get(1).unwrap_or(&"0"),
                        parts.get(2).unwrap_or(&"0")
                    ));
                } else if parts.len() >= 4 {
                    let name = strip_prefix(parts[3], &common);
                    result.push(format!(
                        "{}L {}W {}B {}",
                        parts[0], parts[1], parts[2], name
                    ));
                } else {
                    result.push(line.trim().to_string());
                }
            }
            WcMode::Mixed => {
                if is_total {
                    let nums: Vec<&str> = parts[..parts.len() - 1].to_vec();
                    result.push(format!("Σ {}", nums.join(" ")));
                } else if parts.len() >= 2 {
                    if parts
                        .last()
                        .is_some_and(|part| part.parse::<u64>().is_err())
                    {
                        let name = strip_prefix(parts.last().unwrap_or(&""), &common);
                        let nums: Vec<&str> = parts[..parts.len() - 1].to_vec();
                        result.push(format!("{} {}", nums.join(" "), name));
                    } else {
                        result.push(parts.join(" "));
                    }
                } else {
                    result.push(line.trim().to_string());
                }
            }
        }
    }
    result.join("\n")
}

fn find_common_prefix(paths: &[&str]) -> String {
    if paths.len() <= 1 {
        return String::new();
    }
    let first = paths[0];
    let Some(prefix) = first.rfind('/').map(|pos| &first[..=pos]) else {
        return String::new();
    };
    if paths.iter().all(|path| path.starts_with(prefix)) {
        return prefix.to_string();
    }
    let mut candidate = prefix.to_string();
    while !candidate.is_empty() {
        if paths.iter().all(|path| path.starts_with(&candidate)) {
            return candidate;
        }
        if let Some(pos) = candidate[..candidate.len() - 1].rfind('/') {
            candidate.truncate(pos + 1);
        } else {
            return String::new();
        }
    }
    String::new()
}

fn strip_prefix<'a>(path: &'a str, prefix: &str) -> &'a str {
    if prefix.is_empty() {
        path
    } else {
        path.strip_prefix(prefix).unwrap_or(path)
    }
}

// ── ls ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
struct LsEntry {
    is_dir: bool,
    name: String,
    size: Option<String>,
}

fn parse_ls_line(line: &str) -> Option<LsEntry> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 9 {
        return None;
    }
    let perms = parts[0];
    if perms.len() < 10 || !perms.starts_with(['-', 'd', 'l']) {
        return None;
    }
    let is_dir = perms.starts_with('d') || line.contains(" -> ");
    let size = parts.get(4).map(|value| value.to_string());
    let name = parts[parts.len() - 1].to_string();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(LsEntry { is_dir, name, size })
}

fn is_dotdir(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed == "." || trimmed == ".." || trimmed == "./" || trimmed == "../"
}

fn is_noise_dir(name: &str) -> bool {
    NOISE_DIRS.contains(&name.trim_end_matches('/'))
}

/// Compact `ls` output: directories first, one entry per line, bounded.
pub(crate) fn filter_ls_output(command: &str, raw: &str) -> String {
    let show_all = command
        .split_whitespace()
        .any(|arg| arg == "-a" || arg == "-A" || arg == "--all");
    let show_long = command
        .split_whitespace()
        .any(|arg| arg == "-l" || arg == "-la" || arg == "-al" || arg == "--long");
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut filtered = Vec::new();
    let mut lines_seen = 0usize;
    let mut parsed = 0usize;
    let mut dotdirs = 0usize;

    for line in raw.lines() {
        if line.starts_with("total ") || line.is_empty() {
            continue;
        }
        lines_seen += 1;
        if let Some(entry) = parse_ls_line(line) {
            parsed += 1;
            if !show_all && is_noise_dir(&entry.name) {
                filtered.push(format!("{}/", entry.name.trim_end_matches('/')));
                continue;
            }
            if entry.is_dir {
                dirs.push(match (&entry.size, show_long) {
                    (Some(size), true) => format!("{}/  {}", entry.name, size),
                    _ => format!("{}/", entry.name),
                });
            } else {
                files.push(match (&entry.size, show_long) {
                    (Some(size), true) => format!("{}  {}", entry.name, size),
                    _ => entry.name.clone(),
                });
            }
        } else if is_dotdir(line) {
            dotdirs += 1;
        } else {
            filtered.push(line.trim().to_string());
        }
    }

    if dirs.is_empty() && files.is_empty() {
        if lines_seen > 0 && parsed == 0 && dotdirs == lines_seen {
            return "(empty)".to_string();
        }
        if filtered.is_empty() {
            return "(empty)".to_string();
        }
        return filtered.join("\n");
    }

    let mut all = Vec::new();
    all.extend(dirs);
    all.extend(files);
    let max_entries = 50;
    if all.len() > max_entries {
        let omitted = all.len() - max_entries;
        all.truncate(max_entries);
        all.push(format!("… +{omitted} more entries"));
    }
    all.join("\n")
}

// ── grep / rg ───────────────────────────────────────────────────────────

#[derive(Debug)]
struct SearchMatch {
    file: String,
    line: Option<u32>,
    text: String,
}

/// Compact grep/rg output by grouping matches by file and capping results.
pub(crate) fn filter_search_output(raw: &str, max_results: usize, max_per_file: usize) -> String {
    let clean = strip_ansi(raw);
    let mut matches: Vec<SearchMatch> = Vec::new();
    let mut unparsed: Vec<String> = Vec::new();
    let mut current_file: Option<String> = None;

    for line in clean.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() || trimmed == "--" {
            continue;
        }
        if let Some(caps) = SEARCH_MATCH_RE.captures(trimmed) {
            let first = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let second = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
            let text = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            if second.is_some() {
                matches.push(SearchMatch {
                    file: first.to_string(),
                    line: second,
                    text: text.to_string(),
                });
                current_file = None;
            } else if current_file.is_some() {
                matches.push(SearchMatch {
                    file: current_file.clone().unwrap_or_default(),
                    line: None,
                    text: trimmed.to_string(),
                });
            } else {
                unparsed.push(trimmed.to_string());
            }
        } else if trimmed.ends_with(':') && trimmed.len() < 200 {
            current_file = Some(trimmed.trim_end_matches(':').to_string());
            unparsed.push(trimmed.to_string());
        } else if let Some(file) = &current_file {
            matches.push(SearchMatch {
                file: file.clone(),
                line: None,
                text: trimmed.to_string(),
            });
        } else {
            unparsed.push(trimmed.to_string());
        }
    }

    if matches.is_empty() {
        if unparsed.is_empty() {
            return "No matches found".to_string();
        }
        return unparsed.join("\n");
    }

    let mut by_file: HashMap<String, Vec<&SearchMatch>> = HashMap::new();
    for matched in &matches {
        by_file
            .entry(matched.file.clone())
            .or_default()
            .push(matched);
    }
    let mut files: Vec<(String, Vec<&SearchMatch>)> = by_file.into_iter().collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut shown = 0usize;
    let mut lines = Vec::new();
    let mut omitted = 0usize;
    for (file, entries) in &files {
        if shown >= max_results {
            omitted += entries.len();
            continue;
        }
        lines.push(file.clone());
        let mut shown_for_file = 0usize;
        for entry in entries {
            if shown >= max_results || shown_for_file >= max_per_file {
                omitted += 1;
                continue;
            }
            match entry.line {
                Some(line_no) => {
                    lines.push(format!("  {}: {}", line_no, truncate(&entry.text, 160)));
                }
                None => lines.push(format!("  {}", truncate(&entry.text, 160))),
            }
            shown += 1;
            shown_for_file += 1;
        }
    }
    if omitted > 0 {
        lines.push(format!("… +{omitted} more matches"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_compact_and_schema() {
        let raw = r#"{"name":"test","items":[1,2,3],"nested":{"ok":true}}"#;
        let compact = filter_json_compact(raw, 5).expect("compact");
        assert!(compact.contains("name: \"test\""));
        assert!(compact.contains("[1, ... +2 more]") || compact.contains("items"));
        let schema = filter_json_schema(raw, 5).expect("schema");
        assert!(schema.contains("name:string"));
        assert!(schema.contains("nested:{ok:bool}"));
    }

    #[test]
    fn tree_removes_summary() {
        let raw = ".\n├── src\n│   └── main.rs\n\n2 directories, 3 files\n";
        let filtered = filter_tree_output(raw);
        assert!(!filtered.contains("directories"));
        assert!(filtered.contains("main.rs"));
    }

    #[test]
    fn wc_formats_single_and_multi_files() {
        assert_eq!(filter_wc_output("wc -l", "      30 a.py\n"), "30");
        assert_eq!(
            filter_wc_output("wc", "      30      96     978 a.py\n"),
            "30L 96W 978B"
        );
        let multi = "30 96 978 src/a.py\n10 20 200 src/b.py\n";
        let filtered = filter_wc_output("wc", multi);
        assert!(filtered.contains("a.py"));
        assert!(filtered.contains("b.py"));
    }

    #[test]
    fn ls_groups_and_caps() {
        let raw = "total 8\ndrwxr-xr-x 2 user group 4096 Jan 1 00:00 src\n-rw-r--r-- 1 user group 12 Jan 1 00:00 Cargo.toml\n";
        let filtered = filter_ls_output("ls -l", raw);
        assert!(filtered.contains("src/"));
        assert!(filtered.contains("Cargo.toml"));
    }

    #[test]
    fn search_groups_by_file_and_caps() {
        let raw = "src/a.rs:10:fn main() {\nsrc/a.rs:12:let x = 1;\nsrc/b.rs:3:pub fn helper()\n";
        let filtered = filter_search_output(raw, 2, 1);
        assert!(filtered.contains("src/a.rs"));
        assert!(filtered.contains("fn main"));
        assert!(filtered.contains("more matches"));
    }

    #[test]
    fn search_without_matches() {
        assert_eq!(filter_search_output("", 20, 5), "No matches found");
    }
}
