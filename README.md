# agentctl

Blazing-fast universal CLI & TUI wrapper to attach, orchestrate, and run any AI agent from one terminal interface.

## Features

- **Attach any agent**: Wrap built-in CLIs (`claude`, `codex`, `gemini`, `agy`, `ollama`) or attach any custom binary/script via `argv`, `flag`, or `stdin` prompt modes.
- **Interactive TUI + fast subcommands**: Full `ratatui` dashboard (`agentctl` / `agentctl tui`) with live streaming output, agent sidebar, inline attach (`a`), and one-key broadcast (`Ctrl+B`), plus pipe-friendly subcommands for scripts.
- **Concurrent fanout**: Run the same prompt across multiple agents in parallel (`agentctl fanout --agents claude,gemini,codex "explain this"`).
- **Native TTY passthrough**: Drop straight into any agent's interactive session (`agentctl exec claude`).
- **Single static binary**: Written in Rust with sub-millisecond startup and zero runtime dependencies.

## Install

```bash
cargo install --path .
```

Or build release binary:

```bash
cargo build --release
# Binary at target/release/agentctl
```

## Quick Start

```bash
# Launch interactive TUI dashboard
agentctl

# List built-in & attached agents
agentctl list

# Attach any custom CLI or script
agentctl attach my-agent --cmd python3 --arg agent.py --mode stdin

# Run a prompt through any agent (or pipe via stdin)
agentctl run claude "summarize this repo"
echo "review diff" | agentctl run codex

# Fan out a prompt to multiple agents concurrently
agentctl fanout --agents all "what is 2+2?"

# Drop into native interactive session
agentctl exec gemini

# Check environment & detected CLIs
agentctl doctor
```

## Configuration

Config lives at `~/.config/agentctl/agents.toml` (override with `AGENTCTL_CONFIG`).

```toml
timeout_secs = 300
default_agent = "claude"

[agents.custom]
command = "my-agent-bin"
args = ["--fast"]
prompt_mode = "flag" # "argv" | "flag" | "stdin"
prompt_flag = "-p"
```

## TUI Commands & Keybindings

Clean Antigravity-style unified chat: no cluttered top tabs, continuous shared context across every provider/model switch. Both `/` and `\` prefixes work for all commands.

| Command / Key | Action |
|---|---|
| `/agent` (`Ctrl+P` / `F2`) | Open searchable picker (`←`/`→` switches model effort tier inline) |
| `/ask <provider> <msg>` | Send a one-off prompt to another provider without switching active model |
| `/compare <msg>` | Run the same prompt across all logged-in providers concurrently |
| `/effort [level]` (`Shift+Tab`) | Adjust reasoning effort (`low`, `medium`, `high`, `xhigh`, `max`, `ultra`) |
| `/file <path> [msg]` | Attach local file contents to shared context (optional prompt) |
| `/diff [msg]` | Attach or review current `git diff` |
| `/sh <cmd>` (`!<cmd>`) | Run a shell command and attach its output as context |
| `/cd <path>` | Change working directory and reload project memory |
| `/handoff` | Summarize conversation directly into shared project memory |
| `/pin <rule\|clear>` | Add, list, or clear persistent instructions shared across all models |
| `/retry` / `/undo` | Re-run last prompt with current model/effort, or pop & edit last turn |
| `/compact` / `/copy` | Trim older turns to recent 4, or copy last response to clipboard |
| `/theme` (`Ctrl+T` / `F3`) | Live-preview theme picker (persisted in `agents.toml`) |
| `/memory [add <note>\|clear]` | Shared project memory injected across every model/provider |
| `/skills [name]` | Discover & toggle shared `SKILL.md` skills (reads `~/.agents/skills` & Antigravity skills) |
| `/sessions [id]` / `/rename` | Auto-saved cross-model conversations; list, resume, or rename |
| `/status` | Show active provider, model, theme, and context stats |
| `/doctor` | Check config path and detected provider CLIs |
| `/context` | Inspect rolling conversation context usage |
| `/export [path]` | Export conversation to markdown |
| `/attach` | Attach custom CLI agent (`name=command [args...]`) |
| `/detach <name>` | Remove an attached agent |
| `/tty` (`Ctrl+O`) | Drop into active provider's native interactive TTY |
| `/new` (`Ctrl+N`) | Start fresh conversation (reset context) |
| `/clear` (`Ctrl+L`) | Clear screen view |
| `/reload` (`Ctrl+R`) | Reload `agents.toml` and refresh provider model catalog |
| `/help` (`F1`) | Open help overlay |
| `/quit` (`Ctrl+D` / `Ctrl+Z` / `Ctrl+Q` / `Ctrl+C`) | Exit `agentctl` |

Themes included: `terminal` (default, inherits your terminal's original ANSI colors), `tokyo-night`, `catppuccin-mocha`, `gruvbox-dark`, `nord`, `dracula`, `solarized-dark`, and `light`.

Dynamic discovery automatically loads models/agents from your logged-in CLIs:
- `agy`: `agy models` and `agy agents`
- `codex`: `~/.codex/models_cache.json`
- `ollama`: `ollama list`
- `claude` / `gemini`: sensible model aliases + custom `models = [...]` in `agents.toml`

## License

MIT
