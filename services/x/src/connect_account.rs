//! `ratatoskr-x-bookmarks connect` and `disconnect`: the connection of the X account of one
//! Ratatoskr user.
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
use x_oauth::service::{ConnectionService, Revocation};
use x_oauth::token_client::TokenClient;
use x_persistence::database::Database;
use x_persistence::read_connections::account_of_user;
use x_sync::note_sync_block;

use crate::bookmarks::{BookmarkCommandError, Report};

/// The longest address that is read.
const MAX_ADDRESS_BYTES: u64 = 16 * 1024;

/// What to do with the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Connect, or connect again.
    Connect,
    /// End the connection.
    Disconnect,
}

/// The change and the user of a `connect <user-uuid>` or `disconnect <user-uuid>` command line, or
/// [`None`] for any other one.
#[must_use]
pub fn requested(arguments: &[String]) -> Option<(Change, Uuid)> {
    let [command, user] = arguments else {
        return None;
    };
    let change = match command.as_str() {
        "connect" => Change::Connect,
        "disconnect" => Change::Disconnect,
        _ => return None,
    };
    Some((change, user.parse().ok()?))
}

/// Runs one change of the connection of `user`.
///
/// # Errors
/// When the configuration is incomplete, the owner or X refuses a connection, or the change cannot
/// be stored.
pub async fn run(
    config: &XConfig,
    database: &Database,
    clock: Arc<dyn x_oauth::clock::Clock>,
    change: Change,
    user: Uuid,
) -> Result<Report, BookmarkCommandError> {
    config.require_connection()?;
    let key = config
        .security
        .token_encryption_key
        .as_ref()
        .ok_or(CipherError::Key)?;
    let service = ConnectionService::new(
        database.clone(),
        TokenCipher::from_secret_key(key)?,
        TokenClient::new(&config.oauth)?,
        clock,
        config.oauth.clone(),
    );
    match change {
        Change::Connect => connect(config, database, &service, user).await,
        Change::Disconnect => disconnect(database, &service, user).await,
    }
}

/// Ends the connection. The archive keeps the posts and bookmarks.
async fn disconnect(
    database: &Database,
    service: &ConnectionService,
    user: Uuid,
) -> Result<Report, BookmarkCommandError> {
    let Some(account) = account_of_user(database, user).await? else {
        return Ok(Report {
            text: "this user has no X account\n".to_owned(),
            exit_code: 0,
        });
    };
    let ended = service.revoke(account).await.map_err(|error| match error {
        FlowError::Persistence(source) => BookmarkCommandError::Persistence(source),
        other => BookmarkCommandError::Oauth(other),
    })?;
    let at_x = match ended {
        Revocation::NothingStored => "no token was stored",
        Revocation::Confirmed => "the tokens are erased here and revoked at X",
        Revocation::Unconfirmed => {
            "the tokens are erased here, but X did not confirm that it revoked them; remove the \
             app at https://x.com/settings/connected_apps"
        }
    };
    Ok(Report {
        text: format!("disconnected: account {account}; {at_x}\n"),
        exit_code: 0,
    })
}

/// Prints the consent address, reads the redirected address from standard input, and stores the
/// connection.
async fn connect(
    config: &XConfig,
    database: &Database,
    service: &ConnectionService,
    user: Uuid,
) -> Result<Report, BookmarkCommandError> {
    let redirect_uri = config
        .oauth
        .redirect_uri
        .as_deref()
        .ok_or(FlowError::Configuration)?;
    let connect = BookmarkCommandError::Connect;
    let address = service.begin_read_connection(user).await.map_err(connect)?;
    let pasted = ask(&address, redirect_uri)?;
    let redirected = RedirectedAddress::parse(redirect_uri, &pasted).map_err(connect)?;
    let account = service
        .finish_read_connection(user, &redirected)
        .await
        .map_err(connect)?;
    // The user hears of the next lost connection again.
    note_sync_block(database, account, None, chrono::Utc::now()).await?;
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
