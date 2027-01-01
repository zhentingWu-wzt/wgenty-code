//! Native Cargo output filters adapted from Apache-2.0 RTK `cmds/rust`.
//!
//! These functions are pure string transforms. They never spawn Cargo, write
//! files, emit tracking records, or consult global configuration.

use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::LazyLock;

const CAP_ERRORS: usize = 20;
const CAP_WARNINGS: usize = 10;

static ANSI_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("valid ANSI escape regex")
});

static COMPILING_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\s*(Compiling|Checking)\s+").expect("valid regex"));
static FINISHED_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\s*Finished\s+").expect("valid regex"));
static TEST_RESULT_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"test result: (\w+)\.\s+(\d+) passed;\s+(\d+) failed;\s+(\d+) ignored;\s+(\d+) measured;\s+(\d+) filtered out(?:;\s+finished in ([\d.]+)s)?",
    )
    .expect("valid cargo test result regex")
});
static DIAGNOSTIC_HEADER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(error(?:\[[A-Z0-9]+\])?|warning(?:\[[A-Z0-9]+\])?):")
        .expect("valid diagnostic header regex")
});
static BLOCK_END_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"^\s*(note:|help:|For more information|warning: `[^`]+` \(|error: could not compile)",
    )
    .expect("valid block end regex")
});

static NEXTEST_SUMMARY_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"Summary \[\s*([\d.]+)s\]\s+(\d+) tests? run:\s+(\d+) passed(?:\s+\([^)]*\))?(?:,\s+(\d+) failed)?(?:,\s+(\d+) exec failed)?(?:,\s+(\d+) timed out)?(?:,\s+(\d+) skipped)?",
    )
    .expect("valid nextest summary regex")
});

fn strip_ansi(input: &str) -> String {
    ANSI_RE.replace_all(input, "").into_owned()
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[derive(Debug, Clone, Default)]
struct AggregatedTestResult {
    passed: usize,
    failed: usize,
    ignored: usize,
    measured: usize,
    filtered_out: usize,
    suites: usize,
    duration_secs: f64,
    has_duration: bool,
}

impl AggregatedTestResult {
    fn parse_line(line: &str) -> Option<Self> {
        let caps = TEST_RESULT_RE.captures(line)?;
        if caps.get(1)?.as_str() != "ok" {
            return None;
        }
        Some(Self {
            passed: caps.get(2)?.as_str().parse().ok()?,
            failed: caps.get(3)?.as_str().parse().ok()?,
            ignored: caps.get(4)?.as_str().parse().ok()?,
            measured: caps.get(5)?.as_str().parse().ok()?,
            filtered_out: caps.get(6)?.as_str().parse().ok()?,
            suites: 1,
            duration_secs: caps
                .get(7)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0.0),
            has_duration: caps.get(7).is_some(),
        })
    }

    fn merge(&mut self, other: &Self) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.ignored += other.ignored;
        self.measured += other.measured;
        self.filtered_out += other.filtered_out;
        self.suites += other.suites;
        self.duration_secs += other.duration_secs;
        self.has_duration = self.has_duration && other.has_duration;
    }

    fn format_compact(&self, label: &str) -> String {
        let mut parts = vec![format!("{} passed", self.passed)];
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
        }
        if self.ignored > 0 {
            parts.push(format!("{} ignored", self.ignored));
        }
        if self.filtered_out > 0 {
            parts.push(format!("{} filtered out", self.filtered_out));
        }
        let suites = match self.suites {
            1 => "1 suite".to_string(),
            n => format!("{n} suites"),
        };
        if self.has_duration {
            format!(
                "cargo {}: {} ({}, {:.2}s)",
                label,
                parts.join(", "),
                suites,
                self.duration_secs
            )
        } else {
            format!("cargo {}: {} ({})", label, parts.join(", "), suites)
        }
    }
}

#[derive(Debug, Default)]
struct JsonDiagnostics {
    errors: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CargoJsonLine {
    reason: String,
    #[serde(default)]
    message: Option<CargoDiagnostic>,
}

#[derive(Debug, Deserialize)]
struct CargoDiagnostic {
    #[serde(default)]
    level: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    rendered: Option<String>,
}

fn extract_json_diagnostics(raw: &str) -> JsonDiagnostics {
    let mut diagnostics = JsonDiagnostics::default();
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<CargoJsonLine>(trimmed) else {
            continue;
        };
        if entry.reason != "compiler-message" {
            continue;
        }
        let Some(message) = entry.message else {
            continue;
        };
        let bucket = match message.level.as_str() {
            "error" | "error: internal compiler error" => &mut diagnostics.errors,
            "warning" => &mut diagnostics.warnings,
            _ => continue,
        };
        if message.message.starts_with("aborting due to")
            || message.message.starts_with("could not compile")
            || (message.message.contains("warning") && message.message.contains("generated"))
        {
            continue;
        }
        if let Some(rendered) = message.rendered {
            let rendered = strip_ansi(&rendered);
            if !rendered.trim().is_empty() {
                bucket.push(rendered.trim_end().to_string());
            }
        } else if !message.message.is_empty() {
            bucket.push(message.message);
        }
    }
    diagnostics
}

fn dedupe_blocks(blocks: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    blocks
        .into_iter()
        .filter(|block| seen.insert(block.clone()))
        .collect()
}

fn collect_diagnostic_blocks(output: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut in_block = false;

    for line in strip_ansi(output).lines() {
        let trimmed = line.trim_start();
        if DIAGNOSTIC_HEADER_RE.is_match(trimmed) && !is_summary_diagnostic(trimmed) {
            if in_block && !current.is_empty() {
                blocks.push(current.join("\n"));
                current.clear();
            }
            in_block = true;
            current.push(line.to_string());
            continue;
        }
        if in_block {
            let ends_block = (trimmed.is_empty() && current.len() > 3)
                || (BLOCK_END_RE.is_match(line) && current.len() > 1);
            if ends_block {
                blocks.push(current.join("\n"));
                current.clear();
                in_block = false;
            } else {
                if !trimmed.is_empty() || current.len() <= 3 {
                    current.push(line.to_string());
                }
            }
        }
    }
    if in_block && !current.is_empty() {
        blocks.push(current.join("\n"));
    }
    dedupe_blocks(blocks)
}

fn is_summary_diagnostic(trimmed: &str) -> bool {
    trimmed.starts_with("error: aborting due to")
        || trimmed.starts_with("error: could not compile")
        || (trimmed.starts_with("warning:") && trimmed.contains("generated"))
        || trimmed.starts_with("error: failed to")
}

fn count_blocks(blocks: &[String], level: &str) -> usize {
    let prefix = format!("{level}[");
    let plain = format!("{level}:");
    blocks
        .iter()
        .filter(|block| block.starts_with(&prefix) || block.starts_with(&plain))
        .count()
}

fn cargo_build_success_line(compiled: usize, finished: Option<&str>, label: &str) -> String {
    match finished {
        Some(finished) => format!("cargo {label} ({compiled} crates compiled)\n{finished}\n"),
        None => format!("cargo {label} ({compiled} crates compiled)\n"),
    }
}

fn cargo_build_failure_summary(
    compiled: usize,
    errors: usize,
    warnings: usize,
    json: &JsonDiagnostics,
    label: &str,
    exit_code: i32,
) -> String {
    let mut output = if errors == 0 && warnings == 0 {
        format!("cargo {label}: failed (exit {exit_code})\n")
    } else {
        format!("cargo {label}: {errors} errors, {warnings} warnings ({compiled} crates)\n")
    };
    for error in json.errors.iter().take(CAP_ERRORS) {
        output.push_str(error);
        output.push('\n');
    }
    if json.errors.len() > CAP_ERRORS {
        output.push_str(&format!(
            "... +{} more errors; original output is available for recovery\n",
            json.errors.len() - CAP_ERRORS
        ));
    }
    for warning in json.warnings.iter().take(CAP_WARNINGS) {
        output.push_str(warning);
        output.push('\n');
    }
    if json.warnings.len() > CAP_WARNINGS {
        output.push_str(&format!(
            "... +{} more warnings; original output is available for recovery\n",
            json.warnings.len() - CAP_WARNINGS
        ));
    }
    output
}

/// Pure Cargo build/check filter, labeled by `label`.
pub(crate) fn filter_cargo_build(output: &str, label: &str, exit_code: i32) -> String {
    let clean = strip_ansi(output);
    let mut compiled = 0usize;
    let mut finished = None;
    let json = extract_json_diagnostics(&clean);
    let blocks = collect_diagnostic_blocks(&clean);
    let mut errors = count_blocks(&blocks, "error");
    let mut warnings = count_blocks(&blocks, "warning");

    for line in clean.lines() {
        let trimmed = line.trim_start();
        if COMPILING_RE.is_match(line) || trimmed.starts_with("Checking ") {
            compiled += 1;
        } else if FINISHED_RE.is_match(line) {
            finished = Some(trimmed.to_string());
        }
    }

    errors = errors.max(json.errors.len());
    warnings = warnings.max(json.warnings.len());
    if errors == 0 && warnings == 0 && exit_code == 0 {
        let summary = cargo_build_success_line(compiled, finished.as_deref(), label);
        return summary.trim_end().to_string();
    }

    let mut result =
        cargo_build_failure_summary(compiled, errors, warnings, &json, label, exit_code);
    for block in blocks.iter().take(CAP_ERRORS) {
        result.push_str(block);
        result.push('\n');
    }
    if blocks.len() > CAP_ERRORS {
        result.push_str(&format!(
            "\n... +{} more issues\n",
            blocks.len() - CAP_ERRORS
        ));
    }
    result.trim().to_string()
}

/// Pure `cargo test` filter. Failed test output is retained and bounded; a
/// successful run collapses repeated test lines into one aggregate summary.
pub(crate) fn filter_cargo_test(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut failures: Vec<String> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();
    let mut in_failure_details = false;
    let mut in_failure_names = false;
    let mut current_failure: Vec<String> = Vec::new();
    let mut saw_test_line = false;

    for line in clean.lines() {
        let trimmed = line.trim_start();
        if COMPILING_RE.is_match(line)
            || trimmed.starts_with("Downloading")
            || trimmed.starts_with("Downloaded")
            || trimmed.starts_with("Finished")
        {
            continue;
        }
        if line.starts_with("running ") {
            saw_test_line = true;
            continue;
        }
        if line.starts_with("test ") && line.ends_with("... ok") {
            saw_test_line = true;
            continue;
        }
        if line == "failures:" {
            if in_failure_details {
                in_failure_details = false;
                in_failure_names = true;
            } else {
                in_failure_details = true;
            }
            continue;
        }
        if in_failure_names {
            if line.starts_with("test result:") {
                in_failure_names = false;
                summary_lines.push(line.to_string());
            }
            continue;
        }
        if in_failure_details {
            if line.starts_with("test result:") {
                if !current_failure.is_empty() {
                    failures.push(current_failure.join("\n").trim_end().to_string());
                    current_failure.clear();
                }
                in_failure_details = false;
                summary_lines.push(line.to_string());
            } else if line.starts_with("---- ") {
                if !current_failure.is_empty() {
                    failures.push(current_failure.join("\n").trim_end().to_string());
                    current_failure.clear();
                }
                current_failure.push(line.to_string());
            } else if !current_failure.is_empty() {
                current_failure.push(line.to_string());
            }
            continue;
        }
        if line.starts_with("test result:") {
            summary_lines.push(line.to_string());
        }
    }
    if !current_failure.is_empty() {
        failures.push(current_failure.join("\n").trim_end().to_string());
    }

    let mut result = String::new();
    if failures.is_empty() && !summary_lines.is_empty() {
        let mut aggregated: Option<AggregatedTestResult> = None;
        let mut all_parsed = true;
        for line in &summary_lines {
            if let Some(parsed) = AggregatedTestResult::parse_line(line) {
                if let Some(existing) = &mut aggregated {
                    existing.merge(&parsed);
                } else {
                    aggregated = Some(parsed);
                }
            } else {
                all_parsed = false;
                break;
            }
        }
        if all_parsed {
            if let Some(aggregate) = aggregated {
                if aggregate.suites > 0 {
                    let compact = aggregate.format_compact("test");
                    if compact.len() <= clean.len() {
                        return compact;
                    }
                    return clean;
                }
            }
        }
        for line in &summary_lines {
            result.push_str(line);
            result.push('\n');
        }
        return result.trim().to_string();
    }

    if !failures.is_empty() {
        result.push_str(&format!("FAILURES ({}):\n", failures.len()));
        for (index, failure) in failures.iter().take(CAP_WARNINGS).enumerate() {
            result.push_str(&format!(
                "{}. {}\n",
                index + 1,
                truncate_chars(failure, 200)
            ));
        }
        if failures.len() > CAP_WARNINGS {
            result.push_str(&format!(
                "\n... +{} more failures\n",
                failures.len() - CAP_WARNINGS
            ));
        }
        result.push('\n');
    }
    for line in &summary_lines {
        result.push_str(line);
        result.push('\n');
    }

    if result.trim().is_empty() {
        let diagnostics = extract_json_diagnostics(&clean);
        let has_compile_errors = !diagnostics.errors.is_empty()
            || clean.lines().any(|line| {
                let trimmed = line.trim_start();
                trimmed.starts_with("error[") || trimmed.starts_with("error:")
            });
        if has_compile_errors {
            let build_filtered = filter_cargo_build(&clean, "test", 1);
            if build_filtered.contains("cargo test:") {
                return build_filtered;
            }
        }
        let meaningful: Vec<&str> = clean
            .lines()
            .filter(|line| !line.trim().is_empty() && !COMPILING_RE.is_match(line))
            .collect();
        for line in meaningful.iter().rev().take(5).rev() {
            result.push_str(line);
            result.push('\n');
        }
        if result.trim().is_empty() && saw_test_line {
            return "cargo test: no summary line in output".to_string();
        }
    }
    result.trim().to_string()
}

/// Pure `cargo clippy` filter. Keeps warnings/errors and summaries, dropping
/// compilation progress.
pub(crate) fn filter_cargo_clippy(output: &str, exit_code: i32) -> String {
    let clean = strip_ansi(output);
    let blocks = collect_diagnostic_blocks(&clean);
    let compiled = clean
        .lines()
        .filter(|line| COMPILING_RE.is_match(line))
        .count();
    let finished = clean
        .lines()
        .find(|line| FINISHED_RE.is_match(line))
        .map(|line| line.trim_start().to_string());
    let diagnostics = extract_json_diagnostics(&clean);
    let errors = count_blocks(&blocks, "error").max(diagnostics.errors.len());
    let warnings = count_blocks(&blocks, "warning").max(diagnostics.warnings.len());

    if blocks.is_empty() && errors == 0 && warnings == 0 && exit_code == 0 {
        return cargo_build_success_line(compiled, finished.as_deref(), "clippy")
            .trim_end()
            .to_string();
    }

    let mut result = if errors == 0 && warnings == 0 {
        format!("cargo clippy: failed (exit {exit_code})\n")
    } else {
        format!(
            "cargo clippy: {} errors, {} warnings ({} crates)\n",
            errors, warnings, compiled
        )
    };
    for block in blocks.iter().take(CAP_ERRORS) {
        result.push_str(block);
        result.push('\n');
    }
    if blocks.len() > CAP_ERRORS {
        result.push_str(&format!(
            "\n... +{} more issues\n",
            blocks.len() - CAP_ERRORS
        ));
    }
    result.trim().to_string()
}

/// Pure `cargo install` filter: keep crate identity, install result, warnings,
/// and bounded error blocks; drop dependency compilation/download noise.
pub(crate) fn filter_cargo_install(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut errors: Vec<String> = Vec::new();
    let mut current_error: Vec<String> = Vec::new();
    let mut in_error = false;
    let mut compiled = 0usize;
    let mut installed_crate = String::new();
    let mut installed_version = String::new();
    let mut replaced_lines: Vec<String> = Vec::new();
    let mut already_installed = None::<String>;

    for line in clean.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Compiling") {
            compiled += 1;
            continue;
        }
        if trimmed.starts_with("Downloading")
            || trimmed.starts_with("Downloaded")
            || trimmed.starts_with("Locking")
            || trimmed.starts_with("Updating")
            || trimmed.starts_with("Adding")
            || trimmed.starts_with("Finished")
            || trimmed.starts_with("Blocking waiting for file lock")
        {
            continue;
        }
        if trimmed.starts_with("Installing") {
            let rest = trimmed.trim_start_matches("Installing").trim();
            if !rest.is_empty() && !rest.starts_with('/') {
                if let Some((name, version)) = rest.split_once(' ') {
                    installed_crate = name.to_string();
                    installed_version = version.trim().trim_start_matches('v').to_string();
                } else {
                    installed_crate = rest.to_string();
                }
            }
            continue;
        }
        if trimmed.starts_with("Installed") && installed_crate.is_empty() {
            let rest = trimmed.trim_start_matches("Installed").trim();
            let mut parts = rest.split_whitespace();
            if let (Some(name), Some(version)) = (parts.next(), parts.next()) {
                installed_crate = name.to_string();
                installed_version = version.to_string();
            }
            continue;
        }
        if trimmed.starts_with("Replacing") || trimmed.starts_with("Replaced") {
            replaced_lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("Ignored package") {
            already_installed = Some(trimmed.to_string());
            continue;
        }
        if line.starts_with("warning:") {
            if !(line.contains("generated") && line.contains("warning")) {
                replaced_lines.push(line.to_string());
            }
            continue;
        }
        if line.starts_with("error[") || line.starts_with("error:") {
            if line.contains("aborting due to") || line.contains("could not compile") {
                continue;
            }
            if in_error && !current_error.is_empty() {
                errors.push(current_error.join("\n"));
                current_error.clear();
            }
            in_error = true;
            current_error.push(line.to_string());
        } else if in_error {
            if line.trim().is_empty() && current_error.len() > 3 {
                errors.push(current_error.join("\n"));
                current_error.clear();
                in_error = false;
            } else {
                current_error.push(line.to_string());
            }
        }
    }
    if !current_error.is_empty() {
        errors.push(current_error.join("\n"));
    }

    if let Some(ignored) = already_installed {
        let info = ignored.split('`').nth(1).unwrap_or(&ignored);
        return format!("cargo install: {} already installed", info);
    }
    let crate_info = if installed_crate.is_empty() {
        String::new()
    } else if installed_version.is_empty() {
        installed_crate.clone()
    } else {
        format!("{installed_crate} {installed_version}")
    };
    let deps_info = if compiled > 0 {
        format!(", {compiled} deps compiled")
    } else {
        String::new()
    };
    if !errors.is_empty() {
        let mut result = if crate_info.is_empty() {
            format!(
                "cargo install: {} error{}{}\n",
                errors.len(),
                if errors.len() == 1 { "" } else { "s" },
                deps_info
            )
        } else {
            format!(
                "cargo install {crate_info}: {} error{}{}\n",
                errors.len(),
                if errors.len() == 1 { "" } else { "s" },
                deps_info
            )
        };
        for error in errors.iter().take(CAP_ERRORS) {
            result.push_str(error);
            result.push('\n');
        }
        return result.trim().to_string();
    }
    let mut result = String::new();
    if !crate_info.is_empty() {
        result.push_str(&format!("cargo install {crate_info}: installed{deps_info}"));
    } else {
        result.push_str("cargo install: completed");
    }
    for line in replaced_lines.iter().take(5) {
        result.push('\n');
        result.push_str(line);
    }
    result
}

/// Pure `cargo nextest` filter: summary plus failed test headers/error lines.
pub(crate) fn filter_cargo_nextest(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut failures: Vec<String> = Vec::new();
    let mut in_failure = false;
    let mut current_failure: Vec<String> = Vec::new();
    let mut summary = None::<String>;
    let mut past_summary = false;
    for line in clean.lines() {
        let trimmed = line.trim();
        if past_summary {
            continue;
        }
        if trimmed.starts_with("Compiling")
            || trimmed.starts_with("Downloading")
            || trimmed.starts_with("Finished")
            || trimmed.starts_with("Locking")
            || trimmed.starts_with("Updating")
            || trimmed.starts_with("────")
        {
            continue;
        }
        if trimmed.starts_with("Starting") {
            continue;
        }
        let is_failure = trimmed.starts_with("FAIL")
            || trimmed.starts_with("TIMEOUT")
            || trimmed.starts_with("TMT")
            || trimmed.contains(" FAIL [")
            || trimmed.contains(" TIMEOUT [")
            || trimmed.contains(" TMT [");
        let is_pass = trimmed.starts_with("PASS") || trimmed.contains(" PASS [");
        if is_failure || is_pass {
            if !current_failure.is_empty() {
                failures.push(current_failure.join("\n").trim_end().to_string());
                current_failure.clear();
            }
            in_failure = is_failure;
            if is_failure {
                current_failure.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.starts_with("Summary") {
            summary = Some(trimmed.to_string());
            past_summary = true;
            if !current_failure.is_empty() {
                failures.push(current_failure.join("\n").trim_end().to_string());
                current_failure.clear();
            }
            in_failure = false;
            continue;
        }
        if in_failure {
            if trimmed.is_empty() && current_failure.len() > 2 {
                failures.push(current_failure.join("\n").trim_end().to_string());
                current_failure.clear();
                in_failure = false;
            } else {
                current_failure.push(line.to_string());
            }
        }
    }
    if !current_failure.is_empty() {
        failures.push(current_failure.join("\n").trim_end().to_string());
    }

    let mut result = String::new();
    if let Some(summary) = &summary {
        if let Some(caps) = NEXTEST_SUMMARY_RE.captures(summary) {
            let ran = &caps[2];
            let passed = &caps[3];
            let failed = caps.get(4).map(|m| m.as_str()).unwrap_or("0");
            let mut line = format!("cargo nextest: {passed} passed, {failed} failed ({ran} run)");
            if let Some(skipped) = caps.get(7) {
                if skipped.as_str() != "0" {
                    line.push_str(&format!(", {} skipped", skipped.as_str()));
                }
            }
            result.push_str(&line);
        } else {
            result.push_str(summary);
        }
    } else if failures.is_empty() {
        return "ok".to_string();
    }
    for failure in failures.iter().take(CAP_WARNINGS) {
        result.push('\n');
        let mut lines = failure.lines();
        if let Some(header) = lines.next() {
            result.push_str(header);
        }
        for line in lines.take(4) {
            let trimmed = line.trim();
            if trimmed.starts_with("stderr:")
                || trimmed.starts_with("assert")
                || trimmed.starts_with("Error")
                || trimmed.starts_with("---- ")
                || trimmed.contains("panicked")
            {
                result.push_str(&format!("\n  {}", truncate_chars(trimmed, 120)));
            }
        }
    }
    if failures.len() > CAP_WARNINGS {
        result.push_str(&format!(
            "\n… +{} more failures",
            failures.len() - CAP_WARNINGS
        ));
    }
    result.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_build_success_is_compact() {
        let output = "\
   Compiling a v0.1.0
   Compiling b v0.1.0
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.2s
";
        let filtered = filter_cargo_build(output, "build", 0);
        assert!(filtered.contains("cargo build (2 crates compiled)"));
        assert!(filtered.contains("Finished `dev`"));
    }

    #[test]
    fn cargo_build_failure_keeps_error_blocks() {
        let output = "\
   Compiling a v0.1.0
error[E0308]: mismatched types
  --> src/lib.rs:3:5
   |
 3 |     \"x\"
   |     ^^^ expected `i32`, found `&str`
error: could not compile `a` (lib) due to 1 previous error
";
        let filtered = filter_cargo_build(output, "build", 1);
        assert!(filtered.contains("1 errors"));
        assert!(filtered.contains("error[E0308]"));
        assert!(filtered.contains("mismatched types"));
    }

    #[test]
    fn cargo_test_success_aggregates_results() {
        let output = "\
     Running unittests src/lib.rs

running 2 tests
test a ... ok
test b ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
";
        let filtered = filter_cargo_test(output);
        assert_eq!(filtered, "cargo test: 2 passed (1 suite, 0.02s)");
    }

    #[test]
    fn cargo_test_failure_keeps_failure_section() {
        let output = "\
running 1 test
test fails ... FAILED

failures:

---- fails stdout ----
assertion failed

failures:
    fails

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
";
        let filtered = filter_cargo_test(output);
        assert!(filtered.contains("FAILURES (1)"));
        assert!(filtered.contains("assertion failed"));
    }

    #[test]
    fn cargo_test_compile_error_keeps_diagnostic() {
        let output = "\
error[E0425]: cannot find value `missing` in this scope
 --> src/main.rs:1:1
";
        let filtered = filter_cargo_test(output);
        assert!(filtered.contains("cargo test:"));
        assert!(filtered.contains("error[E0425]"));
    }

    #[test]
    fn clippy_success_and_warning_blocks() {
        let clean = "\
   Compiling a v0.1.0
    Finished `dev` profile in 0.4s
";
        let filtered_clean = filter_cargo_clippy(clean, 0);
        assert!(filtered_clean.contains("cargo clippy"));
        assert!(filtered_clean.contains("1 crates compiled"));

        let warning = "\
warning: unnecessary clone
 --> src/lib.rs:2:5
  |
2 |     x.clone()
  |       ^^^^^^^
  = note: `#[warn(clippy::redundant_clone)]` on by default
";
        let filtered = filter_cargo_clippy(warning, 0);
        assert!(filtered.contains("1 warnings"));
        assert!(filtered.contains("unnecessary clone"));
    }

    #[test]
    fn install_drops_compilation_noise() {
        let output = "   Compiling a b\n   Installing tool v1.0\nInstalled tool v1.0\n";
        let filtered = filter_cargo_build(output, "install", 0);
        assert!(filtered.contains("cargo install"));
    }

    #[test]
    fn json_diagnostics_are_parsed() {
        let output = r#"{"reason":"compiler-message","message":{"level":"error","message":"boom","rendered":"\u001b[31merror: boom\u001b[0m"}}"#;
        let filtered = filter_cargo_build(output, "build", 1);
        assert!(filtered.contains("error: boom"));
    }

    #[test]
    fn cargo_install_summary_and_failure() {
        let ok = "   Compiling serde v1.0\n   Compiling ripgrep v14.0\n    Finished `release` profile\n  Installing ripgrep v14.0.0\n   Replaced /usr/bin/rg\n";
        let filtered = filter_cargo_install(ok);
        assert!(filtered.contains("cargo install ripgrep 14.0.0"));
        assert!(filtered.contains("2 deps compiled"));
        assert!(!filtered.contains("Compiling"));

        let fail = "error[E0432]: unresolved import `foo`\n  --> src/main.rs:1:5\nerror: could not compile `x` (bin) due to 1 previous error\n";
        let filtered = filter_cargo_install(fail);
        assert!(filtered.contains("error[E0432]"));
    }

    #[test]
    fn cargo_nextest_summary_and_failure() {
        let output = "\
    Finished test [unoptimized]
     Running tests/a.rs
        PASS [0.001s] tests::ok
        FAIL [0.002s] tests::bad
  stderr:
  assertion failed: left == right
  Summary [0.010s] 2 tests run: 1 passed, 1 failed
";
        let filtered = filter_cargo_nextest(output);
        assert!(filtered.contains("cargo nextest: 1 passed, 1 failed (2 run)"));
        assert!(filtered.contains("FAIL [0.002s]"));
        assert!(filtered.contains("assertion failed"));
    }
}
