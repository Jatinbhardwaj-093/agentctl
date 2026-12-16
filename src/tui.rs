use crate::config::{AgentSpec, PromptMode, RegistryConfig};
use crate::runner::{RunOptions, StreamEvent, run_agent};
use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputMode {
    Normal,
    Prompt,
    Attach,
}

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
    mode: InputMode,
    input: String,
    attach_input: String,
    scroll: u16,
    auto_scroll: bool,
    status_msg: String,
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
                    text: format!("Attached `{}` ({})", name, config.agents[name].command),
                }],
            );
        }
        Self {
            config,
            agent_names,
            selected: 0,
            logs,
            running: HashSet::new(),
            last_status: BTreeMap::new(),
            mode: InputMode::Normal,
            input: String::new(),
            attach_input: String::new(),
            scroll: 0,
            auto_scroll: true,
            status_msg: "i: prompt | Ctrl+B: broadcast | a: attach | j/k: switch | q: quit".into(),
        }
    }

    fn selected_name(&self) -> Option<&str> {
        self.agent_names.get(self.selected).map(|s| s.as_str())
    }

    fn push_log(&mut self, agent: &str, kind: LogKind, text: String) {
        self.logs
            .entry(agent.to_string())
            .or_default()
            .push(LogEntry { kind, text });
    }

    fn refresh_names(&mut self) {
        let prev = self.selected_name().map(|s| s.to_string());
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
}

pub async fn run_tui(config: RegistryConfig) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = tui_loop(&mut terminal, AppState::new(config)).await;

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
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
        terminal.draw(|f| draw_ui(f, &app))?;

        tokio::select! {
            _ = tick.tick() => {}
            Some(ev) = rx.recv() => {
                handle_stream_event(&mut app, ev);
            }
            Some(Ok(Event::Key(key))) = events.next() => {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    break;
                }
                match app.mode {
                    InputMode::Normal => {
                        if handle_normal_key(&mut app, key.code, key.modifiers, &tx) {
                            break;
                        }
                    }
                    InputMode::Prompt => {
                        handle_prompt_key(&mut app, key.code, key.modifiers, &tx);
                    }
                    InputMode::Attach => {
                        handle_attach_key(&mut app, key.code);
                    }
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
            app.last_status.insert(res.agent.clone(), (res.exit_code, res.duration_ms));
            let tag = if res.timed_out {
                format!("[timeout after {}ms]", res.duration_ms)
            } else {
                format!("[exit {} in {}ms]", res.exit_code, res.duration_ms)
            };
            app.push_log(&res.agent, LogKind::System, tag);
        }
    }
}

fn handle_normal_key(
    app: &mut AppState,
    code: KeyCode,
    _modifiers: KeyModifiers,
    _tx: &mpsc::UnboundedSender<StreamEvent>,
) -> bool {
    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('i') | KeyCode::Char('/') => {
            app.mode = InputMode::Prompt;
        }
        KeyCode::Char('a') => {
            app.attach_input.clear();
            app.mode = InputMode::Attach;
        }
        KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
            if !app.agent_names.is_empty() {
                app.selected = (app.selected + 1) % app.agent_names.len();
                app.auto_scroll = true;
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            if !app.agent_names.is_empty() {
                app.selected = if app.selected == 0 {
                    app.agent_names.len() - 1
                } else {
                    app.selected - 1
                };
                app.auto_scroll = true;
            }
        }
        KeyCode::Char('c') => {
            if let Some(name) = app.selected_name().map(|s| s.to_string()) {
                app.logs.insert(name, Vec::new());
                app.scroll = 0;
            }
        }
        KeyCode::Char('r') => {
            if let Ok(reloaded) = RegistryConfig::load() {
                app.config = reloaded;
                app.refresh_names();
                app.status_msg = "Reloaded config".into();
            }
        }
        KeyCode::Char('g') => {
            app.auto_scroll = false;
            app.scroll = 0;
        }
        KeyCode::Char('G') => {
            app.auto_scroll = true;
        }
        KeyCode::PageDown => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_add(10);
        }
        KeyCode::PageUp => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_sub(10);
        }
        _ => {}
    }
    false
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
            let _ = tx.send(StreamEvent::Finished(crate::runner::RunResult {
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

fn handle_prompt_key(
    app: &mut AppState,
    code: KeyCode,
    modifiers: KeyModifiers,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) {
    match code {
        KeyCode::Esc => {
            app.mode = InputMode::Normal;
        }
        KeyCode::Char('b') if modifiers.contains(KeyModifiers::CONTROL) => {
            let prompt = std::mem::take(&mut app.input);
            if prompt.trim().is_empty() {
                return;
            }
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
        KeyCode::Enter => {
            let prompt = std::mem::take(&mut app.input);
            if prompt.trim().is_empty() {
                return;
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
                    spawn_prompt(app, name, spec, prompt, tx.clone());
                    app.auto_scroll = true;
                }
            }
        }
        KeyCode::Backspace => {
            app.input.pop();
        }
        KeyCode::Char(c) => {
            app.input.push(c);
        }
        _ => {}
    }
}

fn handle_attach_key(app: &mut AppState, code: KeyCode) {
    match code {
        KeyCode::Esc => {
            app.mode = InputMode::Normal;
        }
        KeyCode::Enter => {
            let raw = std::mem::take(&mut app.attach_input);
            app.mode = InputMode::Normal;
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
                    app.refresh_names();
                    app.status_msg = format!("Attached '{name}'");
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

fn draw_ui(f: &mut ratatui::Frame, app: &AppState) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(f.area());

    let ready_count = app
        .config
        .agents
        .values()
        .filter(|s| s.is_available())
        .count();
    let mode_label = match app.mode {
        InputMode::Normal => Span::styled(
            " NORMAL ",
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        InputMode::Prompt => Span::styled(
            " PROMPT ",
            Style::default().fg(Color::Black).bg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        InputMode::Attach => Span::styled(
            " ATTACH ",
            Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD),
        ),
    };

    let header = Paragraph::new(Line::from(vec![
        Span::styled(" agentctl ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(format!("| {ready_count}/{} ready | ", app.agent_names.len())),
        mode_label,
    ]))
    .block(Block::default().borders(Borders::ALL).title("Universal Agent CLI"));
    f.render_widget(header, root[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(30), Constraint::Min(30)])
        .split(root[1]);

    let items: Vec<ListItem> = app
        .agent_names
        .iter()
        .map(|name| {
            let spec = &app.config.agents[name];
            let avail = spec.is_available();
            let running = app.running.contains(name);
            let dot = if running {
                Span::styled("⚡ ", Style::default().fg(Color::Yellow))
            } else if avail {
                Span::styled("● ", Style::default().fg(Color::Green))
            } else {
                Span::styled("○ ", Style::default().fg(Color::DarkGray))
            };
            let suffix = if let Some((code, ms)) = app.last_status.get(name) {
                format!(" [{code}|{}ms]", ms)
            } else {
                String::new()
            };
            ListItem::new(Line::from(vec![
                dot,
                Span::raw(name.as_str()),
                Span::styled(suffix, Style::default().fg(Color::DarkGray)),
            ]))
        })
        .collect();

    let mut list_state = ListState::default();
    if !app.agent_names.is_empty() {
        list_state.select(Some(app.selected));
    }
    let sidebar = List::new(items)
        .block(Block::default().borders(Borders::ALL).title("Agents"))
        .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(sidebar, body[0], &mut list_state);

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
            LogKind::Stderr => Line::from(Span::styled(e.text.as_str(), Style::default().fg(Color::Red))),
            LogKind::System => Line::from(Span::styled(e.text.as_str(), Style::default().fg(Color::Yellow))),
        })
        .collect();

    let inner_height = body[1].height.saturating_sub(2) as usize;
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
                .title(format!("Output: {active_name}")),
        )
        .wrap(Wrap { trim: false })
        .scroll((effective_scroll, 0));
    f.render_widget(output, body[1]);

    let prompt_title = if app.mode == InputMode::Prompt {
        "Prompt (Enter: send | Ctrl+B: broadcast | Esc: normal)"
    } else {
        "Prompt (press 'i' to type)"
    };
    let input_box = Paragraph::new(app.input.as_str())
        .block(Block::default().borders(Borders::ALL).title(prompt_title));
    f.render_widget(input_box, root[2]);

    let footer = Paragraph::new(app.status_msg.as_str())
        .style(Style::default().fg(Color::DarkGray));
    f.render_widget(footer, root[3]);

    if app.mode == InputMode::Attach {
        let popup = centered_rect(60, 20, f.area());
        f.render_widget(Clear, popup);
        let modal = Paragraph::new(app.attach_input.as_str()).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Attach Agent (name=command [args...])"),
        );
        f.render_widget(modal, popup);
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
