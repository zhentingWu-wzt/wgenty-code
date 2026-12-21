//! Subagent 归属的 background 结果来源（daemon 注入的 seam）。
//!
//! subagent loop 每轮顶部通过 `InboxPort` 领取自己的结果，退出时取消自己的
//! 后台任务并丢弃未消费结果。daemon 注入基于 `DaemonState` agent 分区的实现；
//! headless CLI / 测试不注入（`None`），loop 退回仅 mailbox 的既有行为。

use crate::tools::execution::background::BackgroundResult;
use async_trait::async_trait;

/// 单个 subagent 的 background 结果读写与清理入口。
#[async_trait]
pub trait AgentBackgroundResults: Send + Sync {
    /// 认领并移除 `(session_id, agent_id)` 名下的待处理结果（最早优先）。
    async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult>;

    /// 终止 `agent_id` 名下仍在运行的 background 任务。
    async fn cancel_tasks(&self, agent_id: &str);

    /// 丢弃 `(session_id, agent_id)` 未消费的结果，并阻断其迟到结果。
    async fn discard(&self, session_id: &str, agent_id: &str);
}
