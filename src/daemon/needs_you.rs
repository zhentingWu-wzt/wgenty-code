//! Persistent Needs you inbox (change `needs-you-core`).
//!
//! Cross-session list of human decisions the agent is waiting on —
//! `ask_user_question` prompts and subagent policy `Ask` approvals — stored
//! as a single JSON file so a daemon restart no longer loses them. Both
//! bridges report lifecycle transitions through [`NeedsYouSink`]; this store
//! is the daemon-side implementation.
//!
//! Persistence: whole-file rewrite (temp file 0600 + rename) on every
//! mutation. Entry count is tens, mutation frequency is "once per human
//! decision", so the simplicity beats a sqlite dependency (design D1).

use crate::daemon::global_events::{GlobalEventHub, GlobalEventKind};
use crate::teams::needs_you_sink::{NeedsYouEntry, NeedsYouKind, NeedsYouSink, NeedsYouStatus};
use chrono::{DateTime, Duration, Utc};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

/// File name under the user config dir (`~/.wgenty-code/`).
pub const NEEDS_YOU_FILE: &str = "needs-you.json";

/// Default retention for resolved entries (design D4).
pub const RESOLVED_RETENTION_DAYS: i64 = 7;

/// Run retention pruning every N ticks of the 30s cleanup loop (20 → 10 min).
pub const PRUNE_EVERY_TICKS: u64 = 20;

/// File format version; bump when the entry shape changes incompatibly.
const FILE_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct FileFormat {
    version: u32,
    #[serde(default)]
    entries: Vec<NeedsYouEntry>,
}

/// Event bus handle: the daemon-wide hub plus its seq counter. Injected by
/// `DaemonState::new` so every `DaemonState` (one per test, one in
/// production) publishes into its own hub with its own seq space.
#[derive(Clone)]
pub struct NeedsYouEventBus {
    hub: GlobalEventHub,
    seq: Arc<AtomicU64>,
}

impl NeedsYouEventBus {
    pub fn new(hub: GlobalEventHub, seq: Arc<AtomicU64>) -> Self {
        Self { hub, seq }
    }
}

/// Persistence + in-memory index for the Needs you inbox.
pub struct NeedsYouStore {
    inner: Arc<RwLock<Vec<NeedsYouEntry>>>,
    path: PathBuf,
    event_bus: RwLock<Option<NeedsYouEventBus>>,
}

impl NeedsYouStore {
    /// Construct an empty store bound to `path`. Call [`Self::load`] to read
    /// an existing file.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Vec::new())),
            path: path.into(),
            event_bus: RwLock::new(None),
        }
    }

    /// Route lifecycle events to the daemon-wide global event hub.
    pub fn with_event_bus(&self, bus: NeedsYouEventBus) {
        *self.event_bus.write().expect("needs-you event bus lock") = Some(bus);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the file into memory. A missing file is an empty inbox; a
    /// corrupt file is reported (the caller logs a warning and continues
    /// with an empty inbox rather than blocking daemon startup).
    pub fn load(&self) -> anyhow::Result<()> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(anyhow::anyhow!("read {}: {e}", self.path.display()));
            }
        };
        if content.trim().is_empty() {
            return Ok(());
        }
        let parsed: FileFormat = serde_json::from_str(&content)
            .map_err(|e| anyhow::anyhow!("parse {}: {e}", self.path.display()))?;
        let mut entries = parsed.entries;
        // Newest first keeps `list` a filter (no re-sort on every read).
        entries.sort_by_key(|e| std::cmp::Reverse(e.created_at));
        *self.inner.write().expect("needs-you store lock") = entries;
        Ok(())
    }

    /// Snapshot for tests and the handler layer.
    pub fn snapshot(&self) -> Vec<NeedsYouEntry> {
        self.inner.read().expect("needs-you store lock").clone()
    }

    /// Filtered, `created_at`-descending view.
    ///
    /// `status`: `None` / `Some("all")` → everything; `Some("pending")` /
    /// `Some("resolved")` → that status only. Unknown values fall back to all.
    pub fn list(&self, status: Option<&str>, session_id: Option<&str>) -> Vec<NeedsYouEntry> {
        let guard = self.inner.read().expect("needs-you store lock");
        let mut out: Vec<NeedsYouEntry> = guard
            .iter()
            .filter(|e| match status {
                None | Some("all") | Some("") => true,
                Some("pending") => e.status == NeedsYouStatus::Pending,
                Some("resolved") => e.status == NeedsYouStatus::Resolved,
                Some(_) => true,
            })
            .filter(|e| session_id.is_none_or(|sid| e.session_id == sid))
            .cloned()
            .collect();
        // Explicit sort: the Vec order is insertion order (newest inserted at
        // the head at runtime, sorted on load) — never rely on it for output.
        out.sort_by_key(|e| std::cmp::Reverse(e.created_at));
        out
    }

    pub fn count_pending(&self) -> usize {
        self.inner
            .read()
            .expect("needs-you store lock")
            .iter()
            .filter(|e| e.status == NeedsYouStatus::Pending)
            .count()
    }

    pub fn get(&self, id: &str) -> Option<NeedsYouEntry> {
        self.inner
            .read()
            .expect("needs-you store lock")
            .iter()
            .find(|e| e.id == id)
            .cloned()
    }

    pub fn get_pending(&self, id: &str) -> Option<NeedsYouEntry> {
        self.get(id).filter(|e| e.status == NeedsYouStatus::Pending)
    }

    /// Insert a new pending entry, or re-arm an existing resolved one (a
    /// re-registered request id after restart). Returns the stored entry.
    pub fn upsert_pending(&self, entry: NeedsYouEntry) -> NeedsYouEntry {
        let mut guard = self.inner.write().expect("needs-you store lock");
        match guard.iter_mut().find(|e| e.id == entry.id) {
            Some(existing) => {
                *existing = entry.clone();
            }
            None => guard.insert(0, entry.clone()),
        }
        drop(guard);
        self.persist_locked_inner();
        self.publish(
            &entry.id,
            entry.kind,
            "pending",
            &entry.session_id,
            &entry.summary,
        );
        entry
    }

    /// Insert an already-completed, non-interactive result. Returns `false`
    /// when its stable id was already present, making terminal retries idempotent.
    /// A successful insertion publishes the same resolved lifecycle event as
    /// every other newly inserted inbox entry; duplicates publish nothing.
    pub fn insert_resolved(&self, entry: NeedsYouEntry) -> bool {
        let mut guard = self.inner.write().expect("needs-you store lock");
        if guard.iter().any(|existing| existing.id == entry.id) {
            return false;
        }
        guard.insert(0, entry.clone());
        drop(guard);
        self.persist_locked_inner();
        self.publish(
            &entry.id,
            entry.kind,
            "resolved",
            &entry.session_id,
            &entry.summary,
        );
        true
    }

    /// Record the first human answer for `id`. Returns `false` when the id
    /// is unknown or already resolved (callers map that to 404/409).
    pub fn mark_resolved(&self, id: &str, resolution: serde_json::Value) -> bool {
        let (kind, session_id, summary) = {
            let mut guard = self.inner.write().expect("needs-you store lock");
            let Some(entry) = guard.iter_mut().find(|e| e.id == id) else {
                return false;
            };
            if entry.status == NeedsYouStatus::Resolved {
                return false;
            }
            entry.status = NeedsYouStatus::Resolved;
            entry.resolved_at = Some(Utc::now());
            entry.resolution = Some(resolution.clone());
            (entry.kind, entry.session_id.clone(), entry.summary.clone())
        };
        self.persist_locked_inner();
        self.publish(id, kind, "resolved", &session_id, &summary);
        true
    }

    /// Delete DELIVERED resolved entries whose delivery is older than
    /// `cutoff`. Pending entries never expire; neither do resolved answers
    /// the agent has not seen yet (`delivered_at == None`) — pruning those
    /// would silently drop a human decision. Retention starts at delivery.
    /// Returns the pruned ids so the caller can notify clients.
    pub fn prune(&self, older_than: DateTime<Utc>) -> Vec<String> {
        // Collect the broadcast fields BEFORE dropping the entries.
        let removed: Vec<NeedsYouEntry>;
        {
            let mut guard = self.inner.write().expect("needs-you store lock");
            removed = guard
                .extract_if(.., |e| e.delivered_at.is_some_and(|t| t < older_than))
                .collect();
        }
        let pruned: Vec<String> = removed.iter().map(|e| e.id.clone()).collect();
        if pruned.is_empty() {
            return pruned;
        }
        self.persist_locked_inner();
        for e in &removed {
            self.publish(&e.id, e.kind, "pruned", &e.session_id, &e.summary);
        }
        pruned
    }

    /// Convenience wrapper used by the periodic cleanup task.
    pub fn prune_default(&self) -> Vec<String> {
        self.prune(Utc::now() - Duration::days(RESOLVED_RETENTION_DAYS))
    }

    /// Late answers for `session_id` that the agent has not seen yet,
    /// oldest resolution first. `run_session_turn` injects these into the
    /// turn's input context and then calls [`Self::mark_delivered`].
    pub fn undelivered_for_session(&self, session_id: &str) -> Vec<NeedsYouEntry> {
        let mut out: Vec<NeedsYouEntry> = self
            .inner
            .read()
            .expect("needs-you store lock")
            .iter()
            .filter(|e| {
                matches!(e.kind, NeedsYouKind::Question | NeedsYouKind::Permission)
                    && e.session_id == session_id
                    && e.status == NeedsYouStatus::Resolved
                    && e.delivered_at.is_none()
            })
            .cloned()
            .collect();
        out.sort_by_key(|e| e.resolved_at);
        out
    }

    /// Stamp `delivered_at` on the given entries after they have been seeded
    /// into a turn's history. Unknown ids are ignored; the returned count is
    /// how many were actually stamped (persisted once).
    pub fn mark_delivered(&self, ids: &[String]) -> usize {
        let now = Utc::now();
        let stamped;
        {
            let mut guard = self.inner.write().expect("needs-you store lock");
            stamped = guard
                .iter_mut()
                .filter(|e| e.delivered_at.is_none() && ids.iter().any(|id| id == &e.id))
                .map(|e| e.delivered_at = Some(now))
                .count();
        }
        if stamped > 0 {
            self.persist_locked_inner();
        }
        stamped
    }

    // ── internals ──────────────────────────────────────────────────────────

    /// Serialize the current state and atomically replace the file. Called
    /// with the in-memory lock already released (the Vec is cloned under the
    /// lock, then written outside it). Errors are logged, never fatal: the
    /// in-memory state stays authoritative for this process.
    fn persist_locked_inner(&self) {
        let entries = self.snapshot();
        if let Err(e) = Self::write_atomic(&self.path, &entries) {
            tracing::warn!(
                target: "wgenty::daemon",
                path = %self.path.display(),
                error = %e,
                "failed to persist Needs you inbox"
            );
        }
    }

    /// Temp file (0600) + rename, so a crash mid-write can't corrupt the
    /// inbox and a half-written file is never observed.
    fn write_atomic(path: &Path, entries: &[NeedsYouEntry]) -> anyhow::Result<()> {
        let tmp = path.with_extension("json.tmp");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| anyhow::anyhow!("create {}: {e}", parent.display()))?;
        }
        let content = serde_json::to_string_pretty(&FileFormat {
            version: FILE_VERSION,
            entries: entries.to_vec(),
        })
        .map_err(|e| anyhow::anyhow!("serialize needs-you: {e}"))?;
        std::fs::write(&tmp, content.as_bytes())
            .map_err(|e| anyhow::anyhow!("write {}: {e}", tmp.display()))?;
        // 0600: entries may carry question text and tool arguments.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| anyhow::anyhow!("chmod {}: {e}", tmp.display()))?;
        }
        std::fs::rename(&tmp, path)
            .map_err(|e| anyhow::anyhow!("rename {}: {e}", path.display()))?;
        Ok(())
    }

    fn publish(&self, id: &str, kind: NeedsYouKind, status: &str, session_id: &str, summary: &str) {
        let bus = self
            .event_bus
            .read()
            .expect("needs-you event bus lock")
            .clone();
        let Some(bus) = bus else { return };
        let event = crate::daemon::global_events::GlobalEvent {
            seq: bus.seq.fetch_add(1, Ordering::Relaxed),
            kind: GlobalEventKind::NeedsYouChanged,
            data: serde_json::json!({
                "id": id,
                "kind": kind,
                "status": status,
                "session_id": session_id,
                "summary": summary,
            }),
        };
        // No subscribers is normal (live-only bus).
        let _ = bus.hub.send(event);
    }
}

impl NeedsYouSink for NeedsYouStore {
    fn on_pending(&self, entry: NeedsYouEntry) {
        self.upsert_pending(entry);
    }

    fn on_resolved(&self, id: &str, resolution: &serde_json::Value) {
        let _ = self.mark_resolved(id, resolution.clone());
    }

    fn on_pruned(&self, _id: &str) {
        // Pruning publishes its own `pruned` event; nothing else to do.
    }
}

/// Subscribe to the hub the store publishes into (test helper / clients).
pub fn subscribe(
    bus: &NeedsYouEventBus,
) -> broadcast::Receiver<crate::daemon::global_events::GlobalEvent> {
    bus.hub.subscribe()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::global_events::{new_global_event_hub, GlobalEventKind};
    use chrono::TimeZone;

    fn temp_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join(NEEDS_YOU_FILE);
        (dir, path)
    }

    fn entry(id: &str, kind: NeedsYouKind) -> NeedsYouEntry {
        NeedsYouEntry {
            id: id.into(),
            kind,
            session_id: format!("s-{id}"),
            project: String::new(),
            summary: format!("summary {id}"),
            payload: serde_json::json!({}),
            status: NeedsYouStatus::Pending,
            created_at: Utc.with_ymd_and_hms(2026, 12, 27, 10, 0, 0).unwrap(),
            resolved_at: None,
            resolution: None,
            delivered_at: None,
        }
    }

    #[test]
    fn upsert_creates_file_with_0600_and_load_reads_back() {
        let (_dir, path) = temp_path();
        let store = NeedsYouStore::new(&path);
        store.load().expect("missing file is empty");
        assert_eq!(store.count_pending(), 0);

        store.upsert_pending(entry("a", NeedsYouKind::Question));
        assert!(path.exists(), "file written on first upsert");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = NeedsYouStore::new(&path);
        reloaded.load().expect("load back");
        assert_eq!(reloaded.count_pending(), 1);
        assert_eq!(reloaded.get("a").unwrap().kind, NeedsYouKind::Question);
    }

    #[test]
    fn mark_resolved_decrements_pending_and_records_resolution() {
        let (_dir, path) = temp_path();
        let store = NeedsYouStore::new(&path);
        store.upsert_pending(entry("q1", NeedsYouKind::Question));
        store.upsert_pending(entry("p1", NeedsYouKind::Permission));
        assert_eq!(store.count_pending(), 2);

        assert!(store.mark_resolved("q1", serde_json::json!({ "selected": ["A"] })));
        assert_eq!(store.count_pending(), 1);
        let resolved = store.get("q1").unwrap();
        assert_eq!(resolved.status, NeedsYouStatus::Resolved);
        assert!(resolved.resolved_at.is_some());
        assert_eq!(resolved.resolution.unwrap()["selected"][0], "A");

        // Second resolve of the same id is refused (409 at the HTTP layer).
        assert!(!store.mark_resolved("q1", serde_json::json!({})));
        // Unknown id is refused (404).
        assert!(!store.mark_resolved("nope", serde_json::json!({})));
    }

    #[test]
    fn list_filters_by_status_and_session_newest_first() {
        let (_dir, path) = temp_path();
        let store = NeedsYouStore::new(&path);
        let at = |d: u32| Utc.with_ymd_and_hms(2026, 12, d, 10, 0, 0).unwrap();
        let mut oldest = entry("old", NeedsYouKind::Question);
        oldest.created_at = at(26);
        let mut newest = entry("new", NeedsYouKind::Permission);
        newest.created_at = at(28);
        let mut middle = entry("other-session", NeedsYouKind::Question);
        middle.created_at = at(27);
        // Insert out of order on purpose: output must sort by created_at.
        store.upsert_pending(middle);
        store.upsert_pending(oldest);
        store.upsert_pending(newest);
        assert!(store.mark_resolved("other-session", serde_json::json!({ "approved": true })));

        let ids = |entries: &[NeedsYouEntry]| -> Vec<String> {
            entries.iter().map(|e| e.id.clone()).collect()
        };
        // Newest first.
        assert_eq!(
            ids(&store.list(None, None)),
            ["new", "other-session", "old"]
        );
        assert_eq!(ids(&store.list(Some("pending"), None)), ["new", "old"]);
        assert_eq!(ids(&store.list(Some("resolved"), None)), ["other-session"]);
        assert_eq!(ids(&store.list(Some("pending"), Some("s-old"))), ["old"]);
        assert!(store.list(Some("pending"), Some("s-none")).is_empty());
    }

    #[test]
    fn prune_removes_only_old_resolved_entries() {
        let (_dir, path) = temp_path();
        let store = NeedsYouStore::new(&path);
        store.upsert_pending(entry("ancient", NeedsYouKind::Question));
        store.upsert_pending(entry("recent", NeedsYouKind::Question));
        store.upsert_pending(entry("old-but-undelivered", NeedsYouKind::Question));
        store.upsert_pending(entry("still-pending", NeedsYouKind::Permission));
        let now = Utc::now();
        {
            let mut guard = store.inner.write().unwrap();
            let set = |guard: &mut Vec<NeedsYouEntry>,
                       id: &'static str,
                       resolved_days_ago: i64,
                       delivered_days_ago: Option<i64>| {
                let e = guard.iter_mut().find(|e| e.id == id).unwrap();
                e.status = NeedsYouStatus::Resolved;
                e.resolved_at = Some(now - Duration::days(resolved_days_ago));
                e.delivered_at = delivered_days_ago.map(|d| now - Duration::days(d));
            };
            set(&mut guard, "ancient", 8, Some(8));
            set(&mut guard, "recent", 1, Some(1));
            // Answered 30 days ago but the agent never ran a turn since:
            // must survive every prune until delivered.
            set(&mut guard, "old-but-undelivered", 30, None);
        }
        let pruned = store.prune(now - Duration::days(RESOLVED_RETENTION_DAYS));
        assert_eq!(pruned, vec!["ancient".to_string()]);
        assert!(store.get("ancient").is_none());
        assert!(store.get("recent").is_some());
        assert!(
            store.get("old-but-undelivered").is_some(),
            "undelivered answers never expire"
        );
        assert!(store.get("still-pending").is_some());
        // Pending entries survive a prune far in the future.
        assert!(store
            .prune(now + Duration::days(3650))
            .into_iter()
            .all(|id| id != "still-pending" && id != "old-but-undelivered"));
    }

    #[test]
    fn undelivered_answers_are_per_session_filtered_and_delivered_once() {
        let (_dir, path) = temp_path();
        let store = NeedsYouStore::new(&path);
        store.upsert_pending(entry("a1", NeedsYouKind::Question));
        store.upsert_pending(entry("b1", NeedsYouKind::Question));
        store.upsert_pending(entry("a-pending", NeedsYouKind::Permission));
        assert!(store.mark_resolved("a1", serde_json::json!({ "answer": "one" })));
        assert!(store.mark_resolved("b1", serde_json::json!({ "answer": "other session" })));

        // Only resolved + undelivered, only for this session. `entry()` keys
        // the session as `s-<id>`.
        let ids: Vec<String> = store
            .undelivered_for_session("s-a1")
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["a1".to_string()]);
        // Pending (never resolved) entries are not deliverable.
        assert!(store.undelivered_for_session("s-a-pending").is_empty());
        // Other sessions are isolated.
        let b: Vec<String> = store
            .undelivered_for_session("s-b1")
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(b, vec!["b1".to_string()]);

        // mark_delivered stamps once, is idempotent, ignores unknown ids.
        assert_eq!(store.mark_delivered(&["a1".into(), "nope".into()]), 1);
        assert!(store.get("a1").unwrap().delivered_at.is_some());
        assert_eq!(
            store.mark_delivered(&["a1".into()]),
            0,
            "second stamp is a no-op"
        );
        assert!(store.undelivered_for_session("s-a1").is_empty());
        // Delivered state survives a reload from disk.
        let reloaded = NeedsYouStore::new(&path);
        reloaded.load().unwrap();
        assert!(reloaded.get("a1").unwrap().delivered_at.is_some());
        assert!(reloaded.undelivered_for_session("s-b1").len() == 1);
    }

    #[test]
    fn undelivered_answers_are_ordered_by_resolution_time() {
        let (_dir, path) = temp_path();
        let store = NeedsYouStore::new(&path);
        let mut first = entry("first", NeedsYouKind::Question);
        first.session_id = "s-shared".into();
        let mut second = entry("second", NeedsYouKind::Question);
        second.session_id = "s-shared".into();
        store.upsert_pending(second);
        store.upsert_pending(first);
        assert!(store.mark_resolved("first", serde_json::json!({ "answer": "1" })));
        assert!(store.mark_resolved("second", serde_json::json!({ "answer": "2" })));
        let ids: Vec<String> = store
            .undelivered_for_session("s-shared")
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["first".to_string(), "second".to_string()]);
    }

    #[test]
    fn upsert_and_resolve_publish_needs_you_changed() {
        let (_dir, path) = temp_path();
        let hub = new_global_event_hub();
        let seq = Arc::new(AtomicU64::new(1));
        let store = NeedsYouStore::new(&path);
        store.with_event_bus(NeedsYouEventBus::new(hub.clone(), seq));
        let mut rx = hub.subscribe();

        store.upsert_pending(entry("evt", NeedsYouKind::Permission));
        let pending = rx.try_recv().expect("pending event");
        assert_eq!(pending.kind, GlobalEventKind::NeedsYouChanged);
        assert_eq!(pending.data["status"], "pending");
        assert_eq!(pending.data["id"], "evt");
        assert_eq!(pending.data["kind"], "permission");
        assert_eq!(pending.data["summary"], "summary evt");

        assert!(store.mark_resolved("evt", serde_json::json!({ "approved": true })));
        let resolved = rx.try_recv().expect("resolved event");
        assert_eq!(resolved.data["status"], "resolved");
        assert_eq!(resolved.data["session_id"], "s-evt");
        // Same monotonic seq space as every other global event.
        assert_eq!(resolved.seq, pending.seq + 1);
    }

    #[test]
    fn insert_resolved_publishes_result_lifecycle_once() {
        let (_dir, path) = temp_path();
        let hub = new_global_event_hub();
        let store = NeedsYouStore::new(&path);
        store.with_event_bus(NeedsYouEventBus::new(
            hub.clone(),
            Arc::new(AtomicU64::new(41)),
        ));
        let mut rx = hub.subscribe();
        let mut result = entry("automation-result:run-7", NeedsYouKind::AutomationResult);
        result.status = NeedsYouStatus::Resolved;
        result.resolved_at = Some(Utc::now());
        result.delivered_at = result.resolved_at;

        assert!(store.insert_resolved(result.clone()));
        let published = rx.try_recv().expect("resolved result event");
        assert_eq!(published.seq, 41);
        assert_eq!(published.kind, GlobalEventKind::NeedsYouChanged);
        assert_eq!(published.data["id"], result.id);
        assert_eq!(published.data["kind"], "automation_result");
        assert_eq!(published.data["status"], "resolved");
        assert_eq!(published.data["session_id"], result.session_id);
        assert_eq!(published.data["summary"], result.summary);
        assert_eq!(store.get(&result.id), Some(result.clone()));

        assert!(!store.insert_resolved(result));
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::broadcast::error::TryRecvError::Empty,
            "a duplicate insert must not publish another lifecycle event"
        );
    }

    #[test]
    fn prune_publishes_pruned_events() {
        let (_dir, path) = temp_path();
        let hub = new_global_event_hub();
        let store = NeedsYouStore::new(&path);
        store.with_event_bus(NeedsYouEventBus::new(
            hub.clone(),
            Arc::new(AtomicU64::new(1)),
        ));
        let mut rx = hub.subscribe();
        store.upsert_pending(entry("gone", NeedsYouKind::Question));
        let _ = rx.try_recv(); // pending
        {
            let mut guard = store.inner.write().unwrap();
            let e = guard.iter_mut().find(|e| e.id == "gone").unwrap();
            e.status = NeedsYouStatus::Resolved;
            e.resolved_at = Some(Utc::now() - Duration::days(30));
            e.delivered_at = Some(Utc::now() - Duration::days(30));
        }
        assert_eq!(store.prune_default(), vec!["gone".to_string()]);
        let ev = rx.try_recv().expect("pruned event");
        assert_eq!(ev.data["status"], "pruned");
        assert_eq!(ev.data["id"], "gone");
    }

    #[test]
    fn corrupt_file_is_reported_not_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NEEDS_YOU_FILE);
        std::fs::write(&path, "{ not json").unwrap();
        let store = NeedsYouStore::new(&path);
        assert!(store.load().is_err());
        assert_eq!(store.count_pending(), 0);
    }

    #[test]
    fn unknown_future_kind_loads_without_becoming_an_agent_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NEEDS_YOU_FILE);
        std::fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "entries": [{
                    "id": "future",
                    "kind": "future_result_kind",
                    "session_id": "s-future",
                    "project": "",
                    "summary": "future entry",
                    "payload": {"value": 1},
                    "status": "resolved",
                    "created_at": "2026-12-27T10:00:00Z",
                    "resolved_at": "2026-12-27T10:00:00Z"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let store = NeedsYouStore::new(&path);
        store
            .load()
            .expect("an unknown future kind must not discard the whole inbox");
        assert_eq!(store.snapshot().len(), 1);
        assert!(store.undelivered_for_session("s-future").is_empty());
    }
}
