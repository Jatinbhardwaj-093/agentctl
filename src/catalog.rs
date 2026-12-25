use crate::config::{RegistryConfig, config_path};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Default,
    Model,
    Agent,
}

/// A selectable provider + model/agent combination shown in `/agent`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogEntry {
    pub provider: String,
    pub id: Option<String>,
    pub label: String,
    pub kind: EntryKind,
    pub available: bool,
    #[serde(default)]
    pub source: Option<String>,
}

impl CatalogEntry {
    pub fn display_title(&self) -> String {
        match (&self.id, &self.kind) {
            (None, _) => format!("{} · default", self.provider),
            (Some(_), EntryKind::Agent) => format!("{} · @{}", self.provider, self.label),
            (Some(_), _) => format!("{} · {}", self.provider, self.label),
        }
    }

    pub fn model_arg(&self) -> Option<&str> {
        if self.kind == EntryKind::Model {
            self.id.as_deref()
        } else {
            None
        }
    }

    pub fn agent_arg(&self) -> Option<&str> {
        if self.kind == EntryKind::Agent {
            self.id.as_deref()
        } else {
            None
        }
    }

    pub fn matches(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        q.split_whitespace().all(|term| {
            self.provider.to_lowercase().contains(term)
                || self.label.to_lowercase().contains(term)
                || self
                    .id
                    .as_deref()
                    .is_some_and(|i| i.to_lowercase().contains(term))
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CatalogCache {
    #[serde(default)]
    provider_items: BTreeMap<String, Vec<CatalogEntry>>,
}

fn cache_path() -> Option<PathBuf> {
    let cfg = config_path().ok()?;
    cfg.parent().map(|p| p.join("catalog_cache.json"))
}

fn load_cache() -> CatalogCache {
    let Some(path) = cache_path() else {
        return CatalogCache::default();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return CatalogCache::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_cache(cache: &CatalogCache) {
    let Some(path) = cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let _ = fs::write(path, json);
    }
}

/// Build an immediate catalog using local cache, `~/.codex/models_cache.json`, and static config.
pub fn load_instant_catalog(config: &RegistryConfig) -> Vec<CatalogEntry> {
    let cache = load_cache();
    let mut all = Vec::new();

    // Order: available providers first, then unavailable providers.
    let mut ready = Vec::new();
    let mut missing = Vec::new();
    for (name, spec) in &config.agents {
        if spec.is_available() {
            ready.push((name, spec));
        } else {
            missing.push((name, spec));
        }
    }

    for (name, spec) in ready.into_iter().chain(missing) {
        let available = spec.is_available();
        let mut items = Vec::new();

        // Always allow user-configured static models first.
        for m in &spec.models {
            items.push(CatalogEntry {
                provider: name.clone(),
                id: Some(m.clone()),
                label: m.clone(),
                kind: EntryKind::Model,
                available,
                source: Some("config".into()),
            });
        }

        // Instant local discovery for Codex from `~/.codex/models_cache.json`.
        if name == "codex" || spec.command == "codex" {
            let codex_items = discover_codex_cache(name, available);
            if !codex_items.is_empty() {
                items.extend(codex_items);
            }
        }

        // Cached dynamic discovery (from prior `agy models`, `ollama list`, etc.).
        if items.is_empty()
            && let Some(cached) = cache.provider_items.get(name)
        {
            for mut entry in cached.clone() {
                entry.available = available;
                items.push(entry);
            }
        }

        // Built-in sensible aliases when provider has no dynamic cache yet.
        if items.is_empty() && (name == "claude" || spec.command == "claude") {
            for (slug, label) in [
                ("sonnet", "Claude Sonnet"),
                ("opus", "Claude Opus"),
                ("haiku", "Claude Haiku"),
            ] {
                items.push(CatalogEntry {
                    provider: name.clone(),
                    id: Some(slug.into()),
                    label: label.into(),
                    kind: EntryKind::Model,
                    available,
                    source: Some("alias".into()),
                });
            }
        }

        if items.is_empty() && (name == "gemini" || spec.command == "gemini") {
            for (slug, label) in [
                ("gemini-2.5-pro", "Gemini 2.5 Pro"),
                ("gemini-2.5-flash", "Gemini 2.5 Flash"),
            ] {
                items.push(CatalogEntry {
                    provider: name.clone(),
                    id: Some(slug.into()),
                    label: label.into(),
                    kind: EntryKind::Model,
                    available,
                    source: Some("alias".into()),
                });
            }
        }

        // Ensure every provider always has at least a `default` entry.
        if items.is_empty() {
            items.push(CatalogEntry {
                provider: name.clone(),
                id: None,
                label: "Default".into(),
                kind: EntryKind::Default,
                available,
                source: Some("default".into()),
            });
        } else {
            // Also offer an explicit Default option for providers that allow omitting --model.
            if !items.iter().any(|e| e.kind == EntryKind::Default)
                && name != "agy"
                && name != "codex"
            {
                items.insert(
                    0,
                    CatalogEntry {
                        provider: name.clone(),
                        id: None,
                        label: "Default".into(),
                        kind: EntryKind::Default,
                        available,
                        source: Some("default".into()),
                    },
                );
            }
        }

        all.extend(items);
    }

    all
}

/// Asynchronously query installed provider CLIs (`agy models`, `agy agents`, `ollama list`,
/// `~/.codex/models_cache.json`) and persist results to cache.
pub async fn refresh_catalog(config: &RegistryConfig) -> Vec<CatalogEntry> {
    let mut cache = load_cache();

    for (name, spec) in &config.agents {
        if !spec.is_available() {
            continue;
        }
        if name == "agy" || spec.command == "agy" {
            let mut found = Vec::new();
            found.extend(discover_agy_models(name, &spec.command).await);
            found.extend(discover_agy_agents(name, &spec.command).await);
            if !found.is_empty() {
                cache.provider_items.insert(name.clone(), found);
            }
        } else if name == "ollama" || spec.command == "ollama" {
            let found = discover_ollama_models(name, &spec.command).await;
            if !found.is_empty() {
                cache.provider_items.insert(name.clone(), found);
            }
        } else if name == "codex" || spec.command == "codex" {
            let found = discover_codex_cache(name, true);
            if !found.is_empty() {
                cache.provider_items.insert(name.clone(), found);
            }
        }
    }

    save_cache(&cache);
    load_instant_catalog(config)
}

/// Parse `~/.codex/models_cache.json` written by Codex CLI login.
fn discover_codex_cache(provider: &str, available: bool) -> Vec<CatalogEntry> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let path = home.join(".codex").join("models_cache.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(models) = val.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for m in models {
        let vis = m.get("visibility").and_then(|v| v.as_str()).unwrap_or("list");
        if vis == "hide" {
            continue;
        }
        let Some(slug) = m.get("slug").and_then(|v| v.as_str()) else {
            continue;
        };
        let label = m
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or(slug)
            .to_string();
        out.push(CatalogEntry {
            provider: provider.to_string(),
            id: Some(slug.to_string()),
            label,
            kind: EntryKind::Model,
            available,
            source: Some("codex-cache".into()),
        });
    }
    out
}

async fn discover_agy_models(provider: &str, cmd: &str) -> Vec<CatalogEntry> {
    let Ok(Ok(output)) = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        Command::new(cmd).arg("models").output(),
    )
    .await
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_agy_models(provider, &String::from_utf8_lossy(&output.stdout))
}

async fn discover_agy_agents(provider: &str, cmd: &str) -> Vec<CatalogEntry> {
    let Ok(Ok(output)) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        Command::new(cmd).arg("agents").output(),
    )
    .await
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_agy_agents(provider, &String::from_utf8_lossy(&output.stdout))
}

async fn discover_ollama_models(provider: &str, cmd: &str) -> Vec<CatalogEntry> {
    let Ok(Ok(output)) = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        Command::new(cmd).arg("list").output(),
    )
    .await
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_ollama_list(provider, &String::from_utf8_lossy(&output.stdout))
}

/// Strip ANSI escape codes and spinner `\r` prefixes from CLI stdout.
fn clean_terminal_lines(raw: &str) -> Vec<String> {
    let mut cleaned = Vec::new();
    for line in raw.split('\n') {
        // After the last carriage return lies the final rendered text.
        let after_cr = line.rsplit('\r').next().unwrap_or(line);
        let no_ansi = strip_ansi(after_cr);
        let trimmed = no_ansi.trim();
        if !trimmed.is_empty() {
            cleaned.push(trimmed.to_string());
        }
    }
    cleaned
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub fn parse_agy_models(provider: &str, stdout: &str) -> Vec<CatalogEntry> {
    let mut out = Vec::new();
    for line in clean_terminal_lines(stdout) {
        if line.contains("Fetching available models") || line.starts_with("ERROR:") {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(id) = parts.next() else {
            continue;
        };
        let label = parts.next().map(|s| s.trim()).unwrap_or(id);
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c)) {
            continue;
        }
        out.push(CatalogEntry {
            provider: provider.to_string(),
            id: Some(id.to_string()),
            label: if label.is_empty() {
                id.to_string()
            } else {
                label.to_string()
            },
            kind: EntryKind::Model,
            available: true,
            source: Some("agy models".into()),
        });
    }
    out
}

pub fn parse_agy_agents(provider: &str, stdout: &str) -> Vec<CatalogEntry> {
    let mut out = Vec::new();
    for line in clean_terminal_lines(stdout) {
        if line.starts_with("ERROR:") || line.to_lowercase().starts_with("no agents") {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(id) = parts.next() else {
            continue;
        };
        let label = parts.next().map(|s| s.trim()).unwrap_or(id);
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
            continue;
        }
        out.push(CatalogEntry {
            provider: provider.to_string(),
            id: Some(id.to_string()),
            label: if label.is_empty() {
                id.to_string()
            } else {
                label.to_string()
            },
            kind: EntryKind::Agent,
            available: true,
            source: Some("agy agents".into()),
        });
    }
    out
}

pub fn parse_ollama_list(provider: &str, stdout: &str) -> Vec<CatalogEntry> {
    let mut out = Vec::new();
    for (idx, line) in clean_terminal_lines(stdout).into_iter().enumerate() {
        if idx == 0 && line.to_uppercase().starts_with("NAME") {
            continue;
        }
        let Some(model) = line.split_whitespace().next() else {
            continue;
        };
        if model.is_empty() {
            continue;
        }
        out.push(CatalogEntry {
            provider: provider.to_string(),
            id: Some(model.to_string()),
            label: model.to_string(),
            kind: EntryKind::Model,
            available: true,
            source: Some("ollama list".into()),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_models_with_spinner_prefix() {
        let raw = "\r⠋ Fetching available models...\r⠙ Fetching available models...\rgemini-helium-high        Gemini Helium (High)\ngemini-4-hydrogen-medium  Gemini Hydrogen (Medium)\n";
        let parsed = parse_agy_models("agy", raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id.as_deref(), Some("gemini-helium-high"));
        assert_eq!(parsed[0].label, "Gemini Helium (High)");
        assert_eq!(parsed[1].id.as_deref(), Some("gemini-4-hydrogen-medium"));
    }

    #[test]
    fn parses_ollama_list_skips_header() {
        let raw = "NAME               ID              SIZE      MODIFIED\nllama3.2:latest    a80c4f17acd5    2.0 GB    2 days ago\nqwen2.5-coder:7b   dae161e27b0e    4.7 GB    1 week ago\n";
        let parsed = parse_ollama_list("ollama", raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id.as_deref(), Some("llama3.2:latest"));
        assert_eq!(parsed[1].id.as_deref(), Some("qwen2.5-coder:7b"));
    }
}
