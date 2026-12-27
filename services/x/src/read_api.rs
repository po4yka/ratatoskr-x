//! The product listener: the read routes below `/v1/x`, which Edge proxies unchanged, the
//! capability document beside them, and the internal route of [`crate::restatements`].
//!
//! Edge authenticates the user and names them in `x-ratatoskr-user-id`. The listener is loopback
//! only, so the header is trusted. Every answer is `no-store`, and every refusal is a contract error
//! envelope, because Edge replaces any other error with its own.

use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::DateTime;
use ratatoskr_error_contracts::{ErrorCode, ErrorEnvelope};
use ratatoskr_identifiers::SafeMessage;
use serde::Serialize;
use uuid::Uuid;
use x_persistence::database::Database;
use x_sync::library::{self, LibraryError, ListedPost, PageKey, Post};

use crate::restatements;

const USER_HEADER: &str = "x-ratatoskr-user-id";
const DEFAULT_LIMIT: u8 = 25;
const MAX_LIMIT: u8 = 100;
/// The list that a cursor belongs to, so that another list refuses it.
const POSTS_CURSOR: &str = "p";

type Parameters = Result<Query<Vec<(String, String)>>, QueryRejection>;
type Identifier = Result<Path<Uuid>, PathRejection>;

/// Builds the router of the product listener. `reads_links` says whether the service can read a
/// captured link that came without a text.
pub fn product_router(database: Database, reads_links: bool) -> Router {
    Router::new()
        .route("/v1/x/posts", get(posts))
        .route("/v1/x/posts/{source_id}", get(post))
        .route(
            "/v1/capabilities",
            get(async move || Json(Capabilities::new(reads_links))),
        )
        .merge(restatements::router())
        .fallback(async || Refusal::NoRoute)
        .method_not_allowed_fallback(async || Refusal::MethodNotAllowed)
        .layer(middleware::map_response(no_store))
        .with_state(database)
}

async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Serialize)]
struct Capabilities {
    service: &'static str,
    capabilities: Vec<&'static str>,
}

impl Capabilities {
    fn new(reads_links: bool) -> Self {
        let mut capabilities = vec!["posts.read", "capture.text"];
        if reads_links {
            capabilities.push("capture.link");
        }
        Self {
            service: "x",
            capabilities,
        }
    }
}

#[derive(Serialize)]
struct List<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

async fn posts(
    State(database): State<Database>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<List<ListedPost>>, Refusal> {
    let owner = caller(&headers)?;
    let (after, limit) = page_request(parameters)?;
    let page = library::posts_page(&database, owner, after, limit).await?;
    Ok(Json(List {
        items: page.items,
        next_cursor: page.next.as_ref().map(encode_cursor),
    }))
}

async fn post(
    State(database): State<Database>,
    headers: HeaderMap,
    source_id: Identifier,
    parameters: Parameters,
) -> Result<Json<Post>, Refusal> {
    let owner = caller(&headers)?;
    let Query(parameters) = parameters.map_err(|_| Refusal::Invalid)?;
    if !parameters.is_empty() {
        return Err(Refusal::Invalid);
    }
    let Path(source_id) = source_id.map_err(|_| Refusal::Invalid)?;
    let post = library::post(&database, owner, source_id).await?;
    post.map(Json).ok_or(Refusal::NoPost)
}

/// The user that Edge names, exactly once.
fn caller(headers: &HeaderMap) -> Result<Uuid, Refusal> {
    let mut values = headers.get_all(USER_HEADER).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(Refusal::Unauthenticated);
    };
    value
        .to_str()
        .ok()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(Refusal::Unauthenticated)
}

fn page_request(parameters: Parameters) -> Result<(Option<PageKey>, u8), Refusal> {
    let Query(parameters) = parameters.map_err(|_| Refusal::Invalid)?;
    let mut limit = None;
    let mut after = None;
    for (name, value) in parameters {
        match name.as_str() {
            "limit" if limit.is_none() => limit = Some(parse_limit(&value)?),
            "cursor" if after.is_none() => {
                after = Some(decode_cursor(&value).ok_or(Refusal::Invalid)?);
            }
            _ => return Err(Refusal::Invalid),
        }
    }
    Ok((after, limit.unwrap_or(DEFAULT_LIMIT)))
}

fn parse_limit(value: &str) -> Result<u8, Refusal> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Refusal::Invalid);
    }
    value
        .parse()
        .ok()
        .filter(|limit| (1..=MAX_LIMIT).contains(limit))
        .ok_or(Refusal::Invalid)
}

/// The list, the instant in microseconds (the precision of the database), the post and the source.
fn encode_cursor(key: &PageKey) -> String {
    format!(
        "{POSTS_CURSOR}{:x}.{}.{}",
        key.collected_at.timestamp_micros(),
        key.provider_post_id,
        key.source_id.simple()
    )
}

fn decode_cursor(value: &str) -> Option<PageKey> {
    let mut parts = value.strip_prefix(POSTS_CURSOR)?.splitn(3, '.');
    let micros = i64::from_str_radix(parts.next()?, 16).ok()?;
    let post = parts.next()?;
    let key = PageKey {
        collected_at: DateTime::from_timestamp_micros(micros)?,
        provider_post_id: post.to_owned(),
        source_id: Uuid::try_parse(parts.next()?).ok()?,
    };
    let is_post = (1..=19).contains(&post.len()) && post.bytes().all(|byte| byte.is_ascii_digit());
    // One spelling for each key, so a changed cursor never decodes.
    (is_post && encode_cursor(&key) == value).then_some(key)
}

/// Why a request got no document.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Refusal {
    Unauthenticated,
    Invalid,
    NoPost,
    NoSource,
    InvalidRestatement,
    NoRoute,
    MethodNotAllowed,
    Unavailable,
}

impl From<LibraryError> for Refusal {
    fn from(error: LibraryError) -> Self {
        // The text of this error is a fixed sentence. The text of the driver can name a value, so
        // it reaches neither the log nor the answer.
        tracing::error!(%error, "a read route failed");
        Self::Unavailable
    }
}

impl Refusal {
    const fn parts(self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::Unauthenticated => (
                StatusCode::UNAUTHORIZED,
                "x.request.unauthenticated",
                "The request names no user.",
            ),
            Self::Invalid => (
                StatusCode::BAD_REQUEST,
                "x.request.invalid",
                "A parameter is outside its rule.",
            ),
            Self::NoPost => (
                StatusCode::NOT_FOUND,
                "x.post.not_found",
                "The post does not exist.",
            ),
            Self::NoSource => (
                StatusCode::NOT_FOUND,
                "x.library.source_not_found",
                "The source does not exist.",
            ),
            Self::InvalidRestatement => (
                StatusCode::BAD_REQUEST,
                "x.library.invalid_request",
                "The request to state a source again is not valid.",
            ),
            Self::NoRoute => (
                StatusCode::NOT_FOUND,
                "x.route.not_found",
                "The route does not exist.",
            ),
            Self::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                "x.request.method_not_allowed",
                "The route does not answer this method.",
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "x.archive.unavailable",
                "The archive cannot answer now.",
            ),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, code, message) = self.parts();
        let retryable = matches!(self, Self::Unavailable);
        match (ErrorCode::parse(code), SafeMessage::parse(message)) {
            (Ok(code), Ok(message)) => {
                let envelope = ErrorEnvelope::new(code, message, retryable);
                (status, Json(envelope)).into_response()
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}
