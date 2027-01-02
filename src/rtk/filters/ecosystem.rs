//! Output filters for .NET, PHP, JVM/Scala, and cloud/data CLIs.
//!
//! Pure string transforms only. These implementations deliberately process
//! existing output and do not inject flags or probe the environment.

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::sync::LazyLock;

const CAP_ERRORS: usize = 20;
const CAP_WARNINGS: usize = 10;

static DOTNET_DIAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+([A-Z]+\d+):\s+(.+)$")
        .expect("valid dotnet diagnostic regex")
});
static DOTNET_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\d+)\s+Warning\(s\)|^\s*(\d+)\s+Error\(s\)").expect("valid dotnet summary")
});
static PHPUNIT_TESTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Tests:\s*(\d+),\s*Assertions:\s*(\d+)").expect("valid phpunit summary")
});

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

// ── .NET ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DotnetDiagnostic {
    file: String,
    line: usize,
    severity: String,
    code: String,
    message: String,
}

/// Filter `dotnet build` output: keep errors/warnings, summary, and target
/// result while dropping restore/progress noise.
pub(crate) fn filter_dotnet_build_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut diagnostics = Vec::new();
    let mut summary_lines = Vec::new();
    let mut projects = Vec::new();
    let mut restore_logs = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(caps) = DOTNET_DIAG_RE.captures(trimmed) {
            diagnostics.push(DotnetDiagnostic {
                file: caps[1].to_string(),
                line: caps[2].parse().unwrap_or(0),
                severity: caps[4].to_string(),
                code: caps[5].to_string(),
                message: caps[6].to_string(),
            });
            continue;
        }
        if trimmed.starts_with("Build succeeded") || trimmed.starts_with("Build FAILED") {
            summary_lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.contains("Error(s)") || trimmed.contains("Warning(s)") {
            if DOTNET_SUMMARY_RE.is_match(trimmed) {
                summary_lines.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.starts_with("Time Elapsed") {
            summary_lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.ends_with("->") || trimmed.contains(" -> ") {
            projects.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("Restored ") || trimmed.contains("MSBuild version") {
            restore_logs.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("Determining projects") || trimmed.starts_with("Restored ") {
            continue;
        }
    }

    if diagnostics.is_empty() && summary_lines.is_empty() {
        return clean.trim().to_string();
    }
    let errors: Vec<&DotnetDiagnostic> = diagnostics
        .iter()
        .filter(|diag| diag.severity == "error")
        .collect();
    let warnings: Vec<&DotnetDiagnostic> = diagnostics
        .iter()
        .filter(|diag| diag.severity == "warning")
        .collect();

    let mut result = String::new();
    if let Some(first) = summary_lines.first() {
        result.push_str(first);
        result.push('\n');
    } else if !errors.is_empty() {
        result.push_str(&format!(
            "DotNet build: {} errors, {} warnings\n",
            errors.len(),
            warnings.len()
        ));
    }
    if !summary_lines.is_empty() {
        let counts = summary_lines
            .iter()
            .filter(|line| line.contains("Error(s)") || line.contains("Warning(s)"))
            .cloned()
            .collect::<Vec<_>>();
        if !counts.is_empty() {
            result.push_str(&counts.join(" | "));
            result.push('\n');
        }
    }
    if !errors.is_empty() {
        result.push_str("\nErrors:\n");
        for error in errors.iter().take(CAP_ERRORS) {
            result.push_str(&format!(
                "  {}:{} {} {}: {}\n",
                error.file,
                error.line,
                error.code,
                "error",
                truncate(&error.message, 120)
            ));
        }
        if errors.len() > CAP_ERRORS {
            result.push_str(&format!("  … +{} more errors\n", errors.len() - CAP_ERRORS));
        }
    }
    if !warnings.is_empty() {
        result.push_str("\nWarnings:\n");
        for warning in warnings.iter().take(CAP_WARNINGS) {
            result.push_str(&format!(
                "  {}:{} {}: {}\n",
                warning.file,
                warning.line,
                warning.code,
                truncate(&warning.message, 120)
            ));
        }
        if warnings.len() > CAP_WARNINGS {
            result.push_str(&format!(
                "  … +{} more warnings\n",
                warnings.len() - CAP_WARNINGS
            ));
        }
    }
    if let Some(elapsed) = summary_lines
        .iter()
        .find(|line| line.starts_with("Time Elapsed"))
    {
        result.push_str(&format!("\n{elapsed}"));
    }
    if !projects.is_empty() && errors.is_empty() && warnings.is_empty() {
        result.push_str(&format!("\n{} project(s) built", projects.len()));
    }
    result.trim().to_string()
}

/// Filter `dotnet test` output.
pub(crate) fn filter_dotnet_test_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut failures = Vec::new();
    let mut total_lines = 0usize;
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        total_lines += 1;
        if trimmed.starts_with("Passed!") || trimmed.contains("Passed!") {
            if let Some(count) = extract_number_after(trimmed, "Passed:") {
                passed = passed.max(count);
            }
            if let Some(count) = extract_number_after(trimmed, "Failed:") {
                failed = failed.max(count);
            }
            if let Some(count) = extract_number_after(trimmed, "Skipped:") {
                skipped = skipped.max(count);
            }
        }
        if trimmed.starts_with("Failed!") || trimmed.contains("Failed!") {
            if let Some(count) = extract_number_after(trimmed, "Failed:") {
                failed = failed.max(count);
            }
            if let Some(count) = extract_number_after(trimmed, "Passed:") {
                passed = passed.max(count);
            }
            if let Some(count) = extract_number_after(trimmed, "Skipped:") {
                skipped = skipped.max(count);
            }
        }
        if trimmed.starts_with("Failed ") && trimmed.contains(" [") {
            failures.push(trimmed.to_string());
        }
    }
    if passed == 0 && failed == 0 && skipped == 0 {
        return clean.trim().to_string();
    }
    let mut result = format!("DotNet test: {}", passed);
    if failed > 0 {
        result.push_str(&format!(", {} failed", failed));
    }
    if skipped > 0 {
        result.push_str(&format!(", {} skipped", skipped));
    }
    for failure in failures.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {}", truncate(failure, 120)));
    }
    let _ = total_lines;
    result.trim_end().to_string()
}

fn extract_number_after(haystack: &str, label: &str) -> Option<usize> {
    let position = haystack.find(label)?;
    haystack[position + label.len()..]
        .trim_start()
        .split(|ch: char| !ch.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

// ── Maven / Gradle ──────────────────────────────────────────────────────

/// Filter Maven build output: keep errors, warnings, reactor summary, and
/// build result; drop repeated `[INFO]` download/build progress.
pub(crate) fn filter_mvn_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut result = String::new();
    let mut error_lines = Vec::new();
    let mut warning_lines = Vec::new();
    let mut summary_lines = Vec::new();
    let mut test_lines = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("[ERROR]")
            || trimmed.contains("ERROR") && trimmed.contains("BUILD FAILURE")
        {
            let text = trimmed.trim_start_matches("[ERROR]").trim().to_string();
            if !text.is_empty() {
                error_lines.push(text);
            }
            continue;
        }
        if trimmed.starts_with("[WARNING]") {
            let text = trimmed.trim_start_matches("[WARNING]").trim().to_string();
            if !text.is_empty() {
                warning_lines.push(text);
            }
            continue;
        }
        if trimmed.starts_with("BUILD SUCCESS") || trimmed.starts_with("BUILD FAILURE") {
            summary_lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("Tests run:") {
            test_lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("Reactor Summary") {
            summary_lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("[INFO]") {
            let text = trimmed.trim_start_matches("[INFO]").trim();
            if text.starts_with("Reactor Summary")
                || text.starts_with("BUILD ")
                || text.starts_with("Total time:")
                || text.starts_with("Finished at:")
                || text.contains("SUCCESS [")
                || text.contains("FAILURE [")
                || text.contains("SKIPPED [")
            {
                summary_lines.push(text.to_string());
            }
        }
    }
    if error_lines.is_empty()
        && warning_lines.is_empty()
        && summary_lines.is_empty()
        && test_lines.is_empty()
    {
        return clean.trim().to_string();
    }
    if !summary_lines.is_empty() {
        result.push_str(&summary_lines.join("\n"));
        result.push('\n');
    }
    if !test_lines.is_empty() {
        result.push_str(&test_lines.join("\n"));
        result.push('\n');
    }
    if !error_lines.is_empty() {
        result.push_str("\nErrors:\n");
        for error in error_lines.iter().take(CAP_ERRORS) {
            result.push_str(&format!("  {}\n", truncate(error, 120)));
        }
    }
    if !warning_lines.is_empty() {
        result.push_str("\nWarnings:\n");
        for warning in warning_lines.iter().take(CAP_WARNINGS) {
            result.push_str(&format!("  {}\n", truncate(warning, 120)));
        }
    }
    result.trim().to_string()
}

/// Filter Gradle output: keep task results, failures, and summary.
pub(crate) fn filter_gradle_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut tasks = Vec::new();
    let mut failures = Vec::new();
    let mut summary = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("> Task ")
            || trimmed.starts_with("BUILD SUCCESSFUL")
            || trimmed.starts_with("BUILD FAILED")
        {
            if trimmed.contains("UP-TO-DATE") {
                continue;
            }
            tasks.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("FAILURE:")
            || trimmed.starts_with("> ") && trimmed.to_lowercase().contains("failed")
        {
            failures.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with("What went wrong")
            || trimmed.starts_with("> ")
            || trimmed.starts_with("* Try:")
            || trimmed.starts_with("Run with --stacktrace")
            || trimmed.starts_with("Run with --info")
        {
            if failures.len() < CAP_ERRORS {
                failures.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.starts_with("BUILD ") {
            summary.push(trimmed.to_string());
        }
    }
    if tasks.is_empty() && failures.is_empty() && summary.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = Vec::new();
    let task_count = tasks.len();
    for task in tasks.iter().take(30) {
        result.push(task.clone());
    }
    if task_count > 30 {
        result.push(format!("… +{} more tasks", task_count - 30));
    }
    result.extend(summary);
    result.extend(failures);
    result.join("\n")
}

// ── PHP ─────────────────────────────────────────────────────────────────

/// Filter PHPUnit output.
pub(crate) fn filter_phpunit_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut summary = String::new();
    let mut failures = Vec::new();
    let mut in_failures = false;
    for line in clean.lines() {
        let trimmed = line.trim();
        if let Some(caps) = PHPUNIT_TESTS_RE.captures(trimmed) {
            summary = format!("PHPUnit: {} tests, {} assertions", &caps[1], &caps[2]);
            continue;
        }
        if trimmed == "There was 1 error:"
            || trimmed == "There were errors:"
            || trimmed == "There were 1 failure:"
            || trimmed == "There was 1 failure:"
        {
            in_failures = true;
            continue;
        }
        if trimmed == "FAILURES!" || trimmed == "ERRORS!" {
            in_failures = true;
            continue;
        }
        if trimmed.starts_with("OK (") {
            summary = format!("PHPUnit: {trimmed}");
            continue;
        }
        if in_failures
            && !trimmed.is_empty()
            && trimmed != "Tests:"
            && trimmed != "Assertions:"
            && (trimmed.starts_with("Failed asserting")
                || trimmed.contains("Error:")
                || trimmed.contains("Exception:"))
        {
            failures.push(trimmed.to_string());
        }
    }
    if summary.is_empty() && failures.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = if summary.is_empty() {
        "PHPUnit: completed".to_string()
    } else {
        summary
    };
    for failure in failures.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {}", truncate(failure, 120)));
    }
    result
}

/// Degraded parser for Playwright's human-readable line reporter output.
fn filter_playwright_text(output: &str) -> String {
    let clean = strip_ansi(output);
    let summary_re = Regex::new(r"(\d+)\s+(passed|failed|flaky|skipped)").expect("valid regex");
    let duration_re = Regex::new(r"\((\d+(?:\.\d+)?)(ms|s)\)").expect("valid regex");
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    for caps in summary_re.captures_iter(&clean) {
        let count: usize = caps[1].parse().unwrap_or(0);
        match &caps[2] {
            "passed" => passed = count,
            "failed" => failed = count,
            "skipped" => skipped = count,
            _ => {}
        }
    }
    let duration_ms = duration_re.captures(&clean).and_then(|caps| {
        let value: f64 = caps[1].parse().ok()?;
        Some(match &caps[2] {
            "ms" => value as u64,
            _ => (value * 1000.0) as u64,
        })
    });
    let total = passed + failed + skipped;
    if total == 0 {
        return clean.trim().to_string();
    }
    let mut result =
        format!("Playwright: {passed} passed, {failed} failed, {skipped} skipped ({total} total)");
    if let Some(ms) = duration_ms {
        result.push_str(&format!(" in {ms}ms"));
    }
    let failure_re =
        Regex::new(r"[×✗]\s+(.+?)\s*(?:›\s*(.+))?$").expect("valid playwright failure regex");
    let mut shown = 0usize;
    for line in clean.lines() {
        let trimmed = line.trim();
        if let Some(caps) = failure_re.captures(trimmed) {
            let title = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            let file = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
            if title.is_empty() {
                continue;
            }
            result.push_str(&format!("\n  ✗ {title}"));
            if !file.is_empty() {
                result.push_str(&format!(" [{}]", short_path(file)));
            }
            shown += 1;
            if shown >= CAP_WARNINGS {
                break;
            }
        }
    }
    result
}

/// Filter `phpstan` output.
pub(crate) fn filter_phpstan_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut issues = Vec::new();
    let mut summary = None;
    for line in clean.lines() {
        let trimmed = line.trim();
        let normalized = trimmed.strip_prefix("[ERROR]").unwrap_or(trimmed).trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("------") || trimmed.starts_with("Line ") {
            continue;
        }
        if normalized.starts_with("Found ")
            && (normalized.contains("error") || normalized.contains("file"))
        {
            summary = Some(format!("PHPStan: {normalized}"));
            continue;
        }
        if trimmed.contains(": ")
            && trimmed
                .split_whitespace()
                .any(|part| part.chars().all(|ch| ch.is_ascii_digit()))
        {
            issues.push(trimmed.to_string());
        }
    }
    if issues.is_empty() {
        return summary.unwrap_or_else(|| clean.trim().to_string());
    }
    let mut result = summary.unwrap_or_else(|| format!("PHPStan: {} issues", issues.len()));
    for issue in issues.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {}", truncate(issue, 120)));
    }
    result
}

/// Filter `pint` output.
pub(crate) fn filter_pint_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut summary = Vec::new();
    let mut files = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("FAIL") || trimmed.contains("fixed") || trimmed.contains("Done in") {
            summary.push(trimmed.to_string());
        } else if trimmed.ends_with(".php") {
            files.push(trimmed.to_string());
        }
    }
    if summary.is_empty() && files.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = summary.join("\n");
    if !files.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        for file in files.iter().take(CAP_WARNINGS) {
            result.push_str(&format!("{file}\n"));
        }
    }
    result.trim_end().to_string()
}

/// Filter `artisan` output.
pub(crate) fn filter_artisan_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut lines = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("   INFO ")
            || trimmed.starts_with("  ERROR ")
            || trimmed.starts_with("  WARN ")
            || trimmed.starts_with("PASS ")
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("Running ")
            || trimmed.starts_with("Finished ")
        {
            continue;
        }
        if trimmed.contains("PASS")
            || trimmed.contains("FAIL")
            || trimmed.contains("Error")
            || trimmed.contains("Exception")
            || trimmed.contains("Tests:")
        {
            lines.push(trimmed.to_string());
        }
    }
    if lines.is_empty() {
        clean.trim().to_string()
    } else {
        lines.join("\n")
    }
}

// ── psql / aws ──────────────────────────────────────────────────────────

/// Filter psql aligned table output by removing repeated separator rows and
/// capping body rows while preserving headers and row counts.
pub(crate) fn filter_psql_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let separator_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| is_psql_separator(line))
        .map(|(index, _)| index)
        .collect();
    if separator_indices.is_empty() {
        return clean.trim_end().to_string();
    }
    let mut result = Vec::new();
    let mut body_start = 1usize;
    let mut header = vec![lines[0].to_string()];
    if separator_indices.first() == Some(&1) && lines.len() > 2 {
        header.push(lines[1].to_string());
        body_start = 2;
    }
    let footer_start = body_start..lines.len();
    let mut footer = Vec::new();
    let mut body_end = lines.len();
    for (index, line) in lines.iter().enumerate().skip(body_start) {
        if is_psql_row_count(line) {
            body_end = index;
            footer = lines[index..].to_vec();
            break;
        }
    }
    if footer.is_empty() && separator_indices.len() >= 2 {
        let start = separator_indices[1] + 1;
        if start < lines.len() {
            footer = lines[start..].to_vec();
            body_end = separator_indices[1].min(body_end);
        }
    }
    let _ = footer_start;
    let body = &lines[body_start..body_end.min(lines.len())];
    let max_rows = 20usize;
    result.extend(header);
    for row in body.iter().take(max_rows) {
        result.push((*row).to_string());
    }
    if body.len() > max_rows {
        result.push(format!("… +{} more rows", body.len() - max_rows));
    }
    result.extend(footer.into_iter().map(str::to_string));
    result.join("\n")
}

fn is_psql_separator(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|ch| matches!(ch, '-' | '+' | '=' | ' '))
        && trimmed.contains('-')
}

fn is_psql_row_count(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('(')
        && trimmed.ends_with("rows)")
        && trimmed[1..trimmed.len().saturating_sub(1)]
            .split_whitespace()
            .next()
            .is_some_and(|count| count.chars().all(|ch| ch.is_ascii_digit()))
}

/// Filter AWS CLI JSON output: compact JSON, or fold large lists.
pub(crate) fn filter_aws_json_output(output: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(output.trim_start_matches('\u{feff}')) else {
        return output.trim().to_string();
    };
    // Subcommand-specific compact views before falling back to generic folding.
    if let Some(services) = value["services"].as_array() {
        return format_aws_services(services);
    }
    if let Some(dbs) = value["DBInstances"].as_array() {
        return format_aws_rds(dbs);
    }
    if let Some(stacks) = value["StackSummaries"]
        .as_array()
        .or_else(|| value["Stacks"].as_array())
    {
        return format_aws_stacks(stacks);
    }
    if let Some(events) = value["events"].as_array() {
        return format_aws_log_events(events);
    }
    if let Some(reservations) = value["Reservations"].as_array() {
        let instances: Vec<Value> = reservations
            .iter()
            .filter_map(|r| r["Instances"].as_array())
            .flatten()
            .cloned()
            .collect();
        return format_aws_instances(&instances);
    }
    compact_aws_json(&value, 0)
}

fn format_aws_services(services: &[Value]) -> String {
    if services.is_empty() {
        return "aws ecs: No services".to_string();
    }
    let mut lines = Vec::new();
    for service in services.iter().take(20) {
        let name = service["serviceName"].as_str().unwrap_or("?");
        let status = service["status"].as_str().unwrap_or("?");
        let running = service["runningCount"].as_i64().unwrap_or(0);
        let desired = service["desiredCount"].as_i64().unwrap_or(0);
        let launch = service["launchType"].as_str().unwrap_or("?");
        lines.push(format!("  {name} {status} {running}/{desired} ({launch})"));
    }
    let mut result = format!("aws ecs: {} services", services.len());
    for line in &lines {
        result.push('\n');
        result.push_str(line);
    }
    if services.len() > 20 {
        result.push_str(&format!("\n  … +{} more services", services.len() - 20));
    }
    result
}

fn format_aws_rds(dbs: &[Value]) -> String {
    if dbs.is_empty() {
        return "aws rds: No instances".to_string();
    }
    let mut result = format!("aws rds: {} instances", dbs.len());
    for db in dbs.iter().take(20) {
        let name = db["DBInstanceIdentifier"].as_str().unwrap_or("?");
        let engine = db["Engine"].as_str().unwrap_or("?");
        let version = db["EngineVersion"].as_str().unwrap_or("?");
        let class = db["DBInstanceClass"].as_str().unwrap_or("?");
        let status = db["DBInstanceStatus"].as_str().unwrap_or("?");
        let endpoint = db["Endpoint"]["Address"].as_str().unwrap_or("-");
        let port = db["Endpoint"]["Port"].as_i64().unwrap_or(0);
        result.push_str(&format!(
            "\n  {name} {engine} {version} {class} {status} {endpoint}:{port}"
        ));
    }
    if dbs.len() > 20 {
        result.push_str(&format!("\n  … +{} more instances", dbs.len() - 20));
    }
    result
}

fn format_aws_stacks(stacks: &[Value]) -> String {
    if stacks.is_empty() {
        return "aws cloudformation: No stacks".to_string();
    }
    let mut result = format!("aws cloudformation: {} stacks", stacks.len());
    for stack in stacks.iter().take(20) {
        let name = stack["StackName"].as_str().unwrap_or("?");
        let status = stack["StackStatus"].as_str().unwrap_or("?");
        let date = stack["LastUpdatedTime"]
            .as_str()
            .or_else(|| stack["CreationTime"].as_str())
            .unwrap_or("?");
        let short_date = date.split('T').next().unwrap_or(date);
        result.push_str(&format!("\n  {name} {status} {short_date}"));
        if let Some(outputs) = stack["Outputs"].as_array() {
            for output in outputs.iter().take(5) {
                let key = output["OutputKey"].as_str().unwrap_or("?");
                let value = output["OutputValue"].as_str().unwrap_or("?");
                result.push_str(&format!("\n    {key}={value}"));
            }
        }
    }
    if stacks.len() > 20 {
        result.push_str(&format!("\n  … +{} more stacks", stacks.len() - 20));
    }
    result
}

fn format_aws_log_events(events: &[Value]) -> String {
    if events.is_empty() {
        return "aws logs: No events".to_string();
    }
    let mut result = format!("aws logs: {} events", events.len());
    for event in events.iter().take(30) {
        let timestamp = event["timestamp"]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "??:??:??".to_string());
        let message = event["message"].as_str().unwrap_or("").trim_end();
        result.push_str(&format!("\n  {timestamp} {}", truncate(message, 160)));
    }
    if events.len() > 30 {
        result.push_str(&format!("\n  … +{} more events", events.len() - 30));
    }
    result
}

fn format_aws_instances(instances: &[Value]) -> String {
    if instances.is_empty() {
        return "aws ec2: No instances".to_string();
    }
    let mut result = format!("aws ec2: {} instances", instances.len());
    for instance in instances.iter().take(20) {
        let id = instance["InstanceId"].as_str().unwrap_or("?");
        let state = instance["State"]["Name"].as_str().unwrap_or("?");
        let instance_type = instance["InstanceType"].as_str().unwrap_or("?");
        let private_ip = instance["PrivateIpAddress"].as_str().unwrap_or("-");
        result.push_str(&format!("\n  {id} {state} {instance_type} {private_ip}"));
    }
    if instances.len() > 20 {
        result.push_str(&format!("\n  … +{} more instances", instances.len() - 20));
    }
    result
}

fn compact_aws_json(value: &Value, depth: usize) -> String {
    let indent = "  ".repeat(depth);
    match value {
        Value::Array(items) => {
            if items.is_empty() {
                format!("{indent}[]")
            } else if items.len() > 20 {
                let first = compact_aws_json(&items[0], depth + 1);
                format!(
                    "{indent}[{},\n{indent}  … +{} more items]",
                    first.trim_start(),
                    items.len() - 1
                )
            } else {
                let rendered: Vec<String> = items
                    .iter()
                    .map(|item| compact_aws_json(item, depth + 1))
                    .collect();
                format!("{indent}[\n{}\n{indent}]", rendered.join(",\n"))
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                format!("{indent}{{}}")
            } else {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                let rendered: Vec<String> = keys
                    .iter()
                    .take(30)
                    .map(|key| {
                        format!(
                            "{indent}  {key}: {}",
                            compact_aws_json(&map[*key], depth + 1).trim_start()
                        )
                    })
                    .collect();
                let mut out = format!("{indent}{{\n{}\n{indent}}}", rendered.join(",\n"));
                if keys.len() > 30 {
                    out.push_str(&format!("\n{indent}… +{} more keys", keys.len() - 30));
                }
                out
            }
        }
        other => format!("{indent}{}", other),
    }
}

// ── docker / kubectl ────────────────────────────────────────────────────

fn compact_ports(ports: &str) -> String {
    let cleaned = ports.trim();
    if cleaned.is_empty() || cleaned == "-" {
        return "-".to_string();
    }
    let mut tcp: Vec<String> = Vec::new();
    let mut udp: Vec<String> = Vec::new();
    for entry in cleaned.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (port, proto) = match entry.rsplit_once('/') {
            Some((port, proto)) => (port, proto),
            None => (entry, "tcp"),
        };
        if proto.eq_ignore_ascii_case("udp") {
            if !udp.contains(&port.to_string()) {
                udp.push(port.to_string());
            }
        } else if !tcp.contains(&port.to_string()) {
            tcp.push(port.to_string());
        }
    }
    let mut out = tcp.join(",");
    if !udp.is_empty() {
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&udp.join(","));
        out.push_str("/udp");
    }
    if out.is_empty() {
        "-".to_string()
    } else {
        out
    }
}

/// Filter `docker ps` default table output without re-running docker.
pub(crate) fn filter_docker_ps_output(output: &str) -> String {
    let clean = strip_ansi(output);
    // `--format json` emits one JSON object per line (NDJSON).
    if clean.trim_start().starts_with('{') {
        let mut containers = Vec::new();
        for line in clean.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let id = value["ID"]
                .as_str()
                .or_else(|| value["Id"].as_str())
                .unwrap_or("?");
            let image = value["Image"].as_str().unwrap_or("?");
            let names = value["Names"]
                .as_str()
                .or_else(|| value["Name"].as_str())
                .unwrap_or("?");
            let status = value["Status"].as_str().unwrap_or("?");
            let short_image = image.rsplit('/').next().unwrap_or(image);
            let id_short = &id[..id.len().min(12)];
            containers.push(format!(
                "  {id_short} {} ({short_image}) {status}",
                names.split(',').next().unwrap_or(names)
            ));
        }
        if !containers.is_empty() {
            let mut result = format!("[docker] {} containers:", containers.len());
            for line in containers.iter().take(20) {
                result.push('\n');
                result.push_str(line);
            }
            if containers.len() > 20 {
                result.push_str(&format!("\n  … +{} more", containers.len() - 20));
            }
            return result;
        }
    }
    let lines: Vec<&str> = clean
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return "docker ps: No containers".to_string();
    }
    let header = lines[0];
    let header_upper = header.to_uppercase();
    if !header_upper.contains("CONTAINER") || !header_upper.contains("IMAGE") {
        return clean.trim().to_string();
    }
    let mut containers = Vec::new();
    for line in lines.iter().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let id = parts[0];
        let image = parts[1];
        let name = parts[parts.len() - 1];
        let status_index = parts.iter().position(|part| {
            part.starts_with("Up")
                || part.starts_with("Exited")
                || part.starts_with("Created")
                || part.starts_with("Restarting")
                || part.starts_with("Dead")
        });
        let ports_index = parts.iter().position(|part| {
            part.contains('/') || part.contains("->") || part.starts_with("0.0.0.0")
        });
        let status_start = status_index.unwrap_or(2);
        let content_end = parts.len().saturating_sub(1); // exclude name
        let ports_and_after_start = ports_index
            .filter(|idx| *idx > status_start && *idx < content_end)
            .unwrap_or(content_end);
        let status_end = ports_and_after_start.max(status_start);
        let status = if status_end > status_start {
            parts[status_start..status_end].join(" ")
        } else {
            parts[status_start..content_end.min(parts.len())].join(" ")
        };
        let short_image = image.rsplit('/').next().unwrap_or(image);
        let ports = if let Some(index) = ports_index {
            if index < content_end {
                compact_ports(parts[index])
            } else {
                "-".to_string()
            }
        } else {
            "-".to_string()
        };
        containers.push(format!(
            "  {} {} ({}) {} [{}]",
            &id[..id.len().min(12)],
            name,
            short_image,
            status,
            ports
        ));
    }
    if containers.is_empty() {
        return clean.trim().to_string();
    }
    let mut result = format!("[docker] {} containers:", containers.len());
    for line in containers.iter().take(20) {
        result.push('\n');
        result.push_str(line);
    }
    if containers.len() > 20 {
        result.push_str(&format!("\n  … +{} more", containers.len() - 20));
    }
    result
}

/// Compact kubectl JSON output (pods/services/get -o json).
pub(crate) fn filter_kubectl_output(output: &str) -> String {
    let trimmed = output.trim_start_matches('\u{feff}');
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return compact_k8s_json(&value, 0);
    }
    let clean = strip_ansi(output);
    let mut lines = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "NAME"
            || trimmed.starts_with("NAMESPACE")
            || trimmed.starts_with("No resources found")
        {
            lines.push(trimmed.to_string());
            continue;
        }
        if trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            lines.push(trimmed.to_string());
        }
    }
    if lines.is_empty() {
        clean.trim().to_string()
    } else {
        lines.join("\n")
    }
}

fn compact_k8s_json(value: &Value, depth: usize) -> String {
    let indent = "  ".repeat(depth);
    match value {
        Value::Array(items) => {
            if items.is_empty() {
                format!("{indent}[]")
            } else if items.len() > 20 {
                let first = compact_k8s_json(&items[0], depth + 1);
                format!(
                    "{indent}[{},\n{indent}  … +{} more items]",
                    first.trim_start(),
                    items.len() - 1
                )
            } else {
                let rendered: Vec<String> = items
                    .iter()
                    .map(|item| compact_k8s_json(item, depth + 1))
                    .collect();
                format!("{indent}[\n{}\n{indent}]", rendered.join(",\n"))
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                format!("{indent}{{}}")
            } else {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                let mut lines = Vec::new();
                for (index, key) in keys.iter().enumerate() {
                    if index >= 30 {
                        lines.push(format!("{indent}  … +{} more keys", keys.len() - index));
                        break;
                    }
                    let rendered = compact_k8s_json(&map[*key], depth + 1);
                    if rendered.contains('\n') {
                        lines.push(format!("{indent}  {key}:\n{rendered}"));
                    } else {
                        lines.push(format!("{indent}  {key}: {}", rendered.trim()));
                    }
                }
                format!("{indent}{{\n{}\n{indent}}}", lines.join(",\n"))
            }
        }
        other => format!("{indent}{other}"),
    }
}

// ── Scala / sbt ─────────────────────────────────────────────────────────

static SBT_TEST_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"Tests: succeeded (\d+), failed (\d+), canceled (\d+), ignored (\d+), pending (\d+)",
    )
    .expect("valid sbt test summary")
});
static SBT_MUNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[info\] (?:Passed|Failed): Total \d+, Failed (\d+), Errors (\d+), Passed (\d+)")
        .expect("valid munit summary")
});
static SBT_COMPILE_COUNT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[info\] Compiling (\d+) Scala source").expect("valid sbt compile count")
});
static SBT_SUCCESS_TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[success\] Total time: ([\d.]+) ?s").expect("valid sbt success time")
});
static SBT_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[info\] (welcome to sbt|loading |set current project|Updating |Resolved |Fetching |downloading |Done |compiling )",
    )
    .expect("valid sbt noise regex")
});

/// Filter `sbt test` output into summary + bounded failure lines.
pub(crate) fn filter_sbt_test_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut duration = None::<String>;
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut canceled = 0usize;
    let mut ignored = 0usize;
    let mut failures = Vec::new();
    let mut in_failures = false;

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(caps) = SBT_TEST_SUMMARY_RE.captures(trimmed) {
            passed = caps[1].parse().unwrap_or(0);
            failed = caps[2].parse().unwrap_or(0);
            canceled = caps[3].parse().unwrap_or(0);
            ignored = caps[4].parse().unwrap_or(0);
            failures.clear();
            continue;
        }
        if let Some(caps) = SBT_MUNIT_RE.captures(trimmed) {
            failed = caps[1].parse().unwrap_or(0);
            passed = caps[3].parse().unwrap_or(0);
            continue;
        }
        if line.starts_with("Run completed in ") {
            duration = Some(line.trim().to_string());
            continue;
        }
        if trimmed.starts_with("Failed:") || trimmed.starts_with("Suites: completed") {
            continue;
        }
        if trimmed == "*** FAILED ***" || trimmed.contains("*** FAILED ***") {
            in_failures = true;
            if !trimmed.starts_with("***") {
                failures.push(trimmed.to_string());
            }
            continue;
        }
        if in_failures {
            if trimmed.starts_with("Run completed") || trimmed.starts_with("[error]") {
                if trimmed.starts_with("[error]") {
                    failures.push(trimmed.to_string());
                }
            } else if !trimmed.is_empty() && failures.len() < CAP_WARNINGS {
                failures.push(truncate(trimmed, 120));
            }
        }
    }
    if passed == 0 && failed == 0 && canceled == 0 && ignored == 0 {
        return clean.trim().to_string();
    }
    let mut result = format!("sbt test: {passed} passed");
    if failed > 0 {
        result.push_str(&format!(", {failed} failed"));
    }
    if canceled > 0 {
        result.push_str(&format!(", {canceled} canceled"));
    }
    if ignored > 0 {
        result.push_str(&format!(", {ignored} ignored"));
    }
    if let Some(duration) = duration {
        result.push_str(&format!(" ({duration})"));
    }
    for failure in failures.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {failure}"));
    }
    result
}

/// Filter `sbt compile` output into errors + compile summary.
pub(crate) fn filter_sbt_compile_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut compiled = 0usize;
    let mut errors = Vec::new();
    let mut warnings = 0usize;
    let mut elapsed = None::<String>;
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || SBT_NOISE_RE.is_match(trimmed) {
            continue;
        }
        if let Some(caps) = SBT_COMPILE_COUNT_RE.captures(trimmed) {
            compiled += caps[1].parse().unwrap_or(0) as usize;
            continue;
        }
        if let Some(caps) = SBT_SUCCESS_TIME_RE.captures(trimmed) {
            elapsed = Some(format!("{}s", &caps[1]));
            continue;
        }
        if trimmed.starts_with("[error]") {
            errors.push(trimmed.to_string());
        } else if trimmed.starts_with("[warn]") && trimmed.contains("deprecation") {
            warnings += 1;
        }
    }
    if errors.is_empty() && compiled == 0 && elapsed.is_none() {
        return clean.trim().to_string();
    }
    let mut result = if errors.is_empty() {
        format!("sbt compile: success ({compiled} sources)")
    } else {
        format!("sbt compile: {} errors", errors.len())
    };
    if let Some(elapsed) = elapsed {
        result.push_str(&format!(" in {elapsed}"));
    }
    if warnings > 0 {
        result.push_str(&format!(", {warnings} deprecation warnings"));
    }
    for error in errors.iter().take(CAP_ERRORS) {
        result.push_str(&format!("\n  {}", truncate(error, 120)));
    }
    result
}

// ── ESLint ──────────────────────────────────────────────────────────────

/// Filter ESLint JSON output into grouped counts by rule and file.
pub(crate) fn filter_eslint_json(output: &str) -> String {
    let values: Vec<Value> = match serde_json::from_str(output) {
        Ok(values) => values,
        Err(_) => return output.trim().to_string(),
    };
    let mut total_errors = 0usize;
    let mut total_warnings = 0usize;
    let mut by_rule: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut by_file: Vec<(String, usize)> = Vec::new();
    for value in &values {
        let file = value
            .get("filePath")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let mut count = 0usize;
        if let Some(messages) = value.get("messages").and_then(|v| v.as_array()) {
            for message in messages {
                count += 1;
                match message.get("severity").and_then(|v| v.as_u64()) {
                    Some(2) => total_errors += 1,
                    _ => total_warnings += 1,
                }
                if let Some(rule) = message.get("ruleId").and_then(|v| v.as_str()) {
                    *by_rule.entry(rule.to_string()).or_insert(0) += 1;
                }
            }
        }
        if count > 0 {
            by_file.push((file.to_string(), count));
        }
    }
    if total_errors == 0 && total_warnings == 0 {
        return "ESLint: No issues found".to_string();
    }
    by_file.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut result = format!(
        "ESLint: {total_errors} errors, {total_warnings} warnings in {} files",
        by_file.len()
    );
    let mut rules: Vec<_> = by_rule.into_iter().collect();
    rules.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    if !rules.is_empty() {
        result.push_str("\nTop rules:");
        for (rule, count) in rules.iter().take(CAP_WARNINGS) {
            result.push_str(&format!("\n  {rule} ({count}x)"));
        }
    }
    for (file, count) in by_file.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {} ({count} issues)", short_path(file)));
    }
    if by_file.len() > CAP_WARNINGS {
        result.push_str(&format!(
            "\n  … +{} more files",
            by_file.len() - CAP_WARNINGS
        ));
    }
    result
}

fn short_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    if !path.starts_with('/') {
        return path;
    }
    if let Some(pos) = path.rfind("/src/") {
        return format!("src/{}", &path[pos + 5..]);
    }
    if let Some(pos) = path.rfind("/tests/") {
        return format!("tests/{}", &path[pos + 7..]);
    }
    path.rsplit('/').next().unwrap_or(&path).to_string()
}

// ── GitHub CLI / GitLab CLI ──────────────────────────────────────────────

fn gh_state_icon(state: &str) -> &'static str {
    match state {
        "OPEN" | "open" | "opened" | "OPENED" => "[open]",
        "MERGED" | "merged" => "[merged]",
        "CLOSED" | "closed" => "[closed]",
        _ => "[unknown]",
    }
}

/// Format `gh pr list --json number,title,state,author` output if the caller
/// already requested JSON. Returns the original text when it is not JSON.
pub(crate) fn filter_gh_pr_list(output: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(output.trim_start_matches('\u{feff}')) else {
        return output.trim().to_string();
    };
    let Some(prs) = json.as_array() else {
        return output.trim().to_string();
    };
    if prs.is_empty() {
        return "No Pull Requests".to_string();
    }
    let mut lines = Vec::new();
    for pr in prs {
        let number = pr["number"].as_i64().unwrap_or(0);
        let title = pr["title"].as_str().unwrap_or("???");
        let state = pr["state"].as_str().unwrap_or("???");
        let author = pr["author"]["login"].as_str().unwrap_or("???");
        lines.push(format!(
            "  {} #{} {} ({})",
            gh_state_icon(state),
            number,
            truncate(title, 60),
            author
        ));
    }
    let mut result = format!("Pull Requests ({})", lines.len());
    for line in lines.iter().take(CAP_WARNINGS) {
        result.push('\n');
        result.push_str(line);
    }
    if lines.len() > CAP_WARNINGS {
        result.push_str(&format!("\n  … +{} more", lines.len() - CAP_WARNINGS));
    }
    result
}

/// Format `gh issue list --json number,title,state` output if already JSON.
pub(crate) fn filter_gh_issue_list(output: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(output.trim_start_matches('\u{feff}')) else {
        return output.trim().to_string();
    };
    let Some(issues) = json.as_array() else {
        return output.trim().to_string();
    };
    if issues.is_empty() {
        return "No Issues".to_string();
    }
    let mut lines = Vec::new();
    for issue in issues {
        let number = issue["number"].as_i64().unwrap_or(0);
        let title = issue["title"].as_str().unwrap_or("???");
        let state = issue["state"].as_str().unwrap_or("???");
        lines.push(format!(
            "  {} #{} {}",
            gh_state_icon(state),
            number,
            truncate(title, 60)
        ));
    }
    let mut result = format!("Issues ({})", lines.len());
    for line in lines.iter().take(CAP_WARNINGS) {
        result.push('\n');
        result.push_str(line);
    }
    if lines.len() > CAP_WARNINGS {
        result.push_str(&format!("\n  … +{} more", lines.len() - CAP_WARNINGS));
    }
    result
}

/// Format `gh run list --json databaseId,name,status,conclusion` output.
pub(crate) fn filter_gh_run_list(output: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(output.trim_start_matches('\u{feff}')) else {
        return output.trim().to_string();
    };
    let Some(runs) = json.as_array() else {
        return output.trim().to_string();
    };
    if runs.is_empty() {
        return "No Workflow Runs".to_string();
    }
    let mut result = format!("Workflow Runs ({})", runs.len());
    for run in runs.iter().take(CAP_WARNINGS) {
        let id = run["databaseId"].as_i64().unwrap_or(0);
        let name = run["name"].as_str().unwrap_or("???");
        let status = run["status"].as_str().unwrap_or("???");
        let conclusion = run["conclusion"].as_str().unwrap_or("");
        let icon = match conclusion {
            "success" => "[ok]",
            "failure" => "[FAIL]",
            "cancelled" => "[X]",
            _ if status == "in_progress" => "[time]",
            _ => "[pending]",
        };
        result.push_str(&format!("\n  {} {} [{}]", icon, truncate(name, 50), id));
    }
    if runs.len() > CAP_WARNINGS {
        result.push_str(&format!("\n  … +{} more", runs.len() - CAP_WARNINGS));
    }
    result
}

/// Format `gh pr status` / `gh run view` plain text output conservatively.
pub(crate) fn filter_gh_status_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut lines = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("Current branch")
            || trimmed.contains("Created by you")
            || trimmed.contains("Requesting a review")
            || trimmed.contains("Checks")
            || trimmed.contains("Status:")
            || trimmed.contains("Conclusion:")
            || trimmed.contains("JOBS")
            || trimmed.contains("[FAIL]")
            || trimmed.contains("fail")
        {
            lines.push(trimmed.to_string());
        }
    }
    if lines.is_empty() {
        clean.trim().to_string()
    } else {
        lines.join("\n")
    }
}

/// Format `glab mr list` / `glab issue list` JSON or table output.
pub(crate) fn filter_glab_list_output(output: &str) -> String {
    let trimmed = output.trim_start_matches('\u{feff}');
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(items) = value.as_array() {
            if items.is_empty() {
                return "No items".to_string();
            }
            let mut lines = Vec::new();
            for item in items {
                let id = item["iid"]
                    .as_i64()
                    .or_else(|| item["id"].as_i64())
                    .unwrap_or(0);
                let title = item["title"].as_str().unwrap_or("???");
                let state = item["state"].as_str().unwrap_or("???");
                lines.push(format!(
                    "  {} !{} {}",
                    gh_state_icon(state),
                    id,
                    truncate(title, 60)
                ));
            }
            let mut result = format!("Items ({})", lines.len());
            for line in lines.iter().take(CAP_WARNINGS) {
                result.push('\n');
                result.push_str(line);
            }
            if lines.len() > CAP_WARNINGS {
                result.push_str(&format!("\n  … +{} more", lines.len() - CAP_WARNINGS));
            }
            return result;
        }
    }
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.len() > 30 {
        let mut result = lines[..30].join("\n");
        result.push_str(&format!("\n… +{} more lines", lines.len() - 30));
        result
    } else {
        lines.join("\n")
    }
}
// ── bun ─────────────────────────────────────────────────────────────────

/// Filter `bun install`/`bun add`/`bun remove` output.
pub(crate) fn filter_bun_pkg(output: &str) -> String {
    let cleaned = strip_ansi(output);
    let mut result = Vec::new();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "Resolving dependencies" || trimmed.starts_with("Resolved, downloaded") {
            continue;
        }
        if (trimmed.starts_with("bun install v")
            || trimmed.starts_with("bun add v")
            || trimmed.starts_with("bun remove v"))
            && trimmed.split_whitespace().count() <= 4
        {
            continue;
        }
        result.push(line);
    }
    if result.is_empty() {
        "ok".to_string()
    } else {
        result.join("\n")
    }
}

/// Filter `bun pm ls` output: JSON, tree rows, or bounded text fallback.
pub(crate) fn filter_bun_pm_ls(output: &str) -> String {
    if let Ok(map) = serde_json::from_str::<serde_json::Map<String, Value>>(output) {
        let mut entries = Vec::new();
        for (name, pkg) in &map {
            let version = pkg["version"].as_str().unwrap_or("?");
            entries.push(format!("{name}@{version}"));
        }
        entries.sort();
        if !entries.is_empty() {
            return format!("{} deps\n{}", entries.len(), entries.join("\n"));
        }
    }
    let cleaned = strip_ansi(output);
    let tree: Vec<&str> = cleaned
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with('\u{251c}')
                || trimmed.starts_with('\u{2514}')
                || trimmed.starts_with('\u{2502}')
        })
        .map(|line| {
            line.trim_start_matches(['\u{251c}', '\u{2514}', '\u{2502}', '\u{2500}', ' '])
                .trim_end()
        })
        .filter(|entry| !entry.is_empty())
        .collect();
    if !tree.is_empty() {
        let mut entries = tree;
        entries.sort_unstable();
        entries.dedup();
        return format!("{} deps\n{}", entries.len(), entries.join("\n"));
    }
    let lines: Vec<&str> = cleaned
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    truncate(&lines.join("\n"), 500)
}

/// Filter `curl` output conservatively: JSON/binary/short bodies pass through;
/// only long non-JSON text responses are condensed.
pub(crate) fn filter_curl_output(output: &str) -> String {
    let trimmed = output.trim();
    let looks_like_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('"') && trimmed.ends_with('"'));
    if looks_like_json || trimmed.len() < 500 {
        return trimmed.to_string();
    }
    let mut end = 500usize.min(output.len());
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes total)", &output[..end], output.len())
}

// ── sqlfluff ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct SqlfluffFile {
    #[serde(default)]
    filepath: String,
    #[serde(default)]
    violations: Vec<SqlfluffViolation>,
}

#[derive(Debug, Deserialize)]
struct SqlfluffViolation {
    #[serde(default)]
    line_no: Option<u64>,
    #[serde(default)]
    line_pos: Option<u64>,
    #[serde(default)]
    code: String,
    #[serde(default)]
    description: String,
}

/// Filter `sqlfluff lint --format json` output.
pub(crate) fn filter_sqlfluff_lint_json(output: &str) -> String {
    let Ok(files) = serde_json::from_str::<Vec<SqlfluffFile>>(output) else {
        return output.trim().to_string();
    };
    let total: usize = files.iter().map(|file| file.violations.len()).sum();
    if total == 0 {
        return "SQLFluff: No violations found".to_string();
    }
    let mut by_rule: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for file in &files {
        for violation in &file.violations {
            *by_rule.entry(violation.code.clone()).or_insert(0) += 1;
        }
    }
    let mut rules: Vec<_> = by_rule.into_iter().collect();
    rules.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut result = format!("SQLFluff: {total} violations in {} files", files.len());
    result.push_str("\nTop rules:");
    for (code, count) in rules.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {code} ({count}x)"));
    }
    let mut offending: Vec<(&SqlfluffFile, usize)> = files
        .iter()
        .map(|file| (file, file.violations.len()))
        .filter(|(_, count)| *count > 0)
        .collect();
    offending.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.filepath.cmp(&b.0.filepath)));
    for (file, count) in offending.iter().take(CAP_WARNINGS) {
        result.push_str(&format!(
            "\n  {} ({count} violations)",
            short_path(&file.filepath)
        ));
    }
    if let Some((file, _)) = offending.first() {
        let mut shown = 0usize;
        for violation in file.violations.iter().take(5) {
            let location = match (violation.line_no, violation.line_pos) {
                (Some(line), Some(col)) => format!("{}:{line}:{col}", short_path(&file.filepath)),
                (Some(line), None) => format!("{}:{line}", short_path(&file.filepath)),
                _ => short_path(&file.filepath),
            };
            result.push_str(&format!(
                "\n  {} {} {}",
                location,
                violation.code,
                truncate(violation.description.trim(), 80)
            ));
            shown += 1;
        }
        if file.violations.len() > shown {
            result.push_str(&format!(
                "\n  … +{} more in {}",
                file.violations.len() - shown,
                short_path(&file.filepath)
            ));
        }
    }
    result
}

// ── Prisma ──────────────────────────────────────────────────────────────

fn extract_first_number(line: &str) -> Option<usize> {
    line.split_whitespace().find_map(|word| word.parse().ok())
}

/// Filter `prisma generate` output.
pub(crate) fn filter_prisma_generate(output: &str) -> String {
    let mut models = 0usize;
    let mut enums = 0usize;
    let mut types = 0usize;
    let mut output_path = String::new();
    for line in output.lines() {
        if line.contains('█')
            || line.contains('▀')
            || line.contains('▄')
            || line.contains('┌')
            || line.contains('└')
            || line.contains('│')
        {
            continue;
        }
        if line.contains("model") && line.contains("generated") {
            if let Some(num) = extract_first_number(line) {
                models = num;
            }
        }
        if line.contains("enum") {
            if let Some(num) = extract_first_number(line) {
                enums = num;
            }
        }
        if line.contains("type") {
            if let Some(num) = extract_first_number(line) {
                types = num;
            }
        }
        if line.contains("node_modules") && line.contains("@prisma") {
            output_path = line.trim().to_string();
        }
    }
    let mut result = String::from("Prisma Client generated");
    if models > 0 || enums > 0 || types > 0 {
        result.push_str(&format!(
            "\n  • {models} models, {enums} enums, {types} types"
        ));
    }
    if !output_path.is_empty() {
        result.push_str("\n  • Output: node_modules/@prisma/client");
    }
    result
}

/// Filter `prisma migrate status` output.
pub(crate) fn filter_prisma_migrate_status(output: &str) -> String {
    let mut applied = 0usize;
    let mut pending = 0usize;
    let mut latest = String::new();
    for line in output.lines() {
        let lower = line.to_lowercase();
        if lower.contains("applied") {
            applied += 1;
            if latest.is_empty() {
                if let Some(position) = line.find("202") {
                    let end = line[position..]
                        .find(char::is_whitespace)
                        .unwrap_or(line.len() - position);
                    latest = line[position..position + end].to_string();
                }
            }
        }
        if lower.contains("pending") || lower.contains("unapplied") {
            pending += 1;
        }
    }
    let mut result = format!("Migrations: {applied} applied, {pending} pending");
    if !latest.is_empty() {
        result.push_str(&format!("\nLatest: {latest}"));
    }
    result
}

/// Filter `prisma migrate deploy` output.
pub(crate) fn filter_prisma_migrate_deploy(output: &str) -> String {
    let mut deployed = 0usize;
    let mut errors = Vec::new();
    for line in output.lines() {
        if line.contains("applied") || line.contains('✓') {
            deployed += 1;
        }
        if line.to_lowercase().contains("error") {
            errors.push(line.trim().to_string());
        }
    }
    if errors.is_empty() {
        format!("{deployed} migration(s) deployed")
    } else {
        let mut result = String::from("[FAIL] Deployment failed:");
        for error in errors.iter().take(5) {
            result.push_str(&format!("\n  {}", truncate(error, 150)));
        }
        result
    }
}

/// Filter `prisma db push` output.
pub(crate) fn filter_prisma_db_push(output: &str) -> String {
    let mut tables = 0usize;
    let mut columns = 0usize;
    let mut dropped = 0usize;
    for line in output.lines() {
        if line.contains("CREATE TABLE") {
            tables += 1;
        }
        if line.contains("ALTER") || line.contains("ADD COLUMN") {
            columns += 1;
        }
        if line.contains("DROP") {
            dropped += 1;
        }
    }
    let mut result = String::from("Schema pushed to database");
    if tables > 0 || columns > 0 || dropped > 0 {
        result.push_str(&format!(
            "\n  + {tables} tables, ~ {columns} columns, - {dropped} dropped"
        ));
    }
    result
}

// ── uv run ──────────────────────────────────────────────────────────────

/// Filter `uv run` output: trim long output and fold tracebacks/error blocks.
pub(crate) fn filter_uv_run_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean.lines().collect();
    if lines.len() <= 50 && clean.len() <= 8000 {
        return clean.trim().to_string();
    }
    let mut selected: Vec<String> = Vec::new();
    for line in &lines {
        let trimmed = line.trim();
        if trimmed.starts_with("Traceback (most recent call last):")
            || trimmed.starts_with("File \"")
            || trimmed.starts_with("Error:")
            || trimmed.starts_with("Exception:")
            || trimmed.starts_with("error[")
            || trimmed.starts_with("error:")
            || trimmed.contains("panicked at")
        {
            selected.push(truncate(trimmed, 200));
        }
    }
    if selected.is_empty() {
        if lines.len() <= 50 {
            return clean.trim().to_string();
        }
        let head = 25.min(lines.len());
        let tail = 25.min(lines.len());
        let mut out = lines[..head].join("\n");
        out.push_str(&format!(
            "\n... ({} lines omitted)\n",
            lines.len() - head - tail
        ));
        out.push_str(&lines[lines.len() - tail..].join("\n"));
        return out.trim().to_string();
    }
    let mut result = selected.join("\n");
    result.push_str(&format!(
        "\n... ({} full lines were omitted)",
        lines.len().saturating_sub(selected.len())
    ));
    result
}

// ── wget ────────────────────────────────────────────────────────────────

/// Filter wget progress output while keeping failure diagnostics.
pub(crate) fn filter_wget_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut result = Vec::new();
    let mut interesting = false;
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("%") && (trimmed.contains("==>") || trimmed.contains("...")) {
            interesting = true;
            continue;
        }
        if trimmed.starts_with("--")
            || trimmed.starts_with("Saving to")
            || trimmed.starts_with("Sauvegarde en")
        {
            continue;
        }
        if trimmed.starts_with("HTTP request sent")
            || trimmed.starts_with("Resolving ")
            || trimmed.starts_with("Connecting to ")
            || trimmed.starts_with("Length:")
        {
            continue;
        }
        if trimmed.contains("ERROR")
            || trimmed.contains("failed")
            || trimmed.contains("404")
            || trimmed.contains("403")
            || trimmed.contains("saved")
            || trimmed.contains("Saving")
            || trimmed.starts_with("Error")
        {
            result.push(truncate(trimmed, 120));
        }
    }
    if result.is_empty() {
        if interesting {
            return "ok".to_string();
        }
        return clean.trim().to_string();
    }
    result.join("\n")
}

// ── golangci-lint ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct GolangciPosition {
    #[serde(rename = "Filename")]
    filename: String,
    #[serde(rename = "Line", default)]
    line: usize,
}

#[derive(Debug, Deserialize)]
struct GolangciIssue {
    #[serde(rename = "FromLinter", default)]
    from_linter: String,
    #[serde(rename = "Text", default)]
    text: String,
    #[serde(rename = "Pos")]
    pos: GolangciPosition,
}

#[derive(Debug, Deserialize)]
struct GolangciReport {
    #[serde(rename = "Issues", default)]
    issues: Vec<GolangciIssue>,
}

/// Filter `golangci-lint run --out-format=json`/v2 JSON output.
pub(crate) fn filter_golangci_json(output: &str) -> String {
    let json = output
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or(output);
    let Ok(report) = serde_json::from_str::<GolangciReport>(json) else {
        return output.trim().to_string();
    };
    if report.issues.is_empty() {
        return "golangci-lint: No issues found".to_string();
    }
    let mut by_linter: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut by_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for issue in &report.issues {
        *by_linter.entry(issue.from_linter.clone()).or_insert(0) += 1;
        *by_file.entry(issue.pos.filename.clone()).or_insert(0) += 1;
    }
    let mut linters: Vec<_> = by_linter.into_iter().collect();
    linters.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut files: Vec<_> = by_file.into_iter().collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut result = format!(
        "golangci-lint: {} issues in {} files",
        report.issues.len(),
        files.len()
    );
    result.push_str("\nTop linters:");
    for (linter, count) in linters.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {linter} ({count}x)"));
    }
    result.push_str("\nTop files:");
    for (file, count) in files.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  {} ({count} issues)", short_path(file)));
        for (shown, issue) in report
            .issues
            .iter()
            .filter(|issue| &issue.pos.filename == file)
            .enumerate()
        {
            if shown >= 3 {
                break;
            }
            result.push_str(&format!(
                "\n    L{} {}: {}",
                issue.pos.line,
                issue.from_linter,
                truncate(issue.text.trim(), 80)
            ));
        }
    }
    result
}

// ── Playwright ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct PlaywrightStats {
    #[serde(default)]
    expected: usize,
    #[serde(default)]
    unexpected: usize,
    #[serde(default)]
    skipped: usize,
    #[serde(default)]
    duration: f64,
}

#[derive(Debug, Deserialize)]
struct PlaywrightSuite {
    #[serde(default)]
    title: String,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    specs: Vec<PlaywrightSpec>,
    #[serde(default)]
    suites: Vec<PlaywrightSuite>,
}

#[derive(Debug, Deserialize)]
struct PlaywrightSpec {
    #[serde(default)]
    title: String,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    tests: Vec<PlaywrightExecution>,
}

#[derive(Debug, Deserialize)]
struct PlaywrightExecution {
    #[serde(default)]
    status: String,
    #[serde(default)]
    results: Vec<PlaywrightAttempt>,
}

#[derive(Debug, Deserialize)]
struct PlaywrightAttempt {
    #[serde(default)]
    status: String,
    #[serde(default)]
    errors: Vec<PlaywrightError>,
}

#[derive(Debug, Deserialize)]
struct PlaywrightError {
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct PlaywrightJson {
    stats: PlaywrightStats,
    #[serde(default)]
    suites: Vec<PlaywrightSuite>,
}

fn collect_playwright_failures(
    suites: &[PlaywrightSuite],
    failures: &mut Vec<(String, String, String)>,
) {
    for suite in suites {
        let file = suite.file.clone().unwrap_or_else(|| suite.title.clone());
        for spec in &suite.specs {
            if !spec.ok {
                let message = spec
                    .tests
                    .iter()
                    .find(|test| test.status == "unexpected")
                    .and_then(|test| {
                        test.results
                            .iter()
                            .find(|result| result.status == "failed" || result.status == "timedOut")
                    })
                    .and_then(|attempt| attempt.errors.first())
                    .map(|error| error.message.clone())
                    .unwrap_or_else(|| "Test failed".to_string());
                failures.push((spec.title.clone(), file.clone(), message));
            }
        }
        collect_playwright_failures(&suite.suites, failures);
    }
}

/// Filter Playwright `--reporter=json` output when the caller already requested it.
pub(crate) fn filter_playwright_json(output: &str) -> String {
    if let Ok(json) = serde_json::from_str::<PlaywrightJson>(output.trim_start_matches('\u{feff}'))
    {
        return format_playwright_json(&json);
    }
    filter_playwright_text(output)
}

fn format_playwright_json(json: &PlaywrightJson) -> String {
    let mut failures = Vec::new();
    collect_playwright_failures(&json.suites, &mut failures);
    let total = json.stats.expected + json.stats.unexpected + json.stats.skipped;
    let mut result = format!(
        "Playwright: {} passed, {} failed, {} skipped ({} total)",
        json.stats.expected, json.stats.unexpected, json.stats.skipped, total
    );
    if json.stats.duration > 0.0 {
        result.push_str(&format!(" in {}ms", json.stats.duration as u64));
    }
    for (title, file, message) in failures.iter().take(CAP_WARNINGS) {
        result.push_str(&format!("\n  ✗ {} [{}]", title, short_path(file)));
        if !message.is_empty() {
            let first_line = message.lines().next().unwrap_or("");
            result.push_str(&format!("\n    {}", truncate(first_line, 100)));
        }
    }
    if failures.len() > CAP_WARNINGS {
        result.push_str(&format!(
            "
  … +{} more failures",
            failures.len() - CAP_WARNINGS
        ));
    }
    result
}

// ── docker compose ───────────────────────────────────────────────────────

/// Filter `docker compose ps --format` tab-separated output.
pub(crate) fn filter_compose_ps(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return "[compose] 0 services".to_string();
    }
    let mut entries = Vec::new();
    for line in &lines {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 4 {
            continue;
        }
        let name = parts[0];
        let image = parts[1];
        let status = parts[2];
        let ports = parts[3];
        let short_image = image.rsplit('/').next().unwrap_or(image);
        let port_str = if ports.trim().is_empty() {
            String::new()
        } else {
            let compact = compact_ports(ports.trim());
            if compact == "-" {
                String::new()
            } else {
                format!(" [{compact}]")
            }
        };
        entries.push(format!("  {name} ({short_image}) {status}{port_str}"));
    }
    if entries.is_empty() {
        return output.trim().to_string();
    }
    let mut result = format!("[compose] {} services:", lines.len());
    for line in entries.iter().take(20) {
        result.push('\n');
        result.push_str(line);
    }
    if entries.len() > 20 {
        result.push_str(&format!("\n  … +{} more", entries.len() - 20));
    }
    result
}

/// Filter `docker compose logs` output by deduplicating repeated lines.
pub(crate) fn filter_compose_logs(output: &str) -> String {
    if output.trim().is_empty() {
        return "[compose] No logs".to_string();
    }
    let clean = strip_ansi(output);
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    let mut skipped = 0usize;
    for line in clean.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let normalized = line.trim();
        if seen.insert(normalized.to_string()) {
            lines.push(normalized.to_string());
        } else {
            skipped += 1;
        }
    }
    let mut result = format!("[compose] Logs: {} lines", lines.len());
    for (index, line) in lines.iter().take(30).enumerate() {
        result.push('\n');
        result.push_str(&format!("{index}: {}", truncate(line, 160)));
    }
    if lines.len() > 30 {
        result.push_str(&format!("\n  … +{} more lines", lines.len() - 30));
    }
    if skipped > 0 {
        result.push_str(&format!("\n  ({skipped} duplicate lines removed)"));
    }
    result
}

/// Filter `docker compose build` progress output.
pub(crate) fn filter_compose_build(output: &str) -> String {
    if output.trim().is_empty() {
        return "[compose] Build: no output".to_string();
    }
    let clean = strip_ansi(output);
    let mut result = String::new();
    if let Some(line) = clean
        .lines()
        .find(|line| line.contains("Building") && line.contains("FINISHED"))
    {
        result.push_str(&format!("[compose] {}\n", line.trim()));
    } else if let Some(line) = clean.lines().find(|line| line.contains("Building")) {
        result.push_str(&format!("[compose] {}\n", line.trim()));
    } else {
        result.push_str("[compose] Build:\n");
    }
    let mut services: Vec<String> = Vec::new();
    for line in clean.lines() {
        if let (Some(start), Some(end)) = (line.find('['), line.find(']')) {
            if end > start + 1 {
                let bracket = &line[start + 1..end];
                let service = bracket.split_whitespace().next().unwrap_or("");
                if !service.is_empty()
                    && service != "+"
                    && !services.iter().any(|existing| existing == service)
                {
                    services.push(service.to_string());
                }
            }
        }
    }
    if !services.is_empty() {
        result.push_str(&format!("  Services: {}\n", services.join(", ")));
    }
    let steps = clean
        .lines()
        .filter(|line| line.trim_start().starts_with("=> "))
        .count();
    if steps > 0 {
        result.push_str(&format!("  Steps: {steps}"));
    }
    result.trim_end().to_string()
}

// ── kubectl pods / services ──────────────────────────────────────────────

/// Format `kubectl get pods -o json` output.
pub(crate) fn filter_kubectl_pods(output: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(output.trim_start_matches('\u{feff}')) else {
        return output.trim().to_string();
    };
    let Some(pods) = json["items"].as_array().filter(|items| !items.is_empty()) else {
        return "No pods found".to_string();
    };
    let (mut running, mut pending, mut failed, mut restarts) = (0usize, 0usize, 0usize, 0i64);
    let mut issues = Vec::new();
    for pod in pods {
        let ns = pod["metadata"]["namespace"].as_str().unwrap_or("-");
        let name = pod["metadata"]["name"].as_str().unwrap_or("-");
        let phase = pod["status"]["phase"].as_str().unwrap_or("Unknown");
        if let Some(containers) = pod["status"]["containerStatuses"].as_array() {
            for container in containers {
                restarts += container["restartCount"].as_i64().unwrap_or(0);
            }
        }
        match phase {
            "Running" => running += 1,
            "Pending" => {
                pending += 1;
                issues.push(format!("{ns}/{name} Pending"));
            }
            "Failed" | "Error" => {
                failed += 1;
                issues.push(format!("{ns}/{name} {phase}"));
            }
            _ => {
                if let Some(containers) = pod["status"]["containerStatuses"].as_array() {
                    for container in containers {
                        if let Some(reason) = container["state"]["waiting"]["reason"].as_str() {
                            if reason.contains("CrashLoop") || reason.contains("Error") {
                                failed += 1;
                                issues.push(format!("{ns}/{name} {reason}"));
                            }
                        }
                    }
                }
            }
        }
    }
    let mut parts = Vec::new();
    if running > 0 {
        parts.push(running.to_string());
    }
    if pending > 0 {
        parts.push(format!("{pending} pending"));
    }
    if failed > 0 {
        parts.push(format!("{failed} [x]"));
    }
    if restarts > 0 {
        parts.push(format!("{restarts} restarts"));
    }
    let mut result = format!("{} pods: {}", pods.len(), parts.join(", "));
    if !issues.is_empty() {
        result.push_str("\n[warn] Issues:");
        for issue in issues.iter().take(CAP_WARNINGS) {
            result.push_str(&format!("\n  {issue}"));
        }
        if issues.len() > CAP_WARNINGS {
            result.push_str(&format!("\n  … +{} more", issues.len() - CAP_WARNINGS));
        }
    }
    result
}

/// Format `kubectl get services -o json` output.
pub(crate) fn filter_kubectl_services(output: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(output.trim_start_matches('\u{feff}')) else {
        return output.trim().to_string();
    };
    let Some(services) = json["items"].as_array().filter(|items| !items.is_empty()) else {
        return "No services found".to_string();
    };
    let mut result = format!("{} services:", services.len());
    for service in services.iter().take(CAP_WARNINGS) {
        let ns = service["metadata"]["namespace"].as_str().unwrap_or("-");
        let name = service["metadata"]["name"].as_str().unwrap_or("-");
        let service_type = service["spec"]["type"].as_str().unwrap_or("-");
        let ports: Vec<String> = service["spec"]["ports"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|port| {
                        let p = port["port"].as_i64().unwrap_or(0);
                        let target = port["targetPort"]
                            .as_i64()
                            .or_else(|| port["targetPort"].as_str().and_then(|s| s.parse().ok()))
                            .unwrap_or(p);
                        if p == target {
                            format!("{p}")
                        } else {
                            format!("{p}→{target}")
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        result.push_str(&format!(
            "\n  {ns}/{name} {service_type} [{}]",
            ports.join(",")
        ));
    }
    if services.len() > CAP_WARNINGS {
        result.push_str(&format!("\n  … +{} more", services.len() - CAP_WARNINGS));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotnet_build_keeps_diagnostics_and_summary() {
        let output = "Determining projects to restore...\nRestored a.csproj\nsrc/A.cs(10,5): error CS1002: ; expected\nBuild FAILED.\n    1 Error(s)\nTime Elapsed 00:00:01.23\n";
        let filtered = filter_dotnet_build_output(output);
        assert!(filtered.contains("Build FAILED"));
        assert!(filtered.contains("error CS1002") || filtered.contains("CS1002"));
        assert!(!filtered.contains("Determining projects"));
    }

    #[test]
    fn dotnet_test_summary() {
        let output = "Passed!  - Failed:     0, Passed:    12, Skipped:     2, Total:    14\n";
        let filtered = filter_dotnet_test_output(output);
        assert!(filtered.contains("DotNet test: 12"));
        assert!(filtered.contains("2 skipped"));
    }

    #[test]
    fn maven_build_and_failure() {
        let ok = "[INFO] Building app\n[INFO] BUILD SUCCESS\n[INFO] Total time: 2.1 s\n";
        assert!(filter_mvn_output(ok).contains("BUILD SUCCESS"));
        let fail = "[ERROR] COMPILATION ERROR :\n[ERROR] /a.java:[1,2] cannot find symbol\nBUILD FAILURE\n";
        let filtered = filter_mvn_output(fail);
        assert!(filtered.contains("BUILD FAILURE"));
        assert!(filtered.contains("cannot find symbol"));
    }

    #[test]
    fn phpunit_and_phpstan_and_pint() {
        let phpunit = "PHPUnit 10\n...\nTime: 00:00.100, Memory: 6.00 MB\n\nOK (5 tests, 10 assertions)\nTests: 5, Assertions: 10.\n";
        assert!(filter_phpunit_output(phpunit).contains("PHPUnit"));

        let phpstan = " ------ --------- ----------------------------------\n Line   src/A.php\n ------ --------- ----------------------------------\n 10     Invalid type\n ------ --------- ----------------------------------\n [ERROR] Found 1 error\n";
        let filtered = filter_phpstan_output(phpstan);
        assert!(filtered.contains("PHPStan"));

        let pint = "FAIL  app/a.php\n  fixed: spacing\nDone in 0.2s\n";
        let filtered = filter_pint_output(pint);
        assert!(filtered.contains("Done in"));
    }

    #[test]
    fn psql_table_compacts_rows() {
        let mut table = String::from(" id | name\n----+------\n");
        for index in 0..30 {
            table.push_str(&format!("{index:>3} | row-{index}\n"));
        }
        table.push_str("(30 rows)\n");
        let filtered = filter_psql_output(&table);
        assert!(filtered.contains("id | name"));
        assert!(filtered.contains("more rows"));
        assert!(filtered.contains("(30 rows)"));
    }

    #[test]
    fn aws_json_is_compacted() {
        let output =
            r#"{"Reservations":[{"Instances":[{"InstanceId":"i-1"},{"InstanceId":"i-2"}]}]}"#;
        let filtered = filter_aws_json_output(output);
        assert!(filtered.contains("aws ec2: 2 instances"));
        assert!(filtered.contains("i-1"));
        assert!(filtered.contains("i-2"));
    }

    #[test]
    fn aws_subcommand_specific_formatters() {
        let ecs = r#"{"services":[{"serviceName":"api","status":"ACTIVE","runningCount":2,"desiredCount":3,"launchType":"FARGATE"}]}"#;
        let filtered = filter_aws_json_output(ecs);
        assert!(filtered.contains("aws ecs: 1 services"));
        assert!(filtered.contains("api ACTIVE 2/3 (FARGATE)"));

        let rds = r#"{"DBInstances":[{"DBInstanceIdentifier":"db1","Engine":"postgres","EngineVersion":"15","DBInstanceClass":"db.t3.micro","DBInstanceStatus":"available","Endpoint":{"Address":"db.local","Port":5432}}]}"#;
        let filtered = filter_aws_json_output(rds);
        assert!(filtered.contains("aws rds: 1 instances"));
        assert!(filtered.contains("db1 postgres 15 db.t3.micro available db.local:5432"));

        let stacks = r#"{"StackSummaries":[{"StackName":"prod","StackStatus":"CREATE_COMPLETE","CreationTime":"2024-01-01T00:00:00Z"}]}"#;
        let filtered = filter_aws_json_output(stacks);
        assert!(filtered.contains("aws cloudformation: 1 stacks"));
        assert!(filtered.contains("prod CREATE_COMPLETE 2024-01-01"));

        let logs = r#"{"events":[{"timestamp":1700000000000,"message":"hello world"}]}"#;
        let filtered = filter_aws_json_output(logs);
        assert!(filtered.contains("aws logs: 1 events"));
        assert!(filtered.contains("hello world"));
    }

    #[test]
    fn docker_ps_table_is_compacted() {
        let output = "CONTAINER ID   IMAGE          COMMAND   CREATED      STATUS          PORTS     NAMES\nabc123def456   nginx:latest   nginx     2 hours ago  Up 2 hours      80/tcp    web\n";
        let filtered = filter_docker_ps_output(output);
        assert!(filtered.contains("[docker] 1 containers"));
        assert!(filtered.contains("abc123def456"));
        assert!(filtered.contains("web"));
        let json = "{\"ID\":\"abc123def456\",\"Image\":\"nginx:latest\",\"Names\":\"web\",\"Status\":\"Up 2 hours\"}\n";
        let filtered = filter_docker_ps_output(json);
        assert!(filtered.contains("[docker] 1 containers"));
        assert!(filtered.contains("abc123def456"));
        assert!(filtered.contains("web"));
    }

    #[test]
    fn kubectl_json_is_compacted() {
        let output = r#"{"items":[{"metadata":{"name":"web"},"status":{"phase":"Running"}}]}"#;
        let filtered = filter_kubectl_output(output);
        assert!(filtered.contains("metadata"));
        assert!(filtered.contains("Running"));
    }

    #[test]
    fn sbt_test_and_compile_filters() {
        let test_output = "\
[info] compiling 3 Scala sources
[info] Tests: succeeded 12, failed 1, canceled 0, ignored 2, pending 0
[info] *** 1 TEST FAILED ***
[error] Failed: Total 13, Failed 1, Errors 0, Passed 12
Run completed in 3 seconds.
";
        let filtered = filter_sbt_test_output(test_output);
        assert!(filtered.contains("sbt test: 12 passed, 1 failed"));
        assert!(filtered.contains("ignored") || filtered.contains("3 seconds"));

        let compile = "\
[info] welcome to sbt
[info] compiling 3 Scala sources
[warn] deprecation warning
[error] src/A.scala:1:1: not found
[success] Total time: 2.3 s
";
        let filtered = filter_sbt_compile_output(compile);
        assert!(filtered.contains("sbt compile: 1 errors"));
        assert!(filtered.contains("not found"));
        assert!(filtered.contains("2.3s"));
    }

    #[test]
    fn eslint_json_groups_by_rule_and_file() {
        let output = r#"[{"filePath":"/repo/src/a.ts","messages":[{"ruleId":"no-unused-vars","severity":2},{"ruleId":"semi","severity":1}]}]"#;
        let filtered = filter_eslint_json(output);
        assert!(filtered.contains("ESLint: 1 errors, 1 warnings in 1 files"));
        assert!(filtered.contains("no-unused-vars (1x)"));
        assert!(filtered.contains("src/a.ts"));
    }

    #[test]
    fn gh_json_lists_are_compacted() {
        let prs =
            r#"[{"number":12,"title":"Add feature","state":"OPEN","author":{"login":"alice"}}]"#;
        let filtered = filter_gh_pr_list(prs);
        assert!(filtered.contains("Pull Requests (1)"));
        assert!(filtered.contains("[open] #12 Add feature (alice)"));

        let issues = r#"[{"number":3,"title":"Bug report","state":"CLOSED"}]"#;
        let filtered = filter_gh_issue_list(issues);
        assert!(filtered.contains("Issues (1)"));
        assert!(filtered.contains("[closed] #3 Bug report"));

        let runs = r#"[{"databaseId":99,"name":"CI","status":"completed","conclusion":"failure"}]"#;
        let filtered = filter_gh_run_list(runs);
        assert!(filtered.contains("Workflow Runs (1)"));
        assert!(filtered.contains("[FAIL] CI [99]"));
    }

    #[test]
    fn glab_json_and_table_outputs() {
        let json = r#"[{"iid":7,"title":"Fix bug","state":"opened"}]"#;
        let filtered = filter_glab_list_output(json);
        assert!(filtered.contains("Items (1)"));
        assert!(filtered.contains("[open] !7 Fix bug"));

        let table = "ID  Title\n7   Fix bug\n";
        assert!(filter_glab_list_output(table).contains("Fix bug"));
    }

    #[test]
    fn bun_pkg_and_pm_ls() {
        let pkg = "bun install v1.1.0\nResolving dependencies\nResolved, downloaded 3 packages\nSaved lockfile\n";
        let filtered = filter_bun_pkg(pkg);
        assert!(!filtered.contains("Resolving dependencies"));
        assert!(!filtered.contains("bun install v1.1.0"));
        assert!(filtered.contains("Saved lockfile"));

        let json = r#"{"react":{"version":"18.0.0"},"vite":{"version":"5.0.0"}}"#;
        let filtered = filter_bun_pm_ls(json);
        assert!(filtered.contains("2 deps"));
        assert!(filtered.contains("react@18.0.0"));
    }

    #[test]
    fn curl_passthrough_json_and_condense_long_text() {
        let json = r#"{"ok":true,"nested":{"a":1}}"#;
        assert_eq!(filter_curl_output(json), json);
        let text = "x".repeat(900);
        let filtered = filter_curl_output(&text);
        assert!(filtered.contains("bytes total"));
        assert!(filtered.len() < text.len());
    }

    #[test]
    fn sqlfluff_json_groups_violations() {
        let json = r#"[{"filepath":"/repo/queries/a.sql","violations":[{"line_no":1,"line_pos":2,"code":"L010","description":"Keywords must be upper case"}]}]"#;
        let filtered = filter_sqlfluff_lint_json(json);
        assert!(filtered.contains("SQLFluff: 1 violations in 1 files"));
        assert!(filtered.contains("L010 (1x)"));
        assert!(filtered.contains("queries/a.sql") || filtered.contains("a.sql"));
    }

    #[test]
    fn prisma_filters_compact_outputs() {
        let generate = "┌──┐\nPrisma Client\n✔ Generated Prisma Client\n2 models, 1 enums, 3 types\noutput: node_modules/@prisma/client\n";
        let filtered = filter_prisma_generate(generate);
        assert!(filtered.contains("Prisma Client generated"));
        assert!(filtered.contains("models"));
        assert!(!filtered.contains("┌"));

        let status = "1 migration found in prisma/migrations\n20240101_init - applied\n20240102_x - pending\n";
        let filtered = filter_prisma_migrate_status(status);
        assert!(filtered.contains("applied"));
        assert!(filtered.contains("20240101_init"));

        let deploy = "20240101_init applied\n20240102_next applied\n";
        assert_eq!(
            filter_prisma_migrate_deploy(deploy),
            "2 migration(s) deployed"
        );

        let push = "CREATE TABLE users;\nALTER TABLE users ADD COLUMN x;\nDROP TABLE old;\n";
        let filtered = filter_prisma_db_push(push);
        assert!(filtered.contains("+ 1 tables"));
    }

    #[test]
    fn uv_run_folds_long_tracebacks() {
        let mut output = String::new();
        for index in 0..60 {
            output.push_str(&format!("trace line {index}\n"));
        }
        output.push_str("Traceback (most recent call last):\n  File \"a.py\", line 1, in <module>\nError: boom\n");
        let filtered = filter_uv_run_output(&output);
        assert!(filtered.contains("Traceback"));
        assert!(filtered.contains("Error: boom"));
        assert!(filtered.contains("omitted"));
    }

    #[test]
    fn wget_progress_is_condensed() {
        let output = "--2024-01-01--  https://example.com/f.zip\nResolving example.com...\nConnecting to example.com|1.2.3.4|:443... connected.\nHTTP request sent, awaiting response... 200 OK\nLength: 1024 (1.0K)\nSaving to: 'f.zip'\n\nf.zip 100%[==>] 1.0K --.-KB/s in 0s\n\n2024-01-01 saved [1024/1024]\n";
        let filtered = filter_wget_output(output);
        assert!(!filtered.contains("Resolving"));
        assert!(filtered.contains("saved") || filtered.contains("ok"));
    }

    #[test]
    fn golangci_lint_json_groups_issues() {
        let output = r#"{"Issues":[{"FromLinter":"errcheck","Text":"unchecked error","Pos":{"Filename":"/repo/pkg/a.go","Line":12}},{"FromLinter":"errcheck","Text":"unchecked error","Pos":{"Filename":"/repo/pkg/a.go","Line":14}}]}"#;
        let filtered = filter_golangci_json(output);
        assert!(filtered.contains("golangci-lint: 2 issues in 1 files"));
        assert!(filtered.contains("errcheck (2x)"));
        assert!(filtered.contains("a.go"));
    }

    #[test]
    fn playwright_json_reports_stats_and_failures() {
        let output = r#"{"stats":{"expected":2,"unexpected":1,"skipped":0,"duration":3519.7},"suites":[{"title":"auth","specs":[{"title":"logs in","ok":false,"tests":[{"status":"unexpected","results":[{"status":"failed","errors":[{"message":"Expected 200, got 500"}]}]}]}]}]}"#;
        let filtered = filter_playwright_json(output);
        assert!(filtered.contains("Playwright: 2 passed, 1 failed, 0 skipped (3 total)"));
        assert!(filtered.contains("3519ms"));
        assert!(filtered.contains("logs in"));
        assert!(filtered.contains("Expected 200, got 500"));
    }

    #[test]
    fn playwright_text_fallback_parses_summary() {
        let output =
            "  1 failed\n  3 passed (4.5s)\n  ✗ login should work › auth/login.spec.ts:12\n";
        let filtered = filter_playwright_json(output);
        assert!(filtered.contains("Playwright: 3 passed, 1 failed"));
        assert!(filtered.contains("4500ms"));
        assert!(filtered.contains("login should work"));
        assert!(filtered.contains("auth/login.spec.ts"));
    }

    #[test]
    fn compose_ps_logs_build_filters() {
        let ps =
            "web-1\tnginx:latest\tUp 2 hours\t0.0.0.0:80->80/tcp\napi-1\tghcr.io/org/api:1\tUp\t\n";
        let filtered = filter_compose_ps(ps);
        assert!(filtered.contains("[compose] 2 services"));
        assert!(filtered.contains("web-1 (nginx:latest)"));
        assert!(filtered.contains("api-1 (api:1)"));

        let logs = "web-1 | hello\nweb-1 | hello\napi-1 | ready\n";
        let filtered = filter_compose_logs(logs);
        assert!(filtered.contains("[compose] Logs"));
        assert!(filtered.contains("duplicate lines removed"));

        let build = "[+] Building 12.3s (8/8) FINISHED\n => [web 1/4] FROM node:20\n => [web 2/4] COPY . .\n";
        let filtered = filter_compose_build(build);
        assert!(filtered.contains("[+] Building 12.3s"));
        assert!(filtered.contains("Services: web"));
        assert!(filtered.contains("Steps: 2"));
    }

    #[test]
    fn kubectl_pods_and_services_json() {
        let pods = r#"{"items":[{"metadata":{"namespace":"default","name":"web"},"status":{"phase":"Running","containerStatuses":[{"restartCount":2}]}},{"metadata":{"namespace":"default","name":"bad"},"status":{"phase":"Pending"}}]}"#;
        let filtered = filter_kubectl_pods(pods);
        assert!(filtered.contains("2 pods: 1, 1 pending"));
        assert!(filtered.contains("2 restarts"));
        assert!(filtered.contains("default/bad Pending"));

        let services = r#"{"items":[{"metadata":{"namespace":"default","name":"api"},"spec":{"type":"ClusterIP","ports":[{"port":80,"targetPort":8080}]}}]}"#;
        let filtered = filter_kubectl_services(services);
        assert!(filtered.contains("1 services"));
        assert!(filtered.contains("default/api ClusterIP [80→8080]"));
    }
}
