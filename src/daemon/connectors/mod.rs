//! IM connector framework — pluggable connectors that bridge external chat
//! platforms into the daemon's session/run pipeline.
//!
//! `mod.rs` owns the runtime lifecycle ([`ConnectorManager`] and its
//! [`ConnectorRuntimeState`]); `context.rs` owns the inbound pipeline
//! ([`ConnectorContext::handle_inbound`], reserved commands and the run
//! watcher); `identity`/`session_map`/`audit` own admission and persistence.

pub mod audit;
pub mod cards;
pub mod chunk;
pub mod context;
#[cfg(feature = "connector-feishu")]
pub mod feishu;
pub mod identity;
pub mod session_map;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use chrono::{DateTime, Utc};

use crate::daemon::connectors::context::ConnectorContext;
use crate::daemon::state::DaemonState;

/// Shared liveness of one connector runtime, written by the platform loop and
/// read by [`ConnectorManager::status`]. Only atomics / `std::sync::Mutex`
/// with single-statement critical sections — never held across `.await`.
pub struct ConnectorRuntimeState {
    pub connected: AtomicBool,
    pub reconnects: AtomicU64,
    pub last_event_at: std::sync::Mutex<Option<DateTime<Utc>>>,
    pub last_error: std::sync::Mutex<Option<String>>,
}

impl Default for ConnectorRuntimeState {
    fn default() -> Self {
        Self {
            connected: AtomicBool::new(false),
            reconnects: AtomicU64::new(0),
            last_event_at: std::sync::Mutex::new(None),
            last_error: std::sync::Mutex::new(None),
        }
    }
}

impl ConnectorRuntimeState {
    /// The platform connection is up: clear the previous error.
    pub fn mark_connected(&self) {
        self.connected.store(true, Ordering::SeqCst);
        *self
            .last_error
            .lock()
            .expect("runtime last_error lock poisoned") = None;
    }

    /// The platform connection dropped (optionally with a reason to surface).
    pub fn mark_disconnected(&self, err: Option<String>) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(e) = err {
            *self
                .last_error
                .lock()
                .expect("runtime last_error lock poisoned") = Some(e);
        }
    }

    pub fn bump_reconnects(&self) {
        self.reconnects.fetch_add(1, Ordering::SeqCst);
    }

    pub fn touch_event(&self) {
        *self
            .last_event_at
            .lock()
            .expect("runtime last_event_at lock poisoned") = Some(Utc::now());
    }
}

/// A platform connector: one long-running task bridging chat ↔ daemon.
#[async_trait::async_trait]
pub trait ImConnector: Send + Sync {
    fn platform(&self) -> &'static str;
    async fn run(self: Arc<Self>, ctx: Arc<ConnectorContext>);
}

/// Builds the platform connector from a freshly-built [`ConnectorContext`].
pub type ConnectorFactory =
    Arc<dyn Fn(Arc<ConnectorContext>) -> Arc<dyn ImConnector> + Send + Sync>;

/// One platform's desired state, handed to [`ConnectorManager::reconcile`].
#[derive(Clone)]
pub struct ConnectorSpec {
    pub platform: String,
    pub enabled: bool,
    pub factory: Option<ConnectorFactory>,
}

/// Snapshot of one platform's desired + live state (status endpoints).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ConnectorStatus {
    pub platform: String,
    pub enabled: bool,
    pub connected: bool,
    pub last_event_at: Option<DateTime<Utc>>,
    pub reconnects: u64,
    pub last_error: Option<String>,
}

/// Synchronous context builder (never reads disk); [`ConnectorManager::reconcile`]
/// awaits `SessionMap::load()` once per newly-started context.
pub type ContextBuilder =
    Box<dyn Fn(&str, &Arc<DaemonState>) -> Option<Arc<ConnectorContext>> + Send + Sync>;

struct ConnectorRuntime {
    runtime_state: Arc<ConnectorRuntimeState>,
    cancel: tokio_util::sync::CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

/// Owns every connector's desired/live state and hot start/stop.
pub struct ConnectorManager {
    /// Bound after construction by the production startup point; `DaemonState::new`
    /// only constructs the manager and never spawns.
    state: OnceLock<Weak<DaemonState>>,
    runtimes: tokio::sync::Mutex<BTreeMap<String, ConnectorRuntime>>,
    desired: tokio::sync::Mutex<BTreeMap<String, bool>>,
    builder: ContextBuilder,
}

impl ConnectorManager {
    pub fn new(builder: ContextBuilder) -> Arc<Self> {
        Arc::new(Self {
            state: OnceLock::new(),
            runtimes: tokio::sync::Mutex::new(BTreeMap::new()),
            desired: tokio::sync::Mutex::new(BTreeMap::new()),
            builder,
        })
    }

    /// Idempotent: `DaemonState` holds the `Arc` first, then the production
    /// startup point calls this once (tests may skip it — an unbound manager
    /// only warns on reconcile).
    pub fn bind_state(&self, state: &Arc<DaemonState>) {
        let _ = self.state.set(Arc::downgrade(state));
    }

    /// Idempotent hot reconcile: stop what is disabled/removed, start what is
    /// enabled and not yet running.
    pub async fn reconcile(&self, desired: Vec<ConnectorSpec>) {
        let mut want: BTreeMap<String, ConnectorSpec> = desired
            .into_iter()
            .map(|s| (s.platform.clone(), s))
            .collect();
        *self.desired.lock().await = want.iter().map(|(k, s)| (k.clone(), s.enabled)).collect();

        let mut runtimes = self.runtimes.lock().await;
        // 1) stop: disabled, or the platform disappeared from the desired set
        let stop: Vec<String> = runtimes
            .keys()
            .filter(|p| !want.get(*p).is_some_and(|s| s.enabled))
            .cloned()
            .collect();
        for platform in stop {
            if let Some(rt) = runtimes.remove(&platform) {
                rt.cancel.cancel();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rt.handle).await;
                rt.runtime_state.mark_disconnected(None);
                tracing::info!(%platform, "connector stopped");
            }
        }

        // 2) start: enabled and not running
        let Some(state) = self.state.get().and_then(|w| w.upgrade()) else {
            tracing::warn!("connector manager state not bound; call bind_state first");
            return;
        };
        for (platform, spec) in want.iter_mut() {
            if !spec.enabled || runtimes.contains_key(platform) {
                continue;
            }
            let Some(factory) = spec.factory.clone() else {
                tracing::warn!(%platform, "connector enabled but not compiled/registered; skipping");
                continue;
            };
            let Some(ctx) = (self.builder)(platform, &state) else {
                tracing::warn!(%platform, "connector enabled but context unavailable (credentials unresolved?); skipping");
                continue;
            };
            // The builder is synchronous (no disk I/O): the session map is
            // loaded once here, for this newly-started context only.
            if let Err(e) = ctx.sessions.load().await {
                tracing::warn!(error = %e, %platform, "connector session map load failed; starting with empty map");
            }
            let connector = factory(ctx.clone());
            let cancel = tokio_util::sync::CancellationToken::new();
            let handle = {
                let (ctx, cancel) = (ctx.clone(), cancel.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        _ = connector.run(ctx) => {}
                        _ = cancel.cancelled() => {}
                    }
                })
            };
            runtimes.insert(
                platform.clone(),
                ConnectorRuntime {
                    runtime_state: ctx.runtime.clone(),
                    cancel,
                    handle,
                },
            );
            tracing::info!(%platform, "connector started");
        }
    }

    /// Every platform with a desired state (enabled or not), sorted by
    /// platform name, merged with its live runtime state.
    pub async fn status(&self) -> Vec<ConnectorStatus> {
        let desired = self.desired.lock().await.clone();
        let runtimes = self.runtimes.lock().await;
        desired
            .iter()
            .map(|(platform, enabled)| {
                let runtime = runtimes.get(platform).map(|rt| &rt.runtime_state);
                ConnectorStatus {
                    platform: platform.clone(),
                    enabled: *enabled,
                    connected: runtime
                        .map(|r| r.connected.load(Ordering::SeqCst))
                        .unwrap_or(false),
                    last_event_at: runtime.and_then(|r| {
                        *r.last_event_at
                            .lock()
                            .expect("runtime last_event_at lock poisoned")
                    }),
                    reconnects: runtime
                        .map(|r| r.reconnects.load(Ordering::SeqCst))
                        .unwrap_or(0),
                    last_error: runtime.and_then(|r| {
                        r.last_error
                            .lock()
                            .expect("runtime last_error lock poisoned")
                            .clone()
                    }),
                }
            })
            .collect()
    }

    pub async fn status_of(&self, platform: &str) -> Option<ConnectorStatus> {
        self.status()
            .await
            .into_iter()
            .find(|s| s.platform == platform)
    }

    pub async fn is_running(&self, platform: &str) -> bool {
        self.runtimes.lock().await.contains_key(platform)
    }

    /// Cancel every running connector (graceful shutdown / test teardown).
    /// Equivalent to `reconcile(vec![])`: the desired platform set is cleared
    /// too, so `status()` no longer reports platforms we stopped.
    pub async fn shutdown_all(&self) {
        self.desired.lock().await.clear();
        let mut runtimes = self.runtimes.lock().await;
        let entries = std::mem::take(&mut *runtimes);
        drop(runtimes);
        for (platform, rt) in entries {
            rt.cancel.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rt.handle).await;
            rt.runtime_state.mark_disconnected(None);
            tracing::info!(%platform, "connector stopped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Fake {
        started: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ImConnector for Fake {
        fn platform(&self) -> &'static str {
            "fake"
        }

        async fn run(self: Arc<Self>, _ctx: Arc<ConnectorContext>) {
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
    }

    struct NullReply;

    #[async_trait::async_trait]
    impl crate::daemon::connectors::context::ReplySink for NullReply {
        async fn send_reply(
            &self,
            _channel: &crate::daemon::connectors::context::ChannelRef,
            _text: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct NullCards;

    #[async_trait::async_trait]
    impl crate::daemon::connectors::context::CardSink for NullCards {
        async fn send_card(
            &self,
            _channel: &crate::daemon::connectors::context::ChannelRef,
            _card: crate::daemon::connectors::context::CardSpec,
        ) -> anyhow::Result<String> {
            Ok("om_null".into())
        }

        async fn update_card(&self, _message_id: &str, _text: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_ctx(
        temp: &tempfile::TempDir,
    ) -> Arc<crate::daemon::connectors::context::ConnectorContext> {
        let config_dir = temp.path().join(".wgenty-code");
        let card_slot: std::sync::OnceLock<Arc<dyn crate::daemon::connectors::context::CardSink>> =
            std::sync::OnceLock::new();
        let reply_slot: std::sync::OnceLock<
            Arc<dyn crate::daemon::connectors::context::ReplySink>,
        > = std::sync::OnceLock::new();
        let _ = card_slot.set(Arc::new(NullCards));
        let _ = reply_slot.set(Arc::new(NullReply));
        Arc::new(crate::daemon::connectors::context::ConnectorContext {
            platform: "fake".into(),
            state: std::sync::Weak::new(),
            identity: Arc::new(crate::daemon::connectors::identity::IdentityMap::new(
                vec![],
                vec![],
                Default::default(),
            )),
            sessions: Arc::new(crate::daemon::connectors::session_map::SessionMap::new(
                config_dir.join("connectors").join("sessions.json"),
            )),
            audit: Arc::new(crate::daemon::connectors::audit::ConnectorAudit::new(
                &config_dir,
                "fake",
            )),
            card_sink: Arc::new(card_slot),
            reply_sink: Arc::new(reply_slot),
            permission_mode: None,
            runtime: Arc::new(ConnectorRuntimeState::default()),
        })
    }

    async fn test_state(temp: &tempfile::TempDir) -> Arc<DaemonState> {
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        Arc::new(DaemonState::new(app).await)
    }

    /// Wait until `started` reaches `expected` (the spawned task may not have
    /// been polled yet when `reconcile` returns).
    async fn wait_started(started: &Arc<AtomicUsize>, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while started.load(std::sync::atomic::Ordering::SeqCst) < expected {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connector task must start");
    }

    #[tokio::test]
    async fn status_reports_the_platform_runtime_state_and_sorts_by_platform() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let ctx = test_ctx(&temp);
        let mgr = ConnectorManager::new(Box::new({
            let ctx = ctx.clone();
            move |_platform, _state| Some(ctx.clone())
        }));
        mgr.bind_state(&state);
        let factory: ConnectorFactory = Arc::new(|_ctx| {
            Arc::new(Fake {
                started: Arc::new(AtomicUsize::new(0)),
            }) as Arc<dyn ImConnector>
        });
        mgr.reconcile(vec![
            ConnectorSpec {
                platform: "zzz".into(),
                enabled: true,
                factory: Some(factory.clone()),
            },
            ConnectorSpec {
                platform: "aaa".into(),
                enabled: false,
                factory: Some(factory),
            },
        ])
        .await;

        let platforms: Vec<String> = mgr.status().await.into_iter().map(|s| s.platform).collect();
        assert_eq!(platforms, vec!["aaa".to_string(), "zzz".to_string()]);

        // The runtime state is shared with the platform loop.
        ctx.runtime.mark_connected();
        ctx.runtime.bump_reconnects();
        ctx.runtime.touch_event();
        let st = mgr.status_of("zzz").await.expect("running platform");
        assert!(st.connected);
        assert_eq!(st.reconnects, 1);
        assert!(st.last_event_at.is_some());
        assert!(st.last_error.is_none());

        ctx.runtime.mark_disconnected(Some("ws closed".into()));
        let st = mgr.status_of("zzz").await.expect("running platform");
        assert!(!st.connected);
        assert_eq!(st.last_error.as_deref(), Some("ws closed"));

        // Disabled + never started: an entry exists, no runtime state.
        let st = mgr.status_of("aaa").await.expect("disabled platform");
        assert!(!st.enabled && !st.connected);
        assert_eq!(st.reconnects, 0);
        mgr.shutdown_all().await;
        assert!(!mgr.is_running("zzz").await);
    }

    #[tokio::test]
    async fn shutdown_all_is_equivalent_to_reconcile_with_no_specs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let ctx = test_ctx(&temp);
        let mgr = ConnectorManager::new(Box::new({
            let ctx = ctx.clone();
            move |_platform, _state| Some(ctx.clone())
        }));
        mgr.bind_state(&state);
        mgr.reconcile(vec![ConnectorSpec {
            platform: "fake".into(),
            enabled: true,
            factory: Some(Arc::new(|_ctx| {
                Arc::new(Fake {
                    started: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn ImConnector>
            })),
        }])
        .await;
        assert_eq!(mgr.status().await.len(), 1);

        mgr.shutdown_all().await;
        assert!(!mgr.is_running("fake").await);
        assert!(
            mgr.status().await.is_empty(),
            "shutdown_all must be equivalent to reconcile(vec![])"
        );
    }

    #[tokio::test]
    async fn daemon_state_constructs_an_inert_connector_manager() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        // Construction alone must not spawn anything: no desired platforms,
        // nothing running, and reconcile with no specs is a no-op.
        assert!(state.connectors.status().await.is_empty());
        assert!(!state.connectors.is_running("feishu").await);
        state.connectors.reconcile(vec![]).await;
        assert!(state.connectors.status().await.is_empty());
    }

    #[tokio::test]
    async fn reconcile_is_idempotent_and_stops_on_disable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let ctx = test_ctx(&temp);
        let started = Arc::new(AtomicUsize::new(0));
        let mgr = ConnectorManager::new(Box::new({
            let ctx = ctx.clone();
            move |_platform, _state| Some(ctx.clone())
        }));
        mgr.bind_state(&state);

        let spec = |enabled: bool| ConnectorSpec {
            platform: "fake".into(),
            enabled,
            factory: Some(Arc::new({
                let started = started.clone();
                move |_ctx: Arc<ConnectorContext>| {
                    Arc::new(Fake {
                        started: started.clone(),
                    }) as Arc<dyn ImConnector>
                }
            })),
        };

        mgr.reconcile(vec![spec(true)]).await;
        mgr.reconcile(vec![spec(true)]).await; // idempotent
        wait_started(&started, 1).await;
        // A third reconcile must not spawn a second task.
        mgr.reconcile(vec![spec(true)]).await;
        tokio::task::yield_now().await;
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(mgr.is_running("fake").await);
        let st = mgr.status().await;
        assert_eq!(st.len(), 1);
        assert!(st[0].enabled && !st[0].connected);

        mgr.reconcile(vec![spec(false)]).await; // disabled → stopped
        assert!(!mgr.is_running("fake").await);
        let st = mgr.status().await;
        assert!(!st[0].enabled);
        assert_eq!(st[0].reconnects, 0);
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn reconcile_without_factory_warns_and_keeps_status_entry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let mgr = ConnectorManager::new(Box::new(|_, _| None));
        mgr.bind_state(&state);
        mgr.reconcile(vec![ConnectorSpec {
            platform: "feishu".into(),
            enabled: true,
            factory: None,
        }])
        .await;
        let st = mgr.status_of("feishu").await.expect("status entry");
        assert!(st.enabled);
        assert!(!st.connected);
        assert!(!mgr.is_running("feishu").await);
        assert!(mgr.status_of("nope").await.is_none());
    }
}
