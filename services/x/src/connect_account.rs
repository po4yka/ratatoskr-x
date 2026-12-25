//! `ratatoskr-x-bookmarks connect`: connects the X account of one Ratatoskr user.
//!
//! The redirect address is a loopback address where nothing listens. The owner copies it from the
//! browser, so no route of the service and no relay of Edge takes part.

use std::io::{BufRead as _, Read as _, Write as _};
use std::sync::Arc;

use uuid::Uuid;
use x_core::config::XConfig;
use x_oauth::cipher::TokenCipher;
use x_oauth::connect::RedirectedAddress;
use x_oauth::error::{CipherError, FlowError};
use x_oauth::service::ConnectionService;
use x_oauth::token_client::TokenClient;
use x_persistence::database::Database;

use crate::bookmarks::{BookmarkCommandError, Report};

/// The longest address that is read.
const MAX_ADDRESS_BYTES: u64 = 16 * 1024;

/// The user of a `connect <user-uuid>` command line, or [`None`] for any other one.
#[must_use]
pub fn requested_user(arguments: &[String]) -> Option<Uuid> {
    match arguments {
        [command, user] if command == "connect" => user.parse().ok(),
        _ => None,
    }
}

/// Prints the consent address, reads the redirected address from standard input, and stores the
/// connection.
///
/// # Errors
/// When the configuration is incomplete, the owner or X refuses, or the grant cannot be stored.
pub async fn run(
    config: &XConfig,
    database: &Database,
    clock: Arc<dyn x_oauth::clock::Clock>,
    user: Uuid,
) -> Result<Report, BookmarkCommandError> {
    config.require_connection()?;
    let key = config
        .security
        .token_encryption_key
        .as_ref()
        .ok_or(CipherError::Key)?;
    let redirect_uri = config
        .oauth
        .redirect_uri
        .as_deref()
        .ok_or(FlowError::Configuration)?;
    let service = ConnectionService::new(
        database.clone(),
        TokenCipher::from_secret_key(key)?,
        TokenClient::new(&config.oauth)?,
        clock,
        config.oauth.clone(),
    );
    let connect = BookmarkCommandError::Connect;
    let address = service.begin_read_connection(user).await.map_err(connect)?;
    let pasted = ask(&address, redirect_uri)?;
    let redirected = RedirectedAddress::parse(redirect_uri, &pasted).map_err(connect)?;
    let account = service
        .finish_read_connection(user, &redirected)
        .await
        .map_err(connect)?;
    Ok(Report {
        text: format!("connected: account {account}\n"),
        exit_code: 0,
    })
}

/// Shows the consent address and reads one line.
fn ask(address: &str, redirect_uri: &str) -> Result<String, BookmarkCommandError> {
    let mut output = std::io::stdout().lock();
    write!(
        output,
        "Open this address in a browser that is signed in to X as the account to connect:\n\n\
         {address}\n\n\
         After the consent the browser opens {redirect_uri} and shows an error page, because \
         nothing listens there. That is expected.\n\
         Copy the whole address from the address bar, paste it here and press Enter. X accepts it \
         for 30 seconds only; after that, run this command again.\n"
    )?;
    output.flush()?;
    let mut pasted = String::new();
    std::io::stdin()
        .lock()
        .take(MAX_ADDRESS_BYTES)
        .read_line(&mut pasted)?;
    Ok(pasted)
}
