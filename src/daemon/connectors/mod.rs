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
pub mod handlers;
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
    /// 影响 connector 运行期语义的配置指纹（allowlist / 凭证引用 /
    /// `permission_mode` / `api_base` …）。与运行中 runtime 的
    /// `spec_fingerprint` 不同 → [`ConnectorManager::reconcile`] 停掉旧的再起
    /// 新的，让改动对运行中的 connector 立即生效。不认识的平台用空串。
    pub fingerprint: String,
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

/// Build the [`ConnectorContext`] for `platform` out of live settings.
///
/// Synchronous by contract: no disk I/O and no `.await` — [`ConnectorManager::reconcile`]
/// awaits `SessionMap::load()` on the freshly-built context once. Unknown
/// platforms return `None` (the manager warns and skips).
pub fn build_context(platform: &str, state: &Arc<DaemonState>) -> Option<Arc<ConnectorContext>> {
    if platform != "feishu" {
        return None;
    }
    let settings = state
        .settings_handle
        .read()
        .expect("lock poisoned: settings")
        .clone();
    let cfg = &settings.integrations.connectors.feishu;
    let config_dir = state.app_state.paths.config_dir.clone();
    Some(Arc::new(ConnectorContext {
        platform: platform.to_string(),
        state: Arc::downgrade(state),
        identity: Arc::new(identity::IdentityMap::new(
            cfg.allow_users.clone(),
            cfg.allow_chats.clone(),
            cfg.display_names.clone(),
            cfg.admin_users.clone(),
        )),
        sessions: Arc::new(session_map::SessionMap::new(
            config_dir.join("connectors").join("sessions.json"),
        )),
        audit: Arc::new(audit::ConnectorAudit::new(&config_dir, platform)),
        // Installed by `ImConnector::run` (a sink holding the ctx would be a
        // reference cycle); until then the pipeline treats them as absent.
        card_sink: Arc::new(OnceLock::new()),
        reply_sink: Arc::new(OnceLock::new()),
        // `None` → `Propose` inside `handle_inbound` (chat text is untrusted).
        permission_mode: cfg.permission_mode,
        runtime: Arc::new(ConnectorRuntimeState::default()),
    }))
}

struct ConnectorRuntime {
    runtime_state: Arc<ConnectorRuntimeState>,
    cancel: tokio_util::sync::CancellationToken,
    handle: tokio::task::JoinHandle<()>,
    /// 启动该 runtime 时的 [`ConnectorSpec::fingerprint`]；指纹变了必须重启。
    spec_fingerprint: String,
}

/// Owns every connector's desired/live state and hot start/stop.
pub struct ConnectorManager {
    /// Bound after construction by the production startup point; `DaemonState::new`
    /// only constructs the manager and never spawns.
    state: OnceLock<Weak<DaemonState>>,
    runtimes: tokio::sync::Mutex<BTreeMap<String, ConnectorRuntime>>,
    desired: tokio::sync::Mutex<BTreeMap<String, bool>>,
    /// Serialises lifecycle operations (reconcile / shutdown) **without**
    /// holding the `runtimes` map lock across awaits. Exclusive: two
    /// concurrent reconciles would otherwise both see "not running" and spawn
    /// the same platform twice (two long connections → duplicate events).
    lifecycle: tokio::sync::Mutex<()>,
    builder: ContextBuilder,
}

impl ConnectorManager {
    pub fn new(builder: ContextBuilder) -> Arc<Self> {
        Arc::new(Self {
            state: OnceLock::new(),
            runtimes: tokio::sync::Mutex::new(BTreeMap::new()),
            desired: tokio::sync::Mutex::new(BTreeMap::new()),
            lifecycle: tokio::sync::Mutex::new(()),
            builder,
        })
    }

    /// Idempotent: `DaemonState` holds the `Arc` first, then the production
    /// startup point calls this once (tests may skip it — an unbound manager
    /// only warns on reconcile).
    pub fn bind_state(&self, state: &Arc<DaemonState>) {
        let _ = self.state.set(Arc::downgrade(state));
    }

    /// Idempotent hot reconcile: stop what is disabled/removed **or whose
    /// config fingerprint drifted**, start what is enabled and not yet running.
    ///
    /// `fingerprint` 是「影响运行期语义的配置」的指纹：运行中 runtime 的
    /// [`ConnectorRuntime::spec_fingerprint`] 与期望值不同就停掉它（下一步的
    /// start 逻辑随即用新的 `ConnectorContext` 重新启动）——否则改
    /// `allow_users` / 凭证 / `api_base` / `permission_mode` 都不会对运行中的
    /// connector 生效（撤销白名单要等 disable+enable 或重启进程）。
    ///
    /// **锁纪律**：`runtimes` 锁只在极短的临界区持有（摘出要停的条目 / 快照
    /// 待启动集合 / 插入新 runtime）。`cancel` + `timeout(5s, handle).await`、
    /// builder 调用、`sessions.load().await` 与 spawn 全部在锁外——否则停/启一个
    /// 慢 connector 会把 `status()`/`is_running()` 一并卡住最多 5 秒。
    /// 生命周期转换本身由 `lifecycle` 独占（`status()` 不碰它）。
    pub async fn reconcile(&self, desired: Vec<ConnectorSpec>) {
        // 独占整个生命周期转换（不是 `runtimes` 锁）：`status()`/`is_running()`
        // 只碰 `runtimes`，因此不会被这里的 await 阻塞。
        let _lifecycle = self.lifecycle.lock().await;
        let want: BTreeMap<String, ConnectorSpec> = desired
            .into_iter()
            .map(|s| (s.platform.clone(), s))
            .collect();
        *self.desired.lock().await = want.iter().map(|(k, s)| (k.clone(), s.enabled)).collect();

        // 1) stop：摘出 disabled / 已从 desired 消失的运行中条目（拿所有权即
        //    从 map 移除），然后**立刻释放锁**再去 cancel + await。
        //    配置指纹变化的运行中条目同样摘出：它们会被下一步用新的
        //    `ConnectorContext` 重新启动。
        let mut stopped: Vec<(String, ConnectorRuntime)> = Vec::new();
        {
            let mut runtimes = self.runtimes.lock().await;
            let stop: Vec<String> = runtimes
                .keys()
                .filter(|p| match want.get(*p) {
                    // disabled 或已从 desired 消失 → 停
                    None => true,
                    Some(spec) if !spec.enabled => true,
                    // enabled 但指纹变了 → 停（随后 start 会用新配置重启）
                    Some(spec) => runtimes
                        .get(*p)
                        .is_some_and(|rt| rt.spec_fingerprint != spec.fingerprint),
                })
                .cloned()
                .collect();
            for platform in stop {
                if let Some(rt) = runtimes.remove(&platform) {
                    stopped.push((platform, rt));
                }
            }
        }
        for (platform, rt) in stopped {
            rt.cancel.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rt.handle).await;
            rt.runtime_state.mark_disconnected(None);
            tracing::info!(%platform, "connector stopped");
        }

        // 2) start：锁外快照"desired enabled 且当前未运行"的平台集合。
        let start: Vec<String> = {
            let runtimes = self.runtimes.lock().await;
            want.iter()
                .filter(|(platform, spec)| spec.enabled && !runtimes.contains_key(*platform))
                .map(|(platform, _)| platform.clone())
                .collect()
        };
        if start.is_empty() {
            return;
        }
        let Some(state) = self.state.get().and_then(|w| w.upgrade()) else {
            tracing::warn!("connector manager state not bound; call bind_state first");
            return;
        };

        // 3) 锁外完成全部工作：builder → sessions.load().await → factory →
        //    spawn。`lifecycle` 独占保证并发 reconcile 不会重复启动同一平台。
        let mut started: Vec<(String, ConnectorRuntime)> = Vec::new();
        for platform in start {
            let Some(spec) = want.get(&platform) else {
                continue;
            };
            let Some(factory) = spec.factory.clone() else {
                tracing::warn!(%platform, "connector enabled but not compiled/registered; skipping");
                continue;
            };
            let Some(ctx) = (self.builder)(&platform, &state) else {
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
            started.push((
                platform,
                ConnectorRuntime {
                    runtime_state: ctx.runtime.clone(),
                    cancel,
                    handle,
                    spec_fingerprint: spec.fingerprint.clone(),
                },
            ));
        }

        // 4) 回到短临界区插入：再确认 desired 仍 enabled（期间被禁用的立刻
        //    收掉这次启动结果）。
        if started.is_empty() {
            return;
        }
        let still_wanted = self.desired.lock().await.clone();
        let mut runtimes = self.runtimes.lock().await;
        for (platform, rt) in started {
            if runtimes.contains_key(&platform) || still_wanted.get(&platform) != Some(&true) {
                rt.cancel.cancel();
                continue;
            }
            runtimes.insert(platform.clone(), rt);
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
        let _lifecycle = self.lifecycle.lock().await;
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
                vec![],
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
                fingerprint: String::new(),
                factory: Some(factory.clone()),
            },
            ConnectorSpec {
                platform: "aaa".into(),
                enabled: false,
                fingerprint: String::new(),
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
            fingerprint: String::new(),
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
            fingerprint: String::new(),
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
            fingerprint: String::new(),
            factory: None,
        }])
        .await;
        let st = mgr.status_of("feishu").await.expect("status entry");
        assert!(st.enabled);
        assert!(!st.connected);
        assert!(!mgr.is_running("feishu").await);
        assert!(mgr.status_of("nope").await.is_none());
    }

    fn fake_factory(started: Arc<AtomicUsize>) -> ConnectorFactory {
        Arc::new(move |_ctx| {
            Arc::new(Fake {
                started: started.clone(),
            }) as Arc<dyn ImConnector>
        })
    }

    // ── 指纹热重启（Config 变更必须对运行中的 connector 生效）────────────────

    #[derive(Default)]
    struct Probe {
        started: AtomicUsize,
        stopped: AtomicUsize,
    }

    struct ProbeConnector {
        probe: Arc<Probe>,
    }

    /// `run` 的 future 被丢弃（cancel 分支获胜 / 任务结束）时计数 +1。
    struct StopGuard(Arc<Probe>);

    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.0
                .stopped
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl ImConnector for ProbeConnector {
        fn platform(&self) -> &'static str {
            "probe"
        }

        async fn run(self: Arc<Self>, _ctx: Arc<ConnectorContext>) {
            self.probe
                .started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _guard = StopGuard(self.probe.clone());
            std::future::pending::<()>().await;
        }
    }

    fn probe_factory(probe: &Arc<Probe>) -> ConnectorFactory {
        let probe = probe.clone();
        Arc::new(move |_ctx| {
            Arc::new(ProbeConnector {
                probe: probe.clone(),
            }) as Arc<dyn ImConnector>
        })
    }

    async fn wait_started_probe(probe: &Arc<Probe>, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while probe.started.load(std::sync::atomic::Ordering::SeqCst) < expected {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("probe.started must reach the expected value");
    }

    /// 回归（config 热生效）：运行中的 connector 在 `ConnectorSpec.fingerprint`
    /// 变化时必须被**停掉再起**（新的 `ConnectorContext`：`IdentityMap` 里的
    /// allow_users、凭证、`api_base`、`permission_mode` 才会重新读一遍）。
    /// 指纹不变则不得重启（避免每次 settings watcher tick 都抖动重连）。
    #[tokio::test]
    async fn reconcile_restarts_a_running_connector_when_the_spec_fingerprint_changes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let ctx = test_ctx(&temp);
        let mgr = ConnectorManager::new(Box::new({
            let ctx = ctx.clone();
            move |_platform, _state| Some(ctx.clone())
        }));
        mgr.bind_state(&state);
        let probe = Arc::new(Probe::default());
        let spec = |fingerprint: &str| ConnectorSpec {
            platform: "p".into(),
            enabled: true,
            fingerprint: fingerprint.into(),
            factory: Some(probe_factory(&probe)),
        };

        mgr.reconcile(vec![spec("a")]).await;
        wait_started_probe(&probe, 1).await;

        // 指纹不变 → 不重启
        mgr.reconcile(vec![spec("a")]).await;
        tokio::task::yield_now().await;
        assert_eq!(
            probe.started.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "unchanged fingerprint must not restart the connector"
        );
        assert_eq!(
            probe.stopped.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "unchanged fingerprint must not cancel the running task"
        );

        // 指纹变了（例如 allow_users 被改了）→ 旧任务取消 + 新任务启动
        mgr.reconcile(vec![spec("b")]).await;
        wait_started_probe(&probe, 2).await;
        assert_eq!(
            probe.stopped.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the old task must be cancelled before the new one starts"
        );
        assert!(mgr.is_running("p").await);

        // 新指纹稳定后再次 reconcile → 不再重启
        mgr.reconcile(vec![spec("b")]).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            probe.started.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a stable fingerprint must not restart the connector again"
        );
        assert_eq!(
            probe.stopped.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a stable fingerprint must not cancel the running task again"
        );
        mgr.shutdown_all().await;
        assert_eq!(
            probe.stopped.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "shutdown_all still cancels the restarted task"
        );
    }

    /// 回归（Task 1.3 复审 Important）：`reconcile` 不得在持有 `runtimes`
    /// 锁期间 await（`sessions.load()` / `timeout(5s, handle)`）或调用
    /// builder —— 否则停/启一个慢 connector 会把 `status()`、`is_running()`
    /// 一并卡住。这里用一个慢 builder 撑开窗口，再从另一个任务探测
    /// `is_running()`：锁只在极短的临界区持有，探测必须立刻返回。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_does_not_hold_the_runtime_lock_across_awaits() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let ctx = test_ctx(&temp);
        let mgr = ConnectorManager::new(Box::new({
            let ctx = ctx.clone();
            move |_platform, _state| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                Some(ctx.clone())
            }
        }));
        mgr.bind_state(&state);

        let reconcile = {
            let mgr = mgr.clone();
            tokio::spawn(async move {
                mgr.reconcile(vec![ConnectorSpec {
                    platform: "fake".into(),
                    enabled: true,
                    fingerprint: String::new(),
                    factory: Some(fake_factory(Arc::new(AtomicUsize::new(0)))),
                }])
                .await;
            })
        };

        // 让 reconcile 抵达 builder（此时旧实现正握着 runtimes 锁）。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let probe = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            mgr.is_running("fake"),
        )
        .await;
        assert!(
            probe.is_ok(),
            "reconcile must not hold the runtimes lock across awaits/build calls"
        );
        reconcile.await.expect("reconcile task");
        assert!(mgr.is_running("fake").await);
        mgr.shutdown_all().await;
    }

    /// 锁只在临界的插入段持有 → 必须重新检查（`contains_key` + desired 仍
    /// enabled），否则两个并发 reconcile 会把同一平台启动两次（两个长连接、
    /// 两份事件）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_reconciles_do_not_double_start_a_platform() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(&temp).await;
        let ctx = test_ctx(&temp);
        let started = Arc::new(AtomicUsize::new(0));
        let mgr = ConnectorManager::new(Box::new({
            let ctx = ctx.clone();
            move |_platform, _state| {
                std::thread::sleep(std::time::Duration::from_millis(120));
                Some(ctx.clone())
            }
        }));
        mgr.bind_state(&state);

        let spec = || ConnectorSpec {
            platform: "fake".into(),
            enabled: true,
            fingerprint: String::new(),
            factory: Some(fake_factory(started.clone())),
        };
        let first = tokio::spawn({
            let mgr = mgr.clone();
            let spec = spec();
            async move { mgr.reconcile(vec![spec]).await }
        });
        let second = tokio::spawn({
            let mgr = mgr.clone();
            let spec = spec();
            async move { mgr.reconcile(vec![spec]).await }
        });
        first.await.expect("first reconcile");
        second.await.expect("second reconcile");
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a concurrent reconcile must not spawn a second connector task"
        );
        assert!(mgr.is_running("fake").await);
        mgr.shutdown_all().await;
    }
}
