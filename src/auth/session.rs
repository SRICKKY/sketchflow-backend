use axum::http::HeaderMap;
use tower_cookies::{
    cookie::{time::Duration as CookieDuration, SameSite},
    Cookie, Cookies,
};

use crate::{
    auth::{
        bearer,
        jwt::{self, SESSION_COOKIE_NAME},
    },
    error::AppError,
    models::User,
    state::AppState,
};

fn is_https(url: &str) -> bool {
    url.starts_with("https://")
}

/// Sets the signed-session cookie on the response after a successful
/// register/login.
pub fn set_session_cookie(
    cookies: &Cookies,
    state: &AppState,
    user_id: &str,
) -> Result<(), AppError> {
    let token = jwt::issue_token(
        user_id,
        &state.config.jwt_secret,
        state.config.jwt_session_days,
    )?;
    let cookie = Cookie::build((SESSION_COOKIE_NAME, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(is_https(&state.config.public_base_url))
        .max_age(CookieDuration::days(state.config.jwt_session_days))
        .build();
    cookies.add(cookie);
    Ok(())
}

/// Signs `user_id` in after register, login or an OAuth sign-in. The browser
/// gets the session cookie; the mobile app (`x-sketchflow-client: mobile`)
/// gets the same JWT back to keep in secure storage and send as a bearer
/// token, and no cookie, so signing out in the app (dropping the token)
/// can't leave a cookie behind that keeps it signed in.
pub fn start_session(
    cookies: &Cookies,
    state: &AppState,
    headers: &HeaderMap,
    user_id: &str,
) -> Result<Option<String>, AppError> {
    if bearer::is_mobile_client(headers) {
        return issue_bearer_token(state, user_id).map(Some);
    }
    set_session_cookie(cookies, state, user_id)?;
    Ok(None)
}

/// A session JWT for the mobile app.
pub fn issue_bearer_token(state: &AppState, user_id: &str) -> Result<String, AppError> {
    jwt::issue_token(
        user_id,
        &state.config.jwt_secret,
        state.config.jwt_session_days,
    )
}

/// Clears the session cookie (logout).
pub fn clear_session_cookie(cookies: &Cookies, state: &AppState) {
    let mut cookie = Cookie::new(SESSION_COOKIE_NAME, "");
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(is_https(&state.config.public_base_url));
    cookies.remove(cookie);
}

/// Resolves the currently authenticated user from the session cookie, if any.
pub async fn optional_current_user(
    cookies: &Cookies,
    state: &AppState,
) -> Result<Option<User>, AppError> {
    let Some(cookie) = cookies.get(SESSION_COOKIE_NAME) else {
        return Ok(None);
    };
    let claims = match jwt::verify_token(cookie.value(), &state.config.jwt_secret) {
        Ok(claims) => claims,
        Err(_) => {
            tracing::warn!(
                subsystem = "auth",
                event = "token_validation_failed",
                reason = "invalid_or_expired",
                "Session token validation failed"
            );
            return Ok(None);
        }
    };
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(&claims.sub)
        .fetch_optional(&state.db)
        .await?;
    Ok(user.filter(|user| session_still_valid(user, claims.iat)))
}

/// False for a session issued before the user's sessions were revoked.
/// Token times have whole-second precision, so a session issued in the same
/// second as the revocation (the one a reset signs in with) stays valid.
fn session_still_valid(user: &User, issued_at: i64) -> bool {
    user.sessions_valid_after
        .is_none_or(|valid_after| issued_at >= valid_after.timestamp())
}

/// Resolves the currently authenticated user, returning 401 if there is none.
pub async fn require_current_user(cookies: &Cookies, state: &AppState) -> Result<User, AppError> {
    optional_current_user(cookies, state)
        .await?
        .ok_or_else(|| AppError::Unauthorized("Sign in to continue.".to_string()))
}
