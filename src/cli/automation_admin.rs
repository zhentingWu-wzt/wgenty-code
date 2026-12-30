use clap::{ArgGroup, Args, Subcommand};

#[derive(Subcommand, Debug, Clone)]
pub enum AutomationCommands {
    /// List automation definitions.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one automation by exact id or unique name.
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Create a disabled automation.
    Create(CreateAutomationArgs),
    /// Patch an automation by exact id or unique name.
    Edit(EditAutomationArgs),
    /// Run an automation now.
    Run { id: String },
    /// Pause an automation.
    Pause { id: String },
    /// Resume an automation.
    Resume { id: String },
    /// Remove an automation.
    Remove { id: String },
    /// List recent runs for an automation.
    Runs {
        id: String,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Debug, Clone)]
#[command(group(ArgGroup::new("schedule").required(true).multiple(false).args(["cron", "every"])))]
#[command(group(ArgGroup::new("target").required(true).multiple(false).args(["project", "workspace", "session"])))]
pub struct CreateAutomationArgs {
    #[arg(long)]
    pub name: String,
    #[arg(long)]
    pub cron: Option<String>,
    #[arg(long, value_parser = ["hourly", "daily", "weekdays"])]
    pub every: Option<String>,
    #[arg(long)]
    pub tz: Option<String>,
    #[arg(long)]
    pub prompt: String,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub workspace: Option<String>,
    #[arg(long)]
    pub session: Option<String>,
    #[arg(long, default_value_t = true, conflicts_with = "no_worktree")]
    pub worktree: bool,
    #[arg(long)]
    pub no_worktree: bool,
    #[arg(long, value_parser = ["fresh", "reuse"])]
    pub session_policy: Option<String>,
    #[arg(long, value_parser = ["propose", "normal", "yolo"])]
    pub permission_mode: Option<String>,
    #[arg(long)]
    pub allow_yolo: bool,
    #[arg(long)]
    pub precheck_cmd: Option<String>,
    #[arg(long, requires = "precheck_cmd")]
    pub precheck_timeout_secs: Option<u64>,
    #[arg(long, alias = "missed-run-grace-minutes")]
    pub grace_minutes: Option<i64>,
    #[arg(long, value_parser = ["session", "needs-you", "both"])]
    pub report_to: Option<String>,
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("schedule").multiple(false).args(["cron", "every"])))]
#[command(group(ArgGroup::new("target").multiple(false).args(["project", "workspace", "session"])))]
#[derive(Clone)]
pub struct EditAutomationArgs {
    pub id: String,
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long)]
    pub cron: Option<String>,
    #[arg(long, value_parser = ["hourly", "daily", "weekdays"])]
    pub every: Option<String>,
    #[arg(long)]
    pub tz: Option<String>,
    #[arg(long)]
    pub prompt: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub workspace: Option<String>,
    #[arg(long)]
    pub session: Option<String>,
    #[arg(long, conflicts_with = "no_worktree")]
    pub worktree: bool,
    #[arg(long)]
    pub no_worktree: bool,
    #[arg(long, value_parser = ["fresh", "reuse"])]
    pub session_policy: Option<String>,
    #[arg(long, value_parser = ["propose", "normal", "yolo"])]
    pub permission_mode: Option<String>,
    #[arg(long)]
    pub allow_yolo: bool,
    #[arg(long)]
    pub precheck_cmd: Option<String>,
    #[arg(long)]
    pub precheck_timeout_secs: Option<u64>,
    #[arg(long, alias = "missed-run-grace-minutes")]
    pub grace_minutes: Option<i64>,
    #[arg(long, value_parser = ["session", "needs-you", "both"])]
    pub report_to: Option<String>,
}

pub fn every_to_cron(preset: &str) -> anyhow::Result<&'static str> {
    match preset {
        "hourly" => Ok("0 * * * *"),
        "daily" => Ok("0 9 * * *"),
        "weekdays" => Ok("0 9 * * 1-5"),
        _ => anyhow::bail!("unknown schedule preset {preset}; use hourly, daily, or weekdays"),
    }
}

/// Authenticated HTTP client for local daemon administration.
#[derive(Clone)]
pub struct DaemonAdminClient {
    pub base_url: String,
    pub token: String,
    pub http: reqwest::Client,
}

impl std::fmt::Debug for DaemonAdminClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonAdminClient")
            .field("base_url", &self.base_url)
            .field("token", &"REDACTED")
            .field("http", &self.http)
            .finish()
    }
}

impl DaemonAdminClient {
    fn discover() -> anyhow::Result<Self> {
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
            .unwrap_or(8371);
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .context("build automation daemon HTTP client")?;
        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}/api/v1"),
            token,
            http,
        })
    }
}

/// Execute an automation command using daemon discovery and the local token.
pub async fn run(action: &AutomationCommands) -> anyhow::Result<()> {
    let client = DaemonAdminClient::discover()?;
    let mut out = std::io::stdout().lock();
    run_automation(action, &client, &mut out).await
}

/// Execute with a fully injectable daemon client, including its bearer token.
pub async fn run_automation(
    action: &AutomationCommands,
    client: &DaemonAdminClient,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    execute_with_client_and_token(
        action.clone(),
        &client.http,
        client.base_url.clone(),
        out,
        &client.token,
    )
    .await
}

use anyhow::Context;
use serde_json::{json, Map, Value};
use std::io::Write;

/// Execute through an injected HTTP client. `base_url` includes `/api/v1`.
pub async fn execute_with_client(
    action: AutomationCommands,
    http: &reqwest::Client,
    base_url: String,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let token = http
        .get(format!("{base_url}/automations"))
        .build()
        .ok()
        .and_then(|request| {
            request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::to_string)
        })
        .unwrap_or_default();
    execute_with_client_and_token(action, http, base_url, out, &token).await
}

async fn execute_with_client_and_token(
    action: AutomationCommands,
    http: &reqwest::Client,
    base_url: String,
    out: &mut dyn Write,
    token: &str,
) -> anyhow::Result<()> {
    let base_url = base_url.trim_end_matches('/');
    match action {
        AutomationCommands::List { json } => {
            let value = request(
                http,
                token,
                reqwest::Method::GET,
                base_url,
                "/automations",
                None,
                &[],
            )
            .await?;
            if json {
                write_json(out, &value)?;
            } else {
                render_automations(out, &value)?;
            }
        }
        AutomationCommands::Show { id, json: as_json } => {
            let resolved = resolve_id(http, token, base_url, &id).await?;
            let value = request(
                http,
                token,
                reqwest::Method::GET,
                base_url,
                &format!("/automations/{resolved}"),
                None,
                &[],
            )
            .await?;
            if as_json {
                write_json(out, &value)?;
            } else {
                render_automations(out, &json!({"automations": [value]}))?;
            }
        }
        AutomationCommands::Create(args) => {
            let body = create_body(&args)?;
            let value = request(
                http,
                token,
                reqwest::Method::POST,
                base_url,
                "/automations",
                Some(body),
                &[],
            )
            .await?;
            let id = value["id"].as_str().unwrap_or("<unknown>");
            writeln!(out, "Created automation {id} (disabled by default).")?;
            writeln!(
                out,
                "Run `wgenty-code automation resume {id}` to enable it."
            )?;
        }
        AutomationCommands::Edit(args) => {
            let resolved = resolve_id(http, token, base_url, &args.id).await?;
            let current = request(
                http,
                token,
                reqwest::Method::GET,
                base_url,
                &format!("/automations/{resolved}"),
                None,
                &[],
            )
            .await?;
            let body = edit_body(&args, &current)?;
            let value = request(
                http,
                token,
                reqwest::Method::PATCH,
                base_url,
                &format!("/automations/{resolved}"),
                Some(body),
                &[],
            )
            .await?;
            writeln!(out, "Updated automation {}.", display_id(&value, &resolved))?;
        }
        AutomationCommands::Run { id } => {
            let resolved = resolve_id(http, token, base_url, &id).await?;
            let value = request(
                http,
                token,
                reqwest::Method::POST,
                base_url,
                &format!("/automations/{resolved}/run"),
                None,
                &[],
            )
            .await?;
            writeln!(out, "Started automation run {}.", display_run_id(&value))?;
        }
        AutomationCommands::Pause { id } => {
            set_enabled(http, token, base_url, &id, "pause", out).await?;
        }
        AutomationCommands::Resume { id } => {
            set_enabled(http, token, base_url, &id, "resume", out).await?;
        }
        AutomationCommands::Remove { id } => {
            let resolved = resolve_id(http, token, base_url, &id).await?;
            request(
                http,
                token,
                reqwest::Method::DELETE,
                base_url,
                &format!("/automations/{resolved}"),
                None,
                &[],
            )
            .await?;
            writeln!(out, "Removed automation {resolved}.")?;
        }
        AutomationCommands::Runs { id, limit, json } => {
            let resolved = resolve_id(http, token, base_url, &id).await?;
            let value = request(
                http,
                token,
                reqwest::Method::GET,
                base_url,
                &format!("/automations/{resolved}/runs"),
                None,
                &[("limit".to_string(), limit.to_string())],
            )
            .await?;
            if json {
                write_json(out, &value)?;
            } else {
                render_runs(out, &value)?;
            }
        }
    }
    Ok(())
}

async fn set_enabled(
    http: &reqwest::Client,
    token: &str,
    base_url: &str,
    id: &str,
    action: &str,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let resolved = resolve_id(http, token, base_url, id).await?;
    let value = request(
        http,
        token,
        reqwest::Method::POST,
        base_url,
        &format!("/automations/{resolved}/{action}"),
        None,
        &[],
    )
    .await?;
    writeln!(
        out,
        "{} automation {}.",
        capitalize(action),
        display_id(&value, &resolved)
    )?;
    Ok(())
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

async fn resolve_id(
    http: &reqwest::Client,
    token: &str,
    base_url: &str,
    id_or_name: &str,
) -> anyhow::Result<String> {
    let value = request(
        http,
        token,
        reqwest::Method::GET,
        base_url,
        "/automations",
        None,
        &[],
    )
    .await?;
    let automations = value["automations"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("daemon list response is missing the automations array"))?;
    if let Some(exact) = automations
        .iter()
        .find(|automation| automation["id"].as_str() == Some(id_or_name))
    {
        return exact["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("daemon returned an automation without an id"));
    }
    let mut matches = automations
        .iter()
        .filter(|automation| automation["name"].as_str() == Some(id_or_name));
    let first = matches.next().ok_or_else(|| {
        anyhow::anyhow!(
            "automation {id_or_name} not found; use `automation list` to inspect ids and names"
        )
    })?;
    if matches.next().is_some() {
        anyhow::bail!(
            "automation name {id_or_name} is ambiguous; use id from `automation list` instead"
        );
    }
    first["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("daemon returned an automation without an id"))
}

async fn request(
    http: &reqwest::Client,
    token: &str,
    method: reqwest::Method,
    base_url: &str,
    path: &str,
    body: Option<Value>,
    query: &[(String, String)],
) -> anyhow::Result<Value> {
    let mut builder = http
        .request(method.clone(), format!("{base_url}{path}"))
        .query(query);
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

fn create_body(args: &CreateAutomationArgs) -> anyhow::Result<Value> {
    let mut body = Map::new();
    body.insert("name".into(), json!(args.name));
    body.insert(
        "when".into(),
        schedule_json(
            args.cron.as_deref(),
            args.every.as_deref(),
            args.tz.as_deref(),
        )?,
    );
    body.insert("prompt".into(), json!(args.prompt));
    body.insert(
        "target".into(),
        target_json(
            args.project.as_deref(),
            args.workspace.as_deref(),
            args.session.as_deref(),
            Some(args.worktree && !args.no_worktree),
        )?,
    );
    insert_common(
        &mut body,
        args.session_policy.as_deref(),
        args.permission_mode.as_deref(),
        args.report_to.as_deref(),
        args.grace_minutes,
        args.allow_yolo,
    );
    if let Some(command) = &args.precheck_cmd {
        body.insert(
            "precheck".into(),
            json!({"cmd": command, "timeout_secs": args.precheck_timeout_secs.unwrap_or(60)}),
        );
    }
    Ok(Value::Object(body))
}

fn edit_body(args: &EditAutomationArgs, current: &Value) -> anyhow::Result<Value> {
    let mut body = Map::new();
    insert_option(&mut body, "name", args.name.as_deref());
    if args.cron.is_some() || args.every.is_some() || args.tz.is_some() {
        let cron = args.cron.as_deref().or_else(|| {
            args.every
                .is_none()
                .then(|| current["when"]["expr"].as_str())
                .flatten()
        });
        body.insert(
            "when".into(),
            schedule_json(
                cron,
                args.every.as_deref(),
                args.tz
                    .as_deref()
                    .or_else(|| current["when"]["tz"].as_str()),
            )?,
        );
    }
    insert_option(&mut body, "prompt", args.prompt.as_deref());
    if args.project.is_some()
        || args.workspace.is_some()
        || args.session.is_some()
        || args.worktree
        || args.no_worktree
    {
        let current_kind = current["target"]["kind"].as_str();
        let explicit_target =
            args.project.is_some() || args.workspace.is_some() || args.session.is_some();
        let repo_target = if explicit_target {
            args.project.is_some()
        } else {
            current_kind == Some("repo")
        };
        if (args.worktree || args.no_worktree) && !repo_target {
            anyhow::bail!("--worktree/--no-worktree can only edit a repo target");
        }
        let worktree = if args.worktree {
            Some(true)
        } else if args.no_worktree {
            Some(false)
        } else {
            current["target"]["worktree"].as_bool()
        };
        body.insert(
            "target".into(),
            target_json(
                args.project.as_deref().or_else(|| {
                    (!explicit_target && current_kind == Some("repo"))
                        .then(|| current["target"]["project"].as_str())
                        .flatten()
                }),
                args.workspace.as_deref().or_else(|| {
                    (!explicit_target && current_kind == Some("workspace"))
                        .then(|| current["target"]["path"].as_str())
                        .flatten()
                }),
                args.session.as_deref().or_else(|| {
                    (!explicit_target && current_kind == Some("session"))
                        .then(|| current["target"]["id"].as_str())
                        .flatten()
                }),
                worktree,
            )?,
        );
    }
    insert_common(
        &mut body,
        args.session_policy.as_deref(),
        args.permission_mode.as_deref(),
        args.report_to.as_deref(),
        args.grace_minutes,
        args.allow_yolo,
    );
    if args.precheck_cmd.is_some() || args.precheck_timeout_secs.is_some() {
        let precheck = if args.precheck_cmd.as_deref() == Some("") {
            Value::Null
        } else {
            let command = args
                .precheck_cmd
                .as_deref()
                .or_else(|| current["precheck"]["cmd"].as_str())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot edit precheck timeout without an existing precheck; also provide --precheck-cmd"
                    )
                })?;
            let timeout_secs = args
                .precheck_timeout_secs
                .or_else(|| current["precheck"]["timeout_secs"].as_u64())
                .unwrap_or(60);
            json!({"cmd": command, "timeout_secs": timeout_secs})
        };
        body.insert("precheck".into(), precheck);
    }
    Ok(Value::Object(body))
}

fn insert_common(
    body: &mut Map<String, Value>,
    session_policy: Option<&str>,
    permission_mode: Option<&str>,
    report_to: Option<&str>,
    grace_minutes: Option<i64>,
    allow_yolo: bool,
) {
    insert_option(body, "session_policy", session_policy);
    insert_option(body, "permission_mode", permission_mode);
    insert_option(
        body,
        "report_to",
        report_to.map(|value| value.replace('-', "_")).as_deref(),
    );
    if let Some(grace) = grace_minutes {
        body.insert("missed_run_grace_minutes".into(), json!(grace));
    }
    if allow_yolo {
        body.insert("allow_yolo".into(), Value::Bool(true));
    }
}

fn insert_option(body: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        body.insert(key.into(), json!(value));
    }
}

fn schedule_json(
    cron: Option<&str>,
    every: Option<&str>,
    tz: Option<&str>,
) -> anyhow::Result<Value> {
    let expr = match (cron, every) {
        (Some(cron), None) => cron,
        (None, Some(preset)) => every_to_cron(preset)?,
        _ => anyhow::bail!("provide exactly one of --cron or --every"),
    };
    Ok(json!({"kind": "cron", "expr": expr, "tz": tz.unwrap_or("UTC")}))
}

fn target_json(
    project: Option<&str>,
    workspace: Option<&str>,
    session: Option<&str>,
    worktree: Option<bool>,
) -> anyhow::Result<Value> {
    match (project, workspace, session) {
        (Some(project), None, None) => Ok(json!({
            "kind": "repo", "project": project, "worktree": worktree.unwrap_or(true)
        })),
        (None, Some(path), None) => Ok(json!({"kind": "workspace", "path": path})),
        (None, None, Some(id)) => Ok(json!({"kind": "session", "id": id})),
        _ => anyhow::bail!("provide exactly one target: --project, --workspace, or --session"),
    }
}

fn write_json(out: &mut dyn Write, value: &Value) -> anyhow::Result<()> {
    serde_json::to_writer_pretty(&mut *out, value).context("serialize automation JSON output")?;
    writeln!(out)?;
    Ok(())
}

fn render_automations(out: &mut dyn Write, value: &Value) -> anyhow::Result<()> {
    let automations = value["automations"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("daemon list response is missing the automations array"))?;
    writeln!(
        out,
        "{:<36} {:<24} {:<24} {:<7} {:<25} CREATED_BY",
        "ID", "NAME", "WHEN", "ENABLED", "LAST_RUN"
    )?;
    for automation in automations {
        let when = match automation["when"]["kind"].as_str() {
            Some("cron") => format!(
                "{} ({})",
                automation["when"]["expr"].as_str().unwrap_or("-"),
                automation["when"]["tz"].as_str().unwrap_or("UTC")
            ),
            _ => automation["when"]["kind"]
                .as_str()
                .unwrap_or("-")
                .to_string(),
        };
        writeln!(
            out,
            "{:<36} {:<24} {:<24} {:<7} {:<25} {}",
            automation["id"].as_str().unwrap_or("-"),
            automation["name"].as_str().unwrap_or("-"),
            when,
            automation["enabled"].as_bool().unwrap_or(false),
            automation["last_run_at"].as_str().unwrap_or("-"),
            automation["created_by"].as_str().unwrap_or("-")
        )?;
    }
    Ok(())
}

fn render_runs(out: &mut dyn Write, value: &Value) -> anyhow::Result<()> {
    let runs = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("daemon runs response is not an array"))?;
    writeln!(
        out,
        "{:<36} {:<12} {:<25} {:<25} SESSION",
        "RUN_ID", "STATUS", "SCHEDULED_FOR", "STARTED_AT"
    )?;
    for run in runs {
        writeln!(
            out,
            "{:<36} {:<12} {:<25} {:<25} {}",
            run["run_id"].as_str().unwrap_or("-"),
            run["status"].as_str().unwrap_or("-"),
            run["scheduled_for"].as_str().unwrap_or("-"),
            run["started_at"].as_str().unwrap_or("-"),
            run["session_id"].as_str().unwrap_or("-")
        )?;
    }
    Ok(())
}

fn display_id<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value["id"].as_str().unwrap_or(fallback)
}

fn display_run_id(value: &Value) -> &str {
    value["run_id"].as_str().unwrap_or("<unknown>")
}

#[cfg(test)]
mod tests {
    use super::every_to_cron;
    use crate::cli::{automation_admin::AutomationCommands, Cli, Commands};
    use clap::Parser;

    #[test]
    fn parses_create_and_maps_presets_to_five_field_cron() {
        for (preset, expected) in [
            ("hourly", "0 * * * *"),
            ("daily", "0 9 * * *"),
            ("weekdays", "0 9 * * 1-5"),
        ] {
            assert_eq!(every_to_cron(preset).unwrap(), expected);
        }
        assert!(every_to_cron("weekly").is_err());

        let cli = Cli::try_parse_from([
            "wgenty-code",
            "automation",
            "create",
            "--name",
            "standup",
            "--every",
            "weekdays",
            "--tz",
            "Asia/Shanghai",
            "--prompt",
            "summarize",
            "--project",
            "/repo",
            "--worktree",
            "--session-policy",
            "reuse",
            "--permission-mode",
            "yolo",
            "--allow-yolo",
        ])
        .unwrap();
        let Some(Commands::Automation { action }) = cli.command else {
            panic!("wrong command")
        };
        let AutomationCommands::Create(args) = *action else {
            panic!("wrong action")
        };
        assert_eq!(args.every.as_deref(), Some("weekdays"));
        assert_eq!(args.permission_mode.as_deref(), Some("yolo"));
        assert!(args.allow_yolo);
        assert!(args.worktree);
        assert!(!args.no_worktree);
    }

    #[test]
    fn clap_rejects_invalid_schedule_target_and_worktree_combinations() {
        let valid = [
            "automation",
            "create",
            "--name",
            "standup",
            "--every",
            "daily",
            "--prompt",
            "summarize",
            "--project",
            "/repo",
        ];
        for extra in [
            &["--cron", "0 9 * * *"][..],
            &["--workspace", "/tmp"][..],
            &["--no-worktree", "--worktree"][..],
        ] {
            let mut args = vec!["wgenty-code"];
            args.extend(valid);
            args.extend_from_slice(extra);
            assert!(Cli::try_parse_from(args).is_err(), "accepted {extra:?}");
        }

        for missing in ["schedule", "target", "name", "prompt"] {
            let mut args = vec!["wgenty-code"];
            args.extend(valid.into_iter().filter(|arg| !match missing {
                "schedule" => *arg == "--every" || *arg == "daily",
                "target" => *arg == "--project" || *arg == "/repo",
                "name" => *arg == "--name" || *arg == "standup",
                "prompt" => *arg == "--prompt" || *arg == "summarize",
                _ => unreachable!(),
            }));
            assert!(
                Cli::try_parse_from(args).is_err(),
                "accepted missing {missing}"
            );
        }
    }

    #[test]
    fn allow_yolo_does_not_change_permission_mode_and_worktree_defaults_on() {
        let cli = Cli::try_parse_from([
            "wgenty-code",
            "automation",
            "create",
            "--name",
            "standup",
            "--cron",
            "*/5 * * * *",
            "--prompt",
            "summarize",
            "--session",
            "session-1",
            "--allow-yolo",
        ])
        .unwrap();
        let Some(Commands::Automation { action }) = cli.command else {
            panic!("wrong command")
        };
        let AutomationCommands::Create(args) = *action else {
            panic!("wrong action")
        };
        assert_ne!(args.permission_mode.as_deref(), Some("yolo"));
        assert!(args.worktree);
        assert!(!args.no_worktree);
    }

    use super::{CreateAutomationArgs, DaemonAdminClient, EditAutomationArgs};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone, PartialEq)]
    struct RecordedRequest {
        method: String,
        path: String,
        authorization: Option<String>,
        body: Value,
    }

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

    fn client(base_url: String) -> DaemonAdminClient {
        DaemonAdminClient {
            base_url,
            token: "test-token".into(),
            http: reqwest::Client::new(),
        }
    }

    fn create_args() -> CreateAutomationArgs {
        CreateAutomationArgs {
            name: "standup".into(),
            cron: None,
            every: Some("daily".into()),
            tz: Some("UTC".into()),
            prompt: "summarize".into(),
            project: Some("/repo".into()),
            workspace: None,
            session: None,
            worktree: true,
            no_worktree: false,
            session_policy: Some("fresh".into()),
            permission_mode: None,
            allow_yolo: true,
            precheck_cmd: Some("git status".into()),
            precheck_timeout_secs: Some(5),
            grace_minutes: Some(10),
            report_to: Some("session".into()),
        }
    }

    fn edit_args() -> EditAutomationArgs {
        EditAutomationArgs {
            id: "id-1".into(),
            name: None,
            cron: None,
            every: None,
            tz: None,
            prompt: None,
            project: None,
            workspace: None,
            session: None,
            worktree: false,
            no_worktree: false,
            session_policy: None,
            permission_mode: None,
            allow_yolo: false,
            precheck_cmd: None,
            precheck_timeout_secs: None,
            grace_minutes: None,
            report_to: None,
        }
    }

    fn automation(id: &str, name: &str) -> Value {
        json!({
            "id": id,
            "name": name,
            "when": {"kind": "cron", "expr": "0 9 * * *", "tz": "UTC"},
            "prompt": "summarize",
            "target": {"kind": "repo", "project": "/repo", "worktree": true},
            "session_policy": "fresh",
            "report_to": "session",
            "permission_mode": "propose",
            "enabled": false,
            "precheck": null,
            "missed_run_grace_minutes": 0,
            "last_run_at": null,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "created_by": "user",
            "last_session_id": null
        })
    }

    #[tokio::test]
    async fn http_requests_use_bearer_json_static_paths_and_expected_verbs() {
        let list_body =
            serde_json::to_string(&json!({"automations": [automation("id-1", "standup")]}))
                .unwrap();
        let item_body = serde_json::to_string(&automation("id-1", "standup")).unwrap();
        let runs_body = "[]".to_string();
        let run_body = json!({
            "run_id": "run-1", "automation_id": "id-1",
            "scheduled_for": "2026-01-01T00:00:00Z", "started_at": "2026-01-01T00:00:00Z",
            "finished_at": null, "status": "running", "session_id": null,
            "worktree_path": null, "flags": ["manual"], "note": null
        });
        let run_body = serde_json::to_string(&run_body).unwrap();
        let (base, requests, server) = mock_daemon(vec![
            (201, item_body.clone()),
            (200, list_body.clone()),
            (200, item_body.clone()),
            (200, item_body.clone()),
            (200, list_body.clone()),
            (202, run_body),
            (200, list_body.clone()),
            (200, item_body.clone()),
            (200, list_body.clone()),
            (200, item_body),
            (200, list_body.clone()),
            (200, runs_body),
            (200, list_body),
            (204, String::new()),
        ])
        .await;
        let client = client(base);
        let mut out = Vec::new();
        super::run_automation(
            &AutomationCommands::Create(create_args()),
            &client,
            &mut out,
        )
        .await
        .unwrap();
        super::run_automation(
            &AutomationCommands::Edit(EditAutomationArgs {
                precheck_cmd: Some(String::new()),
                ..edit_args()
            }),
            &client,
            &mut out,
        )
        .await
        .unwrap();
        for action in [
            AutomationCommands::Run { id: "id-1".into() },
            AutomationCommands::Pause { id: "id-1".into() },
            AutomationCommands::Resume { id: "id-1".into() },
            AutomationCommands::Runs {
                id: "id-1".into(),
                limit: 2,
                json: true,
            },
            AutomationCommands::Remove { id: "id-1".into() },
        ] {
            super::run_automation(&action, &client, &mut out)
                .await
                .unwrap();
        }
        server.await.unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/api/v1/automations");
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer test-token")
        );
        assert_eq!(requests[0].body["when"]["expr"], "0 9 * * *");
        assert_eq!(requests[0].body["target"]["worktree"], true);
        assert_eq!(requests[0].body["permission_mode"], Value::Null);
        assert_eq!(requests[0].body["allow_yolo"], true);
        assert_eq!(requests[0].body["missed_run_grace_minutes"], 10);
        assert!(requests[0].body.get("actor").is_none());
        assert!(requests[0].body.get("created_by").is_none());
        assert_eq!(requests[3].method, "PATCH");
        assert_eq!(requests[3].path, "/api/v1/automations/id-1");
        assert_eq!(requests[3].body["precheck"], Value::Null);
        for (index, suffix) in [(5, "run"), (7, "pause"), (9, "resume")] {
            assert_eq!(requests[index].method, "POST");
            assert_eq!(
                requests[index].path,
                format!("/api/v1/automations/id-1/{suffix}")
            );
        }
        assert_eq!(requests[11].method, "GET");
        assert_eq!(requests[11].path, "/api/v1/automations/id-1/runs?limit=2");
        assert_eq!(requests[13].method, "DELETE");
        assert_eq!(requests[13].path, "/api/v1/automations/id-1");
    }

    #[tokio::test]
    async fn edit_worktree_only_request_body_preserves_current_repo_and_schedule() {
        let current = automation("id-1", "standup");
        let list = serde_json::to_string(&json!({"automations": [current.clone()]})).unwrap();
        let (base, requests, server) = mock_daemon(vec![
            (200, list),
            (200, serde_json::to_string(&current).unwrap()),
            (200, serde_json::to_string(&current).unwrap()),
        ])
        .await;
        let client = client(base);
        let mut out = Vec::new();
        super::run_automation(
            &AutomationCommands::Edit(EditAutomationArgs {
                no_worktree: true,
                ..edit_args()
            }),
            &client,
            &mut out,
        )
        .await
        .expect("worktree-only HTTP edit");
        server.await.unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].method, "PATCH");
        assert_eq!(
            requests[2].body,
            json!({"target": {"kind": "repo", "project": "/repo", "worktree": false}})
        );
    }

    #[test]
    fn edit_schedule_without_timezone_keeps_no_schedule_patch() {
        let mut args = edit_args();
        args.tz = Some("Asia/Shanghai".into());
        let body = super::edit_body(&args, &automation("id-1", "standup")).expect("timezone patch");
        assert_eq!(body["when"]["expr"], "0 9 * * *");
        assert_eq!(body["when"]["tz"], "Asia/Shanghai");
    }

    #[test]
    fn clap_accepts_precheck_timeout_without_command_for_edit() {
        let cli = Cli::try_parse_from([
            "wgenty-code",
            "automation",
            "edit",
            "id-1",
            "--precheck-timeout-secs",
            "5",
        ]);
        let cli = cli.expect("editing only a precheck timeout must parse");
        let Some(Commands::Automation { action }) = cli.command else {
            panic!("wrong command")
        };
        let AutomationCommands::Edit(args) = *action else {
            panic!("wrong action")
        };
        assert_eq!(args.precheck_cmd, None);
        assert_eq!(args.precheck_timeout_secs, Some(5));
    }

    #[test]
    fn edit_worktree_only_flags_patch_the_current_repo_target() {
        for (worktree, no_worktree, expected) in [(true, false, true), (false, true, false)] {
            let args = EditAutomationArgs {
                worktree,
                no_worktree,
                ..edit_args()
            };
            let body = super::edit_body(&args, &automation("id-1", "standup"))
                .expect("worktree-only edit");
            assert_eq!(
                body,
                json!({"target": {"kind": "repo", "project": "/repo", "worktree": expected}})
            );
        }
    }

    #[test]
    fn edit_explicit_workspace_or_session_target_does_not_inherit_old_kind() {
        let args = EditAutomationArgs {
            workspace: Some("/new-workspace".into()),
            ..edit_args()
        };
        let body = super::edit_body(&args, &automation("id-1", "standup"))
            .expect("switch repo to workspace");
        assert_eq!(
            body,
            json!({"target": {"kind": "workspace", "path": "/new-workspace"}})
        );

        let mut current = automation("id-1", "standup");
        current["target"] = json!({"kind": "workspace", "path": "/workspace"});
        let args = EditAutomationArgs {
            session: Some("new-session".into()),
            ..edit_args()
        };
        let body = super::edit_body(&args, &current).expect("switch workspace to session");
        assert_eq!(
            body,
            json!({"target": {"kind": "session", "id": "new-session"}})
        );
    }

    #[test]
    fn edit_worktree_flag_applies_to_an_explicit_repo_target() {
        let mut current = automation("id-1", "standup");
        current["target"] = json!({"kind": "workspace", "path": "/workspace"});
        let args = EditAutomationArgs {
            project: Some("/new-repo".into()),
            worktree: true,
            ..edit_args()
        };
        let body = super::edit_body(&args, &current).expect("switch workspace to repo worktree");
        assert_eq!(
            body,
            json!({"target": {"kind": "repo", "project": "/new-repo", "worktree": true}})
        );
    }

    #[test]
    fn edit_rejects_worktree_flags_for_non_repo_targets() {
        for target in [
            json!({"kind": "workspace", "path": "/workspace"}),
            json!({"kind": "session", "id": "session-1"}),
        ] {
            let mut current = automation("id-1", "standup");
            current["target"] = target;
            for (worktree, no_worktree) in [(true, false), (false, true)] {
                let args = EditAutomationArgs {
                    worktree,
                    no_worktree,
                    ..edit_args()
                };
                let error = super::edit_body(&args, &current)
                    .expect_err("worktree flags must not silently replace a non-repo target");
                let message = format!("{error:#}");
                assert!(message.contains("worktree"), "{message}");
                assert!(message.contains("repo"), "{message}");
            }
        }
    }

    #[test]
    fn edit_timeout_without_an_existing_precheck_is_actionable() {
        let args = EditAutomationArgs {
            precheck_timeout_secs: Some(5),
            ..edit_args()
        };
        let error = super::edit_body(&args, &automation("id-1", "standup"))
            .expect_err("a cleared precheck cannot receive a timeout-only edit");
        let message = format!("{error:#}");
        assert!(message.contains("precheck"), "{message}");
        assert!(message.contains("--precheck-cmd"), "{message}");
    }

    #[test]
    fn daemon_client_debug_redacts_its_token() {
        let debug = format!("{:?}", client("http://127.0.0.1:1/api/v1".into()));
        assert!(!debug.contains("test-token"), "{debug}");
        assert!(debug.contains("REDACTED"), "{debug}");
    }

    #[tokio::test]
    async fn edit_precheck_request_bodies_preserve_command_and_timeout() {
        let mut current = automation("id-1", "standup");
        current["precheck"] = json!({"cmd": "before", "timeout_secs": 17});
        let mut updated = current.clone();
        updated["precheck"] = json!({"cmd": "after", "timeout_secs": 17});
        let list = serde_json::to_string(&json!({"automations": [current.clone()]})).unwrap();
        let (base, requests, server) = mock_daemon(vec![
            (200, list.clone()),
            (200, serde_json::to_string(&current).unwrap()),
            (200, serde_json::to_string(&updated).unwrap()),
            (200, list),
            (200, serde_json::to_string(&updated).unwrap()),
            (200, serde_json::to_string(&updated).unwrap()),
        ])
        .await;
        let client = client(base);
        let mut out = Vec::new();
        for args in [
            EditAutomationArgs {
                precheck_cmd: Some("after".into()),
                ..edit_args()
            },
            EditAutomationArgs {
                precheck_timeout_secs: Some(23),
                ..edit_args()
            },
        ] {
            super::run_automation(&AutomationCommands::Edit(args), &client, &mut out)
                .await
                .expect("precheck edit");
        }
        server.await.unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            requests[2].body,
            json!({"precheck": {"cmd": "after", "timeout_secs": 17}})
        );
        assert_eq!(
            requests[5].body,
            json!({"precheck": {"cmd": "after", "timeout_secs": 23}})
        );
    }

    #[test]
    fn clap_accepts_documented_grace_and_no_worktree_flags() {
        let cli = Cli::try_parse_from([
            "wgenty-code",
            "automation",
            "create",
            "--name",
            "standup",
            "--every",
            "hourly",
            "--prompt",
            "summarize",
            "--project",
            "/repo",
            "--no-worktree",
            "--missed-run-grace-minutes",
            "12",
        ]);
        assert!(
            cli.is_ok(),
            "documented grace alias must parse: {:?}",
            cli.err()
        );
    }

    #[test]
    fn edit_preserves_timezone_and_repo_worktree_when_not_explicitly_changed() {
        let mut args = edit_args();
        args.every = Some("hourly".into());
        args.project = Some("/new-repo".into());
        let body =
            super::edit_body(&args, &automation("id-1", "standup")).expect("build edit patch");
        assert_eq!(
            body["when"]["tz"], "UTC",
            "tz must be carried from the current object"
        );
        assert_eq!(
            body["target"]["worktree"], true,
            "target edit must preserve stored worktree unless explicitly changed"
        );
    }

    #[tokio::test]
    async fn http_error_includes_status_and_non_json_body() {
        let (base, _requests, server) = mock_daemon(vec![(500, "daemon exploded".into())]).await;
        let client = client(base);
        let mut out = Vec::new();
        let error = super::execute_with_client(
            AutomationCommands::List { json: true },
            &client.http,
            client.base_url.clone(),
            &mut out,
        )
        .await
        .expect_err("HTTP failure must be actionable");
        server.await.unwrap();
        let message = format!("{error:#}");
        assert!(message.contains("500"), "{message}");
        assert!(message.contains("daemon exploded"), "{message}");
        assert!(message.contains("GET /automations"), "{message}");
    }
}
