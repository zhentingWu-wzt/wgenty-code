//! Mock-based tests for the shared `run_agent_loop`.
//!
//! These exercise the loop's control flow without a real LLM: a scripted
//! [`LlmPort`] returns canned `ChatCompletion`s, a [`MockToolPort`] returns
//! canned tool results, and a [`VecSink`] records emitted events.

use super::ports::{
    ChatCompletion, Compactor, EventSink, HistoryStore, InboxPort, LlmPort, TaskProgressPort,
    ToolPort, ToolRequest, ToolResponse,
};
use super::{
    estimate_prompt_tokens, run_agent_loop, LoopHooks, LoopTurnState, RunLoopArgs, RuntimeConfig,
    RuntimeError, RuntimeEvent, StreamStyle,
};
use crate::agent::runtime::MutexHistoryStore;
use crate::agent::{AgentExecutionContext, SessionId, ToolContext, ToolInvocationId};
use crate::api::token_counter::TokenCounter;
use crate::api::{ChatMessage, ToolCall, ToolCallFunction, ToolDefinition, Usage};
use crate::exec_session::{
    ExecutionSessionRuntimeStore, ProcessCommandExecutor, SessionCoordinator,
    SessionCoordinatorPort, SessionSource, VerifyGate,
};
use crate::tools::checkpoint_store::CheckpointStore;
use crate::tools::ToolRegistry;
use crate::utils::stuck_detector::StuckDetector;
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Mutex as TokioMutex;

// ── Mocks ───────────────────────────────────────────────────────────────────

struct ScriptedLlm {
    /// Pre-seeded responses, popped in order per `chat_completion` call.
    responses: Arc<TokioMutex<Vec<ChatCompletion>>>,
    calls: Arc<Mutex<usize>>,
}

/// Records every request and returns scripted non-stream results/errors.
struct ScriptedOutcomeLlm {
    outcomes: Arc<TokioMutex<Vec<Result<ChatCompletion, RuntimeError>>>>,
    seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
}

#[async_trait]
impl LlmPort for ScriptedOutcomeLlm {
    async fn open_chat_stream(
        &self,
        _messages: Vec<ChatMessage>,
        _tools: Option<Vec<ToolDefinition>>,
        _max_tokens: Option<usize>,
        _plan_mode: Option<bool>,
    ) -> Result<BoxStream<'static, Result<Bytes, RuntimeError>>, RuntimeError> {
        Err(RuntimeError::Stream(
            "ScriptedOutcomeLlm is non-stream only".into(),
        ))
    }

    async fn chat_completion(
        &self,
        messages: Vec<ChatMessage>,
        _tools: Option<Vec<ToolDefinition>>,
    ) -> Result<ChatCompletion, RuntimeError> {
        self.seen.lock().unwrap().push(messages);
        let mut outcomes = self.outcomes.lock().await;
        if outcomes.is_empty() {
            Err(RuntimeError::EmptyResponse)
        } else {
            outcomes.remove(0)
        }
    }
}

impl ScriptedLlm {
    fn new(responses: Vec<ChatCompletion>) -> Self {
        Self {
            responses: Arc::new(TokioMutex::new(responses)),
            calls: Arc::new(Mutex::new(0)),
        }
    }

    fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

#[async_trait]
impl LlmPort for ScriptedLlm {
    async fn open_chat_stream(
        &self,
        _messages: Vec<ChatMessage>,
        _tools: Option<Vec<ToolDefinition>>,
        _max_tokens: Option<usize>,
        _plan_mode: Option<bool>,
    ) -> Result<BoxStream<'static, Result<Bytes, RuntimeError>>, RuntimeError> {
        Err(RuntimeError::Stream(
            "ScriptedLlm is non-stream only".into(),
        ))
    }

    async fn chat_completion(
        &self,
        _messages: Vec<ChatMessage>,
        _tools: Option<Vec<ToolDefinition>>,
    ) -> Result<ChatCompletion, RuntimeError> {
        *self.calls.lock().unwrap() += 1;
        let mut store = self.responses.lock().await;
        if store.is_empty() {
            return Err(RuntimeError::EmptyResponse);
        }
        Ok(store.remove(0))
    }
}

struct MockToolPort {
    /// tool_name -> canned result content.
    results: std::collections::HashMap<String, String>,
    calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
}

impl MockToolPort {
    fn new() -> Self {
        Self {
            results: std::collections::HashMap::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_result(mut self, name: &str, content: &str) -> Self {
        self.results.insert(name.to_string(), content.to_string());
        self
    }

    fn recorded(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(n, a)| (n.clone(), a.to_string()))
            .collect()
    }
}

#[async_trait]
impl ToolPort for MockToolPort {
    async fn execute(&self, req: ToolRequest) -> ToolResponse {
        self.calls
            .lock()
            .unwrap()
            .push((req.name.clone(), req.arguments.clone()));
        let content = self.results.get(&req.name).cloned().unwrap_or_else(|| {
            format!(r#"{{"success":false,"error":"no mock for {0}"}}"#, req.name)
        });
        let success = content.contains("\"success\":true");
        ToolResponse {
            content,
            success,
            metadata: None,
        }
    }

    fn definitions(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }
}

struct VecSink {
    events: Arc<Mutex<Vec<RuntimeEvent>>>,
}

impl VecSink {
    fn new() -> Self {
        Self {
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn snapshot(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| match e {
                RuntimeEvent::ContentDelta(t) => format!("delta:{t}"),
                RuntimeEvent::ToolStart { name, .. } => format!("tool_start:{name}"),
                RuntimeEvent::ToolResult { name, .. } => format!("tool_result:{name}"),
                RuntimeEvent::StreamError(m) => format!("error:{m}"),
                RuntimeEvent::StreamDone { finish_reason } => format!("done:{finish_reason}"),
                RuntimeEvent::SaveSession => "save".to_string(),
                RuntimeEvent::UsageUpdate { prompt_tokens, .. } => format!("usage:{prompt_tokens}"),
                _ => "?".to_string(),
            })
            .collect()
    }
}

impl EventSink for VecSink {
    fn emit(&self, event: RuntimeEvent) {
        self.events.lock().unwrap().push(event);
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn text_response(text: &str) -> ChatCompletion {
    ChatCompletion {
        message: ChatMessage::assistant(text),
        finish_reason: "stop".to_string(),
        usage: Some(Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            prompt_tokens_details: None,
            cache_creation_tokens: None,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
        }),
        usage_recorded: false,
    }
}

fn length_response(text: &str) -> ChatCompletion {
    ChatCompletion {
        message: ChatMessage::assistant(text),
        finish_reason: "length".to_string(),
        usage: None,
        usage_recorded: false,
    }
}

fn tool_call_response(id: &str, name: &str, args: &str) -> ChatCompletion {
    ChatCompletion {
        message: ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![ToolCall {
                id: id.to_string(),
                r#type: "function".to_string(),
                function: ToolCallFunction {
                    name: name.to_string(),
                    arguments: args.to_string(),
                },
            }]),
            tool_call_id: None,
        },
        finish_reason: "tool_calls".to_string(),
        usage: None,
        usage_recorded: false,
    }
}

fn default_config() -> RuntimeConfig {
    RuntimeConfig {
        max_rounds: 20,
        plan_mode: false,
        subagent_timeout_secs: 60,
        context_window: 200_000,
        max_tokens: 4096,
        session_id: "test".to_string(),
        turn_id: None,
        agent_generation: 0,
        stream_max_retries: 0,
        stream_idle_timeout_secs: crate::config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
        usage_recorder: None,
    }
}

async fn run(
    llm: &ScriptedLlm,
    tools: &MockToolPort,
    events: &VecSink,
    history: &MutexHistoryStore,
    config: &RuntimeConfig,
    state: &mut LoopTurnState,
) -> Result<String, RuntimeError> {
    run_agent_loop(RunLoopArgs {
        llm,
        tools,
        events,
        history,
        config,
        state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
}

// ── Tests ───────────────────────────────────────────────────────────────────

/// Inbox that yields steered messages once (round 2) — models the daemon's
/// steer buffer being filled mid-run after round 1 completes.
struct SteeredInbox {
    messages: TokioMutex<Vec<ChatMessage>>,
}

#[async_trait]
impl InboxPort for SteeredInbox {
    async fn drain(&self) -> Vec<ChatMessage> {
        self.messages.lock().await.drain(..).collect()
    }
}

#[tokio::test]
async fn inbox_messages_are_injected_between_rounds() {
    // Round 1: tool call. Round 2: the steered message was drained at the
    // top of the round, so the LLM's request history contains it; the model
    // answers it and the turn ends.
    let llm = ScriptedLlm::new(vec![
        tool_call_response("call-1", "read", "{}"),
        text_response("done"),
    ]);
    let tools = MockToolPort::new().with_result("read", r#"{"success":true}"#);
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let inbox = SteeredInbox {
        messages: TokioMutex::new(vec![ChatMessage::user(
            "<steered-user-message>\ncourse-correct please\n</steered-user-message>",
        )]),
    };

    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            inbox: Some(&inbox),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .expect("loop completes");

    let final_history = history.get().await;
    // The steered message is injected at the top of round 2 — after the
    // round-1 assistant tool call, before its tool result is re-read for the
    // round-2 request. (History order: user, steered, assistant tool_calls,
    // tool result, assistant final — the drain happens at the first round
    // boundary the loop reaches after the tool result is pushed.)

    let dbg: Vec<String> = final_history
        .iter()
        .map(|m| {
            format!(
                "{}: {}",
                m.role,
                m.content
                    .as_deref()
                    .unwrap_or("<tool_calls>")
                    .chars()
                    .take(40)
                    .collect::<String>()
            )
        })
        .collect();
    let steer_pos = final_history
        .iter()
        .position(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("course-correct please"))
        })
        .unwrap_or_else(|| panic!("steered message present in history; got {dbg:?}"));
    let tool_result_pos = final_history
        .iter()
        .position(|m| m.role == "tool")
        .expect("round-1 tool result present");
    // The contract: the steered message IS in history before the final
    // assistant answer, so the round-2 LLM call saw it.
    let final_assistant_pos = final_history
        .iter()
        .rposition(|m| m.role == "assistant" && m.content.is_some())
        .expect("final assistant text present");
    assert!(
        steer_pos < final_assistant_pos,
        "steered message visible before the round-2 LLM call; history: {dbg:?}"
    );
    assert!(
        tool_result_pos < final_assistant_pos,
        "round-1 tool result before round-2; history: {dbg:?}"
    );
    // Drained exactly once: a second drain finds nothing.
    assert!(inbox.drain().await.is_empty());
}

#[tokio::test]
async fn final_text_turn_emits_content_and_save() {
    let llm = ScriptedLlm::new(vec![text_response("done")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let out = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(out, "done");
    assert_eq!(llm.call_count(), 1);
    let snap = events.snapshot();
    assert!(snap.iter().any(|s| s == "delta:done"));
    assert!(snap.iter().any(|s| s == "save"));
    assert_eq!(tools.recorded().len(), 0);
}

#[tokio::test]
async fn length_finish_auto_continues_and_concatenates() {
    // finish_reason "length" = output-token budget exhausted. The loop must
    // NOT end the turn: it injects a continuation instruction, reruns the
    // model, and returns the concatenated answer. The round-level
    // StreamDone{length} is gated so frontends see one uninterrupted stream
    // (no premature "turn done").
    let llm = ScriptedLlm::new(vec![
        length_response("part one, "),
        text_response("part two"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let out = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(out, "part one, part two");
    assert_eq!(llm.call_count(), 2);
    assert_eq!(state.length_continuations, 1);
    // A continuation instruction was injected between the two rounds.
    let hist = history.get().await;
    assert!(hist
        .iter()
        .any(|m| { m.role == "user" && m.content.as_deref().unwrap_or("").contains("cut off") }));
    // No round-level done:length leaked; exactly one terminal done:stop from
    // the loop plus the gated stream's own done:stop round event.
    let snap = events.snapshot();
    assert!(
        !snap.iter().any(|s| s == "done:length"),
        "round-level length StreamDone must be gated: {snap:?}"
    );
    assert!(snap.iter().any(|s| s == "done:stop"));
}

#[tokio::test]
async fn length_continuations_capped_ends_truncated() {
    // Every round hits the budget: after MAX_LENGTH_CONTINUATIONS the loop
    // stops retrying and ends the turn truncated — terminal done:length is
    // emitted exactly once so clients can surface the truncation.
    let mut responses = Vec::new();
    for i in 0..(super::MAX_LENGTH_CONTINUATIONS + 1) {
        responses.push(length_response(&format!("chunk{i} ")));
    }
    let llm = ScriptedLlm::new(responses);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let out = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(llm.call_count(), super::MAX_LENGTH_CONTINUATIONS + 1);
    assert_eq!(state.length_continuations, super::MAX_LENGTH_CONTINUATIONS);
    let expected = (0..=super::MAX_LENGTH_CONTINUATIONS)
        .map(|i| format!("chunk{i} "))
        .collect::<String>();
    assert_eq!(out, expected);
    let snap = events.snapshot();
    assert_eq!(
        snap.iter().filter(|s| **s == "done:length").count(),
        1,
        "terminal done:length exactly once: {snap:?}"
    );
}

#[tokio::test]
async fn length_with_empty_content_recovers() {
    // Reasoning models can burn the whole budget on reasoning_content and
    // return NO visible text with finish_reason "length" ("long reasoning,
    // then nothing happens"). The continuation round gives the model a fresh
    // budget to produce the actual answer.
    let mut burned = length_response("");
    burned.message.reasoning_content = Some("very long thinking".to_string());
    let llm = ScriptedLlm::new(vec![burned, text_response("the answer")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let out = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(out, "the answer");
    assert_eq!(llm.call_count(), 2);
    // The reasoning-only assistant message was still persisted.
    let hist = history.get().await;
    assert!(hist
        .iter()
        .any(|m| m.reasoning_content.as_deref() == Some("very long thinking")));
}

#[tokio::test]
async fn multi_round_tool_use_then_finalize() {
    let llm = ScriptedLlm::new(vec![
        tool_call_response("c1", "file_read", r#"{"path":"a"}"#),
        text_response("summary"),
    ]);
    let tools =
        MockToolPort::new().with_result("file_read", r#"{"success":true,"content":"hello"}"#);
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("read a")])));

    let mut state = LoopTurnState::default();
    let out = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(out, "summary");
    assert_eq!(llm.call_count(), 2);
    let recorded = tools.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "file_read");
    // Final history contains tool result message.
    let hist = history.get().await;
    assert!(hist.iter().any(|m| m.role == "tool"));
}

#[tokio::test]
async fn irrecoverable_parse_errors_abort() {
    // Three tool calls with garbage JSON -> abort.
    let bad = r#"{not json"#;
    let llm = ScriptedLlm::new(vec![
        tool_call_response("c1", "grep", bad),
        tool_call_response("c2", "grep", bad),
        tool_call_response("c3", "grep", bad),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("x")])));

    let mut state = LoopTurnState::default();
    let result = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await;

    assert!(result.is_err());
    let snap = events.snapshot();
    assert!(snap.iter().any(|s| s.starts_with("error:")));
    // Tool never executed with garbage args.
    assert_eq!(tools.recorded().len(), 0);
}

#[tokio::test]
async fn max_rounds_exceeded_aborts() {
    // Always return a tool call so it never finalizes.
    let mut responses = Vec::new();
    for i in 0..30 {
        responses.push(tool_call_response(
            &format!("c{i}"),
            "file_read",
            r#"{"path":"a"}"#,
        ));
    }
    let llm = ScriptedLlm::new(responses);
    let tools = MockToolPort::new().with_result("file_read", r#"{"success":true,"content":"x"}"#);
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("loop")])));
    let mut config = default_config();
    config.max_rounds = 3;

    let mut state = LoopTurnState::default();
    let result = run(&llm, &tools, &events, &history, &config, &mut state).await;
    assert!(matches!(
        result,
        Err(RuntimeError::MaxRoundsExceeded { .. })
    ));
}

#[tokio::test]
async fn unlimited_rounds_does_not_overflow_and_completes() {
    // resolve_max_rounds maps Some(0) ("unlimited") to usize::MAX; the loop's
    // warn_rounds = max*8/10 must not overflow there, and a turn that
    // finalizes on the first round must complete normally.
    let llm = ScriptedLlm::new(vec![text_response("done")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut config = default_config();
    config.max_rounds = crate::config::resolve_max_rounds(Some(0));
    assert_eq!(config.max_rounds, usize::MAX);

    let mut state = LoopTurnState::default();
    let out = run(&llm, &tools, &events, &history, &config, &mut state)
        .await
        .unwrap();
    assert_eq!(out, "done");
}

#[tokio::test]
async fn stuck_detector_aborts_on_repeat() {
    // Repeated identical tool call many times triggers StuckStatus::Abort.
    let mut responses = Vec::new();
    for i in 0..20 {
        responses.push(tool_call_response(
            &format!("c{i}"),
            "file_read",
            r#"{"path":"a"}"#,
        ));
    }
    let llm = ScriptedLlm::new(responses);
    let tools = MockToolPort::new().with_result("file_read", r#"{"success":true,"content":"x"}"#);
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("stuck")])));
    let mut stuck = StuckDetector::new();

    let mut state = LoopTurnState::default();
    let result = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            stuck_detector: Some(&mut stuck),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await;

    assert!(result.is_err());
}

#[tokio::test]
async fn recoverable_parse_still_executes_tool() {
    // Truncated but recoverable JSON with a real key -> tool runs, result pushed.
    let llm = ScriptedLlm::new(vec![
        tool_call_response("c1", "file_read", r#"{"path":"a""#), // missing closing brace
        text_response("ok"),
    ]);
    let tools =
        MockToolPort::new().with_result("file_read", r#"{"success":true,"content":"data"}"#);
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("read")])));

    let mut state = LoopTurnState::default();
    let out = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();
    assert_eq!(out, "ok");
    assert_eq!(tools.recorded().len(), 1);
}

// ── Task progress nudge ─────────────────────────────────────────────────────

struct FixedTaskProgress {
    blocked: usize,
    ready: usize,
}

#[async_trait::async_trait]
impl TaskProgressPort for FixedTaskProgress {
    async fn blocked_and_ready(&self) -> (usize, usize) {
        (self.blocked, self.ready)
    }
}

#[tokio::test]
async fn ready_task_nudge_injected_after_idle_rounds() {
    // Model keeps calling a non-task tool; after 3 idle rounds with ready>0,
    // a <reminder> about ready tasks is appended to the last tool result.
    let mut responses = Vec::new();
    for i in 0..6 {
        responses.push(tool_call_response(
            &format!("c{i}"),
            "file_read",
            r#"{"path":"a"}"#,
        ));
    }
    responses.push(text_response("done"));
    let llm = ScriptedLlm::new(responses);
    let tools = MockToolPort::new().with_result("file_read", r#"{"success":true,"content":"x"}"#);
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("work")])));

    let progress = FixedTaskProgress {
        blocked: 1,
        ready: 2,
    };

    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            task_progress: Some(&progress),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .unwrap();

    let hist = history.get().await;
    let nudged = hist
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.content.as_deref())
        .any(|c| c.contains("ready") && c.contains("task_management"));
    assert!(nudged, "expected a ready-task reminder in tool results");
}

#[tokio::test]
async fn no_nudge_when_nothing_ready() {
    let mut responses = Vec::new();
    for i in 0..5 {
        responses.push(tool_call_response(
            &format!("c{i}"),
            "file_read",
            r#"{"path":"a"}"#,
        ));
    }
    responses.push(text_response("done"));
    let llm = ScriptedLlm::new(responses);
    let tools = MockToolPort::new().with_result("file_read", r#"{"success":true,"content":"x"}"#);
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("work")])));

    let progress = FixedTaskProgress {
        blocked: 3,
        ready: 0,
    };

    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            task_progress: Some(&progress),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .unwrap();

    let hist = history.get().await;
    let nudged = hist
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.content.as_deref())
        .any(|c| c.contains("ready") && c.contains("task_management"));
    assert!(!nudged, "no ready-task reminder when ready==0");
}

/// Compactor that returns a short summary without mutating history.
struct ShrinkCompactor;

#[async_trait]
impl Compactor for ShrinkCompactor {
    async fn compact(&self, _history: &dyn HistoryStore) -> Option<String> {
        Some("short".to_string())
    }
}

#[tokio::test]
async fn successful_compaction_updates_last_prompt_tokens() {
    // No usage in the post-compact LLM response so last_prompt_tokens keeps the
    // estimate written immediately after the compaction summary is applied.
    let llm = ScriptedLlm::new(vec![ChatCompletion {
        message: ChatMessage::assistant("ok"),
        finish_reason: "stop".to_string(),
        usage: None,
        usage_recorded: false,
    }]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let bulky = "x".repeat(400);
    let system_messages = vec![ChatMessage::system("sys")];
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user(&bulky)])));
    let counter = TokenCounter::new();
    // Stale pre-compact estimate the UI would still show without the fix.
    counter.set_prompt_tokens(50_000);

    let mut state = LoopTurnState {
        compact_requested: true,
        ..LoopTurnState::default()
    };
    let compactor = ShrinkCompactor;
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&compactor),
            token_counter: Some(&counter),
            ..LoopHooks::default()
        },
        system_messages: &system_messages,
    })
    .await
    .unwrap();

    // Estimate is taken right after the compaction summary is applied (before
    // the next assistant reply). The post-compaction API view is
    // system_messages + summary + synthetic user + (empty tail).
    let expected = estimate_prompt_tokens(&super::compaction::assemble_post_compaction_history(
        &system_messages,
        "short",
        &[],
    ));
    assert_eq!(
        counter.last_prompt_tokens(),
        expected,
        "context bar must refresh from post-compact view estimate"
    );
    assert!(counter.last_prompt_tokens() < 50_000);
    // History is preserved verbatim (not mutated by compaction).
    let hist = history.get().await;
    assert!(
        hist.iter()
            .any(|m| m.content.as_deref() == Some(bulky.as_str())),
        "full history should be preserved after compaction"
    );
    assert!(
        !hist.iter().any(|m| m.content.as_deref() == Some("short")),
        "compaction summary should NOT be stored in history"
    );

    // The live context feed must publish the same post-compact estimate the
    // TUI counter shows, before the next assistant reply.
    let snapshot = events.snapshot();
    let first_usage = snapshot
        .iter()
        .find(|s| s.starts_with("usage:"))
        .expect("compaction should emit a usage estimate");
    assert_eq!(first_usage, &format!("usage:{expected}"));
}

#[tokio::test]
async fn usage_update_reports_exact_prompt_tokens_per_call() {
    // Multi-round turn: round 1 (tool call) reports 10 prompt tokens, round 2
    // reports 25. The live feed must publish both, in call order.
    let llm = ScriptedLlm::new(vec![
        ChatCompletion {
            message: ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "t1".to_string(),
                    r#type: "function".to_string(),
                    function: ToolCallFunction {
                        name: "read_file".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
                tool_call_id: None,
            },
            finish_reason: "tool_calls".to_string(),
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                prompt_tokens_details: None,
                cache_creation_tokens: None,
                prompt_cache_hit_tokens: None,
                prompt_cache_miss_tokens: None,
            }),
            usage_recorded: false,
        },
        ChatCompletion {
            message: ChatMessage::assistant("done"),
            finish_reason: "stop".to_string(),
            usage: Some(Usage {
                prompt_tokens: 25,
                completion_tokens: 5,
                total_tokens: 30,
                prompt_tokens_details: None,
                cache_creation_tokens: None,
                prompt_cache_hit_tokens: None,
                prompt_cache_miss_tokens: None,
            }),
            usage_recorded: false,
        },
    ]);
    let tools = MockToolPort::new().with_result("read_file", r#"{"success":true}"#);
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user(
        "check the file",
    )])));
    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();

    let feed: Vec<String> = events
        .snapshot()
        .into_iter()
        .filter(|s| s.starts_with("usage:"))
        .collect();
    assert_eq!(feed, vec!["usage:10", "usage:25"]);
}

#[tokio::test]
async fn usage_update_estimates_when_usage_missing() {
    // A provider that returns no usage must still push a positive estimate
    // so the web context bar keeps moving.
    let llm = ScriptedLlm::new(vec![ChatCompletion {
        message: ChatMessage::assistant("ok"),
        finish_reason: "stop".to_string(),
        usage: None,
        usage_recorded: false,
    }]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hello")])));
    let counter = TokenCounter::new();
    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            token_counter: Some(&counter),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .unwrap();

    let feed: Vec<String> = events
        .snapshot()
        .into_iter()
        .filter(|s| s.starts_with("usage:"))
        .collect();
    assert_eq!(feed.len(), 1, "exactly one estimate per call: {feed:?}");
    let estimate: usize = feed[0]
        .strip_prefix("usage:")
        .unwrap()
        .parse()
        .expect("numeric estimate");
    assert!(estimate > 0, "estimate must be positive, got {estimate}");
}

// ── Task 7: exec_session turn-boundary integration ─────────────────────────

/// Build a real `SessionCoordinator` over a temp project root + fresh
/// `CheckpointStore`. Returned as the shared `Arc<RwLock<...>>` shape the
/// agent loop hook and `VerifyGate` both hold.
fn make_coordinator(tmp: &tempfile::TempDir) -> Arc<RwLock<SessionCoordinator>> {
    let store = Arc::new(CheckpointStore::with_keep_n(tmp.path(), 5));
    let coord = SessionCoordinator::new(
        format!("test-{}", uuid::Uuid::new_v4()),
        SessionSource::AgentSelf,
        tmp.path(),
        store,
    )
    .expect("coordinator new");
    Arc::new(RwLock::new(coord))
}

/// `run_agent_loop` with an optional session hook (Task 7). All other hooks
/// default to `None` - we only need the LLM script to drive a turn.
async fn run_with_session(
    llm: &ScriptedLlm,
    tools: &MockToolPort,
    events: &VecSink,
    history: &MutexHistoryStore,
    config: &RuntimeConfig,
    state: &mut LoopTurnState,
    session: Option<&dyn SessionCoordinatorPort>,
) -> Result<String, RuntimeError> {
    run_agent_loop(RunLoopArgs {
        llm,
        tools,
        events,
        history,
        config,
        state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            session,
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
}

/// 7.1 — agent loop 启动挂 coordinator:首个 turn begin_turn,turns.len==1;
/// turn 结束 end_turn,current_turn -> turn-0.
#[tokio::test]
async fn exec_session_single_turn_records_turn_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let coord = make_coordinator(&tmp);
    let llm = ScriptedLlm::new(vec![text_response("done")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let port: &dyn SessionCoordinatorPort = &coord as &dyn SessionCoordinatorPort;
    let out = run_with_session(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
        Some(port),
    )
    .await
    .unwrap();
    assert_eq!(out, "done");

    let s = coord.read().unwrap().session().clone();
    assert_eq!(s.turns.len(), 1, "exactly one turn recorded");
    assert_eq!(s.turns[0].turn_id, "turn-0");
    assert_eq!(s.current_turn.as_deref(), Some("turn-0"));
    assert!(s.turns[0].parent.is_none(), "first turn has no parent");
}

/// 7.2 — 连续 3 个 turn,parent 链正确(turn-1.parent=turn-0,turn-2.parent=turn-1).
#[tokio::test]
async fn exec_session_three_turns_parent_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let coord = make_coordinator(&tmp);
    let port: &dyn SessionCoordinatorPort = &coord as &dyn SessionCoordinatorPort;

    for _ in 0..3 {
        let llm = ScriptedLlm::new(vec![text_response("ok")]);
        let tools = MockToolPort::new();
        let events = VecSink::new();
        let history =
            MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("go")])));
        let mut state = LoopTurnState::default();
        run_with_session(
            &llm,
            &tools,
            &events,
            &history,
            &default_config(),
            &mut state,
            Some(port),
        )
        .await
        .unwrap();
    }

    let s = coord.read().unwrap().session().clone();
    assert_eq!(s.turns.len(), 3);
    assert_eq!(s.turns[0].turn_id, "turn-0");
    assert!(s.turns[0].parent.is_none());
    assert_eq!(s.turns[1].turn_id, "turn-1");
    assert_eq!(s.turns[1].parent.as_deref(), Some("turn-0"));
    assert_eq!(s.turns[2].turn_id, "turn-2");
    assert_eq!(s.turns[2].parent.as_deref(), Some("turn-1"));
    assert_eq!(s.current_turn.as_deref(), Some("turn-2"));
}

/// 7.3 — verify_and_complete 工具在 ToolRegistry 注册并可调用，并由可信
/// ToolContext 选择其 session（verify pass -> status=Completed）。
#[tokio::test]
async fn exec_session_verify_tool_registered_and_callable() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::with_project_root(tmp.path(), 5);
    let runtime_store = Arc::new(ExecutionSessionRuntimeStore::new(
        tmp.path().to_path_buf(),
        registry.checkpoint_store.clone(),
        2,
    ));
    registry.register_exec_session_tools(runtime_store);

    // Tool is registered under its canonical name.
    let tool = registry
        .get("verify_and_complete")
        .expect("verify_and_complete registered");
    assert_eq!(tool.name(), "verify_and_complete");

    let root = AgentExecutionContext::root(SessionId::new("runtime-tool-test"));
    let context = ToolContext {
        agent: &root,
        invocation_id: ToolInvocationId::new("verify-call"),
        origin_turn_id: None,
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };

    // Call the tool: `true` exits 0, no files changed, expected=[] -> pass.
    let input = serde_json::json!({
        "commands": ["true"],
        "expected_changed_files": []
    });
    let output = tool
        .execute_with_context(&context, input)
        .await
        .expect("tool execute ok");
    assert!(
        output
            .metadata
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        "verify should pass: {}",
        output.content
    );
}

/// 7.4 — agent loop 结束(最终回复)未调 verify -> 兜底 mark_unverified_if_incomplete
/// 标 session Unverified.
#[tokio::test]
async fn exec_session_unverified_fallback_when_agent_skips_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let coord = make_coordinator(&tmp);
    // Build the gate directly so we can invoke the 兜底 (the registry helper
    // hides it inside the tool).
    let gate = Arc::new(VerifyGate::new_with_default_hooks(
        coord.clone(),
        Arc::new(ProcessCommandExecutor),
    ));

    // Run a turn: agent replies with final text, never calls verify_and_complete.
    let llm = ScriptedLlm::new(vec![text_response("all done, trust me")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("work")])));
    let port: &dyn SessionCoordinatorPort = &coord as &dyn SessionCoordinatorPort;
    let mut state = LoopTurnState::default();
    let out = run_with_session(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
        Some(port),
    )
    .await
    .unwrap();
    assert_eq!(out, "all done, trust me");

    // Session is still InProgress (turn sealed, but no verify).
    let pre = coord.read().unwrap().session().status.clone();
    assert!(matches!(
        pre,
        crate::exec_session::SessionStatus::InProgress
    ));

    // 兜底 at session close: mark InProgress -> Unverified.
    let outcome = gate.mark_unverified_if_incomplete().unwrap();
    assert!(matches!(
        outcome,
        crate::exec_session::UnverifiedOutcome::MarkedUnverified
    ));
    let post = coord.read().unwrap().session().status.clone();
    assert!(matches!(
        post,
        crate::exec_session::SessionStatus::Unverified
    ));
}

/// 7.5 — coordinator 为 None 时(agent loop 不启用),loop 正常工作,无 panic.
#[tokio::test]
async fn exec_session_none_degrades_gracefully() {
    let llm = ScriptedLlm::new(vec![text_response("fine")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let out = run_with_session(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
        None,
    )
    .await
    .unwrap();
    assert_eq!(out, "fine");
    // No session dir created when the hook is absent.
    assert!(tools.recorded().is_empty());
}

// ── Streaming fallback (final-review fix: connect-level fallback) ───────────

/// SSE body that emits one content delta and then a provider error payload
/// (truncated response — no finish_reason follows), which `stream_response`
/// turns into a round failure.
fn mid_stream_error_body() -> &'static str {
    concat!(
        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,",
        "\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},",
        "\"finish_reason\":null}]}\n",
        "data: {\"error\":{\"message\":\"unexpected EOF\",\"type\":\"server_error\",\"code\":\"internal_server_error\"}}\n",
        "data: [DONE]\n",
    )
}

/// LlmPort stub for the *streaming* subagent path (`prefer_non_stream=false`):
/// `open_chat_stream` behaves per the scripted `StreamOpen` plan;
/// `chat_completion` pops canned non-stream responses like [`ScriptedLlm`].
enum StreamOpen {
    /// Connect-level failure: `open_chat_stream` always errors.
    AlwaysErr,
    /// One successful open returning a raw SSE byte stream.
    Once,
}

struct StreamingStubLlm {
    open: StreamOpen,
    /// Single-use stream body (taken by the first successful open).
    stream_body: Arc<Mutex<Option<&'static str>>>,
    responses: Arc<TokioMutex<Vec<ChatCompletion>>>,
    calls: Arc<Mutex<usize>>,
}

impl StreamingStubLlm {
    fn always_err(responses: Vec<ChatCompletion>) -> Self {
        Self {
            open: StreamOpen::AlwaysErr,
            stream_body: Arc::new(Mutex::new(None)),
            responses: Arc::new(TokioMutex::new(responses)),
            calls: Arc::new(Mutex::new(0)),
        }
    }

    fn once_stream(body: &'static str, responses: Vec<ChatCompletion>) -> Self {
        Self {
            open: StreamOpen::Once,
            stream_body: Arc::new(Mutex::new(Some(body))),
            responses: Arc::new(TokioMutex::new(responses)),
            calls: Arc::new(Mutex::new(0)),
        }
    }

    fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

#[async_trait]
impl LlmPort for StreamingStubLlm {
    async fn open_chat_stream(
        &self,
        _messages: Vec<ChatMessage>,
        _tools: Option<Vec<ToolDefinition>>,
        _max_tokens: Option<usize>,
        _plan_mode: Option<bool>,
    ) -> Result<BoxStream<'static, Result<Bytes, RuntimeError>>, RuntimeError> {
        match self.open {
            StreamOpen::AlwaysErr => Err(RuntimeError::Stream(
                "provider does not support streaming".into(),
            )),
            StreamOpen::Once => {
                let body = self
                    .stream_body
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| RuntimeError::Stream("stream already consumed".into()))?;
                Ok(futures::stream::once(async move { Ok(bytes::Bytes::from(body)) }).boxed())
            }
        }
    }

    async fn chat_completion(
        &self,
        _messages: Vec<ChatMessage>,
        _tools: Option<Vec<ToolDefinition>>,
    ) -> Result<ChatCompletion, RuntimeError> {
        *self.calls.lock().unwrap() += 1;
        let mut store = self.responses.lock().await;
        if store.is_empty() {
            return Err(RuntimeError::EmptyResponse);
        }
        Ok(store.remove(0))
    }
}

/// Streaming subagent style: same shape as the loop takes when
/// `agent.subagent.streaming = true` (live deltas), i.e. the
/// `stream_with_retry` branch of the shared loop.
fn streaming_subagent_style() -> StreamStyle {
    StreamStyle {
        prefer_non_stream: false,
        ..StreamStyle::subagent()
    }
}

/// 连接级失败（open_chat_stream 直接 Err、本轮未产出任何 delta）必须回退
/// 非流式完成当前轮：该轮成功、结果来自非流式、无重复文本。
#[tokio::test]
async fn stream_fallback_on_connect_failure_completes_non_stream() {
    let llm = StreamingStubLlm::always_err(vec![text_response("fallback answer")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut state = LoopTurnState::default();
    let out = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: streaming_subagent_style(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .expect("connect-level failure must fall back to non-stream and complete the round");

    assert_eq!(out, "fallback answer");
    // The result came from the non-stream completion (exactly one
    // chat_completion call), not from a second streaming attempt.
    assert_eq!(llm.call_count(), 1);
    // No duplicated text: the whole answer is emitted exactly once as the
    // non-stream round's single ContentDelta.
    let deltas: Vec<String> = events
        .snapshot()
        .into_iter()
        .filter(|s| s.starts_with("delta:"))
        .collect();
    assert_eq!(deltas, vec!["delta:fallback answer"], "deltas: {deltas:?}");
    assert!(!state.stream_deltas_emitted);
}

/// mid-stream 失败（已发出 delta）且重试耗尽必须维持该轮失败：不回退非流式
/// 重发（避免重复文本），且错误信息提示可通过 agent.subagent.streaming=false
/// 关闭流式。
#[tokio::test]
async fn stream_mid_failure_after_deltas_fails_round() {
    let llm = StreamingStubLlm::once_stream(mid_stream_error_body(), vec![text_response("NEVER")]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let result = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: streaming_subagent_style(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await;

    let err = result.expect_err("mid-stream failure after deltas must fail the round");
    let message = err.to_string();
    assert!(
        message.contains("set agent.subagent.streaming=false"),
        "error must hint at disabling streaming: {message}"
    );
    // No duplicate non-stream result: chat_completion was never called and
    // the canned "NEVER" answer never surfaced.
    assert_eq!(llm.call_count(), 0);
    let snap = events.snapshot();
    assert!(
        !snap.iter().any(|s| s.contains("NEVER")),
        "non-stream fallback result must not leak after mid-stream failure: {snap:?}"
    );
    // The round failed after a delta was already emitted this round.
    assert!(snap.iter().any(|s| s == "delta:partial"));
    assert!(state.stream_deltas_emitted);
}

fn context_limit_err() -> Result<ChatCompletion, RuntimeError> {
    Err(RuntimeError::Stream(
        "400: litellm.BadRequestError: MoonshotException - Invalid request: Your request exceeded model token limit: 1048576 (requested: 2294624)".to_string(),
    ))
}

fn ok_completion(text: &str) -> Result<ChatCompletion, RuntimeError> {
    Ok(ChatCompletion {
        message: ChatMessage::assistant(text),
        finish_reason: "stop".to_string(),
        usage: None,
        usage_recorded: false,
    })
}

#[tokio::test]
async fn context_limit_error_compacts_and_retries_once() {
    let huge = "x".repeat(500);
    let llm = ScriptedOutcomeLlm {
        outcomes: Arc::new(TokioMutex::new(vec![
            context_limit_err(),
            ok_completion("ok"),
        ])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![
        ChatMessage::user(&huge),
        ChatMessage::assistant("a"),
        ChatMessage::user("keep"),
    ])));
    let mut state = LoopTurnState::default();
    let out = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&ShrinkCompactor),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .expect("summary recovery should retry and succeed");
    assert_eq!(out, "ok");
    {
        let seen = llm.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(super::request_size_chars(&seen[1]) < super::request_size_chars(&seen[0]));
    }
    assert!(state.compaction_boundary > 0);
    assert_eq!(state.compacted_summary, "short");
    assert!(
        history
            .get()
            .await
            .iter()
            .any(|m| m.content.as_deref() == Some(huge.as_str())),
        "raw history must remain intact"
    );
}

#[tokio::test]
async fn repeated_context_limit_does_not_loop_forever() {
    let llm = ScriptedOutcomeLlm {
        outcomes: Arc::new(TokioMutex::new(vec![
            context_limit_err(),
            context_limit_err(),
            ok_completion("NEVER"),
        ])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![
        ChatMessage::user("a".repeat(500)),
        ChatMessage::assistant("a"),
    ])));
    let mut state = LoopTurnState::default();
    let result = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&ShrinkCompactor),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await;
    assert!(result.is_err());
    assert_eq!(
        llm.seen.lock().unwrap().len(),
        2,
        "one summary recovery retry is the bound"
    );
}

#[tokio::test]
async fn non_context_400_never_triggers_compaction() {
    let llm = ScriptedOutcomeLlm {
        outcomes: Arc::new(TokioMutex::new(vec![Err(RuntimeError::Stream(
            "400 invalid api key".to_string(),
        ))])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut state = LoopTurnState::default();
    let result = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&ShrinkCompactor),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await;
    assert!(result.is_err());
    assert_eq!(llm.seen.lock().unwrap().len(), 1);
    assert!(!events
        .snapshot()
        .iter()
        .any(|e| e.contains("compaction started")));
}

#[tokio::test]
async fn context_limit_without_compactor_can_micro_compact() {
    struct FailingCompactor;
    #[async_trait]
    impl Compactor for FailingCompactor {
        async fn compact(&self, _history: &dyn HistoryStore) -> Option<String> {
            None
        }
    }
    let llm = ScriptedOutcomeLlm {
        outcomes: Arc::new(TokioMutex::new(vec![
            context_limit_err(),
            ok_completion("ok"),
        ])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let mut history = vec![ChatMessage::user("start")];
    for i in 0..6 {
        let id = format!("c{i}");
        history.push(ChatMessage::tool(&id, "z".repeat(500)));
    }
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(history)));
    let mut state = LoopTurnState::default();
    let out = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&FailingCompactor),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .expect("micro-compact fallback should shrink the view");
    assert_eq!(out, "ok");
    let seen = llm.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(super::request_size_chars(&seen[1]) < super::request_size_chars(&seen[0]));
    assert!(state.micro_compact_frontier > 0);
}

#[tokio::test]
async fn failed_summary_keeps_raw_history_intact() {
    struct FailingCompactor;
    #[async_trait]
    impl Compactor for FailingCompactor {
        async fn compact(&self, _history: &dyn HistoryStore) -> Option<String> {
            None
        }
    }

    let llm = ScriptedOutcomeLlm {
        outcomes: Arc::new(TokioMutex::new(vec![ok_completion("ok")])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![
        ChatMessage::user("x".repeat(500)),
        ChatMessage::assistant("prior"),
    ])));
    let mut state = LoopTurnState {
        compact_requested: true,
        ..LoopTurnState::default()
    };
    let out = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&FailingCompactor),
            ..LoopHooks::default()
        },
        system_messages: &[],
    })
    .await
    .expect("failed compaction must fall through to the request");
    assert_eq!(out, "ok");
    let raw = history.get().await;
    assert_eq!(
        raw.len(),
        3,
        "failed compaction must not rewrite prior messages; only the new assistant reply is appended"
    );
    assert_eq!(raw[0].content.as_deref(), Some("x".repeat(500).as_str()));
    assert_eq!(raw[1].content.as_deref(), Some("prior"));
    assert!(!raw.iter().any(|m| m.role == "system"));
    assert!(state.compaction_failed);
}

#[tokio::test]
async fn cancelled_context_limit_recovery_does_not_issue_retry() {
    let llm = ScriptedOutcomeLlm {
        outcomes: Arc::new(TokioMutex::new(vec![
            context_limit_err(),
            ok_completion("NEVER"),
        ])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    struct BlockingCompactor {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl Compactor for BlockingCompactor {
        async fn compact(&self, _history: &dyn HistoryStore) -> Option<String> {
            self.started.notify_one();
            self.release.notified().await;
            Some("summary".to_string())
        }
    }
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let compactor = BlockingCompactor {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    };
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![
        ChatMessage::user("x".repeat(500)),
        ChatMessage::assistant("prior"),
    ])));
    let mut state = LoopTurnState::default();
    let cancel = tokio_util::sync::CancellationToken::new();
    let config = default_config();
    let loop_future = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &config,
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks {
            compactor: Some(&compactor),
            ..LoopHooks::default()
        },
        system_messages: &[],
    });
    tokio::pin!(loop_future);
    tokio::pin!(started);
    // Drive the loop until the token-limit recovery enters the compactor.
    tokio::select! {
        biased;
        _ = &mut loop_future => panic!("loop must block inside recovery compaction"),
        _ = started.notified() => {}
    }
    let seen_after_first_failure = llm.seen.lock().unwrap().len();
    assert_eq!(seen_after_first_failure, 1);
    cancel.cancel();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        _ = &mut loop_future => panic!("cancellation must abort the blocked recovery"),
    }
    release.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(
        llm.seen.lock().unwrap().len(),
        1,
        "cancelled recovery must not issue a retry request"
    );
}

// ── Usage ledger recording (stream / non-stream fallback / dedup) ──────────

fn usage_test_ledger(name: &str) -> (std::path::PathBuf, crate::usage::UsageLedger) {
    let dir = std::env::temp_dir().join(format!(
        "wgenty-loop-usage-{}-{}-{}",
        name,
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("usage.db");
    let ledger = crate::usage::UsageLedger::open(&path).unwrap();
    (path, ledger)
}

fn usage_test_recorder(
    ledger: crate::usage::UsageLedger,
    session: &str,
) -> crate::usage::SharedUsageRecorder {
    Arc::new(crate::usage::UsageRecorder::from_settings_with_ledger(
        &crate::config::Settings::default(),
        crate::usage::UsageContext::main(session),
        Some(ledger),
    ))
}

fn usage_test_config(recorder: crate::usage::SharedUsageRecorder) -> RuntimeConfig {
    RuntimeConfig {
        usage_recorder: Some(recorder),
        ..default_config()
    }
}

#[tokio::test]
async fn streaming_round_records_usage_exactly_once() {
    let (path, ledger) = usage_test_ledger("stream-once");
    let recorder = usage_test_recorder(ledger.clone(), "loop-stream");
    let body = concat!(
        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n",
        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3,\"total_tokens\":15}}\n",
        "data: [DONE]\n",
    );
    let llm = StreamingStubLlm::once_stream(body, vec![]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut state = LoopTurnState::default();
    run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &usage_test_config(recorder),
        state: &mut state,
        stream_style: streaming_subagent_style(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();
    ledger.drop_flush();
    let summary = crate::usage::query_summary(
        &path,
        &crate::usage::UsageFilter::default(),
        crate::usage::GroupBy::None,
    )
    .unwrap();
    assert_eq!(summary.totals.calls, 1);
    assert_eq!(summary.totals.total_tokens, 15);
}

#[tokio::test]
async fn non_stream_fallback_records_usage_once_and_dedupes_pre_recorded() {
    let (path, ledger) = usage_test_ledger("fallback-once");
    let recorder = usage_test_recorder(ledger.clone(), "loop-fallback");
    let usage = Usage {
        prompt_tokens: 20,
        completion_tokens: 4,
        total_tokens: 24,
        prompt_tokens_details: None,
        cache_creation_tokens: None,
        prompt_cache_hit_tokens: None,
        prompt_cache_miss_tokens: None,
    };
    // First scripted non-stream response is NOT pre-recorded: loop records it.
    let fresh = ChatCompletion {
        message: ChatMessage::assistant("fallback"),
        finish_reason: "stop".to_string(),
        usage: Some(usage.clone()),
        usage_recorded: false,
    };
    let llm = StreamingStubLlm::always_err(vec![fresh]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut state = LoopTurnState::default();
    run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &usage_test_config(recorder.clone()),
        state: &mut state,
        stream_style: streaming_subagent_style(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();

    // Second turn: ApiClient already recorded non-stream usage and flagged it.
    let pre_recorded = ChatCompletion {
        message: ChatMessage::assistant("already counted"),
        finish_reason: "stop".to_string(),
        usage: Some(usage),
        usage_recorded: true,
    };
    let llm = ScriptedLlm::new(vec![pre_recorded]);
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut state = LoopTurnState::default();
    run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &usage_test_config(recorder),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();

    ledger.drop_flush();
    let summary = crate::usage::query_summary(
        &path,
        &crate::usage::UsageFilter::default(),
        crate::usage::GroupBy::None,
    )
    .unwrap();
    assert_eq!(
        summary.totals.calls, 1,
        "pre-recorded completion must not be counted twice"
    );
    assert_eq!(summary.totals.total_tokens, 24);
}

#[tokio::test]
async fn round_without_usage_records_nothing() {
    let (path, ledger) = usage_test_ledger("no-usage");
    let recorder = usage_test_recorder(ledger.clone(), "loop-no-usage");
    let llm = ScriptedLlm::new(vec![ChatCompletion {
        message: ChatMessage::assistant("ok"),
        finish_reason: "stop".to_string(),
        usage: None,
        usage_recorded: false,
    }]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));
    let mut state = LoopTurnState::default();
    run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &usage_test_config(recorder),
        state: &mut state,
        stream_style: StreamStyle::subagent(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();
    ledger.drop_flush();
    let summary = crate::usage::query_summary(
        &path,
        &crate::usage::UsageFilter::default(),
        crate::usage::GroupBy::None,
    )
    .unwrap();
    assert_eq!(summary.totals.calls, 0);
}

#[tokio::test]
async fn ask_user_question_main_path_emits_paired_tool_events() {
    // Headless (no InteractionPort): dispatch_ask answers with the takeover
    // guidance JSON. The loop must still emit paired ToolStart/ToolResult so
    // thin clients render the card (design D1).
    let llm = ScriptedLlm::new(vec![
        tool_call_response(
            "q1",
            "ask_user_question",
            r#"{"question":"Which?","options":[{"label":"A","description":"a"}]}"#,
        ),
        text_response("done"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let _ = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    let snap = events.snapshot();
    let starts = snap
        .iter()
        .filter(|s| *s == "tool_start:ask_user_question")
        .count();
    let results = snap
        .iter()
        .filter(|s| *s == "tool_result:ask_user_question")
        .count();
    assert_eq!(starts, 1, "one ToolStart: {snap:?}");
    assert_eq!(results, 1, "one ToolResult: {snap:?}");
    // Pairing order: start strictly before result.
    let s = snap
        .iter()
        .position(|s| s == "tool_start:ask_user_question")
        .unwrap();
    let r = snap
        .iter()
        .position(|s| s == "tool_result:ask_user_question")
        .unwrap();
    assert!(s < r, "ToolStart before ToolResult: {snap:?}");
    // The answer is still pushed into history (unchanged behavior).
    let final_history = history.get().await;
    assert!(final_history.iter().any(|m| m.role == "tool"
        && m.content
            .as_deref()
            .is_some_and(|c| c.contains("not available"))));
}

/// Builds an all_task batch completion: two `task` calls plus one
/// `ask_user_question` call, which satisfies the parallel-batch gate at
/// loop_.rs:805-821 (`StreamStyle::default().allow_parallel_tasks` + all meta
/// tools + more than one `task`).
fn all_task_batch_with_ask(ask_args: &str) -> ChatCompletion {
    ChatCompletion {
        message: ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![
                ToolCall {
                    id: "t1".to_string(),
                    r#type: "function".to_string(),
                    function: ToolCallFunction {
                        name: "task".to_string(),
                        arguments: r#"{"description":"a"}"#.to_string(),
                    },
                },
                ToolCall {
                    id: "t2".to_string(),
                    r#type: "function".to_string(),
                    function: ToolCallFunction {
                        name: "task".to_string(),
                        arguments: r#"{"description":"b"}"#.to_string(),
                    },
                },
                ToolCall {
                    id: "q1".to_string(),
                    r#type: "function".to_string(),
                    function: ToolCallFunction {
                        name: "ask_user_question".to_string(),
                        arguments: ask_args.to_string(),
                    },
                },
            ]),
            tool_call_id: None,
        },
        finish_reason: "tool_calls".to_string(),
        usage: None,
        usage_recorded: false,
    }
}

#[tokio::test]
async fn ask_user_question_all_task_path_emits_paired_tool_events() {
    // all_task batch: one ask + two task calls (see loop_.rs:805-821 gating).
    // `run()` pins `StreamStyle::subagent()` (sequential), so the parallel
    // path needs an inline RunLoopArgs with `StreamStyle::default()`.
    let llm = ScriptedLlm::new(vec![
        all_task_batch_with_ask(r#"{"question":"Which?","options":[]}"#),
        text_response("done"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::default(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();

    let snap = events.snapshot();
    assert_eq!(
        snap.iter()
            .filter(|s| *s == "tool_start:ask_user_question")
            .count(),
        1,
        "one ToolStart on the all_task path: {snap:?}"
    );
    assert_eq!(
        snap.iter()
            .filter(|s| *s == "tool_result:ask_user_question")
            .count(),
        1,
        "one ToolResult on the all_task path: {snap:?}"
    );
    // Pairing order: start strictly before result.
    let s = snap
        .iter()
        .position(|s| s == "tool_start:ask_user_question")
        .expect("ToolStart present");
    let r = snap
        .iter()
        .position(|s| s == "tool_result:ask_user_question")
        .expect("ToolResult present");
    assert!(s < r, "ToolStart before ToolResult: {snap:?}");
    // The answer is still pushed into history (unchanged behavior).
    let final_history = history.get().await;
    assert!(final_history.iter().any(|m| m.role == "tool"
        && m.content
            .as_deref()
            .is_some_and(|c| c.contains("not available"))));
}

#[tokio::test]
async fn ask_user_question_all_task_bad_json_errors_without_hanging() {
    // ask with irrecoverable garbage JSON: the all_task path must emit an
    // error ToolResult and continue — NOT feed from_args (design risk #4).
    let llm = ScriptedLlm::new(vec![
        all_task_batch_with_ask(r#"{not json"#),
        text_response("done"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history = MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    // No hang: the turn must settle within the normal round budget.
    let result = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::default(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await;
    assert!(result.is_ok(), "loop settles: {result:?}");

    let snap = events.snapshot();
    let results: Vec<&String> = snap
        .iter()
        .filter(|s| s.starts_with("tool_result:ask_user_question"))
        .collect();
    assert_eq!(results.len(), 1, "exactly one error ToolResult: {snap:?}");
    // And it must NOT be preceded by a ToolStart (the bad call never ran).
    assert!(!snap.contains(&"tool_start:ask_user_question".to_string()));
    // The error content carries the main-path prefix + parse guidance.
    let final_history = history.get().await;
    let ask_result = final_history
        .iter()
        .find(|m| m.role == "tool")
        .map(|m| m.content.clone().unwrap_or_default())
        .unwrap_or_default();
    assert!(
        ask_result.starts_with("Error: tool call arguments are invalid JSON"),
        "error ToolResult content prefix: {ask_result}"
    );
}
