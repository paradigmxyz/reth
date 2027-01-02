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
    // Restore input before dropping the terminal. Cursor cleanup can panic on broken pipes.
    let mut terminal = None;
    let result = (|| {
        execute!(stdout(), EnterAlternateScreen)?;
        run(terminal.insert(DefaultTerminal::new(CrosstermBackend::new(stdout()))?))
    })();

    // Try both cleanup steps and prefer the original error if both return errors.
    let restore = disable_raw_mode().and(execute!(stdout(), LeaveAlternateScreen, Show));
    let value = result?;
    restore?;
    Ok(value)
}
