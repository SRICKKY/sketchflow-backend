//! Small PNG previews of boards for dashboard cards.
//!
//! A card used to download the whole board (`/snapshot`) and every image on
//! it, then draw it in the browser. This route renders the preview once on
//! the server, keeps it in Valkey until the board changes, and lets the
//! browser keep it too when the URL names the board's version.

use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tower_cookies::Cookies;

use crate::{
    auth::session,
    authz::{self, BoardRole},
    error::{AppError, AppResult},
    routes::{collaboration, mcp},
    state::AppState,
};

/// How long an untouched board's thumbnail stays in Valkey. An edit bumps the
/// revision, which makes the stored entry stale straight away.
const THUMBNAIL_CACHE_TTL_SECONDS: u64 = 14 * 24 * 60 * 60;

/// How long a browser keeps a thumbnail whose URL names the board version
/// (`?v=`). A new version is a new URL, so the old one is never shown again.
const VERSIONED_MAX_AGE_SECONDS: u64 = 30 * 24 * 60 * 60;

/// Renders at once at most: rendering is CPU work, and a dashboard asks for
/// many thumbnails together.
static RENDER_PERMITS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));

pub fn router() -> Router<AppState> {
    Router::new().route("/api/boards/{board_id}/thumbnail", get(thumbnail))
}

#[derive(Debug, Deserialize)]
struct ThumbnailQuery {
    /// Any value that changes when the board changes, such as its
    /// `updatedAt`. Only decides how long the browser may keep the image.
    v: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedThumbnail {
    board_id: String,
    revision: i64,
    /// Base64 PNG, or `None` for an empty board.
    png: Option<String>,
}

pub(crate) fn thumbnail_cache_key(board_id: &str) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:board-thumbnail:{board_id}",
        crate::request_logging::app_environment()
    )
}

/// `GET /api/boards/{board_id}/thumbnail`: a 640x290 PNG with a transparent
/// background, or 204 when the board is empty. Needs Viewer access.
async fn thumbnail(
    State(state): State<AppState>,
    Path(board_id): Path<String>,
    Query(query): Query<ThumbnailQuery>,
    headers: HeaderMap,
    cookies: Cookies,
) -> AppResult<Response> {
    let started = Instant::now();
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;

    let revision = sqlx::query_scalar::<_, i64>(
        "SELECT revision FROM board_collaboration_state WHERE board_id = $1",
    )
    .bind(&board_id)
    .fetch_optional(&state.db)
    .await?;

    let cache_control = cache_control(query.v.as_deref());
    // The browser already has this revision's image.
    if let Some(revision) = revision {
        let etag = etag(&board_id, revision);
        if if_none_match(&headers, &etag) {
            return Ok((
                StatusCode::NOT_MODIFIED,
                [(header::ETAG, etag), (header::CACHE_CONTROL, cache_control)],
            )
                .into_response());
        }
    }

    let cache_key = thumbnail_cache_key(&board_id);
    let mut cache_hit = false;
    let mut cached = None;
    if let Some(revision) = revision {
        match state.cache.get_json::<CachedThumbnail>(&cache_key).await {
            Ok(Some(entry)) if entry.board_id == board_id && entry.revision == revision => {
                cached = Some(entry);
            }
            // An older revision of this board: it was edited since.
            Ok(Some(entry)) if entry.board_id == board_id => {}
            Ok(Some(_)) => tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_value_mismatch",
                cache = "board_thumbnail",
                "Ignoring thumbnail cache entry for another board"
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_read_failed",
                cache = "board_thumbnail",
                %error,
                "Rendering the board thumbnail again"
            ),
        }
    }

    let mut drawn_revision = revision.unwrap_or_default();
    let png = if let Some(entry) = cached {
        cache_hit = true;
        entry
            .png
            .map(|png| STANDARD.decode(png))
            .transpose()
            .map_err(|error| AppError::Internal(anyhow::anyhow!("thumbnail cache: {error}")))?
    } else {
        let snapshot = collaboration::load_snapshot(&state, &board_id).await?;
        let png = {
            let _permit = RENDER_PERMITS
                .acquire()
                .await
                .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))?;
            mcp::render_thumbnail(&state, &board_id, snapshot.elements).await?
        };
        drawn_revision = snapshot.revision;
        let entry = CachedThumbnail {
            board_id: board_id.clone(),
            revision: snapshot.revision,
            png: png.as_deref().map(|png| STANDARD.encode(png)),
        };
        if let Err(error) = state
            .cache
            .set_json(
                &cache_key,
                &entry,
                Duration::from_secs(THUMBNAIL_CACHE_TTL_SECONDS),
            )
            .await
        {
            tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_write_failed",
                cache = "board_thumbnail",
                %error,
                "Board thumbnail was not cached"
            );
        }
        png
    };

    tracing::info!(
        subsystem = "thumbnails",
        event = "thumbnail_served",
        cache_hit,
        empty = png.is_none(),
        bytes = png.as_ref().map_or(0, Vec::len),
        total_ms = started.elapsed().as_secs_f64() * 1000.0,
        "Board thumbnail served"
    );

    let etag = etag(&board_id, drawn_revision);
    Ok(match png {
        Some(png) => (
            [
                (header::CONTENT_TYPE, "image/png".to_owned()),
                (header::CACHE_CONTROL, cache_control),
                (header::ETAG, etag),
            ],
            png,
        )
            .into_response(),
        None => (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, cache_control), (header::ETAG, etag)],
        )
            .into_response(),
    })
}

/// Names the board revision the image was drawn at.
fn etag(board_id: &str, revision: i64) -> String {
    format!("\"thumb-{board_id}-{revision}\"")
}

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|tag| tag.trim().trim_start_matches("W/"))
        .any(|tag| tag == etag || tag == "*")
}

/// Versioned URLs can be kept for a month; an unversioned one is checked
/// with the server each time. Always `private`: the image is the user's.
fn cache_control(version: Option<&str>) -> String {
    match version.filter(|v| !v.trim().is_empty()) {
        Some(_) => format!("private, max-age={VERSIONED_MAX_AGE_SECONDS}, immutable"),
        None => "private, no-cache".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_has_one_entry_per_board() {
        let key = thumbnail_cache_key("board-1");
        assert!(key.ends_with(":board-thumbnail:board-1"));
        assert_ne!(key, thumbnail_cache_key("board-2"));
    }

    #[test]
    fn only_versioned_urls_are_kept_by_the_browser() {
        assert_eq!(
            cache_control(Some("2026-12-31T10:00:00Z")),
            "private, max-age=2592000, immutable"
        );
        assert_eq!(cache_control(None), "private, no-cache");
        assert_eq!(cache_control(Some(" ")), "private, no-cache");
    }

    #[test]
    fn matching_etag_means_not_modified() {
        let tag = etag("b1", 7);
        assert_eq!(tag, "\"thumb-b1-7\"");
        let mut headers = HeaderMap::new();
        assert!(!if_none_match(&headers, &tag));
        headers.insert(
            header::IF_NONE_MATCH,
            "\"thumb-b1-6\", W/\"thumb-b1-7\"".parse().unwrap(),
        );
        assert!(if_none_match(&headers, &tag));
        assert!(!if_none_match(&headers, &etag("b1", 8)));
    }

    #[test]
    fn cached_entry_round_trips() {
        let entry = CachedThumbnail {
            board_id: "b".into(),
            revision: 3,
            png: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert_eq!(json, r#"{"boardId":"b","revision":3,"png":null}"#);
        let back: CachedThumbnail = serde_json::from_str(&json).unwrap();
        assert_eq!(back.revision, 3);
    }
}
