//! Comet change artifacts listing — `GET /api/v1/changes/artifacts`.
//!
//! Enumerates Comet change artifacts under the workspace path boundary:
//! active (`openspec/changes/<name>/`) and archived
//! (`openspec/changes/archive/<date>-<name>/`) change directories plus the
//! associated documents under `docs/superpowers/{specs,plans,reports}/` whose
//! file name contains the change name.
//!
//! ⚠️ Directory-convention coupling: this module hard-codes the Comet layout
//! (`openspec/changes/…`, `docs/superpowers/…`). If Comet moves its tree,
//! update [`CHANGE_DIRS`] / [`ASSOC_DOC_DIRS`] here.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::daemon::workspace_files;
use crate::daemon::DaemonState;

/// Change artifact type tags derived from the path shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactKind {
    Proposal,
    Design,
    Tasks,
    Specs,
    Plan,
    Report,
    Handoff,
    Other,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeArtifactEntry {
    /// Workspace-relative path (consumable by `GET /fs/file`).
    pub path: String,
    pub kind: ArtifactKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeArtifactsGroup {
    pub change: String,
    pub active: bool,
    pub artifacts: Vec<ChangeArtifactEntry>,
}

#[derive(Debug, Serialize)]
pub struct ChangeArtifactsResponse {
    pub groups: Vec<ChangeArtifactsGroup>,
}

const CHANGES_DIR: &str = "openspec/changes";
const ARCHIVE_SUBDIR: &str = "archive";
const ASSOC_DOC_DIRS: &[&str] = &[
    "docs/superpowers/specs",
    "docs/superpowers/plans",
    "docs/superpowers/reports",
];

/// Known artifact file names inside a change directory → kind tag.
fn artifact_kind(rel_within_change: &str) -> ArtifactKind {
    let p = rel_within_change.replace('\\', "/");
    if p.ends_with("proposal.md") {
        ArtifactKind::Proposal
    } else if p.ends_with("design.md") {
        ArtifactKind::Design
    } else if p.ends_with("tasks.md") {
        ArtifactKind::Tasks
    } else if p.starts_with("specs/") {
        ArtifactKind::Specs
    } else if p.contains(".comet/handoff/") {
        ArtifactKind::Handoff
    } else {
        ArtifactKind::Other
    }
}

fn assoc_doc_kind(rel: &str) -> ArtifactKind {
    if rel.contains("/specs/") {
        ArtifactKind::Design
    } else if rel.contains("/plans/") {
        ArtifactKind::Plan
    } else {
        ArtifactKind::Report
    }
}

/// Collect markdown/structured files under `dir` (recursive, bounded depth
/// by the Comet layout itself), returning workspace-relative paths.
fn collect_md_files(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        // Skip symlinks entirely (same policy as /fs/entries): a symlinked
        // dir could point outside the workspace boundary and leak external
        // file names into the listing. `entry.file_type()` does not follow
        // symlinks, so this is the pre-follow check.
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            collect_md_files(&path, root, out);
        } else if ft.is_file()
            && path.extension().is_some_and(|ext| {
                matches!(
                    ext.to_str().map(|e| e.to_ascii_lowercase()).as_deref(),
                    Some("md") | Some("yaml")
                )
            })
        {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
}

/// List Comet change artifact groups within the workspace boundary.
pub async fn list_change_artifacts(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<ChangeArtifactsResponse>, (StatusCode, Json<workspace_files::ErrorBody>)> {
    // Listing scope = the main project root (NOT the session's worktree):
    // Comet changes live in the main checkout. The caller passes its root so
    // the panel can build absolute preview paths consistently; the daemon
    // validates it against the registered workspace boundary.
    let requested = q.get("root").cloned().unwrap_or_default();
    let root = workspace_files::ensure_within_roots(&requested, &state)
        .await
        .map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                error_body("path outside workspace boundary"),
            )
        })?;

    let changes_root = root.join(CHANGES_DIR);
    let mut groups: Vec<ChangeArtifactsGroup> = Vec::new();

    // Active changes: openspec/changes/<name>/ (name != archive).
    let mut active_names: Vec<String> = Vec::new();
    if changes_root.is_dir() {
        let rd = std::fs::read_dir(&changes_root)
            .map_err(|_| (StatusCode::NOT_FOUND, error_body("changes dir unreadable")))?;
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ARCHIVE_SUBDIR || name.starts_with('.') {
                continue;
            }
            active_names.push(name.to_string());
            let mut files = Vec::new();
            collect_md_files(&path, &root, &mut files);
            groups.push(build_group(name, true, files, &root));
        }
    }

    // Archived changes: openspec/changes/archive/<date>-<name>/.
    let archive_root = changes_root.join(ARCHIVE_SUBDIR);
    if archive_root.is_dir() {
        let rd = std::fs::read_dir(&archive_root)
            .map_err(|_| (StatusCode::NOT_FOUND, error_body("archive dir unreadable")))?;
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let mut files = Vec::new();
            collect_md_files(&path, &root, &mut files);
            groups.push(build_group(name, false, files, &root));
        }
    }

    // Associated docs: docs/superpowers/{specs,plans,reports}/ whose file
    // name contains an active-or-archived change name.
    for group in &mut groups {
        let needle = group.change.as_str();
        for dir in ASSOC_DOC_DIRS {
            let dir_abs = root.join(dir);
            let Ok(rd) = std::fs::read_dir(&dir_abs) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !file_name.contains(needle) {
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(&root) {
                    let rel_str = rel.to_string_lossy().to_string();
                    group.artifacts.push(ChangeArtifactEntry {
                        path: rel_str.clone(),
                        kind: assoc_doc_kind(&rel_str),
                    });
                }
            }
        }
    }

    // Stable order: active groups first (name-sorted), then archived.
    groups.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| a.change.cmp(&b.change))
    });

    Ok(Json(ChangeArtifactsResponse { groups }))
}

fn build_group(name: &str, active: bool, files: Vec<PathBuf>, root: &Path) -> ChangeArtifactsGroup {
    let artifacts = files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .to_string();
            let within = rel
                .rsplit_once(format!("{CHANGES_DIR}/").as_str())
                .map(|(_, tail)| tail.to_string())
                .unwrap_or_else(|| rel.clone());
            ChangeArtifactEntry {
                path: rel,
                kind: artifact_kind(&within),
            }
        })
        .collect();
    ChangeArtifactsGroup {
        change: name.to_string(),
        active,
        artifacts,
    }
}

fn error_body(msg: &str) -> Json<workspace_files::ErrorBody> {
    Json(workspace_files::ErrorBody {
        error: msg.to_string(),
        size: None,
        limit: None,
    })
}
