//! 入站消息与 connector 上下文（数据结构在 Task 1.2，流水线在 Task 1.3）。

/// A normalized inbound chat message produced by a platform adapter.
#[derive(Debug, Clone)]
pub struct InboundMessage {
    pub platform: String,
    pub user_id: String,
    pub user_name: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub text: String,
    pub mentions_bot: bool,
    pub is_group: bool,
    pub message_id: Option<String>,
}

/// Address of an outbound message target (platform chat/thread/message triple).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRef {
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub message_id: Option<String>,
}
