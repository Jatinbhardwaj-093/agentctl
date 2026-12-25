use crate::config::config_path;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A discovered skill (`SKILL.md`) shared across every attached provider/model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub content: String,
}

/// Serializable conversation message stored in `~/.config/agentctl/sessions/`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredMessage {
    pub role: String, // "user" | "assistant" | "system"
    pub provider: String,
    pub model_label: String,
    pub content: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub duration_ms: Option<u128>,
    #[serde(default)]
    pub exit_code: Option<i32>,
}

/// A saved cross-model conversation session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub id: String,
    pub project: String,
    pub title: String,
    pub updated_at: u64,
    #[serde(default)]
    pub active_skills: Vec<String>,
    pub messages: Vec<StoredMessage>,
}

/// Base directory for agentctl state (`~/.config/agentctl/`).
pub fn data_dir() -> Result<PathBuf> {
    let cfg = config_path()?;
    Ok(cfg
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".")))
}

/// Identify current project name from the working directory basename.
pub fn current_project_name() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn new_session_id() -> String {
    format!("{}", now_unix())
}

pub fn memory_path(project: &str) -> Result<PathBuf> {
    Ok(data_dir()?.join("memory").join(format!("{project}.md")))
}

/// Load project memory from `~/.config/agentctl/memory/<project>.md`,
/// falling back to `~/.gemini/memory/<project>.md` (read-only) if present.
pub fn load_project_memory(project: &str) -> String {
    if let Ok(path) = memory_path(project)
        && let Ok(raw) = fs::read_to_string(&path)
        && !raw.trim().is_empty()
    {
        return raw;
    }

    if let Some(home) = dirs::home_dir() {
        let gemini_mem = home.join(".gemini").join("memory").join(format!("{project}.md"));
        if let Ok(raw) = fs::read_to_string(gemini_mem)
            && !raw.trim().is_empty()
        {
            return raw;
        }
    }

    String::new()
}

/// Append a note to `~/.config/agentctl/memory/<project>.md`.
pub fn append_project_memory(project: &str, note: &str) -> Result<PathBuf> {
    let path = memory_path(project)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut existing = if path.exists() {
        fs::read_to_string(&path).unwrap_or_default()
    } else {
        // Seed from existing Antigravity memory if available so user keeps continuity.
        let seed = load_project_memory(project);
        if seed.is_empty() {
            format!("# Project Memory: {project}\n\n")
        } else {
            format!("{seed}\n\n")
        }
    };
    if !existing.ends_with('\n') {
        existing.push('\n');
    }
    existing.push_str("- ");
    existing.push_str(note.trim());
    existing.push('\n');
    fs::write(&path, existing)?;
    Ok(path)
}

/// Clear `~/.config/agentctl/memory/<project>.md`.
pub fn clear_project_memory(project: &str) -> Result<PathBuf> {
    let path = memory_path(project)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, "")?;
    Ok(path)
}

fn sessions_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("sessions"))
}

pub fn save_session(session: &SavedSession) -> Result<PathBuf> {
    let dir = sessions_dir()?;
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", session.id));
    let json = serde_json::to_string_pretty(session)?;
    fs::write(&path, json)?;
    Ok(path)
}

/// List saved sessions sorted newest first.
pub fn list_sessions() -> Vec<SavedSession> {
    let Ok(dir) = sessions_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(sess) = serde_json::from_str::<SavedSession>(&raw)
        {
            out.push(sess);
        }
    }
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    out
}

/// Discover shared skills (`*/SKILL.md`) from agentctl, `~/.agents/skills`, and Antigravity dirs.
pub fn discover_skills() -> Vec<Skill> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = data_dir() {
        roots.push(dir.join("skills"));
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(".agents").join("skills"));
        roots.push(home.join(".gemini").join("antigravity-cli").join("skills"));
        roots.push(home.join(".gemini").join("skills"));
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut skills = Vec::new();

    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let skill_md = entry.path().join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            if let Some(skill) = parse_skill_file(&skill_md) {
                let key = skill.name.to_lowercase();
                if seen.insert(key) {
                    skills.push(skill);
                }
            }
        }
    }

    skills.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    skills
}

pub fn parse_skill_file(path: &Path) -> Option<Skill> {
    let raw = fs::read_to_string(path).ok()?;
    let fallback_name = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".to_string());

    let (name, description, body) = parse_frontmatter(&raw, &fallback_name);
    Some(Skill {
        name,
        description,
        path: path.to_path_buf(),
        content: body,
    })
}

fn parse_frontmatter(raw: &str, fallback_name: &str) -> (String, String, String) {
    let mut name = fallback_name.to_string();
    let mut desc = String::new();

    if let Some(rest) = raw.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---")
    {
        let fm = &rest[..end];
        let body = rest[end + 4..].trim_start_matches('\n').to_string();
        for line in fm.lines() {
            if let Some(v) = line.strip_prefix("name:") {
                let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    name = cleaned.to_string();
                }
            } else if let Some(v) = line.strip_prefix("description:") {
                desc = v.trim().trim_matches('"').trim_matches('\'').to_string();
            }
        }
        return (name, desc, body);
    }

    (name, desc, raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skill_frontmatter() {
        let raw = "---\nname: caveman\ndescription: Terse replies\n---\nSpeak terse.\n";
        let (name, desc, body) = parse_frontmatter(raw, "fallback");
        assert_eq!(name, "caveman");
        assert_eq!(desc, "Terse replies");
        assert_eq!(body.trim(), "Speak terse.");
    }
}
