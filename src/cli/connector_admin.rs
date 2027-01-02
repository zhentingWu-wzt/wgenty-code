//! `wgenty-code connector …` — admin CLI for the IM connectors.
//!
//! Every subcommand is a thin, authenticated HTTP call into the running
//! daemon; the discovery/token resolution mirrors `automation_admin`.

use anyhow::Context;
use clap::Subcommand;
use serde_json::Value;
use std::io::Write;

#[derive(Subcommand, Debug, Clone)]
pub enum ConnectorCommands {
    /// Show connector status.
    Status {
        /// Restrict to one platform (omit for every platform).
        platform: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Enable a connector (hot start).
    Enable { platform: String },
    /// Disable a connector (hot stop).
    Disable { platform: String },
}

/// Locate the running daemon and its bearer token, then run `action`.
///
/// Same discovery chain as `automation_admin::DaemonAdminClient`: discovery
/// file / live probe / `daemon.token`, port defaulting to the daemon default.
pub async fn run(action: &ConnectorCommands) -> anyhow::Result<()> {
    let discovery = crate::utils::discovery::read_discovery_file();
    let discovered = crate::utils::discovery::discover_daemon();
    let token = discovered
        .as_ref()
        .map(|daemon| daemon.token.clone())
        .or_else(|| discovery.as_ref().map(|file| file.token.clone()))
        .or_else(crate::utils::read_daemon_token)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no daemon token found at {}; start `wgenty-code daemon` first",
                crate::utils::daemon_token_path().display()
            )
        })?;
    let port = discovered
        .as_ref()
        .map(|daemon| daemon.port)
        .or_else(|| discovery.as_ref().map(|file| file.port))
        .unwrap_or(crate::daemon::DEFAULT_PORT);
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .context("build connector daemon HTTP client")?;
    let base = format!("http://127.0.0.1:{port}/api/v1");
    let mut out = std::io::stdout().lock();
    execute_with_client(action.clone(), &http, base, &token, &mut out).await
}

/// Test entry point: `base` includes `/api/v1`, `token` is sent as a bearer
/// header on every request.
pub async fn execute_with_client(
    action: ConnectorCommands,
    http: &reqwest::Client,
    base: String,
    token: &str,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let base = base.trim_end_matches('/');
    match action {
        ConnectorCommands::Status { platform, json } => match platform {
            Some(platform) => {
                let value = request(
                    http,
                    token,
                    reqwest::Method::GET,
                    base,
                    &platform_path(&platform),
                    None,
                )
                .await?;
                if json {
                    write_json(out, &value)?;
                } else {
                    writeln!(out, "{}", status_line(&platform, &value))?;
                }
            }
            None => {
                let value =
                    request(http, token, reqwest::Method::GET, base, "/connectors", None).await?;
                if json {
                    write_json(out, &value)?;
                } else {
                    render_status_table(out, &value)?;
                }
            }
        },
        ConnectorCommands::Enable { platform } => {
            toggle(http, token, base, out, &platform, true).await?;
        }
        ConnectorCommands::Disable { platform } => {
            toggle(http, token, base, out, &platform, false).await?;
        }
    }
    Ok(())
}

/// `PUT /connectors/:platform {"enabled": bool}` → `feishu enabled|disabled`.
async fn toggle(
    http: &reqwest::Client,
    token: &str,
    base: &str,
    out: &mut dyn Write,
    platform: &str,
    enabled: bool,
) -> anyhow::Result<()> {
    request(
        http,
        token,
        reqwest::Method::PUT,
        base,
        &platform_path(platform),
        Some(serde_json::json!({"enabled": enabled})),
    )
    .await?;
    writeln!(
        out,
        "{platform} {}",
        if enabled { "enabled" } else { "disabled" }
    )?;
    Ok(())
}

fn platform_path(platform: &str) -> String {
    format!("/connectors/{platform}")
}

/// `feishu connected` / `feishu connecting` / `feishu not enabled`.
///
/// "connecting" covers every enabled-but-not-connected state (including an
/// unresolved credential, which never starts a task).
fn status_line(platform: &str, value: &Value) -> String {
    match (
        value["enabled"].as_bool().unwrap_or(false),
        value["connected"].as_bool().unwrap_or(false),
    ) {
        (false, _) => format!("{platform} not enabled"),
        (true, true) => format!("{platform} connected"),
        (true, false) => format!("{platform} connecting"),
    }
}

fn render_status_table(out: &mut dyn Write, value: &Value) -> anyhow::Result<()> {
    let connectors = value["connectors"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("daemon list response is missing the connectors array"))?;
    writeln!(
        out,
        "{:<12} {:<9} {:<10} {:<10} LAST_EVENT_AT",
        "PLATFORM", "ENABLED", "CONNECTED", "RECONNECTS"
    )?;
    for connector in connectors {
        let platform = connector["platform"].as_str().unwrap_or("-");
        let enabled = connector["enabled"].as_bool().unwrap_or(false);
        let connected = connector["connected"].as_bool().unwrap_or(false);
        // A disabled connector has no last event to report; the status text
        // lives in that column so `connector status` says `not enabled`.
        let last_event = if enabled {
            connector["last_event_at"].as_str().unwrap_or("-")
        } else {
            "not enabled"
        };
        writeln!(
            out,
            "{:<12} {:<9} {:<10} {:<10} {}",
            platform,
            enabled,
            connected,
            connector["reconnects"].as_u64().unwrap_or(0),
            last_event
        )?;
    }
    Ok(())
}

fn write_json(out: &mut dyn Write, value: &Value) -> anyhow::Result<()> {
    serde_json::to_writer_pretty(&mut *out, value).context("serialize connector JSON output")?;
    writeln!(out)?;
    Ok(())
}

async fn request(
    http: &reqwest::Client,
    token: &str,
    method: reqwest::Method,
    base_url: &str,
    path: &str,
    body: Option<Value>,
) -> anyhow::Result<Value> {
    let mut builder = http.request(method.clone(), format!("{base_url}{path}"));
    if !token.is_empty() {
        builder = builder.bearer_auth(token);
    }
    if let Some(body) = body {
        builder = builder.json(&body);
    }
    let response = builder.send().await.with_context(|| {
        format!("daemon request {method} {path} failed; is the daemon running?")
    })?;
    let status = response.status();
    let text = response
        .text()
        .await
        .with_context(|| format!("read daemon response for {method} {path}"))?;
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                value["error"]
                    .as_str()
                    .or_else(|| value["message"].as_str())
                    .map(str::to_string)
            })
            .unwrap_or(text);
        anyhow::bail!("daemon request {method} {path} failed with HTTP {status}: {detail}");
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| {
        format!("daemon request {method} {path} returned a successful non-JSON response: {text}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};
    use clap::Parser;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone, PartialEq)]
    struct RecordedRequest {
        method: String,
        path: String,
        authorization: Option<String>,
        body: Value,
    }

    /// Minimal loopback HTTP mock: replays `responses` in order and records
    /// every request (method, path, Authorization header, JSON body).
    async fn mock_daemon(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        Arc<Mutex<Vec<RecordedRequest>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback mock");
        let address = listener.local_addr().expect("loopback address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let server = tokio::spawn(async move {
            for (status, body) in responses {
                let (stream, _) = listener.accept().await.expect("accept request");
                let (reader, mut writer) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(reader);
                let mut request_line = String::new();
                tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut request_line)
                    .await
                    .expect("request line");
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                        .await
                        .expect("request header");
                    if line == "\r\n" {
                        break;
                    }
                    headers.push(line);
                }
                let content_length = headers
                    .iter()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let mut body_bytes = vec![0; content_length];
                tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body_bytes)
                    .await
                    .expect("request body");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let authorization = headers.iter().find_map(|line| {
                    line.strip_prefix("Authorization:")
                        .or_else(|| line.strip_prefix("authorization:"))
                        .map(|value| value.trim().to_string())
                });
                captured.lock().unwrap().push(RecordedRequest {
                    method,
                    path,
                    authorization,
                    body: serde_json::from_slice(&body_bytes).unwrap_or(Value::Null),
                });
                let reason = if status == 204 { "No Content" } else { "OK" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                tokio::io::AsyncWriteExt::write_all(&mut writer, response.as_bytes())
                    .await
                    .expect("write response");
            }
        });
        (format!("http://{address}/api/v1"), requests, server)
    }

    fn feishu_status(enabled: bool, connected: bool) -> String {
        json!({
            "platform": "feishu",
            "enabled": enabled,
            "connected": connected,
            "last_event_at": null,
            "reconnects": 0,
            "last_error": null,
        })
        .to_string()
    }

    #[test]
    fn parses_connector_subcommands() {
        fn parse(args: &[&str]) -> ConnectorCommands {
            let cli = Cli::try_parse_from(args).expect("connector subcommand must parse");
            let Some(Commands::Connector { action }) = cli.command else {
                panic!("expected the Connector command");
            };
            *action
        }

        let status = parse(&["wgenty-code", "connector", "status"]);
        assert!(matches!(
            status,
            ConnectorCommands::Status {
                platform: None,
                json: false
            }
        ));

        let status = parse(&["wgenty-code", "connector", "status", "feishu", "--json"]);
        assert!(matches!(
            status,
            ConnectorCommands::Status {
                platform: Some(platform),
                json: true
            } if platform == "feishu"
        ));

        let enable = parse(&["wgenty-code", "connector", "enable", "feishu"]);
        assert!(matches!(
            enable,
            ConnectorCommands::Enable { platform } if platform == "feishu"
        ));

        let disable = parse(&["wgenty-code", "connector", "disable", "feishu"]);
        assert!(matches!(
            disable,
            ConnectorCommands::Disable { platform } if platform == "feishu"
        ));

        // enable/disable must name a platform.
        assert!(Cli::try_parse_from(["wgenty-code", "connector", "enable"]).is_err());
        assert!(Cli::try_parse_from(["wgenty-code", "connector", "disable"]).is_err());
    }

    #[tokio::test]
    async fn status_renders_a_table_and_sends_the_bearer_token() {
        let list = json!({"connectors": [
            json!({"platform": "feishu", "enabled": false, "connected": false,
                   "last_event_at": null, "reconnects": 0, "last_error": null}),
        ]})
        .to_string();
        let (base, requests, server) = mock_daemon(vec![(200, list)]).await;
        let client = reqwest::Client::new();
        let mut out = Vec::new();
        execute_with_client(
            ConnectorCommands::Status {
                platform: None,
                json: false,
            },
            &client,
            base.clone(),
            "test-token",
            &mut out,
        )
        .await
        .expect("status table");

        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("PLATFORM"), "table header missing: {text}");
        assert!(text.contains("feishu"), "platform row missing: {text}");
        assert!(
            text.contains("not enabled"),
            "disabled connector must read `not enabled`: {text}"
        );

        let recorded = requests.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "GET");
        assert_eq!(recorded[0].path, "/api/v1/connectors");
        assert_eq!(
            recorded[0].authorization.as_deref(),
            Some("Bearer test-token"),
            "every request must carry the bearer token"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn status_for_one_platform_reports_connected_connecting_and_not_enabled() {
        for (enabled, connected, expected) in [
            (true, true, "feishu connected"),
            (true, false, "feishu connecting"),
            (false, false, "feishu not enabled"),
        ] {
            let (base, _requests, server) =
                mock_daemon(vec![(200, feishu_status(enabled, connected))]).await;
            let mut out = Vec::new();
            execute_with_client(
                ConnectorCommands::Status {
                    platform: Some("feishu".into()),
                    json: false,
                },
                &reqwest::Client::new(),
                base,
                "test-token",
                &mut out,
            )
            .await
            .expect("status line");
            assert_eq!(String::from_utf8(out).unwrap().trim(), expected);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn status_json_prints_the_raw_daemon_response() {
        let (base, requests, server) = mock_daemon(vec![(200, feishu_status(true, true))]).await;
        let mut out = Vec::new();
        execute_with_client(
            ConnectorCommands::Status {
                platform: Some("feishu".into()),
                json: true,
            },
            &reqwest::Client::new(),
            base,
            "test-token",
            &mut out,
        )
        .await
        .expect("status json");
        let value: Value = serde_json::from_slice(&out).expect("valid JSON output");
        assert_eq!(value["platform"], "feishu");
        assert_eq!(value["connected"], true);
        assert_eq!(
            requests.lock().unwrap()[0].path,
            "/api/v1/connectors/feishu"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn enable_and_disable_put_the_flag_and_report_the_new_state() {
        for (command, flag, expected) in [
            (
                ConnectorCommands::Enable {
                    platform: "feishu".into(),
                },
                true,
                "feishu enabled",
            ),
            (
                ConnectorCommands::Disable {
                    platform: "feishu".into(),
                },
                false,
                "feishu disabled",
            ),
        ] {
            let (base, requests, server) =
                mock_daemon(vec![(200, feishu_status(flag, false))]).await;
            let mut out = Vec::new();
            execute_with_client(
                command,
                &reqwest::Client::new(),
                base,
                "test-token",
                &mut out,
            )
            .await
            .expect("toggle");
            assert_eq!(String::from_utf8(out).unwrap().trim(), expected);

            let recorded = requests.lock().unwrap().clone();
            assert_eq!(recorded[0].method, "PUT");
            assert_eq!(recorded[0].path, "/api/v1/connectors/feishu");
            assert_eq!(recorded[0].body, json!({"enabled": flag}));
            assert_eq!(
                recorded[0].authorization.as_deref(),
                Some("Bearer test-token")
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn non_2xx_error_body_is_surfaced() {
        let (base, _requests, server) = mock_daemon(vec![(
            404,
            json!({"error": "unknown connector"}).to_string(),
        )])
        .await;
        let error = execute_with_client(
            ConnectorCommands::Enable {
                platform: "slack".into(),
            },
            &reqwest::Client::new(),
            base,
            "test-token",
            &mut Vec::new(),
        )
        .await
        .expect_err("404 must fail the command");
        let message = error.to_string();
        assert!(
            message.contains("404") && message.contains("unknown connector"),
            "error must carry the status and daemon message: {message}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn non_json_error_body_is_still_reported() {
        let (base, _requests, server) = mock_daemon(vec![(500, "daemon exploded".into())]).await;
        let error = execute_with_client(
            ConnectorCommands::Status {
                platform: None,
                json: false,
            },
            &reqwest::Client::new(),
            base,
            "test-token",
            &mut Vec::new(),
        )
        .await
        .expect_err("500 must fail the command");
        let message = error.to_string();
        assert!(
            message.contains("500") && message.contains("daemon exploded"),
            "error must carry the status and raw body: {message}"
        );
        server.await.unwrap();
    }
}
