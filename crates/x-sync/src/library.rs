//! What one owner collected: the bookmarked and the captured posts, for the read routes.
//!
//! Every query names the owner. A bookmarked post is shown from the snapshot that was published for
//! this owner and never from `x_archive.posts`, which accounts share.

use chrono::{DateTime, Utc};
use ratatoskr_identifiers::WireTimestamp;
use serde::Serialize;
use sqlx::types::Uuid;
use x_persistence::database::Database;

use crate::envelopes::{QueueError, instant};
use crate::explicit_sources::permalink;

/// How many characters of a text a list shows.
const EXCERPT_CHARACTERS: i32 = 280;

/// The place of a post in the list of its owner. No part of it ever changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageKey {
    /// When the post was collected.
    pub collected_at: DateTime<Utc>,
    /// The id of the post at X, in decimal digits. The larger one is the newer post.
    pub provider_post_id: String,
    /// The source, which separates a bookmark and a capture of one post.
    pub source_id: Uuid,
}

/// One page of the list, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostsPage {
    /// The posts of this page.
    pub items: Vec<ListedPost>,
    /// The key of the last post when at least one more follows.
    pub next: Option<PageKey>,
}

/// How a post came into the archive, and what that proves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Acquisition {
    /// `official_api`, `browser_extension` or `sent_link`.
    pub method: String,
    /// `authoritative_platform_state` or `explicit_user_capture`.
    pub saved_authority: String,
}

/// What the synchronization observed of a bookmark. X states no time at which the user saved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bookmark {
    /// When a scan first saw the bookmark.
    pub first_observed_saved_at: WireTimestamp,
    /// When a scan last saw it.
    pub last_observed_saved_at: WireTimestamp,
    /// When its removal was observed.
    pub observed_removed_at: Option<WireTimestamp>,
}

/// Whether X or the browser of the owner showed the post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Availability {
    /// `available`, or `unknown` for a link that nobody has read.
    pub state: &'static str,
    /// When it was observed.
    pub observed_at: Option<WireTimestamp>,
}

/// The members that a listed post and a single post share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostFacts {
    /// The `social_source_id` of the published facts.
    pub source_id: Uuid,
    /// The address of the post.
    pub permalink: String,
    /// The handle of the author.
    pub author: Option<String>,
    /// When the author published the post.
    pub published_at: Option<WireTimestamp>,
    /// The place of the post in the list: the scan or the command that brought it first.
    pub collected_at: WireTimestamp,
    /// Always empty: no fact of a source names its media yet.
    pub media: [(); 0],
    /// How the post came into the archive.
    pub acquisition: Acquisition,
    /// The bookmark, or [`None`] for a captured post.
    pub bookmark: Option<Bookmark>,
    /// The state of the post at X.
    pub availability: Availability,
}

/// A post in a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedPost {
    /// The shared members.
    #[serde(flatten)]
    pub facts: PostFacts,
    /// The first 280 characters of the text.
    pub excerpt: Option<String>,
}

/// One post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Post {
    /// The shared members.
    #[serde(flatten)]
    pub facts: PostFacts,
    /// The whole text, as plain text.
    pub text: Option<String>,
}

/// Why the library could not be read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LibraryError {
    /// A query failed.
    #[error("the library could not be read")]
    Query(#[source] sqlx::Error),
    /// A stored value does not fit the contracts.
    #[error("a stored post does not fit the contracts")]
    Stored(#[source] QueueError),
}

/// The posts of the owner `$1`, by the names that a [`Row`] reads.
macro_rules! library {
    ($($rest:literal),+) => {
        concat!(
            "with library as ( \
               select source.social_source_id as source_id, source.collected_at, \
                 post.provider_id collate \"C\" as provider_post_id, \
                 source.snapshot #>> '{author,handle}' as author, \
                 (source.snapshot ->> 'published_at')::timestamptz as published_at, \
                 source.snapshot ->> 'text' as text, source.acquisition, source.saved_authority, \
                 bookmark.last_observed_saved_at as observed_at, bookmark.first_observed_saved_at, \
                 bookmark.last_observed_saved_at, bookmark.observed_removed_at \
               from x_archive.accounts account \
               join x_archive.social_sources source on source.account_id = account.id \
               join x_archive.posts post on post.id = source.post_id \
               left join x_archive.bookmarks bookmark on bookmark.account_id = account.id \
                 and bookmark.post_id = source.post_id \
               where account.internal_user_id = $1 and source.snapshot is not null \
               union all \
               select social_source_id, first_issued_at, provider_post_id collate \"C\", \
                 author_username, published_at, coalesce(long_text, text), acquisition, \
                 'explicit_user_capture', text_issued_at, null, null, null \
               from x_archive.explicit_sources where owner = $1 \
             ) ",
            $($rest),+
        )
    };
}

const PAGE: &str = library!(
    "select source_id, collected_at, provider_post_id, author, published_at, left(text, $2), \
       acquisition, saved_authority, observed_at, first_observed_saved_at, \
       last_observed_saved_at, observed_removed_at \
     from library where $3::timestamptz is null \
       or (collected_at, length(provider_post_id), provider_post_id, source_id) \
          < ($3, length($4), $4 collate \"C\", $5) \
     order by collected_at desc, length(provider_post_id) desc, provider_post_id desc, \
       source_id desc limit $6"
);

const ONE: &str = library!(
    "select source_id, collected_at, provider_post_id, author, published_at, text, \
       acquisition, saved_authority, observed_at, first_observed_saved_at, \
       last_observed_saved_at, observed_removed_at \
     from library where source_id = $2"
);

type Row = (
    Uuid,
    DateTime<Utc>,
    String,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<String>,
    String,
    String,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

/// Reads at most `limit` posts of `owner` after the post at `after`, newest first.
///
/// # Errors
/// [`LibraryError`] when a query fails or a stored value cannot be shown.
pub async fn posts_page(
    database: &Database,
    owner: Uuid,
    after: Option<PageKey>,
    limit: u8,
) -> Result<PostsPage, LibraryError> {
    let (at, post, source) = after.map_or((None, None, None), |key| {
        (
            Some(key.collected_at),
            Some(key.provider_post_id),
            Some(key.source_id),
        )
    });
    let mut rows: Vec<Row> = sqlx::query_as(PAGE)
        .bind(owner)
        .bind(EXCERPT_CHARACTERS)
        .bind(at)
        .bind(post)
        .bind(source)
        .bind(i64::from(limit) + 1)
        .fetch_all(database.pool())
        .await
        .map_err(LibraryError::Query)?;
    let more = rows.len() > usize::from(limit);
    rows.truncate(usize::from(limit));
    let next = rows.last().filter(|_| more).map(|row| PageKey {
        collected_at: row.1,
        provider_post_id: row.2.clone(),
        source_id: row.0,
    });
    let items = rows
        .into_iter()
        .map(|row| shown(row).map(|(facts, excerpt)| ListedPost { facts, excerpt }))
        .collect::<Result<_, _>>()?;
    Ok(PostsPage { items, next })
}

/// Reads one post of `owner`, or [`None`] when this owner has no such post.
///
/// # Errors
/// As [`posts_page`].
pub async fn post(
    database: &Database,
    owner: Uuid,
    source_id: Uuid,
) -> Result<Option<Post>, LibraryError> {
    let row: Option<Row> = sqlx::query_as(ONE)
        .bind(owner)
        .bind(source_id)
        .fetch_optional(database.pool())
        .await
        .map_err(LibraryError::Query)?;
    row.map(|row| shown(row).map(|(facts, text)| Post { facts, text }))
        .transpose()
}

fn shown(row: Row) -> Result<(PostFacts, Option<String>), LibraryError> {
    let (
        source_id,
        collected_at,
        provider_post_id,
        author,
        published_at,
        text,
        method,
        saved_authority,
        observed_at,
        first_observed_saved_at,
        last_observed_saved_at,
        observed_removed_at,
    ) = row;
    let bookmark = match first_observed_saved_at.zip(last_observed_saved_at) {
        Some((first, last)) => Some(Bookmark {
            first_observed_saved_at: time(first)?,
            last_observed_saved_at: time(last)?,
            observed_removed_at: observed_removed_at.map(time).transpose()?,
        }),
        None => None,
    };
    let facts = PostFacts {
        source_id,
        permalink: permalink(&provider_post_id, author.as_deref()),
        author,
        published_at: published_at.map(time).transpose()?,
        collected_at: time(collected_at)?,
        media: [],
        acquisition: Acquisition {
            method,
            saved_authority,
        },
        bookmark,
        availability: Availability {
            state: if observed_at.is_some() {
                "available"
            } else {
                "unknown"
            },
            observed_at: observed_at.map(time).transpose()?,
        },
    };
    Ok((facts, text))
}

fn time(value: DateTime<Utc>) -> Result<WireTimestamp, LibraryError> {
    instant(value).map_err(LibraryError::Stored)
}
