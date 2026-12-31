//! Application main loop — event handling, layout, and daemon lifecycle.

mod continuation;
mod event;
mod event_key;
mod input;
mod render;
mod server_side;
pub mod turn;
pub mod types;

pub use types::*;

use crate::api::ChatMessage;
use crate::context::TurnRecord;
use crate::prompts::{self, AssembledInstructions, PromptContext};

/// Display-only origin decoded from a loaded session's optional metadata.
/// Unknown metadata never populates this; interactive sessions stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOrigin {
    pub automation_name: String,
    pub triggered_at: Option<String>,
    /// `Some` when the session came from an IM connector
    /// (`origin == "connector:<platform>"`); `automation_name`/`triggered_at`
    /// stay empty in that case.
    pub connector: Option<ConnectorOrigin>,
}

/// Platform + chat of a connector-created session, as recorded by the daemon
/// in `metadata.connector_chat` (optional) / `metadata.connector_thread`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorOrigin {
    pub platform: String,
    pub chat_id: Option<String>,
}

/// Last `n` characters of `text`, never slicing inside a multi-byte char.
fn tail_chars(text: &str, n: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(n)..].iter().collect()
}

/// Nicer platform name for the badge (`feishu` → `Feishu`), mirroring the
/// connector's own session-name prefix.
fn platform_label(platform: &str) -> String {
    let mut chars = platform.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Chat-id suffix in the badge: the last 8 characters, matching the session
/// name the connector itself minted (`tail_chars(&msg.chat_id, 8)`).
const CONNECTOR_CHAT_TAIL: usize = 8;

impl SessionOrigin {
    fn from_metadata(
        metadata: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Option<Self> {
        let origin = metadata.get("origin").and_then(|value| value.as_str());
        let string = |key: &str| {
            metadata
                .get(key)
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        // Connector sessions: `origin = "connector:<platform>"`. Display-only,
        // exactly like the automation branch below.
        if let Some(platform) = origin.and_then(|value| value.strip_prefix("connector:")) {
            if platform.is_empty() {
                return None;
            }
            return Some(Self {
                automation_name: String::new(),
                triggered_at: None,
                connector: Some(ConnectorOrigin {
                    platform: platform.to_string(),
                    chat_id: string("connector_chat"),
                }),
            });
        }
        if origin != Some("automation") {
            return None;
        }
        Some(Self {
            automation_name: string("automation_name")
                .or_else(|| string("automation_id"))
                // Empty = unnamed automation; `label()` renders the bare
                // "Automation" badge, matching the Web.
                .unwrap_or_default(),
            triggered_at: string("triggered_at"),
            connector: None,
        })
    }

    pub fn label(&self) -> String {
        if let Some(connector) = &self.connector {
            let platform = platform_label(&connector.platform);
            return match connector.chat_id.as_deref().filter(|chat| !chat.is_empty()) {
                Some(chat) => format!("{platform} · {}", tail_chars(chat, CONNECTOR_CHAT_TAIL)),
                None => platform,
            };
        }
        let mut label = "Automation".to_string();
        if !self.automation_name.is_empty() {
            label.push_str(" · ");
            label.push_str(&self.automation_name);
        }
        if let Some(timestamp) = &self.triggered_at {
            label.push_str(" · ");
            label.push_str(&format_triggered_at(timestamp));
        }
        label
    }

    /// Metadata sufficient to rebuild this origin. Used when the TUI replays a
    /// `HistoryLoaded` for the very same session (e.g. a failed `/clear`),
    /// where `metadata: None` means "this event carries no metadata", not
    /// "the session has no origin".
    pub fn metadata(&self) -> std::collections::HashMap<String, serde_json::Value> {
        let mut metadata = std::collections::HashMap::new();
        // A connector origin must never be written back as an automation one:
        // the automation branch would then show an empty/`automation_name`.
        if let Some(connector) = &self.connector {
            metadata.insert(
                "origin".to_string(),
                serde_json::json!(format!("connector:{}", connector.platform)),
            );
            if let Some(chat_id) = connector.chat_id.as_deref().filter(|c| !c.is_empty()) {
                metadata.insert("connector_chat".to_string(), serde_json::json!(chat_id));
            }
            return metadata;
        }
        metadata.insert("origin".to_string(), serde_json::json!("automation"));
        metadata.insert(
            "automation_name".to_string(),
            serde_json::json!(self.automation_name),
        );
        if let Some(triggered_at) = &self.triggered_at {
            metadata.insert("triggered_at".to_string(), serde_json::json!(triggered_at));
        }
        metadata
    }
}

/// Compact `MM/DD HH:MM` form of an ISO timestamp, matching the Web title.
///
/// `triggered_at` comes from daemon metadata, so it is untrusted: a value that
/// is not plain ASCII, or shorter than the fixed-width ISO prefix, is shown
/// verbatim rather than sliced into a panic (or inside a multi-byte char).
fn format_triggered_at(timestamp: &str) -> String {
    if timestamp.is_ascii() && timestamp.len() >= 16 {
        format!(
            "{}/{} {}",
            &timestamp[5..7],
            &timestamp[8..10],
            &timestamp[11..16]
        )
    } else {
        timestamp.to_string()
    }
}
use crate::runtime::command::CommandRouter;
use crate::runtime::context::ContextAssembler;
use crate::runtime::hooks::HookManager;
use crate::runtime::interaction::InteractionService;
use crate::runtime::interaction_tui::TuiInteractionService;
use crate::state::agent_phase::{AgentPhase, TurnAbortReason, TurnId};
use crate::tui::client::DaemonClient;
use crate::tui::components::input::InputBox;
use crate::tui::components::inspector::InspectorComponent;
use crate::tui::components::model_picker::ModelPickerState;
use crate::tui::components::permission::PermissionState;
use crate::tui::components::plan_panel::PlanPanelState;
use crate::tui::components::question::QuestionState;
use crate::tui::components::session::SessionState;
use crate::tui::components::subagent_focus_view::FocusViewState;
use crate::tui::components::subagent_tree::SubagentTree;
use crate::tui::components::turn_picker::TurnPickerState;
use crate::tui::components::undo_scope_picker::UndoScopePickerState;
use crossterm::event::EnableBracketedPaste;
use ratatui::Terminal;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::RwLock;

/// A queued turn with separate user-facing text and agent-facing input.
///
/// `continuation` carries a claimed task-group delivery for a synthetic
/// continuation turn. When set, the turn injects the delivered child results
/// as a system message (no visible user row) instead of a user prompt.
#[derive(Debug, Clone)]
pub struct PendingInput {
    pub display_text: String,
    pub agent_input: String,
    pub continuation: Option<crate::tui::client::TaskGroupDeliveryResponse>,
}

impl PendingInput {
    pub fn new(text: String) -> Self {
        Self {
            display_text: text.clone(),
            agent_input: text,
            continuation: None,
        }
    }

    pub fn internal(display_text: String, agent_input: String) -> Self {
        Self {
            display_text,
            agent_input,
            continuation: None,
        }
    }

    /// A synthetic continuation turn that consumes a claimed task-group
    /// delivery. No visible user row is added; the delivery is injected as a
    /// structured system message.
    pub fn continuation(delivery: crate::tui::client::TaskGroupDeliveryResponse) -> Self {
        Self {
            display_text: String::new(),
            agent_input: String::new(),
            continuation: Some(delivery),
        }
    }

    pub fn is_continuation(&self) -> bool {
        self.continuation.is_some()
    }
}

/// Bookkeeping for one rendered bang shell block (see `App::shell_blocks`).
#[derive(Debug, Clone)]
pub struct ShellBlock {
    pub msg_index: usize,
    pub done: bool,
}

/// Application state for the TUI.
pub struct App {
    pub daemon_client: DaemonClient,
    pub input_box: InputBox,
    pub committed_messages: Vec<UIMessage>,
    /// Expanded tool-run groups: message index of each group's FIRST member.
    /// See `tui::components::tool_runs` for the grouping derivation.
    pub tool_run_expanded: std::collections::HashSet<usize>,
    /// Live `!` bang shell blocks (daemon-owned persistent shell), keyed by
    /// the daemon's generation: which `committed_messages` index renders the
    /// block and whether it is finished (later events for a finished
    /// generation are ignored). Cleared whenever `committed_messages` is
    /// cleared (`/clear`, Ctrl+L) so indices never go stale.
    pub shell_blocks: HashMap<u64, ShellBlock>,
    pub streaming_content: String,
    pub streaming_active: bool,
    pub token_counter: crate::api::token_counter::TokenCounter,
    /// Current session's cumulative usage summary (from daemon events or the
    /// local ledger after each turn). `None` until first report.
    pub session_usage: Option<crate::usage::UsageAggregate>,
    pub phase: AgentPhase,
    /// When true, phase-changing events from a just-cancelled turn are ignored
    /// to prevent stale events (e.g. StreamDone, ToolResult) from overriding
    /// the Idle phase back to Thinking. Set by `/clear` and
    /// `cancel_current_turn`; cleared when a new turn starts.
    suppress_phase_updates: bool,
    pub session_id: String,
    pub session_name: String,
    pub session_origin: Option<SessionOrigin>,
    pub last_tool_name: Option<String>,
    pub last_abort_reason: Option<TurnAbortReason>,
    pub scroll_offset: u16,
    pub user_scrolled: bool,
    /// Shared conversation history — all Turns in this session read/write
    /// through this Arc, so each Turn inherits the accumulated context.
    pub conversation_history: Arc<TokioMutex<Vec<ChatMessage>>>,
    /// Serializes session persistence so Turn-complete saves and exit flush
    /// cannot race (last-writer-wins with a stale snapshot).
    session_save_lock: Arc<TokioMutex<()>>,
    /// Set after a successful exit flush. In-flight `spawn_save_session` tasks
    /// observe this under the save lock and skip so they cannot overwrite the
    /// final snapshot with a UI clone taken earlier in the session.
    session_exit_saved: Arc<std::sync::atomic::AtomicBool>,
    /// Sticky for the current session once the daemon can extend its history
    /// independently (server-side runs or background continuations). Generic
    /// TUI saves become read-only observers after this flips to true.
    ///
    /// The flag is shared with already-spawned save tasks so they can recheck
    /// ownership after acquiring `session_save_lock`.
    daemon_owns_session_history: Arc<std::sync::atomic::AtomicBool>,
    /// True only for the locally minted startup id until it is first persisted.
    /// Existing/daemon-created sessions must never be recreated from a stale
    /// TUI history snapshot when a server-side run starts.
    session_needs_initial_upsert: Arc<std::sync::atomic::AtomicBool>,
    /// Pending user inputs queued while a Turn is running.
    pub pending_inputs: VecDeque<PendingInput>,
    /// Pending (sent, not yet consumed) messages per subagent node id.
    pub pending_child_messages: HashMap<String, Vec<PendingChildMessage>>,
    /// Active child-message input inside the focus view (`i` to enter).
    pub focus_input: Option<InputBox>,
    /// `(node_id, message_id)` of the head delete currently awaiting the
    /// daemon's answer (`d` in the focus view). A second `d` on the same head
    /// is dropped while set, so a double-press cannot fire two DELETEs for
    /// one message (the second would 404 and mis-report "already read").
    /// Cleared on `ChildMessageRemoved` / `ChildMessageDeleteFailed`.
    pub child_delete_in_flight: Option<(String, String)>,
    /// Handle for the currently executing Turn (None when idle).
    pub current_turn_handle: Option<tokio::task::JoinHandle<()>>,
    /// ID of the currently executing turn (for lifecycle tracking).
    pub current_turn_id: Option<TurnId>,
    /// Coordinator-owned task generation for this session. Incremented on
    /// `/clear`/reset; ready root-direct task groups are claimed at this
    /// generation. Stale-generation deliveries are rejected by the daemon.
    pub agent_generation: u64,
    /// Instant of the last task-group claim poll. Throttles the 100ms Tick
    /// path to a 500ms claim interval so idle polling does not generate
    /// excessive HTTP traffic.
    last_claim_attempt: Option<std::time::Instant>,
    /// Number of completed turns (for UI / debugging).
    pub turn_count: usize,
    /// Per-turn records for `/undo` interactive rollback.  Each entry is
    /// pushed in `record_turn_start` (called from `spawn_agent_turn`) and
    /// finalized in `finalize_turn_end` (called from the `TurnComplete`
    /// handler).
    pub turn_records: Vec<TurnRecord>,
    /// Current compaction boundary (index into conversation_history). Turns
    /// before this index are summarized; `/undo` picker filters them out.
    pub compaction_boundary: usize,
    /// Whether the `/undo` turn-picker popup is open.
    pub undo_picker_open: bool,
    /// Active turn-picker popup state for the `/undo` flow (`None` when closed).
    /// Set by `open_undo_picker`; consumed by Enter (-> scope picker) / Esc.
    pub turn_picker: Option<TurnPickerState>,
    /// Active undo-scope picker popup state for the `/undo` flow (`None` when
    /// closed).  Set after a turn is selected in the turn picker.
    pub scope_picker: Option<UndoScopePickerState>,
    /// Turn id chosen in the turn picker, held until the scope is confirmed in
    /// the scope picker (then consumed by the `UndoRequested` event handler).
    pub pending_undo_turn_id: Option<String>,
    /// Active model picker popup state for the `/model` flow (`None` when
    /// closed). Set by `open_model_picker`; consumed by Enter / Esc.
    pub model_picker: Option<ModelPickerState>,
    pub mode: AgentMode,
    /// Previous mode before entering PlanMode via toggle (Ctrl+P or /plan).
    /// Used to restore the correct mode when toggling back.
    pub previous_mode: Option<AgentMode>,
    /// When true, Submit triggers a server-side daemon run (POST /run) and
    /// the SSE reader renders events, instead of the client-side loop
    /// (chat_stream + DaemonToolPort). Toggled via `/server-side`.
    pub server_side_loop: bool,
    /// True while a daemon-owned server-side run is active. The client-side
    /// handle remains empty for those runs because aborting the submit request
    /// cannot cancel work the daemon has already accepted.
    server_side_turn_active: bool,
    /// Join handle of the daemon session-event SSE reader (server-side mode).
    /// Recreated on each server-side run and on session switch so the
    /// subscription always follows the current session id (abort + respawn).
    /// Always the **real** reader task (prelude included, see
    /// `spawn_session_event_reader_with_prelude`) — never an outer wrapper —
    /// so `abort()` on respawn cancels the SSE connection itself rather than
    /// detaching it (N-1: a detached reader double-delivered every event).
    session_event_reader: Option<tokio::task::JoinHandle<()>>,
    session_event_last_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Join handle of the daemon subagent trace SSE reader (server-side mode).
    trace_event_reader: Option<tokio::task::JoinHandle<()>>,
    /// Join handle of the global-events reader, recreated when the active
    /// session changes so background-result filtering remains session-scoped.
    global_event_reader: Option<tokio::task::JoinHandle<()>>,
    /// Pre-assembled system messages (layered instructions from PromptAssembler).
    /// Cloned into each new AgentLoop so every Turn inherits the same base instructions.
    pub assembled_instructions: AssembledInstructions,
    /// Turn context inspector snapshots (ring buffer, max 50).
    pub turn_contexts: Vec<TurnContext>,
    /// Partial context captured during process_input_inner, finalized after turn completes.
    pub pending_context: Option<PartialTurnContext>,
    /// Channel sender for agent/input events
    event_tx: mpsc::UnboundedSender<AppEvent>,
    /// Channel receiver
    event_rx: mpsc::UnboundedReceiver<AppEvent>,
    should_quit: bool,
    pub permission_state: PermissionState,
    pub question_state: QuestionState,
    pub session_state: SessionState,
    pub memory_state: crate::tui::components::memory::MemoryState,
    pub plan_panel_state: PlanPanelState,
    /// Subagent execution tree for the current turn.
    subagent_tree: SubagentTree,
    /// Subagent tree snapshots for completed turns, keyed by turn_id string.
    subagent_history: HashMap<String, SubagentTree>,
    /// Full-screen subagent focus view state (None = not active).
    pub subagent_focus: Option<FocusViewState>,
    /// Selected index in the subagent status bar.
    pub subagent_status_bar_selected: usize,
    /// Scoped agent navigation state: current view frame + back stack.
    pub agent_navigation: crate::tui::app::types::AgentNavigationState,
    /// Whether the status bar has keyboard focus (Tab toggles).
    pub subagent_status_bar_focused: bool,
    pub mouse_capture_enabled: bool,
    pub mouse_capture_toggle: Option<bool>,
    /// Shared settings handle — updated by the config watcher on file change.
    pub settings_lock: crate::config::watcher::SettingsHandle,
    /// Turn inspector panel for browsing context snapshots.
    pub inspector: InspectorComponent,

    /// Timestamp of last Ctrl+C press for double-press detection
    last_ctrl_c: Option<std::time::Instant>,
    /// True while a tool is executing (for spinner animation)
    pub has_running_tool: bool,
    /// Spinner animation frame (0-9), advanced on Tick when has_running_tool
    pub spinner_frame: u8,
    /// When the current turn started (for elapsed-time display).
    turn_started_at: Option<std::time::Instant>,
    /// Completion timestamps for subagent nodes — used by the focus view
    /// selector to dim completed subagents and remove them after a delay.
    /// Cleared on a new turn (Submit).
    pub completed_at: HashMap<String, std::time::Instant>,
    /// Cancellation flag for blocking input reader task
    shutdown_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,

    /// Completion engine for @ and / auto-completion.
    pub completion_engine: Option<crate::tui::completion::CompletionEngine>,
    /// Current completion state (None = no active completion).
    pub completion_state: Option<CompletionState>,
    /// Shared, optional transcript store for browsing completed subagent records.
    pub transcript_store: Option<std::sync::Arc<crate::transcript::SubagentTranscriptStore>>,
    /// External skill registry for resolving slash commands.
    pub external_skill_registry: Option<std::sync::Arc<crate::knowledge::ExternalSkillRegistry>>,
    /// Hook manager for lifecycle event hooks (SessionStart, Stop, etc.).
    pub hook_manager: std::sync::Arc<HookManager>,
    /// Prompt context shared with each AgentLoop for per-turn reminder construction.
    pub prompt_context: std::sync::Arc<PromptContext>,
    /// Memory manager for cross-session memory (extraction, storage, recall, consolidation).
    pub memory_manager: std::sync::Arc<crate::context::MemoryManager>,
    /// Memories recalled at session startup; injected into compact turns' PromptContext.
    pub(crate) startup_memories: Vec<String>,
    /// CodeGraph availability (sync probe result), refreshed from settings.
    pub codegraph_status: crate::mcp::codegraph::CodegraphInstallState,
    /// Sticky session flag: shell ran outside OS sandbox (degrade / disabled).
    /// Cleared on `/clear` / new session reset paths that rebuild App state.
    pub sandbox_bypassed_session: bool,
    /// Command router for slash command dispatch (replaces Comet-specific routing).
    pub command_router: Option<CommandRouter>,
    /// Interaction service for runtime user interaction (ask, confirm).
    pub interaction_service: Option<Arc<dyn InteractionService>>,
    /// Shared workflow state handle (e.g. Comet phase: "open", "design", "build").
    pub workflow_state: Option<Arc<RwLock<String>>>,
}

impl App {
    /// Resolve the initial `server_side_loop` flag from settings.
    /// `agent.client_side_loop = true` opts back into the legacy client-side
    /// loop; the default (false) runs the server-side loop.
    pub(crate) fn server_side_loop_from_settings(settings: &crate::config::Settings) -> bool {
        !settings.agent.client_side_loop
    }

    pub fn new(
        daemon_client: DaemonClient,
        session_id: String,
        settings_lock: crate::config::watcher::SettingsHandle,
    ) -> Self {
        // One-time legacy session migration (idempotent via marker file).
        crate::context::migration::migrate_legacy_sessions();

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        // Build layered instructions from settings + context
        let settings = {
            let guard = settings_lock.read().expect("lock poisoned: settings");
            guard.clone()
        };
        // Initial mode mirrors settings.agent.plan_mode (same as Self fields below).
        let initial_mode = if settings.agent.plan_mode {
            AgentMode::PlanMode
        } else {
            AgentMode::Normal
        };
        let prompt_ctx = PromptContext::new()
            .with_cwd(
                std::env::current_dir()
                    .unwrap_or_else(|_| std::path::PathBuf::from("."))
                    .display()
                    .to_string(),
            )
            .with_shell(std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string()))
            .with_sandbox(initial_mode.prompt_sandbox_mode())
            .with_approval(initial_mode.prompt_approval_policy());
        let prompt_ctx = prompt_ctx.with_collaboration(
            settings
                .prompt
                .collaboration_mode
                .clone()
                .unwrap_or_default(),
        );
        let prompt_ctx =
            prompt_ctx.with_codegraph_state(crate::mcp::codegraph::probe_install_state(&settings));

        // Cache user global instructions & rules for Layers 7/8 in system prompt
        let prompt_ctx = prompt_ctx
            .with_user_global_instructions(crate::utils::project::read_user_global_instructions());
        let prompt_ctx =
            prompt_ctx.with_user_global_rules(crate::utils::project::read_user_global_rules());
        // Skill discovery (SkillLoader + ExternalSkillRegistry) involves
        // synchronous disk I/O that can take 50-200ms on systems with many
        // skills. It is spawned in a background blocking task and delivered
        // via AppEvent::SkillsReady so it never delays the first rendered
        // frame. The App starts with an empty inventory; the event handler
        // re-assembles the system prompt when results arrive.
        let prompt_ctx = prompt_ctx.with_skills(Vec::new());

        // ── Generic Agent Runtime: CommandRouter (workflow.yaml deferred) ─
        let builtin_commands = crate::tui::completion::CompletionEngine::default_builtin_commands();
        let builtin_command_names: Vec<String> =
            builtin_commands.iter().map(|c| c.name.clone()).collect();
        let command_router = CommandRouter::new(builtin_command_names);

        let context_assembler: Option<Arc<ContextAssembler>> = None;
        let workflow_state: Option<Arc<RwLock<String>>> = None;
        let external_skill_registry: Option<crate::knowledge::ExternalSkillRegistry> = None;

        // Spawn background skill discovery + workflow.yaml parsing (shared
        // with the `/skills` reload path via `discover_skills_payload`).
        {
            let tx = event_tx.clone();
            tokio::task::spawn_blocking(move || {
                let payload = discover_skills_payload();
                let _ = tx.send(AppEvent::SkillsReady(Box::new(payload)));
            });
        }

        // Load WGENTY.md and AGENTS.md sections from project root
        let project_root =
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let wgenty_sections = crate::utils::project::read_wgenty_md_sections(&project_root);
        let agents_sections = crate::utils::project::read_agents_md_sections(&project_root);
        crate::utils::startup_timing::mark("app new: wgenty/agents sections read");

        // Static project/user instruction files live in the system cascade
        // (Layers 7–10). Per-turn <system-reminder> is hook-only and starts empty.
        let mut prompt_ctx = prompt_ctx
            .with_wgenty_md(wgenty_sections)
            .with_agents_md(agents_sections)
            .with_project_root(project_root.clone());

        // Inject context assembler from workflow config (Generic Agent Runtime)
        if let Some(assembler) = context_assembler.clone() {
            prompt_ctx.context_assembler = Some(assembler);
        }

        let assembled = prompts::assemble_instructions(&settings, &prompt_ctx);
        crate::utils::startup_timing::mark("app new: prompt assembled");
        // Dialogue-only history: system layers are prepended each API round and
        // must not be seeded into (or duplicated by) conversation_history.
        let conversation_history = Arc::new(TokioMutex::new(Vec::new()));
        // Share the prompt context with each AgentLoop so per-turn reminders
        // can inject hook fragments. Project/user instruction files are cached
        // at construction and delivered via the system cascade.
        let prompt_context = Arc::new(prompt_ctx);

        // Initialize hook manager from settings
        let hook_manager = {
            let hooks_config = settings
                .integrations
                .hooks
                .as_ref()
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            std::sync::Arc::new(HookManager::from_settings(&hooks_config))
        };

        // Set up TUI interaction service
        let (interaction_tx, _interaction_rx) = mpsc::unbounded_channel::<String>();
        let (_answer_tx, answer_rx) =
            mpsc::unbounded_channel::<crate::runtime::interaction::UserAnswer>();
        let interaction_service: Option<Arc<dyn InteractionService>> = Some(Arc::new(
            TuiInteractionService::new(interaction_tx, answer_rx),
        ));

        // Fire SessionStart hook asynchronously (non-blocking)
        {
            let hm = hook_manager.clone();
            let sid = session_id.clone();
            tokio::spawn(async move {
                let ctx = HookManager::session_start_context(&sid);
                hm.fire(
                    &crate::runtime::hooks::HookEvent::SessionStart,
                    &ctx,
                    None,
                    None,
                )
                .await;
            });
        }

        // ── Memory manager (for cross-session recall + injection) ────────
        // Configured from settings so consolidation thresholds are tunable
        // via `storage.memory` in settings.json.
        let mm = Arc::new(crate::context::MemoryManager::with_settings(
            &settings,
            crate::utils::current_project_root(),
        ));

        // ── Detect CodeGraph MCP status from settings ─────────────────────
        let codegraph_status = detect_codegraph_status(&settings);

        let app = Self {
            daemon_client,
            input_box: InputBox::new(),
            committed_messages: Vec::new(),
            tool_run_expanded: std::collections::HashSet::new(),
            shell_blocks: HashMap::new(),
            streaming_content: String::new(),
            streaming_active: false,
            token_counter: crate::api::token_counter::TokenCounter::new(),
            session_usage: None,
            phase: AgentPhase::Idle,
            suppress_phase_updates: false,
            session_id,
            session_name: "New Session".to_string(),
            session_origin: None,
            last_tool_name: None,
            last_abort_reason: None,
            scroll_offset: 0,
            user_scrolled: false,
            conversation_history,
            session_save_lock: Arc::new(TokioMutex::new(())),
            session_exit_saved: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            daemon_owns_session_history: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_needs_initial_upsert: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            assembled_instructions: assembled,
            pending_inputs: VecDeque::new(),
            pending_child_messages: HashMap::new(),
            focus_input: None,
            child_delete_in_flight: None,
            current_turn_handle: None,
            current_turn_id: None,
            agent_generation: 0,
            last_claim_attempt: None,
            turn_count: 0,
            turn_records: Vec::new(),
            compaction_boundary: 0,
            undo_picker_open: false,
            turn_picker: None,
            scope_picker: None,
            pending_undo_turn_id: None,
            model_picker: None,
            turn_contexts: Vec::with_capacity(TURN_CONTEXT_CAPACITY),
            pending_context: None,
            mode: if settings.agent.plan_mode {
                AgentMode::PlanMode
            } else {
                AgentMode::Normal
            },
            previous_mode: None,
            server_side_loop: Self::server_side_loop_from_settings(&settings),
            server_side_turn_active: false,
            session_event_reader: None,
            session_event_last_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            trace_event_reader: None,
            global_event_reader: None,
            event_tx,
            event_rx,
            should_quit: false,
            permission_state: PermissionState::new(),
            question_state: QuestionState::new(),
            session_state: SessionState::new(),
            memory_state: crate::tui::components::memory::MemoryState::new(),
            plan_panel_state: PlanPanelState::new(),
            subagent_tree: SubagentTree::default(),
            subagent_history: HashMap::new(),
            subagent_focus: None,
            subagent_status_bar_selected: 0,
            agent_navigation: crate::tui::app::types::AgentNavigationState::default(),
            subagent_status_bar_focused: false,
            mouse_capture_enabled: true,
            mouse_capture_toggle: None,

            last_ctrl_c: None,
            has_running_tool: false,
            spinner_frame: 0,
            turn_started_at: None,
            completed_at: HashMap::new(),
            shutdown_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),

            settings_lock,

            inspector: InspectorComponent::default(),

            completion_engine: {
                let builtin_commands =
                    crate::tui::completion::CompletionEngine::default_builtin_commands();
                let mut engine = crate::tui::completion::CompletionEngine::load(&builtin_commands);
                // Merge workflow entry commands from CommandRouter into completion
                let entry_cmds = command_router.entry_commands();
                engine.merge_from_entry_commands(&entry_cmds);
                Some(engine)
            },
            completion_state: None,
            transcript_store: {
                let db_path_str = &settings.storage.transcript.db_path;
                let db_path = std::path::PathBuf::from(db_path_str);
                match crate::transcript::SubagentTranscriptStore::open(&db_path) {
                    Ok(store) => Some(std::sync::Arc::new(store)),
                    Err(e) => {
                        tracing::warn!("Failed to open transcript store at {}: {}. Running without persistence.", db_path.display(), e);
                        None
                    }
                }
            },
            external_skill_registry: external_skill_registry.map(std::sync::Arc::new),
            hook_manager,
            prompt_context,
            memory_manager: mm,
            startup_memories: Vec::new(),
            codegraph_status,
            sandbox_bypassed_session: false,
            command_router: Some(command_router),
            interaction_service,
            workflow_state,
        };
        app
    }

    pub fn event_sender(&self) -> mpsc::UnboundedSender<AppEvent> {
        self.event_tx.clone()
    }

    /// (Re)create the server-side session-event SSE reader for the current
    /// session id, aborting any previous reader. Pass `ready` to be signalled
    /// once the subscription is established — used to gate `POST /run` so the
    /// run's live-only events are not missed.
    fn respawn_session_event_reader(&mut self, ready: Option<tokio::sync::oneshot::Sender<()>>) {
        if let Some(handle) = self.session_event_reader.take() {
            handle.abort();
        }
        let client = self.daemon_client.clone();
        let sid = self.session_id.clone();
        let tx = self.event_tx.clone();
        let shutdown = self.shutdown_flag.clone();
        self.session_event_reader = Some(crate::tui::app::server_side::spawn_session_event_reader(
            client,
            sid,
            tx,
            shutdown,
            ready,
            self.session_event_last_seq.clone(),
        ));
    }

    /// Variant of [`Self::respawn_session_event_reader`] that runs an
    /// initial session upsert *before* the SSE reader starts subscribing.
    ///
    /// `GET /sessions/:id/events` answers 404 while the daemon does not know
    /// the id, and the reader treats every non-2xx as a retryable error, so
    /// subscribing first would spin in backoff and `ready` could never fire.
    /// The upsert runs as a **prelude inside the reader task itself** (not in
    /// an outer wrapper), so the stored handle is the real reader's: a later
    /// respawn's `abort()` cancels prelude and connect loop together and no
    /// inner task is left detached with its own subscription (N-1).
    /// An upsert failure is not fatal: the reader still connects (and keeps
    /// retrying), so the caller's timeout fallback stays reachable.
    fn respawn_session_event_reader_after(
        &mut self,
        upsert: Option<input::InitialUpsertPlan>,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        if let Some(handle) = self.session_event_reader.take() {
            handle.abort();
        }
        let client = self.daemon_client.clone();
        let sid = self.session_id.clone();
        let tx = self.event_tx.clone();
        let shutdown = self.shutdown_flag.clone();
        let last_seq = self.session_event_last_seq.clone();
        self.session_event_reader = Some(
            crate::tui::app::server_side::spawn_session_event_reader_with_prelude(
                client, sid, tx, shutdown, ready, last_seq, upsert,
            ),
        );
    }

    /// (Re)create the server-side subagent trace SSE reader for the current
    /// session id, aborting any previous reader.
    fn respawn_trace_event_reader(&mut self) {
        if let Some(handle) = self.trace_event_reader.take() {
            handle.abort();
        }
        let client = self.daemon_client.clone();
        let sid = self.session_id.clone();
        let tx = self.event_tx.clone();
        let shutdown = self.shutdown_flag.clone();
        self.trace_event_reader = Some(crate::tui::app::server_side::spawn_trace_event_reader(
            client, sid, tx, shutdown,
        ));
    }

    /// Adopt a different session and rebind every session-scoped delivery
    /// mechanism to it. Both `/clear` and the session picker use this path so
    /// deduplication state and SSE filters cannot retain the previous session.
    fn adopt_active_session(&mut self, id: String, name: String) -> bool {
        if self.has_running_turn() || !self.pending_inputs.is_empty() {
            self.committed_messages.push(UIMessage {
                role: MessageRole::System,
                content: "Finish or cancel the active turn before switching sessions.".to_string(),
                tool_name: None,
                tool_args: None,
                content_collapsed: false,
                tool_collapsed: false,
                tool_running: false,
                diff_data: None,
                tool_metadata: None,
            });
            return false;
        }
        self.adopt_session_after_reset(id, name);
        true
    }

    /// Complete an explicit reset protocol such as `/clear`. The caller has
    /// already cancelled the old run and flushed its session-owned queue, so
    /// the interactive busy guard does not apply.
    fn adopt_session_after_reset(&mut self, id: String, name: String) {
        self.session_id = id.clone();
        self.session_name = name;
        // Origin belongs to the selected session and is filled by its full
        // response; never leak the previous session's badge during a switch.
        self.session_origin = None;
        // Cumulative usage belongs to the old session; keeping it would let
        // the monotonic update guard display the previous session's totals.
        self.session_usage = None;
        self.server_side_turn_active = false;
        self.session_event_last_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        self.respawn_session_event_reader(None);
        self.respawn_trace_event_reader();
        self.respawn_global_event_reader();
        self.session_exit_saved
            .store(false, std::sync::atomic::Ordering::Release);
        // Replace rather than clear the old Arc: save tasks spawned for the
        // previous session must keep observing its sticky ownership fence.
        self.daemon_owns_session_history = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.session_needs_initial_upsert = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let client = self.daemon_client.clone();
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            match client.reset_agent_generation(&id).await {
                Ok(generation) => {
                    let _ = event_tx.send(AppEvent::AgentGenerationReset { generation });
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "reset_agent_generation failed; retaining old generation"
                    );
                    let _ = event_tx.send(AppEvent::AgentGenerationReset {
                        generation: u64::MAX,
                    });
                }
            }
        });
    }

    /// (Re)create the global-event reader for the active session. Todos stay
    /// global, while background results are filtered to this session.
    fn respawn_global_event_reader(&mut self) {
        if let Some(handle) = self.global_event_reader.take() {
            handle.abort();
        }
        let client = self.daemon_client.clone();
        let session_id = self.session_id.clone();
        let event_tx = self.event_tx.clone();
        let shutdown = self.shutdown_flag.clone();
        self.global_event_reader = Some(crate::tui::app::server_side::spawn_global_event_reader(
            client, session_id, event_tx, shutdown,
        ));
    }

    /// Max time to wait for the final session flush on exit.
    /// Local daemon + JSON write is typically tens of ms; 3s covers a
    /// momentarily busy daemon without making Ctrl+C feel stuck.
    const EXIT_SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

    /// Fence generic TUI persistence once history can change in the daemon.
    pub(super) fn mark_daemon_owned_session_history(&self) {
        self.daemon_owns_session_history
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn daemon_owns_session_history(&self) -> bool {
        self.daemon_owns_session_history
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Snapshot current history + UI track and persist under `session_save_lock`.
    ///
    /// Exit path only. After a successful write, sets `session_exit_saved` so
    /// any earlier fire-and-forget save still waiting on the lock drops its
    /// stale UI clone instead of overwriting the final snapshot.
    pub(super) async fn save_session_snapshot(&self) {
        if self.daemon_owns_session_history() {
            tracing::debug!(
                session_id = %self.session_id,
                "skipping session save; daemon owns session history"
            );
            return;
        }
        // Skip persisting sessions with no chat content - avoids leaving
        // unused "New Session" entries in the panel when the REPL quits
        // before any message is sent (see the startup comment in
        // cli/args.rs about not POSTing an empty session).
        if self.committed_messages.is_empty() {
            tracing::debug!(
                session_id = %self.session_id,
                "skipping session save; no chat content"
            );
            return;
        }
        let id = self.session_id.clone();
        let name = self.session_name.clone();
        let client = self.daemon_client.clone();
        let history = self.conversation_history.clone();
        let ui_messages: Vec<_> = self
            .committed_messages
            .iter()
            .map(UIMessage::to_session_ui_message)
            .collect();
        let lock = self.session_save_lock.clone();
        let exit_saved = self.session_exit_saved.clone();
        let daemon_owns_history = self.daemon_owns_session_history.clone();
        let needs_initial_upsert = self.session_needs_initial_upsert.clone();

        let _guard = lock.lock().await;
        if daemon_owns_history.load(std::sync::atomic::Ordering::Acquire) {
            tracing::debug!(
                session_id = %id,
                "skipping session save after lock; daemon owns session history"
            );
            return;
        }
        // Sanitize under the save lock so interrupt/exit never persist unpaired
        // tool_calls (idempotent when history is already well-formed).
        let h = {
            let mut hist = history.lock().await;
            crate::api::types::sanitize_tool_call_pairing(&mut hist);
            hist.clone()
        };
        match client.save_session(&id, &name, &h, &ui_messages).await {
            Ok(()) => {
                needs_initial_upsert.store(false, std::sync::atomic::Ordering::Release);
                exit_saved.store(true, std::sync::atomic::Ordering::Release);
            }
            Err(e) => {
                tracing::error!(
                    session_id = %id,
                    session_name = %name,
                    error = %e,
                    "Failed to save session to daemon"
                );
            }
        }
    }

    /// Non-blocking save for TurnComplete / interrupt paths.
    ///
    /// Clones the UI track at schedule time; history is re-read + sanitized
    /// under the lock. Skips the write if exit flush already persisted the
    /// final snapshot — preventing last-writer-wins with a stale UI clone.
    ///
    /// If exit flush *timed out* without setting the flag, an in-flight spawn
    /// still writes (best-effort) rather than dropping the only remaining save.
    pub(super) fn spawn_save_session(&self) {
        if self.daemon_owns_session_history() {
            tracing::debug!(
                session_id = %self.session_id,
                "skipping spawned session save; daemon owns session history"
            );
            return;
        }
        // Skip persisting sessions with no chat content - see
        // save_session_snapshot for rationale.
        if self.committed_messages.is_empty() {
            tracing::debug!(
                session_id = %self.session_id,
                "skipping spawned session save; no chat content"
            );
            return;
        }
        let id = self.session_id.clone();
        let name = self.session_name.clone();
        let client = self.daemon_client.clone();
        let history = self.conversation_history.clone();
        let ui_messages: Vec<_> = self
            .committed_messages
            .iter()
            .map(UIMessage::to_session_ui_message)
            .collect();
        let lock = self.session_save_lock.clone();
        let exit_saved = self.session_exit_saved.clone();
        let daemon_owns_history = self.daemon_owns_session_history.clone();
        let needs_initial_upsert = self.session_needs_initial_upsert.clone();
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            if daemon_owns_history.load(std::sync::atomic::Ordering::Acquire) {
                tracing::debug!(
                    session_id = %id,
                    "skipping spawned session save after lock; daemon owns session history"
                );
                return;
            }
            if exit_saved.load(std::sync::atomic::Ordering::Acquire) {
                tracing::debug!(
                    session_id = %id,
                    "skipping spawned session save; exit flush already persisted"
                );
                return;
            }
            let h = {
                let mut hist = history.lock().await;
                crate::api::types::sanitize_tool_call_pairing(&mut hist);
                hist.clone()
            };
            if let Err(e) = client.save_session(&id, &name, &h, &ui_messages).await {
                tracing::error!(
                    session_id = %id,
                    session_name = %name,
                    error = %e,
                    "Failed to save session to daemon"
                );
            } else {
                needs_initial_upsert.store(false, std::sync::atomic::Ordering::Release);
            }
        });
    }

    /// Best-effort final persist before process teardown.
    ///
    /// Waits up to [`Self::EXIT_SAVE_TIMEOUT`]. If a TurnComplete save is still
    /// holding the lock, we queue behind it then write the latest snapshot so
    /// the on-disk file matches the UI the user just left.
    async fn flush_session_on_exit(&self) {
        match tokio::time::timeout(Self::EXIT_SAVE_TIMEOUT, self.save_session_snapshot()).await {
            Ok(()) => {
                tracing::debug!(session_id = %self.session_id, "exit session flush completed");
            }
            Err(_) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    timeout_secs = Self::EXIT_SAVE_TIMEOUT.as_secs(),
                    "exit session flush timed out; continuing shutdown"
                );
            }
        }
    }

    /// Run the main event loop.
    pub async fn run<B: ratatui::backend::Backend + std::marker::Unpin>(
        &mut self,
        terminal: &mut Terminal<B>,
    ) -> anyhow::Result<()> {
        crossterm::execute!(io::stdout(), EnableBracketedPaste).ok();
        // Spawn input reader task (blocking crossterm event::read)
        let tx = self.event_tx.clone();
        let shutdown = self.shutdown_flag.clone();
        tokio::task::spawn_blocking(move || {
            let _ = super::input_reader::read_input(tx, shutdown);
        });
        // Spawn ticker for periodic refresh
        let tx = self.event_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(100));
            loop {
                interval.tick().await;
                if tx.send(AppEvent::Tick).is_err() {
                    break;
                }
            }
        });

        // Plan/todos panel: subscribe to the daemon global event stream
        // (`GET /api/v1/events`, `todos_changed` snapshots) with a 500ms
        // `GET /todos` polling fallback while the subscription is down.
        // Session-independent, so it is spawned once here (unlike the
        // server-side SSE readers below, which follow the session id).
        self.respawn_global_event_reader();

        // Server-side SSE readers (session events + subagent trace) are NOT
        // spawned at startup: the session id is a locally generated UUID that
        // the daemon has not seen yet, so an eager `GET /sessions/:id/events`
        // would 404 (surfaced as a spurious "lost connection" error). They are
        // created on demand by `start_server_side_run` and re-pointed at the
        // current session on `/clear` (see `respawn_*_event_reader`).

        // Render the first frame IMMEDIATELY so the user sees the UI before any
        // startup background work runs. Cross-session memory recall is spawned
        // below and delivers its results via events - it never blocks the
        // first paint. (AutoDream consolidation is handled by the daemon, D1.)
        terminal.draw(|f| self.render(f))?;
        crate::utils::startup_timing::mark("first frame rendered (UI ready)");

        // ── Background startup: recall cross-session memories ─────────────
        // Loads + searches memories off the render path; formatted results are
        // delivered via `MemoriesReady` so they populate `startup_memories`
        // without blocking the first frame (arriving one tick later).
        {
            let mm = self.memory_manager.clone();
            let tx = self.event_tx.clone();
            tokio::spawn(async move {
                if let Err(e) = mm.load().await {
                    tracing::warn!(
                        error = %e,
                        "failed to load memories at session startup; recall skipped"
                    );
                    return;
                }
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                let project_name = cwd
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                let matched = mm.search_memories(&project_name).await;
                let lines = format_startup_memories(&matched);
                if !lines.is_empty() {
                    tracing::info!(
                        count = lines.len(),
                        "recalled cross-session memories at startup"
                    );
                    let _ = tx.send(AppEvent::MemoriesReady(lines));
                }

                // Format global memories for the system prompt <global-memory>
                // block. Unlike project memories, these are injected every
                // turn without relevance filtering (soft cap 50).
                let global_lines =
                    crate::context::inject::MemoryContextInjector::format_global(&mm).await;
                if !global_lines.is_empty() {
                    tracing::info!(
                        count = global_lines.len(),
                        "loaded global memories at startup"
                    );
                    let _ = tx.send(AppEvent::GlobalMemoriesReady(global_lines));
                }
            });
        }

        // Main loop
        while !self.should_quit {
            // Process pending events
            while let Ok(event) = self.event_rx.try_recv() {
                self.handle_event(event).await;
                if self.should_quit {
                    break;
                }
            }
            if let Some(enable) = self.mouse_capture_toggle.take() {
                use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
                use crossterm::execute;
                let mut stdout = std::io::stdout();
                let _ = if enable {
                    execute!(stdout, EnableMouseCapture)
                } else {
                    execute!(stdout, DisableMouseCapture)
                };
            }

            terminal.draw(|f| self.render(f))?;
            // Block until next event (prevents busy-waiting)
            if let Some(event) = self.event_rx.recv().await {
                self.handle_event(event).await;
            }
        }

        // Drain any remaining events from the channel before saving the
        // session.  A fast shutdown (e.g., double Ctrl+C) can set
        // `should_quit` while `StreamDone` / `SaveSession` / `TurnComplete`
        // events from the last agent turn are still sitting in the channel. We
        // must process those events here so `committed_messages` includes the
        // final turn before `flush_session_on_exit` serializes.
        while let Ok(event) = self.event_rx.try_recv() {
            self.handle_event(event).await;
        }
        // Persist the latest transcript before tearing down the daemon session.
        // Bounded wait — see EXIT_SAVE_TIMEOUT — so a hung daemon cannot block
        // Ctrl+C indefinitely.
        self.flush_session_on_exit().await;

        // Cancel the agent session through the coordinator so no subagent
        // outlives the TUI: live root-direct subtrees are cancelled bottom-up
        // and their permits released. Best-effort: shutdown proceeds even if
        // the daemon is unreachable.
        {
            let client = self.daemon_client.clone();
            let sid = self.session_id.clone();
            let handle = tokio::spawn(async move {
                let _ = client.cancel_agent_session(&sid).await;
            });
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
        }

        // Fire SessionEnd hook before exit; wait up to 5s for it to complete
        {
            let hm = self.hook_manager.clone();
            let sid = self.session_id.clone();
            let handle = tokio::spawn(async move {
                let ctx = HookManager::session_end_context(&sid);
                hm.fire(
                    &crate::runtime::hooks::HookEvent::SessionEnd,
                    &ctx,
                    None,
                    None,
                )
                .await;
            });
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
        }

        Ok(())
    }
}

/// Discover the current skill inventory (SkillLoader + external registry +
/// comet workflow entry commands). Runs synchronous disk I/O — call from
/// `spawn_blocking`. Shared by the startup background discovery and the
/// `/skills` reload path so both feed the same `AppEvent::SkillsReady`
/// pipeline (prompt inventory, external registry wiring, completion).
pub(crate) fn discover_skills_payload() -> SkillsReadyData {
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    let project_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // load_from_dirs appends "skills" to each base dir, so pass base dirs
    // (resolver returns .../skills paths).
    let skills_dirs = crate::knowledge::SkillRootResolver::roots_with(&home, &project_root)
        .iter()
        .map(|r| {
            r.skills_root
                .parent()
                .unwrap_or(&r.skills_root)
                .to_path_buf()
        })
        .collect::<Vec<_>>();
    let skill_loader = crate::knowledge::loader::SkillLoader::load_from_dirs(&skills_dirs);
    let mut skill_inventory: Vec<crate::prompts::SkillEntry> = Vec::new();
    for name in skill_loader.skill_names() {
        if !crate::knowledge::should_expose_skill_by_default(&name) {
            continue;
        }
        if let Some(skill) = skill_loader.load_skill(&name) {
            skill_inventory.push(crate::prompts::SkillEntry {
                name,
                description: skill.description.clone(),
            });
        }
    }

    let external_registry_roots =
        crate::knowledge::SkillRootResolver::roots_with(&home, &project_root);
    let root_count = external_registry_roots.len();
    let external_registry =
        crate::knowledge::ExternalSkillRegistry::discover(external_registry_roots).ok();
    if let Some(ref reg) = external_registry {
        for skill_def in reg.list() {
            if !crate::knowledge::should_expose_skill_by_default(&skill_def.canonical_name) {
                continue;
            }
            if !skill_inventory
                .iter()
                .any(|s| s.name == skill_def.canonical_name)
            {
                skill_inventory.push(crate::prompts::SkillEntry {
                    name: skill_def.canonical_name.clone(),
                    description: skill_def.description.clone(),
                });
            }
        }
        tracing::info!(
            total_skills = skill_inventory.len(),
            root_count,
            "Skill registry initialized with external skills"
        );
    } else {
        tracing::info!(
            total_skills = skill_inventory.len(),
            root_count,
            "Skill registry initialized (no external skills discovered)"
        );
    }

    // Parse comet entry commands from workflow.yaml, falling back to the
    // external registry if workflow.yaml is absent.
    let mut comet_entry_commands: Vec<String> = Vec::new();
    let workflow_yaml_path = std::path::PathBuf::from(".wgenty-code/skills/comet/workflow.yaml");
    if workflow_yaml_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&workflow_yaml_path) {
            let entry_cmds = parse_yaml_list(&content, "entry_commands:");
            if !entry_cmds.is_empty() {
                comet_entry_commands = entry_cmds;
            }
        }
    }
    if comet_entry_commands.is_empty() {
        if let Some(ref reg) = external_registry {
            comet_entry_commands = reg
                .list()
                .iter()
                .filter(|s| s.canonical_name.starts_with("comet"))
                .map(|s| s.canonical_name.clone())
                .collect();
        }
    }

    SkillsReadyData {
        skill_inventory,
        external_skill_registry: external_registry.map(std::sync::Arc::new),
        comet_entry_commands,
    }
}

/// Parse a simple YAML list from text.
/// Looks for lines like "key:" followed by "  - value" entries.
fn parse_yaml_list(text: &str, key: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == key {
            in_section = true;
            continue;
        }
        if in_section {
            if let Some(value) = trimmed.strip_prefix("- ") {
                result.push(value.trim().to_string());
            } else if !trimmed.starts_with('-') && !trimmed.is_empty() {
                // No longer in the list section
                break;
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Daemon session metadata is untrusted input: a non-ASCII or too-short
    /// `triggered_at` must degrade to a readable label instead of panicking
    /// inside string indexing.
    #[test]
    fn session_origin_label_tolerates_malformed_triggered_at() {
        let origin = SessionOrigin {
            automation_name: "standup".to_string(),
            triggered_at: Some("２０２６年１２月２９日９时".to_string()),
            connector: None,
        };
        let label = origin.label();
        assert!(label.contains("Automation · standup"), "label: {label}");

        let ascii = SessionOrigin {
            automation_name: "standup".to_string(),
            triggered_at: Some("2026-12-29T09:00:00Z".to_string()),
            connector: None,
        };
        assert_eq!(
            ascii.label(),
            "Automation · standup · 12/29 09:00",
            "well-formed timestamps keep the compact MM/DD HH:MM form"
        );
    }

    /// Short / empty / missing `triggered_at` values must never produce a
    /// half-sliced label, and unknown origins stay ordinary sessions.
    #[test]
    fn session_origin_from_metadata_is_lenient_and_safe() {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("origin".to_string(), serde_json::json!("automation"));
        metadata.insert("triggered_at".to_string(), serde_json::json!("2026-12"));
        let origin = SessionOrigin::from_metadata(&metadata).expect("automation origin");
        // No automation_name / automation_id: the Web renders a bare
        // "Automation"; the TUI must not invent the placeholder name
        // "automation" next to it.
        assert_eq!(origin.label(), "Automation · 2026-12");

        let mut interactive = std::collections::HashMap::new();
        interactive.insert("origin".to_string(), serde_json::json!("interactive"));
        assert!(SessionOrigin::from_metadata(&interactive).is_none());

        let mut future = std::collections::HashMap::new();
        future.insert("future_only".to_string(), serde_json::json!(true));
        assert!(SessionOrigin::from_metadata(&future).is_none());
    }

    /// Connector-created sessions carry `origin = "connector:<platform>"` plus
    /// `connector_chat`. The badge must name the platform and the chat, and an
    /// old client that does not know the origin must still see a plain session.
    #[test]
    fn session_origin_from_metadata_recognises_connector_origin() {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("origin".to_string(), serde_json::json!("connector:feishu"));
        metadata.insert(
            "connector_chat".to_string(),
            serde_json::json!("oc_1234567890"),
        );
        let origin = SessionOrigin::from_metadata(&metadata).expect("connector origin");
        // Same 8-character chat suffix the connector mints into the session
        // name (`tail_chars(&msg.chat_id, 8)`).
        assert_eq!(origin.label(), "Feishu · 34567890");

        // Missing `connector_chat` → platform name only, never a panic.
        let mut only_platform = std::collections::HashMap::new();
        only_platform.insert("origin".to_string(), serde_json::json!("connector:feishu"));
        assert_eq!(
            SessionOrigin::from_metadata(&only_platform)
                .expect("platform-only connector origin")
                .label(),
            "Feishu"
        );

        // An unknown platform is still displayed (capitalised).
        let mut unknown = std::collections::HashMap::new();
        unknown.insert("origin".to_string(), serde_json::json!("connector:slack"));
        unknown.insert("connector_chat".to_string(), serde_json::json!("C1"));
        assert_eq!(
            SessionOrigin::from_metadata(&unknown).unwrap().label(),
            "Slack · C1"
        );

        // An empty platform is not a connector origin.
        let mut empty = std::collections::HashMap::new();
        empty.insert("origin".to_string(), serde_json::json!("connector:"));
        assert!(SessionOrigin::from_metadata(&empty).is_none());

        // Unknown metadata stays an ordinary session.
        assert!(SessionOrigin::from_metadata(&std::collections::HashMap::new()).is_none());
    }

    /// The automation badge must not change while connector origins are added.
    #[test]
    fn automation_origin_label_is_unchanged() {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("origin".to_string(), serde_json::json!("automation"));
        metadata.insert("automation_name".to_string(), serde_json::json!("standup"));
        assert_eq!(
            SessionOrigin::from_metadata(&metadata).unwrap().label(),
            "Automation · standup"
        );
    }

    /// Rebuilding metadata for a replay must not smuggle a connector session
    /// into the automation branch (`automation_name` must never be written).
    #[test]
    fn connector_origin_metadata_round_trips_without_automation_keys() {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("origin".to_string(), serde_json::json!("connector:feishu"));
        metadata.insert(
            "connector_chat".to_string(),
            serde_json::json!("oc_1234567890"),
        );
        let origin = SessionOrigin::from_metadata(&metadata).expect("connector origin");

        let rebuilt = origin.metadata();
        assert_eq!(
            rebuilt.get("origin"),
            Some(&serde_json::json!("connector:feishu"))
        );
        assert_eq!(
            rebuilt.get("connector_chat"),
            Some(&serde_json::json!("oc_1234567890"))
        );
        assert!(
            !rebuilt.contains_key("automation_name"),
            "rebuilt: {rebuilt:?}"
        );
        assert!(
            !rebuilt.contains_key("triggered_at"),
            "rebuilt: {rebuilt:?}"
        );
        assert_eq!(
            SessionOrigin::from_metadata(&rebuilt).unwrap().label(),
            "Feishu · 34567890"
        );
    }

    #[test]
    fn format_memory_type_returns_human_readable_labels() {
        use crate::context::MemoryType;
        assert_eq!(format_memory_type(&MemoryType::Decision), "decision");
        assert_eq!(format_memory_type(&MemoryType::Error), "error");
        assert_eq!(format_memory_type(&MemoryType::Preference), "preference");
        assert_eq!(format_memory_type(&MemoryType::Insight), "insight");
        assert_eq!(format_memory_type(&MemoryType::Knowledge), "knowledge");
        assert_eq!(format_memory_type(&MemoryType::Task), "task");
        assert_eq!(format_memory_type(&MemoryType::Session), "session");
        assert_eq!(
            format_memory_type(&MemoryType::Conversation),
            "conversation"
        );
    }

    #[test]
    fn test_parse_yaml_list_basic() {
        let yaml = "entry_commands:\n  - comet\n  - comet-open\n  - comet-build\n";
        let result = parse_yaml_list(yaml, "entry_commands:");
        assert_eq!(result, vec!["comet", "comet-open", "comet-build"]);
    }

    #[test]
    fn test_parse_yaml_list_empty_section() {
        let yaml = "entry_commands:\nname: test\n  - comet\n";
        let result = parse_yaml_list(yaml, "entry_commands:");
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_yaml_list_missing_key() {
        let yaml = "name: comet\nhooks:\n  - some_hook\n";
        let result = parse_yaml_list(yaml, "entry_commands:");
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_yaml_list_values_trimmed() {
        let yaml = "entry_commands:\n  -   comet  \n  -  comet-open \n";
        let result = parse_yaml_list(yaml, "entry_commands:");
        assert_eq!(result, vec!["comet", "comet-open"]);
    }

    #[test]
    fn format_startup_memories_filters_below_threshold() {
        use crate::context::{MemoryEntry, MemoryType};
        let mems = vec![
            MemoryEntry::new(MemoryType::Decision, "keep me").with_importance(0.8),
            MemoryEntry::new(MemoryType::Error, "drop me").with_importance(0.3),
        ];
        let lines = format_startup_memories(&mems);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("keep me"));
    }

    #[test]
    fn format_startup_memories_sorts_by_importance_desc() {
        use crate::context::{MemoryEntry, MemoryType};
        let mems = vec![
            MemoryEntry::new(MemoryType::Knowledge, "low").with_importance(0.5),
            MemoryEntry::new(MemoryType::Decision, "high").with_importance(0.9),
            MemoryEntry::new(MemoryType::Insight, "mid").with_importance(0.7),
        ];
        let lines = format_startup_memories(&mems);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("high"));
        assert!(lines[1].contains("mid"));
        assert!(lines[2].contains("low"));
    }

    #[test]
    fn format_startup_memories_limits_to_top_n() {
        use crate::context::{MemoryEntry, MemoryType};
        let mems: Vec<_> = (0..10)
            .map(|i| {
                MemoryEntry::new(MemoryType::Knowledge, &format!("m{}", i))
                    .with_importance(0.5 + i as f32 * 0.01)
            })
            .collect();
        let lines = format_startup_memories(&mems);
        assert_eq!(lines.len(), STARTUP_MEMORY_TOP_N);
    }

    #[test]
    fn format_startup_memories_empty_input() {
        let lines: Vec<String> = format_startup_memories(&[]);
        assert!(lines.is_empty());
    }

    #[test]
    fn server_side_loop_defaults_true_unless_client_side_loop_set() {
        let mut settings = crate::config::Settings::default();
        // `client_side_loop` defaults to false → server-side loop is the default.
        assert!(App::server_side_loop_from_settings(&settings));
        settings.agent.client_side_loop = true;
        assert!(!App::server_side_loop_from_settings(&settings));
    }

    /// The automations scheduler must not change the TUI's dual loop: a
    /// freshly built `App` still defaults to server-side, `client_side_loop`
    /// still selects the client-side loop, and `/server-side` still toggles at
    /// runtime in both directions.
    #[tokio::test]
    async fn automation_change_does_not_change_tui_loop_defaults() {
        use crate::config::watcher::SettingsHandle;
        use crate::tui::client::DaemonClient;
        use std::sync::{Arc, RwLock};

        let settings_handle = |client_side: Option<bool>| -> SettingsHandle {
            let mut settings = crate::config::Settings::default();
            if let Some(value) = client_side {
                settings.agent.client_side_loop = value;
            }
            Arc::new(RwLock::new(settings))
        };

        let default = App::new(
            DaemonClient::new("http://localhost:0".to_string()),
            "tui-default".to_string(),
            settings_handle(None),
        );
        assert!(
            default.server_side_loop,
            "server-side loop stays the default"
        );

        let client_side = App::new(
            DaemonClient::new("http://localhost:0".to_string()),
            "tui-client".to_string(),
            settings_handle(Some(true)),
        );
        assert!(
            !client_side.server_side_loop,
            "client_side_loop=true still selects the client-side loop"
        );

        // `/server-side` toggles the loop both ways, unchanged.
        let mut toggled = default;
        toggled.submit_input("/server-side".to_string());
        assert!(!toggled.server_side_loop, "/server-side turns it OFF");
        toggled.submit_input("/server-side".to_string());
        assert!(toggled.server_side_loop, "/server-side turns it back ON");
    }
}

#[cfg(test)]
mod token_budget_tests {
    use std::path::Path;

    /// Synthesize a long string that pushes the reminder past 2000-token threshold.
    fn long_section(target_chars: usize) -> String {
        "lorem ipsum dolor sit amet ".repeat(target_chars / 27 + 1)
    }

    /// Scope a fake `$HOME` so reminder readers don't pick up the developer's
    /// real `~/.wgenty-code/` files (which would skew the estimate and could
    /// cause flaky failures in the under-threshold test).
    fn with_fake_home<F: FnOnce() -> R, R>(home: &Path, f: F) -> R {
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", home);
        let result = f();
        match prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        result
    }

    #[test]
    #[serial_test::serial]
    fn reminder_is_hook_only_project_docs_do_not_inflate_user_turn() {
        // Static WGENTY content no longer rides the per-turn reminder channel.
        // A huge project section alone must not produce a user-turn reminder.
        let tmp = tempfile::TempDir::new().unwrap();
        let huge = long_section(12_000);
        let preview_ctx = crate::prompts::PromptContext::new().with_wgenty_md(vec![huge]);

        let reminder = with_fake_home(tmp.path(), || {
            crate::prompts::build_user_turn_reminder(&preview_ctx, &[])
        });

        assert!(
            reminder.is_none(),
            "project docs must not produce a per-turn system-reminder without hooks"
        );
    }

    #[test]
    #[serial_test::serial]
    fn reminder_with_hook_injection_is_present() {
        use crate::runtime::hooks::{InjectedFragment, LayerVisibility};

        let tmp = tempfile::TempDir::new().unwrap();
        let preview_ctx = crate::prompts::PromptContext::new();
        let hooks = vec![InjectedFragment {
            content: "hook body".into(),
            source_label: "test-hook".into(),
            visibility: LayerVisibility::Internal,
            priority: 50,
        }];

        let reminder = with_fake_home(tmp.path(), || {
            crate::prompts::build_user_turn_reminder(&preview_ctx, &hooks)
        })
        .expect("hook injection must produce a reminder");

        assert!(reminder.to_model.contains("<system-reminder>"));
        assert!(reminder.to_model.contains("hook body"));
        assert!(reminder.to_transcript.is_none());
    }

    /// Regression guard for the channel bug introduced in commit 006945f and
    /// fixed in `fix-token-budget-warning-channel`: the over-threshold budget
    /// warning MUST be dev-log-only — `App::new` must NOT construct a
    /// user-visible notice to push into `committed_messages`.
    ///
    /// `App::new` is too heavy to construct in a unit test, so this guard
    /// asserts a source-level invariant: the removed user-visible notice
    /// constructor binding is absent from this module. If a future change
    /// reintroduces a user-visible budget notice, this test fails and forces
    /// a spec conversation — `system-reminder-injection` mandates dev-log-only.
    #[test]
    fn budget_warning_is_dev_log_only_no_user_visible_notice() {
        let src = include_str!("mod.rs");
        // Assemble the forbidden identifier from fragments so this guard's
        // own source text does not self-match.
        let forbidden = format!("{}_{}", "token_budget", "notice");
        assert!(
            !src.contains(&forbidden),
            "user-visible budget notice binding reintroduced — spec \
             system-reminder-injection mandates dev-log-only; do not push a \
             notice into committed_messages"
        );
        // The dev-log path must still exist.
        assert!(
            src.contains("tracing::warn!"),
            "dev-facing tracing::warn! for budget warning was removed"
        );
    }
}

pub use super::util::agent_phase_from_event;
pub use super::util::centered_rect;
pub use super::util::compute_collapse_state;
pub use super::util::extract_diff_data;
pub use super::util::extract_tool_metadata;
pub use super::util::format_tool_result;
pub use super::util::split_unified_diff;
pub use super::util::start_daemon;
pub use super::util::tool_label;
/// Truncate a user message to a short session name (max ~50 chars, no newlines).
pub use super::util::truncate_session_name;
#[cfg(feature = "daemon")]
pub use super::util::StartDaemonOutcome;

/// Format a MemoryType variant as a short human-readable string.
fn format_memory_type(mt: &crate::context::MemoryType) -> &'static str {
    match mt {
        crate::context::MemoryType::Decision => "decision",
        crate::context::MemoryType::Error => "error",
        crate::context::MemoryType::Preference => "preference",
        crate::context::MemoryType::Insight => "insight",
        crate::context::MemoryType::Knowledge => "knowledge",
        crate::context::MemoryType::Task => "task",
        crate::context::MemoryType::Session => "session",
        crate::context::MemoryType::Conversation => "conversation",
    }
}

/// Minimum importance for a memory to be surfaced at startup recall.
const STARTUP_MEMORY_MIN_IMPORTANCE: f32 = 0.5;
/// Maximum number of memories recalled at startup.
const STARTUP_MEMORY_TOP_N: usize = 5;

/// Filter, rank, and format cross-session memories for startup recall.
///
/// Extracted as a pure function so the selection logic (importance threshold,
/// descending sort, top-N cap, line formatting) is unit-testable independently
/// of the async memory manager. Returns the formatted lines (possibly empty).
fn format_startup_memories(matched: &[crate::context::MemoryEntry]) -> Vec<String> {
    let mut important: Vec<&crate::context::MemoryEntry> = matched
        .iter()
        .filter(|m| m.importance >= STARTUP_MEMORY_MIN_IMPORTANCE)
        .collect();
    // Sort by importance descending (stable on equal importance).
    important.sort_by(|a, b| {
        b.importance
            .partial_cmp(&a.importance)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    important
        .into_iter()
        .take(STARTUP_MEMORY_TOP_N)
        .map(|m| {
            format!(
                "- [{}] {} (importance: {:.1})",
                format_memory_type(&m.memory_type),
                m.content,
                m.importance
            )
        })
        .collect()
}

/// Detect the CodeGraph MCP server status from settings.
pub fn detect_codegraph_status(
    settings: &crate::config::Settings,
) -> crate::mcp::codegraph::CodegraphInstallState {
    crate::mcp::codegraph::probe_install_state(settings)
}
