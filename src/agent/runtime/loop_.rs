//! Shared multi-round agent loop (stream → tools → compact → repeat).

use super::compaction::{
    advance_frontier, build_request_tail, estimate_prompt_tokens,
    estimate_prompt_tokens_calibrated, needs_compaction, request_size_chars, split_for_compaction,
    Calibration, CompactionState, MICRO_COMPACT_KEEP_TOOL_RESULTS,
};
use super::compactor::{
    fallback_micro_compact, is_context_limit_error, is_payload_too_large_error,
};
use super::config::RuntimeConfig;
use super::error::RuntimeError;
use super::events::{RuntimeEvent, SessionCacheTotals};
use super::ports::{
    Compactor, EventSink, HistoryStore, InboxPort, InteractionPort, LlmPort, PlannerPort,
    RoundObserver, SynthesisPort, TaskProgressPort, ToolPort, ToolRequest,
};
use super::stream::{stream_with_retry, StreamRetryOpts};
use super::timeout::resolve_tool_timeout;
use crate::agent::{StreamProcessor, StreamResult};
use crate::api::token_counter::TokenCounter;
use crate::api::ChatMessage;
use crate::exec_session::SessionCoordinatorPort;
use crate::utils::lenient_json::parse_tool_args_lenient;
use crate::utils::stuck_detector::{StuckDetector, StuckStatus};
use std::time::Duration;

/// How the loop talks to the model (daemon stream vs in-process stream/non-stream).
#[derive(Debug, Clone, Copy)]
pub struct StreamStyle {
    /// When true, pass [`ToolPort::definitions`] into the model request.
    /// Daemon TUI path leaves this false (tools injected server-side).
    pub use_tool_definitions: bool,
    /// When true, pass `config.max_tokens` to the stream request.
    pub pass_max_tokens: bool,
    /// When true, pass `Some(config.plan_mode)` as the plan_mode stream flag.
    pub pass_plan_mode: bool,
    /// Prefer non-streaming `LlmPort::chat_completion` (subagent path).
    pub prefer_non_stream: bool,
    /// Allow parallel multi-`task` batches (TUI). Subagents stay sequential.
    pub allow_parallel_tasks: bool,
}

impl Default for StreamStyle {
    fn default() -> Self {
        // In-process / headless defaults.
        Self {
            use_tool_definitions: true,
            pass_max_tokens: true,
            pass_plan_mode: true,
            prefer_non_stream: false,
            allow_parallel_tasks: true,
        }
    }
}

impl StreamStyle {
    /// Match the historical TUI → daemon stream call shape.
    pub fn tui_daemon() -> Self {
        Self {
            use_tool_definitions: false,
            pass_max_tokens: false,
            pass_plan_mode: false,
            prefer_non_stream: false,
            allow_parallel_tasks: true,
        }
    }

    /// Subagent: non-stream chat, tool defs in request, sequential tools.
    pub fn subagent() -> Self {
        Self {
            use_tool_definitions: true,
            pass_max_tokens: true,
            pass_plan_mode: false,
            prefer_non_stream: true,
            allow_parallel_tasks: false,
        }
    }
}

/// Max consecutive *irrecoverable* tool-arg JSON failures before aborting.
/// Recoverable lenient-parse cases (some fields extracted) do not count.
pub const MAX_CONSECUTIVE_PARSE_ERRORS: usize = 3;

/// Max auto-continuation rounds when the provider reports output-token
/// exhaustion (`finish_reason` "length"/"max_tokens"). Each continuation asks
/// the model to pick up exactly where it stopped; past this cap the turn ends
/// truncated (terminal `StreamDone{length}`) so frontends can surface it.
pub const MAX_LENGTH_CONTINUATIONS: usize = 3;

/// True when a finish reason means "the output-token budget ran out" — the
/// response was cut mid-generation and can be continued, not an error.
/// Anthropic "max_tokens" is normalized to "length" in `src/api`, but accept
/// both spellings for OpenAI-compatible providers that emit the raw form.
fn is_length_reason(reason: &str) -> bool {
    matches!(reason, "length" | "max_tokens")
}

/// Withholds round-level `StreamDone` events that signal output-token
/// exhaustion. The loop decides after the round whether the truncation is
/// terminal (re-emits the event itself) or whether it auto-continues (event
/// stays suppressed), so downstream sinks — notably the daemon's
/// `DaemonEventSink`, which publishes a terminal `TurnDone` on the first
/// non-tool-calls `StreamDone` — never end the turn while continuation rounds
/// are still streaming. All other events pass through untouched.
struct LengthGateSink<'a> {
    inner: &'a dyn EventSink,
}

impl EventSink for LengthGateSink<'_> {
    fn emit(&self, event: RuntimeEvent) {
        if let RuntimeEvent::StreamDone { ref finish_reason } = event {
            if is_length_reason(finish_reason) {
                return;
            }
        }
        self.inner.emit(event);
    }
}

/// Mutable flags for one turn of the shared loop.
///
/// `PartialEq`/`Eq` are derived so the whole turn state can be compared in
/// tests and so the compaction view fields can be round-tripped through
/// `super::compaction::CompactionState` without daemon/session coupling.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoopTurnState {
    pub compact_requested: bool,
    pub compaction_failed: bool,
    pub preparing_tools_fired: bool,
    pub rounds_since_plan: usize,
    pub compacted_summary: String,
    /// Index into `conversation_history` where the summarized prefix ends.
    /// Messages `[0..boundary)` are replaced by `compacted_summary` in the API
    /// view but remain in the stored history (and the saved session). `0` means
    /// no compaction has occurred.
    pub compaction_boundary: usize,
    /// Sticky micro-compaction frontier (absolute index into the raw history).
    /// Tool results before it are compacted to markers in the API view; `[frontier..]`
    /// stays verbatim. Only advances when the calibrated estimate crosses the
    /// micro-compaction watermark — between triggers the view is append-only so
    /// the request prefix remains prompt-cache stable. This is part of the
    /// persisted compaction view state so later runs keep the compacted view.
    pub micro_compact_frontier: usize,
    /// Consecutive tool rounds with irrecoverable JSON arg failures.
    pub consecutive_parse_errors: usize,
    /// Rounds since the model last called `task_management`; drives ready-task nudges.
    pub rounds_since_task_mgmt: usize,
    /// Real `prompt_tokens` from the last provider response; anchors the
    /// calibrated token estimate so `needs_compaction` tracks the actual
    /// ratio instead of the crude `chars / 4`. `None` until the first
    /// successful round of the turn.
    pub last_measured_prompt_tokens: Option<usize>,
    /// `request_size_chars` of the message slice that produced
    /// `last_measured_prompt_tokens`. Stored alongside it so the ratio can
    /// be reconstructed for the next round's estimate.
    pub last_request_chars: Option<usize>,
    /// Guard against 413 fallback loops: once a micro-compact fallback has
    /// been attempted this turn, a second payload-too-large error aborts
    /// instead of retrying.
    pub micro_compact_attempted: bool,
    /// Guard against repeated context-limit recovery within a single model
    /// round. Reset after a successful model round, not after a failed
    /// recovery retry, so a repeated limit error is returned instead of
    /// retrying forever.
    pub context_limit_recovery_attempted: bool,
    /// Auto-continuation rounds issued because the provider hit the
    /// output-token limit (`finish_reason` length/max_tokens). Capped by
    /// [`MAX_LENGTH_CONTINUATIONS`].
    pub length_continuations: usize,
    /// Whether the *current* LLM round already emitted a content/reasoning
    /// delta while streaming. Reset to `false` before each streaming round;
    /// the streaming branch reads it on error to distinguish a connect-level
    /// failure (no delta yet → safe to fall back to a non-stream completion
    /// for this round) from a mid-stream failure after deltas (falling back
    /// would duplicate the partial text, so the round stays failed).
    pub stream_deltas_emitted: bool,
}

impl LoopTurnState {
    /// Export the compaction view state for persistence.
    ///
    /// Returns `None` when this turn state carries no compaction at all, so
    /// callers can skip writing metadata for uncompressed sessions. The result
    /// is a plain, versioned snapshot — mapping it onto a session metadata
    /// representation is the caller's job (the runtime stays free of
    /// daemon/session dependencies).
    pub fn export_compaction_state(&self) -> Option<super::compaction::CompactionState> {
        super::compaction::CompactionState::from_loop_state(self)
    }

    /// Restore the compaction view state from a persisted snapshot.
    ///
    /// `None` (a legacy session without stored compaction state) is accepted
    /// and leaves a fresh/default state uncompressed; this method does not
    /// clear pre-existing fields on a non-default target. An invalid snapshot
    /// — unsupported version, indices past `history_len`, frontier below the
    /// boundary, or a summary/boundary mismatch — is ignored without mutating
    /// `self` and returns `false` so the caller can log a diagnostic.
    pub fn restore_compaction_state(
        &mut self,
        state: Option<&super::compaction::CompactionState>,
        history_len: usize,
    ) -> bool {
        match state {
            None => true,
            Some(state) => state.restore_into_loop_state(self, history_len),
        }
    }
}

/// Optional capabilities wired by each frontend.
#[derive(Default)]
pub struct LoopHooks<'a> {
    pub compactor: Option<&'a dyn Compactor>,
    pub interaction: Option<&'a dyn InteractionPort>,
    pub planner: Option<&'a dyn PlannerPort>,
    pub stuck_detector: Option<&'a mut StuckDetector>,
    pub token_counter: Option<&'a TokenCounter>,
    pub synthesis: Option<&'a dyn SynthesisPort>,
    pub observer: Option<&'a dyn RoundObserver>,
    pub task_progress: Option<&'a dyn TaskProgressPort>,
    /// Optional synchronous observer for automatic-compaction view state.
    /// Frontends that persist request-view state use this to keep a save
    /// snapshot current while the loop runs.
    pub compaction_state:
        Option<&'a (dyn Fn(Option<super::compaction::CompactionState>) + Send + Sync)>,
    /// Async inbox drain (s09 mailbox) injected at the top of each round.
    pub inbox: Option<&'a dyn InboxPort>,
    /// ExecutionSession turn-boundary hook (Task 7). When present, the loop
    /// calls `begin_turn` at turn start and `end_turn` at every exit path so
    /// the session records git refs + opens a checkpoint snapshot per turn.
    /// `None` = exec_session disabled (frontend opted out or unavailable) -
    /// the loop runs unchanged. Errors are logged at `warn` and swallowed:
    /// the session is an auxiliary layer and must not abort the agent turn.
    pub session: Option<&'a dyn SessionCoordinatorPort>,
}

/// Bundled arguments for [`run_agent_loop`] (keeps the free-function signature small).
pub struct RunLoopArgs<'a> {
    pub llm: &'a dyn LlmPort,
    pub tools: &'a dyn ToolPort,
    pub events: &'a dyn EventSink,
    pub history: &'a dyn HistoryStore,
    pub config: &'a RuntimeConfig,
    pub state: &'a mut LoopTurnState,
    pub stream_style: StreamStyle,
    pub hooks: LoopHooks<'a>,
    /// Pre-assembled system prompt (8 layers). Prepended to the API request
    /// every round but never stored in `history` or the saved session.
    pub system_messages: &'a [ChatMessage],
}

/// Run the shared agent loop until the model stops calling tools or limits hit.
///
/// Returns the final assistant text (empty string when the turn ends without
/// textual content — e.g. plan-mode confirmation already streamed).
pub async fn run_agent_loop(args: RunLoopArgs<'_>) -> Result<String, RuntimeError> {
    // Copy the session hook out before `args` is moved into the inner loop.
    // `Option<&dyn Trait>` is `Copy`, and the reference's lifetime is the
    // caller's `'a` (independent of the local `args` binding), so it stays
    // valid across the inner call.
    let session = args.hooks.session;
    if let Some(s) = session {
        if let Err(e) = s.begin_turn() {
            tracing::warn!(error = %e, "exec_session begin_turn failed; turn proceeds without snapshot");
        }
    }
    let result = run_agent_loop_inner(args).await;
    if let Some(s) = session {
        if let Err(e) = s.end_turn() {
            tracing::warn!(error = %e, "exec_session end_turn failed; turn snapshot may be incomplete");
        }
    }
    result
}

async fn run_agent_loop_inner(args: RunLoopArgs<'_>) -> Result<String, RuntimeError> {
    let RunLoopArgs {
        llm,
        tools,
        events,
        history,
        config,
        state,
        stream_style,
        mut hooks,
        system_messages,
    } = args;
    let mut llm_rounds = 0usize;
    // Text streamed by rounds that hit the output-token limit and were
    // auto-continued; concatenated with the terminal round's content for the
    // turn's return value so callers see the complete answer.
    let mut accumulated = String::new();
    // Round-level length/max_tokens StreamDone events are gated: the loop
    // re-emits the event only when the truncation is actually terminal.
    let gated_events = LengthGateSink { inner: events };
    let max_rounds = config.max_rounds;
    // `Some(0)` configs resolve to usize::MAX ("unlimited"); the *8/10 would
    // overflow there, and the warning would never fire anyway.
    let warn_rounds = if max_rounds == usize::MAX {
        usize::MAX
    } else {
        max_rounds * 8 / 10
    };

    loop {
        if llm_rounds >= max_rounds {
            let err = RuntimeError::MaxRoundsExceeded { max_rounds };
            events.emit(RuntimeEvent::StreamError(err.to_string()));
            if let Some(obs) = hooks.observer {
                let msgs = history.get().await;
                obs.on_failed(llm_rounds, &err.to_string(), &msgs);
            }
            // Save session before exiting on error so the session panel
            // retains the conversation up to this point.
            events.emit(RuntimeEvent::SaveSession);
            return Err(err);
        }
        if llm_rounds == warn_rounds {
            tracing::warn!(
                rounds = llm_rounds,
                "Approaching max LLM rounds ({})",
                max_rounds
            );
        }

        // s09 inbox / steering: drain inbound messages at the top of each
        // round so they are visible to the model before it acts. Mailbox
        // implementors return `system`-role notes; the daemon steer inbox
        // returns `user`-role messages ("send now" on a queued message). An
        // empty inbox is a no-op.
        if let Some(inbox) = hooks.inbox {
            for message in inbox.drain().await {
                history.push(message).await;
            }
        }

        // Build the API view: system_messages (8-layer prompt) + optional
        // compaction summary + the unsummarized tail of conversation_history.
        // system_messages and the summary are prepended fresh every round and
        // never stored in history; only the raw tail is persisted to the saved
        // session. This keeps sessions compact while the live request always
        // carries the current system instructions.
        //
        // Lazy micro-compaction (cache-stable view): below the watermark the
        // tail is verbatim, so the request prefix is byte-stable across rounds
        // and provider prompt caches stay warm. Crossing the watermark advances
        // a sticky frontier once — everything before it compacts to markers
        // (failures keep an error digest, file_read stays verbatim) — and the
        // view is append-only again until the next trigger. Replaces the old
        // every-round micro_compact_messages call whose sliding keep-window
        // flipped the most recent tool results to markers every round.
        let raw = history.get().await;
        let boundary = state.compaction_boundary.min(raw.len());
        let fixed_overhead_chars = fixed_tool_def_chars(tools, stream_style, config);
        let calibration = build_calibration(state);
        let watermark = (config.context_window * 3 / 5).saturating_sub(config.max_tokens);
        let mut frontier = state.micro_compact_frontier.max(boundary).min(raw.len());
        let compacted_summary = state.compacted_summary.clone();
        let build_view = |frontier: usize| {
            let tail_msgs = build_request_tail(&raw, boundary, frontier);
            if compacted_summary.is_empty() {
                let mut m = Vec::with_capacity(system_messages.len() + tail_msgs.len());
                m.extend_from_slice(system_messages);
                m.extend(tail_msgs);
                m
            } else {
                super::compaction::assemble_post_compaction_history(
                    system_messages,
                    &compacted_summary,
                    &tail_msgs,
                )
            }
        };
        let mut messages = build_view(frontier);
        if estimate_prompt_tokens_calibrated(&messages, fixed_overhead_chars, calibration)
            > watermark
        {
            let advanced = advance_frontier(&raw, MICRO_COMPACT_KEEP_TOOL_RESULTS);
            if advanced > frontier {
                tracing::debug!(
                    frontier = advanced,
                    raw_len = raw.len(),
                    "micro-compaction watermark crossed; advancing sticky frontier"
                );
                frontier = advanced;
                state.micro_compact_frontier = frontier;
                if let Some(observer) = hooks.compaction_state {
                    observer(state.export_compaction_state());
                }
                messages = build_view(frontier);
            }
        }
        // Defensive boundary 1: demote `role="tool"` messages whose
        // `tool_call_id` has no matching preceding assistant `tool_calls`
        // entry. This happens for sessions saved by older builds that dropped
        // `tool_call_id`/`tool_calls` during persistence - replaying them
        // verbatim fails with `missing messages.tool_call_id`. No-op for
        // well-formed histories.
        crate::api::types::demote_orphan_tool_results(&mut messages);
        // Defensive boundary 2: guarantee every assistant `tool_calls` block is
        // followed by matching `tool_result`s. Repairs histories orphaned by a
        // mid-execution interrupt (Esc) that aborts after the assistant message
        // is pushed but before tool results are appended - otherwise the next
        // request fails with `missing messages.tool_call_id`. No-op for
        // well-formed histories.
        crate::api::types::sanitize_tool_call_pairing(&mut messages);

        if let Some(obs) = hooks.observer {
            // Pass the full, uncompacted history: observers (e.g. the subagent
            // progress store) render a complete transcript. The request view
            // `messages` has system prompts injected and old tool results
            // reduced to markers, which is not what a user should see.
            obs.on_round_start(llm_rounds + 1, &raw);
        }

        let want_compact = state.compact_requested
            || needs_compaction(
                &messages,
                config.context_window,
                config.max_tokens,
                fixed_overhead_chars,
                calibration,
            );
        state.compact_requested = false;
        if want_compact && !state.compaction_failed {
            if let Some(compactor) = hooks.compactor {
                events.emit(RuntimeEvent::CompactionStarted);
                match compactor.compact(history).await {
                    Some(summary) if !summary.trim().is_empty() => {
                        // The compactor produced a summary but did NOT mutate
                        // history. Advance the boundary so the API view drops
                        // the summarized prefix (replaced by the summary) while
                        // the full history is preserved for the saved session.
                        let fresh = history.get().await;
                        let new_boundary = split_for_compaction(&fresh).0.len();
                        state.compaction_boundary = new_boundary;
                        state.compacted_summary = summary.clone();
                        // The frontier is an absolute index; keep it at or past
                        // the new boundary so it never re-compacts a segment
                        // the summary already replaced.
                        state.micro_compact_frontier = state
                            .micro_compact_frontier
                            .max(new_boundary)
                            .min(fresh.len());
                        // Build the post-compaction view to refresh the token
                        // estimate and guard against an infinite compaction loop
                        // (e.g. when the system prompt alone exceeds the
                        // threshold and no amount of summarizing helps).
                        let tail_msgs =
                            build_request_tail(&fresh, new_boundary, state.micro_compact_frontier);
                        let view = super::compaction::assemble_post_compaction_history(
                            system_messages,
                            &summary,
                            &tail_msgs,
                        );
                        let post_compact_prompt_tokens = estimate_prompt_tokens(&view);
                        if let Some(tc) = hooks.token_counter {
                            tc.set_prompt_tokens(post_compact_prompt_tokens);
                        }
                        events.emit(RuntimeEvent::UsageUpdate {
                            prompt_tokens: post_compact_prompt_tokens,
                            cached_tokens: None,
                            // Lifetime totals unchanged by compaction (the
                            // estimate path has no new provider usage to add).
                            session_totals: hooks.token_counter.map(|c| SessionCacheTotals {
                                prompt_tokens: c.total_prompt_tokens(),
                                cached_tokens: c.total_cached_tokens(),
                                cache_write_tokens: c.total_cache_write_tokens(),
                            }),
                        });
                        events.emit(RuntimeEvent::ContextCompacted {
                            summary_chars: summary.chars().count(),
                            compressed_len: new_boundary,
                        });
                        if needs_compaction(
                            &view,
                            config.context_window,
                            config.max_tokens,
                            fixed_overhead_chars,
                            calibration,
                        ) {
                            tracing::warn!(
                                "compaction succeeded but the view still exceeds the threshold; stopping retries to avoid an infinite loop"
                            );
                            events.emit(RuntimeEvent::StreamError(
                                "Compaction ran but couldn't shrink the context below the threshold (system prompt or last exchange too large); sending the request anyway - it may fail if still too large.".to_string(),
                            ));
                            state.compaction_failed = true;
                        }
                        if let Some(observer) = hooks.compaction_state {
                            observer(state.export_compaction_state());
                        }
                        events.emit(RuntimeEvent::SaveSession);
                        continue;
                    }
                    _ => {
                        // Summary failed; history is untouched. Disable further
                        // auto-compaction this turn and fall through with the
                        // already micro-compacted view built above.
                        state.compaction_failed = true;
                    }
                }
            } else {
                events.emit(RuntimeEvent::StreamError(
                    "Context is large enough for compaction, but auto-summary is not \
                     available on this path; continuing with full history."
                        .to_string(),
                ));
                state.compaction_failed = true;
            }
        }

        state.preparing_tools_fired = false;
        let tool_defs = if stream_style.use_tool_definitions && !config.plan_mode {
            let defs = tools.definitions();
            if defs.is_empty() {
                None
            } else {
                Some(defs)
            }
        } else {
            None
        };
        // 0 = "omit" (provider default output limit); never forward Some(0).
        let max_tokens = match (stream_style.pass_max_tokens, config.max_tokens) {
            (true, limit) if limit > 0 => Some(limit),
            _ => None,
        };
        let plan_mode = if stream_style.pass_plan_mode && config.plan_mode {
            Some(true)
        } else {
            None
        };

        // `messages` (system prompt + optional summary + micro-compacted tail)
        // was assembled above; a compaction that triggered `continue` rebuilds
        // it on the next iteration, so no second fetch is needed here.
        let mut result = if stream_style.prefer_non_stream {
            match complete_non_stream(llm, &gated_events, &messages, tool_defs).await {
                Ok(r) => r,
                Err(e) => {
                    if is_context_limit_error(&e.to_string())
                        && recover_context_limit(
                            hooks.compactor,
                            history,
                            state,
                            &messages,
                            system_messages,
                            &gated_events,
                            hooks.compaction_state,
                        )
                        .await
                    {
                        events.emit(RuntimeEvent::StreamError(
                            "Model context limit exceeded; compacted context and retrying."
                                .to_string(),
                        ));
                        continue;
                    }
                    if is_payload_too_large_error(&e.to_string())
                        && !state.micro_compact_attempted
                        && fallback_micro_compact(history).await
                    {
                        state.micro_compact_attempted = true;
                        events.emit(RuntimeEvent::StreamError(
                            "Request payload too large; applied micro-compact fallback and retrying."
                                .to_string(),
                        ));
                        continue;
                    }
                    events.emit(RuntimeEvent::StreamError(e.to_string()));
                    if let Some(obs) = hooks.observer {
                        let msgs = history.get().await;
                        obs.on_failed(llm_rounds + 1, &e.to_string(), &msgs);
                    }
                    events.emit(RuntimeEvent::SaveSession);
                    return Err(e);
                }
            }
        } else {
            // Per-round delta tracking: a fresh round starts with no deltas
            // emitted, so a connect-level failure in *this* round can fall
            // back to a non-stream completion (same reset pattern as
            // `preparing_tools_fired` above).
            state.stream_deltas_emitted = false;
            match stream_with_retry(
                llm,
                &gated_events,
                StreamRetryOpts {
                    messages: &messages,
                    tools: tool_defs.clone(),
                    preparing_tools_fired: &mut state.preparing_tools_fired,
                    deltas_emitted: &mut state.stream_deltas_emitted,
                    max_retries: config.stream_max_retries,
                    idle_timeout: std::time::Duration::from_secs(config.stream_idle_timeout_secs),
                    max_tokens,
                    plan_mode,
                },
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    if is_context_limit_error(&e.to_string()) {
                        if recover_context_limit(
                            hooks.compactor,
                            history,
                            state,
                            &messages,
                            system_messages,
                            &gated_events,
                            hooks.compaction_state,
                        )
                        .await
                        {
                            events.emit(RuntimeEvent::StreamError(
                                "Model context limit exceeded; compacted context and retrying."
                                    .to_string(),
                            ));
                            continue;
                        }
                        events.emit(RuntimeEvent::StreamError(e.to_string()));
                        if let Some(obs) = hooks.observer {
                            let msgs = history.get().await;
                            obs.on_failed(llm_rounds + 1, &e.to_string(), &msgs);
                        }
                        events.emit(RuntimeEvent::SaveSession);
                        return Err(e);
                    }
                    if is_payload_too_large_error(&e.to_string())
                        && !state.micro_compact_attempted
                        && fallback_micro_compact(history).await
                    {
                        state.micro_compact_attempted = true;
                        events.emit(RuntimeEvent::StreamError(
                            "Request payload too large; applied micro-compact fallback and retrying."
                                .to_string(),
                        ));
                        continue;
                    }
                    // Connect-level failure (open_chat_stream errored before
                    // any delta was produced this round): fall back to a
                    // non-stream completion so the round still finishes. A
                    // provider without streaming support keeps working instead
                    // of failing every streaming subagent round.
                    if !state.stream_deltas_emitted {
                        events.emit(RuntimeEvent::StreamError(format!(
                            "Streaming unavailable, falling back to non-streaming for this round ({e})"
                        )));
                        match complete_non_stream(llm, &gated_events, &messages, tool_defs).await {
                            Ok(r) => r,
                            Err(fb) => {
                                if is_context_limit_error(&fb.to_string())
                                    && recover_context_limit(
                                        hooks.compactor,
                                        history,
                                        state,
                                        &messages,
                                        system_messages,
                                        &gated_events,
                                        hooks.compaction_state,
                                    )
                                    .await
                                {
                                    events.emit(RuntimeEvent::StreamError(
                                        "Model context limit exceeded; compacted context and retrying."
                                            .to_string(),
                                    ));
                                    continue;
                                }
                                if is_context_limit_error(&fb.to_string()) {
                                    events.emit(RuntimeEvent::StreamError(format!(
                                        "Non-stream fallback also failed: {fb}"
                                    )));
                                    events.emit(RuntimeEvent::SaveSession);
                                    return Err(fb);
                                }
                                if is_payload_too_large_error(&fb.to_string())
                                    && !state.micro_compact_attempted
                                    && fallback_micro_compact(history).await
                                {
                                    state.micro_compact_attempted = true;
                                    events.emit(RuntimeEvent::StreamError(
                                        "Request payload too large; applied micro-compact fallback and retrying."
                                            .to_string(),
                                    ));
                                    continue;
                                }
                                // Preserve the original streaming error as
                                // the round outcome; the fallback failure is
                                // reported as context.
                                events.emit(RuntimeEvent::StreamError(format!(
                                    "Non-stream fallback also failed: {fb}"
                                )));
                                events.emit(RuntimeEvent::SaveSession);
                                return Err(e);
                            }
                        }
                    } else {
                        // Mid-stream failure after deltas: retry budget
                        // exhausted. Re-running the round non-stream would
                        // duplicate the already-streamed text, so keep the
                        // round failed — with a hint at the config switch
                        // (both on the event stream and on the returned
                        // error, which is what the subagent failure surface
                        // shows the user).
                        let hinted = append_streaming_off_hint(e);
                        events.emit(RuntimeEvent::StreamError(hinted.to_string()));
                        events.emit(RuntimeEvent::SaveSession);
                        return Err(hinted);
                    }
                }
            }
        };

        llm_rounds += 1;
        // A successful model request starts a new round; the next round may
        // recover once from a context-limit error. A recovery retry that
        // fails again stays in the same round and is not allowed to loop.
        state.context_limit_recovery_attempted = false;

        crate::usage::record_stream_result_once(config.usage_recorder.as_deref(), &mut result);

        if let Some(ref usage) = result.usage {
            // Calibration anchor: record the real prompt_tokens alongside the
            // total request chars we just sent, so the next round's
            // `needs_compaction` can use the measured ratio instead of chars/4.
            //
            // The denominator MUST match the `total_chars` used by
            // [`estimate_prompt_tokens_calibrated`] (`messages` +
            // `fixed_overhead_chars`). `usage.prompt_tokens` already includes
            // the tool-definition tokens, so omitting `fixed_overhead_chars`
            // here would leave those tokens in the numerator with no
            // corresponding bytes in the denominator, double-counting them and
            // systematically inflating the estimate (which triggers compaction
            // far too early).
            state.last_measured_prompt_tokens = Some(usage.prompt_tokens);
            state.last_request_chars = Some(request_size_chars(&messages) + fixed_overhead_chars);
            let (prompt_total, total_tokens) = usage.normalized_totals();
            let usage_cached = usage.cached_tokens();
            if let Some(counter) = hooks.token_counter {
                counter.add(total_tokens);
                counter.add_output(usage.completion_tokens);
                counter.set_prompt_tokens(prompt_total);
                counter.set_cached_tokens(usage_cached);
                counter.record_call_usage(prompt_total, usage_cached, usage.cache_creation_tokens);
            }
            // Live context-occupancy feed: the same value the TUI context bar
            // renders (token_counter.last_prompt_tokens), pushed to observing
            // frontends after every API call so multi-round turns show the
            // bar climbing in real time. `session_totals` carries the lifetime
            // weighted hit rate for the cache-economy badge.
            let session_totals = hooks.token_counter.map(|c| SessionCacheTotals {
                prompt_tokens: c.total_prompt_tokens(),
                cached_tokens: c.total_cached_tokens(),
                cache_write_tokens: c.total_cache_write_tokens(),
            });
            events.emit(RuntimeEvent::UsageUpdate {
                prompt_tokens: prompt_total,
                cached_tokens: usage_cached,
                session_totals,
            });
            if let Some(obs) = hooks.observer {
                obs.on_usage(total_tokens);
            }
        } else if let Some(counter) = hooks.token_counter {
            let input_est: usize = messages
                .iter()
                .map(|m| m.content.as_deref().unwrap_or("").len())
                .sum::<usize>()
                / 4;
            let output_est: usize = (result.content.len()
                + result
                    .tool_calls
                    .iter()
                    .map(|tc| tc.function.arguments.len())
                    .sum::<usize>())
                / 4;
            counter.add(input_est + output_est);
            counter.add_output(output_est);
            if let Some(obs) = hooks.observer {
                obs.on_usage(input_est + output_est);
            }
            // Providers that omit usage still deserve a live context feed:
            // push the same chars/4 estimate already used for cost counting.
            events.emit(RuntimeEvent::UsageUpdate {
                prompt_tokens: input_est,
                cached_tokens: None,
                session_totals: None,
            });
        }

        if result.has_tool_calls && !result.tool_calls.is_empty() {
            let assistant_msg = StreamProcessor::build_assistant_message(
                result.content.clone(),
                result.reasoning_content.clone(),
                result.tool_calls.clone(),
            );
            history.push(assistant_msg).await;

            let mut used_plan = false;

            let all_task = stream_style.allow_parallel_tasks
                && result.tool_calls.iter().all(|tc| {
                    matches!(
                        tc.function.name.as_str(),
                        "task" | "ask_user_question" | "update_plan" | "compact"
                    )
                })
                && result
                    .tool_calls
                    .iter()
                    .any(|tc| tc.function.name == "task")
                && result
                    .tool_calls
                    .iter()
                    .filter(|tc| tc.function.name == "task")
                    .count()
                    > 1;

            if all_task {
                // Non-task meta tools first, then parallel task execution.
                for tc in &result.tool_calls {
                    match tc.function.name.as_str() {
                        "ask_user_question" => {
                            let (args, parse_err) = parse_tool_args_lenient(
                                &tc.function.arguments,
                                &tc.function.name,
                            );
                            // Irrecoverable JSON never reaches from_args —
                            // mirrors the sequential-path check at :988-1003.
                            if let Some(ref e) = parse_err {
                                if !recovered_useful_fields(&args) {
                                    let mut content = format!(
                                        "Error: tool call arguments are invalid JSON (likely truncated by max_tokens): {e}. Please re-issue the tool call."
                                    );
                                    content.push_str(&parse_error_guidance(
                                        &tc.function.name,
                                        e,
                                        &tc.function.arguments,
                                    ));
                                    events.emit(RuntimeEvent::ToolResult {
                                        name: "ask_user_question".to_string(),
                                        args: args.clone(),
                                        content: content.clone(),
                                        metadata: None,
                                    });
                                    history.push(ChatMessage::tool(&tc.id, content)).await;
                                    continue;
                                }
                            }
                            events.emit(RuntimeEvent::ToolStart {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                            });
                            let content = dispatch_ask(hooks.interaction, &args).await;
                            events.emit(RuntimeEvent::ToolResult {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                                content: content.clone(),
                                metadata: None,
                            });
                            history.push(ChatMessage::tool(&tc.id, content)).await;
                        }
                        "update_plan" => {
                            used_plan = true;
                            let (args, _) =
                                parse_tool_args_lenient(&tc.function.arguments, &tc.function.name);
                            events.emit(RuntimeEvent::PlanUpdate(args));
                            history
                                .push(ChatMessage::tool(
                                    &tc.id,
                                    serde_json::json!({"success":true,"message":"Plan updated"})
                                        .to_string(),
                                ))
                                .await;
                        }
                        "compact" => {
                            schedule_compact(events, state, history, &tc.id).await;
                        }
                        _ => {}
                    }
                }

                let task_calls: Vec<_> = result
                    .tool_calls
                    .iter()
                    .filter(|tc| tc.function.name == "task")
                    .collect();

                let mut tasks: Vec<(String, String, serde_json::Value)> = Vec::new();
                for tc in &task_calls {
                    let (args, parse_err) =
                        parse_tool_args_lenient(&tc.function.arguments, &tc.function.name);
                    if let Some(ref e) = parse_err {
                        let msg = serde_json::json!({
                            "success": false,
                            "error": format!(
                                "task tool call arguments are invalid JSON (likely truncated by max_tokens): {e}. Please re-issue the tool call."
                            ),
                        })
                        .to_string();
                        events.emit(RuntimeEvent::ToolResult {
                            name: "task".to_string(),
                            args: args.clone(),
                            content: msg.clone(),
                            metadata: None,
                        });
                        history.push(ChatMessage::tool(&tc.id, msg)).await;
                        continue;
                    }
                    events.emit(RuntimeEvent::ToolStart {
                        name: "task".to_string(),
                        args: args.clone(),
                    });
                    tasks.push((tc.id.clone(), "task".to_string(), args));
                }

                let tool_timeout =
                    Duration::from_secs(config.subagent_timeout_secs.saturating_add(120));
                let session_id = config.session_id.clone();
                let turn_id = config.turn_id.clone();
                let handles: Vec<_> = tasks
                    .into_iter()
                    .map(|(id, name, args)| {
                        let session_id = session_id.clone();
                        let turn_id = turn_id.clone();
                        async move {
                            let result = tokio::time::timeout(
                                tool_timeout,
                                tools.execute(ToolRequest {
                                    name: name.clone(),
                                    arguments: args.clone(),
                                    session_id,
                                    turn_id,
                                    invocation_id: Some(id.clone()),
                                    parallel: true,
                                }),
                            )
                            .await;
                            let (content, metadata) = match result {
                                Ok(r) => (
                                    r.content,
                                    Some(serde_json::to_value(r.metadata).unwrap_or_default()),
                                ),
                                Err(_) => (
                                    format!(
                                        r#"{{"success":false,"error":"Tool '{}' timed out after {}s"}}"#,
                                        name,
                                        tool_timeout.as_secs()
                                    ),
                                    None,
                                ),
                            };
                            events.emit(RuntimeEvent::ToolResult {
                                name,
                                args,
                                content: content.clone(),
                                metadata,
                            });
                            (id, content)
                        }
                    })
                    .collect();

                for (id, content) in futures::future::join_all(handles).await {
                    history.push(ChatMessage::tool(&id, content)).await;
                }
            } else {
                // Sequential path — supports recoverable lenient JSON (subagent).
                let mut had_parse_error_this_round = false;
                for tc in &result.tool_calls {
                    let raw_args = &tc.function.arguments;
                    let (args, parse_err) = parse_tool_args_lenient(raw_args, &tc.function.name);

                    // Classify parse outcomes like the historical subagent loop:
                    // recoverable (some real fields) → still execute; irrecoverable
                    // → skip execute, count toward abort threshold.
                    let recovered = recovered_useful_fields(&args);

                    if let Some(ref e) = parse_err {
                        had_parse_error_this_round = true;
                        if recovered {
                            tracing::info!(
                                tool = %tc.function.name,
                                error = %e,
                                consecutive = state.consecutive_parse_errors,
                                "tool arguments recovered via lenient parser"
                            );
                        } else {
                            state.consecutive_parse_errors =
                                state.consecutive_parse_errors.saturating_add(1);
                            tracing::warn!(
                                tool = %tc.function.name,
                                error = %e,
                                consecutive = state.consecutive_parse_errors,
                                "tool call arguments irrecoverable (no fields extracted)"
                            );
                        }
                    } else {
                        state.consecutive_parse_errors = 0;
                    }

                    if state.consecutive_parse_errors >= MAX_CONSECUTIVE_PARSE_ERRORS {
                        let msg = format!(
                            "Aborted: {} consecutive tool calls had irrecoverable JSON errors. \
                             The model may be generating severely malformed tool arguments.",
                            state.consecutive_parse_errors
                        );
                        events.emit(RuntimeEvent::StreamError(msg.clone()));
                        if let Some(obs) = hooks.observer {
                            let msgs = history.get().await;
                            obs.on_failed(llm_rounds, &msg, &msgs);
                        }
                        events.emit(RuntimeEvent::SaveSession);
                        return Err(RuntimeError::Stream(msg));
                    }

                    // Irrecoverable: don't execute with empty/garbage args.
                    if let Some(ref e) = parse_err {
                        if !recovered {
                            let mut content = format!(
                                "Error: tool call arguments are invalid JSON (likely truncated by max_tokens): {e}. Please re-issue the tool call."
                            );
                            content.push_str(&parse_error_guidance(&tc.function.name, e, raw_args));
                            events.emit(RuntimeEvent::ToolResult {
                                name: tc.function.name.clone(),
                                args: args.clone(),
                                content: content.clone(),
                                metadata: None,
                            });
                            history.push(ChatMessage::tool(&tc.id, content)).await;
                            continue;
                        }
                    }

                    match tc.function.name.as_str() {
                        "ask_user_question" => {
                            events.emit(RuntimeEvent::ToolStart {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                            });
                            let content = dispatch_ask(hooks.interaction, &args).await;
                            events.emit(RuntimeEvent::ToolResult {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                                content: content.clone(),
                                metadata: None,
                            });
                            history.push(ChatMessage::tool(&tc.id, content)).await;
                            continue;
                        }
                        "update_plan" => {
                            used_plan = true;
                            events.emit(RuntimeEvent::PlanUpdate(args.clone()));
                            history
                                .push(ChatMessage::tool(
                                    &tc.id,
                                    serde_json::json!({"success":true,"message":"Plan updated"})
                                        .to_string(),
                                ))
                                .await;
                            continue;
                        }
                        "compact" => {
                            schedule_compact(events, state, history, &tc.id).await;
                            continue;
                        }
                        _ => {}
                    }

                    events.emit(RuntimeEvent::ToolStart {
                        name: tc.function.name.clone(),
                        args: args.clone(),
                    });
                    if let Some(obs) = hooks.observer {
                        let msgs = history.get().await;
                        obs.on_tool_start(llm_rounds, &tc.function.name, &msgs);
                    }

                    let tool_timeout = resolve_tool_timeout(
                        &tc.function.name,
                        &args,
                        config.subagent_timeout_secs,
                    );
                    let (mut exec_result, tool_metadata) = match tokio::time::timeout(
                        tool_timeout,
                        tools.execute(ToolRequest {
                            name: tc.function.name.clone(),
                            arguments: args.clone(),
                            session_id: config.session_id.clone(),
                            turn_id: config.turn_id.clone(),
                            invocation_id: Some(tc.id.clone()),
                            parallel: false,
                        }),
                    )
                    .await
                    {
                        Ok(r) => (
                            r.content,
                            Some(serde_json::to_value(r.metadata).unwrap_or_default()),
                        ),
                        Err(_) => {
                            let msg = format!(
                                r#"{{"success":false,"error":"Tool '{}' timed out after {}s"}}"#,
                                tc.function.name,
                                tool_timeout.as_secs()
                            );
                            events.emit(RuntimeEvent::ToolResult {
                                name: tc.function.name.clone(),
                                args: args.clone(),
                                content: msg.clone(),
                                metadata: None,
                            });
                            history.push(ChatMessage::tool(&tc.id, msg)).await;
                            continue;
                        }
                    };

                    // Recoverable parse: still ran the tool; inject guidance so
                    // the model can self-correct on the next attempt.
                    if let Some(ref e) = parse_err {
                        exec_result.push_str(&parse_error_guidance(&tc.function.name, e, raw_args));
                    }

                    events.emit(RuntimeEvent::ToolResult {
                        name: tc.function.name.clone(),
                        args,
                        content: exec_result.clone(),
                        metadata: tool_metadata,
                    });
                    history.push(ChatMessage::tool(&tc.id, exec_result)).await;
                }

                if had_parse_error_this_round {
                    history
                        .push(ChatMessage::user(
                            "<system-reminder>\n\
                             Your previous tool call(s) had malformed JSON arguments. \
                             This usually happens when special characters (backslashes, quotes) \
                             in grep patterns, file paths, or code snippets are not properly JSON-escaped.\n\
                             \n\
                             **JSON escaping rules for regex patterns:**\n\
                             - `\\d` → write as `\\\\d` (double the backslash)\n\
                             - `\\w` → write as `\\\\w`\n\
                             - `\\s` → write as `\\\\s`\n\
                             - Backslash `\\` → write as `\\\\`\n\
                             - Quote `\"` inside a string → write as `\\\"`\n\
                             - Newline → write as `\\n`\n\
                             \n\
                             The system will attempt to auto-fix common escaping issues, \
                             but please ensure your tool arguments are valid JSON.\n\
                             </system-reminder>",
                        ))
                        .await;
                }
            }

            state.rounds_since_plan = if used_plan {
                0
            } else {
                state.rounds_since_plan.saturating_add(1)
            };
            if state.rounds_since_plan == 3 {
                append_to_last_tool(
                    history,
                    "\n<reminder>Update your plan with update_plan.</reminder>",
                )
                .await;
            }

            // Task-board nudge: if the model went several rounds without touching
            // task_management and there are ready tasks, surface a gentle reminder
            // so completed blockers don't strand queued work.
            let called_task_mgmt = result
                .tool_calls
                .iter()
                .any(|tc| tc.function.name == "task_management");
            state.rounds_since_task_mgmt = if called_task_mgmt {
                0
            } else {
                state.rounds_since_task_mgmt.saturating_add(1)
            };
            if let Some(tp) = hooks.task_progress {
                if state.rounds_since_task_mgmt >= 3 {
                    let (blocked, ready) = tp.blocked_and_ready().await;
                    if ready > 0 {
                        append_to_last_tool(
                            history,
                            &format!(
                                "\n<reminder>{ready} task(s) are ready (unblocked) and \
                                 {blocked} still blocked. Use task_management with operation \
                                 `ready` to pick up unblocked work.</reminder>"
                            ),
                        )
                        .await;
                    }
                }
            }

            if let Some(detector) = hooks.stuck_detector.as_mut() {
                match detector.record_round(&result.tool_calls) {
                    StuckStatus::Warn(msg) => {
                        append_to_last_tool(history, &msg).await;
                    }
                    StuckStatus::Abort(msg) => {
                        events.emit(RuntimeEvent::StreamError(msg.clone()));
                        return Err(RuntimeError::Stream(msg));
                    }
                    StuckStatus::Ok => {}
                }
            }

            events.emit(RuntimeEvent::SaveSession);
            continue;
        }

        // ── No tool calls ───────────────────────────────────────────────
        if config.plan_mode {
            let confirmation = "\n\n---\nPlan generated. Reply with **execute** to proceed, or describe any changes you'd like.";
            let is_plan_reply = {
                let hist = history.get().await;
                hist.last()
                    .map(|m| {
                        m.role == "assistant"
                            && m.content
                                .as_deref()
                                .map(|c| c.contains("Reply with **execute** to proceed"))
                                .unwrap_or(false)
                    })
                    .unwrap_or(false)
            };
            if !is_plan_reply {
                if let Some(planner) = hooks.planner {
                    events.emit(RuntimeEvent::ContentDelta(
                        "(generating plan)...".to_string(),
                    ));
                    match planner.plan(&messages).await {
                        Ok(plan) => {
                            events.emit(RuntimeEvent::ContentDelta(plan.clone()));
                            events.emit(RuntimeEvent::ContentDelta(confirmation.to_string()));
                            events.emit(RuntimeEvent::StreamDone {
                                finish_reason: "stop".to_string(),
                            });
                            history
                                .push(ChatMessage {
                                    role: "assistant".to_string(),
                                    content: Some(format!("{}{}", plan, confirmation)),
                                    reasoning_content: None,
                                    tool_calls: None,
                                    tool_call_id: None,
                                })
                                .await;
                            events.emit(RuntimeEvent::SaveSession);
                            return Ok(plan);
                        }
                        Err(e) => {
                            events.emit(RuntimeEvent::StreamError(e.clone()));
                            return Err(RuntimeError::Planner(e));
                        }
                    }
                } else {
                    // Content already streamed; append confirmation.
                    events.emit(RuntimeEvent::ContentDelta(confirmation.to_string()));
                    let final_text = format!("{}{}", result.content, confirmation);
                    history
                        .push(ChatMessage {
                            role: "assistant".to_string(),
                            content: Some(final_text.clone()),
                            reasoning_content: if result.reasoning_content.is_empty() {
                                None
                            } else {
                                Some(result.reasoning_content.clone())
                            },
                            tool_calls: None,
                            tool_call_id: None,
                        })
                        .await;
                    events.emit(RuntimeEvent::StreamDone {
                        finish_reason: result.finish_reason.clone(),
                    });
                    events.emit(RuntimeEvent::SaveSession);
                    return Ok(result.content);
                }
            }
            // Plan reply — fall through to treat as normal final response.
        }

        if result.content.is_empty() && !result.has_tool_calls && result.finish_reason.is_empty() {
            events.emit(RuntimeEvent::StreamError(
                "Received empty response from API. Please check your API key, model name, and network connectivity.".to_string()
            ));
            return Err(RuntimeError::EmptyResponse);
        }

        // Push assistant turn first so synthesis can see it in history.
        if !result.content.is_empty() || !result.reasoning_content.is_empty() {
            let reasoning = if result.reasoning_content.is_empty() {
                None
            } else {
                Some(result.reasoning_content.clone())
            };
            history
                .push(ChatMessage {
                    role: "assistant".to_string(),
                    content: Some(result.content.clone()),
                    reasoning_content: reasoning,
                    tool_calls: None,
                    tool_call_id: None,
                })
                .await;
        }

        // Output-token budget exhausted (`finish_reason` length/max_tokens):
        // the answer is incomplete — reasoning models can burn the entire
        // budget on reasoning_content and stream little or no visible text.
        // Instead of ending the turn truncated, ask the model to pick up
        // exactly where it stopped and keep streaming. The round-level
        // StreamDone was already gated above, so frontends still see one
        // uninterrupted stream. Bounded by MAX_LENGTH_CONTINUATIONS; past the
        // cap the terminal StreamDone below reports `length` so clients can
        // surface the truncation.
        if is_length_reason(&result.finish_reason)
            && state.length_continuations < MAX_LENGTH_CONTINUATIONS
        {
            state.length_continuations += 1;
            accumulated.push_str(&result.content);
            tracing::info!(
                attempt = state.length_continuations,
                "finish_reason=length; auto-continuing the truncated response"
            );
            history
                .push(ChatMessage::user(
                    "Your previous response was cut off at the output token limit. Continue exactly where it stopped: do not repeat or rephrase text you already produced, do not re-plan, and output only the remaining part of the answer.".to_string(),
                ))
                .await;
            events.emit(RuntimeEvent::SaveSession);
            continue;
        }

        // Non-root subagent synthesis barrier: inject child results and continue.
        if let Some(synth) = hooks.synthesis {
            match synth.on_candidate_final(&result.content).await {
                Ok(Some(synthesis_msg)) => {
                    // Inject as a `user` message: mid-conversation `system`
                    // messages are not reliably surfaced by OpenAI-compatible
                    // providers, so child results would never reach the model.
                    history.push(ChatMessage::user(synthesis_msg)).await;
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    events.emit(RuntimeEvent::StreamError(e.to_string()));
                    if let Some(obs) = hooks.observer {
                        let msgs = history.get().await;
                        obs.on_failed(llm_rounds, &e.to_string(), &msgs);
                    }
                    return Err(e);
                }
            }
        }

        let final_content = if accumulated.is_empty() {
            result.content
        } else {
            format!("{accumulated}{}", result.content)
        };
        events.emit(RuntimeEvent::StreamDone {
            finish_reason: result.finish_reason,
        });
        events.emit(RuntimeEvent::SaveSession);
        if let Some(obs) = hooks.observer {
            let msgs = history.get().await;
            obs.on_completed(llm_rounds, &msgs);
        }
        return Ok(final_content);
    }
}

/// Append the config-switch hint to a mid-stream streaming failure, keeping
/// the original [`RuntimeError`] variant (timeout stays a timeout).
fn append_streaming_off_hint(e: RuntimeError) -> RuntimeError {
    const HINT: &str = " — set agent.subagent.streaming=false to fall back to non-streaming";
    match e {
        RuntimeError::StreamTimeout(msg) => RuntimeError::StreamTimeout(format!("{msg}{HINT}")),
        other => RuntimeError::Stream(format!("{other}{HINT}")),
    }
}

async fn complete_non_stream(
    llm: &dyn LlmPort,
    events: &dyn EventSink,
    messages: &[ChatMessage],
    tools: Option<Vec<crate::api::ToolDefinition>>,
) -> Result<StreamResult, RuntimeError> {
    events.emit(RuntimeEvent::Connecting {
        attempt: 1,
        max_retries: 1,
    });
    let completion = llm.chat_completion(messages.to_vec(), tools).await?;
    let content = completion.message.content.clone().unwrap_or_default();
    let reasoning = completion
        .message
        .reasoning_content
        .clone()
        .unwrap_or_default();
    let tool_calls = completion.message.tool_calls.clone().unwrap_or_default();
    let has_tool_calls = !tool_calls.is_empty() || completion.finish_reason == "tool_calls";

    if !content.is_empty() {
        events.emit(RuntimeEvent::ContentDelta(content.clone()));
    }
    if !reasoning.is_empty() {
        events.emit(RuntimeEvent::ReasoningDelta(reasoning.clone()));
    }
    if has_tool_calls {
        events.emit(RuntimeEvent::PreparingTools);
    }
    events.emit(RuntimeEvent::StreamDone {
        finish_reason: completion.finish_reason.clone(),
    });

    Ok(StreamResult {
        content,
        reasoning_content: reasoning,
        tool_calls,
        has_tool_calls,
        finish_reason: completion.finish_reason,
        usage: completion.usage,
        usage_recorded: completion.usage_recorded,
    })
}

/// Recover from an explicit model context-limit error once per model round.
///
/// Summary compaction is preferred because it changes the request view without
/// mutating the raw history. If no compactor is available (or it fails), advance
/// the sticky micro-compaction frontier and retry only when the view actually
/// shrinks.
async fn recover_context_limit(
    compactor: Option<&dyn Compactor>,
    history: &dyn HistoryStore,
    state: &mut LoopTurnState,
    current_view: &[ChatMessage],
    system_messages: &[ChatMessage],
    events: &dyn EventSink,
    compaction_state: Option<&(dyn Fn(Option<CompactionState>) + Send + Sync)>,
) -> bool {
    if state.context_limit_recovery_attempted {
        return false;
    }
    state.context_limit_recovery_attempted = true;
    let before = request_size_chars(current_view);
    let mut summary = state.compacted_summary.clone();
    let mut boundary = state.compaction_boundary;
    let mut frontier = state.micro_compact_frontier;

    if let Some(compactor) = compactor {
        events.emit(RuntimeEvent::CompactionStarted);
        if let Some(new_summary) = compactor.compact(history).await {
            if !new_summary.trim().is_empty() {
                let fresh = history.get().await;
                let candidate_boundary = split_for_compaction(&fresh).0.len();
                let candidate_frontier = frontier.max(candidate_boundary).min(fresh.len());
                if view_chars(
                    &fresh,
                    system_messages,
                    &new_summary,
                    candidate_boundary,
                    candidate_frontier,
                ) < before
                {
                    boundary = candidate_boundary;
                    frontier = candidate_frontier;
                    summary = new_summary;
                    state.compacted_summary = summary;
                    state.compaction_boundary = boundary;
                    state.micro_compact_frontier = frontier;
                    emit_compaction_view_change(compaction_state, state);
                    events.emit(RuntimeEvent::ContextCompacted {
                        summary_chars: state.compacted_summary.chars().count(),
                        compressed_len: boundary,
                    });
                    events.emit(RuntimeEvent::SaveSession);
                    return true;
                }
            }
        }
    }

    let raw = history.get().await;
    let boundary = boundary.min(raw.len());
    let current_frontier = frontier.max(boundary).min(raw.len());
    let advanced = advance_frontier(&raw, MICRO_COMPACT_KEEP_TOOL_RESULTS);
    if advanced > current_frontier {
        let candidate_frontier = advanced;
        if view_chars(
            &raw,
            system_messages,
            &summary,
            boundary,
            candidate_frontier,
        ) < before
        {
            state.compacted_summary = summary;
            state.compaction_boundary = boundary;
            state.micro_compact_frontier = candidate_frontier;
            emit_compaction_view_change(compaction_state, state);
            events.emit(RuntimeEvent::SaveSession);
            return true;
        }
    }

    false
}

/// Size of the request view assembled from `raw` under the given compaction
/// state. Used by context-limit recovery to verify that a recovery actually
/// shrinks the next request before retrying.
fn view_chars(
    raw: &[ChatMessage],
    system_messages: &[ChatMessage],
    summary: &str,
    boundary: usize,
    frontier: usize,
) -> usize {
    let boundary = boundary.min(raw.len());
    let frontier = frontier.max(boundary).min(raw.len());
    let tail = build_request_tail(raw, boundary, frontier);
    if summary.trim().is_empty() {
        let mut m = Vec::with_capacity(system_messages.len() + tail.len());
        m.extend_from_slice(system_messages);
        m.extend(tail);
        request_size_chars(&m)
    } else {
        let m =
            super::compaction::assemble_post_compaction_history(system_messages, summary, &tail);
        request_size_chars(&m)
    }
}

fn emit_compaction_view_change(
    compaction_state: Option<&(dyn Fn(Option<CompactionState>) + Send + Sync)>,
    state: &LoopTurnState,
) {
    if let Some(observer) = compaction_state {
        observer(state.export_compaction_state());
    }
}

async fn dispatch_ask(
    interaction: Option<&dyn InteractionPort>,
    args: &serde_json::Value,
) -> String {
    if let Some(port) = interaction {
        port.ask_user_question(args).await
    } else {
        // Headless/CI degradation (failed-subagent recovery D5): do not leave
        // the loop to spin on an unavailable question tool. Tell the model
        // explicitly that no interactive user exists and it must proceed
        // autonomously — take over remaining work using any progress
        // snapshot from the failed subagent(s).
        serde_json::json!({
            "success": false,
            "error": "ask_user_question is not available on this path",
            "guidance": "No interactive user is available (headless/CI). Do not block, re-ask, or declare the task failed: proceed autonomously — take over the remaining work yourself, using the failed subagent's failure.progress (completed_steps/artifacts) as the starting point. Re-dispatch with task overrides (max_rounds_override/timeout_secs_override) only if that can proceed without user input."
        })
        .to_string()
    }
}

fn parse_error_guidance(tool_name: &str, err: &str, raw_args: &str) -> String {
    let preview: String = raw_args.chars().take(500).collect();
    format!(
        "\n\n---\n## ⚠️ Tool Argument Parse Warning\n\
         Your previous tool call to `{tool_name}` had malformed JSON arguments.\n\
         **Parse error**: {err}\n\
         **Raw arguments received** (may be truncated):\n```json\n{preview}\n```\n\
         **Please retry** with properly escaped JSON. Common issues:\n\
         - Regex patterns with backslashes: use `\\\\` instead of `\\`\n\
         - Quotes inside patterns: use `\\\"` instead of `\"`\n\
         - Ensure all strings are properly closed with `\"`"
    )
}

/// Whether lenient-parse recovered at least one non-internal field.
fn recovered_useful_fields(args: &serde_json::Value) -> bool {
    args.as_object()
        .map(|obj| obj.keys().any(|k| !k.starts_with('_')))
        .unwrap_or(false)
}

/// Estimate the fixed request-body overhead (tool definitions) in chars.
///
/// Tool definitions are sent every request but live outside `messages`, so
/// [`request_size_chars`] cannot see them. When `use_tool_definitions` is on
/// we serialize the current definitions and add their length to the
/// compaction estimate. Returns 0 when the frontend injects tools
/// server-side (TUI daemon path, `use_tool_definitions = false`) or in
/// plan mode (tools disabled).
fn fixed_tool_def_chars(
    tools: &dyn ToolPort,
    stream_style: StreamStyle,
    config: &RuntimeConfig,
) -> usize {
    if !stream_style.use_tool_definitions || config.plan_mode {
        return 0;
    }
    let defs = tools.definitions();
    if defs.is_empty() {
        return 0;
    }
    serde_json::to_string(&defs).map(|s| s.len()).unwrap_or(0)
}

/// Build a [`Calibration`] from the last real usage, if available.
///
/// Returns `None` before the first successful round (no measurement yet) or
/// when the stored char count is zero (ratio would be undefined).
fn build_calibration(state: &LoopTurnState) -> Option<Calibration> {
    match (state.last_measured_prompt_tokens, state.last_request_chars) {
        (Some(tokens), Some(chars)) if chars > 0 => Some(Calibration {
            last_measured_tokens: tokens,
            last_request_chars: chars,
        }),
        _ => None,
    }
}

async fn schedule_compact(
    events: &dyn EventSink,
    state: &mut LoopTurnState,
    history: &dyn HistoryStore,
    tool_call_id: &str,
) {
    events.emit(RuntimeEvent::ToolStart {
        name: "compact".to_string(),
        args: serde_json::json!({}),
    });
    state.compact_requested = true;
    events.emit(RuntimeEvent::ToolResult {
        name: "compact".to_string(),
        args: serde_json::json!({}),
        content: "Conversation will be compacted before the next step.".to_string(),
        metadata: None,
    });
    history
        .push(ChatMessage::tool(
            tool_call_id,
            r#"{"success":true,"content":"Compaction scheduled"}"#,
        ))
        .await;
}

async fn append_to_last_tool(history: &dyn HistoryStore, suffix: &str) {
    let mut msgs = history.get().await;
    if let Some(last) = msgs.last_mut() {
        if last.role == "tool" {
            if let Some(ref mut content) = last.content {
                content.push_str(suffix);
            }
        }
    }
    history.replace(msgs).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recovered_useful_fields_true_when_real_keys_present() {
        assert!(recovered_useful_fields(&json!({"path": "a.rs"})));
        assert!(recovered_useful_fields(
            &json!({"pattern": "x", "_partial": true})
        ));
    }

    #[test]
    fn recovered_useful_fields_false_for_empty_or_internal_only() {
        assert!(!recovered_useful_fields(&json!({})));
        assert!(!recovered_useful_fields(&json!({"_error": "x"})));
        assert!(!recovered_useful_fields(&json!(null)));
    }

    /// Headless degradation (failed-subagent recovery D5): with no
    /// InteractionPort, `ask_user_question` must return a machine-readable
    /// failure plus explicit autonomous-takeover guidance instead of a bare
    /// error the model could retry or block on.
    #[tokio::test]
    async fn dispatch_ask_without_port_returns_takeover_guidance() {
        let answer = dispatch_ask(None, &json!({"question": "retry?"})).await;
        let parsed: serde_json::Value = serde_json::from_str(&answer).expect("answer is JSON");
        assert_eq!(parsed["success"], false);
        assert!(
            parsed["error"]
                .as_str()
                .is_some_and(|e| e.contains("not available")),
            "error field explains unavailability: {parsed}"
        );
        let guidance = parsed["guidance"].as_str().expect("guidance present");
        assert!(guidance.contains("proceed autonomously"));
        assert!(guidance.contains("take over the remaining work"));
        assert!(guidance.contains("failure.progress"));
        assert!(guidance.contains("headless/CI"));
    }

    /// With an InteractionPort present, dispatch must route to it (the port's
    /// answer is returned verbatim — here a sentinel proving the port ran).
    #[tokio::test]
    async fn dispatch_ask_with_port_routes_to_interaction() {
        struct RecordingPort;
        #[async_trait::async_trait]
        impl InteractionPort for RecordingPort {
            async fn ask_user_question(&self, _args: &serde_json::Value) -> String {
                "PORT_WAS_CALLED".to_string()
            }
        }
        let port = RecordingPort;
        let answer = dispatch_ask(Some(&port), &json!({"question": "retry?"})).await;
        assert_eq!(answer, "PORT_WAS_CALLED");
    }

    #[test]
    fn parse_error_guidance_mentions_tool_and_error() {
        let g = parse_error_guidance("grep", "expected `,`", r#"{"pattern":"\d"#);
        assert!(g.contains("grep"));
        assert!(g.contains("expected `,`"));
        assert!(g.contains("Tool Argument Parse Warning"));
    }

    #[test]
    fn max_consecutive_parse_errors_is_three() {
        assert_eq!(MAX_CONSECUTIVE_PARSE_ERRORS, 3);
    }
}
