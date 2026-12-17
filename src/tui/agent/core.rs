//! TUI agent loop — thin facade over `agent::runtime::run_agent_loop`.

use super::adapters::{
    ApiPlannerPort, DaemonLlmPort, DaemonTaskProgress, DaemonToolPort, RootSynthesisPort,
    TuiCompactor, TuiEventSink, TuiInteractionPort,
};
use super::{AgentError, AgentLoop};
use crate::agent::runtime::{
    run_agent_loop, LoopHooks, LoopTurnState, MutexHistoryStore, RunLoopArgs, RuntimeConfig,
    StreamStyle,
};
use std::sync::Arc;

impl AgentLoop {
    /// Core LLM loop: stream, handle tools, compaction, etc.
    ///
    /// Control flow lives in `agent::runtime::run_agent_loop`. This method only
    /// builds TUI ports (daemon LLM/tools, permission UI, auto-compactor) and
    /// maps `RuntimeError` → `AgentError`.
    pub(super) async fn run_agent_loop(&mut self) -> Result<(), AgentError> {
        let llm = DaemonLlmPort::with_context(
            self.client.clone(),
            self.session_id.clone(),
            crate::usage::UsagePurpose::Main,
        );
        let events = TuiEventSink::with_session(self.event_tx.clone(), self.session_id.clone());
        let tools = DaemonToolPort::new(
            self.client.clone(),
            self.event_tx.clone(),
            self.hook_manager.clone(),
            self.session_id.clone(),
            self.subagent_timeout_secs,
            self.agent_generation,
        );
        let history = MutexHistoryStore::new(self.conversation_history.clone());
        let interaction = TuiInteractionPort::new(self.event_tx.clone());

        let compacted_summary = Arc::new(tokio::sync::Mutex::new(self.compacted_summary.clone()));
        let compactor = TuiCompactor::with_session(
            self.client.clone(),
            self.event_tx.clone(),
            self.memory_manager.clone(),
            compacted_summary.clone(),
            self.session_id.clone(),
        );

        let planner = self.planner_client.clone().map(ApiPlannerPort::new);

        let config = RuntimeConfig {
            max_rounds: self.max_rounds,
            plan_mode: self.plan_mode,
            subagent_timeout_secs: self.subagent_timeout_secs,
            context_window: self.context_window,
            max_tokens: self.max_tokens,
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            agent_generation: self.agent_generation,
            stream_max_retries: self.stream_max_retries,
            stream_idle_timeout_secs: self.stream_idle_timeout_secs,
            usage_recorder: None,
        };

        let mut state = LoopTurnState {
            compact_requested: self.compact_requested,
            compaction_failed: self.compaction_failed,
            preparing_tools_fired: self.preparing_tools_fired,
            rounds_since_plan: self.rounds_since_plan,
            compacted_summary: self.compacted_summary.clone(),
            compaction_boundary: self.compaction_boundary,
            micro_compact_frontier: 0,
            consecutive_parse_errors: 0,
            rounds_since_task_mgmt: 0,
            last_measured_prompt_tokens: None,
            last_request_chars: None,
            micro_compact_attempted: false,
            context_limit_recovery_attempted: false,
            length_continuations: 0,
            stream_deltas_emitted: false,
        };

        let planner_ref = planner
            .as_ref()
            .map(|p| p as &dyn crate::agent::runtime::PlannerPort);

        // Best-effort task-board nudge over the daemon. Holds its own client clone.
        let task_progress = DaemonTaskProgress::new(self.client.clone());
        let task_progress_ref: &dyn crate::agent::runtime::TaskProgressPort = &task_progress;

        // Root finalize-join: wait for ready background subagent results at
        // turn end and inject them as a <child-results> continuation.
        let synthesis = RootSynthesisPort::new(
            self.client.clone(),
            self.session_id.clone(),
            self.agent_generation,
        );
        let synthesis_ref: &dyn crate::agent::runtime::SynthesisPort = &synthesis;

        let result = run_agent_loop(RunLoopArgs {
            llm: &llm,
            tools: &tools,
            events: &events,
            history: &history,
            config: &config,
            state: &mut state,
            stream_style: StreamStyle::tui_daemon(),
            hooks: LoopHooks {
                compactor: Some(&compactor),
                compaction_state: None,
                interaction: Some(&interaction),
                planner: planner_ref,
                stuck_detector: Some(&mut self.stuck_detector),
                token_counter: Some(&self.token_counter),
                synthesis: Some(synthesis_ref),
                observer: None,
                task_progress: Some(task_progress_ref),
                inbox: None,
                session: None,
            },
            system_messages: &self.assembled_system_messages,
        })
        .await;

        // Sync mutable flags back onto AgentLoop for the next turn / compact_only.
        self.compact_requested = state.compact_requested;
        self.compaction_failed = state.compaction_failed;
        self.preparing_tools_fired = state.preparing_tools_fired;
        self.rounds_since_plan = state.rounds_since_plan;
        self.compaction_boundary = state.compaction_boundary;
        self.compacted_summary = compacted_summary.lock().await.clone();
        if self.compacted_summary.is_empty() {
            self.compacted_summary = state.compacted_summary;
        }

        result.map(|_| ()).map_err(AgentError::from)
    }
}
