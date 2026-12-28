use crate::catalog::{CatalogEntry, EntryKind, load_instant_catalog, refresh_catalog};
use crate::config::{AgentSpec, PromptMode, RegistryConfig, config_path};
use crate::memory::{self, SavedSession, Skill, StoredMessage};
use crate::runner::{RunOptions, RunResult, StreamEvent, exec_interactive, run_agent};
use crate::theme::{self, THEMES, Theme};
use crate::warm::WarmAgy;
use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, mpsc};
use tokio::task::AbortHandle;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_CONTEXT_CHARS: usize = 24_000;

struct SlashCmd {
    cmd: &'static str,
    desc: &'static str,
}

const SLASH_COMMANDS: &[SlashCmd] = &[
    SlashCmd {
        cmd: "/agent",
        desc: "Switch provider / model / agent (keeps context)",
    },
    SlashCmd {
        cmd: "/ask",
        desc: "Send one-off prompt to another provider (/ask <p> <msg>)",
    },
    SlashCmd {
        cmd: "/compare",
        desc: "Run prompt across all logged-in providers concurrently",
    },
    SlashCmd {
        cmd: "/effort",
        desc: "Switch reasoning effort (low / medium / high / xhigh)",
    },
    SlashCmd {
        cmd: "/file",
        desc: "Attach local file contents (/file <path> [prompt])",
    },
    SlashCmd {
        cmd: "/diff",
        desc: "Inspect git diff (or /diff <prompt> to review)",
    },
    SlashCmd {
        cmd: "/sh",
        desc: "Run shell command (shorthand: !<cmd>)",
    },
    SlashCmd {
        cmd: "/cd",
        desc: "Change working directory & reload project memory",
    },
    SlashCmd {
        cmd: "/handoff",
        desc: "Summarize conversation into shared project memory",
    },
    SlashCmd {
        cmd: "/pin",
        desc: "Add/list/clear persistent instructions for all models",
    },
    SlashCmd {
        cmd: "/retry",
        desc: "Re-run last prompt with current model/effort",
    },
    SlashCmd {
        cmd: "/undo",
        desc: "Remove last turn & restore prompt for editing",
    },
    SlashCmd {
        cmd: "/compact",
        desc: "Trim older turns to keep most recent 4",
    },
    SlashCmd {
        cmd: "/copy",
        desc: "Copy last assistant response to clipboard",
    },
    SlashCmd {
        cmd: "/rename",
        desc: "Rename current saved session",
    },
    SlashCmd {
        cmd: "/theme",
        desc: "Switch TUI theme (includes native terminal theme)",
    },
    SlashCmd {
        cmd: "/memory",
        desc: "View/add/clear shared project memory",
    },
    SlashCmd {
        cmd: "/skills",
        desc: "List or toggle shared skills across all models",
    },
    SlashCmd {
        cmd: "/sessions",
        desc: "List or resume saved conversations",
    },
    SlashCmd {
        cmd: "/status",
        desc: "Show active provider, model, theme & context stats",
    },
    SlashCmd {
        cmd: "/doctor",
        desc: "Check config path & detected provider binaries",
    },
    SlashCmd {
        cmd: "/context",
        desc: "Inspect conversation context usage",
    },
    SlashCmd {
        cmd: "/export",
        desc: "Export conversation to markdown file",
    },
    SlashCmd {
        cmd: "/attach",
        desc: "Attach custom CLI agent (name=cmd [args...])",
    },
    SlashCmd {
        cmd: "/detach",
        desc: "Detach an agent from config (/detach <name>)",
    },
    SlashCmd {
        cmd: "/tty",
        desc: "Drop into active provider native interactive TTY",
    },
    SlashCmd {
        cmd: "/new",
        desc: "Start fresh conversation (reset context)",
    },
    SlashCmd {
        cmd: "/clear",
        desc: "Clear screen messages",
    },
    SlashCmd {
        cmd: "/reload",
        desc: "Reload agents.toml and refresh provider models",
    },
    SlashCmd {
        cmd: "/help",
        desc: "Show shortcuts and commands",
    },
    SlashCmd {
        cmd: "/quit",
        desc: "Exit agentctl",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum MsgRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone)]
struct ChatMessage {
    role: MsgRole,
    provider: String,
    model_label: String,
    content: String,
    stderr: String,
    duration_ms: Option<u128>,
    exit_code: Option<i32>,
    streaming: bool,
}

struct RunningJob {
    msg_index: usize,
    started_at: Instant,
    abort: AbortHandle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Overlay {
    None,
    AgentPicker,
    ThemePicker,
    Attach,
    Help,
}

enum AppEvent {
    Stream(StreamEvent),
    IndexedFinished { msg_index: usize, result: RunResult },
    CatalogUpdated(Vec<CatalogEntry>),
}

enum PickerRow {
    Header { provider: String },
    Item(usize),
}

struct AppState {
    config: RegistryConfig,
    theme: &'static Theme,
    theme_before_preview: Option<&'static Theme>,
    theme_selected: usize,
    catalog: Vec<CatalogEntry>,
    catalog_refreshing: bool,
    active: CatalogEntry,
    project: String,
    session_id: String,
    session_title: Option<String>,
    skills: Vec<Skill>,
    active_skills: Vec<String>,
    pinned_rules: Vec<String>,
    extra_context: Vec<String>,
    save_next_to_memory: Option<usize>,
    messages: Vec<ChatMessage>,
    warm_agy: Arc<Mutex<Option<WarmAgy>>>,
    running: Option<RunningJob>,
    input: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    slash_selected: usize,
    overlay: Overlay,
    picker_query: String,
    picker_selected: usize,
    picker_scroll: usize,
    attach_input: String,
    attach_cursor: usize,
    scroll: usize,
    max_scroll: usize,
    auto_scroll: bool,
    toast_msg: String,
    toast_until: Option<Instant>,
    tick_count: usize,
    should_quit: bool,
}

impl AppState {
    fn new(config: RegistryConfig) -> Self {
        let active_theme = theme::resolve_or_default(config.theme.as_deref());
        let theme_selected = THEMES
            .iter()
            .position(|t| t.id == active_theme.id)
            .unwrap_or(0);
        let catalog = load_instant_catalog(&config);
        let active = catalog
            .iter()
            .find(|e| e.available)
            .cloned()
            .or_else(|| catalog.first().cloned())
            .unwrap_or(CatalogEntry {
                provider: "none".into(),
                id: None,
                label: "no agent".into(),
                kind: EntryKind::Default,
                available: false,
                source: None,
                efforts: vec![],
                effort_models: BTreeMap::new(),
                selected_effort: None,
            });

        let project = memory::current_project_name();
        let skills = memory::discover_skills();

        Self {
            config,
            theme: active_theme,
            theme_before_preview: None,
            theme_selected,
            catalog,
            catalog_refreshing: true,
            active,
            project,
            session_id: memory::new_session_id(),
            session_title: None,
            skills,
            active_skills: Vec::new(),
            pinned_rules: Vec::new(),
            extra_context: Vec::new(),
            save_next_to_memory: None,
            messages: Vec::new(),
            warm_agy: Arc::new(Mutex::new(None)),
            running: None,
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            slash_selected: 0,
            overlay: Overlay::None,
            picker_query: String::new(),
            picker_selected: 0,
            picker_scroll: 0,
            attach_input: String::new(),
            attach_cursor: 0,
            scroll: 0,
            max_scroll: 0,
            auto_scroll: true,
            toast_msg: String::new(),
            toast_until: None,
            tick_count: 0,
            should_quit: false,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast_msg = msg.into();
        self.toast_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn persist_session(&self) {
        let user_msgs: Vec<&ChatMessage> = self
            .messages
            .iter()
            .filter(|m| m.role == MsgRole::User)
            .collect();
        if user_msgs.is_empty() {
            return;
        }
        let title = self.session_title.clone().unwrap_or_else(|| {
            user_msgs[0]
                .content
                .lines()
                .next()
                .unwrap_or("conversation")
                .chars()
                .take(60)
                .collect::<String>()
        });
        let messages = self
            .messages
            .iter()
            .filter(|m| !m.streaming)
            .map(|m| StoredMessage {
                role: match m.role {
                    MsgRole::User => "user",
                    MsgRole::Assistant => "assistant",
                    MsgRole::System => "system",
                }
                .to_string(),
                provider: m.provider.clone(),
                model_label: m.model_label.clone(),
                content: m.content.clone(),
                stderr: m.stderr.clone(),
                duration_ms: m.duration_ms,
                exit_code: m.exit_code,
            })
            .collect();
        let sess = SavedSession {
            id: self.session_id.clone(),
            project: self.project.clone(),
            title,
            updated_at: memory::now_unix(),
            active_skills: self.active_skills.clone(),
            messages,
        };
        let _ = memory::save_session(&sess);
    }

    fn restore_session(&mut self, sess: SavedSession) {
        self.cancel_running();
        self.session_id = sess.id;
        self.session_title = Some(sess.title);
        self.active_skills = sess.active_skills;
        self.messages = sess
            .messages
            .into_iter()
            .map(|m| ChatMessage {
                role: match m.role.as_str() {
                    "user" => MsgRole::User,
                    "assistant" => MsgRole::Assistant,
                    _ => MsgRole::System,
                },
                provider: m.provider,
                model_label: m.model_label,
                content: m.content,
                stderr: m.stderr,
                duration_ms: m.duration_ms,
                exit_code: m.exit_code,
                streaming: false,
            })
            .collect();
        self.auto_scroll = true;
    }

    fn active_toast(&self) -> Option<&str> {
        if let Some(until) = self.toast_until
            && Instant::now() < until
        {
            return Some(&self.toast_msg);
        }
        None
    }

    fn push_system_note(&mut self, text: impl Into<String>) {
        self.messages.push(ChatMessage {
            role: MsgRole::System,
            provider: self.active.provider.clone(),
            model_label: self.active.label.clone(),
            content: text.into(),
            stderr: String::new(),
            duration_ms: None,
            exit_code: None,
            streaming: false,
        });
        self.auto_scroll = true;
    }

    fn context_turns(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.role == MsgRole::User)
            .count()
    }

    fn context_chars(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| matches!(m.role, MsgRole::User | MsgRole::Assistant))
            .map(|m| m.content.len())
            .sum()
    }

    fn available_provider_count(&self) -> usize {
        self.config
            .agents
            .values()
            .filter(|s| s.is_available())
            .count()
    }

    fn insert_str(&mut self, s: &str) {
        let clean = s.replace("\r\n", "\n").replace('\r', "\n");
        self.input.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.slash_selected = 0;
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.slash_selected = 0;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            let prev = self.input[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.input.drain(prev..self.cursor);
            self.cursor = prev;
            self.slash_selected = 0;
        }
    }

    fn delete_char(&mut self) {
        if self.cursor < self.input.len()
            && let Some((_, ch)) = self.input[self.cursor..].char_indices().next()
        {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
            self.slash_selected = 0;
        }
    }

    fn move_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = self.input[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
        }
    }

    fn move_right(&mut self) {
        if self.cursor < self.input.len()
            && let Some((_, ch)) = self.input[self.cursor..].char_indices().next()
        {
            self.cursor += ch.len_utf8();
        }
    }

    fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed = before.trim_end();
        let new_pos = trimmed
            .rfind(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(0);
        self.input.drain(new_pos..self.cursor);
        self.cursor = new_pos;
        self.slash_selected = 0;
    }

    fn slash_matches(&self) -> Vec<&'static SlashCmd> {
        let normalized = if let Some(rest) = self.input.strip_prefix('\\') {
            format!("/{rest}")
        } else {
            self.input.clone()
        };
        if !normalized.starts_with('/') || normalized.contains(char::is_whitespace) {
            return Vec::new();
        }
        let q = normalized.to_lowercase();
        SLASH_COMMANDS
            .iter()
            .filter(|s| s.cmd.starts_with(&q))
            .collect()
    }

    fn open_agent_picker(&mut self, prefill: &str) {
        self.picker_query = prefill.to_string();
        self.overlay = Overlay::AgentPicker;
        self.picker_scroll = 0;
        let filtered = self.filtered_catalog_indices();
        self.picker_selected = filtered
            .iter()
            .position(|&idx| self.catalog[idx] == self.active)
            .unwrap_or(0);
    }

    fn open_theme_picker(&mut self) {
        self.theme_before_preview = Some(self.theme);
        self.theme_selected = THEMES
            .iter()
            .position(|t| t.id == self.theme.id)
            .unwrap_or(0);
        self.overlay = Overlay::ThemePicker;
    }

    fn apply_theme(&mut self, chosen: &'static Theme, persist: bool) {
        self.theme = chosen;
        self.theme_before_preview = None;
        if persist {
            self.config.theme = Some(chosen.id.to_string());
            let _ = self.config.save();
        }
        self.set_toast(format!("Theme: {}", chosen.name));
    }

    fn filtered_catalog_indices(&self) -> Vec<usize> {
        self.catalog
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.matches(&self.picker_query))
            .map(|(i, _)| i)
            .collect()
    }

    fn build_picker_rows(&self) -> Vec<PickerRow> {
        let indices = self.filtered_catalog_indices();
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for idx in indices {
            let entry = &self.catalog[idx];
            if let Some(last) = groups.last_mut()
                && last.0 == entry.provider
            {
                last.1.push(idx);
            } else {
                groups.push((entry.provider.clone(), vec![idx]));
            }
        }

        let mut rows = Vec::new();
        for (provider, items) in groups {
            rows.push(PickerRow::Header { provider });
            for idx in items {
                rows.push(PickerRow::Item(idx));
            }
        }
        rows
    }

    fn reset_warm_agy(&self) {
        if let Ok(mut guard) = self.warm_agy.try_lock() {
            *guard = None;
        }
    }

    fn prewarm_if_agy(&self) {
        if self.active.provider != "agy" && self.config.agents.get("agy").is_none() {
            return;
        }
        let Some(spec) = self.config.agents.get(&self.active.provider).cloned() else {
            return;
        };
        if spec.command != "agy" || !spec.is_available() {
            return;
        }
        let provider = self.active.provider.clone();
        let model = self.active.model_arg().map(|s| s.to_string());
        let agent_id = self.active.agent_arg().map(|s| s.to_string());
        let slot = Arc::clone(&self.warm_agy);
        tokio::spawn(async move {
            let mut guard = slot.lock().await;
            let already_warm = guard
                .as_mut()
                .is_some_and(|w| w.matches(&provider, model.as_deref(), agent_id.as_deref()) && !w.is_dead());
            if !already_warm
                && let Ok(fresh) = WarmAgy::spawn(&provider, &spec, model.as_deref(), agent_id.as_deref())
            {
                *guard = Some(fresh);
            }
        });
    }

    fn switch_to(&mut self, entry: CatalogEntry) {
        let changed = self.active != entry;
        let label = entry.display_title();
        let turns = self.context_turns();
        self.active = entry;
        if changed {
            self.reset_warm_agy();
            self.prewarm_if_agy();
        }
        if changed && turns > 0 {
            self.push_system_note(format!("Switched to {label} · keeping {turns} turn(s) of context"));
        }
        self.set_toast(format!("Active: {label}"));
    }

    fn cancel_running(&mut self) -> bool {
        if let Some(job) = self.running.take() {
            job.abort.abort();
            // Reset warm process after abort so next turn never reads stale bytes.
            self.reset_warm_agy();
            let elapsed = job.started_at.elapsed().as_millis();
            if let Some(msg) = self.messages.get_mut(job.msg_index) {
                msg.streaming = false;
                msg.duration_ms = Some(elapsed);
                msg.exit_code = Some(130);
                if msg.content.is_empty() && msg.stderr.is_empty() {
                    msg.stderr.push_str("[cancelled]");
                }
            }
            self.set_toast("Cancelled");
            return true;
        }
        false
    }

    fn apply_catalog(&mut self, new_catalog: Vec<CatalogEntry>) {
        self.catalog_refreshing = false;
        let prev_effort = self.active.selected_effort.clone();
        self.catalog = new_catalog;

        if let Some(updated) = self.catalog.iter_mut().find(|e| {
            e.provider == self.active.provider
                && e.id == self.active.id
                && e.kind == self.active.kind
        }) {
            if let Some(eff) = prev_effort.as_deref() {
                updated.set_effort(eff);
            }
            self.active = updated.clone();
        } else if !self.active.available
            && let Some(first_ready) = self.catalog.iter().find(|e| e.available)
        {
            self.active = first_ready.clone();
        }

        let count = self.filtered_catalog_indices().len();
        if self.picker_selected >= count {
            self.picker_selected = count.saturating_sub(1);
        }
    }
}

/// Build a prompt that carries concrete conversation context across provider/model switches.
fn build_contextual_prompt(
    history: &[ChatMessage],
    current_prompt: &str,
    max_chars: usize,
) -> String {
    let turns: Vec<&ChatMessage> = history
        .iter()
        .filter(|m| {
            matches!(m.role, MsgRole::User | MsgRole::Assistant)
                && !m.streaming
                && !m.content.trim().is_empty()
        })
        .collect();

    if turns.is_empty() {
        return current_prompt.to_string();
    }

    let mut blocks: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;

    for msg in turns.iter().rev() {
        let header = match msg.role {
            MsgRole::User => "[User]".to_string(),
            MsgRole::Assistant => format!("[Assistant ({} · {})]", msg.provider, msg.model_label),
            MsgRole::System => continue,
        };
        let block = format!("{header}\n{}", msg.content.trim());
        let block_len = block.len() + 2;
        if used + block_len > max_chars && !blocks.is_empty() {
            truncated = true;
            break;
        }
        used += block_len;
        blocks.push(block);
    }

    blocks.reverse();
    let mut out = String::new();
    out.push_str("<conversation_context>\n");
    out.push_str("You are continuing an ongoing multi-agent conversation. Use this history for full context and answer ONLY the latest user message directly.\n\n");
    if truncated {
        out.push_str("[...earlier turns omitted for length...]\n\n");
    }
    out.push_str(&blocks.join("\n\n"));
    out.push_str("\n</conversation_context>\n\n<latest_user_message>\n");
    out.push_str(current_prompt);
    out.push_str("\n</latest_user_message>");
    out
}

fn export_conversation_markdown(messages: &[ChatMessage], arg: &str) -> Result<PathBuf> {
    let path = if arg.trim().is_empty() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        PathBuf::from(format!("agentctl-chat-{ts}.md"))
    } else {
        PathBuf::from(arg.trim())
    };

    let mut md = String::from("# agentctl Conversation\n\n");
    for msg in messages {
        match msg.role {
            MsgRole::User => {
                md.push_str("## You\n\n");
                md.push_str(&msg.content);
                md.push_str("\n\n");
            }
            MsgRole::Assistant => {
                md.push_str(&format!("## {} · {}\n\n", msg.provider, msg.model_label));
                md.push_str(&msg.content);
                md.push_str("\n\n");
                if !msg.stderr.is_empty() {
                    md.push_str("```stderr\n");
                    md.push_str(&msg.stderr);
                    md.push_str("\n```\n\n");
                }
            }
            MsgRole::System => {
                md.push_str(&format!("*{}*\n\n", msg.content));
            }
        }
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, md)?;
    Ok(path)
}

fn spawn_catalog_refresh(config: RegistryConfig, tx: mpsc::UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let fresh = refresh_catalog(&config).await;
        let _ = tx.send(AppEvent::CatalogUpdated(fresh));
    });
}

fn enter_terminal() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Do NOT enable mouse capture so native terminal click-and-drag text selection works.
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn leave_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableBracketedPaste
    )?;
    terminal.show_cursor()?;
    Ok(())
}

pub async fn run_tui(config: RegistryConfig) -> Result<()> {
    let mut terminal = enter_terminal()?;
    let res = tui_loop(&mut terminal, AppState::new(config)).await;
    let _ = leave_terminal(&mut terminal);
    res
}

async fn tui_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut app: AppState,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(80));

    spawn_catalog_refresh(app.config.clone(), tx.clone());
    app.prewarm_if_agy();

    loop {
        if app.should_quit {
            app.cancel_running();
            break;
        }
        terminal.draw(|f| draw_ui(f, &mut app))?;

        tokio::select! {
            _ = tick.tick() => {
                if app.running.is_some() || app.catalog_refreshing {
                    app.tick_count = app.tick_count.wrapping_add(1);
                }
            }
            Some(ev) = rx.recv() => {
                match ev {
                    AppEvent::Stream(sev) => handle_stream_event(&mut app, sev),
                    AppEvent::IndexedFinished { msg_index, result } => {
                        if let Some(msg) = app.messages.get_mut(msg_index) {
                            msg.streaming = false;
                            msg.duration_ms = Some(result.duration_ms);
                            msg.exit_code = Some(if result.timed_out { 124 } else { result.exit_code });
                            msg.content = result.stdout.trim_end_matches('\n').to_string();
                            msg.stderr = result.stderr.trim_end_matches('\n').to_string();
                        }
                        app.persist_session();
                    }
                    AppEvent::CatalogUpdated(items) => app.apply_catalog(items),
                }
            }
            Some(Ok(ev)) = events.next() => {
                match ev {
                    Event::Paste(text) => {
                        match app.overlay {
                            Overlay::Attach => {
                                let single = text.replace(['\r', '\n'], " ");
                                app.attach_input.insert_str(app.attach_cursor, &single);
                                app.attach_cursor += single.len();
                            }
                            Overlay::AgentPicker => {
                                let single = text.replace(['\r', '\n'], " ");
                                app.picker_query.push_str(&single);
                                app.picker_selected = 0;
                                app.picker_scroll = 0;
                            }
                            Overlay::None => app.insert_str(&text),
                            Overlay::Help | Overlay::ThemePicker => {}
                        }
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && matches!(
                                key.code,
                                KeyCode::Char('c')
                                    | KeyCode::Char('q')
                                    | KeyCode::Char('d')
                                    | KeyCode::Char('z')
                            )
                        {
                            app.cancel_running();
                            break;
                        }
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('o')
                            && app.overlay == Overlay::None
                        {
                            if open_native_tty(terminal, &mut app)? {
                                events = EventStream::new();
                            }
                            continue;
                        }
                        match app.overlay {
                            Overlay::AgentPicker => handle_picker_key(&mut app, key.code, key.modifiers, &tx),
                            Overlay::ThemePicker => handle_theme_key(&mut app, key.code, key.modifiers),
                            Overlay::Attach => handle_attach_key(&mut app, key.code, &tx),
                            Overlay::Help => {
                                if matches!(key.code, KeyCode::Esc | KeyCode::F(1) | KeyCode::Enter | KeyCode::Char('q')) {
                                    app.overlay = Overlay::None;
                                }
                            }
                            Overlay::None => {
                                if handle_key(terminal, &mut app, key.code, key.modifiers, &tx)? {
                                    events = EventStream::new();
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn open_native_tty(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
) -> Result<bool> {
    let provider = app.active.provider.clone();
    let Some(spec) = app.config.agents.get(&provider).cloned() else {
        app.set_toast(format!("Provider '{provider}' not found"));
        return Ok(false);
    };
    if !spec.is_available() {
        app.set_toast(format!("'{provider}' binary not found on PATH"));
        return Ok(false);
    }
    let _ = leave_terminal(terminal);
    let res = exec_interactive(&provider, &spec, None, &[]);
    *terminal = enter_terminal()?;
    match res {
        Ok(code) => app.set_toast(format!("Returned from '{provider}' (exit {code})")),
        Err(err) => app.set_toast(format!("exec error: {err:#}")),
    }
    Ok(true)
}

fn handle_stream_event(app: &mut AppState, ev: StreamEvent) {
    let Some(msg_idx) = app.running.as_ref().map(|j| j.msg_index) else {
        return;
    };
    match ev {
        StreamEvent::StdoutLine { line, .. } => {
            if let Some(msg) = app.messages.get_mut(msg_idx) {
                if !msg.content.is_empty() {
                    msg.content.push('\n');
                }
                msg.content.push_str(&line);
            }
        }
        StreamEvent::StdoutDelta { delta, .. } => {
            if let Some(msg) = app.messages.get_mut(msg_idx) {
                msg.content.push_str(&delta);
            }
        }
        StreamEvent::StderrLine { line, .. } => {
            if let Some(msg) = app.messages.get_mut(msg_idx) {
                if !msg.stderr.is_empty() {
                    msg.stderr.push('\n');
                }
                msg.stderr.push_str(&line);
            }
        }
        StreamEvent::Finished(res) => {
            app.running = None;
            if let Some(msg) = app.messages.get_mut(msg_idx) {
                while msg.content.ends_with('\n') {
                    msg.content.pop();
                }
                msg.streaming = false;
                msg.duration_ms = Some(res.duration_ms);
                msg.exit_code = Some(if res.timed_out { 124 } else { res.exit_code });
                if res.timed_out {
                    if !msg.stderr.is_empty() {
                        msg.stderr.push('\n');
                    }
                    msg.stderr
                        .push_str(&format!("[timeout after {}]", fmt_duration(res.duration_ms)));
                }
            }
            if app.save_next_to_memory == Some(msg_idx) {
                app.save_next_to_memory = None;
                if let Some(msg) = app.messages.get(msg_idx)
                    && !msg.content.trim().is_empty()
                {
                    let summary = format!("Handoff summary:\n{}", msg.content.trim());
                    match memory::append_project_memory(&app.project, &summary) {
                        Ok(p) => app.set_toast(format!("Handoff saved -> {}", p.display())),
                        Err(e) => app.set_toast(format!("Handoff save failed: {e}")),
                    }
                }
            }
            app.persist_session();
        }
    }
}

fn fmt_duration(ms: u128) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

fn copy_to_clipboard(text: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("pbcopy");
    #[cfg(not(target_os = "macos"))]
    let mut cmd = Command::new("wl-copy");

    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
    if !status.success() {
        anyhow::bail!("clipboard command exited with {status}");
    }
    Ok(())
}

fn compose_full_prompt(app: &AppState, prompt: &str) -> String {
    let mut contextual_prompt = build_contextual_prompt(&app.messages, prompt, MAX_CONTEXT_CHARS);
    let proj_mem = memory::load_project_memory(&app.project);
    let active_skill_blocks: Vec<String> = app
        .skills
        .iter()
        .filter(|s| app.active_skills.iter().any(|n| n.eq_ignore_ascii_case(&s.name)))
        .map(|s| format!("### Skill: {}\n{}", s.name, s.content.trim()))
        .collect();

    if !app.pinned_rules.is_empty()
        || !proj_mem.trim().is_empty()
        || !active_skill_blocks.is_empty()
        || !app.extra_context.is_empty()
    {
        let mut prefix = String::new();
        if !app.pinned_rules.is_empty() {
            prefix.push_str("<pinned_instructions>\n");
            for rule in &app.pinned_rules {
                prefix.push_str("- ");
                prefix.push_str(rule);
                prefix.push('\n');
            }
            prefix.push_str("</pinned_instructions>\n\n");
        }
        if !proj_mem.trim().is_empty() {
            let mem_slice: String = proj_mem.chars().take(4000).collect();
            prefix.push_str("<project_memory>\n");
            prefix.push_str(mem_slice.trim());
            prefix.push_str("\n</project_memory>\n\n");
        }
        if !active_skill_blocks.is_empty() {
            prefix.push_str("<active_skills>\n");
            prefix.push_str(&active_skill_blocks.join("\n\n"));
            prefix.push_str("\n</active_skills>\n\n");
        }
        if !app.extra_context.is_empty() {
            prefix.push_str("<attached_context>\n");
            prefix.push_str(&app.extra_context.join("\n\n"));
            prefix.push_str("\n</attached_context>\n\n");
        }
        contextual_prompt = format!("{prefix}{contextual_prompt}");
    }
    contextual_prompt
}

fn send_message_with_target(
    app: &mut AppState,
    target: &CatalogEntry,
    prompt: String,
    tx: &mpsc::UnboundedSender<AppEvent>,
) {
    let provider = target.provider.clone();
    let Some(spec) = app.config.agents.get(&provider).cloned() else {
        app.set_toast(format!("Provider '{provider}' not configured. Use /agent"));
        return;
    };
    if !spec.is_available() {
        app.set_toast(format!(
            "`{}` not found on PATH. Use /agent to switch.",
            spec.command
        ));
        return;
    }

    app.cancel_running();

    let contextual_prompt = compose_full_prompt(app, &prompt);
    let model = target.model_arg().map(|s| s.to_string());
    let agent_id = target.agent_arg().map(|s| s.to_string());
    let effort = target.effort_arg().map(|s| s.to_string());
    let model_label = target.display_model_name();

    app.messages.push(ChatMessage {
        role: MsgRole::User,
        provider: provider.clone(),
        model_label: model_label.clone(),
        content: prompt.clone(),
        stderr: String::new(),
        duration_ms: None,
        exit_code: None,
        streaming: false,
    });

    let msg_index = app.messages.len();
    app.messages.push(ChatMessage {
        role: MsgRole::Assistant,
        provider: provider.clone(),
        model_label,
        content: String::new(),
        stderr: String::new(),
        duration_ms: None,
        exit_code: None,
        streaming: true,
    });
    app.auto_scroll = true;

    let (stx, mut srx) = mpsc::unbounded_channel::<StreamEvent>();
    let app_tx = tx.clone();
    tokio::spawn(async move {
        while let Some(ev) = srx.recv().await {
            if app_tx.send(AppEvent::Stream(ev)).is_err() {
                break;
            }
        }
    });

    let timeout = Duration::from_secs(app.config.timeout_secs);
    let cmd_name = spec.command.clone();
    let warm_slot = Arc::clone(&app.warm_agy);
    let handle = tokio::spawn(async move {
        // Fast path: reuse persistent warm `agy` stream-json daemon (eliminates ~8-10s cold start).
        if spec.command == "agy" {
            let mut guard = warm_slot.lock().await;
            let matches_alive = guard.as_mut().is_some_and(|w| {
                w.matches(&provider, model.as_deref(), agent_id.as_deref()) && !w.is_dead()
            });
            if !matches_alive {
                *guard = WarmAgy::spawn(&provider, &spec, model.as_deref(), agent_id.as_deref()).ok();
            }
            if let Some(worker) = guard.as_mut() {
                let to_send = if worker.turns_sent == 0 {
                    contextual_prompt.as_str()
                } else {
                    prompt.as_str()
                };
                match worker.send_turn(to_send, timeout, stx.clone()).await {
                    Ok(_) => return,
                    Err(_) => {
                        *guard = None;
                    }
                }
            }
        }

        let opts = RunOptions {
            timeout,
            model,
            agent_id,
            effort,
            ..Default::default()
        };
        if let Err(err) =
            run_agent(&provider, &spec, &contextual_prompt, &opts, Some(stx.clone())).await
        {
            let _ = stx.send(StreamEvent::StderrLine {
                agent: provider.clone(),
                line: format!("error: {err:#}"),
            });
            let _ = stx.send(StreamEvent::Finished(RunResult {
                agent: provider,
                command: cmd_name,
                exit_code: 1,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                timed_out: false,
            }));
        }
    });

    app.running = Some(RunningJob {
        msg_index,
        started_at: Instant::now(),
        abort: handle.abort_handle(),
    });
}

fn send_message(app: &mut AppState, prompt: String, tx: &mpsc::UnboundedSender<AppEvent>) {
    let active = app.active.clone();
    send_message_with_target(app, &active, prompt, tx);
}

fn send_compare(app: &mut AppState, prompt: String, tx: &mpsc::UnboundedSender<AppEvent>) {
    // Pick one entry per distinct logged-in provider (preferring active selection for its provider).
    let mut providers: Vec<CatalogEntry> = Vec::new();
    for entry in &app.catalog {
        if !entry.available {
            continue;
        }
        if providers.iter().any(|p| p.provider == entry.provider) {
            continue;
        }
        if entry.provider == app.active.provider {
            providers.push(app.active.clone());
        } else {
            providers.push(entry.clone());
        }
    }
    if providers.is_empty() {
        app.set_toast("No logged-in providers available");
        return;
    }

    app.cancel_running();
    let full_prompt = compose_full_prompt(app, &prompt);
    let timeout = Duration::from_secs(app.config.timeout_secs);
    app.auto_scroll = true;
    app.set_toast(format!("Comparing across {} provider(s)...", providers.len()));

    for target in providers {
        let Some(spec) = app.config.agents.get(&target.provider).cloned() else {
            continue;
        };
        let label = target.display_model_name();
        app.messages.push(ChatMessage {
            role: MsgRole::User,
            provider: target.provider.clone(),
            model_label: label.clone(),
            content: prompt.clone(),
            stderr: String::new(),
            duration_ms: None,
            exit_code: None,
            streaming: false,
        });
        let msg_index = app.messages.len();
        app.messages.push(ChatMessage {
            role: MsgRole::Assistant,
            provider: target.provider.clone(),
            model_label: label,
            content: String::new(),
            stderr: String::new(),
            duration_ms: None,
            exit_code: None,
            streaming: true,
        });

        let app_tx = tx.clone();
        let provider = target.provider.clone();
        let model = target.model_arg().map(|s| s.to_string());
        let agent_id = target.agent_arg().map(|s| s.to_string());
        let effort = target.effort_arg().map(|s| s.to_string());
        let p_copy = full_prompt.clone();
        let cmd_name = spec.command.clone();
        tokio::spawn(async move {
            let opts = RunOptions {
                timeout,
                model,
                agent_id,
                effort,
                ..Default::default()
            };
            let result = match run_agent(&provider, &spec, &p_copy, &opts, None).await {
                Ok(r) => r,
                Err(err) => RunResult {
                    agent: provider,
                    command: cmd_name,
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err:#}"),
                    duration_ms: 0,
                    timed_out: false,
                },
            };
            let _ = app_tx.send(AppEvent::IndexedFinished { msg_index, result });
        });
    }
}

fn run_shell_command(app: &mut AppState, cmd_str: &str) {
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd_str)
        .output();
    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut combined = String::new();
            if !stdout.is_empty() {
                combined.push_str(&stdout);
            }
            if !stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let code = out.status.code().unwrap_or(1);
            let trimmed: String = combined.trim().chars().take(4000).collect();
            let display = if trimmed.is_empty() {
                format!("$ {cmd_str}\n(exit {code}, no output)")
            } else {
                format!("$ {cmd_str}\n(exit {code})\n{trimmed}")
            };
            app.push_system_note(display.clone());
            app.extra_context.push(format!("<shell_output cmd=\"{cmd_str}\">\n{trimmed}\n</shell_output>"));
            if app.extra_context.len() > 6 {
                app.extra_context.remove(0);
            }
        }
        Err(e) => app.set_toast(format!("Shell error: {e}")),
    }
}

/// Returns `Ok(true)` if the terminal event stream must be recreated (after `/tty`).
fn handle_submit(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    tx: &mpsc::UnboundedSender<AppEvent>,
) -> Result<bool> {
    let raw = std::mem::take(&mut app.input);
    app.cursor = 0;
    app.history_idx = None;
    app.slash_selected = 0;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }

    // Shorthand `!<cmd>` runs a shell command immediately.
    if let Some(sh_cmd) = trimmed.strip_prefix('!')
        && !sh_cmd.trim().is_empty()
    {
        run_shell_command(app, sh_cmd.trim());
        return Ok(false);
    }

    let normalized = if let Some(rest) = trimmed.strip_prefix('\\') {
        format!("/{rest}")
    } else {
        trimmed.to_string()
    };

    if normalized.starts_with('/') {
        let mut parts = normalized.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_lowercase();
        let arg = parts.next().unwrap_or("").trim();

        match cmd.as_str() {
            "/agent" | "/agents" | "/model" | "/models" => {
                if !arg.is_empty() {
                    let prev_q = std::mem::replace(&mut app.picker_query, arg.to_string());
                    let matches = app.filtered_catalog_indices();
                    app.picker_query = prev_q;
                    if matches.len() == 1 {
                        let entry = app.catalog[matches[0]].clone();
                        app.switch_to(entry);
                        return Ok(false);
                    }
                }
                app.open_agent_picker(arg);
                return Ok(false);
            }
            "/ask" | "/delegate" => {
                let mut sp = arg.splitn(2, char::is_whitespace);
                let target_q = sp.next().unwrap_or("").trim();
                let body = sp.next().unwrap_or("").trim();
                if target_q.is_empty() || body.is_empty() {
                    app.set_toast("Usage: /ask <provider-or-model> <prompt>");
                    return Ok(false);
                }
                let q = target_q.to_lowercase();
                let matched = app
                    .catalog
                    .iter()
                    .find(|e| e.available && e.provider.to_lowercase() == q)
                    .or_else(|| app.catalog.iter().find(|e| e.available && e.matches(&q)))
                    .cloned();
                if let Some(entry) = matched {
                    send_message_with_target(app, &entry, body.to_string(), tx);
                } else {
                    app.set_toast(format!("No ready provider/model matching '{target_q}'"));
                }
                return Ok(false);
            }
            "/compare" | "/fanout" | "/all" => {
                if arg.is_empty() {
                    app.set_toast("Usage: /compare <prompt>");
                    return Ok(false);
                }
                send_compare(app, arg.to_string(), tx);
                return Ok(false);
            }
            "/file" | "/read" | "/add" => {
                let mut sp = arg.splitn(2, char::is_whitespace);
                let raw_path = sp.next().unwrap_or("").trim();
                let prompt_after = sp.next().unwrap_or("").trim();
                if raw_path.is_empty() {
                    app.set_toast("Usage: /file <path> [prompt]");
                    return Ok(false);
                }
                let path = expand_tilde(raw_path);
                match fs::read_to_string(&path) {
                    Ok(content) => {
                        let clipped: String = content.chars().take(16_000).collect();
                        let truncated = content.chars().count() > 16_000;
                        app.extra_context.push(format!(
                            "<file path=\"{}\">\n{clipped}\n</file>",
                            path.display()
                        ));
                        if app.extra_context.len() > 6 {
                            app.extra_context.remove(0);
                        }
                        if !prompt_after.is_empty() {
                            send_message(app, prompt_after.to_string(), tx);
                        } else {
                            app.push_system_note(format!(
                                "Attached file: {} ({} chars{})",
                                path.display(),
                                clipped.chars().count(),
                                if truncated { ", truncated" } else { "" }
                            ));
                        }
                    }
                    Err(e) => app.set_toast(format!("Read failed: {e}")),
                }
                return Ok(false);
            }
            "/diff" => {
                let out = std::process::Command::new("git")
                    .args(["diff", "--stat"])
                    .output()
                    .and_then(|_| std::process::Command::new("git").arg("diff").output());
                match out {
                    Ok(o) => {
                        let diff_text = String::from_utf8_lossy(&o.stdout);
                        if diff_text.trim().is_empty() {
                            app.set_toast("Working tree clean (no git diff)");
                        } else {
                            let clipped: String = diff_text.chars().take(16_000).collect();
                            app.extra_context
                                .push(format!("<git_diff>\n{clipped}\n</git_diff>"));
                            if app.extra_context.len() > 6 {
                                app.extra_context.remove(0);
                            }
                            if !arg.is_empty() {
                                send_message(app, arg.to_string(), tx);
                            } else {
                                let preview: String = clipped.lines().take(24).collect::<Vec<_>>().join("\n");
                                app.push_system_note(format!(
                                    "Attached git diff ({} chars):\n{preview}",
                                    clipped.chars().count()
                                ));
                            }
                        }
                    }
                    Err(e) => app.set_toast(format!("git diff failed: {e}")),
                }
                return Ok(false);
            }
            "/sh" | "/shell" | "/run" => {
                if arg.is_empty() {
                    app.set_toast("Usage: /sh <command> (or !<command>)");
                    return Ok(false);
                }
                run_shell_command(app, arg);
                return Ok(false);
            }
            "/cd" => {
                if arg.is_empty() {
                    let cwd = std::env::current_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    app.push_system_note(format!("cwd: {cwd} (project: {})", app.project));
                    return Ok(false);
                }
                let target = expand_tilde(arg);
                match std::env::set_current_dir(&target) {
                    Ok(()) => {
                        app.project = memory::current_project_name();
                        app.reset_warm_agy();
                        app.prewarm_if_agy();
                        let cwd = std::env::current_dir()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| target.display().to_string());
                        app.set_toast(format!("cd -> {cwd}"));
                        app.push_system_note(format!("cwd: {cwd} (project memory: {})", app.project));
                    }
                    Err(e) => app.set_toast(format!("cd failed: {e}")),
                }
                return Ok(false);
            }
            "/handoff" | "/summary" => {
                if app.context_turns() == 0 {
                    app.set_toast("No conversation to summarize yet");
                    return Ok(false);
                }
                send_message(
                    app,
                    "Write a concise bullet handoff summary of this conversation: key decisions, facts, code changes, and open next steps.".into(),
                    tx,
                );
                if let Some(job) = &app.running {
                    app.save_next_to_memory = Some(job.msg_index);
                }
                return Ok(false);
            }
            "/pin" | "/system" => {
                if arg.is_empty() {
                    if app.pinned_rules.is_empty() {
                        app.push_system_note("No pinned instructions. Use `/pin <rule>` or `/pin clear`.");
                    } else {
                        let mut lines = vec!["Pinned instructions (shared across all models):".to_string()];
                        for (i, r) in app.pinned_rules.iter().enumerate() {
                            lines.push(format!("  {}. {r}", i + 1));
                        }
                        app.push_system_note(lines.join("\n"));
                    }
                } else if arg.eq_ignore_ascii_case("clear") {
                    app.pinned_rules.clear();
                    app.set_toast("Cleared pinned instructions");
                } else {
                    app.pinned_rules.push(arg.to_string());
                    app.set_toast("Pinned instruction for all models");
                }
                return Ok(false);
            }
            "/retry" | "/redo" => {
                let last_user = app
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == MsgRole::User)
                    .map(|m| m.content.clone());
                if let Some(prompt) = last_user {
                    send_message(app, prompt, tx);
                } else {
                    app.set_toast("No previous prompt to retry");
                }
                return Ok(false);
            }
            "/undo" | "/pop" => {
                app.cancel_running();
                if let Some(last_u) = app.messages.iter().rposition(|m| m.role == MsgRole::User) {
                    let restored = app.messages[last_u].content.clone();
                    app.messages.truncate(last_u);
                    app.input = restored;
                    app.cursor = app.input.len();
                    app.reset_warm_agy();
                    app.set_toast("Undid last turn (prompt restored)");
                } else {
                    app.set_toast("Nothing to undo");
                }
                return Ok(false);
            }
            "/compact" => {
                let mut user_positions: Vec<usize> = app
                    .messages
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| m.role == MsgRole::User)
                    .map(|(i, _)| i)
                    .collect();
                if user_positions.len() <= 4 {
                    app.set_toast("Context already compact (<= 4 turns)");
                } else {
                    let keep_from = user_positions.remove(user_positions.len() - 4);
                    let dropped = app.messages[..keep_from]
                        .iter()
                        .filter(|m| m.role == MsgRole::User)
                        .count();
                    app.messages.drain(..keep_from);
                    app.extra_context.clear();
                    app.reset_warm_agy();
                    app.set_toast(format!("Compacted: dropped {dropped} older turn(s)"));
                }
                return Ok(false);
            }
            "/copy" => {
                let last_ans = app
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == MsgRole::Assistant && !m.content.trim().is_empty())
                    .map(|m| m.content.clone());
                if let Some(text) = last_ans {
                    match copy_to_clipboard(&text) {
                        Ok(()) => app.set_toast(format!("Copied {} chars to clipboard", text.chars().count())),
                        Err(e) => app.set_toast(format!("Copy failed: {e}")),
                    }
                } else {
                    app.set_toast("No assistant response to copy");
                }
                return Ok(false);
            }
            "/rename" => {
                if arg.is_empty() {
                    app.set_toast("Usage: /rename <title>");
                } else {
                    app.session_title = Some(arg.to_string());
                    app.persist_session();
                    app.set_toast(format!("Session renamed: {arg}"));
                }
                return Ok(false);
            }
            "/effort" => {
                if app.active.efforts.len() <= 1 {
                    app.set_toast(format!(
                        "'{}' has no selectable effort levels",
                        app.active.label
                    ));
                    return Ok(false);
                }
                if arg.is_empty() {
                    if let Some(new_eff) = app.active.cycle_effort(1).map(|s| s.to_string()) {
                        if let Some(cat) = app.catalog.iter_mut().find(|e| {
                            e.provider == app.active.provider && e.id == app.active.id
                        }) {
                            cat.set_effort(&new_eff);
                        }
                        app.set_toast(format!("Effort: {} -> {new_eff}", app.active.label));
                    }
                } else if app.active.set_effort(arg) {
                    let new_eff = app.active.selected_effort.clone().unwrap_or_default();
                    if let Some(cat) = app.catalog.iter_mut().find(|e| {
                        e.provider == app.active.provider && e.id == app.active.id
                    }) {
                        cat.set_effort(&new_eff);
                    }
                    app.set_toast(format!("Effort: {} -> {new_eff}", app.active.label));
                } else {
                    app.set_toast(format!(
                        "Available efforts for {}: {}",
                        app.active.label,
                        app.active.efforts.join(", ")
                    ));
                }
                return Ok(false);
            }
            "/theme" | "/themes" => {
                if !arg.is_empty() {
                    if let Some(found) = theme::by_id(arg) {
                        app.apply_theme(found, true);
                        return Ok(false);
                    }
                    app.set_toast(format!("Unknown theme: {arg}"));
                }
                app.open_theme_picker();
                return Ok(false);
            }
            "/memory" | "/mem" => {
                if let Some(note) = arg.strip_prefix("add ").map(str::trim) {
                    if !note.is_empty() {
                        match memory::append_project_memory(&app.project, note) {
                            Ok(p) => app.push_system_note(format!("Saved to {}:\n- {note}", p.display())),
                            Err(e) => app.set_toast(format!("Memory save failed: {e}")),
                        }
                    }
                } else if arg.eq_ignore_ascii_case("clear") {
                    match memory::clear_project_memory(&app.project) {
                        Ok(p) => app.push_system_note(format!("Cleared {}", p.display())),
                        Err(e) => app.set_toast(format!("Memory clear failed: {e}")),
                    }
                } else {
                    let mem = memory::load_project_memory(&app.project);
                    let p = memory::memory_path(&app.project)
                        .map(|x| x.display().to_string())
                        .unwrap_or_default();
                    if mem.trim().is_empty() {
                        app.push_system_note(format!(
                            "No memory yet for '{}' ({p}). Use `/memory add <note>`.",
                            app.project
                        ));
                    } else {
                        app.push_system_note(format!("Memory [{}] ({p}):\n{}", app.project, mem.trim()));
                    }
                }
                return Ok(false);
            }
            "/skills" | "/skill" => {
                app.skills = memory::discover_skills();
                if arg.is_empty() {
                    if app.skills.is_empty() {
                        app.push_system_note("No skills found in ~/.config/agentctl/skills, ~/.agents/skills, or ~/.gemini/antigravity-cli/skills.");
                    } else {
                        let mut lines = vec!["Shared skills (use `/skills <name>` to toggle):".to_string()];
                        for s in &app.skills {
                            let mark = if app.active_skills.iter().any(|n| n.eq_ignore_ascii_case(&s.name)) {
                                "[ON ]"
                            } else {
                                "[   ]"
                            };
                            let desc = if s.description.is_empty() {
                                String::new()
                            } else {
                                format!(" - {}", s.description.chars().take(72).collect::<String>())
                            };
                            lines.push(format!("  {mark} {}{desc}", s.name));
                        }
                        app.push_system_note(lines.join("\n"));
                    }
                } else if let Some(skill) = app
                    .skills
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(arg))
                    .cloned()
                {
                    if let Some(pos) = app
                        .active_skills
                        .iter()
                        .position(|n| n.eq_ignore_ascii_case(&skill.name))
                    {
                        app.active_skills.remove(pos);
                        app.set_toast(format!("Skill '{}' disabled", skill.name));
                    } else {
                        app.active_skills.push(skill.name.clone());
                        app.set_toast(format!("Skill '{}' active for all models", skill.name));
                    }
                } else {
                    app.set_toast(format!("Skill '{arg}' not found"));
                }
                return Ok(false);
            }
            "/sessions" | "/session" => {
                let sessions = memory::list_sessions();
                if arg.is_empty() {
                    if sessions.is_empty() {
                        app.push_system_note("No saved sessions yet.");
                    } else {
                        let mut lines = vec!["Saved sessions (use `/sessions <id>` to resume):".to_string()];
                        for s in sessions.iter().take(12) {
                            let cur = if s.id == app.session_id { " *" } else { "" };
                            lines.push(format!("  {} [{}]{cur} · {}", s.id, s.project, s.title));
                        }
                        app.push_system_note(lines.join("\n"));
                    }
                } else if let Some(found) = sessions.into_iter().find(|s| s.id == arg || s.id.ends_with(arg)) {
                    let title = found.title.clone();
                    app.restore_session(found);
                    app.set_toast(format!("Resumed: {title}"));
                } else {
                    app.set_toast(format!("Session '{arg}' not found"));
                }
                return Ok(false);
            }
            "/status" => {
                let cfg_path = config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "unknown".into());
                let info = format!(
                    "Status · active: {} · theme: {} ({}) · context: {} turn(s) (~{} chars) · providers: {}/{} ready · config: {}",
                    app.active.display_title(),
                    app.theme.name,
                    app.theme.id,
                    app.context_turns(),
                    app.context_chars(),
                    app.available_provider_count(),
                    app.config.agents.len(),
                    cfg_path
                );
                app.push_system_note(info);
                return Ok(false);
            }
            "/doctor" => {
                let mut report = Vec::new();
                let cfg_line = match config_path() {
                    Ok(p) => format!("config: {} (exists: {})", p.display(), p.exists()),
                    Err(e) => format!("config error: {e}"),
                };
                report.push(cfg_line);
                for (name, spec) in &app.config.agents {
                    let mark = if spec.is_available() { "OK" } else { "MISSING" };
                    report.push(format!("  [{mark:<7}] {name} -> {}", spec.command));
                }
                app.push_system_note(report.join("\n"));
                return Ok(false);
            }
            "/context" => {
                let turns = app.context_turns();
                let chars = app.context_chars();
                let pct = ((chars as f64 / MAX_CONTEXT_CHARS as f64) * 100.0).min(100.0);
                app.push_system_note(format!(
                    "Context: {turns} user turn(s) · {chars}/{MAX_CONTEXT_CHARS} chars ({pct:.0}% of rolling window)"
                ));
                return Ok(false);
            }
            "/export" => {
                if app.messages.is_empty() {
                    app.set_toast("Nothing to export yet");
                    return Ok(false);
                }
                match export_conversation_markdown(&app.messages, arg) {
                    Ok(p) => {
                        app.push_system_note(format!("Exported conversation to {}", p.display()));
                        app.set_toast(format!("Saved {}", p.display()));
                    }
                    Err(e) => app.set_toast(format!("Export failed: {e}")),
                }
                return Ok(false);
            }
            "/detach" => {
                if arg.is_empty() {
                    app.set_toast("Usage: /detach <agent-name>");
                    return Ok(false);
                }
                if app.config.detach(arg) {
                    let _ = app.config.save();
                    app.catalog = load_instant_catalog(&app.config);
                    if app.active.provider == arg
                        && let Some(first) = app.catalog.iter().find(|e| e.available).cloned()
                    {
                        app.active = first;
                    }
                    app.set_toast(format!("Detached '{arg}'"));
                } else {
                    app.set_toast(format!("Agent '{arg}' not found"));
                }
                return Ok(false);
            }
            "/new" | "/reset" => {
                app.cancel_running();
                app.reset_warm_agy();
                app.messages.clear();
                app.extra_context.clear();
                app.session_title = None;
                app.save_next_to_memory = None;
                app.session_id = memory::new_session_id();
                app.scroll = 0;
                app.max_scroll = 0;
                app.auto_scroll = true;
                app.prewarm_if_agy();
                app.set_toast("Started new conversation (context cleared)");
                return Ok(false);
            }
            "/clear" => {
                app.messages.clear();
                app.scroll = 0;
                app.max_scroll = 0;
                app.auto_scroll = true;
                app.set_toast("Cleared view");
                return Ok(false);
            }
            "/attach" => {
                app.attach_input.clear();
                app.attach_cursor = 0;
                app.overlay = Overlay::Attach;
                return Ok(false);
            }
            "/tty" | "/exec" => {
                return open_native_tty(terminal, app);
            }
            "/reload" => {
                if let Ok(reloaded) = RegistryConfig::load() {
                    app.config = reloaded;
                    app.theme = theme::resolve_or_default(app.config.theme.as_deref());
                    app.catalog_refreshing = true;
                    app.set_toast("Reloading config & provider models...");
                    spawn_catalog_refresh(app.config.clone(), tx.clone());
    app.prewarm_if_agy();
                }
                return Ok(false);
            }
            "/help" => {
                app.overlay = Overlay::Help;
                return Ok(false);
            }
            "/quit" | "/exit" => {
                app.should_quit = true;
                return Ok(false);
            }
            _ => {
                app.set_toast(format!("Unknown command: {cmd} (try /help)"));
                return Ok(false);
            }
        }
    }

    let prompt = trimmed.to_string();
    if app.history.last().map(|s| s.as_str()) != Some(raw.as_str()) {
        app.history.push(raw);
    }
    send_message(app, prompt, tx);
    Ok(false)
}

fn handle_key(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    code: KeyCode,
    modifiers: KeyModifiers,
    tx: &mpsc::UnboundedSender<AppEvent>,
) -> Result<bool> {
    if code == KeyCode::Enter
        && (modifiers.contains(KeyModifiers::SHIFT) || modifiers.contains(KeyModifiers::ALT))
    {
        app.insert_char('\n');
        return Ok(false);
    }

    let slash_matches = app.slash_matches();
    if !slash_matches.is_empty() {
        match code {
            KeyCode::Up => {
                app.slash_selected = if app.slash_selected == 0 {
                    slash_matches.len() - 1
                } else {
                    app.slash_selected - 1
                };
                return Ok(false);
            }
            KeyCode::Down => {
                app.slash_selected = (app.slash_selected + 1) % slash_matches.len();
                return Ok(false);
            }
            KeyCode::Tab => {
                if let Some(sel) = slash_matches.get(app.slash_selected) {
                    app.input = sel.cmd.to_string();
                    app.cursor = app.input.len();
                    app.slash_selected = 0;
                }
                return Ok(false);
            }
            KeyCode::Enter => {
                // If user typed partial prefix like `/th`, complete highlighted command and run it.
                if let Some(sel) = slash_matches.get(app.slash_selected) {
                    let norm = app
                        .input
                        .strip_prefix('\\')
                        .map(|r| format!("/{r}"))
                        .unwrap_or_else(|| app.input.clone());
                    if norm != sel.cmd {
                        app.input = sel.cmd.to_string();
                        app.cursor = app.input.len();
                    }
                }
                return handle_submit(terminal, app, tx);
            }
            _ => {}
        }
    }

    match code {
        KeyCode::F(1) => app.overlay = Overlay::Help,
        KeyCode::F(2) => app.open_agent_picker(""),
        KeyCode::F(3) => app.open_theme_picker(),
        KeyCode::BackTab => {
            if let Some(new_eff) = app.active.cycle_effort(1).map(|s| s.to_string()) {
                if let Some(cat) = app.catalog.iter_mut().find(|e| {
                    e.provider == app.active.provider && e.id == app.active.id
                }) {
                    cat.set_effort(&new_eff);
                }
                app.set_toast(format!("Effort: {} -> {new_eff}", app.active.label));
            } else {
                app.set_toast(format!("'{}' has fixed effort", app.active.label));
            }
        }
        KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.open_agent_picker("");
        }
        KeyCode::Char('t') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.open_theme_picker();
        }
        KeyCode::Esc => {
            app.cancel_running();
        }
        KeyCode::Enter => {
            return handle_submit(terminal, app, tx);
        }
        KeyCode::Up if !app.history.is_empty() && !app.input.contains('\n') => {
            let next_idx = match app.history_idx {
                None => app.history.len() - 1,
                Some(i) => i.saturating_sub(1),
            };
            app.history_idx = Some(next_idx);
            app.input = app.history[next_idx].clone();
            app.cursor = app.input.len();
        }
        KeyCode::Down if app.history_idx.is_some() => {
            if let Some(i) = app.history_idx {
                if i + 1 < app.history.len() {
                    app.history_idx = Some(i + 1);
                    app.input = app.history[i + 1].clone();
                } else {
                    app.history_idx = None;
                    app.input.clear();
                }
                app.cursor = app.input.len();
            }
        }
        KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.cancel_running();
            app.reset_warm_agy();
            app.messages.clear();
            app.extra_context.clear();
            app.session_title = None;
            app.save_next_to_memory = None;
            app.session_id = memory::new_session_id();
            app.scroll = 0;
            app.max_scroll = 0;
            app.auto_scroll = true;
            app.prewarm_if_agy();
            app.set_toast("Started new conversation");
        }
        KeyCode::Char('l') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.messages.clear();
            app.scroll = 0;
            app.max_scroll = 0;
            app.auto_scroll = true;
        }
        KeyCode::Char('r') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.catalog_refreshing = true;
            app.set_toast("Refreshing provider models...");
            spawn_catalog_refresh(app.config.clone(), tx.clone());
    app.prewarm_if_agy();
        }
        KeyCode::PageUp => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            let next = app.scroll.saturating_add(10).min(app.max_scroll);
            app.scroll = next;
            if next >= app.max_scroll {
                app.auto_scroll = true;
            }
        }
        KeyCode::Left => app.move_left(),
        KeyCode::Right => app.move_right(),
        KeyCode::Home => app.cursor = 0,
        KeyCode::End => app.cursor = app.input.len(),
        KeyCode::Char('a') if modifiers.contains(KeyModifiers::CONTROL) => app.cursor = 0,
        KeyCode::Char('e') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.cursor = app.input.len()
        }
        KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.input.drain(..app.cursor);
            app.cursor = 0;
            app.slash_selected = 0;
        }
        KeyCode::Char('w') if modifiers.contains(KeyModifiers::CONTROL) => app.delete_word_back(),
        KeyCode::Backspace => app.backspace(),
        KeyCode::Delete => app.delete_char(),
        KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => app.insert_char(c),
        _ => {}
    }
    Ok(false)
}

fn handle_picker_key(
    app: &mut AppState,
    code: KeyCode,
    modifiers: KeyModifiers,
    tx: &mpsc::UnboundedSender<AppEvent>,
) {
    let filtered = app.filtered_catalog_indices();
    match code {
        KeyCode::Esc => app.overlay = Overlay::None,
        KeyCode::Up | KeyCode::BackTab => {
            if !filtered.is_empty() {
                app.picker_selected = if app.picker_selected == 0 {
                    filtered.len() - 1
                } else {
                    app.picker_selected - 1
                };
            }
        }
        KeyCode::Down | KeyCode::Tab => {
            if !filtered.is_empty() {
                app.picker_selected = (app.picker_selected + 1) % filtered.len();
            }
        }
        KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
            if !filtered.is_empty() {
                app.picker_selected = if app.picker_selected == 0 {
                    filtered.len() - 1
                } else {
                    app.picker_selected - 1
                };
            }
        }
        KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
            if !filtered.is_empty() {
                app.picker_selected = (app.picker_selected + 1) % filtered.len();
            }
        }
        KeyCode::Char('r') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.catalog_refreshing = true;
            spawn_catalog_refresh(app.config.clone(), tx.clone());
    app.prewarm_if_agy();
        }
        KeyCode::Left => {
            if let Some(&cat_idx) = filtered.get(app.picker_selected)
                && let Some(new_eff) = app.catalog[cat_idx].cycle_effort(-1).map(|s| s.to_string())
            {
                let p = app.catalog[cat_idx].provider.clone();
                let id = app.catalog[cat_idx].id.clone();
                if app.active.provider == p && app.active.id == id {
                    app.active.set_effort(&new_eff);
                }
            }
        }
        KeyCode::Right => {
            if let Some(&cat_idx) = filtered.get(app.picker_selected)
                && let Some(new_eff) = app.catalog[cat_idx].cycle_effort(1).map(|s| s.to_string())
            {
                let p = app.catalog[cat_idx].provider.clone();
                let id = app.catalog[cat_idx].id.clone();
                if app.active.provider == p && app.active.id == id {
                    app.active.set_effort(&new_eff);
                }
            }
        }
        KeyCode::Enter => {
            if let Some(&cat_idx) = filtered.get(app.picker_selected) {
                let entry = app.catalog[cat_idx].clone();
                app.overlay = Overlay::None;
                app.switch_to(entry);
            }
        }
        KeyCode::Backspace => {
            app.picker_query.pop();
            app.picker_selected = 0;
            app.picker_scroll = 0;
        }
        KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.picker_query.clear();
            app.picker_selected = 0;
            app.picker_scroll = 0;
        }
        KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => {
            app.picker_query.push(c);
            app.picker_selected = 0;
            app.picker_scroll = 0;
        }
        _ => {}
    }
}

fn handle_theme_key(app: &mut AppState, code: KeyCode, modifiers: KeyModifiers) {
    match code {
        KeyCode::Esc => {
            if let Some(prev) = app.theme_before_preview.take() {
                app.theme = prev;
            }
            app.overlay = Overlay::None;
        }
        KeyCode::Up | KeyCode::BackTab => {
            app.theme_selected = if app.theme_selected == 0 {
                THEMES.len() - 1
            } else {
                app.theme_selected - 1
            };
            app.theme = &THEMES[app.theme_selected];
        }
        KeyCode::Down | KeyCode::Tab => {
            app.theme_selected = (app.theme_selected + 1) % THEMES.len();
            app.theme = &THEMES[app.theme_selected];
        }
        KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.theme_selected = if app.theme_selected == 0 {
                THEMES.len() - 1
            } else {
                app.theme_selected - 1
            };
            app.theme = &THEMES[app.theme_selected];
        }
        KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.theme_selected = (app.theme_selected + 1) % THEMES.len();
            app.theme = &THEMES[app.theme_selected];
        }
        KeyCode::Enter => {
            let chosen = &THEMES[app.theme_selected];
            app.overlay = Overlay::None;
            app.apply_theme(chosen, true);
        }
        _ => {}
    }
}

fn handle_attach_key(
    app: &mut AppState,
    code: KeyCode,
    tx: &mpsc::UnboundedSender<AppEvent>,
) {
    match code {
        KeyCode::Esc => app.overlay = Overlay::None,
        KeyCode::Enter => {
            let raw = std::mem::take(&mut app.attach_input);
            app.attach_cursor = 0;
            app.overlay = Overlay::None;
            if let Some((name, cmd)) = raw.split_once('=').or_else(|| raw.split_once(':')) {
                let name = name.trim().to_string();
                let mut parts = cmd.split_whitespace();
                if let Some(bin) = parts.next() {
                    let args: Vec<String> = parts.map(|s| s.to_string()).collect();
                    let spec = AgentSpec {
                        command: bin.to_string(),
                        args,
                        run_args: vec![],
                        interactive_args: vec![],
                        prompt_mode: PromptMode::Argv,
                        prompt_flag: None,
                        model_flag: None,
                        agent_flag: None,
                        default_model: None,
                        models: vec![],
                        workdir: None,
                        env: BTreeMap::new(),
                        description: Some("Custom attached agent".into()),
                        enabled: true,
                    };
                    let avail = spec.is_available();
                    app.config.attach(name.clone(), spec);
                    let _ = app.config.save();
                    app.catalog = load_instant_catalog(&app.config);
                    if let Some(entry) = app.catalog.iter().find(|e| e.provider == name).cloned() {
                        app.switch_to(entry);
                    }
                    app.catalog_refreshing = true;
                    spawn_catalog_refresh(app.config.clone(), tx.clone());
    app.prewarm_if_agy();
                    app.set_toast(format!(
                        "Attached '{}' ({})",
                        name,
                        if avail { "ready" } else { "missing" }
                    ));
                }
            } else {
                app.set_toast("Format: name=command [args...]");
            }
        }
        KeyCode::Left => {
            if app.attach_cursor > 0 {
                app.attach_cursor = app.attach_input[..app.attach_cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
            }
        }
        KeyCode::Right => {
            if app.attach_cursor < app.attach_input.len()
                && let Some((_, ch)) = app.attach_input[app.attach_cursor..].char_indices().next()
            {
                app.attach_cursor += ch.len_utf8();
            }
        }
        KeyCode::Backspace => {
            if app.attach_cursor > 0 {
                let prev = app.attach_input[..app.attach_cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                app.attach_input.drain(prev..app.attach_cursor);
                app.attach_cursor = prev;
            }
        }
        KeyCode::Char(c) => {
            app.attach_input.insert(app.attach_cursor, c);
            app.attach_cursor += c.len_utf8();
        }
        _ => {}
    }
}

/// Render inline markdown (`**bold**` and `` `code` ``).
fn render_inline(text: &str, base: Style, t: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        let next_bold = rest.find("**");
        let next_code = rest.find('`');

        let earliest = match (next_bold, next_code) {
            (Some(b), Some(c)) if b <= c => Some((b, "**")),
            (Some(_), Some(c)) => Some((c, "`")),
            (Some(b), None) => Some((b, "**")),
            (None, Some(c)) => Some((c, "`")),
            (None, None) => None,
        };

        let Some((pos, delim)) = earliest else {
            spans.push(Span::styled(rest.to_string(), base));
            break;
        };

        if pos > 0 {
            spans.push(Span::styled(rest[..pos].to_string(), base));
        }

        let after = &rest[pos + delim.len()..];
        if let Some(end) = after.find(delim) {
            let inner = &after[..end];
            let style = if delim == "**" {
                base.add_modifier(Modifier::BOLD).fg(t.text_strong)
            } else {
                Style::default().fg(t.teal).bg(t.bg_surface)
            };
            spans.push(Span::styled(inner.to_string(), style));
            rest = &after[end + delim.len()..];
        } else {
            spans.push(Span::styled(delim.to_string(), base));
            rest = after;
        }
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn render_markdown_body(body: &str, t: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code = false;

    for raw in body.split('\n') {
        if let Some(fence) = raw.trim_start().strip_prefix("```") {
            in_code = !in_code;
            let label = if in_code && !fence.trim().is_empty() {
                format!("╭─ {} ", fence.trim())
            } else if in_code {
                "╭───".to_string()
            } else {
                "╰───".to_string()
            };
            lines.push(Line::from(Span::styled(label, Style::default().fg(t.muted))));
            continue;
        }
        if in_code {
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(t.muted)),
                Span::styled(raw.to_string(), Style::default().fg(t.teal)),
            ]));
            continue;
        }

        let trimmed = raw.trim_start();
        if trimmed.starts_with("### ") || trimmed.starts_with("## ") || trimmed.starts_with("# ") {
            let heading = trimmed.trim_start_matches('#').trim_start();
            lines.push(Line::from(Span::styled(
                heading.to_string(),
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            )));
        } else if let Some(quote) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(t.muted))];
            spans.extend(render_inline(
                quote,
                Style::default()
                    .fg(t.text_dim)
                    .add_modifier(Modifier::ITALIC),
                t,
            ));
            lines.push(Line::from(spans));
        } else if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent = raw.len() - trimmed.len();
            let mut spans = vec![
                Span::raw(" ".repeat(indent)),
                Span::styled("• ", Style::default().fg(t.accent)),
            ];
            spans.extend(render_inline(item, Style::default().fg(t.text), t));
            lines.push(Line::from(spans));
        } else {
            lines.push(Line::from(render_inline(
                raw,
                Style::default().fg(t.text),
                t,
            )));
        }
    }
    lines
}

fn assistant_meta_spans(
    app: &AppState,
    msg_idx: usize,
    msg: &ChatMessage,
    spinner_frame: &str,
) -> Vec<Span<'static>> {
    let t = app.theme;
    let mut meta_spans: Vec<Span<'static>> = Vec::new();
    if msg.streaming {
        let elapsed = app
            .running
            .as_ref()
            .filter(|j| j.msg_index == msg_idx)
            .map(|j| fmt_duration(j.started_at.elapsed().as_millis()))
            .unwrap_or_default();
        meta_spans.push(Span::styled(
            format!("{spinner_frame} "),
            Style::default().fg(t.amber),
        ));
        meta_spans.push(Span::styled(
            format!("{} · {}", msg.provider, msg.model_label),
            Style::default().fg(t.muted),
        ));
        if !elapsed.is_empty() {
            meta_spans.push(Span::styled(
                format!(" · {elapsed}"),
                Style::default().fg(t.amber),
            ));
        }
    } else {
        meta_spans.push(Span::styled(
            format!("{} · {}", msg.provider, msg.model_label),
            Style::default().fg(t.muted),
        ));
        if let Some(ms) = msg.duration_ms {
            let ok = msg.exit_code.unwrap_or(0) == 0;
            meta_spans.push(Span::styled(
                if ok {
                    format!(" · {}", fmt_duration(ms))
                } else {
                    format!(
                        " · exit {} · {}",
                        msg.exit_code.unwrap_or(1),
                        fmt_duration(ms)
                    )
                },
                Style::default().fg(if ok { t.green } else { t.red }),
            ));
        }
    }
    meta_spans
}

fn build_message_lines(app: &AppState, width: usize) -> Vec<Line<'static>> {
    let t = app.theme;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let spinner_frame = SPINNER[app.tick_count % SPINNER.len()];

    for (idx, msg) in app.messages.iter().enumerate() {
        let prev_is_user = idx > 0 && app.messages[idx - 1].role == MsgRole::User;
        if idx > 0 && !(msg.role == MsgRole::Assistant && prev_is_user) {
            lines.push(Line::default());
        }

        match msg.role {
            MsgRole::User => {
                // Attach paired assistant's model/timing metadata to the right side of the question.
                let paired_meta = app
                    .messages
                    .get(idx + 1)
                    .filter(|m| m.role == MsgRole::Assistant)
                    .map(|m| assistant_meta_spans(app, idx + 1, m, spinner_frame));
                let meta_w = paired_meta
                    .as_ref()
                    .map(|s| Line::from(s.clone()).width())
                    .unwrap_or(0);

                let q_parts: Vec<&str> = msg.content.split('\n').collect();
                let mut placed_meta = false;

                for (li, part) in q_parts.iter().enumerate() {
                    let mut spans = vec![
                        Span::styled(
                            "▌ ".to_string(),
                            Style::default().fg(t.lavender).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            part.to_string(),
                            Style::default()
                                .fg(t.lavender)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if li == 0
                        && let Some(meta) = &paired_meta
                    {
                        let left_w = Line::from(spans.clone()).width();
                        if width > meta_w + 3 && left_w + 3 + meta_w <= width {
                            spans.push(Span::raw(" ".repeat(width - left_w - meta_w)));
                            spans.extend(meta.clone());
                            placed_meta = true;
                        }
                    }
                    lines.push(Line::from(spans));
                }

                // If question was too wide to share line 1, tuck metadata flush-right just above underline.
                if !placed_meta
                    && let Some(meta) = paired_meta
                {
                    let pad = width.saturating_sub(meta_w);
                    let mut right_line = vec![Span::raw(" ".repeat(pad))];
                    right_line.extend(meta);
                    lines.push(Line::from(right_line));
                }

                // Crisp underline separating the question from the answer block.
                lines.push(Line::from(Span::styled(
                    "─".repeat(width.max(1)),
                    Style::default().fg(t.muted),
                )));
            }
            MsgRole::Assistant => {
                // Only render metadata here if this assistant turn isn't preceded by a user question.
                if !prev_is_user {
                    let meta = assistant_meta_spans(app, idx, msg, spinner_frame);
                    let meta_w = Line::from(meta.clone()).width();
                    let pad = width.saturating_sub(meta_w);
                    let mut right_line = vec![Span::raw(" ".repeat(pad))];
                    right_line.extend(meta);
                    lines.push(Line::from(right_line));
                }

                if !msg.content.is_empty() {
                    lines.extend(render_markdown_body(&msg.content, t));
                } else if msg.streaming {
                    lines.push(Line::from(Span::styled(
                        "thinking...",
                        Style::default().fg(t.muted).add_modifier(Modifier::ITALIC),
                    )));
                }

                if !msg.stderr.is_empty() {
                    for line in msg.stderr.split('\n') {
                        lines.push(Line::from(Span::styled(
                            format!("! {line}"),
                            Style::default().fg(t.red),
                        )));
                    }
                }
            }
            MsgRole::System => {
                for line in msg.content.split('\n') {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(t.muted).add_modifier(Modifier::ITALIC),
                    )));
                }
            }
        }
    }

    lines
}

fn count_wrapped_lines(lines: &[Line<'_>], width: usize) -> usize {
    if width == 0 {
        return lines.len();
    }
    let mut total = 0;
    for line in lines {
        let w = line.width();
        if w == 0 {
            total += 1;
        } else {
            total += w.div_ceil(width);
        }
    }
    total
}

fn wrap_input(input: &str, cursor_byte: usize, width: usize) -> (Vec<String>, usize, usize) {
    let w = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_set = false;

    for (idx, ch) in input.char_indices() {
        if idx == cursor_byte {
            cursor_row = lines.len();
            cursor_col = cur_len;
            cursor_set = true;
        }
        if ch == '\n' {
            lines.push(std::mem::take(&mut cur));
            cur_len = 0;
            continue;
        }
        if cur_len >= w {
            lines.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        cur.push(ch);
        cur_len += 1;
    }

    if !cursor_set {
        cursor_row = lines.len();
        cursor_col = cur_len;
    }
    lines.push(cur);

    (lines, cursor_row, cursor_col)
}

fn draw_ui(f: &mut ratatui::Frame, app: &mut AppState) {
    let area = f.area();
    let slash_matches = if app.overlay == Overlay::None {
        app.slash_matches()
    } else {
        Vec::new()
    };
    let slash_height = slash_matches.len().min(7) as u16;

    // 2 cols reserved for the leading `> ` prompt glyph.
    let inner_prompt_w = area.width.saturating_sub(3) as usize;
    let (wrapped_input, cursor_row, cursor_col) =
        wrap_input(&app.input, app.cursor, inner_prompt_w.max(1));
    let prompt_lines_height = wrapped_input.len().clamp(1, 5) as u16;

    let mut constraints = vec![Constraint::Min(4)];
    if slash_height > 0 {
        constraints.push(Constraint::Length(slash_height + 2));
    }
    // 1 top hairline + 1..5 input lines + 1 bottom hairline.
    constraints.push(Constraint::Length(prompt_lines_height + 2));
    constraints.push(Constraint::Length(1));

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let chat_rect = root[0];
    let (slash_rect, prompt_rect, footer_rect) = if slash_height > 0 {
        (Some(root[1]), root[2], root[3])
    } else {
        (None, root[1], root[2])
    };

    draw_chat(f, app, chat_rect);

    if let Some(s_rect) = slash_rect {
        draw_slash_popup(f, app, &slash_matches, s_rect);
    }

    draw_prompt_box(f, app, prompt_rect, &wrapped_input, cursor_row, cursor_col);
    draw_footer(f, app, footer_rect);

    match app.overlay {
        Overlay::AgentPicker => draw_agent_picker(f, app, area),
        Overlay::ThemePicker => draw_theme_picker(f, app, area),
        Overlay::Attach => draw_attach_modal(f, app, area),
        Overlay::Help => draw_help_modal(f, app.theme, area),
        Overlay::None => {}
    }
}

fn draw_chat(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    let t = app.theme;
    if app.messages.is_empty() {
        let welcome = vec![
            Line::default(),
            Line::from(Span::styled(
                "  ◆ agentctl",
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "    Ask anything, or type /help",
                Style::default().fg(t.muted),
            )),
        ];
        f.render_widget(Paragraph::new(welcome).wrap(Wrap { trim: false }), area);
        app.max_scroll = 0;
        app.scroll = 0;
        return;
    }

    let inner_width = area.width.saturating_sub(2) as usize;
    let inner_height = area.height as usize;
    let lines = build_message_lines(app, inner_width);
    let total_visual = count_wrapped_lines(&lines, inner_width);
    let max_scroll = total_visual.saturating_sub(inner_height);
    app.max_scroll = max_scroll;
    let effective_scroll = if app.auto_scroll {
        app.scroll = max_scroll;
        max_scroll
    } else {
        app.scroll = app.scroll.min(max_scroll);
        app.scroll
    };

    let chat_area = Rect {
        x: area.x + 1,
        y: area.y,
        width: area.width.saturating_sub(2),
        height: area.height,
    };

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((effective_scroll.min(u16::MAX as usize) as u16, 0));
    f.render_widget(widget, chat_area);
}

fn draw_slash_popup(
    f: &mut ratatui::Frame,
    app: &AppState,
    matches: &[&SlashCmd],
    area: Rect,
) {
    let t = app.theme;
    let sel = app.slash_selected.min(matches.len().saturating_sub(1));
    let visible = area.height.saturating_sub(2) as usize;
    let start = if sel >= visible { sel + 1 - visible } else { 0 };

    let rows: Vec<Line> = matches
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(i, s)| {
            let bg = if i == sel { t.bg_select } else { Color::Reset };
            Line::from(vec![
                Span::styled(
                    format!(" {:<10}", s.cmd),
                    Style::default()
                        .fg(t.accent)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {}", s.desc), Style::default().fg(t.text_dim).bg(bg)),
            ])
        })
        .collect();

    let popup = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.muted))
            .title(Span::styled(" commands (/ or \\) ", Style::default().fg(t.text_dim))),
    );
    f.render_widget(popup, area);
}

fn draw_prompt_box(
    f: &mut ratatui::Frame,
    app: &AppState,
    area: Rect,
    wrapped: &[String],
    cursor_row: usize,
    cursor_col: usize,
) {
    let t = app.theme;
    let rule_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let rule_color = if app.overlay == Overlay::None {
        t.muted
    } else {
        t.bg_surface
    };
    f.render_widget(
        Paragraph::new(Span::styled(
            "─".repeat(area.width as usize),
            Style::default().fg(rule_color),
        )),
        rule_area,
    );

    let input_area = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    let bottom_rule_area = Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(1),
        width: area.width,
        height: 1,
    };
    let visible_rows = input_area.height as usize;
    let start_row = if cursor_row >= visible_rows {
        cursor_row - visible_rows + 1
    } else {
        0
    };

    let glyph_color = if app.overlay == Overlay::None {
        t.accent
    } else {
        t.muted
    };

    let display_lines: Vec<Line> = if app.input.is_empty() {
        vec![Line::from(vec![
            Span::styled(
                "> ",
                Style::default().fg(glyph_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled("", Style::default().fg(t.text_strong)),
        ])]
    } else {
        wrapped
            .iter()
            .enumerate()
            .skip(start_row)
            .take(visible_rows)
            .map(|(i, l)| {
                let prefix = if i == 0 { "> " } else { "  " };
                Line::from(vec![
                    Span::styled(
                        prefix,
                        Style::default().fg(glyph_color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(l.as_str(), Style::default().fg(t.text_strong)),
                ])
            })
            .collect()
    };

    f.render_widget(Paragraph::new(display_lines), input_area);
    f.render_widget(
        Paragraph::new(Span::styled(
            "─".repeat(area.width as usize),
            Style::default().fg(rule_color),
        )),
        bottom_rule_area,
    );

    if app.overlay == Overlay::None {
        let max_x = input_area.x + input_area.width.saturating_sub(1);
        let cx = (input_area.x + 2 + cursor_col as u16).min(max_x);
        let cy = input_area.y + (cursor_row.saturating_sub(start_row)) as u16;
        f.set_cursor_position(Position::new(cx, cy));
    }
}

fn draw_footer(f: &mut ratatui::Frame, app: &AppState, area: Rect) {
    let t = app.theme;

    let dot = if app.running.is_some() {
        SPINNER[app.tick_count % SPINNER.len()]
    } else if app.active.available {
        "●"
    } else {
        "○"
    };
    let dot_color = if app.running.is_some() {
        t.amber
    } else if app.active.available {
        t.green
    } else {
        t.muted
    };

    // Left side: hints / shortcuts (or toast message).
    // Right side: active model dot + name + line-dot effort meter.
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    let left_len: usize;
    if let Some(toast) = app.active_toast() {
        let msg = format!(" {toast}");
        left_len = msg.chars().count();
        left_spans.push(Span::styled(msg, Style::default().fg(t.amber)));
    } else {
        let hint = " /help · /agent · /theme · Shift+Tab effort";
        left_len = hint.chars().count();
        left_spans.push(Span::styled(hint, Style::default().fg(t.muted)));
    }

    let mut right_spans = vec![
        Span::styled(format!("{dot} "), Style::default().fg(dot_color)),
        Span::styled(app.active.display_title(), Style::default().fg(t.text_dim)),
    ];
    let mut right_len = 2 + app.active.display_title().chars().count();

    if !app.active.efforts.is_empty() {
        let meter = effort_meter_spans(&app.active, t, Color::Reset, true);
        right_len += 2 + meter.iter().map(|s| s.content.chars().count()).sum::<usize>();
        right_spans.push(Span::raw("  "));
        right_spans.extend(meter);
    }

    let turns = app.context_turns();
    if turns > 0 {
        let tag = format!(" · {turns}");
        right_len += tag.chars().count();
        right_spans.push(Span::styled(tag, Style::default().fg(t.muted)));
    }
    if app.catalog_refreshing {
        let sync = format!("  {}", SPINNER[app.tick_count % SPINNER.len()]);
        right_len += sync.chars().count();
        right_spans.push(Span::styled(sync, Style::default().fg(t.muted)));
    }
    right_spans.push(Span::raw(" "));
    right_len += 1;

    let pad = (area.width as usize).saturating_sub(left_len + right_len);
    let mut line_spans = left_spans;
    line_spans.push(Span::raw(" ".repeat(pad)));
    line_spans.extend(right_spans);
    f.render_widget(Paragraph::new(Line::from(line_spans)), area);
}

/// Render a progressive line-dot reasoning effort gauge (e.g. `●─●─○─○ medium`).
fn effort_meter_spans(
    entry: &CatalogEntry,
    t: &Theme,
    bg: Color,
    show_label: bool,
) -> Vec<Span<'static>> {
    if entry.efforts.is_empty() {
        return Vec::new();
    }
    let active_idx = entry
        .selected_effort
        .as_deref()
        .and_then(|e| entry.efforts.iter().position(|x| x == e))
        .unwrap_or(0);
    let active_name = entry
        .efforts
        .get(active_idx)
        .map(|s| s.as_str())
        .unwrap_or("");
    let fill_color = match active_name {
        "none" | "low" => t.green,
        "medium" => t.accent,
        "high" | "xhigh" => t.amber,
        _ => t.red,
    };

    let mut spans = Vec::new();
    for i in 0..entry.efforts.len() {
        if i > 0 {
            let line_color = if i <= active_idx { fill_color } else { t.muted };
            spans.push(Span::styled("─", Style::default().fg(line_color).bg(bg)));
        }
        let (glyph, color) = if i <= active_idx {
            ("●", fill_color)
        } else {
            ("○", t.muted)
        };
        spans.push(Span::styled(glyph, Style::default().fg(color).bg(bg)));
    }
    if show_label && !active_name.is_empty() {
        spans.push(Span::styled(
            format!(" {active_name}"),
            Style::default().fg(fill_color).bg(bg),
        ));
    }
    spans
}

fn draw_agent_picker(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    let t = app.theme;
    let w = 74.min(area.width.saturating_sub(4));
    let h = 22.min(area.height.saturating_sub(4));
    let popup = centered_rect(w, h, area);
    f.render_widget(Clear, popup);

    let title_suffix = if app.catalog_refreshing {
        format!(" {} refreshing... ", SPINNER[app.tick_count % SPINNER.len()])
    } else {
        " ←/→ effort · Enter select · Ctrl+R refresh · Esc close ".to_string()
    };

    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(t.accent))
        .title(Span::styled(
            " Select Agent / Model ",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(title_suffix, Style::default().fg(t.muted)));
    f.render_widget(outer, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
        ])
        .split(inner);

    let search_line = if app.picker_query.is_empty() {
        Line::from(vec![
            Span::styled(" ⌕ ", Style::default().fg(t.accent)),
            Span::styled(
                "Type to filter providers or models...",
                Style::default().fg(t.muted),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(" ⌕ ", Style::default().fg(t.accent)),
            Span::styled(app.picker_query.as_str(), Style::default().fg(t.text_strong)),
        ])
    };
    f.render_widget(Paragraph::new(search_line), sections[0]);
    f.render_widget(
        Paragraph::new(Span::styled(
            "─".repeat(sections[1].width as usize),
            Style::default().fg(t.muted),
        )),
        sections[1],
    );

    let rows = app.build_picker_rows();
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "  No matching agents or models.",
                Style::default().fg(t.muted),
            )),
            sections[2],
        );
    } else {
        let mut selectable_counter = 0usize;
        let mut selected_row_idx = 0usize;
        let mut rendered: Vec<Line> = Vec::new();

        for row in rows {
            match row {
                PickerRow::Header { provider } => {
                    rendered.push(Line::from(vec![
                        Span::styled(" ● ", Style::default().fg(t.green)),
                        Span::styled(
                            provider,
                            Style::default()
                                .fg(t.text_strong)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
                PickerRow::Item(cat_idx) => {
                    let entry = &app.catalog[cat_idx];
                    let is_cursor = selectable_counter == app.picker_selected;
                    let is_active = *entry == app.active;
                    if is_cursor {
                        selected_row_idx = rendered.len();
                    }
                    selectable_counter += 1;

                    let bg = if is_cursor { t.bg_select } else { Color::Reset };
                    let marker = if is_active { "✓ " } else { "  " };
                    let kind_tag = match entry.kind {
                        EntryKind::Agent => "@agent ",
                        EntryKind::Default | EntryKind::Model => "",
                    };
                    let id_hint = entry
                        .id
                        .as_deref()
                        .filter(|id| *id != entry.label.as_str())
                        .map(|id| format!("  {id}"))
                        .unwrap_or_default();

                    let fg = if !entry.available {
                        t.muted
                    } else if is_cursor {
                        t.text_strong
                    } else {
                        t.text
                    };

                    let label_str = format!("{:<20}", entry.label);
                    let mut spans = vec![
                        Span::styled(format!("   {marker}"), Style::default().fg(t.green).bg(bg)),
                        Span::styled(kind_tag, Style::default().fg(t.lavender).bg(bg)),
                        Span::styled(
                            label_str,
                            Style::default().fg(fg).bg(bg).add_modifier(if is_cursor {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                        ),
                    ];

                    if !entry.efforts.is_empty() {
                        spans.push(Span::styled("  ", Style::default().bg(bg)));
                        spans.extend(effort_meter_spans(entry, t, bg, true));
                    } else if !id_hint.is_empty() {
                        spans.push(Span::styled(id_hint, Style::default().fg(t.muted).bg(bg)));
                    }

                    rendered.push(Line::from(spans));
                }
            }
        }

        let visible_h = sections[2].height as usize;
        if selected_row_idx < app.picker_scroll {
            app.picker_scroll = selected_row_idx;
        } else if selected_row_idx >= app.picker_scroll + visible_h {
            app.picker_scroll = selected_row_idx + 1 - visible_h;
        }

        let list = Paragraph::new(rendered).scroll((app.picker_scroll as u16, 0));
        f.render_widget(list, sections[2]);
    }

    let q_len = app.picker_query.chars().count() as u16;
    let cx = (sections[0].x + 3 + q_len).min(sections[0].x + sections[0].width.saturating_sub(1));
    f.set_cursor_position(Position::new(cx, sections[0].y));
}

fn draw_theme_picker(f: &mut ratatui::Frame, app: &AppState, area: Rect) {
    let t = app.theme;
    let w = 68.min(area.width.saturating_sub(4));
    let h = (THEMES.len() as u16 + 4).min(area.height.saturating_sub(4));
    let popup = centered_rect(w, h, area);
    f.render_widget(Clear, popup);

    let saved_id = app.config.theme.as_deref().unwrap_or("terminal");
    let rows: Vec<Line> = THEMES
        .iter()
        .enumerate()
        .map(|(i, th)| {
            let is_cursor = i == app.theme_selected;
            let is_saved = th.id == saved_id;
            let bg = if is_cursor { t.bg_select } else { Color::Reset };
            let marker = if is_saved { "✓ " } else { "  " };
            Line::from(vec![
                Span::styled(format!(" {marker}"), Style::default().fg(t.green).bg(bg)),
                Span::styled("●", Style::default().fg(th.accent).bg(bg)),
                Span::styled("●", Style::default().fg(th.green).bg(bg)),
                Span::styled("●", Style::default().fg(th.lavender).bg(bg)),
                Span::styled("● ", Style::default().fg(th.amber).bg(bg)),
                Span::styled(
                    format!("{:<18}", th.name),
                    Style::default()
                        .fg(if is_cursor { t.text_strong } else { t.text })
                        .bg(bg)
                        .add_modifier(if is_cursor {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(
                    th.description,
                    Style::default().fg(t.text_dim).bg(bg),
                ),
            ])
        })
        .collect();

    let modal = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.accent))
            .title(Span::styled(
                " Select Theme (live preview) ",
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                " Up/Down preview · Enter save · Esc revert ",
                Style::default().fg(t.muted),
            )),
    );
    f.render_widget(modal, popup);
}

fn draw_attach_modal(f: &mut ratatui::Frame, app: &AppState, area: Rect) {
    let t = app.theme;
    let popup = centered_rect(64, 5, area);
    f.render_widget(Clear, popup);
    let text = if app.attach_input.is_empty() {
        Line::from(Span::styled(
            "e.g. mybot=python3 bot.py --fast",
            Style::default().fg(t.muted),
        ))
    } else {
        Line::from(Span::styled(
            app.attach_input.as_str(),
            Style::default().fg(t.text_strong),
        ))
    };
    let modal = Paragraph::new(vec![
        text,
        Line::from(Span::styled(
            "Enter: save & switch · Esc: cancel",
            Style::default().fg(t.muted),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.amber))
            .title(Span::styled(
                " Attach Agent (name=command [args...]) ",
                Style::default().fg(t.amber).add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(modal, popup);
    let max_x = popup.x + popup.width.saturating_sub(2);
    let col = app.attach_input[..app.attach_cursor].chars().count() as u16;
    f.set_cursor_position(Position::new((popup.x + 1 + col).min(max_x), popup.y + 1));
}

fn draw_help_modal(f: &mut ratatui::Frame, t: &Theme, area: Rect) {
    let popup = centered_rect(72, 24, area);
    f.render_widget(Clear, popup);
    let k = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
    let d = Style::default().fg(t.text);
    let rows = vec![
        Line::from(vec![Span::styled("  /agent (Ctrl+P)     ", k), Span::styled("Search & switch model (←/→ effort)", d)]),
        Line::from(vec![Span::styled("  /ask <p> <msg>      ", k), Span::styled("One-off prompt to another provider", d)]),
        Line::from(vec![Span::styled("  /compare <msg>      ", k), Span::styled("Run across all ready providers in parallel", d)]),
        Line::from(vec![Span::styled("  /effort (Sh+Tab)    ", k), Span::styled("Adjust reasoning effort for active model", d)]),
        Line::from(vec![Span::styled("  /file <path> [msg]  ", k), Span::styled("Attach local file contents to context", d)]),
        Line::from(vec![Span::styled("  /diff [msg]         ", k), Span::styled("Attach or review current git diff", d)]),
        Line::from(vec![Span::styled("  /sh <cmd> (!<cmd>)  ", k), Span::styled("Run shell command & attach output", d)]),
        Line::from(vec![Span::styled("  /cd <path>          ", k), Span::styled("Switch working directory & project memory", d)]),
        Line::from(vec![Span::styled("  /handoff            ", k), Span::styled("Summarize chat into shared project memory", d)]),
        Line::from(vec![Span::styled("  /pin <rule|clear>   ", k), Span::styled("Persistent instructions for all models", d)]),
        Line::from(vec![Span::styled("  /retry / /undo      ", k), Span::styled("Re-run last turn or restore prompt", d)]),
        Line::from(vec![Span::styled("  /compact / /copy    ", k), Span::styled("Trim old turns or copy last answer", d)]),
        Line::from(vec![Span::styled("  /memory / /skills   ", k), Span::styled("Shared project memory & SKILL.md skills", d)]),
        Line::from(vec![Span::styled("  /sessions / /rename ", k), Span::styled("List, resume, or rename saved chats", d)]),
        Line::from(vec![Span::styled("  /theme (Ctrl+T)     ", k), Span::styled("Pick theme w/ live preview (incl. native)", d)]),
        Line::from(vec![Span::styled("  /status / /doctor   ", k), Span::styled("Active state, config & CLI checks", d)]),
        Line::from(vec![Span::styled("  /export / /tty      ", k), Span::styled("Export markdown or open native TTY", d)]),
        Line::from(vec![Span::styled("  /attach / /detach   ", k), Span::styled("Manage custom attached CLI agents", d)]),
        Line::from(vec![Span::styled("  /new / /clear / /q  ", k), Span::styled("Reset, clear, or quit (Ctrl+D/Z/Q/C)", d)]),
        Line::default(),
        Line::from(Span::styled("  Both /command and \\command work · Shift/Alt+Enter newline · Esc cancel", Style::default().fg(t.muted))),
        Line::from(Span::styled("  Press Esc or F1 to close", Style::default().fg(t.muted))),
    ];
    let modal = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.accent))
            .title(Span::styled(
                " agentctl help ",
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(modal, popup);
}

fn centered_rect(width: u16, height: u16, r: Rect) -> Rect {
    let w = width.min(r.width.saturating_sub(2));
    let h = height.min(r.height.saturating_sub(2));
    Rect {
        x: r.x + (r.width.saturating_sub(w)) / 2,
        y: r.y + (r.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contextual_prompt_omits_wrapper_on_first_turn() {
        let prompt = build_contextual_prompt(&[], "hello", 1000);
        assert_eq!(prompt, "hello");
    }

    #[test]
    fn contextual_prompt_carries_multi_provider_history() {
        let history = vec![
            ChatMessage {
                role: MsgRole::User,
                provider: "agy".into(),
                model_label: "Gemini Helium (High)".into(),
                content: "My project is agentctl.".into(),
                stderr: String::new(),
                duration_ms: None,
                exit_code: None,
                streaming: false,
            },
            ChatMessage {
                role: MsgRole::Assistant,
                provider: "agy".into(),
                model_label: "Gemini Helium (High)".into(),
                content: "Got it, agentctl is a Rust CLI.".into(),
                stderr: String::new(),
                duration_ms: Some(120),
                exit_code: Some(0),
                streaming: false,
            },
        ];
        let prompt = build_contextual_prompt(&history, "What language is it in?", 2000);
        assert!(prompt.contains("My project is agentctl."));
        assert!(prompt.contains("Assistant (agy · Gemini Helium (High))"));
        assert!(prompt.contains("<latest_user_message>\nWhat language is it in?\n</latest_user_message>"));
    }

    #[test]
    fn wrap_input_handles_newlines_and_width() {
        let (lines, row, col) = wrap_input("abcdef\nghi", 9, 4);
        assert_eq!(lines, vec!["abcd", "ef", "ghi"]);
        assert_eq!((row, col), (2, 2));
    }

    #[test]
    fn slash_command_matches_prefix_and_backslash() {
        let mut app = AppState::new(RegistryConfig::default());
        app.insert_str("/ag");
        assert_eq!(app.slash_matches()[0].cmd, "/agent");

        app.input.clear();
        app.cursor = 0;
        app.insert_str("\\th");
        assert_eq!(app.slash_matches()[0].cmd, "/theme");
    }

    #[test]
    fn theme_preview_and_revert_work() {
        let mut app = AppState::new(RegistryConfig::default());
        assert_eq!(app.theme.id, "terminal");
        app.open_theme_picker();
        handle_theme_key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.theme.id, "tokyo-night");
        handle_theme_key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.theme.id, "terminal");
    }

    #[test]
    fn question_carries_right_meta_and_underline() {
        let mut app = AppState::new(RegistryConfig::default());
        app.messages.push(ChatMessage {
            role: MsgRole::User,
            provider: "agy".into(),
            model_label: "Gemini Helium".into(),
            content: "president of india".into(),
            stderr: String::new(),
            duration_ms: None,
            exit_code: None,
            streaming: false,
        });
        app.messages.push(ChatMessage {
            role: MsgRole::Assistant,
            provider: "agy".into(),
            model_label: "Gemini Helium".into(),
            content: "Droupadi Murmu.".into(),
            stderr: String::new(),
            duration_ms: Some(2900),
            exit_code: Some(0),
            streaming: false,
        });

        let lines = build_message_lines(&app, 80);
        // Line 0: question + right-aligned model/time
        // Line 1: underline rule
        // Line 2: pure answer block
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].width(), 80);
        assert_eq!(lines[1].width(), 80);
        assert_eq!(lines[2].to_string(), "Droupadi Murmu.");

        // Narrow terminal stacks metadata flush-right above underline
        let narrow = build_message_lines(&app, 30);
        assert_eq!(narrow.len(), 4);
    }
}
