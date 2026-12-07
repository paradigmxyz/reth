use crossterm::{
    event::{self, Event, KeyCode, MouseEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Alignment, Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
    Frame, Terminal,
};
use std::{
    io,
    ops::Range,
    time::{Duration, Instant},
};
use tracing::error;

/// Available keybindings for the [`DbListTUI`]
static CMDS: [(&str, &str); 6] = [
    ("q", "Quit"),
    ("↑", "Entry above"),
    ("↓", "Entry below"),
    ("←", "Previous page"),
    ("→", "Next page"),
    ("G", "Go to a specific page"),
];

#[derive(Default, Eq, PartialEq)]
pub(crate) enum ViewMode {
    /// Normal list view mode
    #[default]
    Normal,
    /// Currently wanting to go to a page
    GoToPage,
}

/// A page of formatted keys and JSON-serialized values.
pub(super) type PageEntries = Vec<(String, String)>;

/// Fetches a page of entries for the list view.
pub(crate) type PageFetcher<'a> = Box<dyn FnMut(usize, usize) -> PageEntries + 'a>;

pub(crate) struct DbListTUI<'a> {
    /// Fetcher for the next page of items.
    ///
    /// The fetcher is passed the index of the first item to fetch, and the number of items to
    /// fetch from that item.
    fetch: PageFetcher<'a>,
    /// Row indices requested for the current page.
    page: Range<usize>,
    /// The amount of entries to show per page
    count: usize,
    /// The total number of entries in the database
    total_entries: usize,
    /// The current view mode
    mode: ViewMode,
    /// The current state of the input buffer
    input: String,
    /// The state of the key list.
    list_state: ListState,
    /// Entries to show in the TUI.
    entries: PageEntries,
}

impl<'a> DbListTUI<'a> {
    /// Creates the list view with its first page already loaded.
    pub(crate) fn new(
        fetch: PageFetcher<'a>,
        skip: usize,
        count: usize,
        total_entries: usize,
        entries: PageEntries,
    ) -> Self {
        Self {
            fetch,
            page: skip..skip.saturating_add(count).min(total_entries),
            count,
            total_entries,
            mode: ViewMode::Normal,
            input: String::new(),
            list_state: ListState::default().with_selected(Some(0)),
            entries,
        }
    }

    /// Move to the next list selection
    fn next(&mut self) {
        self.list_state.select(Some(
            self.list_state
                .selected()
                .map(|i| if i >= self.entries.len().saturating_sub(1) { 0 } else { i + 1 })
                .unwrap_or(0),
        ));
    }

    /// Move to the previous list selection
    fn previous(&mut self) {
        self.list_state.select(Some(
            self.list_state
                .selected()
                .map(|i| if i == 0 { self.entries.len().saturating_sub(1) } else { i - 1 })
                .unwrap_or(0),
        ));
    }

    fn reset(&mut self) {
        self.list_state.select(Some(0));
    }

    /// Fetch the next page of items
    fn next_page(&mut self) {
        if self.page.end < self.total_entries {
            let start = self.page.end;
            self.page = start..start.saturating_add(self.count).min(self.total_entries);
            self.fetch_page();
        }
    }

    /// Fetch the previous page of items
    fn previous_page(&mut self) {
        if self.page.start > 0 {
            let end = self.page.start;
            self.page = end.saturating_sub(self.count)..end;
            self.fetch_page();
        }
    }

    /// Go to a specific page.
    fn go_to_page(&mut self, page: usize) {
        let start = self.count * page.min(self.total_entries.saturating_sub(1) / self.count);
        self.page = start..start.saturating_add(self.count).min(self.total_entries);
        self.fetch_page();
    }

    /// Fetch the current page
    fn fetch_page(&mut self) {
        if self.page.is_empty() {
            self.entries.clear();
        } else {
            self.entries = (self.fetch)(self.page.start, self.page.len());
        }
        self.reset();
    }

    /// Show the [`DbListTUI`] in the terminal.
    pub(crate) fn run(mut self) -> eyre::Result<()> {
        // Setup backend
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;

        // Run event loop
        let tick_rate = Duration::from_millis(250);
        let res = event_loop(&mut terminal, &mut self, tick_rate);

        // Restore terminal
        disable_raw_mode()?;
        execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
        terminal.show_cursor()?;

        // Handle errors
        if let Err(err) = res {
            error!("{err}");
        }

        Ok(())
    }
}

/// Run the event loop
fn event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut DbListTUI<'_>,
    tick_rate: Duration,
) -> io::Result<()>
where
    io::Error: From<B::Error>,
{
    let mut last_tick = Instant::now();
    let mut running = true;
    while running {
        // Render
        terminal.draw(|f| ui(f, app))?;

        // Calculate timeout
        let timeout =
            tick_rate.checked_sub(last_tick.elapsed()).unwrap_or_else(|| Duration::from_secs(0));

        // Poll events
        if crossterm::event::poll(timeout)? {
            running = !handle_event(app, event::read()?)?;
        }

        if last_tick.elapsed() >= tick_rate {
            last_tick = Instant::now();
        }
    }

    Ok(())
}

/// Handle incoming events
fn handle_event(app: &mut DbListTUI<'_>, event: Event) -> io::Result<bool> {
    if app.mode == ViewMode::GoToPage {
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => {
                    let input = std::mem::take(&mut app.input);
                    if let Ok(page) = input.parse() {
                        app.go_to_page(page);
                    }
                    app.mode = ViewMode::Normal;
                }
                KeyCode::Char(c) => {
                    app.input.push(c);
                }
                KeyCode::Backspace => {
                    app.input.pop();
                }
                KeyCode::Esc => app.mode = ViewMode::Normal,
                _ => {}
            }
        }

        return Ok(false)
    }

    match event {
        Event::Key(key) if key.kind == event::KeyEventKind::Press => match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            KeyCode::Down => app.next(),
            KeyCode::Up => app.previous(),
            KeyCode::Right => app.next_page(),
            KeyCode::Left => app.previous_page(),
            KeyCode::Char('G') => {
                app.mode = ViewMode::GoToPage;
            }
            _ => {}
        },
        Event::Key(_) => {}
        Event::Mouse(e) => match e.kind {
            MouseEventKind::ScrollDown => app.next(),
            MouseEventKind::ScrollUp => app.previous(),
            // TODO: This click event can be triggered outside of the list widget.
            MouseEventKind::Down(_) => {
                let new_idx = (e.row as usize + app.list_state.offset()).saturating_sub(1);
                if new_idx < app.entries.len() {
                    app.list_state.select(Some(new_idx));
                }
            }
            _ => {}
        },
        _ => {}
    }

    Ok(false)
}

/// Render the UI
fn ui(f: &mut Frame<'_>, app: &mut DbListTUI<'_>) {
    let outer_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(95), Constraint::Percentage(5)].as_ref())
        .split(f.area());

    // Columns
    {
        let inner_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(outer_chunks[0]);

        let key_length = format!("{}", app.page.end.saturating_sub(1)).len();

        let formatted_keys = app
            .entries
            .iter()
            .enumerate()
            .map(|(i, (k, _))| {
                ListItem::new(format!("[{:0>width$}]: {k}", i + app.page.start, width = key_length))
            })
            .collect::<Vec<_>>();

        let key_list = List::new(formatted_keys)
            .block(Block::default().borders(Borders::ALL).title(format!(
                "Keys (Showing entries {}-{} out of {} entries)",
                app.page.start,
                (app.page.start + app.entries.len()).saturating_sub(1),
                app.total_entries
            )))
            .style(Style::default().fg(Color::White))
            .highlight_style(Style::default().fg(Color::Cyan).add_modifier(Modifier::ITALIC))
            .highlight_symbol("➜ ");
        f.render_stateful_widget(key_list, inner_chunks[0], &mut app.list_state);

        let value_display = Paragraph::new(
            app.list_state
                .selected()
                .and_then(|selected| app.entries.get(selected))
                .map_or("No value selected", |(_, value)| value),
        )
        .block(Block::default().borders(Borders::ALL).title("Value (JSON)"))
        .wrap(Wrap { trim: false })
        .alignment(Alignment::Left);
        f.render_widget(value_display, inner_chunks[1]);
    }

    // Footer
    let footer = match app.mode {
        ViewMode::Normal => Paragraph::new(
            CMDS.iter().map(|(k, v)| format!("[{k}] {v}")).collect::<Vec<_>>().join(" | "),
        ),
        ViewMode::GoToPage => Paragraph::new(format!(
            "Go to page (max {}): {}",
            app.total_entries.saturating_sub(1) / app.count,
            app.input
        )),
    }
    .block(Block::default().borders(Borders::ALL))
    .alignment(match app.mode {
        ViewMode::Normal => Alignment::Center,
        ViewMode::GoToPage => Alignment::Left,
    })
    .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
    f.render_widget(footer, outer_chunks[1]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_back_across_zero_restores_the_initial_page() {
        let fetch = |skip: usize, len: usize| -> PageEntries {
            (skip..skip + len).map(|key| (key.to_string(), String::new())).collect()
        };
        let initial = fetch(2, 5);
        let mut app = DbListTUI::new(Box::new(fetch), 2, 5, 20, initial.clone());
        assert_eq!(app.entries, initial);
        assert_eq!(app.list_state.selected(), Some(0));

        app.previous_page();
        assert_eq!(app.entries, fetch(0, 2));
        app.next_page();
        assert_eq!(app.entries, initial);
    }

    #[test]
    fn known_empty_page_skips_fetch() {
        for skip in [0, 2] {
            let mut app = DbListTUI::new(
                Box::new(|_, _| panic!("fetched an empty page")),
                skip,
                5,
                skip,
                Vec::new(),
            );
            app.fetch_page();
            assert!(app.entries.is_empty());
        }
    }
}
