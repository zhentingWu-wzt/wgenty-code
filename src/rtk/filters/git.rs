//! Native Git output filters adapted from Apache-2.0 RTK `cmds/git`.
//!
//! These functions are pure string transforms: they never spawn Git, write
//! files, emit tracking records, or consult global configuration.

use regex::Regex;
use std::sync::LazyLock;

const DEFAULT_LOG_LIMIT: usize = 10;
const LOG_LINE_WIDTH: usize = 100;

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("valid ANSI escape regex"));

static STATUS_HINT_PREFIXES: &[&str] = &[
    "(use \"git",
    "(create/copy files",
    "(use \"git add",
    "(use \"git restore",
];

#[cfg(test)]
static STATUS_STOPPERS: &[&str] = &[
    "Changes to be committed:",
    "Changes not staged for commit:",
    "Untracked files:",
    "Unmerged paths:",
    "no changes added to commit",
    "nothing to commit",
    "nothing added to commit",
];

/// Remove ANSI terminal escape sequences from output.
pub(crate) fn strip_ansi(input: &str) -> String {
    ANSI_RE.replace_all(input, "").into_owned()
}

/// Filter `git branch` output into current branch + bounded list.
pub(crate) fn filter_branch_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return "No branches found".to_string();
    }
    let mut current = None;
    let mut branches = Vec::new();
    for line in lines {
        let trimmed = line.trim_start_matches('*').trim();
        if line.starts_with('*') {
            current = Some(trimmed.to_string());
        } else {
            branches.push(trimmed.to_string());
        }
    }
    let mut result = String::new();
    if let Some(current) = &current {
        result.push_str(&format!("* {current}\n"));
    }
    let limit = 50usize;
    for branch in branches.iter().take(limit) {
        result.push_str(&format!("  {branch}\n"));
    }
    if branches.len() > limit {
        result.push_str(&format!("  … +{} more branches\n", branches.len() - limit));
    }
    result.trim_end().to_string()
}

/// Filter `git stash list` output.
pub(crate) fn filter_stash_list_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return "No stash entries found".to_string();
    }
    let mut result: Vec<String> = lines.iter().take(20).map(|l| (*l).to_string()).collect();
    if lines.len() > 20 {
        result.push(format!("… +{} more stash entries", lines.len() - 20));
    }
    result.join("\n")
}

/// Filter `git worktree list` output.
pub(crate) fn filter_worktree_list_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut lines = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = trimmed.replace("\t", "  ");
        lines.push(normalized);
    }
    if lines.is_empty() {
        "No worktrees found".to_string()
    } else {
        lines.join("\n")
    }
}

/// Filter `git show` output: commit header summary plus bounded diff.
pub(crate) fn filter_show_output(output: &str, max_lines: usize) -> String {
    let clean = strip_ansi(output);
    if clean.trim().is_empty() {
        return String::new();
    }
    let mut header = Vec::new();
    let mut diff_start = clean.len();
    let mut offset = 0usize;
    for line in clean.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            diff_start = offset;
            break;
        }
        header.push(line.trim_end().to_string());
        offset += line.len();
    }
    let mut body = String::new();
    let commit_header: Vec<&str> = header
        .iter()
        .filter(|line| {
            line.starts_with("commit ")
                || line.starts_with("Author:")
                || line.starts_with("Date:")
                || line.starts_with("    ")
        })
        .map(|line| line.as_str())
        .collect();
    if !commit_header.is_empty() {
        body.push_str(&commit_header.join("\n"));
    }
    let diff = &clean[diff_start..];
    if !diff.trim().is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&compact_diff(diff, max_lines));
    }
    if body.trim().is_empty() {
        clean.trim().to_string()
    } else {
        body.trim_end().to_string()
    }
}

/// Filter `git log` output into compact commit summaries.
///
/// This mirrors RTK's default `git log --oneline`-style display: one commit
/// per line, bounded by `limit`, with long lines truncated on a character
/// boundary. The input may be either plain or `--oneline` style output.
pub(crate) fn filter_log_output(
    output: &str,
    limit: usize,
    user_set_limit: bool,
    explicit_format: bool,
) -> String {
    let limit = if user_set_limit {
        limit
    } else {
        DEFAULT_LOG_LIMIT.min(limit.max(1))
    };
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }

    // Preserve an explicit `--pretty`/`--format` request exactly when the
    // output does not look like the default log shape.
    if explicit_format {
        return truncate_lines(&lines, limit, LOG_LINE_WIDTH).join("\n");
    }

    let mut entries: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    let mut awaiting_subject = false;

    for line in &lines {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("commit ") {
            if let Some(commit) = current.take() {
                entries.push(commit);
            }
            current = Some(short_sha(rest.split_whitespace().next().unwrap_or("")).to_string());
            awaiting_subject = true;
            continue;
        }
        if current.is_some() {
            if awaiting_subject
                && !trimmed.starts_with("Author:")
                && !trimmed.starts_with("Date:")
                && !trimmed.is_empty()
            {
                let subject = trimmed.to_string();
                let entry = current.take().unwrap_or_default();
                current = Some(format!("{entry} {subject}"));
                awaiting_subject = false;
            }
            continue;
        }
        if is_oneline_header(trimmed) {
            entries.push(truncate_line(trimmed, LOG_LINE_WIDTH));
        }
    }
    if let Some(commit) = current {
        entries.push(commit);
    }

    if entries.is_empty() {
        return truncate_lines(&lines, limit, LOG_LINE_WIDTH).join("\n");
    }

    let mut result = truncate_string_lines(&entries, limit, LOG_LINE_WIDTH);
    if entries.len() > limit {
        result.push_str(&format!("\n... +{} more commits", entries.len() - limit));
    }
    result
}

fn truncate_lines(lines: &[&str], limit: usize, width: usize) -> Vec<String> {
    lines
        .iter()
        .take(limit.max(1))
        .map(|line| truncate_line(line, width))
        .collect()
}

fn truncate_string_lines(lines: &[String], limit: usize, width: usize) -> String {
    lines
        .iter()
        .take(limit.max(1))
        .map(|line| truncate_line(line, width))
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_line(line: &str, width: usize) -> String {
    if line.chars().count() <= width {
        return line.to_string();
    }
    let mut out: String = line.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn is_oneline_header(line: &str) -> bool {
    // `git log --oneline` is usually `abcdef1 message`; both forms are handled
    // by is_commit_header. This helper documents the expected shape for
    // future format-aware extensions.
    let mut parts = line.splitn(2, ' ');
    match (parts.next(), parts.next()) {
        (Some(sha), Some(_)) => sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()),
        _ => false,
    }
}

fn short_sha(sha: &str) -> &str {
    let end = sha
        .char_indices()
        .take(7)
        .last()
        .map(|(idx, c)| idx + c.len_utf8())
        .unwrap_or(sha.len());
    &sha[..end.min(sha.len())]
}

/// Filter `git status` porcelain output into a compact branch-and-files view.
pub(crate) fn format_status_output(porcelain: &str) -> String {
    format_status_inner(porcelain, None)
}

/// Filter `git status` porcelain output while preserving a detached-HEAD
/// label supplied from a companion plain status capture.
#[cfg(test)]
pub(crate) fn format_status_output_detached(porcelain: &str, detached_ref: &str) -> String {
    format_status_inner(porcelain, Some(detached_ref))
}

fn format_status_inner(porcelain: &str, detached: Option<&str>) -> String {
    let lines: Vec<&str> = porcelain
        .lines()
        .map(|line| line.trim_end())
        .filter(|line| !line.trim().is_empty())
        .collect();

    if lines.is_empty() {
        return "Clean working tree".to_string();
    }

    let mut output = Vec::new();
    let mut start = 0;
    if let Some(branch_line) = lines.first() {
        if branch_line.starts_with("##") {
            let branch = branch_line.trim_start_matches("## ");
            output.push(format!("* {}", detached.unwrap_or(branch)));
            start = 1;
        }
    }

    for line in lines.iter().skip(start) {
        output.push((*line).to_string());
    }

    if lines.len() == 1 && lines[0].starts_with("##") {
        output.push("clean — nothing to commit".to_string());
    }

    output.join("\n")
}

/// Minimal `git status` filtering used when explicit flags prevent the compact
/// porcelain path in upstream RTK.
pub(crate) fn filter_status_with_args(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut result = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if STATUS_HINT_PREFIXES
            .iter()
            .any(|hint| trimmed.starts_with(hint) || trimmed.contains(hint))
        {
            continue;
        }
        result.push(line.trim_end().to_string());
    }
    if result.is_empty() {
        "ok".to_string()
    } else {
        result.join("\n")
    }
}

/// Extract an in-progress rebase/merge/cherry-pick/etc. state from plain
/// `git status` output. Porcelain output does not carry these headers.
#[cfg(test)]
pub(crate) fn extract_state_header(raw: &str) -> Option<String> {
    let clean = strip_ansi(raw);
    for line in clean.lines() {
        let stripped = line.trim();
        if STATUS_STOPPERS
            .iter()
            .any(|stopper| stripped.starts_with(stopper))
        {
            break;
        }
        if let Some(state) = detect_status_state(stripped) {
            return Some(state.to_string());
        }
    }
    None
}

#[cfg(test)]
fn detect_status_state(line: &str) -> Option<&'static str> {
    if line.contains("All conflicts fixed but you are still merging") {
        Some("merge in progress. no conflicts")
    } else if line.contains("You have unmerged paths") {
        Some("merge in progress. unresolved conflicts")
    } else if line.contains("You are currently cherry-picking") {
        Some("cherry-pick in progress")
    } else if line.contains("You are currently reverting") {
        Some("revert in progress")
    } else if line.contains("You are currently bisecting") {
        Some("bisect in progress")
    } else if line.contains("You are in the middle of an am session") {
        Some("am session in progress")
    } else if line.contains("You are in a sparse checkout") {
        Some("sparse checkout enabled")
    } else if [
        "rebase in progress",
        "You are currently rebasing",
        "You are currently editing",
        "You are currently splitting",
        "Last command done",
        "Next command to do",
        "No commands remaining",
    ]
    .iter()
    .any(|indicator| line.contains(indicator))
    {
        Some("rebase in progress")
    } else {
        None
    }
}

/// Extract a detached HEAD reference from plain `git status` output.
#[cfg(test)]
pub(crate) fn extract_detached_head(raw: &str) -> Option<String> {
    strip_ansi(raw)
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("HEAD detached "))
        .map(str::to_string)
}

/// Compact a unified diff into path/change statistics and hunk headers.
///
/// This intentionally preserves changed-line content for small diffs: the
/// native tool must not hide code needed for review or edits. For large diffs
/// it keeps the file headers, hunk locations, and a bounded tail of lines.
pub(crate) fn compact_diff(diff: &str, max_lines: usize) -> String {
    let clean = strip_ansi(diff);
    if clean.trim().is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = clean.lines().collect();
    let limit = max_lines.max(1);
    if lines.len() <= limit {
        return clean.trim_end().to_string();
    }

    let mut important = Vec::new();
    for line in &lines {
        if line.starts_with("diff --git ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@ ")
            || line.starts_with("rename ")
            || line.starts_with("Binary files ")
        {
            important.push((*line).to_string());
        }
    }

    if important.len() >= limit {
        let mut shown: Vec<String> = important.into_iter().take(limit).collect();
        shown.push(format!(
            "\n... diff truncated after {} lines ({} total)",
            limit,
            lines.len()
        ));
        return shown.join("\n");
    }

    let remaining = limit.saturating_sub(important.len());
    let tail_start = lines.len().saturating_sub(remaining);
    let mut result = important;
    result.push(format!(
        "... diff truncated ({} of {} lines omitted) ...",
        tail_start.saturating_sub(result.len()),
        lines.len()
    ));
    result.extend(lines[tail_start..].iter().map(|line| (*line).to_string()));
    result.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_codes() {
        assert_eq!(strip_ansi("\x1b[31merror\x1b[0m"), "error");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn formats_status_with_branch_and_files() {
        let output = "## main...origin/main\n M src/lib.rs\n?? new file.txt";
        assert_eq!(
            format_status_output(output),
            "* main...origin/main\n M src/lib.rs\n?? new file.txt"
        );
    }

    #[test]
    fn formats_clean_status() {
        assert_eq!(
            format_status_output("## main\n"),
            "* main\nclean — nothing to commit"
        );
        assert_eq!(format_status_output(""), "Clean working tree");
    }

    #[test]
    fn detached_status_uses_plain_status_ref() {
        let output = "## HEAD (no branch)\n?? todo.txt";
        assert_eq!(
            format_status_output_detached(output, "HEAD detached at abc1234"),
            "* HEAD detached at abc1234\n?? todo.txt"
        );
    }

    #[test]
    fn status_with_args_removes_hints_and_blank_lines() {
        let output = "On branch main\n\n(use \"git add <file>...\" to update what will be committed)\n M a.rs";
        assert_eq!(filter_status_with_args(output), "On branch main\n M a.rs");
    }

    #[test]
    fn extracts_rebase_and_detached_state() {
        let rebase = "rebase in progress; onto abc\nYou are currently rebasing.";
        assert_eq!(
            extract_state_header(rebase),
            Some("rebase in progress".to_string())
        );
        let detached = "HEAD detached at deadbee\nnothing to commit";
        assert_eq!(
            extract_detached_head(detached),
            Some("HEAD detached at deadbee".to_string())
        );
    }

    #[test]
    fn filters_commit_headers_and_caps_limit() {
        let output = "\
commit 0123456789abcdef\nAuthor: A <a@example.com>\nDate: today\n\n    first subject\n\ncommit abcdef123456\nAuthor: B\n\n    second subject\n";
        let filtered = filter_log_output(output, 10, false, false);
        assert!(filtered.contains("0123456 first subject"));
        assert!(filtered.contains("abcdef1 second subject"));
    }

    #[test]
    fn oneline_log_is_preserved_and_truncated() {
        let line = format!("abcdef1 {}", "x".repeat(150));
        let output = format!("{line}\nabcdef2 second");
        let filtered = filter_log_output(&output, 1, true, false);
        assert_eq!(filtered.lines().count(), 2);
        assert!(filtered.contains("abcdef1"));
        assert!(filtered.contains("... +1 more commits"));
    }

    #[test]
    fn diff_preserves_small_input() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new";
        assert_eq!(compact_diff(diff, 100), diff);
    }

    #[test]
    fn diff_caps_large_input_with_markers() {
        let mut diff =
            String::from("diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n");
        for index in 0..100 {
            diff.push_str(&format!("-line {index}\n"));
        }
        let filtered = compact_diff(&diff, 20);
        assert!(filtered.contains("diff --git a/a.rs b/a.rs"));
        assert!(filtered.contains("diff truncated"));
        assert!(filtered.lines().count() <= 25);
    }

    #[test]
    fn branch_and_stash_and_worktree_filters() {
        let branch = "* main\n  feature/a\n  fix/b\n";
        let filtered = filter_branch_output(branch);
        assert!(filtered.starts_with("* main"));
        assert!(filtered.contains("feature/a"));

        let stash = "stash@{0}: WIP on main: abc123 fix\nstash@{1}: WIP on main: def456 feat\n";
        assert!(filter_stash_list_output(stash).contains("stash@{1}"));
        assert_eq!(filter_stash_list_output(""), "No stash entries found");

        let worktree = "/repo  abc123 [main]\n/repo-wt  def456 [feat]\n";
        let filtered = filter_worktree_list_output(worktree);
        assert!(filtered.contains("/repo-wt"));
    }

    #[test]
    fn show_keeps_commit_header_and_compact_diff() {
        let output = "commit abc\nAuthor: A\nDate: today\n\n    subject\n\ndiff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let filtered = filter_show_output(output, 100);
        assert!(filtered.contains("commit abc"));
        assert!(filtered.contains("subject"));
        assert!(filtered.contains("diff --git"));
        assert!(filtered.contains("+new"));
    }
}
