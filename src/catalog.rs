use crate::config::{RegistryConfig, config_path};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use tokio::process::Command;

const EFFORT_ORDER: &[&str] = &["none", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Default,
    Model,
    Agent,
}

/// A selectable provider + model/agent combination shown in `/agent`.
/// Effort variants (low / medium / high / xhigh / max / ultra) are grouped
/// onto the base model so users adjust effort as a switcher, not separate rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogEntry {
    pub provider: String,
    pub id: Option<String>,
    pub label: String,
    pub kind: EntryKind,
    pub available: bool,
    #[serde(default)]
    pub source: Option<String>,
    /// Ordered reasoning effort levels supported by this model.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// Optional mapping from effort level -> exact CLI model slug (used by `agy`).
    #[serde(default)]
    pub effort_models: BTreeMap<String, String>,
    /// Currently selected effort level.
    #[serde(default)]
    pub selected_effort: Option<String>,
}

impl CatalogEntry {
    pub fn display_title(&self) -> String {
        match (&self.id, &self.kind) {
            (None, _) => format!("{} · default", self.provider),
            (Some(_), EntryKind::Agent) => format!("{} · @{}", self.provider, self.label),
            (Some(_), _) => format!("{} · {}", self.provider, self.label),
        }
    }

    pub fn display_model_name(&self) -> String {
        let base = if self.kind == EntryKind::Agent {
            format!("@{}", self.label)
        } else {
            self.label.clone()
        };
        if let Some(eff) = &self.selected_effort
            && !self.efforts.is_empty()
        {
            format!("{base} [{eff}]")
        } else {
            base
        }
    }

    /// CLI model slug to pass to `--model` / `-m` (resolving effort variant slug if present).
    pub fn model_arg(&self) -> Option<&str> {
        if self.kind != EntryKind::Model {
            return None;
        }
        if let Some(eff) = &self.selected_effort
            && let Some(slug) = self.effort_models.get(eff)
        {
            return Some(slug.as_str());
        }
        self.id.as_deref()
    }

    pub fn agent_arg(&self) -> Option<&str> {
        if self.kind == EntryKind::Agent {
            self.id.as_deref()
        } else {
            None
        }
    }

    /// Effort value to pass via provider effort flag/config when effort is NOT encoded in model slug.
    pub fn effort_arg(&self) -> Option<&str> {
        if !self.effort_models.is_empty() || self.efforts.is_empty() {
            return None;
        }
        self.selected_effort.as_deref()
    }

    /// Step to next/previous reasoning effort level; returns the new level if changed.
    pub fn cycle_effort(&mut self, delta: isize) -> Option<&str> {
        if self.efforts.len() <= 1 {
            return None;
        }
        let len = self.efforts.len() as isize;
        let cur = self
            .selected_effort
            .as_deref()
            .and_then(|e| self.efforts.iter().position(|x| x == e))
            .unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(len) as usize;
        self.selected_effort = Some(self.efforts[next].clone());
        self.selected_effort.as_deref()
    }

    /// Set a specific effort level if supported by this model.
    pub fn set_effort(&mut self, level: &str) -> bool {
        let q = level.trim().to_lowercase();
        if let Some(found) = self.efforts.iter().find(|e| e.to_lowercase() == q) {
            self.selected_effort = Some(found.clone());
            return true;
        }
        false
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
                || self.efforts.iter().any(|e| e.contains(term))
        })
    }
}

fn effort_rank(effort: &str) -> usize {
    EFFORT_ORDER
        .iter()
        .position(|&e| e == effort)
        .unwrap_or(EFFORT_ORDER.len())
}

fn default_effort(efforts: &[String]) -> Option<String> {
    if efforts.is_empty() {
        return None;
    }
    for pref in ["medium", "high", "low"] {
        if let Some(found) = efforts.iter().find(|e| e.as_str() == pref) {
            return Some(found.clone());
        }
    }
    efforts.first().cloned()
}

/// Extract `(base_id, base_label, effort)` if a model ID/label encodes an effort tier suffix.
fn split_effort_variant(id: &str, label: &str) -> Option<(String, String, String)> {
    let lower_id = id.to_lowercase();
    for &eff in EFFORT_ORDER {
        let suffix = format!("-{eff}");
        if lower_id.ends_with(&suffix) && id.len() > suffix.len() {
            let base_id = id[..id.len() - suffix.len()].to_string();
            let base_label = strip_paren_effort(label, eff);
            return Some((base_id, base_label, eff.to_string()));
        }
    }
    None
}

fn strip_paren_effort(label: &str, eff: &str) -> String {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind('(')
        && trimmed.ends_with(')')
    {
        let inside = trimmed[open + 1..trimmed.len() - 1].trim().to_lowercase();
        if inside == eff {
            return trimmed[..open].trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Collapse effort-suffixed sibling models (e.g. `gemini-helium-{low,medium,high,xhigh}`)
/// into a single model entry with an effort switcher.
pub fn collapse_effort_variants(entries: Vec<CatalogEntry>) -> Vec<CatalogEntry> {
    let mut out: Vec<CatalogEntry> = Vec::new();
    let mut group_idx: BTreeMap<(String, String), usize> = BTreeMap::new();

    for entry in entries {
        if entry.kind == EntryKind::Model
            && entry.efforts.is_empty()
            && let Some(full_id) = entry.id.as_deref()
            && let Some((base_id, base_label, eff)) = split_effort_variant(full_id, &entry.label)
        {
            let key = (entry.provider.clone(), base_id.clone());
            if let Some(&pos) = group_idx.get(&key) {
                let target = &mut out[pos];
                if !target.efforts.contains(&eff) {
                    target.efforts.push(eff.clone());
                    target.efforts.sort_by_key(|e| effort_rank(e));
                }
                target.effort_models.insert(eff, full_id.to_string());
                target.selected_effort = default_effort(&target.efforts);
            } else {
                let mut effort_models = BTreeMap::new();
                effort_models.insert(eff.clone(), full_id.to_string());
                let pos = out.len();
                group_idx.insert(key, pos);
                out.push(CatalogEntry {
                    provider: entry.provider,
                    id: Some(base_id),
                    label: base_label,
                    kind: EntryKind::Model,
                    available: entry.available,
                    source: entry.source,
                    efforts: vec![eff.clone()],
                    effort_models,
                    selected_effort: Some(eff),
                });
            }
            continue;
        }
        out.push(entry);
    }

    out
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

/// Check whether a provider binary is both installed AND appears logged in.
fn is_provider_logged_in(name: &str, spec: &crate::config::AgentSpec, cache: &CatalogCache) -> bool {
    if !spec.is_available() {
        return false;
    }
    let home = dirs::home_dir();
    match name {
        "codex" => {
            if std::env::var("OPENAI_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                return true;
            }
            home.as_ref()
                .map(|h| h.join(".codex").join("auth.json").is_file())
                .unwrap_or(false)
        }
        "claude" => {
            if std::env::var("ANTHROPIC_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                return true;
            }
            home.as_ref()
                .map(|h| h.join(".claude.json").is_file() || h.join(".claude").join(".credentials.json").is_file())
                .unwrap_or(false)
        }
        "gemini" => {
            if std::env::var("GEMINI_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                return true;
            }
            home.as_ref()
                .map(|h| {
                    h.join(".gemini").join("oauth_creds.json").is_file()
                        || h.join(".gemini").join("google_accounts.json").is_file()
                })
                .unwrap_or(false)
        }
        "agy" => {
            if cache.provider_items.get(name).is_some_and(|v| !v.is_empty()) {
                return true;
            }
            home.as_ref()
                .map(|h| h.join(".gemini").join("antigravity-cli").join("installation_id").is_file())
                .unwrap_or(false)
        }
        "ollama" => cache.provider_items.get(name).is_some_and(|v| !v.is_empty()) || !spec.models.is_empty(),
        _ => true,
    }
}

/// Build an immediate catalog containing only installed & logged-in providers.
pub fn load_instant_catalog(config: &RegistryConfig) -> Vec<CatalogEntry> {
    let cache = load_cache();
    let mut all = Vec::new();

    for (name, spec) in &config.agents {
        if !is_provider_logged_in(name, spec, &cache) {
            continue;
        }
        let available = true;
        let mut items = Vec::new();

        for m in &spec.models {
            items.push(CatalogEntry {
                provider: name.clone(),
                id: Some(m.clone()),
                label: m.clone(),
                kind: EntryKind::Model,
                available,
                source: Some("config".into()),
                efforts: vec![],
                effort_models: BTreeMap::new(),
                selected_effort: None,
            });
        }

        if name == "codex" || spec.command == "codex" {
            let codex_items = discover_codex_cache(name, available);
            if !codex_items.is_empty() {
                items.extend(codex_items);
            }
        }

        if items.is_empty()
            && let Some(cached) = cache.provider_items.get(name)
        {
            for mut entry in cached.clone() {
                entry.available = available;
                items.push(entry);
            }
        }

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
                    efforts: vec![],
                    effort_models: BTreeMap::new(),
                    selected_effort: None,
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
                    efforts: vec![],
                    effort_models: BTreeMap::new(),
                    selected_effort: None,
                });
            }
        }

        if items.is_empty() {
            items.push(CatalogEntry {
                provider: name.clone(),
                id: None,
                label: "Default".into(),
                kind: EntryKind::Default,
                available,
                source: Some("default".into()),
                efforts: vec![],
                effort_models: BTreeMap::new(),
                selected_effort: None,
            });
        } else if !items.iter().any(|e| e.kind == EntryKind::Default)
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
                    efforts: vec![],
                    effort_models: BTreeMap::new(),
                    selected_effort: None,
                },
            );
        }

        all.extend(collapse_effort_variants(items));
    }

    all
}

/// Asynchronously query installed provider CLIs and persist results to cache.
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
                cache
                    .provider_items
                    .insert(name.clone(), collapse_effort_variants(found));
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

/// Parse `~/.codex/models_cache.json` written by Codex CLI login, including reasoning efforts.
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

        let mut efforts: Vec<String> = m
            .get("supported_reasoning_levels")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| r.get("effort").and_then(|e| e.as_str()).map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        efforts.sort_by_key(|e| effort_rank(e));
        efforts.dedup();
        let selected_effort = default_effort(&efforts);

        out.push(CatalogEntry {
            provider: provider.to_string(),
            id: Some(slug.to_string()),
            label,
            kind: EntryKind::Model,
            available,
            source: Some("codex-cache".into()),
            efforts,
            effort_models: BTreeMap::new(),
            selected_effort,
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

fn clean_terminal_lines(raw: &str) -> Vec<String> {
    let mut cleaned = Vec::new();
    for line in raw.split('\n') {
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
            efforts: vec![],
            effort_models: BTreeMap::new(),
            selected_effort: None,
        });
    }
    collapse_effort_variants(out)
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
            efforts: vec![],
            effort_models: BTreeMap::new(),
            selected_effort: None,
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
            efforts: vec![],
            effort_models: BTreeMap::new(),
            selected_effort: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_agy_effort_variants_into_single_model() {
        let raw = concat!(
            "\r⠋ Fetching available models...\rgemini-helium-high        Gemini Helium (High)\n",
            "gemini-helium-xhigh       Gemini Helium (XHigh)\n",
            "gemini-helium-medium      Gemini Helium (Medium)\n",
            "gemini-helium-low         Gemini Helium (Low)\n",
            "gemini-4-hydrogen-high    Gemini Hydrogen (High)\n",
            "gemini-4-hydrogen-low     Gemini Hydrogen (Low)\n",
        );
        let mut parsed = parse_agy_models("agy", raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].label, "Gemini Helium");
        assert_eq!(parsed[0].efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(parsed[0].selected_effort.as_deref(), Some("medium"));
        assert_eq!(parsed[0].model_arg(), Some("gemini-helium-medium"));

        parsed[0].cycle_effort(1);
        assert_eq!(parsed[0].selected_effort.as_deref(), Some("high"));
        assert_eq!(parsed[0].model_arg(), Some("gemini-helium-high"));
        assert!(parsed[0].effort_arg().is_none());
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
