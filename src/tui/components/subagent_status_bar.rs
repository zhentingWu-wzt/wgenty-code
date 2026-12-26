//! SubagentStatusBar — compact status bar above the input area.
//!
//! Shows nonterminal subagents with status icons, labels, and
//! current tool/params. The selected item is highlighted for keyboard
//! navigation (↑↓ to select, Enter to open the focus view).

use crate::progress::SubagentStatus;
use crate::tui::components::subagent_tree::{SubagentNode, SubagentTree};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

/// Render the subagent status bar.
///
/// `selected_index` indexes the unified list ["main", ...active] where
/// index 0 is the "main" placeholder and 1..N are active subagents.
pub fn render(
    f: &mut Frame,
    area: Rect,
    tree: &SubagentTree,
    selected_index: usize,
    focused: bool,
) {
    let active_ids = active_node_ids(tree);
    let active: Vec<&SubagentNode> = active_ids
        .iter()
        .filter_map(|id| tree.nodes.get(id))
        .collect();

    if active.is_empty() {
        return;
    }

    let border_color = if focused {
        Color::Rgb(249, 226, 175)
    } else {
        Color::Rgb(80, 80, 100)
    };
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(border_color));

    let inner = block.inner(area);
    f.render_widget(block, area);

    // Unified list: ["main", ...active]. wrap_len = N+1 (main + subagents).
    let wrap_len = active.len() + 1;
    let sel = selected_index % wrap_len;

    let mut lines: Vec<Line> = Vec::with_capacity(wrap_len);

    // "main" entry at absolute index 0.
    {
        let is_selected = sel == 0;
        let selector = if is_selected { "▶ " } else { "  " };
        let selector_style = if is_selected {
            Style::default()
                .fg(Color::Rgb(249, 226, 175))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Rgb(108, 112, 134))
        };
        lines.push(Line::from(vec![
            Span::styled(selector, selector_style),
            // Spacer to align label with subagent rows (icon + space).
            Span::raw("  "),
            Span::styled(
                format!("{:<20} ", "main"),
                Style::default()
                    .fg(if is_selected {
                        Color::Rgb(249, 226, 175)
                    } else {
                        Color::Rgb(180, 180, 200)
                    })
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    // Subagent entries: absolute index = i + 1.
    for (i, node) in active.iter().enumerate() {
        let abs_index = i + 1;
        let (icon, icon_color) = status_icon(&node.progress.status);
        let tier_tag = node
            .progress
            .model_routing
            .as_ref()
            .and_then(|m| m.tier)
            .map(|t| match t {
                crate::config::models::ModelTier::Light => "[L]",
                crate::config::models::ModelTier::Medium => "[M]",
                crate::config::models::ModelTier::Heavy => "[H]",
            })
            .unwrap_or("");
        let label = if tier_tag.is_empty() {
            node.progress.label.clone()
        } else {
            format!("{} {}", tier_tag, node.progress.label)
        };
        let label = &label;

        // Wide bars (>= 100 cols) also show the routed provider/model;
        // cross-provider dispatches get a warning color.
        let provider_model = if inner.width >= 100 {
            node.progress.model_routing.as_ref().map(|m| {
                (
                    format!("{}/{}", m.provider, m.model),
                    if m.cross_provider {
                        Color::Rgb(250, 200, 120)
                    } else {
                        Color::Rgb(108, 112, 134)
                    },
                )
            })
        } else {
            None
        };

        // Elapsed time from the progress entry.
        let elapsed_secs = node.progress.elapsed_ms as f64 / 1000.0;
        let time_str = if elapsed_secs >= 60.0 {
            format!("{:.0}m", elapsed_secs / 60.0)
        } else {
            format!("{:.1}s", elapsed_secs)
        };

        // Detail: current tool if present, otherwise the fine-grained LLM
        // phase (connecting / streaming / thinking), otherwise round info.
        let detail = match (&node.progress.current_tool, &node.progress.current_params) {
            (Some(tool), Some(params)) => format!("{}(\"{}\")", tool, params),
            (Some(tool), None) => tool.clone(),
            _ => {
                // Prefer the LLM phase (matches the main agent's status bar);
                // fall back to round info when no phase is tracked.
                match node.progress.llm_phase.as_ref() {
                    Some(phase) if !node.progress.status.is_terminal() => phase.label(),
                    _ => node
                        .progress
                        .round
                        .map(|r| format!("R:{}", r))
                        .unwrap_or_default(),
                }
            }
        };

        // Live text summary: trailing ~80 chars of the latest streamed delta,
        // ellipsis-prefixed; updated in place as deltas arrive (nonterminal only —
        // terminal progress events carry `text_delta: None`). Appended after the
        // tool/round summary; the existing width truncation below keeps the row
        // within the bar.
        let detail = match node.progress.text_delta.as_deref() {
            Some(delta) if !delta.is_empty() => {
                format!("{} {}", detail, live_delta_summary(delta))
            }
            _ => detail,
        };

        let is_selected = sel == abs_index;
        let selector = if is_selected { "▶ " } else { "  " };
        let selector_style = if is_selected {
            Style::default()
                .fg(Color::Rgb(249, 226, 175))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Rgb(108, 112, 134))
        };

        // Dynamic label width: up to 40 chars, but at least 15.
        let label_width = (inner.width as usize).saturating_sub(20).clamp(15, 40);

        let mut spans = vec![
            Span::styled(selector, selector_style),
            Span::styled(format!("{} ", icon), Style::default().fg(icon_color)),
            Span::styled(
                format!("{} ", truncate_str(label, label_width)),
                Style::default()
                    .fg(if is_selected {
                        Color::Rgb(249, 226, 175)
                    } else {
                        Color::Rgb(180, 180, 200)
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:>6} ", time_str),
                Style::default().fg(Color::Rgb(108, 112, 134)),
            ),
        ];
        let pm_width = if let Some((pm, pm_color)) = &provider_model {
            spans.push(Span::styled(
                format!("{} ", pm),
                Style::default().fg(*pm_color),
            ));
            pm.chars().count() + 1
        } else {
            0
        };
        spans.push(Span::styled(
            truncate_str(
                &detail,
                (inner.width as usize).saturating_sub(label_width + 12 + pm_width),
            ),
            Style::default().fg(Color::Rgb(148, 148, 165)),
        ));
        lines.push(Line::from(spans));
    }

    let paragraph = Paragraph::new(lines).style(Style::default().bg(Color::Rgb(26, 26, 46)));
    f.render_widget(paragraph, inner);
}

fn status_icon(status: &SubagentStatus) -> (&'static str, Color) {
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

fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{}...", truncated)
    }
}

/// Number of trailing characters (by `char`, not bytes) kept from the latest
/// streamed delta in the status bar summary.
const LIVE_SUMMARY_TAIL_CHARS: usize = 80;

/// Build the live-text summary shown in the status bar: `…` followed by the
/// trailing [`LIVE_SUMMARY_TAIL_CHARS`] characters of the delta, counted by
/// `char` so multi-byte text (CJK, emoji) is not split mid-codepoint.
fn live_delta_summary(delta: &str) -> String {
    let tail: String = delta
        .chars()
        .rev()
        .take(LIVE_SUMMARY_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{}", tail)
}

/// Collect nonterminal REAL node IDs in the order they appear
/// in the tree. Grouping/wrapper nodes (e.g., a `delegate` 1:N wrapper stuck
/// in Running) are excluded so they don't inflate the active list. Used by
/// event handling for status bar navigation.
pub fn active_node_ids(tree: &SubagentTree) -> Vec<String> {
    let node_ids = tree.real_node_list();
    node_ids
        .into_iter()
        .filter(|id| {
            tree.nodes
                .get(id)
                .map(|node| !node.progress.status.is_terminal())
                .unwrap_or(false)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::SubagentProgress;
    use crate::tui::components::subagent_tree::SubagentNode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn test_lifecycle_status_icons() {
        assert_eq!(
            status_icon(&SubagentStatus::WaitingForChildren),
            ("◌", Color::Rgb(137, 180, 250))
        );
        assert_eq!(
            status_icon(&SubagentStatus::Finalizing),
            ("◆", Color::Rgb(166, 227, 161))
        );
        assert_eq!(
            status_icon(&SubagentStatus::Cancelling),
            ("◐", Color::Rgb(243, 139, 168))
        );
    }

    fn make_node(id: &str, status: SubagentStatus) -> SubagentNode {
        SubagentNode {
            progress: SubagentProgress {
                node_id: id.to_string(),
                parent_id: None,
                label: format!("Task {}", id),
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
                text_delta: None,
                reasoning_delta: None,
                llm_phase: None,
                model_routing: None,
            },
            children: vec![],
        }
    }

    #[test]
    fn test_active_node_ids_filters_active() {
        let mut tree = SubagentTree::default();
        // Build a proper tree: root → [a, b, c, d]
        tree.nodes.insert(
            "root".to_string(),
            make_node("root", SubagentStatus::Completed),
        );
        tree.nodes.get_mut("root").unwrap().children = vec![
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
        ];
        tree.nodes
            .insert("a".to_string(), make_node("a", SubagentStatus::Running));
        tree.nodes
            .insert("b".to_string(), make_node("b", SubagentStatus::Pending));
        tree.nodes
            .insert("c".to_string(), make_node("c", SubagentStatus::Completed));
        tree.nodes
            .insert("d".to_string(), make_node("d", SubagentStatus::Failed));
        tree.root_id = Some("root".to_string());

        let active = active_node_ids(&tree);
        // root is completed (filtered out), a + b are active, c + d are not
        assert_eq!(active, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn test_new_nonterminal_states_are_visible_and_navigable() {
        for status in [
            SubagentStatus::WaitingForChildren,
            SubagentStatus::Finalizing,
            SubagentStatus::Cancelling,
        ] {
            let mut tree = SubagentTree::default();
            tree.nodes
                .insert("active".to_string(), make_node("active", status.clone()));
            tree.root_id = Some("active".to_string());

            assert_eq!(active_node_ids(&tree), vec!["active".to_string()]);

            let backend = TestBackend::new(80, 4);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| render(frame, frame.area(), &tree, 1, true))
                .unwrap();
            let rendered = terminal.backend().to_string();

            assert!(
                rendered.contains("Task active"),
                "{status:?} must render in the status bar"
            );
        }
    }

    #[test]
    fn test_terminal_states_are_not_navigable_or_rendered() {
        for status in [
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
        ] {
            let mut tree = SubagentTree::default();
            tree.nodes.insert(
                "terminal".to_string(),
                make_node("terminal", status.clone()),
            );
            tree.root_id = Some("terminal".to_string());

            assert!(active_node_ids(&tree).is_empty());

            let backend = TestBackend::new(80, 4);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| render(frame, frame.area(), &tree, 0, false))
                .unwrap();
            let rendered = terminal.backend().to_string();

            assert!(!rendered.contains("Task terminal"));
        }
    }

    #[test]
    fn test_active_node_ids_empty() {
        let tree = SubagentTree::default();
        assert!(active_node_ids(&tree).is_empty());
    }

    #[test]
    fn test_truncate_str_short() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_str_long() {
        assert_eq!(truncate_str("hello world", 8), "hello...");
    }

    // ── live_delta_summary (trailing ~80 chars, ellipsis-prefixed) ──

    #[test]
    fn test_live_delta_summary_short_delta() {
        // Fewer than 80 chars: whole delta kept, ellipsis-prefixed.
        assert_eq!(live_delta_summary("hello world"), "…hello world");
    }

    #[test]
    fn test_live_delta_summary_truncates_to_tail() {
        let delta = "a".repeat(100);
        let summary = live_delta_summary(&delta);
        assert_eq!(summary.chars().count(), 81); // "…" + 80 chars
        assert!(summary.starts_with('…'));
        assert!(summary.chars().skip(1).all(|c| c == 'a'));
        // Tail, not head: with 84 chars total the trailing 80 drop the first
        // 4, leaving 76 'x's + "TAIL".
        let delta = format!("{}TAIL", "x".repeat(80));
        assert_eq!(
            live_delta_summary(&delta),
            format!("…{}TAIL", "x".repeat(76))
        );
    }

    #[test]
    fn test_live_delta_summary_counts_chars_not_bytes() {
        // CJK chars are 3 bytes each; 80 chars = 240 bytes. Truncation must
        // count chars so the result is exactly "…" + 80 CJK chars.
        let delta = "中".repeat(100);
        let summary = live_delta_summary(&delta);
        assert_eq!(summary.chars().count(), 81);
        assert_eq!(summary, format!("…{}", "中".repeat(80)));
    }

    #[test]
    fn test_live_delta_summary_empty_delta() {
        assert_eq!(live_delta_summary(""), "…");
    }

    #[test]
    fn test_status_bar_renders_live_delta_after_tool_summary() {
        let mut tree = SubagentTree::default();
        let mut node = make_node("live", SubagentStatus::Running);
        node.progress.current_tool = Some("file_read".to_string());
        node.progress.current_params = Some("src/main.rs".to_string());
        node.progress.text_delta = Some("streamed tail".to_string());
        tree.nodes.insert("live".to_string(), node);
        tree.root_id = Some("live".to_string());

        let backend = TestBackend::new(120, 4);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), &tree, 1, true))
            .unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains("file_read(\"src/main.rs\")"),
            "tool summary must still render: {rendered}"
        );
        assert!(
            rendered.contains("…streamed tail"),
            "live delta summary must be appended after the tool summary: {rendered}"
        );
    }

    // ── model routing tier tag + provider/model display ──

    use crate::config::models::ModelTier;
    use crate::progress::{ModelRoutingInfo, RouteSource};

    fn routing(
        provider: &str,
        model: &str,
        tier: Option<ModelTier>,
        cross: bool,
    ) -> ModelRoutingInfo {
        ModelRoutingInfo {
            provider: provider.to_string(),
            model: model.to_string(),
            tier,
            route_source: RouteSource::TypeDefault,
            fallback_reason: None,
            cross_provider: cross,
            score: None,
            returned_to_session: false,
        }
    }

    fn tree_with_routing(id: &str, model_routing: Option<ModelRoutingInfo>) -> SubagentTree {
        let mut tree = SubagentTree::default();
        let mut node = make_node(id, SubagentStatus::Running);
        node.progress.model_routing = model_routing;
        tree.nodes.insert(id.to_string(), node);
        tree.root_id = Some(id.to_string());
        tree
    }

    fn render_to_string(tree: &SubagentTree, width: u16) -> String {
        let backend = TestBackend::new(width, 4);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), tree, 1, true))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn test_tier_tag_rendered_for_each_tier() {
        for (tier, tag) in [
            (ModelTier::Light, "[L]"),
            (ModelTier::Medium, "[M]"),
            (ModelTier::Heavy, "[H]"),
        ] {
            let tree = tree_with_routing(
                "r",
                Some(routing("glm", "glm-5.3-flash", Some(tier), false)),
            );
            let rendered = render_to_string(&tree, 80);
            assert!(
                rendered.contains(tag),
                "tier tag {tag} must render inline: {rendered}"
            );
        }
    }

    #[test]
    fn test_provider_model_hidden_below_width_100() {
        let tree = tree_with_routing(
            "narrow",
            Some(routing(
                "glm",
                "glm-5.3-flash",
                Some(ModelTier::Light),
                false,
            )),
        );
        let rendered = render_to_string(&tree, 99);
        assert!(
            rendered.contains("[L]"),
            "tier tag always renders: {rendered}"
        );
        assert!(
            !rendered.contains("glm-5.3-flash"),
            "provider/model hidden when width < 100: {rendered}"
        );
    }

    #[test]
    fn test_provider_model_shown_at_width_100() {
        let tree = tree_with_routing(
            "wide",
            Some(routing(
                "glm",
                "glm-5.3-flash",
                Some(ModelTier::Light),
                false,
            )),
        );
        let rendered = render_to_string(&tree, 140);
        assert!(rendered.contains("[L]"), "tier tag renders: {rendered}");
        assert!(
            rendered.contains("glm/glm-5.3-flash"),
            "provider/model appended when width >= 100: {rendered}"
        );
    }

    #[test]
    fn test_no_routing_keeps_existing_display() {
        let tree = tree_with_routing("plain", None);
        let rendered = render_to_string(&tree, 140);
        assert!(
            rendered.contains("Task plain"),
            "label still renders without routing: {rendered}"
        );
        assert!(
            !rendered.contains("[L]") && !rendered.contains("[M]") && !rendered.contains("[H]"),
            "no tier tag without routing: {rendered}"
        );
    }

    #[test]
    fn test_cross_provider_uses_warning_color() {
        let tree = tree_with_routing(
            "xcross",
            Some(routing("k", "k-heavy", Some(ModelTier::Heavy), true)),
        );
        let backend = TestBackend::new(140, 4);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), &tree, 1, true))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();

        // Find the cell where the provider/model span starts and verify its
        // foreground is the cross-provider warning color.
        let warning = Color::Rgb(250, 200, 120);
        let needle = "k/k-heavy";
        let mut found = false;
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect();
            if let Some(col) = row.find(needle) {
                let x = col as u16;
                assert_eq!(
                    buffer[(x, y)].fg,
                    warning,
                    "cross-provider provider/model must use warning color at ({x},{y})"
                );
                found = true;
            }
        }
        assert!(found, "provider/model must render for cross-provider row");
    }

    #[test]
    fn test_same_provider_uses_normal_color() {
        let tree = tree_with_routing(
            "samep",
            Some(routing(
                "glm",
                "glm-5.3-flash",
                Some(ModelTier::Light),
                false,
            )),
        );
        let backend = TestBackend::new(140, 4);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), &tree, 1, true))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();

        let needle = "glm/glm-5.3-flash";
        let mut found = false;
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect();
            if let Some(col) = row.find(needle) {
                let x = col as u16;
                assert_eq!(
                    buffer[(x, y)].fg,
                    Color::Rgb(108, 112, 134),
                    "same-provider provider/model must use the normal muted color"
                );
                found = true;
            }
        }
        assert!(found, "provider/model must render at width >= 100");
    }

    #[test]
    fn test_status_bar_hides_live_delta_when_absent() {
        let mut tree = SubagentTree::default();
        let mut node = make_node("quiet", SubagentStatus::Running);
        node.progress.current_tool = Some("file_read".to_string());
        node.progress.current_params = None;
        node.progress.text_delta = None;
        tree.nodes.insert("quiet".to_string(), node);
        tree.root_id = Some("quiet".to_string());

        let backend = TestBackend::new(120, 4);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), &tree, 1, true))
            .unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains("file_read"),
            "tool summary must render: {rendered}"
        );
        assert!(
            !rendered.contains('…'),
            "no ellipsis summary when text_delta is absent: {rendered}"
        );
    }

    // ── Task 6.3 宽度矩阵：80 / 100 / 120 列真实 TestBackend 渲染 ──
    // 代替真人肉眼观察：以真实 buffer 渲染结果验证各宽度下的显示行为。

    fn matrix_tree(id: &str, model_routing: Option<ModelRoutingInfo>) -> SubagentTree {
        let mut tree = SubagentTree::default();
        let mut node = make_node(id, SubagentStatus::Running);
        node.progress.label = format!("矩阵任务 {id}");
        node.progress.current_tool = Some("run_shell_command".to_string());
        node.progress.current_params = Some("cargo test --lib".to_string());
        node.progress.elapsed_ms = 12_345;
        node.progress.model_routing = model_routing;
        tree.nodes.insert(id.to_string(), node);
        tree.root_id = Some(id.to_string());
        tree
    }

    #[test]
    fn test_width_80_hides_provider_model_keeps_label_and_tier_tag() {
        let tree = matrix_tree(
            "w80",
            Some(routing(
                "glm",
                "glm-5.3-flash",
                Some(ModelTier::Light),
                false,
            )),
        );
        let rendered = render_to_string(&tree, 80);
        assert!(rendered.contains("[L]"), "80 列短标必须渲染: {rendered}");
        assert!(
            rendered.contains("矩阵任务"),
            "80 列 label 必须渲染: {rendered}"
        );
        assert!(
            !rendered.contains("glm-5.3-flash"),
            "80 列必须隐藏 provider/model: {rendered}"
        );
    }

    #[test]
    fn test_width_100_shows_provider_model_with_label_and_tier_tag() {
        let tree = matrix_tree(
            "w100",
            Some(routing(
                "glm",
                "glm-5.3-flash",
                Some(ModelTier::Light),
                false,
            )),
        );
        let rendered = render_to_string(&tree, 100);
        assert!(rendered.contains("[L]"), "100 列短标必须渲染: {rendered}");
        assert!(
            rendered.contains("矩阵任务"),
            "100 列 label 必须渲染: {rendered}"
        );
        assert!(
            rendered.contains("glm/glm-5.3-flash"),
            "100 列必须显示完整 provider/model: {rendered}"
        );
    }

    #[test]
    fn test_width_120_shows_provider_model_with_label_and_tier_tag() {
        let tree = matrix_tree(
            "w120",
            Some(routing(
                "glm",
                "glm-5.3-flash",
                Some(ModelTier::Light),
                false,
            )),
        );
        let rendered = render_to_string(&tree, 120);
        assert!(rendered.contains("[L]"), "120 列短标必须渲染: {rendered}");
        assert!(
            rendered.contains("矩阵任务"),
            "120 列 label 必须渲染: {rendered}"
        );
        assert!(
            rendered.contains("glm/glm-5.3-flash"),
            "120 列必须显示完整 provider/model: {rendered}"
        );
    }

    #[test]
    fn test_long_provider_model_never_crowds_out_tier_tag() {
        // 超长 provider/model（宽终端下 label_width 封顶 40，不足以容纳完整 pm）：
        // pm 不截断，即使自身被截掉，档位短标也必须始终可见。
        let tree = matrix_tree(
            "longpm",
            Some(routing(
                "verylongprovidername",
                "super-long-model-identifier-v2",
                Some(ModelTier::Heavy),
                false,
            )),
        );
        for width in [100u16, 120] {
            let rendered = render_to_string(&tree, width);
            assert!(
                rendered.contains("[H]"),
                "{width} 列下超长 provider/model 不得挤掉档位短标: {rendered}"
            );
        }
    }
}
