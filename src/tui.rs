use crate::config::{AgentSpec, PromptMode, RegistryConfig};
use crate::runner::{RunOptions, RunResult, StreamEvent, exec_interactive, run_agent};
use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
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

// Tokyo Night inspired palette
const ACCENT: Color = Color::Rgb(125, 207, 255);
const GREEN: Color = Color::Rgb(158, 206, 106);
const AMBER: Color = Color::Rgb(224, 175, 104);
const RED: Color = Color::Rgb(247, 118, 142);
const LAVENDER: Color = Color::Rgb(187, 154, 247);
const TEAL: Color = Color::Rgb(115, 218, 202);
const MUTED: Color = Color::Rgb(86, 95, 137);
const TEXT: Color = Color::Rgb(192, 202, 245);
const TEXT_DIM: Color = Color::Rgb(130, 140, 180);
const BG_ACTIVE: Color = Color::Rgb(26, 27, 38);
const BG_SURFACE: Color = Color::Rgb(36, 40, 59);

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum LogKind {
    Prompt,
    Stdout,
    Stderr,
    System,
}

#[derive(Debug, Clone)]
struct LogEntry {
    kind: LogKind,
    text: String,
}

struct RunningJob {
    started_at: Instant,
    abort: AbortHandle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Overlay {
    None,
    Attach,
    Help,
}

struct AppState {
    config: RegistryConfig,
    agent_names: Vec<String>,
    selected: usize,
    logs: BTreeMap<String, Vec<LogEntry>>,
    running: BTreeMap<String, RunningJob>,
    last_status: BTreeMap<String, (i32, u128)>,
    input: String,
    cursor: usize, // byte index in `input`
    history: Vec<String>,
    history_idx: Option<usize>,
    overlay: Overlay,
    attach_input: String,
    attach_cursor: usize,
    split_view: bool,
    scroll: usize,
    max_scroll: usize,
    auto_scroll: bool,
    status_msg: String,
    status_until: Option<Instant>,
    pill_rects: Vec<(Rect, usize)>,
    output_area: Rect,
    tick_count: usize,
}

impl AppState {
    fn new(config: RegistryConfig) -> Self {
        let agent_names = sorted_agent_names(&config);
        let mut logs = BTreeMap::new();
        for name in &agent_names {
            let spec = &config.agents[name];
            let status = if spec.is_available() {
                format!("Ready: `{}` ({})", name, spec.command)
            } else {
                format!("Missing binary: `{}` (install or attach another)", spec.command)
            };
            logs.insert(
                name.clone(),
                vec![LogEntry {
                    kind: LogKind::System,
                    text: status,
                }],
            );
        }

        let selected = agent_names
            .iter()
            .position(|n| config.agents[n].is_available())
            .unwrap_or(0);

        Self {
            config,
            agent_names,
            selected,
            logs,
            running: BTreeMap::new(),
            last_status: BTreeMap::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            overlay: Overlay::None,
            attach_input: String::new(),
            attach_cursor: 0,
            split_view: false,
            scroll: 0,
            max_scroll: 0,
            auto_scroll: true,
            status_msg: String::new(),
            status_until: None,
            pill_rects: Vec::new(),
            output_area: Rect::default(),
            tick_count: 0,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn active_toast(&self) -> Option<&str> {
        if let Some(until) = self.status_until
            && Instant::now() < until
        {
            return Some(&self.status_msg);
        }
        None
    }

    fn selected_name(&self) -> Option<&str> {
        self.agent_names.get(self.selected).map(|s| s.as_str())
    }

    fn ready_agent_names(&self) -> Vec<String> {
        self.agent_names
            .iter()
            .filter(|n| {
                self.config
                    .agents
                    .get(*n)
                    .is_some_and(|s| s.is_available())
            })
            .cloned()
            .collect()
    }

    fn next_agent(&mut self) {
        if !self.agent_names.is_empty() {
            self.selected = (self.selected + 1) % self.agent_names.len();
            self.auto_scroll = true;
        }
    }

    fn prev_agent(&mut self) {
        if !self.agent_names.is_empty() {
            self.selected = if self.selected == 0 {
                self.agent_names.len() - 1
            } else {
                self.selected - 1
            };
            self.auto_scroll = true;
        }
    }

    fn select_index(&mut self, idx: usize) {
        if idx < self.agent_names.len() {
            self.selected = idx;
            self.auto_scroll = true;
        }
    }

    fn push_log(&mut self, agent: &str, kind: LogKind, text: String) {
        self.logs
            .entry(agent.to_string())
            .or_default()
            .push(LogEntry { kind, text });
    }

    fn refresh_names(&mut self, focus: Option<&str>) {
        let prev = focus
            .map(|s| s.to_string())
            .or_else(|| self.selected_name().map(|s| s.to_string()));
        self.agent_names = sorted_agent_names(&self.config);
        for name in &self.agent_names {
            self.logs.entry(name.clone()).or_default();
        }
        if let Some(p) = prev
            && let Some(idx) = self.agent_names.iter().position(|n| n == &p)
        {
            self.selected = idx;
            return;
        }
        if self.selected >= self.agent_names.len() {
            self.selected = self.agent_names.len().saturating_sub(1);
        }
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

    fn mention_query(&self) -> Option<&str> {
        let before = &self.input[..self.cursor];
        let rest = before.strip_prefix('@')?;
        if rest.contains(char::is_whitespace) {
            return None;
        }
        Some(rest)
    }

    fn mention_matches(&self) -> Vec<String> {
        let Some(query) = self.mention_query() else {
            return Vec::new();
        };
        let q = query.to_lowercase();
        let mut out = Vec::new();
        if "all".starts_with(&q) {
            out.push("all".to_string());
        }
        for name in &self.agent_names {
            if name.to_lowercase().starts_with(&q) {
                out.push(name.clone());
            }
        }
        out
    }

    fn complete_mention(&mut self) -> bool {
        let matches = self.mention_matches();
        if let Some(first) = matches.first() {
            let replacement = format!("@{first} ");
            self.input.drain(..self.cursor);
            self.input.insert_str(0, &replacement);
            self.cursor = replacement.len();
            return true;
        }
        false
    }

    fn cancel_selected(&mut self) -> bool {
        let Some(name) = self.selected_name().map(|s| s.to_string()) else {
            return false;
        };
        if let Some(job) = self.running.remove(&name) {
            job.abort.abort();
            let elapsed = job.started_at.elapsed().as_millis();
            self.last_status.insert(name.clone(), (130, elapsed));
            self.push_log(
                &name,
                LogKind::System,
                format!("[cancelled after {}ms]", elapsed),
            );
            self.set_toast(format!("Cancelled '{name}'"));
            return true;
        }
        false
    }
}

/// Put ready agents first (alphabetical within each group).
fn sorted_agent_names(config: &RegistryConfig) -> Vec<String> {
    let mut ready = Vec::new();
    let mut missing = Vec::new();
    for (name, spec) in &config.agents {
        if spec.is_available() {
            ready.push(name.clone());
        } else {
            missing.push(name.clone());
        }
    }
    ready.extend(missing);
    ready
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
    let (tx, mut rx) = mpsc::unbounded_channel::<StreamEvent>();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(80));

    loop {
        terminal.draw(|f| draw_ui(f, &mut app))?;

        tokio::select! {
            _ = tick.tick() => {
                if !app.running.is_empty() {
                    app.tick_count = app.tick_count.wrapping_add(1);
                }
            }
            Some(ev) = rx.recv() => {
                handle_stream_event(&mut app, ev);
            }
            Some(Ok(ev)) = events.next() => {
                match ev {
                    Event::Paste(text) => {
                        if app.overlay == Overlay::Attach {
                            let single = text.replace(['\r', '\n'], " ");
                            app.attach_input.insert_str(app.attach_cursor, &single);
                            app.attach_cursor += single.len();
                        } else if app.overlay == Overlay::None {
                            app.insert_str(&text);
                        }
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('q'))
                        {
                            // Abort running jobs cleanly on quit
                            for (_, job) in std::mem::take(&mut app.running) {
                                job.abort.abort();
                            }
                            break;
                        }
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('o')
                            && app.overlay == Overlay::None
                        {
                            if let Some(name) = app.selected_name().map(|s| s.to_string())
                                && let Some(spec) = app.config.agents.get(&name).cloned()
                            {
                                if spec.is_available() {
                                    let _ = leave_terminal(terminal);
                                    let res = exec_interactive(&name, &spec, None, &[]);
                                    *terminal = enter_terminal()?;
                                    // Recreate event stream after terminal restore
                                    events = EventStream::new();
                                    match res {
                                        Ok(code) => {
                                            app.set_toast(format!("Returned from '{name}' (exit {code})"));
                                        }
                                        Err(err) => {
                                            app.push_log(&name, LogKind::Stderr, format!("exec error: {err:#}"));
                                        }
                                    }
                                    continue;
                                } else {
                                    app.set_toast(format!("'{name}' binary not found on PATH"));
                                }
                            }
                            continue;
                        }
                        match app.overlay {
                            Overlay::Attach => handle_attach_key(&mut app, key.code),
                            Overlay::Help => {
                                if matches!(key.code, KeyCode::Esc | KeyCode::F(1) | KeyCode::Enter | KeyCode::Char('q')) {
                                    app.overlay = Overlay::None;
                                }
                            }
                            Overlay::None => handle_key(&mut app, key.code, key.modifiers, &tx),
                        }
                    }
                    Event::Mouse(mouse) if app.overlay == Overlay::None => {
                        match mouse.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                let col = mouse.column;
                                let row = mouse.row;
                                if let Some((_, idx)) = app.pill_rects.iter().find(|(r, _)| {
                                    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
                                }) {
                                    app.select_index(*idx);
                                }
                            }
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

fn handle_stream_event(app: &mut AppState, ev: StreamEvent) {
    match ev {
        StreamEvent::StdoutLine { agent, line } => {
            app.push_log(&agent, LogKind::Stdout, line);
        }
        StreamEvent::StderrLine { agent, line } => {
            app.push_log(&agent, LogKind::Stderr, line);
        }
        StreamEvent::Finished(res) => {
            app.running.remove(&res.agent);
            app.last_status
                .insert(res.agent.clone(), (res.exit_code, res.duration_ms));
            let tag = if res.timed_out {
                format!("[timeout after {}]", fmt_duration(res.duration_ms))
            } else {
                format!("[exit {} · {}]", res.exit_code, fmt_duration(res.duration_ms))
            };
            app.push_log(&res.agent, LogKind::System, tag);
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

fn spawn_prompt(
    app: &mut AppState,
    agent_name: String,
    spec: AgentSpec,
    prompt: String,
    tx: mpsc::UnboundedSender<StreamEvent>,
) {
    // Cancel previous run on same agent if still running
    if let Some(prev) = app.running.remove(&agent_name) {
        prev.abort.abort();
        app.push_log(&agent_name, LogKind::System, "[previous run cancelled]".into());
    }

    app.push_log(&agent_name, LogKind::Prompt, prompt.clone());
    let timeout = Duration::from_secs(app.config.timeout_secs);
    let agent_task = agent_name.clone();
    let handle = tokio::spawn(async move {
        let opts = RunOptions {
            timeout,
            ..Default::default()
        };
        if let Err(err) = run_agent(&agent_task, &spec, &prompt, &opts, Some(tx.clone())).await {
            let _ = tx.send(StreamEvent::StderrLine {
                agent: agent_task.clone(),
                line: format!("error: {err:#}"),
            });
            let _ = tx.send(StreamEvent::Finished(RunResult {
                agent: agent_task,
                command: spec.command,
                exit_code: 1,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                timed_out: false,
            }));
        }
    });
    app.running.insert(
        agent_name,
        RunningJob {
            started_at: Instant::now(),
            abort: handle.abort_handle(),
        },
    );
}

fn send_to_all_ready(app: &mut AppState, prompt: String, tx: &mpsc::UnboundedSender<StreamEvent>) {
    let targets: Vec<(String, AgentSpec)> = app
        .ready_agent_names()
        .into_iter()
        .map(|n| (n.clone(), app.config.agents[&n].clone()))
        .collect();
    let count = targets.len();
    if count == 0 {
        app.set_toast("No ready agents found on PATH");
        return;
    }
    for (name, spec) in targets {
        spawn_prompt(app, name, spec, prompt.clone(), tx.clone());
    }
    if count > 1 {
        app.split_view = true;
    }
    app.auto_scroll = true;
    app.set_toast(format!("Broadcasted to {count} ready agents"));
}

fn submit_prompt(app: &mut AppState, tx: &mpsc::UnboundedSender<StreamEvent>) {
    let raw = std::mem::take(&mut app.input);
    app.cursor = 0;
    app.history_idx = None;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if app.history.last().map(|s| s.as_str()) != Some(raw.as_str()) {
        app.history.push(raw.clone());
    }

    // Inline @agent or @all routing
    if let Some(rest) = trimmed.strip_prefix('@')
        && let Some((target, body)) = rest.split_once(char::is_whitespace)
    {
        let body = body.trim().to_string();
        if !body.is_empty() {
            if target == "all" {
                send_to_all_ready(app, body, tx);
                return;
            }
            if let Some(idx) = app.agent_names.iter().position(|n| n == target) {
                app.select_index(idx);
                app.split_view = false;
                let spec = app.config.agents[target].clone();
                if spec.is_available() {
                    spawn_prompt(app, target.to_string(), spec, body, tx.clone());
                    app.auto_scroll = true;
                } else {
                    app.push_log(
                        target,
                        LogKind::Stderr,
                        format!("command `{}` not found on PATH", spec.command),
                    );
                }
                return;
            }
        }
    }

    if let Some(name) = app.selected_name().map(|s| s.to_string())
        && let Some(spec) = app.config.agents.get(&name).cloned()
    {
        if !spec.is_available() {
            app.push_log(
                &name,
                LogKind::Stderr,
                format!("command `{}` not found on PATH", spec.command),
            );
        } else {
            spawn_prompt(app, name, spec, trimmed.to_string(), tx.clone());
            app.auto_scroll = true;
        }
    }
}

fn handle_key(
    app: &mut AppState,
    code: KeyCode,
    modifiers: KeyModifiers,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) {
    // Quick number jump with Alt+1..9
    if modifiers.contains(KeyModifiers::ALT)
        && let KeyCode::Char(c) = code
        && let Some(digit) = c.to_digit(10)
        && digit >= 1
    {
        app.select_index((digit - 1) as usize);
        return;
    }

    // Shift+Enter or Alt+Enter inserts newline
    if code == KeyCode::Enter
        && (modifiers.contains(KeyModifiers::SHIFT) || modifiers.contains(KeyModifiers::ALT))
    {
        app.insert_char('\n');
        return;
    }

    match code {
        KeyCode::F(1) => app.overlay = Overlay::Help,
        KeyCode::F(2) => {
            app.split_view = !app.split_view;
            app.auto_scroll = true;
        }
        KeyCode::Esc => {
            if !app.cancel_selected() && app.split_view {
                app.split_view = false;
            }
        }
        KeyCode::Tab => {
            if !app.complete_mention() {
                app.next_agent();
            }
        }
        KeyCode::BackTab => app.prev_agent(),
        KeyCode::Up if app.input.is_empty() => app.prev_agent(),
        KeyCode::Down if app.input.is_empty() => app.next_agent(),
        KeyCode::Up if !app.history.is_empty() => {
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

        // Actions
        KeyCode::Enter => submit_prompt(app, tx),
        KeyCode::Char('b') if modifiers.contains(KeyModifiers::CONTROL) => {
            let prompt = std::mem::take(&mut app.input);
            app.cursor = 0;
            app.history_idx = None;
            let trimmed = prompt.trim();
            if !trimmed.is_empty() {
                if app.history.last().map(|s| s.as_str()) != Some(prompt.as_str()) {
                    app.history.push(prompt.clone());
                }
                send_to_all_ready(app, trimmed.to_string(), tx);
            }
        }
        KeyCode::Char('v') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.split_view = !app.split_view;
            app.auto_scroll = true;
            app.set_toast(if app.split_view {
                "Split compare view ON"
            } else {
                "Single focus view ON"
            });
        }
        KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.attach_input.clear();
            app.attach_cursor = 0;
            app.overlay = Overlay::Attach;
        }
        KeyCode::Char('l') if modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(name) = app.selected_name().map(|s| s.to_string()) {
                app.logs.insert(name, Vec::new());
                app.scroll = 0;
                app.max_scroll = 0;
                app.auto_scroll = true;
            }
        }
        KeyCode::Char('r') if modifiers.contains(KeyModifiers::CONTROL) => {
            if let Ok(reloaded) = RegistryConfig::load() {
                app.config = reloaded;
                app.refresh_names(None);
                app.set_toast("Reloaded agents.toml");
            }
        }

        // Output scrolling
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

        // Editing keys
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
}

fn handle_attach_key(app: &mut AppState, code: KeyCode) {
    match code {
        KeyCode::Esc => {
            app.overlay = Overlay::None;
        }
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
                        workdir: None,
                        env: BTreeMap::new(),
                        description: Some("Custom attached agent".into()),
                        enabled: true,
                    };
                    let avail = spec.is_available();
                    app.config.attach(name.clone(), spec);
                    let _ = app.config.save();
                    app.refresh_names(Some(&name));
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

/// Format an agent's log entries into styled ratatui Lines with lightweight markdown.
fn build_log_lines(entries: &[LogEntry]) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut in_code = false;

    for (idx, e) in entries.iter().enumerate() {
        match e.kind {
            LogKind::Prompt => {
                in_code = false;
                if idx > 0 {
                    lines.push(Line::default());
                }
                for (li, part) in e.text.split('\n').enumerate() {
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
                lines.push(Line::default());
            }
            LogKind::Stdout => {
                let raw = e.text.as_str();
                if let Some(fence) = raw.trim_start().strip_prefix("```") {
                    in_code = !in_code;
                    let label = if in_code && !fence.trim().is_empty() {
                        format!("╭─ {} ", fence.trim())
                    } else if in_code {
                        "╭───".to_string()
                    } else {
                        "╰───".to_string()
                    };
                    lines.push(Line::from(Span::styled(
                        label,
                        Style::default().fg(MUTED),
                    )));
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
                if trimmed.starts_with("### ")
                    || trimmed.starts_with("## ")
                    || trimmed.starts_with("# ")
                {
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
            LogKind::Stderr => {
                lines.push(Line::from(Span::styled(
                    format!("! {}", e.text),
                    Style::default().fg(RED),
                )));
            }
            LogKind::System => {
                in_code = false;
                lines.push(Line::from(Span::styled(
                    e.text.clone(),
                    Style::default().fg(MUTED).add_modifier(Modifier::ITALIC),
                )));
            }
        }
    }
    lines
}

/// Approximate wrapped visual line count matching ratatui's `Wrap { trim: false }`.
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

/// Wrap prompt text by character count and return `(wrapped_lines, cursor_row, cursor_col)`.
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
    let mention_matches = app.mention_matches();
    let has_mentions = !mention_matches.is_empty() && app.overlay == Overlay::None;

    let inner_prompt_w = area.width.saturating_sub(2) as usize;
    let (wrapped_input, cursor_row, cursor_col) =
        wrap_input(&app.input, app.cursor, inner_prompt_w.max(1));
    let prompt_lines_height = wrapped_input.len().clamp(1, 5) as u16;

    let mut constraints = vec![
        Constraint::Length(3), // Top agent pills
        Constraint::Min(6),    // Output area (single or split)
    ];
    if has_mentions {
        constraints.push(Constraint::Length(1)); // @mention autocomplete strip
    }
    constraints.push(Constraint::Length(prompt_lines_height + 2)); // Dynamic prompt box
    constraints.push(Constraint::Length(1)); // Clean footer

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let top_rect = root[0];
    let output_rect = root[1];
    let (mention_rect, prompt_rect, footer_rect) = if has_mentions {
        (Some(root[2]), root[3], root[4])
    } else {
        (None, root[2], root[3])
    };
    app.output_area = output_rect;

    draw_top_bar(f, app, top_rect);

    if app.split_view {
        draw_split_output(f, app, output_rect);
    } else {
        draw_single_output(f, app, output_rect);
    }

    if let Some(m_rect) = mention_rect {
        let mut spans = vec![Span::styled(" route: ", Style::default().fg(MUTED))];
        for (i, m) in mention_matches.iter().enumerate() {
            let style = if i == 0 {
                Style::default()
                    .fg(BG_ACTIVE)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(TEXT_DIM)
            };
            spans.push(Span::styled(format!(" @{m} "), style));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(" (Tab to complete)", Style::default().fg(MUTED)));
        f.render_widget(Paragraph::new(Line::from(spans)), m_rect);
    }

    draw_prompt_box(f, app, prompt_rect, &wrapped_input, cursor_row, cursor_col);
    draw_footer(f, app, footer_rect);

    match app.overlay {
        Overlay::Attach => draw_attach_modal(f, app, area),
        Overlay::Help => draw_help_modal(f, area),
        Overlay::None => {}
    }
}

fn draw_top_bar(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    app.pill_rects.clear();
    let mut pill_spans: Vec<Span> = Vec::new();
    let mut cursor_x = area.x + 1;
    let pill_y = area.y + 1;
    let ready_count = app.ready_agent_names().len();
    let total = app.agent_names.len();

    for (idx, name) in app.agent_names.iter().enumerate() {
        let spec = &app.config.agents[name];
        let avail = spec.is_available();
        let is_sel = idx == app.selected;

        let label = if let Some(job) = app.running.get(name) {
            let frame = SPINNER[app.tick_count % SPINNER.len()];
            let secs = fmt_duration(job.started_at.elapsed().as_millis());
            format!(" {} {} {} {} ", idx + 1, frame, name, secs)
        } else {
            let dot = if avail { "●" } else { "○" };
            format!(" {} {} {} ", idx + 1, dot, name)
        };

        let width = label.chars().count() as u16;
        if cursor_x + width >= area.x + area.width.saturating_sub(1) {
            break;
        }
        app.pill_rects.push((
            Rect {
                x: cursor_x,
                y: pill_y,
                width,
                height: 1,
            },
            idx,
        ));
        cursor_x = cursor_x.saturating_add(width + 1);

        let style = if is_sel {
            Style::default()
                .fg(BG_ACTIVE)
                .bg(if app.running.contains_key(name) {
                    AMBER
                } else if avail {
                    ACCENT
                } else {
                    MUTED
                })
                .add_modifier(Modifier::BOLD)
        } else if app.running.contains_key(name) {
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD)
        } else if avail {
            Style::default().fg(TEXT)
        } else {
            Style::default().fg(MUTED)
        };

        pill_spans.push(Span::styled(label, style));
        pill_spans.push(Span::raw(" "));
    }

    let view_tag = if app.split_view { " [split]" } else { "" };
    let title = format!(" agentctl · {ready_count}/{total} ready{view_tag} ");
    let top_bar = Paragraph::new(Line::from(pill_spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED))
            .title(Span::styled(
                title,
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(top_bar, area);
}

fn agent_title_line(app: &AppState, name: &str) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!(" {name} "),
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
    )];

    if let Some(job) = app.running.get(name) {
        let frame = SPINNER[app.tick_count % SPINNER.len()];
        let elapsed = fmt_duration(job.started_at.elapsed().as_millis());
        spans.push(Span::styled(
            format!("{frame} {elapsed} "),
            Style::default().fg(AMBER),
        ));
    } else if let Some((code, ms)) = app.last_status.get(name) {
        let color = if *code == 0 { GREEN } else { RED };
        spans.push(Span::styled(
            format!("exit {code} · {} ", fmt_duration(*ms)),
            Style::default().fg(color),
        ));
    } else if let Some(spec) = app.config.agents.get(name) {
        if spec.is_available() {
            spans.push(Span::styled("ready ", Style::default().fg(GREEN)));
        } else {
            spans.push(Span::styled("missing ", Style::default().fg(MUTED)));
        }
    }

    Line::from(spans)
}

fn draw_single_output(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    let active_name = app.selected_name().unwrap_or("none").to_string();
    let entries = app
        .logs
        .get(&active_name)
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    let log_lines = build_log_lines(entries);

    let inner_width = area.width.saturating_sub(2) as usize;
    let inner_height = area.height.saturating_sub(2) as usize;
    let total_visual = count_wrapped_lines(&log_lines, inner_width);
    let max_scroll = total_visual.saturating_sub(inner_height);
    app.max_scroll = max_scroll;
    let effective_scroll = if app.auto_scroll {
        app.scroll = max_scroll;
        max_scroll
    } else {
        app.scroll = app.scroll.min(max_scroll);
        app.scroll
    };

    let border_color = if app.running.contains_key(&active_name) {
        AMBER
    } else {
        MUTED
    };

    let output = Paragraph::new(log_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_color))
                .title(agent_title_line(app, &active_name)),
        )
        .wrap(Wrap { trim: false })
        .scroll((effective_scroll.min(u16::MAX as usize) as u16, 0));
    f.render_widget(output, area);

    if max_scroll > 0 {
        let mut sb_state = ScrollbarState::new(max_scroll).position(effective_scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("█")
            .track_style(Style::default().fg(BG_SURFACE))
            .thumb_style(Style::default().fg(MUTED));
        f.render_stateful_widget(
            scrollbar,
            area.inner(ratatui::layout::Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut sb_state,
        );
    }
}

fn draw_split_output(f: &mut ratatui::Frame, app: &mut AppState, area: Rect) {
    let mut panes = app.ready_agent_names();
    if panes.is_empty() {
        draw_single_output(f, app, area);
        return;
    }
    if panes.len() > 4 {
        panes.truncate(4);
    }

    let constraints: Vec<Constraint> = panes
        .iter()
        .map(|_| Constraint::Ratio(1, panes.len() as u32))
        .collect();
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    let active_name = app.selected_name().unwrap_or("");
    for (pane_rect, name) in cols.iter().zip(panes.iter()) {
        let entries = app.logs.get(name).map(|v| v.as_slice()).unwrap_or(&[]);
        let log_lines = build_log_lines(entries);
        let inner_w = pane_rect.width.saturating_sub(2) as usize;
        let inner_h = pane_rect.height.saturating_sub(2) as usize;
        let total = count_wrapped_lines(&log_lines, inner_w);
        let scroll = total.saturating_sub(inner_h);

        let is_selected = name == active_name;
        let border_color = if app.running.contains_key(name) {
            AMBER
        } else if is_selected {
            ACCENT
        } else {
            MUTED
        };

        let widget = Paragraph::new(log_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(border_color))
                    .title(agent_title_line(app, name)),
            )
            .wrap(Wrap { trim: false })
            .scroll((scroll.min(u16::MAX as usize) as u16, 0));
        f.render_widget(widget, *pane_rect);
    }
}

fn draw_prompt_box(
    f: &mut ratatui::Frame,
    app: &AppState,
    area: Rect,
    wrapped: &[String],
    cursor_row: usize,
    cursor_col: usize,
) {
    let active_name = app.selected_name().unwrap_or("none");
    let visible_rows = area.height.saturating_sub(2) as usize;
    let start_row = if cursor_row >= visible_rows {
        cursor_row - visible_rows + 1
    } else {
        0
    };

    let display_lines: Vec<Line> = if app.input.is_empty() {
        vec![Line::from(Span::styled(
            format!("Ask {active_name}...  (or @all <prompt> to compare)"),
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
                format!(" > {active_name} "),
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
    let esc_label = if app
        .selected_name()
        .is_some_and(|n| app.running.contains_key(n))
    {
        "cancel"
    } else {
        "single"
    };

    let line = Line::from(vec![
        Span::styled(" Tab", k),
        Span::styled(" switch  ", d),
        Span::styled("Enter", k),
        Span::styled(" send  ", d),
        Span::styled("Ctrl+B", k),
        Span::styled(" all  ", d),
        Span::styled("Ctrl+V", k),
        Span::styled(" split  ", d),
        Span::styled("Ctrl+O", k),
        Span::styled(" tty  ", d),
        Span::styled("Ctrl+N", k),
        Span::styled(" attach  ", d),
        Span::styled("Esc", k),
        Span::styled(format!(" {esc_label}  "), d),
        Span::styled("F1", k),
        Span::styled(" help  ", d),
        Span::styled("Ctrl+Q", k),
        Span::styled(" quit", d),
    ]);
    f.render_widget(Paragraph::new(line), area);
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
    let popup = centered_rect(60, 17, area);
    f.render_widget(Clear, popup);
    let k = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let d = Style::default().fg(TEXT);
    let rows = vec![
        Line::from(vec![Span::styled("  Enter            ", k), Span::styled("Send prompt (@agent / @all supported)", d)]),
        Line::from(vec![Span::styled("  Shift/Alt+Enter  ", k), Span::styled("Insert newline in prompt", d)]),
        Line::from(vec![Span::styled("  Tab / Shift+Tab  ", k), Span::styled("Switch agent (or complete @mention)", d)]),
        Line::from(vec![Span::styled("  Alt+1..9 / Click ", k), Span::styled("Jump straight to agent pill", d)]),
        Line::from(vec![Span::styled("  Up / Down        ", k), Span::styled("Switch agent if empty, else history", d)]),
        Line::from(vec![Span::styled("  Ctrl+B           ", k), Span::styled("Broadcast prompt to all ready agents", d)]),
        Line::from(vec![Span::styled("  Ctrl+V / F2      ", k), Span::styled("Toggle side-by-side split view", d)]),
        Line::from(vec![Span::styled("  Ctrl+O           ", k), Span::styled("Open selected agent native TTY", d)]),
        Line::from(vec![Span::styled("  Ctrl+N           ", k), Span::styled("Attach a new CLI agent", d)]),
        Line::from(vec![Span::styled("  Ctrl+L           ", k), Span::styled("Clear selected agent output", d)]),
        Line::from(vec![Span::styled("  Ctrl+R           ", k), Span::styled("Reload agents.toml", d)]),
        Line::from(vec![Span::styled("  PgUp / PgDn      ", k), Span::styled("Scroll output (mouse wheel works too)", d)]),
        Line::from(vec![Span::styled("  Esc              ", k), Span::styled("Cancel running agent / close overlay", d)]),
        Line::from(vec![Span::styled("  Ctrl+Q / Ctrl+C  ", k), Span::styled("Quit agentctl", d)]),
        Line::from(Span::styled("  Press Esc or F1 to close", Style::default().fg(MUTED))),
    ];
    let modal = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                " agentctl shortcuts ",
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
    fn wrap_input_handles_newlines_and_width() {
        let (lines, row, col) = wrap_input("abcdef\nghi", 9, 4);
        assert_eq!(lines, vec!["abcd", "ef", "ghi"]);
        assert_eq!((row, col), (2, 2));
    }

    #[test]
    fn markdown_renders_code_and_headings() {
        let entries = vec![
            LogEntry {
                kind: LogKind::Stdout,
                text: "# Title".into(),
            },
            LogEntry {
                kind: LogKind::Stdout,
                text: "- use `agentctl` **now**".into(),
            },
            LogEntry {
                kind: LogKind::Stdout,
                text: "```rs".into(),
            },
            LogEntry {
                kind: LogKind::Stdout,
                text: "let x = 1;".into(),
            },
            LogEntry {
                kind: LogKind::Stdout,
                text: "```".into(),
            },
        ];
        let lines = build_log_lines(&entries);
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn mention_autocomplete_matches_prefix() {
        let mut cfg = RegistryConfig::default();
        cfg.agents.clear();
        cfg.attach(
            "agy".into(),
            AgentSpec {
                command: "echo".into(),
                args: vec![],
                run_args: vec![],
                interactive_args: vec![],
                prompt_mode: PromptMode::Argv,
                prompt_flag: None,
                workdir: None,
                env: BTreeMap::new(),
                description: None,
                enabled: true,
            },
        );
        let mut app = AppState::new(cfg);
        app.insert_str("@a");
        assert_eq!(app.mention_matches(), vec!["all", "agy"]);
        assert!(app.complete_mention());
        assert_eq!(app.input, "@all ");
    }
}
