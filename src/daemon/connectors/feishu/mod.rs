//! 飞书（Feishu / Lark）IM connector：协议栈 + 出站（回复/卡片）+ 按钮回调。
//!
//! 模块划分：
//! - [`proto`]：手写 protobuf 编解码的 `pbbp2.Frame`（长连接二进制帧）
//! - [`endpoint`]：握手端点、tenant token 与 bot open_id 的 HTTP 客户端
//! - [`protocol`]：事件 payload → 入站消息 / 卡片回调的解析
//! - [`client`]：长连接主循环（心跳、拼包、ACK 回写、重连退避）
//!
//! 本文件是「装配层」：
//! - [`FeishuReplySink`]：把回复按 [`chunk_markdown`] 分块、串行发成 markdown 卡片；
//! - [`FeishuCardSink`]：把 `CardSpec` 渲染成飞书交互卡片，并支持回写（PATCH）；
//! - [`FeishuConnector`]：`ImConnector`（装配 sink → 卡片泵 → 长连接循环）与
//!   `FeishuEventHandler`（入站消息、卡片按钮回调、不支持事件的审计）。

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::daemon::connectors::cards::{
    resurface_pending, spawn_card_pump, CardIndex, CardPumpHandle,
};
use crate::daemon::connectors::chunk::chunk_markdown;
use crate::daemon::connectors::context::{
    CardSink, CardSpec, ChannelRef, ConnectorContext, InboundMessage, ReplySink, ResolveResult,
};
use crate::daemon::connectors::feishu::client::{
    run_connection_loop, FeishuClientConfig, FeishuEventHandler,
};
use crate::daemon::connectors::feishu::endpoint::FeishuHttp;
use crate::daemon::connectors::feishu::protocol::{
    card_action_ack_data, FeishuCardAction, FeishuInbound,
};
use crate::daemon::connectors::identity::{Allow, IdentityMap};
use crate::daemon::connectors::{ConnectorRuntimeState, ImConnector};

/// 飞书 Open API 默认 base URL。
pub const API_BASE: &str = endpoint::DEFAULT_API_BASE;

/// 平台标识。
pub const PLATFORM: &str = "feishu";

/// 单条回复消息的正文上限（字符数，非字节）。
pub const REPLY_CHUNK_MAX_CHARS: usize = 4000;

/// 错误消息里回显的响应体长度上限（字符数）。
const ERROR_BODY_SNIPPET_CHARS: usize = 200;

/// 拼包 TTL：单条消息拆成多个分片帧时等待缺片的时限。
const SPLIT_PACKET_TTL: Duration = Duration::from_secs(5);

pub mod client;
pub mod endpoint;
pub mod proto;
pub mod protocol;

// ── 出站 HTTP ──────────────────────────────────────────────────────────────

/// 出站聊天 API（发消息 / 回帖 / 更新卡片）。
///
/// tenant token 复用 [`FeishuHttp`] 的缓存（同一个 `Arc<FeishuHttp>` 与握手共享），
/// 本结构只持有一个自己的 `reqwest::Client` 做消息类调用。
struct FeishuOutbound {
    http: Arc<FeishuHttp>,
    client: reqwest::Client,
    base: String,
    app_id: String,
    app_secret: String,
}

impl FeishuOutbound {
    fn new(http: Arc<FeishuHttp>, base: String, app_id: String, app_secret: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            client,
            base: base.trim_end_matches('/').to_string(),
            app_id,
            app_secret,
        }
    }

    async fn token(&self) -> anyhow::Result<String> {
        self.http.tenant_token(&self.app_id, &self.app_secret).await
    }

    /// 发一个带 tenant token 的 JSON 请求；非 2xx 或 `code != 0` 一律 `Err`。
    async fn send(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let token = self.token().await?;
        let mut req = self
            .client
            .request(method.clone(), url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8");
        if let Some(body) = body {
            req = req.body(body.to_string());
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("{method} {url} failed"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "feishu {method} {url}: HTTP {status}: {}",
                snippet(&text, ERROR_BODY_SNIPPET_CHARS)
            );
        }
        let value: Value = serde_json::from_str(&text).with_context(|| {
            format!("feishu {method} {url}: response is not JSON (status {status})")
        })?;
        let code = value.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            let msg = value.get("msg").and_then(|m| m.as_str()).unwrap_or("");
            bail!("feishu {method} {url}: code {code}, msg {msg}");
        }
        Ok(value)
    }

    /// 走 `.../messages/{id}/reply` 发一条消息（正文 `content` 已序列化）。
    ///
    /// 回复失败（原消息被删等）时 warn 并回退成发 chat
    /// （`receive_id_type=chat_id`）——用户仍然收得到回复。
    async fn reply_or_send_chat(
        &self,
        channel: &ChannelRef,
        content: &str,
        reply_to: &str,
    ) -> anyhow::Result<Value> {
        let mut body = json!({ "msg_type": "interactive", "content": content });
        // 有 `thread_id`（话题）时带 `reply_in_thread: true`，回复才落在话题里。
        let threaded = channel.thread_id.as_deref().is_some_and(|t| !t.is_empty());
        if threaded {
            body["reply_in_thread"] = json!(true);
        }
        let url = format!("{}/open-apis/im/v1/messages/{reply_to}/reply", self.base);
        let mut reply = self.send(reqwest::Method::POST, &url, Some(&body)).await;
        // `reply_in_thread` 若被服务端拒绝（字段语义未在本地核实过），降级为
        // 不带该字段的 reply —— 仍是「回复该消息」，只是不强制进话题，
        // 好过整条回复失败。
        if reply.is_err() && threaded {
            tracing::warn!(
                message_id = %reply_to,
                "feishu reply with reply_in_thread rejected; retrying without the field"
            );
            // 去掉 `reply_in_thread` 后仍走 reply 端点（回复该消息），线程由
            // 飞书按被回复的那条消息推断。
            let plain = json!({ "msg_type": "interactive", "content": content });
            reply = self.send(reqwest::Method::POST, &url, Some(&plain)).await;
        }
        match reply {
            Ok(value) => Ok(value),
            Err(reply_err) => {
                tracing::warn!(
                    error = %reply_err,
                    message_id = %reply_to,
                    chat_id = %channel.chat_id,
                    "feishu reply to message failed; falling back to a chat send"
                );
                let url = format!(
                    "{}/open-apis/im/v1/messages?receive_id_type=chat_id",
                    self.base
                );
                let body = json!({
                    "receive_id": channel.chat_id,
                    "msg_type": "interactive",
                    "content": content,
                });
                self.send(reqwest::Method::POST, &url, Some(&body)).await
            }
        }
    }

    /// 发一条 markdown 卡片消息（有入站 `message_id` 走 reply 端点保线程）。
    async fn send_markdown_card(&self, channel: &ChannelRef, text: &str) -> anyhow::Result<String> {
        let content = markdown_card(text).to_string();
        match channel.message_id.as_deref().filter(|id| !id.is_empty()) {
            Some(message_id) => {
                let value = self
                    .reply_or_send_chat(channel, &content, message_id)
                    .await?;
                Ok(message_id_of(&value))
            }
            None => {
                let url = format!(
                    "{}/open-apis/im/v1/messages?receive_id_type=chat_id",
                    self.base
                );
                let body = json!({
                    "receive_id": channel.chat_id,
                    "msg_type": "interactive",
                    "content": content
                });
                let value = self.send(reqwest::Method::POST, &url, Some(&body)).await?;
                Ok(message_id_of(&value))
            }
        }
    }

    /// 发一张交互卡片，返回平台 `message_id`。
    async fn send_card(&self, channel: &ChannelRef, card: &CardSpec) -> anyhow::Result<String> {
        let content = card_json(card).to_string();
        let value = match channel.message_id.as_deref().filter(|id| !id.is_empty()) {
            Some(message_id) => {
                self.reply_or_send_chat(channel, &content, message_id)
                    .await?
            }
            None => {
                let url = format!(
                    "{}/open-apis/im/v1/messages?receive_id_type=chat_id",
                    self.base
                );
                let body = json!({
                    "receive_id": channel.chat_id,
                    "msg_type": "interactive",
                    "content": content,
                });
                self.send(reqwest::Method::POST, &url, Some(&body)).await?
            }
        };
        let message_id = message_id_of(&value);
        if message_id.is_empty() {
            bail!("feishu send card: response missing `data.message_id`");
        }
        Ok(message_id)
    }

    /// 回写一张已发送卡片的正文。
    async fn update_card(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
        let url = format!("{}/open-apis/im/v1/messages/{message_id}", self.base);
        let body = json!({
            "msg_type": "interactive",
            "content": markdown_card(text).to_string(),
        });
        self.send(reqwest::Method::PATCH, &url, Some(&body)).await?;
        Ok(())
    }
}

fn message_id_of(value: &Value) -> String {
    value
        .pointer("/data/message_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// 前 `max_chars` 个字符（按字符，不是字节）+ 省略号。
fn snippet(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}…")
}

/// 最小 markdown 卡片（回复与卡片回写共用）。
fn markdown_card(text: &str) -> Value {
    // `config.update_multi=true` = 共享卡片：PATCH 更新卡片要求更新前后都显式声明它
    // （否则卡片按独享卡片处理，更新对接收者不可见 / 被拒）。
    json!({
        "config": { "update_multi": true },
        "elements": [{ "tag": "markdown", "content": text }],
    })
}

/// `CardSpec` → 飞书交互卡片 JSON。
///
/// 单选/审批：每个按钮一个 `action` 元素；`value` 里 `value == true` 的按钮
/// （审批卡的 Approve）标成 `primary`，其余 `default`。
/// 多选：一个 `form`（`multi_select_static` + `form_submit` 按钮），答案在
/// `form_value` 里，由回调拼接。
fn card_json(card: &CardSpec) -> Value {
    let mut elements = vec![json!({ "tag": "markdown", "content": card.body })];
    if let Some(options) = &card.multi_select {
        let options: Vec<Value> = options
            .iter()
            .map(|o| json!({ "text": { "tag": "plain_text", "content": o }, "value": o }))
            .collect();
        elements.push(json!({
            "tag": "form",
            // 飞书要求 form 必须带非空 name（否则 230099 / 11310 拒绝发卡）。
            "name": "answer_form",
            "elements": [
                {
                    "tag": "multi_select_static",
                    "name": "answer",
                    "placeholder": { "tag": "plain_text", "content": "请选择（可多选）" },
                    "options": options,
                },
                {
                    "tag": "button",
                    "name": "submit",
                    "action_type": "form_submit",
                    "type": "primary",
                    "text": { "tag": "plain_text", "content": "提交" },
                    "value": { "request_id": card.request_id, "kind": card.kind },
                },
            ],
        }));
    } else {
        for button in &card.buttons {
            let primary = button.value.get("value") == Some(&Value::Bool(true));
            elements.push(json!({
                "tag": "action",
                "actions": [{
                    "tag": "button",
                    "type": if primary { "primary" } else { "default" },
                    "text": { "tag": "plain_text", "content": button.label },
                    "value": button.value,
                }],
            }));
        }
    }
    json!({
        // 共享卡片：PATCH 回写卡片要求更新前后都带 update_multi=true。
        "config": { "update_multi": true },
        "header": { "title": { "tag": "plain_text", "content": card.title } },
        "elements": elements,
    })
}

// ── 回复 sink ──────────────────────────────────────────────────────────────

/// 飞书回复 sink：分块后串行发送（`await` 保序，绝不并发打乱顺序）。
pub struct FeishuReplySink {
    out: Arc<FeishuOutbound>,
}

impl FeishuReplySink {
    fn new(out: Arc<FeishuOutbound>) -> Self {
        Self { out }
    }
}

#[async_trait::async_trait]
impl ReplySink for FeishuReplySink {
    async fn send_reply(&self, channel: &ChannelRef, text: &str) -> anyhow::Result<()> {
        for chunk in chunk_markdown(text, REPLY_CHUNK_MAX_CHARS) {
            self.out.send_markdown_card(channel, &chunk).await?;
        }
        Ok(())
    }
}

// ── 卡片 sink ──────────────────────────────────────────────────────────────

/// 飞书交互卡片 sink。
pub struct FeishuCardSink {
    out: Arc<FeishuOutbound>,
}

impl FeishuCardSink {
    fn new(out: Arc<FeishuOutbound>) -> Self {
        Self { out }
    }
}

#[async_trait::async_trait]
impl CardSink for FeishuCardSink {
    async fn send_card(&self, channel: &ChannelRef, card: CardSpec) -> anyhow::Result<String> {
        self.out.send_card(channel, &card).await
    }

    async fn update_card(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
        self.out.update_card(message_id, text).await
    }
}

// ── connector ──────────────────────────────────────────────────────────────

/// 飞书 connector：`ImConnector` + `FeishuEventHandler`。
pub struct FeishuConnector {
    out: Arc<FeishuOutbound>,
    http: Arc<FeishuHttp>,
    app_id: String,
    app_secret: String,
    api_base: Option<String>,
    runtime: Arc<ConnectorRuntimeState>,
    /// 由 [`ImConnector::run`] 注入（`on_card_action` 等回调要用）。
    ctx: OnceLock<Arc<ConnectorContext>>,
    /// 卡片泵发出的卡索引；本地点击也走它（先 patch 再摘索引）。
    card_index: OnceLock<CardIndex>,
    cancel: CancellationToken,
}

impl FeishuConnector {
    pub fn new(
        runtime: Arc<ConnectorRuntimeState>,
        app_id: String,
        app_secret: String,
        api_base: Option<String>,
    ) -> Arc<Self> {
        // `run_connection_loop` 不读 `FeishuClientConfig.api_base`，握手与出站都
        // 必须用这里构造的 `FeishuHttp`（测试注入的假 API base 才生效）。
        let http = Arc::new(FeishuHttp::new(api_base.clone()));
        let base = api_base.clone().unwrap_or_else(|| API_BASE.to_string());
        let out = Arc::new(FeishuOutbound::new(
            http.clone(),
            base,
            app_id.clone(),
            app_secret.clone(),
        ));
        Arc::new(Self {
            out,
            http,
            app_id,
            app_secret,
            api_base,
            runtime,
            ctx: OnceLock::new(),
            card_index: OnceLock::new(),
            cancel: CancellationToken::new(),
        })
    }

    /// 人类可读的平台名（CLI / 日志用）。
    pub fn platform_label() -> &'static str {
        "Feishu"
    }

    /// 取消令牌（`ConnectorManager` 之外的手动收尾 / 测试用）。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 构造时传入的 liveness 状态。
    ///
    /// 注意：`run` 以 `ctx.runtime` 为准写连接状态（`ConnectorManager::status()`
    /// 报的是 `ctx` 的那一份），本访问器给没有 `ctx` 的诊断/测试用。
    pub fn runtime(&self) -> &Arc<ConnectorRuntimeState> {
        &self.runtime
    }

    /// 出站回复 sink（`run` 会把它装进 `ctx.reply_sink`）。
    pub fn reply_sink(&self) -> Arc<dyn ReplySink> {
        Arc::new(FeishuReplySink::new(self.out.clone()))
    }

    /// 出站卡片 sink（`run` 会把它装进 `ctx.card_sink`）。
    pub fn card_sink(&self) -> Arc<dyn CardSink> {
        Arc::new(FeishuCardSink::new(self.out.clone()))
    }

    /// 装配一个会话：**先**装 sink（未装时卡片泵会跳过事件）→ 再 spawn 卡片泵。
    fn start_pump(&self, ctx: &Arc<ConnectorContext>) -> CardPumpHandle {
        let _ = ctx.reply_sink.set(self.reply_sink());
        let _ = ctx.card_sink.set(self.card_sink());
        let _ = self.ctx.set(ctx.clone());
        let pump = spawn_card_pump(ctx.clone());
        let _ = self.card_index.set(pump.index.clone());
        pump
    }

    /// 处理一次卡片按钮回调：准入 →（表单/按钮）取答案 → 认领索引 → resolve
    /// → patch 卡片（精确文案）→ toast。
    ///
    /// `on_card_action`（sync trait 方法）把它 spawn 出去；测试直接 await。
    pub async fn handle_card_action(&self, action: FeishuCardAction, raw: &Value) -> Value {
        let Some(ctx) = self.ctx.get().cloned() else {
            tracing::warn!("feishu connector: card action before connector is wired; ignoring");
            return card_action_ack_data(&action);
        };
        resolve_card_action(&ctx, &self.out, self.card_index.get(), action, raw).await
    }
}

/// 卡片回调的全部异步工作（不借 `self`，便于在 sync 回调里 spawn 出去）。
///
/// 顺序固定：准入 → 认领索引（remove，抢在 resolve 之前）→ 取答案 → resolve
/// → patch 卡片（精确文案）→ 失败时把索引放回去。
async fn resolve_card_action(
    ctx: &Arc<ConnectorContext>,
    out: &Arc<FeishuOutbound>,
    card_index: Option<&CardIndex>,
    action: FeishuCardAction,
    raw: &Value,
) -> Value {
    // 1) 准入：非 allowlist 操作者一律拒绝，不 patch、不 resolve。
    if !operator_allowed(&ctx.identity, &action.operator_open_id) {
        tracing::info!(
            operator = %action.operator_open_id,
            "feishu connector: card action from non-allowlisted operator rejected"
        );
        return toast("error", "unauthorized");
    }

    // 2) 抢在 resolve 之前把索引条目**认领**掉：resolve 会同步向 `trace_hub`
    //    发 `*Resolved` 事件，卡片泵收到后会 update_card("已处理")——若索引还在，
    //    它会把我们这一步的精确文案（已回答/已批准…）覆盖掉，或产生第二次
    //    PATCH。认领（remove）后泵看不到条目即跳过；`Failed` 时再放回去。
    let request_id = action.action.request_id.clone();
    let kind = action.action.kind.clone();
    let claimed = match card_index {
        Some(index) => index.remove(&request_id).await,
        None => None,
    };

    // 3) 答案：多选表单取 `form_value`（按 ", " 拼接），否则取按钮 value。
    let answer = match form_answer(raw) {
        Some(joined) => joined,
        None => value_text(&action.action.value),
    };

    // 4) resolve（与 HTTP resolve 端点共用同一实现，409/404 语义不会漂移）。
    let result = match kind.as_str() {
        "question" => ctx.resolve_question(&request_id, answer.clone()).await,
        "permission" => {
            let approved = action.action.value.as_bool().unwrap_or(false);
            ctx.resolve_permission(&request_id, approved).await
        }
        other => {
            tracing::warn!(kind = %other, "feishu connector: unknown card action kind");
            if let (Some(index), Some(entry)) = (card_index, claimed) {
                index.insert(request_id, entry).await;
            }
            return toast("error", "未知操作");
        }
    };

    // 5) 本地准确文案 + PATCH。`Failed` 时把索引放回去，允许重试。
    let (text, toast_kind) = match (&result, kind.as_str()) {
        (ResolveResult::Resolved, "question") => (format!("已回答：{answer}"), "success"),
        (ResolveResult::Resolved, _) => {
            if action.action.value.as_bool().unwrap_or(false) {
                ("已批准".to_string(), "success")
            } else {
                ("已拒绝".to_string(), "success")
            }
        }
        (ResolveResult::AlreadyResolved, _) => ("已处理".to_string(), "info"),
        (ResolveResult::NotFound, _) => ("已过期".to_string(), "info"),
        (ResolveResult::Failed(e), _) => (format!("处理失败：{e}"), "error"),
    };
    if matches!(result, ResolveResult::Failed(_)) {
        if let (Some(index), Some(entry)) = (card_index, claimed) {
            index.insert(request_id, entry).await;
        }
    }
    if let Err(e) = out.update_card(&action.message_id, &text).await {
        tracing::warn!(error = %e, message_id = %action.message_id, "feishu connector: card patch failed");
    }
    toast(toast_kind, &text)
}

/// 卡片按钮的操作者准入：与入站消息同一份 `allow_users`（空表拒绝一切）。
///
/// 卡片回调没有 `chat_type`/`mentions` 语义，所以用一个 DM 形状的消息复用
/// `IdentityMap::check`（DM 不查 `allow_chats`，只看 `allow_users`）。
fn operator_allowed(identity: &IdentityMap, operator_open_id: &str) -> bool {
    let probe = InboundMessage {
        platform: PLATFORM.to_string(),
        user_id: operator_open_id.to_string(),
        user_name: operator_open_id.to_string(),
        chat_id: String::new(),
        thread_id: None,
        text: String::new(),
        mentions_bot: true,
        is_group: false,
        message_id: None,
    };
    matches!(identity.check(&probe), Allow::Yes)
}

/// 多选表单的 `form_value` → 答案字符串（数组值按 `", "` 拼接）。
fn form_answer(raw: &Value) -> Option<String> {
    let form = raw.pointer("/event/action/form_value")?.as_object()?;
    let mut picks: Vec<String> = Vec::new();
    for value in form.values() {
        match value {
            Value::Array(items) => {
                picks.extend(items.iter().map(value_text).filter(|s| !s.is_empty()))
            }
            Value::Null => {}
            other => {
                let text = value_text(other);
                if !text.is_empty() {
                    picks.push(text);
                }
            }
        }
    }
    (!picks.is_empty()).then(|| picks.join(", "))
}

/// 按钮 value 的字符串形式（`String` 用原文，其它 `to_string()`）。
fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// 卡片回调 ACK 里的 `toast` 提示。
fn toast(kind: &str, content: &str) -> Value {
    json!({ "toast": { "type": kind, "content": content } })
}

/// 没有 tokio runtime 时绝不 panic：只是丢掉这次异步回调工作。
fn spawn_detached<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(fut);
    } else {
        tracing::warn!("feishu connector: no tokio runtime; dropping async callback work");
    }
}

#[async_trait::async_trait]
impl ImConnector for FeishuConnector {
    fn platform(&self) -> &'static str {
        PLATFORM
    }

    async fn run(self: Arc<Self>, ctx: Arc<ConnectorContext>) {
        // 1) 先装 sink 再 spawn 卡片泵（否则紧随其后的第一个事件会被
        //    "sink not installed" 跳过），并与本地点击共享同一个索引。
        let pump = self.start_pump(&ctx);

        // 2) 长连接循环（凭证解析、握手、心跳、退避重连）。
        let client_cfg = FeishuClientConfig {
            app_id: self.app_id.clone(),
            app_secret: self.app_secret.clone(),
            api_base: self.api_base.clone(),
            bot_open_id: None,
            split_packet_ttl: SPLIT_PACKET_TTL,
        };
        let handler: Arc<dyn FeishuEventHandler> = self.clone();
        // Liveness 以 `ctx.runtime` 为准：`ConnectorManager` 的 `status()` 报的是
        // 这个实例（`run` 拿到的 ctx 才是权威来源）。
        let runtime = ctx.runtime.clone();
        if let Err(e) = run_connection_loop(
            self.http.clone(),
            client_cfg,
            handler,
            runtime.clone(),
            self.cancel.child_token(),
        )
        .await
        {
            tracing::warn!(error = %e, "feishu connector stopped");
            runtime.mark_disconnected(Some(e.to_string()));
        }

        // 3) 收尾：卡片泵绝不泄漏（`CardPumpHandle` 没有 Drop）。
        pump.abort();
    }
}

impl FeishuEventHandler for FeishuConnector {
    fn on_message(&self, inbound: FeishuInbound) -> Option<Value> {
        let Some(ctx) = self.ctx.get().cloned() else {
            tracing::warn!("feishu connector: message before connector is wired; ignoring");
            return None;
        };
        // spawn 避免阻塞连接循环（入站流水线可能跑一次完整 run）。
        spawn_detached(async move {
            let outcome = ctx.handle_inbound(inbound.message).await;
            tracing::debug!(?outcome, "feishu connector: inbound handled");
        });
        None
    }

    fn on_card_action(&self, action: FeishuCardAction, raw: &Value) -> Option<Value> {
        let Some(ctx) = self.ctx.get().cloned() else {
            tracing::warn!("feishu connector: card action before connector is wired; ignoring");
            return None;
        };
        // 准入是纯同步判断：就地做掉，未授权的点击连 spawn 都不必，且 ACK 的
        // toast 就能直接给出 `unauthorized`（不必等后台任务）。
        if !operator_allowed(&ctx.identity, &action.operator_open_id) {
            tracing::info!(
                operator = %action.operator_open_id,
                "feishu connector: card action from non-allowlisted operator rejected"
            );
            return Some(toast("error", "unauthorized"));
        }
        // `resolve_question`/`resolve_permission` 与卡片 PATCH 都是 async，而本
        // 回调是 sync（`FeishuEventHandler` 签名由 Task 2.1 固定）且在连接循环
        // 里被同步调用：**不能**阻塞等 HTTP，否则心跳/读超时会一起卡住。
        // 所以：立刻 ACK（默认回执）→ detached 任务里做 resolve + 精确文案 patch。
        let ack = card_action_ack_data(&action);
        let out = self.out.clone();
        let card_index = self.card_index.get().cloned();
        let owned_action = action.clone();
        let raw_owned = raw.clone();
        spawn_detached(async move {
            let _ = resolve_card_action(&ctx, &out, card_index.as_ref(), owned_action, &raw_owned)
                .await;
        });
        Some(ack)
    }

    fn on_unsupported(&self, raw: &Value) {
        let Some(ctx) = self.ctx.get().cloned() else {
            tracing::warn!("feishu connector: unsupported event before connector is wired");
            return;
        };
        let record = unsupported_record(raw);
        spawn_detached(async move {
            if let Err(e) = ctx.audit.record(&record).await {
                tracing::warn!(error = %e, "feishu connector: unsupported-event audit write failed");
            }
        });
    }

    fn on_connected(&self) {
        let (Some(ctx), Some(index)) = (self.ctx.get().cloned(), self.card_index.get().cloned())
        else {
            tracing::warn!(
                "feishu connector: connected before connector is wired; skipping resurface"
            );
            return;
        };
        // `resurface_pending` 是 async 而 `on_connected` 是 sync trait 方法：
        // spawn 出去（订阅的去重靠 CardIndex，重复调用不会重复发卡）。
        spawn_detached(async move {
            resurface_pending(&ctx, &index).await;
        });
    }
}

/// 不支持/无法解析的事件在审计里留一行 `ignored_unsupported`（只落摘要）。
fn unsupported_record(raw: &Value) -> crate::daemon::connectors::audit::InboundRecord {
    let user = raw
        .pointer("/event/sender/sender_id/open_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let chat = raw
        .pointer("/event/message/chat_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let content = raw
        .pointer("/event/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    crate::daemon::connectors::audit::InboundRecord {
        received_at: chrono::Utc::now(),
        user,
        chat,
        thread: None,
        session_id: None,
        status: crate::daemon::connectors::audit::AuditStatus::IgnoredUnsupported,
        text_digest: crate::daemon::connectors::audit::digest(content),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::connectors::audit::{AuditStatus, InboundRecord};
    use crate::daemon::connectors::cards::CardIndexEntry;
    use crate::daemon::connectors::context::{CardButton, InboundOutcome};
    use crate::daemon::connectors::feishu::proto::{Frame, Header, METHOD_DATA};
    use crate::daemon::connectors::session_map::{SessionMap, SessionMapEntry};
    use crate::daemon::state::DaemonState;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;

    // ── 假飞书 Open API（记录请求，按路径回固定 JSON）─────────────────────

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        path: String,
        query: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Recorded {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        fn query_value(&self, name: &str) -> Option<&str> {
            self.query.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == name).then_some(v)
            })
        }

        fn json(&self) -> Value {
            serde_json::from_str(&self.body).expect("recorded body is JSON")
        }

        /// 卡片 `content` 是字符串化的 JSON：解出来便于断言卡片结构。
        fn card_content(&self) -> Value {
            let raw = self.json()["content"]
                .as_str()
                .expect("content is a JSON string")
                .to_string();
            serde_json::from_str(&raw).expect("content is card JSON")
        }
    }

    #[derive(Default)]
    struct ApiState {
        recorded: Mutex<Vec<Recorded>>,
        /// 握手响应里的长连接 URL（`None` → 握手失败）。
        ws_url: Mutex<Option<String>>,
        /// 发消息/回帖/回写一律回这个错误（`(status, body)`）。
        send_error: Mutex<Option<(u16, String)>>,
        /// 只让 reply 端点失败（模拟原消息被删）——chat 发送仍成功。
        reply_error: Mutex<Option<(u16, String)>>,
        /// 带 `reply_in_thread` 的 reply 请求被服务端拒绝（模拟字段不被接受）。
        reject_reply_in_thread: Mutex<bool>,
        next_message_id: AtomicUsize,
    }

    struct FakeApi {
        base: String,
        state: Arc<ApiState>,
        _task: tokio::task::JoinHandle<()>,
    }

    impl FakeApi {
        async fn start() -> Self {
            let state = Arc::new(ApiState::default());
            let app = axum::Router::new()
                .fallback(handle_fake_request)
                .with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind 127.0.0.1:0");
            let addr = listener.local_addr().expect("local addr");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            FakeApi {
                base: format!("http://{addr}"),
                state,
                _task: task,
            }
        }

        fn base(&self) -> String {
            self.base.clone()
        }

        fn set_ws_url(&self, url: String) {
            *self.state.ws_url.lock().expect("ws_url lock") = Some(url);
        }

        fn fail_sends(&self, status: u16, body: &str) {
            *self.state.send_error.lock().expect("send_error lock") =
                Some((status, body.to_string()));
        }

        /// 只让 `.../reply` 端点失败（原消息被删 → 消息不存在）。
        fn fail_replies(&self, status: u16, body: &str) {
            *self.state.reply_error.lock().expect("reply_error lock") =
                Some((status, body.to_string()));
        }

        /// 让带 `reply_in_thread` 的 reply 请求被拒（不带该字段的仍成功）。
        fn reject_reply_in_thread(&self) {
            *self
                .state
                .reject_reply_in_thread
                .lock()
                .expect("reject_reply_in_thread lock") = true;
        }

        fn recorded(&self) -> Vec<Recorded> {
            self.state.recorded.lock().expect("recorded lock").clone()
        }

        fn calls(&self, method: &str, path: &str) -> Vec<Recorded> {
            self.recorded()
                .into_iter()
                .filter(|r| r.method == method && r.path == path)
                .collect()
        }

        /// 发出去的消息（`POST /open-apis/im/v1/messages`）+ 回帖（`.../reply`）。
        fn posted_messages(&self) -> Vec<Recorded> {
            self.recorded()
                .into_iter()
                .filter(|r| {
                    r.method == "POST"
                        && (r.path == "/open-apis/im/v1/messages" || r.path.ends_with("/reply"))
                })
                .collect()
        }

        fn patches(&self) -> Vec<Recorded> {
            self.recorded()
                .into_iter()
                .filter(|r| r.method == "PATCH" && r.path.starts_with("/open-apis/im/v1/messages/"))
                .collect()
        }
    }

    async fn handle_fake_request(
        axum::extract::State(state): axum::extract::State<Arc<ApiState>>,
        req: axum::extract::Request,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;

        let method = req.method().as_str().to_string();
        let path = req.uri().path().to_string();
        let query = req.uri().query().unwrap_or_default().to_string();
        let headers = req
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_string(),
                    v.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect::<Vec<_>>();
        let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        let body = String::from_utf8_lossy(&body_bytes).to_string();
        let (status, payload) = route_fake(&state, &method, &path, &body);
        state
            .recorded
            .lock()
            .expect("recorded lock")
            .push(Recorded {
                method: method.clone(),
                path: path.clone(),
                query,
                headers,
                body,
            });

        (
            axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::OK),
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            payload,
        )
            .into_response()
    }

    fn route_fake(
        state: &Arc<ApiState>,
        method: &str,
        path: &str,
        request_body: &str,
    ) -> (u16, String) {
        let json = |value: Value| (200u16, value.to_string());
        let is_message_call =
            method == "POST" && (path == "/open-apis/im/v1/messages" || path.ends_with("/reply"));
        let is_patch = method == "PATCH" && path.starts_with("/open-apis/im/v1/messages/");
        if is_message_call || is_patch {
            if let Some((status, body)) = state.send_error.lock().expect("lock").clone() {
                return (status, body);
            }
            if path.ends_with("/reply") {
                if let Some((status, body)) = state.reply_error.lock().expect("lock").clone() {
                    return (status, body);
                }
                if *state.reject_reply_in_thread.lock().expect("lock")
                    && request_body.contains("reply_in_thread")
                {
                    return (
                        400,
                        json!({"code": 230001, "msg": "unknown field reply_in_thread"}).to_string(),
                    );
                }
            }
            let n = state.next_message_id.fetch_add(1, Ordering::SeqCst) + 1;
            return json(json!({
                "code": 0,
                "data": { "message_id": format!("om_out_{n}") }
            }));
        }
        match (method, path) {
            ("POST", "/open-apis/auth/v3/tenant_access_token/internal") => json(json!({
                "code": 0, "tenant_access_token": "t-1", "expire": 7200
            })),
            ("GET", "/open-apis/bot/v3/info") => {
                json(json!({"code": 0, "bot": {"open_id": "ou_bot"}}))
            }
            ("POST", "/callback/ws/endpoint") => match state.ws_url.lock().expect("lock").clone() {
                Some(url) => json(json!({
                    "code": 0,
                    "msg": "",
                    "data": {
                        "URL": url,
                        "ClientConfig": {
                            "ReconnectCount": -1,
                            "ReconnectInterval": 1,
                            "ReconnectNonce": 0,
                            "PingInterval": 15
                        }
                    }
                })),
                None => json(json!({"code": 1000040343i64, "msg": "internal error"})),
            },
            _ => (404, json!({"code": 404}).to_string()),
        }
    }

    // ── 假 WSS（明文 ws，用于跑 `run` 的长连接路径）────────────────────────

    #[derive(Default)]
    struct FakeWss {
        writer: Mutex<
            Option<tokio::sync::mpsc::UnboundedSender<tokio_tungstenite::tungstenite::Message>>,
        >,
    }

    impl FakeWss {
        async fn push(&self, frame: Frame) {
            let tx = self
                .wait_writer()
                .await
                .expect("feishu client connects within 5s");
            let _ = tx.send(tokio_tungstenite::tungstenite::Message::Binary(
                frame.encode(),
            ));
        }

        async fn wait_writer(
            &self,
        ) -> Option<tokio::sync::mpsc::UnboundedSender<tokio_tungstenite::tungstenite::Message>>
        {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(tx) = self.writer.lock().expect("writer lock").clone() {
                    return Some(tx);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    async fn spawn_fake_wss() -> (String, Arc<FakeWss>) {
        use futures::{SinkExt, StreamExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(FakeWss::default());
        let st = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = st.clone();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let (mut write, mut read) = ws.split();
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<
                        tokio_tungstenite::tungstenite::Message,
                    >();
                    *st.writer.lock().expect("writer lock") = Some(tx);
                    let writer = tokio::spawn(async move {
                        while let Some(msg) = rx.recv().await {
                            if write.send(msg).await.is_err() {
                                break;
                            }
                        }
                    });
                    while let Some(Ok(_)) = read.next().await {}
                    writer.abort();
                });
            }
        });
        (format!("ws://{addr}/ws?device_id=d1&service_id=11"), state)
    }

    /// 一条事件帧（`kind` 为 `event` / `card`）。
    fn data_frame(message_id: &str, kind: &str, payload: &Value) -> Frame {
        Frame {
            seq_id: 1,
            log_id: 100,
            service: 11,
            method: METHOD_DATA,
            headers: vec![
                Header {
                    key: "type".into(),
                    value: kind.into(),
                },
                Header {
                    key: "message_id".into(),
                    value: message_id.into(),
                },
                Header {
                    key: "sum".into(),
                    value: "1".into(),
                },
                Header {
                    key: "seq".into(),
                    value: "1".into(),
                },
            ],
            payload_encoding: "json".into(),
            payload_type: kind.into(),
            payload: serde_json::to_vec(payload).expect("payload json"),
            ..Default::default()
        }
    }

    fn message_event(
        message_id: &str,
        open_id: &str,
        chat_id: &str,
        chat_type: &str,
        message_type: &str,
        content: &str,
    ) -> Value {
        json!({
            "schema": "2.0",
            "header": {
                "event_id": format!("evt-{message_id}"),
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": { "sender_id": { "open_id": open_id }, "sender_type": "user" },
                "message": {
                    "message_id": message_id,
                    "chat_id": chat_id,
                    "chat_type": chat_type,
                    "message_type": message_type,
                    "content": content,
                    "mentions": []
                }
            }
        })
    }

    // ── harness ────────────────────────────────────────────────────────────

    struct Harness {
        state: Arc<DaemonState>,
        ctx: Arc<ConnectorContext>,
        _temp: tempfile::TempDir,
    }

    impl Harness {
        fn connector(&self, api: &FakeApi) -> Arc<FeishuConnector> {
            FeishuConnector::new(
                self.ctx.runtime.clone(),
                "app-id".to_string(),
                "app-secret".to_string(),
                Some(api.base()),
            )
        }
    }

    async fn harness(allow_users: Vec<&str>) -> Harness {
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
        let ctx = Arc::new(ConnectorContext {
            platform: PLATFORM.to_string(),
            state: Arc::downgrade(&state),
            identity: Arc::new(IdentityMap::new(
                allow_users.into_iter().map(String::from).collect(),
                vec![],
                Default::default(),
                vec![],
            )),
            sessions: Arc::new(SessionMap::new(
                config_dir.join("connectors").join("sessions.json"),
            )),
            audit: Arc::new(crate::daemon::connectors::audit::ConnectorAudit::new(
                &config_dir,
                PLATFORM,
            )),
            card_sink: Arc::new(OnceLock::new()),
            reply_sink: Arc::new(OnceLock::new()),
            permission_mode: None,
            runtime: Arc::new(ConnectorRuntimeState::default()),
        });
        Harness {
            state,
            ctx,
            _temp: temp,
        }
    }

    fn channel(chat_id: &str, message_id: Option<&str>) -> ChannelRef {
        ChannelRef {
            platform: PLATFORM.to_string(),
            chat_id: chat_id.to_string(),
            thread_id: None,
            message_id: message_id.map(String::from),
        }
    }

    async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !cond() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("condition not met within 5s: {what}"));
    }

    /// 让一个"不该发生"的断言有一个观察窗口。
    async fn settle() {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn audit_rows(ctx: &ConnectorContext) -> Vec<InboundRecord> {
        ctx.audit.read_last(20).expect("read audit")
    }

    fn audit_statuses(ctx: &ConnectorContext) -> Vec<AuditStatus> {
        audit_rows(ctx).into_iter().map(|r| r.status).collect()
    }

    async fn map_session(ctx: &ConnectorContext, session_id: &str, chat_id: &str) {
        let now = chrono::Utc::now();
        ctx.sessions
            .insert(SessionMapEntry {
                session_id: session_id.to_string(),
                platform: PLATFORM.to_string(),
                chat_id: chat_id.to_string(),
                thread_id: None,
                created_at: now,
                last_used_at: now,
                last_message_id: None,
                requested_by: None,
            })
            .await
            .expect("insert session mapping");
    }

    /// 在 `interaction_bridge` 上注册一个待答问题（`waiter` 解出答案）。
    async fn register_question(h: &Harness, request_id: &str) -> tokio::task::JoinHandle<String> {
        let payload = crate::daemon::interaction_bridge::QuestionPayload {
            request_id: request_id.to_string(),
            session_id: "sess-q".to_string(),
            question: "选一个".to_string(),
            options: vec![crate::daemon::interaction_bridge::QuestionOption {
                label: "A".to_string(),
                description: "a".to_string(),
                preview: None,
            }],
            multi_select: false,
        };
        let bridge = h.state.interaction_bridge.clone();
        let waiter = tokio::spawn(async move { bridge.request(payload).await });
        // 等 waiter 真正注册（否则 resolve 只会得到 NotFound）。
        for _ in 0..400 {
            if h.state
                .interaction_bridge
                .pending()
                .await
                .iter()
                .any(|p| p.request_id == request_id)
            {
                return waiter;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("question {request_id} never got registered");
    }

    fn question_action(
        request_id: &str,
        kind: &str,
        value: Value,
        operator: &str,
        message_id: &str,
    ) -> FeishuCardAction {
        FeishuCardAction {
            channel: channel("oc_dm", Some(message_id)),
            operator_open_id: operator.to_string(),
            action: crate::daemon::connectors::context::CardActionValue {
                request_id: request_id.to_string(),
                kind: kind.to_string(),
                value,
            },
            message_id: message_id.to_string(),
        }
    }

    fn question_spec() -> CardSpec {
        CardSpec {
            request_id: "req-card".into(),
            kind: "question".into(),
            title: "需要你回答".into(),
            body: "选一个\n- A — a\n- B — b".into(),
            buttons: vec![
                CardButton {
                    label: "A".into(),
                    value: json!({"request_id": "req-card", "kind": "question", "value": "A"}),
                },
                CardButton {
                    label: "B".into(),
                    value: json!({"request_id": "req-card", "kind": "question", "value": "B"}),
                },
            ],
            multi_select: None,
        }
    }

    fn permission_spec() -> CardSpec {
        CardSpec {
            request_id: "req-perm".into(),
            kind: "permission".into(),
            title: "需要你审批".into(),
            body: "run_shell_command: not in rules".into(),
            buttons: vec![
                CardButton {
                    label: "Approve".into(),
                    value: json!({"request_id": "req-perm", "kind": "permission", "value": true}),
                },
                CardButton {
                    label: "Deny".into(),
                    value: json!({"request_id": "req-perm", "kind": "permission", "value": false}),
                },
            ],
            multi_select: None,
        }
    }

    // ── 回复 sink ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn long_reply_is_sent_as_three_messages_in_order() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _ = h.ctx.reply_sink.set(connector.reply_sink());

        // 三段可区分的正文：断言发送顺序（串行 await，不得乱序）。
        let text = format!(
            "{}{}{}",
            "a".repeat(4000),
            "b".repeat(4000),
            "c".repeat(1000)
        );
        h.ctx
            .send_reply(&channel("oc_dm", None), &text)
            .await
            .expect("send_reply succeeds");

        let calls = api.calls("POST", "/open-apis/im/v1/messages");
        assert_eq!(calls.len(), 3, "9000 chars → 3 messages");
        for call in &calls {
            assert_eq!(
                call.query_value("receive_id_type"),
                Some("chat_id"),
                "发 chat 必须带 receive_id_type=chat_id"
            );
            assert_eq!(call.json()["receive_id"], "oc_dm");
            assert_eq!(call.json()["msg_type"], "interactive");
            let content = call.json()["content"]
                .as_str()
                .expect("content string")
                .to_string();
            assert!(
                content.contains("\"tag\":\"markdown\""),
                "content 是 markdown 卡片: {content:.80}"
            );
            assert!(
                content.chars().count() <= 4400,
                "4000 正文 + 卡片包装不得超限，实际 {}",
                content.chars().count()
            );
            assert!(call
                .header("authorization")
                .expect("authorization header")
                .starts_with("Bearer "));
        }
        // 顺序：a 块 → b 块 → c 块
        for (i, marker) in ["aaaa", "bbbb", "cccc"].iter().enumerate() {
            assert!(
                calls[i].json()["content"]
                    .as_str()
                    .unwrap()
                    .contains(marker),
                "第 {i} 条消息应含 {marker}"
            );
        }
        assert_eq!(api.posted_messages().len(), 3);
    }

    #[tokio::test]
    async fn reply_with_a_message_id_keeps_the_thread_via_the_reply_endpoint() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _ = h.ctx.reply_sink.set(connector.reply_sink());

        h.ctx
            .send_reply(&channel("oc_dm", Some("om_in")), &"a".repeat(5000))
            .await
            .expect("send_reply succeeds");

        let replies = api.calls("POST", "/open-apis/im/v1/messages/om_in/reply");
        assert_eq!(replies.len(), 2, "5000 chars → 2 messages");
        for reply in &replies {
            assert_eq!(reply.json()["msg_type"], "interactive");
            assert!(
                reply.json().get("receive_id").is_none(),
                "reply 端点不带 receive_id"
            );
            assert!(reply.json()["content"]
                .as_str()
                .unwrap()
                .contains("markdown"));
        }
        assert!(
            api.calls("POST", "/open-apis/im/v1/messages").is_empty(),
            "有入站 message_id 时不得改走发 chat 端点"
        );
    }

    /// 话题（`thread_id`）要在飞书侧保留：reply 端点支持
    /// `reply_in_thread: true`，带上它回复才会落在话题里而不是群里。
    #[tokio::test]
    async fn reply_in_a_thread_sets_reply_in_thread_on_the_reply_body() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _ = h.ctx.reply_sink.set(connector.reply_sink());

        let threaded = ChannelRef {
            platform: PLATFORM.to_string(),
            chat_id: "oc_dm".to_string(),
            thread_id: Some("omt_thread".to_string()),
            message_id: Some("om_in".to_string()),
        };
        h.ctx
            .send_reply(&threaded, "话题里的回复")
            .await
            .expect("send_reply succeeds");

        let replies = api.calls("POST", "/open-apis/im/v1/messages/om_in/reply");
        assert_eq!(replies.len(), 1);
        assert_eq!(
            replies[0].json()["reply_in_thread"],
            Value::Bool(true),
            "a thread_id must set reply_in_thread so the reply stays in the topic"
        );

        // 无 thread_id 时不带这个字段。
        h.ctx
            .send_reply(&channel("oc_dm", Some("om_in")), "群里的回复")
            .await
            .expect("send_reply succeeds");
        let replies = api.calls("POST", "/open-apis/im/v1/messages/om_in/reply");
        assert_eq!(replies.len(), 2);
        assert!(
            replies[1].json().get("reply_in_thread").is_none(),
            "no thread_id → no reply_in_thread"
        );
    }

    /// `reply_in_thread` 字段若被服务端拒绝（字段名/语义未经官方文档核实），
    /// 必须降级为**带 thread 上下文但不带该字段**的 reply，而不是直接丢掉
    /// 线程或整条回复。
    #[tokio::test]
    async fn reply_in_thread_rejection_retries_the_reply_without_the_field() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _ = h.ctx.reply_sink.set(connector.reply_sink());
        api.reject_reply_in_thread();

        let threaded = ChannelRef {
            platform: PLATFORM.to_string(),
            chat_id: "oc_dm".to_string(),
            thread_id: Some("omt_thread".to_string()),
            message_id: Some("om_in".to_string()),
        };
        h.ctx
            .send_reply(&threaded, "话题里的回复")
            .await
            .expect("a rejected reply_in_thread must fall back to a plain reply");

        let replies = api.calls("POST", "/open-apis/im/v1/messages/om_in/reply");
        assert_eq!(replies.len(), 2, "first with reply_in_thread, then without");
        assert_eq!(replies[0].json()["reply_in_thread"], Value::Bool(true));
        assert!(
            replies[1].json().get("reply_in_thread").is_none(),
            "the retry must drop the unsupported field"
        );
        assert!(
            api.calls("POST", "/open-apis/im/v1/messages").is_empty(),
            "the thread reply must still go through the reply endpoint, not the chat endpoint"
        );
    }

    /// 原消息被删（reply 端点失败）时不能让用户收不到回复：warn 后回退成
    /// 发 chat（`receive_id_type=chat_id`）。
    #[tokio::test]
    async fn reply_endpoint_failure_falls_back_to_a_chat_send() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _ = h.ctx.reply_sink.set(connector.reply_sink());
        api.fail_replies(400, r#"{"code":230011,"msg":"message not found"}"#);

        h.ctx
            .send_reply(&channel("oc_dm", Some("om_gone")), "回退的回复")
            .await
            .expect("the fallback chat send must succeed");

        assert_eq!(
            api.calls("POST", "/open-apis/im/v1/messages/om_gone/reply")
                .len(),
            1,
            "the reply endpoint is still attempted first"
        );
        let chat_sends = api.calls("POST", "/open-apis/im/v1/messages");
        assert_eq!(chat_sends.len(), 1, "one fallback chat send");
        assert_eq!(
            chat_sends[0].query_value("receive_id_type"),
            Some("chat_id")
        );
        assert_eq!(chat_sends[0].json()["receive_id"], "oc_dm");
        assert!(chat_sends[0].json()["content"]
            .as_str()
            .unwrap()
            .contains("回退的回复"));
    }

    /// 卡片同理：reply 端点失败时回退成 chat 发送（卡片丢失比重复更糟）。
    #[tokio::test]
    async fn card_reply_failure_falls_back_to_a_chat_send() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        api.fail_replies(400, r#"{"code":230011,"msg":"message not found"}"#);

        let message_id = connector
            .card_sink()
            .send_card(&channel("oc_dm", Some("om_gone")), question_spec())
            .await
            .expect("the fallback chat card send must succeed");
        assert!(message_id.starts_with("om_out_"));
        assert_eq!(
            api.calls("POST", "/open-apis/im/v1/messages/om_gone/reply")
                .len(),
            1
        );
        let chat_sends = api.calls("POST", "/open-apis/im/v1/messages");
        assert_eq!(chat_sends.len(), 1);
        assert_eq!(
            chat_sends[0].query_value("receive_id_type"),
            Some("chat_id")
        );
        assert_eq!(chat_sends[0].json()["receive_id"], "oc_dm");
    }

    #[tokio::test]
    async fn send_reply_failure_reports_status_and_a_bounded_body_snippet() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _ = h.ctx.reply_sink.set(connector.reply_sink());
        // 响应体很长：错误消息里只允许带前 200 字符
        api.fail_sends(500, &format!("{}{}", "x".repeat(400), "TAIL_MARKER"));

        let err = h
            .ctx
            .send_reply(&channel("oc_dm", None), "hi")
            .await
            .expect_err("HTTP 500 must fail");
        let message = format!("{err:#}");
        assert!(message.contains("500"), "带 HTTP code: {message}");
        assert!(message.contains("xxxx"), "带响应体片段: {message}");
        assert!(
            !message.contains("TAIL_MARKER"),
            "响应体片段必须有上限: {message}"
        );
    }

    // ── 卡片 sink ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn send_card_renders_header_body_and_one_action_per_button() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let sink = connector.card_sink();

        let message_id = sink
            .send_card(&channel("oc_dm", None), question_spec())
            .await
            .expect("send_card succeeds");
        assert!(
            message_id.starts_with("om_out_"),
            "返回平台 message_id: {message_id}"
        );

        let calls = api.calls("POST", "/open-apis/im/v1/messages");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].json()["msg_type"], "interactive");
        assert_eq!(calls[0].query_value("receive_id_type"), Some("chat_id"));
        assert_eq!(calls[0].json()["receive_id"], "oc_dm");

        let card = calls[0].card_content();
        assert_eq!(card["header"]["title"]["tag"], "plain_text");
        assert_eq!(card["header"]["title"]["content"], "需要你回答");
        assert_eq!(card["elements"][0]["tag"], "markdown");
        assert_eq!(card["elements"][0]["content"], "选一个\n- A — a\n- B — b");

        let first = &card["elements"][1]["actions"][0];
        assert_eq!(card["elements"][1]["tag"], "action");
        assert_eq!(first["tag"], "button");
        assert_eq!(first["text"]["tag"], "plain_text");
        assert_eq!(first["text"]["content"], "A");
        assert_eq!(first["type"], "default", "选项按钮不是主按钮");
        assert_eq!(first["value"]["request_id"], "req-card");
        assert_eq!(first["value"]["kind"], "question");
        assert_eq!(first["value"]["value"], "A");

        let second = &card["elements"][2]["actions"][0];
        assert_eq!(second["text"]["content"], "B");
        assert_eq!(second["value"]["value"], "B");
    }

    #[tokio::test]
    async fn permission_card_marks_approve_primary_and_deny_default() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);

        connector
            .card_sink()
            .send_card(&channel("oc_dm", None), permission_spec())
            .await
            .expect("send_card succeeds");

        let card = api.calls("POST", "/open-apis/im/v1/messages")[0].card_content();
        let approve = &card["elements"][1]["actions"][0];
        let deny = &card["elements"][2]["actions"][0];
        assert_eq!(approve["text"]["content"], "Approve");
        assert_eq!(approve["type"], "primary");
        assert_eq!(approve["value"]["value"], true);
        assert_eq!(deny["text"]["content"], "Deny");
        assert_eq!(deny["type"], "default");
        assert_eq!(deny["value"]["value"], false);
    }

    #[tokio::test]
    async fn multi_select_card_renders_a_form_with_a_form_submit_button() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);

        let mut spec = question_spec();
        spec.buttons = Vec::new();
        spec.multi_select = Some(vec!["A".into(), "B".into()]);
        connector
            .card_sink()
            .send_card(&channel("oc_dm", None), spec)
            .await
            .expect("send_card succeeds");

        let card = api.calls("POST", "/open-apis/im/v1/messages")[0].card_content();
        assert_eq!(
            card["config"]["update_multi"], true,
            "共享卡片：PATCH 更新要求"
        );
        let form = &card["elements"][1];
        assert_eq!(form["tag"], "form");
        assert_eq!(form["name"], "answer_form", "form 必须带 name（飞书要求）");
        let select = &form["elements"][0];
        assert_eq!(select["tag"], "multi_select_static");
        assert_eq!(select["options"][0]["text"]["content"], "A");
        assert_eq!(select["options"][0]["value"], "A");
        assert_eq!(select["options"][1]["value"], "B");
        assert!(select["placeholder"].is_object(), "placeholder 存在");

        let submit = &form["elements"][1];
        assert_eq!(submit["tag"], "button");
        assert_eq!(submit["action_type"], "form_submit");
        assert_eq!(submit["name"], "submit");
        assert_eq!(submit["text"]["content"], "提交");
        assert_eq!(submit["value"]["request_id"], "req-card");
        assert_eq!(submit["value"]["kind"], "question");
    }

    #[tokio::test]
    async fn update_card_patches_the_message_with_a_markdown_card() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);

        connector
            .card_sink()
            .update_card("om_card_1", "已回答：B")
            .await
            .expect("update_card succeeds");

        let patches = api.patches();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].path, "/open-apis/im/v1/messages/om_card_1");
        assert_eq!(patches[0].json()["msg_type"], "interactive");
        let card = patches[0].card_content();
        assert_eq!(
            card["config"]["update_multi"], true,
            "PATCH 更新要求更新前后都声明 update_multi=true"
        );
        assert_eq!(card["elements"][0]["tag"], "markdown");
        assert_eq!(card["elements"][0]["content"], "已回答：B");
        assert!(patches[0]
            .header("authorization")
            .expect("authorization header")
            .starts_with("Bearer "));
    }

    // ── 卡片按钮回调 ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn card_button_click_resolves_and_patches_the_card() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);
        let waiter = register_question(&h, "req-1").await;

        let action = question_action("req-1", "question", json!("B"), "ou_alice", "om_card_1");
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["content"], "已回答：B");
        assert_eq!(ack["toast"]["type"], "success");

        assert_eq!(waiter.await.expect("waiter joins"), "B");
        let patches = api.patches();
        assert_eq!(patches.len(), 1);
        assert!(patches[0].card_content()["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("已回答：B"));
    }

    #[tokio::test]
    async fn card_button_click_on_resolved_item_reports_processed_and_unknown_expired() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);
        let waiter = register_question(&h, "req-2").await;

        let action = question_action("req-2", "question", json!("A"), "ou_alice", "om_card_2");
        connector
            .handle_card_action(action.clone(), &json!({}))
            .await;
        assert_eq!(waiter.await.expect("waiter joins"), "A");

        // 第二次点击同一 request_id → 409 语义 → 已处理
        let dup = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(dup["toast"]["content"], "已处理");
        let patches = api.patches();
        assert!(
            patches.last().unwrap().card_content()["elements"][0]["content"]
                .as_str()
                .unwrap()
                .contains("已处理")
        );

        // 未知 request_id → 已过期
        let unknown = question_action(
            "req-unknown",
            "question",
            json!("A"),
            "ou_alice",
            "om_card_3",
        );
        let expired = connector.handle_card_action(unknown, &json!({})).await;
        assert_eq!(expired["toast"]["content"], "已过期");
        assert!(
            api.patches().last().unwrap().card_content()["elements"][0]["content"]
                .as_str()
                .unwrap()
                .contains("已过期")
        );
    }

    #[tokio::test]
    async fn card_action_from_non_allowlisted_operator_is_rejected() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);
        let waiter = register_question(&h, "req-3").await;

        let action = question_action("req-3", "question", json!("A"), "ou_mallory", "om_card_4");
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["type"], "error");
        assert_eq!(ack["toast"]["content"], "unauthorized");

        // waiter 未被打断（仍未收到答案）
        assert!(
            tokio::time::timeout(Duration::from_millis(200), waiter)
                .await
                .is_err(),
            "非 allowlist 操作者不得 resolve"
        );
        assert!(api.patches().is_empty(), "未 patch 卡片");
        assert!(api.posted_messages().is_empty(), "未发任何消息");
    }

    #[tokio::test]
    async fn permission_click_approves_and_patches_approved() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);

        let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
            "req-perm",
            "sess-perm",
            "run_shell_command",
            "not in rules",
            "command:cargo test",
        );
        let bridge = h.state.permission_bridge.clone();
        let waiter = tokio::spawn(async move { bridge.request_indefinite(approval).await });
        for _ in 0..200 {
            if !h.state.permission_bridge.pending().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let action = question_action(
            "req-perm",
            "permission",
            json!(true),
            "ou_alice",
            "om_card_perm",
        );
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["content"], "已批准");
        assert!(waiter.await.expect("permission waiter"), "必须批准");
        assert!(api.patches()[0].card_content()["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("已批准"));
    }

    #[tokio::test]
    async fn permission_click_denied_patches_rejected() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);

        let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
            "req-perm-deny",
            "sess-perm",
            "run_shell_command",
            "not in rules",
            "command:rm -rf /",
        );
        let bridge = h.state.permission_bridge.clone();
        let waiter = tokio::spawn(async move { bridge.request_indefinite(approval).await });
        for _ in 0..200 {
            if !h.state.permission_bridge.pending().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let action = question_action(
            "req-perm-deny",
            "permission",
            json!(false),
            "ou_alice",
            "om_card_deny",
        );
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["content"], "已拒绝");
        assert!(!waiter.await.expect("permission waiter"), "必须拒绝");
        assert!(api.patches()[0].card_content()["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("已拒绝"));
    }

    #[tokio::test]
    async fn multi_select_form_submit_joins_picks_with_comma_space() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);
        let waiter = register_question(&h, "req-form").await;

        // 表单提交：按钮 value 只有 request_id/kind，答案在 form_value。
        let action = question_action(
            "req-form",
            "question",
            Value::Null,
            "ou_alice",
            "om_card_form",
        );
        let raw = json!({
            "event": { "action": { "form_value": { "answer": ["A", "B"] } } }
        });
        let ack = connector.handle_card_action(action, &raw).await;
        assert_eq!(ack["toast"]["content"], "已回答：A, B");
        assert_eq!(waiter.await.expect("waiter joins"), "A, B");
    }

    #[tokio::test]
    async fn failed_resolve_patches_the_error_and_keeps_the_index_entry() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        // daemon state 已消失（Weak 悬空）→ resolve 必然 Failed
        let bare = Arc::new(ConnectorContext {
            state: std::sync::Weak::new(),
            ..(*h.ctx).clone()
        });
        let connector = h.connector(&api);
        let pump = connector.start_pump(&bare);
        pump.index
            .insert(
                "req-fail".to_string(),
                CardIndexEntry {
                    channel: channel("oc_dm", None),
                    message_id: "om_card_fail".to_string(),
                    kind: "question".to_string(),
                },
            )
            .await;

        let action = question_action(
            "req-fail",
            "question",
            json!("A"),
            "ou_alice",
            "om_card_fail",
        );
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["type"], "error");
        assert!(ack["toast"]["content"]
            .as_str()
            .unwrap()
            .contains("处理失败"));
        assert!(api.patches()[0].card_content()["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("处理失败"));
        assert!(
            pump.index.contains("req-fail").await,
            "处理失败时必须保留索引，允许重试"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn successful_click_removes_the_index_entry_after_patching() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let pump = connector.start_pump(&h.ctx);
        pump.index
            .insert(
                "req-idx".to_string(),
                CardIndexEntry {
                    channel: channel("oc_dm", None),
                    message_id: "om_card_idx".to_string(),
                    kind: "question".to_string(),
                },
            )
            .await;
        let waiter = register_question(&h, "req-idx").await;

        let action = question_action("req-idx", "question", json!("A"), "ou_alice", "om_card_idx");
        connector.handle_card_action(action, &json!({})).await;
        assert_eq!(waiter.await.expect("waiter joins"), "A");
        assert_eq!(api.patches().len(), 1, "先 patch 一次");
        assert!(
            !pump.index.contains("req-idx").await,
            "patch 之后必须摘掉索引（避免 pump 的 resolve 事件再更新一次）"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn unknown_card_action_kind_is_rejected_without_patching() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);

        let action = question_action("req-x", "bogus", json!("A"), "ou_alice", "om_card_x");
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["type"], "error");
        assert!(api.patches().is_empty());
    }

    #[tokio::test]
    async fn card_action_before_run_is_acknowledged_without_touching_the_network() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        // 没跑过 `run`：ctx 未注入 → 返回默认 ACK（sync trait 方法返回 None）
        let action = question_action("req-none", "question", json!("A"), "ou_alice", "om_none");
        assert!(
            FeishuEventHandler::on_card_action(&*connector, action.clone(), &json!({})).is_none()
        );
        let ack = connector.handle_card_action(action, &json!({})).await;
        assert_eq!(ack["toast"]["content"], "已收到", "默认回执兜底");
        assert!(api.patches().is_empty());
    }

    #[tokio::test]
    async fn sync_callback_rejects_non_allowlisted_operator_with_an_error_toast() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);
        let waiter = register_question(&h, "req-sync-reject").await;

        let action = question_action(
            "req-sync-reject",
            "question",
            json!("A"),
            "ou_mallory",
            "om_sync_reject",
        );
        let ack = FeishuEventHandler::on_card_action(&*connector, action, &json!({}))
            .expect("sync callback acks");
        assert_eq!(ack["toast"]["type"], "error");
        assert_eq!(ack["toast"]["content"], "unauthorized");
        // 未 resolve、未 patch、未发消息
        assert!(
            tokio::time::timeout(Duration::from_millis(200), waiter)
                .await
                .is_err(),
            "非 allowlist 操作者不得 resolve"
        );
        settle().await;
        assert!(api.patches().is_empty());
        assert!(api.posted_messages().is_empty());
    }

    #[tokio::test]
    async fn sync_card_action_callback_spawns_the_work_and_acks_immediately() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);
        let _pump = connector.start_pump(&h.ctx);
        let waiter = register_question(&h, "req-spawn").await;

        let action = question_action("req-spawn", "question", json!("B"), "ou_alice", "om_spawn");
        // sync trait 方法：立刻返回 ack（不能阻塞连接循环等 HTTP）。
        let ack = FeishuEventHandler::on_card_action(&*connector, action, &json!({}))
            .expect("wired connector acks every path");
        assert!(ack["toast"].is_object());
        // 但后台任务确实跑完了 resolve + patch
        assert_eq!(waiter.await.expect("waiter joins"), "B");
        wait_until("patch posted", || !api.patches().is_empty()).await;
        assert!(api.patches()[0].card_content()["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("已回答：B"));
    }

    // ── 装配：sink 先于 pump、connected 补发、run 收尾 ──────────────────────

    #[tokio::test]
    async fn sinks_are_installed_before_the_pump_starts_so_the_first_event_is_not_missed() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        map_session(&h.ctx, "sess-pre", "oc_pre").await;
        let connector = h.connector(&api);

        let pump = connector.start_pump(&h.ctx);
        assert!(h.ctx.reply_sink().is_some(), "reply sink 已装");
        assert!(h.ctx.card_sink().is_some(), "card sink 已装");

        // 立刻发布（中间不 await 任何东西）：pump 若在 sink 装好前启动就会跳过该事件。
        let payload = crate::daemon::interaction_bridge::QuestionPayload {
            request_id: "req-pre".to_string(),
            session_id: "sess-pre".to_string(),
            question: "先到的卡片".to_string(),
            options: vec![],
            multi_select: false,
        };
        let _ = crate::teams::trace_sink::trace_hub().send(
            crate::teams::trace_sink::TraceEvent::question(&payload, false),
        );

        wait_until("card posted", || !api.posted_messages().is_empty()).await;
        let posted = api.posted_messages();
        assert!(posted[0].card_content().to_string().contains("先到的卡片"));
        pump.abort();
    }

    #[tokio::test]
    async fn on_connected_resurfaces_pending_questions() {
        let api = FakeApi::start().await;
        let h = harness(vec!["ou_alice"]).await;
        map_session(&h.ctx, "sess-res", "oc_res").await;
        let connector = h.connector(&api);
        let pump = connector.start_pump(&h.ctx);

        h.state
            .needs_you_store
            .upsert_pending(crate::teams::needs_you_sink::NeedsYouEntry {
                id: "req-res".to_string(),
                kind: crate::teams::needs_you_sink::NeedsYouKind::Question,
                session_id: "sess-res".to_string(),
                project: String::new(),
                summary: "补发的问题".to_string(),
                payload: json!({
                    "request_id": "req-res",
                    "session_id": "sess-res",
                    "question": "断线期间的问题",
                    "options": [],
                    "multi_select": false
                }),
                status: crate::teams::needs_you_sink::NeedsYouStatus::Pending,
                created_at: chrono::Utc::now(),
                resolved_at: None,
                resolution: None,
                delivered_at: None,
            });

        // 长连接建立（含重连）回调 → 补发尚未索引的 pending 卡片
        FeishuEventHandler::on_connected(&*connector);
        wait_until("resurfaced card posted", || {
            !api.posted_messages().is_empty()
        })
        .await;
        assert!(api.posted_messages()[0]
            .card_content()
            .to_string()
            .contains("断线期间的问题"));
        assert!(pump.index.contains("req-res").await);
        pump.abort();
    }

    #[tokio::test]
    async fn group_message_without_mention_is_audited_and_creates_no_session() {
        let h = harness(vec!["ou_alice"]).await;
        let outcome = h
            .ctx
            .handle_inbound(InboundMessage {
                platform: PLATFORM.to_string(),
                user_id: "ou_alice".to_string(),
                user_name: "Alice".to_string(),
                chat_id: "oc_group".to_string(),
                thread_id: None,
                text: "大家好".to_string(),
                mentions_bot: false,
                is_group: true,
                message_id: Some("om_group".to_string()),
            })
            .await;
        assert_eq!(outcome, InboundOutcome::IgnoredNoMention);
        let rows = audit_rows(&h.ctx);
        assert_eq!(
            rows.last().expect("audit row").status,
            AuditStatus::IgnoredNoMention
        );
        assert!(h.ctx.sessions.get("feishu:oc_group").await.is_none());
    }

    #[tokio::test]
    async fn connector_on_message_dispatches_to_the_inbound_pipeline() {
        let h = harness(vec!["ou_alice"]).await;
        let api = FakeApi::start().await;
        let connector = h.connector(&api);
        let pump = connector.start_pump(&h.ctx);

        // 群聊未 @ 的消息：走 on_message → handle_inbound → 审计 ignored_no_mention
        FeishuEventHandler::on_message(
            &*connector,
            FeishuInbound {
                message: InboundMessage {
                    platform: PLATFORM.to_string(),
                    user_id: "ou_alice".to_string(),
                    user_name: "Alice".to_string(),
                    chat_id: "oc_group2".to_string(),
                    thread_id: None,
                    text: "大家好".to_string(),
                    mentions_bot: false,
                    is_group: true,
                    message_id: Some("om_group2".to_string()),
                },
                event_id: "evt-group2".to_string(),
            },
        );
        wait_until("audit row", || {
            audit_statuses(&h.ctx).contains(&AuditStatus::IgnoredNoMention)
        })
        .await;
        assert!(h.ctx.sessions.get("feishu:oc_group2").await.is_none());
        pump.abort();
    }

    #[tokio::test]
    async fn on_unsupported_audits_ignored_unsupported_without_creating_a_session() {
        let h = harness(vec!["ou_alice"]).await;
        let api = FakeApi::start().await;
        let connector = h.connector(&api);
        let pump = connector.start_pump(&h.ctx);

        let raw = message_event("om_img", "ou_alice", "oc_img", "p2p", "image", "{}");
        FeishuEventHandler::on_unsupported(&*connector, &raw);
        wait_until("unsupported audit row", || {
            audit_statuses(&h.ctx).contains(&AuditStatus::IgnoredUnsupported)
        })
        .await;
        let row = audit_rows(&h.ctx)
            .into_iter()
            .find(|r| r.status == AuditStatus::IgnoredUnsupported)
            .expect("ignored_unsupported row");
        assert_eq!(row.user, "ou_alice");
        assert_eq!(row.chat, "oc_img");
        assert!(h.ctx.sessions.get("feishu:oc_img").await.is_none());
        pump.abort();
    }

    #[tokio::test]
    async fn run_uses_the_configured_api_base_and_audits_unsupported_then_stops_on_cancel() {
        let api = FakeApi::start().await;
        let (ws_url, wss) = spawn_fake_wss().await;
        api.set_ws_url(ws_url);
        let h = harness(vec!["ou_alice"]).await;
        let connector = h.connector(&api);

        let task = tokio::spawn(connector.clone().run(h.ctx.clone()));
        // 1) 配置的 api_base 用于握手（FeishuHttp 由 new() 构造，不走 FeishuClientConfig）
        wait_until("handshake hit the configured api_base", || {
            !api.calls("POST", "/callback/ws/endpoint").is_empty()
        })
        .await;
        assert!(h.ctx.reply_sink().is_some());
        assert!(h.ctx.card_sink().is_some());

        // 2) 假 WSS 推一条 image 消息 → ACK + 审计 ignored_unsupported，不建 session
        wss.push(data_frame(
            "om_img",
            "event",
            &message_event("om_img", "ou_alice", "oc_img", "p2p", "image", "{}"),
        ))
        .await;
        wait_until("ignored_unsupported audited", || {
            audit_statuses(&h.ctx).contains(&AuditStatus::IgnoredUnsupported)
        })
        .await;
        assert!(h.ctx.sessions.get("feishu:oc_img").await.is_none());

        // 3) cancel → run 返回 → 卡片泵被 abort（之后的事件不再发卡）
        connector.cancel_token().cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("run returns on cancel")
            .expect("run task joins");

        map_session(&h.ctx, "sess-after", "oc_after").await;
        let payload = crate::daemon::interaction_bridge::QuestionPayload {
            request_id: "req-after".to_string(),
            session_id: "sess-after".to_string(),
            question: "取消之后的问题".to_string(),
            options: vec![],
            multi_select: false,
        };
        let before = api.posted_messages().len();
        let _ = crate::teams::trace_sink::trace_hub().send(
            crate::teams::trace_sink::TraceEvent::question(&payload, false),
        );
        settle().await;
        assert_eq!(
            api.posted_messages().len(),
            before,
            "teardown 后卡片泵必须已 abort"
        );
    }

    #[tokio::test]
    async fn run_reports_liveness_through_the_context_runtime_state() {
        let api = FakeApi::start().await;
        let (ws_url, _wss) = spawn_fake_wss().await;
        api.set_ws_url(ws_url);
        let h = harness(vec!["ou_alice"]).await;
        // connector 拿到的是**另一个** runtime 实例：`ConnectorManager` 报的
        // 是 `ctx.runtime`，所以 `run` 必须以 ctx 的为准。
        let connector = FeishuConnector::new(
            Arc::new(ConnectorRuntimeState::default()),
            "app-id".to_string(),
            "app-secret".to_string(),
            Some(api.base()),
        );

        let task = tokio::spawn(connector.clone().run(h.ctx.clone()));
        wait_until("ctx runtime marked connected", || {
            h.ctx.runtime.connected.load(Ordering::SeqCst)
        })
        .await;
        assert!(
            !connector.runtime().connected.load(Ordering::SeqCst),
            "liveness 只写 ctx.runtime，不碰构造时传入的那一份"
        );

        connector.cancel_token().cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("run returns on cancel")
            .expect("run task joins");
        assert!(
            !h.ctx.runtime.connected.load(Ordering::SeqCst),
            "收尾后必须 mark_disconnected"
        );
    }
}
