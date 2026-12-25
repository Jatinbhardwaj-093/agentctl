mod catalog;
mod config;
mod memory;
mod runner;
mod theme;
mod tui;
mod warm;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use config::{AgentSpec, PromptMode, RegistryConfig, config_path};
use runner::{RunOptions, StreamEvent, exec_interactive, fanout_run, run_agent};
use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(
    name = "agentctl",
    version,
    about = "Blazing-fast universal CLI & TUI wrapper to attach, orchestrate, and run any AI agent"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, ValueEnum)]
enum CliPromptMode {
    Flag,
    Argv,
    Stdin,
}

impl From<CliPromptMode> for PromptMode {
    fn from(m: CliPromptMode) -> Self {
        match m {
            CliPromptMode::Flag => PromptMode::Flag,
            CliPromptMode::Argv => PromptMode::Argv,
            CliPromptMode::Stdin => PromptMode::Stdin,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// List all attached & built-in agents with availability status
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Attach a new CLI agent or script to agentctl
    Attach {
        /// Name alias for the agent
        name: String,
        /// Executable binary or path
        #[arg(long)]
        cmd: String,
        /// Base arguments (repeatable)
        #[arg(long = "arg")]
        args: Vec<String>,
        /// How prompts are passed to the agent
        #[arg(long, value_enum, default_value = "argv")]
        mode: CliPromptMode,
        /// Flag name when --mode=flag (e.g. -p)
        #[arg(long)]
        prompt_flag: Option<String>,
        /// Optional description
        #[arg(long)]
        desc: Option<String>,
        /// Set as default agent
        #[arg(long)]
        default: bool,
    },
    /// Detach an agent from config
    Detach {
        /// Agent name to remove
        name: String,
    },
    /// Run a prompt through an attached agent (supports stdin pipe)
    Run {
        /// Target agent name (omit to use default_agent)
        agent: String,
        /// Prompt text (reads stdin if omitted and piped)
        prompt: Vec<String>,
        /// Model slug override (e.g. gpt-5.5, gemini-helium-high)
        #[arg(long, short)]
        model: Option<String>,
        /// Reasoning effort override (low, medium, high, xhigh, max, ultra)
        #[arg(long)]
        effort: Option<String>,
        /// Sub-agent ID override (e.g. for agy --agent)
        #[arg(long)]
        agent_id: Option<String>,
        /// Working directory override
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Timeout in seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// Emit structured JSON result
        #[arg(long)]
        json: bool,
        /// Extra arguments passed after `--`
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Attach directly to an agent's native interactive TTY session
    Exec {
        /// Target agent name
        agent: String,
        /// Working directory override
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Extra arguments passed after `--`
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Run the same prompt across multiple agents concurrently
    Fanout {
        /// Comma-separated agent names, or "all" for every ready agent
        #[arg(long, short)]
        agents: String,
        /// Prompt text
        prompt: Vec<String>,
        /// Working directory override
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Timeout in seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// Emit structured JSON results
        #[arg(long)]
        json: bool,
    },
    /// Launch interactive TUI dashboard
    Tui,
    /// Check config path, environment, and detected agent binaries
    Doctor,
    /// Generate shell completions
    Completions {
        /// Target shell
        shell: Shell,
    },
}

fn read_prompt(words: Vec<String>) -> Result<String> {
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    if !io::stdin().is_terminal() {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        return Ok(buf.trim_end().to_string());
    }
    bail!("no prompt provided; pass prompt args or pipe via stdin");
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut cfg = RegistryConfig::load()?;

    match cli.command {
        None | Some(Commands::Tui) => {
            tui::run_tui(cfg).await?;
        }
        Some(Commands::List { json }) => {
            if json {
                let items: Vec<_> = cfg
                    .agents
                    .iter()
                    .map(|(name, spec)| {
                        serde_json::json!({
                            "name": name,
                            "command": spec.command,
                            "available": spec.is_available(),
                            "path": spec.resolved_path(),
                            "description": spec.description,
                            "default": cfg.default_agent.as_deref() == Some(name),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                println!("{:<14} {:<10} {:<16} {}", "NAME", "STATUS", "COMMAND", "PATH / DESC");
                for (name, spec) in &cfg.agents {
                    let status = if !spec.enabled {
                        "disabled"
                    } else if spec.is_available() {
                        "ready"
                    } else {
                        "missing"
                    };
                    let detail = spec
                        .resolved_path()
                        .map(|p| p.display().to_string())
                        .or_else(|| spec.description.clone())
                        .unwrap_or_default();
                    let marker = if cfg.default_agent.as_deref() == Some(name) {
                        "*"
                    } else {
                        ""
                    };
                    println!("{:<14} {:<10} {:<16} {}", format!("{name}{marker}"), status, spec.command, detail);
                }
            }
        }
        Some(Commands::Attach {
            name,
            cmd,
            args,
            mode,
            prompt_flag,
            desc,
            default,
        }) => {
            let spec = AgentSpec {
                command: cmd,
                args,
                run_args: vec![],
                interactive_args: vec![],
                prompt_mode: mode.into(),
                prompt_flag,
                model_flag: None,
                agent_flag: None,
                default_model: None,
                models: vec![],
                workdir: None,
                env: BTreeMap::new(),
                description: desc,
                enabled: true,
            };
            let avail = spec.is_available();
            cfg.attach(name.clone(), spec);
            if default {
                cfg.default_agent = Some(name.clone());
            }
            let path = cfg.save()?;
            println!(
                "attached '{}' (status: {}) -> {}",
                name,
                if avail { "ready" } else { "missing" },
                path.display()
            );
        }
        Some(Commands::Detach { name }) => {
            if cfg.detach(&name) {
                let path = cfg.save()?;
                println!("detached '{}' -> {}", name, path.display());
            } else {
                bail!("agent '{name}' not found");
            }
        }
        Some(Commands::Run {
            agent,
            prompt,
            model,
            effort,
            agent_id,
            cwd,
            timeout,
            json,
            extra,
        }) => {
            let spec = cfg.get_agent(&agent)?.clone();
            let prompt_text = read_prompt(prompt)?;
            let opts = RunOptions {
                cwd,
                timeout: Duration::from_secs(timeout.unwrap_or(cfg.timeout_secs)),
                model,
                agent_id,
                effort,
                extra_args: extra,
                env: BTreeMap::new(),
            };

            if json {
                let res = run_agent(&agent, &spec, &prompt_text, &opts, None).await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
                if res.exit_code != 0 {
                    std::process::exit(res.exit_code);
                }
            } else {
                let (tx, mut rx) = mpsc::unbounded_channel();
                let printer = tokio::spawn(async move {
                    while let Some(ev) = rx.recv().await {
                        match ev {
                            StreamEvent::StdoutLine { line, .. } => println!("{line}"),
                            StreamEvent::StdoutDelta { delta, .. } => {
                                use std::io::Write;
                                print!("{delta}");
                                let _ = io::stdout().flush();
                            }
                            StreamEvent::StderrLine { line, .. } => eprintln!("{line}"),
                            StreamEvent::Finished(_) => {}
                        }
                    }
                });
                let res = run_agent(&agent, &spec, &prompt_text, &opts, Some(tx)).await?;
                let _ = printer.await;
                if res.exit_code != 0 {
                    std::process::exit(res.exit_code);
                }
            }
        }
        Some(Commands::Exec { agent, cwd, extra }) => {
            let spec = cfg.get_agent(&agent)?;
            let code = exec_interactive(&agent, spec, cwd.as_ref(), &extra)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Some(Commands::Fanout {
            agents,
            prompt,
            cwd,
            timeout,
            json,
        }) => {
            let prompt_text = read_prompt(prompt)?;
            let targets: Vec<(String, AgentSpec)> = if agents.trim() == "all" {
                cfg.agents
                    .iter()
                    .filter(|(_, s)| s.is_available())
                    .map(|(n, s)| (n.clone(), s.clone()))
                    .collect()
            } else {
                let mut list = Vec::new();
                for name in agents.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    let spec = cfg.get_agent(name)?.clone();
                    list.push((name.to_string(), spec));
                }
                list
            };

            if targets.is_empty() {
                bail!("no ready target agents for fanout");
            }

            let opts = RunOptions {
                cwd,
                timeout: Duration::from_secs(timeout.unwrap_or(cfg.timeout_secs)),
                model: None,
                agent_id: None,
                effort: None,
                extra_args: vec![],
                env: BTreeMap::new(),
            };
            let results = fanout_run(targets, &prompt_text, &opts, None).await;
            if json {
                let collected: Vec<_> = results
                    .into_iter()
                    .filter_map(|r| r.ok())
                    .collect();
                println!("{}", serde_json::to_string_pretty(&collected)?);
            } else {
                for r in results {
                    match r {
                        Ok(res) => {
                            println!("=== {} (exit {} | {}ms) ===", res.agent, res.exit_code, res.duration_ms);
                            if !res.stdout.is_empty() {
                                print!("{}", res.stdout);
                            }
                            if !res.stderr.is_empty() {
                                eprint!("{}", res.stderr);
                            }
                        }
                        Err(err) => eprintln!("=== error: {err:#} ==="),
                    }
                }
            }
        }
        Some(Commands::Doctor) => {
            let path = config_path().context("config path")?;
            println!("config: {} (exists: {})", path.display(), path.exists());
            println!("timeout: {}s", cfg.timeout_secs);
            let ready = cfg.agents.values().filter(|s| s.is_available()).count();
            println!("agents: {ready}/{} ready", cfg.agents.len());
            for (name, spec) in &cfg.agents {
                let mark = if spec.is_available() { "OK" } else { "MISSING" };
                println!("  [{mark:<7}] {name:<12} -> {}", spec.command);
            }
        }
        Some(Commands::Completions { shell }) => {
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, "agentctl", &mut io::stdout());
        }
    }

    Ok(())
}
