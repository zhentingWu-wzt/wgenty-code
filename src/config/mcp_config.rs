//! MCP Server Configuration

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// MCP Server configuration
///
/// `name` and `command` are required identity fields; every other field is
/// optional on disk so hand-written entries may omit them. Entries that fail
/// schema validation are skipped leniently at the list level (see
/// [`deserialize_lenient_mcp_servers`]) instead of failing the whole
/// settings.json parse.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConfig {
    /// Server name
    pub name: String,
    /// 专为 filesystem 使用的受限路径
    #[serde(default)]
    pub filesystem_path: Option<std::path::PathBuf>,
    /// Command to run the server
    pub command: String,
    /// Arguments for the command
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Working directory
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Server status
    #[serde(default)]
    pub status: McpServerStatus,
    /// Capabilities
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Auto start on launch
    #[serde(default)]
    pub auto_start: bool,
}

/// Deserialize a list of MCP server configs leniently: entries that fail
/// schema validation (e.g. a remote `"type": "http"` + `url` entry without a
/// `command`) are skipped with a warning instead of failing the entire
/// settings.json parse — a single bad entry must never brick startup.
pub fn deserialize_lenient_mcp_servers<'de, D>(
    deserializer: D,
) -> Result<Vec<McpConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Vec<serde_json::Value> = serde::Deserialize::deserialize(deserializer)?;
    let mut servers = Vec::with_capacity(raw.len());
    for (index, entry) in raw.into_iter().enumerate() {
        let label = entry
            .get("name")
            .and_then(|name| name.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("#{}", index));
        match serde_json::from_value::<McpConfig>(entry) {
            Ok(config) => servers.push(config),
            Err(error) => {
                tracing::warn!(
                    server = %label,
                    error = %error,
                    "skipping invalid MCP server entry in settings.json"
                );
            }
        }
    }
    Ok(servers)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum McpServerStatus {
    Running,
    Stopped,
    Error,
    Unknown,
    Starting,
}

impl Default for McpServerStatus {
    fn default() -> Self {
        McpServerStatus::Unknown
    }
}

impl<'de> serde::Deserialize<'de> for McpServerStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;
        struct StatusVisitor;
        impl<'de> de::Visitor<'de> for StatusVisitor {
            type Value = McpServerStatus;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a valid server status string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v.to_lowercase().as_str() {
                    "running" => Ok(McpServerStatus::Running),
                    "stopped" => Ok(McpServerStatus::Stopped),
                    "error" => Ok(McpServerStatus::Error),
                    "unknown" => Ok(McpServerStatus::Unknown),
                    "starting" => Ok(McpServerStatus::Starting),
                    _ => Err(de::Error::unknown_variant(
                        v,
                        &["running", "stopped", "error", "unknown", "starting"],
                    )),
                }
            }
        }
        deserializer.deserialize_str(StatusVisitor)
    }
}

impl std::fmt::Display for McpServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpServerStatus::Running => write!(f, "running"),
            McpServerStatus::Stopped => write!(f, "stopped"),
            McpServerStatus::Error => write!(f, "error"),
            McpServerStatus::Unknown => write!(f, "unknown"),
            McpServerStatus::Starting => write!(f, "starting"),
        }
    }
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: std::collections::HashMap::new(),
            cwd: None,
            status: McpServerStatus::Unknown,
            capabilities: Vec::new(),
            auto_start: true,
            filesystem_path: None,
        }
    }
}

impl McpConfig {
    /// Create a new MCP server configuration
    pub fn new(name: &str, command: &str) -> Self {
        Self {
            name: name.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            env: std::collections::HashMap::new(),
            cwd: None,
            status: McpServerStatus::Unknown,
            capabilities: Vec::new(),
            auto_start: true,
            filesystem_path: None,
        }
    }

    /// Default configuration for the third-party local CodeGraph MCP server.
    ///
    /// `NODE_OPTIONS=--max-old-space-size=8192` is injected because CodeGraph
    /// is a Node.js process and the default V8 heap (~4 GB) is easily
    /// exhausted when indexing large projects, causing an OOM crash that
    /// manifests as "MCP connection lost".
    pub fn codegraph() -> Self {
        Self::new("codegraph", "codegraph")
            .with_arg("serve")
            .with_arg("--mcp")
            .with_env("NODE_OPTIONS", "--max-old-space-size=8192")
    }

    /// CodeGraph configuration bound to an explicit project root.
    ///
    /// CodeGraph resolves which `.codegraph/` index to serve from its working
    /// directory when `--path` is absent. That is fragile in two ways: a
    /// caller-launched process may inherit an unrelated CWD (e.g. a shared
    /// daemon serving multiple projects), and editors may pass an unexpanded
    /// placeholder like `${workspaceFolder}` that silently falls back to the
    /// nearest index. This constructor pins both anchors:
    ///
    /// - `cwd` is set to `root` so index discovery and relative paths resolve
    ///   against the intended project even without `--path` support;
    /// - `--path <root>` is passed explicitly so project ownership does not
    ///   depend on process CWD at all.
    pub fn codegraph_for_project(root: &std::path::Path) -> Self {
        let mut config = Self::codegraph();
        config.cwd = Some(root.to_path_buf());
        config.args.push("--path".to_string());
        config.args.push(root.to_string_lossy().to_string());
        config
    }

    /// Add an argument
    pub fn with_arg(mut self, arg: &str) -> Self {
        self.args.push(arg.to_string());
        self
    }

    /// Add an environment variable
    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.env.insert(key.to_string(), value.to_string());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only wrapper exercising the lenient list deserializer the same
    /// way `IntegrationsConfig.mcp_servers` wires it up.
    #[derive(Deserialize)]
    struct LenientList(#[serde(deserialize_with = "deserialize_lenient_mcp_servers")] Vec<McpConfig>);

    fn lenient(value: serde_json::Value) -> Vec<McpConfig> {
        serde_json::from_value::<LenientList>(value)
            .expect("lenient list must never fail the whole parse")
            .0
    }

    #[test]
    fn lenient_parse_skips_entry_without_command() {
        // Regression shape: remote MCP entries written in the
        // `"type": "http"` + `url` style carry no `command`.
        let value = serde_json::json!([
            {
                "name": "atlassian",
                "type": "http",
                "url": "https://mcp.atlassian.com/v1/mcp/authv2"
            },
            {
                "name": "codegraph",
                "command": "codegraph",
                "args": ["serve", "--mcp"]
            }
        ]);
        let servers = lenient(value);
        assert_eq!(servers.len(), 1, "bad entry must be skipped, good one kept");
        assert_eq!(servers[0].name, "codegraph");
        assert_eq!(servers[0].args, vec!["serve".to_string(), "--mcp".to_string()]);
    }

    #[test]
    fn lenient_parse_skips_non_object_entry() {
        let value = serde_json::json!(["not-a-server", { "name": "ok", "command": "cmd" }]);
        let servers = lenient(value);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "ok");
    }

    #[test]
    fn minimal_entry_parses_with_defaults() {
        let value = serde_json::json!([{ "name": "minimal", "command": "srv" }]);
        let servers = lenient(value);
        assert_eq!(servers.len(), 1);
        let server = &servers[0];
        assert_eq!(server.name, "minimal");
        assert_eq!(server.command, "srv");
        assert!(server.args.is_empty());
        assert!(server.env.is_empty());
        assert!(server.cwd.is_none());
        assert_eq!(server.status, McpServerStatus::Unknown);
        assert!(server.capabilities.is_empty());
        assert!(!server.auto_start);
        assert_eq!(server.filesystem_path, None);
    }

    #[test]
    fn codegraph_for_project_pins_cwd_and_path() {
        let root = std::path::Path::new("/tmp/demo-project");
        let config = McpConfig::codegraph_for_project(root);

        assert_eq!(config.name, "codegraph");
        assert_eq!(config.cwd.as_deref(), Some(root));
        assert_eq!(
            config.args,
            vec![
                "serve".to_string(),
                "--mcp".to_string(),
                "--path".to_string(),
                "/tmp/demo-project".to_string()
            ]
        );
        // Heap guard for the Node.js indexer must survive the fork off
        // `McpConfig::codegraph()`.
        assert_eq!(
            config.env.get("NODE_OPTIONS"),
            Some(&"--max-old-space-size=8192".to_string())
        );
    }
}
