//! 卡片泵：把 trace hub 上的 question / permission 生命周期事件转成 IM 卡片。
//!
//! 三条路径共用这里的卡片构建（[`question_card`] / [`permission_card`]）与
//! 已发卡索引（[`CardIndex`]）：
//!   - [`spawn_card_pump`]：长驻订阅 `trace_hub_subscribe()`，把
//!     `QuestionPending`/`PermissionPending` 发成卡片，把
//!     `QuestionResolved`/`PermissionResolved` 更新成"已处理"；
//!   - [`resurface_pending`]：长连接建立/重连后按 `needs_you_store` 的
//!     pending 条目补发尚未索引的卡片；
//!   - 平台卡片 sink（如飞书）渲染 `CardSpec`，并按索引做点击后的本地 patch。

use std::collections::HashMap;
use std::sync::Arc;

use crate::daemon::connectors::context::{
    CardActionValue, CardButton, CardSpec, ChannelRef, ConnectorContext,
};
use crate::daemon::interaction_bridge::QuestionPayload;
use crate::teams::permission_bridge::StructuredApproval;
use crate::teams::trace_sink::TraceEventKind;

/// 已发卡索引：request_id → (channel, platform_message_id, kind)。
#[derive(Clone, Default)]
pub struct CardIndex(Arc<tokio::sync::Mutex<HashMap<String, CardIndexEntry>>>);

impl CardIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn insert(&self, request_id: String, entry: CardIndexEntry) {
        self.0.lock().await.insert(request_id, entry);
    }

    pub async fn get(&self, request_id: &str) -> Option<CardIndexEntry> {
        self.0.lock().await.get(request_id).cloned()
    }

    pub async fn remove(&self, request_id: &str) -> Option<CardIndexEntry> {
        self.0.lock().await.remove(request_id)
    }

    pub async fn contains(&self, request_id: &str) -> bool {
        self.0.lock().await.contains_key(request_id)
    }
}

#[derive(Debug, Clone)]
pub struct CardIndexEntry {
    pub channel: ChannelRef,
    pub message_id: String,
    pub kind: String,
}

/// 卡片泵任务句柄；`abort` 结束订阅任务并释放它持有的索引。
///
/// **Drop 即 abort**（Task 2.2 复审 Important）：`ConnectorManager::reconcile`
/// 停 connector 靠 cancel token，`select!` 让 cancel 分支赢时会 drop
/// `ImConnector::run` 的 future —— 它末尾的 `pump.abort()` 执行不到。若句柄
/// 没有 Drop，旧泵会永久订阅进程级 `trace_hub`，disable→enable 之后两个泵
/// 同时发卡。`JoinHandle::abort` 幂等，显式 `abort()` 后再 drop 也安全。
pub struct CardPumpHandle {
    pub index: CardIndex,
    handle: tokio::task::JoinHandle<()>,
}

impl CardPumpHandle {
    pub fn abort(self) {
        self.handle.abort();
    }
}

impl Drop for CardPumpHandle {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// `body` 里展示的 `command` 上限（字符数，非字节，避免截断多字节字符）。
const COMMAND_BODY_MAX_CHARS: usize = 300;

/// 单轮 `ask_user_question` 的卡片。
///
/// 单选：每个 option 一个按钮，`value` 是 typed `CardActionValue`
/// （`kind = "question"`）。多选：不渲染按钮，交给平台按
/// `multi_select` 渲染表单（答案以 `", "` 连接）。
pub fn question_card(payload: &QuestionPayload) -> CardSpec {
    let mut body = payload.question.clone();
    for option in &payload.options {
        body.push_str(&format!("\n- {} — {}", option.label, option.description));
    }
    let (buttons, multi_select) = if payload.multi_select {
        (
            Vec::new(),
            Some(payload.options.iter().map(|o| o.label.clone()).collect()),
        )
    } else {
        let buttons = payload
            .options
            .iter()
            .map(|option| CardButton {
                label: option.label.clone(),
                value: action_value(
                    &payload.request_id,
                    "question",
                    serde_json::json!(option.label),
                ),
            })
            .collect();
        (buttons, None)
    };
    CardSpec {
        request_id: payload.request_id.clone(),
        kind: "question".to_string(),
        title: "需要你回答".to_string(),
        body,
        buttons,
        multi_select,
    }
}

/// 子代理 policy-Ask 的审批卡片（`Approve` / `Deny`）。
pub fn permission_card(approval: &StructuredApproval) -> CardSpec {
    let mut body = String::new();
    if !approval.human_summary.is_empty() {
        body.push_str(&approval.human_summary);
    }
    body.push_str(&format!("\n工具: {}", approval.tool));
    body.push_str(&format!("\n原因: {}", approval.policy_reason));
    if let Some(command) = approval.command.as_deref() {
        body.push_str(&format!(
            "\n命令: {}",
            crate::teams::needs_you_sink::truncate_chars(command, COMMAND_BODY_MAX_CHARS)
        ));
    }
    let buttons = vec![
        CardButton {
            label: "Approve".to_string(),
            value: action_value(&approval.request_id, "permission", serde_json::json!(true)),
        },
        CardButton {
            label: "Deny".to_string(),
            value: action_value(&approval.request_id, "permission", serde_json::json!(false)),
        },
    ];
    CardSpec {
        request_id: approval.request_id.clone(),
        kind: "permission".to_string(),
        title: "需要你审批".to_string(),
        body,
        buttons,
        multi_select: None,
    }
}

fn action_value(request_id: &str, kind: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::to_value(CardActionValue {
        request_id: request_id.to_string(),
        kind: kind.to_string(),
        value,
    })
    .unwrap_or(serde_json::Value::Null)
}

/// 启动卡片泵：订阅 `trace_hub`，把 question / permission 事件发成卡片，
/// resolve 事件把对应卡片更新为"已处理"。
///
/// 去重靠 [`CardIndex`]：`request_id` 已在索引里则不再发卡（并发的重连补发与
/// 实时事件只会有一次成功发卡）。未安装 `card_sink` 时 warn + 跳过该事件，
/// 绝不 panic。
pub fn spawn_card_pump(ctx: Arc<ConnectorContext>) -> CardPumpHandle {
    let index = CardIndex::new();
    let index_for_task = index.clone();
    // 订阅必须在返回前建立：调用方紧接着 publish 的事件不能掉进
    // "还没开始轮询 → 已经订阅" 的窗口里。
    let mut live = crate::teams::trace_sink::trace_hub_subscribe();
    let handle = tokio::spawn(async move {
        loop {
            let ev = match live.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(%skipped, "connector card pump lagged; continuing");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            match ev.kind {
                TraceEventKind::QuestionPending => {
                    let Some(q) = ev.question.as_ref() else {
                        continue;
                    };
                    if index_for_task.contains(&q.request_id).await {
                        continue;
                    }
                    let Some(sink) = ctx.card_sink() else {
                        tracing::warn!(
                            request_id = %q.request_id,
                            "connector card sink not installed; skipping question card"
                        );
                        continue;
                    };
                    let Some(ch) = channel_for_session(&ctx, &q.session_id).await else {
                        tracing::warn!(
                            session_id = %q.session_id,
                            request_id = %q.request_id,
                            "question pending for unmapped session; skipping card"
                        );
                        continue;
                    };
                    match sink.send_card(&ch, question_card(q)).await {
                        Ok(message_id) => {
                            index_for_task
                                .insert(
                                    q.request_id.clone(),
                                    CardIndexEntry {
                                        channel: ch,
                                        message_id,
                                        kind: "question".into(),
                                    },
                                )
                                .await
                        }
                        Err(e) => tracing::warn!(error = %e, "connector send_card failed"),
                    }
                }
                TraceEventKind::PermissionPending => {
                    let Some(a) = ev.permission.as_ref() else {
                        continue;
                    };
                    if index_for_task.contains(&a.request_id).await {
                        continue;
                    }
                    let Some(sink) = ctx.card_sink() else {
                        tracing::warn!(
                            request_id = %a.request_id,
                            "connector card sink not installed; skipping permission card"
                        );
                        continue;
                    };
                    let Some(session_id) = resolve_permission_session(&ctx, &a.from).await else {
                        tracing::warn!(
                            agent_id = %a.from,
                            request_id = %a.request_id,
                            "permission pending for unresolvable agent; skipping card"
                        );
                        continue;
                    };
                    let Some(ch) = channel_for_session(&ctx, &session_id).await else {
                        tracing::warn!(
                            %session_id,
                            "permission pending session has no chat mapping; skipping card"
                        );
                        continue;
                    };
                    match sink.send_card(&ch, permission_card(a)).await {
                        Ok(message_id) => {
                            index_for_task
                                .insert(
                                    a.request_id.clone(),
                                    CardIndexEntry {
                                        channel: ch,
                                        message_id,
                                        kind: "permission".into(),
                                    },
                                )
                                .await
                        }
                        Err(e) => tracing::warn!(error = %e, "connector send_card failed"),
                    }
                }
                TraceEventKind::QuestionResolved | TraceEventKind::PermissionResolved => {
                    let request_id = ev
                        .question
                        .as_ref()
                        .map(|q| q.request_id.clone())
                        .or_else(|| ev.permission.as_ref().map(|a| a.request_id.clone()));
                    let Some(request_id) = request_id else {
                        continue;
                    };
                    // 先摘索引再更新：重复的 resolve 事件（或补发）不会再更新一次。
                    let Some(entry) = index_for_task.remove(&request_id).await else {
                        continue;
                    };
                    let Some(sink) = ctx.card_sink() else {
                        tracing::warn!(
                            request_id = %request_id,
                            "connector card sink not installed; skipping card update"
                        );
                        continue;
                    };
                    if let Err(e) = sink.update_card(&entry.message_id, "已处理").await {
                        tracing::warn!(error = %e, "connector update_card failed");
                    }
                }
                _ => {}
            }
        }
    });
    CardPumpHandle { index, handle }
}

/// 长连接建立/重连后调用：按 `needs_you_store` 的 pending 条目补发尚未索引的
/// 卡片。
///
/// 只有 `Question` / `Permission` 两种 pending 是"等人决策"——`AutomationResult`
/// 与 `Unknown` 绝不发可回答卡片。已索引（`index.contains`）的条目跳过，因此
/// 反复调用（每次重连）不会重复发卡；没有 chat 映射的会话只记 info 并跳过。
///
/// 权限条目的 `session_id` 可能不是真 session：`permission_entry` 把
/// `NeedsYouEntry.session_id` 写成 `approval.from`（子代理是 agent_id），所以
/// 这里先按 `from` 做一次 [`resolve_permission_session`] 反查。
pub async fn resurface_pending(ctx: &Arc<ConnectorContext>, index: &CardIndex) {
    let Some(state) = ctx.state.upgrade() else {
        return;
    };
    let entries = state.needs_you_store.list(Some("pending"), None);
    if entries.is_empty() {
        return;
    }
    let Some(sink) = ctx.card_sink() else {
        tracing::warn!("connector card sink not installed; skipping pending card resurface");
        return;
    };
    for entry in entries {
        if index.contains(&entry.id).await {
            continue;
        }
        let (spec, session_id) = match entry.kind {
            crate::teams::needs_you_sink::NeedsYouKind::Question => {
                match serde_json::from_value::<QuestionPayload>(entry.payload.clone()) {
                    Ok(q) => (question_card(&q), entry.session_id.clone()),
                    Err(_) => continue,
                }
            }
            crate::teams::needs_you_sink::NeedsYouKind::Permission => {
                match serde_json::from_value::<StructuredApproval>(entry.payload.clone()) {
                    Ok(a) if !a.from.is_empty() => {
                        let session_id = resolve_permission_session(ctx, &a.from)
                            .await
                            .unwrap_or_else(|| entry.session_id.clone());
                        (permission_card(&a), session_id)
                    }
                    _ => continue,
                }
            }
            // automation_result / unknown 不是人类决策 → 绝不发可回答卡片
            _ => continue,
        };
        let Some(ch) = channel_for_session(ctx, &session_id).await else {
            tracing::info!(
                entry = %entry.id,
                session_id = %session_id,
                "pending needs-you entry has no chat mapping; skipping"
            );
            continue;
        };
        match sink.send_card(&ch, spec).await {
            Ok(message_id) => {
                index
                    .insert(
                        entry.id.clone(),
                        CardIndexEntry {
                            channel: ch,
                            message_id,
                            kind: "pending".into(),
                        },
                    )
                    .await
            }
            Err(e) => tracing::warn!(error = %e, "connector resurface send_card failed"),
        }
    }
}

/// `session_id` → 出站 channel（`thread_id` 与最近入站 `message_id` 都保留：
/// 卡片以「回复该消息」发出，才落在话题里）。
async fn channel_for_session(ctx: &ConnectorContext, session_id: &str) -> Option<ChannelRef> {
    ctx.sessions
        .by_session(session_id)
        .await
        .map(|e| ChannelRef {
            platform: e.platform,
            chat_id: e.chat_id,
            thread_id: e.thread_id,
            message_id: e.last_message_id,
        })
}

/// permission 事件里的 `from` 是子代理 agent_id（根代理自主提问时等于
/// session_id）：先按 session_id 直接反查，再扫 `subagent_progress`
/// （session_id → node_id → node_id == agent_id）。
///
/// 查不到返回 `None`——调用方只 warn 并跳过，绝不臆造 chat、绝不重试循环。
async fn resolve_permission_session(ctx: &Arc<ConnectorContext>, from: &str) -> Option<String> {
    if ctx.sessions.by_session(from).await.is_some() {
        return Some(from.to_string());
    }
    let state: Arc<crate::daemon::state::DaemonState> = ctx.state.upgrade()?;
    let progress = state.subagent_progress.read().await;
    for (session_id, nodes) in progress.iter() {
        if nodes.contains_key(from) || nodes.values().any(|p| p.node_id == from) {
            return Some(session_id.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::daemon::interaction_bridge::{QuestionOption, QuestionPayload};
    use crate::teams::permission_bridge::StructuredApproval;

    use super::*;

    fn qp(multi: bool) -> QuestionPayload {
        QuestionPayload {
            request_id: "req-1".into(),
            session_id: "sess-1".into(),
            question: "选一个".into(),
            options: vec![
                QuestionOption {
                    label: "A".into(),
                    description: "a".into(),
                    preview: None,
                },
                QuestionOption {
                    label: "B".into(),
                    description: "b".into(),
                    preview: None,
                },
            ],
            multi_select: multi,
        }
    }

    #[test]
    fn single_select_question_card_has_one_button_per_option() {
        let card = question_card(&qp(false));
        assert_eq!(card.request_id, "req-1");
        assert_eq!(card.kind, "question");
        assert_eq!(card.title, "需要你回答");
        assert!(card.body.contains("选一个"));
        assert!(card.body.contains("- A — a"));
        assert!(card.body.contains("- B — b"));
        assert_eq!(card.buttons.len(), 2);
        assert_eq!(card.buttons[0].label, "A");
        assert_eq!(card.buttons[0].value["request_id"], "req-1");
        assert_eq!(card.buttons[0].value["kind"], "question");
        assert_eq!(card.buttons[0].value["value"], "A");
        assert_eq!(card.buttons[1].label, "B");
        assert_eq!(card.buttons[1].value["value"], "B");
        assert!(card.multi_select.is_none());
    }

    #[test]
    fn multi_select_question_card_lists_options_for_form() {
        let card = question_card(&qp(true));
        assert_eq!(card.kind, "question");
        assert!(card.buttons.is_empty());
        assert_eq!(
            card.multi_select.as_deref(),
            Some(["A".to_string(), "B".to_string()].as_slice())
        );
    }

    #[test]
    fn permission_card_truncates_a_long_command_to_300_chars() {
        let mut approval = StructuredApproval::policy_ask(
            "req-3",
            "agent-7",
            "run_shell_command",
            "not in rules",
            "command:big",
        );
        approval.command = Some("x".repeat(500));
        let card = permission_card(&approval);
        let command_line = card
            .body
            .lines()
            .find(|l| l.starts_with("命令: "))
            .expect("command line");
        assert_eq!(command_line.chars().count(), "命令: ".chars().count() + 300);
        assert!(!card.body.contains(&"x".repeat(301)));
    }

    #[tokio::test]
    async fn card_index_insert_get_overwrite_and_remove() {
        let index = CardIndex::new();
        let entry = |message_id: &str, kind: &str| CardIndexEntry {
            channel: ChannelRef {
                platform: "feishu".into(),
                chat_id: "oc_1".into(),
                thread_id: None,
                message_id: None,
            },
            message_id: message_id.into(),
            kind: kind.into(),
        };

        assert!(index.get("req-x").await.is_none());
        assert!(!index.contains("req-x").await);

        index
            .insert("req-x".into(), entry("om_1", "question"))
            .await;
        assert_eq!(index.get("req-x").await.expect("entry").message_id, "om_1");

        // insert 覆盖写：同一 request_id 只保留最后一条。
        index.insert("req-x".into(), entry("om_2", "pending")).await;
        let got = index.get("req-x").await.expect("overwritten entry");
        assert_eq!(got.message_id, "om_2");
        assert_eq!(got.kind, "pending");

        let removed = index.remove("req-x").await.expect("removed entry");
        assert_eq!(removed.message_id, "om_2");
        assert!(index.remove("req-x").await.is_none());
        assert!(!index.contains("req-x").await);
    }

    #[test]
    fn permission_card_has_approve_and_deny_with_boolean_values() {
        let approval = StructuredApproval::policy_ask(
            "req-2",
            "agent-7",
            "run_shell_command",
            "not in rules",
            "command:cargo test",
        );
        let card = permission_card(&approval);
        assert_eq!(card.request_id, "req-2");
        assert_eq!(card.kind, "permission");
        assert_eq!(card.title, "需要你审批");
        assert_eq!(card.buttons.len(), 2);
        assert_eq!(card.buttons[0].label, "Approve");
        assert_eq!(card.buttons[0].value["request_id"], "req-2");
        assert_eq!(card.buttons[0].value["kind"], "permission");
        assert_eq!(card.buttons[0].value["value"], serde_json::json!(true));
        assert_eq!(card.buttons[1].label, "Deny");
        assert_eq!(card.buttons[1].value["value"], serde_json::json!(false));
        assert!(card.body.contains("run_shell_command"));
        assert!(card.body.contains("not in rules"));
        assert!(card.body.contains(&approval.human_summary));
        assert!(card.multi_select.is_none());
    }
    // ── harness: 真实 tempdir DaemonState + 可编程 CardSink ──────────────────

    use crate::daemon::connectors::context::CardSink;
    use crate::daemon::connectors::session_map::SessionMapEntry;
    use crate::daemon::state::DaemonState;
    use crate::teams::trace_sink::{trace_hub, TraceEvent};

    /// 记录 `send_card` / `update_card` 调用的测试替身。
    #[derive(Default)]
    struct RecordingCards {
        sent: std::sync::Mutex<Vec<(ChannelRef, CardSpec)>>,
        updated: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl CardSink for RecordingCards {
        async fn send_card(&self, channel: &ChannelRef, card: CardSpec) -> anyhow::Result<String> {
            self.sent
                .lock()
                .expect("sent lock")
                .push((channel.clone(), card));
            Ok("om_card_1".into())
        }

        async fn update_card(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
            self.updated
                .lock()
                .expect("updated lock")
                .push((message_id.to_string(), text.to_string()));
            Ok(())
        }
    }

    impl RecordingCards {
        fn sent_ids(&self) -> Vec<String> {
            self.sent
                .lock()
                .expect("sent lock")
                .iter()
                .map(|(_, card)| card.request_id.clone())
                .collect()
        }

        fn cards_for(&self, request_id: &str) -> Vec<(ChannelRef, CardSpec)> {
            self.sent
                .lock()
                .expect("sent lock")
                .iter()
                .filter(|(_, card)| card.request_id == request_id)
                .cloned()
                .collect()
        }

        fn updated_texts(&self) -> Vec<(String, String)> {
            self.updated.lock().expect("updated lock").clone()
        }
    }

    struct Harness {
        state: Arc<DaemonState>,
        ctx: Arc<ConnectorContext>,
        cards: Arc<RecordingCards>,
        _temp: tempfile::TempDir,
    }

    async fn harness() -> Harness {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let config_dir = temp.path().join(".wgenty-code");
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: config_dir.clone(),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);
        let cards = Arc::new(RecordingCards::default());
        let card_slot: std::sync::OnceLock<Arc<dyn CardSink>> = std::sync::OnceLock::new();
        let _ = card_slot.set(cards.clone());
        let ctx = Arc::new(ConnectorContext {
            platform: "feishu".into(),
            state: Arc::downgrade(&state),
            identity: Arc::new(crate::daemon::connectors::identity::IdentityMap::new(
                vec!["ou_alice".into()],
                vec![],
                Default::default(),
                vec![],
            )),
            sessions: Arc::new(crate::daemon::connectors::session_map::SessionMap::new(
                config_dir.join("connectors").join("sessions.json"),
            )),
            audit: Arc::new(crate::daemon::connectors::audit::ConnectorAudit::new(
                &config_dir,
                "feishu",
            )),
            card_sink: Arc::new(card_slot),
            reply_sink: Arc::new(std::sync::OnceLock::new()),
            permission_mode: None,
            runtime: Arc::new(crate::daemon::connectors::ConnectorRuntimeState::default()),
        });
        Harness {
            state,
            ctx,
            cards,
            _temp: temp,
        }
    }

    async fn map_session(ctx: &Arc<ConnectorContext>, session_id: &str, chat_id: &str) {
        let now = chrono::Utc::now();
        ctx.sessions
            .insert(SessionMapEntry {
                session_id: session_id.into(),
                platform: "feishu".into(),
                chat_id: chat_id.into(),
                thread_id: None,
                created_at: now,
                last_used_at: now,
                last_message_id: None,
                requested_by: None,
            })
            .await
            .expect("insert session mapping");
    }

    fn subagent_progress(agent_id: &str) -> crate::progress::SubagentProgress {
        serde_json::from_value(serde_json::json!({
            "node_id": agent_id,
            "parent_id": null,
            "label": "explore",
            "status": "Running",
            "round": null,
            "max_rounds": null,
            "current_tool": null,
            "current_params": null,
            "action_log": [],
            "text_snapshot": null,
            "started_at": 0,
            "elapsed_ms": 0,
            "metadata": null,
            "progress_delta": null,
            "token_budget_k": null,
            "cumulative_tokens": 0,
            "error_details": null,
            "events": [],
            "messages": []
        }))
        .expect("subagent progress fixture")
    }

    /// `trace_hub` 是进程级静态、且 pump 的订阅要等任务被调度后才建立，
    /// 所以事件重发直到被观察到为止（pump 侧以 `request_id` 去重）。
    async fn publish_until(ev: TraceEvent, mut observed: impl FnMut() -> bool) {
        for _ in 0..300 {
            let _ = trace_hub().send(ev.clone());
            if observed() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("card pump never observed the published event");
    }

    /// 反向用例：确认「不发」需要等一段观察窗口（无法用轮询收敛）。
    async fn publish_and_settle(ev: TraceEvent) {
        for _ in 0..10 {
            let _ = trace_hub().send(ev.clone());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// 卡片出站也要走「回复入站消息」：`channel_for_session` 必须带上映射里
    /// 记录的最后一条入站 `message_id`，否则卡片落在群聊根上、话题里的请求人
    /// 收不到通知。
    #[tokio::test]
    async fn channel_for_session_carries_the_last_inbound_message_id() {
        let h = harness().await;
        let now = chrono::Utc::now();
        h.ctx
            .sessions
            .insert(SessionMapEntry {
                session_id: "sess-cards-tid".into(),
                platform: "feishu".into(),
                chat_id: "oc_cards_tid".into(),
                thread_id: Some("omt_thread".into()),
                created_at: now,
                last_used_at: now,
                last_message_id: Some("om_inbound".into()),
                requested_by: None,
            })
            .await
            .expect("seed mapping");

        let ch = channel_for_session(&h.ctx, "sess-cards-tid")
            .await
            .expect("mapped channel");
        assert_eq!(ch.chat_id, "oc_cards_tid");
        assert_eq!(ch.thread_id.as_deref(), Some("omt_thread"));
        assert_eq!(
            ch.message_id.as_deref(),
            Some("om_inbound"),
            "the outbound channel must point at the last inbound message"
        );

        // resurface_pending 发的卡片同样带上这个 message_id。
        h.state.needs_you_store.upsert_pending(needs_you_entry(
            "req-cards-tid",
            crate::teams::needs_you_sink::NeedsYouKind::Question,
            "sess-cards-tid",
            serde_json::json!({
                "request_id": "req-cards-tid",
                "session_id": "sess-cards-tid",
                "question": "选一个",
                "options": [],
                "multi_select": false
            }),
        ));
        let index = CardIndex::new();
        resurface_pending(&h.ctx, &index).await;
        let sent = h.cards.cards_for("req-cards-tid");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.message_id.as_deref(), Some("om_inbound"));
        assert_eq!(sent[0].0.thread_id.as_deref(), Some("omt_thread"));
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn question_pending_publishes_card_and_resolved_updates_it() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-q", "oc_cards_q").await;
        let pump = spawn_card_pump(h.ctx.clone());

        let payload = QuestionPayload {
            request_id: "req-cards-q".into(),
            session_id: "sess-cards-q".into(),
            question: "选一个".into(),
            options: vec![],
            multi_select: false,
        };
        publish_until(TraceEvent::question(&payload, false), || {
            !h.cards.cards_for("req-cards-q").is_empty()
        })
        .await;

        let sent = h.cards.cards_for("req-cards-q");
        assert_eq!(sent.len(), 1, "card must be sent exactly once");
        assert_eq!(sent[0].0.chat_id, "oc_cards_q");
        assert_eq!(sent[0].0.platform, "feishu");
        assert_eq!(sent[0].1.kind, "question");
        assert!(pump.index.contains("req-cards-q").await);

        publish_until(TraceEvent::question(&payload, true), || {
            !h.cards.updated_texts().is_empty()
        })
        .await;

        let updated = h.cards.updated_texts();
        assert_eq!(updated[0].0, "om_card_1");
        assert!(updated[0].1.contains("已处理"));
        assert!(!pump.index.contains("req-cards-q").await);
        pump.abort();
    }

    /// `spawn_card_pump` 必须在返回前就订阅（而不是等后台任务被调度）：
    /// 否则调用方紧接着发布的事件会掉在订阅建立之前的窗口里。
    #[serial_test::serial]
    #[tokio::test]
    async fn card_pump_subscribes_before_returning_so_no_event_is_missed() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-sub", "oc_cards_sub").await;

        let pump = spawn_card_pump(h.ctx.clone());
        // 同步发一次：不给后台任务任何调度机会（`#[tokio::test]` 是单线程 runtime）。
        let payload = QuestionPayload {
            request_id: "req-cards-sub".into(),
            session_id: "sess-cards-sub".into(),
            question: "选一个".into(),
            options: vec![],
            multi_select: false,
        };
        let _ = trace_hub().send(TraceEvent::question(&payload, false));

        for _ in 0..200 {
            if !h.cards.cards_for("req-cards-sub").is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let sent = h.cards.cards_for("req-cards-sub");
        assert_eq!(
            sent.len(),
            1,
            "the single event published right after spawn must be seen"
        );
        assert_eq!(sent[0].0.chat_id, "oc_cards_sub");
        pump.abort();
    }

    /// 回归（Task 2.2 复审 Important）：`CardPumpHandle` 必须在 drop 时 abort。
    ///
    /// `ConnectorManager::reconcile` 用 cancel token 停 connector，其
    /// `select! { _ = connector.run(ctx) => {}, _ = cancel.cancelled() => {} }`
    /// 一旦让 cancel 分支赢就会 **drop** `connector.run(ctx)` 的 future ——
    /// `FeishuConnector::run` 末尾的 `pump.abort()` 永远执行不到。若 handle 没有
    /// Drop，旧泵会永久订阅 `trace_hub`，disable→enable 之后两个泵同时发卡
    /// （同一个问题两张卡片）。
    #[serial_test::serial]
    #[tokio::test]
    async fn dropping_the_pump_handle_stops_the_pump_and_no_stale_card_is_sent() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-drop", "oc_cards_drop").await;

        let pump = spawn_card_pump(h.ctx.clone());
        // drop 而不是显式 abort()：这正是 cancel 分支下真实发生的路径。
        drop(pump);
        tokio::task::yield_now().await;

        let payload = QuestionPayload {
            request_id: "req-cards-drop".into(),
            session_id: "sess-cards-drop".into(),
            question: "选一个".into(),
            options: vec![],
            multi_select: false,
        };
        publish_and_settle(TraceEvent::question(&payload, false)).await;
        assert!(
            h.cards.cards_for("req-cards-drop").is_empty(),
            "a dropped CardPumpHandle must stop the pump task; otherwise a stale pump \
             keeps sending duplicate cards after disable→enable"
        );

        // disable→enable：重新起一个泵后，同一个 request_id 只应有一张卡片
        // （旧泵已被 drop 掉，不会与新泵各发一张）。
        let pump2 = spawn_card_pump(h.ctx.clone());
        publish_until(TraceEvent::question(&payload, false), || {
            !h.cards.cards_for("req-cards-drop").is_empty()
        })
        .await;
        publish_and_settle(TraceEvent::question(&payload, false)).await;
        assert_eq!(
            h.cards.cards_for("req-cards-drop").len(),
            1,
            "only the live pump may send; a leaked old pump would double-send"
        );
        drop(pump2);
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn permission_pending_resolves_subagent_agent_id_through_progress_map() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-p", "oc_cards_p").await;
        h.state.subagent_progress.write().await.insert(
            "sess-cards-p".to_string(),
            HashMap::from([(
                "agent-cards-7".to_string(),
                subagent_progress("agent-cards-7"),
            )]),
        );
        let pump = spawn_card_pump(h.ctx.clone());

        let approval = StructuredApproval::policy_ask(
            "req-cards-p",
            "agent-cards-7",
            "run_shell_command",
            "not in rules",
            "command:cargo test",
        );
        publish_until(
            TraceEvent::permission(&approval, &approval.from, false),
            || !h.cards.cards_for("req-cards-p").is_empty(),
        )
        .await;

        let sent = h.cards.cards_for("req-cards-p");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.chat_id, "oc_cards_p");
        assert_eq!(sent[0].1.kind, "permission");
        assert!(pump.index.contains("req-cards-p").await);
        pump.abort();
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn permission_resolved_updates_the_card_and_drops_the_index_entry() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-pr", "oc_cards_pr").await;
        let pump = spawn_card_pump(h.ctx.clone());

        let approval = StructuredApproval::policy_ask(
            "req-cards-pr",
            "sess-cards-pr",
            "run_shell_command",
            "not in rules",
            "command:cargo test",
        );
        publish_until(
            TraceEvent::permission(&approval, &approval.from, false),
            || !h.cards.cards_for("req-cards-pr").is_empty(),
        )
        .await;
        assert!(pump.index.contains("req-cards-pr").await);

        publish_until(
            TraceEvent::permission(&approval, &approval.from, true),
            || !h.cards.updated_texts().is_empty(),
        )
        .await;

        let updated = h.cards.updated_texts();
        assert_eq!(updated[0].0, "om_card_1");
        assert!(updated[0].1.contains("已处理"));
        assert!(!pump.index.contains("req-cards-pr").await);
        pump.abort();
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn permission_pending_for_unresolvable_agent_is_skipped() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-u", "oc_cards_u").await;
        let pump = spawn_card_pump(h.ctx.clone());

        let approval = StructuredApproval::policy_ask(
            "req-cards-u",
            "agent-cards-unknown",
            "run_shell_command",
            "not in rules",
            "command:cargo test",
        );
        publish_and_settle(TraceEvent::permission(&approval, &approval.from, false)).await;

        assert!(h.cards.cards_for("req-cards-u").is_empty());
        assert!(!pump.index.contains("req-cards-u").await);
        pump.abort();
    }
    /// 未安装 `card_sink`（OnceLock 未 set）时：warn + 跳过，绝不 panic，
    /// 也不写入索引（后续 sink 安装后再补发仍能发出去）。
    #[tokio::test]
    async fn resurface_pending_without_installed_card_sink_skips_without_panicking() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-nosink", "oc_cards_nosink").await;
        h.state.needs_you_store.upsert_pending(needs_you_entry(
            "req-cards-nosink",
            crate::teams::needs_you_sink::NeedsYouKind::Question,
            "sess-cards-nosink",
            serde_json::json!({
                "request_id": "req-cards-nosink",
                "session_id": "sess-cards-nosink",
                "question": "选一个",
                "options": [],
                "multi_select": false
            }),
        ));

        // 一个从未 set 过 sink 的 ctx：`card_sink()` 返回 None。
        let bare = Arc::new(ConnectorContext {
            card_sink: Arc::new(std::sync::OnceLock::new()),
            ..(*h.ctx).clone()
        });
        let index = CardIndex::new();
        resurface_pending(&bare, &index).await;

        assert!(!index.contains("req-cards-nosink").await);
        assert!(h.cards.sent_ids().is_empty());
    }

    // ── resurface_pending ────────────────────────────────────────────────────

    fn needs_you_entry(
        id: &str,
        kind: crate::teams::needs_you_sink::NeedsYouKind,
        session_id: &str,
        payload: serde_json::Value,
    ) -> crate::teams::needs_you_sink::NeedsYouEntry {
        crate::teams::needs_you_sink::NeedsYouEntry {
            id: id.into(),
            kind,
            session_id: session_id.into(),
            project: String::new(),
            summary: format!("summary {id}"),
            payload,
            status: crate::teams::needs_you_sink::NeedsYouStatus::Pending,
            created_at: chrono::Utc::now(),
            resolved_at: None,
            resolution: None,
            delivered_at: None,
        }
    }

    /// `permission_entry` 把 `NeedsYouEntry.session_id` 写成 `approval.from`
    /// （子代理的 agent_id），所以补发时同样要按 `subagent_progress` 反查回
    /// session，再找 chat 映射。
    #[tokio::test]
    async fn resurface_pending_recovers_a_permission_entry_by_subagent_agent_id() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-rp", "oc_cards_rp").await;
        h.state.subagent_progress.write().await.insert(
            "sess-cards-rp".to_string(),
            HashMap::from([(
                "agent-cards-rp".to_string(),
                subagent_progress("agent-cards-rp"),
            )]),
        );

        let approval = StructuredApproval::policy_ask(
            "req-cards-rp",
            "agent-cards-rp",
            "run_shell_command",
            "not in rules",
            "command:cargo test",
        );
        h.state.needs_you_store.upsert_pending(needs_you_entry(
            "req-cards-rp",
            crate::teams::needs_you_sink::NeedsYouKind::Permission,
            "agent-cards-rp",
            serde_json::to_value(&approval).expect("approval payload"),
        ));

        let index = CardIndex::new();
        resurface_pending(&h.ctx, &index).await;

        let sent = h.cards.cards_for("req-cards-rp");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.chat_id, "oc_cards_rp");
        assert_eq!(sent[0].1.kind, "permission");
        assert!(index.contains("req-cards-rp").await);
    }

    #[tokio::test]
    async fn resurface_pending_sends_only_mapped_question_and_dedupes_on_second_call() {
        let h = harness().await;
        map_session(&h.ctx, "sess-cards-r1", "oc_cards_r1").await;

        let question = QuestionPayload {
            request_id: "req-cards-r1".into(),
            session_id: "sess-cards-r1".into(),
            question: "选一个".into(),
            options: vec![QuestionOption {
                label: "A".into(),
                description: "a".into(),
                preview: None,
            }],
            multi_select: false,
        };
        h.state.needs_you_store.upsert_pending(needs_you_entry(
            "req-cards-r1",
            crate::teams::needs_you_sink::NeedsYouKind::Question,
            "sess-cards-r1",
            serde_json::to_value(&question).expect("question payload"),
        ));
        // 无 chat 映射的 pending：必须跳过，不发卡。
        h.state.needs_you_store.upsert_pending(needs_you_entry(
            "req-cards-r2",
            crate::teams::needs_you_sink::NeedsYouKind::Question,
            "sess-cards-r2-unmapped",
            serde_json::to_value(&question).expect("question payload"),
        ));
        // automation_result 不是人类决策：绝不发可回答卡片。
        h.state.needs_you_store.upsert_pending(needs_you_entry(
            "req-cards-r3",
            crate::teams::needs_you_sink::NeedsYouKind::AutomationResult,
            "sess-cards-r1",
            serde_json::json!({ "text": "done" }),
        ));

        let index = CardIndex::new();
        resurface_pending(&h.ctx, &index).await;

        let mut sent = h.cards.sent_ids();
        sent.sort();
        assert_eq!(sent, vec!["req-cards-r1".to_string()]);
        assert!(index.contains("req-cards-r1").await);
        assert!(!index.contains("req-cards-r2").await);
        assert!(!index.contains("req-cards-r3").await);
        let entries = h.cards.sent.lock().expect("sent lock").clone();
        assert_eq!(entries[0].0.chat_id, "oc_cards_r1");

        // 第二次调用：已索引的 request_id 去重，不再发卡。
        resurface_pending(&h.ctx, &index).await;
        assert_eq!(h.cards.sent.lock().expect("sent lock").len(), 1);
    }
}
