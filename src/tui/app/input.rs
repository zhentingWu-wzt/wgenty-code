//! Input submission — slash commands and normal user input.

use super::types::*;
use super::{App, PendingInput};
use crate::api::ChatMessage;
use crate::state::agent_phase::{AgentPhase, TurnAbortReason};

impl App {
    pub(super) fn push_system_message(&mut self, content: impl Into<String>) {
        self.committed_messages.push(UIMessage {
            role: MessageRole::System,
            content: content.into(),
            tool_name: None,
            content_collapsed: false,
            tool_collapsed: false,
            tool_running: false,
            tool_args: None,
            diff_data: None,
            tool_metadata: None,
        });
    }

    /// Submit user input, automatically queueing if a Turn is already running.
    pub(super) fn submit_input(&mut self, text: String) {
        // Bang commands: `! <command>` runs a shell command directly in the
        // local working directory and shows its output as a system message.
        // This bypasses the agent turn entirely (no LLM tokens, no history,
        // no permission/sandbox/hook chain), matching Claude Code's bash mode.
        // Must precede the `/` slash-command checks so `!` is never routed as
        // a slash command or ordinary message.
        if is_bang_input(&text) {
            match parse_bang_command(&text) {
                Some(command) => self.start_bang_command(command),
                None => self.push_system_message(
                    "Usage: ! <command> - run a shell command directly and show its output.",
                ),
            }
            return;
        }
        // Slash commands
        if text.trim() == "/clear" {
            // Empty session: nothing to save, and creating another empty
            // session would just clutter the session list.
            if self.committed_messages.is_empty() {
                self.push_system_message("会话为空，无需清除");
                return;
            }

            // Snapshot UI transcript synchronously (no await needed) before
            // clearing the display. History is snapshotted inside the spawn
            // below because the tokio Mutex cannot be locked from this sync ctx.
            let old_id = self.session_id.clone();
            let previous_suppress_phase_updates = self.suppress_phase_updates;
            let old_ui_messages: Vec<_> = self
                .committed_messages
                .iter()
                .map(UIMessage::to_session_ui_message)
                .collect();

            // Clear visible state immediately so /clear returns a clean slate.
            self.committed_messages.clear();
            self.clear_shell_blocks();
            self.tool_run_expanded.clear();
            self.streaming_content.clear();
            self.streaming_active = false;
            self.scroll_offset = 0;
            self.user_scrolled = false;
            self.sandbox_bypassed_session = false;
            // Automatic daemon continuation is intentionally invisible to
            // local run gates. Fence every old-session save before canceling.
            self.mark_daemon_owned_session_history();
            self.cancel_current_turn();
            // Keep a daemon-owned run gated until the async phase confirms
            // cancellation and emits the explicit reset/adoption event.
            // Reset phase immediately and suppress stale events from the
            // just-aborted turn so the status bar shows "Ready" instead of
            // lingering on "Thinking". Cleared by the follow-up
            // AgentGenerationReset (both success and failure paths spawn one).
            self.phase = AgentPhase::Idle;
            self.suppress_phase_updates = true;
            // Clear queued inputs: a fresh generation cancels obsolete work.
            self.pending_inputs.clear();

            // Async: snapshot+clear history, cancel daemon ownership, create a
            // new session, then switch. Never PUT the old local snapshot: the
            // daemon owns any final history produced by cancellation.
            let client = self.daemon_client.clone();
            let history = self.conversation_history.clone();
            let event_tx = self.event_tx.clone();
            // A failed cancel restores this very same session, so its origin
            // must be replayed with the history: `metadata: None` there would
            // mean "no metadata supplied" and drop the badge.
            let origin_metadata = self
                .session_origin
                .as_ref()
                .map(crate::tui::app::SessionOrigin::metadata);
            tokio::spawn(async move {
                let old_history = {
                    let mut h = history.lock().await;
                    crate::api::types::sanitize_tool_call_pairing(&mut h);
                    let snapshot = h.clone();
                    h.clear();
                    snapshot
                };

                // 1. Terminate daemon ownership before switching. A
                // server-side run persists its own final history after
                // cancellation, so a stale TUI PUT must not race that save.
                if let Err(error) = client.cancel_run(&old_id).await {
                    tracing::warn!(
                        session_id = %old_id,
                        error = %error,
                        "failed to cancel daemon session during /clear"
                    );
                    {
                        let mut current = history.lock().await;
                        *current = old_history.clone();
                    }
                    let _ = event_tx.send(AppEvent::HistoryLoaded {
                        messages: old_history,
                        ui_messages: old_ui_messages,
                        metadata: origin_metadata,
                    });
                    let _ = event_tx.send(AppEvent::SessionClearFailed {
                        suppress_phase_updates: previous_suppress_phase_updates,
                    });
                    let _ = event_tx.send(AppEvent::SystemNotice(format!(
                        "⚠️ 无法取消当前会话，未创建新会话：{error}"
                    )));
                    return;
                }

                // 2. Create a new session and switch.
                match client.create_session(None).await {
                    Ok(resp) => {
                        let _ = event_tx.send(AppEvent::SessionCleared {
                            id: resp.id,
                            name: resp.name,
                        });
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "create_session failed after /clear");
                        let _ = event_tx.send(AppEvent::SystemNotice(format!(
                            "⚠️ 创建新会话失败：{error}（当前会话已清空，可继续使用）"
                        )));
                        // Fallback: reset generation under the old id so
                        // subagent state and suppress_phase_updates are
                        // cleaned up (session_id stays the old one).
                        match client.reset_agent_generation(&old_id).await {
                            Ok(generation) => {
                                let _ =
                                    event_tx.send(AppEvent::AgentGenerationReset { generation });
                            }
                            Err(error) => {
                                tracing::warn!(
                                    error = %error,
                                    "reset_agent_generation failed; retaining old generation"
                                );
                                let _ = event_tx.send(AppEvent::AgentGenerationReset {
                                    generation: u64::MAX,
                                });
                            }
                        }
                    }
                }
            });
            return;
        }
        if text.trim() == "/plan" {
            let is_plan = self.mode == AgentMode::PlanMode;
            if is_plan {
                // Leaving PlanMode: restore previous mode if saved
                self.mode = self.previous_mode.take().unwrap_or(AgentMode::Normal);
            } else {
                // Entering PlanMode: save current mode for restore
                self.previous_mode = Some(self.mode);
                self.mode = AgentMode::PlanMode;
            }
            let msg = if !is_plan {
                "Plan mode enabled"
            } else {
                "Plan mode disabled"
            };
            self.sync_permission_mode_to_daemon();
            self.apply_mode_to_prompt_permissions();
            self.phase = AgentPhase::Idle;
            self.committed_messages.push(UIMessage {
                role: MessageRole::System,
                content: msg.to_string(),
                tool_name: None,
                content_collapsed: false,
                tool_collapsed: false,
                tool_running: false,
                tool_args: None,
                diff_data: None,
                tool_metadata: None,
            });
            return;
        }
        if text.trim() == "/continue" {
            if let Some(ref reason) = self.last_abort_reason {
                let label = match reason {
                    TurnAbortReason::MaxRoundsExceeded => "max rounds limit",
                    TurnAbortReason::TimedOut => "timeout",
                    _ => "recoverable error",
                };
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: format!("\u{267B}\u{FE0F} Continuing after {}...", label),
                    tool_name: None,
                    content_collapsed: false,
                    tool_collapsed: false,
                    tool_running: false,
                    tool_args: None,
                    diff_data: None,
                    tool_metadata: None,
                });
                // Inject system message into conversation history
                let history = self.conversation_history.clone();
                let label_clone = label.to_string();
                tokio::spawn(async move {
                    let mut h = history.lock().await;
                    h.push(ChatMessage::system(format!(
                        "[User pressed /continue after {}. Continue working on the previous task from where you left off.]",
                        label_clone
                    )));
                });
                self.last_abort_reason = None;
                self.pending_inputs.push_back(PendingInput::new(
                    "Continue the current task from where you left off.".to_string(),
                ));
                if !self.has_running_turn() {
                    self.start_next_turn();
                }
            } else {
                self.phase = AgentPhase::Idle;
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: "No interrupted turn to continue. The last turn completed normally."
                        .to_string(),
                    tool_name: None,
                    content_collapsed: false,
                    tool_collapsed: false,
                    tool_running: false,
                    tool_args: None,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            return;
        }
        if text.trim() == "/init" {
            self.push_system_message(
                "🔄 Running /init — 正在分析代码库以生成 WGENTY.md 和 AGENTS.md...",
            );
            if !self.has_running_turn() {
                let init_prompt = crate::prompts::get_init_prompt().to_string();
                self.spawn_agent_turn(init_prompt, true);
            }
            return;
        }
        if text.trim() == "/compact" {
            if self.has_running_turn() {
                self.push_system_message(
                    "⏳ Please wait for the current task to finish before compacting.",
                );
                return;
            }
            self.push_system_message("🔄 Compacting conversation history...");
            self.spawn_compact_turn();
            return;
        }
        // Session / memory browsers (slash-only; no Ctrl bindings).
        // Accept common plurals as aliases.
        let slash = text.trim();
        if matches!(slash, "/session" | "/sessions") {
            let _ = self.event_tx.send(AppEvent::ToggleSessions);
            return;
        }
        if matches!(slash, "/memory" | "/memories") {
            let _ = self.event_tx.send(AppEvent::ToggleMemory);
            return;
        }
        if matches!(slash, "/undo") {
            self.open_undo_picker();
            return;
        }
        // /model            → open the model picker popup
        // /model <profile>  → switch directly to that profile (no popup)
        if slash == "/model" {
            let rest = text.trim().strip_prefix("/model").unwrap_or("").trim();
            if rest.is_empty() {
                self.open_model_picker();
            } else {
                self.switch_model_direct(rest);
            }
            return;
        }
        // /skills — force the daemon to rescan its skill directories so
        // newly installed/removed skills appear without a daemon restart.
        // The daemon reload runs in the async loop; the local prompt/completion
        // refresh is re-derived from disk by the SkillsReloaded handler.
        if slash == "/skills" {
            self.push_system_message("🔄 Reloading skills…");
            let _ = self.event_tx.send(AppEvent::SkillsReloadRequested);
            self.phase = AgentPhase::Idle;
            return;
        }
        // /mcp          → list MCP servers (reads the daemon's server list)
        // /mcp reload   → trigger the daemon's MCP hot reload and echo the
        //                 per-server action summary. Unknown sub-args are not
        //                 silently treated as a listing.
        if slash == "/mcp" || slash.starts_with("/mcp ") {
            let rest = slash.strip_prefix("/mcp").unwrap_or("").trim();
            match rest {
                "" => {
                    let _ = self.event_tx.send(AppEvent::McpListRequested);
                }
                "reload" => {
                    self.push_system_message("🔄 Reloading MCP configuration…");
                    let _ = self.event_tx.send(AppEvent::McpReloadRequested);
                }
                other => {
                    self.push_system_message(format!(
                        "Unknown /mcp argument: {other}. Usage: /mcp [reload]"
                    ));
                }
            }
            self.phase = AgentPhase::Idle;
            return;
        }
        if slash == "/server-side" {
            self.server_side_loop = !self.server_side_loop;
            self.push_system_message(format!(
                "server-side loop: {}",
                if self.server_side_loop { "ON" } else { "OFF" }
            ));
            self.phase = AgentPhase::Idle;
            return;
        }
        if text.trim() == "/help" {
            let commands = crate::tui::completion::CompletionEngine::default_builtin_commands()
                .into_iter()
                .map(|command| format!("/{} — {}", command.name, command.description))
                .collect::<Vec<_>>()
                .join("\n");
            self.push_system_message(format!(
                "Available commands:\n{}\n\n! <command> - Run a shell command directly and show its output",
                commands
            ));
            self.phase = AgentPhase::Idle;
            return;
        }

        // NOTE: UserPromptSubmit hook is now fired inside AgentLoop::process_input_inner
        // (await + 10s timeout), so injected fragments can flow into the per-turn
        // <system-reminder> block. The previous fire-and-forget tokio::spawn was
        // removed in §3 of the system-reminder-channel change.

        // Route unrecognized slash commands via CommandRouter.
        // This catches workflow invocations like /comet or /verify
        // that are not handled by the built-in checks above.
        let trimmed = text.trim();
        if trimmed.starts_with('/') {
            if let Some(ref router) = self.command_router {
                match router.route(&text) {
                    crate::runtime::command::RouteResult::Workflow {
                        name,
                        command,
                        args,
                    } => {
                        // Fire SlashCommand hooks asynchronously
                        {
                            let hm = self.hook_manager.clone();
                            let sid = self.session_id.clone();
                            let cmd = command.clone();
                            let a = args.clone();
                            let cwd = std::env::current_dir().unwrap_or_default();
                            tokio::spawn(async move {
                                let ctx = crate::runtime::hooks::HookContext {
                                    event: "SlashCommand".to_string(),
                                    tool_name: Some(cmd.clone()),
                                    tool_input: Some(serde_json::json!({
                                        "command": cmd,
                                        "args": a,
                                    })),
                                    tool_result: None,
                                    session_id: Some(sid),
                                    working_directory: cwd.to_string_lossy().to_string(),
                                    timestamp: chrono::Utc::now().to_rfc3339(),
                                    comet_phase: None,
                                    workflow_state: None,
                                    variables: Default::default(),
                                };
                                hm.fire(
                                    &crate::runtime::hooks::HookEvent::SlashCommand,
                                    &ctx,
                                    None,
                                    None,
                                )
                                .await;
                            });
                        }
                        // Show friendly status message
                        self.push_system_message(format!("Starting {} workflow...", name));
                        let agent_input = crate::runtime::command::workflow_invocation_prompt(
                            &name, &command, &args, &text,
                        );
                        self.pending_inputs
                            .push_back(PendingInput::internal(text.clone(), agent_input));
                        if !self.has_running_turn() {
                            self.start_next_turn();
                        }
                        return;
                    }
                    crate::runtime::command::RouteResult::Unknown {
                        command,
                        suggestions,
                    } => {
                        let msg = if suggestions.is_empty() {
                            format!(
                                "Unknown command: /{}. Type /help for available commands.",
                                command
                            )
                        } else {
                            format!(
                                "Unknown command: /{}. Did you mean: /{}?",
                                command,
                                suggestions.join(", /")
                            )
                        };
                        self.push_system_message(msg);
                        return;
                    }
                    // BuiltIn — already handled above
                    crate::runtime::command::RouteResult::BuiltIn => {}
                    // NotSlash — can't happen here (already checked starts_with('/'))
                    crate::runtime::command::RouteResult::NotSlash => {}
                }
            }
        }
        if self.mode == AgentMode::PlanMode {
            self.phase = AgentPhase::Thinking;
            self.pending_inputs.push_back(PendingInput::new(text));
            self.start_next_turn();
            // PlanMode now persists across turns — the agent detects plan
            // confirmation replies and skips re-planning automatically.
            return;
        }
        self.pending_inputs.push_back(PendingInput::new(text));
        if !self.has_running_turn() {
            self.start_next_turn();
        }
    }

    /// Run a bang command on the daemon (persistent shell: streaming output,
    /// interruptible, cwd carried between commands). The block is created by
    /// the first `AppEvent::ShellOutput`, nothing is pushed locally.
    ///
    /// In client-side mode the session-event SSE reader is normally absent
    /// (it only exists for server-side runs), so make sure it is running and
    /// wait for its subscription to be live BEFORE posting — otherwise the
    /// first events would have no receiver.
    ///
    /// I-1: on a brand-new client-side session the daemon does not know the
    /// locally minted id yet, and `GET /sessions/:id/events` answers 404 for
    /// unknown ids. Subscribing first therefore never becomes ready and the
    /// shell events reach no receiver. When the one-time initial-upsert flag
    /// is still set, do the same lightweight PUT the first server-side run
    /// does so `resolve_session` can find the session, then subscribe. The
    /// upsert happens at most once per session, so this adds no per-`!` disk
    /// write and no repeated empty session records.
    ///
    /// N-1: the upsert runs as a prelude *inside* the reader task, and the
    /// handle stored in `session_event_reader` is that task's — so a later
    /// respawn aborts the real reader instead of detaching an inner one.
    /// If the upsert fails, the flag stays set, so the next `!` retries the
    /// upsert (and replaces the still-404-ing reader) rather than posting
    /// into a session the daemon has never heard of.
    pub(super) fn start_bang_command(&mut self, command: String) {
        let upsert = self.initial_upsert_plan();
        if self.session_event_reader.is_none() || upsert.is_some() {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let client = self.daemon_client.clone();
            let session_id = self.session_id.clone();
            let tx = self.event_tx.clone();
            if upsert.is_some() {
                // The reader must not start subscribing until the upsert has
                // made the id resolvable, otherwise it burns its backoff on a
                // guaranteed 404 and `ready` can never fire. This also
                // replaces a reader left over from a just-started server-side
                // run whose own upsert has not landed yet.
                self.respawn_session_event_reader_after(upsert, Some(ready_tx));
            } else {
                self.respawn_session_event_reader(Some(ready_tx));
            }
            tokio::spawn(async move {
                let subscribed = tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false);
                if !subscribed {
                    tracing::warn!(
                        "session event reader not ready before bang command; posting anyway"
                    );
                }
                if let Err(e) = client.post_shell_command(&session_id, &command).await {
                    let _ = tx.send(AppEvent::SystemNotice(format!(
                        "! `{command}` failed to start: {e:#}"
                    )));
                }
            });
            return;
        }
        let client = self.daemon_client.clone();
        let session_id = self.session_id.clone();
        let tx = self.event_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = client.post_shell_command(&session_id, &command).await {
                let _ = tx.send(AppEvent::SystemNotice(format!(
                    "! `{command}` failed to start: {e:#}"
                )));
            }
        });
    }

    /// Snapshot of the state needed to perform the one-time initial upsert
    /// for the current session, or `None` when the daemon already knows the
    /// id (`session_needs_initial_upsert == false`).
    ///
    /// Mirrors `start_server_side_run`: only a locally minted startup id may
    /// take this path. Loaded/created sessions are initialised with the flag
    /// false, so an existing daemon session is never overwritten from here.
    fn initial_upsert_plan(&self) -> Option<InitialUpsertPlan> {
        if !self
            .session_needs_initial_upsert
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        Some(InitialUpsertPlan {
            client: self.daemon_client.clone(),
            session_id: self.session_id.clone(),
            session_name: self.session_name.clone(),
            history: self.conversation_history.clone(),
            ui_messages: self
                .committed_messages
                .iter()
                .map(UIMessage::to_session_ui_message)
                .collect(),
            needs_initial_upsert: self.session_needs_initial_upsert.clone(),
            save_lock: self.session_save_lock.clone(),
        })
    }
}

/// Cloned state for the one-time initial session upsert performed before the
/// first `!` on a fresh client-side session. Split out of `App` so the
/// spawned task owns no borrow of the app.
pub(super) struct InitialUpsertPlan {
    client: crate::tui::client::DaemonClient,
    session_id: String,
    session_name: String,
    history: std::sync::Arc<tokio::sync::Mutex<Vec<ChatMessage>>>,
    ui_messages: Vec<crate::context::SessionUiMessage>,
    needs_initial_upsert: std::sync::Arc<std::sync::atomic::AtomicBool>,
    save_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl InitialUpsertPlan {
    /// Perform the upsert. `Ok` means the id is now resolvable (or another
    /// writer already made it so); `Err` keeps the caller on the legacy
    /// best-effort path.
    pub(super) async fn run(&self) -> anyhow::Result<()> {
        // Same lock as generic TUI saves and the server-side run claim, so an
        // in-flight save finishes first and no concurrent writer can interleave.
        let _save_guard = self.save_lock.lock().await;
        if !self
            .needs_initial_upsert
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        if self.client.session_exists(&self.session_id).await? {
            self.needs_initial_upsert
                .store(false, std::sync::atomic::Ordering::Release);
            return Ok(());
        }
        let history = self.history.lock().await.clone();
        self.client
            .save_session(
                &self.session_id,
                &self.session_name,
                &history,
                &self.ui_messages,
            )
            .await?;
        self.needs_initial_upsert
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

/// Returns true if the (trimmed) first line starts with `!`, i.e. the user
/// intends a bang command - even if the command body is empty (bare `!`).
fn is_bang_input(text: &str) -> bool {
    text.lines()
        .next()
        .unwrap_or("")
        .trim_start()
        .starts_with('!')
}

/// Parse a bang command from user input.
///
/// Returns the command body when the (trimmed) first line starts with `!`.
/// The leading `!` and any spaces immediately after it are stripped, so
/// `!ls`, `! ls`, and `!  ls -la` all yield `ls -la`. Returns `None` for
/// non-`!` input or a bare `!` with no command body.
fn parse_bang_command(text: &str) -> Option<String> {
    let first_line = text.lines().next().unwrap_or("").trim_start();
    let rest = first_line.strip_prefix('!')?;
    let command = rest.trim_start();
    if command.is_empty() {
        return None;
    }
    Some(command.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::watcher::SettingsHandle;
    use crate::config::Settings;
    use crate::tui::client::DaemonClient;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::sse::{Event, Sse};
    use axum::routing::get;
    use axum::routing::{post, put};
    use axum::{Json, Router};
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct ClearCapture {
        cancellations: Arc<AtomicUsize>,
        saves: Arc<AtomicUsize>,
        creations: Arc<AtomicUsize>,
        reject_cancel: bool,
        create_delay: Duration,
    }

    async fn capture_cancel(State(capture): State<ClearCapture>) -> StatusCode {
        capture.cancellations.fetch_add(1, Ordering::SeqCst);
        if capture.reject_cancel {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::NO_CONTENT
        }
    }

    async fn accept_save(State(capture): State<ClearCapture>) -> StatusCode {
        capture.saves.fetch_add(1, Ordering::SeqCst);
        StatusCode::NO_CONTENT
    }

    async fn create_cleared_session(
        State(capture): State<ClearCapture>,
    ) -> Json<serde_json::Value> {
        tokio::time::sleep(capture.create_delay).await;
        capture.creations.fetch_add(1, Ordering::SeqCst);
        Json(serde_json::json!({
            "id": "cleared-session",
            "name": "New Session",
            "created_at": "",
            "updated_at": "",
            "messages": [],
            "ui_messages": []
        }))
    }

    async fn assert_clear_cancels_and_adopts(local_run_gate: bool) {
        let capture = ClearCapture {
            create_delay: Duration::default(),
            ..ClearCapture::default()
        };
        let router = Router::new()
            .route("/api/v1/sessions", post(create_cleared_session))
            .route("/api/v1/sessions/:id", put(accept_save))
            .route("/api/v1/sessions/:id/cancel", post(capture_cancel))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind clear protocol server");
        let address = listener.local_addr().expect("clear server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve clear protocol server");
        });
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(format!("http://{address}")),
            "active-session".to_string(),
            settings,
        );
        app.committed_messages.push(UIMessage {
            role: MessageRole::User,
            content: "running".to_string(),
            tool_name: None,
            content_collapsed: false,
            tool_collapsed: false,
            tool_running: false,
            tool_args: None,
            diff_data: None,
            tool_metadata: None,
        });
        app.server_side_loop = true;
        app.server_side_turn_active = local_run_gate;

        app.submit_input("/clear".to_string());

        tokio::time::timeout(Duration::from_secs(2), async {
            while app.session_id != "cleared-session" {
                let event = app
                    .event_rx
                    .recv()
                    .await
                    .expect("app event channel remains open");
                app.handle_event(event).await;
            }
        })
        .await
        .expect("clear must adopt the session it creates");
        assert_eq!(capture.cancellations.load(Ordering::SeqCst), 1);
        assert_eq!(capture.creations.load(Ordering::SeqCst), 1);
        assert_eq!(
            capture.saves.load(Ordering::SeqCst),
            0,
            "daemon-owned history must not be overwritten during clear"
        );
        assert!(!app.server_side_turn_active);
        assert!(app.pending_inputs.is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn clear_cancels_active_server_run_and_adopts_created_session() {
        assert_clear_cancels_and_adopts(true).await;
    }

    #[tokio::test]
    async fn clear_cancels_daemon_continuation_without_a_local_run_gate() {
        assert_clear_cancels_and_adopts(false).await;
    }

    #[tokio::test]
    async fn clear_does_not_orphan_new_session_when_server_cancel_fails() {
        let capture = ClearCapture {
            reject_cancel: true,
            ..ClearCapture::default()
        };
        let router = Router::new()
            .route("/api/v1/sessions", post(create_cleared_session))
            .route("/api/v1/sessions/:id", put(accept_save))
            .route("/api/v1/sessions/:id/cancel", post(capture_cancel))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed-clear protocol server");
        let address = listener.local_addr().expect("failed-clear server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve failed-clear protocol server");
        });
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(format!("http://{address}")),
            "active-session".to_string(),
            settings,
        );
        app.committed_messages.push(UIMessage {
            role: MessageRole::User,
            content: "running".to_string(),
            tool_name: None,
            content_collapsed: false,
            tool_collapsed: false,
            tool_running: false,
            tool_args: None,
            diff_data: None,
            tool_metadata: None,
        });
        app.server_side_loop = true;
        app.server_side_turn_active = true;

        app.submit_input("/clear".to_string());

        tokio::time::timeout(Duration::from_secs(2), async {
            while !app
                .committed_messages
                .iter()
                .any(|message| message.content.contains("无法取消当前会话"))
            {
                let event = app
                    .event_rx
                    .recv()
                    .await
                    .expect("app event channel remains open");
                app.handle_event(event).await;
            }
        })
        .await
        .expect("cancel failure must restore the old session");
        assert_eq!(app.session_id, "active-session");
        assert_eq!(capture.cancellations.load(Ordering::SeqCst), 1);
        assert_eq!(capture.creations.load(Ordering::SeqCst), 0);
        assert!(app.server_side_turn_active);
        assert!(app.pending_inputs.is_empty());

        server.abort();
    }

    /// `/clear` failing to cancel must restore the same automation session it
    /// was on, so its origin badge has to survive the failed reset. The
    /// restore path replays `HistoryLoaded { metadata: None }`, which means
    /// "no metadata supplied by this event", not "the session lost its origin".
    #[tokio::test]
    async fn failed_clear_keeps_automation_origin_badge() {
        let capture = ClearCapture {
            reject_cancel: true,
            ..ClearCapture::default()
        };
        let router = Router::new()
            .route("/api/v1/sessions", post(create_cleared_session))
            .route("/api/v1/sessions/:id", put(accept_save))
            .route("/api/v1/sessions/:id/cancel", post(capture_cancel))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed-clear origin server");
        let address = listener
            .local_addr()
            .expect("failed-clear origin server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve failed-clear origin server");
        });
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(format!("http://{address}")),
            "automation-session".to_string(),
            settings,
        );
        app.session_origin = Some(crate::tui::app::SessionOrigin {
            automation_name: "standup".to_string(),
            triggered_at: Some("2026-12-29T09:00:00Z".to_string()),
            connector: None,
        });
        app.committed_messages.push(UIMessage {
            role: MessageRole::User,
            content: "scheduled run".to_string(),
            tool_name: None,
            tool_args: None,
            content_collapsed: false,
            tool_collapsed: false,
            tool_running: false,
            diff_data: None,
            tool_metadata: None,
        });
        app.server_side_loop = true;
        app.server_side_turn_active = true;

        app.submit_input("/clear".to_string());

        tokio::time::timeout(Duration::from_secs(2), async {
            while !app
                .committed_messages
                .iter()
                .any(|message| message.content.contains("无法取消当前会话"))
            {
                let event = app
                    .event_rx
                    .recv()
                    .await
                    .expect("app event channel remains open");
                app.handle_event(event).await;
            }
        })
        .await
        .expect("cancel failure must restore the old session");
        assert_eq!(app.session_id, "automation-session");
        assert_eq!(
            app.session_origin
                .as_ref()
                .map(crate::tui::app::SessionOrigin::label),
            Some("Automation · standup · 12/29 09:00".to_string()),
            "the restored session is the same automation session"
        );

        server.abort();
    }

    // ── is_bang_input ──────────────────────────────────────────

    #[test]
    fn is_bang_input_plain_command() {
        assert!(is_bang_input("!ls"));
        assert!(is_bang_input("! ls -la"));
        assert!(is_bang_input("  !echo hi"));
    }

    #[test]
    fn is_bang_input_bare_bang() {
        // Bare `!` is still a bang input (so we can show a usage hint).
        assert!(is_bang_input("!"));
    }

    #[test]
    fn is_bang_input_non_bang() {
        assert!(!is_bang_input("ls"));
        assert!(!is_bang_input("/clear"));
        assert!(!is_bang_input("hello world"));
        assert!(!is_bang_input(""));
    }

    #[test]
    fn is_bang_input_multiline_first_line_wins() {
        // Only the first line matters.
        assert!(is_bang_input("!ls\necho hi"));
        assert!(!is_bang_input("echo hi\n!ls"));
    }

    // ── parse_bang_command ─────────────────────────────────────

    #[test]
    fn parse_bang_no_space() {
        assert_eq!(parse_bang_command("!ls"), Some("ls".to_string()));
    }

    #[test]
    fn parse_bang_with_space() {
        assert_eq!(parse_bang_command("! ls -la"), Some("ls -la".to_string()));
    }

    #[test]
    fn parse_bang_multiple_spaces() {
        assert_eq!(
            parse_bang_command("!  cargo build"),
            Some("cargo build".to_string())
        );
    }

    #[test]
    fn parse_bang_bare_bang_returns_none() {
        assert_eq!(parse_bang_command("!"), None);
    }

    #[test]
    fn parse_bang_only_spaces_after_bang() {
        assert_eq!(parse_bang_command("!   "), None);
    }

    #[test]
    fn parse_bang_non_bang_returns_none() {
        assert_eq!(parse_bang_command("/clear"), None);
        assert_eq!(parse_bang_command("hello"), None);
        assert_eq!(parse_bang_command(""), None);
    }

    #[test]
    fn parse_bang_with_leading_whitespace() {
        // Leading whitespace is stripped by trim_start outside `!`.
        assert_eq!(
            parse_bang_command("  !cargo build"),
            Some("cargo build".to_string())
        );
    }

    // ── start_bang_command (daemon dispatch) ──────────────────

    fn build_app() -> App {
        let client = DaemonClient::new("http://localhost:0".to_string());
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        App::new(client, "test-bang".to_string(), settings)
    }

    /// bang 分发不再本地 push 消息：块由首个 ShellOutput 事件建立。
    #[tokio::test]
    async fn bang_command_does_not_push_a_local_message() {
        let mut app = build_app();
        let before = app.committed_messages.len();
        app.start_bang_command("echo hi".to_string());
        // 给 spawn 的任务一个调度机会；它只会发 HTTP（连不上会 SystemNotice），
        // 绝不会 push `$ echo hi`。
        tokio::task::yield_now().await;
        assert!(
            !app.committed_messages[before..]
                .iter()
                .any(|m| m.content.starts_with("$ echo hi")),
            "no local `$ cmd` block"
        );
        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
    }

    // ── I-1: client-side 全新会话首个 `!` 必须先 upsert 再订阅 ──────

    #[derive(Clone, Default)]
    struct BangCapture {
        /// PUT /sessions/:id 次数（轻量 upsert）。
        upserts: Arc<AtomicUsize>,
        /// POST /sessions/:id/shell 次数。
        shells: Arc<AtomicUsize>,
        /// 收到 shell POST 时是否已有活跃 SSE 订阅者。
        subscribed_at_post: Arc<std::sync::atomic::AtomicBool>,
        /// 活跃 SSE 连接数。
        live_subscribers: Arc<AtomicUsize>,
        /// 拒绝 upsert（模拟 daemon 不可用），用于降级路径。
        reject_upsert: bool,
    }

    async fn bang_upsert(State(capture): State<BangCapture>) -> StatusCode {
        if capture.reject_upsert {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        capture.upserts.fetch_add(1, Ordering::SeqCst);
        StatusCode::NO_CONTENT
    }

    /// GET /sessions/:id — 复刻 daemon 的存在性语义：upsert 过才 200。
    async fn bang_session_exists(State(capture): State<BangCapture>) -> StatusCode {
        if capture.upserts.load(Ordering::SeqCst) == 0 {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::OK
        }
    }

    /// SSE 端点：只有 upsert 过（`upserts > 0`）才接受订阅；否则 404，
    /// 复刻 daemon `get_session_events` 的 `resolve_session` 语义。
    /// 连接断开（客户端 abort / drop body）时递减 `live_subscribers`，
    /// 这样测试可以断言「活跃订阅恰好一个」而不是「曾经连上过」。
    async fn bang_subscribe(
        State(capture): State<BangCapture>,
    ) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
        if capture.upserts.load(Ordering::SeqCst) == 0 {
            return Err(StatusCode::NOT_FOUND);
        }
        capture.live_subscribers.fetch_add(1, Ordering::SeqCst);
        // 递减 guard：无论是客户端断开还是 server 任务被 abort，body 被
        // drop 时都会走这里。
        struct Disconnect(Arc<AtomicUsize>);
        impl Drop for Disconnect {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let guard = Disconnect(capture.live_subscribers.clone());
        // `once` 持有 future，future 持有 guard；future 永远 pending，直到
        // 整个 Sse body 被 drop（连接关闭）才释放。
        let stream = futures::stream::once(async move {
            let _guard = guard;
            std::future::pending::<Result<Event, Infallible>>().await
        });
        Ok(Sse::new(stream))
    }

    async fn bang_shell(State(capture): State<BangCapture>) -> Json<serde_json::Value> {
        capture.shells.fetch_add(1, Ordering::SeqCst);
        capture.subscribed_at_post.store(
            capture.live_subscribers.load(Ordering::SeqCst) > 0,
            Ordering::SeqCst,
        );
        Json(serde_json::json!({ "generation": 1 }))
    }

    async fn bang_server(capture: BangCapture) -> (String, tokio::task::JoinHandle<()>) {
        let router = Router::new()
            .route(
                "/api/v1/sessions/:id",
                get(bang_session_exists).put(bang_upsert),
            )
            .route("/api/v1/sessions/:id/events", get(bang_subscribe))
            .route("/api/v1/sessions/:id/shell", post(bang_shell))
            .with_state(capture);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind bang upsert server");
        let address = listener.local_addr().expect("bang server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve bang upsert server");
        });
        (format!("http://{address}"), server)
    }

    /// 全新会话（daemon 尚不知道该 id）首个 `!`：必须先轻量 upsert 让
    /// SSE 订阅成功，再 POST shell —— 否则事件无订阅者、块永不渲染。
    #[tokio::test]
    async fn first_bang_on_fresh_session_upserts_before_posting() {
        let capture = BangCapture::default();
        let (base, server) = bang_server(capture.clone()).await;
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(base),
            "fresh-local-session".to_string(),
            settings,
        );
        assert!(
            app.session_needs_initial_upsert
                .load(std::sync::atomic::Ordering::Acquire),
            "precondition: a locally minted startup id is unknown to the daemon"
        );

        app.start_bang_command("echo hi".to_string());

        tokio::time::timeout(Duration::from_secs(3), async {
            while capture.shells.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shell POST must be issued");

        assert_eq!(
            capture.upserts.load(Ordering::SeqCst),
            1,
            "the fresh session must be upserted exactly once before the shell POST"
        );
        assert!(
            capture.subscribed_at_post.load(Ordering::SeqCst),
            "the SSE subscription must be live before the shell POST"
        );
        assert!(
            !app.session_needs_initial_upsert
                .load(std::sync::atomic::Ordering::Acquire),
            "a successful upsert closes the one-time creation path"
        );

        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
        server.abort();
    }

    /// 已被 daemon 已知的会话（`session_needs_initial_upsert == false`）
    /// 不得在 `!` 前重复 upsert。
    #[tokio::test]
    async fn bang_on_known_session_does_not_upsert_again() {
        let capture = BangCapture {
            upserts: Arc::new(AtomicUsize::new(1)),
            ..BangCapture::default()
        };
        let (base, server) = bang_server(capture.clone()).await;
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(base),
            "known-session".to_string(),
            settings,
        );
        app.session_needs_initial_upsert = Arc::new(std::sync::atomic::AtomicBool::new(false));

        app.start_bang_command("echo hi".to_string());

        tokio::time::timeout(Duration::from_secs(3), async {
            while capture.shells.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shell POST must be issued");

        assert_eq!(
            capture.upserts.load(Ordering::SeqCst),
            1,
            "only the pre-existing upsert counts; no extra PUT before bang"
        );
        assert!(capture.subscribed_at_post.load(Ordering::SeqCst));

        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
        server.abort();
    }

    /// upsert 失败时保留 5s 降级路径：仍发 POST，并提示用户。
    #[tokio::test]
    async fn bang_still_posts_when_upsert_fails() {
        let capture = BangCapture {
            reject_upsert: true,
            ..BangCapture::default()
        };
        let (base, server) = bang_server(capture.clone()).await;
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(base),
            "fresh-session-upsert-fails".to_string(),
            settings,
        );

        app.start_bang_command("echo hi".to_string());

        tokio::time::timeout(Duration::from_secs(9), async {
            while capture.shells.load(Ordering::SeqCst) == 0 {
                let event = match tokio::time::timeout(
                    Duration::from_millis(50),
                    app.event_rx.recv(),
                )
                .await
                {
                    Ok(Some(event)) => event,
                    _ => continue,
                };
                app.handle_event(event).await;
            }
        })
        .await
        .expect("shell POST must still be issued after the upsert fallback");

        assert_eq!(capture.shells.load(Ordering::SeqCst), 1);

        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
        server.abort();
    }

    /// reader 已存在（如刚启动的 server-side run）但 session 尚未 upsert
    /// 时，仍必须先 upsert 再订阅，而不是沿用会 404 的旧 reader。
    #[tokio::test]
    async fn bang_with_stale_reader_still_upserts_before_posting() {
        let capture = BangCapture::default();
        let (base, server) = bang_server(capture.clone()).await;
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(base),
            "fresh-session-with-reader".to_string(),
            settings,
        );
        // 模拟 server-side run 刚 respawn 了 reader、其 upsert 尚未落地。
        app.respawn_session_event_reader(None);
        assert!(app.session_event_reader.is_some());
        assert!(app
            .session_needs_initial_upsert
            .load(std::sync::atomic::Ordering::Acquire));

        app.start_bang_command("echo hi".to_string());

        tokio::time::timeout(Duration::from_secs(3), async {
            while capture.shells.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shell POST must be issued");

        assert_eq!(capture.upserts.load(Ordering::SeqCst), 1);
        assert!(capture.subscribed_at_post.load(Ordering::SeqCst));

        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
        server.abort();
    }

    // ── N-1: 后续 respawn 必须杀掉「真」reader，不得泄漏内部订阅 ──────
    //
    // Round-1 把 upsert 包装任务的 JoinHandle 存进了 `session_event_reader`，
    // 真正的 SSE reader 是包装任务内部另一个 `tokio::spawn`。后续任何
    // respawn 对包装任务 `abort()` 只取消包装层，内部 reader 被 detach 继续
    // 重连 —— 同一会话两个 reader 各持局部 cursor，所有事件双份投递
    // （server-side 模式 ContentDelta 无去重直接 push_str）。

    /// 等待 `live_subscribers` 到达 `count`，超时返回 false。
    async fn wait_for_subscribers(capture: &BangCapture, count: usize) -> bool {
        tokio::time::timeout(Duration::from_secs(3), async {
            while capture.live_subscribers.load(Ordering::SeqCst) < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    }

    /// bang 之后模拟后续 turn 的 respawn（`turn.rs` / `/clear` 路径）：
    /// daemon 侧必须仍然只有 **一个** 活跃 SSE 订阅，且 upsert 恰好一次。
    #[tokio::test]
    async fn respawn_after_bang_keeps_exactly_one_live_subscription() {
        let capture = BangCapture::default();
        let (base, server) = bang_server(capture.clone()).await;
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(base),
            "fresh-session-then-respawn".to_string(),
            settings,
        );

        app.start_bang_command("echo hi".to_string());

        // 首个 bang：upsert → 订阅 → POST shell。
        tokio::time::timeout(Duration::from_secs(3), async {
            while capture.shells.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shell POST must be issued");
        assert!(
            wait_for_subscribers(&capture, 1).await,
            "the first bang must establish a live SSE subscription"
        );

        // 后续 server-side turn / `/clear` 的 respawn：abort 旧 reader，再 spawn。
        app.respawn_session_event_reader(None);
        // 新 reader 必须建立自己的订阅（若 abort 也误杀了新 reader，这里
        // 会超时 —— 防止「修法变成谁都不连」）。
        tokio::time::timeout(Duration::from_secs(3), async {
            // 旧 reader 被 abort 后释放连接 → 新 reader 订阅。两者交错，
            // 计数可能短暂为 0、1 或 2，所以等到「至少一次新连接」。
            while capture.live_subscribers.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the respawn must establish a new live SSE subscription");
        // 给被 abort 的旧 reader 一个调度窗口去关闭连接（axum 在 drop
        // Sse body 时递减计数）。
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert_eq!(
            capture.live_subscribers.load(Ordering::SeqCst),
            1,
            "aborting the stored handle must cancel the REAL reader; a detached \
             inner reader keeps a second subscription alive and double-delivers"
        );
        assert_eq!(
            capture.upserts.load(Ordering::SeqCst),
            1,
            "the upsert runs exactly once; the plain respawn must not re-upsert"
        );

        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
        server.abort();
    }

    /// 直接单测：对 `respawn_session_event_reader_after` 产出的 handle 调
    /// `abort()` 后，内部 connect loop 不再重连。
    ///
    /// mock 的 SSE body 每次在短延迟后关闭，迫使 reader 不断重连（订阅
    /// 计数持续增长）。abort 之后计数必须趋于平稳 —— 若 handle 只是包装
    /// 层，被 detach 的内部 reader 会继续重连、计数继续增长。
    #[tokio::test]
    async fn aborting_the_stored_handle_stops_the_inner_connect_loop() {
        /// SSE 立刻关闭，reader 会 backoff 后重连；统计订阅次数。
        async fn subscribe_then_close(
            State(capture): State<BangCapture>,
        ) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode>
        {
            if capture.upserts.load(Ordering::SeqCst) == 0 {
                return Err(StatusCode::NOT_FOUND);
            }
            capture.live_subscribers.fetch_add(1, Ordering::SeqCst);
            Ok(Sse::new(futures::stream::empty()))
        }
        let capture = BangCapture::default();
        let router = Router::new()
            .route(
                "/api/v1/sessions/:id",
                get(bang_session_exists).put(bang_upsert),
            )
            .route("/api/v1/sessions/:id/events", get(subscribe_then_close))
            .route("/api/v1/sessions/:id/shell", post(bang_shell))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind reconnect server");
        let address = listener.local_addr().expect("reconnect server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve reconnect server");
        });
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(format!("http://{address}")),
            "fresh-session-abort".to_string(),
            settings,
        );

        let plan = app.initial_upsert_plan();
        assert!(
            plan.is_some(),
            "precondition: fresh session needs an upsert"
        );
        app.respawn_session_event_reader_after(plan, None);

        // 等 reader 至少连上 2 次（进入重连循环）。
        tokio::time::timeout(Duration::from_secs(5), async {
            while capture.live_subscribers.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader must reconnect at least twice");

        let handle = app
            .session_event_reader
            .take()
            .expect("a reader handle must be stored");
        handle.abort();
        let at_abort = capture.live_subscribers.load(Ordering::SeqCst);
        // 给一个 backoff 周期（250ms 起）以上的窗口。
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(
            capture.live_subscribers.load(Ordering::SeqCst),
            at_abort,
            "after abort the connect loop must not reconnect"
        );
        assert_eq!(capture.upserts.load(Ordering::SeqCst), 1);

        server.abort();
    }
}
