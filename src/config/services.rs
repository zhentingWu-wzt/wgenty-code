use super::defaults::{default_max_transcript_age_days, default_transcript_db_path};
use super::guardian::GuardianSettings;
use super::mcp_config::McpConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginsConfig {
    pub enabled: bool,
    pub dir: PathBuf,
    pub auto_update: bool,
    #[serde(default)]
    pub enabled_map: std::collections::HashMap<String, bool>,
    #[serde(default)]
    pub marketplaces: Option<serde_json::Value>,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let config_dir = home.join(".wgenty-code");
        Self {
            enabled: true,
            dir: config_dir.join("plugins"),
            auto_update: true,
            enabled_map: std::collections::HashMap::new(),
            marketplaces: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptConfig {
    #[serde(default = "default_transcript_db_path")]
    pub db_path: String,
    #[serde(default = "default_max_transcript_age_days")]
    pub max_age_days: u32,
}

impl Default for TranscriptConfig {
    fn default() -> Self {
        Self {
            db_path: default_transcript_db_path(),
            max_age_days: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub working_dir: PathBuf,
    pub memory: MemorySettings,
    #[serde(default)]
    pub transcript: TranscriptConfig,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            working_dir: PathBuf::from("."),
            memory: MemorySettings {
                enabled: true, // ← 这里可以改成 false 关闭总开关
                consolidation_interval: 24,
                max_memories: default_max_memories(),
                importance_threshold: default_importance_threshold(),
                age_threshold_hours: default_age_threshold_hours(),
                enable_auto_consolidation: default_enable_auto_consolidation(),
                recall_top_n: default_recall_top_n(),
                recall_min_effective_importance: default_recall_min_effective_importance(),
                write_importance_threshold: default_write_importance_threshold(),
                max_extract_per_compaction: default_max_extract_per_compaction(),
                exploration_epsilon: default_exploration_epsilon(),
                staleness_check: default_staleness_check(),
                staleness_penalty: default_staleness_penalty(),
            },
            transcript: TranscriptConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IntegrationsConfig {
    #[serde(
        default,
        deserialize_with = "super::mcp_config::deserialize_lenient_mcp_servers"
    )]
    pub mcp_servers: Vec<McpConfig>,
    #[serde(default)]
    pub hooks: Option<serde_json::Value>,
    #[serde(default)]
    pub voice: VoiceSettings,
    #[serde(default)]
    pub guardian: GuardianSettings,
    #[serde(default)]
    pub codegraph: CodegraphSettings,
    #[serde(default)]
    pub sandbox: super::SandboxSettings,
    #[serde(default)]
    pub rtk: RtkSettings,
    #[serde(default)]
    pub connectors: ConnectorsConfig,
}

/// Native RTK integration settings. Disabled by default: when `enabled` is
/// `false` (or the whole `rtk` key is absent), Wgenty Code performs no RTK
/// planning, filtering, storage, or process launch.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RtkSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub recall: RtkRecallSettings,
}

/// Original-output storage controls for native RTK filtering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtkRecallSettings {
    #[serde(default = "default_rtk_recall_enabled")]
    pub enabled: bool,
    #[serde(default = "default_rtk_recall_max_entries")]
    pub max_entries: usize,
    #[serde(default = "default_rtk_recall_retention_days")]
    pub retention_days: i64,
}

fn default_rtk_recall_enabled() -> bool {
    true
}

fn default_rtk_recall_max_entries() -> usize {
    200
}

fn default_rtk_recall_retention_days() -> i64 {
    30
}

impl Default for RtkRecallSettings {
    fn default() -> Self {
        Self {
            enabled: default_rtk_recall_enabled(),
            max_entries: default_rtk_recall_max_entries(),
            retention_days: default_rtk_recall_retention_days(),
        }
    }
}

/// IM connector framework configuration: one entry per platform under
/// `integrations.connectors`. Opt-in — every platform defaults to disabled.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ConnectorsConfig {
    #[serde(default)]
    pub feishu: FeishuConnectorConfig,
}

/// Feishu long-connection connector settings.
///
/// `app_id_ref`/`app_secret_ref` are credential *references* (`env:NAME`,
/// `file:<path>`), never the secret itself, so `settings.json` stays safe to
/// share. `permission_mode: None` is equivalent to `Propose` at runtime.
/// `admin_users` is the open_id allowlist allowed to run `/mode`; it defaults
/// to empty (fail-closed: nobody can switch the permission mode) and is
/// independent of `allow_users`, which only governs who may chat.
/// `Default` keeps every platform disabled with `permission_mode: None` and an
/// empty `admin_users`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FeishuConnectorConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub app_id_ref: Option<String>,
    #[serde(default)]
    pub app_secret_ref: Option<String>,
    #[serde(default)]
    pub allow_users: Vec<String>,
    #[serde(default)]
    pub allow_chats: Vec<String>,
    /// 管理员 open_id 白名单：只有这些发送者可以执行 `/mode`（查看/切换权限
    /// 模式）。缺省空数组 = 无人可切（fail-closed）。与 `allow_users` 相互
    /// 独立：`allow_users` 只决定谁可以对话，不会自动授予管理员权限。
    /// 精确匹配（区分大小写），`*` 在这里不作通配符。
    #[serde(default)]
    pub admin_users: Vec<String>,
    #[serde(default)]
    pub display_names: std::collections::HashMap<String, String>,
    /// `None` → `Propose` at runtime (never `Normal`: connector input is
    /// untrusted chat text).
    #[serde(default)]
    pub permission_mode: Option<crate::config::agent::RootPermissionMode>,
    #[serde(default)]
    pub api_base: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodegraphSettings {
    #[serde(default)]
    pub dismissed_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySettings {
    pub enabled: bool,
    pub consolidation_interval: u64,
    #[serde(default = "default_max_memories")]
    pub max_memories: usize,
    #[serde(default = "default_importance_threshold")]
    pub importance_threshold: f32,
    #[serde(default = "default_age_threshold_hours")]
    pub age_threshold_hours: u64,
    #[serde(default = "default_enable_auto_consolidation")]
    pub enable_auto_consolidation: bool,
    #[serde(default = "default_recall_top_n")]
    pub recall_top_n: usize,
    /// Minimum **effective importance** floor for recall injection. Memories
    /// whose effective importance falls below this are not injected into the
    /// `<memory-context>` block.
    ///
    /// Serde alias keeps the legacy `recall_similarity_threshold` name working
    /// for existing config files — the field was renamed because it filters by
    /// effective importance (decay × hit-rate × staleness), not by Jaccard
    /// text similarity as the old name implied.
    #[serde(
        default = "default_recall_min_effective_importance",
        alias = "recall_similarity_threshold"
    )]
    pub recall_min_effective_importance: f32,
    #[serde(default = "default_write_importance_threshold")]
    pub write_importance_threshold: f32,
    #[serde(default = "default_max_extract_per_compaction")]
    pub max_extract_per_compaction: usize,
    #[serde(default = "default_exploration_epsilon")]
    pub exploration_epsilon: f32,
    #[serde(default = "default_staleness_check")]
    pub staleness_check: bool,
    #[serde(default = "default_staleness_penalty")]
    pub staleness_penalty: f32,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            consolidation_interval: 24,
            max_memories: default_max_memories(),
            importance_threshold: default_importance_threshold(),
            age_threshold_hours: default_age_threshold_hours(),
            enable_auto_consolidation: default_enable_auto_consolidation(),
            recall_top_n: default_recall_top_n(),
            recall_min_effective_importance: default_recall_min_effective_importance(),
            write_importance_threshold: default_write_importance_threshold(),
            max_extract_per_compaction: default_max_extract_per_compaction(),
            exploration_epsilon: default_exploration_epsilon(),
            staleness_check: default_staleness_check(),
            staleness_penalty: default_staleness_penalty(),
        }
    }
}

fn default_max_memories() -> usize {
    200
}
fn default_importance_threshold() -> f32 {
    0.6
}
fn default_age_threshold_hours() -> u64 {
    48
}
fn default_enable_auto_consolidation() -> bool {
    true
}
fn default_recall_top_n() -> usize {
    3
}
fn default_recall_min_effective_importance() -> f32 {
    0.3
}
fn default_write_importance_threshold() -> f32 {
    0.6
}
fn default_max_extract_per_compaction() -> usize {
    3
}
fn default_exploration_epsilon() -> f32 {
    0.0
}
fn default_staleness_check() -> bool {
    true
}
fn default_staleness_penalty() -> f32 {
    0.5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceSettings {
    pub enabled: bool,
    pub push_to_talk: bool,
    pub silence_threshold: f32,
    pub sample_rate: u32,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            push_to_talk: false,
            silence_threshold: 0.01,
            sample_rate: 16000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_settings_serde_defaults_exploration_and_staleness() {
        // Legacy configs omit the new keys AND still carry the removed
        // `path` field; serde ignores unknown keys, so defaults must apply.
        let json = r#"{
            "enabled": true,
            "path": "/tmp/memory.json",
            "consolidation_interval": 24
        }"#;
        let settings: MemorySettings = serde_json::from_str(json).unwrap();
        assert!((settings.exploration_epsilon - 0.0).abs() < f32::EPSILON);
        assert!(settings.staleness_check);
        assert!((settings.staleness_penalty - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn memory_settings_default_values_exploration_and_staleness() {
        let settings = MemorySettings::default();
        assert!((settings.exploration_epsilon - 0.0).abs() < f32::EPSILON);
        assert!(settings.staleness_check);
        assert!((settings.staleness_penalty - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn memory_settings_legacy_recall_similarity_threshold_alias() {
        // Existing config files use the pre-rename key `recall_similarity_threshold`
        // and the removed `path` field; both must keep deserializing.
        let json = r#"{
            "enabled": true,
            "path": "/tmp/memory.json",
            "consolidation_interval": 24,
            "recall_similarity_threshold": 0.45
        }"#;
        let settings: MemorySettings = serde_json::from_str(json).unwrap();
        assert!(
            (settings.recall_min_effective_importance - 0.45).abs() < f32::EPSILON,
            "legacy alias should populate renamed field"
        );
    }

    #[test]
    fn codegraph_settings_default_empty() {
        assert!(CodegraphSettings::default().dismissed_paths.is_empty());
    }

    #[test]
    fn integrations_default_has_codegraph() {
        assert!(IntegrationsConfig::default()
            .codegraph
            .dismissed_paths
            .is_empty());
    }

    #[test]
    fn serde_roundtrip_preserves_paths() {
        let mut cfg = IntegrationsConfig::default();
        cfg.codegraph.dismissed_paths.push(PathBuf::from("/tmp/a"));
        let json = serde_json::to_string(&cfg).unwrap();
        let back: IntegrationsConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.codegraph.dismissed_paths,
            vec![PathBuf::from("/tmp/a")]
        );
    }

    #[test]
    fn serde_old_config_without_codegraph_field() {
        let json = r#"{"mcp_servers":[],"hooks":null}"#;
        let cfg: IntegrationsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.codegraph.dismissed_paths.is_empty());
    }

    #[test]
    fn connectors_config_defaults_are_disabled_and_propose() {
        let settings: crate::config::Settings =
            serde_json::from_value(serde_json::json!({})).unwrap();
        let feishu = &settings.integrations.connectors.feishu;
        assert!(!feishu.enabled);
        assert!(feishu.app_id_ref.is_none());
        assert!(feishu.app_secret_ref.is_none());
        assert!(feishu.allow_users.is_empty());
        assert!(feishu.allow_chats.is_empty());
        assert!(feishu.display_names.is_empty());
        assert!(feishu.permission_mode.is_none()); // None → 运行时按 Propose 落地
        assert!(feishu.api_base.is_none());

        // 显式 JSON 形状
        let parsed: crate::config::services::FeishuConnectorConfig =
            serde_json::from_value(serde_json::json!({
                "enabled": true, "app_id_ref": "env:FEISHU_APP_ID", "app_secret_ref": "file:~/.wgenty-code/secrets/feishu.txt",
                "allow_users": ["ou_alice"], "allow_chats": ["*"], "display_names": {"ou_alice": "Alice"},
                "permission_mode": "propose", "api_base": "https://open.feishu.cn"
            }))
            .unwrap();
        assert!(parsed.enabled);
        assert_eq!(
            parsed.permission_mode,
            Some(crate::config::agent::RootPermissionMode::Propose)
        );
        assert_eq!(parsed.display_names["ou_alice"], "Alice");
        // 未知字段不能导致解析失败
        let tolerant: crate::config::services::FeishuConnectorConfig =
            serde_json::from_value(serde_json::json!({"enabled": false, "future_field": 1}))
                .unwrap();
        assert!(!tolerant.enabled);
    }

    /// `admin_users` 缺省为空（fail-closed：没人能切 `/mode`），且能往返。
    #[test]
    fn admin_users_defaults_to_empty_and_roundtrips() {
        let settings: crate::config::Settings =
            serde_json::from_value(serde_json::json!({})).unwrap();
        let feishu = &settings.integrations.connectors.feishu;
        assert!(!feishu.enabled);
        assert!(
            feishu.admin_users.is_empty(),
            "缺省 admin_users 必须是空数组（fail-closed）"
        );

        let parsed: crate::config::services::FeishuConnectorConfig =
            serde_json::from_value(serde_json::json!({"admin_users": ["ou_admin"]})).unwrap();
        assert_eq!(parsed.admin_users, vec!["ou_admin".to_string()]);
        let back = serde_json::to_value(&parsed).unwrap();
        assert_eq!(back["admin_users"], serde_json::json!(["ou_admin"]));
    }
}
