//! The paid page source over `GET /2/users/{id}/bookmarks` of the official X API.
//!
//! X bills what an answer returns, so each request is charged to the daily limit with its worst case
//! before it leaves. A request that X may have billed is not sent a second time by this source.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::Value;
use sqlx::types::Uuid;

use x_budget::gate::{BudgetError, BudgetGate, Clock};
use x_budget::spend::{ResourcePrices, Spend, SpendError, SpendGate, SpendReservation};
use x_normalize::dto::{Envelope, MediaObject, PostObject, UserObject};
use x_oauth::cipher::{Purpose, TokenCipher};
use x_oauth::error::FlowError;
use x_oauth::payload::CredentialPayload;
use x_oauth::service::ConnectionService;
use x_persistence::database::Database;
use x_persistence::{credentials, rate_limits};

use crate::public_post::{MEDIA_FIELDS, TWEET_FIELDS, USER_FIELDS};
use crate::{BookmarkPage, BookmarkPageSource, BookmarkSourceError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A page of 100 long posts with their entities stays far below this.
const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROBLEM_BYTES: usize = 64 * 1024;
/// Requests for one page while the provider fails without billing: the first one and two more.
const MAX_ATTEMPTS: u32 = 3;
/// An access token that expires within this time is refreshed before its use.
const EXPIRY_MARGIN: TimeDelta = TimeDelta::seconds(60);
/// How long a rate limit is assumed to last when the answer states no reset time.
const DEFAULT_RATE_WINDOW: TimeDelta = TimeDelta::minutes(15);
/// The scopes that X requires for the bookmark list.
const REQUIRED_SCOPES: [&str; 3] = ["users.read", "tweet.read", "bookmark.read"];

type Failure = BookmarkSourceError;

/// What the source works with.
#[derive(Debug, Clone)]
pub struct OfficialBookmarkAccess {
    /// The archive with the credential and the last rate limit of the account.
    pub database: Database,
    /// The cipher of the stored credential.
    pub cipher: TokenCipher,
    /// Refreshes the credential.
    pub connections: ConnectionService,
    /// The request budget that a repeated request is charged to. The pass charges the first one.
    pub budget: BudgetGate,
    /// The daily limit in posts and in money.
    pub spend: SpendGate,
}

/// How pages are requested and priced.
#[derive(Debug, Clone)]
pub struct OfficialBookmarkSettings {
    /// The base URL of the X API.
    pub api_base_url: String,
    /// `max_results` of each request: 1 to 100.
    pub page_size: u32,
    /// The prices that turn an answer into money.
    pub prices: ResourcePrices,
    /// The pause before the first repeated request; the second one waits twice as long.
    pub retry_delay: Duration,
}

/// Why the source refuses to exist.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BookmarkSourceConfigError {
    /// The API base URL is not a URL.
    #[error("the X API base URL is invalid")]
    BaseUrl,
    /// X accepts 1 to 100 posts for each page.
    #[error("the page size must be between 1 and 100")]
    PageSize,
    /// A price of zero would let the daily limit in money admit everything.
    #[error("the price of a post and of a user must be above zero")]
    PriceMissing,
    /// No page could ever be requested.
    #[error(
        "the daily limit is below the worst case of one page: {posts} posts and {cost_microusd} \
         millionths of a dollar"
    )]
    LimitBelowOnePage {
        /// The posts of one full page.
        posts: i64,
        /// The highest price of one page.
        cost_microusd: i64,
    },
    /// The HTTP client could not be built.
    #[error("the bookmark HTTP client could not be built")]
    Client(#[source] reqwest::Error),
}

/// The bookmark list of one connected account at the official X API.
#[derive(Clone)]
pub struct OfficialBookmarkSource {
    account_id: Uuid,
    access: OfficialBookmarkAccess,
    settings: OfficialBookmarkSettings,
    worst_case: Spend,
    clock: Arc<dyn Clock>,
    http: reqwest::Client,
}

impl std::fmt::Debug for OfficialBookmarkSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OfficialBookmarkSource")
            .field("account_id", &self.account_id)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// An active credential as one request needs it.
struct Grant {
    provider_user_id: String,
    access_token: String,
    expires_at: Option<DateTime<Utc>>,
}

/// How one request ended.
enum Attempt {
    Page(BookmarkPage),
    Unauthorized,
    /// X did not process the request, so repeating it costs nothing.
    NotProcessed,
}

impl OfficialBookmarkSource {
    /// Builds the source for one account.
    ///
    /// # Errors
    /// When a setting is outside its range, a price is missing, or the daily limit cannot admit even
    /// one page.
    pub fn new(
        account_id: Uuid,
        access: OfficialBookmarkAccess,
        settings: OfficialBookmarkSettings,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, BookmarkSourceConfigError> {
        reqwest::Url::parse(&settings.api_base_url)
            .map_err(|_| BookmarkSourceConfigError::BaseUrl)?;
        if !(1..=100).contains(&settings.page_size) {
            return Err(BookmarkSourceConfigError::PageSize);
        }
        if settings.prices.post_microusd == 0 || settings.prices.user_microusd == 0 {
            return Err(BookmarkSourceConfigError::PriceMissing);
        }
        let worst_case = settings.prices.worst_case(settings.page_size);
        let limit = access.spend.limit();
        if limit.posts < worst_case.posts || limit.cost_microusd < worst_case.cost_microusd {
            return Err(BookmarkSourceConfigError::LimitBelowOnePage {
                posts: worst_case.posts,
                cost_microusd: worst_case.cost_microusd,
            });
        }
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(BookmarkSourceConfigError::Client)?;
        Ok(Self {
            account_id,
            access,
            settings,
            worst_case,
            clock,
            http,
        })
    }

    async fn page(&self, continuation: Option<&str>) -> Result<BookmarkPage, Failure> {
        let mut credential = self.credential().await?;
        let mut refreshed = false;
        if credential
            .expires_at
            .is_some_and(|expiry| expiry <= self.clock.now() + EXPIRY_MARGIN)
        {
            credential = self.refresh().await?;
            refreshed = true;
        }
        let mut attempts = 0;
        loop {
            match self.attempt(&credential, continuation).await? {
                Attempt::Page(page) => return Ok(page),
                Attempt::Unauthorized if refreshed => {
                    // A token that was just issued is refused, so the grant itself is gone.
                    self.require_reconnect().await?;
                    return Err(Failure::GrantRevoked);
                }
                Attempt::Unauthorized => {
                    credential = self.refresh().await?;
                    refreshed = true;
                }
                Attempt::NotProcessed => {
                    attempts += 1;
                    if attempts >= MAX_ATTEMPTS {
                        return Err(Failure::Unavailable);
                    }
                    tokio::time::sleep(self.settings.retry_delay * attempts).await;
                }
            }
            match self.access.budget.reserve(self.account_id, 1).await {
                Ok(_) => {}
                Err(BudgetError::Exhausted { reset_at }) => {
                    return Err(Failure::BudgetExhausted {
                        resets_at: reset_at,
                    });
                }
                Err(error) => return Err(local(error)),
            }
        }
    }

    /// Sends one request, with its worst case charged before it leaves.
    async fn attempt(
        &self,
        credential: &Grant,
        continuation: Option<&str>,
    ) -> Result<Attempt, Failure> {
        let blocked = rate_limits::blocked_until(
            self.access.database.pool(),
            self.account_id,
            self.clock.now(),
        )
        .await
        .map_err(local)?;
        if let Some(resets_at) = blocked {
            return Err(Failure::RateLimited { resets_at });
        }
        let url = self.url(&credential.provider_user_id, continuation)?;
        let reservation = match self.access.spend.reserve(self.worst_case).await {
            Ok(reservation) => reservation,
            Err(SpendError::LimitReached { resets_at }) => {
                return Err(Failure::DailyLimit { resets_at });
            }
            Err(error) => return Err(local(error)),
        };
        let sent = self
            .http
            .get(url)
            .bearer_auth(&credential.access_token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(error) if error.is_connect() => {
                self.settle(reservation, Spend::default()).await?;
                return Ok(Attempt::NotProcessed);
            }
            // X may have answered and billed. The worst case stays charged.
            Err(_) => return Err(Failure::Unavailable),
        };
        let limit = self.record_rate_limit(response.headers()).await?;
        if response.status().is_success() {
            return self
                .accept(response, reservation, continuation)
                .await
                .map(Attempt::Page);
        }
        // X bills only an answer that returns data.
        self.settle(reservation, Spend::default()).await?;
        self.refuse(response, limit, continuation.is_some()).await
    }

    fn url(
        &self,
        provider_user_id: &str,
        continuation: Option<&str>,
    ) -> Result<reqwest::Url, Failure> {
        // The id becomes a part of the path.
        if provider_user_id.is_empty() || !provider_user_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Failure::Local(
                "the provider user id of the account is not numeric".into(),
            ));
        }
        let endpoint = format!(
            "{}/2/users/{provider_user_id}/bookmarks",
            self.settings.api_base_url.trim_end_matches('/')
        );
        let mut url = reqwest::Url::parse(&endpoint).map_err(local)?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("max_results", &self.settings.page_size.to_string())
                .append_pair("tweet.fields", TWEET_FIELDS)
                .append_pair("user.fields", USER_FIELDS);
            // Each expanded object is billed. The author is needed to store a post; the posts that a
            // post refers to are not, so `referenced_tweets.id` is not expanded.
            if self.settings.prices.media_microusd.is_some() {
                query
                    .append_pair("expansions", "author_id,attachments.media_keys")
                    .append_pair("media.fields", MEDIA_FIELDS);
            } else {
                query.append_pair("expansions", "author_id");
            }
            if let Some(token) = continuation {
                query.append_pair("pagination_token", token);
            }
        }
        Ok(url)
    }

    /// Reads a successful answer and corrects the charge to what it holds.
    async fn accept(
        &self,
        response: reqwest::Response,
        reservation: SpendReservation,
        continuation: Option<&str>,
    ) -> Result<BookmarkPage, Failure> {
        let page = read_capped(response, MAX_PAGE_BYTES)
            .await
            .and_then(|body| ReadPage::parse(&body, continuation));
        let Some(page) = page else {
            tracing::warn!("the bookmark provider sent an answer that cannot be read");
            return Err(Failure::Unavailable);
        };
        let actual = self
            .settings
            .prices
            .cost(page.posts, page.users, page.media);
        self.settle(reservation, actual).await?;
        Ok(page.page)
    }

    /// Classifies an answer without data.
    async fn refuse(
        &self,
        response: reqwest::Response,
        limit: Option<RateLimit>,
        had_continuation: bool,
    ) -> Result<Attempt, Failure> {
        let status = response.status();
        let retry_after = header_number(response.headers(), "retry-after");
        let problem = read_capped(response, MAX_PROBLEM_BYTES)
            .await
            .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
            .and_then(|body| Some(body.get("type")?.as_str()?.to_owned()))
            .unwrap_or_default();
        tracing::warn!(
            status = status.as_u16(),
            "the bookmark provider refused a page"
        );
        if status == StatusCode::PAYMENT_REQUIRED
            || problem.ends_with("/usage-capped")
            || problem.ends_with("/credits")
        {
            return Err(Failure::CreditsExhausted);
        }
        match status {
            StatusCode::UNAUTHORIZED => Ok(Attempt::Unauthorized),
            StatusCode::FORBIDDEN => Err(Failure::PermissionRefused),
            StatusCode::TOO_MANY_REQUESTS => {
                let now = self.clock.now();
                let resets_at = limit
                    .map(|limit| limit.resets_at)
                    .or_else(|| now.checked_add_signed(TimeDelta::try_seconds(retry_after?)?))
                    .filter(|resets_at| *resets_at > now)
                    .unwrap_or(now + DEFAULT_RATE_WINDOW);
                self.store_rate_limit(RateLimit {
                    remaining: 0,
                    resets_at,
                })
                .await?;
                Err(Failure::RateLimited { resets_at })
            }
            StatusCode::BAD_REQUEST if had_continuation => Err(Failure::ContinuationRejected),
            StatusCode::REQUEST_TIMEOUT => Ok(Attempt::NotProcessed),
            _ if status.is_server_error() => Ok(Attempt::NotProcessed),
            _ => Err(Failure::Unavailable),
        }
    }

    async fn settle(&self, reservation: SpendReservation, actual: Spend) -> Result<(), Failure> {
        self.access
            .spend
            .settle(reservation, actual)
            .await
            .map_err(local)
    }

    async fn record_rate_limit(&self, headers: &HeaderMap) -> Result<Option<RateLimit>, Failure> {
        let limit = RateLimit::from_headers(headers);
        if let Some(limit) = limit {
            self.store_rate_limit(limit).await?;
        }
        Ok(limit)
    }

    async fn store_rate_limit(&self, limit: RateLimit) -> Result<(), Failure> {
        rate_limits::record(
            self.access.database.pool(),
            self.account_id,
            limit.remaining,
            limit.resets_at,
            self.clock.now(),
        )
        .await
        .map_err(local)
    }

    async fn credential(&self) -> Result<Grant, Failure> {
        type Row = (String, Vec<u8>, Vec<String>, Option<DateTime<Utc>>);
        let row: Option<Row> = sqlx::query_as(
            "select account.provider_user_id, credential.encrypted_payload, \
                    credential.granted_scopes, credential.expires_at \
             from x_archive.accounts account \
             join x_archive.credentials credential \
               on credential.account_id = account.id and credential.status = 'active' \
             where account.id = $1 and account.state = 'connected' \
             order by credential.created_at desc, credential.id desc limit 1",
        )
        .bind(self.account_id)
        .fetch_optional(self.access.database.pool())
        .await
        .map_err(local)?;
        let Some((provider_user_id, encrypted, scopes, expires_at)) = row else {
            return Err(Failure::GrantRevoked);
        };
        if !REQUIRED_SCOPES
            .iter()
            .all(|required| scopes.iter().any(|scope| scope == required))
        {
            return Err(Failure::PermissionRefused);
        }
        let opened = self
            .access
            .cipher
            .open(self.account_id, Purpose::Credential, &encrypted)
            .map_err(local)?;
        let payload = CredentialPayload::decode(&opened).map_err(local)?;
        Ok(Grant {
            provider_user_id,
            access_token: payload.access_token,
            expires_at,
        })
    }

    async fn refresh(&self) -> Result<Grant, Failure> {
        match self.access.connections.refresh(self.account_id, None).await {
            Ok(()) => self.credential().await,
            Err(
                FlowError::UpstreamInvalidation
                | FlowError::CredentialInactive
                | FlowError::RefreshReplay
                | FlowError::StaleRefreshToken,
            ) => Err(Failure::GrantRevoked),
            Err(FlowError::ClientRejected | FlowError::Configuration) => {
                Err(Failure::ClientRejected)
            }
            Err(
                FlowError::Transport
                | FlowError::TemporarilyUnavailable
                | FlowError::MalformedProviderResponse,
            ) => Err(Failure::Unavailable),
            Err(error) => Err(local(error)),
        }
    }

    async fn require_reconnect(&self) -> Result<(), Failure> {
        credentials::set_account_state(
            &self.access.database,
            self.account_id,
            "reauth_required",
            self.clock.now(),
        )
        .await
        .map_err(local)
    }
}

impl BookmarkPageSource for OfficialBookmarkSource {
    fn fetch_page<'a>(
        &'a self,
        continuation: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<BookmarkPage, BookmarkSourceError>> + Send + 'a>> {
        Box::pin(self.page(continuation))
    }

    /// X lists only the 800 newest bookmarks, and it has ended longer lists early. A page without a
    /// token is therefore no proof.
    fn proves_list_end(&self) -> bool {
        false
    }
}

/// The rate limit that an answer states.
#[derive(Debug, Clone, Copy)]
struct RateLimit {
    remaining: i32,
    resets_at: DateTime<Utc>,
}

impl RateLimit {
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let remaining = header_number(headers, "x-rate-limit-remaining")?;
        let resets_at = header_number(headers, "x-rate-limit-reset")?;
        Some(Self {
            remaining: i32::try_from(remaining).ok()?,
            resets_at: DateTime::from_timestamp(resets_at, 0)?,
        })
    }
}

/// A readable answer with the counts that X bills.
struct ReadPage {
    page: BookmarkPage,
    posts: i64,
    users: i64,
    media: i64,
}

impl ReadPage {
    /// Reads an answer tolerantly: one object of an unknown shape is left out and counted, because
    /// the rest of the page is paid for. An answer without `meta.result_count` is no bookmark list.
    fn parse(body: &[u8], continuation: Option<&str>) -> Option<Self> {
        let mut answer: Value = serde_json::from_slice(body).ok()?;
        let stated = answer.pointer("/meta/result_count")?.as_i64()?;
        let next_token = answer
            .pointer("/meta/next_token")
            .and_then(Value::as_str)
            // A token that leads back to this page would never end the pass.
            .filter(|token| !token.is_empty() && Some(*token) != continuation)
            .map(ToOwned::to_owned);
        let withheld = withheld_posts(&answer);
        let (posts, unreadable) = keep_readable::<PostObject>(answer.get_mut("data"));
        let (users, _) = keep_readable::<UserObject>(answer.pointer_mut("/includes/users"));
        let (media, _) = keep_readable::<MediaObject>(answer.pointer_mut("/includes/media"));
        let mut envelope: Envelope = serde_json::from_value(answer).ok()?;
        let referenced = i64::try_from(envelope.included_tweets().len()).ok()?;
        let skipped = withheld + unreadable + envelope.drop_unusable_posts();
        Some(Self {
            page: BookmarkPage::new(envelope, next_token).with_skipped(skipped),
            posts: posts.max(stated) + referenced,
            users,
            media,
        })
    }
}

/// Counts the posts that only `errors` names. X answers 200 and withholds a post whose account is
/// suspended, deleted or protected. A problem of another resource, such as an author, is no post.
fn withheld_posts(answer: &Value) -> usize {
    let objects = |member: &str| {
        answer
            .get(member)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let returned: HashSet<&str> = objects("data")
        .filter_map(|post| post.get("id")?.as_str())
        .collect();
    objects("errors")
        .filter(|problem| {
            problem
                .get("resource_type")
                .and_then(Value::as_str)
                .is_none_or(|kind| matches!(kind, "tweet" | "post"))
        })
        .filter_map(|problem| {
            problem
                .get("resource_id")
                .or_else(|| problem.get("value"))?
                .as_str()
        })
        .filter(|id| !returned.contains(id))
        .collect::<HashSet<_>>()
        .len()
}

/// Removes the objects that do not decode as `T`. Returns how many objects there were, and how many
/// were removed.
fn keep_readable<T: serde::de::DeserializeOwned>(objects: Option<&mut Value>) -> (i64, usize) {
    let Some(objects) = objects.and_then(Value::as_array_mut) else {
        return (0, 0);
    };
    let before = objects.len();
    objects.retain(|object| serde_json::from_value::<T>(object.clone()).is_ok());
    (
        i64::try_from(before).unwrap_or(i64::MAX),
        before - objects.len(),
    )
}

fn header_number(headers: &HeaderMap, name: &str) -> Option<i64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// Reads a body up to `limit` bytes, or [`None`] when it is longer or breaks off.
async fn read_capped(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len().saturating_add(chunk.len()) > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// Wraps a local fault. Its text names no token, post or address.
fn local(error: impl std::error::Error + Send + Sync + 'static) -> Failure {
    Failure::Local(Box::new(error))
}
