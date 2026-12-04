//! Tool run grouping — derive a render-item sequence from the chat message
//! list, collapsing consecutive read-only tool calls into one counted run.
//!
//! Pure derivation over `&[UIMessage]`: no mutation of messages, no
//! persistence impact. Grouping rules (see `tool-run-grouping` spec):
//! consecutive positions + tool name in `READ_ONLY_TOOLS` + not running +
//! run length ≥ [`TOOL_RUN_GROUP_MIN`] → one [`ToolRunItem::Group`];
//! a running message, a non-read-only tool, or any other role breaks the run.

use crate::tui::app::{MessageRole, UIMessage};

/// Minimum consecutive read-only tool calls required to form a group.
pub const TOOL_RUN_GROUP_MIN: usize = 3;

/// Tools eligible for run grouping (cross-name read-only set). Kept in sync
/// with the web side (`web/src/features/chat/toolDescribe.ts`
/// `READ_ONLY_TOOLS`) — comment-to-comment, no shared config by design.
const READ_ONLY_TOOLS: &[&str] = &[
    "grep",
    "glob",
    "search",
    "file_read",
    "ls",
    "list_files",
    "view",
    "web_search",
    "web_fetch",
    "subagent_trace",
    "memory_search",
    "think",
];

fn is_read_only_tool(name: &str) -> bool {
    READ_ONLY_TOOLS.iter().any(|t| t.eq_ignore_ascii_case(name))
}

/// A render item produced by [`derive_tool_runs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRunItem {
    /// Render this message individually.
    Single(usize),
    /// Collapse `members` (indices into the message slice) into one counted
    /// summary line; `last_args`/`last_tool_name` drive the summary text.
    Group {
        members: Vec<usize>,
        last_tool_name: String,
        last_args: Option<serde_json::Value>,
    },
}

fn groupable(msg: &UIMessage) -> bool {
    // `tool_collapsed == false` means the user globally expanded tool output;
    // such members leave their run so the global expand dissolves groups
    // (spec: "全局折叠切换 SHALL 对聚合组同样生效——全局展开时组解散为逐条").
    msg.role == MessageRole::Tool
        && !msg.tool_running
        && msg.tool_collapsed
        && msg
            .tool_name
            .as_deref()
            .map(is_read_only_tool)
            .unwrap_or(false)
}

/// Derive the render-item sequence: scan once, accumulate consecutive
/// groupable runs, emit a [`ToolRunItem::Group`] when a run reaches
/// [`TOOL_RUN_GROUP_MIN`], otherwise flush its members as [`ToolRunItem::Single`].
pub fn derive_tool_runs(messages: &[UIMessage]) -> Vec<ToolRunItem> {
    let mut items = Vec::new();
    let mut run: Vec<usize> = Vec::new();

    for (idx, msg) in messages.iter().enumerate() {
        if groupable(msg) {
            run.push(idx);
            continue;
        }
        // A break: flush the pending run (grouped or singles), then the break item.
        flush_run(&mut items, &mut run, messages);
        items.push(ToolRunItem::Single(idx));
    }
    flush_run(&mut items, &mut run, messages);
    items
}

fn flush_run(items: &mut Vec<ToolRunItem>, run: &mut Vec<usize>, messages: &[UIMessage]) {
    if run.len() >= TOOL_RUN_GROUP_MIN {
        let last_idx = *run.last().expect("non-empty run");
        items.push(ToolRunItem::Group {
            members: std::mem::take(run),
            last_tool_name: messages[last_idx]
                .tool_name
                .clone()
                .unwrap_or_else(|| "Tool".to_string()),
            last_args: messages[last_idx].tool_args.clone(),
        });
    } else {
        for idx in run.drain(..) {
            items.push(ToolRunItem::Single(idx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_msg(name: &str, running: bool) -> UIMessage {
        UIMessage {
            role: MessageRole::Tool,
            content: String::new(),
            tool_name: Some(name.to_string()),
            tool_args: Some(serde_json::json!({ "path": "x.rs" })),
            content_collapsed: false,
            tool_collapsed: true,
            tool_running: running,
            diff_data: None,
            tool_metadata: None,
        }
    }

    fn user_msg() -> UIMessage {
        UIMessage {
            role: MessageRole::User,
            content: "do things".to_string(),
            tool_name: None,
            tool_args: None,
            content_collapsed: false,
            tool_collapsed: false,
            tool_running: false,
            diff_data: None,
            tool_metadata: None,
        }
    }

    #[test]
    fn twelve_read_only_calls_collapse_into_one_group() {
        let msgs: Vec<UIMessage> = (0..12)
            .map(|i| {
                tool_msg(
                    if i % 2 == 0 { "grep" } else { "file_read" },
                    false,
                )
            })
            .collect();
        let items = derive_tool_runs(&msgs);
        assert_eq!(items.len(), 1, "cross-name read-only run must group");
        match &items[0] {
            ToolRunItem::Group { members, .. } => assert_eq!(members.len(), 12),
            other => panic!("expected Group, got {other:?}"),
        }
    }

    #[test]
    fn two_calls_stay_individual() {
        let msgs = vec![tool_msg("grep", false), tool_msg("file_read", false)];
        let items = derive_tool_runs(&msgs);
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| matches!(i, ToolRunItem::Single(_))));
    }

    #[test]
    fn running_tool_breaks_the_run() {
        let mut msgs: Vec<UIMessage> = (0..5).map(|_| tool_msg("grep", false)).collect();
        msgs.push(tool_msg("grep", true)); // running 6th
        let items = derive_tool_runs(&msgs);
        assert_eq!(items.len(), 2, "5-call group + 1 running single");
        assert!(matches!(&items[0], ToolRunItem::Group { members, .. } if members.len() == 5));
        assert!(matches!(&items[1], ToolRunItem::Single(5)));
    }

    #[test]
    fn non_read_only_tool_breaks_the_run() {
        let msgs = vec![
            tool_msg("grep", false),
            tool_msg("grep", false),
            tool_msg("execute_command", false),
            tool_msg("grep", false),
        ];
        let items = derive_tool_runs(&msgs);
        assert_eq!(items.len(), 4, "every segment below threshold stays single");
        assert!(items.iter().all(|i| matches!(i, ToolRunItem::Single(_))));
    }

    #[test]
    fn user_message_breaks_the_run() {
        let mut msgs: Vec<UIMessage> = (0..4).map(|_| tool_msg("grep", false)).collect();
        msgs.push(user_msg());
        msgs.push(tool_msg("grep", false));
        let items = derive_tool_runs(&msgs);
        assert_eq!(items.len(), 3, "group(4) + user single + single");
        assert!(matches!(&items[0], ToolRunItem::Group { members, .. } if members.len() == 4));
    }

    #[test]
    fn group_carries_last_call_args() {
        let mut msgs: Vec<UIMessage> = (0..3).map(|_| tool_msg("grep", false)).collect();
        msgs[2].tool_args = Some(serde_json::json!({ "path": "last.rs" }));
        let items = derive_tool_runs(&msgs);
        match &items[0] {
            ToolRunItem::Group { last_args, .. } => assert_eq!(
                last_args.as_ref().and_then(|v| v.get("path")).and_then(|v| v.as_str()),
                Some("last.rs")
            ),
            other => panic!("expected Group, got {other:?}"),
        }
    }
}
