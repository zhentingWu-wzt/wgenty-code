//! Propose mode (unattended permission profile): read-only tools run, every
//! non-read-only tool call becomes a human decision. The gate is evaluated at
//! each ToolPort call site BEFORE `ToolPermissionPolicy` (design D1 of
//! `docs/superpowers/specs/2026-12-28-unattended-permission-profile-design.md`),
//! so session rules / project rules / `auto_approves` never short-circuit it.
//!
//! Approvals are remembered in a process-local [`ProposeApprovalCache`] keyed
//! by `(tool, SHA-256(canonical args))` so a byte-identical retry in the same
//! daemon process does not re-ask (design D6). Nothing here is persisted.

use crate::permissions::policy::PermissionRequest;
use crate::sandbox::EffectiveMode;
use crate::tools::Tool;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// Prefix of the synthetic `session_rule` carried by every Propose ask. It
/// never collides with real rules (`tool:`/`path:`/`command:`), which is what
/// lets the resolve handler, Needs You and the clients recognise a Propose
/// ask and refuse to turn it into a persistent rule.
pub const PROPOSE_RULE_PREFIX: &str = "propose:";

/// Default FIFO cap (distinct approved calls per process).
pub const DEFAULT_CACHE_CAPACITY: usize = 4096;

pub fn is_propose_rule(rule: &str) -> bool {
    rule.starts_with(PROPOSE_RULE_PREFIX)
}

/// Outcome of [`propose_gate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposeDecision {
    /// Not a Propose ask: run the normal policy pipeline unchanged.
    Bypass,
    /// Propose + non-read-only + no cached approval: skip policy, ask a human.
    ForceAsk,
}

/// Decide whether a tool call must be escalated before policy runs.
///
/// Order: mode → read-only → cache. `tool == None` (unknown tool) bypasses:
/// `validate_tool_call_shared` already returns `Allow` for unknown tools and
/// the registry returns not-found, unchanged behaviour.
pub fn propose_gate(
    mode: EffectiveMode,
    tool: Option<&dyn Tool>,
    cache_hit: bool,
) -> ProposeDecision {
    if mode != EffectiveMode::Propose {
        return ProposeDecision::Bypass;
    }
    let Some(tool) = tool else {
        return ProposeDecision::Bypass;
    };
    if tool.is_read_only() || cache_hit {
        ProposeDecision::Bypass
    } else {
        ProposeDecision::ForceAsk
    }
}

/// Canonical cache key: `"{tool}:{sha256_hex(args.to_string())}"`.
///
/// `serde_json` is compiled without `preserve_order` in this crate, so
/// `Value::Object` is a `BTreeMap` and `to_string()` is already key-sorted.
/// `tests::cache_key_is_canonical_across_key_order` locks that assumption.
pub fn cache_key(tool_name: &str, args: &serde_json::Value) -> String {
    let digest = Sha256::digest(args.to_string().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{tool_name}:{hex}")
}

/// The `Ask` raised for a Propose-gated call. `session_rule` is synthetic
/// (`propose:{tool}:{first 16 hex of the cache key's digest}`), never
/// `tool:<name>`.
pub fn propose_permission_request(tool_name: &str, args: &serde_json::Value) -> PermissionRequest {
    let key = cache_key(tool_name, args);
    let digest_hex = key.rsplit(':').next().unwrap_or("");
    let short = &digest_hex[..digest_hex.len().min(16)];
    PermissionRequest {
        tool_name: tool_name.to_string(),
        reason: format!("propose mode: {tool_name} is not read-only and needs approval"),
        session_rule: format!("{PROPOSE_RULE_PREFIX}{tool_name}:{short}"),
    }
}

/// Verify that a `propose:{tool}:{short digest}` rule authorises exactly the
/// call `(tool, args)`: the tool embedded in the rule must match `tool_name`
/// and the rule's short digest must be a prefix of the recomputed cache key's
/// digest. This is what stops a client from spending one propose approval on
/// different arguments (approve-propose endpoint, Critical 2).
pub fn propose_rule_matches(rule: &str, tool_name: &str, args: &serde_json::Value) -> bool {
    let Some(rest) = rule.strip_prefix(PROPOSE_RULE_PREFIX) else {
        return false;
    };
    let Some((rule_tool, short_digest)) = rest.rsplit_once(':') else {
        return false;
    };
    if rule_tool != tool_name || short_digest.is_empty() {
        return false;
    }
    let key = cache_key(tool_name, args);
    let digest = key.rsplit(':').next().unwrap_or("");
    digest.starts_with(short_digest)
}

struct CacheEntry {
    session_id: String,
}

/// Process-local, in-memory approvals for Propose asks. Cloning shares storage.
#[derive(Clone)]
pub struct ProposeApprovalCache {
    entries: Arc<Mutex<HashMap<String, CacheEntry>>>,
    /// Insertion order for FIFO eviction.
    order: Arc<Mutex<VecDeque<String>>>,
    /// `request_id → cache_key` for asks currently pending on the bridge, so
    /// the resolve handler can learn the key without widening the HTTP payload.
    pending_requests: Arc<Mutex<HashMap<String, String>>>,
    capacity: usize,
}

impl Default for ProposeApprovalCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProposeApprovalCache {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            order: Arc::new(Mutex::new(VecDeque::new())),
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            capacity: capacity.max(1),
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.entries
            .lock()
            .expect("propose cache lock poisoned")
            .contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .expect("propose cache lock poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record a human approval. Re-inserting the same key does not duplicate
    /// the FIFO entry.
    pub fn insert(&self, key: String, session_id: String) {
        let mut entries = self.entries.lock().expect("propose cache lock poisoned");
        if entries
            .insert(key.clone(), CacheEntry { session_id })
            .is_some()
        {
            return;
        }
        let mut order = self.order.lock().expect("propose cache lock poisoned");
        order.push_back(key);
        while order.len() > self.capacity {
            let Some(evict) = order.pop_front() else {
                break;
            };
            entries.remove(&evict);
        }
    }

    pub fn remove(&self, key: &str) {
        self.entries
            .lock()
            .expect("propose cache lock poisoned")
            .remove(key);
        self.order
            .lock()
            .expect("propose cache lock poisoned")
            .retain(|k| k != key);
    }

    /// Drop every approval learned for `session_id`; returns the removed count.
    pub fn retain_session(&self, session_id: &str) -> usize {
        let mut entries = self.entries.lock().expect("propose cache lock poisoned");
        let before = entries.len();
        entries.retain(|_, e| e.session_id != session_id);
        let removed = before - entries.len();
        if removed > 0 {
            self.order
                .lock()
                .expect("propose cache lock poisoned")
                .retain(|k| entries.contains_key(k));
        }
        removed
    }

    /// Remember which cache key a pending bridge request corresponds to.
    pub fn register_request(&self, request_id: String, key: String) {
        self.pending_requests
            .lock()
            .expect("propose cache lock poisoned")
            .insert(request_id, key);
    }

    /// Take (and forget) the cache key for a request id. One-shot by design:
    /// a duplicate resolve must not re-learn the approval.
    pub fn take_request(&self, request_id: &str) -> Option<String> {
        self.pending_requests
            .lock()
            .expect("propose cache lock poisoned")
            .remove(request_id)
    }

    /// Arm a [`ProposeRequestGuard`] for a Propose ask whose request id was
    /// just registered. Non-Propose asks pass `propose_ask = false` and get an
    /// inert guard, so call sites need no extra branching.
    pub fn guard_request(
        self: &Arc<Self>,
        request_id: &str,
        propose_ask: bool,
    ) -> ProposeRequestGuard {
        ProposeRequestGuard {
            cache: Arc::clone(self),
            request_id: request_id.to_string(),
            armed: propose_ask,
        }
    }
}

/// Cancel-safe owner of a `pending_requests` mapping.
///
/// The bridge's `WaiterGuard` only removes the bridge's own pending entry; it
/// knows nothing about this side table. If the tool-execution future is
/// dropped while the ask is pending (a cancelled run), no code after the
/// `await` runs, so the mapping must be forgotten from a destructor instead.
///
/// Lifecycle: constructed right after [`ProposeApprovalCache::register_request`],
/// its `Drop` calls `take_request` — covering deny, timeout AND cancellation.
/// On approval the resolve handler takes ownership of the mapping to learn the
/// cache key, so the port calls [`ProposeRequestGuard::disarm`] as soon as the
/// bridge reports approval and `Drop` leaves the key for the handler.
pub struct ProposeRequestGuard {
    cache: Arc<ProposeApprovalCache>,
    request_id: String,
    armed: bool,
}

impl ProposeRequestGuard {
    /// Approved path: leave the mapping for the resolve handler to take.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProposeRequestGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cache.take_request(&self.request_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::EffectiveMode;
    use crate::tools::{Tool, ToolError, ToolOutput};
    use async_trait::async_trait;

    struct ReadOnly;
    struct WriteOnly;

    #[async_trait]
    impl Tool for ReadOnly {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        fn is_read_only(&self) -> bool {
            true
        }
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            unreachable!()
        }
    }

    #[async_trait]
    impl Tool for WriteOnly {
        fn name(&self) -> &str {
            "file_write"
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            unreachable!()
        }
    }

    #[test]
    fn gate_forces_ask_only_for_non_read_only_in_propose() {
        let ro = ReadOnly;
        let wr = WriteOnly;
        assert_eq!(
            propose_gate(EffectiveMode::Propose, Some(&ro), false),
            ProposeDecision::Bypass
        );
        assert_eq!(
            propose_gate(EffectiveMode::Propose, Some(&wr), false),
            ProposeDecision::ForceAsk
        );
        assert_eq!(
            propose_gate(EffectiveMode::Normal, Some(&wr), false),
            ProposeDecision::Bypass
        );
        assert_eq!(
            propose_gate(EffectiveMode::Plan, Some(&wr), false),
            ProposeDecision::Bypass
        );
        assert_eq!(
            propose_gate(EffectiveMode::Propose, None, false),
            ProposeDecision::Bypass
        );
    }

    #[test]
    fn gate_downgrades_to_bypass_on_cache_hit() {
        let wr = WriteOnly;
        assert_eq!(
            propose_gate(EffectiveMode::Propose, Some(&wr), true),
            ProposeDecision::Bypass
        );
        // Mode is checked before the cache: a hit never leaks into other modes.
        assert_eq!(
            propose_gate(EffectiveMode::Normal, Some(&wr), true),
            ProposeDecision::Bypass
        );
    }

    #[test]
    fn request_uses_synthetic_rule_not_tool_rule() {
        let req = propose_permission_request("file_write", &serde_json::json!({"path":"a.txt"}));
        assert!(
            req.session_rule.starts_with("propose:file_write:"),
            "{}",
            req.session_rule
        );
        assert!(!req.session_rule.starts_with("tool:"));
        assert!(req.reason.contains("propose mode"));
        assert!(req.reason.contains("file_write"));
        assert!(is_propose_rule(&req.session_rule));
        assert!(!is_propose_rule("tool:file_write"));
        assert!(!is_propose_rule("path:/x"));
    }

    #[test]
    fn cache_key_is_canonical_across_key_order() {
        let a = cache_key("file_write", &serde_json::json!({"b":1,"a":2}));
        let b = cache_key("file_write", &serde_json::json!({"a":2,"b":1}));
        assert_eq!(a, b, "serde_json must be canonical (no preserve_order)");
        let c = cache_key("file_write", &serde_json::json!({"a":2,"b":3}));
        assert_ne!(a, c);
        let d = cache_key("file_edit", &serde_json::json!({"a":2,"b":1}));
        assert_ne!(b, d, "tool name is part of the key");
        assert!(a.starts_with("file_write:"));
    }

    #[test]
    fn cache_insert_contains_remove_and_restart() {
        let cache = ProposeApprovalCache::new();
        let k = cache_key("file_write", &serde_json::json!({"path":"x"}));
        assert!(!cache.contains(&k));
        cache.insert(k.clone(), "sess-1".into());
        assert!(cache.contains(&k));
        assert_eq!(cache.len(), 1);
        cache.remove(&k);
        assert!(!cache.contains(&k));
        // "Restart": a fresh instance is empty.
        assert!(!ProposeApprovalCache::new().contains(&k));
    }

    #[test]
    fn cache_retain_session_prunes_only_that_session() {
        let cache = ProposeApprovalCache::new();
        let k1 = cache_key("file_write", &serde_json::json!({"path":"1"}));
        let k2 = cache_key("file_write", &serde_json::json!({"path":"2"}));
        cache.insert(k1.clone(), "sess-1".into());
        cache.insert(k2.clone(), "sess-2".into());
        assert_eq!(cache.retain_session("sess-1"), 1);
        assert!(!cache.contains(&k1));
        assert!(cache.contains(&k2));
    }

    #[test]
    fn request_registry_is_one_shot() {
        let cache = ProposeApprovalCache::new();
        let k = cache_key("file_write", &serde_json::json!({"path":"x"}));
        cache.register_request("req-1".into(), k.clone());
        assert_eq!(cache.take_request("req-1").as_deref(), Some(k.as_str()));
        assert_eq!(cache.take_request("req-1"), None, "second take is None");
        assert_eq!(cache.take_request("unknown"), None);
    }

    #[test]
    fn cache_fifo_cap_evicts_oldest() {
        let cache = ProposeApprovalCache::with_capacity(2);
        for i in 0..3 {
            cache.insert(format!("k{i}"), "s".into());
        }
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains("k0"));
        assert!(cache.contains("k1") && cache.contains("k2"));
    }
}
