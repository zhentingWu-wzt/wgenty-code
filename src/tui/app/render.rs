//! Rendering methods for the TUI application.

use super::App;
use crate::mcp::codegraph::CodegraphInstallState;
use crate::tui::components;
use crate::tui::theme;
use crate::tui::traits::Component;
use crate::tui::util::centered_rect;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

impl App {
    pub(super) fn render(&mut self, f: &mut Frame) {
        let area = f.area();

        // Full-screen focus view takes over the entire terminal.
        // `focus` borrows `self.subagent_focus` immutably for the whole
        // block, so take the input box out first and put it back after —
        // rendering it needs a `&mut` that the shared borrow would forbid.
        let mut focus_input = self.focus_input.take();
        if let Some(ref focus) = self.subagent_focus {
            let queue = self
                .pending_child_messages
                .get(focus.node_id.as_str())
                .cloned()
                .unwrap_or_default();
            components::subagent_focus_view::FocusView::render(
                f,
                area,
                focus,
                &self.subagent_tree,
                &self.completed_at,
                std::time::Instant::now(),
                self.spinner_frame,
                &queue,
                focus_input.as_mut(),
            );
            self.focus_input = focus_input;
            return;
        }
        self.focus_input = focus_input;

        // Layout: chat | [panel] | status | [subagent_status_bar] | pending | input
        let has_question = self.question_state.visible;
        let has_permission = self.permission_state.visible;
        let has_plan = self.plan_panel_state.visible;
        let show_panel = has_question || has_permission || has_plan;
        let panel_height = if has_question {
            self.question_state.height_needed(area.width)
        } else if has_permission {
            self.permission_state.height_needed()
        } else if has_plan {
            self.plan_panel_state.height_needed(area.height)
        } else {
            0
        };
        let pending_height = self.pending_count().min(5).try_into().unwrap_or(5);
        let has_pending = pending_height > 0;
        // Status bar height must account for the Block's TOP border (1 row):
        // active_count lines of content + 1 border line. Without the +1 the
        // border consumes the only allocated row and 1 active subagent renders
        // 0 visible lines (the last item is always clipped). See spec
        // subagent-status-display: "minimum height needed to display all active
        // subagents (capped at 5 lines)".
        let active_count = self.subagent_tree.active_count();
        let has_status_bar = active_count > 0;
        let status_bar_height = status_bar_layout_height(active_count);
        // Input column width ≈ full area; mode label row sits under the box.
        let input_box_height = self.input_box.preferred_height(area.width);
        let input_section_height = input_box_height.saturating_add(1); // + mode label
        let session_title_height = u16::from(self.session_origin.is_some());
        let constraints: Vec<Constraint> = if show_panel {
            vec![
                Constraint::Length(session_title_height),
                Constraint::Min(3),
                Constraint::Length(panel_height),
                Constraint::Length(1),
                Constraint::Length(if has_status_bar { status_bar_height } else { 0 }),
                Constraint::Length(if has_pending { pending_height } else { 0 }),
                Constraint::Length(input_section_height),
            ]
        } else {
            vec![
                Constraint::Length(session_title_height),
                Constraint::Min(3),
                Constraint::Length(1),
                Constraint::Length(if has_status_bar { status_bar_height } else { 0 }),
                Constraint::Length(if has_pending { pending_height } else { 0 }),
                Constraint::Length(input_section_height),
            ]
        };
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area);
        let chat_idx = 1;
        let panel_idx = if show_panel { 2 } else { 1 };
        let status_idx = if show_panel { 3 } else { 2 };
        let status_bar_idx = if show_panel { 4 } else { 3 };
        let pending_idx = if show_panel { 5 } else { 4 };
        let input_idx = if show_panel { 6 } else { 5 };
        let main_area = layout[chat_idx];
        if let Some(origin) = &self.session_origin {
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        format!(" {}", self.session_name),
                        Style::default().add_modifier(ratatui::style::Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  {}", origin.label()),
                        Style::default().fg(theme::DIM),
                    ),
                ])),
                layout[0],
            );
        }
        // Determine if Inspector should be visible
        let inspector_shown =
            self.inspector.visible && self.subagent_focus.is_none() && f.area().width >= 80;

        let chat_area = if inspector_shown {
            // Split horizontally: chat 65% | inspector 35%
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(65), Constraint::Percentage(35)])
                .split(main_area);

            // Render Inspector
            self.inspector.render(f, chunks[1]);

            chunks[0]
        } else {
            main_area
        };
        // The welcome banner shows until the first message is committed to
        // the chat. Any message — including System messages produced by
        // slash commands like /help or /plan — should suppress the banner
        // so the user can see the output.
        let has_real_turn = !self.committed_messages.is_empty();
        if !has_real_turn && !self.streaming_active {
            let model_name = {
                let s = self.settings_lock.read().expect("lock poisoned: settings");
                crate::config::ApiConfig::default().get_model_id(&s.models.main.name)
            };
            components::welcome::render(f, chat_area, &model_name);
        } else {
            self.render_chat(f, chat_area);
        }
        // Inline question / permission panel
        if self.question_state.visible {
            components::question::render(f, layout[panel_idx], &self.question_state);
        } else if self.permission_state.visible {
            components::permission::render(f, layout[panel_idx], &self.permission_state);
        } else if self.plan_panel_state.visible {
            components::plan_panel::render(f, &self.plan_panel_state, layout[panel_idx]);
        }
        self.render_status(f, layout[status_idx]);
        if has_status_bar {
            components::subagent_status_bar::render(
                f,
                layout[status_bar_idx],
                &self.subagent_tree,
                self.subagent_status_bar_selected,
                self.subagent_status_bar_focused,
            );
        }
        if has_pending {
            self.render_pending_inputs(f, layout[pending_idx]);
        }
        self.render_input(f, layout[input_idx]);
        // Completion panel is an overlay above the input and must render after the input box.
        if let Some(ref completion) = self.completion_state {
            if completion.visible && !completion.matches.is_empty() {
                components::completion_panel::CompletionPanel::render(
                    f,
                    layout[input_idx],
                    completion,
                );
            }
        }
        // Session is still a popup overlay
        components::session::render(f, &self.session_state, centered_rect);
        // Memory browser overlay (hygiene L1)
        components::memory::render(f, &self.memory_state, centered_rect);
        // /undo pickers (turn selection, then scope selection). Each is an
        // independent centered popup; only one is ever open at a time.
        if let Some(ref picker) = self.turn_picker {
            let area = centered_rect(70, 60, f.area());
            components::turn_picker::render(f, picker, area);
        }
        if let Some(ref picker) = self.scope_picker {
            let area = centered_rect(40, 35, f.area());
            components::undo_scope_picker::render(f, picker, area);
        }
        // /model picker: centered popup listing switchable profiles.
        if let Some(ref picker) = self.model_picker {
            let area = centered_rect(60, 50, f.area());
            components::model_picker::render(f, picker, area);
        }
    }

    fn render_chat(&self, f: &mut Frame, area: Rect) {
        components::chat::render(
            f,
            area,
            &self.committed_messages,
            &self.streaming_content,
            self.streaming_active,
            self.scroll_offset,
            self.user_scrolled,
            self.spinner_frame,
            &self.tool_run_expanded,
        );
    }

    fn render_status(&self, f: &mut Frame, area: Rect) {
        let elapsed = self.turn_started_at.map(|t| t.elapsed().as_secs());
        let input_tokens = self.token_counter.turn_input_tokens();
        let output_tokens = self.token_counter.turn_output_tokens();
        let mode = self.mode.label();
        components::status::render(
            f,
            area,
            &self.phase,
            self.spinner_frame,
            elapsed,
            input_tokens,
            output_tokens,
            mode,
            self.session_usage.as_ref(),
            Some(&self.subagent_tree),
            self.sandbox_bypassed_session,
        );
    }

    fn render_input(&mut self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(area);
        self.render_mode_label(f, chunks[1]);
        self.input_box.render(f, chunks[0], Some(self.mode.color()));
    }

    /// Render the agent mode label at the top-left of the input area.
    fn render_mode_label(&self, f: &mut Frame, area: Rect) {
        let color = self.mode.color();
        let label = format!(" {} ", self.mode.label());

        let mode_span = Span::styled(label, Style::default().fg(color));

        let mut spans: Vec<Span<'_>> = vec![mode_span];

        // Shift+Tab mode switch hint (always visible, dim style)
        spans.push(Span::styled(
            " Shift+Tab 切换模式",
            Style::default().fg(theme::DIM),
        ));

        // Only show context bar + CodeGraph status when the terminal is wide enough
        if area.width >= 40 {
            let used = self.token_counter.last_prompt_tokens();
            let max = self
                .settings_lock
                .read()
                .expect("lock poisoned: settings")
                .models
                .context_window;
            spans.push(Span::raw(" "));
            spans.extend(components::context_bar::spans(used, max));
        }

        // CodeGraph MCP connection status indicator
        if area.width >= 60 {
            // Active model label (live from settings_lock so `/model` switches
            // are reflected on the next frame without a restart).
            let model_label = self
                .settings_lock
                .read()
                .expect("lock poisoned: settings")
                .main_model_label();
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                format!("⚙ {model_label}"),
                Style::default().fg(theme::DIM),
            ));
            spans.push(Span::raw(" "));
            spans.push(codegraph_status_span(&self.codegraph_status));
        }

        // Footer: left = mode/status, right = cwd when the terminal is wide enough.
        let cwd_display = compact_cwd_display();
        let left_min = 28u16;
        let min_cwd = 8u16;
        let show_cwd = !cwd_display.is_empty()
            && area.width >= left_min.saturating_add(min_cwd).saturating_add(2);

        if show_cwd {
            let gap = 2u16;
            let available = area.width.saturating_sub(left_min + gap);
            let cwd_chars = cwd_display.chars().count();
            #[allow(clippy::cast_possible_truncation)]
            let cwd_cols = cwd_chars.min(u16::MAX as usize) as u16;
            let right_width = cwd_cols.min(available).max(min_cwd.min(available));
            let left_width = area.width.saturating_sub(right_width + gap);
            let split = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(left_width),
                    Constraint::Length(gap),
                    Constraint::Length(right_width),
                ])
                .split(area);

            let left =
                Paragraph::new(Line::from(spans)).alignment(ratatui::layout::Alignment::Left);
            f.render_widget(left, split[0]);

            let cwd_text = truncate_path_left(&cwd_display, right_width as usize);
            let right = Paragraph::new(Line::from(Span::styled(
                cwd_text,
                Style::default().fg(theme::DIM),
            )))
            .alignment(ratatui::layout::Alignment::Right);
            f.render_widget(right, split[2]);
        } else {
            let line = Line::from(spans);
            let paragraph = Paragraph::new(line).alignment(ratatui::layout::Alignment::Left);
            f.render_widget(paragraph, area);
        }
    }

    /// Display queued user inputs waiting to be processed.
    fn render_pending_inputs(&self, f: &mut Frame, area: Rect) {
        let pending_count = self.pending_inputs.len();
        if pending_count == 0 {
            return;
        }
        let max_show = (area.height as usize).min(pending_count);
        if max_show == 0 {
            return;
        }
        let mut lines: Vec<String> = Vec::new();
        for (i, input) in self.pending_inputs.iter().enumerate().take(max_show) {
            let first_line = input.display_text.lines().next().unwrap_or("");
            let trunc = truncate_preview(first_line, 60, 57);
            lines.push(format!("  {}. {}", i + 1, trunc));
        }
        let more = if pending_count > max_show {
            format!(" ... and {} more", pending_count - max_show)
        } else {
            String::new()
        };
        let text = format!(
            "⏳ Queued ({}){}:\n{}",
            pending_count,
            more,
            lines.join("\n")
        );
        f.render_widget(
            Paragraph::new(Span::styled(text, Style::default().fg(theme::DIM))),
            area,
        );
    }
}

/// Layout height (terminal rows) for the subagent status bar.
///
/// The status bar renders N active subagents as N content lines inside a
/// `Block` with `Borders::TOP`, so the block's inner area is `height - 1`.
/// To display all N items the allocated height must be `N + 1` (items + the
/// top border). Visible items are capped at 5; returns 0 when nothing is
/// active so the bar is hidden entirely.
fn status_bar_layout_height(active_count: usize) -> u16 {
    if active_count == 0 {
        return 0;
    }
    // +1 border, +1 for "main" placeholder row, then capped subagent rows.
    (active_count.min(5) + 2) as u16
}

/// Truncate `text` for a one-line preview.
///
/// When the char count exceeds `max`, the text is cut to the first `keep`
/// chars and an ellipsis (`...`) is appended. The cut always lands on a UTF-8
/// char boundary: naive byte slicing (`&text[..keep]`) panics when the index
/// falls inside a multi-byte sequence (e.g. CJK characters).
fn truncate_preview(text: &str, max: usize, keep: usize) -> String {
    if text.chars().count() > max {
        let end = text
            .char_indices()
            .nth(keep)
            .map(|(i, _)| i)
            .unwrap_or(text.len());
        format!("{}...", &text[..end])
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_bar_height_zero_when_no_active() {
        assert_eq!(status_bar_layout_height(0), 0);
    }

    #[test]
    fn test_status_bar_height_one_active_fits_border_plus_main_plus_item() {
        // 1 active subagent: main + 1 item + 1 border = 3 rows
        assert_eq!(status_bar_layout_height(1), 3);
    }

    #[test]
    fn test_status_bar_height_three_active_shows_all() {
        // 3 active: main + 3 items + 1 border = 5 rows — all visible
        assert_eq!(status_bar_layout_height(3), 5);
    }

    #[test]
    fn test_status_bar_height_five_active_at_cap() {
        // 5 active: main + 5 items + 1 border = 7 rows — all visible at the cap
        assert_eq!(status_bar_layout_height(5), 7);
    }

    #[test]
    fn test_status_bar_height_six_active_clipped_to_cap() {
        // 6 active: main + 5 capped items + 1 border = 7 rows (6th clipped)
        assert_eq!(status_bar_layout_height(6), 7);
    }

    #[test]
    fn test_status_bar_height_many_active_still_capped() {
        assert_eq!(status_bar_layout_height(50), 7);
    }

    #[test]
    fn truncate_preview_keeps_short_text_intact() {
        assert_eq!(truncate_preview("hello", 60, 57), "hello");
    }

    #[test]
    fn truncate_preview_ascii_appends_ellipsis() {
        let long = "a".repeat(61);
        let out = truncate_preview(&long, 60, 57);
        assert_eq!(out, format!("{}...", "a".repeat(57)));
    }

    #[test]
    fn truncate_preview_multibyte_does_not_panic_on_char_boundary() {
        // Regression: the old byte-based `&text[..57]` panicked with
        // "end byte index 57 is not a char boundary; it is inside '不'".
        // Construct input whose char count exceeds 60 and whose byte index 57
        // lands inside a 3-byte CJK character: 2 ASCII bytes + CJK chars, the
        // 19th CJK char (0-indexed 18) occupies bytes 56..59.
        let mut input = String::from("ab");
        input.push_str(&"不".repeat(59)); // 2 + 59 = 61 chars > 60
        let out = truncate_preview(&input, 60, 57);
        // Cut on a char boundary -> keeps 57 chars, no panic.
        assert!(out.ends_with("..."));
        assert_eq!(out.trim_end_matches("...").chars().count(), 57);
    }
}

/// Current working directory, with `$HOME` collapsed to `~` when possible.
fn compact_cwd_display() -> String {
    let Ok(cwd) = std::env::current_dir() else {
        return String::new();
    };
    if let Some(home) = dirs::home_dir() {
        if let Ok(rest) = cwd.strip_prefix(&home) {
            let rest = rest.to_string_lossy().replace('\\', "/");
            if rest.is_empty() {
                return "~".to_string();
            }
            return format!("~/{rest}");
        }
    }
    cwd.to_string_lossy().replace('\\', "/")
}

/// Keep the path tail when truncating so the leaf directory remains visible.
fn truncate_path_left(path: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = path.chars().count();
    if char_count <= max_chars {
        return path.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let keep = max_chars - 1;
    let start = path
        .char_indices()
        .nth(char_count - keep)
        .map(|(i, _)| i)
        .unwrap_or(0);
    format!("…{}", &path[start..])
}

#[cfg(test)]
mod cwd_display_tests {
    use super::*;

    #[test]
    fn truncate_path_left_keeps_tail() {
        assert_eq!(
            truncate_path_left("~/workspace/project", 20),
            "~/workspace/project"
        );
        assert_eq!(truncate_path_left("~/workspace/project", 10), "…e/project");
        assert_eq!(truncate_path_left("abc", 1), "…");
        assert_eq!(truncate_path_left("abc", 0), "");
    }

    #[test]
    fn truncate_path_left_respects_char_boundaries() {
        let path = "~/项目/编码助手";
        let out = truncate_path_left(path, 6);
        assert!(out.starts_with('…'));
        assert_eq!(out.chars().count(), 6);
    }

    #[test]
    #[serial_test::serial]
    fn compact_cwd_display_is_non_empty() {
        // compact_cwd_display reads the process cwd, a global mutable state.
        // Run serially and pin the cwd to a known-good temp dir so other
        // tests that (transiently) point the cwd at a dropped TempDir cannot
        // make current_dir() fail here and yield an empty string.
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();

        let cwd = compact_cwd_display();
        assert!(!cwd.is_empty());
        // Should never contain Windows backslashes after normalization.
        assert!(!cwd.contains('\\'));

        std::env::set_current_dir(prev).unwrap();
    }
}

/// Build a styled span for the CodeGraph availability indicator.
fn codegraph_status_span(status: &CodegraphInstallState) -> Span<'static> {
    let (icon, color, label) = match status {
        CodegraphInstallState::Ready => ("●", theme::SUCCESS, "CG"),
        CodegraphInstallState::NotInstalled => ("⚠", theme::WARNING, "CG"),
        CodegraphInstallState::NotInitialized => ("⚠", theme::WARNING, "CG"),
        CodegraphInstallState::Dismissed => ("○", theme::DIM, "CG"),
    };
    Span::styled(
        format!("{} {}", icon, label),
        ratatui::style::Style::default().fg(color),
    )
}

#[cfg(test)]
mod codegraph_span_tests {
    use super::*;
    use crate::mcp::codegraph::CodegraphInstallState;

    #[test]
    fn span_ready_shows_filled_dot() {
        let s = codegraph_status_span(&CodegraphInstallState::Ready);
        assert!(s.content.contains("●"));
    }

    #[test]
    fn span_not_installed_shows_warning() {
        let s = codegraph_status_span(&CodegraphInstallState::NotInstalled);
        assert!(s.content.contains("⚠"));
    }

    #[test]
    fn span_not_initialized_shows_warning() {
        let s = codegraph_status_span(&CodegraphInstallState::NotInitialized);
        assert!(s.content.contains("⚠"));
    }

    #[test]
    fn span_dismissed_shows_dim_circle() {
        let s = codegraph_status_span(&CodegraphInstallState::Dismissed);
        assert!(s.content.contains("○"));
    }
}
