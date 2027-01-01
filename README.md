[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux%20%7C%20macOS-lightgrey.svg)]()

# Wgenty Code 🦀

> A high-performance AI coding agent that lives in your terminal. Explore, edit, search, and refactor entire codebases through natural language — with fast startup, a tiny binary, and zero runtime dependencies.

Wgenty Code is an LLM-driven coding assistant built in Rust. Instead of copy-pasting snippets into a chat box, you point it at a real project: it reads files, runs searches, executes commands, applies edits, and iterates until the task is done — all from a single self-contained binary with no Node.js or Python runtime required.

It ships with **36 built-in tools** (filesystem, code search, command execution, web access, …), a **rule-based command guardian**, and **OS-level sandboxing** on every platform, so the agent can act autonomously while staying safe by default. It supports multiple AI providers with automatic routing — **Anthropic (Claude)**, **OpenAI**, **DeepSeek**, and any OpenAI-compatible endpoint (DashScope, Ollama, vLLM, …) — and model aliases like `sonnet`, `haiku`, `opus` are mapped transparently.

[中文文档](README.zh.md)

---

## Features

- **Interactive TUI** — turn-based chat, a structured plan panel, collapsible tool output, and agent mode switching (`Normal / Plan / Accept Edits / Yolo`)
- **Plan Mode** — the agent explores the codebase and proposes a plan *before* executing any mutations (`Ctrl+P` to toggle); nothing changes until you approve
- **36 built-in tools** — file read/write/edit, code search (grep/glob/LSP), command execution, web search/fetch, and more
- **Multi-provider routing & `/model` switching** — auto-detects the provider from the base URL; switch between Claude, OpenAI, DeepSeek, or self-hosted endpoints live in the REPL with `/model` — persisted across restarts, sub-agents follow automatically
- **Security by default** — every command passes a rule-based guardian review (pattern matching + risk classification into `Low / Medium / High / Critical`); critical-risk operations are auto-denied; OS-level sandboxing on macOS (Seatbelt), Linux (bubblewrap or unshare namespaces), and Windows (Job Objects)
- **Sub-agent delegation** — complex tasks automatically decompose into parallel sub-tasks with recursion control (RLM pipeline: Planner -> Executor -> Aggregator); sub-agent models auto-routed by judgment density (light/medium/heavy tiers). Tier routing is provider-affine: the session's current provider is preferred for the tier, another provider is used as a cross-provider fallback (flagged in the sub-agent panels) when the session provider has no model for that tier, and a cross-provider sub-agent that hits a model-unavailable failure is retried once on the session model. The sub-agent tree and detail views show the provider/model, tier and route source each sub-agent actually used
- **Session & memory management** — save, load, and search past sessions; dual-scope memory (project + global) with TF-IDF recall, tier-2 LLM review, a recall feedback loop, and staleness auditing
- **Undo & rollback** — rewind file edits to any per-turn checkpoint with `/undo`; interactive turn picker with scope selection
- **MCP support** — connect external MCP servers and use their tools transparently inside the agent loop
- **i18n** — 10-language support via Fluent localization

---

## Why Rust?

The original TypeScript implementation carried an entire Node.js runtime — 164 MB of dependencies, 100 MB idle memory, and JIT warm-up latency on every call. The Rust rewrite eliminates all of that:

| Metric | Rust | TypeScript | Improvement |
|:-------|:----:|:----------:|:-----------:|
| Cold start | **58 ms** | 152 ms | **2.6× faster** |
| Binary size | **~30 MB** | 164 MB | **80%+ smaller** |
| Idle memory | **10 MB** | 100 MB | **90% less** |
| Config read | **6 ms** | 150 ms | **25× faster** |
| REPL key latency | **<1 ms** | 100 ms | **instant** |

Beyond the numbers, Rust's ownership model eliminates whole classes of bugs — no null-pointer exceptions, no data races, no GC pauses. The compiler proves memory and thread safety at build time.

See [PERFORMANCE_BENCHMARKS.md](PERFORMANCE_BENCHMARKS.md) for full data.

### Optional native output filtering

Wgenty Code includes a disabled-by-default, in-process filtering foundation
ported from RTK's Apache-2.0 code. It never installs or launches the `rtk`
binary. Enable it in `~/.wgenty-code/settings.json`:

```json
{
  "integrations": {
    "rtk": {
      "enabled": true,
      "recall": {
        "enabled": true,
        "max_entries": 200,
        "retention_days": 30
      }
    }
  }
}
```

The built-in native filters recognize `git status`, `git log`, `git diff`,
`cargo build`, `cargo check`, `cargo test`, `cargo clippy`, and the commands
covered by the 62 embedded declarative TOML rules (for example `make`,
`terraform plan`, `jq`, `shellcheck`, `helm`, and `gcc`). The current catalog
also covers `npm`/`npx`, `tsc`, `vitest`/`jest`, `prettier`, `pnpm install`,
`pytest`, `mypy`, `ruff check`/`ruff format`, `pip list`/`pip list --outdated`,
`go build`/`go vet`/`go test`, `jq`, `tree`, `wc`, `ls`, and
`grep`/`rg`/`ag`. Shell commands are filtered through `run_shell_command`;
completed `background` results and detailed `grep`/search results use the same
native filters when enabled. The current parameter-plan attestation can add
`--message-format=json` to `cargo build`/`cargo check` after validating both
the original and final commands; unrecognized or risk-increasing adjustments
fall back to the original command. Full-file `.json` reads through `file_read`
can also use compact JSON with recall recovery, while ranged reads remain
unchanged.
Unknown commands, ambiguous shell syntax, compound commands, and unrecognized
output fall back to the original output. Lossy results save the complete
original output under `<project>/.wgenty-code/rtk/recall/` and expose it to the
model through the read-only `recall_output` tool. See
`docs/superpowers/specs/2026-12-31-native-rtk-integration-design.md` for the
full Apache-coverage roadmap.

---

## How It Works

### 🔒 Secure by default

Every command the agent wants to run goes through a **rule-based Guardian review**:

1. **Pattern filtering** — static patterns block obviously dangerous operations (e.g. `rm -rf /`, `curl | sh`, fork bombs, including flag-order variants like `rm -r -f /`)
2. **Risk classification** — commands are classified as `Low / Medium / High / Critical`; Medium+ is flagged for approval and Critical is auto-denied

Command-substitution bodies (`$(...)`, backticks) and newline-separated statements are analysed too, so dangerous payloads cannot hide behind a benign first token. The execution surface is further isolated by an **OS-level sandbox** (macOS Seatbelt, Linux bubblewrap/unshare, Windows Job Objects), degrading gracefully to a no-op when kernel support is unavailable.

### 🧩 36 tools, one abstraction

All agent capabilities — file ops, code search, command execution, web access — implement a single `Tool` trait. A key design choice: **`is_read_only()` defaults to `false`**. Every read-only tool must explicitly declare itself safe, so the guardian always errs on the side of caution.

### 📐 Layered prompt assembly

The system prompt is assembled from 10+ independently toggleable layers:

```
base_instructions -> permissions -> developer -> collaboration
  -> environment -> skills -> agents_md -> wgenty_md
```

### 👥 RLM — recursive task decomposition

Complex tasks flow through a **Planner → Executor → Aggregator** pipeline:

- `task` tool — simple, single-shot delegation; auto-routes complex prompts to the RLM pipeline
- `delegate` tool — decomposes a task into structured sub-tasks, runs them in parallel by dependency layer, and merges results
- Recursion is hard-limited by `agent.subagent.max_depth` (default `1`)

### 🏗️ Plan Mode

Enable `plan_mode` in config or press `Ctrl+P` in the REPL:

1. The agent explores the codebase, reads relevant files, and asks clarifying questions
2. It calls `update_plan` to render a structured plan in the UI panel
3. It waits for your approval before making any changes

The plan panel shows per-step status: `○ pending / ◐ in_progress / ✓ done`.

### 🖥️ TUI

A terminal interface built on [ratatui](https://ratatui.rs/):

- **Turn-based chat** — solid separators between turns, dashed within
- **Structured plan panel** — inline plan rendering with status markers
- **Collapsible tool output** — `Ctrl+O` to expand, keeping noise down
- **Agent mode switching** — `Normal / Plan / Accept Edits / Yolo` with color-coded labels
- **`/model` switcher** — pick a named model profile live; sub-agents follow automatically
- **`/undo` rollback** — restore files to any past turn checkpoint
- **Multi-line input** - `Shift+Enter` for newline, full IME/CJK support

---

## Quick Start

### Build from source (recommended)

Requires **Rust** 1.75+ ([rustup.rs](https://rustup.rs/)) and **Git**.

```bash
git clone https://github.com/zhentingWu-wzt/wgenty-code.git
cd wgenty-code
cargo build --release
```

The binary is at `./target/release/wgenty-code` (`.exe` on Windows).

### Install via npm

Requires [Node.js](https://nodejs.org/) 14+.

```bash
npm install -g wgenty-code
wgenty-code --version
```

> ⚠️ The npm package is published by the release CI on tag, and **may lag behind `main` by months**. Build from source for the latest features.

### Set your API key & run

```bash
# Set your API key (one of the following)
export ANTHROPIC_API_KEY="sk-ant-..."    # Anthropic Claude
# export DEEPSEEK_API_KEY="sk-..."       # DeepSeek
# export DASHSCOPE_API_KEY="sk-..."      # DashScope (Alibaba Cloud)

# Start coding
wgenty-code                            # if installed via npm
# ./target/release/wgenty-code         # if built from source
```

> Alternatively, set `api_key` in `~/.wgenty-code/settings.json`. Environment variables take priority over the config file.

### Docker

```bash
docker build -t wgenty-code:latest .
docker run -it --rm -v ~/.wgenty-code:/root/.wgenty-code wgenty-code:latest repl
```

### Configuration

Settings live in `~/.wgenty-code/settings.json` (auto-generated on first run). Key options:

| Setting | Default | Purpose |
|:--------|:--------|:--------|
| `models.main.name` | `sonnet` | Main model alias (auto-mapped) |
| `models.small.name` | *(none)* | Smaller/cheaper model for delegated sub-tasks |
| `models.planner.name` | *(none)* | Dedicated model for plan generation |
| `models.transport.max_tokens` | `4096` | Max tokens per request |
| `models.transport.max_concurrent_llm_requests` | `8` | Process-wide cap on concurrent LLM requests (main loop + subagents; streaming connections count too); `0` = unlimited. Default 8 ≈ main 1 + subagents 5 (`agent.subagent.max_concurrent`) + headroom 2; queued requests smooth out bursts before they hit provider rate limits |
| `agent.plan_mode` | `false` | Enable plan-before-execute mode |
| `agent.subagent.max_depth` | `1` | Max recursion depth for nested sub-agents (1 = subagents cannot spawn further subagents; raise to allow recursion) |
| `agent.subagent.max_concurrent` | `5` | Max parallel sub-agents |
| `agent.subagent.streaming` | `true` | Stream subagent LLM requests (live text deltas); false restores non-streaming whole-round requests |
| `agent.subagent.timeout_secs` | `10800` | Per-subagent execution timeout (seconds; default 3h, covers long review/implementation subagents) |
| `agent.token_budget.main_k` | `0` | Cumulative token limit (0 = unlimited) |
| `models.profiles` | `{}` | Named model profiles for `/model` switching (each with an optional `tier`) |
| `models.routing.enabled` | `true` | Sub-agent auto model routing by judgment density (explicit model_tier → type default → score → session model) |
| `models.routing.type_tiers` | *(built-in: explore→light, root-cause→medium, plan→heavy)* | Per-subagent-type default tier overrides (`light`/`medium`/`heavy`); unconfigured types use the built-in defaults, unlisted types go to scoring |
| `models.active_model.provider` | *(last selected)* | Soft preference for tier routing: models from this provider are picked first; if it lacks the tier, another provider's model is used and the sub-agent is marked cross-provider. A session `/model` override narrows routing to that provider (no cross-provider fallback) |
| `integrations.guardian.enabled` | `true` | Toggle command safety review |
| `storage.transcript.max_age_days` | `30` | Days to retain subagent transcripts |

> Use `wgenty-code config set <dotted.path> <value>` to change any setting, e.g. `config set agent.subagent.max_depth 5`.

---

## CLI at a Glance

```bash
wgenty-code repl                      # Interactive TUI session
wgenty-code query -p "Refactor this"  # One-shot query
wgenty-code config set models.main.name haiku    # Switch models
wgenty-code mcp add --name fs         # Register an MCP server
wgenty-code sandbox status            # Check sandbox state
wgenty-code agent --agent-type plan --prompt "Design an API"
wgenty-code subagent list             # Browse sub-agent transcripts
wgenty-code subagent trace <id>       # Render a trace (call tree / errors)
wgenty-code subagent health           # Success rate + failure breakdown
```

Full command reference: `wgenty-code --help`

### REPL Shortcuts

| Key | Action |
|:----|:-------|
| `Ctrl+P` | Toggle plan mode |
| `Ctrl+O` | Expand/collapse tool output |
| `Shift+Enter` | Newline in input |
| `Enter` | Submit input |
| `Ctrl+C` (double) | Quit |

**Slash commands**: `/model` switch profile · `/undo` rollback edits · `/compact` shrink history · `/memory` manage memories · `/plan` toggle plan mode · `/clear` reset session · `/help`

---

## Development

```bash
cargo build                           # Debug build
cargo test --all                      # Full test suite
cargo clippy --all-targets -- -D warnings  # Zero warnings required
cargo fmt                             # Auto-format
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for branch conventions, commit format, and PR workflow.

---

## Documentation

- [QUICKSTART.md](QUICKSTART.md) - Hands-on getting started
- [INSTALL.md](INSTALL.md) - Platform-specific installation
- [PERFORMANCE_BENCHMARKS.md](PERFORMANCE_BENCHMARKS.md) - Full benchmark data
- [MIGRATION_GUIDE.md](MIGRATION_GUIDE.md) - Moving from TypeScript version
- [CHANGELOG.md](CHANGELOG.md) - Release history
- [CONTRIBUTING.md](CONTRIBUTING.md) - How to contribute

---

## License

MIT - see [LICENSE](LICENSE).

**Repository**: [github.com/zhentingWu-wzt/wgenty-code](https://github.com/zhentingWu-wzt/wgenty-code)
