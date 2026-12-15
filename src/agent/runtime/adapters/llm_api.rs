//! [`LlmPort`] backed by in-process [`ApiClient`].

use crate::agent::runtime::error::RuntimeError;
use crate::agent::runtime::ports::{ChatCompletion, LlmPort};
use crate::api::{ApiClient, ChatMessage, ToolDefinition};
use crate::utils::http::{format_anyhow_error_chain, format_error_chain};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use std::sync::Arc;

/// Direct provider access (CLI headless, tests, optional in-process daemon).
#[derive(Clone)]
pub struct ApiLlmPort {
    client: ApiClient,
}

impl ApiLlmPort {
    pub fn new(client: ApiClient) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &ApiClient {
        &self.client
    }
}

#[async_trait]
impl LlmPort for ApiLlmPort {
    async fn open_chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Option<Vec<ToolDefinition>>,
        _max_tokens: Option<usize>,
        _plan_mode: Option<bool>,
    ) -> Result<BoxStream<'static, Result<Bytes, RuntimeError>>, RuntimeError> {
        let response = self
            .client
            .chat_stream(messages, tools)
            .await
            .map_err(|e| RuntimeError::from_stream_failure(format_anyhow_error_chain(&e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(RuntimeError::Stream(format!(
                "API error ({}): {}",
                status, body
            )));
        }

        let stream = response.bytes_stream().map(|item| {
            item.map_err(|e| RuntimeError::from_stream_failure(format_error_chain(&e)))
        });
        Ok(Box::pin(stream))
    }

    async fn chat_completion(
        &self,
        messages: Vec<ChatMessage>,
        tools: Option<Vec<ToolDefinition>>,
    ) -> Result<ChatCompletion, RuntimeError> {
        let response = self
            .client
            .chat(messages, tools)
            .await
            .map_err(|e| RuntimeError::Stream(e.to_string()))?;
        let choice = response
            .choices
            .into_iter()
            .next()
            .ok_or(RuntimeError::EmptyResponse)?;
        Ok(ChatCompletion {
            message: choice.message,
            finish_reason: choice.finish_reason.unwrap_or_default(),
            usage: response.usage,
            usage_recorded: response.usage_recorded,
        })
    }
}

/// Adapter that bridges the agent-layer [`LlmPort`] to the context-layer
/// [`MemoryReviewLlm`] trait, so `MemoryManager` can do tier-2 ambiguous-
/// relation review without `context/` depending on `agent/` (dependency
/// inversion: this adapter lives on the `agent/` side).
pub struct MemoryReviewAdapter {
    llm: Arc<dyn LlmPort>,
}

impl MemoryReviewAdapter {
    pub fn new(llm: Arc<dyn LlmPort>) -> Self {
        Self { llm }
    }
}

#[async_trait::async_trait]
impl crate::context::consolidation::MemoryReviewLlm for MemoryReviewAdapter {
    async fn ask(&self, system: &str, user: &str) -> anyhow::Result<String> {
        let messages = vec![
            ChatMessage::system(system.to_string()),
            ChatMessage::user(user.to_string()),
        ];
        let reply = self
            .llm
            .chat(messages, None)
            .await
            .map_err(|e| anyhow::anyhow!("memory review LLM call failed: {e}"))?;
        Ok(reply.content.unwrap_or_default())
    }
}
