//! The commands of `ratatoskr-x-bookmarks`: paid reads of the official bookmark list.
//!
//! Each command ends with a text for the operator and an exit status that a timer can act on.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;
use x_budget::gate::{BudgetClass, BudgetError, BudgetGate, Clock};
use x_budget::spend::{ResourcePrices, Spend, SpendError, SpendGate};
use x_core::config::XConfig;
use x_core::error::ConfigError;
use x_oauth::cipher::TokenCipher;
use x_oauth::error::{CipherError, FlowError};
use x_oauth::service::ConnectionService;
use x_oauth::token_client::TokenClient;
use x_persistence::credentials;
use x_persistence::database::Database;
use x_persistence::error::PersistenceError;
use x_sync::{
    BookmarkSnapshotService, BookmarkSourceConfigError, IncrementalOutcome, IncrementalScanService,
    OfficialBookmarkAccess, OfficialBookmarkSettings, OfficialBookmarkSource,
    SCHEDULED_BOOKMARK_SCAN_COMMAND, ScheduledScan, SnapshotError, SnapshotOutcome, StopReason,
    SyncBlock, note_lost_connections, note_sync_block, run_totals,
};

/// How the program is called.
pub const USAGE: &str = "\
ratatoskr-x-bookmarks connect <user-uuid>
ratatoskr-x-bookmarks disconnect <user-uuid>
ratatoskr-x-bookmarks <command> [--account <uuid>]

`connect` connects the X account of a Ratatoskr user, or connects it again. It prints an address for
the browser and reads the redirected address from standard input, never from an argument.
`disconnect` erases the stored tokens and asks X to revoke them. The archive stays.

Commands:
  sync             read the newest bookmarks up to one that is already known, for every
                   connected account when none is named
  estimate         print what a full pass can cost; sends nothing to X
  full-pass        the same as `estimate`
  full-pass --yes  read the whole list, or continue an interrupted full pass

Each request to X costs money. The limits and prices are RATATOSKR__LIVE_BOOKMARKS__* keys.

Exit status: 0 finished; 75 stopped, run the same command again later; 77 stopped, the owner must
act first; 78 configuration rejected; 64 wrong usage; 1 any other failure.
";

/// Finished.
const EXIT_OK: u8 = 0;
/// `EX_TEMPFAIL`: the same command can go on later.
const EXIT_LATER: u8 = 75;
/// `EX_NOPERM`: only the owner can change what stopped the command.
const EXIT_OWNER: u8 = 77;

/// X lists at most this many of the newest bookmarks.
const LISTED_BOOKMARKS: u32 = 800;
/// The pause before the first repeated request.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// What to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Read the newest bookmarks.
    Sync,
    /// Print the cost of a full pass.
    Estimate,
    /// Read the whole list.
    FullPass,
}

/// One parsed command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invocation {
    /// What to do.
    pub command: Command,
    /// The account, when the caller named one.
    pub account: Option<Uuid>,
}

/// The command line is not one of [`USAGE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the command line is not valid")]
pub struct UsageError;

impl Invocation {
    /// Parses the arguments after the program name.
    ///
    /// # Errors
    /// [`UsageError`] for anything outside [`USAGE`].
    pub fn parse(arguments: &[String]) -> Result<Self, UsageError> {
        let (command, mut rest) = arguments.split_first().ok_or(UsageError)?;
        let mut confirmed = false;
        let mut account = None;
        while let Some((argument, tail)) = rest.split_first() {
            rest = tail;
            match argument.as_str() {
                "--yes" if command == "full-pass" && !confirmed => confirmed = true,
                "--account" if account.is_none() => {
                    let (value, tail) = rest.split_first().ok_or(UsageError)?;
                    account = Some(value.parse().map_err(|_| UsageError)?);
                    rest = tail;
                }
                _ => return Err(UsageError),
            }
        }
        let command = match command.as_str() {
            "sync" => Command::Sync,
            "full-pass" if confirmed => Command::FullPass,
            "estimate" | "full-pass" => Command::Estimate,
            _ => return Err(UsageError),
        };
        Ok(Self { command, account })
    }
}

/// Why a command could not run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BookmarkCommandError {
    /// The configuration lacks a key that paid reads need, or holds an unusable one.
    #[error("{0}")]
    Config(#[from] ConfigError),
    /// The limits, prices or page size cannot work together.
    #[error("live_bookmarks: {0}")]
    Source(#[from] BookmarkSourceConfigError),
    /// The request budget is unusable.
    #[error("budgets: {0}")]
    Budget(#[from] BudgetError),
    /// The token encryption key is unusable.
    #[error("security.token_encryption_key: {0}")]
    Cipher(#[from] CipherError),
    /// The OAuth endpoints are unusable.
    #[error("oauth: {0}")]
    Oauth(#[from] FlowError),
    /// The terminal could not be written or read.
    #[error("the terminal could not be used")]
    Terminal(#[from] std::io::Error),
    /// The account was not connected.
    #[error("not connected: {0}{scopes}", scopes = missing_scopes(.0))]
    Connect(#[source] FlowError),
    /// No account is connected.
    #[error("no X account is connected; `connect` connects one")]
    NoAccount,
    /// Several accounts are connected.
    #[error("several X accounts are connected; name one with --account")]
    AccountRequired,
    /// The daily count could not be read.
    #[error(transparent)]
    Spend(#[from] SpendError),
    /// The database failed.
    #[error(transparent)]
    Persistence(#[from] PersistenceError),
    /// The pass failed locally.
    #[error(transparent)]
    Pass(#[from] SnapshotError),
}

impl BookmarkCommandError {
    /// The process exit status of this failure.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Config(_)
            | Self::Source(_)
            | Self::Budget(_)
            | Self::Cipher(_)
            | Self::Oauth(_) => 78,
            Self::Connect(
                FlowError::ConsentRefused
                | FlowError::Downgrade { .. }
                | FlowError::ProviderIdentityMismatch
                | FlowError::ClientRejected,
            )
            | Self::NoAccount => EXIT_OWNER,
            Self::Connect(FlowError::Persistence(_) | FlowError::Cipher(_)) => 1,
            Self::AccountRequired => 64,
            Self::Connect(_) | Self::Pass(SnapshotError::AlreadyRunning) => EXIT_LATER,
            Self::Terminal(_) | Self::Spend(_) | Self::Persistence(_) | Self::Pass(_) => 1,
        }
    }
}

/// The scopes that a smaller grant lacks. They are names of the configuration and no secret.
fn missing_scopes(error: &FlowError) -> String {
    match error {
        FlowError::Downgrade { missing_scopes } => {
            format!("; missing: {}", missing_scopes.join(" "))
        }
        _ => String::new(),
    }
}

/// The end of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Lines for the operator. They hold counts and states, and no content of X.
    pub text: String,
    /// The process exit status.
    pub exit_code: u8,
}

/// Runs one command against the configured API.
///
/// # Errors
/// When the configuration, the account or a local operation prevents the command. A stop that X or
/// a limit causes is a [`Report`].
pub async fn run<C>(
    config: &XConfig,
    database: &Database,
    clock: Arc<C>,
    invocation: Invocation,
) -> Result<Report, BookmarkCommandError>
where
    C: Clock + x_oauth::clock::Clock + 'static,
{
    if invocation.command == Command::Sync {
        return sync(config, database, clock, invocation.account).await;
    }
    let account = choose_account(database, invocation.account).await?;
    let reads = Reads::new(config, database, clock, account)?;
    match invocation.command {
        Command::FullPass => reads.full_pass().await,
        Command::Sync | Command::Estimate => reads.estimate().await,
    }
}

/// Syncs the named account, or each connected one after the other. A stop of one account does not
/// keep the next from its turn, and the exit status is the one that asks for the most.
async fn sync<C>(
    config: &XConfig,
    database: &Database,
    clock: Arc<C>,
    named: Option<Uuid>,
) -> Result<Report, BookmarkCommandError>
where
    C: Clock + x_oauth::clock::Clock + 'static,
{
    note_lost_connections(database, Clock::now(clock.as_ref())).await?;
    let accounts = match named {
        Some(account) => vec![account],
        None => credentials::connected_accounts(database).await?,
    };
    if accounts.is_empty() {
        return Err(BookmarkCommandError::NoAccount);
    }
    let several = accounts.len() > 1;
    let mut whole = Report {
        text: String::new(),
        exit_code: EXIT_OK,
    };
    for account in accounts {
        let report = Reads::new(config, database, clock.clone(), account)?
            .sync()
            .await?;
        if several {
            let _ = writeln!(whole.text, "Account {account}:");
        }
        whole.text.push_str(&report.text);
        whole.exit_code = whole.exit_code.max(report.exit_code);
    }
    Ok(whole)
}

async fn choose_account(
    database: &Database,
    named: Option<Uuid>,
) -> Result<Uuid, BookmarkCommandError> {
    if let Some(account) = named {
        return Ok(account);
    }
    match credentials::connected_accounts(database).await?.as_slice() {
        [] => Err(BookmarkCommandError::NoAccount),
        [account] => Ok(*account),
        _ => Err(BookmarkCommandError::AccountRequired),
    }
}

/// Everything that one command needs for one account.
struct Reads {
    database: Database,
    account: Uuid,
    budget: BudgetGate,
    spend: SpendGate,
    settings: OfficialBookmarkSettings,
    source: OfficialBookmarkSource,
    clock: Arc<dyn Clock>,
}

impl Reads {
    fn new<C>(
        config: &XConfig,
        database: &Database,
        clock: Arc<C>,
        account: Uuid,
    ) -> Result<Self, BookmarkCommandError>
    where
        C: Clock + x_oauth::clock::Clock + 'static,
    {
        let limits = config.require_live_bookmarks()?;
        let key = config
            .security
            .token_encryption_key
            .as_ref()
            .ok_or(CipherError::Key)?;
        let cipher = TokenCipher::from_secret_key(key)?;
        let connections = ConnectionService::new(
            database.clone(),
            cipher.clone(),
            TokenClient::new(&config.oauth)?,
            clock.clone(),
            config.oauth.clone(),
        );
        let clock: Arc<dyn Clock> = clock;
        let budget = BudgetGate::with_clock(
            database.clone(),
            BudgetClass::Read,
            config.budgets.request_cap_per_window,
            i64::try_from(config.budgets.window_seconds).unwrap_or(i64::MAX),
            Arc::clone(&clock),
        )?;
        let limit = Spend {
            posts: i64::from(limits.daily_posts),
            cost_microusd: i64::from(limits.daily_cost_microusd),
        };
        let spend = SpendGate::new(database.clone(), limit, Arc::clone(&clock));
        let settings = OfficialBookmarkSettings {
            api_base_url: config.live_bookmarks.api_base_url.clone(),
            page_size: config.live_bookmarks.page_size,
            prices: ResourcePrices {
                post_microusd: limits.post_price_microusd,
                user_microusd: limits.user_price_microusd,
                media_microusd: config.live_bookmarks.media_price_microusd,
            },
            retry_delay: RETRY_DELAY,
        };
        let access = OfficialBookmarkAccess {
            database: database.clone(),
            cipher,
            connections,
            budget: budget.clone(),
            spend: spend.clone(),
        };
        let source =
            OfficialBookmarkSource::new(account, access, settings.clone(), Arc::clone(&clock))?;
        Ok(Self {
            database: database.clone(),
            account,
            budget,
            spend,
            settings,
            source,
            clock,
        })
    }

    /// Stores what blocks the sync of this account now, and tells its user when that is new.
    async fn note(&self, block: Option<SyncBlock>) -> Result<(), BookmarkCommandError> {
        Ok(note_sync_block(&self.database, self.account, block, self.clock.now()).await?)
    }

    async fn sync(&self) -> Result<Report, BookmarkCommandError> {
        // X may return fewer posts than a page holds, so the bound leaves room for short pages.
        let pages = self.list_pages() * 2 + 2;
        let scan = IncrementalScanService::new(
            self.database.clone(),
            self.budget.clone(),
            Arc::clone(&self.clock),
            pages,
            pages,
        );
        let selected = scan
            .scheduled_scan(SCHEDULED_BOOKMARK_SCAN_COMMAND, self.account)
            .await?;
        if selected == ScheduledScan::FullSnapshot {
            self.note(Some(SyncBlock::FullPass)).await?;
            return Ok(needs_full_pass());
        }
        let mut text = String::new();
        // A continued scan ends below the bookmarks that were added since it started, and a rejected
        // token leaves nothing to continue. Both need one more scan from the newest bookmark.
        let mut exit_code = EXIT_OK;
        // The last scan decides what the user hears. A stop that says nothing lasting changes nothing.
        let mut found = None;
        for last in [false, true] {
            let outcome = match scan.run(self.account, &self.source).await {
                Err(SnapshotError::AlreadyRunning) => return Ok(already_running()),
                outcome => outcome?,
            };
            let (run_id, state, again) = match outcome {
                IncrementalOutcome::Completed {
                    run_id,
                    resumed,
                    older_unread,
                } => {
                    exit_code = EXIT_OK;
                    found = Some(None);
                    let state = if older_unread {
                        "completed; this first scan left older bookmarks unread, `full-pass` reads \
                         them"
                            .to_owned()
                    } else {
                        "completed".to_owned()
                    };
                    (run_id, state, resumed)
                }
                IncrementalOutcome::Incomplete { run_id, reason } => {
                    exit_code = exit_code_of(reason);
                    found = SyncBlock::of(reason).map(Some);
                    let again = reason == StopReason::ContinuationRejected;
                    (run_id, describe_stop(reason), again)
                }
                IncrementalOutcome::RequiresFullSnapshot { .. } => {
                    self.note(Some(SyncBlock::FullPass)).await?;
                    return Ok(needs_full_pass());
                }
            };
            self.describe_run(&mut text, &state, run_id).await?;
            if last || !again {
                break;
            }
        }
        if let Some(block) = found {
            self.note(block).await?;
        }
        self.describe_day(&mut text).await?;
        Ok(Report { text, exit_code })
    }

    async fn full_pass(&self) -> Result<Report, BookmarkCommandError> {
        let pass = self.full_pass_service();
        let unfinished = pass.unfinished_run(self.account).await?;
        let mut text = String::new();
        let (run_id, state, exit_code) = match pass
            .run(self.account, &self.source, unfinished)
            .await?
        {
            SnapshotOutcome::Listed { run_id, not_seen } => {
                let state = format!(
                    "completed; X did not list {not_seen} bookmarks of the archive, which stay \
                         because this is no proof of removal"
                );
                (run_id, state, EXIT_OK)
            }
            SnapshotOutcome::Completed { run_id, .. } => (run_id, "completed".to_owned(), EXIT_OK),
            SnapshotOutcome::Incomplete { run_id, reason } => {
                (run_id, describe_stop(reason), exit_code_of(reason))
            }
        };
        if exit_code == EXIT_OK {
            self.note(None).await?;
        }
        self.describe_run(&mut text, &state, run_id).await?;
        self.describe_day(&mut text).await?;
        Ok(Report { text, exit_code })
    }

    async fn estimate(&self) -> Result<Report, BookmarkCommandError> {
        let used = self.spend.used_today().await?;
        let unfinished = self
            .full_pass_service()
            .unfinished_run(self.account)
            .await?
            .is_some();
        let worst = self.settings.prices.worst_case(LISTED_BOOKMARKS);
        let posts_only = self.settings.prices.cost(i64::from(LISTED_BOOKMARKS), 0, 0);
        let page = self.settings.prices.worst_case(self.settings.page_size);
        let limit = self.spend.limit();
        // The source refuses to exist when a day cannot admit one page, so neither is zero.
        let pages_per_day =
            (limit.posts / page.posts).min(limit.cost_microusd / page.cost_microusd);
        let pages = i64::from(self.list_pages());
        let days = pages.div_euclid(pages_per_day)
            + i64::from(pages.rem_euclid(pages_per_day) > 0)
            + i64::from(used != Spend::default());
        let mut text = String::new();
        let _ = writeln!(
            text,
            "A full pass reads at most {LISTED_BOOKMARKS} posts, the newest that X lists, in \
             requests of up to {}.",
            self.settings.page_size
        );
        let _ = writeln!(
            text,
            "It costs at most {}, when each post has another author. The posts alone cost {}.",
            dollars(worst.cost_microusd),
            dollars(posts_only.cost_microusd)
        );
        let _ = writeln!(text, "With the daily limit it takes at most {days} days.");
        if unfinished {
            let _ = writeln!(
                text,
                "An interrupted pass exists. It continues where it stopped and costs less."
            );
        }
        self.describe_day(&mut text).await?;
        let _ = writeln!(text, "Nothing was read. `full-pass --yes` starts the pass.");
        Ok(Report {
            text,
            exit_code: EXIT_OK,
        })
    }

    fn full_pass_service(&self) -> BookmarkSnapshotService {
        BookmarkSnapshotService::new(
            self.database.clone(),
            self.budget.clone(),
            Arc::clone(&self.clock),
        )
    }

    /// Requests that the whole list needs when every page is full.
    fn list_pages(&self) -> u32 {
        LISTED_BOOKMARKS.div_ceil(self.settings.page_size)
    }

    async fn describe_run(
        &self,
        text: &mut String,
        state: &str,
        run_id: Uuid,
    ) -> Result<(), BookmarkCommandError> {
        let totals = run_totals(&self.database, run_id).await?;
        let _ = writeln!(
            text,
            "{state}\nRun {run_id}: {} pages, {} posts, {} posts not stored or not published.",
            totals.pages, totals.posts, totals.skipped
        );
        Ok(())
    }

    async fn describe_day(&self, text: &mut String) -> Result<(), BookmarkCommandError> {
        let used = self.spend.used_today().await?;
        let limit = self.spend.limit();
        let _ = writeln!(
            text,
            "Today (UTC): {} of {} posts, {} of {}.",
            used.posts,
            limit.posts,
            dollars(used.cost_microusd),
            dollars(limit.cost_microusd)
        );
        Ok(())
    }
}

fn already_running() -> Report {
    Report {
        text: "another pass of this account is running\n".to_owned(),
        exit_code: EXIT_LATER,
    }
}

fn needs_full_pass() -> Report {
    Report {
        text: "full_snapshot_required: a scan did not reach a known bookmark; run `full-pass`\n"
            .to_owned(),
        exit_code: EXIT_OWNER,
    }
}

fn describe_stop(reason: StopReason) -> String {
    let mut text = format!("stopped: {}", reason.as_str());
    if let Some(resets_at) = reason.resets_at() {
        let _ = write!(text, " until {}", resets_at.format("%Y-%m-%dT%H:%M:%SZ"));
    }
    let action = match reason {
        StopReason::GrantRevoked => "; `connect` the X account again",
        StopReason::PermissionRefused => {
            "; `connect` the X account again with the scopes users.read, tweet.read and bookmark.read"
        }
        StopReason::ClientRejected => "; check oauth.client_id and oauth.client_secret",
        StopReason::CreditsExhausted => {
            "; check the credits and the spending limit in the X console"
        }
        _ => "",
    };
    text.push_str(action);
    text
}

fn exit_code_of(reason: StopReason) -> u8 {
    match reason {
        StopReason::GrantRevoked
        | StopReason::PermissionRefused
        | StopReason::ClientRejected
        | StopReason::CreditsExhausted => EXIT_OWNER,
        _ => EXIT_LATER,
    }
}

/// Millionths of a dollar as dollars, with at least two decimals.
fn dollars(microusd: i64) -> String {
    let fraction = format!("{:06}", microusd.rem_euclid(1_000_000));
    let trimmed = fraction.trim_end_matches('0');
    format!("${}.{trimmed:0<2}", microusd.div_euclid(1_000_000))
}
