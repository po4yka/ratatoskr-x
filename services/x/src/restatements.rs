//! `POST /internal/library/restatements`: states one source to Knowledge again, after its owner
//! brought the deleted item back to the library.
//!
//! The caller is Edge, on the same host, after it told Knowledge that the item returns. Knowledge
//! only consumes the fact. Edge proxies only the `/v1/` prefixes, so no user
//! reaches the route, and the body names the owner. A peer that is not loopback, and a request whose
//! peer is not known, get the answer of an unknown route, so a listener that is bound wider by
//! mistake does not disclose it.

use std::net::SocketAddr;

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use x_persistence::database::Database;
use x_sync::{Restatement, restate_source};

use crate::read_api::Refusal;

const ROUTE: &str = "/internal/library/restatements";

/// The families of sources that this service owns.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Family {
    Social,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestatementRequest {
    owner: Uuid,
    #[serde(rename = "family")]
    _family: Family,
    source_id: Uuid,
}

#[derive(Serialize)]
struct RestatementAnswer {
    state: &'static str,
}

/// Builds the route for callers on this host.
pub(crate) fn router() -> Router<Database> {
    Router::new().route(
        ROUTE,
        post(restate)
            .fallback(async || Refusal::MethodNotAllowed)
            .layer(middleware::from_fn(loopback_only)),
    )
}

/// Answers any peer but a loopback one as an unknown route does.
async fn loopback_only(request: Request, next: Next) -> Response {
    let loopback = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().to_canonical().is_loopback());
    if loopback {
        next.run(request).await
    } else {
        Refusal::NoRoute.into_response()
    }
}

async fn restate(
    State(database): State<Database>,
    payload: Result<Json<RestatementRequest>, JsonRejection>,
) -> Result<Json<RestatementAnswer>, Refusal> {
    let Json(request) = payload.map_err(|_| Refusal::InvalidRestatement)?;
    let restatement = restate_source(&database, request.owner, request.source_id, Utc::now())
        .await
        .map_err(|error| {
            // The text of this error is a fixed sentence without content.
            tracing::error!(%error, "a source could not be stated again");
            Refusal::Unavailable
        })?;
    let state = match restatement {
        Restatement::Stated => "stated",
        Restatement::Unavailable => "unavailable",
        Restatement::NotFound => return Err(Refusal::NoSource),
    };
    Ok(Json(RestatementAnswer { state }))
}
