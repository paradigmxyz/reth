use crossterm::{
    cursor::Show,
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, DefaultTerminal};
use std::io::stdout;

/// Restore the terminal even if entering the alternate screen or querying its size fails.
pub(crate) fn run_tui<T>(
    run: impl FnOnce(&mut DefaultTerminal) -> eyre::Result<T>,
) -> eyre::Result<T> {
    enable_raw_mode()?;
    let result = (|| {
        execute!(stdout(), EnterAlternateScreen)?;
        let mut terminal = DefaultTerminal::new(CrosstermBackend::new(stdout()))?;
        run(&mut terminal)
    })();

    // A broken output pipe must not prevent restoring input or mask the original error.
    let restore = disable_raw_mode().and(execute!(stdout(), LeaveAlternateScreen, Show));
    let value = result?;
    restore?;
    Ok(value)
}
