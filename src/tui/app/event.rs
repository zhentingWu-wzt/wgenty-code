//! Event handling for the TUI application.

use super::types::*;
use super::{App, ShellBlock};
use crate::prompts::{self, PromptContext};
use crate::tui::components::subagent_focus_view::FocusViewState;
use crate::tui::traits::EventHandler;
use crate::tui::util::{
    agent_phase_from_event, compute_collapse_state, extract_diff_data, extract_tool_metadata,
    format_tool_result, tool_label,
};
use std::collections::HashMap;

impl App {
    /// Newest generation of a still-running bang shell block, if any.
    pub(super) fn latest_running_shell_generation(&self) -> Option<u64> {
        self.shell_blocks
            .iter()
            .filter(|(_, b)| !b.done)
            .map(|(g, _)| *g)
            .max()
    }

    /// User pressed ESC on a running bang command: mark the block `^C`
    /// immediately (the daemon's terminal event is then ignored as the
    /// block is done) and ask the daemon to kill the process.
    pub(super) fn cancel_shell_block(&mut self, generation: u64) {
        if let Some(block) = self.shell_blocks.get_mut(&generation) {
            if !block.done {
                if let Some(msg) = self.committed_messages.get_mut(block.msg_index) {
                    msg.content.push_str("\n^C");
                }
                block.done = true;
            }
        }
        let client = self.daemon_client.clone();
        let session_id = self.session_id.clone();
        tokio::spawn(async move {
            if let Err(e) = client
                .post_shell_cancel(&session_id, Some(generation))
                .await
            {
                tracing::debug!(error = %e, generation, "bang shell cancel request failed");
            }
        });
    }

    /// Drop every block bookkeeping entry (call whenever `committed_messages`
    /// is cleared so stored indices cannot point at unrelated messages).
    pub(super) fn clear_shell_blocks(&mut self) {
        self.shell_blocks.clear();
    }

    /// Drop queued messages the subagent reports as consumed this round, and
    /// clear whatever is left once it reaches a terminal state.
    ///
    /// Idempotent: the same id set rides every frame of a round, so repeated
    /// frames are harmless. Called from BOTH delivery paths — the
    /// `SubagentTraceProgress` handler (server-side mode) and the
    /// `AgentLocalView` handler (client-side mode, where trace upserts are
    /// gated off; the root-only poller delivers receipts on `self_view` and
    /// on every `children[]` entry, so the caller reconciles each in turn).
    ///
    /// A terminal node with messages still queued means they will never be
    /// consumed: the queue is dropped and `ChildMessagesUndelivered` is
    /// emitted so the user learns why their text vanished. If the focus view
    /// is on that node, any open draft is closed too (there is nobody left to
    /// talk to).
    ///
    /// When the focus view is on that node the transient queue-row notice
    /// (`⚠ 子代理已结束，N 条消息未送达`, ≤5s) is armed as well, so the
    /// user sees it in place rather than only in the chat's system notice.
    pub(super) fn reconcile_child_messages(
        &mut self,
        node_id: &str,
        consumed: &[String],
        terminal: bool,
    ) {
        if !consumed.is_empty() {
            if let Some(queue) = self.pending_child_messages.get_mut(node_id) {
                queue.retain(|m| !consumed.contains(&m.message_id));
            }
        }
        if !terminal {
            return;
        }
        if self
            .subagent_focus
            .as_ref()
            .is_some_and(|f| f.node_id == node_id)
        {
            self.focus_input = None;
        }
        let undelivered = self
            .pending_child_messages
            .remove(node_id)
            .map(|queue| queue.len())
            .unwrap_or(0);
        if undelivered > 0 {
            if let Some(focus) = self.subagent_focus.as_mut() {
                if focus.node_id == node_id {
                    focus.show_undelivered_notice(undelivered, std::time::Instant::now());
                }
            }
            let _ = self.event_tx.send(AppEvent::ChildMessagesUndelivered {
                node_id: node_id.to_string(),
                count: undelivered,
            });
        }
    }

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
                // The daemon already fired Stop before publishing TurnComplete.
                // Only a locally-owned turn needs the TUI to fire it here.
                if !was_server_side {
                    let hm = self.hook_manager.clone();
                    let sid = self.session_id.clone();
                    tokio::spawn(async move {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        let ctx = crate::runtime::hooks::HookManager::stop_context(
                            &sid,
                            &cwd.to_string_lossy(),
                            "stop",
                            None,
                        );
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
                let was_server_side = self.server_side_turn_active;
                // Server-side cancellation is finalized by the daemon, including
                // its Stop hook; do not fire the same lifecycle event twice.
                if !was_server_side {
                    let hm = self.hook_manager.clone();
                    let sid = self.session_id.clone();
                    let reason_str = format!("aborted: {:?}", reason);
                    tokio::spawn(async move {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        let ctx = crate::runtime::hooks::HookManager::stop_context(
                            &sid,
                            &cwd.to_string_lossy(),
                            &reason_str,
                            None,
                        );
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
                // Old nodes' pending queues are meaningless once the tree is
                // gone; drop them with it.
                self.pending_child_messages.clear();
                self.child_delete_in_flight = None;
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
                // Propose always requires a human decision, even when the
                // local TUI mode would otherwise auto-approve the tool.
                // Yolo mode: auto-approve all non-Propose permissions.
                if self.mode == AgentMode::Yolo && !crate::permissions::is_propose_rule(&rule) {
                    let _ = responder
                        .0
                        .expect("responder exists in auto-approve mode")
                        .send(PermissionResponse::AllowOnce);
                    return;
                }
                // AcceptEdits: match on tool_name, not session_rule.
                // session_rule is often `path:…` / `command:…` and never equals a tool name.
                if self.mode == AgentMode::AcceptEdits
                    && !crate::permissions::is_propose_rule(&rule)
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
                // Consumed receipts ride every trace frame; strip them from the
                // pending queue before `upsert` moves `progress` away.
                self.reconcile_child_messages(
                    &progress.node_id,
                    &progress.consumed_message_ids,
                    progress.status.is_terminal(),
                );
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
                metadata,
            } => {
                self.session_origin = metadata
                    .as_ref()
                    .and_then(super::SessionOrigin::from_metadata);
                self.committed_messages.clear();
                self.tool_run_expanded.clear();
                // `shell_blocks` 的 msg_index 指向旧会话的消息；历史重建后
                // 必须一并清空，否则旧 bang 块索引指向新会话的消息。
                self.clear_shell_blocks();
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
                // Consumed receipts / terminal cleanup for the queue. The
                // client-side poller only fetches the ROOT view, so the
                // children that actually own queues ride in `children[]`
                // (`agents.rs::assemble_local_view`), each carrying its own
                // `consumed_message_ids` and `status`. Reconcile the frame's
                // self_view AND every child, and do it regardless of the tree
                // scope guard below — the queue is not the tree, and a stale
                // root frame (user navigated into a child) still carries
                // fresh receipts for the nodes it lists. Must run before
                // `replace_local(*view)` moves the view.
                let self_view = &view_ref.self_view;
                self.reconcile_child_messages(
                    &self_view.agent_id,
                    &self_view.consumed_message_ids,
                    self_view.status.is_terminal(),
                );
                for child in &view_ref.children {
                    self.reconcile_child_messages(
                        &child.agent_id,
                        &child.consumed_message_ids,
                        child.status.is_terminal(),
                    );
                }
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
            AppEvent::ShellOutput {
                generation,
                command,
                chunk,
                exit_code,
                cancelled,
                cwd_reset,
            } => {
                // 终态：exit_code 有值（含 -1 启动失败）或被中断。信号死亡
                // 的终态事件（exit_code=None、未取消、无剩余输出）在字段上
                // 与空流式 chunk 同构，但 daemon 只在有增量时发布流式事件
                // （shell.rs：`if !text.is_empty()`），且首个事件总是（空
                // chunk 的）建块回执——此时块尚不存在——所以「块已存在且本
                // 事件无任何新内容」即信号死亡终态；建块事件永远不因此终止。
                let terminal = exit_code.is_some() || cancelled;
                let signal_death = !terminal
                    && chunk.is_empty()
                    && self
                        .shell_blocks
                        .get(&generation)
                        .is_some_and(|block| !block.done);
                let terminal = terminal || signal_death;
                // spec 4.6「空输出」判定以块内容为准：头部 `$ command` 行
                // （不含换行）之外没有任何输出。已有块看消息内容是否出现
                // 过换行；新块只看本事件 chunk 是否带来输出。
                let has_output = !chunk.is_empty()
                    || self
                        .shell_blocks
                        .get(&generation)
                        .and_then(|block| self.committed_messages.get(block.msg_index))
                        .is_some_and(|msg| msg.content.contains('\n'));
                let mut line = String::new();
                if terminal {
                    if cancelled {
                        line.push_str("\n^C");
                    } else {
                        match exit_code {
                            // 零退出码不显示（spec 4.6，避免噪音）；仅当块
                            // 除头部外无任何输出时补「无输出」提示（文案沿
                            // 用被删除的本地 `format_bang_output` 实现）。
                            Some(0) => {
                                if !has_output {
                                    line.push_str("\n(no output)");
                                }
                            }
                            Some(code) => line.push_str(&format!("\n[exit code {code}]")),
                            None => line.push_str("\n[terminated by signal]"),
                        }
                    }
                    if let Some(root) = cwd_reset {
                        line.push_str(&format!("\nShell cwd was reset to {root}"));
                    }
                }
                match self.shell_blocks.get_mut(&generation) {
                    Some(block) if block.done => {}
                    Some(block) => {
                        if let Some(msg) = self.committed_messages.get_mut(block.msg_index) {
                            // 头部边界：空回执建块后内容只是 `$ command`
                            // （无换行）。首个输出 chunk 需要一个分隔换行，
                            // 否则命令行与输出挤在同一行（spec 4.5：首行
                            // `$ echo hi`，随后 `hi`）。
                            if !chunk.is_empty() && !msg.content.contains('\n') {
                                msg.content.push('\n');
                            }
                            msg.content.push_str(&chunk);
                            msg.content.push_str(&line);
                        }
                        block.done = terminal;
                    }
                    None => {
                        // 首个事件：以 `$ command` 建块（System 消息）。
                        let mut content = format!("$ {command}");
                        if !chunk.is_empty() {
                            content.push('\n');
                            content.push_str(&chunk);
                        }
                        content.push_str(&line);
                        self.committed_messages.push(UIMessage {
                            role: MessageRole::System,
                            content,
                            tool_name: None,
                            tool_args: None,
                            content_collapsed: false,
                            tool_collapsed: false,
                            tool_running: false,
                            diff_data: None,
                            tool_metadata: None,
                        });
                        self.shell_blocks.insert(
                            generation,
                            ShellBlock {
                                msg_index: self.committed_messages.len() - 1,
                                done: terminal,
                            },
                        );
                    }
                }
                // 与 ContentDelta 一致：用户未手动上滚时自动跟随到底部。
                if !self.user_scrolled {
                    self.scroll_offset = 0;
                }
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
                                let metadata = resp.metadata;
                                {
                                    let mut h = history.lock().await;
                                    *h = messages.clone();
                                }
                                let _ = tx.send(AppEvent::HistoryLoaded {
                                    messages,
                                    ui_messages,
                                    metadata,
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
                // A new generation rejects the old one's deliveries; their
                // queues must not survive the reset.
                self.pending_child_messages.clear();
                self.child_delete_in_flight = None;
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
            AppEvent::SendChildMessageRequested { capability, text } => {
                // The event carries no node id; key the eventual queue entry on
                // the focused node *at send time*, so a focus switch while the
                // request is in flight does not mis-file the acknowledgement.
                let Some(node_id) = self.subagent_focus.as_ref().map(|f| f.node_id.clone()) else {
                    return;
                };
                // The draft stays out of `focus_input` until the daemon acks;
                // on failure `ChildMessageSendFailed` restores it (spec: 失败保留草稿).
                let client = self.daemon_client.clone();
                let session_id = self.session_id.clone();
                let tx = self.event_tx.clone();
                let draft = text.clone();
                tokio::spawn(async move {
                    match client
                        .send_child_message(&session_id, &capability, &text)
                        .await
                    {
                        Ok(message_id) => {
                            let _ = tx.send(AppEvent::ChildMessageQueued {
                                node_id,
                                message_id,
                                text,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::ChildMessageSendFailed {
                                node_id,
                                draft,
                                error: e.to_string(),
                            });
                        }
                    }
                });
            }
            AppEvent::ChildMessageQueued {
                node_id,
                message_id,
                text,
            } => {
                self.pending_child_messages
                    .entry(node_id)
                    .or_default()
                    .push(PendingChildMessage { message_id, text });
            }
            AppEvent::ChildMessageSendFailed {
                node_id,
                draft,
                error,
            } => {
                let focus_matches = self
                    .subagent_focus
                    .as_ref()
                    .is_some_and(|f| f.node_id == node_id);
                // 409 = the subagent reached a terminal state while the request
                // was in flight. Restoring the draft would reopen input mode on
                // a node that can never answer, so close it instead.
                // Match the client's own error format (`client.rs`:
                // `send_child_message ({status})`) rather than a bare "409",
                // which a connection error's URL (e.g. `…:4090/…`) could contain.
                if error.contains("send_child_message (409") {
                    if focus_matches {
                        self.focus_input = None;
                    }
                    let _ = self.event_tx.send(AppEvent::SystemNotice(
                        "该子代理已结束，无法继续对话。".to_string(),
                    ));
                } else {
                    if focus_matches {
                        let mut input = crate::tui::components::input::InputBox::new();
                        input.textarea.insert_str(&draft);
                        self.focus_input = Some(input);
                    }
                    let _ = self
                        .event_tx
                        .send(AppEvent::SystemNotice(format!("发送失败：{error}")));
                }
            }
            AppEvent::RemoveHeadChildMessageRequested => {
                // Same pre-extraction discipline as the key handler: resolve
                // everything immutable before spawning so nothing is borrowed
                // across the await.
                let Some(focus) = self.subagent_focus.as_ref() else {
                    return;
                };
                let node_id = focus.node_id.clone();
                let Some(capability) = self.subagent_tree.capability_for_child(&node_id) else {
                    let _ = self
                        .event_tx
                        .send(AppEvent::SystemNotice("无法寻址该子代理。".to_string()));
                    return;
                };
                let Some(head) = self
                    .pending_child_messages
                    .get(&node_id)
                    .and_then(|q| q.first().cloned())
                else {
                    return;
                };
                // In-flight dedupe: a second `d` on the same head while the
                // first DELETE is still pending is dropped silently. Without
                // this a double-press fires two DELETEs for one message and
                // the second 404s → "已被读取" mis-report.
                if self.child_delete_in_flight == Some((node_id.clone(), head.message_id.clone())) {
                    return;
                }
                self.child_delete_in_flight = Some((node_id.clone(), head.message_id.clone()));
                let client = self.daemon_client.clone();
                let session_id = self.session_id.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match client
                        .remove_child_message(&session_id, &capability, &head.message_id)
                        .await
                    {
                        Ok(crate::tui::client::RemoveChildMessageOutcome::Removed) => {
                            let _ = tx.send(AppEvent::ChildMessageRemoved {
                                node_id,
                                message_id: head.message_id,
                                already_read: false,
                            });
                        }
                        Ok(crate::tui::client::RemoveChildMessageOutcome::NotFound) => {
                            let _ = tx.send(AppEvent::ChildMessageRemoved {
                                node_id,
                                message_id: head.message_id,
                                already_read: true,
                            });
                        }
                        Err(e) => {
                            // Routed through the App so the in-flight marker is
                            // released on failure too (a direct SystemNotice
                            // would leave `d` blocked on this head forever).
                            let _ = tx.send(AppEvent::ChildMessageDeleteFailed {
                                node_id,
                                message_id: head.message_id,
                                error: e.to_string(),
                            });
                        }
                    }
                });
            }
            AppEvent::ChildMessageRemoved {
                node_id,
                message_id,
                already_read,
            } => {
                // The only place the local queue shrinks on a `d` press: it
                // waits for the daemon's answer so a failed delete keeps the
                // message queued.
                if self.child_delete_in_flight == Some((node_id.clone(), message_id.clone())) {
                    self.child_delete_in_flight = None;
                }
                if let Some(queue) = self.pending_child_messages.get_mut(&node_id) {
                    queue.retain(|m| m.message_id != message_id);
                }
                if already_read {
                    let _ = self.event_tx.send(AppEvent::SystemNotice(
                        "消息已被子代理读取，无法撤回。".to_string(),
                    ));
                }
            }
            AppEvent::ChildMessageDeleteFailed {
                node_id,
                message_id,
                error,
            } => {
                // Release the in-flight marker first so the next `d` can retry;
                // the queue itself is untouched (the daemon never confirmed).
                if self.child_delete_in_flight == Some((node_id, message_id)) {
                    self.child_delete_in_flight = None;
                }
                let _ = self
                    .event_tx
                    .send(AppEvent::SystemNotice(format!("删除失败：{error}")));
            }
            AppEvent::ChildMessagesUndelivered { count, .. } => {
                // Emitted by `reconcile_child_messages`; the focus-view
                // transient row is armed there too — this is the chat notice.
                let _ = self.event_tx.send(AppEvent::SystemNotice(format!(
                    "子代理已结束，{count} 条消息未送达"
                )));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentLifecycleStatus;
    use crate::config::watcher::SettingsHandle;
    use crate::config::Settings;
    use crate::daemon::models::{DirectChildResponse, LocalAgentViewResponse, SelfAgentResponse};
    use crate::progress::{SubagentProgress, SubagentStatus};
    use crate::tui::client::DaemonClient;
    use crossterm::event::KeyCode;
    use ratatui::{backend::TestBackend, Terminal};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    fn build_app_for_events() -> App {
        let client = DaemonClient::new("http://localhost:0".to_string());
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        App::new(client, "test-queue".to_string(), settings)
    }

    async fn dispatch_permission_ask(
        mode: AgentMode,
        tool_name: &str,
        rule: &str,
    ) -> (App, tokio::sync::oneshot::Receiver<PermissionResponse>) {
        let mut app = build_app_for_events();
        app.mode = mode;
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle_event(AppEvent::PermissionRequired {
            tool_name: tool_name.to_string(),
            reason: "permission regression test".to_string(),
            rule: rule.to_string(),
            responder: PermissionResponder(Some(tx)),
        })
        .await;
        (app, rx)
    }

    #[tokio::test]
    async fn propose_ask_shows_panel_instead_of_yolo_auto_approval() {
        let (app, mut rx) = dispatch_permission_ask(
            AgentMode::Yolo,
            "file_write",
            "propose:file_write:abcdef0123456789",
        )
        .await;

        assert!(app.permission_state.visible, "Propose requires a human");
        assert_eq!(
            app.permission_state.rule,
            "propose:file_write:abcdef0123456789"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn propose_file_write_ask_shows_panel_instead_of_accept_edits_auto_approval() {
        let (app, mut rx) = dispatch_permission_ask(
            AgentMode::AcceptEdits,
            "file_write",
            "propose:file_write:abcdef0123456789",
        )
        .await;

        assert!(app.permission_state.visible, "Propose requires a human");
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn yolo_still_auto_answers_non_propose_asks_regression() {
        let (app, rx) =
            dispatch_permission_ask(AgentMode::Yolo, "file_read", "tool:file_read").await;

        assert!(!app.permission_state.visible);
        assert!(matches!(rx.await, Ok(PermissionResponse::AllowOnce)));
    }

    #[tokio::test]
    async fn accept_edits_still_auto_answers_non_propose_writes_regression() {
        let (app, rx) =
            dispatch_permission_ask(AgentMode::AcceptEdits, "file_write", "tool:file_write").await;

        assert!(!app.permission_state.visible);
        assert!(matches!(rx.await, Ok(PermissionResponse::AllowOnce)));
    }

    fn progress(node: &str, consumed: &[&str], status: SubagentStatus) -> SubagentProgress {
        SubagentProgress {
            node_id: node.into(),
            parent_id: None,
            label: String::new(),
            status,
            round: None,
            max_rounds: None,
            current_tool: None,
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            started_at: 1,
            elapsed_ms: 1,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: vec![],
            messages: vec![],
            consumed_message_ids: consumed.iter().map(|s| s.to_string()).collect(),
            model_routing: None,
        }
    }

    fn local_view(
        node: &str,
        consumed: &[&str],
        status: AgentLifecycleStatus,
    ) -> LocalAgentViewResponse {
        LocalAgentViewResponse {
            self_view: SelfAgentResponse {
                agent_id: node.into(),
                status,
                label: String::new(),
                text_snapshot: None,
                cumulative_tokens: 0,
                started_at: 1,
                elapsed_ms: 1,
                round: None,
                max_rounds: None,
                messages: vec![],
                consumed_message_ids: consumed.iter().map(|s| s.to_string()).collect(),
                model_routing: None,
            },
            children: vec![],
        }
    }

    /// The shape the client-side poller actually emits (`adapters.rs`:
    /// `get_root_agent_view`): `self_view` is the MAIN agent, direct children
    /// ride in `children[]` carrying their own `consumed_message_ids`/`status`.
    fn root_view_with_children(
        children: &[(&str, &[&str], AgentLifecycleStatus)],
    ) -> LocalAgentViewResponse {
        LocalAgentViewResponse {
            self_view: SelfAgentResponse {
                agent_id: "root".into(),
                status: AgentLifecycleStatus::Running,
                label: String::new(),
                text_snapshot: None,
                cumulative_tokens: 0,
                started_at: 1,
                elapsed_ms: 1,
                round: None,
                max_rounds: None,
                messages: vec![],
                consumed_message_ids: vec![],
                model_routing: None,
            },
            children: children
                .iter()
                .map(|(id, consumed, status)| DirectChildResponse {
                    agent_id: id.to_string(),
                    status: *status,
                    label: "child".into(),
                    summary: None,
                    navigation_capability: format!("cap-{id}"),
                    text_snapshot: None,
                    cumulative_tokens: 0,
                    started_at: 1,
                    elapsed_ms: 1,
                    round: None,
                    max_rounds: None,
                    messages: vec![],
                    consumed_message_ids: consumed.iter().map(|s| s.to_string()).collect(),
                    model_routing: None,
                })
                .collect(),
        }
    }

    fn seed_queue(app: &mut App, node: &str, ids: &[(&str, &str)]) {
        app.pending_child_messages.insert(
            node.to_string(),
            ids.iter()
                .map(|(id, t)| PendingChildMessage {
                    message_id: id.to_string(),
                    text: t.to_string(),
                })
                .collect(),
        );
    }

    fn queue_ids(app: &App, node: &str) -> Vec<String> {
        app.pending_child_messages
            .get(node)
            .map(|q| q.iter().map(|m| m.message_id.clone()).collect())
            .unwrap_or_default()
    }

    /// Seed a Running node, open the focus view on it and (optionally) enter
    /// input mode so the draft-restore / clear paths have state to act on.
    fn seed_focus(app: &mut App, node_id: &str, with_draft: Option<&str>) {
        app.subagent_tree
            .upsert(progress(node_id, &[], SubagentStatus::Running));
        let state = FocusViewState::build(node_id, &app.subagent_tree).expect("node seeded");
        app.subagent_focus = Some(state);
        if let Some(draft) = with_draft {
            let mut input = crate::tui::components::input::InputBox::new();
            input.textarea.insert_str(draft);
            app.focus_input = Some(input);
        }
    }

    /// `App::new` pre-loads at least one event (e.g. `SkillsReady`) onto the
    /// channel; drop anything already queued so `event_rx.try_recv()` only
    /// observes what the handler under test emitted (copied from
    /// `event_key.rs` tests).
    fn drain_pending_events(app: &mut App) {
        while app.event_rx.try_recv().is_ok() {}
    }

    /// Drain `event_rx` and return the `SystemNotice` texts in order.
    fn drain_notices(app: &mut App) -> Vec<String> {
        let mut out = vec![];
        while let Ok(ev) = app.event_rx.try_recv() {
            if let AppEvent::SystemNotice(s) = ev {
                out.push(s);
            }
        }
        out
    }

    /// Drain `event_rx` once and return every event (for asserting the
    /// `ChildMessagesUndelivered` round-trip).
    fn drain_all(app: &mut App) -> Vec<AppEvent> {
        let mut out = vec![];
        while let Ok(ev) = app.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Load a local view with one addressable direct child `n1` (capability
    /// `cap-n1`) and open the focus view on it — the only state in which
    /// `capability_for_child("n1")` resolves.
    async fn seed_addressable_child_focus(app: &mut App) {
        let generation = app.agent_generation;
        app.handle_event(AppEvent::AgentLocalView {
            view: Box::new(LocalAgentViewResponse {
                self_view: SelfAgentResponse {
                    agent_id: "root".into(),
                    status: AgentLifecycleStatus::Running,
                    label: String::new(),
                    text_snapshot: None,
                    cumulative_tokens: 0,
                    started_at: 1,
                    elapsed_ms: 1,
                    round: None,
                    max_rounds: None,
                    messages: vec![],
                    consumed_message_ids: vec![],
                    model_routing: None,
                },
                children: vec![DirectChildResponse {
                    agent_id: "n1".into(),
                    status: AgentLifecycleStatus::Running,
                    label: "child".into(),
                    summary: None,
                    navigation_capability: "cap-n1".into(),
                    text_snapshot: None,
                    cumulative_tokens: 0,
                    started_at: 1,
                    elapsed_ms: 1,
                    round: None,
                    max_rounds: None,
                    messages: vec![],
                    consumed_message_ids: vec![],
                    model_routing: None,
                }],
            }),
            generation,
        })
        .await;
        let state = FocusViewState::build("n1", &app.subagent_tree).expect("child seeded");
        app.subagent_focus = Some(state);
    }

    // ── Consumed receipts: server-side mode (`SubagentTraceProgress`) ──────

    #[tokio::test]
    async fn trace_progress_drops_consumed_messages_from_queue() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(progress(
            "n1",
            &["m-1"],
            SubagentStatus::Running,
        ))))
        .await;
        assert_eq!(queue_ids(&app, "n1"), vec!["m-2".to_string()]);
    }

    #[tokio::test]
    async fn terminal_trace_clears_queue_and_emits_undelivered() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(progress(
            "n1",
            &[],
            SubagentStatus::Completed,
        ))))
        .await;
        assert!(
            !app.pending_child_messages.contains_key("n1"),
            "terminal trace removes the queue key entirely"
        );
        let events = drain_all(&mut app);
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                AppEvent::ChildMessagesUndelivered { node_id, count: 2 } if node_id == "n1"
            )),
            "expected ChildMessagesUndelivered{{n1, 2}}, got {events:?}"
        );
    }

    #[tokio::test]
    async fn terminal_trace_arms_focus_notice_only_for_the_focused_node() {
        // Spec (D-D): the undelivered count becomes a transient row in the
        // focus view when THAT node is displayed; another node's terminal
        // frame must not arm the notice on the currently focused one.
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        seed_focus(&mut app, "n1", None);
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(progress(
            "n1",
            &[],
            SubagentStatus::Completed,
        ))))
        .await;
        let armed = app
            .subagent_focus
            .as_ref()
            .and_then(|f| f.undelivered_notice)
            .map(|(count, _)| count);
        assert_eq!(armed, Some(2), "focused node's terminal arms the notice");

        let mut other = build_app_for_events();
        other.server_side_loop = true;
        seed_queue(&mut other, "n2", &[("m-9", "z")]);
        seed_focus(&mut other, "n1", None);
        other
            .handle_event(AppEvent::SubagentTraceProgress(Box::new(progress(
                "n2",
                &[],
                SubagentStatus::Completed,
            ))))
            .await;
        assert!(
            other
                .subagent_focus
                .as_ref()
                .is_some_and(|f| f.undelivered_notice.is_none()),
            "another node's terminal must not arm the notice on the focused node"
        );
    }

    #[tokio::test]
    async fn terminal_trace_with_empty_queue_emits_nothing() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(progress(
            "n1",
            &[],
            SubagentStatus::Completed,
        ))))
        .await;
        assert!(!app.pending_child_messages.contains_key("n1"));
        assert!(
            drain_all(&mut app)
                .iter()
                .all(|ev| !matches!(ev, AppEvent::ChildMessagesUndelivered { .. })),
            "no ChildMessagesUndelivered event when nothing was queued (a broken `> 0` guard would emit count 0)"
        );
    }

    #[tokio::test]
    async fn terminal_trace_clears_focus_input_when_focus_is_on_that_node() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        seed_focus(&mut app, "n1", Some("draft"));
        assert!(app.focus_input.is_some());
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(progress(
            "n1",
            &[],
            SubagentStatus::Completed,
        ))))
        .await;
        assert!(
            app.focus_input.is_none(),
            "a terminal node leaves no reason to stay in input mode"
        );
    }

    // ── Consumed receipts: client-side mode (`AgentLocalView`) ─────────────

    #[tokio::test]
    async fn local_view_reconcile_strips_consumed_in_client_side_mode() {
        // Production client-side mode: the poller fetches the ROOT view; the
        // child's receipts ride on `children[]`, not on `self_view`.
        let mut app = build_app_for_events();
        app.server_side_loop = false;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        seed_queue(&mut app, "n2", &[("m-9", "z")]);
        let generation = app.agent_generation;
        app.handle_event(AppEvent::AgentLocalView {
            view: Box::new(root_view_with_children(&[(
                "n1",
                &["m-1"],
                AgentLifecycleStatus::Running,
            )])),
            generation,
        })
        .await;
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-2".to_string()],
            "client-side mode strips receipts from the polled root view's children"
        );
        assert_eq!(
            queue_ids(&app, "n2"),
            vec!["m-9".to_string()],
            "a child absent from the frame is left alone"
        );
    }

    #[tokio::test]
    async fn local_view_terminal_clears_queue_in_client_side_mode() {
        let mut app = build_app_for_events();
        app.server_side_loop = false;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        drain_pending_events(&mut app);
        let generation = app.agent_generation;
        app.handle_event(AppEvent::AgentLocalView {
            view: Box::new(root_view_with_children(&[(
                "n1",
                &["m-1"],
                AgentLifecycleStatus::Completed,
            )])),
            generation,
        })
        .await;
        assert!(!app.pending_child_messages.contains_key("n1"));
        assert!(
            drain_all(&mut app).iter().any(|ev| matches!(
                ev,
                AppEvent::ChildMessagesUndelivered { node_id, count: 1 } if node_id == "n1"
            )),
            "terminal child reports only the undelivered remainder (m-2), not the consumed m-1"
        );
    }

    #[tokio::test]
    async fn local_view_reconciles_children_even_when_navigated_into_a_child() {
        // After descending into a child, incoming root views fail the
        // `matches_current_scope` tree guard. Queue reconciliation is about the
        // queue, not the tree, and must still run for the children on the frame.
        let mut app = build_app_for_events();
        app.server_side_loop = false;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        // First frame seeds navigation with the root view.
        let generation = app.agent_generation;
        app.handle_event(AppEvent::AgentLocalView {
            view: Box::new(root_view_with_children(&[(
                "n1",
                &[],
                AgentLifecycleStatus::Running,
            )])),
            generation,
        })
        .await;
        assert!(app.agent_navigation.current.is_some());
        // Simulate descending into n1: current scope is now the child's view.
        app.agent_navigation.current = Some(crate::tui::app::types::AgentViewFrame {
            view: local_view("n1", &[], AgentLifecycleStatus::Running),
            selected: 0,
            breadcrumb_label: "n1".into(),
        });
        // A later root view (stale for the tree) still carries n1's receipt.
        app.handle_event(AppEvent::AgentLocalView {
            view: Box::new(root_view_with_children(&[(
                "n1",
                &["m-1"],
                AgentLifecycleStatus::Running,
            )])),
            generation,
        })
        .await;
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-2".to_string()],
            "receipts on children are reconciled regardless of tree scope"
        );
    }

    #[tokio::test]
    async fn local_view_stale_generation_does_not_reconcile() {
        let mut app = build_app_for_events();
        app.server_side_loop = false;
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        app.handle_event(AppEvent::AgentLocalView {
            view: Box::new(root_view_with_children(&[(
                "n1",
                &["m-1"],
                AgentLifecycleStatus::Completed,
            )])),
            generation: app.agent_generation + 1,
        })
        .await;
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-1".to_string()],
            "a stale-generation view must not touch the queue"
        );
    }

    // ── Send / remove round-trips ──────────────────────────────────────────

    #[tokio::test]
    async fn child_message_queued_appends_to_queue() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        app.handle_event(AppEvent::ChildMessageQueued {
            node_id: "n1".to_string(),
            message_id: "m-9".to_string(),
            text: "x".to_string(),
        })
        .await;
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-1".to_string(), "m-9".to_string()],
            "acks append in arrival order behind existing entries"
        );
        assert_eq!(
            app.pending_child_messages
                .get("n1")
                .map(|q| q[1].text.as_str()),
            Some("x")
        );
    }

    #[tokio::test]
    async fn child_message_removed_drops_silently_when_not_read() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageRemoved {
            node_id: "n1".to_string(),
            message_id: "m-1".to_string(),
            already_read: false,
        })
        .await;
        assert_eq!(queue_ids(&app, "n1"), vec!["m-2".to_string()]);
        // Notice-specific: `App::new`'s background `SkillsReady` may land on the
        // channel at any moment, so "no events at all" is not a stable claim.
        assert!(
            drain_notices(&mut app).is_empty(),
            "a plain removal needs no notice"
        );
    }

    #[tokio::test]
    async fn child_message_removed_drops_and_notices_when_already_read() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageRemoved {
            node_id: "n1".to_string(),
            message_id: "m-1".to_string(),
            already_read: true,
        })
        .await;
        assert!(queue_ids(&app, "n1").is_empty());
        assert_eq!(
            drain_notices(&mut app),
            vec!["消息已被子代理读取，无法撤回。".to_string()]
        );
    }

    #[tokio::test]
    async fn undelivered_event_becomes_system_notice() {
        let mut app = build_app_for_events();
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessagesUndelivered {
            node_id: "n1".to_string(),
            count: 2,
        })
        .await;
        assert_eq!(
            drain_notices(&mut app),
            vec!["子代理已结束，2 条消息未送达".to_string()]
        );
    }

    #[tokio::test]
    async fn send_failed_restores_draft_into_focus_input() {
        let mut app = build_app_for_events();
        seed_focus(&mut app, "n1", None);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageSendFailed {
            node_id: "n1".to_string(),
            draft: "draft".to_string(),
            error: "boom".to_string(),
        })
        .await;
        let input = app
            .focus_input
            .as_ref()
            .expect("non-409 failure restores the draft");
        assert_eq!(input.text(), "draft");
        assert_eq!(drain_notices(&mut app), vec!["发送失败：boom".to_string()]);
    }

    #[tokio::test]
    async fn send_failed_keeps_focus_closed_when_focus_moved_to_other_node() {
        let mut app = build_app_for_events();
        seed_focus(&mut app, "n2", None);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageSendFailed {
            node_id: "n1".to_string(),
            draft: "draft".to_string(),
            error: "boom".to_string(),
        })
        .await;
        assert!(
            app.focus_input.is_none(),
            "a draft for a node the user navigated away from must not pop input mode"
        );
        assert_eq!(drain_notices(&mut app), vec!["发送失败：boom".to_string()]);
    }

    #[tokio::test]
    async fn send_failed_409_does_not_restore_draft_and_clears_input() {
        let mut app = build_app_for_events();
        seed_focus(&mut app, "n1", Some("stale draft"));
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageSendFailed {
            node_id: "n1".to_string(),
            draft: "draft".to_string(),
            error: "send_child_message (409 Conflict)".to_string(),
        })
        .await;
        assert!(
            app.focus_input.is_none(),
            "a terminal node must not re-enter input mode"
        );
        assert_eq!(
            drain_notices(&mut app),
            vec!["该子代理已结束，无法继续对话。".to_string()]
        );
    }

    #[tokio::test]
    async fn send_request_without_focus_is_a_noop() {
        let mut app = build_app_for_events();
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::SendChildMessageRequested {
            capability: "cap".to_string(),
            text: "hello".to_string(),
        })
        .await;
        // Give a (wrongly) spawned request a chance to report back. The
        // assertion is on notices / round-trip events rather than "channel
        // empty" because `App::new`'s background `SkillsReady` may land late.
        let _ = tokio::time::timeout(Duration::from_millis(50), async {
            while app.event_rx.try_recv().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let stray = drain_all(&mut app);
        assert!(
            !stray.iter().any(|ev| {
                matches!(
                    ev,
                    AppEvent::SystemNotice(_)
                        | AppEvent::ChildMessageSendFailed { .. }
                        | AppEvent::ChildMessageQueued { .. }
                )
            }),
            "no focus → nothing to key the queue on → no spawn; got {stray:?}"
        );
    }

    #[tokio::test]
    async fn send_request_failure_round_trips_to_send_failed_and_restores_draft() {
        // `localhost:0` refuses the connection, so the spawned request lands on
        // the Err path — the real "failure keeps the draft" round-trip.
        let mut app = build_app_for_events();
        seed_focus(&mut app, "n1", None);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::SendChildMessageRequested {
            capability: "cap".to_string(),
            text: "hello".to_string(),
        })
        .await;
        let failed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match app.event_rx.try_recv() {
                    Ok(AppEvent::ChildMessageSendFailed {
                        node_id,
                        draft,
                        error,
                    }) => break (node_id, draft, error),
                    Ok(_) => continue,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("spawned request must report back");
        assert_eq!(failed.0, "n1");
        assert_eq!(failed.1, "hello");
        assert!(!failed.2.is_empty());
        app.handle_event(AppEvent::ChildMessageSendFailed {
            node_id: failed.0,
            draft: failed.1,
            error: failed.2,
        })
        .await;
        assert_eq!(
            app.focus_input.as_ref().map(|i| i.text()),
            Some("hello".into())
        );
    }

    #[tokio::test]
    async fn remove_head_without_capability_notifies_and_keeps_queue() {
        let mut app = build_app_for_events();
        seed_focus(&mut app, "n1", None);
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::RemoveHeadChildMessageRequested)
            .await;
        assert_eq!(queue_ids(&app, "n1"), vec!["m-1".to_string()]);
        assert_eq!(
            drain_notices(&mut app),
            vec!["无法寻址该子代理。".to_string()]
        );
    }

    #[tokio::test]
    async fn remove_head_with_empty_queue_is_silent() {
        let mut app = build_app_for_events();
        seed_addressable_child_focus(&mut app).await;
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::RemoveHeadChildMessageRequested)
            .await;
        // Notice-specific (see `child_message_removed_drops_silently_when_not_read`).
        assert!(
            drain_notices(&mut app).is_empty(),
            "addressable child + empty queue → nothing to remove → no request, no notice"
        );
    }

    #[tokio::test]
    async fn remove_head_with_capability_spawns_request_and_keeps_queue_until_confirmed() {
        let mut app = build_app_for_events();
        seed_addressable_child_focus(&mut app).await;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::RemoveHeadChildMessageRequested)
            .await;
        // `localhost:0` refuses → `Err` → `ChildMessageDeleteFailed` (the
        // real event loop feeds it back to the App, which releases the
        // in-flight marker and emits the "删除失败：…" notice).
        let failed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match app.event_rx.try_recv() {
                    Ok(AppEvent::ChildMessageDeleteFailed {
                        node_id,
                        message_id,
                        error,
                    }) => break (node_id, message_id, error),
                    Ok(_) => continue,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("spawned delete must report back");
        let (node_id, message_id, error) = failed;
        assert_eq!((node_id.as_str(), message_id.as_str()), ("n1", "m-1"));
        assert_eq!(
            app.child_delete_in_flight,
            Some(("n1".to_string(), "m-1".to_string())),
            "the marker is held until the App handles the round-trip event"
        );
        let expected_notice = format!("删除失败：{error}");
        app.handle_event(AppEvent::ChildMessageDeleteFailed {
            node_id,
            message_id,
            error,
        })
        .await;
        let notices = drain_notices(&mut app);
        assert_eq!(
            notices
                .iter()
                .filter(|n| n.starts_with("删除失败："))
                .collect::<Vec<_>>(),
            vec![&expected_notice],
            "the transport error is carried into the notice"
        );
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-1".to_string(), "m-2".to_string()],
            "the local queue only changes on ChildMessageRemoved"
        );
        assert!(
            app.child_delete_in_flight.is_none(),
            "the failure releases the in-flight marker"
        );
    }

    // ── Task 14: tree-clear resets + `d` in-flight dedupe ──────────────────

    #[tokio::test]
    async fn generation_reset_clears_pending_child_messages() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        seed_queue(&mut app, "n2", &[("m-2", "b")]);
        app.handle_event(AppEvent::AgentGenerationReset { generation: 1 })
            .await;
        assert!(
            app.pending_child_messages.is_empty(),
            "a generation reset clears every node's pending queue"
        );
    }

    #[tokio::test]
    async fn turn_aborted_clears_pending_child_messages() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        app.handle_event(AppEvent::TurnAborted {
            reason: crate::state::agent_phase::TurnAbortReason::Interrupted,
        })
        .await;
        assert!(
            app.pending_child_messages.is_empty(),
            "an aborted turn clears the tree AND the pending queues"
        );
    }

    #[tokio::test]
    async fn double_d_press_with_in_flight_delete_sends_one_request() {
        let mut app = build_app_for_events();
        seed_addressable_child_focus(&mut app).await;
        seed_queue(&mut app, "n1", &[("m-1", "a"), ("m-2", "b")]);
        drain_pending_events(&mut app);

        // First `d`: the request is spawned and (node, message) is marked
        // in-flight synchronously — before the spawned call can answer.
        app.handle_event(AppEvent::RemoveHeadChildMessageRequested)
            .await;
        assert_eq!(
            app.child_delete_in_flight,
            Some(("n1".to_string(), "m-1".to_string())),
            "first d marks the head delete as in-flight"
        );

        // Second `d` while still in-flight: silently dropped. The in-flight
        // marker is unchanged and no new event is emitted. Asserted
        // synchronously: `localhost:0` makes the spawned call fail
        // asynchronously, so the marker is still set at this point.
        app.handle_event(AppEvent::RemoveHeadChildMessageRequested)
            .await;
        assert_eq!(
            app.child_delete_in_flight,
            Some(("n1".to_string(), "m-1".to_string())),
            "second d is a no-op while the first delete is in flight"
        );
        // The spawned localhost:0 call may already have failed and emitted
        // `ChildMessageDeleteFailed` by the time we drain (the `.await` above
        // yields to it). That is the FIRST request's outcome and is allowed;
        // a SECOND failure would mean the deduped `d` also spawned a DELETE.
        let failures = drain_all(&mut app)
            .iter()
            .filter(|ev| matches!(ev, AppEvent::ChildMessageDeleteFailed { .. }))
            .count();
        assert!(
            failures <= 1,
            "the deduped d must not spawn a second DELETE (saw {failures} failures)"
        );

        // The queue is untouched until the daemon confirms.
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-1".to_string(), "m-2".to_string()]
        );
    }

    #[tokio::test]
    async fn child_message_removed_clears_in_flight_marker() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        app.child_delete_in_flight = Some(("n1".to_string(), "m-1".to_string()));
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageRemoved {
            node_id: "n1".to_string(),
            message_id: "m-1".to_string(),
            already_read: false,
        })
        .await;
        assert!(
            app.child_delete_in_flight.is_none(),
            "a confirmed removal releases the in-flight marker"
        );
    }

    #[tokio::test]
    async fn child_message_delete_failed_clears_in_flight_and_notifies() {
        let mut app = build_app_for_events();
        seed_queue(&mut app, "n1", &[("m-1", "a")]);
        app.child_delete_in_flight = Some(("n1".to_string(), "m-1".to_string()));
        drain_pending_events(&mut app);
        app.handle_event(AppEvent::ChildMessageDeleteFailed {
            node_id: "n1".to_string(),
            message_id: "m-1".to_string(),
            error: "boom".to_string(),
        })
        .await;
        assert!(
            app.child_delete_in_flight.is_none(),
            "a failed delete releases the in-flight marker"
        );
        assert_eq!(
            drain_notices(&mut app),
            vec!["删除失败：boom".to_string()],
            "the failure is surfaced as a chat notice"
        );
        assert_eq!(
            queue_ids(&app, "n1"),
            vec!["m-1".to_string()],
            "the queue is intact on failure"
        );
    }

    // ── From dev (mcp-hot-reload): MCP reload phase-regression tests ──────
    use crate::state::agent_phase::AgentPhase;
    use crate::tui::app::PendingInput;
    use crate::tui::client::{McpServerInfoDto, ReloadMcpSummaryDto};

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

    // ── bang shell blocks (Task 6: daemon-owned persistent shell) ─────────

    fn shell_ev(gen: u64, command: &str, chunk: &str) -> AppEvent {
        AppEvent::ShellOutput {
            generation: gen,
            command: command.to_string(),
            chunk: chunk.to_string(),
            exit_code: None,
            cancelled: false,
            cwd_reset: None,
        }
    }

    fn shell_done(
        gen: u64,
        command: &str,
        exit_code: Option<i32>,
        cancelled: bool,
        cwd_reset: Option<&str>,
    ) -> AppEvent {
        AppEvent::ShellOutput {
            generation: gen,
            command: command.to_string(),
            chunk: String::new(),
            exit_code,
            cancelled,
            cwd_reset: cwd_reset.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn shell_output_builds_one_block_per_generation_and_appends_chunks() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(1, "ls", "a\n")).await;
        app.handle_event(shell_ev(1, "ls", "b\n")).await;
        app.handle_event(shell_ev(2, "pwd", "/x\n")).await; // 并行命令，独立块
        app.handle_event(shell_ev(1, "ls", "c\n")).await;

        let msgs = &app.committed_messages[base..];
        assert_eq!(msgs.len(), 2, "one block per generation");
        assert_eq!(msgs[0].role, MessageRole::System);
        assert_eq!(msgs[0].content, "$ ls\na\nb\nc\n");
        assert_eq!(msgs[1].content, "$ pwd\n/x\n");
        assert!(
            !app.has_running_turn(),
            "bang output never marks a turn running"
        );
    }

    #[tokio::test]
    async fn shell_output_terminal_appends_exit_line_and_ignores_later_events() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(3, "false", "")).await;
        app.handle_event(shell_done(3, "false", Some(1), false, None))
            .await;
        app.handle_event(shell_ev(3, "false", "late\n")).await; // 完成后忽略
        app.handle_event(shell_done(3, "false", Some(1), false, None))
            .await;

        assert_eq!(
            app.committed_messages[base].content,
            "$ false\n[exit code 1]"
        );
        assert_eq!(app.committed_messages.len(), base + 1);
    }

    #[tokio::test]
    async fn shell_output_cancelled_renders_ctrl_c_and_cwd_reset_notice() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(4, "sleep 9", "")).await;
        app.handle_event(shell_done(4, "sleep 9", None, true, None))
            .await;
        assert_eq!(app.committed_messages[base].content, "$ sleep 9\n^C");

        app.handle_event(shell_ev(5, "cd /", "")).await;
        app.handle_event(shell_done(5, "cd /", Some(0), false, Some("/root")))
            .await;
        assert_eq!(
            app.committed_messages[base + 1].content,
            "$ cd /\n(no output)\nShell cwd was reset to /root"
        );
    }

    /// F1 落地后的真实 daemon 事件流：首事件是空 chunk 建块回执，随后才
    /// 是实际输出。spec 4.5「命令行与输出同块」：首行 `$ echo hi`、随后
    /// `hi`；spec 4.6：零退出码不显示。头部与首个输出 chunk 之间必须有
    /// 分隔换行（否则渲染成 `$ echo hihi`）。
    #[tokio::test]
    async fn shell_output_renders_empty_receipt_then_stream_without_double_command_line() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(11, "echo hi", "")).await; // 空回执建块
        app.handle_event(shell_ev(11, "echo hi", "hi\n")).await;
        app.handle_event(shell_done(11, "echo hi", Some(0), false, None))
            .await;

        assert_eq!(app.committed_messages[base].content, "$ echo hi\nhi\n");
    }

    /// spec 4.6「空输出且成功」：`!true` 之类无输出且退出码 0 的命令必须
    /// 显示「无输出」提示（沿用旧本地实现的 `(no output)` 文案）。
    #[tokio::test]
    async fn shell_output_success_with_no_output_renders_hint() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(12, "true", "")).await;
        app.handle_event(shell_done(12, "true", Some(0), false, None))
            .await;
        assert_eq!(app.committed_messages[base].content, "$ true\n(no output)");
    }

    /// F3：切换会话（HistoryLoaded 重建 committed_messages）后，旧会话的
    /// bang 块索引不得指向新会话的消息——`shell_blocks` 必须一并清空。
    #[tokio::test]
    async fn history_loaded_clears_stale_shell_blocks() {
        let mut app = build_app();
        app.handle_event(shell_ev(13, "sleep 30", "")).await;
        assert!(app.shell_blocks.contains_key(&13));

        app.handle_event(AppEvent::HistoryLoaded {
            messages: Vec::new(),
            ui_messages: Vec::new(),
            metadata: None,
        })
        .await;
        assert!(
            app.shell_blocks.is_empty(),
            "session switch must drop stale shell block bookkeeping"
        );
        assert!(app.committed_messages.is_empty());
    }

    fn rendered(app: &mut App) -> String {
        let backend = TestBackend::new(140, 30);
        let mut terminal = Terminal::new(backend).expect("TUI test terminal");
        terminal
            .draw(|frame| app.render(frame))
            .expect("render TUI");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    async fn load_session_title(
        metadata: Option<serde_json::Value>,
        server_side: bool,
        expect_origin: bool,
    ) -> String {
        async fn cancel() -> axum::http::StatusCode {
            axum::http::StatusCode::NOT_FOUND
        }
        async fn usage() -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({"totals": null, "groups": []}))
        }
        async fn reset_generation() -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({"generation": 1}))
        }
        let response = serde_json::json!({
            "id": "loaded-session",
            "name": "Scheduled standup",
            "created_at": "2026-12-29T09:00:00Z",
            "updated_at": "2026-12-29T09:01:00Z",
            "messages": [{"role": "user", "content": "Summarize"}],
            "metadata": metadata,
        });
        let router = axum::Router::new()
            .route("/api/v1/sessions/:id/cancel", axum::routing::post(cancel))
            .route(
                "/api/v1/sessions/:id",
                axum::routing::get(move || {
                    let response = response.clone();
                    async move { axum::Json(response) }
                }),
            )
            .route("/api/v1/usage/summary", axum::routing::get(usage))
            .route(
                "/api/v1/agents/generation/reset",
                axum::routing::post(reset_generation),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind session-origin server");
        let address = listener.local_addr().expect("origin server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve session-origin server");
        });
        let settings: SettingsHandle = Arc::new(RwLock::new(Settings::default()));
        let mut app = App::new(
            DaemonClient::new(format!("http://{address}")),
            "old-session".to_string(),
            settings,
        );
        app.server_side_loop = server_side;
        app.session_state
            .show(vec![crate::tui::client::SessionInfo {
                id: "loaded-session".into(),
                name: "Scheduled standup".into(),
                created_at: String::new(),
                updated_at: String::new(),
                message_count: 1,
                summary: None,
            }]);
        app.handle_key_event(KeyCode::Enter.into());
        tokio::time::timeout(Duration::from_secs(10), async {
            while app.committed_messages.is_empty()
                || (expect_origin && app.session_origin.is_none())
            {
                let event = app.event_rx.recv().await.expect("session event channel");
                app.handle_event(event).await;
            }
        })
        .await
        .expect("session history is loaded");
        let output = rendered(&mut app);
        if let Some(handle) = app.global_event_reader.take() {
            handle.abort();
        }
        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
        if let Some(handle) = app.trace_event_reader.take() {
            handle.abort();
        }
        server.abort();
        output
    }

    #[tokio::test]
    async fn loaded_automation_session_shows_origin_next_to_title_in_client_mode() {
        let output = load_session_title(
            Some(serde_json::json!({
                "origin": "automation",
                "automation_name": "standup",
                "triggered_at": "2026-12-29T09:00:00Z",
                "future_metadata": {"compatible": true}
            })),
            false,
            true,
        )
        .await;
        assert!(
            output.contains("Scheduled standup"),
            "session title is visible: {output}"
        );
        assert!(
            output.contains("Automation · standup"),
            "origin is visible: {output}"
        );
        assert!(
            output.contains("12/29 09:00"),
            "trigger time is visible: {output}"
        );
        assert!(
            output.contains("Ready"),
            "existing session status remains visible"
        );
    }

    #[tokio::test]
    async fn loaded_ordinary_session_has_no_origin_in_server_mode() {
        let output = load_session_title(
            Some(serde_json::json!({"origin": "interactive", "future_metadata": true})),
            true,
            false,
        )
        .await;
        assert!(
            output.contains("Summarize"),
            "ordinary transcript remains visible"
        );
        assert!(
            !output.contains("Automation"),
            "ordinary session has no origin badge: {output}"
        );
        assert!(
            output.contains("Ready"),
            "server-mode status remains intact"
        );
    }

    /// Malformed origin metadata must still render: a localized / truncated
    /// `triggered_at` used to panic inside `SessionOrigin::label` and take the
    /// whole TUI down while loading a session.
    #[tokio::test]
    async fn loaded_session_with_malformed_origin_metadata_still_renders() {
        let output = load_session_title(
            Some(serde_json::json!({
                "origin": "automation",
                "automation_name": "站会",
                "triggered_at": "二零二六年十二月二十九日 09:00:00"
            })),
            false,
            true,
        )
        .await;
        // Wide CJK glyphs are laid out with inter-cell spacing by the test
        // terminal backend, so compare the visible text without layout gaps.
        let visible: String = output.chars().filter(|ch| !ch.is_whitespace()).collect();
        assert!(
            visible.contains("站会"),
            "session title is visible: {output}"
        );
        assert!(
            output.contains("Automation"),
            "origin is still visible: {output}"
        );
        assert!(
            output.contains("Ready"),
            "the session stays usable: {output}"
        );
    }

    /// An unnamed automation (no `automation_name` / `automation_id`) keeps a
    /// bare "Automation" badge instead of inventing a placeholder name.
    #[tokio::test]
    async fn loaded_unnamed_automation_session_shows_bare_badge() {
        let output = load_session_title(
            Some(serde_json::json!({"origin": "automation"})),
            false,
            true,
        )
        .await;
        assert!(
            output.contains("Automation"),
            "origin badge is visible: {output}"
        );
        assert!(
            !output.contains("Automation · automation"),
            "no placeholder name is invented: {output}"
        );
        assert!(
            output.contains("Ready"),
            "the session stays usable: {output}"
        );
    }

    #[tokio::test]
    async fn shell_output_signal_death_renders_terminated_line() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(6, "kill -9 $$", "")).await;
        app.handle_event(shell_done(6, "kill -9 $$", None, false, None))
            .await;
        assert_eq!(
            app.committed_messages[base].content,
            "$ kill -9 $$\n[terminated by signal]"
        );
    }

    #[tokio::test]
    async fn esc_cancels_running_shell_block_without_active_turn() {
        let mut app = build_app();
        app.handle_event(shell_ev(7, "sleep 30", "")).await;
        assert_eq!(app.latest_running_shell_generation(), Some(7));
        assert!(!app.has_running_turn());

        app.handle_key_event(KeyCode::Esc.into());
        assert_eq!(app.latest_running_shell_generation(), None);
        assert_eq!(
            app.committed_messages.last().unwrap().content,
            "$ sleep 30\n^C"
        );
    }

    #[tokio::test]
    async fn clear_shell_blocks_drops_blocks_without_touching_messages() {
        let mut app = build_app();
        app.handle_event(shell_ev(8, "sleep 30", "")).await;
        app.clear_shell_blocks();
        assert!(app.latest_running_shell_generation().is_none());
        // 清理后再来同 gen 事件：建新块（索引已失效，不能写坏旧消息）
        app.handle_event(shell_ev(8, "sleep 30", "x\n")).await;
        assert!(app
            .committed_messages
            .iter()
            .any(|m| m.content == "$ sleep 30\nx\n"));
    }

    // ── Stop-hook ownership (daemon-turn-host-alignment final review) ─────

    fn app_with_recording_stop_hook(test_name: &str) -> (App, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("stop-hook recorder tempdir");
        let path = temp.path().join(format!("{test_name}.log"));
        let mut manager = crate::runtime::hooks::HookManager::default();
        manager.register_workflow_hooks(vec![crate::runtime::hooks::HookDefinition {
            event: crate::runtime::hooks::HookEvent::Stop,
            matcher: None,
            when_state: None,
            actions: vec![crate::runtime::hooks::HookAction::Command {
                command: format!(
                    "echo fired event=%event% session_id=%session_id% stop_reason=%stop_reason% >> {}",
                    path.display()
                ),
                timeout_secs: 5,
            }],
        }]);
        let mut app = build_app_for_events();
        app.hook_manager = Arc::new(manager);
        (app, temp)
    }

    fn recorded_stop_count(temp: &tempfile::TempDir, test_name: &str) -> usize {
        std::fs::read_to_string(temp.path().join(format!("{test_name}.log")))
            .map(|content| {
                content
                    .lines()
                    .filter(|line| line.starts_with("fired "))
                    .count()
            })
            .unwrap_or(0)
    }

    async fn wait_for_stop_count(
        temp: &tempfile::TempDir,
        test_name: &str,
        expected: usize,
    ) -> usize {
        for _ in 0..100 {
            let count = recorded_stop_count(temp, test_name);
            if count >= expected {
                return count;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        recorded_stop_count(temp, test_name)
    }

    #[tokio::test]
    async fn server_owned_turn_complete_does_not_fire_local_stop_hook() {
        let test_name = "server_complete";
        let (mut app, temp) = app_with_recording_stop_hook(test_name);
        app.server_side_turn_active = true;

        app.handle_event(AppEvent::TurnComplete).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            recorded_stop_count(&temp, test_name),
            0,
            "the daemon owns Stop for a server-side turn"
        );
    }

    #[tokio::test]
    async fn server_owned_turn_abort_does_not_fire_local_stop_hook() {
        let test_name = "server_abort";
        let (mut app, temp) = app_with_recording_stop_hook(test_name);
        app.server_side_turn_active = true;

        app.handle_event(AppEvent::TurnAborted {
            reason: crate::state::agent_phase::TurnAbortReason::Interrupted,
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            recorded_stop_count(&temp, test_name),
            0,
            "the daemon owns Stop for a server-side abort"
        );
    }

    #[tokio::test]
    async fn client_owned_turn_completion_and_abort_still_fire_local_stop_hooks() {
        let test_name = "client_turns";
        let (mut app, temp) = app_with_recording_stop_hook(test_name);

        app.handle_event(AppEvent::TurnComplete).await;
        assert_eq!(wait_for_stop_count(&temp, test_name, 1).await, 1);

        app.handle_event(AppEvent::TurnAborted {
            reason: crate::state::agent_phase::TurnAbortReason::Interrupted,
        })
        .await;
        assert_eq!(wait_for_stop_count(&temp, test_name, 2).await, 2);

        let records = std::fs::read_to_string(temp.path().join(format!("{test_name}.log")))
            .expect("client-owned Stop hooks recorded");
        let lines: Vec<_> = records.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert!(line.contains("event=Stop"), "missing event: {line}");
            assert!(
                line.contains("session_id=test-queue"),
                "missing session_id: {line}"
            );
        }
        assert!(
            lines[0].contains("stop_reason=stop"),
            "completion must report stop: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("stop_reason=aborted: Interrupted"),
            "abort must report its reason: {}",
            lines[1]
        );
    }
}
