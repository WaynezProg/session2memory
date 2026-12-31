//! Interactive terminal review UI (`ratatui` + `crossterm`).
//!
//! Mirrors `src/session2memory/review_ui.py` key bindings (`a`/`r`/`p`/`q`/`j`/`k`)
//! and list + detail split layout.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Terminal;
use s2m_core::models::SessionReader;
use s2m_state::review::{
    approve_review, inspect_review, list_reviews, promote_reviews, reject_review,
};
use serde_json::{Map, Value};

use crate::common::{default_session_readers, json_value_str};

#[derive(Debug, Clone)]
pub struct ReviewAppConfig {
    pub output_dir: PathBuf,
    pub date: String,
}

pub struct ReviewAppState {
    pub config: ReviewAppConfig,
    pub rows: Vec<Map<String, Value>>,
    pub index: usize,
    pub detail_text: String,
    pub status_line: String,
    pub should_quit: bool,
    readers: HashMap<String, SessionReader>,
}

impl ReviewAppState {
    pub fn load(config: ReviewAppConfig) -> Result<Self> {
        let rows = list_reviews(&config.output_dir, &config.date, None)?;
        let mut state = Self {
            config,
            rows,
            index: 0,
            detail_text: String::new(),
            status_line: "a:approve r:reject p:promote j/k:move q:quit".to_string(),
            should_quit: false,
            readers: default_session_readers(),
        };
        state.refresh_detail();
        Ok(state)
    }

    pub fn reload_rows(&mut self) -> Result<()> {
        self.rows = list_reviews(&self.config.output_dir, &self.config.date, None)?;
        if self.index >= self.rows.len() {
            self.index = self.rows.len().saturating_sub(1);
        }
        self.refresh_detail();
        Ok(())
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.rows
            .get(self.index)
            .and_then(|r| r.get("id").and_then(Value::as_str))
    }

    pub fn refresh_detail(&mut self) {
        let Some(review_id) = self.selected_id().map(str::to_string) else {
            self.detail_text = "No review rows.".to_string();
            return;
        };
        match inspect_review(
            &self.config.output_dir,
            &self.config.date,
            &review_id,
            Some(&self.readers),
        ) {
            Ok(inspection) => {
                let text = json_value_str(&inspection.row, "text");
                self.detail_text = format!("{text}\n\n{}", inspection.preview);
            }
            Err(_) => {
                self.detail_text = "Review row missing.".to_string();
            }
        }
    }

    pub fn handle_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if self.index + 1 < self.rows.len() {
                    self.index += 1;
                    self.refresh_detail();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if self.index > 0 {
                    self.index -= 1;
                    self.refresh_detail();
                }
            }
            KeyCode::Char('a') => {
                let Some(id) = self.selected_id().map(str::to_string) else {
                    return;
                };
                match approve_review(&self.config.output_dir, &self.config.date, &id, None, false) {
                    Ok(_) => {
                        self.status_line = format!("approved {id}");
                        let _ = self.reload_rows();
                    }
                    Err(err) => self.status_line = format!("approve failed: {err}"),
                }
            }
            KeyCode::Char('r') => {
                let Some(id) = self.selected_id().map(str::to_string) else {
                    return;
                };
                match reject_review(&self.config.output_dir, &self.config.date, &id, None) {
                    Ok(_) => {
                        self.status_line = format!("rejected {id}");
                        let _ = self.reload_rows();
                    }
                    Err(err) => self.status_line = format!("reject failed: {err}"),
                }
            }
            KeyCode::Char('p') => {
                match promote_reviews(&self.config.output_dir, &self.config.date, None) {
                    Ok(res) if res.blocked => {
                        self.status_line =
                            format!("promote blocked ({} conflicts)", res.conflicts);
                    }
                    Ok(res) => {
                        self.status_line = format!("promoted {} / {}", res.promoted, res.reviewed);
                        let _ = self.reload_rows();
                    }
                    Err(err) => self.status_line = format!("promote failed: {err}"),
                }
            }
            _ => {}
        }
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub fn run_review_ui(config: ReviewAppConfig) -> Result<()> {
    let mut state = ReviewAppState::load(config)?;
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    while !state.should_quit {
        terminal.draw(|frame| {
            let vertical = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(1),
                ])
                .split(frame.area());
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
                .split(vertical[0]);

            let items: Vec<ListItem> = if state.rows.is_empty() {
                vec![ListItem::new("No review rows.")]
            } else {
                state
                    .rows
                    .iter()
                    .map(|row| {
                        let id = json_value_str(row, "id");
                        let status = json_value_str(row, "status");
                        let extraction = row
                            .get("extraction")
                            .and_then(Value::as_str)
                            .unwrap_or("marker");
                        let conf = match row.get("confidence") {
                            Some(Value::Null) | None => String::new(),
                            Some(v) => format!(" conf={v}"),
                        };
                        let kind = json_value_str(row, "kind");
                        let text = json_value_str(row, "text");
                        ListItem::new(format!(
                            "{id} [{status}] {extraction}{conf} {kind}: {text}"
                        ))
                    })
                    .collect()
            };
            let list = List::new(items)
                .block(Block::default().title("Reviews").borders(Borders::ALL))
                .highlight_style(
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("> ");
            let mut list_state = ListState::default();
            if !state.rows.is_empty() {
                list_state.select(Some(state.index));
            }
            frame.render_stateful_widget(list, chunks[0], &mut list_state);

            let detail = Paragraph::new(state.detail_text.as_str())
                .block(Block::default().title("Detail").borders(Borders::ALL))
                .wrap(Wrap { trim: false });
            frame.render_widget(detail, chunks[1]);

            let footer = Paragraph::new(state.status_line.as_str());
            frame.render_widget(footer, vertical[1]);
        })?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    state.handle_key(key.code);
                }
            }
        }
    }
    Ok(())
}
