use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Capability tier for model routing. A profile declares which tier it serves so
/// the router can pick by capability rather than by name. This decouples the
/// profile name (e.g. `scout`, `vanguard`) from its role in routing.
///
/// - [`Light`](ModelTier::Light): fast/cheap, for simple self-contained tasks
///   (file reads, single commands, searches).
/// - [`Medium`](ModelTier::Medium): balanced; falls back to [`ModelsConfig::main`]
///   when no profile declares this tier.
/// - [`Heavy`](ModelTier::Heavy): strongest reasoning, for multi-step or
///   high-stakes work; falls back to [`ModelsConfig::main`] as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    Light,
    Medium,
    Heavy,
}

/// One model endpoint: name + optional override of base_url/api_key/appkey.
/// On `models.small` / `models.planner`, `None` for url/key/appkey means inherit from `models.main`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelEndpoint {
    pub name: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub appkey: Option<String>,
    /// Force the API format regardless of base_url auto-detection.
    /// `"deepseek"` → `/v1/chat/completions` (OpenAI format); `"openai"` →
    /// `/v1/chat/completions`. Also supports `"anthropic"` for Anthropic API.
    #[serde(default)]
    pub provider: Option<String>,
    /// Per-endpoint context window override (tokens). When set, this takes
    /// priority over both the built-in model lookup ([`known_context_window`])
    /// and the global [`ModelsConfig::context_window`]. Use this for relays
    /// or custom models that expose a non-standard window.
    #[serde(default)]
    pub context_window: Option<usize>,
    /// Sampling temperature for requests to this endpoint. When `None`, the
    /// field is omitted from the request entirely so the provider applies the
    /// model's own default. Some models (e.g. kimi-k3) reject any value other
    /// than their fixed one — leaving this unset is the safe choice for them,
    /// or set it explicitly (e.g. `1.0`) if the provider requires the field.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Human-readable label shown in the `/model` picker (e.g. "Claude Sonnet",
    /// "DeepSeek Chat"). When absent, the picker falls back to [`Self::name`].
    /// Display-only; the code path always keys off `name` for API calls.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Capability tier this profile serves in automatic subagent model routing
    /// ([`ModelTier::Light`] / [`ModelTier::Medium`] / [`ModelTier::Heavy`]).
    /// When set on a `models.profiles` entry, the router can pick this profile
    /// for tasks of the matching complexity. `None` means "not eligible for
    /// auto-routing" (manual `/model` switch only).
    #[serde(default)]
    pub tier: Option<ModelTier>,
    /// Pricing for session cache-economy cost estimates, USD per million
    /// tokens. `pricing` without `cache_read` / `cache_write` falls back to
    /// `input` (i.e. no-cache discount). When absent, the UI shows token
    /// counts only and skips cost math.
    #[serde(default)]
    pub pricing: Option<ModelPricing>,
}

/// Per-million-token pricing (USD) for one endpoint. Field names follow the
/// provider billing pages; `cache_write` multiplies `input` (Anthropic 1h TTL
/// is typically `input * 2`, 5m is `input * 1.25`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ModelPricing {
    /// USD per 1M uncached input tokens.
    pub input: f64,
    /// USD per 1M cached (read) input tokens; defaults to `input`.
    #[serde(default)]
    pub cache_read: Option<f64>,
    /// USD per 1M cache-write tokens; defaults to `input` (OpenAI implicit
    /// caching is free — leave unset and report no writes).
    #[serde(default)]
    pub cache_write: Option<f64>,
    /// USD per 1M output tokens.
    pub output: f64,
}

impl ModelPricing {
    pub fn cache_read_price(&self) -> f64 {
        self.cache_read.unwrap_or(self.input)
    }

    pub fn cache_write_price(&self) -> f64 {
        self.cache_write.unwrap_or(self.input)
    }

    /// Cost of one call from its usage split (token counts, not millions).
    pub fn call_cost(
        &self,
        uncached_input: usize,
        cache_read: usize,
        cache_write: usize,
        output: usize,
    ) -> f64 {
        uncached_input as f64 * self.input / 1_000_000.0
            + cache_read as f64 * self.cache_read_price() / 1_000_000.0
            + cache_write as f64 * self.cache_write_price() / 1_000_000.0
            + output as f64 * self.output / 1_000_000.0
    }
}

impl ModelEndpoint {
    /// Resolve the effective base_url for this endpoint. If `self.base_url` is None,
    /// fall back to env var `API_BASE_URL`, then "https://api.deepseek.com".
    pub fn endpoint_base_url(&self) -> String {
        if let Some(u) = &self.base_url {
            return u.clone();
        }
        std::env::var("API_BASE_URL").unwrap_or_else(|_| "https://api.deepseek.com".to_string())
    }

    /// Resolve the effective api_key for this endpoint, checking env first.
    pub fn endpoint_api_key(&self) -> Option<String> {
        std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .or_else(|| std::env::var("DASHSCOPE_API_KEY").ok())
            .or_else(|| self.api_key.clone())
    }
}

/// Overlay the legacy `small` / `planner` slot (`over`) onto `main` (`base`):
/// `Some` fields in `over` win, `None` fields inherit from `base`. `name`
/// always comes from `over`. This is the documented contract for the legacy
/// slots ("`None` for url/key/appkey means inherit from `models.main`") —
/// profiles are complete endpoints and never inherit.
pub(crate) fn overlay_endpoint(base: &ModelEndpoint, over: &ModelEndpoint) -> ModelEndpoint {
    ModelEndpoint {
        name: over.name.clone(),
        base_url: over.base_url.clone().or_else(|| base.base_url.clone()),
        api_key: over.api_key.clone().or_else(|| base.api_key.clone()),
        appkey: over.appkey.clone().or_else(|| base.appkey.clone()),
        provider: over.provider.clone().or_else(|| base.provider.clone()),
        context_window: over.context_window.or(base.context_window),
        temperature: over.temperature.or(base.temperature),
        // No display_name inheritance — labeling the cheap model with the
        // main model's display name would mislead the picker.
        display_name: over.display_name.clone(),
        tier: over.tier,
        // Pricing inheritance mirrors cost truth: an override endpoint with
        // its own price list must not silently inherit main's rates.
        pricing: over.pricing.or(base.pricing),
    }
}

/// Known context-window sizes (in tokens) for common model names/IDs.
///
/// Returns `None` for unrecognized models so callers can fall back to a
/// configured default. This is a static table built from public model docs;
/// it does not query the API. Model names are matched case-insensitively
/// against both friendly aliases and full IDs.
pub fn known_context_window(model: &str) -> Option<usize> {
    let lower = model.to_ascii_lowercase();
    // Multi-provider: all current models expose ~1M context.
    if lower.starts_with("claude")
        || matches!(
            lower.as_str(),
            "sonnet" | "opus" | "haiku" | "deepseek-v4-pro"
        )
    {
        return Some(1_024_000);
    }
    // DeepSeek - ~1M context.
    if lower.starts_with("deepseek") || matches!(lower.as_str(), "v3" | "r1" | "reasoner") {
        return Some(1_024_000);
    }
    // OpenAI gpt-4o / gpt-4-turbo family - 128k.
    if lower.starts_with("gpt-4o") || lower.starts_with("gpt-4-turbo") {
        return Some(128_000);
    }
    // Legacy gpt-4 (non-turbo) - 8k.
    if lower.starts_with("gpt-4") || lower == "gpt-4" {
        return Some(8_000);
    }
    if lower.starts_with("gpt-3.5") {
        return Some(16_000);
    }
    if lower.starts_with("gpt") {
        return Some(1_024_000);
    }
    // Qwen (DashScope).
    if lower.starts_with("qwen-long") {
        return Some(1_000_000);
    }
    if lower.starts_with("qwen-plus") || lower.starts_with("qwen-turbo") {
        return Some(128_000);
    }
    if lower.starts_with("qwen-max") {
        return Some(32_000);
    }
    if lower.starts_with("glm") {
        return Some(1_024_000);
    }
    if lower.starts_with("kimi") {
        return Some(1_024_000);
    }
    None
}

/// Resolve the effective context window (tokens) for an endpoint.
///
/// Priority:
/// 1. Explicit [`ModelEndpoint::context_window`] (user override)
/// 2. Built-in [`known_context_window`] lookup by model name
/// 3. `global_fallback` (the top-level [`ModelsConfig::context_window`])
///
/// This lets each model use its real window instead of the single global
/// value, so `needs_compaction` triggers at the right point for small-window
/// models (e.g. DeepSeek 64k) while staying zero-config for known models.
pub fn resolve_context_window(endpoint: &ModelEndpoint, global_fallback: usize) -> usize {
    endpoint
        .context_window
        .or_else(|| known_context_window(&endpoint.name))
        .unwrap_or(global_fallback)
}

/// HTTP/SSE transport-layer config shared by all model endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportConfig {
    pub max_tokens: usize,
    pub timeout: u64,
    pub streaming: bool,
    pub beta_headers: Vec<String>,
    /// Override for replay-time `reasoning_content` stripping on
    /// OpenAI-compatible requests: `None` follows the provider rule
    /// (strip, except DeepSeek echo-back), `Some(false)` forces keeping,
    /// `Some(true)` forces stripping.
    #[serde(default)]
    pub strip_reasoning_content: Option<bool>,
    /// Maximum number of concurrent in-flight LLM requests (chat + streaming)
    /// across the whole process: main agent loop, subagents, RLM, planner,
    /// daemon. Requests beyond the cap queue at the API client layer, smoothing
    /// the simultaneous burst from a wave of subagent spawns that would
    /// otherwise trip provider rate limits. `0` disables the cap.
    #[serde(default = "default_max_concurrent_llm_requests")]
    pub max_concurrent_llm_requests: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_tokens: 4096,
            timeout: 120,
            streaming: true,
            beta_headers: vec![],
            strip_reasoning_content: None,
            max_concurrent_llm_requests: default_max_concurrent_llm_requests(),
        }
    }
}

pub(crate) fn default_max_concurrent_llm_requests() -> usize {
    8
}

fn default_context_window() -> usize {
    200_000
}

/// Configuration for automatic per-subagent model routing.
///
/// When the caller does not name a tier, the router resolves it in this order:
/// explicit `model_tier` → subagent-type default (`type_tiers` override, else
/// the built-in table) → judgment-density score (with an optional LLM
/// classifier for borderline scores) → the session's current model.
///
/// Legacy `use_small_model: true` is equivalent to `model_tier: "light"`;
/// `use_small_model: false` means "unspecified" and no longer upgrades the
/// task to a heavier tier. A requested tier that has no model in the session's
/// provider falls back to the session model — never across providers and never
/// to a lower tier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRoutingConfig {
    /// Master switch for the automatic chain (type defaults and scoring).
    /// When `false`, a task without an explicit `model_tier` uses the session's
    /// current model; an explicit `model_tier` is still honored.
    #[serde(default = "default_routing_enabled")]
    pub enabled: bool,
    /// When `true`, a borderline judgment-density score (between `boundary_low`
    /// and `boundary_high`) triggers a one-shot LLM classification call (on the
    /// small model) for a more accurate score. When `false` — or when the
    /// classifier is indeterminate or fails — borderline cases use the
    /// session's current model without an extra call. Only the `task` tool
    /// consults the classifier; `delegate` sub-tasks never do.
    #[serde(default = "default_llm_fallback")]
    pub llm_fallback: bool,
    /// Judgment-density scores below this threshold route to [`ModelTier::Light`].
    #[serde(default = "default_boundary_low")]
    pub boundary_low: f64,
    /// Judgment-density scores above this threshold route to [`ModelTier::Heavy`].
    #[serde(default = "default_boundary_high")]
    pub boundary_high: f64,
    /// 按子代理类型覆盖默认档位。键为 `subagent_type`，值为 light / medium / heavy。
    /// 未配置的类型走内置默认（`builtin_type_tier`）。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub type_tiers: HashMap<String, ModelTier>,
}

fn default_routing_enabled() -> bool {
    true
}
fn default_llm_fallback() -> bool {
    true
}
fn default_boundary_low() -> f64 {
    0.3
}
fn default_boundary_high() -> f64 {
    0.7
}

impl Default for ModelRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: default_routing_enabled(),
            llm_fallback: default_llm_fallback(),
            boundary_low: default_boundary_low(),
            boundary_high: default_boundary_high(),
            type_tiers: HashMap::new(),
        }
    }
}

impl ModelRoutingConfig {
    /// 先查配置覆盖，再查内置默认。未知类型 → None（进入打分）。
    pub fn default_tier_for_type(&self, subagent_type: &str) -> Option<ModelTier> {
        self.type_tiers
            .get(subagent_type)
            .copied()
            .or_else(|| builtin_type_tier(subagent_type))
    }
}

/// 内置类型默认档位（spec「按子代理类型设置默认档位」表）。
fn builtin_type_tier(subagent_type: &str) -> Option<ModelTier> {
    match subagent_type {
        "explore" => Some(ModelTier::Light),
        "root-cause" => Some(ModelTier::Medium),
        "plan" => Some(ModelTier::Heavy),
        _ => None,
    }
}

/// Named-role bindings over `models.profiles` — a role points at a profile
/// *key* rather than embedding an endpoint. Keeps "which model serves X" in
/// one place (the profile) while letting multiple roles share it.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelRoles {
    /// Profile key serving plan-mode generation. `None` = use the active
    /// profile (`models.main` runtime cache).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner: Option<String>,
}

/// One vendor-grouped provider entry under `models.providers`: a shared
/// base_url/api_key plus the list of models it hosts. Schema-only for now —
/// resolution/switching comes in later tasks of this change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderGroup {
    /// Human-readable label for the `/model` picker; `None` falls back to the
    /// provider map key.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Shared base URL for every model in this group.
    #[serde(default)]
    pub base_url: String,
    /// Shared API key; per-model entries may override it.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Force the API protocol (e.g. `"anthropic"`); `None` auto-detects from
    /// base_url, mirroring [`ModelEndpoint::provider`].
    #[serde(default)]
    pub protocol: Option<String>,
    /// Models hosted by this provider, in user-declared order.
    #[serde(default)]
    pub models: Vec<ProviderModel>,
}

/// One model inside a [`ProviderGroup`]. `None` fields inherit from the group
/// (`base_url`/`api_key`) or fall back to built-in model knowledge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModel {
    /// Model name sent to the provider API.
    pub name: String,
    /// Original legacy `models.profiles` key this entry was migrated from.
    /// Kept so `/model <old-key>` keeps working after the profiles→providers
    /// migration; `None` for entries written directly in the new format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_key: Option<String>,
    /// Capability tier for routing; `None` = not auto-routable.
    #[serde(default)]
    pub tier: Option<ModelTier>,
    /// Per-model API key override over the group key.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Per-model base_url override over the group URL.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Per-model context window override (tokens).
    #[serde(default)]
    pub context_window: Option<usize>,
    /// Sampling temperature override.
    #[serde(default)]
    pub temperature: Option<f32>,
}

/// Reference into `models.providers`: which group and which model inside it is
/// currently active. Deserialized from `models.active_model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveModelRef {
    /// Key in `models.providers`.
    pub provider: String,
    /// `ProviderModel::name` inside that group.
    pub model: String,
}

/// All model endpoints + shared transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsConfig {
    #[serde(default)]
    pub transport: TransportConfig,
    /// Runtime-materialized view of the active profile or provider model.
    /// NOT serialized — the disk source of truth is `profiles` +
    /// `active_profile` or `providers` + `active_model`. Kept as a field so
    /// the many read-only consumers (`ApiClient`, TUI status bar, daemon
    /// handlers) need no changes; it is resynced by model migrations and
    /// `switch_to_profile`.
    #[serde(default = "default_main", skip_serializing)]
    pub main: ModelEndpoint,
    /// Legacy cheap-model slot. Consumed by `migrate_legacy` at load into an
    /// implicit `tier: light` profile; kept deserializable (and honored by
    /// [`Self::endpoint_for_tier`]) so hand-constructed in-memory `Settings`
    /// that never pass through the load path keep working.
    #[serde(default, skip_serializing)]
    pub small: Option<ModelEndpoint>,
    /// Legacy plan-mode endpoint. Consumed by `migrate_legacy` at load into a
    /// profile + `roles.planner` reference.
    #[serde(default, skip_serializing)]
    pub planner: Option<ModelEndpoint>,
    /// Named switchable model profiles. The key is the profile name the user
    /// types in `/model <name>`; the value is a full [`ModelEndpoint`] that,
    /// when activated, is copied into [`Self::main`] so every downstream path
    /// (subagent `small_model_settings`, fallback, planner) follows
    /// automatically. Empty by default — old configs with only `main` keep
    /// working unchanged. Null values are tolerated on load (dropped with a
    /// warning; see [`deserialize_profiles_skip_nulls`]).
    #[serde(
        default,
        deserialize_with = "deserialize_profiles_skip_nulls",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub profiles: HashMap<String, ModelEndpoint>,
    /// Vendor-grouped providers (`models.providers`). New-format config for
    /// the multi-provider `/model` picker; empty (and thus inert) for legacy
    /// configs that only use `main`/`profiles`. Consumers arrive in later
    /// tasks of this change.
    #[serde(default)]
    pub providers: HashMap<String, ProviderGroup>,
    /// Currently selected provider-grouped model (`models.active_model`).
    /// `None` = no grouped model selected, the legacy `profiles` path is
    /// authoritative.
    #[serde(default)]
    pub active_model: Option<ActiveModelRef>,
    /// Currently active profile key (`None` = no profile active, `main` is
    /// used as-is). Persisted so a restart preserves the user's last choice.
    /// After `migrate_legacy` this always points at a real profile key.
    #[serde(default)]
    pub active_profile: Option<String>,
    /// Named-role bindings (planner, …) over `profiles`.
    #[serde(default)]
    pub roles: ModelRoles,
    /// Automatic per-subagent model routing based on task complexity.
    /// `None` uses the default ([`ModelRoutingConfig::default`]).
    #[serde(default)]
    pub routing: ModelRoutingConfig,
    /// Maximum context window size in tokens. Used by the TUI to display
    /// context usage percentage. Default: 200_000 (200k tokens).
    #[serde(default = "default_context_window")]
    pub context_window: usize,
    /// 根会话生效模型。由 `DaemonState::resolve_session_model` 写入，
    /// `#[serde(skip)]` 不落盘；随 `child_settings = settings.clone()` 保留，
    /// 让嵌套子代理（root→child→grandchild）的 interception-2 仍能回归
    /// 根会话模型。`None`（无 resolver 的路径）时回退 `main`。
    #[serde(skip)]
    pub session_model: Option<ModelEndpoint>,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            transport: TransportConfig::default(),
            main: ModelEndpoint {
                name: "deepseek-v4-pro".to_string(),
                base_url: std::env::var("API_BASE_URL").ok(),
                api_key: std::env::var("DEEPSEEK_API_KEY")
                    .ok()
                    .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                    .or_else(|| std::env::var("DASHSCOPE_API_KEY").ok()),
                appkey: None,
                provider: None,
                context_window: None,
                temperature: None,
                display_name: None,
                tier: None,
                pricing: None,
            },
            small: None,
            planner: None,
            profiles: HashMap::new(),
            providers: HashMap::new(),
            active_model: None,
            active_profile: None,
            roles: ModelRoles::default(),
            routing: ModelRoutingConfig::default(),
            context_window: 200_000,
            session_model: None,
        }
    }
}

/// Serde default for [`ModelsConfig::main`] — mirrors the endpoint built by
/// [`ModelsConfig::default`] so a new-format file without legacy `main`
/// deserializes identically.
fn default_main() -> ModelEndpoint {
    ModelEndpoint {
        name: "deepseek-v4-pro".to_string(),
        base_url: std::env::var("API_BASE_URL").ok(),
        api_key: std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .or_else(|| std::env::var("DASHSCOPE_API_KEY").ok()),
        appkey: None,
        provider: None,
        context_window: None,
        temperature: None,
        display_name: None,
        tier: None,
        pricing: None,
    }
}

/// Serde helper for [`ModelsConfig::profiles`]: tolerate `null` entry values.
/// Files written by intermediate builds of the profiles change stored role
/// bindings as null profile entries; dropping them (with a warning) beats
/// failing the whole config load. A `null`-pointing `active_profile` is
/// recovered by `migrate_legacy`; a `null`-pointing role binding falls back
/// at resolution time. Serialization is unaffected — the in-memory map never
/// holds nulls.
fn deserialize_profiles_skip_nulls<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, ModelEndpoint>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    HashMap::<String, Option<ModelEndpoint>>::deserialize(deserializer).map(|raw| {
        raw.into_iter()
            .filter_map(|(key, endpoint)| {
                if endpoint.is_none() {
                    tracing::warn!(profile = %key, "null entry in models.profiles; dropping");
                }
                endpoint.map(|endpoint| (key, endpoint))
            })
            .collect()
    })
}

/// Return the conventional API-key environment variable for a built-in vendor.
pub fn provider_env_key(vendor: &str) -> Option<String> {
    let key = match vendor {
        "kimi" => "KIMI_API_KEY",
        "zhipu" => "ZHIPU_API_KEY",
        "opencode" => "OPENCODE_API_KEY",
        "deepseek" => "DEEPSEEK_API_KEY",
        "anthropic" => "ANTHROPIC_API_KEY",
        "openai" => "OPENAI_API_KEY",
        _ => return None,
    };
    Some(key.to_string())
}

/// [`ModelsConfig::endpoint_for_tier_affine`] 的返回：命中的端点 + 是否跨厂商
/// + 命中的厂商 key（走 legacy profiles / small / main 兜底时为 `None`）。
#[derive(Debug, Clone)]
pub struct TierResolution {
    pub endpoint: ModelEndpoint,
    pub cross_provider: bool,
    pub matched_provider: Option<String>,
}

impl ModelsConfig {
    /// Resolve a provider model, applying model overrides, group defaults,
    /// the built-in vendor's API-key environment variable, then the legacy
    /// global environment fallback chain.
    pub fn resolve_endpoint(&self, provider: &str, model: &str) -> Option<ModelEndpoint> {
        let group = self.providers.get(provider)?;
        let model = group.models.iter().find(|entry| entry.name == model)?;
        Some(ModelEndpoint {
            name: model.name.clone(),
            base_url: Some(
                model
                    .base_url
                    .clone()
                    .unwrap_or_else(|| group.base_url.clone()),
            ),
            api_key: model
                .api_key
                .clone()
                .or_else(|| self.resolve_provider_api_key(provider)),
            appkey: None,
            provider: group.protocol.clone(),
            context_window: model.context_window,
            temperature: model.temperature,
            display_name: None,
            tier: model.tier,
            pricing: None,
        })
    }

    /// Resolve group credentials without requiring a manually configured model.
    pub(crate) fn resolve_provider_api_key(&self, provider: &str) -> Option<String> {
        let group = self.providers.get(provider)?;
        group
            .api_key
            .clone()
            .or_else(|| provider_env_key(provider).and_then(|key| std::env::var(key).ok()))
            .or_else(|| std::env::var("DEEPSEEK_API_KEY").ok())
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .or_else(|| std::env::var("DASHSCOPE_API_KEY").ok())
    }

    /// Build an endpoint for a name already validated against a dynamic catalog.
    /// Callers must not use this to bypass catalog membership validation.
    pub(crate) fn resolve_unconfigured_endpoint(
        &self,
        provider: &str,
        model: &str,
    ) -> Option<ModelEndpoint> {
        let group = self.providers.get(provider)?;
        Some(ModelEndpoint {
            name: model.to_string(),
            base_url: Some(group.base_url.clone()),
            api_key: self.resolve_provider_api_key(provider),
            appkey: None,
            provider: group.protocol.clone(),
            context_window: None,
            temperature: None,
            display_name: None,
            tier: None,
            pricing: None,
        })
    }

    /// Resolve the [`ModelEndpoint`] to use for a given [`ModelTier`].
    ///
    /// Lookup order:
    /// 1. The first provider model whose `tier` matches, ordered by
    ///    `(provider_key, model_name)`.
    /// 2. The first legacy `models.profiles` entry whose `tier` matches.
    /// 3. `Light` falls back to `models.small` (the legacy cheap-model slot)
    ///    when present, then to `main`.
    /// 4. `Medium` / `Heavy` fall back to `main`.
    ///
    /// This keeps the legacy `small` slot working as an implicit `Light` tier
    /// even when the user hasn't declared any `profiles` with `tier`.
    pub fn endpoint_for_tier(&self, tier: ModelTier) -> ModelEndpoint {
        let mut matching: Vec<(&String, &ProviderModel)> = self
            .providers
            .iter()
            .flat_map(|(provider, group)| {
                group
                    .models
                    .iter()
                    .filter(move |model| model.tier == Some(tier))
                    .map(move |model| (provider, model))
            })
            .collect();
        matching.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        if let Some((provider, model)) = matching.first() {
            if let Some(endpoint) = self.resolve_endpoint(provider, &model.name) {
                return endpoint;
            }
        }

        self.legacy_tier_fallback(tier)
    }

    /// 亲和基准：全局当前选中模型（`models.active_model`）所属的厂商。
    /// 无 `active_model`（仅有 legacy `main` / `profiles` 的极旧配置）→ `None`。
    pub fn session_provider(&self) -> Option<&str> {
        self.active_model.as_ref().map(|r| r.provider.as_str())
    }

    /// [`Self::endpoint_for_tier`] 的会话厂商亲和版本：先在会话厂商内找该
    /// 档位的候选，找不到再按 `(provider_key, model_name)` 字典序选其他厂商
    /// 的候选并标记 `cross_provider`。
    ///
    /// 会话厂商来自会话级模型覆盖时，`resolve_session_model` 已经用
    /// `providers.retain` 把其他厂商裁掉，所以本函数自然只会命中覆盖厂商；
    /// 无覆盖时 `active_model` 只是软偏好，允许跨厂商兜底。
    pub fn endpoint_for_tier_affine(&self, tier: ModelTier) -> TierResolution {
        let session_provider = self.session_provider();
        let mut matching: Vec<(&String, &ProviderModel)> = self
            .providers
            .iter()
            .flat_map(|(provider, group)| {
                group
                    .models
                    .iter()
                    .filter(move |model| model.tier == Some(tier))
                    .map(move |model| (provider, model))
            })
            .collect();
        matching.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let pick = match session_provider {
            Some(p) => matching
                .iter()
                .find(|(provider, _)| provider.as_str() == p)
                .or_else(|| matching.first()),
            None => matching.first(),
        };
        if let Some((provider, model)) = pick {
            if let Some(endpoint) = self.resolve_endpoint(provider, &model.name) {
                let cross_provider = session_provider.is_some_and(|p| p != provider.as_str());
                return TierResolution {
                    endpoint,
                    cross_provider,
                    matched_provider: Some((*provider).clone()),
                };
            }
        }
        TierResolution {
            endpoint: self.legacy_tier_fallback(tier),
            cross_provider: false,
            matched_provider: None,
        }
    }

    /// `endpoint_for_tier` 的 legacy 部分：profiles 按 key 字典序取第一个，
    /// 然后 Light → small → main、Medium/Heavy → main。
    fn legacy_tier_fallback(&self, tier: ModelTier) -> ModelEndpoint {
        let mut matching: Vec<(&String, &ModelEndpoint)> = self
            .profiles
            .iter()
            .filter(|(_, ep)| ep.tier == Some(tier))
            .collect();
        if matching.len() > 1 {
            let keys: Vec<&str> = matching.iter().map(|(k, _)| k.as_str()).collect();
            tracing::warn!(
                tier = ?tier,
                candidates = ?keys,
                "multiple profiles declare this tier; using the alphabetically-first key"
            );
        }
        matching.sort_by(|a, b| a.0.cmp(b.0));
        if let Some((_, ep)) = matching.first() {
            return (*ep).clone();
        }
        match tier {
            ModelTier::Light => self
                .small
                .as_ref()
                .map(|small| overlay_endpoint(&self.main, small))
                .unwrap_or_else(|| self.main.clone()),
            ModelTier::Medium | ModelTier::Heavy => self.main.clone(),
        }
    }

    /// Whether any provider model or legacy profile declares the given tier
    /// (used by the router to decide if auto-routing can select a candidate).
    pub fn has_tier(&self, tier: ModelTier) -> bool {
        self.profiles.values().any(|ep| ep.tier == Some(tier))
            || self
                .providers
                .values()
                .any(|group| group.models.iter().any(|model| model.tier == Some(tier)))
    }

    /// Keep a profile literally named `"small"` serving the light role: when
    /// it exists without a tier and no other profile declares `light`, mark
    /// it. Supports the legacy `config set models.small.*` remap — the
    /// created profile must behave like the legacy `small` slot did.
    pub fn ensure_small_profile_tier(&mut self) {
        let shadowed = self
            .profiles
            .iter()
            .any(|(k, ep)| k != "small" && ep.tier == Some(ModelTier::Light));
        if !shadowed {
            if let Some(ep) = self.profiles.get_mut("small") {
                if ep.tier.is_none() {
                    ep.tier = Some(ModelTier::Light);
                }
            }
        }
    }

    /// The profile key bound to a tier, resolved the same way as
    /// [`Self::endpoint_for_tier`] (alphabetically-first declaring profile).
    /// Does not consider the legacy `small` slot — callers remapping legacy
    /// config paths need a real profile key.
    pub fn tier_profile_key(&self, tier: ModelTier) -> Option<&String> {
        self.profiles
            .iter()
            .filter(|(_, ep)| ep.tier == Some(tier))
            .min_by(|a, b| a.0.cmp(b.0))
            .map(|(k, _)| k)
    }

    /// Normalize legacy `main` / `small` / `planner` fields into the
    /// profiles + roles model. Idempotent; runs at every disk load so a
    /// save naturally upgrades the file to the new format.
    ///
    /// `legacy_fields_present`: the file contained at least one legacy model
    /// key (`main`/`small`/`planner`). When true, the `main` cache is
    /// authoritative for resolving a missing/stale `active_profile`
    /// (name-match first, else synthesize a `"main"` profile). When false
    /// (new format), profiles are the only truth — the alphabetically-first
    /// profile becomes active.
    ///
    /// 1. `active_profile` must point at a real profile (see above).
    /// 2. Legacy `small` becomes an implicit `tier: light` profile (unless a
    ///    light profile already shadows it).
    /// 3. Legacy `planner` becomes a profile + `roles.planner` reference.
    pub fn migrate_legacy(&mut self, legacy_fields_present: bool) {
        // ── 1. active_profile → real profile ─────────────────────────────
        let active_valid = self
            .active_profile
            .as_ref()
            .is_some_and(|k| self.profiles.contains_key(k));
        if !active_valid {
            let resolved = if legacy_fields_present {
                // Old format: legacy main is authoritative. Reuse a profile
                // with the same model name, else preserve main as its own
                // profile so it stays switchable.
                self.profiles
                    .iter()
                    .filter(|(_, ep)| ep.name == self.main.name)
                    .min_by(|a, b| a.0.cmp(b.0))
                    .map(|(k, _)| k.clone())
                    .or_else(|| {
                        let key = unique_profile_key(&self.profiles, "main");
                        self.profiles.insert(key.clone(), self.main.clone());
                        Some(key)
                    })
            } else if !self.profiles.is_empty() {
                // New format without a valid active pointer: profiles are the
                // only truth — deterministically activate the first key.
                self.profiles.keys().min().cloned()
            } else {
                // No profiles, no legacy fields: `main` stands alone.
                None
            };
            self.active_profile = resolved;
        }
        // Resync the runtime cache from the (now valid) active profile.
        if let Some(ep) = self
            .active_profile
            .as_ref()
            .and_then(|k| self.profiles.get(k))
        {
            self.main = ep.clone();
        }

        // ── 2. legacy small → light profile ──────────────────────────────
        if let Some(small) = self.small.take() {
            if self.has_tier(ModelTier::Light) {
                tracing::warn!(
                    "legacy models.small is shadowed by a light-tier profile; dropping it"
                );
            } else {
                let key = unique_profile_key(&self.profiles, "small");
                // Overlay on main so the legacy slot's `None`-fields-inherit
                // contract survives the conversion into a complete profile.
                let mut ep = overlay_endpoint(&self.main, &small);
                ep.tier = Some(ModelTier::Light);
                self.profiles.insert(key, ep);
            }
        }

        // ── 3. legacy planner → profile + role ref ───────────────────────
        if let Some(planner) = self.planner.take() {
            let key = match self
                .profiles
                .iter()
                .filter(|(_, ep)| ep.name == planner.name)
                .min_by(|a, b| a.0.cmp(b.0))
                .map(|(k, _)| k.clone())
            {
                Some(existing) => existing,
                None => {
                    let key = unique_profile_key(&self.profiles, "planner");
                    self.profiles
                        .insert(key.clone(), overlay_endpoint(&self.main, &planner));
                    key
                }
            };
            self.roles.planner.get_or_insert(key);
        }
    }

    /// Find a provider-grouped model by name (deterministic:
    /// alphabetically-first group on ties). Used by `/model`-style switching
    /// once legacy `profiles` have been migrated into `providers`.
    pub fn find_provider_model(&self, model_name: &str) -> Option<(String, &ProviderModel)> {
        self.providers
            .iter()
            .filter(|(_, g)| g.models.iter().any(|m| m.name == model_name))
            .min_by(|a, b| a.0.cmp(b.0))
            .map(|(k, g)| {
                (
                    k.clone(),
                    g.models.iter().find(|m| m.name == model_name).unwrap(),
                )
            })
    }

    /// Find a provider-grouped model by its original legacy profile key
    /// (deterministic: alphabetically-first group on ties).
    pub fn find_provider_model_by_key(&self, key: &str) -> Option<(String, &ProviderModel)> {
        self.providers
            .iter()
            .filter(|(_, g)| {
                g.models
                    .iter()
                    .any(|m| m.profile_key.as_deref() == Some(key))
            })
            .min_by(|a, b| a.0.cmp(b.0))
            .map(|(k, g)| {
                (
                    k.clone(),
                    g.models
                        .iter()
                        .find(|m| m.profile_key.as_deref() == Some(key))
                        .unwrap(),
                )
            })
    }

    /// Fields that must agree between two provider entries sharing one
    /// model name. Endpoint-identity fields (`api_key` / `base_url` /
    /// `protocol` / `context_window` / `temperature`) always conflict — the
    /// shared name would resolve to contradictory endpoints depending on
    /// entry order. `tier` conflicts only when both entries represent the
    /// same persona (same original profile key): distinct tiers of one
    /// model are a legitimate legacy layout (light/heavy personas feed
    /// tier routing). Pure function, unit-testable without a group.
    fn provider_entry_conflicts(
        existing: &ProviderModel,
        group: &ProviderGroup,
        ep: &ModelEndpoint,
        same_persona: bool,
    ) -> Vec<&'static str> {
        let mut conflicts = Vec::new();
        if existing.api_key.as_ref().or(group.api_key.as_ref())
            != ep.api_key.as_ref().or(group.api_key.as_ref())
        {
            conflicts.push("api_key");
        }
        if existing.base_url.as_deref().unwrap_or(&group.base_url)
            != ep.base_url.as_deref().unwrap_or(&group.base_url)
        {
            conflicts.push("base_url");
        }
        if ep.provider.is_some() && ep.provider != group.protocol {
            conflicts.push("protocol");
        }
        if existing.context_window != ep.context_window {
            conflicts.push("context_window");
        }
        if existing.temperature != ep.temperature {
            conflicts.push("temperature");
        }
        if same_persona && existing.tier != ep.tier {
            conflicts.push("tier");
        }
        conflicts
    }

    /// Migrate legacy `models.profiles` into the vendor-grouped
    /// `models.providers` + `models.active_model` format. Idempotent:
    /// - `profiles` empty → only resync the runtime `main` from `active_model`;
    /// - `providers` already populated → profiles are merged into the
    ///   existing groups under the same rules (an unclaimed same-named
    ///   entry adopts the profile key; already-bound personas are skipped);
    /// - otherwise new groups are created.
    ///
    /// One model name may carry one entry per legacy profile ("persona"):
    /// legacy layouts legitimately declare several tiers of one model, and
    /// per-profile entries keep tier routing ([`Self::endpoint_for_tier`])
    /// and legacy profile-key switching ([`Self::find_provider_model_by_key`])
    /// working. Endpoint-identity fields must agree across personas of the
    /// same name; only `tier` may differ, and only between distinct personas.
    ///
    /// Grouping: the profile's base_url host is mapped through
    /// [`vendor_for_host`] (unknown hosts use the host itself as the group
    /// name; an unparsable URL groups under `"custom"`). A profile whose
    /// base_url/api_key matches its group does NOT duplicate the value into
    /// the model entry (stays `None` = inherit). The group's shared
    /// `api_key` is the first profile's key. When `active_profile` resolves
    /// into a group, `active_model` is written and the `main` runtime cache
    /// is synced from the active profile.
    pub fn migrate_providers(&mut self) -> anyhow::Result<()> {
        if self.profiles.is_empty() {
            if let Some(active) = self.active_model.clone() {
                if let Some(endpoint) = self.resolve_endpoint(&active.provider, &active.model) {
                    self.main = endpoint;
                }
            }
            return Ok(());
        }
        // Deterministic processing order: sorted by profile key so group
        // creation and conflict reporting do not depend on HashMap iteration.
        let mut entries: Vec<(String, ModelEndpoint)> = self
            .profiles
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut providers = self.providers.clone();

        for (profile_key, ep) in &entries {
            let host = extract_host(ep.base_url.as_deref().unwrap_or_default());
            let group_name = vendor_for_host(&host).unwrap_or(&host).to_string();
            let group = providers
                .entry(group_name.clone())
                .or_insert_with(|| ProviderGroup {
                    display_name: None,
                    base_url: ep.base_url.clone().unwrap_or_default(),
                    api_key: ep.api_key.clone(),
                    protocol: ep.provider.clone(),
                    models: Vec::new(),
                });
            // Persona identity = (model name, original profile key). The
            // same persona re-merging with divergent fields contradicts one
            // logical profile → reject so the caller leaves the file as-is.
            let same_persona = group.models.iter().find(|m| {
                m.name == ep.name && m.profile_key.as_deref() == Some(profile_key.as_str())
            });
            if let Some(existing) = same_persona {
                let conflicts = Self::provider_entry_conflicts(existing, group, ep, true);
                if !conflicts.is_empty() {
                    anyhow::bail!(
                        "legacy profile '{profile_key}' conflicts with provider model '{group_name}/{}' in fields: {}",
                        ep.name,
                        conflicts.join(", ")
                    );
                }
                continue;
            }
            // A second persona of an already-present model name: legacy
            // layouts legitimately declare several tiers of one model, so a
            // distinct-profile-key entry is appended — but endpoint-identity
            // fields must agree across personas. An unclaimed entry (no
            // profile_key, e.g. catalog-materialized) is adopted instead of
            // duplicated.
            if let Some(existing) = group.models.iter().find(|m| m.name == ep.name) {
                let conflicts = Self::provider_entry_conflicts(existing, group, ep, false);
                let unclaimed = existing.profile_key.is_none();
                if !conflicts.is_empty() {
                    anyhow::bail!(
                        "legacy profile '{profile_key}' conflicts with provider model '{group_name}/{}' in fields: {}",
                        ep.name,
                        conflicts.join(", ")
                    );
                }
                if unclaimed {
                    // `existing` is no longer used: the immutable borrow of
                    // `group.models` has ended, so the mutable lookup below
                    // is fine. The entry provably exists — `find` above
                    // located it by the same predicate.
                    let claimed = group
                        .models
                        .iter_mut()
                        .find(|m| m.name == ep.name && m.profile_key.is_none())
                        .expect("same-name unclaimed entry located above");
                    claimed.profile_key = Some(profile_key.clone());
                    if claimed.tier.is_none() {
                        claimed.tier = ep.tier;
                    }
                    continue;
                }
            }
            group.models.push(ProviderModel {
                name: ep.name.clone(),
                profile_key: Some(profile_key.clone()),
                tier: ep.tier,
                api_key: (ep.api_key != group.api_key)
                    .then(|| ep.api_key.clone())
                    .flatten(),
                base_url: if ep.base_url.as_deref() == Some(group.base_url.as_str())
                    || ep.base_url.is_none()
                {
                    None
                } else {
                    ep.base_url.clone()
                },
                context_window: ep.context_window,
                temperature: ep.temperature,
            });
        }
        self.providers = providers;

        // Map the active profile onto (group, model) and sync the `main`
        // runtime cache from the still-present profile entry.
        if let Some(active_key) = self.active_profile.clone() {
            if let Some(ep) = self.profiles.get(&active_key).cloned() {
                let host = extract_host(ep.base_url.as_deref().unwrap_or_default());
                let group_name = vendor_for_host(&host).unwrap_or(&host).to_string();
                if self
                    .providers
                    .get(&group_name)
                    .is_some_and(|g| g.models.iter().any(|m| m.name == ep.name))
                {
                    self.main = self
                        .resolve_endpoint(&group_name, &ep.name)
                        .expect("migrated active provider model must resolve");
                    self.active_model = Some(ActiveModelRef {
                        provider: group_name,
                        model: ep.name.clone(),
                    });
                }
            }
        }

        // Old structure is dropped only after the complete migration succeeds.
        self.profiles.clear();
        Ok(())
    }
}

/// Extract the lowercased host from a URL string, or `"custom"` when the URL
/// is invalid or has no host.
pub(crate) fn extract_host(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_else(|| "custom".to_string())
}

/// Map a base_url host to the built-in vendor group name. Unknown hosts
/// return `None` — the caller uses the host itself as the group name.
pub fn vendor_for_host(host: &str) -> Option<&'static str> {
    let host = host.to_ascii_lowercase();
    let is_domain = |domain: &str| {
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    };
    if is_domain("opencode.ai") {
        Some("opencode")
    } else if is_domain("kimi.com") || host.contains("moonshot") {
        Some("kimi")
    } else if is_domain("z.ai") || host.contains("bigmodel") {
        Some("zhipu")
    } else if host.contains("deepseek") {
        Some("deepseek")
    } else if is_domain("openai.com") {
        Some("openai")
    } else if is_domain("anthropic.com") {
        Some("anthropic")
    } else {
        None
    }
}

/// `"main"` / `"main-2"` / … — first non-colliding key with the given base.
fn unique_profile_key(profiles: &HashMap<String, ModelEndpoint>, base: &str) -> String {
    let mut candidate = base.to_string();
    let mut n = 2;
    while profiles.contains_key(&candidate) {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    candidate
}

/// Token budgets for main agent and subagents (units of 1000 tokens; 0 = unlimited).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TokenBudget {
    #[serde(default)]
    pub main_k: usize,
    #[serde(default)]
    pub subagent_default_k: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_context_window() {
        assert_eq!(ModelsConfig::default().context_window, 200_000);
    }

    #[test]
    fn test_model_tier_serde_lowercase() {
        let json = r#"{"name":"x","tier":"light"}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        assert_eq!(ep.tier, Some(ModelTier::Light));

        let json = r#"{"name":"x","tier":"heavy"}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        assert_eq!(ep.tier, Some(ModelTier::Heavy));

        // Absent tier → None (manual-switch-only profile).
        let json = r#"{"name":"x"}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        assert!(ep.tier.is_none());
    }

    #[test]
    fn test_routing_config_defaults() {
        let cfg = ModelRoutingConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.llm_fallback);
        assert!((cfg.boundary_low - 0.3).abs() < 1e-9);
        assert!((cfg.boundary_high - 0.7).abs() < 1e-9);
    }

    #[test]
    fn test_pricing_serde_and_call_cost() {
        // Anthropic-style: explicit cache discounts.
        let json = r#"{"name":"claude","pricing":{"input":3.0,"cache_read":0.3,"cache_write":3.75,"output":15.0}}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        let p = ep.pricing.unwrap();
        let cost = p.call_cost(5_000, 100_000, 2_000, 500);
        let expected =
            5_000.0 * 3.0 / 1e6 + 100_000.0 * 0.3 / 1e6 + 2_000.0 * 3.75 / 1e6 + 500.0 * 15.0 / 1e6;
        assert!((cost - expected).abs() < 1e-9);

        // OpenAI-style: cache_write absent → falls back to input price;
        // cache_read absent → falls back to input (no discount modeled).
        let json = r#"{"name":"gpt","pricing":{"input":2.5,"cache_read":1.25,"output":10.0}}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        let p = ep.pricing.unwrap();
        assert!((p.cache_write_price() - 2.5).abs() < 1e-9);
        assert!((p.cache_read_price() - 1.25).abs() < 1e-9);

        // Absent pricing block → None (UI skips cost math).
        let ep: ModelEndpoint = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert!(ep.pricing.is_none());
    }

    #[test]
    fn test_routing_config_absent_in_legacy_config() {
        // Old config without a `routing` block deserializes to defaults.
        let json = r#"{"main":{"name":"deepseek-v4-pro"}}"#;
        let cfg: ModelsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.routing.enabled);
    }

    #[test]
    fn test_endpoint_for_tier_prefers_profile_with_matching_tier() {
        let mut cfg = ModelsConfig::default();
        cfg.profiles.insert(
            "scout".to_string(),
            ModelEndpoint {
                name: "deepseek-chat".to_string(),
                tier: Some(ModelTier::Light),
                ..Default::default()
            },
        );
        cfg.profiles.insert(
            "vanguard".to_string(),
            ModelEndpoint {
                name: "claude-sonnet-4-5".to_string(),
                tier: Some(ModelTier::Heavy),
                ..Default::default()
            },
        );

        assert_eq!(
            cfg.endpoint_for_tier(ModelTier::Light).name,
            "deepseek-chat"
        );
        assert_eq!(
            cfg.endpoint_for_tier(ModelTier::Heavy).name,
            "claude-sonnet-4-5"
        );
        assert!(cfg.has_tier(ModelTier::Light));
        assert!(cfg.has_tier(ModelTier::Heavy));
        assert!(!cfg.has_tier(ModelTier::Medium));
    }

    #[test]
    fn test_endpoint_for_tier_light_falls_back_to_small_then_main() {
        // No profiles, but `small` is configured → Light uses small.
        let cfg = ModelsConfig {
            small: Some(ModelEndpoint {
                name: "deepseek-chat".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            cfg.endpoint_for_tier(ModelTier::Light).name,
            "deepseek-chat"
        );

        // No profiles, no small → Light falls back to main.
        let cfg2 = ModelsConfig::default();
        assert_eq!(
            cfg2.endpoint_for_tier(ModelTier::Light).name,
            "deepseek-v4-pro"
        );
    }

    #[test]
    fn test_endpoint_for_tier_light_small_inherits_from_main() {
        // Legacy small with `None` fields inherits them from main (the
        // documented slot contract), instead of replacing main wholesale.
        let mut cfg = ModelsConfig::default();
        cfg.main.base_url = Some("https://relay.example".to_string());
        cfg.main.api_key = Some("main-key".to_string());
        cfg.small = Some(ModelEndpoint {
            name: "haiku".to_string(),
            ..Default::default()
        });
        let light = cfg.endpoint_for_tier(ModelTier::Light);
        assert_eq!(light.name, "haiku");
        assert_eq!(light.base_url.as_deref(), Some("https://relay.example"));
        assert_eq!(light.api_key.as_deref(), Some("main-key"));
    }

    #[test]
    fn test_migrate_synthesizes_main_profile_from_legacy() {
        let mut cfg = ModelsConfig::default();
        cfg.main.name = "glm-5.3".to_string();
        assert!(cfg.profiles.is_empty());
        cfg.migrate_legacy(true);
        assert_eq!(cfg.active_profile.as_deref(), Some("main"));
        assert_eq!(cfg.profiles["main"].name, "glm-5.3");
        // Runtime cache resynced from the active profile.
        assert_eq!(cfg.main.name, "glm-5.3");
    }

    #[test]
    fn test_migrate_reuses_profile_matching_main_by_name() {
        // Old format where a profile already carries main's model: activate
        // it instead of synthesizing a duplicate "main" profile.
        let mut cfg = ModelsConfig::default();
        cfg.main.name = "glm-5.3".to_string();
        cfg.profiles.insert(
            "glm".to_string(),
            ModelEndpoint {
                name: "glm-5.3".to_string(),
                ..Default::default()
            },
        );
        cfg.migrate_legacy(true);
        assert_eq!(cfg.active_profile.as_deref(), Some("glm"));
        assert!(!cfg.profiles.contains_key("main"));
    }

    #[test]
    fn test_migrate_small_becomes_light_profile_with_inheritance() {
        let mut cfg = ModelsConfig::default();
        cfg.main.name = "glm-5.3".to_string();
        cfg.main.base_url = Some("https://relay.example".to_string());
        cfg.small = Some(ModelEndpoint {
            name: "haiku".to_string(),
            ..Default::default()
        });
        cfg.migrate_legacy(true);
        let small = &cfg.profiles["small"];
        assert_eq!(small.tier, Some(ModelTier::Light));
        assert_eq!(small.base_url.as_deref(), Some("https://relay.example"));
        assert!(cfg.small.is_none(), "legacy slot consumed");
        assert!(cfg.has_tier(ModelTier::Light));
    }

    #[test]
    fn test_migrate_small_shadowed_by_light_profile_is_dropped() {
        let mut cfg = ModelsConfig::default();
        cfg.profiles.insert(
            "scout".to_string(),
            ModelEndpoint {
                name: "haiku".to_string(),
                tier: Some(ModelTier::Light),
                ..Default::default()
            },
        );
        cfg.small = Some(ModelEndpoint {
            name: "other".to_string(),
            ..Default::default()
        });
        cfg.migrate_legacy(true);
        assert!(!cfg.profiles.contains_key("small"));
        assert_eq!(cfg.profiles.len(), 2); // scout + synthesized main
    }

    #[test]
    fn test_migrate_planner_becomes_role_ref() {
        let mut cfg = ModelsConfig::default();
        cfg.main.name = "glm-5.3".to_string();
        cfg.planner = Some(ModelEndpoint {
            name: "planner-x".to_string(),
            ..Default::default()
        });
        cfg.migrate_legacy(true);
        assert_eq!(cfg.roles.planner.as_deref(), Some("planner"));
        assert_eq!(cfg.profiles["planner"].name, "planner-x");
        assert!(cfg.planner.is_none(), "legacy slot consumed");
    }

    #[test]
    fn test_migrate_new_format_without_active_activates_first_profile() {
        // New-format file (no legacy keys) missing a valid active pointer:
        // profiles are the only truth — deterministically pick the first key.
        let mut cfg = ModelsConfig::default();
        cfg.profiles.insert(
            "b".to_string(),
            ModelEndpoint {
                name: "beta".to_string(),
                ..Default::default()
            },
        );
        cfg.profiles.insert(
            "a".to_string(),
            ModelEndpoint {
                name: "alpha".to_string(),
                ..Default::default()
            },
        );
        cfg.migrate_legacy(false);
        assert_eq!(cfg.active_profile.as_deref(), Some("a"));
        assert_eq!(cfg.main.name, "alpha", "cache resynced from active");
    }

    #[test]
    fn test_migrate_is_idempotent() {
        let mut cfg = ModelsConfig::default();
        cfg.main.name = "glm-5.3".to_string();
        cfg.main.base_url = Some("https://relay.example".to_string());
        cfg.small = Some(ModelEndpoint {
            name: "haiku".to_string(),
            ..Default::default()
        });
        cfg.migrate_legacy(true);
        let after_first = cfg.clone();
        cfg.migrate_legacy(false); // second pass sees no legacy fields
        assert_eq!(
            serde_json::to_string(&after_first).unwrap(),
            serde_json::to_string(&cfg).unwrap()
        );
        // And the active resolution is stable.
        assert_eq!(cfg.active_profile, after_first.active_profile);
    }

    #[test]
    fn test_tier_profile_key_is_deterministic() {
        let mut cfg = ModelsConfig::default();
        for key in ["b", "a"] {
            cfg.profiles.insert(
                key.to_string(),
                ModelEndpoint {
                    name: format!("{key}-model"),
                    tier: Some(ModelTier::Light),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            cfg.tier_profile_key(ModelTier::Light).map(String::as_str),
            Some("a")
        );
    }

    #[test]
    fn test_endpoint_for_tier_medium_heavy_fall_back_to_main() {
        let cfg = ModelsConfig::default();
        assert_eq!(
            cfg.endpoint_for_tier(ModelTier::Medium).name,
            "deepseek-v4-pro"
        );
        assert_eq!(
            cfg.endpoint_for_tier(ModelTier::Heavy).name,
            "deepseek-v4-pro"
        );
    }

    #[test]
    fn test_context_window_deserialize_default() {
        let json = r#"{"main":{"name":"test"}}"#;
        let cfg: ModelsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.context_window, 200_000);
    }

    #[test]
    fn test_known_context_window_matches_common_models() {
        assert_eq!(known_context_window("deepseek-v4-pro"), Some(1_024_000));
        assert_eq!(known_context_window("deepseek-chat"), Some(1_024_000));
        assert_eq!(known_context_window("v3"), Some(1_024_000));
        // OpenAI.
        assert_eq!(known_context_window("gpt-4o"), Some(128_000));
        assert_eq!(known_context_window("gpt-4"), Some(8_000));
        // Unknown -> None (caller falls back to config).
        assert_eq!(known_context_window("my-custom-llm"), None);
    }

    #[test]
    fn test_resolve_context_window_priority() {
        // 1. Explicit endpoint override wins.
        let ep = ModelEndpoint {
            name: "deepseek-v4-pro".to_string(),
            context_window: Some(150_000),
            ..Default::default()
        };
        assert_eq!(resolve_context_window(&ep, 200_000), 150_000);
        // 2. Known model lookup when no override (deepseek-v4-pro -> 1M, ignores fallback).
        let ep = ModelEndpoint {
            name: "deepseek-v4-pro".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_context_window(&ep, 999_999), 1_024_000);
        // 3. Unknown model falls back to global.
        let ep = ModelEndpoint {
            name: "my-custom-llm".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_context_window(&ep, 200_000), 200_000);
        // DeepSeek: known lookup returns 1M even when global default is 200k.
        let ep = ModelEndpoint {
            name: "deepseek-chat".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_context_window(&ep, 200_000), 1_024_000);
    }

    #[test]
    fn test_model_endpoint_context_window_deserialize() {
        let json = r#"{"name":"deepseek-v4-pro","context_window":150000}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        assert_eq!(ep.context_window, Some(150_000));
    }

    #[test]
    fn test_display_name_optional_and_defaults_to_name() {
        let json = r#"{"name":"deepseek-chat","display_name":"DeepSeek Chat"}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        assert_eq!(ep.display_name.as_deref(), Some("DeepSeek Chat"));

        // Absent display_name still deserializes fine.
        let json = r#"{"name":"plain"}"#;
        let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
        assert!(ep.display_name.is_none());
    }

    #[test]
    fn test_profiles_default_empty_for_legacy_config() {
        // Old config with only main — no profiles/active_profile keys.
        let json = r#"{"main":{"name":"deepseek-v4-pro"}}"#;
        let cfg: ModelsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.profiles.is_empty());
        assert!(cfg.active_profile.is_none());
    }

    #[test]
    fn test_switch_to_profile_replaces_main_and_records_active() {
        use crate::config::Settings;
        let mut settings = Settings::default();
        settings.models.profiles.insert(
            "smart".to_string(),
            ModelEndpoint {
                name: "claude-sonnet-4-5".to_string(),
                base_url: Some("https://api.anthropic.com".to_string()),
                provider: Some("anthropic".to_string()),
                display_name: Some("Claude Sonnet".to_string()),
                ..Default::default()
            },
        );

        // Before switch, main is the default deepseek model.
        assert_eq!(settings.models.main.name, "deepseek-v4-pro");
        assert!(settings.models.active_profile.is_none());

        settings.switch_to_profile("smart").unwrap();

        // main now mirrors the profile endpoint entirely.
        assert_eq!(settings.models.main.name, "claude-sonnet-4-5");
        assert_eq!(
            settings.models.main.base_url.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(settings.models.main.provider.as_deref(), Some("anthropic"));
        assert_eq!(settings.models.active_profile.as_deref(), Some("smart"));
    }

    #[test]
    fn test_switch_to_unknown_profile_lists_available() {
        use crate::config::Settings;
        let mut settings = Settings::default();
        settings.models.profiles.insert(
            "fast".to_string(),
            ModelEndpoint {
                name: "deepseek-chat".to_string(),
                ..Default::default()
            },
        );

        let err = settings.switch_to_profile("nope").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("unknown model profile 'nope'"), "{msg}");
        assert!(msg.contains("fast"), "available list should mention 'fast'");
    }

    #[test]
    fn test_profiles_null_entries_are_skipped_on_deserialize() {
        // Files written by intermediate builds of the profiles change stored
        // role bindings as null profile entries; they must not fail the load.
        let json = r#"{
            "profiles": {
                "glm": {"name": "glm-5.3"},
                "planner": null
            },
            "active_profile": "glm"
        }"#;
        let cfg: ModelsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles["glm"].name, "glm-5.3");
    }

    #[test]
    fn test_migrate_recovers_active_profile_dropped_as_null() {
        // active_profile pointing at a null (dropped) entry resolves back to
        // a real profile via the new-format branch of migrate_legacy.
        let json = r#"{
            "profiles": {"glm": {"name": "glm-5.3"}, "planner": null},
            "active_profile": "planner"
        }"#;
        let mut cfg: ModelsConfig = serde_json::from_str(json).unwrap();
        cfg.migrate_legacy(false);
        assert_eq!(cfg.active_profile.as_deref(), Some("glm"));
        assert_eq!(cfg.main.name, "glm-5.3");
    }
}
