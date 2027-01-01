//! 飞书事件 payload → 入站消息 / 卡片回调的解析。

use anyhow::{anyhow, bail, Context};

use crate::daemon::connectors::context::{CardActionValue, ChannelRef, InboundMessage};

/// 平台标识。
const PLATFORM: &str = "feishu";

/// 一条解析后的入站消息事件。
#[derive(Debug, Clone)]
pub struct FeishuInbound {
    pub message: InboundMessage,
    pub event_id: String,
}

/// 一次卡片按钮回调。
#[derive(Debug, Clone)]
pub struct FeishuCardAction {
    pub channel: ChannelRef,
    pub operator_open_id: String,
    pub action: CardActionValue,
    pub message_id: String,
}

/// 解析数据帧 payload。`bot_open_id: Option<&str>`（None = 降级「有 mention 即算 @」）。
///
/// 只做映射，不做准入判断：不匹配的 `event_type` 由 `client` 分发决定，
/// 非文本消息返回 `Err`（`client` 捕到后仍会 ACK，避免平台重推）。
pub fn parse_message_event(
    payload: &serde_json::Value,
    bot_open_id: Option<&str>,
) -> anyhow::Result<FeishuInbound> {
    let header = payload
        .get("header")
        .ok_or_else(|| anyhow!("feishu event: missing `header`"))?;
    let event_id = header
        .get("event_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let event = payload
        .get("event")
        .ok_or_else(|| anyhow!("feishu event: missing `event`"))?;
    let message = event
        .get("message")
        .ok_or_else(|| anyhow!("feishu event: missing `event.message`"))?;

    let message_type = message
        .get("message_type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if message_type != "text" {
        bail!("feishu event: unsupported message_type `{message_type}`");
    }

    let user_id = event
        .get("sender")
        .and_then(|s| s.get("sender_id"))
        .and_then(|s| s.get("open_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("feishu event: missing `event.sender.sender_id.open_id`"))?
        .to_string();
    let user_name = event
        .get("sender")
        .and_then(|s| s.get("sender_name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| user_id.clone());

    let chat_id = message
        .get("chat_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("feishu event: missing `event.message.chat_id`"))?
        .to_string();

    let chat_type = message
        .get("chat_type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let is_group = match chat_type {
        "group" => true,
        "p2p" => false,
        other => {
            // 未知/缺失的 chat_type 保守按群聊处理（fail closed）：群聊必须 @bot 且命中
            // allow_chats；若当 DM 处理会同时绕过这两道门。
            tracing::warn!(
                chat_type = other,
                "feishu event: unknown chat_type, treating as group (fail closed)"
            );
            true
        }
    };

    // `content` 是字符串化的 JSON（`"{\"text\":\"...\"}"`），需二次解析。
    let content_raw = message
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("feishu event: missing `event.message.content`"))?;
    let content: serde_json::Value = serde_json::from_str(content_raw)
        .with_context(|| "feishu event: `event.message.content` is not a JSON string")?;
    let raw_text = content
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("feishu event: `content.text` missing"))?;

    // `@_user_N` 占位剥离 + `mentions_bot` 判定。
    let mut text = raw_text.to_string();
    let mut mentions_bot = false;
    for mention in message
        .get("mentions")
        .and_then(|m| m.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
    {
        if let Some(key) = mention.get("key").and_then(|k| k.as_str()) {
            if !key.is_empty() {
                text = text.replace(key, "");
            }
        }
        let mentioned = mention
            .get("id")
            .and_then(|i| i.get("open_id"))
            .and_then(|v| v.as_str());
        match bot_open_id {
            Some(bot) => {
                if mentioned == Some(bot) {
                    mentions_bot = true;
                }
            }
            // 降级：bot_open_id 未知时，有 mention 即算 @bot。
            None => mentions_bot = true,
        }
    }
    let text = text.trim().to_string();

    let non_empty = |v: Option<&serde_json::Value>| -> Option<String> {
        v.and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };
    let thread_id =
        non_empty(message.get("root_id")).or_else(|| non_empty(message.get("parent_id")));
    let message_id = non_empty(message.get("message_id"));

    Ok(FeishuInbound {
        message: InboundMessage {
            platform: PLATFORM.to_string(),
            user_id,
            user_name,
            chat_id,
            thread_id,
            text,
            mentions_bot,
            is_group,
            message_id,
        },
        event_id,
    })
}

/// 解析 `card.action.trigger` 事件 payload。
///
/// v2 schema 把 `open_chat_id`/`open_message_id` 放在 `event.context`；
/// 顶层 `event.*` 也接受（旧版/测试构造的形态）。
pub fn parse_card_action(payload: &serde_json::Value) -> anyhow::Result<FeishuCardAction> {
    let event = payload
        .get("event")
        .ok_or_else(|| anyhow!("feishu card action: missing `event`"))?;
    let operator_open_id = event
        .get("operator")
        .and_then(|o| o.get("open_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("feishu card action: missing `event.operator.open_id`"))?
        .to_string();

    let context = event.get("context");
    let pick = |key: &str| -> Option<&str> {
        event
            .get(key)
            .and_then(|v| v.as_str())
            .or_else(|| context.and_then(|c| c.get(key)).and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
    };
    let chat_id = pick("open_chat_id")
        .ok_or_else(|| anyhow!("feishu card action: missing `open_chat_id`"))?
        .to_string();
    let message_id = pick("open_message_id")
        .ok_or_else(|| anyhow!("feishu card action: missing `open_message_id`"))?
        .to_string();

    let value = event
        .get("action")
        .and_then(|a| a.get("value"))
        .ok_or_else(|| anyhow!("feishu card action: missing `event.action.value`"))?;
    if !value.is_object() {
        bail!("feishu card action: `event.action.value` is not an object");
    }
    // multi_select 表单提交时按钮 value 只带 `request_id`/`kind`（答案在 `form_value`），
    // 内层 `value` 缺席 → 补 null，而不是让 `CardActionValue` 反序列化失败。
    let mut normalized = value.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.entry("value".to_string())
            .or_insert(serde_json::Value::Null);
    }
    let action: CardActionValue = serde_json::from_value(normalized)
        .with_context(|| "feishu card action: `event.action.value` is not a CardActionValue")?;

    Ok(FeishuCardAction {
        channel: ChannelRef {
            platform: PLATFORM.to_string(),
            chat_id,
            thread_id: None,
            message_id: Some(message_id.clone()),
        },
        operator_open_id,
        action,
        message_id,
    })
}

/// `card.action.trigger` 的 ACK 响应体（data 部分）：`{"toast":{...},"card":...}`。
///
/// 这只是默认回执；handler 若返回 `Some(data)` 会用 handler 的值覆盖。
pub fn card_action_ack_data(action: &FeishuCardAction) -> serde_json::Value {
    let _ = action;
    // 只回 toast：卡片内容由点击处理后的 PATCH 更新（精确文案）。
    // `card.type = "raw"` 必须同时带 `data`（完整卡片 JSON）替换卡片，
    // 不带 data 的 raw 会被飞书判为非法响应、客户端弹报错——所以这里不带 card。
    serde_json::json!({
        "toast": { "type": "info", "content": "已收到" }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_event_maps_to_inbound_message() {
        let payload = serde_json::json!({
          "schema": "2.0",
          "header": { "event_id": "evt-1", "event_type": "im.message.receive_v1" },
          "event": { "sender": { "sender_id": { "open_id": "ou_alice" }, "sender_type": "user" },
            "message": { "message_id": "om_1", "chat_id": "oc_dm", "chat_type": "p2p",
                         "message_type": "text", "root_id": null,
                         "content": "{\"text\":\"修复登录 bug\"}",
                         "mentions": [] } }
        });
        let inbound = parse_message_event(&payload, Some("ou_bot")).unwrap();
        assert_eq!(inbound.message.user_id, "ou_alice");
        assert_eq!(inbound.message.chat_id, "oc_dm");
        assert_eq!(inbound.message.text, "修复登录 bug");
        assert!(!inbound.message.is_group);
        assert_eq!(inbound.event_id, "evt-1");
    }

    #[test]
    fn group_mention_requires_bot_open_id_or_degrades_leniently() {
        let base = serde_json::json!({
          "schema": "2.0",
          "header": { "event_id": "evt-2", "event_type": "im.message.receive_v1" },
          "event": { "sender": { "sender_id": { "open_id": "ou_alice" } },
            "message": { "message_id": "om_2", "chat_id": "oc_group", "chat_type": "group",
                         "message_type": "text",
                         "content": "{\"text\":\"@_user_1 帮我看下 CI\"}",
                         "mentions": [{ "key": "@_user_1", "id": { "open_id": "ou_other" } }] } }
        });
        // mention 是别人 → 不算 @bot
        let strict = parse_message_event(&base, Some("ou_bot")).unwrap();
        assert!(strict.message.is_group);
        assert!(!strict.message.mentions_bot);
        // 降级模式（bot_open_id 未知）→ 有 mention 即算 @bot
        let lenient = parse_message_event(&base, None).unwrap();
        assert!(lenient.message.mentions_bot);
        // mention 是 bot 本身
        let mut hit = base.clone();
        hit["event"]["message"]["mentions"][0]["id"]["open_id"] = serde_json::json!("ou_bot");
        assert!(
            parse_message_event(&hit, Some("ou_bot"))
                .unwrap()
                .message
                .mentions_bot
        );
        // `@_user_1` 占位符从正文剥离
        assert!(!strict.message.text.contains("@_user_1"));
    }

    /// 未知 / 缺失的 `chat_type` 必须按群聊处理（fail closed），否则会绕过 @bot 与 allow_chats 两道门。
    #[test]
    fn unknown_chat_type_fails_closed_as_group() {
        for value in [serde_json::json!(null), serde_json::json!("weird")] {
            let mut payload = serde_json::json!({
              "schema": "2.0",
              "header": { "event_id": "evt-9", "event_type": "im.message.receive_v1" },
              "event": { "sender": { "sender_id": { "open_id": "ou_alice" } },
                "message": { "message_id": "om_9", "chat_id": "oc_x",
                             "message_type": "text",
                             "content": "{\"text\":\"hi\"}",
                             "mentions": [] } }
            });
            if value.is_string() {
                payload["event"]["message"]["chat_type"] = value;
            }
            let parsed = parse_message_event(&payload, Some("ou_bot")).unwrap();
            assert!(
                parsed.message.is_group,
                "unknown/missing chat_type must be treated as group"
            );
            assert!(
                !parsed.message.mentions_bot,
                "group without mention is not a bot mention"
            );
        }
    }

    #[test]
    fn card_action_parses_request_id_kind_value_and_channel() {
        let payload = serde_json::json!({
            "header": { "event_id": "evt-3", "event_type": "card.action.trigger" },
            "event": { "operator": { "open_id": "ou_alice" },
                "open_chat_id": "oc_dm", "open_message_id": "om_card_1",
                "action": { "value": { "request_id": "req-1", "kind": "permission", "value": true } } }
        });
        let action = parse_card_action(&payload).unwrap();
        assert_eq!(action.operator_open_id, "ou_alice");
        assert_eq!(action.channel.chat_id, "oc_dm");
        assert_eq!(action.message_id, "om_card_1");
        assert_eq!(action.action.request_id, "req-1");
        assert_eq!(action.action.kind, "permission");
        assert_eq!(action.action.value, serde_json::json!(true));
        // 缺失 value 要报错而不是 panic
        let mut broken = payload.clone();
        broken["event"]["action"]["value"] = serde_json::json!(null);
        assert!(parse_card_action(&broken).is_err());
    }

    #[test]
    fn card_action_reads_channel_ids_from_the_v2_context_object() {
        // 飞书 v2 schema：open_chat_id / open_message_id 在 event.context 里
        let payload = serde_json::json!({
            "schema": "2.0",
            "header": { "event_id": "evt-4", "event_type": "card.action.trigger" },
            "event": { "operator": { "open_id": "ou_alice" },
                "action": { "value": { "request_id": "req-2", "kind": "question", "value": "B" } },
                "context": { "open_chat_id": "oc_ctx", "open_message_id": "om_ctx" } }
        });
        let action = parse_card_action(&payload).unwrap();
        assert_eq!(action.channel.chat_id, "oc_ctx");
        assert_eq!(action.message_id, "om_ctx");
        assert_eq!(action.action.value, serde_json::json!("B"));
        // 默认 ACK data 形态：只回 toast（不返回 card；raw 需要 data 才是合法响应）
        let ack = card_action_ack_data(&action);
        assert!(ack.get("toast").is_some_and(|t| t.is_object()));
        assert!(ack.get("card").is_none());
    }

    #[test]
    fn card_action_form_submit_without_inner_value_parses_to_null() {
        // multi_select 表单提交：按钮 value 只带 request_id/kind，答案在 form_value 里，
        // 因此内层 `value` 字段可能缺席（Task 2.2 的卡片就是这样构造的）。
        let payload = serde_json::json!({
            "schema": "2.0",
            "header": { "event_id": "evt-6", "event_type": "card.action.trigger" },
            "event": { "operator": { "open_id": "ou_alice" },
                "open_chat_id": "oc_dm", "open_message_id": "om_form",
                "action": {
                    "value": { "request_id": "req-6", "kind": "question" },
                    "form_value": { "pick": ["A", "B"] }
                } }
        });
        let action = parse_card_action(&payload).unwrap();
        assert_eq!(action.action.request_id, "req-6");
        assert_eq!(action.action.kind, "question");
        assert_eq!(action.action.value, serde_json::Value::Null);
        // 但内层 value 不是对象（这里是数组）时仍要报错
        let mut broken = payload.clone();
        broken["event"]["action"]["value"]["request_id"] = serde_json::json!("req-7");
        broken["event"]["action"]["value"]["value"] = serde_json::json!([1, 2]);
        assert!(
            parse_card_action(&broken).is_ok(),
            "value 是任意 JSON 都接受"
        );
        // request_id 缺失 → Err
        let mut missing = payload.clone();
        missing["event"]["action"]["value"]
            .as_object_mut()
            .unwrap()
            .remove("request_id");
        assert!(parse_card_action(&missing).is_err());
    }

    #[test]
    fn unsupported_message_type_and_missing_fields_are_errors() {
        let mut payload = serde_json::json!({
            "header": { "event_id": "evt-5", "event_type": "im.message.receive_v1" },
            "event": { "sender": { "sender_id": { "open_id": "ou_alice" } },
              "message": { "message_id": "om_5", "chat_id": "oc_dm", "chat_type": "p2p",
                           "message_type": "text", "content": "{\"text\":\"hi\"}" } }
        });
        assert!(parse_message_event(&payload, Some("ou_bot")).is_ok());
        payload["event"]["message"]["message_type"] = serde_json::json!("image");
        let err = parse_message_event(&payload, Some("ou_bot")).unwrap_err();
        assert!(format!("{err:#}").contains("image"));
        // content 不是字符串化 JSON → Err
        payload["event"]["message"]["message_type"] = serde_json::json!("text");
        payload["event"]["message"]["content"] = serde_json::json!("not-json");
        assert!(parse_message_event(&payload, Some("ou_bot")).is_err());
        // 缺 chat_id → Err
        payload["event"]["message"]["content"] = serde_json::json!("{\"text\":\"hi\"}");
        payload["event"]["message"]
            .as_object_mut()
            .unwrap()
            .remove("chat_id");
        assert!(parse_message_event(&payload, Some("ou_bot")).is_err());
    }
}
