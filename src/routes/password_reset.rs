//! Password reset by email. Asking for a reset always gets the same answer,
//! so the endpoint never reveals whether an email has an account. The link
//! carries a random token; only its SHA-256 hash is stored, it works once,
//! and it expires. Setting the new password revokes every existing session
//! and signs the user in on this device.

use axum::{extract::State, Json};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tower_cookies::Cookies;

use crate::{
    auth::{password, session},
    email,
    error::{AppError, AppResult},
    extract::AppJson,
    models::User,
    routes::{
        auth::{frontend_url, normalize_email, AuthResponse},
        profile::validate_new_password,
    },
    state::AppState,
};

/// How long a reset link works.
const TOKEN_LIFETIME_MINUTES: i64 = 60;
/// Most reset emails one account receives per hour; further requests are
/// accepted but send nothing.
const MAX_REQUESTS_PER_HOUR: i64 = 3;

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PasswordResetRequest {
    pub email: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PasswordResetRequestResponse {
    /// Always true: the response does not say whether an email was sent.
    pub accepted: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PasswordResetConfirm {
    /// The token from the reset link.
    pub token: String,
    /// At least 8 characters, including a special character.
    pub password: String,
}

/// Email a password reset link, if the address has an account.
#[utoipa::path(
    post,
    path = "/api/auth/password-reset/request",
    tag = "auth",
    request_body = PasswordResetRequest,
    responses(
        (status = 200, description = "Accepted; a link is sent if the account exists", body = PasswordResetRequestResponse),
        (status = 400, description = "Invalid email address")
    )
)]
pub async fn request_password_reset(
    State(state): State<AppState>,
    AppJson(body): AppJson<PasswordResetRequest>,
) -> AppResult<Json<PasswordResetRequestResponse>> {
    let email = normalize_email(&body.email);
    if email.is_empty() || !email.contains('@') {
        return Err(AppError::BadRequest(
            "Enter a valid email address.".to_string(),
        ));
    }

    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email = $1")
        .bind(&email)
        .fetch_optional(&state.db)
        .await?;
    if let Some(user) = user {
        issue_reset_link(&state, &user).await?;
    }
    Ok(Json(PasswordResetRequestResponse { accepted: true }))
}

async fn issue_reset_link(state: &AppState, user: &User) -> AppResult<()> {
    let mut transaction = state.db.begin().await?;
    // Serialises requests for one user, so the hourly limit holds even
    // when several arrive at once.
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(&user.id)
        .execute(&mut *transaction)
        .await?;
    let recent = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM password_reset_tokens \
         WHERE user_id = $1 AND created_at > now() - interval '1 hour'",
    )
    .bind(&user.id)
    .fetch_one(&mut *transaction)
    .await?;
    if recent >= MAX_REQUESTS_PER_HOUR {
        tracing::warn!(
            subsystem = "auth",
            event = "password_reset_rate_limited",
            user_id = %user.id,
            "Password reset request ignored: hourly limit reached"
        );
        return Ok(());
    }

    // Rows past their use are kept a day for the hourly count, then dropped.
    sqlx::query(
        "DELETE FROM password_reset_tokens \
         WHERE user_id = $1 AND created_at < now() - interval '1 day'",
    )
    .bind(&user.id)
    .execute(&mut *transaction)
    .await?;

    let token = new_token();
    sqlx::query(
        "INSERT INTO password_reset_tokens (token_hash, user_id, expires_at) \
         VALUES ($1, $2, $3)",
    )
    .bind(hash_token(&token))
    .bind(&user.id)
    .bind(Utc::now() + Duration::minutes(TOKEN_LIFETIME_MINUTES))
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;

    let mut link = frontend_url(state, "/reset-password")?;
    link.query_pairs_mut().append_pair("token", &token);
    let message = email::password_reset(
        &user.email,
        user.name.as_deref(),
        link.as_str(),
        TOKEN_LIFETIME_MINUTES,
    );
    email::send_in_background(state.config.clone(), message, "password_reset");
    tracing::info!(
        subsystem = "auth",
        event = "password_reset_requested",
        user_id = %user.id,
        "Password reset link issued"
    );
    Ok(())
}

/// Set a new password with a token from a reset link, then sign in.
#[utoipa::path(
    post,
    path = "/api/auth/password-reset/confirm",
    tag = "auth",
    request_body = PasswordResetConfirm,
    responses(
        (status = 200, description = "Password changed and signed in", body = AuthResponse),
        (status = 400, description = "Invalid password, or the link is invalid, used or expired")
    )
)]
pub async fn confirm_password_reset(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(body): AppJson<PasswordResetConfirm>,
) -> AppResult<Json<AuthResponse>> {
    validate_new_password(&body.password)?;
    let invalid_link = || {
        AppError::BadRequest(
            "This reset link is invalid or has expired. Request a new one.".to_string(),
        )
    };
    let token = body.token.trim();
    if token.is_empty() || token.len() > 128 {
        return Err(invalid_link());
    }
    let password_hash = password::hash_password(&body.password)?;

    let mut transaction = state.db.begin().await?;
    let user_id = sqlx::query_scalar::<_, String>(
        "UPDATE password_reset_tokens SET used_at = now() \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \
         RETURNING user_id",
    )
    .bind(hash_token(token))
    .fetch_optional(&mut *transaction)
    .await?
    .ok_or_else(invalid_link)?;

    // Following the link proves the address, so it also counts as verified.
    let user = sqlx::query_as::<_, User>(
        "UPDATE users SET password_hash = $1, sessions_valid_after = now(), \
         email_verified = COALESCE(email_verified, now()), updated_at = now() \
         WHERE id = $2 RETURNING *",
    )
    .bind(&password_hash)
    .bind(&user_id)
    .fetch_one(&mut *transaction)
    .await?;
    // Any other outstanding link for this account stops working too.
    sqlx::query(
        "UPDATE password_reset_tokens SET used_at = now() \
         WHERE user_id = $1 AND used_at IS NULL",
    )
    .bind(&user_id)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;

    session::set_session_cookie(&cookies, &state, &user.id)?;
    tracing::info!(
        subsystem = "auth",
        event = "password_reset_completed",
        user_id = %user.id,
        "Password reset completed"
    );
    Ok(Json(AuthResponse {
        user: user.into(),
        token: None,
    }))
}

/// 32 random bytes, URL-safe.
fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_url_safe() {
        let first = new_token();
        assert_eq!(first.len(), 43);
        assert!(first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(first, new_token());
    }

    #[test]
    fn only_the_hash_is_stored() {
        let token = new_token();
        assert_eq!(hash_token(&token), hash_token(&token));
        assert_eq!(hash_token(&token).len(), 64);
        assert_ne!(hash_token(&token), token);
    }
}
