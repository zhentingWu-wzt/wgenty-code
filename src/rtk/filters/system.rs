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

// ── find ────────────────────────────────────────────────────────────────

const FIND_MAX_RESULTS: usize = 50;

/// Group `find` output by directory with a count header and extension stats.
pub(crate) fn filter_find_output(raw: &str, max_results: usize) -> String {
    let files: Vec<String> = raw
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if files.is_empty() {
        return String::new();
    }
    let max_results = if max_results == 0 {
        FIND_MAX_RESULTS
    } else {
        max_results
    };

    let mut by_dir: HashMap<String, Vec<String>> = HashMap::new();
    for file in &files {
        let (dir, name) = match file.rsplit_once('/') {
            Some((dir, name)) if !dir.is_empty() => (dir.to_string(), name.to_string()),
            Some((_, name)) => (".".to_string(), name.to_string()),
            None => (".".to_string(), file.clone()),
        };
        by_dir.entry(dir).or_default().push(name);
    }
    let mut dirs: Vec<String> = by_dir.keys().cloned().collect();
    dirs.sort();

    let total_files = files.len();
    let mut body = format!("{}F {}D:\n\n", total_files, dirs.len());
    let mut displayed = 0usize;
    for dir in &dirs {
        if displayed >= max_results {
            break;
        }
        let entries = &by_dir[dir];
        let dir_display = if dir.chars().count() > 50 {
            let tail: String = dir
                .chars()
                .rev()
                .take(47)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("...{tail}")
        } else {
            dir.clone()
        };
        let remaining = max_results - displayed;
        if entries.len() <= remaining {
            body.push_str(&format!("{dir_display}/ {}\n", entries.join(" ")));
            displayed += entries.len();
        } else {
            let partial: Vec<&String> = entries.iter().take(remaining).collect();
            body.push_str(&format!(
                "{dir_display}/ {}\n",
                partial
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
            displayed += partial.len();
            break;
        }
    }
    if displayed < total_files {
        body.push_str(&format!("+{} more\n", total_files - displayed));
    }

    let mut by_ext: HashMap<String, usize> = HashMap::new();
    for file in &files {
        let ext = file
            .rsplit_once('.')
            .map(|(_, e)| e.to_string())
            .unwrap_or_else(|| "none".to_string());
        *by_ext.entry(ext).or_default() += 1;
    }
    if by_ext.len() > 1 {
        let mut exts: Vec<(&String, &usize)> = by_ext.iter().collect();
        exts.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        body.push('\n');
        body.push_str("ext: ");
        body.push_str(
            &exts
                .iter()
                .take(5)
                .map(|(e, c)| format!(".{e}({c})"))
                .collect::<Vec<_>>()
                .join(" "),
        );
        body.push('\n');
    }
    body.trim_end().to_string()
}

// ── env ─────────────────────────────────────────────────────────────────

fn env_key_is(key: &str, patterns: &[&str]) -> bool {
    let upper = key.to_uppercase();
    patterns.iter().any(|p| upper.contains(p))
}

/// Group `env` output into PATH, language, cloud, tool, and other buckets.
pub(crate) fn filter_env_output(raw: &str) -> String {
    let mut vars: Vec<(String, String)> = Vec::new();
    for line in raw.lines() {
        if let Some((key, value)) = line.split_once('=') {
            if !key.is_empty() {
                vars.push((key.to_string(), value.to_string()));
            }
        }
    }
    if vars.is_empty() {
        return String::new();
    }
    vars.sort_by(|a, b| a.0.cmp(&b.0));

    const LANG: &[&str] = &[
        "RUST", "CARGO", "PYTHON", "PIP", "NODE", "NPM", "YARN", "DENO", "BUN", "JAVA", "MAVEN",
        "GRADLE", "GO", "GOPATH", "GOROOT", "RUBY", "GEM", "PERL", "PHP", "DOTNET", "NUGET",
    ];
    const CLOUD: &[&str] = &[
        "AWS",
        "AZURE",
        "GCP",
        "GOOGLE_CLOUD",
        "DOCKER",
        "KUBERNETES",
        "K8S",
        "HELM",
        "TERRAFORM",
        "VAULT",
        "CONSUL",
        "NOMAD",
    ];
    const TOOL: &[&str] = &[
        "EDITOR",
        "VISUAL",
        "SHELL",
        "TERM",
        "GIT",
        "SSH",
        "GPG",
        "BREW",
        "HOMEBREW",
        "XDG",
        "CLAUDE",
        "ANTHROPIC",
    ];
    const INTERESTING_PREFIX: &[&str] = &["HOME", "USER", "LANG", "LC_", "TZ", "PWD", "OLDPWD"];

    let mut path_vars = Vec::new();
    let mut lang_vars = Vec::new();
    let mut cloud_vars = Vec::new();
    let mut tool_vars = Vec::new();
    let mut other_vars = Vec::new();
    for (key, value) in vars {
        if key == "PATH" || key.ends_with("_PATH") {
            path_vars.push((key, value));
        } else if env_key_is(&key, LANG) {
            lang_vars.push((key, value));
        } else if env_key_is(&key, CLOUD) {
            cloud_vars.push((key, value));
        } else if env_key_is(&key, TOOL) {
            tool_vars.push((key, value));
        } else if INTERESTING_PREFIX.iter().any(|p| key.starts_with(p)) {
            other_vars.push((key, value));
        }
    }

    let mut body = String::new();
    if !path_vars.is_empty() {
        body.push_str("PATH Variables:\n");
        for (key, value) in &path_vars {
            if key == "PATH" {
                let paths: Vec<&str> = value.split(':').collect();
                body.push_str(&format!("  PATH ({} entries):\n", paths.len()));
                for p in paths.iter().take(10) {
                    body.push_str(&format!("    {p}\n"));
                }
                if paths.len() > 10 {
                    body.push_str(&format!("    ... +{} more\n", paths.len() - 10));
                }
            } else {
                body.push_str(&format!("  {key}={value}\n"));
            }
        }
    }
    if !lang_vars.is_empty() {
        body.push_str("\nLanguage/Runtime:\n");
        for (key, value) in &lang_vars {
            body.push_str(&format!("  {key}={value}\n"));
        }
    }
    if !cloud_vars.is_empty() {
        body.push_str("\nCloud/Services:\n");
        for (key, value) in &cloud_vars {
            body.push_str(&format!("  {key}={value}\n"));
        }
    }
    if !tool_vars.is_empty() {
        body.push_str("\nTools:\n");
        for (key, value) in &tool_vars {
            body.push_str(&format!("  {key}={value}\n"));
        }
    }
    if !other_vars.is_empty() {
        body.push_str("\nOther:\n");
        for (key, value) in other_vars.iter().take(20) {
            body.push_str(&format!("  {key}={value}\n"));
        }
        if other_vars.len() > 20 {
            body.push_str(&format!("  ... +{} more\n", other_vars.len() - 20));
        }
    }
    body.trim_end().to_string()
}

// ── diff ────────────────────────────────────────────────────────────────

/// Compact unified diff: keep hunk headers and changed lines, drop context.
pub(crate) fn filter_diff_output(raw: &str) -> String {
    let clean = strip_ansi(raw);
    let mut out: Vec<String> = Vec::new();
    let mut changes = 0usize;
    let mut hunks = 0usize;
    for line in clean.lines() {
        if line.starts_with("diff --git ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
        {
            out.push(line.to_string());
            continue;
        }
        if line.starts_with("@@") {
            hunks += 1;
            out.push(line.to_string());
            continue;
        }
        let is_change = (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"));
        if is_change {
            changes += 1;
            out.push(line.to_string());
        } else if line.starts_with("Binary files ")
            || line.starts_with("Only in ")
            || line.starts_with("new file mode")
            || line.starts_with("deleted file mode")
        {
            out.push(line.to_string());
        }
    }
    if out.is_empty() {
        return raw.trim().to_string();
    }
    if changes == 0 && hunks == 0 {
        // Identical or metadata-only diff: keep as-is.
        return raw.trim().to_string();
    }
    out.join("\n")
}

// ── log ─────────────────────────────────────────────────────────────────

static LOG_TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}[-/]\d{2}[-/]\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]?\d*\s*").expect("valid regex")
});
static LOG_UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .expect("valid regex")
});
static LOG_HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"0x[0-9a-fA-F]+").expect("valid regex"));
static LOG_NUM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{4,}\b").expect("valid regex"));
static LOG_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/[\w./\-]+").expect("valid regex"));

fn normalize_log_line(line: &str) -> String {
    let mut normalized = LOG_TIMESTAMP_RE.replace_all(line, "").to_string();
    normalized = LOG_UUID_RE.replace_all(&normalized, "<UUID>").to_string();
    normalized = LOG_HEX_RE.replace_all(&normalized, "<HEX>").to_string();
    normalized = LOG_NUM_RE.replace_all(&normalized, "<NUM>").to_string();
    normalized = LOG_PATH_RE.replace_all(&normalized, "<PATH>").to_string();
    normalized.trim().to_string()
}

fn is_error_log_line(lower: &str) -> bool {
    lower.contains("error")
        || lower.contains("fatal")
        || lower.contains("panic")
        || lower.contains("critical")
        || lower.contains("alert")
        || lower.contains("emerg")
        || lower.contains("severe")
}

/// Deduplicate repeated log lines and summarize by severity.
pub(crate) fn filter_log_output(raw: &str) -> String {
    let mut error_counts: HashMap<String, usize> = HashMap::new();
    let mut warn_counts: HashMap<String, usize> = HashMap::new();
    let mut info_count = 0usize;
    let mut unique_errors: Vec<String> = Vec::new();
    let mut unique_warnings: Vec<String> = Vec::new();
    let mut unclassified_count = 0usize;
    let mut examples: Vec<String> = Vec::new();

    for line in raw.lines() {
        let lower = line.to_lowercase();
        let normalized = normalize_log_line(line);
        if is_error_log_line(&lower) {
            let count = error_counts.entry(normalized).or_insert(0);
            if *count == 0 {
                unique_errors.push(line.to_string());
            }
            *count += 1;
        } else if lower.contains("warn") || lower.contains("notice") {
            let count = warn_counts.entry(normalized).or_insert(0);
            if *count == 0 {
                unique_warnings.push(line.to_string());
            }
            *count += 1;
        } else if lower.contains("info") {
            info_count += 1;
        } else if !line.trim().is_empty() {
            unclassified_count += 1;
            if examples.len() < 7 && !examples.contains(&line.to_string()) {
                examples.push(line.to_string());
            }
        }
    }

    let total_errors: usize = error_counts.values().sum();
    let total_warnings: usize = warn_counts.values().sum();
    let mut result = vec![
        "Log Summary".to_string(),
        format!(
            "   [error] {} errors ({} unique)",
            total_errors,
            error_counts.len()
        ),
        format!(
            "   [warn] {} warnings ({} unique)",
            total_warnings,
            warn_counts.len()
        ),
        format!("   [info] {info_count} info messages"),
    ];
    if unclassified_count > 0 {
        let unit = if unclassified_count == 1 {
            "line"
        } else {
            "lines"
        };
        result.push(format!(
            "   [other] {unclassified_count} unclassified {unit}"
        ));
        for line in examples {
            result.push(format!("      {}", truncate(&line, 100)));
        }
    }
    result.push(String::new());

    if !error_counts.is_empty() {
        result.push("[ERRORS]".to_string());
        let mut list: Vec<(&String, &usize)> = error_counts.iter().collect();
        list.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (normalized, count) in list.iter().take(10) {
            let original = unique_errors
                .iter()
                .find(|e| &normalize_log_line(e) == *normalized)
                .map(String::as_str)
                .unwrap_or(normalized.as_str());
            let text = truncate(original, 100);
            if **count > 1 {
                result.push(format!("   [×{count}] {text}"));
            } else {
                result.push(format!("   {text}"));
            }
        }
        if list.len() > 10 {
            result.push(format!("   ... +{} more unique errors", list.len() - 10));
        }
        result.push(String::new());
    }

    if !warn_counts.is_empty() {
        result.push("[WARNINGS]".to_string());
        let mut list: Vec<(&String, &usize)> = warn_counts.iter().collect();
        list.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (normalized, count) in list.iter().take(5) {
            let original = unique_warnings
                .iter()
                .find(|w| &normalize_log_line(w) == *normalized)
                .map(String::as_str)
                .unwrap_or(normalized.as_str());
            let text = truncate(original, 100);
            if **count > 1 {
                result.push(format!("   [×{count}] {text}"));
            } else {
                result.push(format!("   {text}"));
            }
        }
        if list.len() > 5 {
            result.push(format!("   ... +{} more unique warnings", list.len() - 5));
        }
    }
    result.join("\n").trim_end().to_string()
}

// ── ast-grep ────────────────────────────────────────────────────────────

static AST_GREP_MATCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<file>(?:[A-Za-z]:[\\/])?[^:]+):(?P<line>\d+):(?P<content>.*)$")
        .expect("valid regex")
});

fn ast_grep_unparsed_signal(raw: &str) -> usize {
    raw.lines()
        .filter(|line| !line.trim().is_empty() && !AST_GREP_MATCH_RE.is_match(line))
        .count()
}

/// Group plain `ast-grep run` output by file, capping lines per file and in total.
pub(crate) fn filter_ast_grep_output(raw: &str, max_per_file: usize, max_total: usize) -> String {
    if ast_grep_unparsed_signal(raw) > 0 {
        return raw.to_string();
    }
    let mut by_file: HashMap<&str, Vec<(usize, &str)>> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let Some(caps) = AST_GREP_MATCH_RE.captures(line) else {
            continue;
        };
        let file = caps.name("file").map(|m| m.as_str()).unwrap_or("");
        let line_num = caps
            .name("line")
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0);
        let content = caps.name("content").map(|m| m.as_str()).unwrap_or("");
        if !by_file.contains_key(file) {
            order.push(file);
        }
        by_file.entry(file).or_default().push((line_num, content));
    }
    if order.is_empty() {
        return raw.to_string();
    }

    let mut out = String::new();
    let mut shown_total = 0usize;
    let mut skipped_files = 0usize;
    let mut skipped_lines = 0usize;
    for file in &order {
        let entries = &by_file[file];
        if shown_total >= max_total {
            skipped_files += 1;
            skipped_lines += entries.len();
            continue;
        }
        let mut shown_here = 0usize;
        for (line_num, content) in entries.iter().take(max_per_file) {
            if shown_total >= max_total {
                break;
            }
            out.push_str(file);
            out.push(':');
            out.push_str(&line_num.to_string());
            out.push(':');
            out.push_str(content);
            out.push('\n');
            shown_total += 1;
            shown_here += 1;
        }
        if entries.len() > shown_here {
            out.push_str(&format!(
                "  … {} more match line(s) in {}\n",
                entries.len() - shown_here,
                file
            ));
        }
    }
    if skipped_files > 0 {
        out.push_str(&format!(
            "… {skipped_lines} more match line(s) in {skipped_files} more file(s) not shown\n"
        ));
    }
    out.trim_end().to_string()
}

// ── nix search ──────────────────────────────────────────────────────────

fn normalize_nix_entry(entry: &str) -> String {
    let entry = entry.replace('\r', " ");
    if let Some(rest) = entry.strip_prefix("legacyPackages.") {
        if let Some(dot) = rest.find('.') {
            return rest[dot + 1..].to_string();
        }
    }
    entry
}

/// Compact `nix search` output: one line per result plus a count header.
pub(crate) fn filter_nix_search_output(stdout: &str, max_results: usize) -> String {
    let max_results = if max_results == 0 { 20 } else { max_results };
    let mut entries: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;

    for raw_line in stdout.lines() {
        // nix 2.35 colours its output even outside a terminal.
        let line = strip_ansi(raw_line);
        let trimmed = line.trim();
        if let Some(name) = line.strip_prefix("* ") {
            if let Some(entry) = pending.replace(normalize_nix_entry(name)) {
                entries.push(entry);
            }
        } else if let Some(entry) = pending.take() {
            if line.starts_with(' ') {
                // A description line (indented). An empty/whitespace-only one
                // yields the bare entry; otherwise append it after " - ".
                entries.push(if trimmed.is_empty() {
                    entry
                } else {
                    format!("{entry} - {}", trimmed.replace('\r', " "))
                });
            } else if trimmed.is_empty() {
                entries.push(entry);
            } else {
                // The rest of a name holding a newline: nix prints it as is.
                pending = Some(format!("{entry} {}", trimmed.replace('\r', " ")));
            }
        }
        // Left: the blank line before a result, and an indented line with no
        // entry before it (a description whose entry was dropped at capture).
    }
    if let Some(entry) = pending {
        entries.push(entry);
    }
    if entries.is_empty() {
        // Nothing to compact: stdout as nix printed it.
        return stdout.to_string();
    }
    let total = entries.len();
    let shown = total.min(max_results);
    let noun = if total == 1 { "result" } else { "results" };
    let mut out = vec![format!("Nix: {total} {noun} (showing {shown})")];
    out.extend(entries.iter().take(shown).cloned());
    if total > shown {
        out.push(format!("… +{} more, refine the query", total - shown));
    }
    out.join("\n")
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

    #[test]
    fn find_groups_by_directory_and_extensions() {
        let raw = "src/a.rs\nsrc/b.rs\nsrc/util/c.rs\ntests/d.rs\nCargo.toml\n";
        let filtered = filter_find_output(raw, 50);
        assert!(filtered.contains("5F 4D:"));
        assert!(filtered.contains("src/ a.rs b.rs"));
        assert!(filtered.contains("src/util/ c.rs"));
        assert!(filtered.contains("ext: .rs(4)"));
    }

    #[test]
    fn find_caps_displayed_files() {
        let raw: String = (0..10).map(|i| format!("src/f{i}.rs\n")).collect();
        let filtered = filter_find_output(&raw, 3);
        assert!(filtered.contains("+7 more"));
    }

    #[test]
    fn env_groups_relevant_variables() {
        let raw = "PATH=/usr/bin:/bin\nCARGO_HOME=/x\nAWS_REGION=us-east-1\nEDITOR=vim\nHOME=/root\nSECRET_TOKEN=abc\n";
        let filtered = filter_env_output(raw);
        assert!(filtered.contains("PATH Variables:"));
        assert!(filtered.contains("Language/Runtime:"));
        assert!(filtered.contains("CARGO_HOME=/x"));
        assert!(filtered.contains("Cloud/Services:"));
        assert!(filtered.contains("AWS_REGION=us-east-1"));
        assert!(filtered.contains("Tools:"));
        assert!(filtered.contains("Other:"));
        assert!(filtered.contains("HOME=/root"));
        assert!(!filtered.contains("SECRET_TOKEN"));
    }

    #[test]
    fn log_deduplicates_and_summarizes() {
        let raw = "2024-01-01 10:00:00 ERROR: Connection failed to /api/server\n\
2024-01-01 10:00:01 ERROR: Connection failed to /api/server\n\
2024-01-01 10:00:02 WARN: Retrying connection\n\
2024-01-01 10:00:03 INFO: Connected\n";
        let filtered = filter_log_output(raw);
        assert!(filtered.contains("Log Summary"));
        assert!(filtered.contains("2 errors (1 unique)"));
        assert!(filtered.contains("[×2]"));
        assert!(filtered.contains("Connection failed"));
    }

    #[test]
    fn log_keeps_unclassified_examples() {
        let mut raw = String::new();
        for i in 1..=30 {
            raw.push_str(&format!("api-log-line\nrequest served id={i}\n"));
        }
        let filtered = filter_log_output(&raw);
        assert!(filtered.contains("60 unclassified lines"));
        assert!(filtered.contains("api-log-line"));
        assert!(filtered.len() < raw.len());
    }

    #[test]
    fn ast_grep_groups_and_caps() {
        let raw = "src/a.rs:1:fn main() {\nsrc/a.rs:2:let x = 1;\nsrc/b.rs:3:fn helper()\n";
        let filtered = filter_ast_grep_output(raw, 1, 10);
        assert!(filtered.contains("src/a.rs:1:fn main() {"));
        assert!(!filtered.contains("src/a.rs:2:let x = 1;"));
        assert!(filtered.contains("1 more match line(s) in src/a.rs"));
        assert!(filtered.contains("src/b.rs:3:fn helper()"));
    }

    #[test]
    fn ast_grep_leaves_unparsed_output_alone() {
        let raw = "error: unexpected token\n";
        assert_eq!(filter_ast_grep_output(raw, 5, 20), raw);
    }

    #[test]
    fn nix_search_lists_results() {
        let raw = "* nixpkgs.hello (2.12)\n  A program that produces a familiar, friendly greeting\n\n* nixpkgs.jq (1.7)\n  JSON processor\n";
        let filtered = filter_nix_search_output(raw, 1);
        assert!(filtered.contains("Nix: 2 results (showing 1)"));
        assert!(filtered.contains("nixpkgs.hello (2.12) - A program"));
        assert!(filtered.contains("+1 more, refine the query"));
    }

    #[test]
    fn nix_search_handles_cr_and_newline_names() {
        let cr = include_str!(
            "../../../tests/fixtures/rtk/nix/search_cr_and_blank_descriptions_stdout.txt"
        );
        let filtered = filter_nix_search_output(cr, 20);
        assert!(filtered.contains("Nix: 3 results (showing 3)"));
        assert!(filtered.contains("packages.x86_64-linux.a-cr (1) - first part second part"));
        assert!(filtered.contains("packages.x86_64-linux.b-ws (1)\n"));
        assert!(filtered.contains("packages.x86_64-linux.c-plain (1) - plain"));
        assert!(!filtered.contains('\r'));

        let newline =
            include_str!("../../../tests/fixtures/rtk/nix/search_newline_and_cr_names_stdout.txt");
        let filtered = filter_nix_search_output(newline, 20);
        assert!(filtered.contains("Nix: 3 results (showing 3)"));
        assert!(filtered.contains("packages.x86_64-linux.a b (1) - newline attr"));
        assert!(filtered.contains("packages.x86_64-linux.c d (1) - cr attr"));
        assert!(filtered.contains("packages.x86_64-linux.zz (1) - after"));
    }

    #[test]
    fn diff_keeps_changed_lines_only() {
        let raw = "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n same\n-old\n+new\n same2\n";
        let filtered = filter_diff_output(raw);
        assert!(filtered.contains("@@ -1,3 +1,3 @@"));
        assert!(filtered.contains("-old"));
        assert!(filtered.contains("+new"));
        assert!(!filtered.contains(" same2"));
    }
}
