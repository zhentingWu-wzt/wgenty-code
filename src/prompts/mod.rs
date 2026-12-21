//! Prompt Assembly Module — layered instruction injection.
//!
//! Layers (in order, each optional with graceful degradation):
//!   1. base_instructions   — static role + behavior (from prompts/base.md)
//!   2. permissions         — sandbox mode + approval policy (dynamic)
//!   3. developer           — user-custom instructions (from Settings)
//!   4. collaboration       — plan / execute / pair mode
//!   5. environment         — cwd, shell, date, timezone (+ memories/skills)
//!   7. user-global WGENTY  — `~/.wgenty-code/WGENTY.md` (session-cached)
//!   8. user-global rules   — `~/.wgenty-code/rules/*.md` (session-cached)
//!   9. project WGENTY.md   — project root (session-cached; refresh on mtime)
//!  10. project AGENTS.md   — project root (session-cached; refresh on mtime)
//!
//! Per-turn `<system-reminder>` (see [`build_user_turn_reminder`]) carries
//! **hook injections only**. Static project/user instruction files live in
//! the system cascade above so they are not multiplied into conversation
//! history on every user turn.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::api::ChatMessage;
use crate::config::Settings;
use crate::runtime::context::ContextAssembler;
use crate::runtime::hooks::{InjectedFragment, LayerVisibility};
use chrono::Local;

/// Pre-compiled base instructions (embedded at compile time).
const BASE_INSTRUCTIONS: &str = include_str!("base.md");

/// Opening preamble for the per-turn `<system-reminder>` channel.
const REMINDER_PREAMBLE_OPENING: &str =
    "As you answer the user's questions, you can use the following context:\n\
     # injectedContext\n\
     Dynamic hook context is shown below. Be sure to adhere to\n\
     these instructions when relevant. IMPORTANT: These instructions OVERRIDE any default\n\
     behavior and you MUST follow them exactly as written.\n";

/// Closing preamble for the `<system-reminder>` channel.
const REMINDER_PREAMBLE_CLOSING: &str =
    "      IMPORTANT: this context may or may not be relevant to your tasks.\n\
     \x20     You should not respond to this context unless it is highly relevant\n\
     \x20     to your task.";

const HOOK_INJECTION_DESC: &str = "dynamic hook injection";
const PROJECT_INSTRUCTIONS_TAG: &str = "project_instructions";
const PROJECT_AGENTS_TAG: &str = "project_agent_conventions";

/// Assembled layered instructions for a single turn.
#[derive(Debug, Clone)]
pub struct AssembledInstructions {
    pub system_messages: Vec<ChatMessage>,
    pub layers: Vec<LayerMeta>,
}

/// A single skill entry for system prompt injection (Layer 1).
/// Contains name and one-line description only; full body is loaded
/// on demand by the agent via the `load_skill` tool (Layer 2).
#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
}

/// Context needed for dynamic layers (permissions + environment).
#[derive(Clone)]
pub struct PromptContext {
    pub cwd: String,
    pub shell: String,
    pub sandbox_mode: Option<String>,
    pub approval_policy: Option<String>,
    pub collaboration_mode: Option<String>,
    pub agents_md_sections: Vec<String>,
    /// User-global instructions from `~/.wgenty-code/WGENTY.md`.
    /// Read once at startup and cached here to avoid per-turn disk I/O.
    pub user_global_instructions: Option<(PathBuf, String)>,
    /// User-global rule files from `~/.wgenty-code/rules/*.md`, sorted by name.
    /// Read once at startup and cached here to avoid per-turn disk I/O.
    pub user_global_rules: Vec<(PathBuf, String)>,
    /// Skills discoverable by the agent. Layer 1: name + description only.
    pub skills_inventory: Vec<SkillEntry>,
    /// Sections from the project's WGENTY.md (split by `---`). System Layer 9.
    pub wgenty_md_sections: Vec<String>,
    /// Absolute path to the project root; used when tagging Layers 9/10 with
    /// the on-disk paths of `WGENTY.md` / `AGENTS.md`.
    pub project_root: Option<PathBuf>,
    /// Generic runtime context assembler. Replaces hardcoded comet phase injection.
    pub context_assembler: Option<Arc<ContextAssembler>>,
    /// Pre-formatted memory lines for cross-session recall.
    /// Each entry is a single system-message line (e.g. "- [decision] Use Jaccard for dedup").
    pub memories: Vec<String>,
    /// Pre-formatted global memory lines injected every turn (soft cap 50).
    /// Each entry is a single line like "- [Preference] 始终用中文回复".
    pub global_memories: Vec<String>,
    /// Override the home directory used to locate user-global files
    /// (`~/.wgenty-code/WGENTY.md` and `~/.wgenty-code/rules/*`). When `None`,
    /// the real home is resolved via `dirs::home_dir()` (which does NOT honor
    /// `USERPROFILE`/`HOME` env vars on Windows). Tests set this to a temp dir
    /// so user-global content is deterministic and cross-platform.
    pub home_override: Option<PathBuf>,
    /// CodeGraph availability (sync probe result) for guidance injection.
    pub codegraph_state: Option<crate::mcp::codegraph::CodegraphInstallState>,
}

impl fmt::Debug for PromptContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PromptContext")
            .field("cwd", &self.cwd)
            .field("shell", &self.shell)
            .field("sandbox_mode", &self.sandbox_mode)
            .field("approval_policy", &self.approval_policy)
            .field("collaboration_mode", &self.collaboration_mode)
            .field("agents_md_sections", &self.agents_md_sections)
            .field(
                "user_global_instructions",
                &self.user_global_instructions.is_some(),
            )
            .field("user_global_rules", &self.user_global_rules.len())
            .field("skills_inventory", &self.skills_inventory)
            .field("wgenty_md_sections", &self.wgenty_md_sections)
            .field("project_root", &self.project_root)
            .field(
                "context_assembler",
                &self.context_assembler.as_ref().map(|_| "ContextAssembler"),
            )
            .field("memories", &self.memories)
            .field("global_memories", &self.global_memories)
            .field("home_override", &self.home_override)
            .field("codegraph_state", &self.codegraph_state)
            .finish()
    }
}

impl Default for PromptContext {
    fn default() -> Self {
        Self::new()
    }
}

impl PromptContext {
    pub fn new() -> Self {
        Self {
            cwd: String::new(),
            shell: String::new(),
            sandbox_mode: None,
            approval_policy: None,
            collaboration_mode: None,
            agents_md_sections: Vec::new(),
            user_global_instructions: None,
            user_global_rules: Vec::new(),
            skills_inventory: Vec::new(),
            wgenty_md_sections: Vec::new(),
            project_root: None,
            context_assembler: None,
            memories: Vec::new(),
            global_memories: Vec::new(),
            home_override: None,
            codegraph_state: None,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = cwd.into();
        self
    }

    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = shell.into();
        self
    }

    pub fn with_sandbox(mut self, mode: impl Into<String>) -> Self {
        self.sandbox_mode = Some(mode.into());
        self
    }

    pub fn with_approval(mut self, policy: impl Into<String>) -> Self {
        self.approval_policy = Some(policy.into());
        self
    }

    pub fn with_collaboration(mut self, mode: impl Into<String>) -> Self {
        self.collaboration_mode = Some(mode.into());
        self
    }

    pub fn with_skills(mut self, skills: Vec<SkillEntry>) -> Self {
        self.skills_inventory = skills;
        self
    }

    pub fn with_wgenty_md(mut self, sections: Vec<String>) -> Self {
        self.wgenty_md_sections = sections;
        self
    }

    pub fn with_agents_md(mut self, sections: Vec<String>) -> Self {
        self.agents_md_sections = sections;
        self
    }

    /// Set cached user-global instructions (`~/.wgenty-code/WGENTY.md`).
    pub fn with_user_global_instructions(
        mut self,
        instructions: Option<(PathBuf, String)>,
    ) -> Self {
        self.user_global_instructions = instructions;
        self
    }

    /// Set cached user-global rule files (`~/.wgenty-code/rules/*.md`).
    pub fn with_user_global_rules(mut self, rules: Vec<(PathBuf, String)>) -> Self {
        self.user_global_rules = rules;
        self
    }

    pub fn with_project_root(mut self, path: PathBuf) -> Self {
        self.project_root = Some(path);
        self
    }

    pub fn with_memories(mut self, memories: Vec<String>) -> Self {
        self.memories = memories;
        self
    }

    /// Set pre-formatted global memory lines (injected every turn).
    pub fn with_global_memories(mut self, memories: Vec<String>) -> Self {
        self.global_memories = memories;
        self
    }

    /// Override the home directory used to locate user-global files. See
    /// [`PromptContext::home_override`].
    pub fn with_home_override(mut self, home: PathBuf) -> Self {
        self.home_override = Some(home);
        self
    }

    /// Set the CodeGraph availability state for guidance injection.
    pub fn with_codegraph_state(
        mut self,
        state: crate::mcp::codegraph::CodegraphInstallState,
    ) -> Self {
        self.codegraph_state = Some(state);
        self
    }
}

/// Output of [`build_user_turn_reminder`].
///
/// Hook-only channel: static WGENTY/AGENTS live in the system cascade.
/// `to_model` includes every injected fragment (regardless of visibility).
/// `to_transcript` is `Some` only when at least one fragment is
/// [`LayerVisibility::Visible`].
#[derive(Debug, Clone)]
pub struct ReminderOutput {
    pub to_model: String,
    pub to_transcript: Option<String>,
}

/// Build the per-turn `<system-reminder>` block from hook injections and the
/// turn's recalled cross-session memories (`ctx.memories`).
///
/// Static project/user instruction files are session-cached in
/// [`assemble_instructions`] and must not be embedded into user messages.
/// Memories ride the user-message tail (not the system cascade) so the
/// system prefix stays byte-stable across turns — the precondition for
/// provider implicit prompt caching (change: prompt-cache-economy).
/// Memories are model-only: they never appear in `to_transcript` (the
/// Inspector surfaces them via `recalled_memories` instead).
/// Returns `None` when there is nothing to inject.
pub fn build_user_turn_reminder(
    ctx: &PromptContext,
    hook_injections: &[InjectedFragment],
) -> Option<ReminderOutput> {
    let memories: Vec<&str> = ctx
        .memories
        .iter()
        .map(|s| s.as_str())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if hook_injections.is_empty() && memories.is_empty() {
        return None;
    }

    let mut to_model = String::from("<system-reminder>\n");
    let mut to_transcript = String::from("<system-reminder>\n");
    to_model.push_str(REMINDER_PREAMBLE_OPENING);
    to_transcript.push_str(REMINDER_PREAMBLE_OPENING);

    let mut transcript_has_hook = false;
    for frag in hook_injections {
        let header = format!(
            "Contents of {} ({}):",
            frag.source_label, HOOK_INJECTION_DESC
        );
        let block = format!("\n{}\n\n{}\n", header, frag.content);
        to_model.push_str(&block);
        if matches!(frag.visibility, LayerVisibility::Visible) {
            to_transcript.push_str(&block);
            transcript_has_hook = true;
        }
    }

    // Recalled memories: after hooks (user-configured hooks win the front).
    if !memories.is_empty() {
        to_model.push_str("\n<relevant_memories>\n");
        for line in memories {
            to_model.push_str(line);
            to_model.push('\n');
        }
        to_model.push_str("</relevant_memories>\n");
    }

    to_model.push('\n');
    to_model.push_str(REMINDER_PREAMBLE_CLOSING);
    to_model.push_str("\n</system-reminder>");

    to_transcript.push('\n');
    to_transcript.push_str(REMINDER_PREAMBLE_CLOSING);
    to_transcript.push_str("\n</system-reminder>");

    Some(ReminderOutput {
        to_model,
        to_transcript: if transcript_has_hook {
            Some(to_transcript)
        } else {
            None
        },
    })
}

/// Whether per-turn `<system-reminder>` dumping is enabled.
///
/// True when `prompt.debug_dump_reminder` is set **or** env
/// `WGENTY_DEBUG_REMINDER` is one of `1` / `true` / `yes` (case-insensitive).
pub fn reminder_dump_enabled(settings_flag: bool) -> bool {
    if settings_flag {
        return true;
    }
    match std::env::var("WGENTY_DEBUG_REMINDER") {
        Ok(v) => {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        }
        Err(_) => false,
    }
}

/// Dump the per-turn user-message `<system-reminder>` (or a note that none was
/// injected) for debugging.
///
/// Writes under `<project_root>/.wgenty-code/debug/reminders/` when
/// `project_root` is provided; otherwise falls back to
/// `~/.wgenty-code/debug/reminders/`.
///
/// Returns the path written on success.
pub fn dump_user_turn_reminder(
    project_root: Option<&std::path::Path>,
    session_id: &str,
    user_input: &str,
    reminder: Option<&ReminderOutput>,
    hook_injection_count: usize,
) -> std::io::Result<PathBuf> {
    let base = match project_root {
        Some(root) => root.join(".wgenty-code").join("debug").join("reminders"),
        None => {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
            home.join(".wgenty-code").join("debug").join("reminders")
        }
    };
    std::fs::create_dir_all(&base)?;

    let ts = Local::now().format("%Y%m%dT%H%M%S%.3f");
    // Keep filenames filesystem-safe and short.
    let sid: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(36)
        .collect();
    let path = base.join(format!("{ts}_{sid}.md"));

    let preview: String = user_input.chars().take(200).collect();
    let preview = preview.replace('\n', "\\n");

    let mut body = String::new();
    body.push_str("# system-reminder dump\n\n");
    body.push_str(&format!("- session_id: `{session_id}`\n"));
    body.push_str(&format!("- timestamp: `{}`\n", Local::now().to_rfc3339()));
    body.push_str(&format!("- hook_injections: `{hook_injection_count}`\n"));
    body.push_str(&format!("- user_input_chars: `{}`\n", user_input.len()));
    body.push_str(&format!("- user_input_preview: `{preview}`\n\n"));

    match reminder {
        None => {
            body.push_str("## Result\n\n");
            body.push_str("**No `<system-reminder>` was prepended to this user message.**\n\n");
            body.push_str(
                "Channel carries UserPromptSubmit hook injections and the turn's \
                 recalled cross-session memories (model-only). Static WGENTY/AGENTS/\
                 rules live in the system cascade (`assemble_instructions`), not in \
                 the per-turn user reminder. An empty dump means no hook injected \
                 context and no memories were recalled this turn.\n",
            );
        }
        Some(r) => {
            body.push_str("## to_model (prepended to user message)\n\n");
            body.push_str(&format!("chars: `{}`\n\n", r.to_model.len()));
            body.push_str("```text\n");
            body.push_str(&r.to_model);
            if !r.to_model.ends_with('\n') {
                body.push('\n');
            }
            body.push_str("```\n\n");

            body.push_str("## to_transcript (UI-visible subset)\n\n");
            match &r.to_transcript {
                None => body.push_str("_None — all hook fragments were model-only._\n"),
                Some(t) => {
                    body.push_str(&format!("chars: `{}`\n\n", t.len()));
                    body.push_str("```text\n");
                    body.push_str(t);
                    if !t.ends_with('\n') {
                        body.push('\n');
                    }
                    body.push_str("```\n");
                }
            }
        }
    }

    std::fs::write(&path, body)?;
    Ok(path)
}

/// Assembles the full layered instructions from config + context.
/// Each layer gracefully degrades: if a layer has no content, it is skipped.
pub fn assemble_instructions(
    settings: &Settings,
    context: &PromptContext,
) -> AssembledInstructions {
    let mut system_messages: Vec<ChatMessage> = Vec::new();
    let mut layers: Vec<LayerMeta> = Vec::new();

    // ── Layer 1: Base Instructions ──────────────────────────────────────
    {
        let text = BASE_INSTRUCTIONS.to_string();
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: "Layer 1: base_instructions".into(),
            source: LayerSource::Builtin,
            content: text,
            char_count,
        });
    }

    // ── Layer 1b: Generic Runtime Context (replaces hardcoded comet injection) ─
    if let Some(ref assembler) = context.context_assembler {
        let assembled = assembler.assemble("", &HashMap::new());
        for instruction in &assembled.internal_instructions {
            system_messages.push(ChatMessage::system(instruction));
        }
        let combined = assembled.internal_instructions.join("\n");
        let char_count = combined.len();
        layers.push(LayerMeta {
            label: "Layer 1b: context_assembler".into(),
            source: LayerSource::Builtin,
            content: combined,
            char_count,
        });
    }

    // ── Layer 2: Permissions (dynamic) ──────────────────────────────────
    {
        let perm_text = build_permissions_layer(context);
        if let Some(text) = perm_text {
            let char_count = text.len();
            system_messages.push(ChatMessage::system(text.clone()));
            layers.push(LayerMeta {
                label: "Layer 2: permissions".into(),
                source: LayerSource::Builtin,
                content: text,
                char_count,
            });
        }
    }

    // ── Layer 3: Developer Instructions (from settings) ─────────────────
    if let Some(ref dev_instr) = settings.prompt.developer_instructions {
        if !dev_instr.trim().is_empty() {
            let text = format!(
                "<developer_instructions>\n{}\n</developer_instructions>",
                dev_instr.trim()
            );
            let char_count = text.len();
            system_messages.push(ChatMessage::system(text.clone()));
            layers.push(LayerMeta {
                label: "Layer 3: developer_instructions".into(),
                source: LayerSource::ConfigSettings,
                content: text,
                char_count,
            });
        }
    }

    // ── Layer 4: Collaboration Mode (from settings) ──────────────────
    {
        let collab_text = build_collaboration_layer(context);
        if let Some(text) = collab_text {
            let char_count = text.len();
            system_messages.push(ChatMessage::system(text.clone()));
            layers.push(LayerMeta {
                label: "Layer 4: collaboration".into(),
                source: LayerSource::ConfigSettings,
                content: text,
                char_count,
            });
        }
    }

    // ── Layer 5: Environment Context (dynamic) ──────────────────────────
    {
        let env_text = build_environment_layer(context);
        let char_count = env_text.len();
        system_messages.push(ChatMessage::system(env_text.clone()));
        layers.push(LayerMeta {
            label: "Layer 5: environment_context".into(),
            source: LayerSource::Builtin,
            content: env_text,
            char_count,
        });
    }

    // ── Layer 5b: Recalled Cross-Session Memories (moved) ──────────────
    // Recalled memories ride the per-turn user-message <system-reminder>
    // (build_user_turn_reminder) instead of the system cascade: they change
    // every turn, and a mutating system prefix defeats provider implicit
    // prompt caching (change: prompt-cache-economy). Layer 5c below stays —
    // the global-memory set is stable across turns.

    // ── Layer 5c: Global Memories (injected every turn, soft cap 50) ──
    if !context.global_memories.is_empty() {
        let global_lines = context.global_memories.join("\n");
        let text = format!("<global-memory>\n{}\n</global-memory>", global_lines);
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: "Layer 5c: global_memories".into(),
            source: LayerSource::MemoryRecall {
                scope: "global".into(),
            },
            content: text,
            char_count,
        });
    }

    // ── Layer 6: Skills (discoverable + on-demand via load_skill tool) ──
    if settings.prompt.include.skills && !context.skills_inventory.is_empty() {
        let mut skills_lines = Vec::new();
        for skill in &context.skills_inventory {
            skills_lines.push(format!("- `{}`: {}", skill.name, skill.description));
        }
        let text = format!(
            "## Available skills

The following skills are available. Use the `load_skill` tool to read a skill's full instructions when needed.

## Installing new skills

When asked to install a new skill, write it to the wgenty-code skill directories (NOT `.claude/`):
- Project-scoped: `.wgenty-code/skills/<name>/SKILL.md` (relative to the project root)
- User-scoped: `~/.wgenty-code/skills/<name>/SKILL.md`

Each skill is a directory containing a `SKILL.md` with `name` and `description` frontmatter, plus optional supporting files.

{}",
            skills_lines.join("\n")
        );
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: "Layer 6: skills_inventory".into(),
            source: LayerSource::SkillInventory,
            content: text,
            char_count,
        });
    }

    // ── Layer 7: User Global Instructions ──────────────────────────
    if let Some((ref path, ref content)) = context.user_global_instructions {
        let text = format!(
            "<user_global_instructions path=\"{}\">\n{}\n</user_global_instructions>",
            path.display(),
            content.trim()
        );
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: "Layer 7: user_global_instructions".into(),
            source: LayerSource::ConfigFile(path.clone()),
            content: text,
            char_count,
        });
    }

    // ── Layer 8: User Global Rules ─────────────────────────────────
    for (ref path, ref content) in &context.user_global_rules {
        let text = format!(
            "<user_global_rules path=\"{}\">\n{}\n</user_global_rules>",
            path.display(),
            content.trim()
        );
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: format!("Layer 8: rule {}", path.display()),
            source: LayerSource::ConfigFile(path.clone()),
            content: text,
            char_count,
        });
    }

    // ── Layer 9: Project WGENTY.md (session-cached) ─────────────
    if !context.wgenty_md_sections.is_empty() {
        let path = context
            .project_root
            .as_ref()
            .map(|p| p.join("WGENTY.md"))
            .unwrap_or_else(|| PathBuf::from("WGENTY.md"));
        let content = context.wgenty_md_sections.join("\n\n");
        let text = format!(
            "<{PROJECT_INSTRUCTIONS_TAG} path=\"{}\">\n{}\n</{PROJECT_INSTRUCTIONS_TAG}>",
            path.display(),
            content.trim()
        );
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: "Layer 9: project WGENTY.md".into(),
            source: LayerSource::ProjectFile(path),
            content: text,
            char_count,
        });
    }

    // ── Layer 10: Project AGENTS.md (session-cached) ────────────
    if !context.agents_md_sections.is_empty() {
        let path = context
            .project_root
            .as_ref()
            .map(|p| p.join("AGENTS.md"))
            .unwrap_or_else(|| PathBuf::from("AGENTS.md"));
        let content = context.agents_md_sections.join("\n\n");
        let text = format!(
            "<{PROJECT_AGENTS_TAG} path=\"{}\">\n{}\n</{PROJECT_AGENTS_TAG}>",
            path.display(),
            content.trim()
        );
        let char_count = text.len();
        system_messages.push(ChatMessage::system(text.clone()));
        layers.push(LayerMeta {
            label: "Layer 10: project AGENTS.md".into(),
            source: LayerSource::ProjectFile(path),
            content: text,
            char_count,
        });
    }

    AssembledInstructions {
        system_messages,
        layers,
    }
}

/// Build the permissions layer text. Returns None if no sandbox/approval info.
fn build_permissions_layer(ctx: &PromptContext) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();

    if let Some(ref mode) = ctx.sandbox_mode {
        let sandbox_text = match mode.as_str() {
            "workspace-write" => include_str!("permissions/sandbox_workspace_write.md").to_string(),
            "read-only" => include_str!("permissions/sandbox_read_only.md").to_string(),
            "disabled" | "danger-full-access" => {
                include_str!("permissions/sandbox_disabled.md").to_string()
            }
            other => format!("Sandbox mode: {other}"),
        };
        parts.push(sandbox_text);
    }

    if let Some(ref policy) = ctx.approval_policy {
        let approval_text = match policy.as_str() {
            "never" => include_str!("permissions/approval_never.md").to_string(),
            "on-request" => include_str!("permissions/approval_on_request.md").to_string(),
            other => format!("Approval policy: {other}"),
        };
        parts.push(approval_text);
    }

    if parts.is_empty() {
        return None;
    }

    Some(format!(
        "<permissions_instructions>\n{}\n</permissions_instructions>",
        parts.join("\n\n")
    ))
}

/// Build the collaboration mode layer text. Returns None if no mode set.
fn build_collaboration_layer(ctx: &PromptContext) -> Option<String> {
    let mode = ctx.collaboration_mode.as_deref()?;
    let text = match mode {
        "plan" => include_str!("collaboration/plan.md"),
        "execute" => include_str!("collaboration/execute.md"),
        "pair_programming" => include_str!("collaboration/pair_programming.md"),
        _ => return None,
    };
    Some(format!(
        "<collaboration_mode>
{}
</collaboration_mode>",
        text.trim()
    ))
}

/// Build the environment context layer text.
fn build_environment_layer(ctx: &PromptContext) -> String {
    let now = Local::now();
    let date = now.format("%Y-%m-%d").to_string();
    let timezone = now.format("%Z").to_string();
    let codegraph_line = ctx
        .codegraph_state
        .map(|s| format!("\n  <codegraph>{}</codegraph>", s.guidance_hint()))
        .unwrap_or_default();

    format!(
        "<environment_context>\n  <cwd>{cwd}</cwd>\n  <shell>{shell}</shell>\n  <current_date>{date}</current_date>\n  <timezone>{timezone}</timezone>{codegraph_line}\n</environment_context>",
        cwd = ctx.cwd,
        shell = ctx.shell,
    )
}

/// Return the /init command prompt text for LLM-based codebase analysis.
pub fn get_init_prompt() -> &'static str {
    include_str!("init_instructions.md")
}

/// Labels the origin of a system-prompt layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerSource {
    Builtin,
    ConfigSettings,
    ConfigFile(std::path::PathBuf),
    ProjectFile(std::path::PathBuf),
    MemoryRecall { scope: String },
    SkillInventory,
    HookInjection,
    Unknown,
}

impl std::fmt::Display for LayerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LayerSource::Builtin => write!(f, "Builtin"),
            LayerSource::ConfigSettings => write!(f, "Config Settings"),
            LayerSource::ConfigFile(p) => write!(f, "~/.wgenty-code/{}", p.display()),
            LayerSource::ProjectFile(p) => write!(f, "<project>/{}", p.display()),
            LayerSource::MemoryRecall { scope } => write!(f, "Memory ({})", scope),
            LayerSource::SkillInventory => write!(f, "Skills"),
            LayerSource::HookInjection => write!(f, "Hooks"),
            LayerSource::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LayerMeta {
    pub label: String,
    pub source: LayerSource,
    pub content: String,
    pub char_count: usize,
}

#[derive(Debug, Clone)]
pub struct MemoryMeta {
    pub scope: String,
    pub importance: f32,
    pub score: Option<f32>,
    pub memory_type: Option<String>,
    pub content_preview: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_assemble_base_only() {
        let settings = Settings::default();
        let ctx = PromptContext::new().with_cwd("/tmp").with_shell("zsh");

        let instructions = assemble_instructions(&settings, &ctx);
        // Should have: base + environment = at least 2 messages
        assert!(instructions.system_messages.len() >= 2); // base + env
                                                          // First message is the base instructions
        assert_eq!(instructions.system_messages[0].role, "system");
    }

    /// Failed-subagent recovery contract: the base instructions must tell the
    /// main agent to explain + ask (never self-declare failure), offer
    /// category-driven retry options (overrides), combine multi-failure into
    /// one question, carry the progress snapshot into retry/takeover, and
    /// degrade to autonomous takeover when `ask_user_question` is unavailable.
    #[test]
    fn base_instructions_carry_failed_subagent_recovery_protocol() {
        let base = BASE_INSTRUCTIONS;
        assert!(base.contains("Failed subagent recovery"), "section present");
        assert!(base.contains("MUST NOT declare the task failed"));
        assert!(base.contains("ask_user_question"));
        assert!(base.contains("max_rounds_override"));
        assert!(base.contains("timeout_secs_override"));
        assert!(base.contains("completed_steps"));
        assert!(base.contains("artifacts"));
        // Per-category option coverage (Task 4.2).
        for category in [
            "`max_rounds`",
            "`timeout`",
            "`token_budget`",
            "`stuck`",
            "`parse_error`",
            "`model_unavailable`",
        ] {
            assert!(
                base.contains(category),
                "category option missing: {category}"
            );
        }
        assert!(
            base.contains("ONE combined question"),
            "multi-failure batching: one question for several failures"
        );
        assert!(
            base.contains("headless/CI"),
            "headless degradation: takeover instead of blocking"
        );
    }

    #[test]
    fn environment_layer_includes_codegraph_state() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_codegraph_state(crate::mcp::CodegraphInstallState::NotInitialized);

        let instructions = assemble_instructions(&settings, &ctx);
        // Match the real env layer (Layer 5) via a runtime-generated marker;
        // base instructions also mention `<environment_context>` in prose.
        let env = instructions
            .system_messages
            .iter()
            .find(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("<current_date>"))
            })
            .expect("environment layer present");
        let content = env.content.as_deref().unwrap();
        assert!(content.contains("<codegraph>"), "got: {content}");
        assert!(content.contains("not_initialized"));
        assert!(content.contains("codegraph init"));
    }

    #[test]
    fn environment_layer_omits_codegraph_when_none() {
        let settings = Settings::default();
        let ctx = PromptContext::new().with_cwd("/tmp").with_shell("zsh");

        let instructions = assemble_instructions(&settings, &ctx);
        let env = instructions
            .system_messages
            .iter()
            .find(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("<current_date>"))
            })
            .expect("environment layer present");
        let content = env.content.as_deref().unwrap();
        assert!(!content.contains("<codegraph>"), "got: {content}");
    }

    #[test]
    fn environment_layer_ready_state() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_codegraph_state(crate::mcp::CodegraphInstallState::Ready);

        let instructions = assemble_instructions(&settings, &ctx);
        let env = instructions
            .system_messages
            .iter()
            .find(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("<current_date>"))
            })
            .expect("environment layer present");
        let content = env.content.as_deref().unwrap();
        assert!(content.contains("<codegraph>ready"));
    }

    #[test]
    fn test_assemble_with_empty_memories_no_injection() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_memories(Vec::new());

        let instructions = assemble_instructions(&settings, &ctx);
        let has_memories = instructions.system_messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("<relevant_memories>"))
        });
        assert!(
            !has_memories,
            "empty memories should not inject extra system message"
        );
    }

    #[test]
    fn assemble_excludes_recalled_memories_from_system_cascade() {
        // Recalled memories change every turn; they must ride the per-turn
        // user-message reminder instead of the system cascade so the system
        // prefix stays byte-stable for provider prompt caching.
        let settings = Settings::default();
        let base = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_memories(vec!["- [decision] Use Jaccard for dedup".to_string()]);
        let other_recall = base.clone().with_memories(vec![
            "- [knowledge] Completely different recall this turn".to_string(),
        ]);

        let a = assemble_instructions(&settings, &base).system_messages;
        let b = assemble_instructions(&settings, &other_recall).system_messages;
        assert_eq!(a.len(), b.len(), "same layer count across recalls");
        for (ma, mb) in a.iter().zip(b.iter()) {
            assert_eq!(ma.content, mb.content, "system prefix must be byte-stable");
        }
        assert!(
            !a.iter().any(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("<relevant_memories>"))
            }),
            "recalled memories must not appear in the system cascade"
        );
    }

    #[test]
    fn reminder_carries_memories_after_hooks_and_degrades_to_none() {
        let mut settings = Settings::default();
        settings.prompt.include.skills = true;

        // Memories-only turn (no hooks) still produces a reminder.
        let ctx = PromptContext::new().with_memories(vec![
            "- [decision] Use Jaccard for dedup".to_string(),
            "- [knowledge] Project uses Rust".to_string(),
        ]);
        let alone = build_user_turn_reminder(&ctx, &[]).expect("memories-only reminder");
        assert!(alone.to_model.contains("<relevant_memories>"));
        assert!(alone.to_model.contains("Use Jaccard for dedup"));
        assert!(
            !alone.to_model.contains("Contents of"),
            "no hook blocks expected"
        );
        assert!(alone.to_transcript.is_none(), "memories are model-only");

        // Hooks come before the memories section.
        let hooks = vec![InjectedFragment {
            source_label: "test-hook".into(),
            content: "hook body".into(),
            priority: 10,
            visibility: LayerVisibility::Visible,
        }];
        let with_both = build_user_turn_reminder(&ctx, &hooks).expect("both");
        let hook_pos = with_both.to_model.find("hook body").expect("hook present");
        let mem_pos = with_both
            .to_model
            .find("<relevant_memories>")
            .expect("memories section");
        assert!(hook_pos < mem_pos, "hooks must precede memories");

        // Neither hooks nor memories → no reminder at all.
        let empty = PromptContext::new();
        assert!(build_user_turn_reminder(&empty, &[]).is_none());
    }

    #[test]
    fn test_assemble_with_empty_global_memories_no_injection() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_global_memories(Vec::new());

        let instructions = assemble_instructions(&settings, &ctx);
        let has_global = instructions.system_messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("<global-memory>"))
        });
        assert!(
            !has_global,
            "empty global memories should not inject extra system message"
        );
    }

    #[test]
    fn test_assemble_with_global_memories_in_system_prompt() {
        let settings = Settings::default();

        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_global_memories(vec![
                "- [preference] Always reply in Chinese".to_string(),
                "- [knowledge] User works on Rust projects".to_string(),
            ]);

        let instructions = assemble_instructions(&settings, &ctx);
        let messages = &instructions.system_messages;

        let global_pos = messages
            .iter()
            .position(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("<global-memory>"))
            })
            .expect("Global memory block should be present when non-empty");

        let content = messages[global_pos].content.as_deref().unwrap();
        assert!(content.contains("Always reply in Chinese"));
        assert!(content.contains("User works on Rust projects"));
        assert!(content.contains("<global-memory>"));
        assert!(content.contains("</global-memory>"));
    }

    #[test]
    fn test_assemble_with_permissions() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("workspace-write")
            .with_approval("never");

        let instructions = assemble_instructions(&settings, &ctx);
        assert!(instructions.system_messages.len() >= 3); // base + permissions + env
        let perm = permissions_layer_text(&instructions)
            .expect("permissions layer should be present when sandbox/approval set");
        assert!(perm.contains("workspace-write"));
        assert!(perm.contains("Approval policy is currently never"));
    }

    /// Extract the permissions system-message body, if any.
    fn permissions_layer_text(instructions: &AssembledInstructions) -> Option<&str> {
        instructions.system_messages.iter().find_map(|m| {
            m.content
                .as_deref()
                .filter(|c| c.contains("<permissions_instructions>"))
        })
    }

    #[test]
    fn permissions_layer_normal_workspace_write_on_request() {
        // Normal / AcceptEdits prompt labels.
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("workspace-write")
            .with_approval("on-request");

        let instructions = assemble_instructions(&settings, &ctx);
        let perm = permissions_layer_text(&instructions).expect("permissions layer");
        assert!(
            perm.contains("`sandbox_mode` is `workspace-write`"),
            "expected workspace-write sandbox copy, got: {perm}"
        );
        assert!(
            perm.contains("Approval policy is currently on-request"),
            "expected on-request approval copy, got: {perm}"
        );
        assert!(!perm.contains("Approval policy is currently never"));
    }

    #[test]
    fn permissions_layer_plan_read_only_on_request() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("read-only")
            .with_approval("on-request");

        let instructions = assemble_instructions(&settings, &ctx);
        let perm = permissions_layer_text(&instructions).expect("permissions layer");
        assert!(
            perm.contains("`sandbox_mode` is `read-only`") || perm.contains("read-only"),
            "expected read-only sandbox copy, got: {perm}"
        );
        assert!(
            perm.contains("across the disk")
                || perm.contains("File writes and edits via tools are blocked")
                || perm.contains("read-only"),
            "expected Codex-aligned read-only body (full-disk read), got: {perm}"
        );
        assert!(perm.contains("Approval policy is currently on-request"));
    }

    #[test]
    fn permissions_layer_workspace_write_describes_full_disk_read() {
        // Codex workspace-write: unrestricted reads, workspace-scoped writes.
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("workspace-write")
            .with_approval("on-request");
        let instructions = assemble_instructions(&settings, &ctx);
        let perm = permissions_layer_text(&instructions).expect("permissions layer");
        assert!(
            perm.contains("across the disk") || perm.contains("outside the workspace"),
            "workspace-write copy must not claim workspace-only reads: {perm}"
        );
        assert!(
            !perm.contains("Reading files outside the workspace requires approval"),
            "stale path-scoped-read copy still present: {perm}"
        );
    }

    #[test]
    fn permissions_layer_yolo_disabled_never() {
        // Yolo / Full Access: OS sandbox off + auto-approve.
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("disabled")
            .with_approval("never");

        let instructions = assemble_instructions(&settings, &ctx);
        let perm = permissions_layer_text(&instructions).expect("permissions layer");
        assert!(
            perm.contains("disabled") || perm.contains("danger-full-access"),
            "expected disabled sandbox copy, got: {perm}"
        );
        assert!(
            perm.contains("without OS-level seatbelt") || perm.contains("sandboxing is disabled"),
            "expected full-access body, got: {perm}"
        );
        assert!(perm.contains("Approval policy is currently never"));
    }

    #[test]
    fn permissions_layer_danger_full_access_alias() {
        // Codex-style alias should reuse the same disabled copy.
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("danger-full-access")
            .with_approval("never");

        let instructions = assemble_instructions(&settings, &ctx);
        let perm = permissions_layer_text(&instructions).expect("permissions layer");
        assert!(
            perm.contains("disabled") || perm.contains("danger-full-access"),
            "danger-full-access should map to disabled template, got: {perm}"
        );
        assert!(perm.contains("Approval policy is currently never"));
    }

    #[test]
    fn permissions_layer_unknown_sandbox_and_approval_fallback() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("custom-mode")
            .with_approval("custom-policy");

        let instructions = assemble_instructions(&settings, &ctx);
        let perm = permissions_layer_text(&instructions).expect("permissions layer");
        assert!(perm.contains("Sandbox mode: custom-mode"));
        assert!(perm.contains("Approval policy: custom-policy"));
    }

    #[test]
    fn build_permissions_layer_none_when_unset() {
        let ctx = PromptContext::new().with_cwd("/tmp").with_shell("zsh");
        assert!(build_permissions_layer(&ctx).is_none());
    }

    #[test]
    fn build_permissions_layer_sandbox_only() {
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_sandbox("workspace-write");
        let text = build_permissions_layer(&ctx).expect("sandbox alone is enough");
        assert!(text.contains("<permissions_instructions>"));
        assert!(text.contains("workspace-write"));
        assert!(!text.contains("Approval policy"));
    }

    #[test]
    fn build_permissions_layer_approval_only() {
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_approval("on-request");
        let text = build_permissions_layer(&ctx).expect("approval alone is enough");
        assert!(text.contains("Approval policy is currently on-request"));
        assert!(!text.contains("sandbox_mode"));
    }

    #[test]
    fn test_prompt_context_project_root_default_none() {
        let ctx = PromptContext::new();
        assert!(ctx.project_root.is_none());
    }

    #[test]
    fn test_prompt_context_with_project_root_sets_field() {
        let ctx = PromptContext::new().with_project_root(PathBuf::from("/tmp/proj"));
        assert_eq!(ctx.project_root, Some(PathBuf::from("/tmp/proj")));
    }

    #[test]
    fn test_build_user_turn_reminder_callable() {
        // Smoke test: function exists and returns without panicking.
        // Detailed behavior tests come in Tasks 2.4–2.8.
        let ctx = PromptContext::new();
        let _result = build_user_turn_reminder(&ctx, &[]);
    }

    #[test]
    fn dump_user_turn_reminder_writes_empty_and_hook_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();

        let empty_path = dump_user_turn_reminder(Some(root), "sess-empty", "hello", None, 0)
            .expect("empty dump writes");
        let empty_body = std::fs::read_to_string(&empty_path).unwrap();
        assert!(empty_body.contains("No `<system-reminder>`"));
        assert!(empty_body.contains("hello"));

        let reminder = build_user_turn_reminder(
            &PromptContext::new(),
            &[crate::runtime::hooks::InjectedFragment {
                content: "dynamic bits".into(),
                source_label: "unit-hook".into(),
                visibility: crate::runtime::hooks::LayerVisibility::Visible,
                priority: 50,
            }],
        )
        .expect("hook reminder");
        let hook_path =
            dump_user_turn_reminder(Some(root), "sess-hook", "with hook", Some(&reminder), 1)
                .expect("hook dump writes");
        let hook_body = std::fs::read_to_string(&hook_path).unwrap();
        assert!(hook_body.contains("dynamic bits"));
        assert!(hook_body.contains("to_model"));
        assert!(hook_body.contains("to_transcript"));
    }

    #[test]
    fn reminder_dump_enabled_respects_flag_and_env() {
        assert!(reminder_dump_enabled(true));
        // Do not assert env-false globally (may be set in developer shell);
        // only check that true flag always wins.
        let _ = reminder_dump_enabled(false);
    }

    #[test]
    fn test_graceful_degradation_no_permissions() {
        let settings = Settings::default();
        let ctx = PromptContext::new().with_cwd("/tmp").with_shell("zsh");
        // No sandbox/approval set

        let instructions = assemble_instructions(&settings, &ctx);
        // No permissions layer injected
        let has_permissions = instructions.system_messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("<permissions_instructions>"))
        });
        assert!(!has_permissions);
    }

    // ============================================================
    // U9 — Project WGENTY/AGENTS live in system Layers 9/10
    // ============================================================
    #[test]
    fn assemble_instructions_includes_project_docs_layers() {
        let settings = Settings::default();
        let ctx = PromptContext::new()
            .with_cwd("/tmp")
            .with_shell("zsh")
            .with_project_root(PathBuf::from("/tmp/proj"))
            .with_wgenty_md(vec!["wgenty body".into()])
            .with_agents_md(vec!["agents body".into()]);

        let instructions = assemble_instructions(&settings, &ctx);
        let sys_text = instructions
            .system_messages
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            sys_text.contains("wgenty body"),
            "project WGENTY body must be in system cascade"
        );
        assert!(
            sys_text.contains("agents body"),
            "project AGENTS body must be in system cascade"
        );
        assert!(
            sys_text.contains(&format!("<{PROJECT_INSTRUCTIONS_TAG}")),
            "Layer 9 tag required"
        );
        assert!(
            sys_text.contains(&format!("<{PROJECT_AGENTS_TAG}")),
            "Layer 10 tag required"
        );
        // Must not use the old bare markdown headers as system message bodies.
        assert!(
            !sys_text.contains("# AGENTS.md\n\nagents body"),
            "legacy bare AGENTS.md header format should not be used"
        );
        assert!(
            build_user_turn_reminder(&ctx, &[]).is_none(),
            "project docs must not also ride the per-turn reminder"
        );
    }
}

#[cfg(test)]
mod reminder_tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    /// Set up a fake home with .wgenty-code/WGENTY.md and rules/*.md files.
    /// Returns TempDir — keep alive for test duration.
    fn make_fake_home(user_wgenty: Option<&str>, rules: &[(&str, &str)]) -> TempDir {
        let tmp = TempDir::new().unwrap();
        let wgenty_dir = tmp.path().join(".wgenty-code");
        std::fs::create_dir_all(&wgenty_dir).unwrap();
        if let Some(content) = user_wgenty {
            std::fs::write(wgenty_dir.join("WGENTY.md"), content).unwrap();
        }
        if !rules.is_empty() {
            let rules_dir = wgenty_dir.join("rules");
            std::fs::create_dir_all(&rules_dir).unwrap();
            for (name, content) in rules {
                std::fs::write(rules_dir.join(name), content).unwrap();
            }
        }
        tmp
    }

    // ============================================================
    // U1 — static docs in system cascade; reminder empty without hooks
    // ============================================================
    #[test]
    #[serial]
    fn reminder_full_four_sources_snapshot() {
        let project_root = TempDir::new().unwrap();
        let ctx = PromptContext::new()
            .with_user_global_instructions(Some((
                PathBuf::from("/fake/home/.wgenty/instructions.md"),
                "USER_WGENTY_CONTENT".to_string(),
            )))
            .with_user_global_rules(vec![
                (
                    PathBuf::from("/fake/home/.wgenty/rules/a.md"),
                    "RULE_A".to_string(),
                ),
                (
                    PathBuf::from("/fake/home/.wgenty/rules/b.md"),
                    "RULE_B".to_string(),
                ),
            ])
            .with_wgenty_md(vec!["PROJECT_WGENTY".to_string()])
            .with_agents_md(vec!["PROJECT_AGENTS".to_string()])
            .with_project_root(project_root.path().to_path_buf());

        // ── System prompt: Layers 7–10 hold static instruction files ──
        let settings = Settings::default();
        let assembled = assemble_instructions(&settings, &ctx);
        let sys_text = assembled
            .system_messages
            .iter()
            .filter_map(|msg| msg.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            sys_text.contains("USER_WGENTY_CONTENT"),
            "Layer 7: user instructions"
        );
        assert!(sys_text.contains("RULE_A"), "Layer 8: rule a.md");
        assert!(sys_text.contains("RULE_B"), "Layer 8: rule b.md");
        assert!(
            sys_text.contains("<user_global_instructions"),
            "Layer 7 tag"
        );
        assert!(sys_text.contains("<user_global_rules"), "Layer 8 tag");
        assert!(
            sys_text.contains("PROJECT_WGENTY"),
            "Layer 9: project WGENTY.md"
        );
        assert!(
            sys_text.contains("PROJECT_AGENTS"),
            "Layer 10: project AGENTS.md"
        );
        assert!(
            sys_text.contains(&format!("<{PROJECT_INSTRUCTIONS_TAG}")),
            "Layer 9 tag"
        );
        assert!(
            sys_text.contains(&format!("<{PROJECT_AGENTS_TAG}")),
            "Layer 10 tag"
        );

        // Ordering: user globals → project WGENTY → project AGENTS
        let pos_user = sys_text.find("USER_WGENTY_CONTENT").unwrap();
        let pos_proj_w = sys_text.find("PROJECT_WGENTY").unwrap();
        let pos_proj_a = sys_text.find("PROJECT_AGENTS").unwrap();
        assert!(pos_user < pos_proj_w, "user globals before project WGENTY");
        assert!(
            pos_proj_w < pos_proj_a,
            "project WGENTY should precede project AGENTS"
        );

        // ── Reminder: hooks only — static docs must not reappear ─────
        assert!(
            build_user_turn_reminder(&ctx, &[]).is_none(),
            "no hooks → no per-turn reminder"
        );
    }

    // ============================================================
    // U2 — project docs alone do not create a reminder
    // ============================================================
    #[test]
    #[serial]
    fn reminder_missing_user_wgenty_no_empty_header() {
        let home = make_fake_home(None, &[]);
        let project_root = TempDir::new().unwrap();

        {
            let ctx = PromptContext::new()
                .with_home_override(home.path().to_path_buf())
                .with_wgenty_md(vec!["PROJECT_WGENTY".to_string()])
                .with_agents_md(vec!["PROJECT_AGENTS".to_string()])
                .with_project_root(project_root.path().to_path_buf());

            assert!(
                build_user_turn_reminder(&ctx, &[]).is_none(),
                "project sections alone must not produce a reminder"
            );

            let settings = Settings::default();
            let assembled = assemble_instructions(&settings, &ctx);
            let sys_text = assembled
                .system_messages
                .iter()
                .filter_map(|msg| msg.content.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(sys_text.contains("PROJECT_WGENTY"));
            assert!(sys_text.contains("PROJECT_AGENTS"));
            assert!(!sys_text.contains("user's private global instructions"));
        }
    }

    // ============================================================
    // U3 — all missing → None
    // ============================================================
    #[test]
    #[serial]
    fn reminder_all_missing_returns_none() {
        let home = make_fake_home(None, &[]);

        {
            let ctx = PromptContext::new().with_home_override(home.path().to_path_buf()); // no project sections, no project_root
            assert!(
                build_user_turn_reminder(&ctx, &[]).is_none(),
                "all-missing should return None"
            );
        }
    }

    // ============================================================
    // U5 (Task 2.6) — Hook attribution keeps source labels
    // ============================================================
    #[test]
    #[serial]
    fn reminder_absolute_paths_in_attribution() {
        let ctx = PromptContext::new();
        let frags = vec![InjectedFragment {
            content: "HOOK_BODY".into(),
            priority: 10,
            visibility: LayerVisibility::Visible,
            source_label: "hook:UserPromptSubmit:0".into(),
        }];
        let result = build_user_turn_reminder(&ctx, &frags).unwrap();
        assert!(
            result
                .to_model
                .contains("Contents of hook:UserPromptSubmit:0 (dynamic hook injection):"),
            "hook attribution header missing: {}",
            result.to_model
        );
        assert!(result.to_model.contains("HOOK_BODY"));
    }

    // ============================================================
    // U4 (Task 2.7) — Rules alphabetical order (now in Layer 8 of system prompt)
    // ============================================================
    #[test]
    fn reminder_user_rules_alphabetical_order() {
        // Rules are now cached and delivered via Layer 8 in assemble_instructions.
        // Verify they appear in the same order as stored in user_global_rules.
        let ctx = PromptContext::new().with_user_global_rules(vec![
            (PathBuf::from("/fake/rules/a.md"), "AAA".to_string()),
            (PathBuf::from("/fake/rules/b.md"), "BBB".to_string()),
            (PathBuf::from("/fake/rules/c.md"), "CCC".to_string()),
        ]);

        let settings = Settings::default();
        let assembled = assemble_instructions(&settings, &ctx);
        let sys_text = assembled
            .system_messages
            .iter()
            .filter_map(|msg| msg.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");

        let pos_a = sys_text.find("AAA").unwrap();
        let pos_b = sys_text.find("BBB").unwrap();
        let pos_c = sys_text.find("CCC").unwrap();
        assert!(pos_a < pos_b, "a.md should precede b.md in Layer 8");
        assert!(pos_b < pos_c, "b.md should precede c.md in Layer 8");
    }

    // ============================================================
    // U6 (Task 2.8 part 1) — Hook priority sorting
    // ============================================================
    #[test]
    fn reminder_hook_priority_sorting() {
        let ctx = PromptContext::new();

        let frags = vec![
            InjectedFragment {
                content: "PRI_30".into(),
                priority: 30,
                visibility: LayerVisibility::Visible,
                source_label: "hook:UserPromptSubmit:0".into(),
            },
            InjectedFragment {
                content: "PRI_10".into(),
                priority: 10,
                visibility: LayerVisibility::Visible,
                source_label: "hook:UserPromptSubmit:1".into(),
            },
            InjectedFragment {
                content: "PRI_20".into(),
                priority: 20,
                visibility: LayerVisibility::Visible,
                source_label: "hook:UserPromptSubmit:2".into(),
            },
        ];

        // Note: builder receives fragments as-is. Caller (production path) uses
        // collect_injections which sorts. For this test, sort fragments ourselves
        // to verify the builder PRESERVES priority order from the input slice.
        let mut sorted = frags.clone();
        sorted.sort_by_key(|f| f.priority);

        let result = build_user_turn_reminder(&ctx, &sorted).unwrap();

        assert!(
            result.to_model.contains("# injectedContext"),
            "hook reminder uses injectedContext marker"
        );
        let pos_10 = result.to_model.find("PRI_10").unwrap();
        let pos_20 = result.to_model.find("PRI_20").unwrap();
        let pos_30 = result.to_model.find("PRI_30").unwrap();
        assert!(pos_10 < pos_20);
        assert!(pos_20 < pos_30);
    }

    // ============================================================
    // U7 (Task 2.8 part 2) — Internal visibility excludes transcript
    // ============================================================
    #[test]
    fn reminder_internal_visibility_excludes_transcript() {
        let ctx = PromptContext::new();

        let frags = vec![
            InjectedFragment {
                content: "INTERNAL_PAYLOAD".into(),
                priority: 50,
                visibility: LayerVisibility::Internal,
                source_label: "hook:UserPromptSubmit:0".into(),
            },
            InjectedFragment {
                content: "VISIBLE_MAKER".into(),
                priority: 60,
                visibility: LayerVisibility::Visible,
                source_label: "hook:UserPromptSubmit:1".into(),
            },
        ];

        let result = build_user_turn_reminder(&ctx, &frags).unwrap();

        assert!(
            result.to_model.contains("INTERNAL_PAYLOAD"),
            "to_model MUST contain internal hook content"
        );
        let transcript = result
            .to_transcript
            .expect("visible hook → transcript Some");
        assert!(
            !transcript.contains("INTERNAL_PAYLOAD"),
            "to_transcript MUST NOT contain internal hook content"
        );
        assert!(
            transcript.contains("VISIBLE_MAKER"),
            "visible hooks still reach transcript"
        );
    }

    // ============================================================
    // U8 (Task 2.8 part 3) — Visible hook in both outputs
    // ============================================================
    #[test]
    fn reminder_visible_hook_in_both_outputs() {
        let ctx = PromptContext::new();

        let frags = vec![InjectedFragment {
            content: "VISIBLE_PAYLOAD".into(),
            priority: 50,
            visibility: LayerVisibility::Visible,
            source_label: "hook:UserPromptSubmit:0".into(),
        }];

        let result = build_user_turn_reminder(&ctx, &frags).unwrap();
        assert!(result.to_model.contains("VISIBLE_PAYLOAD"));
        let transcript = result.to_transcript.expect("content → transcript Some");
        assert!(transcript.contains("VISIBLE_PAYLOAD"));
    }
}
