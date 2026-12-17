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

## TUI Keybindings

No modal switching: start typing immediately.

| Key | Action |
|---|---|
| `Enter` | Send prompt (`@agent ...` or `@all ...` routes inline) |
| `Tab` / `Shift+Tab` | Switch next / previous agent |
| `Alt+1..9` or Click | Jump to agent directly |
| `Up` / `Down` | Prompt history (or switch agent when input empty) |
| `Ctrl+B` | Broadcast prompt to all ready agents |
| `Ctrl+N` | Attach new agent (`name=command [args...]`) |
| `Ctrl+L` | Clear current agent output |
| `Ctrl+R` | Reload `agents.toml` |
| `Ctrl+Q` / `Ctrl+C` | Quit |

## License

MIT
