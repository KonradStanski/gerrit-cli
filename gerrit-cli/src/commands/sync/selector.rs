use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;

use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};

struct Selector {
    projects: Vec<String>,
    visible: Vec<usize>,
    selected: HashSet<usize>,
    query: String,
    original_query: Option<String>,
    cursor: usize,
}

impl Selector {
    fn new(projects: Vec<String>, query: &str) -> Self {
        let mut selector = Self {
            projects,
            visible: Vec::new(),
            selected: HashSet::new(),
            query: query.to_string(),
            original_query: None,
            cursor: 0,
        };
        selector.filter();
        selector
    }

    fn filter(&mut self) {
        let query = self.query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        self.visible = self
            .projects
            .iter()
            .enumerate()
            .filter_map(|(index, name)| {
                let name = name.to_lowercase();
                words
                    .iter()
                    .all(|word| name.contains(word))
                    .then_some(index)
            })
            .collect();
        self.cursor = 0;
    }

    // Some(true) submits; Some(false) cancels; None keeps selecting.
    fn key(&mut self, key: KeyEvent, page_size: usize) -> Option<bool> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(false);
        }
        if self.original_query.is_some() {
            match key.code {
                KeyCode::Enter => {
                    self.original_query = None;
                }
                KeyCode::Esc => {
                    self.query = self.original_query.take().unwrap();
                    self.filter();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.query.clear();
                    self.filter();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                    self.filter();
                }
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.query.push(character);
                    self.filter();
                }
                _ => {}
            }
            return None;
        }
        let last = self.visible.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Some(false),
            KeyCode::Enter => return Some(true),
            KeyCode::Char('/') => self.original_query = Some(self.query.clone()),
            KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::PageDown => self.cursor = self.cursor.saturating_add(page_size).min(last),
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(page_size),
            KeyCode::Home | KeyCode::Char('g') => self.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.cursor = last,
            KeyCode::Char('x' | ' ') => {
                if let Some(index) = self.visible.get(self.cursor) {
                    if !self.selected.remove(index) {
                        self.selected.insert(*index);
                    }
                }
            }
            KeyCode::Char('a') => {
                if self
                    .visible
                    .iter()
                    .all(|index| self.selected.contains(index))
                {
                    for index in &self.visible {
                        self.selected.remove(index);
                    }
                } else {
                    self.selected.extend(&self.visible);
                }
            }
            _ => {}
        }
        None
    }

    fn chosen(self) -> Vec<String> {
        self.projects
            .into_iter()
            .enumerate()
            .filter_map(|(index, name)| self.selected.contains(&index).then_some(name))
            .collect()
    }

    fn draw(
        &self,
        output: &mut impl Write,
        directory: &Path,
        width: u16,
        height: u16,
    ) -> Result<()> {
        queue!(output, MoveTo(0, 0), Clear(ClearType::All))?;
        let mut line = |row: u16, text: String, active: bool| -> Result<()> {
            if row >= height {
                return Ok(());
            }
            let text: String = text
                .chars()
                .take(width.saturating_sub(1) as usize)
                .collect();
            queue!(output, MoveTo(0, row))?;
            if active {
                queue!(output, SetAttribute(Attribute::Reverse))?;
            }
            queue!(output, Print(text), SetAttribute(Attribute::Reset))?;
            Ok(())
        };
        line(
            0,
            format!(
                "Gerrit: {}/{} repos | {} selected",
                self.visible.len(),
                self.projects.len(),
                self.selected.len()
            ),
            false,
        )?;
        line(1, format!("Clone/update in {}", directory.display()), false)?;
        line(
            2,
            format!(
                "/ {}{}",
                self.query,
                if self.original_query.is_some() {
                    "_"
                } else {
                    ""
                }
            ),
            false,
        )?;
        let rows = height.saturating_sub(6) as usize;
        let offset = self.cursor.saturating_sub(rows.saturating_sub(1));
        if self.visible.is_empty() {
            line(3, "No repositories match this filter.".into(), false)?;
        }
        for (row, index) in self.visible.iter().skip(offset).take(rows).enumerate() {
            let active = offset + row == self.cursor;
            let marker = if self.selected.contains(index) {
                "x"
            } else {
                " "
            };
            line(
                row as u16 + 3,
                format!(
                    "{} [{marker}] {}",
                    if active { ">" } else { " " },
                    self.projects[*index]
                ),
                active,
            )?;
        }
        if self.original_query.is_some() {
            line(
                height.saturating_sub(2),
                "Type to filter | Enter keep filter | Esc undo | Ctrl-U clear".into(),
                false,
            )?;
        } else {
            line(
                height.saturating_sub(2),
                "j/k or arrows move | x/space toggle | a toggle visible | / search".into(),
                false,
            )?;
            line(
                height.saturating_sub(1),
                "Enter clone/update selected | q/Esc quit".into(),
                false,
            )?;
        }
        output.flush()?;
        Ok(())
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        let _ = terminal::disable_raw_mode();
    }
}

pub fn select(projects: Vec<String>, query: &str, directory: &Path) -> Result<Vec<String>> {
    let _terminal = TerminalGuard::enter()?;
    let mut selector = Selector::new(projects, query);
    let mut output = io::stdout();
    loop {
        let (width, height) = terminal::size()?;
        selector.draw(&mut output, directory, width, height)?;
        if let Event::Key(key) = event::read()? {
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match selector.key(key, height.saturating_sub(6).max(1) as usize) {
                Some(true) => return Ok(selector.chosen()),
                Some(false) => return Ok(Vec::new()),
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selector(query: &str) -> Selector {
        Selector::new(
            vec![
                "gitar/docs".into(),
                "gitar/mut-info".into(),
                "gitar/mut-manager".into(),
                "other/service".into(),
            ],
            query,
        )
    }

    fn type_keys(selector: &mut Selector, keys: &str) {
        for character in keys.chars() {
            let code = match character {
                '\n' => KeyCode::Enter,
                '\u{1b}' => KeyCode::Esc,
                _ => KeyCode::Char(character),
            };
            selector.key(KeyEvent::new(code, KeyModifiers::NONE), 10);
        }
    }

    #[test]
    fn filtering_navigation_and_selection_survive_filter_changes() {
        let mut selector = selector("");
        type_keys(&mut selector, "/MUT\njxkx");
        type_keys(&mut selector, "/");
        selector.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), 10);
        type_keys(&mut selector, "other\nx");
        assert_eq!(
            selector.chosen(),
            vec!["gitar/mut-info", "gitar/mut-manager", "other/service"]
        );
    }

    #[test]
    fn toggle_all_only_selects_visible_repositories() {
        let mut selector = selector("gitar mut");
        type_keys(&mut selector, "a");
        assert_eq!(selector.selected.len(), 2);
        type_keys(&mut selector, "a");
        assert!(selector.chosen().is_empty());
    }

    #[test]
    fn escape_undoes_search_and_quit_cancels_selection() {
        let mut selector = selector("other");
        type_keys(&mut selector, "/missing\u{1b}x");
        assert_eq!(selector.query, "other");
        assert_eq!(selector.selected.len(), 1);
        assert_eq!(
            selector.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), 10),
            Some(false)
        );
    }

    #[test]
    fn no_matches_and_small_terminals_do_not_panic() {
        let mut selector = selector("missing");
        type_keys(&mut selector, "xajkGg");
        assert!(selector.selected.is_empty());
        selector
            .draw(&mut Vec::new(), Path::new("."), 1, 1)
            .unwrap();
    }
}
