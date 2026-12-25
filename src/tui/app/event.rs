//! Event handling for the TUI application.

use super::types::*;
use super::App;
use crate::prompts::{self, PromptContext};
use crate::tui::components::subagent_focus_view::FocusViewState;
use crate::tui::traits::EventHandler;
use crate::tui::util::{
    agent_phase_from_event, compute_collapse_state, extract_diff_data, extract_tool_metadata,
    format_tool_result, tool_label,
};
use std::collections::HashMap;

impl App {
    pub(super) async fn handle_event(&mut self, event: AppEvent) {
        // Derive phase from event (pure function); fall back to current.
        //
        // When `suppress_phase_updates` is set (after /clear or cancel),
        // ignore stale phase-changing events from a just-aborted turn so
        // the status bar doesn't flip back to "Thinking". The flag is
        // cleared when a new turn starts (spawn_agent_turn).
        if let Some(next_phase) = agent_phase_from_event(&event) {
            if self.suppress_phase_updates {
                tracing::debug!(
                    prev = ?self.phase,
                    skipped = ?next_phase,
                    "Suppressing stale phase update after turn cancellation"
                );
            } else {
                if self.phase != next_phase {
                    tracing::info!(
                        prev = ?self.phase,
                        next = ?next_phase,
                        "Agent phase transition"
                    );
                }
                self.phase = next_phase;
            }
        }
        // Panel-owned events dispatch to the component that owns the state
        // (`tui::traits::EventHandler`) before the main match; consumed
        // events never reach it. This is the decomposition path for the
        // giant match — migrate further panels here over time.
        if self.memory_state.handle_event(&event) {
            return;
        }
        if self.session_state.handle_event(&event) {
            return;
        }
        if self.plan_panel_state.handle_event(&event) {
            return;
        }
        match event {
            AppEvent::KeyEvent(key) => self.handle_key_event(*key),
            AppEvent::Paste(text) => {
                for c in text.chars() {
                    self.input_box.textarea.insert_char(c);
                }
                self.input_box.update_style();
            }
            AppEvent::MouseScrolled(delta) => {
                // Focus view timeline: scroll_offset is lines-from-bottom
                // (0 = newest). ScrollUp → older (add); ScrollDown → newer
                // (sub), re-engaging auto_scroll at the bottom. Mouse wheel
                // is the only way to scroll the timeline (read-only area).
                if let Some(ref mut focus) = self.subagent_focus {
                    if delta > 0 {
                        focus.scroll_offset = focus.scroll_offset.saturating_add(delta as usize);
                        focus.auto_scroll = false;
                    } else {
                        focus.scroll_offset = focus.scroll_offset.saturating_sub((-delta) as usize);
                        if focus.scroll_offset == 0 {
                            focus.auto_scroll = true;
                        }
                    }
                    return;
                }
                if self.session_state.visible {
                    // Session list: keyboard navigation only, ignore mouse scroll
                    return;
                }
                // Main chat scroll: 0 = bottom (newest), larger = further up (older)
                if delta > 0 {
                    // ScrollUp: see OLDER content → further from bottom
                    self.scroll_offset = self.scroll_offset.saturating_add(delta as u16);
                } else {
                    // ScrollDown: see NEWER content → closer to bottom
                    self.scroll_offset = self.scroll_offset.saturating_sub((-delta) as u16);
                    // If scrolled back to bottom, resume auto-scroll for future content
                    if self.scroll_offset == 0 {
                        self.user_scrolled = false;
                        return;
                    }
                }
                self.user_scrolled = true;
            }
            AppEvent::ToggleCollapseAll => {
                // While the subagent focus view is open, Ctrl+E toggles fold of
                // all tool calls in the focus timeline (same as `t`) and must
                // not touch the main chat's collapse state.
                if let Some(ref mut focus) = self.subagent_focus {
                    focus.toggle_fold_all();
                } else {
                    // Real toggle: if anything is currently expanded, collapse everything;
                    // otherwise expand everything. We only flip the field that's relevant
                    // for each message's role to avoid no-op toggles on user/system rows.
                    let any_expanded = self.committed_messages.iter().any(|m| match m.role {
                        MessageRole::Assistant => !m.content_collapsed,
                        MessageRole::Tool => !m.tool_collapsed,
                        _ => false,
                    });
                    let collapse = any_expanded;
                    for m in &mut self.committed_messages {
                        match m.role {
                            MessageRole::Assistant => m.content_collapsed = collapse,
                            MessageRole::Tool => m.tool_collapsed = collapse,
                            _ => {}
                        }
                    }
                }
            }
            AppEvent::ToggleCollapseLatest => {
                // While the subagent focus view is open, Ctrl+O toggles fold of
                // the last tool call in the focus timeline and must not touch
                // the main chat's collapse state.
                if let Some(ref mut focus) = self.subagent_focus {
                    focus.toggle_fold_latest();
                } else {
                    // Real toggle for the last message: flip only the field that
                    // controls visibility for its role.
                    // If the last message belongs to a derived tool-run group,
                    // Enter toggles the GROUP expansion instead of the single
                    // message's collapse state.
                    let last_idx = self.committed_messages.len().saturating_sub(1);
                    let run_items = crate::tui::components::tool_runs::derive_tool_runs(
                        &self.committed_messages,
                    );
                    let group_start = run_items.iter().find_map(|item| {
                        if let crate::tui::components::tool_runs::ToolRunItem::Group {
                            members,
                            ..
                        } = item
                        {
                            members.contains(&last_idx).then(|| members[0])
                        } else {
                            None
                        }
                    });
                    if let Some(first_idx) = group_start {
                        if !self.tool_run_expanded.remove(&first_idx) {
                            self.tool_run_expanded.insert(first_idx);
                        }
                    } else if let Some(last) = self.committed_messages.last_mut() {
                        match last.role {
                            MessageRole::Assistant => {
                                last.content_collapsed = !last.content_collapsed;
                            }
                            MessageRole::Tool => {
                                last.tool_collapsed = !last.tool_collapsed;
                            }
                            _ => {}
                        }
                    }
                }
            }
            AppEvent::Submit(text) => {
                // NOTE: do NOT clear the subagent tree here. A prompt submitted
                // while a turn is still running is only queued (see submit_input),
                // and clearing the tree would hide the running subagents and
                // block entering the focus view. The tree is cleared at the
                // start of the next turn (TurnStarted) and on abort
                // (TurnAborted, covering /clear and turn failures).
                self.submit_input(text);
            }
            AppEvent::PreparingTools if self.streaming_content.is_empty() => {
                // Show "preparing..." hint in streaming area immediately
                self.streaming_content = "\u{23F3} preparing tools...".to_string();
                self.streaming_active = true;
            }
            AppEvent::PreparingTools => {}
            AppEvent::ContentDelta(text) => {
                self.streaming_content.push_str(&text);
                self.streaming_active = true;
                // Auto-scroll: keep at bottom when streaming and user hasn't manually scrolled
                if !self.user_scrolled {
                    self.scroll_offset = 0;
                }
            }
            AppEvent::StreamDone { .. } => {
                // Commit real streamed content (skip the "preparing tools..." hint)
                let content = std::mem::take(&mut self.streaming_content);
                let is_hint = content.starts_with('\u{23F3}');
                if !content.is_empty() && !is_hint {
                    self.committed_messages.push(UIMessage {
                        role: MessageRole::Assistant,
                        content,
                        tool_name: None,
                        tool_args: None,
                        content_collapsed: false,
                        tool_collapsed: true,
                        tool_running: false,
                        diff_data: None,
                        tool_metadata: None,
                    });
                }
                self.streaming_active = false;
                // Only reset scroll position if user was at auto-scroll bottom.
                // If the user scrolled up to read older content mid-stream,
                // preserve their position across stream completion.
                if !self.user_scrolled {
                    self.scroll_offset = 0;
                }
            }
            AppEvent::ToolStart { name, args } => {
                // Clear any "preparing tools..." hint
                self.streaming_content.clear();
                self.streaming_active = false;
                self.has_running_tool = true;
                self.last_tool_name = Some(tool_label(&name, &args));
                self.committed_messages.push(UIMessage {
                    role: MessageRole::Tool,
                    content: String::new(),
                    tool_name: Some(name.clone()),
                    tool_args: Some(args.clone()),
                    content_collapsed: false,
                    tool_collapsed: true,
                    tool_running: true,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            AppEvent::ToolResult {
                name,
                args,
                content,
                metadata: _,
            } => {
                if name == "background" {
                    // The command may finish after the local turn and trigger
                    // daemon-owned continuation with no local busy gate.
                    self.mark_daemon_owned_session_history();
                }
                let diff_data = extract_diff_data(&name, &args, &content);
                let tool_metadata = extract_tool_metadata(&content);
                let just_bypassed = tool_metadata
                    .as_ref()
                    .and_then(|m| m.get("sandbox_bypassed"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                // Tool completed, clear running state for spinner
                self.has_running_tool = false;
                // Replace the placeholder ToolStart message with the result
                // BEFORE any system notice so `last` still points at the tool row.
                if let Some(last) = self.committed_messages.last_mut() {
                    if last.role == MessageRole::Tool
                        && last.tool_running
                        && last.tool_name.as_deref() == Some(&name)
                    {
                        // task/delegate tools: keep the entry compact — the
                        // subagent's full output lives in the focus view now.
                        last.content = if name == "task" || name == "delegate" {
                            "→ focus view for details".to_string()
                        } else {
                            format_tool_result(&name, &args, &content)
                        };
                        last.tool_collapsed = true;
                        last.tool_running = false;
                        last.diff_data = diff_data;
                        last.tool_metadata = tool_metadata;
                    } else {
                        let formatted = format_tool_result(&name, &args, &content);
                        self.committed_messages.push(UIMessage {
                            role: MessageRole::Tool,
                            content: formatted,
                            tool_name: Some(name),
                            tool_args: Some(args),
                            content_collapsed: false,
                            tool_collapsed: true,
                            tool_running: false,
                            diff_data,
                            tool_metadata,
                        });
                    }
                }
                // Sticky session badge when shell ran outside OS sandbox.
                if just_bypassed && !self.sandbox_bypassed_session {
                    self.sandbox_bypassed_session = true;
                    self.committed_messages.push(UIMessage {
                        role: MessageRole::System,
                        content: "⚠ Sandbox bypassed — command ran outside OS isolation \
                                  (Yolo degrade, settings disabled, or backend unavailable). \
                                  Status bar shows ⚠ SANDBOX BYPASS for this session."
                            .to_string(),
                        tool_name: None,
                        content_collapsed: false,
                        tool_collapsed: true,
                        tool_running: false,
                        tool_args: None,
                        diff_data: None,
                        tool_metadata: None,
                    });
                }
            }
            AppEvent::Connecting { .. } => {
                // Phase transition handled by agent_phase_from_event;
                // status bar renders the phase label ("connecting...").
            }
            AppEvent::StreamError(msg) => {
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: format!("⚠ {}", msg),
                    tool_name: None,
                    content_collapsed: false,
                    tool_collapsed: true,
                    tool_running: false,
                    tool_args: None,
                    diff_data: None,
                    tool_metadata: None,
                });
                self.streaming_active = false;
            }
            AppEvent::ContextCompacted {
                summary_chars,
                compressed_len,
            } => {
                self.compaction_boundary = compressed_len;
                // Compaction succeeded — surface it so the user can see the
                // context window was compressed (and how much survived as a
                // summary). Collapsed by default to avoid cluttering the chat.
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: format!(
                        "Conversation compacted — earlier history replaced with a {}-char summary; recent results kept inline.",
                        summary_chars
                    ),
                    tool_name: None,
                    content_collapsed: true,
                    tool_collapsed: true,
                    tool_running: false,
                    tool_args: None,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            AppEvent::Tick if self.has_running_tool => {
                self.spinner_frame = self.spinner_frame.wrapping_add(1);
            }
            AppEvent::Tick => {
                // Throttle the task-group claim poll to 500ms so idle polling
                // does not generate excessive HTTP traffic. Only poll when no
                // turn is running.
                let should_poll = !self.has_running_turn()
                    && self
                        .last_claim_attempt
                        .map(|t| t.elapsed() >= std::time::Duration::from_millis(500))
                        .unwrap_or(true);
                if should_poll {
                    self.last_claim_attempt = Some(std::time::Instant::now());
                    self.poll_ready_task_groups().await;
                }
            }
            AppEvent::ConfigChanged(new_settings) => {
                // Rebuild system messages from new settings; keep runtime mode's
                // sandbox/approval (Shift+Tab), not hard-coded workspace-write/never.
                let prompt_ctx = PromptContext::new()
                    .with_cwd(
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            .display()
                            .to_string(),
                    )
                    .with_shell(std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string()))
                    .with_sandbox(self.mode.prompt_sandbox_mode())
                    .with_approval(self.mode.prompt_approval_policy())
                    .with_collaboration(
                        new_settings
                            .prompt
                            .collaboration_mode
                            .clone()
                            .unwrap_or_default(),
                    )
                    .with_codegraph_state(crate::mcp::codegraph::probe_install_state(
                        &new_settings,
                    ));
                let project_root =
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                let wgenty_sections = crate::utils::project::read_wgenty_md_sections(&project_root);
                let agents_sections = crate::utils::project::read_agents_md_sections(&project_root);

                // Load skills inventory (including external skills)
                let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
                // load_from_dirs appends "skills" to each base dir, so pass
                // base dirs (resolver returns .../skills paths).
                let skills_dirs =
                    crate::knowledge::SkillRootResolver::roots_with(&home, &project_root)
                        .iter()
                        .map(|r| {
                            r.skills_root
                                .parent()
                                .unwrap_or(&r.skills_root)
                                .to_path_buf()
                        })
                        .collect::<Vec<_>>();
                let skill_loader =
                    crate::knowledge::loader::SkillLoader::load_from_dirs(&skills_dirs);
                let mut skill_inventory: Vec<crate::prompts::SkillEntry> = Vec::new();
                for name in skill_loader.skill_names() {
                    if !crate::knowledge::should_expose_skill_by_default(&name) {
                        continue;
                    }
                    if let Some(skill) = skill_loader.load_skill(&name) {
                        skill_inventory.push(crate::prompts::SkillEntry {
                            name,
                            description: skill.description.clone(),
                        });
                    }
                }

                // Merge external skills
                let external_registry_roots =
                    crate::knowledge::SkillRootResolver::roots_with(&home, &project_root);
                if let Ok(external_registry) =
                    crate::knowledge::ExternalSkillRegistry::discover(external_registry_roots)
                {
                    for skill_def in external_registry.list() {
                        if !crate::knowledge::should_expose_skill_by_default(
                            &skill_def.canonical_name,
                        ) {
                            continue;
                        }
                        if !skill_inventory
                            .iter()
                            .any(|s| s.name == skill_def.canonical_name)
                        {
                            skill_inventory.push(crate::prompts::SkillEntry {
                                name: skill_def.canonical_name.clone(),
                                description: skill_def.description.clone(),
                            });
                        }
                    }
                }

                let prompt_ctx = prompt_ctx
                    .with_skills(skill_inventory)
                    .with_wgenty_md(wgenty_sections)
                    .with_agents_md(agents_sections)
                    .with_global_memories(self.prompt_context.global_memories.clone());
                let assembled = prompts::assemble_instructions(&new_settings, &prompt_ctx);
                self.assembled_instructions = assembled;
                self.codegraph_status = super::detect_codegraph_status(&new_settings);
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: "Settings reloaded".to_string(),
                    tool_name: None,
                    content_collapsed: false,
                    tool_collapsed: true,
                    tool_running: false,
                    tool_args: None,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            AppEvent::TurnStarted { .. } => {
                // Fresh turn. Only clear the previous turn's subagent state
                // when no subagents are still active — background subagents
                // (task tool `background` mode) outlive the main turn and must
                // stay visible/selectable. Clearing them would hide the status
                // bar and block entering their focus view.
                if self.subagent_tree.clear_if_idle() {
                    self.completed_at.clear();
                    self.subagent_focus = None;
                    self.inspector.visible = self.inspector.was_visible_before_focus;
                    self.subagent_status_bar_selected = 0;
                }
                self.turn_started_at = Some(std::time::Instant::now());
            }
            AppEvent::TurnComplete => {
                let was_server_side = self.server_side_turn_active;
                // Fire Stop hook asynchronously
                {
                    let hm = self.hook_manager.clone();
                    let sid = self.session_id.clone();
                    tokio::spawn(async move {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        let ctx = crate::runtime::hooks::HookContext {
                            event: "Stop".to_string(),
                            tool_name: None,
                            tool_input: None,
                            tool_result: Some("stop".to_string()),
                            session_id: Some(sid),
                            working_directory: cwd.to_string_lossy().to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            comet_phase: None,
                            workflow_state: None,
                            variables: Default::default(),
                        };
                        hm.fire(&crate::runtime::hooks::HookEvent::Stop, &ctx, None, None)
                            .await;
                    });
                }
                let snapshot = self.subagent_tree.clone();
                let key = format!("turn_{}", chrono::Utc::now().timestamp_millis());
                self.subagent_history.insert(key, snapshot);
                self.turn_count += 1;
                self.current_turn_handle = None;
                self.server_side_turn_active = false;
                self.last_abort_reason = None; // normal completion clears
                self.turn_started_at = None;
                // Finalize the most recent TurnRecord's message_end_idx for
                // /undo rollback. Uses the live conversation_history length so
                // the record captures exactly how many messages exist at turn
                // completion.
                let hist_len = self.conversation_history.lock().await.len();
                self.finalize_turn_end(hist_len);
                // The daemon persists server-side turns after emitting
                // TurnComplete. Saving the TUI snapshot here can race that
                // final write and overwrite newer daemon-owned history.
                if !was_server_side {
                    self.spawn_save_session();
                }
                if !self.pending_inputs.is_empty() {
                    self.start_next_turn();
                }
            }
            AppEvent::ServerTurnTerminated if self.server_side_turn_active => {
                // Unlike TurnComplete, an SSE/run failure has no successful
                // turn to finalize or persist. It only releases the daemon-run
                // gate and lets an already queued input proceed.
                self.server_side_turn_active = false;
                self.turn_started_at = None;
                if !self.pending_inputs.is_empty() {
                    self.start_next_turn();
                }
            }
            AppEvent::ServerTurnTerminated => {}
            AppEvent::TurnAborted { ref reason } => {
                // Fire Stop hook asynchronously
                {
                    let hm = self.hook_manager.clone();
                    let sid = self.session_id.clone();
                    let reason_str = format!("aborted: {:?}", reason);
                    tokio::spawn(async move {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        let ctx = crate::runtime::hooks::HookContext {
                            event: "Stop".to_string(),
                            tool_name: None,
                            tool_input: None,
                            tool_result: Some(reason_str),
                            session_id: Some(sid),
                            working_directory: cwd.to_string_lossy().to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            comet_phase: None,
                            workflow_state: None,
                            variables: Default::default(),
                        };
                        hm.fire(&crate::runtime::hooks::HookEvent::Stop, &ctx, None, None)
                            .await;
                    });
                }
                self.last_abort_reason = Some(reason.clone());
                self.server_side_turn_active = false;
                // Aborted turn (e.g. /clear via cancel_current_turn, or a turn
                // failure): clear the subagent tree so stale subagents don't
                // linger in the status bar. cancel_current_turn does not emit
                // Cancelled updates for running subagents, so without this the
                // bar would keep showing them as Running.
                self.subagent_tree.clear();
                self.completed_at.clear();
                self.subagent_focus = None;
                self.inspector.visible = self.inspector.was_visible_before_focus;
                self.subagent_status_bar_selected = 0;
                self.turn_started_at = None;
            }
            AppEvent::TurnContextCaptured(turn_ctx) => {
                if self.turn_contexts.len() >= TURN_CONTEXT_CAPACITY {
                    self.turn_contexts.remove(0);
                }
                self.turn_contexts.push(turn_ctx);
                // Sync inspector with latest data (don't auto-jump to latest)
                self.inspector.sync(&self.turn_contexts);
            }
            AppEvent::SessionUsageUpdated { session_id, usage } => {
                // Ignore asynchronous refreshes that belong to a session the
                // TUI has already switched away from.
                if session_id != self.session_id {
                    return;
                }
                // Refreshes are asynchronous; a slower earlier query must not
                // overwrite a newer monotonic ledger snapshot.
                if self
                    .session_usage
                    .as_ref()
                    .is_none_or(|current| usage.calls >= current.calls)
                {
                    self.session_usage = Some(usage);
                }
            }
            AppEvent::PermissionRequired {
                tool_name,
                reason,
                rule,
                responder,
            } => {
                tracing::info!(
                    "🔐 App: showing permission panel for tool '{}' (rule: '{}')",
                    tool_name,
                    rule
                );
                // Yolo mode: auto-approve all permissions
                if self.mode == AgentMode::Yolo {
                    let _ = responder
                        .0
                        .expect("responder exists in auto-approve mode")
                        .send(PermissionResponse::AllowOnce);
                    return;
                }
                // AcceptEdits: match on tool_name, not session_rule.
                // session_rule is often `path:…` / `command:…` and never equals a tool name.
                if self.mode == AgentMode::AcceptEdits
                    && self
                        .mode
                        .to_root_permission_mode()
                        .auto_approves(&tool_name)
                {
                    let _ = responder
                        .0
                        .expect("responder exists in auto-approve mode")
                        .send(PermissionResponse::AllowOnce);
                    return;
                }
                self.permission_state.show(reason, rule, responder);
            }
            AppEvent::QuestionAsked {
                question,
                options,
                multi_select,
                responder,
            } => {
                self.question_state
                    .show(question, options, multi_select, responder);
            }
            AppEvent::ServerPermissionRequired {
                request_id,
                tool,
                reason,
                rule,
            } => {
                self.permission_state.show_server(
                    format!("{tool}: {reason}"),
                    rule,
                    request_id,
                    self.daemon_client.clone(),
                );
            }
            AppEvent::ServerQuestionAsked {
                request_id,
                question,
                options,
                multi_select,
            } => {
                let opts: Vec<QuestionOption> = serde_json::from_value(options).unwrap_or_default();
                self.question_state.show_server(
                    question,
                    opts,
                    multi_select,
                    request_id,
                    self.daemon_client.clone(),
                );
            }
            AppEvent::SubagentTraceProgress(progress) if self.server_side_loop => {
                // Only the server-side loop lacks the scoped-view poller, so
                // apply trace progress directly here. Client-side mode
                // populates the tree via `AgentLocalView` polling; upsert
                // there would fight `replace_local`'s periodic clear.
                let progress = *progress;
                // Live delta goes into the focus view's per-node buffer before
                // the tree upsert; terminal status clears the buffer there.
                if let Some(ref mut focus) = self.subagent_focus {
                    focus.observe_progress(&progress);
                }
                self.subagent_tree.upsert(progress);
                if let Some(ref mut focus) = self.subagent_focus {
                    focus.rebuild(&self.subagent_tree);
                }
            }
            AppEvent::ServerPermissionResolved { request_id }
                if self.permission_state.visible
                    && self.permission_state.server_request_id.as_deref() == Some(&request_id) =>
            {
                // Another device (or the daemon itself) resolved the request;
                // dismiss the matching popup without re-sending a decision.
                // `dismiss` only clears local state - it never POSTs.
                let _ = self.permission_state.dismiss();
            }
            AppEvent::ServerQuestionResolved { request_id }
                if self.question_state.visible
                    && self.question_state.server_request_id.as_deref() == Some(&request_id) =>
            {
                // Clear without responding: the daemon already has the answer
                // (resolved elsewhere), so we must not POST a duplicate.
                self.question_state.clear_without_respond();
            }
            AppEvent::ToggleSessions => {
                if self.session_state.visible {
                    self.session_state.dismiss();
                } else {
                    // Close memory panel if open (single overlay at a time).
                    self.memory_state.dismiss();
                    // Show the panel immediately with an empty list so the user
                    // sees feedback right away; the actual list is loaded async.
                    self.session_state.show(Vec::new());
                    let client = self.daemon_client.clone();
                    let tx = self.event_tx.clone();
                    tokio::spawn(async move {
                        match client.list_sessions().await {
                            Ok(sessions) => {
                                let _ = tx.send(AppEvent::SessionListLoaded(sessions));
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "Failed to list sessions");
                                // Still update with empty list so the panel is visible
                                let _ = tx.send(AppEvent::SessionListLoaded(Vec::new()));
                            }
                        }
                    });
                }
            }
            AppEvent::ToggleMemory => {
                if self.memory_state.visible {
                    self.memory_state.dismiss();
                } else {
                    self.session_state.dismiss();
                    self.memory_state.show_loading();
                    let mm = self.memory_manager.clone();
                    let tx = self.event_tx.clone();
                    tokio::spawn(async move {
                        // Ensure disk state is loaded (idempotent if already warm).
                        if let Err(e) = mm.load().await {
                            tracing::warn!(error = %e, "Failed to load memories for browser");
                        }
                        let listed = mm.list_memories(None, 0).await;
                        let items =
                            listed
                                .into_iter()
                                .map(|(origin, entry)| {
                                    crate::tui::components::memory::MemoryListItem { origin, entry }
                                })
                                .collect();
                        let _ = tx.send(AppEvent::MemoryListLoaded(items));
                    });
                }
            }
            // Consumed by the panel EventHandler dispatch above; this arm
            // exists only to keep the match exhaustive.
            AppEvent::MemoryListLoaded(_)
            | AppEvent::SessionListLoaded(_)
            | AppEvent::TodosSnapshot(_) => {}
            AppEvent::DeleteMemory(origin, id) => {
                let mm = self.memory_manager.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match mm.delete_memory(origin, &id).await {
                        Ok(removed) => {
                            if !removed {
                                tracing::warn!(
                                    memory_id = %id,
                                    "Memory not found for deletion (already gone?)"
                                );
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Failed to delete memory");
                        }
                    }
                    // Refresh the browser list regardless of outcome so the
                    // UI reflects the current on-disk state.
                    if let Err(e) = mm.load().await {
                        tracing::warn!(error = %e, "Failed to reload memories after delete");
                    }
                    let listed = mm.list_memories(None, 0).await;
                    let items = listed
                        .into_iter()
                        .map(
                            |(o, entry)| crate::tui::components::memory::MemoryListItem {
                                origin: o,
                                entry,
                            },
                        )
                        .collect();
                    let _ = tx.send(AppEvent::MemoryListLoaded(items));
                });
            }
            AppEvent::ReinforceMemory(origin, id) => {
                let mm = self.memory_manager.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    if !mm.reinforce_memory(&id).await {
                        tracing::warn!(memory_id = %id, origin = ?origin, "reinforce: memory not found");
                    }
                    // Reload + refresh so the displayed hit_count / importance
                    // reflects the new effective_importance.
                    if let Err(e) = mm.load().await {
                        tracing::warn!(error = %e, "Failed to reload memories after reinforce");
                    }
                    let listed = mm.list_memories(None, 0).await;
                    let items = listed
                        .into_iter()
                        .map(
                            |(o, entry)| crate::tui::components::memory::MemoryListItem {
                                origin: o,
                                entry,
                            },
                        )
                        .collect();
                    let _ = tx.send(AppEvent::MemoryListLoaded(items));
                });
            }
            AppEvent::PenalizeMemory(origin, id) => {
                let mm = self.memory_manager.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    if !mm.penalize_memory(&id).await {
                        tracing::warn!(memory_id = %id, origin = ?origin, "penalize: memory not found");
                    }
                    if let Err(e) = mm.load().await {
                        tracing::warn!(error = %e, "Failed to reload memories after penalize");
                    }
                    let listed = mm.list_memories(None, 0).await;
                    let items = listed
                        .into_iter()
                        .map(
                            |(o, entry)| crate::tui::components::memory::MemoryListItem {
                                origin: o,
                                entry,
                            },
                        )
                        .collect();
                    let _ = tx.send(AppEvent::MemoryListLoaded(items));
                });
            }
            AppEvent::DeleteSession(id) => {
                let client = self.daemon_client.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    let _ = client.delete_session(&id).await;
                    // Refresh session list after deletion
                    if let Ok(sessions) = client.list_sessions().await {
                        let _ = tx.send(AppEvent::SessionListLoaded(sessions));
                    }
                });
            }
            AppEvent::HistoryLoaded {
                messages,
                ui_messages,
            } => {
                self.committed_messages.clear();
                self.tool_run_expanded.clear();
                self.sandbox_bypassed_session = false;

                if !ui_messages.is_empty() {
                    // Prefer the human-facing UI track (preserves system notices,
                    // diffs, tool metadata, collapse state after compact).
                    self.committed_messages = ui_messages
                        .into_iter()
                        .map(UIMessage::from_session_ui_message)
                        .collect();
                } else {
                    // Legacy sessions: rebuild a poorer UI from model messages.
                    let mut tool_use_map: HashMap<String, (String, serde_json::Value)> =
                        HashMap::new();
                    for msg in &messages {
                        if let Some(tool_calls) = &msg.tool_calls {
                            for tc in tool_calls {
                                let args = serde_json::from_str(&tc.function.arguments)
                                    .unwrap_or(serde_json::Value::Null);
                                tool_use_map
                                    .insert(tc.id.clone(), (tc.function.name.clone(), args));
                            }
                        }
                    }

                    for msg in &messages {
                        match msg.role.as_str() {
                            "system" => continue,
                            "tool" => {
                                let (tool_name, tool_args) = msg
                                    .tool_call_id
                                    .as_ref()
                                    .and_then(|id| tool_use_map.get(id))
                                    .map(|(n, a)| (Some(n.clone()), Some(a.clone())))
                                    .unwrap_or_else(|| (msg.tool_call_id.clone(), None));
                                let role = MessageRole::Tool;
                                let content = msg.content.clone().unwrap_or_default();
                                let (content_collapsed, tool_collapsed) =
                                    compute_collapse_state(&role, &content);
                                self.committed_messages.push(UIMessage {
                                    role,
                                    content,
                                    tool_name,
                                    tool_args,
                                    content_collapsed,
                                    tool_collapsed,
                                    tool_running: false,
                                    diff_data: None,
                                    tool_metadata: None,
                                });
                            }
                            "user" | "assistant" => {
                                let role = if msg.role == "user" {
                                    MessageRole::User
                                } else {
                                    MessageRole::Assistant
                                };
                                let raw_content = msg.content.clone().unwrap_or_default();
                                // Steered ("send now") injections carry a
                                // `<steered-user-message>` envelope for the
                                // model; reload shows what the user typed.
                                let content = if msg.role == "user" {
                                    crate::agent::runtime::strip_steered_user_message(&raw_content)
                                } else {
                                    raw_content
                                };
                                let (content_collapsed, tool_collapsed) =
                                    compute_collapse_state(&role, &content);
                                self.committed_messages.push(UIMessage {
                                    role,
                                    content,
                                    tool_name: None,
                                    tool_args: None,
                                    content_collapsed,
                                    tool_collapsed,
                                    tool_running: false,
                                    diff_data: None,
                                    tool_metadata: None,
                                });
                            }
                            _ => continue,
                        }
                    }
                }
                self.scroll_offset = 0;
                self.user_scrolled = false;
            }
            AppEvent::UndoResult(output) => {
                self.committed_messages.push(UIMessage {
                    role: MessageRole::Tool,
                    content: output.clone(),
                    tool_name: Some("undo".to_string()),
                    tool_args: Some(serde_json::json!({})),
                    tool_metadata: None,
                    content_collapsed: false,
                    tool_collapsed: false,
                    tool_running: false,
                    diff_data: extract_diff_data("undo", &serde_json::json!({}), &output),
                });
            }
            AppEvent::UndoRequested { turn_id, scope } => {
                // Run the async rollback (chat truncation + code rollback via
                // the daemon CheckpointStore), then echo the resulting
                // `UndoReport` as a system message so the user sees what was
                // rolled back.
                let report = self.undo_to_turn(&turn_id, scope).await;
                self.push_system_message(format!("{:?}", report));
            }
            AppEvent::RefreshUndoFileCounts => {
                // Spawn an async fetch of per-turn checkpoint file counts; the
                // result lands via `UndoFileCountsReady`. Failure is non-fatal:
                // the turn picker keeps rendering with file_count = 0.
                let client = self.daemon_client.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match client.list_checkpoints().await {
                        Ok(infos) => {
                            let _ = event_tx.send(AppEvent::UndoFileCountsReady(infos));
                        }
                        Err(e) => {
                            tracing::debug!(
                                error = %e,
                                "list_checkpoints failed; /undo file counts stay 0"
                            );
                        }
                    }
                });
            }
            AppEvent::UndoFileCountsReady(infos) => {
                self.apply_file_counts(&infos);
            }
            AppEvent::RefreshModels => {
                // Async fetch of the switchable model list; result lands via
                // ModelsReady. Failure is non-fatal: the picker shows a hint.
                let client = self.daemon_client.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match client.list_models().await {
                        Ok(options) => {
                            let _ = event_tx.send(AppEvent::ModelsReady(options));
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, "list_models failed; /model picker empty");
                            let _ = event_tx.send(AppEvent::ModelsReady(Vec::new()));
                        }
                    }
                });
            }
            AppEvent::ModelsReady(options) => {
                if options.is_empty() {
                    self.push_system_message(
                        "No models configured. Add a `models.providers` map to \
                         ~/.wgenty-code/settings.json (see WGENTY.md) to enable switching.",
                    );
                    return;
                }
                // Drop the "Loading…" placeholder by opening the picker; the
                // picker overlay visually replaces the trailing system message.
                self.model_picker = Some(
                    crate::tui::components::model_picker::ModelPickerState::new(options),
                );
            }
            AppEvent::ModelSwitchRequested { profile } => {
                let client = self.daemon_client.clone();
                let event_tx = self.event_tx.clone();
                let profile_clone = profile.clone();
                tokio::spawn(async move {
                    match client.switch_model(&profile_clone).await {
                        Ok(result) => {
                            let _ = event_tx.send(AppEvent::ModelSwitched {
                                profile: profile_clone,
                                label: result.label,
                                model_name: result.model_name,
                                provider: result.provider,
                            });
                        }
                        Err(e) => {
                            let _ = event_tx.send(AppEvent::ModelSwitchFailed(format!("{e:#}")));
                        }
                    }
                });
            }
            AppEvent::ModelSwitched {
                profile: _,
                label,
                model_name,
                provider,
            } => {
                // The daemon already persisted to disk and updated its live
                // handle. Reload our local settings_lock from disk so every
                // TUI read (welcome banner, status bar, context bar) reflects
                // the new active model on the next frame.
                match crate::config::Settings::load() {
                    Ok(s) => *self.settings_lock.write().expect("lock poisoned: settings") = s,
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to reload settings after model switch")
                    }
                }
                let provider_str = provider.as_deref().unwrap_or("");
                self.push_system_message(format!(
                    "✓ Switched to {label}  ({model_name} · {provider_str})"
                ));
                self.phase = crate::state::agent_phase::AgentPhase::Idle;
            }
            AppEvent::ModelSwitchFailed(msg) => {
                self.push_system_message(format!("Model switch failed: {msg}"));
                self.phase = crate::state::agent_phase::AgentPhase::Idle;
            }
            AppEvent::SkillsReloadRequested => {
                // 1) Ask the daemon to rescan (serves /skills API, the
                //    load_skill tool, and server-side sessions).
                // 2) Re-run the local discovery pipeline so this TUI's
                //    system prompt inventory + completion engine stay in
                //    sync with disk. Both run off-thread; results land via
                //    SkillsReloaded / SkillsReady.
                let client = self.daemon_client.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match client.reload_skills().await {
                        Ok(count) => {
                            let _ = event_tx.send(AppEvent::SkillsReloaded { count });
                        }
                        Err(e) => {
                            let _ = event_tx.send(AppEvent::SkillsReloadFailed(format!("{e:#}")));
                        }
                    }
                });
                {
                    let event_tx = self.event_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let payload = super::discover_skills_payload();
                        let _ = event_tx.send(AppEvent::SkillsReady(Box::new(payload)));
                    });
                }
            }
            AppEvent::SkillsReloaded { count } => {
                self.push_system_message(format!(
                    "✓ Skills reloaded ({count} available). New/removed skills are now active."
                ));
                // /reload-skills 提交时 Submit 已把 phase 置为 Thinking；结果
                // 返回时仅在无真实 turn 运行时复位（同 /mcp 分支守卫）。
                if !self.has_running_turn() {
                    self.phase = crate::state::agent_phase::AgentPhase::Idle;
                }
            }
            AppEvent::SkillsReloadFailed(msg) => {
                self.push_system_message(format!(
                    "✗ Skills reload failed: {msg}\n  (local TUI inventory was still refreshed)"
                ));
                if !self.has_running_turn() {
                    self.phase = crate::state::agent_phase::AgentPhase::Idle;
                }
            }
            AppEvent::McpListRequested => {
                let client = self.daemon_client.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    let result = client
                        .list_mcp_servers()
                        .await
                        .map_err(|error| format!("{error:#}"));
                    let _ = event_tx.send(AppEvent::McpServersLoaded(result));
                });
            }
            AppEvent::McpReloadRequested => {
                let client = self.daemon_client.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    let result = client
                        .reload_mcp()
                        .await
                        .map_err(|error| format!("{error:#}"));
                    let _ = event_tx.send(AppEvent::McpReloaded(result));
                });
            }
            AppEvent::McpServersLoaded(Ok(servers)) => {
                let mut text = String::from("MCP servers:\n");
                for server in servers {
                    text.push_str(&format!(
                        "  {} — {} ({} tools, {} resources)\n",
                        server.name, server.status, server.tools_count, server.resources_count
                    ));
                }
                self.push_system_message(text);
                // Guard against the /mcp race: `AppEvent::Submit` sets
                // `phase = Thinking` before the slash command is recognized,
                // and the user may submit a real prompt while the (up to 60s)
                // daemon call is in flight. Only reset when no real turn is
                // running — same idiom as `open_model_picker` /
                // `open_undo_picker` (turn.rs).
                if !self.has_running_turn() {
                    self.phase = crate::state::agent_phase::AgentPhase::Idle;
                }
            }
            AppEvent::McpServersLoaded(Err(error)) => {
                self.push_system_message(format!("❌ /mcp failed: {error}"));
                if !self.has_running_turn() {
                    self.phase = crate::state::agent_phase::AgentPhase::Idle;
                }
            }
            AppEvent::McpReloaded(Ok(summary)) => {
                if !summary.changed {
                    self.push_system_message("✅ MCP 配置无变化（no-op）".to_string());
                } else {
                    let mut text = String::from("🔄 MCP reload:\n");
                    for action in summary.actions {
                        text.push_str(&match action.error {
                            Some(error) => {
                                format!("  {} {} — ❌ {}\n", action.action, action.name, error)
                            }
                            // skipped：有意不执行（auto_start=false 等），不是成功
                            // 也不是失败——单独标注，避免"connect ✅"的成功假象。
                            None if action.skipped => {
                                format!("  {} {} — ⏭ skipped\n", action.action, action.name)
                            }
                            None => format!("  {} {} — ✅\n", action.action, action.name),
                        });
                    }
                    self.push_system_message(text);
                }
                if !self.has_running_turn() {
                    self.phase = crate::state::agent_phase::AgentPhase::Idle;
                }
            }
            AppEvent::McpReloaded(Err(error)) => {
                self.push_system_message(format!("❌ /mcp reload failed: {error}"));
                if !self.has_running_turn() {
                    self.phase = crate::state::agent_phase::AgentPhase::Idle;
                }
            }
            AppEvent::AgentLocalView { view, generation } => {
                // P1: Discard stale views from a previous generation. After
                // `/clear` or a generation reset, old polling loops (if still
                // running) would send views with an outdated generation tag.
                // Comparing against `self.agent_generation` ensures only
                // current-generation views reach the tree.
                if generation != self.agent_generation {
                    tracing::debug!(
                        stale_generation = generation,
                        current_generation = self.agent_generation,
                        "Discarding stale AgentLocalView from previous generation"
                    );
                    return;
                }
                // Replace the tree with the scoped local view from the daemon,
                // but only when the view matches the current navigation scope.
                // Background polling always fetches the root view; if the user
                // has navigated into a child, a stale root-view update would
                // leak siblings into the selector and overwrite the navigated
                // scope.
                let view_ref = &*view;
                if self.agent_navigation.current.is_none() {
                    self.agent_navigation.current = Some(crate::tui::app::types::AgentViewFrame {
                        view: view_ref.clone(),
                        selected: 0,
                        breadcrumb_label: view_ref.self_view.agent_id.clone(),
                    });
                }
                let matches_current_scope = self
                    .agent_navigation
                    .current
                    .as_ref()
                    .map(|frame| frame.view.self_view.agent_id == view_ref.self_view.agent_id)
                    .unwrap_or(true);
                if matches_current_scope {
                    self.subagent_tree.replace_local(*view);
                    // P2: Populate `completed_at` for nodes that have reached a
                    // terminal status.  This activates the
                    // `COMPLETED_REMOVE_DELAY_SECS` auto-removal in
                    // `visible_node_ids`, so finished subagents fade out of the
                    // selector after 10 s instead of lingering indefinitely.
                    let now = std::time::Instant::now();
                    for (node_id, node) in &self.subagent_tree.nodes {
                        if node.progress.status.is_terminal() {
                            self.completed_at.entry(node_id.clone()).or_insert(now);
                        }
                    }
                }
                if let Some(ref mut focus) = self.subagent_focus {
                    focus.rebuild(&self.subagent_tree);
                }
            }
            AppEvent::BackgroundTaskResult(notification) => {
                // Push a system-level notification message to the chat so the
                // user sees subagent/background-task results without waiting for
                // the LLM to mention them in its response.
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: notification,
                    tool_name: None,
                    tool_args: None,
                    content_collapsed: false,
                    tool_collapsed: false,
                    tool_running: false,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            AppEvent::BackgroundTaskRecovered(result)
            | AppEvent::BackgroundTaskCompleted(result) => {
                if result.session_id.as_deref() != Some(self.session_id.as_str()) {
                    tracing::debug!(
                        result_session_id = ?result.session_id,
                        active_session_id = %self.session_id,
                        "dropping background result for inactive session"
                    );
                    return;
                }
                self.mark_daemon_owned_session_history();
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: result.format_completion_notification(),
                    tool_name: None,
                    tool_args: None,
                    content_collapsed: false,
                    tool_collapsed: false,
                    tool_running: false,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            AppEvent::SystemNotice(notice) => {
                self.committed_messages.push(UIMessage {
                    role: MessageRole::System,
                    content: notice,
                    tool_name: None,
                    tool_args: None,
                    content_collapsed: false,
                    tool_collapsed: false,
                    tool_running: false,
                    diff_data: None,
                    tool_metadata: None,
                });
            }
            AppEvent::SessionSwitched { from_id, id, name } => {
                // A newer switch request supersedes any in-flight completion.
                // Drop completions that don't match the latest requested
                // target (guards the simultaneous A→B / A→C case where
                // `session_id` is still the original session for both).
                if self
                    .session_state
                    .pending_switch
                    .as_deref()
                    .is_some_and(|pending| pending != id)
                {
                    tracing::debug!(
                        expected_session_id = %from_id,
                        active_session_id = %self.session_id,
                        "dropping stale completed session switch",
                    );
                    return;
                }
                if self.session_id != from_id {
                    tracing::debug!(
                        expected_session_id = %from_id,
                        active_session_id = %self.session_id,
                        "dropping stale completed session switch"
                    );
                    return;
                }
                self.session_state.pending_switch = None;
                if self.adopt_active_session(id.clone(), name) {
                    let client = self.daemon_client.clone();
                    let history = self.conversation_history.clone();
                    let tx = self.event_tx.clone();
                    tokio::spawn(async move {
                        let (session_result, usage_result) =
                            tokio::join!(client.load_session(&id), client.get_session_usage(&id),);
                        match usage_result {
                            Ok(usage) => {
                                let _ = tx.send(AppEvent::SessionUsageUpdated {
                                    session_id: id.clone(),
                                    usage,
                                });
                            }
                            Err(error) => {
                                tracing::debug!(
                                    session_id = %id,
                                    error = %error,
                                    "could not load session usage after switch"
                                );
                            }
                        }
                        match session_result {
                            Ok(resp) => {
                                let messages = resp.messages;
                                let ui_messages = resp.ui_messages;
                                {
                                    let mut h = history.lock().await;
                                    *h = messages.clone();
                                }
                                let _ = tx.send(AppEvent::HistoryLoaded {
                                    messages,
                                    ui_messages,
                                });
                            }
                            Err(error) => {
                                tracing::warn!(
                                    session_id = %id,
                                    error = %error,
                                    "failed to load session after transactional switch"
                                );
                                let _ = tx.send(AppEvent::SystemNotice(format!(
                                    "⚠ session switched but history could not be loaded: {error}"
                                )));
                            }
                        }
                    });
                }
            }
            AppEvent::SessionCleared { id, name } => {
                self.adopt_session_after_reset(id, name);
            }
            AppEvent::SessionClearFailed {
                suppress_phase_updates,
            } => {
                self.suppress_phase_updates = suppress_phase_updates;
            }
            AppEvent::AgentGenerationReset { generation } => {
                if generation == u64::MAX {
                    // Reset failed on the daemon: surface an actionable
                    // system message and retain the old generation rather
                    // than pretending cancellation succeeded.
                    self.committed_messages.push(UIMessage {
                        role: MessageRole::System,
                        content: "Failed to reset subagent generation; \
                                  obsolete subagents may still be running."
                            .to_string(),
                        tool_name: None,
                        tool_args: None,
                        content_collapsed: false,
                        tool_collapsed: false,
                        tool_running: false,
                        diff_data: None,
                        tool_metadata: None,
                    });
                    self.suppress_phase_updates = false;
                    return;
                }
                self.agent_generation = generation;
                self.subagent_tree.clear();
                self.completed_at.clear();
                self.agent_navigation = crate::tui::app::types::AgentNavigationState::default();
                // Obsolete generation's deliveries are now rejected by the
                // daemon; resume normal phase updates.
                self.suppress_phase_updates = false;
            }
            AppEvent::NavigateAgent { capability } => {
                // Descend into a direct child via its opaque capability.
                let client = self.daemon_client.clone();
                let session_id = self.session_id.clone();
                let cap = capability.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match client.navigate_agent_view(&session_id, &cap).await {
                        Ok(view) => {
                            let _ = event_tx.send(AppEvent::AgentViewNavigated(Box::new(view)));
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "navigate_agent_view failed");
                        }
                    }
                });
            }
            AppEvent::AgentViewNavigated(view) => {
                // Push the current frame (if any) and replace it with the
                // newly navigated view. A failed/stale capability leaves the
                // current view intact (we only get here on success).
                let new_self_id = view.self_view.agent_id.clone();
                let frame = crate::tui::app::types::AgentViewFrame {
                    view: (*view).clone(),
                    selected: 0,
                    breadcrumb_label: new_self_id.clone(),
                };
                if let Some(current) = self.agent_navigation.current.take() {
                    self.agent_navigation.back_stack.push(current);
                }
                self.agent_navigation.current = Some(frame);
                self.subagent_tree.replace_local(*view);
                if let Some(ref mut focus) = self.subagent_focus {
                    // Switch the focus view to the newly navigated agent.
                    // `rebuild` alone preserves the old `node_id`, so the
                    // timeline would stay pinned to the previous agent.
                    if let Some(state) = FocusViewState::build(&new_self_id, &self.subagent_tree) {
                        *focus = state;
                    } else {
                        focus.rebuild(&self.subagent_tree);
                    }
                }
            }
            AppEvent::NavigateAgentBack => {
                // Pop the back stack locally; no daemon round-trip needed.
                if let Some(prev) = self.agent_navigation.back_stack.pop() {
                    let prev_self_id = prev.view.self_view.agent_id.clone();
                    self.agent_navigation.current = Some(prev.clone());
                    self.subagent_tree.replace_local(prev.view);
                    if let Some(ref mut focus) = self.subagent_focus {
                        if let Some(state) =
                            FocusViewState::build(&prev_self_id, &self.subagent_tree)
                        {
                            *focus = state;
                        } else {
                            focus.rebuild(&self.subagent_tree);
                        }
                    }
                }
            }
            AppEvent::SaveSession => {
                // Fire-and-forget but serialized via session_save_lock so a
                // later exit flush cannot be overwritten by a slower earlier
                // TurnComplete save.
                self.spawn_save_session();
            }
            AppEvent::CtrlCPressed => {
                let now = std::time::Instant::now();
                if let Some(last) = self.last_ctrl_c {
                    if last.elapsed().as_millis() < 500 {
                        self.shutdown_flag
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        self.should_quit = true;
                        return;
                    }
                }
                self.last_ctrl_c = Some(now);
            }
            AppEvent::PlanUpdate(value) => {
                self.plan_panel_state.apply_update_value(&value);
            }
            AppEvent::MemoriesReady(lines) => {
                // Cross-session memory recall completed in the background at
                // startup. Populate the shared startup_memories so subsequent
                // turns inject them into the conversation context. Replacing
                // (not appending) is correct: recall fires once per session.
                self.startup_memories = lines;
            }
            AppEvent::GlobalMemoriesReady(lines) => {
                // Global memory loading completed in the background. Update
                // the shared prompt_context so every subsequent turn includes
                // the <global-memory> block in the system prompt, then
                // re-assemble system messages to pick up the new block.
                if lines.is_empty() {
                    return;
                }
                let mut new_ctx = (*self.prompt_context).clone();
                new_ctx.global_memories = lines;
                let new_ctx = std::sync::Arc::new(new_ctx);
                let settings = self
                    .settings_lock
                    .read()
                    .expect("lock poisoned: settings")
                    .clone();
                let assembled = prompts::assemble_instructions(&settings, &new_ctx);
                self.prompt_context = new_ctx;
                self.assembled_instructions = assembled;
            }
            AppEvent::SkillsReady(data) => {
                // Skill discovery completed in the background at startup.
                // Update the prompt context with the full skill inventory,
                // re-assemble system messages, and wire the external skill
                // registry + comet workflow commands. This runs after the
                // first frame so disk I/O never delays the first paint.
                let data = *data;

                // Store the external skill registry for the `skill` tool.
                self.external_skill_registry = data.external_skill_registry;

                // Register comet entry commands on the command router and
                // merge them into the completion engine for /-autocomplete.
                if !data.comet_entry_commands.is_empty() {
                    if let Some(ref mut router) = self.command_router {
                        router.register_workflow("comet", &data.comet_entry_commands);
                    }
                    if let Some(ref mut engine) = self.completion_engine {
                        engine.merge_from_entry_commands(&data.comet_entry_commands);
                    }
                }

                // Rebuild the prompt context with the discovered skills and
                // re-assemble the system messages so Layer 7 (skills_inventory)
                // is populated for subsequent turns.
                let mut new_ctx = (*self.prompt_context).clone();
                new_ctx.skills_inventory = data.skill_inventory;
                let new_ctx = std::sync::Arc::new(new_ctx);

                let settings = self
                    .settings_lock
                    .read()
                    .expect("lock poisoned: settings")
                    .clone();
                let assembled = prompts::assemble_instructions(&settings, &new_ctx);

                self.prompt_context = new_ctx;
                // System layers are prepended each API round from this cache;
                // conversation_history stays dialogue-only and is never seeded
                // with system messages (avoids duplication after SkillsReady).
                self.assembled_instructions = assembled;

                tracing::info!(
                    skill_count = self.prompt_context.skills_inventory.len(),
                    "skills loaded in background; system prompt re-assembled"
                );
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::watcher::SettingsHandle;
    use crate::config::Settings;
    use crate::state::agent_phase::AgentPhase;
    use crate::tui::app::PendingInput;
    use crate::tui::client::{DaemonClient, McpServerInfoDto, ReloadMcpSummaryDto};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    fn build_app() -> App {
        let client = DaemonClient::new("http://localhost:0".to_string());
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        App::new(client, "test-mcp".to_string(), settings)
    }

    fn mcp_servers_loaded_event() -> AppEvent {
        AppEvent::McpServersLoaded(Ok(vec![McpServerInfoDto {
            name: "context7".to_string(),
            status: "connected".to_string(),
            tools_count: 1,
            resources_count: 0,
        }]))
    }

    fn mcp_reloaded_event() -> AppEvent {
        AppEvent::McpReloaded(Ok(ReloadMcpSummaryDto {
            changed: false,
            actions: vec![],
        }))
    }

    /// 回归（final review I3）：skipped 的 action 必须渲染为"⏭ skipped"而
    /// 非成功 ✅。经 serde 反序列化构造（带 `skipped: true`），旧 DTO 缺
    /// 字段时 serde 会忽略未知字段 → 渲染退回 ✅ → 断言失败（RED）。
    fn mcp_reloaded_event_with_skipped() -> AppEvent {
        let dto: ReloadMcpSummaryDto = serde_json::from_value(serde_json::json!({
            "changed": true,
            "actions": [
                { "name": "alpha", "action": "connect", "error": null, "skipped": true }
            ]
        }))
        .expect("decode reload summary");
        AppEvent::McpReloaded(Ok(dto))
    }

    /// Drain background skills-discovery events spawned by `App::new` so they
    /// cannot race the phase assertions below (SkillsReady re-assembles the
    /// prompt but never touches phase; TurnStarted from a pending queue could).
    async fn drain_events(app: &mut App) {
        while let Ok(event) = app.event_rx.try_recv() {
            app.handle_event(event).await;
        }
    }

    #[tokio::test]
    async fn mcp_result_does_not_reset_phase_while_turn_is_running() {
        let mut app = build_app();
        drain_events(&mut app).await;

        // Scenario: /mcp reload issued while idle (phase -> Idle, request
        // spawned), then the user submits a real prompt before the (up to 60s)
        // daemon call returns. The turn is live: a JoinHandle exists.
        app.pending_inputs
            .push_back(PendingInput::new("real prompt".to_string()));
        app.current_turn_handle = Some(tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }));
        app.phase = AgentPhase::Thinking;

        for event in [mcp_servers_loaded_event(), mcp_reloaded_event()] {
            app.handle_event(event).await;
        }
        // Also exercise the Err arms (daemon down / 500) with the turn live.
        app.handle_event(AppEvent::McpServersLoaded(Err("daemon 500".to_string())))
            .await;
        app.handle_event(AppEvent::McpReloaded(Err("daemon 500".to_string())))
            .await;

        assert_eq!(
            app.phase,
            AgentPhase::Thinking,
            "mcp result must not force Idle while a real turn is running"
        );
        assert!(app.current_turn_handle.is_some(), "turn keeps running");

        app.current_turn_handle.take().unwrap().abort();
    }

    #[tokio::test]
    async fn mcp_result_resets_phase_when_idle() {
        let mut app = build_app();
        drain_events(&mut app).await;

        // Scenario: /mcp issued while idle. `AppEvent::Submit` sets
        // `phase = Thinking` before the slash command is recognized, so the
        // result handler must reset it to Idle so the status bar does not
        // stay stuck on "Thinking…".
        app.phase = AgentPhase::Thinking;
        assert!(app.current_turn_handle.is_none());
        assert!(!app.server_side_turn_active);

        for event in [mcp_servers_loaded_event(), mcp_reloaded_event()] {
            app.handle_event(event).await;
        }
        app.handle_event(AppEvent::McpServersLoaded(Err("daemon down".to_string())))
            .await;
        app.handle_event(AppEvent::McpReloaded(Err("daemon down".to_string())))
            .await;

        assert_eq!(
            app.phase,
            AgentPhase::Idle,
            "mcp result must reset a stray Thinking phase when no turn runs"
        );
    }

    /// 回归（final review I3）：skipped 的 action 渲染为"⏭ skipped"而非 ✅。
    #[tokio::test]
    async fn mcp_reload_renders_skipped_actions_distinctly() {
        let mut app = build_app();
        drain_events(&mut app).await;

        app.handle_event(mcp_reloaded_event_with_skipped()).await;

        let last = app.committed_messages.last().expect("system message");
        assert!(
            last.content.contains("⏭ skipped"),
            "skipped action must render as skipped, got: {}",
            last.content
        );
        assert!(
            !last.content.contains('✅'),
            "skipped action must not render as success, got: {}",
            last.content
        );
        assert!(
            last.content.contains("connect alpha"),
            "action name/type still reported, got: {}",
            last.content
        );
    }

    #[tokio::test]
    async fn mcp_result_does_not_reset_phase_while_server_side_turn_is_running() {
        let mut app = build_app();
        drain_events(&mut app).await;

        // Server-side runs own the loop on the daemon: no local JoinHandle,
        // only the `server_side_turn_active` gate. Same hazard applies.
        app.server_side_turn_active = true;
        app.phase = AgentPhase::Thinking;

        app.handle_event(mcp_servers_loaded_event()).await;

        assert_eq!(
            app.phase,
            AgentPhase::Thinking,
            "mcp result must not force Idle during a server-side turn"
        );
        assert!(app.server_side_turn_active);
    }

    /// 回归（final review T7）：/reload-skills 的两个结果分支与 /mcp 分支
    /// 同款缺陷——`SkillsReloadRequested` 先把 phase 设为 Thinking，结果
    /// 返回时无条件 `phase = Idle` 会打断正在运行的 turn。守卫后必须与
    /// /mcp 一致：仅在无运行中 turn 时复位。
    #[tokio::test]
    async fn skills_reload_result_does_not_reset_phase_while_turn_is_running() {
        let mut app = build_app();
        drain_events(&mut app).await;

        app.pending_inputs
            .push_back(PendingInput::new("real prompt".to_string()));
        app.current_turn_handle = Some(tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }));
        app.phase = AgentPhase::Thinking;

        app.handle_event(AppEvent::SkillsReloaded { count: 3 })
            .await;
        app.handle_event(AppEvent::SkillsReloadFailed("daemon 500".to_string()))
            .await;

        assert_eq!(
            app.phase,
            AgentPhase::Thinking,
            "skills reload result must not force Idle while a real turn is running"
        );
        assert!(app.current_turn_handle.is_some(), "turn keeps running");

        app.current_turn_handle.take().unwrap().abort();
    }

    /// 守卫的另一半：无运行中 turn 时，Skills 结果仍要把斜杠命令留下的
    /// Thinking 复位为 Idle（状态条不卡死）。
    #[tokio::test]
    async fn skills_reload_result_resets_phase_when_idle() {
        let mut app = build_app();
        drain_events(&mut app).await;

        app.phase = AgentPhase::Thinking;
        assert!(app.current_turn_handle.is_none());
        assert!(!app.server_side_turn_active);

        app.handle_event(AppEvent::SkillsReloaded { count: 3 })
            .await;
        app.handle_event(AppEvent::SkillsReloadFailed("daemon down".to_string()))
            .await;

        assert_eq!(
            app.phase,
            AgentPhase::Idle,
            "skills reload result must reset a stray Thinking phase when no turn runs"
        );
    }
}
