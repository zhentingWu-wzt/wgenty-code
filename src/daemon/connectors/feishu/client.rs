//! 飞书长连接主循环：握手、心跳、拼包、ACK 回写、指数退避重连。

use base64::Engine as _;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;

use crate::daemon::connectors::feishu::endpoint::{query_param, FeishuEndpoint, FeishuHttp};
use crate::daemon::connectors::feishu::proto::{Frame, Header, METHOD_CONTROL, METHOD_DATA};
use crate::daemon::connectors::feishu::protocol::{
    card_action_ack_data, parse_card_action, parse_message_event, FeishuCardAction, FeishuInbound,
};
use crate::daemon::connectors::ConnectorRuntimeState;

/// 重连退避下限。
const MIN_BACKOFF: Duration = Duration::from_secs(1);
/// 重连退避上限。
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// `event_id` 去重环的大小（FIFO 淘汰）。
const EVENT_DEDUPE_CAPACITY: usize = 256;
/// 读超时 = `2 * ping_interval + 5s`。
const READ_TIMEOUT_SLACK: Duration = Duration::from_secs(5);

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

/// 连接所需配置（凭证已由调用方解析）。
#[derive(Debug, Clone)]
pub struct FeishuClientConfig {
    pub app_id: String,
    pub app_secret: String,
    pub api_base: Option<String>,
    pub bot_open_id: Option<String>,
    /// 分片包（`sum > 1`）的拼包 TTL；默认 5s。
    pub split_packet_ttl: Duration,
}

/// 事件回调：返回 `None` 表示不需要额外 ACK data（event 帧用默认 `{}`）。
pub trait FeishuEventHandler: Send + Sync {
    /// 返回 `Some(data)` 时该值进入 ACK 帧 `data` 字段（card 回调用）。
    fn on_message(&self, msg: FeishuInbound) -> Option<serde_json::Value> {
        let _ = msg;
        None
    }

    fn on_card_action(
        &self,
        action: FeishuCardAction,
        raw: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        let _ = (action, raw);
        None
    }

    /// 无法解析/不支持的事件（非文本消息、结构异常）；该帧仍会被 ACK。
    fn on_unsupported(&self, raw: &serde_json::Value) {
        let _ = raw;
    }

    /// 连接建立（含重连）后回调一次：用于 pending 补发。
    fn on_connected(&self) {}
}

/// 服务端下发的可动态更新的间隔参数（pong payload 里的 `ClientConfig`）。
struct Tunables {
    ping_interval: Duration,
    /// 仅用于日志：重连退避按固定 `1s→60s` 指数曲线，不受该值影响。
    reconnect_interval: Duration,
}

/// 平台下发的间隔上下限（秒）。上限防止 `ping_interval * 2` / `Instant + interval`
/// 溢出 panic，也防止被极端值拖成“永远不 ping”。
const MIN_INTERVAL_SECS: u64 = 1;
const MAX_INTERVAL_SECS: u64 = 600;

fn clamp_interval_secs(secs: u64) -> u64 {
    secs.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS)
}

impl Tunables {
    fn from_endpoint(ep: &FeishuEndpoint) -> Self {
        Self {
            ping_interval: Duration::from_secs(clamp_interval_secs(ep.ping_interval_secs)),
            reconnect_interval: Duration::from_secs(clamp_interval_secs(
                ep.reconnect_interval_secs,
            )),
        }
    }
}

/// 一次连接会话的结束方式。
enum SessionOutcome {
    /// 被 `cancel` 取消（正常收尾）。
    Cancelled,
    /// 连接断开（需要重连）。
    Disconnected(String),
}

/// pong 帧里 `ClientConfig` 的动态更新。
struct ServerUpdate {
    ping_interval_secs: Option<u64>,
    reconnect_interval_secs: Option<u64>,
}

pub async fn run_connection_loop(
    http: Arc<FeishuHttp>,
    cfg: FeishuClientConfig,
    handler: Arc<dyn FeishuEventHandler>,
    runtime: Arc<ConnectorRuntimeState>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    if cancel.is_cancelled() {
        runtime.mark_disconnected(None);
        return Ok(());
    }

    // bot open_id：调用方未提供时探测一次；失败降级为宽松 @ 判定，不阻断连接。
    let bot_open_id = match cfg.bot_open_id.clone() {
        Some(id) => Some(id),
        None => {
            let fetched = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    runtime.mark_disconnected(None);
                    return Ok(());
                }
                res = http.fetch_bot_open_id(&cfg.app_id, &cfg.app_secret) => res,
            };
            match fetched {
                Ok(id) => Some(id),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "feishu connector: bot open_id unavailable, degrade to lenient mention detection"
                    );
                    None
                }
            }
        }
    };

    let mut backoff = MIN_BACKOFF;
    let mut had_connection = false;
    // 去重环必须跨重连保留：平台在连接断开后会重推未确认的事件。
    let mut seen_events = DedupeRing::default();

    loop {
        if cancel.is_cancelled() {
            runtime.mark_disconnected(None);
            return Ok(());
        }

        // 1) 握手换端点；凭证类错误直接上抛，不无限重试。
        let endpoint = match tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                runtime.mark_disconnected(None);
                return Ok(());
            }
            res = http.fetch_endpoint(&cfg.app_id, &cfg.app_secret) => res,
        } {
            Ok(ep) => ep,
            Err(e) => {
                runtime.mark_disconnected(Some(format!("{e:#}")));
                return Err(e);
            }
        };

        // 2) 连接并跑会话。
        let mut tunables = Tunables::from_endpoint(&endpoint);
        let outcome = run_session(
            &endpoint,
            &mut tunables,
            &mut seen_events,
            &mut backoff,
            &mut had_connection,
            &cfg,
            &handler,
            bot_open_id.as_deref(),
            &runtime,
            &cancel,
        )
        .await;

        match outcome {
            Ok(SessionOutcome::Cancelled) => {
                runtime.mark_disconnected(None);
                return Ok(());
            }
            Ok(SessionOutcome::Disconnected(reason)) => {
                if had_connection {
                    runtime.bump_reconnects();
                }
                tracing::warn!(%reason, "feishu connector: connection lost, will reconnect");
                runtime.mark_disconnected(Some(reason));
            }
            Err(e) => {
                if had_connection {
                    runtime.bump_reconnects();
                }
                let msg = format!("{e:#}");
                tracing::warn!(error = %msg, "feishu connector: connection error, will reconnect");
                runtime.mark_disconnected(Some(msg));
            }
        }

        // 3) 指数退避（1s→60s；成功连接后重置为 1s）。
        let wait = backoff;
        backoff = (backoff * 2).min(MAX_BACKOFF);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                runtime.mark_disconnected(None);
                return Ok(());
            }
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    endpoint: &FeishuEndpoint,
    tunables: &mut Tunables,
    seen_events: &mut DedupeRing,
    backoff: &mut Duration,
    had_connection: &mut bool,
    cfg: &FeishuClientConfig,
    handler: &Arc<dyn FeishuEventHandler>,
    bot_open_id: Option<&str>,
    runtime: &Arc<ConnectorRuntimeState>,
    cancel: &CancellationToken,
) -> anyhow::Result<SessionOutcome> {
    let (ws, _resp) = tokio_tungstenite::connect_async(endpoint.url.as_str())
        .await
        .with_context(|| format!("feishu ws connect failed: {}", endpoint.url))?;

    *backoff = MIN_BACKOFF;
    *had_connection = true;
    runtime.mark_connected();
    handler.on_connected();
    tracing::info!(
        service_id = endpoint.service_id,
        ping_secs = tunables.ping_interval.as_secs(),
        "feishu connector: long connection established"
    );

    let (mut sink, mut read) = ws.split();
    let device_id = query_param(&endpoint.url, "device_id");
    let mut processor = EventProcessor::new(
        handler,
        runtime,
        bot_open_id,
        cfg.split_packet_ttl,
        seen_events,
    );

    let mut read_timeout = read_timeout_for(tunables.ping_interval);
    let mut read_deadline = tokio::time::Instant::now() + read_timeout;
    let mut next_ping = tokio::time::Instant::now() + tunables.ping_interval;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(SessionOutcome::Cancelled),
            _ = tokio::time::sleep_until(next_ping) => {
                let ping = ping_frame(endpoint, device_id.as_deref());
                sink.send(Message::Binary(ping.encode()))
                    .await
                    .context("feishu: send ping frame")?;
                next_ping = tokio::time::Instant::now() + tunables.ping_interval;
            }
            _ = tokio::time::sleep_until(read_deadline) => {
                return Ok(SessionOutcome::Disconnected(format!(
                    "feishu: no frame for {read_timeout:?} (read timeout)"
                )));
            }
            msg = read.next() => {
                let Some(msg) = msg else {
                    return Ok(SessionOutcome::Disconnected(
                        "feishu: ws stream ended".to_string(),
                    ));
                };
                let msg = msg.context("feishu: ws read error")?;
                // 任何入站帧都推进读超时看门狗。
                read_deadline = tokio::time::Instant::now() + read_timeout;
                let bytes = match msg {
                    Message::Binary(bytes) => bytes,
                    Message::Text(text) => text.into_bytes(),
                    Message::Close(_) => {
                        return Ok(SessionOutcome::Disconnected(
                            "feishu: server closed the connection".to_string(),
                        ));
                    }
                    _ => continue,
                };
                let frame = match Frame::decode(&bytes) {
                    Ok(frame) => frame,
                    Err(e) => {
                        tracing::warn!(error = %e, "feishu connector: undecodable frame, skipping");
                        continue;
                    }
                };
                let received_at = Instant::now();
                match frame.method {
                    METHOD_CONTROL => {
                        if let Some(update) = control_update(&frame) {
                            if let Some(secs) = update.ping_interval_secs {
                                tunables.ping_interval =
                                    Duration::from_secs(clamp_interval_secs(secs));
                                let now = tokio::time::Instant::now();
                                next_ping = now + tunables.ping_interval;
                                read_timeout = read_timeout_for(tunables.ping_interval);
                                read_deadline = now + read_timeout;
                            }
                            if let Some(secs) = update.reconnect_interval_secs {
                                tunables.reconnect_interval =
                                    Duration::from_secs(clamp_interval_secs(secs));
                            }
                            tracing::debug!(
                                ping_secs = tunables.ping_interval.as_secs(),
                                reconnect_secs = tunables.reconnect_interval.as_secs(),
                                "feishu connector: client config updated by pong"
                            );
                        }
                    }
                    METHOD_DATA => {
                        let ack_data = processor.handle_data_frame(&frame);
                        send_ack(&mut sink, frame, ack_data, received_at).await?;
                    }
                    other => {
                        tracing::warn!(method = other, "feishu connector: unknown frame method, skipping");
                    }
                }
            }
        }
    }
}

/// 回写 ACK：**在收到的原帧上**改 payload 并追加 `biz_rt`（保留 seq_id/log_id/
/// service/method 与原有 headers），因为平台按这组 id 关联请求。
async fn send_ack(
    sink: &mut WsSink,
    mut frame: Frame,
    data: serde_json::Value,
    received_at: Instant,
) -> anyhow::Result<()> {
    // 与官方 SDK 一致：ACK 的 `data` 是 base64 编码的 JSON 字符串（不是嵌套对象）。
    // Go SDK 用 `Data []byte` 由 json.Marshal 自动转 base64；Python SDK 显式
    // base64.b64encode(JSON.marshal(result))。直接放对象会让客户端解析失败、点击报错。
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(serde_json::to_vec(&data).context("feishu: serialize ack data")?);
    let body = serde_json::json!({"code": 200, "headers": {}, "data": encoded});
    frame.payload = serde_json::to_vec(&body).context("feishu: serialize ack payload")?;
    frame.set_header("biz_rt", received_at.elapsed().as_millis().to_string());
    sink.send(Message::Binary(frame.encode()))
        .await
        .context("feishu: send ack frame")
}

fn read_timeout_for(ping_interval: Duration) -> Duration {
    ping_interval
        .saturating_mul(2)
        .saturating_add(READ_TIMEOUT_SLACK)
}

fn ping_frame(endpoint: &FeishuEndpoint, device_id: Option<&str>) -> Frame {
    let mut headers = vec![Header {
        key: "type".into(),
        value: "ping".into(),
    }];
    if let Some(id) = device_id.filter(|d| !d.is_empty()) {
        headers.push(Header {
            key: "device_id".into(),
            value: id.to_string(),
        });
    }
    Frame {
        method: METHOD_CONTROL,
        service: endpoint.service_id,
        headers,
        ..Default::default()
    }
}

/// 处理 Control 帧：只认 `type=pong`，payload 是 `ClientConfig` JSON 时提取动态更新。
fn control_update(frame: &Frame) -> Option<ServerUpdate> {
    match frame.header("type") {
        Some("pong") => {}
        other => {
            tracing::debug!(kind = ?other, "feishu connector: control frame ignored");
            return None;
        }
    }
    if frame.payload.is_empty() {
        return None;
    }
    match serde_json::from_slice::<serde_json::Value>(&frame.payload) {
        Ok(value) => Some(ServerUpdate {
            ping_interval_secs: value
                .get("PingInterval")
                .and_then(|v| v.as_u64())
                .filter(|s| *s > 0),
            reconnect_interval_secs: value
                .get("ReconnectInterval")
                .and_then(|v| v.as_u64())
                .filter(|s| *s > 0),
        }),
        Err(e) => {
            tracing::warn!(error = %e, "feishu connector: pong payload is not JSON");
            None
        }
    }
}

/// `event_id` 去重环（FIFO 淘汰）。
#[derive(Default)]
struct DedupeRing {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl DedupeRing {
    /// 首次见到返回 `true`；重复返回 `false`。
    fn insert(&mut self, event_id: &str) -> bool {
        if event_id.is_empty() {
            return true;
        }
        if self.set.contains(event_id) {
            return false;
        }
        while self.order.len() >= EVENT_DEDUPE_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        self.order.push_back(event_id.to_string());
        self.set.insert(event_id.to_string());
        true
    }
}

/// 正在拼的分片包。
struct ChunkAssembly {
    sum: usize,
    parts: BTreeMap<usize, Vec<u8>>,
    first_seen: Instant,
}

/// 数据帧 payload 分发（拼包 / 去重 / 路由 / ACK data 组装）。
struct EventProcessor<'a> {
    handler: &'a Arc<dyn FeishuEventHandler>,
    runtime: &'a Arc<ConnectorRuntimeState>,
    bot_open_id: Option<&'a str>,
    split_packet_ttl: Duration,
    chunks: HashMap<String, ChunkAssembly>,
    /// 跨重连保留的 `event_id` 去重环（由 `run_connection_loop` 持有并借用）。
    seen_events: &'a mut DedupeRing,
}

impl<'a> EventProcessor<'a> {
    fn new(
        handler: &'a Arc<dyn FeishuEventHandler>,
        runtime: &'a Arc<ConnectorRuntimeState>,
        bot_open_id: Option<&'a str>,
        split_packet_ttl: Duration,
        seen_events: &'a mut DedupeRing,
    ) -> Self {
        Self {
            handler,
            runtime,
            bot_open_id,
            split_packet_ttl,
            chunks: HashMap::new(),
            seen_events,
        }
    }

    /// 处理一个 Data 帧，返回 ACK 的 `data` 字段。
    fn handle_data_frame(&mut self, frame: &Frame) -> serde_json::Value {
        let kind = frame.header("type").unwrap_or_default().to_string();
        let sum = frame
            .header("sum")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let seq = frame
            .header("seq")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1);
        let message_id = frame.header("message_id").unwrap_or_default().to_string();

        let payload = if sum > 1 {
            match self.push_chunk(frame, &message_id, sum, seq) {
                Some(bytes) => bytes,
                // 还在攒片，或该片已被丢弃：先 ACK 空 data，避免平台重推。
                None => return serde_json::json!({}),
            }
        } else {
            frame.payload.clone()
        };
        self.dispatch_payload(&payload, &kind)
    }

    /// 收一片；返回 `Some(合并后的完整 payload)` 表示到齐。
    fn push_chunk(
        &mut self,
        frame: &Frame,
        message_id: &str,
        sum: usize,
        seq: usize,
    ) -> Option<Vec<u8>> {
        let now = Instant::now();
        let ttl = self.split_packet_ttl;
        self.chunks.retain(|key, assembly| {
            let keep = now.duration_since(assembly.first_seen) < ttl;
            if !keep {
                tracing::warn!(
                    message_id = %key,
                    "feishu connector: dropping incomplete split packet after ttl"
                );
            }
            keep
        });

        let key = if message_id.is_empty() {
            frame.header("trace_id").unwrap_or_default().to_string()
        } else {
            message_id.to_string()
        };
        if key.is_empty() {
            tracing::warn!("feishu connector: split packet without message_id, dropping");
            return None;
        }

        let assembly = self
            .chunks
            .entry(key.clone())
            .or_insert_with(|| ChunkAssembly {
                sum,
                parts: BTreeMap::new(),
                first_seen: now,
            });
        if assembly.sum != sum {
            tracing::warn!(
                message_id = %key,
                expected = assembly.sum,
                got = sum,
                "feishu connector: split packet chunk count mismatch, resetting"
            );
            assembly.sum = sum;
            assembly.parts.clear();
            assembly.first_seen = now;
        }
        assembly.parts.insert(seq, frame.payload.clone());
        if assembly.parts.len() < assembly.sum {
            return None;
        }

        let assembly = self.chunks.remove(&key)?;
        let mut merged = Vec::new();
        // BTreeMap 按 seq 升序拼接。
        for (_, part) in assembly.parts {
            merged.extend_from_slice(&part);
        }
        Some(merged)
    }

    fn dispatch_payload(&mut self, payload: &[u8], kind: &str) -> serde_json::Value {
        let value: serde_json::Value = match serde_json::from_slice(payload) {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(error = %e, "feishu connector: frame payload is not JSON");
                return serde_json::json!({"ignored": "unsupported"});
            }
        };
        let event_type = value
            .pointer("/header/event_type")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if kind == "card" || event_type == "card.action.trigger" {
            return self.dispatch_card_action(&value);
        }
        match event_type {
            "im.message.receive_v1" => self.dispatch_message_event(&value),
            other => {
                tracing::debug!(event_type = other, "feishu connector: event ignored");
                serde_json::json!({})
            }
        }
    }

    fn dispatch_message_event(&mut self, value: &serde_json::Value) -> serde_json::Value {
        let inbound = match parse_message_event(value, self.bot_open_id) {
            Ok(inbound) => inbound,
            Err(e) => {
                tracing::warn!(error = %e, "feishu connector: unsupported message event, acking anyway");
                self.handler.on_unsupported(value);
                return serde_json::json!({"ignored": "unsupported"});
            }
        };
        if !self.seen_events.insert(&inbound.event_id) {
            tracing::debug!(
                event_id = %inbound.event_id,
                "feishu connector: duplicate event, acking without dispatching"
            );
            return serde_json::json!({});
        }
        self.runtime.touch_event();
        self.handler
            .on_message(inbound)
            .unwrap_or_else(|| serde_json::json!({}))
    }

    fn dispatch_card_action(&mut self, value: &serde_json::Value) -> serde_json::Value {
        let action = match parse_card_action(value) {
            Ok(action) => action,
            Err(e) => {
                tracing::warn!(error = %e, "feishu connector: unusable card action, acking anyway");
                self.handler.on_unsupported(value);
                return serde_json::json!({"ignored": "unsupported"});
            }
        };
        self.runtime.touch_event();
        let default = card_action_ack_data(&action);
        self.handler
            .on_card_action(action, value)
            .unwrap_or(default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ACK 的 `data` 是 base64 字符串：解码回 JSON 便于断言。
    fn decode_ack_data(payload: &serde_json::Value) -> serde_json::Value {
        let encoded = payload["data"]
            .as_str()
            .expect("ACK data is a base64 string");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("ACK data is valid base64");
        serde_json::from_slice(&bytes).expect("ACK data decodes to JSON")
    }
    use crate::daemon::connectors::feishu::proto::Header;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct RecordingHandler {
        messages: Mutex<Vec<FeishuInbound>>,
        actions: Mutex<Vec<FeishuCardAction>>,
        unsupported: AtomicUsize,
        connected: AtomicUsize,
    }

    impl FeishuEventHandler for RecordingHandler {
        fn on_message(&self, msg: FeishuInbound) -> Option<serde_json::Value> {
            self.messages.lock().unwrap().push(msg);
            None
        }

        fn on_card_action(
            &self,
            action: FeishuCardAction,
            _raw: &serde_json::Value,
        ) -> Option<serde_json::Value> {
            self.actions.lock().unwrap().push(action);
            None
        }

        fn on_unsupported(&self, _raw: &serde_json::Value) {
            self.unsupported.fetch_add(1, Ordering::SeqCst);
        }

        fn on_connected(&self) {
            self.connected.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 假 WSS 服务器：接受连接、下发帧、记录收到的帧。
    #[derive(Default)]
    struct FakeWssState {
        writer: Mutex<Option<mpsc::UnboundedSender<Message>>>,
        received: Mutex<Vec<Frame>>,
        connections: AtomicUsize,
    }

    impl FakeWssState {
        async fn push_frame(&self, frame: Frame) {
            let tx = self
                .wait_writer(Duration::from_secs(5))
                .await
                .expect("client connects within 5s");
            tx.send(Message::Binary(frame.encode())).ok();
        }

        /// 下发一条原始 WebSocket 消息（构造畸形帧用）。
        async fn push_raw(&self, msg: Message) {
            let tx = self
                .wait_writer(Duration::from_secs(5))
                .await
                .expect("client connects within 5s");
            tx.send(msg).ok();
        }

        async fn wait_writer(&self, timeout: Duration) -> Option<mpsc::UnboundedSender<Message>> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(tx) = self.writer.lock().unwrap().clone() {
                    return Some(tx);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        /// 服务端主动关闭当前连接（监听仍在，允许客户端重连）。
        async fn close_connection(&self) {
            if let Some(tx) = self.writer.lock().unwrap().take() {
                let _ = tx.send(Message::Close(None));
            }
        }

        /// 取客户端发来的下一帧（最多等 5s）。
        async fn next_client_frame(&self) -> Option<Frame> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(frame) = self.received.lock().unwrap().pop() {
                    return Some(frame);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// 起一个本地假 WSS（明文 ws）：返回 (连接的 URL, 服务端状态)。
    async fn spawn_fake_wss() -> (String, Arc<FakeWssState>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(FakeWssState::default());
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let st = st.clone();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let (mut write, mut read) = ws.split();
                    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
                    *st.writer.lock().unwrap() = Some(tx);
                    st.connections.fetch_add(1, Ordering::SeqCst);
                    let writer_task = tokio::spawn(async move {
                        while let Some(msg) = rx.recv().await {
                            if write.send(msg).await.is_err() {
                                break;
                            }
                        }
                    });
                    while let Some(Ok(msg)) = read.next().await {
                        match msg {
                            Message::Binary(bytes) => {
                                if let Ok(frame) = Frame::decode(&bytes) {
                                    st.received.lock().unwrap().push(frame);
                                }
                            }
                            Message::Text(text) => {
                                if let Ok(frame) = Frame::decode(text.as_bytes()) {
                                    st.received.lock().unwrap().push(frame);
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    writer_task.abort();
                });
            }
        });
        (format!("ws://{addr}/ws?device_id=d1&service_id=11"), state)
    }

    /// 假 HTTP 握手端点：返回指向 `ws_url` 的握手响应。
    async fn fake_http(ws_url: String, ping_interval_secs: u64) -> String {
        use axum::response::IntoResponse;
        let ws_url = Arc::new(ws_url);
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let ws_url = ws_url.clone();
            async move {
                let path = req.uri().path().to_string();
                let json = match path.as_str() {
                    "/callback/ws/endpoint" => serde_json::json!({
                        "code": 0,
                        "msg": "",
                        "data": {
                            "URL": *ws_url,
                            "ClientConfig": {
                                "ReconnectCount": -1,
                                "ReconnectInterval": 1,
                                "ReconnectNonce": 0,
                                "PingInterval": ping_interval_secs
                            }
                        }
                    }),
                    "/open-apis/auth/v3/tenant_access_token/internal" => serde_json::json!({
                        "code": 0, "tenant_access_token": "t-1", "expire": 7200
                    }),
                    "/open-apis/bot/v3/info" => serde_json::json!({
                        "code": 0, "bot": { "open_id": "ou_bot" }
                    }),
                    _ => serde_json::json!({"code": 404}),
                };
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "application/json".to_string(),
                    )],
                    json.to_string(),
                )
                    .into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    /// 假 HTTP：所有请求都回同一个 JSON（用于握手失败场景）。
    async fn fake_http_always(json: serde_json::Value) -> String {
        use axum::response::IntoResponse;
        let body = Arc::new(json.to_string());
        let app = axum::Router::new().fallback(move |_req: axum::extract::Request| {
            let body = body.clone();
            async move {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "application/json".to_string(),
                    )],
                    (*body).clone(),
                )
                    .into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn cfg() -> FeishuClientConfig {
        FeishuClientConfig {
            app_id: "app".into(),
            app_secret: "secret".into(),
            api_base: None,
            bot_open_id: Some("ou_bot".into()),
            split_packet_ttl: Duration::from_millis(500),
        }
    }

    fn ping_pong_frame() -> Frame {
        Frame {
            method: METHOD_CONTROL,
            service: 11,
            headers: vec![Header {
                key: "type".into(),
                value: "pong".into(),
            }],
            ..Default::default()
        }
    }

    fn message_event_value(message_id: &str, open_id: &str, chat_id: &str) -> serde_json::Value {
        serde_json::json!({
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
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": "{\"text\":\"修复登录 bug\"}",
                    "mentions": []
                }
            }
        })
    }

    fn data_frame_with_payload(
        message_id: &str,
        kind: &str,
        payload: Vec<u8>,
        sum: usize,
        seq: usize,
    ) -> Frame {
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
                    value: sum.to_string(),
                },
                Header {
                    key: "seq".into(),
                    value: seq.to_string(),
                },
                Header {
                    key: "trace_id".into(),
                    value: "trace-1".into(),
                },
            ],
            payload_encoding: "json".into(),
            payload_type: kind.into(),
            payload,
            ..Default::default()
        }
    }

    fn message_frame(message_id: &str, open_id: &str, chat_id: &str) -> Frame {
        let payload = message_event_value(message_id, open_id, chat_id);
        data_frame_with_payload(
            message_id,
            "event",
            serde_json::to_vec(&payload).unwrap(),
            1,
            1,
        )
    }

    fn card_action_frame(request_id: &str) -> Frame {
        let payload = serde_json::json!({
            "schema": "2.0",
            "header": {
                "event_id": format!("evt-card-{request_id}"),
                "event_type": "card.action.trigger"
            },
            "event": {
                "operator": { "open_id": "ou_alice" },
                "open_chat_id": "oc_dm",
                "open_message_id": "om_card_1",
                "action": { "value": { "request_id": request_id, "kind": "question", "value": "A" } }
            }
        });
        data_frame_with_payload(
            &format!("card-{request_id}"),
            "card",
            serde_json::to_vec(&payload).unwrap(),
            1,
            1,
        )
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !cond() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("condition not met within 5s");
    }

    #[tokio::test]
    async fn client_acks_data_frames_reports_events_and_counts_reconnects() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        server.push_frame(ping_pong_frame()).await;
        server
            .push_frame(message_frame("om_1", "ou_alice", "oc_dm"))
            .await;
        wait_until(|| !recorder.messages.lock().unwrap().is_empty()).await;
        assert_eq!(
            recorder.messages.lock().unwrap()[0].message.text,
            "修复登录 bug"
        );
        assert!(runtime.connected.load(Ordering::SeqCst));
        assert_eq!(
            runtime.reconnects.load(Ordering::SeqCst),
            0,
            "首次连接不计入 reconnects"
        );
        assert_eq!(recorder.connected.load(Ordering::SeqCst), 1);

        // 2) 服务端收到 ACK：payload 是 {"code":200,"headers":{},"data":...} 且含 biz_rt
        let ack = server.next_client_frame().await.expect("ack frame");
        assert_eq!(ack.method, METHOD_DATA);
        assert_eq!(ack.seq_id, 1, "ACK 保留原 seq_id");
        assert_eq!(ack.log_id, 100, "ACK 保留原 log_id");
        assert_eq!(ack.service, 11);
        assert_eq!(ack.header("message_id"), Some("om_1"));
        assert_eq!(ack.header("trace_id"), Some("trace-1"));
        let ack_payload: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_payload["code"], 200);
        assert!(ack_payload["headers"].is_object());
        // ACK 的 data 是 base64 编码的 JSON 字符串（不是嵌套对象）——对齐官方 SDK。
        assert!(
            ack_payload["data"].is_string(),
            "ACK data must be a base64 string, got {}",
            ack_payload["data"]
        );
        assert!(ack.header("biz_rt").is_some());

        server.push_frame(card_action_frame("req-1")).await;
        wait_until(|| !recorder.actions.lock().unwrap().is_empty()).await;
        assert_eq!(
            recorder.actions.lock().unwrap()[0].action.request_id,
            "req-1"
        );

        // 3) 服务端关闭 → reconnects +1
        server.close_connection().await;
        wait_until(|| runtime.reconnects.load(Ordering::SeqCst) >= 1).await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(!runtime.connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn read_timeout_without_pong_triggers_a_reconnect() {
        let (url, server) = spawn_fake_wss().await;
        // ping_interval = 1s → 读超时 = 2*1 + 5 = 7s
        let base = fake_http(url, 1).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        // 客户端必须按 ping_interval 发 Control ping（服务端不回 pong）
        let ping = tokio::time::timeout(Duration::from_secs(5), server.next_client_frame())
            .await
            .expect("ping within 5s")
            .expect("ping frame");
        assert_eq!(ping.method, METHOD_CONTROL);
        assert_eq!(ping.header("type"), Some("ping"));
        assert_eq!(ping.service, 11);
        assert!(ping.payload.is_empty());

        // 读超时后判定断开 → 重连计数 +1
        tokio::time::timeout(Duration::from_secs(15), async {
            while runtime.reconnects.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("read timeout must trigger a reconnect");
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn chunked_data_frames_are_reassembled_by_message_id() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        let payload = serde_json::to_string(&message_event_value("om_chunk", "ou_alice", "oc_dm"))
            .unwrap()
            .into_bytes();
        let mid = payload.len() / 2;
        let (first, second) = payload.split_at(mid);
        server
            .push_frame(data_frame_with_payload(
                "om_chunk",
                "event",
                first.to_vec(),
                2,
                1,
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            recorder.messages.lock().unwrap().is_empty(),
            "分片未到齐不得投递"
        );
        server
            .push_frame(data_frame_with_payload(
                "om_chunk",
                "event",
                second.to_vec(),
                2,
                2,
            ))
            .await;
        wait_until(|| !recorder.messages.lock().unwrap().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(recorder.messages.lock().unwrap().len(), 1);
        assert_eq!(
            recorder.messages.lock().unwrap()[0].message.text,
            "修复登录 bug"
        );
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn incomplete_chunks_expire_after_the_split_packet_ttl() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let mut config = cfg();
        config.split_packet_ttl = Duration::from_millis(200);
        let task = tokio::spawn(run_connection_loop(
            http,
            config,
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        let payload = serde_json::to_string(&message_event_value("om_exp", "ou_alice", "oc_dm"))
            .unwrap()
            .into_bytes();
        let mid = payload.len() / 2;
        let (first, second) = payload.split_at(mid);
        server
            .push_frame(data_frame_with_payload(
                "om_exp",
                "event",
                first.to_vec(),
                2,
                1,
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        server
            .push_frame(data_frame_with_payload(
                "om_exp",
                "event",
                second.to_vec(),
                2,
                2,
            ))
            .await;
        // 缺片过期：后半片到来时前半片已被丢弃，不得拼成消息
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            recorder.messages.lock().unwrap().is_empty(),
            "过期分片必须被丢弃"
        );
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn duplicate_event_ids_only_trigger_the_handler_once() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        server
            .push_frame(message_frame("om_dup", "ou_alice", "oc_dm"))
            .await;
        wait_until(|| !recorder.messages.lock().unwrap().is_empty()).await;
        let _ = server.next_client_frame().await.expect("first ack");
        server
            .push_frame(message_frame("om_dup", "ou_alice", "oc_dm"))
            .await;
        let _ = server.next_client_frame().await.expect("duplicate ack");
        assert_eq!(
            recorder.messages.lock().unwrap().len(),
            1,
            "同一 event_id 只回调一次"
        );
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    /// 平台下发的 ping 间隔必须有上下界，否则 `ping_interval * 2` 会溢出 panic。
    #[test]
    fn ping_interval_is_clamped_from_below_and_above() {
        assert_eq!(clamp_interval_secs(0), 1);
        assert_eq!(clamp_interval_secs(1), 1);
        assert_eq!(clamp_interval_secs(90), 90);
        assert_eq!(clamp_interval_secs(600), 600);
        assert_eq!(clamp_interval_secs(u64::MAX), 600);
        // 极端 interval 也不能让 read_timeout 溢出
        let _ = read_timeout_for(Duration::from_secs(u64::MAX));
    }

    /// 去重环跨重连保留：服务端重连后重推同一 `event_id` 不得二次触发 handler。
    #[tokio::test]
    async fn duplicate_event_id_after_reconnect_is_still_deduped() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        server
            .push_frame(message_frame("om_reconn", "ou_alice", "oc_dm"))
            .await;
        wait_until(|| !recorder.messages.lock().unwrap().is_empty()).await;
        let _ = server.next_client_frame().await.expect("first ack");
        assert_eq!(recorder.messages.lock().unwrap().len(), 1);

        // 断开 → 客户端重连（connections 计数增加），再重推同一事件。
        server.close_connection().await;
        wait_until(|| runtime.reconnects.load(Ordering::SeqCst) >= 1).await;
        wait_until(|| server.connections.load(Ordering::SeqCst) >= 2).await;
        server
            .push_frame(message_frame("om_reconn", "ou_alice", "oc_dm"))
            .await;
        let _ = server.next_client_frame().await.expect("duplicate ack");
        assert_eq!(
            recorder.messages.lock().unwrap().len(),
            1,
            "重连后重推同一 event_id 必须仍被去重"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn unsupported_message_type_is_acked_and_reported() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        let mut payload = message_event_value("om_img", "ou_alice", "oc_dm");
        payload["event"]["message"]["message_type"] = serde_json::json!("image");
        server
            .push_frame(data_frame_with_payload(
                "om_img",
                "event",
                serde_json::to_vec(&payload).unwrap(),
                1,
                1,
            ))
            .await;
        wait_until(|| recorder.unsupported.load(Ordering::SeqCst) == 1).await;
        assert!(recorder.messages.lock().unwrap().is_empty());
        let ack = server.next_client_frame().await.expect("ack frame");
        let ack_payload: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_payload["code"], 200);
        let ack_data = decode_ack_data(&ack_payload);
        assert_eq!(ack_data["ignored"], "unsupported");
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn handshake_failure_returns_err_without_retrying() {
        let base = fake_http_always(serde_json::json!({
            "code": 1000040343i64,
            "msg": "internal error"
        }))
        .await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            run_connection_loop(http, cfg(), recorder, runtime.clone(), cancel),
        )
        .await
        .expect("must return promptly, not retry forever")
        .expect_err("handshake failure is an error");
        assert!(format!("{err:#}").contains("1000040343"));
        assert_eq!(runtime.reconnects.load(Ordering::SeqCst), 0);
        assert!(!runtime.connected.load(Ordering::SeqCst));
        assert!(runtime.last_error.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn cancel_before_start_returns_ok_without_connecting() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            run_connection_loop(http, cfg(), recorder.clone(), runtime.clone(), cancel),
        )
        .await
        .expect("cancel must return promptly");
        assert!(res.is_ok());
        assert_eq!(server.connections.load(Ordering::SeqCst), 0);
        assert!(!runtime.connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn malformed_frames_are_logged_and_skipped_without_ending_the_loop() {
        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let recorder = Arc::new(RecordingHandler::default());
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            recorder.clone(),
            runtime.clone(),
            cancel.clone(),
        ));

        // 1) 不是合法 protobuf 的二进制帧
        server
            .push_raw(Message::Binary(vec![0xff, 0xff, 0xff]))
            .await;
        // 2) 帧可解，但 payload 不是 JSON
        server
            .push_frame(data_frame_with_payload(
                "om_bad_json",
                "event",
                b"not-json".to_vec(),
                1,
                1,
            ))
            .await;
        let _ = server.next_client_frame().await.expect("ack for bad json");
        // 3) 连接仍然存活：后续正常事件必须照常投递
        server
            .push_frame(message_frame("om_after", "ou_alice", "oc_dm"))
            .await;
        wait_until(|| !recorder.messages.lock().unwrap().is_empty()).await;
        assert_eq!(
            recorder.messages.lock().unwrap()[0]
                .message
                .message_id
                .as_deref(),
            Some("om_after")
        );
        assert!(runtime.connected.load(Ordering::SeqCst));
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn handler_supplied_ack_data_replaces_the_default_for_card_actions() {
        struct AckHandler;
        impl FeishuEventHandler for AckHandler {
            fn on_card_action(
                &self,
                _action: FeishuCardAction,
                _raw: &serde_json::Value,
            ) -> Option<serde_json::Value> {
                Some(serde_json::json!({"toast": {"type": "success", "content": "已回答：A"}}))
            }
        }

        let (url, server) = spawn_fake_wss().await;
        let base = fake_http(url, 15).await;
        let http = Arc::new(FeishuHttp::with_base(base));
        let runtime = Arc::new(ConnectorRuntimeState::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_connection_loop(
            http,
            cfg(),
            Arc::new(AckHandler),
            runtime.clone(),
            cancel.clone(),
        ));

        server.push_frame(card_action_frame("req-ack")).await;
        let ack = server.next_client_frame().await.expect("ack frame");
        let payload: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(payload["code"], 200);
        let data = decode_ack_data(&payload);
        assert_eq!(data["toast"]["type"], "success");
        assert_eq!(data["toast"]["content"], "已回答：A");
        assert!(ack.header("biz_rt").is_some());
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }
}
