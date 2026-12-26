//! SubagentFocusView — full-screen event timeline for a subagent.
//!
//! Evolved from the old `DetailView` + `SubagentPanelState` design. The main
//! chat window stays clean; subagent progress is shown via a compact status
//! bar, and pressing Enter opens this full-screen focus view with the complete
//! event timeline.

use crate::api::ChatMessage;
use crate::progress::SubagentStatus;
use crate::tui::app::types::PendingChildMessage;
use crate::tui::app::{MessageRole, UIMessage};
use crate::tui::components::chat::message_to_lines;
use crate::tui::components::input::InputBox;
use crate::tui::components::subagent_tree::SubagentTree;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use textwrap::wrap as textwrap_wrap;
use unicode_width::UnicodeWidthStr;

/// Completed subagents are removed from the selector after this delay (seconds).
pub const COMPLETED_REMOVE_DELAY_SECS: u64 = 10;

/// Real subagent node IDs visible in the selector: grouping nodes are excluded
/// (via `real_node_list`), and completed nodes past the removal delay are
/// excluded — except the currently-viewed node, which is always kept so its
/// timeline remains accessible.
pub fn visible_node_ids(
    tree: &SubagentTree,
    completed_at: &HashMap<String, Instant>,
    now: Instant,
    current_node_id: &str,
) -> Vec<String> {
    tree.real_node_list()
        .into_iter()
        .filter(|id| {
            if id == current_node_id {
                return true;
            }
            match completed_at.get(id) {
                Some(t) => now.duration_since(*t).as_secs() < COMPLETED_REMOVE_DELAY_SECS,
                None => true,
            }
        })
        .collect()
}

/// Convert a sequence of `ChatMessage`s into `UIMessage`s for conversation-style
/// rendering in the subagent focus view.
///
/// The conversion follows a two-step algorithm:
///
/// **Step A — Build result map**: Scan messages and collect tool results keyed
/// by `tool_call_id`.
///
/// **Step B — Iterate and convert**: Scan messages again, generating `UIMessage`s.
/// Tool results that have been merged into an assistant's tool call are consumed
/// so they don't produce duplicate entries.
pub fn chat_messages_to_ui_messages(messages: &[ChatMessage]) -> Vec<UIMessage> {
    // Step A: build result map
    let mut result_map: HashMap<&str, &ChatMessage> = HashMap::new();
    for msg in messages {
        if msg.role == "tool" {
            if let Some(ref tcid) = msg.tool_call_id {
                result_map.insert(tcid.as_str(), msg);
            }
        }
    }

    // Step B: iterate and convert
    let mut consumed: HashSet<String> = HashSet::new();
    let mut ui_messages: Vec<UIMessage> = Vec::new();

    let empty_defaults = || UIMessage {
        role: MessageRole::User,
        content: String::new(),
        tool_name: None,
        tool_args: None,
        tool_collapsed: false,
        content_collapsed: false,
        tool_running: false,
        diff_data: None,
        tool_metadata: None,
    };

    for msg in messages {
        match msg.role.as_str() {
            "system" => {} // skip
            "user" => {
                ui_messages.push(UIMessage {
                    role: MessageRole::User,
                    // Steered user input arrives wrapped in a `<user-message>`
                    // envelope plus a model-facing instruction tail (see
                    // `SubagentInbox`); strip the wrapper so the focus view
                    // shows what the user actually typed.
                    content: strip_user_message_envelope(&msg.content.clone().unwrap_or_default()),
                    ..empty_defaults()
                });
            }
            "assistant" => {
                if let Some(ref content) = msg.content {
                    if !content.is_empty() {
                        ui_messages.push(UIMessage {
                            role: MessageRole::Assistant,
                            content: content.clone(),
                            ..empty_defaults()
                        });
                    }
                }

                if let Some(ref tool_calls) = msg.tool_calls {
                    for tc in tool_calls {
                        let args: serde_json::Value = serde_json::from_str(&tc.function.arguments)
                            .unwrap_or(serde_json::Value::Null);

                        let tool_metadata =
                            Some(serde_json::json!({"tool_call_id": tc.id.clone()}));

                        if let Some(result_msg) = result_map.get(tc.id.as_str()) {
                            let result_content = result_msg.content.clone().unwrap_or_default();
                            let diff_data = crate::tui::util::extract_diff_data(
                                &tc.function.name,
                                &args,
                                &result_content,
                            );

                            consumed.insert(tc.id.clone());

                            ui_messages.push(UIMessage {
                                role: MessageRole::Tool,
                                content: result_content,
                                tool_name: Some(tc.function.name.clone()),
                                tool_args: Some(args),
                                tool_collapsed: true,
                                content_collapsed: false,
                                tool_running: false,
                                diff_data,
                                tool_metadata,
                            });
                        } else {
                            ui_messages.push(UIMessage {
                                role: MessageRole::Tool,
                                content: String::new(),
                                tool_name: Some(tc.function.name.clone()),
                                tool_args: Some(args),
                                tool_collapsed: false,
                                content_collapsed: false,
                                tool_running: true,
                                diff_data: None,
                                tool_metadata,
                            });
                        }
                    }
                }
            }
            "tool" => {
                if let Some(ref tcid) = msg.tool_call_id {
                    if !consumed.contains(tcid.as_str()) {
                        consumed.insert(tcid.clone());
                        ui_messages.push(UIMessage {
                            role: MessageRole::Tool,
                            content: msg.content.clone().unwrap_or_default(),
                            tool_name: Some(tcid.clone()),
                            tool_args: None,
                            tool_collapsed: true,
                            content_collapsed: false,
                            tool_running: false,
                            diff_data: None,
                            tool_metadata: None,
                        });
                    }
                }
            }
            _ => {} // unknown roles skipped
        }
    }

    ui_messages
}

/// State for the full-screen subagent focus view.
#[derive(Debug, Clone)]
pub struct FocusViewState {
    pub node_id: String,
    pub label: String,
    pub messages: Vec<ChatMessage>,
    pub collapsed_tool_ids: HashSet<String>,
    pub status: SubagentStatus,
    pub elapsed_ms: u64,
    pub cumulative_tokens: u64,
    pub token_budget_k: Option<u64>,
    pub round: Option<usize>,
    pub max_rounds: Option<usize>,
    pub error_message: Option<String>,
    pub current_tool: Option<String>,
    pub current_params: Option<String>,
    /// Fine-grained LLM phase while running (connecting / streaming /
    /// thinking), shown as a suffix on the header Status label so the focus
    /// view matches the main agent's status bar. `None` for terminal nodes
    /// and producers that don't track phases.
    pub llm_phase: Option<crate::progress::SubagentPhase>,
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
    pub scroll_offset: usize,
    pub auto_scroll: bool,
    pub selector_index: usize,
    /// Per-node live text buffer: streamed `SubagentProgress.text_delta`
    /// chunks accumulated while the node is nonterminal. Cleared when a
    /// terminal progress event arrives — the terminal `text_snapshot` is the
    /// single authoritative final text and is never concatenated with the
    /// live stream.
    pub live_deltas: Vec<String>,
    /// Transient terminal notice shown in the queue-row slot
    /// (`⚠ 子代理已结束，N 条消息未送达`) for at most 5 seconds after the
    /// subagent ended with messages still queued. Set via
    /// `show_undelivered_notice`; expires on read in `active_notice`.
    pub undelivered_notice: Option<(usize, Instant)>,
}

/// Cap on the total characters retained in the live-delta buffer. Once
/// exceeded, oldest chunks are dropped so long-running subagents don't grow
/// the buffer unboundedly; the focus view renders only the tail anyway.
const LIVE_DELTA_BUFFER_MAX_CHARS: usize = 64 * 1024;

impl FocusViewState {
    /// Build a `FocusViewState` from a node in the tree.
    /// Returns `None` if the node doesn't exist. The selector cursor is
    /// initialized to align with `node_id` (D2): `real_node_list` position +1
    /// (the +1 accounts for the "main" entry at index 0).
    pub fn build(node_id: &str, tree: &SubagentTree) -> Option<Self> {
        let node = tree.nodes.get(node_id)?;
        let p = &node.progress;
        let pos = tree.real_node_list().iter().position(|id| id == node_id);
        let selector_index = pos.map(|i| i + 1).unwrap_or(0);
        // Deltas are live-only and cannot be replayed from history; seed with
        // the latest chunk when the node is still streaming so an opened view
        // immediately shows live text. Terminal nodes start with an empty
        // buffer (their `text_snapshot` is authoritative).
        let live_deltas = if !p.status.is_terminal() {
            p.text_delta
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| vec![d.to_string()])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Some(Self {
            node_id: node_id.to_string(),
            label: p.label.clone(),
            messages: p.messages.clone(),
            collapsed_tool_ids: HashSet::new(),
            status: p.status.clone(),
            elapsed_ms: p.elapsed_ms,
            cumulative_tokens: p.cumulative_tokens,
            token_budget_k: p.token_budget_k,
            round: p.round,
            max_rounds: p.max_rounds,
            error_message: p.error_details.as_ref().map(|e| e.message.clone()),
            current_tool: p.current_tool.clone(),
            current_params: p.current_params.clone(),
            llm_phase: p.llm_phase.clone(),
            model_routing: p.model_routing.clone(),
            scroll_offset: 0,
            auto_scroll: true,
            selector_index,
            live_deltas,
            undelivered_notice: None,
        })
    }

    /// Show `⚠ 子代理已结束，N 条消息未送达` in the queue-row slot for
    /// ≤5s (spec). Called when `reconcile_child_messages` finds the focused
    /// node terminal with messages still queued.
    pub fn show_undelivered_notice(&mut self, count: usize, now: Instant) {
        self.undelivered_notice = Some((count, now));
    }

    /// The undelivered count if the transient notice is still within its 5s
    /// window at `now`; `None` once expired (or never set).
    fn active_notice(&self, now: Instant) -> Option<usize> {
        self.undelivered_notice
            .filter(|(_, at)| now.duration_since(*at) < Duration::from_secs(5))
            .map(|(count, _)| count)
    }

    /// Feed a `SubagentProgress` update into the live-delta buffer.
    ///
    /// Terminal detection is status-driven (`status.is_terminal()`), not
    /// delta-presence-driven: terminal progress events carry
    /// `text_delta: None`, so "no delta" must NOT clear the buffer — only an
    /// actually-terminal status does. On terminal arrival the buffer is
    /// cleared entirely: the terminal `text_snapshot` shown from
    /// `messages`/snapshot is the single authoritative final text.
    pub fn observe_progress(&mut self, progress: &crate::progress::SubagentProgress) {
        if progress.node_id != self.node_id {
            return;
        }
        if progress.status.is_terminal() {
            self.live_deltas.clear();
            return;
        }
        if let Some(delta) = progress.text_delta.as_deref() {
            if !delta.is_empty() {
                self.live_deltas.push(delta.to_string());
                self.clamp_live_deltas();
            }
        }
    }

    /// Drop oldest chunks while the buffer exceeds the character cap.
    fn clamp_live_deltas(&mut self) {
        let mut total: usize = self.live_deltas.iter().map(|d| d.chars().count()).sum();
        while total > LIVE_DELTA_BUFFER_MAX_CHARS && !self.live_deltas.is_empty() {
            let dropped = self.live_deltas.remove(0).chars().count();
            total -= dropped;
        }
    }

    /// Rebuild cached data from the tree, preserving UI state.
    /// When `auto_scroll` is true, `scroll_offset` is reset to 0 so the
    /// timeline stays pinned to the latest events.
    pub fn rebuild(&mut self, tree: &SubagentTree) {
        if let Some(node) = tree.nodes.get(&self.node_id) {
            let p = &node.progress;
            self.label = p.label.clone();
            self.messages = p.messages.clone();
            // collapsed_tool_ids preserved — stale tool_call IDs from
            // old messages are harmless (they won't match new messages)
            self.status = p.status.clone();
            self.elapsed_ms = p.elapsed_ms;
            self.cumulative_tokens = p.cumulative_tokens;
            self.current_tool = p.current_tool.clone();
            self.current_params = p.current_params.clone();
            self.error_message = p.error_details.as_ref().map(|e| e.message.clone());
            self.round = p.round;
            self.max_rounds = p.max_rounds;
            self.llm_phase = p.llm_phase.clone();
            // Defensive terminal close-out: once the node is terminal the
            // text_snapshot is authoritative — the live buffer must not
            // survive into the final view (status-driven, not
            // delta-presence-driven).
            if p.status.is_terminal() && !self.live_deltas.is_empty() {
                self.live_deltas.clear();
            }
            if self.auto_scroll {
                self.scroll_offset = 0;
            }
        }
    }

    /// Toggle fold/expand of all tool calls in the timeline.
    /// If all are collapsed (empty set), expand all; otherwise collapse all.
    /// Shared by the `t` key and `Ctrl+E` while the focus view is open.
    pub fn toggle_fold_all(&mut self) {
        let ui_msgs = chat_messages_to_ui_messages(&self.messages);
        if self.collapsed_tool_ids.is_empty() {
            for msg in &ui_msgs {
                if msg.role == MessageRole::Tool {
                    if let Some(ref meta) = msg.tool_metadata {
                        if let Some(tid) = meta.get("tool_call_id").and_then(|v| v.as_str()) {
                            self.collapsed_tool_ids.insert(tid.to_string());
                        }
                    }
                }
            }
        } else {
            self.collapsed_tool_ids.clear();
        }
    }

    /// Toggle fold/expand of the last tool call in the timeline.
    /// Bound to `Ctrl+O` while the focus view is open.
    pub fn toggle_fold_latest(&mut self) {
        let ui_msgs = chat_messages_to_ui_messages(&self.messages);
        for msg in ui_msgs.iter().rev() {
            if msg.role == MessageRole::Tool {
                if let Some(ref meta) = msg.tool_metadata {
                    if let Some(tid) = meta.get("tool_call_id").and_then(|v| v.as_str()) {
                        let tid = tid.to_string();
                        if self.collapsed_tool_ids.contains(&tid) {
                            self.collapsed_tool_ids.remove(&tid);
                        } else {
                            self.collapsed_tool_ids.insert(tid);
                        }
                        break;
                    }
                }
            }
        }
    }
}

/// Full-screen focus view renderer.
pub struct FocusView;

/// tier 的中文/占位展示，供路由行与回退原因共用，避免两处 match。
fn tier_label(tier: Option<crate::config::models::ModelTier>) -> &'static str {
    use crate::config::models::ModelTier;
    match tier {
        Some(ModelTier::Light) => "light",
        Some(ModelTier::Medium) => "medium",
        Some(ModelTier::Heavy) => "heavy",
        None => "-",
    }
}

/// 格式化 header 路由行：`provider/model · tier · 来源 [跨厂商] [已回归]`。
///
/// - `tier` 缺失（回退到会话模型）时显示 `-` 占位。
/// - `来源`/`回退原因` 中文标签与 Web `SubagentDetailPanel.tsx` 译法一致：
///   显式/类型默认/打分/分类器/回退；路由未启用/档位无可用模型/打分处于边界/
///   分类器失败/<tier> 档位不可用/跨厂商不可用回归。
/// - `fallback_reason` 追加 ` · 回退:<原因>`，与现有 header/status 风格一致。
/// - 跨厂商与跨厂商回归重派分别以 `[跨厂商]` / `[已回归]` 标记追加。
pub(crate) fn routing_line(r: &crate::progress::ModelRoutingInfo) -> String {
    use crate::progress::{FallbackReason, RouteSource};

    let tier_str = tier_label(r.tier);
    let source_str = match r.route_source {
        RouteSource::Explicit => "显式",
        RouteSource::TypeDefault => "类型默认",
        RouteSource::Scored => "打分",
        RouteSource::Classified => "分类器",
        RouteSource::Fallback => "回退",
    };
    let mut line = format!("{}/{} · {} · {}", r.provider, r.model, tier_str, source_str);
    if let Some(reason) = r.fallback_reason {
        let reason_str = match reason {
            FallbackReason::RoutingDisabled => "路由未启用".to_string(),
            FallbackReason::NoTierModels => "档位无可用模型".to_string(),
            FallbackReason::TierUnavailable(t) => format!("{} 档位不可用", tier_label(Some(t))),
            FallbackReason::Borderline => "打分处于边界".to_string(),
            FallbackReason::ClassifierFailed => "分类器失败".to_string(),
            FallbackReason::CrossProviderReturn => "跨厂商不可用回归".to_string(),
        };
        line.push_str(&format!(" · 回退:{}", reason_str));
    }
    if r.cross_provider {
        line.push_str(" [跨厂商]");
    }
    if r.returned_to_session {
        line.push_str(" [已回归]");
    }
    line
}

impl FocusView {
    /// Render the focus view full-screen.
    ///
    /// Six-block layout: `[header(5), queue_row(0|2), input(0|n),
    /// timeline(Min), selector(8), help(1|2)]`. The queue row shows either the
    /// pending-message queue (`⏳ N queued — …`) or, for ≤5s after the node
    /// ended with undelivered messages, the transient `⚠ …未送达` notice —
    /// both in the same slot; the row collapses to height 0 when neither
    /// applies. The input box is rendered only in input mode, where the
    /// selector border also switches to the inactive color to show focus.
    // The parameter list is the task's specified public interface; grouping
    // it into a struct would only move the nine fields elsewhere.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        f: &mut Frame,
        area: Rect,
        state: &FocusViewState,
        tree: &SubagentTree,
        completed_at: &HashMap<String, Instant>,
        now: Instant,
        spinner_frame: u8,
        queue: &[PendingChildMessage],
        input: Option<&mut InputBox>,
    ) {
        // 动态 header 行预算（6.2 回归修复）：label wrap 行数 + 状态行 + 可选路由行
        // + 可选 Error 行。无路由时保持旧最小高度 5（内高 3：label1+info+error）；
        // 有路由/长 label 时按需加高，避免 Error 行被裁。先按可用宽度估算 label
        // wrap 行数，再据此确定 header 高度。
        let header_label_w = area.width.saturating_sub(9).max(10) as usize;
        let label_rows = textwrap_wrap(&state.label, header_label_w)
            .len()
            .clamp(1, 2) as u16;
        let header_inner_lines = label_rows
            + 1 // status/elapsed 行
            + u16::from(state.model_routing.is_some())
            + u16::from(state.error_message.is_some());
        let header_height = (header_inner_lines + 2).max(5); // +2 边框；最小旧值 5

        // Below ~13 rows the Cassowary solver squeezes the fixed-length blocks
        // (header / queue row / INPUT) toward zero before it touches the
        // timeline's Min(5). An input box that is 0 rows tall while the user is
        // in input mode means invisible keystrokes — refuse to render and say
        // so instead of silently eating input.
        if area.height < 13 {
            f.render_widget(
                Paragraph::new(" ⚠ Terminal too small for the subagent focus view (need ≥13 rows)")
                    .style(Style::default().fg(Color::Rgb(243, 139, 168))),
                area,
            );
            return;
        }
        let in_input = input.is_some();
        let notice = state.active_notice(now);
        // Help bar text. `i` / `d` only make sense while the subagent can
        // still read messages; a terminal node has nobody to talk to.
        let total = state.messages.len();
        let scroll_info = if total > 0 {
            if state.scroll_offset == 0 {
                "(latest)".to_string()
            } else {
                format!("({}\u{2191})", state.scroll_offset)
            }
        } else {
            "(no events)".to_string()
        };
        let mut help_text = format!(
            " \u{2191}\u{2193} navigate  Enter switch/exit  t fold  Esc back  wheel scroll timeline  {}",
            scroll_info
        );
        if !state.status.is_terminal() {
            help_text.push_str("  i 发送消息  d 删除队首");
        }
        // One row when the text fits; two (wrapped) on narrow terminals so
        // the trailing `i`/`d` hints are never clipped away.
        let help_h = if UnicodeWidthStr::width(help_text.as_str()) > area.width as usize {
            2u16
        } else {
            1u16
        };
        let queue_row_h = if notice.is_some() || !queue.is_empty() {
            2u16
        } else {
            0
        };
        // Measure the input box by shared borrow so `input` is still owned
        // (`&mut`) when rendered below.
        let input_h = input
            .as_ref()
            .map_or(0, |i| i.preferred_height(area.width).max(3));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(header_height), // header (动态行预算，见上)
                Constraint::Length(queue_row_h),   // ⏳ queue / transient undelivered notice
                Constraint::Length(input_h),       // input mode (i)
                Constraint::Min(5),                // timeline
                Constraint::Length(8),             // selector
                Constraint::Length(help_h),        // help
            ])
            .split(area);

        let active_border = Style::default().fg(Color::Rgb(249, 226, 175));
        let inactive_border = Style::default().fg(Color::Rgb(80, 80, 100));

        // ── Header ────────────────────────────────────────────────────
        let header_border = inactive_border;
        let header_block = Block::default()
            .title(" Subagent Focus ")
            .borders(Borders::ALL)
            .border_style(header_border)
            .style(Style::default().bg(Color::Rgb(26, 26, 46)));
        let header_inner = header_block.inner(chunks[0]);
        f.render_widget(header_block, chunks[0]);

        let (status_label, status_color) = status_display(&state.status);
        // Append the fine-grained LLM phase for non-terminal nodes so the
        // header shows e.g. `Running · Streaming…` like the main agent's
        // status bar. Terminal nodes and phase-less producers stay bare.
        let status_label = match (&state.llm_phase, state.status.is_terminal()) {
            (Some(phase), false) => format!("{} · {}", status_label, phase.label()),
            _ => status_label.to_string(),
        };
        let total_secs = state.elapsed_ms as f64 / 1000.0;

        // Wrap label to available width (prefix " Task: " = 7 chars).
        let label_w = header_inner.width.saturating_sub(7).max(10) as usize;
        let wrapped = textwrap_wrap(&state.label, label_w);
        let mut header_lines: Vec<Line> = Vec::new();
        for (i, line) in wrapped.iter().take(2).enumerate() {
            let prefix = if i == 0 { " Task: " } else { "       " };
            header_lines.push(Line::from(vec![
                Span::styled(prefix, Style::default().fg(Color::Rgb(108, 112, 134))),
                Span::styled(
                    line.to_string(),
                    Style::default()
                        .fg(Color::Rgb(249, 226, 175))
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        // Compact info line: Status | Time | Rounds | Tokens
        let round_str = match (state.round, state.max_rounds) {
            (Some(r), Some(mr)) => format!("R:{}/{}", r, mr),
            (Some(r), None) => format!("R:{}", r),
            _ => "R:-".to_string(),
        };
        header_lines.push(Line::from(vec![
            Span::styled(" ", Style::default()),
            Span::styled(
                status_label,
                Style::default()
                    .fg(status_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" | ", Style::default().fg(Color::Rgb(108, 112, 134))),
            Span::styled(
                format!("{:.1}s", total_secs),
                Style::default().fg(Color::Rgb(180, 180, 200)),
            ),
            Span::styled(" | ", Style::default().fg(Color::Rgb(108, 112, 134))),
            Span::styled(round_str, Style::default().fg(Color::Rgb(180, 180, 200))),
            Span::styled(" | ", Style::default().fg(Color::Rgb(108, 112, 134))),
            Span::styled(
                format!("{} tok", state.cumulative_tokens),
                Style::default().fg(Color::Rgb(180, 180, 200)),
            ),
        ]));

        // 路由依据行（Task 6.2）：provider/model · tier · 来源 [跨厂商] [已回归]，
        // 在 status/elapsed 行之后、Error 行之前展示。
        if let Some(ref mr) = state.model_routing {
            // 与 Error 行同样按 label_w truncate，避免长路由串越界。
            let route_display = truncate(&routing_line(mr), label_w);
            header_lines.push(Line::from(vec![
                Span::styled(" Route: ", Style::default().fg(Color::Rgb(108, 112, 134))),
                Span::styled(
                    route_display,
                    Style::default().fg(if mr.cross_provider {
                        Color::Rgb(250, 200, 120)
                    } else {
                        Color::Rgb(180, 180, 200)
                    }),
                ),
            ]));
        }

        if let Some(ref err) = state.error_message {
            let err_display = truncate(err, label_w);
            header_lines.push(Line::from(vec![
                Span::styled(" Error: ", Style::default().fg(Color::Rgb(108, 112, 134))),
                Span::styled(
                    err_display,
                    Style::default()
                        .fg(Color::Rgb(243, 139, 168))
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        f.render_widget(Paragraph::new(header_lines), header_inner);

        // ── Queue row / transient undelivered notice ────────────────
        // Same slot, height 2 (wrapping allowed). The notice takes
        // precedence over the queue count while it is active.
        if queue_row_h > 0 {
            let line = if let Some(count) = notice {
                Line::styled(
                    format!(" ⚠ 子代理已结束，{count} 条消息未送达"),
                    Style::default().fg(Color::Rgb(243, 139, 168)),
                )
            } else {
                // Oldest queued text, capped at 80 chars (+ ellipsis).
                let oldest: String = queue
                    .first()
                    .map(|m| m.text.chars().take(80).collect())
                    .unwrap_or_default();
                let ellipsized = if queue.first().map_or(0, |m| m.text.chars().count()) > 80 {
                    format!("{oldest}…")
                } else {
                    oldest
                };
                Line::from(vec![
                    Span::styled(
                        format!(" ⏳ {} queued — 子代理下一轮读取", queue.len()),
                        Style::default().fg(Color::Rgb(249, 226, 175)),
                    ),
                    Span::styled(
                        format!(" · {ellipsized}"),
                        Style::default().fg(Color::Rgb(108, 112, 134)),
                    ),
                ])
            };
            f.render_widget(Paragraph::new(line).wrap(Wrap { trim: false }), chunks[1]);
        }

        // ── Input box (input mode only) ──────────────────────────────
        if let Some(input) = input {
            input.render(f, chunks[2], Some(Color::Rgb(249, 226, 175)));
        }

        // ── Timeline ──────────────────────────────────────────────────
        let timeline_border = inactive_border;
        let timeline_block = Block::default()
            .title(" Conversation ")
            .borders(Borders::ALL)
            .border_style(timeline_border)
            .style(Style::default().bg(Color::Rgb(26, 26, 46)));
        let timeline_inner = timeline_block.inner(chunks[3]);
        f.render_widget(timeline_block, chunks[3]);

        let timeline_lines = build_conversation_lines(state, timeline_inner, spinner_frame);
        f.render_widget(Paragraph::new(timeline_lines), timeline_inner);

        // ── Selector ──────────────────────────────────────────────────
        // While typing in the input box the selector is not the keyboard
        // focus — dim its border to say so.
        let selector_border = if in_input {
            inactive_border
        } else {
            active_border
        };
        let selector_block = Block::default()
            .title(" Subagents ")
            .borders(Borders::ALL)
            .border_style(selector_border)
            .style(Style::default().bg(Color::Rgb(26, 26, 46)));
        let selector_inner = selector_block.inner(chunks[4]);
        f.render_widget(selector_block, chunks[4]);

        let selector_lines = build_selector_lines(state, tree, completed_at, now, selector_inner);
        f.render_widget(Paragraph::new(selector_lines), selector_inner);

        // ── Help bar ──────────────────────────────────────────────────
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                help_text,
                Style::default().fg(Color::Rgb(108, 112, 134)),
            )]))
            .wrap(Wrap { trim: false }),
            chunks[5],
        );
    }
}

fn status_display(status: &SubagentStatus) -> (&'static str, Color) {
    match status {
        SubagentStatus::Completed => ("COMPLETED", Color::Rgb(166, 227, 161)),
        SubagentStatus::Failed => ("FAILED", Color::Rgb(243, 139, 168)),
        SubagentStatus::Cancelled => ("CANCELLED", Color::Rgb(243, 139, 168)),
        SubagentStatus::Running => ("RUNNING", Color::Rgb(249, 226, 175)),
        SubagentStatus::Pending => ("PENDING", Color::Rgb(108, 112, 134)),
        SubagentStatus::WaitingForChildren => ("WAITING", Color::Rgb(137, 180, 250)),
        SubagentStatus::Finalizing => ("FINALIZING", Color::Rgb(166, 227, 161)),
        SubagentStatus::Cancelling => ("CANCELLING", Color::Rgb(243, 139, 168)),
    }
}

/// Strip the steering envelope from an injected user message so the focus
/// view shows what the user actually typed. Thin wrapper over the shared
/// `runtime::steering` parser (single source of truth for the tag).
fn strip_user_message_envelope(content: &str) -> String {
    crate::agent::runtime::strip_steered_user_message(content)
}

/// Compute the start index for displaying `available` events from `len` total,
/// where `scroll_offset` is lines-from-bottom (0 = newest, higher = older).
/// Clamps so the window never runs past the oldest event.
fn timeline_start_index(len: usize, available: usize, scroll_offset: usize) -> usize {
    let max_start = len.saturating_sub(available);
    max_start.saturating_sub(scroll_offset.min(max_start))
}

/// Max rendered lines for the live text block above the conversation area.
/// The live stream is capped to its tail so it never crowds out the
/// committed timeline.
const LIVE_TEXT_MAX_LINES: usize = 6;

/// Build the live streamed-text lines rendered above the conversation
/// (snapshot) area. Empty unless the node is nonterminal and at least one
/// delta chunk has been buffered. Chunks are concatenated as-is (they are
/// incremental text deltas), wrapped to `width`, and trimmed to the trailing
/// [`LIVE_TEXT_MAX_LINES`] lines.
fn build_live_text_lines(
    live_deltas: &[String],
    status: &SubagentStatus,
    width: u16,
    max_lines: usize,
) -> Vec<Line<'static>> {
    if status.is_terminal() || live_deltas.is_empty() {
        return Vec::new();
    }
    let text: String = live_deltas.concat();
    if text.is_empty() {
        return Vec::new();
    }
    let wrap_width = width.saturating_sub(2).max(1) as usize;
    let mut wrapped: Vec<String> = textwrap_wrap(&text, wrap_width)
        .into_iter()
        .map(|cow| cow.into_owned())
        .collect();
    // Keep only the tail so the block stays bounded.
    if wrapped.len() > max_lines {
        let start = wrapped.len() - max_lines;
        wrapped = wrapped.split_off(start);
    }
    wrapped
        .into_iter()
        .map(|l| {
            Line::from(vec![Span::styled(
                format!(" {}", l),
                Style::default().fg(Color::Rgb(137, 180, 250)),
            )])
        })
        .collect()
}

fn build_conversation_lines(
    state: &FocusViewState,
    inner: Rect,
    spinner_frame: u8,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();

    // Live streamed text above the conversation area: only while the node is
    // nonterminal and deltas are buffered. Terminal status clears the buffer
    // (see `observe_progress`) so only the authoritative `text_snapshot`
    // timeline remains.
    let live_lines = build_live_text_lines(
        &state.live_deltas,
        &state.status,
        inner.width,
        LIVE_TEXT_MAX_LINES,
    );
    if !live_lines.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            " ── live output ──",
            Style::default().fg(Color::Rgb(108, 112, 134)),
        )]));
        lines.extend(live_lines);
        lines.push(Line::from(vec![Span::styled("", Style::default())]));
    }

    if state.messages.is_empty() {
        if !lines.is_empty() {
            return lines;
        }
        lines.push(Line::from(vec![Span::styled(
            "Waiting for subagent…",
            Style::default().fg(Color::Rgb(108, 112, 134)),
        )]));
        return lines;
    }

    let ui_messages = chat_messages_to_ui_messages(&state.messages);
    let total = ui_messages.len();

    for (idx, ui_msg) in ui_messages.iter().enumerate() {
        let show_tool_expand_hint = idx == total - 1;

        let mut msg = ui_msg.clone();

        // Apply fold override from collapsed_tool_ids
        if msg.role == MessageRole::Tool {
            let tool_id = msg
                .tool_metadata
                .as_ref()
                .and_then(|m| m.get("tool_call_id"))
                .and_then(|v| v.as_str());
            if let Some(tid) = tool_id {
                // Not in set = collapsed (default); in set = expanded
                msg.tool_collapsed = !state.collapsed_tool_ids.contains(tid);
            }
        }

        lines.extend(message_to_lines(
            &msg,
            inner.width,
            spinner_frame,
            show_tool_expand_hint,
        ));
    }

    // Scroll: use existing timeline_start_index for lines-from-bottom
    let available = inner.height as usize;
    let total_lines = lines.len();
    let start = timeline_start_index(total_lines, available, state.scroll_offset);
    if start > 0 {
        lines = lines.into_iter().skip(start).collect();
    }

    lines
}

fn build_selector_lines(
    state: &FocusViewState,
    tree: &SubagentTree,
    completed_at: &HashMap<String, Instant>,
    now: Instant,
    inner: Rect,
) -> Vec<Line<'static>> {
    let visible = visible_node_ids(tree, completed_at, now, &state.node_id);
    // Unified list: ["main", ...visible]. selector_index 0 = main, i+1 = visible[i].
    let total_len = 1 + visible.len();
    let available = inner.height as usize;
    let avail = available.min(total_len);

    // Sliding window: keep selector_index visible. Pure function of
    // selector_index + list length + avail; not stored in state.
    let mut scroll_start = 0usize;
    if state.selector_index < scroll_start {
        scroll_start = state.selector_index;
    }
    if state.selector_index >= scroll_start + avail && avail > 0 {
        scroll_start = state.selector_index.saturating_sub(avail) + 1;
    }
    let max_start = total_len.saturating_sub(avail);
    if scroll_start > max_start {
        scroll_start = max_start;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let cursor_color = Color::Rgb(249, 226, 175);

    // "main" entry at absolute index 0 — only render when inside the window.
    if avail > 0 && scroll_start == 0 {
        let is_main_selected = state.selector_index == 0;
        let selector = if is_main_selected { "▶ " } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(selector, Style::default().fg(cursor_color)),
            Span::styled(
                "main",
                Style::default()
                    .fg(Color::Rgb(180, 180, 200))
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    // Subagent entries: absolute index = i + 1 (visible[i]).
    for (i, node_id) in visible.iter().enumerate() {
        let abs_index = i + 1;
        if abs_index < scroll_start || abs_index >= scroll_start + avail {
            continue;
        }
        let is_current = node_id == &state.node_id;
        let is_selected = abs_index == state.selector_index;
        let node = tree.nodes.get(node_id);
        let (icon, icon_color) = if let Some(n) = node {
            selector_status_icon(&n.progress.status)
        } else {
            ("?", Color::Rgb(108, 112, 134))
        };
        let label = node
            .map(|n| n.progress.label.clone())
            .unwrap_or_else(|| node_id.clone());

        let selector = if is_selected { "▶ " } else { "  " };
        let current_marker = if is_current { " ●" } else { "" };

        // Dim completed-but-not-yet-removed nodes; highlight current/selected.
        let is_completed = node
            .map(|n| {
                matches!(
                    n.progress.status,
                    SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
                )
            })
            .unwrap_or(false);
        let label_color = if is_current {
            Color::Rgb(249, 226, 175)
        } else if is_selected {
            Color::Rgb(137, 180, 250)
        } else if is_completed {
            Color::Rgb(90, 90, 110) // dim gray for completed
        } else {
            Color::Rgb(180, 180, 200)
        };

        let elapsed_ms = node.map(|n| n.progress.elapsed_ms).unwrap_or(0);
        let elapsed_secs = elapsed_ms as f64 / 1000.0;
        let time_str = if elapsed_secs >= 60.0 {
            format!("{:.0}m", elapsed_secs / 60.0)
        } else {
            format!("{:.1}s", elapsed_secs)
        };
        let max_w = inner.width.saturating_sub(18) as usize;
        let display = truncate(&label, max_w);

        lines.push(Line::from(vec![
            Span::styled(selector, Style::default().fg(cursor_color)),
            Span::styled(format!("{} ", icon), Style::default().fg(icon_color)),
            Span::styled(
                display,
                Style::default()
                    .fg(label_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {:>6}", time_str),
                Style::default().fg(Color::Rgb(108, 112, 134)),
            ),
            Span::styled(current_marker, Style::default().fg(cursor_color)),
        ]));
    }

    lines
}

fn selector_status_icon(status: &SubagentStatus) -> (&'static str, Color) {
    match status {
        SubagentStatus::Running => ("⟳", Color::Rgb(137, 180, 250)),
        SubagentStatus::Pending => ("○", Color::Rgb(108, 112, 134)),
        SubagentStatus::Completed => ("✓", Color::Rgb(166, 227, 161)),
        SubagentStatus::Failed => ("✗", Color::Rgb(243, 139, 168)),
        SubagentStatus::Cancelled => ("⊘", Color::Rgb(243, 139, 168)),
        SubagentStatus::WaitingForChildren => ("◌", Color::Rgb(137, 180, 250)),
        SubagentStatus::Finalizing => ("◆", Color::Rgb(166, 227, 161)),
        SubagentStatus::Cancelling => ("◐", Color::Rgb(243, 139, 168)),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{}...", truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::{SubagentEvent, SubagentEventType, SubagentProgress};
    use crate::tui::components::subagent_tree::SubagentNode;

    #[test]
    fn strip_user_message_envelope_unwraps_steered_content() {
        let wrapped =
            crate::agent::runtime::wrap_steered_user_message("please also check the tests");
        assert_eq!(
            strip_user_message_envelope(&wrapped),
            "please also check the tests"
        );
    }

    #[test]
    fn strip_user_message_envelope_leaves_plain_content_untouched() {
        assert_eq!(strip_user_message_envelope("hello world"), "hello world");
        // Unterminated envelope is not produced by the injector; show as-is.
        assert_eq!(
            strip_user_message_envelope("<steered-user-message>\nno closing tag"),
            "<steered-user-message>\nno closing tag"
        );
    }

    #[test]
    fn chat_messages_strips_user_envelope_for_display() {
        let msgs = vec![ChatMessage::user(
            crate::agent::runtime::wrap_steered_user_message("focus on auth"),
        )];
        let ui = chat_messages_to_ui_messages(&msgs);
        assert_eq!(ui.len(), 1);
        assert_eq!(ui[0].content, "focus on auth");
        assert_eq!(ui[0].role, MessageRole::User);
    }

    #[test]
    fn test_lifecycle_status_display_helpers() {
        assert_eq!(
            status_display(&SubagentStatus::WaitingForChildren),
            ("WAITING", Color::Rgb(137, 180, 250))
        );
        assert_eq!(
            status_display(&SubagentStatus::Finalizing),
            ("FINALIZING", Color::Rgb(166, 227, 161))
        );
        assert_eq!(
            status_display(&SubagentStatus::Cancelling),
            ("CANCELLING", Color::Rgb(243, 139, 168))
        );

        assert_eq!(
            selector_status_icon(&SubagentStatus::WaitingForChildren),
            ("◌", Color::Rgb(137, 180, 250))
        );
        assert_eq!(
            selector_status_icon(&SubagentStatus::Finalizing),
            ("◆", Color::Rgb(166, 227, 161))
        );
        assert_eq!(
            selector_status_icon(&SubagentStatus::Cancelling),
            ("◐", Color::Rgb(243, 139, 168))
        );
    }

    #[test]
    fn test_timeline_start_index_newest() {
        // 10 events, 5 visible, scroll=0 → start at 5 (show events[5..10], newest 5)
        assert_eq!(timeline_start_index(10, 5, 0), 5);
    }

    #[test]
    fn test_timeline_start_index_scrolled_to_older() {
        // scroll=3 (lines from bottom) → start at 2 (show events[2..7])
        assert_eq!(timeline_start_index(10, 5, 3), 2);
    }

    #[test]
    fn test_timeline_start_index_oldest() {
        // scroll=5 = max_start → start at 0 (oldest 5)
        assert_eq!(timeline_start_index(10, 5, 5), 0);
    }

    #[test]
    fn test_timeline_start_index_clamps_overscroll() {
        // scroll beyond max_start clamps to oldest (start=0)
        assert_eq!(timeline_start_index(10, 5, 100), 0);
    }

    #[test]
    fn test_timeline_start_index_fewer_events_than_viewport() {
        // len < available → start at 0 (show all)
        assert_eq!(timeline_start_index(3, 5, 0), 0);
    }

    #[test]
    fn test_timeline_start_index_empty() {
        assert_eq!(timeline_start_index(0, 5, 0), 0);
    }

    fn make_node(node_id: &str, events: Vec<SubagentEvent>) -> SubagentNode {
        SubagentNode {
            progress: SubagentProgress {
                node_id: node_id.to_string(),
                parent_id: None,
                label: format!("Node {}", node_id),
                status: SubagentStatus::Running,
                round: Some(2),
                max_rounds: Some(5),
                current_tool: Some("file_read".to_string()),
                current_params: Some("src/main.rs".to_string()),
                action_log: vec![],
                text_snapshot: None,
                started_at: 0,
                elapsed_ms: 1500,
                metadata: None,
                progress_delta: None,
                token_budget_k: Some(10),
                cumulative_tokens: 500,
                error_details: None,
                events,
                messages: vec![],
                consumed_message_ids: Vec::new(),
                text_delta: None,
                reasoning_delta: None,
                llm_phase: None,
                model_routing: None,
            },
            children: vec![],
        }
    }

    fn make_event(text: &str) -> SubagentEvent {
        SubagentEvent {
            event_type: SubagentEventType::Thought {
                text: text.to_string(),
            },
            elapsed_ms: 100,
        }
    }

    #[test]
    fn test_build_from_node() {
        let mut tree = SubagentTree::default();
        let events = vec![make_event("hello"), make_event("world")];
        tree.nodes
            .insert("n1".to_string(), make_node("n1", events.clone()));
        tree.root_id = Some("n1".to_string());

        let state = FocusViewState::build("n1", &tree).expect("should build from existing node");
        assert_eq!(state.node_id, "n1");
        assert_eq!(state.label, "Node n1");
        // messages come from SubagentProgress.messages, not from events
        assert!(state.messages.is_empty());
        assert_eq!(state.status, SubagentStatus::Running);
        assert_eq!(state.elapsed_ms, 1500);
        assert_eq!(state.cumulative_tokens, 500);
        assert_eq!(state.token_budget_k, Some(10));
        assert_eq!(state.round, Some(2));
        assert_eq!(state.max_rounds, Some(5));
        assert_eq!(state.current_tool.as_deref(), Some("file_read"));
        assert_eq!(state.current_params.as_deref(), Some("src/main.rs"));
        assert!(state.error_message.is_none());
        assert_eq!(state.scroll_offset, 0);
        assert!(state.auto_scroll);
        // n1 is the only real node (pos 0) → selector_index 1 (main is index 0)
        assert_eq!(state.selector_index, 1);
    }

    #[test]
    fn test_build_missing_node_returns_none() {
        let tree = SubagentTree::default();
        assert!(FocusViewState::build("nonexistent", &tree).is_none());
    }

    // ── Task 6.2: header 路由行（provider/model · tier · 来源 [跨厂商] [已回归]）──

    use crate::config::models::ModelTier;
    use crate::progress::{ErrorInfo, ErrorType, FallbackReason, ModelRoutingInfo, RouteSource};

    fn make_routing(
        provider: &str,
        model: &str,
        tier: Option<ModelTier>,
        route_source: RouteSource,
        fallback_reason: Option<FallbackReason>,
        cross_provider: bool,
        returned_to_session: bool,
    ) -> ModelRoutingInfo {
        ModelRoutingInfo {
            provider: provider.to_string(),
            model: model.to_string(),
            tier,
            route_source,
            fallback_reason,
            cross_provider,
            score: None,
            returned_to_session,
        }
    }

    #[test]
    fn test_build_carries_model_routing_from_progress() {
        let mut tree = SubagentTree::default();
        let mut node = make_node("r1", vec![]);
        node.progress.model_routing = Some(make_routing(
            "anthropic",
            "claude-sonnet-4",
            Some(ModelTier::Heavy),
            RouteSource::TypeDefault,
            None,
            false,
            false,
        ));
        tree.nodes.insert("r1".to_string(), node);
        tree.root_id = Some("r1".to_string());

        let state = FocusViewState::build("r1", &tree).expect("should build");
        let mr = state.model_routing.expect("routing must be carried");
        assert_eq!(mr.provider, "anthropic");
        assert_eq!(mr.model, "claude-sonnet-4");
        assert_eq!(mr.tier, Some(ModelTier::Heavy));
    }

    #[test]
    fn test_routing_line_provider_model_tier_source() {
        let line = routing_line(&make_routing(
            "openai",
            "gpt-5",
            Some(ModelTier::Medium),
            RouteSource::Explicit,
            None,
            false,
            false,
        ));
        assert!(
            line.contains("openai/gpt-5"),
            "provider/model must render: {line}"
        );
        assert!(line.contains("medium"), "tier must render: {line}");
        // 与 Web SubagentDetailPanel 译法一致：显式
        assert!(
            line.contains("显式"),
            "route source label must render: {line}"
        );
        assert!(
            !line.contains("显式指定"),
            "source label must match Web wording: {line}"
        );
    }

    #[test]
    fn test_routing_line_marks_cross_provider() {
        let line = routing_line(&make_routing(
            "glm",
            "glm-5.3-flash",
            Some(ModelTier::Light),
            RouteSource::TypeDefault,
            None,
            true,
            false,
        ));
        assert!(
            line.contains("[跨厂商]"),
            "cross-provider marker must render: {line}"
        );
    }

    #[test]
    fn test_routing_line_marks_returned_to_session() {
        let line = routing_line(&make_routing(
            "anthropic",
            "claude-sonnet-4",
            None,
            RouteSource::Fallback,
            Some(FallbackReason::CrossProviderReturn),
            false,
            true,
        ));
        assert!(
            line.contains("[已回归]"),
            "returned-to-session marker must render: {line}"
        );
        // 回退原因也应有可读展示。
        assert!(
            line.contains("回退"),
            "fallback reason must be surfaced: {line}"
        );
    }

    #[test]
    fn test_routing_line_fallback_reason_web_wording() {
        // 与 Web SubagentDetailPanel.fallbackReasonText 译法逐条对齐。
        let cases = [
            (FallbackReason::RoutingDisabled, "路由未启用"),
            (FallbackReason::NoTierModels, "档位无可用模型"),
            (FallbackReason::Borderline, "打分处于边界"),
            (FallbackReason::ClassifierFailed, "分类器失败"),
            (FallbackReason::CrossProviderReturn, "跨厂商不可用回归"),
        ];
        for (reason, expected) in cases {
            let line = routing_line(&make_routing(
                "p",
                "m",
                None,
                RouteSource::Fallback,
                Some(reason),
                false,
                false,
            ));
            assert!(
                line.contains(expected),
                "fallback reason wording must match Web: expected `{expected}` in `{line}`"
            );
        }
        // 带参数的 TierUnavailable 展开为「<tier> 档位不可用」。
        let line = routing_line(&make_routing(
            "p",
            "m",
            None,
            RouteSource::Fallback,
            Some(FallbackReason::TierUnavailable(ModelTier::Light)),
            false,
            false,
        ));
        assert!(
            line.contains("light 档位不可用"),
            "tier_unavailable wording must match Web: {line}"
        );
    }

    #[test]
    fn test_routing_line_tier_none_shows_dash() {
        let line = routing_line(&make_routing(
            "legacy",
            "gpt-4o",
            None,
            RouteSource::Fallback,
            Some(FallbackReason::RoutingDisabled),
            false,
            false,
        ));
        assert!(
            line.contains("legacy/gpt-4o"),
            "provider/model must render: {line}"
        );
        // tier 缺失时展示占位符 `-`（精确片段，避免命中 provider/model 中的连字符）。
        assert!(
            line.contains("· - ·"),
            "missing tier placeholder must render: {line}"
        );
        assert!(
            line.contains("回退"),
            "fallback source label must render: {line}"
        );
    }

    #[test]
    fn test_focus_view_header_error_visible_without_routing() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        // 无 model_routing + 长 label（wrap 2 行）+ error_message：
        // header 必须保持旧 Length(5) 让 Error 行可见，不得因空路由裁掉。
        let mut tree = SubagentTree::default();
        let mut node = make_node("noroute", vec![make_event("x")]);
        node.progress.label = "a".repeat(200); // 强制 wrap ≥2 行
        node.progress.model_routing = None;
        node.progress.status = SubagentStatus::Failed;
        node.progress.error_details = Some(ErrorInfo {
            error_type: ErrorType::Timeout,
            message: "timed out after 30s".to_string(),
            last_tool: None,
            last_params: None,
            round: 3,
            retryable: true,
            ..Default::default()
        });
        tree.nodes.insert("noroute".to_string(), node);
        tree.root_id = Some("noroute".to_string());

        let state = FocusViewState::build("noroute", &tree).unwrap();
        assert!(
            state.model_routing.is_none(),
            "fixture must have no routing"
        );
        assert!(state.error_message.is_some(), "fixture must have error");

        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let completed_at: HashMap<String, Instant> = HashMap::new();
        terminal
            .draw(|frame| {
                FocusView::render(
                    frame,
                    frame.area(),
                    &state,
                    &tree,
                    &completed_at,
                    Instant::now(),
                    0,
                    &[],
                    None,
                );
            })
            .unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains("Error:"),
            "header must render Error label when no routing: {rendered}"
        );
        assert!(
            rendered.contains("timed out after 30s"),
            "header must render error message when no routing: {rendered}"
        );
        assert!(
            !rendered.contains("Route:"),
            "no routing must not render Route line: {rendered}"
        );
    }

    #[test]
    fn test_focus_view_header_renders_routing_line() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut tree = SubagentTree::default();
        let mut node = make_node("hdr", vec![make_event("x")]);
        node.progress.label = "b".repeat(200); // 强制 wrap ≥2 行，配合路由行+错误行触发布局上限
        node.progress.model_routing = Some(make_routing(
            "anthropic",
            "claude-sonnet-4",
            Some(ModelTier::Heavy),
            RouteSource::TypeDefault,
            None,
            true,
            false,
        ));
        node.progress.error_details = Some(ErrorInfo {
            error_type: ErrorType::Unknown,
            message: "route fail detail".to_string(),
            last_tool: None,
            last_params: None,
            round: 1,
            retryable: false,
            ..Default::default()
        });
        tree.nodes.insert("hdr".to_string(), node);
        tree.root_id = Some("hdr".to_string());

        let state = FocusViewState::build("hdr", &tree).unwrap();
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let completed_at: HashMap<String, Instant> = HashMap::new();
        terminal
            .draw(|frame| {
                FocusView::render(
                    frame,
                    frame.area(),
                    &state,
                    &tree,
                    &completed_at,
                    Instant::now(),
                    0,
                    &[],
                    None,
                );
            })
            .unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains("anthropic/claude-sonnet-4"),
            "header must render provider/model: {rendered}"
        );
        assert!(
            rendered.contains("heavy"),
            "header must render tier: {rendered}"
        );
        assert!(
            rendered.contains("类型默认"),
            "header must render route source: {rendered}"
        );
        assert!(
            rendered.contains("[跨厂商]"),
            "header must render cross-provider marker: {rendered}"
        );
        assert!(
            rendered.contains("Error:"),
            "header with routing must still render Error label: {rendered}"
        );
        assert!(
            rendered.contains("route fail detail"),
            "header with routing must still render error message: {rendered}"
        );
    }

    // ── Task 6.3 宽度矩阵：80 / 100 / 120 列真实 TestBackend 渲染 ──
    // 代替真人肉眼观察：以真实 buffer 渲染结果验证 focus view 各宽度下
    // Route 行与 Error 行的可见性（Route 行不得挤掉 Error 行）。

    fn focus_matrix_fixture() -> (SubagentTree, FocusViewState) {
        let mut tree = SubagentTree::default();
        let mut node = make_node("wm", vec![make_event("x")]);
        node.progress.model_routing = Some(make_routing(
            "anthropic",
            "claude-sonnet-4",
            Some(ModelTier::Heavy),
            RouteSource::TypeDefault,
            None,
            false,
            false,
        ));
        node.progress.error_details = Some(ErrorInfo {
            error_type: ErrorType::Unknown,
            message: "matrix error detail".to_string(),
            last_tool: None,
            last_params: None,
            round: 1,
            retryable: false,
            ..Default::default()
        });
        tree.nodes.insert("wm".to_string(), node);
        tree.root_id = Some("wm".to_string());
        let state = FocusViewState::build("wm", &tree).unwrap();
        (tree, state)
    }

    fn render_focus_width(tree: &SubagentTree, state: &FocusViewState, width: u16) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let backend = TestBackend::new(width, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        let completed_at: HashMap<String, Instant> = HashMap::new();
        terminal
            .draw(|frame| {
                FocusView::render(
                    frame,
                    frame.area(),
                    state,
                    tree,
                    &completed_at,
                    Instant::now(),
                    0,
                    &[],
                    None,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn test_focus_view_width_matrix_route_never_crowds_out_error() {
        let (tree, state) = focus_matrix_fixture();
        for width in [80u16, 100, 120] {
            let rendered = render_focus_width(&tree, &state, width);
            assert!(
                rendered.contains("Route:"),
                "{width} 列必须渲染 Route 行: {rendered}"
            );
            assert!(
                rendered.contains("anthropic/claude-sonnet-4"),
                "{width} 列必须渲染 provider/model: {rendered}"
            );
            assert!(
                rendered.contains("Error:"),
                "{width} 列 Route 行不得挤掉 Error 行: {rendered}"
            );
            assert!(
                rendered.contains("matrix error detail"),
                "{width} 列必须渲染错误消息: {rendered}"
            );
        }
    }

    #[test]
    fn test_rebuild_preserves_ui_state() {
        let mut tree = SubagentTree::default();
        tree.nodes
            .insert("n1".to_string(), make_node("n1", vec![make_event("a")]));
        tree.root_id = Some("n1".to_string());

        let mut state = FocusViewState::build("n1", &tree).unwrap();
        // Simulate user interaction: scrolled and moved the selector cursor
        state.auto_scroll = false;
        state.scroll_offset = 3;
        state.selector_index = 1;

        // Update tree data
        tree.nodes.get_mut("n1").unwrap().progress.elapsed_ms = 3000;
        tree.nodes.get_mut("n1").unwrap().progress.cumulative_tokens = 999;

        state.rebuild(&tree);

        // Data refreshed
        assert_eq!(state.elapsed_ms, 3000);
        assert_eq!(state.cumulative_tokens, 999);
        // UI state preserved when auto_scroll is false
        assert_eq!(state.scroll_offset, 3);
        assert_eq!(state.selector_index, 1);
    }

    #[test]
    fn test_rebuild_auto_scroll_resets() {
        let mut tree = SubagentTree::default();
        tree.nodes
            .insert("n1".to_string(), make_node("n1", vec![make_event("a")]));
        tree.root_id = Some("n1".to_string());

        let mut state = FocusViewState::build("n1", &tree).unwrap();
        // auto_scroll is true by default; set a non-zero scroll_offset
        state.scroll_offset = 5;
        assert!(state.auto_scroll);

        state.rebuild(&tree);

        // scroll_offset reset to 0 because auto_scroll is true
        assert_eq!(state.scroll_offset, 0);
    }

    #[test]
    fn test_rebuild_missing_node_noop() {
        let mut tree = SubagentTree::default();
        tree.nodes
            .insert("n1".to_string(), make_node("n1", vec![make_event("a")]));
        tree.root_id = Some("n1".to_string());

        let mut state = FocusViewState::build("n1", &tree).unwrap();
        // Point to a node that doesn't exist
        state.node_id = "ghost".to_string();
        let original_elapsed = state.elapsed_ms;

        state.rebuild(&tree);

        // Nothing changed
        assert_eq!(state.elapsed_ms, original_elapsed);
    }

    #[test]
    fn test_build_with_error_details() {
        use crate::progress::{ErrorInfo, ErrorType};

        let mut tree = SubagentTree::default();
        let mut node = make_node("n1", vec![]);
        node.progress.status = SubagentStatus::Failed;
        node.progress.error_details = Some(ErrorInfo {
            error_type: ErrorType::Timeout,
            message: "timed out after 30s".to_string(),
            last_tool: None,
            last_params: None,
            round: 3,
            retryable: true,
            ..Default::default()
        });
        tree.nodes.insert("n1".to_string(), node);
        tree.root_id = Some("n1".to_string());

        let state = FocusViewState::build("n1", &tree).unwrap();
        assert_eq!(state.status, SubagentStatus::Failed);
        assert_eq!(state.error_message.as_deref(), Some("timed out after 30s"));
    }

    #[test]
    fn test_rebuild_preserves_collapsed_tool_ids() {
        let mut tree = SubagentTree::default();
        tree.nodes.insert("n1".to_string(), make_node("n1", vec![]));
        tree.root_id = Some("n1".to_string());

        let mut state = FocusViewState::build("n1", &tree).unwrap();
        state.collapsed_tool_ids.insert("tc-xyz".to_string());

        // Rebuild — collapse state preserved
        state.rebuild(&tree);
        assert!(state.collapsed_tool_ids.contains("tc-xyz"));
    }

    // ── toggle_fold_all / toggle_fold_latest tests ─────────────────
    use crate::api::{ToolCall, ToolCallFunction};

    fn make_messages_with_two_tool_calls() -> Vec<ChatMessage> {
        let tc1 = ToolCall {
            id: "1".to_string(),
            r#type: "function".to_string(),
            function: ToolCallFunction {
                name: "grep".to_string(),
                arguments: "{}".to_string(),
            },
        };
        let tc2 = ToolCall {
            id: "2".to_string(),
            r#type: "function".to_string(),
            function: ToolCallFunction {
                name: "ls".to_string(),
                arguments: "{}".to_string(),
            },
        };
        vec![
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![tc1, tc2]),
                tool_call_id: None,
            },
            ChatMessage::tool("1", "r1"),
            ChatMessage::tool("2", "r2"),
        ]
    }

    fn build_state_for_fold_tests() -> FocusViewState {
        let mut tree = SubagentTree::default();
        tree.nodes.insert("n1".to_string(), make_node("n1", vec![]));
        tree.root_id = Some("n1".to_string());
        let mut state = FocusViewState::build("n1", &tree).unwrap();
        state.messages = make_messages_with_two_tool_calls();
        state
    }

    #[test]
    fn test_toggle_fold_all_expands_then_collapses() {
        let mut state = build_state_for_fold_tests();

        // Empty set = all collapsed. toggle_fold_all expands all (Ctrl+E / 't').
        assert!(state.collapsed_tool_ids.is_empty());
        state.toggle_fold_all();
        assert_eq!(state.collapsed_tool_ids.len(), 2);
        assert!(state.collapsed_tool_ids.contains("1"));
        assert!(state.collapsed_tool_ids.contains("2"));

        // Non-empty = some expanded. toggle_fold_all collapses all.
        state.toggle_fold_all();
        assert!(state.collapsed_tool_ids.is_empty());
    }

    #[test]
    fn test_toggle_fold_latest_flips_only_last_tool_call() {
        let mut state = build_state_for_fold_tests();

        // toggle_fold_latest (Ctrl+O) flips only the last tool call ("2").
        assert!(state.collapsed_tool_ids.is_empty());
        state.toggle_fold_latest();
        assert_eq!(state.collapsed_tool_ids.len(), 1);
        assert!(state.collapsed_tool_ids.contains("2"));
        assert!(!state.collapsed_tool_ids.contains("1"));

        // Flipping again collapses "2" back; "1" never touched.
        state.toggle_fold_latest();
        assert!(state.collapsed_tool_ids.is_empty());
    }

    // ── chat_messages_to_ui_messages tests ──────────────────────────

    #[test]
    fn test_convert_user_message() {
        let messages = vec![ChatMessage::user("hello")];
        let result = chat_messages_to_ui_messages(&messages);
        assert_eq!(result.len(), 1);
        let ui = &result[0];
        assert!(matches!(ui.role, MessageRole::User));
        assert_eq!(ui.content, "hello");
        assert!(ui.tool_name.is_none());
        assert!(!ui.tool_collapsed);
        assert!(!ui.tool_running);
    }

    #[test]
    fn test_convert_assistant_text() {
        let messages = vec![ChatMessage::assistant("thinking")];
        let result = chat_messages_to_ui_messages(&messages);
        assert_eq!(result.len(), 1);
        let ui = &result[0];
        assert!(matches!(ui.role, MessageRole::Assistant));
        assert_eq!(ui.content, "thinking");
        assert!(ui.tool_name.is_none());
        assert!(!ui.tool_running);
    }

    #[test]
    fn test_convert_assistant_with_tool_calls_merged() {
        let tc = ToolCall {
            id: "1".to_string(),
            r#type: "function".to_string(),
            function: ToolCallFunction {
                name: "grep".to_string(),
                arguments: r#"{"pattern":"x"}"#.to_string(),
            },
        };
        let assistant_msg = ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![tc]),
            tool_call_id: None,
        };
        let tool_result_msg = ChatMessage::tool("1", "Found 3 matches");
        let messages = vec![assistant_msg, tool_result_msg];
        let result = chat_messages_to_ui_messages(&messages);
        assert_eq!(
            result.len(),
            1,
            "should produce exactly 1 merged Tool UIMessage"
        );
        let ui = &result[0];
        assert!(matches!(ui.role, MessageRole::Tool));
        assert_eq!(ui.tool_name.as_deref(), Some("grep"));
        assert_eq!(ui.content, "Found 3 matches");
        assert!(!ui.tool_running);
        assert!(ui.tool_collapsed);
        assert!(ui.tool_args.is_some());
        let args = ui.tool_args.as_ref().unwrap();
        assert_eq!(args["pattern"], "x");
    }

    #[test]
    fn test_convert_tool_call_without_result() {
        let tc = ToolCall {
            id: "1".to_string(),
            r#type: "function".to_string(),
            function: ToolCallFunction {
                name: "grep".to_string(),
                arguments: r#"{"pattern":"x"}"#.to_string(),
            },
        };
        let assistant_msg = ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![tc]),
            tool_call_id: None,
        };
        // No matching tool result message.
        let messages = vec![assistant_msg];
        let result = chat_messages_to_ui_messages(&messages);
        assert_eq!(result.len(), 1, "should produce 1 running Tool UIMessage");
        let ui = &result[0];
        assert!(matches!(ui.role, MessageRole::Tool));
        assert_eq!(ui.tool_name.as_deref(), Some("grep"));
        assert!(ui.tool_running);
        assert!(!ui.tool_collapsed);
        assert_eq!(ui.content, "");
        assert!(ui.diff_data.is_none());
        // tool_metadata should contain tool_call_id for fold tracking.
        let meta = ui.tool_metadata.as_ref().unwrap();
        assert_eq!(meta["tool_call_id"], "1");
    }

    #[test]
    fn test_convert_orphan_tool_result() {
        let tool_msg = ChatMessage::tool("orphan", "result content");
        let messages = vec![tool_msg];
        let result = chat_messages_to_ui_messages(&messages);
        assert_eq!(result.len(), 1);
        let ui = &result[0];
        assert!(matches!(ui.role, MessageRole::Tool));
        assert_eq!(ui.tool_name.as_deref(), Some("orphan"));
        assert_eq!(ui.content, "result content");
        assert!(ui.tool_collapsed);
        assert!(!ui.tool_running);
    }

    #[test]
    fn test_skip_system_message() {
        let messages = vec![ChatMessage::system("prompt")];
        let result = chat_messages_to_ui_messages(&messages);
        assert_eq!(result.len(), 0, "system messages should be skipped");
    }

    fn make_real_tree() -> SubagentTree {
        // root "a" has events (so it's NOT a grouping node) + children b, c
        let mut tree = SubagentTree::default();
        let mut node_a = make_node("a", vec![make_event("a-event")]);
        node_a.children = vec!["b".to_string(), "c".to_string()];
        tree.nodes.insert("a".to_string(), node_a);
        tree.nodes.insert("b".to_string(), make_node("b", vec![]));
        tree.nodes.insert("c".to_string(), make_node("c", vec![]));
        tree.root_id = Some("a".to_string());
        tree
    }

    #[test]
    fn test_build_selector_index_aligns_with_current_node() {
        let tree = make_real_tree();
        // real_node_list = [a, b, c]; opening "c" (pos 2) → selector_index 3
        let state_c = FocusViewState::build("c", &tree).unwrap();
        assert_eq!(state_c.selector_index, 3);
        // opening "a" (pos 0) → selector_index 1 (main is index 0)
        let state_a = FocusViewState::build("a", &tree).unwrap();
        assert_eq!(state_a.selector_index, 1);
    }

    #[test]
    fn test_visible_node_ids_filters_completed_after_delay() {
        use std::time::{Duration, Instant};
        let tree = make_real_tree();
        let now = Instant::now();
        let mut completed_at = HashMap::new();
        // b completed 20s ago — past the 10s removal delay
        completed_at.insert("b".to_string(), now - Duration::from_secs(20));
        // current node = a → b removed
        let visible = visible_node_ids(&tree, &completed_at, now, "a");
        assert!(visible.contains(&"a".to_string()));
        assert!(!visible.contains(&"b".to_string()));
        assert!(visible.contains(&"c".to_string()));
        // current node is exempt even if completed+past delay
        let visible_cur = visible_node_ids(&tree, &completed_at, now, "b");
        assert!(visible_cur.contains(&"b".to_string()));
    }

    #[test]
    fn test_build_selector_lines_no_overflow() {
        use std::time::Instant;
        // 10 real subagents, available height 4 → lines must not exceed 4
        let mut tree = SubagentTree::default();
        let mut root = make_node("root", vec![make_event("r")]);
        root.children = (0..10).map(|i| format!("s{}", i)).collect();
        tree.nodes.insert("root".to_string(), root);
        for i in 0..10 {
            tree.nodes
                .insert(format!("s{}", i), make_node(&format!("s{}", i), vec![]));
        }
        tree.root_id = Some("root".to_string());
        let state = FocusViewState::build("s0", &tree).unwrap();
        let inner = Rect::new(0, 0, 80, 4);
        let now = Instant::now();
        let completed_at = HashMap::new();
        let lines = build_selector_lines(&state, &tree, &completed_at, now, inner);
        assert!(
            lines.len() <= 4,
            "lines ({}) must not exceed available height (4)",
            lines.len()
        );
    }

    #[test]
    fn test_build_selector_lines_keeps_cursor_visible() {
        use std::time::Instant;
        // 10 real subagents, available height 4, cursor on the LAST one.
        // The sliding window must keep the cursor (▶) visible.
        let mut tree = SubagentTree::default();
        let mut root = make_node("root", vec![make_event("r")]);
        root.children = (0..10).map(|i| format!("s{}", i)).collect();
        tree.nodes.insert("root".to_string(), root);
        for i in 0..10 {
            tree.nodes
                .insert(format!("s{}", i), make_node(&format!("s{}", i), vec![]));
        }
        tree.root_id = Some("root".to_string());
        // real_node_list = [root, s0..s9]; opening "s9" (pos 10) → selector_index 11
        let mut state = FocusViewState::build("s9", &tree).unwrap();
        // Force cursor onto the last entry (main + 11 real = 12 entries, index 11)
        state.selector_index = 11;
        let inner = Rect::new(0, 0, 80, 4);
        let now = Instant::now();
        let completed_at = HashMap::new();
        let lines = build_selector_lines(&state, &tree, &completed_at, now, inner);
        // The cursor marker ▶ must appear in the rendered window (cursor visible)
        let cursor_visible = lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.as_ref().starts_with("▶"))
        });
        assert!(
            cursor_visible,
            "cursor (▶) must be visible when selector_index is at the end"
        );
    }

    // ── live text delta buffer (observe_progress / build_live_text_lines) ──

    fn make_progress(
        node_id: &str,
        status: SubagentStatus,
        delta: Option<&str>,
    ) -> SubagentProgress {
        SubagentProgress {
            node_id: node_id.to_string(),
            parent_id: None,
            label: format!("Node {}", node_id),
            status,
            round: None,
            max_rounds: None,
            current_tool: None,
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            started_at: 0,
            elapsed_ms: 0,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: vec![],
            messages: vec![],
            consumed_message_ids: Vec::new(),
            text_delta: delta.map(str::to_string),
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
        }
    }

    #[test]
    fn test_observe_progress_appends_nonterminal_delta() {
        let tree = make_real_tree();
        let mut state = FocusViewState::build("b", &tree).unwrap();
        assert!(state.live_deltas.is_empty());

        state.observe_progress(&make_progress("b", SubagentStatus::Running, Some("hello ")));
        state.observe_progress(&make_progress("b", SubagentStatus::Running, Some("world")));
        assert_eq!(
            state.live_deltas,
            vec!["hello ".to_string(), "world".to_string()]
        );
    }

    #[test]
    fn test_observe_progress_ignores_other_nodes_and_empty_deltas() {
        let tree = make_real_tree();
        let mut state = FocusViewState::build("b", &tree).unwrap();

        // Different node: ignored.
        state.observe_progress(&make_progress("c", SubagentStatus::Running, Some("other")));
        assert!(state.live_deltas.is_empty());
        // Empty delta: not pushed.
        state.observe_progress(&make_progress("b", SubagentStatus::Running, Some("")));
        assert!(state.live_deltas.is_empty());
        // Delta-less nonterminal update: buffer untouched (delta absence is
        // NOT a clear signal).
        state.observe_progress(&make_progress("b", SubagentStatus::Running, None));
        assert!(state.live_deltas.is_empty());
    }

    #[test]
    fn test_observe_progress_terminal_clears_buffer() {
        let tree = make_real_tree();
        let mut state = FocusViewState::build("b", &tree).unwrap();
        state.observe_progress(&make_progress("b", SubagentStatus::Running, Some("chunk1")));
        state.observe_progress(&make_progress("b", SubagentStatus::Running, Some("chunk2")));
        assert_eq!(state.live_deltas.len(), 2);

        // Terminal status clears the buffer — even though the terminal event
        // itself carries text_delta: None.
        for status in [
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
        ] {
            state.observe_progress(&make_progress("b", status.clone(), None));
            assert!(
                state.live_deltas.is_empty(),
                "{status:?} must clear the live buffer"
            );
        }
    }

    #[test]
    fn test_rebuild_clears_live_deltas_on_terminal_tree_status() {
        let mut tree = make_real_tree();
        let mut state = FocusViewState::build("b", &tree).unwrap();
        state.observe_progress(&make_progress("b", SubagentStatus::Running, Some("chunk")));
        assert!(!state.live_deltas.is_empty());

        // Tree node reaches terminal status; rebuild must close out the buffer.
        tree.nodes.get_mut("b").unwrap().progress.status = SubagentStatus::Completed;
        state.rebuild(&tree);
        assert!(state.live_deltas.is_empty());
    }

    #[test]
    fn test_build_seeds_live_delta_only_when_nonterminal() {
        let mut tree = make_real_tree();
        tree.nodes.get_mut("b").unwrap().progress.text_delta = Some("latest chunk".to_string());

        // Nonterminal: seeded with the latest chunk.
        let state = FocusViewState::build("b", &tree).unwrap();
        assert_eq!(state.live_deltas, vec!["latest chunk".to_string()]);

        // Terminal: empty buffer.
        tree.nodes.get_mut("b").unwrap().progress.status = SubagentStatus::Completed;
        let state = FocusViewState::build("b", &tree).unwrap();
        assert!(state.live_deltas.is_empty());
    }

    #[test]
    fn test_build_live_text_lines_conditions() {
        let deltas = vec!["abc".to_string()];
        // Terminal or empty buffer → no live lines.
        assert!(build_live_text_lines(&deltas, &SubagentStatus::Completed, 80, 6).is_empty());
        assert!(build_live_text_lines(&[], &SubagentStatus::Running, 80, 6).is_empty());
        // Nonterminal + buffered → wrapped live lines.
        let lines = build_live_text_lines(&deltas, &SubagentStatus::Running, 80, 6);
        assert_eq!(lines.len(), 1);
        let text: String = lines[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .concat();
        assert!(
            text.contains("abc"),
            "live line must contain the delta: {text}"
        );
    }

    #[test]
    fn test_build_live_text_lines_wraps_and_tails() {
        // 30 chars at width 10: usable wrap width is width-2 = 8 → 4 wrapped
        // lines of 8/8/8/6; only the trailing max_lines survive.
        let deltas = vec!["x".repeat(30)];
        let lines = build_live_text_lines(&deltas, &SubagentStatus::Running, 10, 3);
        assert_eq!(lines.len(), 3, "must cap to the trailing 3 lines");
        for line in &lines {
            // Rendered text is " " prefix + wrapped chunk (≤ wrap width 8).
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(text.chars().count() <= 9, "line must fit width: {text}");
        }
    }

    #[test]
    fn test_conversation_lines_show_live_above_empty_timeline() {
        let tree = make_real_tree();
        let mut state = FocusViewState::build("b", &tree).unwrap();
        state.observe_progress(&make_progress(
            "b",
            SubagentStatus::Running,
            Some("streaming now"),
        ));

        let inner = Rect::new(0, 0, 80, 20);
        let lines = build_conversation_lines(&state, inner, 0);
        let rendered: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("── live output ──"),
            "live header must render: {rendered}"
        );
        assert!(
            rendered.contains("streaming now"),
            "live delta text must render: {rendered}"
        );
    }

    #[test]
    fn test_conversation_lines_hide_live_after_terminal() {
        let mut tree = make_real_tree();
        // Terminal node with a snapshot: no live block even if a stale delta
        // were present.
        let mut node = make_node("b", vec![]);
        node.progress.status = SubagentStatus::Completed;
        node.progress.text_snapshot = Some("final result".to_string());
        tree.nodes.insert("b".to_string(), node);

        let state = FocusViewState::build("b", &tree).unwrap();
        assert!(state.live_deltas.is_empty());

        let inner = Rect::new(0, 0, 80, 20);
        let lines = build_conversation_lines(&state, inner, 0);
        let rendered: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !rendered.contains("live output"),
            "no live block on terminal status: {rendered}"
        );
    }

    // ── Render tests (queue row / transient notice / input box / help) ──

    use crate::tui::app::types::PendingChildMessage;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::{Duration, Instant};

    fn fixture_progress(node: &str, status: SubagentStatus) -> SubagentProgress {
        SubagentProgress {
            model_routing: None,
            node_id: node.into(),
            parent_id: None,
            label: "task: explore".into(),
            status,
            round: Some(1),
            max_rounds: Some(5),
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
            consumed_message_ids: vec![],
        }
    }

    fn render_focus_to_string(
        state: &FocusViewState,
        tree: &SubagentTree,
        queue: &[PendingChildMessage],
        input: Option<&mut crate::tui::components::input::InputBox>,
        now: Instant,
    ) -> String {
        render_focus_to_string_width(state, tree, queue, now, input, 120)
    }

    /// The full non-terminal help line is 106 display cells (CJK hints are
    /// double-width), so the help assertions need a ≥107-col terminal to
    /// see `d 删除队首` un-split; the default width above leaves margin.
    fn render_focus_to_string_width(
        state: &FocusViewState,
        tree: &SubagentTree,
        queue: &[PendingChildMessage],
        now: Instant,
        input: Option<&mut crate::tui::components::input::InputBox>,
        width: u16,
    ) -> String {
        render_focus_to_string_sized(state, tree, queue, now, input, width, 30)
    }

    fn render_focus_to_string_sized(
        state: &FocusViewState,
        tree: &SubagentTree,
        queue: &[PendingChildMessage],
        now: Instant,
        input: Option<&mut crate::tui::components::input::InputBox>,
        width: u16,
        height: u16,
    ) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                FocusView::render(
                    frame,
                    frame.area(),
                    state,
                    tree,
                    &HashMap::new(),
                    now,
                    0,
                    queue,
                    input,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn help_wraps_to_second_row_on_narrow_terminal_instead_of_clipping() {
        // 100 cols < 109-cell help line → the help block gets 2 rows and the
        // `d` hint survives (wrapped) rather than being clipped away.
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n1", SubagentStatus::Running));
        tree.root_id = Some("n1".into());
        let state = FocusViewState::build("n1", &tree).unwrap();
        let text = render_focus_to_string_width(&state, &tree, &[], Instant::now(), None, 100);
        assert!(text.contains("i 发送消息"), "{text}");
        assert!(
            text.contains("删除队首"),
            "d hint wraps, not clipped:\n{text}"
        );
    }

    #[test]
    fn queue_row_renders_count_and_oldest_text_and_hides_when_empty() {
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n1", SubagentStatus::Running));
        tree.root_id = Some("n1".into());
        let state = FocusViewState::build("n1", &tree).unwrap();
        let now = Instant::now();
        let queue = vec![PendingChildMessage {
            message_id: "m-1".into(),
            text: "check the tests".into(),
        }];

        let text = render_focus_to_string(&state, &tree, &queue, None, now);
        assert!(
            text.contains("1 queued"),
            "queue row shows the count:\n{text}"
        );
        assert!(text.contains("子代理下一轮读取"));
        assert!(text.contains("check the tests"));

        let without = render_focus_to_string(&state, &tree, &[], None, now);
        assert!(
            !without.contains("queued"),
            "no row when the queue is empty:\n{without}"
        );
    }

    #[test]
    fn help_mentions_i_and_d_only_for_non_terminal() {
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n1", SubagentStatus::Running));
        tree.root_id = Some("n1".into());
        let running = FocusViewState::build("n1", &tree).unwrap();
        let now = Instant::now();
        let help = render_focus_to_string(&running, &tree, &[], None, now);
        assert!(help.contains("i 发送消息"), "{help}");
        assert!(help.contains("d 删除队首"));

        let mut done_tree = SubagentTree::default();
        done_tree.upsert(fixture_progress("n2", SubagentStatus::Completed));
        done_tree.root_id = Some("n2".into());
        let done = FocusViewState::build("n2", &done_tree).unwrap();
        let done_help = render_focus_to_string(&done, &done_tree, &[], None, now);
        assert!(
            !done_help.contains("i 发送消息"),
            "terminal: no i hint:\n{done_help}"
        );
    }

    #[test]
    fn undelivered_notice_replaces_queue_row_and_expires() {
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n2", SubagentStatus::Completed));
        tree.root_id = Some("n2".into());
        let mut state = FocusViewState::build("n2", &tree).unwrap();
        let t0 = Instant::now();
        state.show_undelivered_notice(2, t0);
        let early = render_focus_to_string(&state, &tree, &[], None, t0 + Duration::from_secs(1));
        assert!(early.contains("子代理已结束，2 条消息未送达"), "{early}");
        let late = render_focus_to_string(&state, &tree, &[], None, t0 + Duration::from_secs(6));
        assert!(!late.contains("未送达"), "notice gone after 5s:\n{late}");
    }

    #[test]
    fn input_mode_renders_input_box() {
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n1", SubagentStatus::Running));
        tree.root_id = Some("n1".into());
        let state = FocusViewState::build("n1", &tree).unwrap();
        let mut input = crate::tui::components::input::InputBox::new();
        input.textarea.insert_str("draft text");
        let text = render_focus_to_string(&state, &tree, &[], Some(&mut input), Instant::now());
        assert!(text.contains("draft text"), "{text}");
    }

    #[test]
    fn too_short_terminal_shows_a_hint_instead_of_a_zero_height_input() {
        // Below 13 rows the solver would squeeze the input box to 0 rows
        // while the user is in input mode (invisible keystrokes). Refuse to
        // render the layout and say so.
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n1", SubagentStatus::Running));
        tree.root_id = Some("n1".into());
        let state = FocusViewState::build("n1", &tree).unwrap();
        let mut input = crate::tui::components::input::InputBox::new();
        input.textarea.insert_str("draft text");
        let text = render_focus_to_string_sized(
            &state,
            &tree,
            &[PendingChildMessage {
                message_id: "m-1".into(),
                text: "q".into(),
            }],
            Instant::now(),
            Some(&mut input),
            120,
            8,
        );
        assert!(text.contains("Terminal too small"), "{text}");
        assert!(
            !text.contains("draft text"),
            "no half-rendered layout: {text}"
        );
    }

    /// Collect the fg colour of every border glyph (`│`) drawn in the given
    /// column, so a test can tell an active (highlighted) frame from a dimmed
    /// one without depending on exact row positions.
    fn border_fg_colours_in_column(
        state: &FocusViewState,
        tree: &SubagentTree,
        input: Option<&mut crate::tui::components::input::InputBox>,
        col: u16,
    ) -> Vec<Color> {
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                FocusView::render(
                    frame,
                    frame.area(),
                    state,
                    tree,
                    &HashMap::new(),
                    Instant::now(),
                    0,
                    &[],
                    input,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .filter_map(|y| {
                let cell = &buffer[(col, y)];
                (cell.symbol() == "│").then_some(cell.fg)
            })
            .collect()
    }

    #[test]
    fn selector_border_dims_while_in_input_mode() {
        // Spec: in input mode the selector is no longer the interactive
        // area, so its frame must not keep the active highlight.
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("n1", SubagentStatus::Running));
        tree.root_id = Some("n1".into());
        let state = FocusViewState::build("n1", &tree).unwrap();
        let active = Color::Rgb(249, 226, 175);
        let inactive = Color::Rgb(80, 80, 100);

        let normal = border_fg_colours_in_column(&state, &tree, None, 0);
        assert!(
            normal.contains(&active),
            "outside input mode the selector frame is highlighted: {normal:?}"
        );

        let mut input = crate::tui::components::input::InputBox::new();
        let dimmed = border_fg_colours_in_column(&state, &tree, Some(&mut input), 0);
        // The INPUT box keeps the accent frame (it is the interactive area
        // now) — at most its 3 rows may be active; the selector's 8-row frame
        // must have switched to the inactive colour.
        let active_rows = dimmed.iter().filter(|c| **c == active).count();
        assert!(
            active_rows <= 3 && dimmed.iter().filter(|c| **c == inactive).count() >= 8,
            "in input mode the selector frame is dimmed (only the ≤3-row input box stays active): {dimmed:?}"
        );
    }

    #[test]
    fn queue_row_is_keyed_per_focused_subagent() {
        // Spec: the queue is keyed per subagent — switching the focused node
        // must show that node's own queue (or none).
        let mut tree = SubagentTree::default();
        tree.upsert(fixture_progress("a", SubagentStatus::Running));
        tree.upsert(fixture_progress("b", SubagentStatus::Running));
        tree.root_id = Some("a".into());
        let state_a = FocusViewState::build("a", &tree).unwrap();
        let state_b = FocusViewState::build("b", &tree).unwrap();
        let now = Instant::now();
        // The render API takes the queue for the *focused* node; `render.rs`
        // looks it up by `focus.node_id`. Model that lookup here.
        let queues: HashMap<&str, Vec<PendingChildMessage>> = HashMap::from([(
            "a",
            vec![
                PendingChildMessage {
                    message_id: "m-1".into(),
                    text: "first".into(),
                },
                PendingChildMessage {
                    message_id: "m-2".into(),
                    text: "second".into(),
                },
            ],
        )]);
        let qa = queues.get("a").cloned().unwrap_or_default();
        let qb = queues.get("b").cloned().unwrap_or_default();

        let text_a = render_focus_to_string(&state_a, &tree, &qa, None, now);
        assert!(
            text_a.contains("2 queued"),
            "a shows its own queue:\n{text_a}"
        );
        let text_b = render_focus_to_string(&state_b, &tree, &qb, None, now);
        assert!(
            !text_b.contains("queued"),
            "b has no queue, no row:\n{text_b}"
        );
    }
}
