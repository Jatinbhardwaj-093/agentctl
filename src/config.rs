use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// How a prompt string is passed to the underlying agent CLI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PromptMode {
    /// Pass prompt as a flag value, e.g. `-p "<prompt>"`.
    Flag,
    /// Pass prompt as positional argument(s) at the end of `args`.
    #[default]
    Argv,
    /// Write prompt to the child process stdin.
    Stdin,
}

/// Specification for a single attached agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSpec {
    /// Executable name or absolute path.
    pub command: String,
    /// Default base arguments prepended before prompt/extra args.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra arguments used only for non-interactive `run` / `fanout`.
    #[serde(default)]
    pub run_args: Vec<String>,
    /// Extra arguments used only for interactive `exec`.
    #[serde(default)]
    pub interactive_args: Vec<String>,
    /// How prompt is delivered in non-interactive `run` mode.
    #[serde(default)]
    pub prompt_mode: PromptMode,
    /// Flag name when `prompt_mode == PromptMode::Flag` (e.g. "-p").
    #[serde(default)]
    pub prompt_flag: Option<String>,
    /// Optional flag used to select a provider model (e.g. "--model" or "-m").
    #[serde(default)]
    pub model_flag: Option<String>,
    /// Optional flag used to select a sub-agent (e.g. "--agent").
    #[serde(default)]
    pub agent_flag: Option<String>,
    /// Optional default model slug for this provider.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Optional static model list configured by the user.
    #[serde(default)]
    pub models: Vec<String>,
    /// Optional working directory override.
    #[serde(default)]
    pub workdir: Option<PathBuf>,
    /// Environment variables injected when spawning this agent.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional human-readable description.
    #[serde(default)]
    pub description: Option<String>,
    /// Whether this entry is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl AgentSpec {
    /// Resolve whether the underlying command exists on PATH or as a file.
    pub fn resolved_path(&self) -> Option<PathBuf> {
        let p = Path::new(&self.command);
        if p.is_absolute() || self.command.contains('/') {
            if p.exists() {
                return Some(p.to_path_buf());
            }
            return None;
        }
        which::which(&self.command).ok()
    }

    /// True if the command binary is currently available.
    pub fn is_available(&self) -> bool {
        self.enabled && self.resolved_path().is_some()
    }

    /// Build argv and optional stdin payload for a non-interactive prompt run.
    #[allow(dead_code)]
    pub fn build_run_invocation(&self, prompt: &str, extra_args: &[String]) -> (Vec<String>, Option<String>) {
        self.build_run_invocation_with_selection(prompt, None, None, None, extra_args)
    }

    /// Build argv and optional stdin payload with an optional model or sub-agent selection.
    pub fn build_run_invocation_with_selection(
        &self,
        prompt: &str,
        model: Option<&str>,
        agent_id: Option<&str>,
        effort: Option<&str>,
        extra_args: &[String],
    ) -> (Vec<String>, Option<String>) {
        let mut argv = Vec::new();
        let mut base_args = self.args.clone();

        // Ollama passes model as positional arg right after `run` (e.g. `ollama run llama3.2`).
        if let Some(m) = model
            && self.model_flag.is_none()
            && self.command == "ollama"
            && base_args.first().map(|s| s.as_str()) == Some("run")
        {
            if base_args.len() >= 2 {
                base_args[1] = m.to_string();
            } else {
                base_args.push(m.to_string());
            }
        }

        argv.extend(base_args);
        argv.extend(self.run_args.iter().cloned());

        if let Some(m) = model
            && let Some(flag) = &self.model_flag
        {
            argv.push(flag.clone());
            argv.push(m.to_string());
        }

        if let Some(eff) = effort {
            if self.command == "codex" {
                argv.push("-c".to_string());
                argv.push(format!("model_reasoning_effort=\"{eff}\""));
            } else if self.command == "agy" {
                argv.push("--effort".to_string());
                argv.push(eff.to_string());
            }
        }

        if let Some(aid) = agent_id
            && let Some(flag) = &self.agent_flag
        {
            argv.push(flag.clone());
            argv.push(aid.to_string());
        }

        let mut stdin_payload = None;
        if !prompt.is_empty() {
            match self.prompt_mode {
                PromptMode::Flag => {
                    if let Some(flag) = &self.prompt_flag {
                        argv.push(flag.clone());
                    }
                    argv.push(prompt.to_string());
                }
                PromptMode::Argv => {
                    argv.push(prompt.to_string());
                }
                PromptMode::Stdin => {
                    stdin_payload = Some(prompt.to_string());
                }
            }
        }

        argv.extend(extra_args.iter().cloned());
        (argv, stdin_payload)
    }

    /// Build argv for interactive passthrough (`exec`).
    pub fn build_exec_invocation(&self, extra_args: &[String]) -> Vec<String> {
        let mut argv = Vec::new();
        argv.extend(self.args.iter().cloned());
        argv.extend(self.interactive_args.iter().cloned());
        argv.extend(extra_args.iter().cloned());
        argv
    }
}

/// Top-level persisted configuration (`~/.config/agentctl/agents.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryConfig {
    #[serde(default)]
    pub default_agent: Option<String>,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentSpec>,
}

fn default_timeout_secs() -> u64 {
    300
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            default_agent: None,
            theme: Some("terminal".to_string()),
            timeout_secs: default_timeout_secs(),
            agents: builtin_presets(),
        }
    }
}

/// Built-in adapters for common AI agent CLIs.
pub fn builtin_presets() -> BTreeMap<String, AgentSpec> {
    let mut map = BTreeMap::new();

    map.insert(
        "claude".to_string(),
        AgentSpec {
            command: "claude".to_string(),
            args: vec![],
            run_args: vec![],
            interactive_args: vec![],
            prompt_mode: PromptMode::Flag,
            prompt_flag: Some("-p".to_string()),
            model_flag: Some("--model".to_string()),
            agent_flag: None,
            default_model: None,
            models: vec![],
            workdir: None,
            env: BTreeMap::new(),
            description: Some("Anthropic Claude Code CLI".to_string()),
            enabled: true,
        },
    );

    map.insert(
        "codex".to_string(),
        AgentSpec {
            command: "codex".to_string(),
            args: vec![],
            run_args: vec!["exec".to_string(), "--skip-git-repo-check".to_string()],
            interactive_args: vec![],
            prompt_mode: PromptMode::Argv,
            prompt_flag: None,
            model_flag: Some("-m".to_string()),
            agent_flag: None,
            default_model: None,
            models: vec![],
            workdir: None,
            env: BTreeMap::new(),
            description: Some("OpenAI Codex CLI".to_string()),
            enabled: true,
        },
    );

    map.insert(
        "gemini".to_string(),
        AgentSpec {
            command: "gemini".to_string(),
            args: vec![],
            run_args: vec![],
            interactive_args: vec![],
            prompt_mode: PromptMode::Flag,
            prompt_flag: Some("-p".to_string()),
            model_flag: Some("-m".to_string()),
            agent_flag: None,
            default_model: None,
            models: vec![],
            workdir: None,
            env: BTreeMap::new(),
            description: Some("Google Gemini CLI".to_string()),
            enabled: true,
        },
    );

    map.insert(
        "agy".to_string(),
        AgentSpec {
            command: "agy".to_string(),
            args: vec![],
            run_args: vec![],
            interactive_args: vec![],
            prompt_mode: PromptMode::Flag,
            prompt_flag: Some("-p".to_string()),
            model_flag: Some("--model".to_string()),
            agent_flag: Some("--agent".to_string()),
            default_model: None,
            models: vec![],
            workdir: None,
            env: BTreeMap::new(),
            description: Some("Google Antigravity CLI".to_string()),
            enabled: true,
        },
    );

    map.insert(
        "ollama".to_string(),
        AgentSpec {
            command: "ollama".to_string(),
            args: vec!["run".to_string(), "llama3.2".to_string()],
            run_args: vec![],
            interactive_args: vec![],
            prompt_mode: PromptMode::Argv,
            prompt_flag: None,
            model_flag: None,
            agent_flag: None,
            default_model: Some("llama3.2".to_string()),
            models: vec![],
            workdir: None,
            env: BTreeMap::new(),
            description: Some("Local Ollama runner".to_string()),
            enabled: true,
        },
    );

    map
}

/// Resolve the config file path (`AGENTCTL_CONFIG` or `~/.config/agentctl/agents.toml`).
pub fn config_path() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("AGENTCTL_CONFIG")
        && !custom.trim().is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    let base = dirs::config_dir().context("unable to resolve user config directory")?;
    Ok(base.join("agentctl").join("agents.toml"))
}

impl RegistryConfig {
    /// Load config from disk, or initialize with built-in presets if absent.
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        let parsed: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config at {}", path.display()))?;
        Ok(parsed)
    }

    /// Persist config to disk, creating parent directories as needed.
    pub fn save(&self) -> Result<PathBuf> {
        let path = config_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let serialized = toml::to_string_pretty(self).context("failed to serialize config")?;
        fs::write(&path, serialized)
            .with_context(|| format!("failed to write config to {}", path.display()))?;
        Ok(path)
    }

    /// Look up an agent by name, returning a clear error if missing or disabled.
    pub fn get_agent(&self, name: &str) -> Result<&AgentSpec> {
        let spec = self
            .agents
            .get(name)
            .with_context(|| format!("agent '{name}' not attached; run `agentctl list` or `agentctl attach`"))?;
        if !spec.enabled {
            bail!("agent '{name}' is disabled in config");
        }
        Ok(spec)
    }

    /// Attach or update an agent entry.
    pub fn attach(&mut self, name: String, spec: AgentSpec) {
        self.agents.insert(name, spec);
    }

    /// Detach an agent entry, returning true if it existed.
    pub fn detach(&mut self, name: &str) -> bool {
        if self.default_agent.as_deref() == Some(name) {
            self.default_agent = None;
        }
        self.agents.remove(name).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_flag_invocation() {
        let presets = builtin_presets();
        let claude = presets.get("claude").unwrap();
        let (argv, stdin) = claude.build_run_invocation("hello", &["--verbose".into()]);
        assert_eq!(argv, vec!["-p", "hello", "--verbose"]);
        assert!(stdin.is_none());
    }

    #[test]
    fn builds_argv_invocation() {
        let presets = builtin_presets();
        let codex = presets.get("codex").unwrap();
        let (argv, stdin) = codex.build_run_invocation("fix bug", &[]);
        assert_eq!(argv, vec!["exec", "--skip-git-repo-check", "fix bug"]);
        assert!(stdin.is_none());

        let (argv_model, _) = codex.build_run_invocation_with_selection("fix bug", Some("gpt-5.5"), None, Some("high"), &[]);
        assert_eq!(argv_model, vec!["exec", "--skip-git-repo-check", "-m", "gpt-5.5", "-c", "model_reasoning_effort=\"high\"", "fix bug"]);

        let agy = presets.get("agy").unwrap();
        let (argv_agy, _) = agy.build_run_invocation_with_selection("hi", Some("gemini-helium-high"), None, None, &[]);
        assert_eq!(argv_agy, vec!["--model", "gemini-helium-high", "-p", "hi"]);
    }

    #[test]
    fn builds_stdin_invocation() {
        let spec = AgentSpec {
            command: "cat".into(),
            args: vec![],
            run_args: vec![],
            interactive_args: vec![],
            prompt_mode: PromptMode::Stdin,
            prompt_flag: None,
            model_flag: None,
            agent_flag: None,
            default_model: None,
            models: vec![],
            workdir: None,
            env: BTreeMap::new(),
            description: None,
            enabled: true,
        };
        let (argv, stdin) = spec.build_run_invocation("stream me", &[]);
        assert!(argv.is_empty());
        assert_eq!(stdin.as_deref(), Some("stream me"));
    }
}
