//! Session coordinator: orchestrates the turn chain and links each turn to a
//! [`CheckpointStore`] snapshot entry.
//!
//! Task 1 scope: `begin_turn` / `end_turn` maintain the turn chain and persist
//! `session.json`. Git refs + untracked recording (Task 3), rollback (Task 4),
//! and verify-gate (Task 5) are layered on top in later tasks.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};

use crate::org_graph::WorkState;
use crate::tools::checkpoint_store::{CheckpointStore, FileState, Manifest};

use super::git::{record_git_state, run_git};
use super::hooks::{RollbackContext, SessionHooks};
use super::node::{Node, NodeStatus};
use super::session::{SessionSource, SessionState, SessionStatus, TurnRecord};

/// Coordinates the inner ExecutionSession lifecycle for one session.
///
/// Holds a shared [`CheckpointStore`] (reused, not wrapped — file-blob capture
/// stays in `CheckpointStore`) and the session metadata dir
/// `<project>/.wgenty-code/snapshots/<session_id>/`.
pub struct SessionCoordinator {
    session: SessionState,
    session_dir: PathBuf,
    checkpoint_store: Arc<CheckpointStore>,
    project_root: PathBuf,
    /// 当前 turn 的结构化工作产物（完整 schema：全字段权限真强制）。
    /// pilot: verify_result 强制；其余 deferred 字段类型就绪，待将来接入。
    /// legacy turn 缺 WorkState 时为 default()，向后兼容。
    work_state: WorkState,
}

impl SessionCoordinator {
    /// Create a new session: ensures the session dir exists and writes the
    /// initial `session.json` (status `InProgress`, no turns).
    pub fn new(
        session_id: String,
        source: SessionSource,
        project_root: &Path,
        checkpoint_store: Arc<CheckpointStore>,
    ) -> Result<Self> {
        let session_dir = project_root
            .join(".wgenty-code")
            .join("snapshots")
            .join(&session_id);
        std::fs::create_dir_all(&session_dir)
            .with_context(|| format!("create session dir: {}", session_dir.display()))?;
        let session = SessionState::new(session_id, source);
        session.save(&session_dir)?;
        Ok(Self {
            session,
            session_dir,
            checkpoint_store,
            project_root: project_root.to_path_buf(),
            work_state: WorkState::default(),
        })
    }

    /// Opens a persisted session when it already exists, otherwise creates a
    /// fresh one. Existing snapshots are loaded before any write is attempted
    /// so malformed state fails closed instead of being replaced.
    pub fn open_or_create(
        session_id: String,
        source: SessionSource,
        project_root: &Path,
        checkpoint_store: Arc<CheckpointStore>,
    ) -> Result<Self> {
        let session_dir = project_root
            .join(".wgenty-code")
            .join("snapshots")
            .join(&session_id);
        if !session_dir.join("session.json").exists() {
            return Self::new(session_id, source, project_root, checkpoint_store);
        }

        let session = SessionState::load(&session_dir)
            .with_context(|| format!("load existing session: {}", session_dir.display()))?;
        if session.session_id != session_id {
            anyhow::bail!(
                "existing session id {} does not match requested session id {session_id}",
                session.session_id
            );
        }
        let mut coordinator = Self {
            session,
            session_dir,
            checkpoint_store,
            project_root: project_root.to_path_buf(),
            work_state: WorkState::default(),
        };
        if let Some(turn_id) = coordinator.current_turn_id().map(str::to_owned) {
            coordinator
                .restore_work_state_for_turn(&turn_id)
                .with_context(|| format!("restore active turn work state: {turn_id}"))?;
        }
        Ok(coordinator)
    }

    /// Start a new turn: records `parent` (previous `current_turn` or `None`),
    /// allocates a fresh `checkpoint_turn_id` and tells [`CheckpointStore`] to
    /// begin that snapshot, appends the turn to the chain, and sets
    /// `current_turn` to it. Returns the newly created turn record.
    ///
    /// `turn_id` follows the `turn-{n}` scheme where `n` is the new turn's
    /// index in the chain. `checkpoint_turn_id` is a UUID — `CheckpointStore`
    /// has no notion of a "current" turn id, so the coordinator owns the id
    /// allocation and passes it in.
    ///
    /// At the turn boundary, `HEAD` and untracked files are recorded via
    /// [`record_git_state`]; non-git projects degrade to `None` / empty (file
    /// rollback via CheckpointStore still applies). See spec §3.2.
    pub fn begin_turn(&mut self) -> Result<&TurnRecord> {
        let inherited_work_state = self.work_state.inherit_for_new_turn();
        let turn_id = format!("turn-{}", self.session.turns.len());
        let parent = self.session.current_turn.clone();
        let checkpoint_turn_id = uuid::Uuid::new_v4().to_string();
        // Lazy snapshot: the checkpoint store no longer materializes the turn
        // dir here — `try_capture_file` creates it on the first file capture.
        // Pure-chat turns (no file edits) therefore leave no empty snapshot
        // behind and never consume the prune budget. The UUID is still
        // allocated up-front so `TurnRecord.checkpoint_turn_id` links the turn
        // to its (future) snapshot for rewind/undo flows.
        let (git_refs, untracked_files) = record_git_state(&self.project_root);
        let now = chrono::Utc::now().to_rfc3339();
        let turn = TurnRecord {
            turn_id: turn_id.clone(),
            parent,
            checkpoint_turn_id,
            git_refs,
            untracked_files,
            created_at: now.clone(),
        };
        self.session.turns.push(turn);
        self.session.current_turn = Some(turn_id);
        self.session.updated_at = now;
        self.session.save(&self.session_dir)?;
        // WorkState turn 间继承：requirement 保留，其余产物字段（含 deferred）重置。
        // 同 turn 内 retry 不走 begin_turn（retry 是 node 重试，不是 turn 重置）。
        self.work_state = inherited_work_state;
        self.capture_current_work_state()
            .context("persist inherited work state for new turn")?;
        Ok(self.session.turns.last().expect("just pushed"))
    }

    /// Seal the current turn. Task 1: persists `session.json` with refreshed
    /// `updated_at`. The turn record itself is complete from `begin_turn`;
    /// later tasks may attach post-turn metadata here. Errors if no turn is
    /// active.
    pub fn end_turn(&mut self) -> Result<()> {
        if self.session.current_turn.is_none() {
            anyhow::bail!("end_turn called with no active turn");
        }
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)
    }

    /// Borrow the current session state (read-only).
    pub fn session(&self) -> &SessionState {
        &self.session
    }

    /// Borrow the session dir (for later tasks / tests).
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Borrow the project root (for later tasks: rollback runs `git reset`
    /// here).
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Borrow the shared checkpoint store (for later tasks: capture / rewind).
    pub fn checkpoint_store(&self) -> &CheckpointStore {
        &self.checkpoint_store
    }

    /// Update session status (Task 5 / Task 6 transition into Completed /
    /// Unverified / Failed). Persists immediately.
    pub fn set_status(&mut self, status: SessionStatus) -> Result<()> {
        self.session.set_status(status);
        self.session.save(&self.session_dir)
    }

    // --- Node state machine accessors (outer layer, Task 5) ---

    /// Returns the current turn id, or `None` if no turn is active.
    pub fn current_turn_id(&self) -> Option<&str> {
        self.session.current_turn.as_deref()
    }

    /// Returns the full node chain (read-only).
    pub fn node_states(&self) -> &[Node] {
        &self.session.node_states
    }

    /// Returns the current node (the one pointed to by `current_node`), or
    /// `None` if no node is active.
    pub fn current_node(&self) -> Option<&Node> {
        let id = self.session.current_node.as_ref()?;
        self.session.node_states.iter().find(|n| &n.id == id)
    }

    /// Returns a mutable reference to the current node, or `None`.
    pub fn current_node_mut(&mut self) -> Option<&mut Node> {
        let id = self.session.current_node.clone()?;
        self.session.node_states.iter_mut().find(|n| n.id == id)
    }

    /// Adds a new node to the chain and sets it as the current node. Persists
    /// immediately. Called by `begin_node` (Task 6).
    pub fn add_node(&mut self, node: Node) -> Result<()> {
        self.session.node_states.push(node.clone());
        self.session.current_node = Some(node.id);
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)
    }

    /// Updates a node's status by id and persists. Called by `verify_node`
    /// (Task 6) on verify pass/fail.
    pub fn update_node_status(&mut self, node_id: &str, status: NodeStatus) -> Result<()> {
        if let Some(n) = self
            .session
            .node_states
            .iter_mut()
            .find(|n| n.id == node_id)
        {
            n.status = status;
        }
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)
    }

    /// Removes all nodes after `verified_node_id` and resets `current_node` to
    /// it. Returns the ids of removed nodes. Called by `rollback_node`
    /// (Task 6) after the workspace is restored.
    pub fn truncate_nodes_after(&mut self, verified_node_id: &str) -> Result<Vec<String>> {
        let pos = self
            .session
            .node_states
            .iter()
            .position(|n| n.id == verified_node_id);
        let removed: Vec<String> = if let Some(idx) = pos {
            let removed: Vec<String> = self.session.node_states[idx + 1..]
                .iter()
                .map(|n| n.id.clone())
                .collect();
            self.session.node_states.truncate(idx + 1);
            self.session.current_node = Some(verified_node_id.to_string());
            removed
        } else {
            Vec::new()
        };
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)?;
        Ok(removed)
    }

    /// Truncate the node list at AND including `node_id` — used when a failed
    /// node (the rollback anchor) is itself being discarded. `current_node`
    /// clears so the session is ready for a fresh `begin_node`.
    pub fn truncate_nodes_after_inclusive(&mut self, node_id: &str) -> Result<Vec<String>> {
        let pos = self
            .session
            .node_states
            .iter()
            .position(|n| n.id == node_id);
        let removed: Vec<String> = if let Some(idx) = pos {
            let removed: Vec<String> = self.session.node_states[idx..]
                .iter()
                .map(|n| n.id.clone())
                .collect();
            self.session.node_states.truncate(idx);
            self.session.current_node = None;
            removed
        } else {
            Vec::new()
        };
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)?;
        Ok(removed)
    }

    /// Increment the retry count of a node by id. Persists immediately.
    /// Called by `verify_node` (Task 6) on verify failure.
    pub fn increment_node_retry(&mut self, node_id: &str) -> Result<()> {
        if let Some(n) = self
            .session
            .node_states
            .iter_mut()
            .find(|n| n.id == node_id)
        {
            n.retry_count += 1;
        }
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)
    }

    /// Roll the workspace back to the state it had at the start of `turn_id`
    /// (spec §3.4). The rollback has three stages, applied in order:
    ///
    /// 1. **git reset --hard** to `turn.git_refs.head` - but only when the
    ///    current `HEAD` differs from the turn-start SHA. Skipped for non-git
    ///    projects (no `git_refs`) or when `HEAD` is already at the target.
    ///    This restores tracked files to the turn-start commit.
    /// 2. **CheckpointStore::rewind** to `turn.checkpoint_turn_id` - restores
    ///    pre-edit content for files captured during the turn, and deletes
    ///    files that were created (recorded as `Tombstone`). This covers
    ///    file-edit / file-write / apply-patch mutations.
    /// 3. **Delete newly-created untracked files** - files untracked *now*
    ///    that were NOT in `turn.untracked_files` (i.e. created during the
    ///    turn via non-checkpointed means, e.g. `start_shell_session`). Pre-existing
    ///    untracked files (present at turn start) are preserved. This does
    ///    NOT use `git clean -fd` - it diffs the lists so it never touches
    ///    files the user had before the turn.
    ///
    /// After the workspace is restored, `current_turn` moves to `turn_id` and
    /// `session.json` is persisted. The [`SessionHooks::rollback_triggered`]
    /// hook is invoked before the workspace changes (informational; does not
    /// gate the rollback).
    ///
    /// Returns a [`RollbackResult`] describing what was done. Errors propagate
    /// (e.g. `git reset` failure, rewind failure) - on error the workspace may
    /// be partially rolled back; the caller / outer layer decides recovery.
    pub fn rollback_to(
        &mut self,
        turn_id: &str,
        hooks: &dyn SessionHooks,
    ) -> Result<RollbackResult> {
        // Locate the target turn (clone so we can mutate self.session freely).
        let target = self
            .session
            .turns
            .iter()
            .find(|t| t.turn_id == turn_id)
            .cloned()
            .with_context(|| format!("rollback target turn not found: {turn_id}"))?;

        // Notify the hook before mutating the workspace.
        hooks.rollback_triggered(&RollbackContext {
            session_id: self.session.session_id.clone(),
            from_turn: self.session.current_turn.clone(),
            to_turn: turn_id.to_string(),
        });

        // Stage 1: git reset --hard (only if HEAD moved).
        let git_reset = self.reset_git_head_if_needed(&target)?;

        // Stage 2: CheckpointStore::rewind (restore pre-edit / delete tombstones).
        let restored_files = self.collect_rewind_files(&target.checkpoint_turn_id);
        self.checkpoint_store
            .rewind(&target.checkpoint_turn_id)
            .with_context(|| format!("checkpoint rewind: {}", target.checkpoint_turn_id))?;

        // Stage 3: delete newly-created untracked (current - turn-start set).
        let deleted_untracked = self.delete_new_untracked(&target.untracked_files)?;

        // Move the cursor and persist.
        self.session.current_turn = Some(turn_id.to_string());
        self.session.updated_at = chrono::Utc::now().to_rfc3339();
        self.session.save(&self.session_dir)?;

        // Restore WorkState from the target turn's snapshot (legacy turn → default()).
        self.restore_work_state_for_turn(turn_id)?;

        Ok(RollbackResult {
            git_reset,
            restored_files,
            deleted_untracked,
        })
    }

    /// Stage 1 helper: `git reset --hard <target.head>` when the current HEAD
    /// differs from the turn-start SHA. Returns `true` if reset ran. No-op for
    /// non-git projects (`git_refs` is `None`).
    fn reset_git_head_if_needed(&self, target: &TurnRecord) -> Result<bool> {
        let target_refs = match &target.git_refs {
            Some(refs) => refs,
            None => return Ok(false),
        };
        // Read current HEAD; degrade to "unknown" on error (skip reset).
        let current_head = run_git(&self.project_root, &["rev-parse", "HEAD"]).ok();
        if current_head.as_deref() == Some(target_refs.head.as_str()) {
            return Ok(false);
        }
        // Guard: refuse to silently discard multiple commits made after the
        // turn started. One commit is the agent's own node-scoped work (the
        // standard workflow); more than one means external/infrastructure
        // commits would be swallowed — surface them instead. The caller can
        // stash/branch those commits and retry the rollback deliberately.
        if let Ok(range) = run_git(
            &self.project_root,
            &["log", "--format=%s", &format!("{}..HEAD", target_refs.head)],
        ) {
            let subjects: Vec<&str> = range.lines().filter(|line| !line.is_empty()).collect();
            if subjects.len() > 1 {
                anyhow::bail!(
                    "rollback would discard {} commit(s) made after the node started; \
                     stash or branch them first, then retry: {}",
                    subjects.len(),
                    subjects.join(" | ")
                );
            }
        }
        run_git(&self.project_root, &["reset", "--hard", &target_refs.head]).with_context(
            || {
                format!(
                    "git reset --hard {} (rollback to {})",
                    target_refs.head, target.turn_id
                )
            },
        )?;
        Ok(true)
    }

    /// Stage 2 helper: read the checkpoint manifest directly (without mutating
    /// `CheckpointStore`) to enumerate the files `rewind` will touch. Returns
    /// relative paths for entries with state `Saved` or `Tombstone`; `Skipped`
    /// entries are excluded (rewind does nothing with them). Best-effort: an
    /// unreadable / missing manifest yields an empty list - `rewind` itself is
    /// the source of truth and will error if the snapshot is truly gone.
    fn collect_rewind_files(&self, checkpoint_turn_id: &str) -> Vec<PathBuf> {
        let manifest_path = self
            .project_root
            .join(".wgenty-code")
            .join("checkpoints")
            .join(checkpoint_turn_id)
            .join("manifest.json");
        let data = match std::fs::read_to_string(&manifest_path) {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        let manifest: Manifest = match serde_json::from_str(&data) {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        manifest
            .files
            .into_iter()
            .filter(|e| e.state != FileState::Skipped)
            .map(|e| PathBuf::from(e.path))
            .collect()
    }

    /// Stage 3 helper: delete untracked files that exist now but were NOT
    /// present at the target turn's start. `turn_start_untracked` is the
    /// baseline (preserved set). Returns the relative paths of files deleted.
    /// No-op for non-git projects (`record_git_state` returns an empty current
    /// list, so the diff is empty).
    fn delete_new_untracked(&self, turn_start_untracked: &[String]) -> Result<Vec<PathBuf>> {
        let baseline: HashSet<&str> = turn_start_untracked.iter().map(|s| s.as_str()).collect();
        let (_refs, current_untracked) = record_git_state(&self.project_root);
        let mut deleted = Vec::new();
        for rel in &current_untracked {
            if baseline.contains(rel.as_str()) {
                continue;
            }
            // The runtime's own state directory (checkpoints, snapshots,
            // session json) must never be deleted by a rollback: removing it
            // orphans in-memory state and deadlocks subsequent rollbacks.
            if rel.starts_with(".wgenty-code/") || rel == ".wgenty-code" {
                continue;
            }
            let abs = self.project_root.join(rel);
            if abs.exists() {
                std::fs::remove_file(&abs)
                    .with_context(|| format!("delete untracked: {}", abs.display()))?;
                deleted.push(PathBuf::from(rel));
            }
        }
        Ok(deleted)
    }

    // --- WorkState accessors + per-turn persistence (Task 3) ---

    /// 当前 turn 的 WorkState（只读借用）。
    pub fn work_state(&self) -> &WorkState {
        &self.work_state
    }

    /// 当前 turn 的 WorkState（可变借用，用于 set_verify_result 等调用）。
    pub fn work_state_mut(&mut self) -> &mut WorkState {
        &mut self.work_state
    }

    /// 把当前 WorkState 序列化到当前 turn 的检查点旁路文件。
    /// turn_id 取自 `self.session.current_turn`；无 active turn 时返回 Ok(())。
    pub fn capture_current_work_state(&self) -> Result<()> {
        let turn_id = match &self.session.current_turn {
            Some(id) => id.clone(),
            None => return Ok(()),
        };
        let checkpoint_turn_id = self
            .session
            .turns
            .iter()
            .find(|t| t.turn_id == turn_id)
            .map(|t| t.checkpoint_turn_id.clone())
            .ok_or_else(|| anyhow::anyhow!("current turn {turn_id} not in chain"))?;
        self.checkpoint_store
            .capture_work_state(&checkpoint_turn_id, &self.work_state)
    }

    /// 从指定 turn 的检查点旁路文件恢复 WorkState；文件缺失（legacy turn）→ default()。
    pub fn restore_work_state_for_turn(&mut self, turn_id: &str) -> Result<()> {
        let checkpoint_turn_id = self
            .session
            .turns
            .iter()
            .find(|t| t.turn_id == turn_id)
            .map(|t| t.checkpoint_turn_id.clone())
            .ok_or_else(|| anyhow::anyhow!("turn {turn_id} not in chain"))?;
        match self
            .checkpoint_store
            .restore_work_state(&checkpoint_turn_id)?
        {
            Some(state) => {
                self.work_state = state;
            }
            None => {
                self.work_state = WorkState::default();
            }
        }
        Ok(())
    }
}

/// Outcome of [`SessionCoordinator::rollback_to`].
///
/// All paths are workspace-relative (as `git` / the checkpoint manifest
/// report them). `git_reset` is `true` only when a `git reset --hard` actually
/// ran; `false` when it was skipped (non-git project, or HEAD already at the
/// target SHA).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackResult {
    pub git_reset: bool,
    pub restored_files: Vec<PathBuf>,
    pub deleted_untracked: Vec<PathBuf>,
}

/// Agent-loop hook into a [`SessionCoordinator`].
///
/// The shared `run_agent_loop` calls [`begin_turn`](Self::begin_turn) at the
/// start of every turn and [`end_turn`](Self::end_turn) at every exit path
/// (Task 7). The coordinator is shared (`Arc<RwLock<SessionCoordinator>>`)
/// between this hook and the [`VerifyGate`](super::verify_gate::VerifyGate) /
/// `verify_and_complete` tool, so turn-boundary bookkeeping and verify-gate
/// status transitions act on the same session.
///
/// Methods are synchronous: the coordinator uses `std::sync::RwLock` and never
/// holds a guard across `.await`. Errors are returned as `String` (the loop
/// logs them at `warn` and continues - the session is an auxiliary layer that
/// must not abort the agent turn).
///
/// The 兜底 (`mark_unverified_if_incomplete`) lives on `VerifyGate`, not here:
/// the frontend owns the gate and invokes it at session close. Keeping it off
/// this port avoids a `coordinator -> verify_gate` dependency and keeps the
/// loop-facing surface minimal (turn boundaries only).
pub trait SessionCoordinatorPort: Send + Sync {
    /// Open a new turn: allocate a checkpoint snapshot, record git refs +
    /// untracked, append to the turn chain, persist `session.json`.
    fn begin_turn(&self) -> Result<(), String>;
    /// Seal the current turn: refresh `updated_at`, persist `session.json`.
    fn end_turn(&self) -> Result<(), String>;
}

impl SessionCoordinatorPort for Arc<RwLock<SessionCoordinator>> {
    fn begin_turn(&self) -> Result<(), String> {
        self.write()
            .map_err(|e| format!("coordinator write lock: {e}"))?
            .begin_turn()
            .map(|_| ())
            .map_err(|e| format!("begin_turn: {e}"))
    }

    fn end_turn(&self) -> Result<(), String> {
        self.write()
            .map_err(|e| format!("coordinator write lock: {e}"))?
            .end_turn()
            .map_err(|e| format!("end_turn: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_session::NoHooks;
    use tempfile::tempdir;

    fn make_coordinator(dir: &Path) -> SessionCoordinator {
        let store = Arc::new(CheckpointStore::new(dir));
        SessionCoordinator::new("es-test".into(), SessionSource::AgentSelf, dir, store).unwrap()
    }

    #[test]
    fn new_creates_session_dir_and_json() {
        let dir = tempdir().unwrap();
        let coord = make_coordinator(dir.path());
        assert!(coord.session_dir().join("session.json").exists());
        assert_eq!(coord.session().status, SessionStatus::InProgress);
        assert!(coord.session().turns.is_empty());
        assert_eq!(coord.session().current_turn, None);
        // session_dir is <project>/.wgenty-code/snapshots/<session_id>/
        assert!(coord
            .session_dir()
            .ends_with(".wgenty-code/snapshots/es-test"));
    }

    #[test]
    fn open_or_create_restores_existing_session_and_active_work_state() {
        let dir = tempdir().expect("create tempdir");
        let store = Arc::new(CheckpointStore::new(dir.path()));
        let mut original = SessionCoordinator::new(
            "resume".into(),
            SessionSource::AgentSelf,
            dir.path(),
            Arc::clone(&store),
        )
        .expect("create original coordinator");
        original.begin_turn().expect("begin original turn");
        original
            .work_state_mut()
            .set_requirement(Some("keep me".into()));
        original
            .capture_current_work_state()
            .expect("persist original work state");

        let restored = SessionCoordinator::open_or_create(
            "resume".into(),
            SessionSource::AgentSelf,
            dir.path(),
            store,
        )
        .expect("restore existing coordinator");

        assert_eq!(restored.current_turn_id(), Some("turn-0"));
        assert_eq!(restored.work_state().requirement(), Some("keep me"));
    }

    #[test]
    fn open_or_create_corrupt_session_does_not_replace_snapshot() {
        let dir = tempdir().expect("create tempdir");
        let session_dir = dir.path().join(".wgenty-code/snapshots/resume");
        std::fs::create_dir_all(&session_dir).expect("create session directory");
        let snapshot = b"not valid json";
        std::fs::write(session_dir.join("session.json"), snapshot).expect("write corrupt state");

        let error = SessionCoordinator::open_or_create(
            "resume".into(),
            SessionSource::AgentSelf,
            dir.path(),
            Arc::new(CheckpointStore::new(dir.path())),
        )
        .err()
        .expect("corrupt existing snapshot must fail closed");

        assert!(error.to_string().contains("load existing session"));
        assert_eq!(
            std::fs::read(session_dir.join("session.json")).expect("read original snapshot"),
            snapshot
        );
    }

    #[test]
    fn begin_turn_appends_and_sets_current() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        let turn_id = coord.begin_turn().unwrap().turn_id.clone();
        assert_eq!(turn_id, "turn-0");
        assert_eq!(coord.session().turns.len(), 1);
        assert_eq!(coord.session().current_turn.as_deref(), Some("turn-0"));
        let t = &coord.session().turns[0];
        assert_eq!(t.turn_id, "turn-0");
        assert_eq!(t.parent, None);
        assert!(!t.checkpoint_turn_id.is_empty());
        // Non-git tempdir: record_git_state degrades to None / empty.
        assert_eq!(t.git_refs, None);
        assert!(t.untracked_files.is_empty());
    }

    #[test]
    fn begin_turn_links_checkpoint_store() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        let ct_id = coord.session().turns[0].checkpoint_turn_id.clone();
        // Lazy snapshots: begin_turn allocates the id but does NOT materialize
        // the snapshot dir/manifest — try_capture_file does that on first
        // capture. After begin_turn alone, no manifest exists yet.
        let checkpoint_root = dir.path().join(".wgenty-code").join("checkpoints");
        assert!(!checkpoint_root.join(&ct_id).join("manifest.json").exists());
        // Capturing a file materializes it under the same checkpoint id.
        coord
            .checkpoint_store()
            .try_capture_file(&ct_id, "a.txt")
            .unwrap();
        assert!(checkpoint_root.join(&ct_id).join("manifest.json").exists());
    }

    #[test]
    fn begin_turn_lazy_snapshot_leaves_no_empty_dir() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        // Pure-chat turns: no manifest.json is ever written. The turn dir may
        // still exist (work_state.json sidecar), but `list()` — and therefore
        // the checkpoints panel / undo picker — shows nothing, and the sidecar
        // dirs never count against the snapshot prune budget.
        let checkpoint_root = dir.path().join(".wgenty-code").join("checkpoints");
        let manifests: Vec<_> = std::fs::read_dir(&checkpoint_root)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .filter(|e| e.path().join("manifest.json").is_file())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert!(
            manifests.is_empty(),
            "no snapshot manifests expected: {manifests:?}"
        );
        assert!(coord.checkpoint_store().list().unwrap().is_empty());
    }

    #[test]
    fn end_turn_persists_and_errors_without_active_turn() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        let err = coord.end_turn().unwrap_err();
        assert!(format!("{err}").contains("no active turn"));
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        let loaded = SessionState::load(coord.session_dir()).unwrap();
        assert_eq!(loaded.turns.len(), 1);
        assert_eq!(loaded.current_turn.as_deref(), Some("turn-0"));
    }

    #[test]
    fn consecutive_begin_end_form_chain() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        assert_eq!(coord.session().turns.len(), 3);
        assert_eq!(coord.session().turns[0].parent, None);
        assert_eq!(coord.session().turns[1].parent.as_deref(), Some("turn-0"));
        assert_eq!(coord.session().turns[2].parent.as_deref(), Some("turn-1"));
        assert_eq!(coord.session().current_turn.as_deref(), Some("turn-2"));
        let ids: Vec<_> = coord
            .session()
            .turns
            .iter()
            .map(|t| &t.checkpoint_turn_id)
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.windows(2).all(|w| w[0] != w[1]));
    }

    #[test]
    fn session_json_persists_across_writes() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        let loaded = SessionState::load(coord.session_dir()).unwrap();
        assert_eq!(loaded.session_id, "es-test");
        assert_eq!(loaded.turns.len(), 1);
        assert_eq!(loaded.current_turn.as_deref(), Some("turn-0"));
    }

    #[test]
    fn set_status_persists() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.set_status(SessionStatus::Failed).unwrap();
        assert_eq!(coord.session().status, SessionStatus::Failed);
        let loaded = SessionState::load(coord.session_dir()).unwrap();
        assert_eq!(loaded.status, SessionStatus::Failed);
    }

    #[test]
    fn no_tmp_residue_after_begin_end() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        coord.end_turn().unwrap();
        assert!(
            !coord.session_dir().join("session.json.tmp").exists(),
            "stale .tmp left behind"
        );
    }

    /// Initialize a git repo with one commit so `HEAD` exists. Writes a
    /// `.gitignore` so checkpoint artifacts and test scaffolding do not
    /// pollute the untracked list.
    fn init_git_repo(dir: &Path) {
        use std::process::Command;
        let cmds: &[&[&str]] = &[
            &["init"],
            &["config", "user.email", "test@wgenty.local"],
            &["config", "user.name", "wgenty test"],
            // Windows Git defaults to core.autocrlf=true, which rewrites the
            // committed `seed\n` into `seed\r\n` on checkout and breaks the
            // byte-exact assertions below. Pin the repo to LF-only.
            &["config", "core.autocrlf", "false"],
        ];
        for args in cmds {
            let status = Command::new("git")
                .args(*args)
                .current_dir(dir)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {:?} failed", args);
        }
        // Ignore checkpoint artifacts + tmp scratch files.
        std::fs::write(dir.join(".gitignore"), ".wgenty-code/\n*.tmp\n").unwrap();
        std::fs::write(dir.join("seed.txt"), "seed\n").unwrap();
        let status = Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add");
        assert!(status.success(), "git add failed");
        let status = Command::new("git")
            .args(["commit", "-m", "seed"])
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(status.success(), "git commit failed");
    }

    #[test]
    fn begin_turn_records_git_head_in_git_repo() {
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        let t = &coord.session().turns[0];
        let refs = t
            .git_refs
            .as_ref()
            .expect("git repo should record HEAD at begin_turn");
        assert!(!refs.head.is_empty(), "HEAD sha should be non-empty");
        assert!(
            refs.head.chars().all(|c| c.is_ascii_hexdigit()),
            "HEAD should be hex: {}",
            refs.head
        );
    }

    #[test]
    fn begin_turn_records_untracked_files_in_git_repo() {
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        std::fs::write(dir.path().join("scratch.log"), "x\n").unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        let t = &coord.session().turns[0];
        assert!(
            t.untracked_files.iter().any(|f| f == "scratch.log"),
            "scratch.log should be recorded as untracked: {:?}",
            t.untracked_files
        );
        assert!(
            !t.untracked_files.iter().any(|f| f == "seed.txt"),
            "seed.txt is tracked, must not be untracked: {:?}",
            t.untracked_files
        );
        // .wgenty-code/ is gitignored, so checkpoint artifacts must not appear.
        assert!(
            !t.untracked_files
                .iter()
                .any(|f| f.starts_with(".wgenty-code/")),
            ".wgenty-code/ is gitignored, must not appear: {:?}",
            t.untracked_files
        );
    }

    // ---- Task 4: rollback_to tests ----

    /// Run `git` in `dir` and assert success; return trimmed stdout.
    fn git_run(dir: &Path, args: &[&str]) -> String {
        use std::process::Command;
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// `git commit -am <msg>` helper for test setup.
    fn git_commit(dir: &Path, msg: &str) {
        git_run(dir, &["add", "."]);
        git_run(dir, &["commit", "-m", msg]);
    }

    #[test]
    fn rollback_refuses_when_multiple_commits_sit_between_head_and_target() {
        // A rollback must never silently swallow commits made after the
        // node started but outside its work: more than one commit between
        // HEAD and the turn-start SHA means external/infrastructure work
        // would be discarded — refuse and surface the subjects instead.
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0

        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        git_commit(dir.path(), "external-a");
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        git_commit(dir.path(), "external-b");

        let err = coord.rollback_to("turn-0", &NoHooks).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("2 commit(s)"),
            "error surfaces the count: {message}"
        );
        assert!(
            message.contains("external-a") && message.contains("external-b"),
            "commit subjects listed: {message}"
        );
    }

    #[test]
    fn rollback_single_commit_between_head_and_target_is_allowed() {
        // One commit is the agent's own node-scoped work (the standard
        // workflow, e.g. rollback_resets_git_head_when_commit_made); the
        // guard only trips on multiple commits.
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();

        std::fs::write(dir.path().join("seed.txt"), "modified\n").unwrap();
        git_commit(dir.path(), "agent work");

        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert!(result.git_reset);
    }

    #[test]
    fn rollback_never_deletes_runtime_state_directory() {
        // .wgenty-code/ holds the runtime's own checkpoints and session
        // state; untracked cleanup must skip it even when it appears in the
        // untracked list (no gitignore protection).
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();

        let state_file = dir
            .path()
            .join(".wgenty-code/checkpoints/deadbeef/work_state.json");
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        std::fs::write(&state_file, "{}").unwrap();
        std::fs::write(dir.path().join("scratch.txt"), "x\n").unwrap();

        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert!(
            result
                .deleted_untracked
                .iter()
                .any(|p| p.ends_with("scratch.txt")),
            "ordinary new untracked files are still cleaned: {:?}",
            result.deleted_untracked
        );
        assert!(
            state_file.exists(),
            "runtime state directory must survive rollback"
        );
    }

    #[test]
    fn rollback_resets_git_head_when_commit_made() {
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0, head = sha0
        let sha0 = coord.session().turns[0]
            .git_refs
            .as_ref()
            .expect("git_refs")
            .head
            .clone();
        // Modify a tracked file and commit -> HEAD advances.
        std::fs::write(dir.path().join("seed.txt"), "modified\n").unwrap();
        git_commit(dir.path(), "change seed");
        let sha1 = git_run(dir.path(), &["rev-parse", "HEAD"]);
        assert_ne!(sha0, sha1, "commit should advance HEAD");

        coord.begin_turn().unwrap(); // turn-1, head = sha1
        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert!(result.git_reset, "git reset --hard should have run");
        // HEAD is back to turn-0's SHA.
        let head_after = git_run(dir.path(), &["rev-parse", "HEAD"]);
        assert_eq!(head_after, sha0, "HEAD should be reset to turn-0 start");
        // The committed change is reverted.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("seed.txt")).unwrap(),
            "seed\n",
            "tracked file should be restored to turn-0 commit"
        );
    }

    #[test]
    fn rollback_skips_git_reset_when_head_unchanged() {
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        let sha0 = coord.session().turns[0]
            .git_refs
            .as_ref()
            .expect("git_refs")
            .head
            .clone();
        // Checkpointed edit to a tracked file (no commit -> HEAD unchanged).
        let ct0 = coord.session().turns[0].checkpoint_turn_id.clone();
        coord
            .checkpoint_store()
            .try_capture_file(&ct0, "seed.txt")
            .unwrap();
        std::fs::write(dir.path().join("seed.txt"), "edited\n").unwrap();
        coord.begin_turn().unwrap(); // turn-1, head still sha0
        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert!(
            !result.git_reset,
            "git reset should be skipped when HEAD unchanged"
        );
        assert_eq!(
            git_run(dir.path(), &["rev-parse", "HEAD"]),
            sha0,
            "HEAD must not move"
        );
        // Rewind still restored the checkpointed pre-edit content.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("seed.txt")).unwrap(),
            "seed\n",
            "rewind should restore pre-edit content even without git reset"
        );
        assert!(
            result
                .restored_files
                .iter()
                .any(|p| p.to_string_lossy() == "seed.txt"),
            "restored_files should list seed.txt: {:?}",
            result.restored_files
        );
    }

    #[test]
    fn rollback_rewinds_pre_edit_and_deletes_tombstone() {
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        // a.txt is a TRACKED file at turn-0 start (committed before begin_turn).
        // This is the "file existed, was edited" case -> Saved on rewind.
        std::fs::write(dir.path().join("a.txt"), "original\n").unwrap();
        git_run(dir.path(), &["add", "a.txt"]);
        git_run(dir.path(), &["commit", "-m", "add a.txt"]);
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        let ct0 = coord.session().turns[0].checkpoint_turn_id.clone();
        // File A (tracked): pre-edit captured, then modified.
        coord
            .checkpoint_store()
            .try_capture_file(&ct0, "a.txt")
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "modified\n").unwrap();
        // File B (new): does not exist at capture -> Tombstone; then created.
        coord
            .checkpoint_store()
            .try_capture_file(&ct0, "b_new.txt")
            .unwrap();
        std::fs::write(dir.path().join("b_new.txt"), "created\n").unwrap();
        coord.begin_turn().unwrap(); // turn-1
        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        // Pre-edit content restored (tracked file, rewind restores it; not
        // touched by delete-untracked since it's tracked).
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "original\n",
            "rewind should restore a.txt pre-edit content"
        );
        // Tombstoned new file deleted (by rewind; also would be caught by
        // delete-untracked since it wasn't in turn-0 baseline).
        assert!(
            !dir.path().join("b_new.txt").exists(),
            "rewind should delete the tombstoned new file"
        );
        let restored: Vec<String> = result
            .restored_files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            restored.iter().any(|f| f == "a.txt"),
            "a.txt in restored_files: {:?}",
            restored
        );
        assert!(
            restored.iter().any(|f| f == "b_new.txt"),
            "b_new.txt in restored_files: {:?}",
            restored
        );
    }

    #[test]
    fn rollback_deletes_new_untracked_preserves_pre_existing() {
        let dir = tempdir().unwrap();
        init_git_repo(dir.path());
        // Pre-existing untracked file before turn-0.
        std::fs::write(dir.path().join("pre.log"), "pre\n").unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0, untracked = ["pre.log"]
        assert!(
            coord.session().turns[0]
                .untracked_files
                .iter()
                .any(|f| f == "pre.log"),
            "pre.log should be in turn-0 untracked baseline"
        );
        // New untracked file created during turn-0 (non-checkpointed).
        std::fs::write(dir.path().join("new.log"), "new\n").unwrap();
        coord.begin_turn().unwrap(); // turn-1
        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert!(
            !dir.path().join("new.log").exists(),
            "new untracked file should be deleted"
        );
        assert!(
            dir.path().join("pre.log").exists(),
            "pre-existing untracked file must be preserved"
        );
        let deleted: Vec<String> = result
            .deleted_untracked
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            deleted.iter().any(|f| f == "new.log"),
            "new.log in deleted_untracked: {:?}",
            deleted
        );
        assert!(
            !deleted.iter().any(|f| f == "pre.log"),
            "pre.log must NOT be in deleted_untracked: {:?}",
            deleted
        );
    }

    #[test]
    fn rollback_in_non_git_project_only_rewinds() {
        let dir = tempdir().unwrap();
        // No git init - non-git project.
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0, git_refs None, untracked []
        assert_eq!(coord.session().turns[0].git_refs, None);
        let ct0 = coord.session().turns[0].checkpoint_turn_id.clone();
        std::fs::write(dir.path().join("x.txt"), "original\n").unwrap();
        coord
            .checkpoint_store()
            .try_capture_file(&ct0, "x.txt")
            .unwrap();
        std::fs::write(dir.path().join("x.txt"), "edited\n").unwrap();
        coord.begin_turn().unwrap(); // turn-1
        let result = coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert!(!result.git_reset, "non-git project must skip git reset");
        assert!(
            result.deleted_untracked.is_empty(),
            "non-git project has no untracked deletion"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("x.txt")).unwrap(),
            "original\n",
            "rewind should still restore pre-edit in non-git project"
        );
    }

    #[test]
    fn rollback_invokes_hook_with_from_and_to() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingHook {
            seen: Mutex<Vec<RollbackContext>>,
        }
        impl SessionHooks for RecordingHook {
            fn rollback_triggered(&self, ctx: &RollbackContext) {
                self.seen.lock().unwrap().push(ctx.clone());
            }
        }

        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        coord.begin_turn().unwrap(); // turn-1, current = turn-1
        let hooks = RecordingHook::default();
        coord.rollback_to("turn-0", &hooks).unwrap();
        let seen = hooks.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "rollback_triggered should fire once");
        assert_eq!(seen[0].from_turn.as_deref(), Some("turn-1"));
        assert_eq!(seen[0].to_turn, "turn-0");
        assert_eq!(seen[0].session_id, "es-test");
    }

    #[test]
    fn rollback_updates_current_turn_and_persists() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        coord.begin_turn().unwrap(); // turn-1
        assert_eq!(coord.session().current_turn.as_deref(), Some("turn-1"));
        coord.rollback_to("turn-0", &NoHooks).unwrap();
        assert_eq!(
            coord.session().current_turn.as_deref(),
            Some("turn-0"),
            "current_turn should move back to turn-0"
        );
        let loaded = SessionState::load(coord.session_dir()).unwrap();
        assert_eq!(loaded.current_turn.as_deref(), Some("turn-0"));
    }

    #[test]
    fn rollback_unknown_turn_errors() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        let err = coord.rollback_to("turn-99", &NoHooks).unwrap_err();
        assert!(
            format!("{err}").contains("not found"),
            "error should mention not found: {err}"
        );
        // current_turn unchanged.
        assert_eq!(coord.session().current_turn.as_deref(), Some("turn-0"));
    }

    // --- Node accessor tests (Task 5) ---

    use crate::exec_session::node::{Node, NodeContract, NodeStatus};

    fn make_node(id: &str, status: NodeStatus, turn_id: &str) -> Node {
        Node {
            id: id.to_string(),
            contract: NodeContract {
                goal: "test goal".to_string(),
                verify_commands: vec!["echo ok".to_string()],
                compile_commands: vec![],
                test_commands: vec![],
                verification_profile: crate::exec_session::VerificationProfile::None,
                expected_files: vec![],
            },
            status,
            start_turn_id: turn_id.to_string(),
            retry_count: 0,
            verify_log_path: String::new(),
            created_at: "2026-07-20T00:00:00+00:00".to_string(),
        }
    }

    #[test]
    fn add_node_sets_current_and_persists() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        let node = make_node("n1", NodeStatus::Running, "turn-0");
        coord.add_node(node).unwrap();

        assert_eq!(coord.session().node_states.len(), 1);
        assert_eq!(coord.session().current_node.as_deref(), Some("n1"));
        assert_eq!(coord.current_node().unwrap().id, "n1");

        // Persisted to disk.
        let loaded = SessionState::load(coord.session_dir()).unwrap();
        assert_eq!(loaded.node_states.len(), 1);
        assert_eq!(loaded.current_node.as_deref(), Some("n1"));
    }

    #[test]
    fn update_node_status_persists() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        coord
            .add_node(make_node("n1", NodeStatus::Running, "turn-0"))
            .unwrap();

        coord
            .update_node_status("n1", NodeStatus::Verified)
            .unwrap();
        assert_eq!(coord.current_node().unwrap().status, NodeStatus::Verified);

        let loaded = SessionState::load(coord.session_dir()).unwrap();
        assert_eq!(loaded.node_states[0].status, NodeStatus::Verified);
    }

    #[test]
    fn truncate_nodes_after_removes_and_resets_current() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
        coord
            .add_node(make_node("n1", NodeStatus::Verified, "turn-0"))
            .unwrap();
        coord.begin_turn().unwrap(); // turn-1
        coord
            .add_node(make_node("n2", NodeStatus::Failed, "turn-1"))
            .unwrap();

        let removed = coord.truncate_nodes_after("n1").unwrap();
        assert_eq!(removed, vec!["n2".to_string()]);
        assert_eq!(coord.session().node_states.len(), 1);
        assert_eq!(coord.session().current_node.as_deref(), Some("n1"));
    }

    #[test]
    fn current_turn_id_returns_active_turn() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        assert_eq!(coord.current_turn_id(), None);
        coord.begin_turn().unwrap();
        assert_eq!(coord.current_turn_id(), Some("turn-0"));
    }

    // --- Task 3: WorkState turn inheritance + persistence ---

    #[test]
    fn begin_turn_inherits_requirement_and_resets_verify_result() {
        // turn-0 写 requirement + verify_result，begin_turn 推进到 turn-1：
        // requirement 保留，verify_result / step_log（及所有产物字段）清空。
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord
            .work_state_mut()
            .set_requirement(Some("实现 WorkState".into()));
        coord
            .work_state_mut()
            .set_verify_result(
                crate::org_graph::NodeType::Verification,
                crate::org_graph::VerifyOutcome {
                    success: false,
                    fail_reason: Some(crate::org_graph::VerifyFailureKind::CommandFailed {
                        exit_code: Some(1),
                        stderr: "boom".into(),
                    }),
                },
            )
            .expect("Verification may write verify_result");
        coord.begin_turn().unwrap();
        let ws = coord.work_state();
        assert_eq!(ws.requirement(), Some("实现 WorkState"));
        assert!(
            ws.verify_result(crate::org_graph::NodeType::Verification)
                .expect("Verification may read")
                .is_none(),
            "verify_result must reset on begin_turn"
        );
        assert!(
            ws.step_log().is_empty(),
            "step_log must reset on begin_turn"
        );
    }

    #[test]
    fn begin_turn_immediate_restore_preserves_inherited_graph_audit() {
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord
            .work_state_mut()
            .append_graph_audit(crate::org_graph::GraphAuditEvent {
                node_id: "n1".into(),
                attempt: 1,
                kind: crate::org_graph::GraphAuditKind::ProfileResolved,
                anchor: None,
                adapted: None,
                parent_node_id: None,
                commands: Vec::new(),
                route: None,
                profile: Some(crate::org_graph::GraphAuditProfile::Rust),
                resolved_commands: None,
                budget: None,
                timestamp: "2026-08-12T00:00:00Z".into(),
            });

        let turn_id = coord.begin_turn().expect("begin turn").turn_id.clone();
        coord
            .restore_work_state_for_turn(&turn_id)
            .expect("restore state captured by begin_turn");

        let audit = coord.work_state().graph_audit();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].node_id, "n1");
        assert_eq!(
            audit[0].kind,
            crate::org_graph::GraphAuditKind::ProfileResolved
        );
    }

    #[test]
    fn capture_and_restore_work_state_survives_roundtrip() {
        // 写 WorkState → capture_current_work_state → 模拟崩溃（丢弃内存状态）→
        // restore_work_state_for_turn → 字段完整恢复。
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap();
        let turn_id = coord.current_turn_id().unwrap().to_string();
        coord
            .work_state_mut()
            .set_verify_result(
                crate::org_graph::NodeType::Verification,
                crate::org_graph::VerifyOutcome {
                    success: false,
                    fail_reason: Some(crate::org_graph::VerifyFailureKind::BoundaryViolation {
                        unexpected_files: vec!["src/oops.rs".into()],
                    }),
                },
            )
            .expect("Verification may write verify_result");
        coord.capture_current_work_state().unwrap();
        // 模拟崩溃：清空内存 WorkState。
        *coord.work_state_mut() = crate::org_graph::WorkState::default();
        assert!(coord
            .work_state()
            .verify_result(crate::org_graph::NodeType::Verification)
            .expect("Verification may read")
            .is_none());
        // 从持久化恢复。
        coord.restore_work_state_for_turn(&turn_id).unwrap();
        let ws = coord.work_state();
        let outcome = ws
            .verify_result(crate::org_graph::NodeType::Verification)
            .expect("Verification may read")
            .expect("restored");
        assert!(!outcome.success);
        match &outcome.fail_reason {
            Some(crate::org_graph::VerifyFailureKind::BoundaryViolation { unexpected_files }) => {
                assert_eq!(unexpected_files.clone(), vec!["src/oops.rs".to_string()]);
            }
            other => panic!("expected BoundaryViolation, got {:?}", other),
        }
    }

    #[test]
    fn rollback_restores_work_state_for_target_turn() {
        // spec SHALL: rollback 后从目标 turn 的检查点快照恢复结构化工作产物。
        let dir = tempdir().unwrap();
        let mut coord = make_coordinator(dir.path());
        coord.begin_turn().unwrap(); // turn-0
                                     // Seed turn-0's work_state snapshot (simulating what verify_node's capture does).
        coord
            .work_state_mut()
            .set_verify_result(
                crate::org_graph::NodeType::Verification,
                crate::org_graph::VerifyOutcome {
                    success: false,
                    fail_reason: Some(crate::org_graph::VerifyFailureKind::CommandFailed {
                        exit_code: Some(2),
                        stderr: "seeded".into(),
                    }),
                },
            )
            .unwrap();
        coord.capture_current_work_state().unwrap();
        // Move to turn-1 — begin_turn resets work_state (verify_result → None).
        coord.begin_turn().unwrap();
        assert!(coord
            .work_state()
            .verify_result(crate::org_graph::NodeType::Verification)
            .unwrap()
            .is_none());
        // Roll back to turn-0 — work_state must restore to turn-0's snapshot.
        coord.rollback_to("turn-0", &NoHooks).unwrap();
        let outcome = coord
            .work_state()
            .verify_result(crate::org_graph::NodeType::Verification)
            .unwrap()
            .expect("restored from turn-0 snapshot");
        assert!(!outcome.success);
        assert!(matches!(
            &outcome.fail_reason,
            Some(crate::org_graph::VerifyFailureKind::CommandFailed {
                exit_code: Some(2),
                ..
            })
        ));
    }
}
