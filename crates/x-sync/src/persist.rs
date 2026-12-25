//! Storage of normalized provider records, shared by every bookmark and folder pass.

use std::collections::HashMap;

use sqlx::types::Uuid;
use x_normalize::records::{Availability, Relation};

use crate::SnapshotError;

pub(crate) async fn persist_users(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    users: &[x_normalize::records::NormalizedUser],
) -> Result<HashMap<String, Uuid>, SnapshotError> {
    let mut ids = HashMap::new();
    for user in users {
        let id: Uuid = sqlx::query_scalar(
            "insert into x_archive.users (provider_id, username, display_name, parser_version) \
             values ($1, $2, $3, $4) on conflict (provider_id) do update set \
             username = excluded.username, display_name = excluded.display_name, \
             parser_version = excluded.parser_version, updated_at = now() returning id",
        )
        .bind(&user.provider_id)
        .bind(&user.username)
        .bind(&user.display_name)
        .bind(user.parser_version)
        .fetch_one(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
        ids.insert(user.provider_id.clone(), id);
    }
    Ok(ids)
}

pub(crate) async fn persist_posts(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    posts: &[x_normalize::records::NormalizedPost],
    users: &HashMap<String, Uuid>,
) -> Result<HashMap<String, Uuid>, SnapshotError> {
    let mut ids = HashMap::new();
    for post in posts {
        let author_id = users
            .get(&post.author_provider_id)
            .copied()
            .ok_or(SnapshotError::PersistedAuthorMissing)?;
        let id: Uuid = sqlx::query_scalar(
            "insert into x_archive.posts (provider_id, author_user_id, text, long_text, language, \
             published_at, edited_at, conversation_provider_id, like_count, retweet_count, \
             reply_count, quote_count, bookmark_count, impression_count, parser_version, availability, expanded_urls) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17::jsonb) \
             on conflict (provider_id) do update set author_user_id = excluded.author_user_id, \
             text = excluded.text, long_text = excluded.long_text, language = excluded.language, \
             published_at = excluded.published_at, edited_at = excluded.edited_at, \
             conversation_provider_id = excluded.conversation_provider_id, like_count = excluded.like_count, \
             retweet_count = excluded.retweet_count, reply_count = excluded.reply_count, \
             quote_count = excluded.quote_count, bookmark_count = excluded.bookmark_count, \
             impression_count = excluded.impression_count, parser_version = excluded.parser_version, \
             availability = excluded.availability, expanded_urls = excluded.expanded_urls, \
             updated_at = now() returning id",
        )
        .bind(&post.provider_id)
        .bind(author_id)
        .bind(&post.text)
        .bind(&post.long_text)
        .bind(&post.language)
        .bind(post.published_at)
        .bind(post.edited_at)
        .bind(&post.conversation_provider_id)
        .bind(post.like_count)
        .bind(post.retweet_count)
        .bind(post.reply_count)
        .bind(post.quote_count)
        .bind(post.bookmark_count)
        .bind(post.impression_count)
        .bind(post.parser_version)
        .bind(availability_name(post.availability))
        .bind(serde_json::to_string(&post.expanded_urls).map_err(SnapshotError::Contract)?)
        .fetch_one(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
        ids.insert(post.provider_id.clone(), id);
    }
    Ok(ids)
}

pub(crate) async fn persist_relations(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    relations: &[x_normalize::records::NormalizedRelation],
    posts: &HashMap<String, Uuid>,
) -> Result<(), SnapshotError> {
    for relation in relations {
        let post_id = posts
            .get(&relation.post_provider_id)
            .copied()
            .ok_or(SnapshotError::PersistedAuthorMissing)?;
        sqlx::query(
            "insert into x_archive.post_relations (post_id, related_post_provider_id, relation, parser_version) \
             values ($1, $2, $3, $4) on conflict (post_id, related_post_provider_id, relation) \
             do update set parser_version = excluded.parser_version",
        )
        .bind(post_id)
        .bind(&relation.related_post_provider_id)
        .bind(relation_name(relation.relation))
        .bind(relation.parser_version)
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    }
    Ok(())
}

pub(crate) async fn persist_media(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    media: &[x_normalize::records::NormalizedMedia],
    posts: &HashMap<String, Uuid>,
) -> Result<(), SnapshotError> {
    for item in media {
        let post_id = posts
            .get(&item.post_provider_id)
            .copied()
            .ok_or(SnapshotError::PersistedAuthorMissing)?;
        sqlx::query(
            "insert into x_archive.media (post_id, provider_id, kind, metadata, blob_ref, parser_version) \
             values ($1, $2, $3, $4::jsonb, $5, $6) on conflict (post_id, provider_id) do update \
             set kind = excluded.kind, metadata = excluded.metadata, blob_ref = excluded.blob_ref, \
             parser_version = excluded.parser_version",
        )
        .bind(post_id)
        .bind(&item.provider_id)
        .bind(item.kind.map(|kind| match kind {
            x_normalize::records::MediaKind::Photo => "photo",
            x_normalize::records::MediaKind::Video => "video",
            x_normalize::records::MediaKind::AnimatedGif => "animated_gif",
        }))
        .bind(item.metadata.to_string())
        .bind(&item.blob_ref)
        .bind(item.parser_version)
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    }
    Ok(())
}

fn availability_name(availability: Availability) -> &'static str {
    match availability {
        Availability::Active => "active",
        Availability::Deleted => "deleted",
        Availability::Protected => "protected",
        Availability::AuthorSuspended => "author_suspended",
        Availability::Unavailable => "unavailable",
        Availability::Unknown => "unknown",
    }
}

fn relation_name(relation: Relation) -> &'static str {
    match relation {
        Relation::Reply => "reply",
        Relation::Quote => "quote",
        Relation::Repost => "repost",
    }
}
