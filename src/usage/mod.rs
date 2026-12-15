//! Token usage accounting: persisted ledger, pricing, attribution, and shared
//! query summaries for CLI, daemon API, Web UI and TUI.

pub mod attribution;
pub mod ledger;
pub mod pricing;
pub mod query;

pub use attribution::{UsageContext, UsagePurpose, UNATTRIBUTED_SESSION};
pub use ledger::{
    build_record, default_usage_db_path, open_usage_db, RecordAttribution, UsageEventRecord,
    UsageLedger,
};
pub use pricing::{PricingQuote, PricingSource};
pub use query::{
    parse_time_bound, parse_time_filter, query_summary, GroupBy, UsageAggregate, UsageFilter,
    UsageGroup, UsageQueryError, UsageSummary,
};

use crate::agent::events::StreamResult;
use crate::agent::runtime::ports::ChatCompletion;
use crate::api::{ApiClient, Usage};
use crate::config::Settings;
use std::sync::{Arc, OnceLock, RwLock};

static GLOBAL_LEDGER: OnceLock<RwLock<Option<UsageLedger>>> = OnceLock::new();

fn global_slot() -> &'static RwLock<Option<UsageLedger>> {
    GLOBAL_LEDGER.get_or_init(|| RwLock::new(None))
}

/// Initialize the process-global ledger at the default data path. Safe to
/// call multiple times; returns the active handle.
pub fn init_global_usage_ledger() -> Option<UsageLedger> {
    init_global_usage_ledger_at(default_usage_db_path())
}

/// Initialize the process-global ledger at an explicit path.
pub fn init_global_usage_ledger_at(path: impl Into<std::path::PathBuf>) -> Option<UsageLedger> {
    let path = path.into();
    if let Some(existing) = global_usage_ledger() {
        return Some(existing);
    }
    match UsageLedger::open(path) {
        Ok(ledger) => {
            *global_slot()
                .write()
                .expect("lock poisoned: global usage ledger") = Some(ledger.clone());
            Some(ledger)
        }
        Err(error) => {
            tracing::warn!(error = %error, "failed to initialize usage ledger; accounting disabled");
            None
        }
    }
}

/// Get the active global ledger, if initialized.
pub fn global_usage_ledger() -> Option<UsageLedger> {
    global_slot()
        .read()
        .expect("lock poisoned: global usage ledger")
        .clone()
}

/// Replace/clear the global ledger. Intended for tests.
pub fn set_global_usage_ledger(ledger: Option<UsageLedger>) {
    *global_slot()
        .write()
        .expect("lock poisoned: global usage ledger") = ledger;
}

/// Path of the active ledger (global handle if initialized, else default).
pub fn active_usage_db_path() -> std::path::PathBuf {
    global_usage_ledger()
        .map(|ledger| ledger.path().to_path_buf())
        .unwrap_or_else(default_usage_db_path)
}

/// Flush the active ledger and summarize one session's recorded usage.
///
/// Returns `None` when the query fails (logged). Callers must omit/defer the
/// update rather than publishing a zero aggregate: zero is a valid empty
/// ledger reading and would overwrite previously valid totals.
pub fn session_usage_totals(session_id: &str) -> Option<query::UsageAggregate> {
    match try_session_usage_summary(session_id) {
        Ok(summary) => Some(summary.totals),
        Err(error) => {
            tracing::warn!(%error, session_id, "session usage summary query failed");
            None
        }
    }
}

/// Fallible variant of [`session_usage_totals`] for callers that surface
/// ledger errors separately from an empty ledger.
pub fn try_session_usage_summary(session_id: &str) -> anyhow::Result<query::UsageSummary> {
    let ledger = global_usage_ledger();
    let path = active_usage_db_path();
    if ledger.is_none() && !path.exists() {
        anyhow::bail!(
            "usage ledger is unavailable (not initialized and {} does not exist)",
            path.display()
        );
    }
    if let Some(ledger) = ledger {
        ledger.flush();
    }
    let filter = query::UsageFilter {
        session_id: Some(session_id.to_string()),
        ..Default::default()
    };
    query_summary(&path, &filter, query::GroupBy::None).map_err(anyhow::Error::from)
}

/// Resolve the effective provider name for an endpoint via the API provider
/// detection rules.
pub fn effective_provider(settings: &Settings) -> String {
    let endpoint = &settings.models.main;
    crate::api::provider::resolve_provider(
        &endpoint.endpoint_base_url(),
        endpoint.provider.as_deref(),
    )
    .name()
    .to_string()
}

/// Vendor label for usage attribution: which provider the call actually went
/// to ("deepseek", "kimi", "zhipu", "opencode", …), not the API wire format.
///
/// Priority: the endpoint host's known vendor, then the active provider-group
/// key (the only reliable clue for self-hosted relays), then the protocol
/// detection name (previous behavior).
pub fn attribution_provider(settings: &Settings) -> String {
    crate::config::models::vendor_for_host(&crate::config::models::extract_host(
        &settings.models.main.endpoint_base_url(),
    ))
    .map(str::to_string)
    .or_else(|| {
        settings
            .models
            .active_model
            .as_ref()
            .map(|active| active.provider.to_ascii_lowercase())
    })
    .unwrap_or_else(|| effective_provider(settings))
}

/// Recording handle: settings-derived pricing/model identity + attribution.
#[derive(Clone)]
pub struct UsageRecorder {
    pub context: UsageContext,
    pub provider: String,
    pub model: String,
    endpoint: crate::config::models::ModelEndpoint,
    ledger: Option<UsageLedger>,
}

impl std::fmt::Debug for UsageRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsageRecorder")
            .field("context", &self.context)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .finish()
    }
}

impl UsageRecorder {
    /// Build from settings. Uses the global ledger unless `ledger` is given.
    pub fn from_settings(settings: &Settings, context: UsageContext) -> Self {
        Self::from_settings_with_ledger(settings, context, None)
    }

    pub fn from_settings_with_ledger(
        settings: &Settings,
        context: UsageContext,
        ledger: Option<UsageLedger>,
    ) -> Self {
        let provider = attribution_provider(settings);
        let endpoint = settings.models.main.clone();
        let model = endpoint.name.clone();
        Self {
            context,
            provider,
            model,
            endpoint,
            ledger: ledger.or_else(global_usage_ledger),
        }
    }

    /// Builder: attach a specific ledger (useful in tests);
    pub fn with_ledger(mut self, ledger: UsageLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }

    pub fn with_agent(mut self, agent: Option<String>) -> Self {
        self.context.agent = agent;
        self
    }

    /// Record one call. Returns true when a ledger handle accepted the record.
    /// Never panics or propagates failures.
    pub fn record(&self, usage: &Usage) -> bool {
        let Some(ledger) = self.ledger.as_ref() else {
            return false;
        };
        let attribution = RecordAttribution {
            session_id: self.context.effective_session_id(),
            purpose: self.context.purpose,
            agent: self.context.agent.clone(),
            project_path: self.context.project_path.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
        };
        let record = build_record(
            &self.endpoint,
            &attribution,
            usage,
            chrono::Utc::now().timestamp_millis(),
        );
        ledger.record(record);
        true
    }
}

/// Record non-streaming chat usage attached to an `ApiClient`.
pub(crate) fn record_chat_usage(
    client: &ApiClient,
    ledger: Option<&UsageLedger>,
    usage: &Usage,
    provider: &str,
    model: &str,
) -> bool {
    let Some(context) = client.usage_context() else {
        return false;
    };
    let ledger = ledger.cloned().or_else(global_usage_ledger);
    let Some(ledger) = ledger else {
        return false;
    };
    let settings = client.settings();
    let attribution = RecordAttribution {
        session_id: context.effective_session_id(),
        purpose: context.purpose,
        agent: context.agent.clone(),
        project_path: context.project_path.clone(),
        provider: provider.to_string(),
        model: model.to_string(),
    };
    let record = build_record(
        &settings.models.main,
        &attribution,
        usage,
        chrono::Utc::now().timestamp_millis(),
    );
    ledger.record(record);
    true
}

/// Mark/record streaming usage once from a runtime loop result.
pub fn record_stream_result_once(recorder: Option<&UsageRecorder>, result: &mut StreamResult) {
    let Some(usage) = result.usage.clone() else {
        return;
    };
    if result.usage_recorded {
        return;
    }
    if let Some(recorder) = recorder {
        if recorder.record(&usage) {
            result.usage_recorded = true;
        }
    }
}

/// Mark/record non-stream ChatCompletion usage once.
pub fn record_chat_completion_once(
    recorder: Option<&UsageRecorder>,
    completion: &mut ChatCompletion,
) {
    let Some(usage) = completion.usage.clone() else {
        return;
    };
    if completion.usage_recorded {
        return;
    }
    if let Some(recorder) = recorder {
        if recorder.record(&usage) {
            completion.usage_recorded = true;
        }
    }
}

/// Shared SSE usage tracker for pass-through proxies. Parses OpenAI-compatible
/// `data: {...}` lines (including Anthropic-converted streams) without
/// modifying forwarded bytes.
#[derive(Debug, Default)]
pub struct SseUsageTracker {
    usage: Option<Usage>,
    recorded: bool,
}

impl SseUsageTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one raw SSE line. Returns true when a usage event was observed.
    pub fn feed_line(&mut self, line: &str) -> bool {
        let trimmed = line.trim();
        let payload = trimmed
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or(trimmed);
        if payload.is_empty() || payload == "[DONE]" {
            return false;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
            return false;
        };
        let Some(usage_value) = value.get("usage").cloned() else {
            return false;
        };
        if usage_value.is_null() {
            return false;
        }
        match serde_json::from_value::<Usage>(usage_value) {
            Ok(usage) => {
                self.usage = Some(usage);
                true
            }
            Err(_) => false,
        }
    }

    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    /// Record once if usage was seen.
    pub fn record_once(&mut self, recorder: &UsageRecorder) -> bool {
        if self.recorded {
            return false;
        }
        let Some(usage) = self.usage.clone() else {
            return false;
        };
        if recorder.record(&usage) {
            self.recorded = true;
            true
        } else {
            false
        }
    }
}

/// Arc-based runtime recorder helper.
pub type SharedUsageRecorder = Arc<UsageRecorder>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::PromptTokensDetails;
    use crate::config::models::{ModelEndpoint, ModelPricing, ModelsConfig};

    fn test_settings(pricing: Option<ModelPricing>) -> Settings {
        let mut settings = Settings {
            models: ModelsConfig::default(),
            ..Default::default()
        };
        settings.models.main = ModelEndpoint {
            name: "gpt-4o".to_string(),
            base_url: Some("https://api.openai.com".to_string()),
            provider: Some("openai".to_string()),
            pricing,
            ..Default::default()
        };
        settings
    }

    fn temp_ledger(name: &str) -> (std::path::PathBuf, UsageLedger) {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-usage-mod-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.db");
        let ledger = UsageLedger::open(&path).unwrap();
        (path, ledger)
    }

    #[test]
    fn recorder_uses_parent_session_and_fixed_pricing() {
        let (path, ledger) = temp_ledger("recorder");
        let settings = test_settings(Some(ModelPricing {
            input: 1.0,
            cache_read: Some(0.5),
            cache_write: None,
            output: 2.0,
        }));
        let parent = UsageContext::main("parent").with_project_path("/proj");
        let sub = parent.for_subagent(Some("child-internal"), Some("explorer"));
        let recorder =
            UsageRecorder::from_settings_with_ledger(&settings, sub, Some(ledger.clone()));
        let usage = Usage {
            prompt_tokens: 1_000,
            completion_tokens: 100,
            total_tokens: 1_100,
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(400),
            }),
            cache_creation_tokens: None,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
        };
        assert!(recorder.record(&usage));
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::Session).unwrap();
        assert_eq!(summary.totals.calls, 1);
        assert_eq!(summary.groups.len(), 1);
        assert_eq!(summary.groups[0].key, "parent");
        let events = ledger_events(&path);
        assert_eq!(events[0].purpose, "subagent");
        assert_eq!(events[0].agent.as_deref(), Some("explorer"));
        assert_eq!(events[0].pricing_source, "config");
        // 600 uncached * 1.0 + 400 cache * 0.5 + 100 output * 2.0 = 0.001
        assert!((events[0].cost_usd.unwrap() - 0.001).abs() < 1e-9);
        assert_eq!(events[0].project_path.as_deref(), Some("/proj"));
    }

    fn ledger_events(path: &std::path::Path) -> Vec<UsageEventRecord> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn.prepare("SELECT occurred_at_ms, session_id, purpose, agent, provider, model, input_tokens, uncached_input_tokens, cache_read_tokens, cache_write_tokens, output_tokens, total_tokens, cost_usd, pricing_source, project_path FROM usage_events ORDER BY id").unwrap();
        stmt.query_map([], |row| {
            Ok(UsageEventRecord {
                occurred_at_ms: row.get(0)?,
                session_id: row.get(1)?,
                purpose: row.get(2)?,
                agent: row.get(3)?,
                provider: row.get(4)?,
                model: row.get(5)?,
                input_tokens: row.get::<_, i64>(6)? as u64,
                uncached_input_tokens: row.get::<_, i64>(7)? as u64,
                cache_read_tokens: row.get::<_, i64>(8)? as u64,
                cache_write_tokens: row.get::<_, i64>(9)? as u64,
                output_tokens: row.get::<_, i64>(10)? as u64,
                total_tokens: row.get::<_, i64>(11)? as u64,
                cost_usd: row.get(12)?,
                pricing_source: row.get(13)?,
                project_path: row.get(14)?,
            })
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    #[test]
    fn no_context_or_uninitialized_ledger_is_noop() {
        let settings = test_settings(None);
        let recorder = UsageRecorder::from_settings(&settings, UsageContext::unattributed());
        // No global ledger initialized in unit test -> record is a no-op false.
        // (If another test initialized it, record must still not panic.)
        let usage = Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
            prompt_tokens_details: None,
            cache_creation_tokens: None,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
        };
        let _ = recorder.record(&usage);
    }

    #[test]
    fn attribution_provider_prefers_endpoint_host_vendor() {
        let mut settings = Settings {
            models: ModelsConfig::default(),
            ..Default::default()
        };
        settings.models.main = ModelEndpoint {
            name: "glm-5.3".to_string(),
            base_url: Some("https://api.z.ai/api/coding/paas/v4".to_string()),
            provider: None,
            ..Default::default()
        };
        settings.models.active_model = Some(crate::config::models::ActiveModelRef {
            provider: "Zhipu".to_string(),
            model: "glm-5.3".to_string(),
        });
        assert_eq!(attribution_provider(&settings), "zhipu");

        settings.models.main.base_url = Some("https://api.kimi.com/coding/v1".to_string());
        settings.models.active_model = None;
        assert_eq!(attribution_provider(&settings), "kimi");
    }

    #[test]
    fn attribution_provider_falls_back_to_active_group_then_protocol_name() {
        let mut settings = Settings {
            models: ModelsConfig::default(),
            ..Default::default()
        };
        // Relay host unknown to vendor_for_host: use the active group key.
        settings.models.main = ModelEndpoint {
            name: "glm-5.3".to_string(),
            base_url: Some("http://127.0.0.1:4000".to_string()),
            provider: None,
            ..Default::default()
        };
        settings.models.active_model = Some(crate::config::models::ActiveModelRef {
            provider: "liteLLM".to_string(),
            model: "glm-5.3".to_string(),
        });
        assert_eq!(attribution_provider(&settings), "litellm");

        // No active model either: keep the protocol detection name.
        settings.models.main.base_url = Some("http://127.0.0.1:4000".to_string());
        settings.models.active_model = None;
        assert_eq!(attribution_provider(&settings), "openai");
    }

    async fn spawn_openai_mock(body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    fn client_settings(base_url: String) -> Settings {
        let mut settings = test_settings(Some(ModelPricing {
            input: 1.0,
            cache_read: None,
            cache_write: None,
            output: 2.0,
        }));
        settings.models.main.base_url = Some(base_url);
        settings.models.main.api_key = Some("unit-test-secret-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings
    }

    #[tokio::test]
    async fn api_client_chat_records_usage_once_with_usage() {
        let (path, ledger) = temp_ledger("api-chat");
        let base = spawn_openai_mock(
            r#"{"id":"x","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120}}"#,
        )
        .await;
        let settings = client_settings(base);
        let client = ApiClient::new(settings)
            .with_usage_context(UsageContext::main("api-session"))
            .with_usage_ledger(ledger.clone());
        let mut response = client
            .chat(vec![crate::api::ChatMessage::user("hello")], None)
            .await
            .unwrap();
        assert!(response.usage_recorded);
        // Calling `record_usage_if_any` again must not double-record.
        client.record_usage_if_any(&mut response);
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 1);
        assert_eq!(summary.totals.total_tokens, 120);
    }

    #[tokio::test]
    async fn api_client_chat_without_usage_does_not_record() {
        let (path, ledger) = temp_ledger("api-chat-no-usage");
        let base = spawn_openai_mock(
            r#"{"id":"x","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let settings = client_settings(base);
        let client = ApiClient::new(settings)
            .with_usage_context(UsageContext::main("api-session"))
            .with_usage_ledger(ledger.clone());
        let response = client
            .chat(vec![crate::api::ChatMessage::user("hello")], None)
            .await
            .unwrap();
        assert!(!response.usage_recorded);
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 0);
    }

    #[tokio::test]
    async fn api_client_chat_succeeds_when_accounting_fails() {
        let (path, ledger) = temp_ledger("api-chat-fail");
        ledger.shutdown();
        // Make the fallback write fail deterministically: replace the db file
        // with a directory so SQLite cannot open it.
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
        std::fs::create_dir_all(&path).unwrap();
        let base = spawn_openai_mock(
            r#"{"id":"x","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
        )
        .await;
        let settings = client_settings(base);
        let client = ApiClient::new(settings)
            .with_usage_context(UsageContext::main("api-session"))
            .with_usage_ledger(ledger);
        let response = client
            .chat(vec![crate::api::ChatMessage::user("hello")], None)
            .await;
        assert!(
            response.is_ok(),
            "accounting failure must not fail the LLM request"
        );
    }

    #[test]
    fn record_stream_result_once_is_idempotent_and_noop_without_usage() {
        let (path, ledger) = temp_ledger("stream-once");
        let settings = test_settings(None);
        let recorder = UsageRecorder::from_settings_with_ledger(
            &settings,
            UsageContext::main("stream-s"),
            Some(ledger.clone()),
        );
        let mut result = StreamResult {
            content: "hi".into(),
            reasoning_content: String::new(),
            tool_calls: Vec::new(),
            has_tool_calls: false,
            finish_reason: "stop".into(),
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                prompt_tokens_details: None,
                cache_creation_tokens: None,
                prompt_cache_hit_tokens: None,
                prompt_cache_miss_tokens: None,
            }),
            usage_recorded: false,
        };
        record_stream_result_once(Some(&recorder), &mut result);
        record_stream_result_once(Some(&recorder), &mut result);
        assert!(result.usage_recorded);
        let mut no_usage = StreamResult {
            content: "hi".into(),
            reasoning_content: String::new(),
            tool_calls: Vec::new(),
            has_tool_calls: false,
            finish_reason: "stop".into(),
            usage: None,
            usage_recorded: false,
        };
        record_stream_result_once(Some(&recorder), &mut no_usage);
        assert!(!no_usage.usage_recorded);
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 1);
    }

    #[test]
    fn record_chat_completion_once_dedupes_non_stream_fallback() {
        let (path, ledger) = temp_ledger("completion-once");
        let settings = test_settings(None);
        let recorder = UsageRecorder::from_settings_with_ledger(
            &settings,
            UsageContext::main("fallback-s"),
            Some(ledger.clone()),
        );
        let usage = Usage {
            prompt_tokens: 7,
            completion_tokens: 3,
            total_tokens: 10,
            prompt_tokens_details: None,
            cache_creation_tokens: None,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
        };
        let mut already = crate::agent::runtime::ports::ChatCompletion {
            message: crate::api::ChatMessage::assistant("x"),
            finish_reason: "stop".into(),
            usage: Some(usage.clone()),
            usage_recorded: true,
        };
        record_chat_completion_once(Some(&recorder), &mut already);
        let mut fresh = crate::agent::runtime::ports::ChatCompletion {
            message: crate::api::ChatMessage::assistant("x"),
            finish_reason: "stop".into(),
            usage: Some(usage),
            usage_recorded: false,
        };
        record_chat_completion_once(Some(&recorder), &mut fresh);
        record_chat_completion_once(Some(&recorder), &mut fresh);
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 1);
    }

    #[test]
    fn sse_tracker_does_not_mutate_stream_bytes_and_records_once() {
        let (path, ledger) = temp_ledger("sse-bytes");
        let settings = test_settings(None);
        let recorder = UsageRecorder::from_settings_with_ledger(
            &settings,
            UsageContext::main("sse-bytes-s"),
            Some(ledger.clone()),
        );
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut tracker = SseUsageTracker::new();
        let mut forwarded = String::new();
        for line in raw.split_inclusive('\n') {
            forwarded.push_str(line);
            tracker.feed_line(line);
        }
        assert_eq!(forwarded, raw, "forwarded SSE bytes must be unchanged");
        assert!(tracker.record_once(&recorder));
        assert!(!tracker.record_once(&recorder));
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 1);
    }

    #[test]
    fn ledger_records_no_prompt_response_or_credentials() {
        let (path, ledger) = temp_ledger("privacy");
        let mut settings = test_settings(Some(ModelPricing {
            input: 1.0,
            cache_read: None,
            cache_write: None,
            output: 2.0,
        }));
        let secret = "sk-super-secret-should-never-be-stored";
        settings.models.main.api_key = Some(secret.to_string());
        let recorder = UsageRecorder::from_settings_with_ledger(
            &settings,
            UsageContext::main("privacy-session").for_subagent(Some("child-99"), Some("explorer")),
            Some(ledger.clone()),
        );
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            prompt_tokens_details: None,
            cache_creation_tokens: None,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
        };
        assert!(recorder.record(&usage));
        ledger.drop_flush();
        let events = ledger_events(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id, "privacy-session");
        assert_eq!(events[0].purpose, "subagent");
        assert_eq!(events[0].agent.as_deref(), Some("explorer"));
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('usage_events')")
            .unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for forbidden in [
            "prompt",
            "response",
            "content",
            "message",
            "api_key",
            "authorization",
            "header",
        ] {
            assert!(
                !columns.iter().any(|c| c.contains(forbidden)),
                "ledger must not have column {forbidden}: {columns:?}"
            );
        }
        let raw = std::fs::read(&path).unwrap();
        let raw_text = String::from_utf8_lossy(&raw);
        assert!(!raw_text.contains(secret), "api key must not be stored");
        assert!(
            !raw_text.contains("hello"),
            "prompt content must not be stored"
        );
    }

    #[test]
    fn sse_tracker_parses_usage_and_records_once() {
        let (path, ledger) = temp_ledger("sse");
        let settings = test_settings(None);
        let recorder = UsageRecorder::from_settings_with_ledger(
            &settings,
            UsageContext::main("sse-session"),
            Some(ledger.clone()),
        );
        let mut tracker = SseUsageTracker::new();
        assert!(!tracker.feed_line("data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}"));
        assert!(tracker.feed_line(
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}"
        ));
        assert!(tracker.record_once(&recorder));
        assert!(!tracker.record_once(&recorder));
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 1);
        assert_eq!(summary.totals.total_tokens, 15);
    }
}
