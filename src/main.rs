//! Wgenty Code Rust - Main Entry Point

use clap::Parser;
use tracing::error;
use wgenty_code::cli::Cli;
use wgenty_code::config::Settings;
use wgenty_code::state::AppState;
use wgenty_code::utils::logging;
use wgenty_code::utils::startup_timing;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Record the startup baseline BEFORE anything else (including logging
    // init) so every milestone below is measured from true process entry.
    startup_timing::init();
    // Raise the fd soft limit before the first child process spawn. macOS
    // defaults to 256 open files; each exec session holds several pipe fds,
    // which otherwise exhausts the limit over a long agent session.
    wgenty_code::utils::fd_limits::raise_file_descriptor_limit();
    logging::init();
    startup_timing::mark("logging initialized");

    let cli = Cli::parse();
    startup_timing::mark("cli parsed");
    let settings = Settings::load()?;
    startup_timing::mark("settings loaded");
    // Usage accounting is initialized for commands that can run agent / LLM
    // work; pure query/config commands stay side-effect free.
    use wgenty_code::cli::Commands;
    let usage_cmd = matches!(cli.command, Some(Commands::Usage { .. }));
    let tool_metrics_cmd = matches!(cli.command, Some(Commands::ToolMetrics { .. }));
    let non_agent_cmd = matches!(
        cli.command,
        Some(Commands::Automation { .. })
            | Some(Commands::Connector { .. })
            | Some(Commands::Config { .. })
            | Some(Commands::Help { .. })
            | Some(Commands::Init { .. })
            | Some(Commands::Update)
    );
    if !cli.version && !cli.info && !usage_cmd && !non_agent_cmd {
        wgenty_code::usage::init_global_usage_ledger();
    }
    if !cli.version && !cli.info && !tool_metrics_cmd && !non_agent_cmd {
        wgenty_code::tool_metrics::init_global_tool_metrics_ledger();
    }
    let state = AppState::new(settings);
    startup_timing::mark("app state created");

    match cli.run_async(state).await {
        Ok(_) => {}
        Err(e) => {
            error!(error = ?e, "application failed");
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }

    Ok(())
}
