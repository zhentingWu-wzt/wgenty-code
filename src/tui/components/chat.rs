use crate::tui::app::{MessageRole, UIMessage};
use crate::tui::components::diff;
use crate::tui::util::tool_description;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use textwrap::Options;

const USER_COLOR: Color = Color::Rgb(255, 140, 66);
const ASSISTANT_COLOR: Color = Color::Rgb(147, 112, 219);
const TEXT_COLOR: Color = Color::Rgb(220, 220, 230);
const DIM_COLOR: Color = Color::Rgb(150, 150, 165);
const TURN_SEP_COLOR: Color = Color::Rgb(110, 110, 125);
const SEP_COLOR: Color = Color::Rgb(85, 85, 100);
/// Status / informational system notices (plan-mode toggles, settings reload,
/// permission prompts, etc.).
const SYSTEM_COLOR: Color = Color::Rgb(220, 180, 90);
/// System messages that signal an error (those prefixed with `⚠`).
const ERROR_COLOR: Color = Color::Rgb(220, 90, 90);

/// Braille spinner animation frames (10 frames)
const SPINNER_CHARS: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Return animated ellipsis dots based on frame
fn running_suffix(frame: u8) -> &'static str {
    match (frame / 2) % 4 {
        0 => "running",
        1 => "running.",
        2 => "running..",
        _ => "running...",
    }
}

/// Render the chat message list with turn-based grouping.
/// Messages are grouped into turns: each user message starts a new turn,
/// followed by the assistant's streaming response and any tool calls.
/// A gray separator line is drawn between turns.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub fn render(
    f: &mut Frame,
    area: Rect,
    committed_messages: &[UIMessage],
    streaming_content: &str,
    streaming_active: bool,
    scroll_offset: u16,
    user_scrolled: bool,
    spinner_frame: u8,
    expanded_runs: &std::collections::HashSet<usize>,
) {
    let mut lines: Vec<Line> = Vec::new();

    let mut prev_role: Option<MessageRole> = None;
    // Derive run groups (consecutive read-only tool calls) before rendering;
    // see `tool_runs` for the grouping rules. `expanded_runs` holds the
    // message index of each group's FIRST member whose members are shown.
    let run_items = crate::tui::components::tool_runs::derive_tool_runs(committed_messages);
    let expanded: &std::collections::HashSet<usize> = expanded_runs;
    for item in &run_items {
        match item {
            crate::tui::components::tool_runs::ToolRunItem::Group {
                members,
                last_tool_name,
                last_args,
            } => {
                let first_idx = members[0];
                if first_idx > 0 {
                    if let Some(prev) = committed_messages.get(first_idx - 1) {
                        if prev.role == MessageRole::User {
                            add_turn_separator(&mut lines, area.width);
                        }
                    }
                }
                let desc = tool_description(
                    last_tool_name,
                    last_args.as_ref().unwrap_or(&serde_json::Value::Null),
                    false,
                );
                let indicator = if expanded.contains(&first_idx) {
                    format!(
                        "  \u{25b8} {} \u{d7}{} (expanded - Enter to collapse)",
                        desc,
                        members.len()
                    )
                } else {
                    format!(
                        "  \u{25b8} {} \u{d7}{} (collapsed - Enter to expand)",
                        desc,
                        members.len()
                    )
                };
                lines.push(Line::from(Span::styled(
                    indicator,
                    Style::default().fg(DIM_COLOR).add_modifier(Modifier::BOLD),
                )));
                // When expanded, render member lines individually (each keeps
                // its own collapsed card state - two-layer progressive).
                if expanded.contains(&first_idx) {
                    for &idx in members {
                        lines.extend(message_to_lines(
                            &committed_messages[idx],
                            area.width,
                            spinner_frame,
                            idx + 1 == committed_messages.len(),
                        ));
                    }
                }
                if let Some(&last_idx) = members.last() {
                    prev_role = Some(committed_messages[last_idx].role.clone());
                }
            }
            crate::tui::components::tool_runs::ToolRunItem::Single(idx) => {
                let msg = &committed_messages[*idx];
                if msg.role == MessageRole::User {
                    add_turn_separator(&mut lines, area.width);
                } else if matches!(prev_role, Some(MessageRole::Tool)) && msg.role == MessageRole::Assistant
                {
                    add_inline_separator(&mut lines, area.width);
                }
                let show_tool_expand_hint = *idx + 1 == committed_messages.len();
                lines.extend(message_to_lines(
                    msg,
                    area.width,
                    spinner_frame,
                    show_tool_expand_hint,
                ));
                if msg.role == MessageRole::User {
                    add_inline_separator(&mut lines, area.width);
                }
                prev_role = Some(msg.role.clone());
            }
        }
    }

    if let Some(last) = committed_messages.last() {
        if last.role != MessageRole::User {
            add_turn_separator(&mut lines, area.width);
        }
    }

    // Streaming assistant content: continues the current turn without a separator
    if streaming_active && !streaming_content.is_empty() {
        let wrap_w = area.width.saturating_sub(4) as usize;
        for line in streaming_content.lines() {
            push_wrapped(&mut lines, line, "  ", TEXT_COLOR, TEXT_COLOR, wrap_w + 2);
        }
    }

    let total_lines = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let viewport = area.height;

    // Auto-scroll: always show newest content (bottom).
    // Manual scroll: `scroll_offset` counts lines scrolled UP from bottom:
    //   0 = at bottom (newest), max = at top (oldest).
    // This convention ensures that transitioning from auto→manual never
    // jumps — at auto-scroll bottom, scroll_offset starts at 0, which
    // renders as bottom, not top.
    let max_scroll = total_lines.saturating_sub(viewport);
    let actual_scroll = if user_scrolled {
        max_scroll.saturating_sub(scroll_offset.min(max_scroll))
    } else {
        max_scroll
    };

    let para = Paragraph::new(Text::from(lines)).scroll((actual_scroll, 0));
    // Clear the entire chat area before rendering so the diff backend never
    // leaves stale glyphs behind. ratatui's double-buffered `Terminal::draw`
    // only repaints cells that differ from the previous frame, and `Paragraph`
    // does NOT pad line tails with spaces (`render_text` writes only the
    // graphemes that exist). When a shorter line is drawn over the position a
    // longer line held last frame - which happens every time auto-scroll
    // advances or a message is replaced - the trailing cells compare equal to
    // the stale previous buffer, so they are skipped and old characters linger
    // at the end of the new line. `Clear` resets the whole area to blank every
    // frame, forcing those cells back to a consistent empty state.
    f.render_widget(Clear, area);
    f.render_widget(para, area);
}

/// Draw a full-width separator line between turns.
fn add_turn_separator(lines: &mut Vec<Line<'static>>, width: u16) {
    let w = width.saturating_sub(2) as usize;
    if w > 0 {
        let bar = "\u{2500}".repeat(w);
        lines.push(Line::from(Span::styled(
            format!("  {}", bar),
            Style::default().fg(TURN_SEP_COLOR),
        )));
    }
}

/// Draw a subtle dotted separator between user input and assistant response within a turn.
fn add_inline_separator(lines: &mut Vec<Line<'static>>, width: u16) {
    let w = width.saturating_sub(2) as usize;
    if w == 0 {
        return;
    }
    let count = w / 3;
    if count > 0 {
        let bar = " \u{2500}".repeat(count);
        lines.push(Line::from(Span::styled(
            format!("  {}", bar),
            Style::default().fg(SEP_COLOR),
        )));
    }
}

pub fn message_to_lines(
    msg: &UIMessage,
    width: u16,
    spinner_frame: u8,
    show_tool_expand_hint: bool,
) -> Vec<Line<'static>> {
    let max_w = width.saturating_sub(4) as usize;

    match msg.role {
        MessageRole::User => {
            let mut lines = Vec::new();
            lines.push(Line::from(Span::styled(
                "\u{203a} You",
                Style::default().fg(USER_COLOR).add_modifier(Modifier::BOLD),
            )));
            for line in msg.content.lines() {
                push_wrapped(
                    &mut lines,
                    line,
                    "  ",
                    Color::White,
                    Color::White,
                    max_w + 2,
                );
            }
            lines.push(Line::raw(""));
            lines
        }
        MessageRole::Assistant => {
            let mut lines = Vec::new();
            if msg.content.is_empty() {
                lines.push(Line::from(Span::styled(
                    "   ",
                    Style::default().fg(ASSISTANT_COLOR),
                )));
            } else if msg.content_collapsed {
                render_collapsed(&mut lines, &msg.content, "  ", ASSISTANT_COLOR, max_w + 2);
            } else {
                for line in msg.content.lines() {
                    push_wrapped(&mut lines, line, "  ", TEXT_COLOR, TEXT_COLOR, max_w + 2);
                }
            }
            lines.push(Line::raw(""));
            lines
        }
        MessageRole::Tool => {
            if msg.content.is_empty() && !msg.tool_collapsed {
                // Empty expanded tool result — nothing to show
                Vec::new()
            } else if msg.tool_collapsed || msg.content.is_empty() {
                // ToolResult: codex-style tree display
                let name = msg.tool_name.as_deref().unwrap_or("Tool").to_string();
                // Natural-language sentence replaces the old `verb: detail`
                // pair; tool args may be absent for hand-built messages, so
                // fall back to an empty object in that case.
                let sentence = tool_description(
                    &name,
                    msg.tool_args.as_ref().unwrap_or(&serde_json::Value::Null),
                    msg.tool_running,
                );
                let mut lines: Vec<Line<'static>> = Vec::new();

                // Header: • {sentence} [mode] — or spinner {sentence} [mode] while running
                let is_running = msg.tool_running;
                let execution_mode = msg
                    .tool_metadata
                    .as_ref()
                    .and_then(|m| m.get("execution_mode"))
                    .and_then(|v| v.as_str());

                // Mode tag: [RLM], [BG], or nothing for simple
                let mode_tag = match execution_mode {
                    Some("rlm") => " [RLM]",
                    Some("background") | Some("bg") => " [BG]",
                    _ => "",
                };

                let (prefix, verb_style) = if is_running {
                    let spinner = SPINNER_CHARS[spinner_frame as usize % SPINNER_CHARS.len()];
                    (
                        format!("{} ", spinner),
                        Style::default()
                            .fg(Color::Rgb(200, 200, 100))
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    (
                        "\u{2022} ".to_string(),
                        Style::default().fg(TEXT_COLOR).add_modifier(Modifier::BOLD),
                    )
                };
                let sentence_with_mode = format!("{}{}", sentence, mode_tag);
                let suffix = if is_running {
                    format!(" {}", running_suffix(spinner_frame))
                } else {
                    String::new()
                };
                push_wrapped(
                    &mut lines,
                    &format!("{}{}", sentence_with_mode, suffix),
                    &prefix,
                    DIM_COLOR,
                    verb_style.fg.unwrap_or(TEXT_COLOR),
                    max_w + 2,
                );

                // Routing reason for task/delegate tools
                if !is_running {
                    if let Some(reason) = msg
                        .tool_metadata
                        .as_ref()
                        .and_then(|m| m.get("routing_reason"))
                        .and_then(|v| v.as_str())
                    {
                        push_wrapped(
                            &mut lines,
                            &format!("ⓘ {}", reason),
                            "   ",
                            Color::Rgb(80, 80, 100),
                            Color::Rgb(80, 80, 100),
                            max_w + 2,
                        );
                    }
                }

                // If diff data is available, render it inline after the header
                if let Some(ref diff) = msg.diff_data {
                    let diff_lines = diff::diff_to_lines(
                        &diff.file_path,
                        &diff.old_content,
                        &diff.new_content,
                        width,
                    );
                    lines.extend(diff_lines);
                    return lines;
                }

                // Body lines: indented
                let content_lines: Vec<&str> = msg.content.lines().collect();
                let total = content_lines.len();
                let show: Vec<&str> = if msg.tool_collapsed {
                    Vec::new()
                } else {
                    content_lines
                        .iter()
                        .take(MAX_TOOL_EXPANDED_LINES)
                        .copied()
                        .collect()
                };
                let wrap_width = width.saturating_sub(4) as usize;
                for line in &show {
                    if line.is_empty() {
                        lines.push(Line::from(Span::styled(
                            "  ",
                            Style::default().fg(DIM_COLOR),
                        )));
                    } else {
                        push_wrapped(&mut lines, line, "  ", DIM_COLOR, DIM_COLOR, wrap_width + 2);
                    }
                }
                if show_tool_expand_hint && total > show.len() {
                    push_wrapped(
                        &mut lines,
                        &format!(
                            "{} +{} lines (Ctrl+O to expand)",
                            '\u{2026}',
                            total - show.len()
                        ),
                        "  ",
                        DIM_COLOR,
                        DIM_COLOR,
                        max_w + 2,
                    );
                }
                lines.push(Line::raw(""));
                lines
            } else {
                // ToolResult — content already formatted by format_tool_result
                let mut lines = Vec::new();
                for line in msg.content.lines() {
                    push_wrapped(&mut lines, line, "", DIM_COLOR, DIM_COLOR, max_w + 2);
                }
                lines
            }
        }
        MessageRole::System => {
            // System messages carry user-facing notices: plan-mode toggles,
            // settings reloads, permission prompts, subagent retries, and
            // errors (prefixed with `⚠`). Without this branch they were
            // silently dropped, so e.g. an upstream connection error surfaced
            // as a bare "Stream error" phase with no explanation in the chat.
            let mut lines = Vec::new();
            let color = if msg.content.starts_with('\u{26A0}') {
                ERROR_COLOR
            } else {
                SYSTEM_COLOR
            };
            for line in msg.content.lines() {
                push_wrapped(&mut lines, line, "  ", color, color, max_w + 2);
            }
            lines.push(Line::raw(""));
            lines
        }
    }
}

/// Max lines to show in expanded tool result before truncating.
const MAX_TOOL_EXPANDED_LINES: usize = 100;

// Diff rendering is handled by `crate::tui::components::diff`.
// Use `diff::diff_to_lines()` for inline chat diff, or
// `diff::render()` for standalone diff views.

/// Render a collapsed paragraph: first 3 lines + "... (N lines total, collapsed)" indicator.
fn render_collapsed(
    lines_buf: &mut Vec<Line<'static>>,
    content: &str,
    prefix: &str,
    prefix_color: Color,
    max_w: usize,
) {
    let total_lines = content.lines().count();
    for line in content.lines().take(3) {
        push_wrapped(lines_buf, line, prefix, prefix_color, DIM_COLOR, max_w);
    }
    let indicator = format!("   ... ({} lines total, collapsed)", total_lines);
    lines_buf.push(Line::from(Span::styled(
        indicator,
        Style::default().fg(DIM_COLOR),
    )));
}

fn push_wrapped(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    prefix: &str,
    prefix_color: Color,
    text_color: Color,
    max_w: usize,
) {
    let prefix_len = prefix.chars().count();
    let content_w = max_w.saturating_sub(prefix_len).max(1);

    if text.is_empty() {
        lines.push(Line::from(Span::styled(
            prefix.to_string(),
            Style::default().fg(prefix_color),
        )));
        return;
    }

    let prefix_owned = prefix.to_string();
    let options = Options::new(content_w).break_words(true);

    for chunk in textwrap::wrap(text, &options) {
        lines.push(Line::from(vec![
            Span::styled(prefix_owned.clone(), Style::default().fg(prefix_color)),
            Span::styled(chunk.to_string(), Style::default().fg(text_color)),
        ]));
    }
}
