use crate::catalog::{CatalogEntry, EntryKind, load_instant_catalog, refresh_catalog};
use crate::config::{AgentSpec, PromptMode, RegistryConfig};
use crate::runner::{RunOptions, RunResult, StreamEvent, exec_interactive, run_agent};
use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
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
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Wrap,
};
use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

// Tokyo Night inspired palette matching Antigravity's clean dark terminal aesthetic
const ACCENT: Color = Color::Rgb(125, 207, 255);
const GREEN: Color = Color::Rgb(158, 206, 106);
const AMBER: Color = Color::Rgb(224, 175, 104);
const RED: Color = Color::Rgb(247, 118, 142);
const LAVENDER: Color = Color::Rgb(187, 154, 247);
const TEAL: Color = Color::Rgb(115, 218, 202);
const MUTED: Color = Color::Rgb(86, 95, 137);
const TEXT: Color = Color::Rgb(192, 202, 245);
const TEXT_DIM: Color = Color::Rgb(130, 140, 180);
const BG_SURFACE: Color = Color::Rgb(36, 40, 59);
const BG_SELECT: Color = Color::Rgb(45, 53, 80);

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
        cmd: "/new",
        desc: "Start fresh conversation (reset context)",
    },
    SlashCmd {
        cmd: "/clear",
        desc: "Clear screen messages",
    },
    SlashCmd {
        cmd: "/attach",
        desc: "Attach custom CLI agent (name=cmd [args...])",
    },
    SlashCmd {
        cmd: "/tty",
        desc: "Drop into active provider native interactive TTY",
    },
    SlashCmd {
        cmd: "/reload",
        desc: "Reload agents.toml and refresh models",
    },
    SlashCmd {
        cmd: "/help",
        desc: "Show shortcuts and commands",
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
    Attach,
    Help,
}

enum AppEvent {
    Stream(StreamEvent),
    CatalogUpdated(Vec<CatalogEntry>),
}

enum PickerRow {
    Header { provider: String, available: bool, count: usize },
    Item(usize), // index into `catalog`
}

struct AppState {
    config: RegistryConfig,
    catalog: Vec<CatalogEntry>,
    catalog_refreshing: bool,
    active: CatalogEntry,
    messages: Vec<ChatMessage>,
    running: Option<RunningJob>,
    input: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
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
}

impl AppState {
    fn new(config: RegistryConfig) -> Self {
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
            });

        Self {
            config,
            catalog,
            catalog_refreshing: true,
            active,
            messages: Vec::new(),
            running: None,
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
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
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast_msg = msg.into();
        self.toast_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn active_toast(&self) -> Option<&str> {
        if let Some(until) = self.toast_until
            && Instant::now() < until
        {
            return Some(&self.toast_msg);
        }
        None
    }

    fn context_turns(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.role == MsgRole::User)
            .count()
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
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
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
        }
    }

    fn delete_char(&mut self) {
        if self.cursor < self.input.len()
            && let Some((_, ch)) = self.input[self.cursor..].char_indices().next()
        {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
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
    }

    fn slash_matches(&self) -> Vec<&'static SlashCmd> {
        let trimmed = self.input.as_str();
        let normalized = if let Some(rest) = trimmed.strip_prefix('\\') {
            format!("/{rest}")
        } else {
            trimmed.to_string()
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

        // Pre-select current active entry if visible in filtered list
        let filtered = self.filtered_catalog_indices();
        self.picker_selected = filtered
            .iter()
            .position(|&idx| self.catalog[idx] == self.active)
            .unwrap_or(0);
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
        let mut groups: Vec<(String, bool, Vec<usize>)> = Vec::new();
        for idx in indices {
            let entry = &self.catalog[idx];
            if let Some(last) = groups.last_mut()
                && last.0 == entry.provider
            {
                last.2.push(idx);
            } else {
                groups.push((entry.provider.clone(), entry.available, vec![idx]));
            }
        }

        let mut rows = Vec::new();
        for (provider, available, items) in groups {
            rows.push(PickerRow::Header {
                provider,
                available,
                count: items.len(),
            });
            for idx in items {
                rows.push(PickerRow::Item(idx));
            }
        }
        rows
    }

    fn switch_to(&mut self, entry: CatalogEntry) {
        let changed = self.active != entry;
        let label = entry.display_title();
        let turns = self.context_turns();
        self.active = entry;
        if changed && turns > 0 {
            self.messages.push(ChatMessage {
                role: MsgRole::System,
                provider: self.active.provider.clone(),
                model_label: self.active.label.clone(),
                content: format!("Switched to {label} · keeping {turns} turn(s) of context"),
                stderr: String::new(),
                duration_ms: None,
                exit_code: None,
                streaming: false,
            });
            self.auto_scroll = true;
        }
        self.set_toast(format!("Active: {label}"));
    }

    fn cancel_running(&mut self) -> bool {
        if let Some(job) = self.running.take() {
            job.abort.abort();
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
        self.catalog = new_catalog;

        // Keep active selection aligned with fresh availability/labels.
        if let Some(updated) = self
            .catalog
            .iter()
            .find(|e| e.provider == self.active.provider && e.id == self.active.id && e.kind == self.active.kind)
        {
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

    // Collect from newest backwards so recent context always survives truncation.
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

fn spawn_catalog_refresh(config: RegistryConfig, tx: mpsc::UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let fresh = refresh_catalog(&config).await;
        let _ = tx.send(AppEvent::CatalogUpdated(fresh));
    });
}

fn enter_terminal() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn leave_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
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

    // Kick off non-blocking background discovery of agy models/agents, ollama models, etc.
    spawn_catalog_refresh(app.config.clone(), tx.clone());

    loop {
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
                            Overlay::Help => {}
                        }
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('q'))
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
                    Event::Mouse(mouse) if app.overlay == Overlay::None => {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => {
                                app.auto_scroll = false;
                                app.scroll = app.scroll.saturating_sub(3);
                            }
                            MouseEventKind::ScrollDown => {
                                let next = app.scroll.saturating_add(3).min(app.max_scroll);
                                app.scroll = next;
                                if next >= app.max_scroll {
                                    app.auto_scroll = true;
                                }
                            }
                            _ => {}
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

fn send_message(app: &mut AppState, prompt: String, tx: &mpsc::UnboundedSender<AppEvent>) {
    let provider = app.active.provider.clone();
    let Some(spec) = app.config.agents.get(&provider).cloned() else {
        app.set_toast("No active agent configured. Use /agent");
        return;
    };
    if !spec.is_available() {
        app.set_toast(format!("`{}` not found on PATH. Use /agent to switch.", spec.command));
        return;
    }

    // Cancel any in-flight request before starting the next turn.
    app.cancel_running();

    let contextual_prompt = build_contextual_prompt(&app.messages, &prompt, MAX_CONTEXT_CHARS);
    let model = app.active.model_arg().map(|s| s.to_string());
    let agent_id = app.active.agent_arg().map(|s| s.to_string());
    let model_label = if app.active.kind == EntryKind::Agent {
        format!("@{}", app.active.label)
    } else {
        app.active.label.clone()
    };

    app.messages.push(ChatMessage {
        role: MsgRole::User,
        provider: provider.clone(),
        model_label: model_label.clone(),
        content: prompt,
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
    let handle = tokio::spawn(async move {
        let opts = RunOptions {
            timeout,
            model,
            agent_id,
            ..Default::default()
        };
        if let Err(err) = run_agent(&provider, &spec, &contextual_prompt, &opts, Some(stx.clone())).await {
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

/// Returns `Ok(true)` if the terminal event stream must be recreated (after `/tty`).
fn handle_submit(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    tx: &mpsc::UnboundedSender<AppEvent>,
) -> Result<bool> {
    let raw = std::mem::take(&mut app.input);
    app.cursor = 0;
    app.history_idx = None;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }

    // Handle slash commands (and `\agent` alias if user literally types backslash)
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
            "/new" | "/reset" => {
                app.cancel_running();
                app.messages.clear();
                app.scroll = 0;
                app.max_scroll = 0;
                app.auto_scroll = true;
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
                    app.catalog_refreshing = true;
                    app.set_toast("Reloading config & provider models...");
                    spawn_catalog_refresh(app.config.clone(), tx.clone());
                }
                return Ok(false);
            }
            "/help" => {
                app.overlay = Overlay::Help;
                return Ok(false);
            }
            _ => {
                // Unknown slash command falls through as toast so it doesn't silently waste an LLM call
                app.set_toast(format!("Unknown command: {cmd} (try /agent or /help)"));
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
    // Shift+Enter or Alt+Enter inserts newline
    if code == KeyCode::Enter
        && (modifiers.contains(KeyModifiers::SHIFT) || modifiers.contains(KeyModifiers::ALT))
    {
        app.insert_char('\n');
        return Ok(false);
    }

    match code {
        KeyCode::F(1) => app.overlay = Overlay::Help,
        KeyCode::F(2) => app.open_agent_picker(""),
        KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.open_agent_picker("");
        }
        KeyCode::Esc => {
            app.cancel_running();
        }
        KeyCode::Tab => {
            let matches = app.slash_matches();
            if let Some(first) = matches.first() {
                app.input = first.cmd.to_string();
                app.cursor = app.input.len();
            }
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
            app.messages.clear();
            app.scroll = 0;
            app.max_scroll = 0;
            app.auto_scroll = true;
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
fn render_inline(text: &str, base: Style) -> Vec<Span<'static>> {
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
                base.add_modifier(Modifier::BOLD).fg(Color::White)
            } else {
                Style::default().fg(TEAL).bg(BG_SURFACE)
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

fn render_markdown_body(body: &str) -> Vec<Line<'static>> {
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
            lines.push(Line::from(Span::styled(label, Style::default().fg(MUTED))));
            continue;
        }
        if in_code {
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(MUTED)),
                Span::styled(raw.to_string(), Style::default().fg(TEAL)),
            ]));
            continue;
        }

        let trimmed = raw.trim_start();
        if trimmed.starts_with("### ") || trimmed.starts_with("## ") || trimmed.starts_with("# ") {
            let heading = trimmed.trim_start_matches('#').trim_start();
            lines.push(Line::from(Span::styled(
                heading.to_string(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )));
        } else if let Some(quote) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(MUTED))];
            spans.extend(render_inline(
                quote,
                Style::default()
                    .fg(TEXT_DIM)
                    .add_modifier(Modifier::ITALIC),
            ));
            lines.push(Line::from(spans));
        } else if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent = raw.len() - trimmed.len();
            let mut spans = vec![
                Span::raw(" ".repeat(indent)),
                Span::styled("• ", Style::default().fg(ACCENT)),
            ];
            spans.extend(render_inline(item, Style::default().fg(TEXT)));
            lines.push(Line::from(spans));
        } else {
            lines.push(Line::from(render_inline(raw, Style::default().fg(TEXT))));
        }
    }
    lines
}

fn build_message_lines(app: &AppState) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let spinner_frame = SPINNER[app.tick_count % SPINNER.len()];

    for (idx, msg) in app.messages.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::default());
        }
        match msg.role {
            MsgRole::User => {
                for (li, part) in msg.content.split('\n').enumerate() {
                    let prefix = if li == 0 { "▌ You  " } else { "▌      " };
                    lines.push(Line::from(vec![
                        Span::styled(
                            prefix.to_string(),
                            Style::default().fg(LAVENDER).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            part.to_string(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
            }
            MsgRole::Assistant => {
                let mut hdr = vec![
                    Span::styled(
                        if msg.streaming {
                            format!("{spinner_frame} ")
                        } else {
                            "◆ ".to_string()
                        },
                        Style::default().fg(if msg.streaming { AMBER } else { ACCENT }),
                    ),
                    Span::styled(
                        format!("{} · {}", msg.provider, msg.model_label),
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    ),
                ];
                if msg.streaming {
                    if let Some(job) = &app.running
                        && job.msg_index == idx
                    {
                        hdr.push(Span::styled(
                            format!("  {}", fmt_duration(job.started_at.elapsed().as_millis())),
                            Style::default().fg(AMBER),
                        ));
                    }
                } else if let Some(ms) = msg.duration_ms {
                    let ok = msg.exit_code.unwrap_or(0) == 0;
                    hdr.push(Span::styled(
                        if ok {
                            format!("  {}", fmt_duration(ms))
                        } else {
                            format!("  exit {} · {}", msg.exit_code.unwrap_or(1), fmt_duration(ms))
                        },
                        Style::default().fg(if ok { GREEN } else { RED }),
                    ));
                }
                lines.push(Line::from(hdr));

                if !msg.content.is_empty() {
                    lines.extend(render_markdown_body(&msg.content));
                } else if msg.streaming {
                    lines.push(Line::from(Span::styled(
                        "  thinking...",
                        Style::default().fg(MUTED).add_modifier(Modifier::ITALIC),
                    )));
                }

                if !msg.stderr.is_empty() {
                    for line in msg.stderr.split('\n') {
                        lines.push(Line::from(Span::styled(
                            format!("! {line}"),
                            Style::default().fg(RED),
                        )));
                    }
                }
            }
            MsgRole::System => {
                lines.push(Line::from(Span::styled(
                    format!("  ── {} ──", msg.content),
                    Style::default().fg(MUTED).add_modifier(Modifier::ITALIC),
                )));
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
    let slash_height = slash_matches.len().min(6) as u16;

    let inner_prompt_w = area.width.saturating_sub(2) as usize;
    let (wrapped_input, cursor_row, cursor_col) =
        wrap_input(&app.input, app.cursor, inner_prompt_w.max(1));
    let prompt_lines_height = wrapped_input.len().clamp(1, 5) as u16;

    let mut constraints = vec![
        Constraint::Length(1), // Minimal Antigravity-style header
        Constraint::Length(1), // Hairline divider
        Constraint::Min(6),    // Full-width unified conversation
    ];
    if slash_height > 0 {
        constraints.push(Constraint::Length(slash_height + 2)); // Slash command popup
    }
    constraints.push(Constraint::Length(prompt_lines_height + 2)); // Always-ready prompt box
    constraints.push(Constraint::Length(1)); // Minimal footer

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let header_rect = root[0];
    let div_rect = root[1];
    let chat_rect = root[2];
    let (slash_rect, prompt_rect, footer_rect) = if slash_height > 0 {
        (Some(root[3]), root[4], root[5])
    } else {
        (None, root[3], root[4])
    };

    draw_header(f, app, header_rect, div_rect);
    draw_chat(f, app, chat_rect);

    if let Some(s_rect) = slash_rect {
        draw_slash_popup(f, &slash_matches, s_rect);
    }

    draw_prompt_box(f, app, prompt_rect, &wrapped_input, cursor_row, cursor_col);
    draw_footer(f, app, footer_rect);

    match app.overlay {
        Overlay::AgentPicker => draw_agent_picker(f, app, area),
        Overlay::Attach => draw_attach_modal(f, app, area),
        Overlay::Help => draw_help_modal(f, area),
        Overlay::None => {}
    }
}

fn draw_header(f: &mut ratatui::Frame, app: &AppState, header: Rect, divider: Rect) {
    let left_label = " ◆ agentctl";
    let turns = app.context_turns();
    let active_dot = if app.running.is_some() {
        SPINNER[app.tick_count % SPINNER.len()]
    } else if app.active.available {
        "●"
    } else {
        "○"
    };
    let dot_color = if app.running.is_some() {
        AMBER
    } else if app.active.available {
        GREEN
    } else {
        MUTED
    };

    let sync_tag = if app.catalog_refreshing {
        format!("  {} syncing models", SPINNER[app.tick_count % SPINNER.len()])
    } else {
        String::new()
    };

    let right_text = format!(
        "{} {}{sync_tag}  ",
        app.active.display_title(),
        if turns > 0 {
            format!("· ctx {turns}")
        } else {
            format!("· {} ready", app.available_provider_count())
        }
    );

    let pad = header
        .width
        .saturating_sub((left_label.chars().count() + 2 + right_text.chars().count()) as u16);

    let line = Line::from(vec![
        Span::styled(
            left_label,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(pad as usize)),
        Span::styled(format!("{active_dot} "), Style::default().fg(dot_color)),
        Span::styled(right_text, Style::default().fg(TEXT_DIM)),
    ]);
    f.render_widget(Paragraph::new(line), header);

    let rule = "─".repeat(divider.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(rule, Style::default().fg(BG_SURFACE))),
        divider,
    );
}

fn draw_chat(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    if app.messages.is_empty() {
        let ready = app.available_provider_count();
        let welcome = vec![
            Line::default(),
            Line::from(Span::styled(
                "  ◆ agentctl",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!(
                    "  Unified multi-agent conversation · {ready} provider(s) ready · {} model(s) discovered",
                    app.catalog.len()
                ),
                Style::default().fg(TEXT_DIM),
            )),
            Line::default(),
            Line::from(vec![
                Span::styled("  Active: ", Style::default().fg(MUTED)),
                Span::styled(
                    app.active.display_title(),
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::default(),
            Line::from(vec![
                Span::styled("  Type ", Style::default().fg(MUTED)),
                Span::styled("/agent", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled(
                    " to switch across all logged-in providers & models while keeping full context.",
                    Style::default().fg(MUTED),
                ),
            ]),
        ];
        f.render_widget(Paragraph::new(welcome).wrap(Wrap { trim: false }), area);
        app.max_scroll = 0;
        app.scroll = 0;
        return;
    }

    let lines = build_message_lines(app);
    let inner_width = area.width.saturating_sub(2) as usize;
    let inner_height = area.height as usize;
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

    if max_scroll > 0 {
        let mut sb_state = ScrollbarState::new(max_scroll).position(effective_scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("█")
            .track_style(Style::default().fg(BG_SURFACE))
            .thumb_style(Style::default().fg(MUTED));
        f.render_stateful_widget(scrollbar, area, &mut sb_state);
    }
}

fn draw_slash_popup(f: &mut ratatui::Frame, matches: &[&SlashCmd], area: Rect) {
    let rows: Vec<Line> = matches
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, s)| {
            let bg = if i == 0 { BG_SELECT } else { Color::Reset };
            Line::from(vec![
                Span::styled(
                    format!(" {:<10}", s.cmd),
                    Style::default()
                        .fg(ACCENT)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {}", s.desc), Style::default().fg(TEXT_DIM).bg(bg)),
            ])
        })
        .collect();

    let popup = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED))
            .title(Span::styled(" commands ", Style::default().fg(TEXT_DIM))),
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
    let visible_rows = area.height.saturating_sub(2) as usize;
    let start_row = if cursor_row >= visible_rows {
        cursor_row - visible_rows + 1
    } else {
        0
    };

    let display_lines: Vec<Line> = if app.input.is_empty() {
        vec![Line::from(Span::styled(
            format!(
                "Message {} · or type /agent to switch...",
                app.active.display_title()
            ),
            Style::default().fg(MUTED),
        ))]
    } else {
        wrapped
            .iter()
            .skip(start_row)
            .take(visible_rows)
            .map(|l| Line::from(Span::styled(l.as_str(), Style::default().fg(Color::White))))
            .collect()
    };

    let border_color = if app.overlay == Overlay::None {
        ACCENT
    } else {
        MUTED
    };

    let input_box = Paragraph::new(display_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .title(Span::styled(
                format!(" > {} ", app.active.display_title()),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(input_box, area);

    if app.overlay == Overlay::None {
        let max_x = area.x + area.width.saturating_sub(2);
        let cx = (area.x + 1 + cursor_col as u16).min(max_x);
        let cy = area.y + 1 + (cursor_row.saturating_sub(start_row)) as u16;
        f.set_cursor_position(Position::new(cx, cy));
    }
}

fn draw_footer(f: &mut ratatui::Frame, app: &AppState, area: Rect) {
    if let Some(toast) = app.active_toast() {
        let bar = Paragraph::new(Line::from(Span::styled(
            format!(" {toast}"),
            Style::default().fg(AMBER),
        )));
        f.render_widget(bar, area);
        return;
    }

    let k = Style::default().fg(TEXT_DIM).add_modifier(Modifier::BOLD);
    let d = Style::default().fg(MUTED);
    let esc_label = if app.running.is_some() { "cancel" } else { "idle" };

    let line = Line::from(vec![
        Span::styled(" /agent", k),
        Span::styled(" switch  ", d),
        Span::styled("/new", k),
        Span::styled(" reset ctx  ", d),
        Span::styled("Ctrl+O", k),
        Span::styled(" tty  ", d),
        Span::styled("Esc", k),
        Span::styled(format!(" {esc_label}  "), d),
        Span::styled("F1", k),
        Span::styled(" help  ", d),
        Span::styled("Ctrl+Q", k),
        Span::styled(" quit", d),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

fn draw_agent_picker(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    let w = 74.min(area.width.saturating_sub(4));
    let h = 22.min(area.height.saturating_sub(4));
    let popup = centered_rect(w, h, area);
    f.render_widget(Clear, popup);

    let title_suffix = if app.catalog_refreshing {
        format!(" {} refreshing... ", SPINNER[app.tick_count % SPINNER.len()])
    } else {
        " Ctrl+R refresh · Esc close ".to_string()
    };

    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(
            " Select Agent / Model ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(title_suffix, Style::default().fg(MUTED)));
    f.render_widget(outer, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Search input
            Constraint::Length(1), // Divider
            Constraint::Min(3),    // Grouped list
        ])
        .split(inner);

    let search_line = if app.picker_query.is_empty() {
        Line::from(vec![
            Span::styled(" ⌕ ", Style::default().fg(ACCENT)),
            Span::styled("Type to filter providers or models...", Style::default().fg(MUTED)),
        ])
    } else {
        Line::from(vec![
            Span::styled(" ⌕ ", Style::default().fg(ACCENT)),
            Span::styled(app.picker_query.as_str(), Style::default().fg(Color::White)),
        ])
    };
    f.render_widget(Paragraph::new(search_line), sections[0]);
    f.render_widget(
        Paragraph::new(Span::styled(
            "─".repeat(sections[1].width as usize),
            Style::default().fg(BG_SURFACE),
        )),
        sections[1],
    );

    let rows = app.build_picker_rows();
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "  No matching agents or models.",
                Style::default().fg(MUTED),
            )),
            sections[2],
        );
    } else {
        let mut selectable_counter = 0usize;
        let mut selected_row_idx = 0usize;
        let mut rendered: Vec<Line> = Vec::new();

        for row in rows {
            match row {
                PickerRow::Header {
                    provider,
                    available,
                    count,
                } => {
                    let dot = if available { "●" } else { "○" };
                    let color = if available { GREEN } else { MUTED };
                    let status = if available { "ready" } else { "not installed" };
                    rendered.push(Line::from(vec![
                        Span::styled(format!(" {dot} "), Style::default().fg(color)),
                        Span::styled(
                            provider,
                            Style::default()
                                .fg(if available { Color::White } else { MUTED })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("  ({count} · {status})"),
                            Style::default().fg(MUTED),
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

                    let bg = if is_cursor { BG_SELECT } else { Color::Reset };
                    let marker = if is_active { "✓ " } else { "  " };
                    let kind_tag = match entry.kind {
                        EntryKind::Agent => "@agent ",
                        EntryKind::Default => "",
                        EntryKind::Model => "",
                    };
                    let id_hint = entry
                        .id
                        .as_deref()
                        .filter(|id| *id != entry.label.as_str())
                        .map(|id| format!("  {id}"))
                        .unwrap_or_default();

                    let fg = if !entry.available {
                        MUTED
                    } else if is_cursor {
                        Color::White
                    } else {
                        TEXT
                    };

                    rendered.push(Line::from(vec![
                        Span::styled(format!("   {marker}"), Style::default().fg(GREEN).bg(bg)),
                        Span::styled(kind_tag, Style::default().fg(LAVENDER).bg(bg)),
                        Span::styled(
                            entry.label.clone(),
                            Style::default()
                                .fg(fg)
                                .bg(bg)
                                .add_modifier(if is_cursor { Modifier::BOLD } else { Modifier::empty() }),
                        ),
                        Span::styled(id_hint, Style::default().fg(MUTED).bg(bg)),
                    ]));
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

fn draw_attach_modal(f: &mut ratatui::Frame, app: &AppState, area: Rect) {
    let popup = centered_rect(64, 5, area);
    f.render_widget(Clear, popup);
    let text = if app.attach_input.is_empty() {
        Line::from(Span::styled(
            "e.g. mybot=python3 bot.py --fast",
            Style::default().fg(MUTED),
        ))
    } else {
        Line::from(Span::styled(
            app.attach_input.as_str(),
            Style::default().fg(Color::White),
        ))
    };
    let modal = Paragraph::new(vec![
        text,
        Line::from(Span::styled(
            "Enter: save & switch · Esc: cancel",
            Style::default().fg(MUTED),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(AMBER))
            .title(Span::styled(
                " Attach Agent (name=command [args...]) ",
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(modal, popup);
    let max_x = popup.x + popup.width.saturating_sub(2);
    let col = app.attach_input[..app.attach_cursor].chars().count() as u16;
    f.set_cursor_position(Position::new((popup.x + 1 + col).min(max_x), popup.y + 1));
}

fn draw_help_modal(f: &mut ratatui::Frame, area: Rect) {
    let popup = centered_rect(62, 16, area);
    f.render_widget(Clear, popup);
    let k = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let d = Style::default().fg(TEXT);
    let rows = vec![
        Line::from(vec![Span::styled("  /agent (Ctrl+P)  ", k), Span::styled("Search & switch provider / model", d)]),
        Line::from(vec![Span::styled("  /new (Ctrl+N)    ", k), Span::styled("Start fresh conversation (reset context)", d)]),
        Line::from(vec![Span::styled("  /clear (Ctrl+L)  ", k), Span::styled("Clear conversation view", d)]),
        Line::from(vec![Span::styled("  /attach          ", k), Span::styled("Attach custom CLI agent", d)]),
        Line::from(vec![Span::styled("  /tty (Ctrl+O)    ", k), Span::styled("Drop into active provider native TTY", d)]),
        Line::from(vec![Span::styled("  /reload (Ctrl+R) ", k), Span::styled("Reload config & rediscover models", d)]),
        Line::from(vec![Span::styled("  Enter            ", k), Span::styled("Send message with full context", d)]),
        Line::from(vec![Span::styled("  Shift/Alt+Enter  ", k), Span::styled("Insert newline in prompt", d)]),
        Line::from(vec![Span::styled("  Up / Down        ", k), Span::styled("Prompt history", d)]),
        Line::from(vec![Span::styled("  PgUp/PgDn/Wheel  ", k), Span::styled("Scroll conversation", d)]),
        Line::from(vec![Span::styled("  Esc              ", k), Span::styled("Cancel running turn / close popup", d)]),
        Line::from(vec![Span::styled("  Ctrl+Q / Ctrl+C  ", k), Span::styled("Quit agentctl", d)]),
        Line::default(),
        Line::from(Span::styled("  Press Esc or F1 to close", Style::default().fg(MUTED))),
    ];
    let modal = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                " agentctl help ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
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
        app.insert_str("\\ag");
        assert_eq!(app.slash_matches()[0].cmd, "/agent");
    }
}
