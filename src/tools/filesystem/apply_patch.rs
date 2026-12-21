use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct ApplyPatchTool;

impl ApplyPatchTool {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug)]
enum PatchOperation {
    Add {
        path: PathBuf,
        content: String,
    },
    Update {
        path: PathBuf,
        hunks: Vec<UpdateHunk>,
    },
    Delete {
        path: PathBuf,
    },
}

#[derive(Debug)]
struct UpdateHunk {
    lines: Vec<HunkLine>,
}

#[derive(Debug)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        "Apply structured file patches with add, update, and delete operations"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "Patch content in the Begin/End Patch format"
                },
                "workdir": {
                    "type": "string",
                    "description": "Base directory used to resolve relative paths in the patch"
                }
            },
            "required": ["patch"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let patch = input["patch"].as_str().ok_or_else(|| ToolError {
            message: "patch is required".to_string(),
            code: Some("missing_parameter".to_string()),
            exit_code: None,
        })?;

        let workdir = input["workdir"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));

        let operations = parse_patch(patch, &workdir)?;
        // Collect diff data before applying (read originals while they still exist)
        let mut diffs_json = serde_json::Map::new();
        for op in &operations {
            if let PatchOperation::Update { path, hunks } = op {
                // H5: 不用 unwrap_or_default 吞错误；读取/匹配失败时跳过 diff 收集，
                // apply_operations 会再次执行并返回真实错误。
                if let Ok(original) = std::fs::read_to_string(path) {
                    if let Ok(modified) = apply_hunks(&original, hunks, path) {
                        diffs_json.insert(
                            path.display().to_string(),
                            serde_json::json!({
                                "old_content": original,
                                "new_content": modified,
                            }),
                        );
                    }
                }
            }
        }

        apply_operations(&operations)?;

        let mut metadata = HashMap::new();
        metadata.insert(
            "files_changed".to_string(),
            serde_json::json!(operations
                .iter()
                .map(|op| match op {
                    PatchOperation::Add { path, .. } => path.display().to_string(),
                    PatchOperation::Update { path, .. } => path.display().to_string(),
                    PatchOperation::Delete { path } => path.display().to_string(),
                })
                .collect::<Vec<_>>()),
        );
        if !diffs_json.is_empty() {
            metadata.insert("diffs".to_string(), serde_json::Value::Object(diffs_json));
        }

        Ok(ToolOutput {
            output_type: "text".to_string(),
            content: format!("Applied patch with {} operation(s)", operations.len()),
            metadata,
        })
    }
}

/// Extract affected file paths from an apply_patch document without fully
/// validating hunks. Best-effort: returns whatever file headers can be parsed.
/// Paths are returned as they appear in the patch (relative or absolute).
pub fn extract_patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            paths.push(path.trim().to_string());
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            paths.push(path.trim().to_string());
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            paths.push(path.trim().to_string());
        }
    }
    paths
}

fn parse_patch(patch: &str, workdir: &Path) -> Result<Vec<PatchOperation>, ToolError> {
    let lines: Vec<&str> = patch.lines().collect();
    if lines.first().copied() != Some("*** Begin Patch") {
        return Err(ToolError {
            message: "Patch must start with *** Begin Patch".to_string(),
            code: Some("invalid_patch".to_string()),
            exit_code: None,
        });
    }
    if lines.last().copied() != Some("*** End Patch") {
        return Err(ToolError {
            message: "Patch must end with *** End Patch".to_string(),
            code: Some("invalid_patch".to_string()),
            exit_code: None,
        });
    }

    let mut i = 1usize;
    let mut operations = Vec::new();

    while i < lines.len() - 1 {
        let line = lines[i];
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            i += 1;
            let mut content = Vec::new();
            while i < lines.len() - 1 && !lines[i].starts_with("*** ") {
                if let Some(added) = lines[i].strip_prefix('+') {
                    content.push(added.to_string());
                } else {
                    return Err(ToolError {
                        message: format!("Add file line must start with '+': {}", lines[i]),
                        code: Some("invalid_patch".to_string()),
                        exit_code: None,
                    });
                }
                i += 1;
            }
            operations.push(PatchOperation::Add {
                path: resolve_patch_path(workdir, path),
                content: join_lines(&content),
            });
            continue;
        }

        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            operations.push(PatchOperation::Delete {
                path: resolve_patch_path(workdir, path),
            });
            i += 1;
            continue;
        }

        if let Some(path) = line.strip_prefix("*** Update File: ") {
            i += 1;
            let mut hunks = Vec::new();
            while i < lines.len() - 1 && !lines[i].starts_with("*** ") {
                if lines[i].starts_with("@@") {
                    i += 1;
                    let mut hunk_lines = Vec::new();
                    while i < lines.len() - 1
                        && !lines[i].starts_with("@@")
                        && !lines[i].starts_with("*** ")
                    {
                        let current = lines[i];
                        if let Some(rest) = current.strip_prefix(' ') {
                            hunk_lines.push(HunkLine::Context(rest.to_string()));
                        } else if let Some(rest) = current.strip_prefix('-') {
                            hunk_lines.push(HunkLine::Remove(rest.to_string()));
                        } else if let Some(rest) = current.strip_prefix('+') {
                            hunk_lines.push(HunkLine::Add(rest.to_string()));
                        } else if current.is_empty() {
                            // H4: 空行视作空 context 行（模型常把空行 context
                            // 写成零字符，否则会被当作非法行报错）。
                            hunk_lines.push(HunkLine::Context(String::new()));
                        } else {
                            return Err(ToolError {
                                message: format!("Invalid hunk line: {}", current),
                                code: Some("invalid_patch".to_string()),
                                exit_code: None,
                            });
                        }
                        i += 1;
                    }
                    hunks.push(UpdateHunk { lines: hunk_lines });
                } else {
                    return Err(ToolError {
                        message: format!("Expected hunk header, found: {}", lines[i]),
                        code: Some("invalid_patch".to_string()),
                        exit_code: None,
                    });
                }
            }

            operations.push(PatchOperation::Update {
                path: resolve_patch_path(workdir, path),
                hunks,
            });
            continue;
        }

        return Err(ToolError {
            message: format!("Unknown patch directive: {}", line),
            code: Some("invalid_patch".to_string()),
            exit_code: None,
        });
    }

    Ok(operations)
}

fn apply_operations(operations: &[PatchOperation]) -> Result<(), ToolError> {
    let mut writes: Vec<(PathBuf, Option<String>)> = Vec::new();

    for operation in operations {
        match operation {
            PatchOperation::Add { path, content } => {
                if path.exists() {
                    return Err(ToolError {
                        message: format!("File already exists: {}", path.display()),
                        code: Some("file_exists".to_string()),
                        exit_code: None,
                    });
                }
                writes.push((path.clone(), Some(content.clone())));
            }
            PatchOperation::Delete { path } => {
                if !path.exists() {
                    return Err(ToolError {
                        message: format!("File does not exist: {}", path.display()),
                        code: Some("file_not_found".to_string()),
                        exit_code: None,
                    });
                }
                writes.push((path.clone(), None));
            }
            PatchOperation::Update { path, hunks } => {
                let content = std::fs::read_to_string(path).map_err(|e| ToolError {
                    message: format!(
                        "Failed to read file {} ({}): {}. Verify the path points to an existing UTF-8 text file inside the workspace.",
                        path.display(),
                        e.kind(),
                        e
                    ),
                    code: Some("read_error".to_string()),
                    exit_code: None,
                })?;
                let updated = apply_hunks(&content, hunks, path)?;
                writes.push((path.clone(), Some(updated)));
            }
        }
    }

    for (path, content) in writes {
        match content {
            Some(content) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| ToolError {
                        message: format!(
                            "Failed to create parent directory for {}: {}",
                            path.display(),
                            e
                        ),
                        code: Some("write_error".to_string()),
                        exit_code: None,
                    })?;
                }
                std::fs::write(&path, content).map_err(|e| ToolError {
                    message: format!("Failed to write file {}: {}", path.display(), e),
                    code: Some("write_error".to_string()),
                    exit_code: None,
                })?;
            }
            None => {
                std::fs::remove_file(&path).map_err(|e| ToolError {
                    message: format!("Failed to delete file {}: {}", path.display(), e),
                    code: Some("write_error".to_string()),
                    exit_code: None,
                })?;
            }
        }
    }

    Ok(())
}

fn apply_hunks(original: &str, hunks: &[UpdateHunk], path: &Path) -> Result<String, ToolError> {
    let mut content = original.to_string();

    for hunk in hunks {
        let old_block = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Remove(text) => Some(text.clone()),
                HunkLine::Add(_) => None,
            })
            .collect::<Vec<_>>();
        let new_block = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Add(text) => Some(text.clone()),
                HunkLine::Remove(_) => None,
            })
            .collect::<Vec<_>>();

        let old_text = join_lines(&old_block);
        let new_text = join_lines(&new_block);

        // H3: 优先精确匹配；失败时若文件为 CRLF，将 hunk 行尾转为 CRLF 重试，
        // 写入保留原文件行尾风格（join_lines 用 "\n" 拼接，CRLF 文件需适配）。
        let (match_old, match_new) = match resolve_match(&content, &old_text, &new_text) {
            Some(pair) => pair,
            None => {
                // 诊断日志: 记录 hunk 匹配失败的关键上下文，便于定位 CRLF/行尾/缩进差异。
                // 运行时通过 RUST_LOG=wgenty_code::tools::filesystem::apply_patch=debug 可见。
                tracing::debug!(
                    target: "apply_patch",
                    path = %path.display(),
                    file_lines = content.lines().count(),
                    file_has_crlf = content.contains('\r'),
                    old_text_len = old_text.len(),
                    old_text_has_crlf = old_text.contains('\r'),
                    "patch context not found (exact substring match failed)"
                );
                let mut message = format!(
                    "Patch context not found in {}: {}",
                    path.display(),
                    old_text
                );
                if let Some(snippet) = nearest_context(&content, &old_block, NEAREST_CONTEXT_RADIUS)
                {
                    // snippet 形如 `lines A-B:\n<带行号片段>`：把范围头行单独放进括号，
                    // 使整体格式为 `Nearest current content in <path> (lines A-B):\n<片段>`。
                    let (range, body) = snippet.split_once('\n').unwrap_or((snippet.as_str(), ""));
                    let range = range.trim_end_matches(':');
                    message.push_str(&format!(
                        "\n\nNearest current content in {} ({range}):\n{}\nRegenerate the patch against this current content.",
                        path.display(),
                        body.trim_end_matches('\n')
                    ));
                }
                return Err(ToolError {
                    message,
                    code: Some("context_not_found".to_string()),
                    exit_code: None,
                });
            }
        };

        content = content.replacen(&match_old, &match_new, 1);
    }

    Ok(content)
}

fn join_lines(lines: &[String]) -> String {
    lines.join("\n")
}

/// 尝试在 content 中匹配 old_text。精确匹配失败时，若文件含 CRLF，
/// 则将 old_text/new_text 的行尾转为 CRLF 重试，保留原文件行尾风格。
/// old_text 由 join_lines 用 "\n" 拼接，对 CRLF 文件需做行尾适配。
fn resolve_match(content: &str, old_text: &str, new_text: &str) -> Option<(String, String)> {
    if content.contains(old_text) {
        return Some((old_text.to_string(), new_text.to_string()));
    }
    if content.contains("\r\n") {
        let crlf_old = old_text.replace('\n', "\r\n");
        if content.contains(&crlf_old) {
            return Some((crlf_old, new_text.replace('\n', "\r\n")));
        }
    }
    None
}

/// 两字符串的最长公共前缀字节数。仅用于打分（不做切片，无 UTF-8 边界风险）。
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// `nearest_context` 展示窗口的半径（center 前后各多少行）。
const NEAREST_CONTEXT_RADIUS: usize = 10;

/// 回显片段的总字节上限，**含**头行 `lines A-B:\n` 与截断尾行 `... (truncated)\n`。
const MAX_SNIPPET_BYTES: usize = 2048;

/// 头行 + 截断尾行预留的字节数（`lines 1-1:\n` 约 12B、`... (truncated)\n` 19B，
/// 取 64 覆盖超大行号的极端情况），确保总长不超 `MAX_SNIPPET_BYTES`。
const SNIPPET_OVERHEAD_BYTES: usize = 64;

/// 单行最多回显的字符数（超出时截断并追加 `…`）。限制单行宽度后，窗口内
/// 才能同时容纳多行，且最相近的中心行一定装得进预算。
const MAX_LINE_CHARS: usize = 200;

/// 按字符宽度截断超长行（不按字节切分，避免切断多字节字符），超长时追加 `…`。
fn clip_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let mut out: String = line.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 把 `0..len` 的下标按「距 center 由近及远」排序：center, center-1, center+1, ...
/// 任一前缀都对应一段连续区间，因此按此顺序填充得到的结果天然连续。
fn row_indices_by_distance(center: usize, len: usize) -> Vec<usize> {
    let mut order = Vec::with_capacity(len);
    if center >= len {
        return order;
    }
    order.push(center);
    for d in 1..len {
        if order.len() == len {
            break;
        }
        if center >= d {
            order.push(center - d);
        }
        if order.len() == len {
            break;
        }
        if center + d < len {
            order.push(center + d);
        }
    }
    order
}

/// 模糊定位 old_block 在 content 中最相近的位置，返回带行号的 ±radius 行片段。
///
/// 锚点取 old_block 首个非空行（trim 后），候选行打分是严格偏序的元组：
/// - trim 后精确相等 → `(2, 0)`，恒高于任何前缀候选；
/// - trim 后互为前缀包含 → `(1, 最长公共前缀字节数)`（公共前缀越长越相近，
///   避免短前缀行抢占真正相近的行）；
/// - 否则 `(0, 0)`，不作为候选。
///
/// 若 old_block 无有效锚点（空/全空白），或 content 中没有任何候选行，返回 None。
/// 片段超过 `MAX_SNIPPET_BYTES` 时，按「距 center 由近及远」裁剪（center 行必定保留，
/// 输出仍按行号升序），并追加 `... (truncated)`。
fn nearest_context(content: &str, old_block: &[String], radius: usize) -> Option<String> {
    let anchor = old_block.iter().find(|l| !l.trim().is_empty())?.trim();

    let lines: Vec<&str> = content.lines().collect();
    // C1: 分层打分（exact 严格支配 prefix），避免「前缀延长孪生行」抢占精确行。
    let mut best: Option<(usize, (usize, usize))> = None; // (line_idx, score)
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let score = if t == anchor {
            (2usize, 0usize)
        } else if t.starts_with(anchor) || anchor.starts_with(t) {
            (1usize, common_prefix_len(t, anchor))
        } else {
            (0usize, 0usize)
        };
        if score.0 > 0 && best.is_none_or(|(_, s)| score > s) {
            best = Some((idx, score));
        }
    }
    let (center, _) = best?;

    let start = center.saturating_sub(radius);
    let end = center
        .saturating_add(radius)
        .saturating_add(1)
        .min(lines.len());
    let rows: Vec<String> = (start..end)
        .map(|i| format!("{:>5} | {}\n", i + 1, clip_line(lines[i], MAX_LINE_CHARS)))
        .collect();

    // C2: 预算内按「距 center 由近及远」填充，保证中心行（最相近的那行）不会因为
    // 从窗口头部累加而整段被挤掉；收齐后再按行号升序输出。
    let center_row = center - start;
    let body_budget = MAX_SNIPPET_BYTES - SNIPPET_OVERHEAD_BYTES;
    let mut picked: Vec<usize> = Vec::new();
    let mut used = 0usize;
    for idx in row_indices_by_distance(center_row, rows.len()) {
        let row_len = rows[idx].len();
        // 首个（center）行无条件收录：其长度已被 MAX_LINE_CHARS 限死，必然在预算内。
        if !picked.is_empty() && used + row_len > body_budget {
            break;
        }
        used += row_len;
        picked.push(idx);
    }
    let truncated = picked.len() < rows.len();
    picked.sort_unstable();
    let first = picked[0];
    let last = picked[picked.len() - 1];

    let mut out = String::new();
    for idx in picked {
        out.push_str(&rows[idx]);
    }
    if truncated {
        out.push_str("... (truncated)\n");
    }
    // M2: 头行范围取实际打印到的首尾行号。
    Some(format!(
        "lines {}-{}:\n{}",
        start + first + 1,
        start + last + 1,
        out
    ))
}

/// Resolve a patch file path relative to the workspace root.
///
/// **Security:** Rejects absolute paths and validates that the resolved
/// path stays within the workspace to prevent path traversal attacks
/// (e.g. `../../etc/passwd`).
fn resolve_patch_path(workdir: &Path, raw_path: &str) -> PathBuf {
    let path = PathBuf::from(raw_path);

    // Reject absolute paths — patches must be relative to workdir
    let relative = if path.is_absolute() {
        // Best-effort: strip common prefixes, but if it's truly absolute
        // and outside workdir, fall back to filename only
        path.file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("unknown"))
    } else {
        path
    };

    let resolved = workdir.join(&relative);

    // Canonicalize both paths and verify containment
    if let (Ok(resolved_canon), Ok(workdir_canon)) = (
        std::fs::canonicalize(&resolved),
        std::fs::canonicalize(workdir),
    ) {
        if resolved_canon.starts_with(&workdir_canon) {
            return resolved_canon;
        }
        // Path escapes workspace - fall back to a safe name under workdir
        tracing::warn!(
            path = %raw_path,
            "patch path escaped workspace root, using filename only"
        );
        let safe_name = relative
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("patched_file"));
        return workdir.join(safe_name);
    }

    // File doesn't exist yet (Add File): verify the normalized path stays
    // within the workspace, then return it as-is. Previously this fell
    // through to the basename fallback, dropping the directory portion.
    if let Ok(workdir_canon) = std::fs::canonicalize(workdir) {
        let mut normalized = workdir_canon.clone();
        for component in relative.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        if !normalized.starts_with(&workdir_canon) {
            tracing::warn!(
                path = %raw_path,
                "patch path escaped workspace root, using filename only"
            );
            let safe_name = relative
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("patched_file"));
            return workdir.join(safe_name);
        }
        return normalized;
    }
    resolved
}

impl Default for ApplyPatchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 基线: 正常 LF 文件 update 应成功（确认 patch 格式与路径解析正确）。
    #[tokio::test]
    async fn apply_patch_lf_baseline() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("base.txt"), "alpha\nbeta\n").unwrap();
        let tool = ApplyPatchTool::new();
        let patch =
            "*** Begin Patch\n*** Update File: base.txt\n@@\n alpha\n-beta\n+beta2\n*** End Patch";
        tool.execute(serde_json::json!({
            "patch": patch,
            "workdir": tmp.path().to_string_lossy(),
        }))
        .await
        .expect("LF 基线应成功");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("base.txt")).unwrap(),
            "alpha\nbeta2\n"
        );
    }

    /// Regression: Add File with a nested relative path must create the file
    /// at the full path, not collapse to the basename. Previously
    /// `resolve_patch_path` fell through to the basename fallback for
    /// not-yet-existing files (canonicalize failed), silently writing to the
    /// workdir root instead of the requested subdirectory.
    #[tokio::test]
    async fn add_file_nested_path_preserves_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tool = ApplyPatchTool::new();
        let patch = "*** Begin Patch\n*** Add File: sub/deep/new.txt\n+hello\n*** End Patch";
        tool.execute(serde_json::json!({
            "patch": patch,
            "workdir": tmp.path().to_string_lossy(),
        }))
        .await
        .expect("Add File should succeed");

        let expected = tmp.path().join("sub/deep/new.txt");
        assert!(
            expected.exists(),
            "file should be created at nested path, not collapsed to basename"
        );
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), "hello");
        assert!(
            !tmp.path().join("new.txt").exists(),
            "basename fallback should not have been used"
        );
    }

    /// H3 修复: CRLF 行尾文件用 LF hunk，归一化重试后成功，保留 CRLF 行尾。
    #[tokio::test]
    async fn h3_apply_patch_handles_crlf_line_endings() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("h3.txt"), "alpha\r\nbeta\r\n").unwrap();
        let tool = ApplyPatchTool::new();
        let patch =
            "*** Begin Patch\n*** Update File: h3.txt\n@@\n alpha\n-beta\n+beta2\n*** End Patch";
        tool.execute(serde_json::json!({
            "patch": patch,
            "workdir": tmp.path().to_string_lossy(),
        }))
        .await
        .expect("CRLF 文件应容错成功");
        // 保留原 CRLF 行尾。
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("h3.txt")).unwrap(),
            "alpha\r\nbeta2\r\n"
        );
    }

    /// H4 修复: 空行 context 写成零字符时，视作空 context 行，patch 成功。
    #[tokio::test]
    async fn h4_apply_patch_accepts_blank_context_line() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("h4.txt"), "a\n\nb\n").unwrap();
        let tool = ApplyPatchTool::new();
        // hunk 中第二行为零字符空行，模拟模型常见写法。
        let patch = "*** Begin Patch\n*** Update File: h4.txt\n@@\n a\n\n-b\n+c\n*** End Patch";
        tool.execute(serde_json::json!({
            "patch": patch,
            "workdir": tmp.path().to_string_lossy(),
        }))
        .await
        .expect("空行 context 应容错成功");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("h4.txt")).unwrap(),
            "a\n\nc\n"
        );
    }

    /// H5: 验证 `execute` 内 `unwrap_or_default()` 不会导致匹配失败时静默成功。
    /// 预期: 整体返回 Err（apply_operations 会再次调用 apply_hunks 并报错）。
    #[tokio::test]
    async fn h5_apply_patch_mismatch_returns_error_not_silent() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("h5.txt"), "only line\n").unwrap();
        let tool = ApplyPatchTool::new();
        let patch = "*** Begin Patch\n*** Update File: h5.txt\n@@\n context-not-in-file\n+new\n*** End Patch";
        let result = tool
            .execute(serde_json::json!({
                "patch": patch,
                "workdir": tmp.path().to_string_lossy(),
            }))
            .await;
        assert!(result.is_err(), "应返回错误而非静默成功");
    }

    #[test]
    fn extract_patch_paths_finds_add_update_delete() {
        let patch = "*** Begin Patch\n*** Add File: a.rs\n+fn a() {}\n*** Update File: b.rs\n@@\n-old\n+new\n*** Delete File: c.rs\n*** End Patch";
        let paths = extract_patch_paths(patch);
        assert_eq!(paths, vec!["a.rs", "b.rs", "c.rs"]);
    }

    #[test]
    fn extract_patch_paths_empty_on_garbage() {
        assert!(extract_patch_paths("not a patch").is_empty());
    }

    #[test]
    fn context_not_found_echoes_nearest_snippet() {
        let content = (1..=50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
            .replace("line 25", "fn render() { // changed");
        let hunks = vec![UpdateHunk {
            lines: vec![
                HunkLine::Context("fn render() {".to_string()),
                HunkLine::Remove("old body".to_string()),
            ],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("src/app.rs")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        assert!(
            err.message.contains("Nearest current content"),
            "got: {}",
            err.message
        );
        assert!(err.message.contains("25"), "got: {}", err.message);
        assert!(err.message.contains("fn render() { // changed"));
        assert!(err.message.contains("Regenerate the patch"));
    }

    #[test]
    fn context_not_found_without_any_candidate_keeps_plain_message() {
        let content = "completely unrelated\ntext here".to_string();
        let hunks = vec![UpdateHunk {
            lines: vec![HunkLine::Context("zzz-no-such-anchor-zzz".to_string())],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("a.txt")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        assert!(!err.message.contains("Nearest current content"));
    }

    #[test]
    fn context_snippet_truncates_over_2kb() {
        let long_line = "x".repeat(150);
        let content = (1..=200)
            .map(|i| format!("{long_line}-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hunks = vec![UpdateHunk {
            lines: vec![HunkLine::Context(format!("{long_line}-100 // stale"))],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("big.txt")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        assert!(err.message.contains("(truncated)"), "got: {}", err.message);
        // 评分应选中第 100 行（单一最长公共前缀行），而非第 1 行这种短前缀行。
        assert!(
            err.message.contains("100 | "),
            "center line 100 must be present, got: {}",
            err.message
        );
        // 截断后头行范围取实际打印到的行号（含中心行 100）。
        let range = err
            .message
            .split_once("(lines ")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(r, _)| r.to_string())
            .unwrap_or_default();
        let (lo, hi) = range
            .split_once('-')
            .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
            .expect("header must carry a printed line range");
        assert!(
            lo <= 100 && 100 <= hi,
            "printed range {lo}-{hi} must cover the center line 100: {}",
            err.message
        );
        let snippet = err.message.split("Nearest current content").nth(1).unwrap();
        assert!(
            snippet.len() <= MAX_SNIPPET_BYTES + 64,
            "snippet too large: {}",
            snippet.len()
        );
    }

    /// C1 回归: 精确 anchor 行（靠后）必须胜过「前缀延长孪生行」（靠前）。
    #[test]
    fn nearest_context_prefers_exact_anchor_over_longer_prefix_twin() {
        let mut lines: Vec<String> = (1..=50).map(|i| format!("line {i}")).collect();
        // 靠前的孪生行：与 anchor 互为前缀但更长，旧公式下得分 14 会碾压精确行 3。
        lines[1] = "fn render() { // unused legacy stub".to_string();
        // 靠后的精确行。
        lines[18] = "fn render() {".to_string();
        let content = lines.join("\n");
        let hunks = vec![UpdateHunk {
            lines: vec![
                HunkLine::Context("fn render() {".to_string()),
                HunkLine::Context("    let body = compute();".to_string()),
            ],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("src/app.rs")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        // 窗口应以精确第 19 行为中心（±10 → lines 9-29），而不是第 2 行。
        assert!(
            err.message.contains("(lines 9-29)"),
            "window must center on the exact line 19, got: {}",
            err.message
        );
        assert!(
            err.message.contains("19 | fn render() {"),
            "got: {}",
            err.message
        );
        assert!(
            !err.message.contains("unused legacy stub"),
            "must not echo the prefix twin line, got: {}",
            err.message
        );
    }

    /// C2 回归: 长行场景下，最相近的中心行不得因为从窗口头部累加而被丢掉。
    #[test]
    fn nearest_context_keeps_center_line_with_long_rows() {
        // 每行 300B，anchor 精确命中第 31 行。
        let content = (1..=60)
            .map(|i| format!("{}-{i}", "y".repeat(290)))
            .collect::<Vec<_>>()
            .join("\n");
        let anchor = format!("{}-31 // stale", "y".repeat(290));
        let snippet = nearest_context(&content, &[anchor], 10).expect("anchor should match");
        assert!(
            snippet.contains("   31 | "),
            "center line 31 must appear in snippet: {}",
            snippet
        );
        assert!(snippet.contains("(truncated)"), "got: {}", snippet);
        assert!(
            snippet.len() <= MAX_SNIPPET_BYTES,
            "snippet too large: {}",
            snippet.len()
        );
    }

    /// C2 回归: 单行超 2KB 且就是 anchor 时，正文不得为空。
    #[test]
    fn nearest_context_single_huge_line_keeps_body() {
        let line = format!("fn main() {{ // {}", "z".repeat(2400));
        let anchor = format!("{line} // stale");
        let message = nearest_context(&line, &[anchor], 10).expect("prefix candidate should match");
        let body = message.split_once('\n').map(|(_, b)| b).unwrap_or("");
        assert!(!body.trim().is_empty(), "body must not be empty: {message}");
        assert!(body.contains("fn main() { // zzz"), "got: {message}");
        assert!(message.len() <= MAX_SNIPPET_BYTES, "got: {}", message.len());
    }

    #[test]
    fn nearest_context_handles_degenerate_inputs() {
        // 空 old_block：无锚点，返回 None（不得 panic）。
        assert!(nearest_context("a\nb", &[], 10).is_none());
        // 全空白 old_block：首个非空行不存在，返回 None。
        let blanks = vec![String::new(), "   \t ".to_string()];
        assert!(nearest_context("a\nb", &blanks, 10).is_none());
        // 空 content（lines() 为空）：没有候选行，返回 None；不得因 center/end 计算越界 panic。
        let anchor = vec!["fn main() {".to_string()];
        assert!(nearest_context("", &anchor, 10).is_none());
        // content 全为空白行：候选行全部跳过，返回 None。
        assert!(nearest_context("\n   \n\t\n", &anchor, 10).is_none());
        // radius = 0 且命中最末尾行：start/end 边界不得越界。
        let snippet = nearest_context("alpha\nbeta", &["beta".to_string()], 0)
            .expect("exact anchor match should be found");
        assert!(snippet.contains("lines 2-2"), "got: {snippet}");
        assert!(snippet.contains("beta"), "got: {snippet}");
    }
}
