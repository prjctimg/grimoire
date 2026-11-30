use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use tokio::sync::mpsc;

use crate::config;
use crate::executor::{self, ProcessEvent, ProcessStream};

const MAX_LOG_LINES: usize = 2000;

#[derive(Debug, Clone)]
struct LogLine {
    sigil: String,
    stream: ProcessStream,
    text: String,
}

struct App {
    cfg: config::GrimoireConfig,
    names: Vec<String>,
    list_state: ListState,
    logs: VecDeque<LogLine>,
    log_scroll: usize,
    follow_tail: bool,
    running: Option<String>,
    cancelling: bool,
    last_status: Option<String>,
}

impl App {
    fn new(cfg: config::GrimoireConfig) -> Self {
        let names: Vec<String> = cfg.sigils.keys().cloned().collect();
        let mut list_state = ListState::default();
        if !names.is_empty() {
            list_state.select(Some(0));
        }
        Self {
            cfg,
            names,
            list_state,
            logs: VecDeque::new(),
            log_scroll: 0,
            follow_tail: true,
            running: None,
            cancelling: false,
            last_status: None,
        }
    }

    fn push_log(&mut self, sigil: String, stream: ProcessStream, text: String) {
        self.logs.push_back(LogLine {
            sigil,
            stream,
            text,
        });
        while self.logs.len() > MAX_LOG_LINES {
            self.logs.pop_front();
            if self.log_scroll > 0 {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
        }
        if self.follow_tail {
            self.log_scroll = self.max_log_scroll();
        }
    }

    fn max_log_scroll(&self) -> usize {
        self.logs.len().saturating_sub(1)
    }

    fn scroll_logs_up(&mut self, n: usize) {
        self.follow_tail = false;
        self.log_scroll = self.log_scroll.saturating_sub(n);
    }

    fn scroll_logs_down(&mut self, n: usize) {
        let max = self.max_log_scroll();
        self.log_scroll = (self.log_scroll + n).min(max);
        if self.log_scroll == max {
            self.follow_tail = true;
        }
    }

    fn scroll_logs_to_top(&mut self) {
        self.follow_tail = false;
        self.log_scroll = 0;
    }

    fn scroll_logs_to_bottom(&mut self) {
        self.follow_tail = true;
        self.log_scroll = self.max_log_scroll();
    }

    fn clear_logs(&mut self) {
        self.logs.clear();
        self.log_scroll = 0;
        self.follow_tail = true;
    }
}

fn osc9_4_set_indeterminate() {
    let _ = write!(std::io::stdout(), "\x1b]9;4;3;0\x07");
    let _ = std::io::stdout().flush();
}

fn osc9_4_clear() {
    let _ = write!(std::io::stdout(), "\x1b]9;4;0;0\x07");
    let _ = std::io::stdout().flush();
}

fn osc9_4_error() {
    let _ = write!(std::io::stdout(), "\x1b]9;4;2;0\x07");
    let _ = std::io::stdout().flush();
}

fn enter_tui() -> Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    Ok(terminal)
}

fn leave_tui(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

pub async fn run_tui() -> Result<()> {
    let cfg = config::load_grimoire()?;
    let mut app = App::new(cfg);
    let mut terminal = enter_tui()?;

    let result = run_app(&mut terminal, &mut app).await;

    let _ = leave_tui(&mut terminal);
    result
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut active_proc_rx: Option<mpsc::UnboundedReceiver<ProcessEvent>> = None;
    let mut run_task: Option<tokio::task::JoinHandle<Result<()>>> = None;
    let mut run_target: Option<String> = None;
    let mut cancel_tx: Option<tokio::sync::watch::Sender<bool>> = None;

    loop {
        terminal.draw(|f| ui(f, app))?;

        tokio::select! {
            maybe_ev = events.next() => {
                let Some(Ok(ev)) = maybe_ev else { continue; };
                if let Event::Key(key) = ev {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }

                    if app.running.is_some() {
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Esc => {
                                if app.cancelling {
                                    if let Some(task) = run_task.take() {
                                        task.abort();
                                    }
                                    app.running = None;
                                    app.last_status = Some("Run force-aborted in UI.".to_string());
                                    osc9_4_error();
                                    active_proc_rx = None;
                                    run_target = None;
                                    cancel_tx = None;
                                    app.cancelling = false;
                                } else if let Some(tx) = cancel_tx.as_ref() {
                                    let _ = tx.send(true);
                                    app.cancelling = true;
                                    app.last_status = Some(format!(
                                        "Cancelling '{}'...",
                                        run_target.as_deref().unwrap_or("sigil")
                                    ));
                                } else {
                                    if let Some(task) = run_task.take() {
                                        task.abort();
                                    }
                                    app.running = None;
                                    app.last_status = Some("Run aborted in UI.".to_string());
                                    osc9_4_error();
                                    active_proc_rx = None;
                                    run_target = None;
                                    app.cancelling = false;
                                }
                            }
                            KeyCode::PageUp => app.scroll_logs_up(10),
                            KeyCode::PageDown => app.scroll_logs_down(10),
                            KeyCode::Home => app.scroll_logs_to_top(),
                            KeyCode::End => app.scroll_logs_to_bottom(),
                            KeyCode::Char('k') | KeyCode::Up => app.scroll_logs_up(1),
                            KeyCode::Char('j') | KeyCode::Down => app.scroll_logs_down(1),
                            KeyCode::Char('f') => {
                                app.follow_tail = !app.follow_tail;
                                if app.follow_tail { app.scroll_logs_to_bottom(); }
                            }
                            KeyCode::Char('c') => app.clear_logs(),
                            _ => {}
                        }
                        continue;
                    }

                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                        KeyCode::Down | KeyCode::Char('j') => {
                            if app.names.is_empty() { continue; }
                            let i = match app.list_state.selected() {
                                Some(i) if i >= app.names.len() - 1 => 0,
                                Some(i) => i + 1,
                                None => 0,
                            };
                            app.list_state.select(Some(i));
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if app.names.is_empty() { continue; }
                            let i = match app.list_state.selected() {
                                Some(0) => app.names.len() - 1,
                                Some(i) => i - 1,
                                None => 0,
                            };
                            app.list_state.select(Some(i));
                        }
                        KeyCode::PageUp => app.scroll_logs_up(10),
                        KeyCode::PageDown => app.scroll_logs_down(10),
                        KeyCode::Home => app.scroll_logs_to_top(),
                        KeyCode::End => app.scroll_logs_to_bottom(),
                        KeyCode::Char('f') => {
                            app.follow_tail = !app.follow_tail;
                            if app.follow_tail { app.scroll_logs_to_bottom(); }
                        }
                        KeyCode::Char('c') => app.clear_logs(),
                        KeyCode::Enter => {
                            let Some(i) = app.list_state.selected() else { continue; };
                            let Some(name) = app.names.get(i).cloned() else { continue; };

                            // Suspend TUI for interactive arg prompts.
                            leave_tui(terminal)?;
                            let mut pre_resolved: HashMap<String, HashMap<String, String>> = HashMap::new();
                            let arg_result = {
                                let mut path = Vec::new();
                                executor::collect_sigil_args(&app.cfg, &name, &mut path, &mut pre_resolved)
                            };
                            *terminal = enter_tui()?;
                            events = EventStream::new();

                            if let Err(e) = arg_result {
                                app.last_status = Some(format!("Arg resolution failed for '{}': {:#}", name, e));
                                osc9_4_error();
                                continue;
                            }

                            app.running = Some(name.clone());
                            app.last_status = Some(format!("Running '{}'...", name));
                            app.push_log(name.clone(), ProcessStream::Stdout, format!("--- casting '{}' ---", name));
                            osc9_4_set_indeterminate();

                            let (tx, rx) = mpsc::unbounded_channel::<ProcessEvent>();
                            active_proc_rx = Some(rx);
                            run_target = Some(name.clone());
                            let (cancel_token, cancel_sender) = executor::CancelToken::new();
                            cancel_tx = Some(cancel_sender);
                            app.cancelling = false;
                            let cfg = app.cfg.clone();
                            let task_name = name.clone();
                            run_task = Some(tokio::spawn(async move {
                                executor::cast_sigil_captured(
                                    &cfg,
                                    &task_name,
                                    vec![],
                                    tx,
                                    Some(&pre_resolved),
                                    cancel_token,
                                )
                                .await
                            }));
                        }
                        _ => {}
                    }
                }
            }
            maybe_proc = async {
                if let Some(rx) = active_proc_rx.as_mut() {
                    rx.recv().await
                } else {
                    std::future::pending::<Option<ProcessEvent>>().await
                }
            } => {
                if let Some(ev) = maybe_proc {
                    match ev {
                        ProcessEvent::Started { .. } => {}
                        ProcessEvent::Line { sigil, stream, text } => {
                            app.push_log(sigil, stream, text);
                        }
                        ProcessEvent::Finished { sigil, success, status } => {
                            // Only update overall status for the root target.
                            if run_target.as_deref() == Some(&sigil) {
                                if success {
                                    app.last_status = Some(format!("Last run: '{}' succeeded ({}).", sigil, status));
                                    osc9_4_clear();
                                } else {
                                    app.last_status = Some(format!("Last run: '{}' failed ({}).", sigil, status));
                                    osc9_4_error();
                                }
                            } else if !success {
                                app.push_log(sigil.clone(), ProcessStream::Stderr, format!("dependency '{}' failed ({})", sigil, status));
                            }
                        }
                    }
                }
            }
            join_res = async {
                if let Some(task) = run_task.as_mut() {
                    Some(task.await)
                } else {
                    std::future::pending::<Option<Result<Result<()>, tokio::task::JoinError>>>().await
                }
            } => {
                // Task finished (success or error). Drain remaining process events.
                if let Some(rx) = active_proc_rx.as_mut() {
                    while let Ok(ev) = rx.try_recv() {
                        match ev {
                            ProcessEvent::Started { .. } => {}
                            ProcessEvent::Line { sigil, stream, text } => app.push_log(sigil, stream, text),
                            ProcessEvent::Finished { sigil, success, status } => {
                                if run_target.as_deref() == Some(&sigil) {
                                    if success {
                                        app.last_status = Some(format!("Last run: '{}' succeeded ({}).", sigil, status));
                                        osc9_4_clear();
                                    } else {
                                        app.last_status = Some(format!("Last run: '{}' failed ({}).", sigil, status));
                                        osc9_4_error();
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(res) = join_res {
                    match res {
                        Ok(Ok(())) => {
                            if app.last_status.as_deref().unwrap_or("").is_empty()
                                && let Some(target) = &run_target
                            {
                                app.last_status = Some(format!("Last run: '{}' succeeded.", target));
                            }
                        }
                        Ok(Err(e)) => {
                            if let Some(target) = &run_target {
                                app.last_status = Some(format!("Last run: '{}' failed: {:#}", target, e));
                                osc9_4_error();
                            }
                        }
                        Err(e) if e.is_cancelled() => {
                            // already handled by abort path
                        }
                        Err(e) => {
                            if let Some(target) = &run_target {
                                app.last_status = Some(format!("Last run: '{}' task error: {:#}", target, e));
                                osc9_4_error();
                            }
                        }
                    }
                }

                run_task = None;
                active_proc_rx = None;
                run_target = None;
                cancel_tx = None;
                app.cancelling = false;
                app.running = None;
            }
        }
    }
}

fn ui(f: &mut Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Min(6),
            Constraint::Length(3),
        ])
        .split(f.area());

    let items: Vec<ListItem> = app
        .names
        .iter()
        .map(|n| {
            let desc = app
                .cfg
                .sigils
                .get(n)
                .and_then(|s| s.description.as_deref())
                .unwrap_or("No description");
            ListItem::new(format!("{:<20} {}", n, desc))
        })
        .collect();

    let list_title = if let Some(running) = &app.running {
        format!("Grimoire Sigils (running: {})", running)
    } else {
        "Grimoire Sigils".to_string()
    };
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(list_title))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    f.render_stateful_widget(list, chunks[0], &mut app.list_state);

    let preview_text = if let Some(i) = app.list_state.selected()
        && let Some(name) = app.names.get(i)
        && let Some(sigil) = app.cfg.sigils.get(name)
    {
        let desc = sigil.description.as_deref().unwrap_or("No description");
        let lang = sigil.language.as_deref().unwrap_or("(auto/shell)");
        let deps = if sigil.depends.is_empty() {
            "none".to_string()
        } else {
            sigil.depends.join(", ")
        };
        let run_preview = if sigil.run.len() > 200 {
            format!("{}...", &sigil.run[..200])
        } else {
            sigil.run.clone()
        };
        format!(
            "Name: {}\nDescription: {}\nLanguage: {}\nDepends: {}\nRun:\n{}",
            name, desc, lang, deps, run_preview
        )
    } else {
        "No sigil selected".to_string()
    };
    let preview = Paragraph::new(preview_text)
        .block(Block::default().borders(Borders::ALL).title("Preview"))
        .wrap(Wrap { trim: true });
    f.render_widget(preview, chunks[1]);

    let log_lines: Vec<Line> = app
        .logs
        .iter()
        .map(|l| {
            let prefix = match l.stream {
                ProcessStream::Stdout => "out",
                ProcessStream::Stderr => "err",
            };
            let style = match l.stream {
                ProcessStream::Stdout => Style::default(),
                ProcessStream::Stderr => Style::default().fg(Color::Red),
            };
            Line::from(vec![
                Span::styled(
                    format!("[{}][{}] ", l.sigil, prefix),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(l.text.clone(), style),
            ])
        })
        .collect();
    let log_title = if app.follow_tail {
        "Logs (follow)"
    } else {
        "Logs (scroll)"
    };
    let log_height = chunks[2].height.saturating_sub(2) as usize;
    let max_scroll = app.logs.len().saturating_sub(log_height);
    let scroll = if app.follow_tail {
        max_scroll
    } else {
        app.log_scroll.min(max_scroll)
    };
    let logs = Paragraph::new(log_lines)
        .block(Block::default().borders(Borders::ALL).title(log_title))
        .wrap(Wrap { trim: false })
        .scroll((scroll as u16, 0));
    f.render_widget(logs, chunks[2]);

    let help_text = if let Some(status) = &app.last_status {
        if app.running.is_some() {
            if app.cancelling {
                format!(
                    "{} | cancelling... q force abort, j/k/PgUp/PgDn scroll, f follow, c clear",
                    status
                )
            } else {
                format!(
                    "{} | running: q cancel, j/k/PgUp/PgDn/Home/End scroll, f follow, c clear",
                    status
                )
            }
        } else {
            format!(
                "{} | j/k move, Enter cast, f follow, c clear logs, q quit",
                status
            )
        }
    } else if app.running.is_some() {
        if app.cancelling {
            "Cancelling... | q force abort, j/k/PgUp/PgDn scroll, f follow, c clear".to_string()
        } else {
            "Running... | q cancel, j/k/PgUp/PgDn/Home/End scroll, f follow, c clear".to_string()
        }
    } else {
        "Up/Down or j/k to move, Enter to cast, PgUp/PgDn scroll logs, f follow, c clear, q/Esc to quit".to_string()
    };
    let help = Paragraph::new(help_text)
        .block(Block::default().borders(Borders::ALL).title("Status/Help"))
        .wrap(Wrap { trim: true });
    f.render_widget(help, chunks[3]);
}
