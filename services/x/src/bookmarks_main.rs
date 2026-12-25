//! `ratatoskr-x-bookmarks`: reads the bookmark list of a connected account through the paid X API.

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;

use ratatoskr_x::bookmarks::{self, BookmarkCommandError, Invocation, Report, USAGE};
use x_persistence::database::Database;

/// The wall clock behind both clock traits.
#[derive(Debug)]
struct WallClock;

impl x_budget::gate::Clock for WallClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        x_budget::gate::SystemClock.now()
    }
}

impl x_oauth::clock::Clock for WallClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        x_oauth::clock::SystemClock.now()
    }
}

async fn run(invocation: Invocation) -> Result<Report, BookmarkCommandError> {
    let config = x_core::config::load()?;
    config.require_live_bookmarks()?;
    let database = Database::connect(&config.database.url, config.database.max_connections).await?;
    bookmarks::run(&config, &database, Arc::new(WallClock), invocation).await
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    if matches!(arguments.as_slice(), [help] if help == "--help" || help == "-h") {
        return write_out(USAGE, 0);
    }
    let Ok(invocation) = Invocation::parse(&arguments) else {
        eprint!("{USAGE}");
        return ExitCode::from(64);
    };
    match run(invocation).await {
        Ok(report) => write_out(&report.text, report.exit_code),
        Err(error) => {
            eprintln!("ratatoskr-x-bookmarks: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

fn write_out(text: &str, exit_code: u8) -> ExitCode {
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => ExitCode::from(exit_code),
        Err(_) => ExitCode::FAILURE,
    }
}
