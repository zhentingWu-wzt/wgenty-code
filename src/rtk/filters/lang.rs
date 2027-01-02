//! Language/test output filters adapted from Apache-2.0 RTK command modules.
//!
//! Pure string transforms only: no process launch, no file writes, no global
//! configuration, and no tracking side effects.

use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::LazyLock;

const CAP_WARNINGS: usize = 10;
const CAP_ERRORS: usize = 20;

static TSC_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+(TS\d+):\s+(.+)$")
        .expect("valid tsc regex")
});

static TSC_PRETTY_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+):(\d+)\s+-\s+(error|warning)\s+(TS\d+):\s+(.+)$")
        .expect("valid tsc pretty regex")
});
static TSC_GLOBAL_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(error|warning)\s+(TS\d+):\s+(.+)$").expect("valid tsc global regex")
});
static MYPY_DIAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+)(?::\d+)?: (error|warning|note): (.+?)(?:\s+\[(.+)\])?$")
        .expect("valid mypy regex")
});
static PYTEST_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:=+\s*)?\d+ [^,\r\n=]+?(?:, \d+ [^,\r\n=]+?)* in \d+(?:\.\d+)?(?:s| seconds)(?: \((?:\d+ days?, )?\d+:\d{2}:\d{2}\))?(?:\s*=+)?$",
    )
    .expect("valid pytest summary regex")
});
static VITEST_TESTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Tests\s+(?:(\d+)\s+failed\s+\|\s+)?(\d+)\s+passed")
        .expect("valid vitest tests regex")
});
static VITEST_DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Duration\s+([\d.]+)(ms|s)").expect("valid vitest duration regex")
});
static RUFF_SUMMARY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Found (\d+) errors?\.").expect("valid ruff summary regex"));

#[derive(Debug, Deserialize)]
struct PipPackage {
    name: String,
    version: String,
    #[serde(default)]
    latest_version: Option<String>,
}

/// Filter `pip list` JSON output into an alphabetized inventory.
pub(crate) fn filter_pip_list_json(output: &str) -> String {
    let packages: Vec<PipPackage> = match serde_json::from_str(output) {
        Ok(packages) => packages,
        Err(_) => return output.trim().to_string(),
    };
    if packages.is_empty() {
        return "pip list: No packages installed".to_string();
    }
    let mut by_letter: HashMap<char, Vec<&PipPackage>> = HashMap::new();
    for package in &packages {
        let letter = package
            .name
            .chars()
            .next()
            .unwrap_or('?')
            .to_ascii_lowercase();
        by_letter.entry(letter).or_default().push(package);
    }
    let mut letters: Vec<char> = by_letter.keys().copied().collect();
    letters.sort_unstable();
    let mut result = format!("pip list: {} packages\n", packages.len());
    for letter in letters {
        let list = by_letter.get(&letter).expect("letter exists");
        result.push_str(&format!("\n[{}]\n", letter.to_ascii_uppercase()));
        for package in list.iter().take(50) {
            result.push_str(&format!("  {} ({})\n", package.name, package.version));
        }
        if list.len() > 50 {
            result.push_str(&format!("  ... +{} more\n", list.len() - 50));
        }
    }
    result.trim_end().to_string()
}

/// Filter `pip list --outdated` JSON output.
pub(crate) fn filter_pip_outdated_json(output: &str) -> String {
    let packages: Vec<PipPackage> = match serde_json::from_str(output) {
        Ok(packages) => packages,
        Err(_) => return output.trim().to_string(),
    };
    if packages.is_empty() {
        return "pip outdated: All packages up to date".to_string();
    }
    let mut result = format!("pip outdated: {} packages\n", packages.len());
    for (index, package) in packages.iter().take(CAP_WARNINGS).enumerate() {
        let latest = package.latest_version.as_deref().unwrap_or("unknown");
        result.push_str(&format!(
            "{}. {} ({} → {})\n",
            index + 1,
            package.name,
            package.version,
            latest
        ));
    }
    if packages.len() > CAP_WARNINGS {
        result.push_str(&format!(
            "… +{} more packages\n",
            packages.len() - CAP_WARNINGS
        ));
    }
    result.push_str("\n[hint] Run `pip install --upgrade <package>` to update");
    result
}

/// Filter `pip list` text output (`pip list`, `pip freeze` style columns).
pub(crate) fn filter_pip_list_text(output: &str) -> String {
    let mut packages = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Package")
            || trimmed.starts_with("---")
            || trimmed.starts_with('[')
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(name), Some(version)) = (parts.next(), parts.next()) {
            if !name.is_empty() && !version.is_empty() {
                packages.push((name.to_string(), version.to_string()));
            }
        }
    }
    if packages.is_empty() {
        return output.trim().to_string();
    }
    let mut result = format!("pip list: {} packages\n", packages.len());
    for (name, version) in packages.iter().take(80) {
        result.push_str(&format!("  {name} ({version})\n"));
    }
    if packages.len() > 80 {
        result.push_str(&format!("… +{} more packages\n", packages.len() - 80));
    }
    result.trim_end().to_string()
}

/// Filter `ruff format` / `ruff format --check` output.
pub(crate) fn filter_ruff_format_output(output: &str) -> String {
    let lower = output.to_lowercase();
    let mut files = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.to_lowercase().contains("would reformat") {
            if let Some((_, file)) = trimmed.split_once(':') {
                files.push(file.trim().to_string());
            }
        }
    }
    if files.is_empty() && lower.contains("left unchanged") {
        return "Ruff format: All files formatted correctly".to_string();
    }
    if files.is_empty() {
        return output.trim().to_string();
    }
    let mut result = format!("Ruff format: {} files need formatting\n", files.len());
    for (index, file) in files.iter().take(CAP_WARNINGS).enumerate() {
        result.push_str(&format!("{}. {}\n", index + 1, compact_path(file)));
    }
    if files.len() > CAP_WARNINGS {
        result.push_str(&format!("... +{} more files\n", files.len() - CAP_WARNINGS));
    }
    result.push_str("\n[hint] Run `ruff format` to format these files");
    result
}

/// Filter human-readable `ruff check` output (with or without `--output-format json`).
pub(crate) fn filter_ruff_check_output(output: &str) -> String {
    let clean = strip_ansi(output);
    if clean.trim_start().starts_with('[') {
        return filter_ruff_check_json(&clean);
    }
    let mut findings = Vec::new();
    let mut in_findings = false;
    let mut summary: Option<String> = None;
    for line in clean.lines() {
        let trimmed = line.trim();
        if let Some(caps) = RUFF_SUMMARY_RE.captures(trimmed) {
            summary = Some(format!("Ruff: {} issues", &caps[1]));
            continue;
        }
        if looks_like_ruff_diagnostic(trimmed) {
            in_findings = true;
            findings.push(trimmed.to_string());
        } else if in_findings
            && trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
            && trimmed.contains(' ')
        {
            findings.push(trimmed.to_string());
        }
    }
    if findings.is_empty() {
        return summary.unwrap_or_else(|| clean.trim().to_string());
    }
    let mut result = summary.unwrap_or_else(|| format!("Ruff: {} findings", findings.len()));
    for finding in findings.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {}", truncate(finding, 120)));
    }
    if findings.len() > CAP_WARNINGS {
        result.push_str(&format!("\n  … +{} more", findings.len() - CAP_WARNINGS));
    }
    result
}

fn looks_like_ruff_diagnostic(line: &str) -> bool {
    if line.contains("-->") && line.contains(':') {
        return true;
    }
    let mut parts = line.splitn(4, ':');
    let file = parts.next().unwrap_or("");
    let row = parts.next().unwrap_or("");
    let column = parts.next().unwrap_or("");
    !file.is_empty()
        && !row.is_empty()
        && row.chars().all(|c| c.is_ascii_digit())
        && column
            .trim()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
}

fn filter_ruff_check_json(output: &str) -> String {
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(output) else {
        return output.trim().to_string();
    };
    if values.is_empty() {
        return "Ruff: No issues found".to_string();
    }
    let mut by_rule: HashMap<String, usize> = HashMap::new();
    let mut by_file: HashMap<String, usize> = HashMap::new();
    for value in &values {
        let code = value.get("code").and_then(|v| v.as_str()).unwrap_or("?");
        let file = value
            .get("filename")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        *by_rule.entry(code.to_string()).or_insert(0) += 1;
        *by_file.entry(file.to_string()).or_insert(0) += 1;
    }
    let mut result = format!("Ruff: {} issues in {} files", values.len(), by_file.len());
    let mut rules: Vec<_> = by_rule.into_iter().collect();
    rules.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    if !rules.is_empty() {
        result.push_str("\nTop rules:");
        for (rule, count) in rules.iter().take(CAP_WARNINGS) {
            result.push_str(&format!("\n  {rule} ({count}x)"));
        }
    }
    let mut files: Vec<_> = by_file.into_iter().collect();
    files.sort_by_key(|(name, count)| (std::cmp::Reverse(*count), name.clone()));
    if !files.is_empty() {
        result.push_str("\nTop files:");
        for (file, count) in files.iter().take(CAP_WARNINGS) {
            result.push_str(&format!("\n  {} ({} issues)", compact_path(file), count));
        }
    }
    result
}

fn compact_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    if !path.starts_with('/') {
        return path;
    }
    if let Some(position) = path.rfind("/src/") {
        format!("src/{}", &path[position + 5..])
    } else if let Some(position) = path.rfind("/lib/") {
        format!("lib/{}", &path[position + 5..])
    } else if let Some(position) = path.rfind("/tests/") {
        format!("tests/{}", &path[position + 7..])
    } else if let Some(position) = path.rfind('/') {
        path[position + 1..].to_string()
    } else {
        path
    }
}

#[derive(Debug, Deserialize)]
struct VitestJsonOutput {
    #[serde(rename = "numTotalTests", default)]
    num_total_tests: usize,
    #[serde(rename = "numPassedTests", default)]
    num_passed_tests: usize,
    #[serde(rename = "numFailedTests", default)]
    num_failed_tests: usize,
    #[serde(rename = "numPendingTests", default)]
    num_pending_tests: usize,
    #[serde(rename = "testResults", default)]
    test_results: Vec<VitestTestResult>,
}

#[derive(Debug, Deserialize)]
struct VitestTestResult {
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: serde_json::Value,
    #[serde(default)]
    message: serde_json::Value,
    #[serde(rename = "assertionResults", default)]
    assertion_results: Vec<VitestAssertion>,
}

#[derive(Debug, Deserialize)]
struct VitestAssertion {
    #[serde(rename = "fullName", default)]
    full_name: String,
    #[serde(default)]
    status: String,
    #[serde(rename = "failureMessages", default)]
    failure_messages: Vec<String>,
}

/// Filter vitest/jest JSON or human-readable output.
pub(crate) fn filter_vitest_output(output: &str) -> String {
    if let Ok(json) = parse_vitest_json(output) {
        return format_vitest_json(&json);
    }
    let clean = strip_ansi(output);
    if let Some((passed, failed, skipped)) = parse_vitest_text_counts(&clean) {
        let mut result = format!("Tests: {passed} passed, {failed} failed");
        if skipped > 0 {
            result.push_str(&format!(", {skipped} skipped"));
        }
        if let Some((value, unit)) = VITEST_DURATION_RE.captures(&clean).and_then(|caps| {
            let value: f64 = caps.get(1)?.as_str().parse().ok()?;
            let unit = caps.get(2)?.as_str().to_string();
            Some((value, unit))
        }) {
            let millis = if unit == "ms" { value } else { value * 1000.0 };
            result.push_str(&format!("\nTime: {millis:.0}ms"));
        }
        for line in clean.lines() {
            let trimmed = line.trim();
            if trimmed.contains("[x]") || trimmed.starts_with("FAIL ") {
                result.push_str(&format!("\n{}", truncate(trimmed, 120)));
            }
        }
        return result;
    }
    clean.trim().to_string()
}

fn parse_vitest_json(output: &str) -> Result<VitestJsonOutput, serde_json::Error> {
    if let Ok(json) = serde_json::from_str::<VitestJsonOutput>(output) {
        return Ok(json);
    }
    if let (Some(start), Some(end)) = (output.find('{'), output.rfind('}')) {
        if start < end {
            return serde_json::from_str::<VitestJsonOutput>(&output[start..=end]);
        }
    }
    serde_json::from_str::<VitestJsonOutput>(output)
}

fn format_vitest_json(json: &VitestJsonOutput) -> String {
    let mut result = format!(
        "Tests: {} passed, {} failed",
        json.num_passed_tests, json.num_failed_tests
    );
    if json.num_pending_tests > 0 {
        result.push_str(&format!(", {} skipped", json.num_pending_tests));
    }
    if json.num_total_tests > 0 {
        result.push_str(&format!(" ({} total)", json.num_total_tests));
    }
    let mut failures = Vec::new();
    for file in &json.test_results {
        for assertion in &file.assertion_results {
            if assertion.status == "failed" {
                failures.push((
                    assertion.full_name.clone(),
                    assertion.failure_messages.join("\n"),
                ));
            }
        }
        let file_message = file.message.as_str().unwrap_or("");
        if file.assertion_results.is_empty()
            && file.status.as_str() == Some("failed")
            && !file_message.trim().is_empty()
        {
            failures.push((file.name.clone(), file_message.to_string()));
        }
    }
    for (name, message) in failures.iter().take(5) {
        result.push_str(&format!("\n{name}"));
        for line in message.lines().take(4) {
            result.push_str(&format!("\n  {}", truncate(line.trim(), 120)));
        }
    }
    if failures.len() > 5 {
        result.push_str(&format!("\n… +{} more failures", failures.len() - 5));
    }
    result
}

fn parse_vitest_text_counts(output: &str) -> Option<(usize, usize, usize)> {
    let caps = VITEST_TESTS_RE.captures(output)?;
    let failed = caps
        .get(1)
        .and_then(|value| value.as_str().parse().ok())
        .unwrap_or(0);
    let passed = caps.get(2)?.as_str().parse().ok()?;
    let skipped = Regex::new(r"(\d+)\s+skipped")
        .ok()
        .and_then(|regex| regex.captures(output))
        .and_then(|caps| caps.get(1)?.as_str().parse().ok())
        .unwrap_or(0);
    Some((passed, failed, skipped))
}

/// Filter `pnpm install` output.
pub(crate) fn filter_pnpm_install_output(output: &str) -> String {
    let mut result = Vec::new();
    let mut saw_progress = false;
    for line in output.lines() {
        if line.contains("Progress") || line.contains('│') || line.contains('%') {
            saw_progress = true;
            continue;
        }
        if saw_progress && line.trim().is_empty() {
            continue;
        }
        if line.contains("ERR")
            || line.contains("error")
            || line.contains("ERROR")
            || line.contains("packages in")
            || line.contains("dependencies")
            || line.starts_with('+')
            || line.starts_with('-')
        {
            result.push(line.trim().to_string());
        }
    }
    if result.is_empty() {
        "ok".to_string()
    } else {
        result.join("\n")
    }
}

/// Filter the stdout of a failed `pnpm install`.
///
/// Unlike [`filter_pnpm_install_output`] (which keeps a few summary lines of a
/// green install), this drops only what is known to be noise — progress lines,
/// the `+++`/`---` bar, and pnpm's update notifier — and keeps every other
/// line: failure reasons arrive in shapes no keyword list covers (`%2F` in a
/// scoped 404, `ELIFECYCLE`, a lockfile mismatch, a script's own output,
/// `│`-prefixed peer-dependency trees and build logs).
pub(crate) fn filter_pnpm_failure_output(output: &str) -> String {
    let mut result: Vec<&str> = Vec::new();
    let mut frame: Option<Vec<&str>> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rows) = frame.as_mut() {
            rows.push(line);
            if trimmed.starts_with('╰') {
                let rows = frame.take().unwrap_or_default();
                if !rows.iter().any(|row| row.contains("Update available")) {
                    rows.into_iter()
                        .for_each(|row| keep_pnpm_line(&mut result, row));
                }
            }
            continue;
        }
        if trimmed.starts_with('╭') {
            frame = Some(vec![line]);
            continue;
        }
        let is_progress = trimmed.starts_with("Progress:") || trimmed.contains("| Progress:");
        let is_bar = !trimmed.is_empty() && trimmed.chars().all(|c| c == '+' || c == '-');
        if is_progress || is_bar {
            continue;
        }
        keep_pnpm_line(&mut result, line);
    }
    // A frame that never closed is not a notifier we recognise: keep it.
    frame
        .into_iter()
        .flatten()
        .for_each(|row| keep_pnpm_line(&mut result, row));
    while result.last().is_some_and(|l| l.trim().is_empty()) {
        result.pop();
    }
    result.join("\n")
}

fn keep_pnpm_line<'a>(result: &mut Vec<&'a str>, line: &'a str) {
    if line.trim().is_empty() && result.last().is_none_or(|l| l.trim().is_empty()) {
        return;
    }
    result.push(line);
}

fn strip_ansi(input: &str) -> String {
    crate::rtk::filters::git::strip_ansi(input)
}

/// A pnpm dependency tree node (list JSON and nested dependencies).
#[derive(Debug, Deserialize)]
struct PnpmListNode {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    dependencies: HashMap<String, PnpmListNode>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: HashMap<String, PnpmListNode>,
}

#[derive(Debug, Deserialize)]
struct PnpmListPackage {
    #[serde(flatten)]
    package: PnpmListNode,
}

fn collect_pnpm_deps(
    name: &str,
    node: &PnpmListNode,
    is_dev: bool,
    deps: &mut Vec<(String, String, bool)>,
    seen: &mut std::collections::HashSet<String>,
) {
    if let Some(version) = &node.version {
        let key = format!("{name}@{version}");
        if seen.insert(key) {
            deps.push((name.to_string(), version.clone(), is_dev));
        }
    }
    for (dep, node) in &node.dependencies {
        collect_pnpm_deps(dep, node, is_dev, deps, seen);
    }
    for (dep, node) in &node.dev_dependencies {
        collect_pnpm_deps(dep, node, true, deps, seen);
    }
}

fn format_pnpm_dependencies(mut deps: Vec<(String, String, bool)>) -> String {
    if deps.is_empty() {
        return "pnpm: 0 packages".to_string();
    }
    deps.sort_by(|a, b| a.0.cmp(&b.0));
    let prod = deps.iter().filter(|d| !d.2).count();
    let dev = deps.iter().filter(|d| d.2).count();
    let mut result = format!("{} packages ({prod} prod / {dev} dev)", deps.len());
    for (name, version, is_dev) in deps.iter().take(30) {
        let scope = if *is_dev { "dev" } else { "prod" };
        result.push_str(&format!("\n  {name} {version} ({scope})"));
    }
    if deps.len() > 30 {
        result.push_str(&format!("\n  … +{} more", deps.len() - 30));
    }
    result
}

/// Filter `pnpm list`/`pnpm outdated` JSON output.
pub(crate) fn filter_pnpm_list_json(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return "pnpm: no packages".to_string();
    }
    if let Ok(packages) = serde_json::from_str::<Vec<PnpmListPackage>>(trimmed) {
        let mut deps = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for pkg in &packages {
            for (dep, node) in &pkg.package.dependencies {
                collect_pnpm_deps(dep, node, false, &mut deps, &mut seen);
            }
            for (dep, node) in &pkg.package.dev_dependencies {
                collect_pnpm_deps(dep, node, true, &mut deps, &mut seen);
            }
        }
        return format_pnpm_dependencies(deps);
    }
    if let Ok(map) = serde_json::from_str::<HashMap<String, serde_json::Value>>(trimmed) {
        let mut deps = Vec::new();
        for (name, value) in &map {
            let current = value["current"].as_str().unwrap_or("?");
            let latest = value["latest"].as_str().unwrap_or("?");
            let version = if current == latest {
                current.to_string()
            } else {
                format!("{current} → {latest}")
            };
            let is_dev = value["dependencyType"].as_str() == Some("devDependencies");
            deps.push((name.clone(), version, is_dev));
        }
        return format_pnpm_dependencies(deps);
    }
    output.trim().to_string()
}

fn truncate(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Filter `npm` / `npx` output: remove lifecycle banners, warnings, and progress.
pub(crate) fn filter_npm_output(output: &str) -> String {
    let mut result = Vec::new();
    for line in strip_ansi(output).lines() {
        if line.starts_with('>') && line.contains('@') {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("npm WARN") || trimmed.starts_with("npm notice") {
            continue;
        }
        if line.contains('⸩') || line.contains('⸨') || (line.contains("...") && line.len() < 10)
        {
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        result.push(line.to_string());
    }
    if result.is_empty() {
        "ok".to_string()
    } else {
        result.join("\n")
    }
}

struct TsError {
    file: Option<String>,
    line: Option<usize>,
    code: String,
    message: String,
    context_lines: Vec<String>,
}

fn parse_tsc_diagnostic(line: &str) -> Option<(Option<&str>, Option<&str>, &str, &str)> {
    if let Some(caps) = TSC_ERROR.captures(line) {
        return Some((
            caps.get(1).map(|value| value.as_str()),
            caps.get(2).map(|value| value.as_str()),
            caps.get(5)?.as_str(),
            caps.get(6)?.as_str(),
        ));
    }
    if let Some(caps) = TSC_PRETTY_ERROR.captures(line) {
        return Some((
            caps.get(1).map(|value| value.as_str()),
            caps.get(2).map(|value| value.as_str()),
            caps.get(5)?.as_str(),
            caps.get(6)?.as_str(),
        ));
    }
    let caps = TSC_GLOBAL_ERROR.captures(line)?;
    Some((None, None, caps.get(2)?.as_str(), caps.get(3)?.as_str()))
}

/// Filter `tsc` diagnostics, grouped by file and error code.
pub(crate) fn filter_tsc_output(output: &str) -> String {
    let clean_output = strip_ansi(output);
    let lines: Vec<&str> = clean_output.lines().collect();
    let mut errors: Vec<TsError> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some((file, line_no, code, message)) = parse_tsc_diagnostic(line) {
            let mut error = TsError {
                file: file.map(str::to_string),
                line: line_no.and_then(|value| value.parse().ok()),
                code: code.to_string(),
                message: message.to_string(),
                context_lines: Vec::new(),
            };
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                if !next.is_empty()
                    && (next.starts_with("  ") || next.starts_with('\t'))
                    && parse_tsc_diagnostic(next).is_none()
                {
                    error.context_lines.push(next.trim().to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            errors.push(error);
        } else {
            i += 1;
        }
    }

    if errors.is_empty() {
        if clean_output.contains("Found 0 errors") {
            return "TypeScript: No errors found".to_string();
        }
        return "TypeScript compilation completed".to_string();
    }

    let global_errors: Vec<&TsError> = errors.iter().filter(|err| err.file.is_none()).collect();
    let mut by_file: HashMap<String, Vec<&TsError>> = HashMap::new();
    for err in &errors {
        if let Some(file) = &err.file {
            by_file.entry(file.clone()).or_default().push(err);
        }
    }
    let mut by_code: HashMap<String, usize> = HashMap::new();
    for err in &errors {
        *by_code.entry(err.code.clone()).or_insert(0) += 1;
    }

    let mut result = if by_file.is_empty() {
        format!("TypeScript: {} errors\n", errors.len())
    } else {
        format!(
            "TypeScript: {} errors in {} files\n",
            errors.len(),
            by_file.len()
        )
    };
    let mut code_counts: Vec<_> = by_code.iter().collect();
    code_counts.sort_by(|a, b| b.1.cmp(a.1));
    if code_counts.len() > 1 {
        let codes: Vec<String> = code_counts
            .iter()
            .take(5)
            .map(|(code, count)| format!("{code} ({count}x)"))
            .collect();
        result.push_str(&format!("Top codes: {}\n\n", codes.join(", ")));
    }
    if !global_errors.is_empty() {
        result.push_str(&format!("global ({} errors)\n", global_errors.len()));
        for error in global_errors {
            result.push_str(&format!(
                "  {} {}\n",
                error.code,
                truncate(&error.message, 120)
            ));
        }
        result.push('\n');
    }
    let mut files_sorted: Vec<_> = by_file.iter().collect();
    files_sorted.sort_by_key(|entry| std::cmp::Reverse(entry.1.len()));
    for (file, file_errors) in files_sorted {
        result.push_str(&format!("{file} ({} errors)\n", file_errors.len()));
        for error in file_errors {
            result.push_str(&format!(
                "  L{}: {} {}\n",
                error.line.unwrap_or(0),
                error.code,
                truncate(&error.message, 120)
            ));
            for context in &error.context_lines {
                result.push_str(&format!("    {}\n", truncate(context, 120)));
            }
        }
        result.push('\n');
    }
    result.trim().to_string()
}

#[derive(Default)]
struct PytestCounts {
    passed: usize,
    failed: usize,
    skipped: usize,
    xfailed: usize,
    xpassed: usize,
    errors: usize,
    duration: Option<String>,
}

fn parse_pytest_summary(summary: &str) -> PytestCounts {
    let mut counts = PytestCounts {
        duration: parse_pytest_duration(summary),
        ..PytestCounts::default()
    };
    for part in summary.split(',') {
        let words: Vec<&str> = part.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            if i == 0 {
                continue;
            }
            let Ok(n) = words[i - 1].parse::<usize>() else {
                continue;
            };
            if word.contains("xpassed") {
                counts.xpassed = n;
            } else if word.contains("xfailed") {
                counts.xfailed = n;
            } else if word.contains("passed") {
                counts.passed = n;
            } else if word.contains("failed") {
                counts.failed = n;
            } else if word.contains("skipped") {
                counts.skipped = n;
            } else if word.starts_with("error") {
                counts.errors = n;
            }
        }
    }
    counts
}

fn parse_pytest_duration(summary: &str) -> Option<String> {
    let unwrapped = summary.trim().trim_matches('=').trim();
    let (_, duration_tail) = unwrapped.rsplit_once(" in ")?;
    let mut words = duration_tail.split_whitespace();
    let duration = words.next()?;
    let seconds = if let Some(seconds) = duration.strip_suffix('s') {
        seconds
    } else if words.next() == Some("seconds") {
        duration
    } else {
        return None;
    };
    seconds.parse::<f64>().ok()?;
    Some(format!("{seconds}s"))
}

/// Filter `pytest` output to the compact summary plus bounded failure details.
pub(crate) fn filter_pytest_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut in_failures = false;
    let mut in_summary = false;
    let mut summary_line = String::new();
    let mut failures: Vec<String> = Vec::new();
    let mut current_failure: Vec<String> = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("===") && trimmed.contains("test session starts") {
            in_failures = false;
            in_summary = false;
            continue;
        }
        if trimmed.starts_with("===")
            && (trimmed.contains("FAILURES") || trimmed.contains("ERRORS"))
        {
            in_failures = true;
            in_summary = false;
            if !current_failure.is_empty() {
                failures.push(current_failure.join("\n"));
                current_failure.clear();
            }
            continue;
        }
        if trimmed.starts_with("===") && trimmed.contains("short test summary") {
            in_summary = true;
            in_failures = false;
            if !current_failure.is_empty() {
                failures.push(current_failure.join("\n"));
                current_failure.clear();
            }
            continue;
        }
        if PYTEST_SUMMARY_RE.is_match(trimmed) {
            summary_line = trimmed.to_string();
            continue;
        }
        if in_summary {
            if trimmed.starts_with("FAILED") || trimmed.starts_with("ERROR") {
                failures.push(trimmed.to_string());
            }
            continue;
        }
        if in_failures {
            if trimmed.starts_with("===") && trimmed.trim_matches('=').trim() == "warnings summary"
            {
                if !current_failure.is_empty() {
                    failures.push(current_failure.join("\n"));
                    current_failure.clear();
                }
                in_failures = false;
                continue;
            }
            if is_pytest_block_header(trimmed) {
                if !current_failure.is_empty() {
                    failures.push(current_failure.join("\n"));
                    current_failure.clear();
                }
                current_failure.push(trimmed.to_string());
            } else if !trimmed.is_empty() && !trimmed.starts_with("===") {
                current_failure.push(line.trim_end().to_string());
            }
        }
    }
    if !current_failure.is_empty() {
        failures.push(current_failure.join("\n"));
    }

    let counts = parse_pytest_summary(&summary_line);
    if counts.passed == 0
        && counts.failed == 0
        && counts.skipped == 0
        && counts.xfailed == 0
        && counts.xpassed == 0
        && counts.errors == 0
    {
        return "Pytest: No tests collected".to_string();
    }
    let mut summary = format!("Pytest: {} passed", counts.passed);
    if counts.failed > 0 {
        summary.push_str(&format!(", {} failed", counts.failed));
    }
    if counts.skipped > 0 {
        summary.push_str(&format!(", {} skipped", counts.skipped));
    }
    if counts.xfailed > 0 {
        summary.push_str(&format!(", {} xfailed", counts.xfailed));
    }
    if counts.xpassed > 0 {
        summary.push_str(&format!(", {} xpassed", counts.xpassed));
    }
    if counts.errors > 0 {
        summary.push_str(&format!(", {} errors", counts.errors));
    }
    if let Some(duration) = counts.duration {
        summary.push_str(&format!(" in {duration}"));
    }
    if counts.failed == 0 && counts.errors == 0 {
        return summary;
    }
    if failures.is_empty() {
        return summary;
    }

    const MAX_PYTEST_FAILURES: usize = CAP_WARNINGS;
    const MAX_TRACEBACK_LINES: usize = 3;
    const MAX_ERROR_LINES: usize = 4;

    let mut result = summary;
    result.push_str("\nFailures:\n");
    for (i, failure) in failures.iter().take(MAX_PYTEST_FAILURES).enumerate() {
        let lines: Vec<&str> = failure.lines().collect();

        // A header line identifies the test/collection step; a short-summary
        // line carries the failure name and its message on one line.
        if let Some(first_line) = lines.first() {
            if is_pytest_block_header(first_line) {
                let test_name = first_line.trim_matches('_').trim();
                match test_name.strip_prefix("ERROR ") {
                    Some(what) => result.push_str(&format!("{}. [ERROR] {}\n", i + 1, what)),
                    None => result.push_str(&format!("{}. [FAIL] {}\n", i + 1, test_name)),
                }
            } else if first_line.starts_with("FAILED") || first_line.starts_with("ERROR") {
                let parts: Vec<&str> = first_line.split(" - ").collect();
                if let Some(test_path) = parts.first() {
                    let (label, test_name) = match test_path.strip_prefix("ERROR ") {
                        Some(name) => ("ERROR", name),
                        None => ("FAIL", test_path.trim_start_matches("FAILED ")),
                    };
                    result.push_str(&format!("{}. [{label}] {}\n", i + 1, test_name));
                }
                if parts.len() > 1 {
                    result.push_str(&format!("     {}\n", truncate(parts[1], 100)));
                }
                continue;
            }
        }

        // Show the failing frame and error lines, bounded, without dropping
        // the collection-stage diagnostic (ImportError/SyntaxError).
        let (body, collecting) = match lines.first() {
            Some(first_line) if is_pytest_block_header(first_line) => {
                (&lines[1..], first_line.contains(" ERROR collecting "))
            }
            _ => (&lines[..], false),
        };
        let traceback_end = body
            .iter()
            .position(|line| is_pytest_captured_section(line))
            .unwrap_or(body.len());
        let traceback = &body[..traceback_end];
        let frame = |line: &&str| !is_pytest_error_line(line) && pytest_frame_file(line).is_some();
        let location = traceback.iter().rposition(frame);
        let location_file = location.and_then(|at| pytest_frame_file(traceback[at]));
        let anchor = traceback
            .iter()
            .position(frame)
            .filter(|&at| !collecting && pytest_frame_file(traceback[at]) != location_file);
        let error_total = traceback
            .iter()
            .filter(|line| is_pytest_error_line(line))
            .count();
        let error_shown = error_total.min(MAX_ERROR_LINES);
        let error_head = error_shown / 2;
        let error_tail_start = error_total - (error_shown - error_head);
        let mut context_left = MAX_TRACEBACK_LINES.saturating_sub(
            error_shown + usize::from(location.is_some()) + usize::from(anchor.is_some()),
        );
        let mut error_index = 0usize;
        for (index, line) in body.iter().enumerate() {
            let show = if index < traceback_end && is_pytest_error_line(line) {
                error_index += 1;
                if error_index == error_head + 1 && error_tail_start > error_head {
                    let hidden = error_tail_start - error_head;
                    let noun = if hidden == 1 { "line" } else { "lines" };
                    result.push_str(&format!("     … +{hidden} more E {noun}\n"));
                }
                error_index <= error_head || error_index > error_tail_start
            } else if Some(index) == location || Some(index) == anchor {
                true
            } else {
                let trimmed = line.trim();
                let lower = line.to_lowercase();
                let is_relevant = trimmed.starts_with('>')
                    || trimmed.starts_with('E')
                    || lower.contains("assert")
                    || lower.contains("error")
                    || line.contains(".py:");
                let fits = is_relevant && context_left > 0;
                if fits {
                    context_left -= 1;
                }
                fits
            };
            if show {
                result.push_str(&format!("     {}\n", truncate(line.trim(), 100)));
            }
        }
        if i + 1 < failures.len().min(MAX_PYTEST_FAILURES) {
            result.push('\n');
        }
    }
    if failures.len() > MAX_PYTEST_FAILURES {
        result.push_str(&format!(
            "\n… +{} more failures",
            failures.len() - MAX_PYTEST_FAILURES
        ));
    }
    result.trim_end().to_string()
}

fn is_pytest_error_line(line: &str) -> bool {
    line.strip_prefix("E ")
        .is_some_and(|rest| !rest.trim_start().starts_with("= "))
}

fn pytest_frame_file(line: &str) -> Option<&str> {
    if line.starts_with(|c: char| c.is_whitespace() || c == '>') {
        return None;
    }
    line.match_indices(".py:")
        .find(|(at, _)| line[at + 4..].starts_with(|c: char| c.is_ascii_digit()))
        .map(|(at, _)| &line[..at + 3])
        .filter(|file| !file.contains(" = "))
}

fn is_pytest_captured_section(line: &str) -> bool {
    line.starts_with("---") && line.contains(" Captured ")
}

fn is_pytest_block_header(line: &str) -> bool {
    line.trim_start_matches('_')
        .strip_prefix(' ')
        .and_then(|rest| rest.trim_end_matches('_').strip_suffix(' '))
        .is_some_and(|title| title.chars().any(|c| c != '_' && !c.is_whitespace()))
}

struct MypyError {
    file: String,
    line: usize,
    code: String,
    message: String,
    context_lines: Vec<String>,
}

/// Filter `mypy` output by grouping diagnostics by file.
pub(crate) fn filter_mypy_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean.lines().collect();
    let mut errors: Vec<MypyError> = Vec::new();
    let mut fileless = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("Found ") && line.contains(" error") || line.starts_with("Success:") {
            i += 1;
            continue;
        }
        if let Some(caps) = MYPY_DIAG.captures(line) {
            let severity = caps[3].to_string();
            let file = caps[1].to_string();
            let line_num: usize = caps[2].parse().unwrap_or(0);
            let message = caps[4].to_string();
            let code = caps
                .get(5)
                .map(|value| value.as_str().to_string())
                .unwrap_or_default();
            if severity == "note" {
                if let Some(last) = errors.last_mut() {
                    if last.file == file {
                        last.context_lines.push(message);
                        i += 1;
                        continue;
                    }
                }
                fileless.push(line.to_string());
                i += 1;
                continue;
            }
            let mut error = MypyError {
                file,
                line: line_num,
                code,
                message,
                context_lines: Vec::new(),
            };
            i += 1;
            while i < lines.len() {
                if let Some(next) = MYPY_DIAG.captures(lines[i]) {
                    if &next[3] == "note" && next[1] == error.file {
                        error.context_lines.push(next[4].to_string());
                        i += 1;
                        continue;
                    }
                }
                break;
            }
            errors.push(error);
        } else if line.contains("error:") && !line.trim().is_empty() {
            fileless.push(line.to_string());
            i += 1;
        } else {
            i += 1;
        }
    }

    if errors.is_empty() && fileless.is_empty() {
        return "mypy: No issues found".to_string();
    }
    let mut by_file: HashMap<String, Vec<&MypyError>> = HashMap::new();
    for error in &errors {
        by_file.entry(error.file.clone()).or_default().push(error);
    }
    let mut result = String::new();
    for line in &fileless {
        result.push_str(line);
        result.push('\n');
    }
    if !fileless.is_empty() && !errors.is_empty() {
        result.push('\n');
    }
    if !errors.is_empty() {
        result.push_str(&format!(
            "mypy: {} errors in {} files\n",
            errors.len(),
            by_file.len()
        ));
        let mut files: Vec<_> = by_file.iter().collect();
        files.sort_by_key(|entry| std::cmp::Reverse(entry.1.len()));
        for (file, file_errors) in files {
            result.push_str(&format!("  {file}\n"));
            for error in file_errors {
                result.push_str(&format!(
                    "    L{} {} {}\n",
                    error.line,
                    error.code,
                    truncate(&error.message, 100)
                ));
            }
        }
    }
    result.trim().to_string()
}

/// Filter `prettier --check` output.
pub(crate) fn filter_prettier_output(output: &str) -> String {
    if output.trim().is_empty() {
        return "Error: prettier produced no output".to_string();
    }
    let mut files = Vec::new();
    let mut files_checked = 0usize;
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with("Checking")
            && !trimmed.starts_with("All matched")
            && !trimmed.starts_with("Code style")
            && !trimmed.contains("[warn]")
            && !trimmed.contains("[error]")
            && (trimmed.ends_with(".ts")
                || trimmed.ends_with(".tsx")
                || trimmed.ends_with(".js")
                || trimmed.ends_with(".jsx")
                || trimmed.ends_with(".json")
                || trimmed.ends_with(".md")
                || trimmed.ends_with(".css")
                || trimmed.ends_with(".scss"))
        {
            files.push(trimmed.to_string());
        }
        if trimmed.contains("All matched files use Prettier") {
            if let Some(count) = trimmed
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
            {
                files_checked = count;
            }
        }
    }
    if files.is_empty() && output.contains("All matched files use Prettier") {
        return "Prettier: All files formatted correctly".to_string();
    }
    if files.is_empty() && (output.contains("modified") || output.contains("formatted")) {
        let count = output
            .lines()
            .filter(|line| line.contains("modified") || line.contains("formatted"))
            .count();
        return format!("Prettier: {count} files formatted");
    }
    if files.is_empty() {
        return output.trim().to_string();
    }
    let is_write_mode = output.contains("(modified)") || output.contains("(formatted)");
    let mut result = if is_write_mode {
        format!("Prettier: {} files formatted\n", files.len())
    } else {
        format!("Prettier: {} files need formatting\n", files.len())
    };
    for (index, file) in files.iter().take(CAP_WARNINGS).enumerate() {
        result.push_str(&format!("{}. {}\n", index + 1, file));
    }
    if files.len() > CAP_WARNINGS {
        result.push_str(&format!("... +{} more files\n", files.len() - CAP_WARNINGS));
    }
    if files_checked > 0 {
        result.push_str(&format!("\n{} files already formatted\n", files_checked));
    }
    result.trim_end().to_string()
}

#[derive(Debug, Deserialize)]
struct GoTestEvent {
    #[serde(rename = "Action")]
    action: String,
    #[serde(rename = "Package")]
    package: Option<String>,
    #[serde(rename = "Test")]
    test: Option<String>,
    #[serde(rename = "Output")]
    output: Option<String>,
    #[serde(rename = "ImportPath")]
    import_path: Option<String>,
    #[serde(rename = "FailedBuild")]
    failed_build: Option<String>,
}

#[derive(Debug, Default)]
struct PackageResult {
    pass: usize,
    fail: usize,
    skip: usize,
    build_failed: bool,
    build_errors: Vec<String>,
    failed_tests: Vec<(String, Vec<String>)>,
    package_failed: bool,
    package_fail_output: Vec<String>,
}

/// Filter `go test` output. Accepts NDJSON (`go test -json`) or plain text.
pub(crate) fn filter_go_test_output(output: &str) -> String {
    if output
        .lines()
        .any(|line| line.trim_start().starts_with('{'))
    {
        filter_go_test_json(output)
    } else {
        filter_go_test_plain(output)
    }
}

fn filter_go_test_json(output: &str) -> String {
    let mut packages: HashMap<String, PackageResult> = HashMap::new();
    let mut test_output: HashMap<(String, String), Vec<String>> = HashMap::new();
    let mut build_output: HashMap<String, Vec<String>> = HashMap::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<GoTestEvent>(trimmed) else {
            continue;
        };
        match event.action.as_str() {
            "build-output" => {
                if let (Some(path), Some(text)) = (&event.import_path, &event.output) {
                    let text = text.trim_end().to_string();
                    if !text.is_empty() {
                        build_output.entry(path.clone()).or_default().push(text);
                    }
                }
                continue;
            }
            "build-fail" => continue,
            _ => {}
        }
        let package = event
            .package
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let result = packages.entry(package.clone()).or_default();
        match event.action.as_str() {
            "pass" if event.test.is_some() => result.pass += 1,
            "fail" => {
                if let Some(test) = &event.test {
                    result.fail += 1;
                    let outputs = test_output
                        .remove(&(package.clone(), test.clone()))
                        .unwrap_or_default();
                    result.failed_tests.push((test.clone(), outputs));
                } else if let Some(path) = &event.failed_build {
                    result.build_failed = true;
                    if let Some(errors) = build_output.remove(path) {
                        result.build_errors = errors;
                    }
                } else {
                    result.package_failed = true;
                }
            }
            "skip" if event.test.is_some() => result.skip += 1,
            "output" => {
                if let Some(text) = &event.output {
                    if let Some(test) = &event.test {
                        test_output
                            .entry((package.clone(), test.clone()))
                            .or_default()
                            .push(text.trim_end().to_string());
                    } else {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            result.package_fail_output.push(trimmed.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let total_packages = packages.len();
    let total_pass: usize = packages.values().map(|p| p.pass).sum();
    let total_fail: usize = packages.values().map(|p| p.fail).sum();
    let total_skip: usize = packages.values().map(|p| p.skip).sum();
    let total_build_fail = packages.values().filter(|p| p.build_failed).count();
    let total_pkg_fail = packages
        .values()
        .filter(|p| p.package_failed && p.fail == 0 && !p.build_failed)
        .count();
    let has_failures = total_fail > 0 || total_build_fail > 0 || total_pkg_fail > 0;
    if !has_failures && total_pass == 0 {
        return "Go test: No tests found".to_string();
    }
    if !has_failures {
        return format!("Go test: {total_pass} passed in {total_packages} packages");
    }
    let mut result = format!(
        "Go test: {total_pass} passed, {} failed",
        total_fail + total_build_fail + total_pkg_fail
    );
    if total_skip > 0 {
        result.push_str(&format!(", {total_skip} skipped"));
    }
    result.push_str(&format!(" in {total_packages} packages\n"));

    for (package, pkg) in &packages {
        if pkg.package_failed && pkg.fail == 0 && !pkg.build_failed {
            result.push_str(&format!("\n{} [FAIL]\n", compact_package_name(package)));
            for line in &pkg.package_fail_output {
                result.push_str(&format!("  {}\n", truncate(line.trim(), 120)));
            }
        }
    }
    for (package, pkg) in &packages {
        if pkg.build_failed {
            result.push_str(&format!(
                "\n{} [build failed]\n",
                compact_package_name(package)
            ));
            for line in &pkg.build_errors {
                let trimmed = line.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('#') {
                    result.push_str(&format!("  {}\n", truncate(trimmed, 120)));
                }
            }
        }
    }
    for (package, pkg) in &packages {
        if pkg.fail == 0 {
            continue;
        }
        result.push_str(&format!(
            "\n{} ({} passed, {} failed)\n",
            compact_package_name(package),
            pkg.pass,
            pkg.fail
        ));
        for (test, outputs) in &pkg.failed_tests {
            result.push_str(&format!("  [FAIL] {test}\n"));
            for line in select_go_test_failure_lines(outputs) {
                result.push_str(&format!("     {}\n", truncate(&line, 100)));
            }
        }
    }
    result.trim().to_string()
}

fn filter_go_test_plain(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut failures = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("--- FAIL:") || trimmed.starts_with("FAIL\t") {
            failed += 1;
            if trimmed.contains(".go:") || trimmed.contains("_test.go") {
                failures.push(trimmed.to_string());
            }
        } else if trimmed.starts_with("--- PASS:") {
            passed += 1;
        } else if trimmed.starts_with("--- SKIP:") {
            skipped += 1;
        } else if trimmed.contains("Error:") || trimmed.contains("expected") {
            failures.push(trimmed.to_string());
        }
    }
    if passed == 0 && failed == 0 && skipped == 0 {
        return clean.trim().to_string();
    }
    let mut result = format!("Go test: {passed} passed");
    if failed > 0 {
        result.push_str(&format!(", {failed} failed"));
    }
    if skipped > 0 {
        result.push_str(&format!(", {skipped} skipped"));
    }
    if !failures.is_empty() {
        result.push('\n');
        for line in failures.iter().take(CAP_ERRORS) {
            result.push_str(&format!("  {}\n", truncate(line, 120)));
        }
    }
    result.trim_end().to_string()
}

fn compact_package_name(package: &str) -> String {
    package.rsplit('/').next().unwrap_or(package).to_string()
}

fn is_go_test_location_line(line: &str) -> bool {
    line.split_once(".go:")
        .map(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(false)
}

fn is_go_test_failure_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    lower.starts_with("panic:")
        || lower.starts_with("error:")
        || lower.contains(" error:")
        || lower.contains("expected")
        || lower.contains("got")
        || lower.contains("want")
        || lower.contains("assert")
        || lower.contains("mismatch")
        || lower.contains("unexpected")
        || lower.contains("fatal")
}

fn select_go_test_failure_lines(outputs: &[String]) -> Vec<String> {
    let mut relevant = Vec::new();
    let mut keep_next = false;
    for line in outputs {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("=== RUN")
            || trimmed.starts_with("--- FAIL")
            || trimmed.starts_with("--- PASS")
        {
            keep_next = false;
            continue;
        }
        let location = is_go_test_location_line(trimmed);
        if location || is_go_test_failure_line(trimmed) || keep_next {
            relevant.push(trimmed.to_string());
            keep_next = location;
        } else {
            keep_next = false;
        }
        if relevant.len() >= 5 {
            break;
        }
    }
    if relevant.is_empty() {
        if let Some(line) = outputs.iter().map(|line| line.trim()).find(|line| {
            !line.is_empty()
                && !line.starts_with("=== RUN")
                && !line.starts_with("--- FAIL")
                && !line.starts_with("--- PASS")
        }) {
            relevant.push(line.to_string());
        }
    }
    relevant
}

fn is_go_build_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    if lower.starts_with("go: downloading ")
        || lower.starts_with("go: finding ")
        || lower.starts_with("go: extracting ")
        || trimmed.starts_with('#')
    {
        return false;
    }
    let config_location = !lower.starts_with("go: ")
        && (lower.contains("go.mod:") || lower.contains("go.work:") || lower.contains("go.sum:"));
    if trimmed.contains(".go:") || config_location {
        return true;
    }
    let prefixes = [
        "undefined: ",
        "cannot use ",
        "cannot find package ",
        "no required module provides package ",
        "missing go.sum entry for module providing package ",
        "found packages ",
        "go: go.mod file not found in current directory or any parent directory",
        "go: cannot load module ",
        "go: build failed",
        "go: error ",
        "error: ",
        "pattern ",
        "go: updates to go.mod needed",
        "go: inconsistent vendoring",
        "no go files in ",
    ];
    prefixes.iter().any(|prefix| lower.starts_with(prefix))
        || lower.contains("import cycle not allowed")
        || lower.contains("build constraints exclude all go files")
        || lower.contains("function main is undeclared in the main package")
}

/// Filter `go build` output.
pub(crate) fn filter_go_build_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut errors = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if is_go_build_error_line(trimmed) {
            errors.push(trimmed.to_string());
        }
    }
    if errors.is_empty() {
        if clean.trim().is_empty() {
            return "Go build: Success".to_string();
        }
        return clean.trim().to_string();
    }
    let mut result = format!("Go build: {} errors\n", errors.len());
    for (index, error) in errors.iter().take(CAP_ERRORS).enumerate() {
        result.push_str(&format!("{}. {}\n", index + 1, truncate(error, 120)));
    }
    if errors.len() > CAP_ERRORS {
        result.push_str(&format!(
            "\n... +{} more errors\n",
            errors.len() - CAP_ERRORS
        ));
    }
    result.trim_end().to_string()
}

/// Filter `go vet` output.
pub(crate) fn filter_go_vet_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut issues = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed.contains(".go:") {
            issues.push(trimmed.to_string());
        }
    }
    if issues.is_empty() {
        return "Go vet: No issues found".to_string();
    }
    let mut result = format!("Go vet: {} issues\n", issues.len());
    for (index, issue) in issues.iter().take(CAP_ERRORS).enumerate() {
        result.push_str(&format!("{}. {}\n", index + 1, truncate(issue, 120)));
    }
    if issues.len() > CAP_ERRORS {
        result.push_str(&format!(
            "\n... +{} more issues\n",
            issues.len() - CAP_ERRORS
        ));
    }
    result.trim_end().to_string()
}

/// Filter `deno test` / `deno check` output.
pub(crate) fn filter_deno_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut failures = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("ok |") && trimmed.contains("passed") {
            passed += 1;
        } else if trimmed.starts_with("FAILED |") {
            failed += 1;
        } else if trimmed.starts_with("error:") || trimmed.contains("AssertionError") {
            failures.push(trimmed.to_string());
        }
    }
    if passed == 0 && failed == 0 && failures.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = format!("Deno: {passed} passed");
    if failed > 0 {
        result.push_str(&format!(", {failed} failed"));
    }
    for line in failures.iter().take(CAP_ERRORS) {
        result.push_str(&format!("\n  {}", truncate(line, 120)));
    }
    result
}

/// Filter `next build` output.
pub(crate) fn filter_next_build_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut route_lines = Vec::new();
    let mut summary = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("├")
            || trimmed.starts_with("└")
            || trimmed.starts_with("┌")
            || trimmed.starts_with("│")
            || trimmed.starts_with("First Load JS")
        {
            route_lines.push(trimmed.to_string());
        } else if trimmed.contains("Compiled successfully")
            || trimmed.starts_with("error")
            || trimmed.starts_with("Failed to compile")
            || trimmed.starts_with("warn")
        {
            summary.push(trimmed.to_string());
        }
    }
    if route_lines.is_empty() && summary.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = String::new();
    if !summary.is_empty() {
        result.push_str(&summary.join("\n"));
        result.push('\n');
    }
    result.push_str(&route_lines.join("\n"));
    result.trim().to_string()
}

/// Filter Angular CLI `ng build` output.
pub(crate) fn filter_ng_build_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut chunks = Vec::new();
    let mut errors = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if lower.starts_with("error")
            || lower.contains("build failed")
            || lower.starts_with("application bundle generation failed")
        {
            errors.push(trimmed.to_string());
        } else if trimmed.contains("Initial total")
            || trimmed.contains("Application bundle generation complete")
            || trimmed.contains("Output location")
            || trimmed.starts_with("chunk-")
            || trimmed.starts_with("main.")
        {
            chunks.push(truncate(trimmed, 160));
        }
    }
    if chunks.is_empty() && errors.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = chunks.join("\n");
    if !errors.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&errors.join("\n"));
    }
    result.trim().to_string()
}

/// Filter `rspec` output into summary plus failure examples.
pub(crate) fn filter_rspec_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut summary = None;
    let mut failures = Vec::new();
    let mut in_failures = false;
    let mut current_failure: Vec<String> = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Failures:") {
            in_failures = true;
            continue;
        }
        if trimmed.contains("examples,") && trimmed.contains("failure") {
            if !current_failure.is_empty() {
                failures.push(current_failure.join("\n"));
                current_failure.clear();
            }
            in_failures = false;
            summary = Some(format!(
                "RSpec: {}",
                trimmed.trim_start_matches("Finished in ")
            ));
            continue;
        }
        if trimmed.starts_with("Finished in ") && summary.is_none() {
            continue;
        }
        if in_failures {
            if trimmed.starts_with("  ") && trimmed.contains(':') {
                if trimmed.starts_with("  Failure/Error:")
                    || trimmed.starts_with("  rspec ")
                    || current_failure.is_empty()
                {
                    current_failure.push(trimmed.to_string());
                }
            } else if trimmed.starts_with("# ") {
                current_failure.push(trimmed.to_string());
            } else if trimmed.is_empty() && !current_failure.is_empty() {
                failures.push(current_failure.join("\n"));
                current_failure.clear();
            } else if !trimmed.is_empty() {
                failures.push(trimmed.to_string());
            }
        }
    }
    if !current_failure.is_empty() {
        failures.push(current_failure.join("\n"));
    }
    let mut result = summary.unwrap_or_else(|| "RSpec: completed".to_string());
    for failure in failures.iter().take(CAP_WARNINGS) {
        result.push('\n');
        result.push_str(&truncate(failure, 200));
    }
    result
}

/// Filter `rubocop` output.
pub(crate) fn filter_rubocop_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut offenses = Vec::new();
    let mut summary = None;
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("inspected") && trimmed.contains("offense") {
            summary = Some(format!("RuboCop: {trimmed}"));
        } else if trimmed.contains(": C:") || trimmed.contains(": W:") || trimmed.contains(": E:") {
            offenses.push(trimmed.to_string());
        }
    }
    if offenses.is_empty() {
        return summary.unwrap_or_else(|| clean.trim().to_string());
    }
    let mut result = summary.unwrap_or_else(|| format!("RuboCop: {} offenses", offenses.len()));
    for offense in offenses.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {}", truncate(offense, 120)));
    }
    if offenses.len() > CAP_WARNINGS {
        result.push_str(&format!(
            "\n  … +{} more offenses",
            offenses.len() - CAP_WARNINGS
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_removes_noise() {
        let output = "\n> project@1.0.0 build\n> next build\n\nnpm WARN deprecated x\n   Creating...\n✓ Build completed\n";
        let filtered = filter_npm_output(output);
        assert!(!filtered.contains("npm WARN"));
        assert!(!filtered.contains("> project@"));
        assert!(filtered.contains("Build completed"));
    }

    #[test]
    fn tsc_groups_errors_by_file_and_code() {
        let output = "src/a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\nsrc/b.ts(8,3): error TS2339: Property 'x' does not exist.\nFound 2 errors in 2 files.\n";
        let filtered = filter_tsc_output(output);
        assert!(filtered.contains("TypeScript: 2 errors in 2 files"));
        assert!(filtered.contains("src/a.ts (1 errors)"));
        assert!(filtered.contains("TS2322"));
        assert!(!filtered.contains("Found 2 errors"));
    }

    #[test]
    fn pytest_all_pass_is_compact() {
        let output = "=== test session starts ===\ncollected 5 items\ntests/test_foo.py ..... [100%]\n=== 5 passed in 0.50s ===\n";
        assert_eq!(filter_pytest_output(output), "Pytest: 5 passed in 0.50s");
    }

    #[test]
    fn pytest_failure_keeps_test_name_and_error() {
        let output = "=== test session starts ===\ncollected 1 items\ntests/test_foo.py F [100%]\n=== FAILURES ===\n___ test_something ___\nE       assert False\n=== short test summary info ===\nFAILED tests/test_foo.py::test_something - assert False\n=== 1 failed in 0.20s ===\n";
        let filtered = filter_pytest_output(output);
        assert!(filtered.contains("Pytest: 0 passed, 1 failed in 0.20s"));
        assert!(filtered.contains("test_something"));
    }

    #[test]
    fn mypy_groups_errors() {
        let output = "src/a.py:12: error: Incompatible return value [return-value]\nFound 1 error in 1 file\n";
        let filtered = filter_mypy_output(output);
        assert!(filtered.contains("mypy: 1 errors in 1 files"));
        assert!(filtered.contains("src/a.py"));
        assert!(filtered.contains("return-value"));
    }

    #[test]
    fn prettier_reports_files_to_format() {
        let output =
            "Checking formatting...\nsrc/a.ts\nAll matched files use Prettier code style!\n";
        let filtered = filter_prettier_output(output);
        assert!(filtered.contains("Prettier: 1 files need formatting"));
    }

    #[test]
    fn prettier_write_mode_reports_formatted_files() {
        let output = "src/a.ts (modified)\nsrc/b.ts (modified)\n";
        let filtered = filter_prettier_output(output);
        assert!(filtered.contains("Prettier: 2 files formatted"));
    }

    #[test]
    fn pnpm_list_json_lists_dependencies() {
        let raw = r#"[{"name":"app","version":"1.0.0","dependencies":{"zeta":{"version":"2.0.0"},"alpha":{"version":"1.0.0","dependencies":{"inner":{"version":"0.1.0"}}}},"devDependencies":{"vitest":{"version":"1.6.0"}}}]"#;
        let filtered = filter_pnpm_list_json(raw);
        assert!(filtered.contains("4 packages (3 prod / 1 dev)"));
        assert!(filtered.contains("alpha 1.0.0 (prod)"));
        assert!(filtered.contains("inner 0.1.0 (prod)"));
        assert!(filtered.contains("vitest 1.6.0 (dev)"));
    }

    #[test]
    fn pnpm_outdated_json_marks_upgrades() {
        let raw = r#"{"alpha":{"current":"1.0.0","latest":"2.0.0","wanted":"1.5.0"},"beta":{"current":"3.0.0","latest":"3.0.0","dependencyType":"devDependencies"}}"#;
        let filtered = filter_pnpm_list_json(raw);
        assert!(filtered.contains("2 packages (1 prod / 1 dev)"));
        assert!(filtered.contains("alpha 1.0.0 → 2.0.0 (prod)"));
        assert!(filtered.contains("beta 3.0.0 (dev)"));
    }

    #[test]
    fn go_test_json_summarizes_pass_and_failure() {
        let output = r#"{"Action":"run","Package":"example.com/foo","Test":"TestOk"}
{"Action":"pass","Package":"example.com/foo","Test":"TestOk"}
{"Action":"pass","Package":"example.com/foo"}"#;
        let filtered = filter_go_test_output(output);
        assert_eq!(filtered, "Go test: 1 passed in 1 packages");

        let failing = r#"{"Action":"run","Package":"example.com/foo","Test":"TestFail"}
{"Action":"output","Package":"example.com/foo","Test":"TestFail","Output":"    Error: expected 5, got 3\n"}
{"Action":"fail","Package":"example.com/foo","Test":"TestFail"}
{"Action":"fail","Package":"example.com/foo"}"#;
        let filtered = filter_go_test_output(failing);
        assert!(filtered.starts_with("Go test: 0 passed, 1 failed"));
        assert!(filtered.contains("TestFail"));
        assert!(filtered.contains("expected 5, got 3"));
    }

    #[test]
    fn go_build_and_vet_keep_errors() {
        let build = "# example.com/a\nsrc/a.go:10:2: undefined: x\n";
        let filtered = filter_go_build_output(build);
        assert!(filtered.contains("Go build: 1 errors"));
        assert!(filtered.contains("src/a.go:10:2"));
        let vet = "src/a.go:5:2: fmt.Printf call has arguments but no formatting directives\n";
        let filtered = filter_go_vet_output(vet);
        assert!(filtered.contains("Go vet: 1 issues"));
    }

    #[test]
    fn pip_list_json_and_text_are_compact() {
        let json =
            r#"[{"name":"requests","version":"2.31.0"},{"name":"pytest","version":"7.4.0"}]"#;
        let filtered = filter_pip_list_json(json);
        assert!(filtered.contains("pip list: 2 packages"));
        assert!(filtered.contains("requests (2.31.0)"));
        assert!(filtered.contains("[P]"));

        let text = "Package    Version\n---------- -------\nrequests   2.31.0\npytest     7.4.0\n";
        let filtered = filter_pip_list_text(text);
        assert!(filtered.contains("requests (2.31.0)"));
        assert!(!filtered.contains("Package"));
    }

    #[test]
    fn pip_outdated_reports_available_updates() {
        let json = r#"[{"name":"requests","version":"2.29.0","latest_version":"2.31.0"}]"#;
        let filtered = filter_pip_outdated_json(json);
        assert!(filtered.contains("pip outdated: 1 packages"));
        assert!(filtered.contains("requests (2.29.0 → 2.31.0)"));
    }

    #[test]
    fn ruff_format_and_check_outputs() {
        let format = "Would reformat: src/a.py\n2 files left unchanged\n";
        let filtered = filter_ruff_format_output(format);
        assert!(filtered.contains("Ruff format: 1 files need formatting"));
        assert!(filtered.contains("src/a.py"));

        let check = "src/a.py:3:1: F401 [*] `os` imported but unused\nFound 1 error.\n";
        let filtered = filter_ruff_check_output(check);
        assert!(filtered.contains("Ruff: 1 issues"));
        assert!(filtered.contains("src/a.py"));

        let json = r#"[{"code":"F401","filename":"src/a.py","location":{"row":3,"column":1},"message":"unused"}]"#;
        let filtered = filter_ruff_check_output(json);
        assert!(filtered.contains("Ruff: 1 issues in 1 files"));
        assert!(filtered.contains("F401 (1x)"));
    }

    #[test]
    fn vitest_json_and_text_reports() {
        let json = r#"{"numTotalTests":3,"numPassedTests":2,"numFailedTests":1,"numPendingTests":0,"testResults":[{"name":"a.test.ts","assertionResults":[{"fullName":"adds","status":"failed","failureMessages":["expected 3 to be 4"]}]}]}"#;
        let filtered = filter_vitest_output(json);
        assert!(filtered.contains("Tests: 2 passed, 1 failed"));
        assert!(filtered.contains("adds"));
        assert!(filtered.contains("expected 3 to be 4"));

        let text = "Tests  1 failed | 4 passed (5)\nDuration  1.50s\n";
        let filtered = filter_vitest_output(text);
        assert!(filtered.contains("4 passed, 1 failed"));
        assert!(filtered.contains("Time: 1500ms"));
    }

    #[test]
    fn pnpm_install_keeps_summary_and_errors() {
        let output = "Progress: resolved 1, reused 0, downloaded 0\nERR_PNPM_FETCH_404 GET https://x: Not Found\n+ express 4.18.2\nPackages: +1\n";
        let filtered = filter_pnpm_install_output(output);
        assert!(!filtered.contains("Progress:"));
        assert!(filtered.contains("ERR_PNPM_FETCH_404"));
        assert!(filtered.contains("+ express 4.18.2"));
    }

    #[test]
    fn deno_and_next_and_ng_build_filters() {
        let deno = "ok | 2 tests passed | 0 ignored\nFAILED | 1 test failed\n";
        let filtered = filter_deno_output(deno);
        assert!(filtered.contains("Deno: 1 passed, 1 failed"));

        let next =
            "Compiled successfully\n├ ○ / 12 kB\n└ /api 3 kB\nRoute (app) Size First Load JS\n";
        let filtered = filter_next_build_output(next);
        assert!(filtered.contains("Compiled successfully"));
        assert!(filtered.contains("/api"));
        assert!(!filtered.contains("Route (app)"));

        let ng =
            "Application bundle generation complete.\nInitial total 123 kB\nError: build failed\n";
        let filtered = filter_ng_build_output(ng);
        assert!(filtered.contains("Initial total"));
        assert!(filtered.contains("Error: build failed"));
    }

    #[test]
    fn rspec_and_rubocop_filters() {
        let rspec = "Failures:\n  1) thing fails\n     Failure/Error: expect(1).to eq(2)\nFinished in 0.1 seconds\n2 examples, 1 failure\n";
        let filtered = filter_rspec_output(rspec);
        assert!(filtered.contains("RSpec:"));
        assert!(filtered.contains("1 failure") || filtered.contains("expect(1)"));

        let rubocop = "app/a.rb:1:1: C: Style/Foo: bad\n1 file inspected, 1 offense detected\n";
        let filtered = filter_rubocop_output(rubocop);
        assert!(filtered.contains("RuboCop:"));
        assert!(filtered.contains("app/a.rb:1:1"));
    }
}
