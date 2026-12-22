//! Process-wide registry of in-flight LLM requests, keyed by requester.
//!
//! `ApiClient::send_with_retry_impl` registers before send and unregisters on
//! completion/failure via the RAII guard (drop = unregister, so panics and
//! early returns cannot leak entries). The 429 backoff point looks the
//! requester up to route `rate_limited` / `rate_limit_cleared` trace events
//! to the right subagent panel (design decision 1: precise routing, no
//! session-wide fallback matching).

use std::sync::{Arc, Mutex, OnceLock};

/// Identity of one in-flight LLM request's requester.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InflightKey {
    /// Subagent id when the requester is a subagent; `None` for the main loop.
    pub agent_id: Option<String>,
    pub session_id: String,
}

#[derive(Default)]
pub struct InflightRegistry {
    entries: Mutex<Vec<InflightKey>>,
}

impl InflightRegistry {
    /// Process-global registry shared by every ApiClient instance.
    pub fn global() -> &'static Arc<InflightRegistry> {
        static REG: OnceLock<Arc<InflightRegistry>> = OnceLock::new();
        REG.get_or_init(|| Arc::new(InflightRegistry::default()))
    }

    /// Register an in-flight request; the returned guard unregisters on drop.
    pub fn register(self: &Arc<Self>, key: InflightKey) -> InflightGuard {
        self.entries
            .lock()
            .expect("lock poisoned: inflight registry")
            .push(key.clone());
        InflightGuard {
            registry: Arc::clone(self),
            key,
        }
    }

    /// Look up the requester to attribute a 429 wait to. Prefers a subagent
    /// entry (agent_id present) over the main loop's bare-session entry when
    /// both are in flight under the same session.
    pub fn find_for_waiter(&self, session_id: &str) -> Option<InflightKey> {
        let entries = self
            .entries
            .lock()
            .expect("lock poisoned: inflight registry");
        entries
            .iter()
            .find(|k| k.session_id == session_id && k.agent_id.is_some())
            .or_else(|| entries.iter().find(|k| k.session_id == session_id))
            .cloned()
    }

    pub fn inflight_count(&self) -> usize {
        self.entries
            .lock()
            .expect("lock poisoned: inflight registry")
            .len()
    }
}

/// RAII unregister: dropping the guard removes exactly the entry it added.
pub struct InflightGuard {
    registry: Arc<InflightRegistry>,
    key: InflightKey,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut entries = self
            .registry
            .entries
            .lock()
            .expect("lock poisoned: inflight registry");
        if let Some(pos) = entries.iter().position(|k| *k == self.key) {
            entries.remove(pos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(agent: Option<&str>, session: &str) -> InflightKey {
        InflightKey {
            agent_id: agent.map(str::to_string),
            session_id: session.to_string(),
        }
    }

    #[test]
    fn register_then_guard_drop_removes_entry() {
        let reg = Arc::new(InflightRegistry::default());
        {
            let _g = reg.register(key(Some("agent-1"), "sess-1"));
            assert_eq!(reg.inflight_count(), 1);
        } // drop 即注销（RAII）
        assert_eq!(reg.inflight_count(), 0);
    }

    #[test]
    fn find_for_waiter_prefers_agent_entry_over_main_loop() {
        let reg = Arc::new(InflightRegistry::default());
        let _main = reg.register(key(None, "sess-1"));
        let _sub = reg.register(key(Some("agent-9"), "sess-1"));
        let found = reg.find_for_waiter("sess-1").expect("must find");
        assert_eq!(found.agent_id.as_deref(), Some("agent-9"));
    }

    #[test]
    fn find_for_waiter_returns_none_for_unknown_session() {
        let reg = Arc::new(InflightRegistry::default());
        let _g = reg.register(key(Some("agent-1"), "sess-1"));
        assert!(reg.find_for_waiter("sess-2").is_none());
    }

    #[test]
    fn duplicate_keys_unregister_independently() {
        let reg = Arc::new(InflightRegistry::default());
        let g1 = reg.register(key(Some("a"), "s"));
        let _g2 = reg.register(key(Some("a"), "s"));
        drop(g1);
        assert_eq!(reg.inflight_count(), 1);
    }
}
