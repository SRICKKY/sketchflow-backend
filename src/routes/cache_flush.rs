//! Lets a signed-in user clear their own cached API data (dashboard counts,
//! board list, saved templates, billing and invoices), at most
//! `FLUSHES_PER_DAY` times in any 24 hours.
//!
//! Per-user cache keys end with the user id, or continue with `:` after it
//! (`...:saved-templates:{user_id}:{workspace_context}`). Keep new per-user
//! keys in that shape so they are cleared here too.

use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use tower_cookies::Cookies;

use crate::{
    auth::session,
    error::{AppError, AppResult},
    state::AppState,
};

pub const FLUSHES_PER_DAY: i64 = 5;
const WINDOW_HOURS: i64 = 24;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/profile/cache", get(cache_status))
        .route("/api/profile/cache/flush", post(flush_cache))
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct CacheFlushStatus {
    limit: i64,
    used: i64,
    remaining: i64,
    /// When the next clear becomes available, if none are left right now.
    next_available_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheFlushResult {
    deleted_keys: u64,
    #[serde(flatten)]
    status: CacheFlushStatus,
}

/// Status from the clears inside the window, oldest first.
fn status_from(window: &[DateTime<Utc>]) -> CacheFlushStatus {
    let used = window.len() as i64;
    let remaining = (FLUSHES_PER_DAY - used).max(0);
    // The oldest clear in the window is the next one to age out.
    let next_available_at = (remaining == 0)
        .then(|| {
            window
                .first()
                .map(|oldest| *oldest + Duration::hours(WINDOW_HOURS))
        })
        .flatten();
    CacheFlushStatus {
        limit: FLUSHES_PER_DAY,
        used,
        remaining,
        next_available_at,
    }
}

fn limit_message(wait: Duration) -> String {
    let minutes = wait.num_minutes().max(1);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let wait = match (hours, minutes) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    };
    format!("You can clear your cached data {FLUSHES_PER_DAY} times a day. Try again in {wait}.")
}

/// Glob patterns for one user's cache keys in this environment.
fn user_cache_patterns(environment: &str, user_id: &str) -> AppResult<[String; 2]> {
    // Ids are cuid2 strings; refuse anything that could act as a glob.
    if user_id.is_empty() || !user_id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(AppError::BadRequest("Invalid account.".into()));
    }
    let prefix = format!("sketchflow:api-cache:v1:{environment}:*:{user_id}");
    Ok([prefix.clone(), format!("{prefix}:*")])
}

async fn window(
    executor: impl sqlx::PgExecutor<'_>,
    user_id: &str,
) -> AppResult<Vec<DateTime<Utc>>> {
    Ok(sqlx::query_scalar(
        "SELECT created_at FROM cache_flushes
         WHERE user_id=$1 AND created_at > now() - make_interval(hours => $2)
         ORDER BY created_at ASC",
    )
    .bind(user_id)
    .bind(WINDOW_HOURS as i32)
    .fetch_all(executor)
    .await?)
}

async fn cache_status(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<CacheFlushStatus>> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok(Json(status_from(&window(&state.db, &user.id).await?)))
}

async fn flush_cache(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<CacheFlushResult>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let patterns = user_cache_patterns(crate::request_logging::app_environment(), &user.id)?;

    let mut tx = state.db.begin().await?;
    // Lock the user so concurrent requests can't both pass the limit.
    sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE")
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;
    let before = window(&mut *tx, &user.id).await?;
    let status = status_from(&before);
    if status.remaining == 0 {
        let wait = status
            .next_available_at
            .map(|at| at - Utc::now())
            .unwrap_or_else(|| Duration::hours(WINDOW_HOURS));
        return Err(AppError::TooManyRequests(limit_message(wait)));
    }

    let mut deleted_keys = 0;
    for pattern in &patterns {
        deleted_keys += state
            .cache
            .delete_matching(pattern)
            .await
            .map_err(|error| {
                tracing::warn!(
                    service = "sketchflow-api",
                    subsystem = "cache",
                    event = "user_cache_flush_failed",
                    user_id = %user.id,
                    %error,
                    "Could not clear the user's cached data"
                );
                AppError::ServiceUnavailable(
                    "We couldn't clear your cached data right now. Please try again in a moment."
                        .into(),
                )
            })?;
    }

    sqlx::query("INSERT INTO cache_flushes(id,user_id,deleted_keys) VALUES($1,$2,$3)")
        .bind(cuid2::create_id())
        .bind(&user.id)
        .bind(i32::try_from(deleted_keys).unwrap_or(i32::MAX))
        .execute(&mut *tx)
        .await?;
    // History older than two windows is no longer needed.
    sqlx::query(
        "DELETE FROM cache_flushes
         WHERE user_id=$1 AND created_at < now() - make_interval(hours => $2)",
    )
    .bind(&user.id)
    .bind((WINDOW_HOURS * 2) as i32)
    .execute(&mut *tx)
    .await?;
    let after = window(&mut *tx, &user.id).await?;
    tx.commit().await?;

    tracing::info!(
        service = "sketchflow-api",
        subsystem = "cache",
        event = "user_cache_flushed",
        user_id = %user.id,
        deleted_keys,
        "User cleared their cached data"
    );
    Ok(Json(CacheFlushResult {
        deleted_keys,
        status: status_from(&after),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Redis-style glob match supporting `*` only, which is all the clear
    /// patterns use (ids are checked to be alphanumeric first).
    fn glob_matches(pattern: &str, key: &str) -> bool {
        let parts: Vec<&str> = pattern.split('*').collect();
        let (first, rest) = parts.split_first().expect("split yields one part");
        let Some(mut remaining) = key.strip_prefix(first) else {
            return false;
        };
        let Some((last, middle)) = rest.split_last() else {
            return remaining.is_empty();
        };
        for part in middle {
            match remaining.find(part) {
                Some(index) => remaining = &remaining[index + part.len()..],
                None => return false,
            }
        }
        remaining.len() >= last.len() && remaining.ends_with(last)
    }

    fn cleared_by(user_id: &str, key: &str) -> bool {
        let environment = crate::request_logging::app_environment();
        user_cache_patterns(environment, user_id)
            .expect("valid user id")
            .iter()
            .any(|pattern| glob_matches(pattern, key))
    }

    /// Every per-user cache key must be found by the user's "clear cached data"
    /// action. If this fails after adding a cache key, make the key end with the
    /// user id or continue with `:` after it (see docs/redis-caching.md).
    #[test]
    fn clear_patterns_cover_every_per_user_cache_key() {
        use crate::routes::{billing, collaboration, dashboard};

        let user = "y3m1vi6knvdog968d0fvdg8j";
        let other = "k2c9qx7zpl0m4tw8rbn5ehds";
        let user_keys = |id: &str| {
            vec![
                billing::billing_overview_cache_key(id),
                billing::invoice_list_cache_key(id),
                dashboard::dashboard_counts_cache_key(id),
                dashboard::owned_boards_first_page_cache_key(id),
                dashboard::template_cache_key(id, ""),
                dashboard::template_cache_key(id, "ws_a1:editor"),
            ]
        };

        for key in user_keys(user) {
            assert!(
                cleared_by(user, &key),
                "clear misses the user's own key {key}"
            );
        }
        for key in user_keys(other) {
            assert!(
                !cleared_by(user, &key),
                "clear would delete another user's key {key}"
            );
        }

        // Board snapshots are shared by everyone on a board, never per user.
        let board = "b7n2fq0zx3k9ma5tc8wdlr1e";
        let snapshot = collaboration::snapshot_cache_key(board, 42);
        assert!(
            !cleared_by(user, &snapshot),
            "clear would delete {snapshot}"
        );
    }

    #[test]
    fn clear_patterns_need_a_whole_id_segment() {
        let user = "abc123";
        let environment = crate::request_logging::app_environment();
        let key = |tail: &str| format!("sketchflow:api-cache:v1:{environment}:{tail}");
        assert!(cleared_by(user, &key("dashboard-counts:abc123")));
        assert!(cleared_by(user, &key("saved-templates:abc123:")));
        assert!(!cleared_by(user, &key("dashboard-counts:xabc123")));
        assert!(!cleared_by(user, &key("dashboard-counts:abc1234")));
        assert!(!cleared_by(user, &key("dashboard-counts:abc123-extra")));
        assert!(!cleared_by(
            user,
            &format!("sketchflow:api-cache:v1:other-env:dashboard-counts:{user}")
        ));
    }

    fn at(hours_ago: i64) -> DateTime<Utc> {
        Utc::now() - Duration::hours(hours_ago)
    }

    #[test]
    fn status_counts_down_and_names_the_next_free_slot() {
        let empty = status_from(&[]);
        assert_eq!((empty.used, empty.remaining), (0, 5));
        assert!(empty.next_available_at.is_none());

        let some = status_from(&[at(5), at(3)]);
        assert_eq!((some.used, some.remaining), (2, 3));
        assert!(some.next_available_at.is_none());

        let oldest = at(20);
        let full = status_from(&[oldest, at(10), at(6), at(2), at(1)]);
        assert_eq!((full.used, full.remaining), (5, 0));
        assert_eq!(full.next_available_at, Some(oldest + Duration::hours(24)));
    }

    #[test]
    fn limit_message_reads_naturally() {
        assert_eq!(
            limit_message(Duration::minutes(200)),
            "You can clear your cached data 5 times a day. Try again in 3 h 20 min."
        );
        assert!(limit_message(Duration::hours(2)).ends_with("Try again in 2 h."));
        assert!(limit_message(Duration::seconds(10)).ends_with("Try again in 1 min."));
    }

    #[test]
    fn patterns_cover_only_this_users_keys_in_this_environment() {
        let [exact, nested] = user_cache_patterns("production", "abc123").unwrap();
        assert_eq!(exact, "sketchflow:api-cache:v1:production:*:abc123");
        assert_eq!(nested, "sketchflow:api-cache:v1:production:*:abc123:*");
        assert!(user_cache_patterns("production", "abc*").is_err());
        assert!(user_cache_patterns("production", "").is_err());
    }
}
