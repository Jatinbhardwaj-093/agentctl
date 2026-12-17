use crate::config::{AgentSpec, PromptMode, RegistryConfig};
use crate::runner::{RunOptions, RunResult, StreamEvent, run_agent};
use anyhow::Result;
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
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
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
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

struct AppState {
    config: RegistryConfig,
    agent_names: Vec<String>,
    selected: usize,
    logs: BTreeMap<String, Vec<LogEntry>>,
    running: HashSet<String>,
    last_status: BTreeMap<String, (i32, u128)>,
    input: String,
    cursor: usize, // byte index in `input`
    history: Vec<String>,
    history_idx: Option<usize>,
    attach_open: bool,
    attach_input: String,
    scroll: u16,
    auto_scroll: bool,
    status_msg: String,
    pill_rects: Vec<(Rect, usize)>,
}

impl AppState {
    fn new(config: RegistryConfig) -> Self {
        let agent_names: Vec<String> = config.agents.keys().cloned().collect();
        let mut logs = BTreeMap::new();
        for name in &agent_names {
            logs.insert(
                name.clone(),
                vec![LogEntry {
                    kind: LogKind::System,
                    text: format!("Ready: `{}` ({})", name, config.agents[name].command),
                }],
            );
        }
        // Default selection to first available agent if any
        let selected = agent_names
            .iter()
            .position(|n| config.agents[n].is_available())
            .unwrap_or(0);

        Self {
            config,
            agent_names,
            selected,
            logs,
            running: HashSet::new(),
            last_status: BTreeMap::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            attach_open: false,
            attach_input: String::new(),
            scroll: 0,
            auto_scroll: true,
            status_msg: "Tab: switch agent | Enter: send | @agent / @all | Ctrl+B: broadcast | Ctrl+N: attach | Ctrl+Q: quit".into(),
            pill_rects: Vec::new(),
        }
    }

    fn selected_name(&self) -> Option<&str> {
        self.agent_names.get(self.selected).map(|s| s.as_str())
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
        self.agent_names = self.config.agents.keys().cloned().collect();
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
}

pub async fn run_tui(config: RegistryConfig) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = tui_loop(&mut terminal, AppState::new(config)).await;

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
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
            _ = tick.tick() => {}
            Some(ev) = rx.recv() => {
                handle_stream_event(&mut app, ev);
            }
            Some(Ok(ev)) = events.next() => {
                match ev {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('q'))
                        {
                            break;
                        }
                        if app.attach_open {
                            handle_attach_key(&mut app, key.code);
                        } else {
                            handle_key(&mut app, key.code, key.modifiers, &tx);
                        }
                    }
                    Event::Mouse(mouse) => {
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
                                app.auto_scroll = false;
                                app.scroll = app.scroll.saturating_add(3);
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
                format!("[timeout after {}ms]", res.duration_ms)
            } else {
                format!("[exit {} in {}ms]", res.exit_code, res.duration_ms)
            };
            app.push_log(&res.agent, LogKind::System, tag);
        }
    }
}

fn spawn_prompt(
    app: &mut AppState,
    agent_name: String,
    spec: AgentSpec,
    prompt: String,
    tx: mpsc::UnboundedSender<StreamEvent>,
) {
    app.push_log(&agent_name, LogKind::Prompt, format!("> {prompt}"));
    app.running.insert(agent_name.clone());
    let timeout = Duration::from_secs(app.config.timeout_secs);
    tokio::spawn(async move {
        let opts = RunOptions {
            timeout,
            ..Default::default()
        };
        if let Err(err) = run_agent(&agent_name, &spec, &prompt, &opts, Some(tx.clone())).await {
            let _ = tx.send(StreamEvent::StderrLine {
                agent: agent_name.clone(),
                line: format!("error: {err:#}"),
            });
            let _ = tx.send(StreamEvent::Finished(RunResult {
                agent: agent_name,
                command: spec.command,
                exit_code: 1,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                timed_out: false,
            }));
        }
    });
}

fn send_to_all_ready(app: &mut AppState, prompt: String, tx: &mpsc::UnboundedSender<StreamEvent>) {
    let targets: Vec<(String, AgentSpec)> = app
        .config
        .agents
        .iter()
        .filter(|(_, spec)| spec.is_available())
        .map(|(n, s)| (n.clone(), s.clone()))
        .collect();
    let count = targets.len();
    for (name, spec) in targets {
        spawn_prompt(app, name, spec, prompt.clone(), tx.clone());
    }
    app.auto_scroll = true;
    app.status_msg = format!("Broadcasted to {count} ready agents");
}

fn submit_prompt(app: &mut AppState, tx: &mpsc::UnboundedSender<StreamEvent>) {
    let raw = std::mem::take(&mut app.input);
    app.cursor = 0;
    app.history_idx = None;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    app.history.push(raw.clone());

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

    match code {
        // Instant agent switching
        KeyCode::Tab => app.next_agent(),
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
            if !prompt.trim().is_empty() {
                send_to_all_ready(app, prompt, tx);
            }
        }
        KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.attach_input.clear();
            app.attach_open = true;
        }
        KeyCode::Char('l') if modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(name) = app.selected_name().map(|s| s.to_string()) {
                app.logs.insert(name, Vec::new());
                app.scroll = 0;
            }
        }
        KeyCode::Char('r') if modifiers.contains(KeyModifiers::CONTROL) => {
            if let Ok(reloaded) = RegistryConfig::load() {
                app.config = reloaded;
                app.refresh_names(None);
                app.status_msg = "Reloaded config".into();
            }
        }

        // Output scrolling
        KeyCode::PageUp => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_add(10);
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
            app.attach_open = false;
        }
        KeyCode::Enter => {
            let raw = std::mem::take(&mut app.attach_input);
            app.attach_open = false;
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
                    app.config.attach(name.clone(), spec);
                    let _ = app.config.save();
                    app.refresh_names(Some(&name));
                    app.status_msg = format!("Attached & selected '{name}'");
                }
            } else {
                app.status_msg = "Format: name=command [args...]".into();
            }
        }
        KeyCode::Backspace => {
            app.attach_input.pop();
        }
        KeyCode::Char(c) => {
            app.attach_input.push(c);
        }
        _ => {}
    }
}

fn draw_ui(f: &mut ratatui::Frame, app: &mut AppState) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top agent pill bar
            Constraint::Min(8),    // Full-width output
            Constraint::Length(3), // Always-ready prompt input
            Constraint::Length(1), // Shortcut footer
        ])
        .split(f.area());

    // Build clickable agent pills
    app.pill_rects.clear();
    let mut pill_spans: Vec<Span> = Vec::new();
    let mut cursor_x = root[0].x + 1;
    let pill_y = root[0].y + 1;

    for (idx, name) in app.agent_names.iter().enumerate() {
        let spec = &app.config.agents[name];
        let avail = spec.is_available();
        let running = app.running.contains(name);
        let is_sel = idx == app.selected;

        let icon = if running {
            "⚡"
        } else if avail {
            "●"
        } else {
            "○"
        };
        let label = format!(" {} {} {} ", idx + 1, icon, name);
        let width = label.chars().count() as u16;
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
                .fg(Color::Black)
                .bg(if avail { Color::Cyan } else { Color::Yellow })
                .add_modifier(Modifier::BOLD)
        } else if avail {
            Style::default().fg(Color::White)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        pill_spans.push(Span::styled(label, style));
        pill_spans.push(Span::raw(" "));
    }

    let top_bar = Paragraph::new(Line::from(pill_spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" agentctl (Tab / Click / Alt+1..9) "),
    );
    f.render_widget(top_bar, root[0]);

    // Full-width output pane
    let active_name = app.selected_name().unwrap_or("none");
    let entries = app.logs.get(active_name).map(|v| v.as_slice()).unwrap_or(&[]);
    let log_lines: Vec<Line> = entries
        .iter()
        .map(|e| match e.kind {
            LogKind::Prompt => Line::from(Span::styled(
                e.text.as_str(),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
            LogKind::Stdout => Line::from(Span::raw(e.text.as_str())),
            LogKind::Stderr => {
                Line::from(Span::styled(e.text.as_str(), Style::default().fg(Color::Red)))
            }
            LogKind::System => Line::from(Span::styled(
                e.text.as_str(),
                Style::default().fg(Color::DarkGray),
            )),
        })
        .collect();

    let status_badge = if app.running.contains(active_name) {
        " running... ".to_string()
    } else if let Some((code, ms)) = app.last_status.get(active_name) {
        format!(" exit {code} | {ms}ms ")
    } else {
        String::new()
    };

    let inner_height = root[1].height.saturating_sub(2) as usize;
    let total_lines = log_lines.len();
    let effective_scroll = if app.auto_scroll {
        total_lines.saturating_sub(inner_height) as u16
    } else {
        app.scroll
    };

    let output = Paragraph::new(log_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {active_name}{status_badge}")),
        )
        .wrap(Wrap { trim: false })
        .scroll((effective_scroll, 0));
    f.render_widget(output, root[1]);

    // Always-active prompt input with real cursor
    let avail_tag = app
        .selected_name()
        .and_then(|n| app.config.agents.get(n))
        .map(|s| if s.is_available() { "ready" } else { "missing" })
        .unwrap_or("none");

    let input_box = Paragraph::new(app.input.as_str()).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(format!(" > {active_name} [{avail_tag}] ")),
    );
    f.render_widget(input_box, root[2]);

    if !app.attach_open {
        let before_cursor = &app.input[..app.cursor];
        let col_offset = before_cursor.chars().count() as u16;
        let max_x = root[2].x + root[2].width.saturating_sub(2);
        let cx = (root[2].x + 1 + col_offset).min(max_x);
        let cy = root[2].y + 1;
        f.set_cursor_position(Position::new(cx, cy));
    }

    let footer =
        Paragraph::new(app.status_msg.as_str()).style(Style::default().fg(Color::DarkGray));
    f.render_widget(footer, root[3]);

    if app.attach_open {
        let popup = centered_rect(60, 20, f.area());
        f.render_widget(Clear, popup);
        let modal = Paragraph::new(app.attach_input.as_str()).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(" Attach Agent (name=command [args...]) "),
        );
        f.render_widget(modal, popup);
        let cx = (popup.x + 1 + app.attach_input.chars().count() as u16)
            .min(popup.x + popup.width.saturating_sub(2));
        f.set_cursor_position(Position::new(cx, popup.y + 1));
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}
