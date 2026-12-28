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
use reth_concurrency::sync::time::Instant;
use std::{io, time::Duration};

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

/// Formatted rows and the number of matches visited in snapshot order.
#[derive(Default)]
pub(super) struct Page {
    /// Rows to display in walk order.
    pub(super) entries: Vec<(String, String)>,
    /// Includes matches skipped before the first displayed row.
    pub(super) matched: usize,
}

impl Page {
    fn start(&self) -> usize {
        self.matched - self.entries.len()
    }
}

/// Fetches up to `len` rows after skipping `start` matches in the same snapshot.
type PageFetcher<'a> = Box<dyn FnMut(usize, usize) -> eyre::Result<Page> + 'a>;

pub(crate) struct DbListTUI<'a> {
    fetch: PageFetcher<'a>,
    page: Page,
    /// The number of entries requested per page.
    count: usize,
    /// Exact once a filtered read reaches the end, or immediately for an unfiltered table.
    total_entries: Option<usize>,
    /// The current view mode
    mode: ViewMode,
    /// The current state of the input buffer
    input: String,
    /// The state of the key list.
    list_state: ListState,
}

impl<'a> DbListTUI<'a> {
    /// Create a new database list TUI
    pub(super) fn new(
        fetch: PageFetcher<'a>,
        page: Page,
        count: usize,
        total_entries: Option<usize>,
    ) -> Self {
        Self {
            fetch,
            total_entries: total_entries.or((page.entries.len() < count).then_some(page.matched)),
            page,
            count,
            mode: ViewMode::Normal,
            input: String::new(),
            list_state: ListState::default().with_selected(Some(0)),
        }
    }

    /// Move to the next list selection
    fn next(&mut self) {
        self.list_state.select(Some(
            self.list_state
                .selected()
                .map(|i| if i >= self.page.entries.len().saturating_sub(1) { 0 } else { i + 1 })
                .unwrap_or(0),
        ));
    }

    /// Move to the previous list selection
    fn previous(&mut self) {
        self.list_state.select(Some(
            self.list_state
                .selected()
                .map(|i| if i == 0 { self.page.entries.len().saturating_sub(1) } else { i - 1 })
                .unwrap_or(0),
        ));
    }

    /// Fetch the next page of items
    fn next_page(&mut self) -> eyre::Result<()> {
        if self.total_entries.is_none_or(|total| self.page.matched < total) {
            self.fetch_page(self.page.matched, self.count)?;
        }
        Ok(())
    }

    /// Fetch the previous page of items.
    fn previous_page(&mut self) -> eyre::Result<()> {
        let end = self.page.start();
        if end > 0 {
            let start = end.saturating_sub(self.count);
            self.fetch_page(start, end - start)?;
        }
        Ok(())
    }

    /// Go to a specific page, clamping an out-of-range request to the last page.
    fn go_to_page(&mut self, page: usize) -> eyre::Result<()> {
        if self.total_entries.is_none() &&
            self.fetch_page(page.saturating_mul(self.count), self.count)?
        {
            return Ok(())
        }
        if let Some(total) = self.total_entries &&
            total > 0
        {
            let last_page = (total - 1) / self.count;
            self.fetch_page(page.min(last_page) * self.count, self.count)?;
        }
        Ok(())
    }

    /// Fetches up to `len` rows after skipping `start` matches and learns the total from a short
    /// page. Returns `false` and keeps the current page and selection if no rows are left.
    fn fetch_page(&mut self, start: usize, len: usize) -> eyre::Result<bool> {
        let len = self.total_entries.map_or(len, |total| len.min(total.saturating_sub(start)));
        let page = (self.fetch)(start, len)?;
        if page.entries.len() < len {
            self.total_entries = Some(page.matched);
        }
        if page.entries.is_empty() {
            return Ok(false)
        }
        self.page = page;
        self.list_state.select(Some(0));
        Ok(true)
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

        res
    }
}

/// Run the event loop
fn event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut DbListTUI<'_>,
    tick_rate: Duration,
) -> eyre::Result<()>
where
    io::Error: From<B::Error>,
{
    let mut last_tick = Instant::now();
    let mut running = true;
    while running {
        // Render
        terminal.draw(|f| ui(f, app)).map_err(io::Error::from)?;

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
fn handle_event(app: &mut DbListTUI<'_>, event: Event) -> eyre::Result<bool> {
    if app.mode == ViewMode::GoToPage {
        if let Event::Key(key) = event &&
            key.kind != event::KeyEventKind::Release
        {
            match key.code {
                KeyCode::Enter => {
                    let input = std::mem::take(&mut app.input);
                    if let Ok(page) = input.parse() {
                        app.go_to_page(page)?;
                    }
                    app.mode = ViewMode::Normal;
                }
                KeyCode::Char(c) => {
                    app.input.push(c);
                }
                KeyCode::Backspace => {
                    app.input.pop();
                }
                KeyCode::Esc => {
                    app.input.clear();
                    app.mode = ViewMode::Normal;
                }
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
            KeyCode::Right => app.next_page()?,
            KeyCode::Left => app.previous_page()?,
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
                if new_idx < app.page.entries.len() {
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
        .constraints([Constraint::Min(0), Constraint::Length(3)])
        .split(f.area());

    // Columns
    {
        let inner_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(outer_chunks[0]);

        let key_length = format!("{}", app.page.matched.saturating_sub(1)).len();

        let formatted_keys = app
            .page
            .entries
            .iter()
            .enumerate()
            .map(|(i, (k, _))| {
                ListItem::new(format!(
                    "[{:0>width$}]: {k}",
                    i + app.page.start(),
                    width = key_length
                ))
            })
            .collect::<Vec<_>>();

        let total = app
            .total_entries
            .map_or_else(|| format!("≥{}", app.page.matched), |total| total.to_string());
        let title = if app.page.entries.is_empty() {
            format!("Keys (No rows on this page out of {total} entries)")
        } else {
            format!(
                "Keys (Showing entries {}-{} out of {total} entries)",
                app.page.start(),
                app.page.matched - 1
            )
        };
        let key_list = List::new(formatted_keys)
            .block(Block::default().borders(Borders::ALL).title(title))
            .style(Style::default().fg(Color::White))
            .highlight_style(Style::default().fg(Color::Cyan).add_modifier(Modifier::ITALIC))
            .highlight_symbol("➜ ");
        f.render_stateful_widget(key_list, inner_chunks[0], &mut app.list_state);

        let value_display = Paragraph::new(
            app.list_state
                .selected()
                .and_then(|selected| app.page.entries.get(selected))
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
            app.total_entries.map_or_else(
                || "?".to_owned(),
                |total| (total.saturating_sub(1) / app.count).to_string()
            ),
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
    use crossterm::event::{KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::backend::TestBackend;

    fn page(start: usize, len: usize, total: usize) -> Page {
        let matched = start.saturating_add(len).min(total);
        Page {
            entries: (start..matched).map(|key| (key.to_string(), String::new())).collect(),
            matched,
        }
    }

    #[test]
    fn paging_back_across_zero_restores_the_initial_page() {
        let fetch = |start, len| Ok(page(start, len, 20));
        let mut app = DbListTUI::new(Box::new(fetch), page(2, 5, 20), 5, None);
        let initial = app.page.entries.clone();
        app.previous_page().unwrap();
        assert_eq!(app.page.entries, page(0, 2, 20).entries);
        assert_eq!(app.total_entries, None);
        app.next_page().unwrap();
        assert_eq!(app.page.entries, initial);
    }

    #[test]
    fn known_empty_page_skips_fetch() {
        for total in [0, 2] {
            let mut app = DbListTUI::new(
                Box::new(|_, _| panic!("fetched an empty page")),
                page(total, 5, total),
                5,
                None,
            );
            assert_eq!(app.total_entries, Some(total));
            app.next_page().unwrap();
            assert!(app.page.entries.is_empty());
        }
    }

    #[test]
    fn right_past_a_full_last_page_keeps_its_rows_and_selection() {
        let mut app = DbListTUI::new(Box::new(|_, _| Ok(page(2, 2, 2))), page(0, 2, 2), 2, None);
        app.next();
        app.next_page().unwrap();
        assert_eq!(app.total_entries, Some(2));
        assert_eq!(app.page.entries, page(0, 2, 2).entries);
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn go_to_page_discovers_the_total_and_clamps_to_the_last_page() {
        for total in [4, 5] {
            let mut app = DbListTUI::new(
                Box::new(|start, len| Ok(page(start, len, total))),
                page(0, 2, total),
                2,
                None,
            );
            app.go_to_page(usize::MAX).unwrap();
            assert_eq!(app.total_entries, Some(total));
            assert_eq!(app.page.entries, page((total - 1) / 2 * 2, 2, total).entries);
            app.go_to_page(0).unwrap();
            assert_eq!(app.page.entries, page(0, 2, total).entries);
        }
    }

    #[test]
    fn go_to_page_shows_the_cap_in_a_standard_terminal() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app =
            DbListTUI::new(Box::new(|start, len| Ok(page(start, len, 2))), page(0, 2, 2), 2, None);
        app.mode = ViewMode::GoToPage;
        for expected in ["Go to page (max ?):", "Go to page (max 0):"] {
            terminal.draw(|frame| ui(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            let footer = (1..79).map(|x| buffer[(x, 22)].symbol()).collect::<String>();
            assert_eq!(footer.trim(), expected);
            app.next_page().unwrap();
        }
    }

    #[test]
    fn go_to_page_ignores_key_releases() {
        let fetch = |start, len| Ok(page(start, len, 100));
        let mut app = DbListTUI::new(Box::new(fetch), page(0, 5, 100), 5, Some(100));
        for code in [KeyCode::Char('G'), KeyCode::Char('1'), KeyCode::Char('2'), KeyCode::Enter] {
            for kind in [KeyEventKind::Press, KeyEventKind::Release] {
                let key = KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind);
                assert!(!handle_event(&mut app, Event::Key(key)).unwrap());
            }
        }
        assert_eq!(app.page.entries, page(60, 5, 100).entries);
    }

    #[test]
    fn esc_clears_the_page_input() {
        let fetch = |start, len| Ok(page(start, len, 100));
        let mut app = DbListTUI::new(Box::new(fetch), page(0, 5, 100), 5, Some(100));
        for code in [
            KeyCode::Char('G'),
            KeyCode::Char('1'),
            KeyCode::Esc,
            KeyCode::Char('G'),
            KeyCode::Char('2'),
            KeyCode::Enter,
        ] {
            assert!(!handle_event(&mut app, Event::Key(code.into())).unwrap());
        }
        assert_eq!(app.page.entries, page(10, 5, 100).entries);
    }
}
