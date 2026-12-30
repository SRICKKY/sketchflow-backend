use axum::{
    extract::{Query, State},
    http::{header, HeaderMap},
    response::Redirect,
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tower_cookies::{
    cookie::{time::Duration as CookieDuration, SameSite},
    Cookie, Cookies,
};
use uuid::Uuid;

use crate::{
    auth::{password, session},
    email,
    error::{AppError, AppResult},
    extract::AppJson,
    models::{PublicUser, User},
    state::AppState,
};

const GOOGLE_STATE_COOKIE: &str = "sketchflow_google_oauth_state";
const GITHUB_STATE_COOKIE: &str = "sketchflow_github_oauth_state";
const OAUTH_STATE_MAX_AGE_SECONDS: i64 = 600;
type OAuthStateMac = Hmac<Sha256>;

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegisterRequest {
    /// Optional display name.
    pub name: Option<String>,
    pub email: String,
    /// Minimum 8 characters.
    pub password: String,
    /// Token from a workspace invite link. The new account joins that
    /// workspace instead of getting a personal one.
    #[serde(default, rename = "inviteToken")]
    pub invite_token: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AuthResponse {
    pub user: PublicUser,
    /// The session token, only for the mobile app (`x-sketchflow-client:
    /// mobile`), which sends it back as `Authorization: Bearer <token>`.
    /// Browsers get the session cookie instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SessionResponse {
    pub user: Option<PublicUser>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LogoutResponse {
    pub success: bool,
}

#[derive(Debug, Deserialize)]
pub struct GoogleStartQuery {
    mode: Option<String>,
    return_to: Option<String>,
    invite_token: Option<String>,
    /// The mobile app's PKCE challenge (S256), required when `return_to` is
    /// the app's redirect URI.
    code_challenge: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GoogleCallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GithubStartQuery {
    mode: Option<String>,
    return_to: Option<String>,
    invite_token: Option<String>,
    /// The mobile app's PKCE challenge (S256), required when `return_to` is
    /// the app's redirect URI.
    code_challenge: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GithubCallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct OAuthState {
    nonce: String,
    code_verifier: Option<String>,
    mode: String,
    return_to: String,
    issued_at: i64,
    /// Workspace invite to accept if this sign-in creates the account.
    #[serde(default)]
    invite_token: Option<String>,
    /// Set when the mobile app started this sign-in: its PKCE challenge, to
    /// check at POST /api/auth/mobile/exchange. `return_to` is then the
    /// app's redirect URI.
    #[serde(default)]
    mobile_code_challenge: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleTokenResponse {
    access_token: String,
}

#[derive(Debug, Deserialize)]
struct GoogleUserInfo {
    sub: String,
    email: String,
    email_verified: bool,
    name: Option<String>,
    picture: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubTokenResponse {
    access_token: String,
}

#[derive(Debug, Deserialize)]
struct GithubProfile {
    id: u64,
    login: String,
    name: Option<String>,
    avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubEmail {
    email: String,
    primary: bool,
    verified: bool,
}

struct GithubUserInfo {
    id: String,
    email: String,
    name: Option<String>,
    avatar_url: Option<String>,
}

pub(crate) fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

fn safe_return_to(value: Option<&str>) -> &str {
    value
        .filter(|value| {
            value.len() <= 2048
                && value.starts_with('/')
                && !value.starts_with("//")
                && !value.contains('\\')
                && !value.chars().any(char::is_control)
        })
        .unwrap_or("/dashboard")
}

fn mcp_authorize_return_url(public_base_url: &str, value: &str) -> Option<Url> {
    if value.len() > 2048 || value.contains('\\') || value.chars().any(char::is_control) {
        return None;
    }
    let base = Url::parse(public_base_url).ok()?;
    let url = if value.starts_with('/') && !value.starts_with("//") {
        base.join(value).ok()?
    } else {
        Url::parse(value).ok()?
    };
    (matches!(url.scheme(), "http" | "https")
        && url.origin() == base.origin()
        && url.path() == "/api/mcp/oauth/authorize"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn safe_auth_return_to(public_base_url: &str, value: Option<&str>) -> String {
    let Some(value) = value else {
        return "/dashboard".to_owned();
    };
    if let Some(url) = mcp_authorize_return_url(public_base_url, value) {
        return url.into();
    }
    if safe_return_to(Some(value)) == value {
        value.to_owned()
    } else {
        "/dashboard".to_owned()
    }
}

fn oauth_success_url(state: &AppState, return_to: &str) -> AppResult<Url> {
    if let Some(url) = mcp_authorize_return_url(&state.config.public_base_url, return_to) {
        return Ok(url);
    }
    if return_to.starts_with("http://") || return_to.starts_with("https://") {
        return Err(AppError::Internal(anyhow::anyhow!(
            "invalid signed MCP authorization return URL"
        )));
    }
    frontend_url(state, return_to)
}

// --- Google/GitHub sign-in from the mobile app ------------------------------
//
// The app opens /api/auth/{google,github}/start in the system browser with
// return_to set to its redirect URI (sketchflow://auth) and a PKCE
// code_challenge. When sign-in succeeds the browser is sent to
// sketchflow://auth?code=<one-time code>, and the app swaps the code and its
// code_verifier for a session token at POST /api/auth/mobile/exchange. The
// verifier means a code caught by another app that claims the same URL
// scheme is useless to it.

/// How long the app has to exchange a code.
const MOBILE_AUTH_CODE_TTL_SECONDS: i64 = 120;

enum MobileSignIn {
    No,
    Yes {
        redirect_uri: String,
        code_challenge: String,
    },
    MissingChallenge {
        redirect_uri: String,
    },
}

fn is_mobile_redirect_uri(state: &AppState, value: &str) -> bool {
    state
        .config
        .mobile_auth_redirect_uris
        .iter()
        .any(|allowed| allowed == value)
}

/// An S256 PKCE challenge: base64url of a SHA-256 digest, 43 characters.
fn is_valid_code_challenge(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn mobile_sign_in(
    state: &AppState,
    return_to: &Option<String>,
    code_challenge: &Option<String>,
) -> MobileSignIn {
    let Some(redirect_uri) = return_to
        .as_deref()
        .filter(|value| is_mobile_redirect_uri(state, value))
    else {
        return MobileSignIn::No;
    };
    match code_challenge
        .as_deref()
        .filter(|value| is_valid_code_challenge(value))
    {
        Some(code_challenge) => MobileSignIn::Yes {
            redirect_uri: redirect_uri.to_owned(),
            code_challenge: code_challenge.to_owned(),
        },
        None => MobileSignIn::MissingChallenge {
            redirect_uri: redirect_uri.to_owned(),
        },
    }
}

/// The app's redirect URI with `pairs` added to its query.
fn mobile_redirect(redirect_uri: &str, pairs: &[(&str, &str)]) -> AppResult<Redirect> {
    let mut url = Url::parse(redirect_uri).map_err(|error| {
        AppError::Internal(anyhow::anyhow!(
            "invalid MOBILE_AUTH_REDIRECT_URIS entry: {error}"
        ))
    })?;
    url.query_pairs_mut().extend_pairs(pairs);
    Ok(Redirect::temporary(url.as_str()))
}

fn hash_mobile_auth_code(code: &str) -> String {
    hex::encode(Sha256::digest(code.as_bytes()))
}

/// Where a successful Google/GitHub sign-in goes next. The browser gets the
/// session cookie and its page; the mobile app gets a one-time code on its
/// redirect URI.
async fn finish_oauth_sign_in(
    state: &AppState,
    cookies: &Cookies,
    oauth_state: &OAuthState,
    user_id: &str,
) -> AppResult<Url> {
    let Some(code_challenge) = oauth_state.mobile_code_challenge.as_deref() else {
        session::set_session_cookie(cookies, state, user_id)?;
        return oauth_success_url(state, &oauth_state.return_to);
    };
    if !is_mobile_redirect_uri(state, &oauth_state.return_to) {
        return Err(AppError::Internal(anyhow::anyhow!(
            "mobile sign-in state without an allowed redirect URI"
        )));
    }
    let code = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    sqlx::query("DELETE FROM mobile_auth_codes WHERE expires_at < now() - interval '1 day'")
        .execute(&state.db)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO mobile_auth_codes (code_hash, user_id, code_challenge, expires_at)
        VALUES ($1, $2, $3, now() + make_interval(secs => $4))
        "#,
    )
    .bind(hash_mobile_auth_code(&code))
    .bind(user_id)
    .bind(code_challenge)
    .bind(MOBILE_AUTH_CODE_TTL_SECONDS as f64)
    .execute(&state.db)
    .await?;
    let mut url = Url::parse(&oauth_state.return_to).map_err(|error| {
        AppError::Internal(anyhow::anyhow!(
            "invalid MOBILE_AUTH_REDIRECT_URIS entry: {error}"
        ))
    })?;
    url.query_pairs_mut().append_pair("code", &code);
    Ok(url)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MobileExchangeRequest {
    /// The one-time code from the `sketchflow://auth?code=...` redirect.
    pub code: String,
    /// The PKCE verifier whose S256 challenge the app sent to `start`.
    pub code_verifier: String,
}

/// Swap a mobile sign-in code for a session token.
#[utoipa::path(
    post,
    path = "/api/auth/mobile/exchange",
    tag = "auth",
    request_body = MobileExchangeRequest,
    responses(
        (status = 200, description = "Signed in; the body carries the session token", body = AuthResponse),
        (status = 400, description = "The code is unknown, used, expired or doesn't match the verifier")
    )
)]
pub async fn mobile_exchange(
    State(state): State<AppState>,
    AppJson(body): AppJson<MobileExchangeRequest>,
) -> AppResult<Json<AuthResponse>> {
    let invalid = || {
        tracing::warn!(
            subsystem = "auth",
            event = "mobile_exchange_failed",
            "Mobile sign-in code exchange failed"
        );
        AppError::BadRequest("This sign-in has expired. Please sign in again.".to_string())
    };
    if body.code.len() > 128 || body.code_verifier.len() > 128 {
        return Err(invalid());
    }
    // Used once, whether or not the verifier matches, so a code can't be
    // retried with guessed verifiers.
    let claimed = sqlx::query_as::<_, (String, String)>(
        r#"
        UPDATE mobile_auth_codes
        SET used_at = now()
        WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now()
        RETURNING user_id, code_challenge
        "#,
    )
    .bind(hash_mobile_auth_code(&body.code))
    .fetch_optional(&state.db)
    .await?;
    let Some((user_id, code_challenge)) = claimed else {
        return Err(invalid());
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(body.code_verifier.as_bytes()));
    if challenge != code_challenge {
        return Err(invalid());
    }
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(invalid)?;
    let token = session::issue_bearer_token(&state, &user.id)?;
    tracing::info!(
        subsystem = "auth",
        event = "mobile_exchange_succeeded",
        user_id = %user.id,
        "Mobile sign-in completed"
    );
    Ok(Json(AuthResponse {
        user: user.into(),
        token: Some(token),
    }))
}

fn safe_auth_mode(value: Option<&str>) -> &str {
    if value == Some("register") {
        "register"
    } else {
        "login"
    }
}

fn sign_oauth_state(value: &OAuthState, secret: &str) -> AppResult<String> {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).map_err(|error| {
        AppError::Internal(anyhow::anyhow!("failed to serialize OAuth state: {error}"))
    })?);
    let mut mac = OAuthStateMac::new_from_slice(secret.as_bytes()).map_err(|error| {
        AppError::Internal(anyhow::anyhow!("invalid OAuth signing key: {error}"))
    })?;
    mac.update(payload.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok(format!("{payload}.{signature}"))
}

fn verify_oauth_state(value: &str, secret: &str) -> Option<OAuthState> {
    let (payload, signature) = value.split_once('.')?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let mut mac = OAuthStateMac::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(payload.as_bytes());
    mac.verify_slice(&signature).ok()?;

    let payload = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let state: OAuthState = serde_json::from_slice(&payload).ok()?;
    let age = Utc::now().timestamp().checked_sub(state.issued_at)?;
    if !(0..=OAUTH_STATE_MAX_AGE_SECONDS).contains(&age)
        || !matches!(state.mode.as_str(), "login" | "register")
    {
        return None;
    }
    Some(state)
}

pub(crate) fn frontend_url(state: &AppState, path: &str) -> AppResult<Url> {
    let base = Url::parse(&state.config.frontend_base_url).map_err(|error| {
        AppError::Internal(anyhow::anyhow!("invalid FRONTEND_BASE_URL: {error}"))
    })?;
    if !matches!(base.scheme(), "http" | "https")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
    {
        return Err(AppError::Internal(anyhow::anyhow!(
            "FRONTEND_BASE_URL must be an HTTP(S) origin"
        )));
    }
    let url = base
        .join(path)
        .map_err(|error| AppError::Internal(anyhow::anyhow!("invalid frontend path: {error}")))?;
    if url.origin() != base.origin() {
        return Err(AppError::Internal(anyhow::anyhow!(
            "frontend link must stay on FRONTEND_BASE_URL"
        )));
    }
    Ok(url)
}

fn oauth_error_redirect(
    state: &AppState,
    mode: &str,
    return_to: &str,
    error: &str,
    provider: &str,
) -> AppResult<Redirect> {
    tracing::warn!(
        subsystem = "auth",
        event = "oauth_authentication_failed",
        provider,
        reason = error,
        "OAuth authentication failed"
    );
    if is_mobile_redirect_uri(state, return_to) {
        return mobile_redirect(return_to, &[("error", error), ("provider", provider)]);
    }
    let path = if mode == "register" {
        "/register"
    } else {
        "/login"
    };
    let mut url = frontend_url(state, path)?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("oauth_error", error);
        query.append_pair("oauth_provider", provider);
        if return_to != "/dashboard" {
            query.append_pair("callbackUrl", return_to);
        }
    }
    Ok(Redirect::temporary(url.as_str()))
}

fn google_error_redirect(
    state: &AppState,
    mode: &str,
    return_to: &str,
    error: &str,
) -> AppResult<Redirect> {
    oauth_error_redirect(state, mode, return_to, error, "google")
}

fn github_error_redirect(
    state: &AppState,
    mode: &str,
    return_to: &str,
    error: &str,
) -> AppResult<Redirect> {
    oauth_error_redirect(state, mode, return_to, error, "github")
}

fn google_callback_uri(state: &AppState) -> AppResult<String> {
    let base = Url::parse(&state.config.public_base_url)
        .map_err(|error| AppError::Internal(anyhow::anyhow!("invalid PUBLIC_BASE_URL: {error}")))?;
    let callback = base.join("/api/auth/google/callback").map_err(|error| {
        AppError::Internal(anyhow::anyhow!(
            "invalid Google OAuth callback URL: {error}"
        ))
    })?;
    Ok(callback.to_string())
}

fn github_callback_uri(state: &AppState) -> AppResult<String> {
    let base = Url::parse(&state.config.public_base_url)
        .map_err(|error| AppError::Internal(anyhow::anyhow!("invalid PUBLIC_BASE_URL: {error}")))?;
    let callback = base.join("/api/auth/github/callback").map_err(|error| {
        AppError::Internal(anyhow::anyhow!(
            "invalid GitHub OAuth callback URL: {error}"
        ))
    })?;
    Ok(callback.to_string())
}

fn clear_google_state_cookie(cookies: &Cookies, state: &AppState) {
    let mut cookie = Cookie::new(GOOGLE_STATE_COOKIE, "");
    cookie.set_path("/api/auth/google");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(state.config.public_base_url.starts_with("https://"));
    cookies.remove(cookie);
}

fn clear_github_state_cookie(cookies: &Cookies, state: &AppState) {
    let mut cookie = Cookie::new(GITHUB_STATE_COOKIE, "");
    cookie.set_path("/api/auth/github");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(state.config.public_base_url.starts_with("https://"));
    cookies.remove(cookie);
}

fn validate_credentials(email: &str, password: &str) -> AppResult<()> {
    if email.is_empty() || !email.contains('@') {
        return Err(AppError::BadRequest(
            "Enter a valid email address.".to_string(),
        ));
    }
    if password.len() < 8 {
        return Err(AppError::BadRequest(
            "Password must be at least 8 characters.".to_string(),
        ));
    }
    Ok(())
}

/// Register a new account with email + password.
#[utoipa::path(
    post,
    path = "/api/auth/register",
    tag = "auth",
    request_body = RegisterRequest,
    responses(
        (status = 201, description = "Account created", body = AuthResponse),
        (status = 400, description = "Invalid input"),
        (status = 409, description = "Email already registered")
    )
)]
pub async fn register(
    State(state): State<AppState>,
    cookies: Cookies,
    headers: HeaderMap,
    AppJson(body): AppJson<RegisterRequest>,
) -> AppResult<Json<AuthResponse>> {
    let email = normalize_email(&body.email);
    validate_credentials(&email, &body.password)?;

    let existing = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users WHERE email = $1")
        .bind(&email)
        .fetch_one(&state.db)
        .await?;
    if existing > 0 {
        return Err(AppError::Conflict(
            "An account with this email already exists.".to_string(),
        ));
    }

    let password_hash = password::hash_password(&body.password)?;
    let id = cuid2::create_id();
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let user = sqlx::query_as::<_, User>(
        r#"
        INSERT INTO users (id, name, email, password_hash)
        VALUES ($1, $2, $3, $4)
        RETURNING *
        "#,
    )
    .bind(&id)
    .bind(name)
    .bind(&email)
    .bind(&password_hash)
    .fetch_one(&state.db)
    .await?;

    let token = session::start_session(&cookies, &state, &headers, &user.id)?;
    set_up_first_workspace(&state, &user.id, body.invite_token.as_deref()).await;
    send_welcome_email(&state, &user);

    Ok(Json(AuthResponse {
        user: user.into(),
        token,
    }))
}

/// Joins a new account to the workspace it was invited to, if any. Other new
/// accounts have no workspace until they pay for one. A failure is logged
/// rather than failing sign-up: the invite link still works afterwards.
async fn set_up_first_workspace(state: &AppState, user_id: &str, invite_token: Option<&str>) {
    if let Err(error) =
        crate::workspaces::onboarding::handle_post_registration(&state.db, user_id, invite_token)
            .await
    {
        tracing::error!(
            subsystem = "workspaces",
            event = "first_workspace_setup_failed",
            user_id = %user_id,
            error = %error,
            "Could not set up the new account's workspace"
        );
    }
}

/// Welcomes a new account, whether it signed up with a password, Google or
/// GitHub. Sent in the background: sign-up succeeds whether or not the email
/// goes out.
fn send_welcome_email(state: &AppState, user: &User) {
    let dashboard = match frontend_url(state, "/dashboard") {
        Ok(url) => url,
        Err(error) => {
            tracing::error!(subsystem = "email", error = %error, "Welcome email skipped");
            return;
        }
    };
    let message = email::welcome(&user.email, user.name.as_deref(), dashboard.as_str());
    email::send_in_background(state.config.clone(), message, "welcome");
}

/// Sign in with email + password.
#[utoipa::path(
    post,
    path = "/api/auth/login",
    tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Signed in", body = AuthResponse),
        (status = 401, description = "Invalid email or password")
    )
)]
pub async fn login(
    State(state): State<AppState>,
    cookies: Cookies,
    headers: HeaderMap,
    AppJson(body): AppJson<LoginRequest>,
) -> AppResult<Json<AuthResponse>> {
    let email = normalize_email(&body.email);
    let invalid = || {
        tracing::warn!(
            subsystem = "auth",
            event = "login_failed",
            reason = "invalid_credentials",
            "Login failed"
        );
        AppError::Unauthorized("Invalid email or password.".to_string())
    };

    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email = $1")
        .bind(&email)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(invalid)?;

    let Some(hash) = user.password_hash.as_deref() else {
        return Err(invalid());
    };
    if !password::verify_password(&body.password, hash) {
        return Err(invalid());
    }

    let token = session::start_session(&cookies, &state, &headers, &user.id)?;
    tracing::info!(
        subsystem = "auth",
        event = "login_succeeded",
        user_id = %user.id,
        "Login succeeded"
    );

    Ok(Json(AuthResponse {
        user: user.into(),
        token,
    }))
}

/// Tells the browser to drop every cookie of this site on sign-out, including
/// any the API doesn't know by name. Browsers that ignore the header still
/// get the explicit removals below.
const CLEAR_SITE_COOKIES: (header::HeaderName, &str) = (
    header::HeaderName::from_static("clear-site-data"),
    "\"cookies\"",
);

/// Removals for the OAuth state cookies. They live under their callback
/// paths, so the browser doesn't send them to logout and they can't be
/// removed from the jar: expiring them at the same path replaces them.
fn expired_oauth_state_cookies(secure: bool) -> [Cookie<'static>; 2] {
    [
        (GOOGLE_STATE_COOKIE, "/api/auth/google"),
        (GITHUB_STATE_COOKIE, "/api/auth/github"),
    ]
    .map(|(name, path)| {
        Cookie::build((name, ""))
            .path(path)
            .http_only(true)
            .same_site(SameSite::Lax)
            .secure(secure)
            .max_age(CookieDuration::ZERO)
            .build()
    })
}

/// Sign out: clear the session cookie and any OAuth sign-in in progress.
#[utoipa::path(
    post,
    path = "/api/auth/logout",
    tag = "auth",
    responses((status = 200, description = "Signed out", body = LogoutResponse))
)]
pub async fn logout(
    State(state): State<AppState>,
    cookies: Cookies,
) -> (
    [(header::HeaderName, &'static str); 1],
    Json<LogoutResponse>,
) {
    session::clear_session_cookie(&cookies, &state);
    for cookie in expired_oauth_state_cookies(state.config.public_base_url.starts_with("https://"))
    {
        cookies.add(cookie);
    }
    ([CLEAR_SITE_COOKIES], Json(LogoutResponse { success: true }))
}

/// Get the current session, if any.
#[utoipa::path(
    get,
    path = "/api/auth/session",
    tag = "auth",
    responses((status = 200, description = "Current session", body = SessionResponse))
)]
pub async fn get_session(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<SessionResponse>> {
    let Some(user) = session::optional_current_user(&cookies, &state).await? else {
        return Ok(Json(SessionResponse { user: None }));
    };
    // Plans belong to workspaces: "pro" means the user has an active seat in
    // at least one Pro workspace.
    let pro = crate::editor::store::user_has_pro_workspace(&state.db, &user.id).await?;
    let mut public: PublicUser = user.into();
    public.plan = if pro { "pro" } else { "free" }.to_string();
    Ok(Json(SessionResponse { user: Some(public) }))
}

/// Begin Google OAuth and bind the callback to a signed, short-lived state cookie.
#[utoipa::path(
    get,
    path = "/api/auth/google/start",
    tag = "auth",
    params(
        ("mode" = Option<String>, Query, description = "login or register"),
        ("return_to" = Option<String>, Query, description = "Safe UI path or MCP authorization callback")
    ),
    responses((status = 307, description = "Redirect to Google's authorization page"))
)]
pub async fn google_start(
    State(state): State<AppState>,
    cookies: Cookies,
    Query(query): Query<GoogleStartQuery>,
) -> AppResult<Redirect> {
    let mode = safe_auth_mode(query.mode.as_deref()).to_string();
    let (return_to, mobile_code_challenge) =
        match mobile_sign_in(&state, &query.return_to, &query.code_challenge) {
            MobileSignIn::No => (
                safe_auth_return_to(&state.config.public_base_url, query.return_to.as_deref()),
                None,
            ),
            MobileSignIn::Yes {
                redirect_uri,
                code_challenge,
            } => (redirect_uri, Some(code_challenge)),
            MobileSignIn::MissingChallenge { redirect_uri } => {
                return google_error_redirect(&state, &mode, &redirect_uri, "invalid_request");
            }
        };
    let (Some(client_id), Some(_)) = (
        state.config.google_client_id.as_deref(),
        state.config.google_client_secret.as_deref(),
    ) else {
        return google_error_redirect(&state, &mode, &return_to, "not_configured");
    };

    let code_verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
    let oauth_state = OAuthState {
        nonce: Uuid::new_v4().simple().to_string(),
        code_verifier: Some(code_verifier),
        mode,
        return_to,
        issued_at: Utc::now().timestamp(),
        invite_token: query
            .invite_token
            .filter(|token| !token.trim().is_empty() && token.len() <= 128),
        mobile_code_challenge,
    };
    let cookie_value = sign_oauth_state(&oauth_state, &state.config.jwt_secret)?;
    let cookie = Cookie::build((GOOGLE_STATE_COOKIE, cookie_value))
        .path("/api/auth/google")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.public_base_url.starts_with("https://"))
        .max_age(CookieDuration::seconds(OAUTH_STATE_MAX_AGE_SECONDS))
        .build();
    cookies.add(cookie);

    let mut authorization_url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth")
        .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))?;
    {
        let mut query = authorization_url.query_pairs_mut();
        query
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", &google_callback_uri(&state)?)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid email profile")
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &oauth_state.nonce);
    }
    Ok(Redirect::temporary(authorization_url.as_str()))
}

/// Complete Google OAuth, link only a verified Google email, and set the API session cookie.
#[utoipa::path(
    get,
    path = "/api/auth/google/callback",
    tag = "auth",
    params(
        ("state" = Option<String>, Query, description = "OAuth state returned by Google"),
        ("code" = Option<String>, Query, description = "Authorization code returned by Google"),
        ("error" = Option<String>, Query, description = "OAuth error returned by Google")
    ),
    responses((status = 307, description = "Redirect to the UI after authentication"))
)]
pub async fn google_callback(
    State(state): State<AppState>,
    cookies: Cookies,
    Query(query): Query<GoogleCallbackQuery>,
) -> AppResult<Redirect> {
    let cookie_value = cookies
        .get(GOOGLE_STATE_COOKIE)
        .map(|cookie| cookie.value().to_string());
    clear_google_state_cookie(&cookies, &state);

    let Some(oauth_state) = cookie_value
        .as_deref()
        .and_then(|value| verify_oauth_state(value, &state.config.jwt_secret))
    else {
        return google_error_redirect(&state, "login", "/dashboard", "invalid_state");
    };
    if query.state.as_deref() != Some(oauth_state.nonce.as_str()) {
        return google_error_redirect(
            &state,
            &oauth_state.mode,
            &oauth_state.return_to,
            "invalid_state",
        );
    }
    if let Some(provider_error) = query.error.as_deref() {
        let error = if provider_error == "access_denied" {
            "cancelled"
        } else {
            "failed"
        };
        return google_error_redirect(&state, &oauth_state.mode, &oauth_state.return_to, error);
    }
    let Some(code) = query.code.as_deref() else {
        return google_error_redirect(&state, &oauth_state.mode, &oauth_state.return_to, "failed");
    };
    let (Some(client_id), Some(client_secret)) = (
        state.config.google_client_id.as_deref(),
        state.config.google_client_secret.as_deref(),
    ) else {
        return google_error_redirect(
            &state,
            &oauth_state.mode,
            &oauth_state.return_to,
            "not_configured",
        );
    };

    let Some(code_verifier) = oauth_state.code_verifier.as_deref() else {
        return google_error_redirect(
            &state,
            &oauth_state.mode,
            &oauth_state.return_to,
            "invalid_state",
        );
    };
    let profile =
        match google_user_info(code, client_id, client_secret, code_verifier, &state).await {
            Ok(profile) => profile,
            Err(error) => {
                tracing::warn!(
                    subsystem = "auth",
                    event = "oauth_profile_request_failed",
                    provider = "google",
                    %error,
                    "Google OAuth user info request failed"
                );
                return google_error_redirect(
                    &state,
                    &oauth_state.mode,
                    &oauth_state.return_to,
                    "failed",
                );
            }
        };
    let oauth_user = match find_or_create_oauth_user(
        &state,
        "google",
        &profile.sub,
        &profile.email,
        profile.name.as_deref(),
        profile.picture.as_deref(),
        "Google",
    )
    .await
    {
        Ok(oauth_user) => oauth_user,
        Err(error) => {
            tracing::error!(
                subsystem = "auth",
                event = "oauth_account_provisioning_failed",
                provider = "google",
                error = %error,
                "Google OAuth account provisioning failed"
            );
            let code = if matches!(error, AppError::Conflict(_)) {
                "account_exists"
            } else {
                "failed"
            };
            return google_error_redirect(&state, &oauth_state.mode, &oauth_state.return_to, code);
        }
    };
    let OAuthUser { user, created } = oauth_user;
    let destination = finish_oauth_sign_in(&state, &cookies, &oauth_state, &user.id).await?;
    if created {
        set_up_first_workspace(&state, &user.id, oauth_state.invite_token.as_deref()).await;
        send_welcome_email(&state, &user);
    }
    tracing::info!(
        subsystem = "auth",
        event = "oauth_login_succeeded",
        provider = "google",
        user_id = %user.id,
        "OAuth login succeeded"
    );
    Ok(Redirect::temporary(destination.as_str()))
}

/// Begin GitHub OAuth and bind the callback to a signed, short-lived state cookie.
#[utoipa::path(
    get,
    path = "/api/auth/github/start",
    tag = "auth",
    params(
        ("mode" = Option<String>, Query, description = "login or register"),
        ("return_to" = Option<String>, Query, description = "Safe UI path or MCP authorization callback")
    ),
    responses((status = 307, description = "Redirect to GitHub's authorization page"))
)]
pub async fn github_start(
    State(state): State<AppState>,
    cookies: Cookies,
    Query(query): Query<GithubStartQuery>,
) -> AppResult<Redirect> {
    let mode = safe_auth_mode(query.mode.as_deref()).to_string();
    let (return_to, mobile_code_challenge) =
        match mobile_sign_in(&state, &query.return_to, &query.code_challenge) {
            MobileSignIn::No => (
                safe_auth_return_to(&state.config.public_base_url, query.return_to.as_deref()),
                None,
            ),
            MobileSignIn::Yes {
                redirect_uri,
                code_challenge,
            } => (redirect_uri, Some(code_challenge)),
            MobileSignIn::MissingChallenge { redirect_uri } => {
                return github_error_redirect(&state, &mode, &redirect_uri, "invalid_request");
            }
        };
    let (Some(client_id), Some(_)) = (
        state.config.github_client_id.as_deref(),
        state.config.github_client_secret.as_deref(),
    ) else {
        return github_error_redirect(&state, &mode, &return_to, "not_configured");
    };

    let oauth_state = OAuthState {
        nonce: Uuid::new_v4().simple().to_string(),
        code_verifier: None,
        mode,
        return_to,
        issued_at: Utc::now().timestamp(),
        invite_token: query
            .invite_token
            .filter(|token| !token.trim().is_empty() && token.len() <= 128),
        mobile_code_challenge,
    };
    let cookie_value = sign_oauth_state(&oauth_state, &state.config.jwt_secret)?;
    let cookie = Cookie::build((GITHUB_STATE_COOKIE, cookie_value))
        .path("/api/auth/github")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.public_base_url.starts_with("https://"))
        .max_age(CookieDuration::seconds(OAUTH_STATE_MAX_AGE_SECONDS))
        .build();
    cookies.add(cookie);

    let mut authorization_url = Url::parse("https://github.com/login/oauth/authorize")
        .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))?;
    {
        let mut query = authorization_url.query_pairs_mut();
        query
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", &github_callback_uri(&state)?)
            .append_pair("scope", "read:user user:email")
            .append_pair("state", &oauth_state.nonce);
    }
    Ok(Redirect::temporary(authorization_url.as_str()))
}

/// Complete GitHub OAuth using a verified primary email and the existing API session.
#[utoipa::path(
    get,
    path = "/api/auth/github/callback",
    tag = "auth",
    params(
        ("state" = Option<String>, Query, description = "OAuth state returned by GitHub"),
        ("code" = Option<String>, Query, description = "Authorization code returned by GitHub"),
        ("error" = Option<String>, Query, description = "OAuth error returned by GitHub")
    ),
    responses((status = 307, description = "Redirect to the UI after authentication"))
)]
pub async fn github_callback(
    State(state): State<AppState>,
    cookies: Cookies,
    Query(query): Query<GithubCallbackQuery>,
) -> AppResult<Redirect> {
    let cookie_value = cookies
        .get(GITHUB_STATE_COOKIE)
        .map(|cookie| cookie.value().to_string());
    clear_github_state_cookie(&cookies, &state);

    let Some(oauth_state) = cookie_value
        .as_deref()
        .and_then(|value| verify_oauth_state(value, &state.config.jwt_secret))
    else {
        return github_error_redirect(&state, "login", "/dashboard", "invalid_state");
    };
    if query.state.as_deref() != Some(oauth_state.nonce.as_str()) {
        return github_error_redirect(
            &state,
            &oauth_state.mode,
            &oauth_state.return_to,
            "invalid_state",
        );
    }
    if let Some(provider_error) = query.error.as_deref() {
        let error = if provider_error == "access_denied" {
            "cancelled"
        } else {
            "failed"
        };
        return github_error_redirect(&state, &oauth_state.mode, &oauth_state.return_to, error);
    }
    let Some(code) = query.code.as_deref() else {
        return github_error_redirect(&state, &oauth_state.mode, &oauth_state.return_to, "failed");
    };
    let (Some(client_id), Some(client_secret)) = (
        state.config.github_client_id.as_deref(),
        state.config.github_client_secret.as_deref(),
    ) else {
        return github_error_redirect(
            &state,
            &oauth_state.mode,
            &oauth_state.return_to,
            "not_configured",
        );
    };

    let profile = match github_user_info(code, client_id, client_secret, &state).await {
        Ok(profile) => profile,
        Err(error) => {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_profile_request_failed",
                provider = "github",
                %error,
                "GitHub OAuth user info request failed"
            );
            return github_error_redirect(
                &state,
                &oauth_state.mode,
                &oauth_state.return_to,
                "failed",
            );
        }
    };
    let oauth_user = match find_or_create_oauth_user(
        &state,
        "github",
        &profile.id,
        &profile.email,
        profile.name.as_deref(),
        profile.avatar_url.as_deref(),
        "GitHub",
    )
    .await
    {
        Ok(oauth_user) => oauth_user,
        Err(error) => {
            tracing::error!(
                subsystem = "auth",
                event = "oauth_account_provisioning_failed",
                provider = "github",
                error = %error,
                "GitHub OAuth account provisioning failed"
            );
            let code = if matches!(error, AppError::Conflict(_)) {
                "account_exists"
            } else {
                "failed"
            };
            return github_error_redirect(&state, &oauth_state.mode, &oauth_state.return_to, code);
        }
    };
    let OAuthUser { user, created } = oauth_user;
    let destination = finish_oauth_sign_in(&state, &cookies, &oauth_state, &user.id).await?;
    if created {
        set_up_first_workspace(&state, &user.id, oauth_state.invite_token.as_deref()).await;
        send_welcome_email(&state, &user);
    }
    tracing::info!(
        subsystem = "auth",
        event = "oauth_login_succeeded",
        provider = "github",
        user_id = %user.id,
        "OAuth login succeeded"
    );
    Ok(Redirect::temporary(destination.as_str()))
}

async fn google_user_info(
    code: &str,
    client_id: &str,
    client_secret: &str,
    code_verifier: &str,
    state: &AppState,
) -> AppResult<GoogleUserInfo> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| {
            AppError::Internal(anyhow::anyhow!(
                "failed to initialize Google OAuth HTTP client: {error}"
            ))
        })?;
    let token_response = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("code", code),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", google_callback_uri(state)?.as_str()),
            ("grant_type", "authorization_code"),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_token_exchange_failed",
                provider = "google",
                %error,
                "Google OAuth token exchange failed"
            );
            AppError::Gateway(502, "Google sign-in could not be completed.".to_string())
        })?;
    if !token_response.status().is_success() {
        tracing::warn!(
            subsystem = "auth",
            event = "oauth_token_exchange_rejected",
            provider = "google",
            status = %token_response.status(),
            "Google OAuth token exchange was rejected"
        );
        return Err(AppError::Gateway(
            502,
            "Google sign-in could not be completed.".to_string(),
        ));
    }
    let token = token_response
        .json::<GoogleTokenResponse>()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_token_response_invalid",
                provider = "google",
                %error,
                "Google OAuth token response was invalid"
            );
            AppError::Gateway(502, "Google sign-in could not be completed.".to_string())
        })?;

    let profile_response = client
        .get("https://openidconnect.googleapis.com/v1/userinfo")
        .bearer_auth(token.access_token)
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_profile_request_failed",
                provider = "google",
                %error,
                "Google user info request failed"
            );
            AppError::Gateway(502, "Google sign-in could not be completed.".to_string())
        })?;
    if !profile_response.status().is_success() {
        tracing::warn!(
            subsystem = "auth",
            event = "oauth_profile_request_rejected",
            provider = "google",
            status = %profile_response.status(),
            "Google user info request was rejected"
        );
        return Err(AppError::Gateway(
            502,
            "Google sign-in could not be completed.".to_string(),
        ));
    }
    let profile = profile_response
        .json::<GoogleUserInfo>()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_profile_response_invalid",
                provider = "google",
                %error,
                "Google user info response was invalid"
            );
            AppError::Gateway(502, "Google sign-in could not be completed.".to_string())
        })?;
    if !profile.email_verified
        || profile.sub.trim().is_empty()
        || !normalize_email(&profile.email).contains('@')
    {
        return Err(AppError::Unauthorized(
            "Google did not verify this email address.".to_string(),
        ));
    }
    Ok(profile)
}

async fn github_user_info(
    code: &str,
    client_id: &str,
    client_secret: &str,
    state: &AppState,
) -> AppResult<GithubUserInfo> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| {
            AppError::Internal(anyhow::anyhow!(
                "failed to initialize GitHub OAuth HTTP client: {error}"
            ))
        })?;
    let token_response = client
        .post("https://github.com/login/oauth/access_token")
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("code", code),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", github_callback_uri(state)?.as_str()),
        ])
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_token_exchange_failed",
                provider = "github",
                %error,
                "GitHub OAuth token exchange failed"
            );
            AppError::Gateway(502, "GitHub sign-in could not be completed.".to_string())
        })?;
    if !token_response.status().is_success() {
        tracing::warn!(
            subsystem = "auth",
            event = "oauth_token_exchange_rejected",
            provider = "github",
            status = %token_response.status(),
            "GitHub OAuth token exchange was rejected"
        );
        return Err(AppError::Gateway(
            502,
            "GitHub sign-in could not be completed.".to_string(),
        ));
    }
    let token = token_response
        .json::<GithubTokenResponse>()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_token_response_invalid",
                provider = "github",
                %error,
                "GitHub OAuth token response was invalid"
            );
            AppError::Gateway(502, "GitHub sign-in could not be completed.".to_string())
        })?;

    let profile_response = client
        .get("https://api.github.com/user")
        .bearer_auth(&token.access_token)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header(reqwest::header::USER_AGENT, "SketchFlow")
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_profile_request_failed",
                provider = "github",
                %error,
                "GitHub profile request failed"
            );
            AppError::Gateway(502, "GitHub sign-in could not be completed.".to_string())
        })?;
    if !profile_response.status().is_success() {
        tracing::warn!(
            subsystem = "auth",
            event = "oauth_profile_request_rejected",
            provider = "github",
            status = %profile_response.status(),
            "GitHub profile request was rejected"
        );
        return Err(AppError::Gateway(
            502,
            "GitHub sign-in could not be completed.".to_string(),
        ));
    }
    let profile = profile_response
        .json::<GithubProfile>()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_profile_response_invalid",
                provider = "github",
                %error,
                "GitHub profile response was invalid"
            );
            AppError::Gateway(502, "GitHub sign-in could not be completed.".to_string())
        })?;
    if profile.id == 0 || profile.login.trim().is_empty() {
        return Err(AppError::Unauthorized(
            "GitHub did not return a valid account.".to_string(),
        ));
    }

    let emails_response = client
        .get("https://api.github.com/user/emails")
        .bearer_auth(&token.access_token)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header(reqwest::header::USER_AGENT, "SketchFlow")
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_email_request_failed",
                provider = "github",
                %error,
                "GitHub email request failed"
            );
            AppError::Gateway(502, "GitHub sign-in could not be completed.".to_string())
        })?;
    if !emails_response.status().is_success() {
        tracing::warn!(
            subsystem = "auth",
            event = "oauth_email_request_rejected",
            provider = "github",
            status = %emails_response.status(),
            "GitHub email request was rejected"
        );
        return Err(AppError::Gateway(
            502,
            "GitHub sign-in could not be completed.".to_string(),
        ));
    }
    let emails = emails_response
        .json::<Vec<GithubEmail>>()
        .await
        .map_err(|error| {
            tracing::warn!(
                subsystem = "auth",
                event = "oauth_email_response_invalid",
                provider = "github",
                %error,
                "GitHub email response was invalid"
            );
            AppError::Gateway(502, "GitHub sign-in could not be completed.".to_string())
        })?;
    let email = verified_primary_github_email(emails).ok_or_else(|| {
        AppError::Unauthorized(
            "GitHub did not provide a verified primary email address.".to_string(),
        )
    })?;

    let name = profile
        .name
        .filter(|name| !name.trim().is_empty())
        .or(Some(profile.login));
    Ok(GithubUserInfo {
        id: profile.id.to_string(),
        email,
        name,
        avatar_url: profile.avatar_url,
    })
}

fn verified_primary_github_email(emails: Vec<GithubEmail>) -> Option<String> {
    emails
        .into_iter()
        .find(|email| email.primary && email.verified)
        .map(|email| normalize_email(&email.email))
        .filter(|email| {
            !email.chars().any(char::is_whitespace)
                && email.split_once('@').is_some_and(|(local, domain)| {
                    !local.is_empty()
                        && !domain.contains('@')
                        && domain.contains('.')
                        && !domain.starts_with('.')
                        && !domain.ends_with('.')
                })
        })
}

/// The user already linked to this Google or GitHub account, if any.
async fn linked_user(
    connection: &mut sqlx::PgConnection,
    provider: &str,
    provider_account_id: &str,
) -> AppResult<Option<User>> {
    Ok(sqlx::query_as::<_, User>(
        r#"
        SELECT users.*
        FROM users
        JOIN accounts ON accounts.user_id = users.id
        WHERE accounts.provider = $1
          AND accounts.provider_account_id = $2
        "#,
    )
    .bind(provider)
    .bind(provider_account_id)
    .fetch_optional(connection)
    .await?)
}

/// The user behind a Google or GitHub sign-in, and whether this sign-in
/// created their account (and so should welcome them).
struct OAuthUser {
    user: User,
    created: bool,
}

async fn find_or_create_oauth_user(
    state: &AppState,
    provider: &str,
    provider_account_id: &str,
    email: &str,
    name: Option<&str>,
    image: Option<&str>,
    provider_name: &str,
) -> AppResult<OAuthUser> {
    let email = normalize_email(email);
    let mut transaction = state.db.begin().await?;
    if let Some(user) = linked_user(&mut transaction, provider, provider_account_id).await? {
        transaction.commit().await?;
        return Ok(OAuthUser {
            user,
            created: false,
        });
    }

    let existing_user = sqlx::query_scalar::<_, String>("SELECT id FROM users WHERE email = $1")
        .bind(&email)
        .fetch_optional(&mut *transaction)
        .await?;
    if existing_user.is_some() {
        // Another sign-in for the same account may have created it since the
        // lookup above; that is a returning sign-in, not a taken email.
        if let Some(user) = linked_user(&mut transaction, provider, provider_account_id).await? {
            transaction.commit().await?;
            return Ok(OAuthUser {
                user,
                created: false,
            });
        }
        return Err(AppError::Conflict(
            "An account with this email already exists.".to_string(),
        ));
    }

    let name = name.map(str::trim).filter(|value| !value.is_empty());
    let image = image.filter(|value| value.starts_with("https://"));
    let user = sqlx::query_as::<_, User>(
        r#"
        INSERT INTO users (id, name, email, email_verified, image)
        VALUES ($1, $2, $3, now(), $4)
        ON CONFLICT (email) DO NOTHING
        RETURNING *
        "#,
    )
    .bind(cuid2::create_id())
    .bind(name)
    .bind(&email)
    .bind(image)
    .fetch_optional(&mut *transaction)
    .await?;
    let Some(user) = user else {
        // Another sign-in for the same account won the race and created it.
        if let Some(user) = linked_user(&mut transaction, provider, provider_account_id).await? {
            transaction.commit().await?;
            return Ok(OAuthUser {
                user,
                created: false,
            });
        }
        return Err(AppError::Conflict(
            "An account with this email already exists.".to_string(),
        ));
    };

    sqlx::query(
        r#"
        INSERT INTO accounts (user_id, type, provider, provider_account_id)
        VALUES ($1, 'oauth', $2, $3)
        ON CONFLICT (provider, provider_account_id) DO NOTHING
        "#,
    )
    .bind(&user.id)
    .bind(provider)
    .bind(provider_account_id)
    .execute(&mut *transaction)
    .await?;
    let linked_user_id = sqlx::query_scalar::<_, String>(
        "SELECT user_id FROM accounts WHERE provider = $1 AND provider_account_id = $2",
    )
    .bind(provider)
    .bind(provider_account_id)
    .fetch_one(&mut *transaction)
    .await?;
    if linked_user_id != user.id {
        return Err(AppError::Conflict(format!(
            "This {provider_name} account is linked to a different SketchFlow account."
        )));
    }
    transaction.commit().await?;
    Ok(OAuthUser {
        user,
        created: true,
    })
}

#[cfg(test)]
mod oauth_tests {
    use super::*;

    #[test]
    fn logout_expires_oauth_state_cookies_at_their_paths() {
        let [google, github] = expired_oauth_state_cookies(true);
        for (cookie, name, path) in [
            (&google, GOOGLE_STATE_COOKIE, "/api/auth/google"),
            (&github, GITHUB_STATE_COOKIE, "/api/auth/github"),
        ] {
            assert_eq!(cookie.name(), name);
            assert_eq!(cookie.value(), "");
            assert_eq!(cookie.path(), Some(path));
            assert_eq!(cookie.max_age(), Some(CookieDuration::ZERO));
            assert_eq!(cookie.http_only(), Some(true));
            assert_eq!(cookie.secure(), Some(true));
        }
        assert_eq!(CLEAR_SITE_COOKIES.0.as_str(), "clear-site-data");
        assert_eq!(CLEAR_SITE_COOKIES.1, "\"cookies\"");
    }

    #[test]
    fn rejects_external_and_malformed_return_paths() {
        assert_eq!(
            safe_return_to(Some("/dashboard?tab=recent")),
            "/dashboard?tab=recent"
        );
        assert_eq!(safe_return_to(Some("//attacker.example")), "/dashboard");
        assert_eq!(
            safe_return_to(Some("https://attacker.example")),
            "/dashboard"
        );
        assert_eq!(safe_return_to(Some("/\\attacker.example")), "/dashboard");
    }

    #[test]
    fn allows_only_the_configured_mcp_authorization_return_url() {
        let public_base = "https://backend.example";
        assert_eq!(
            safe_auth_return_to(
                public_base,
                Some("https://backend.example/api/mcp/oauth/authorize?state=xyz")
            ),
            "https://backend.example/api/mcp/oauth/authorize?state=xyz"
        );
        assert_eq!(
            safe_auth_return_to(public_base, Some("/api/mcp/oauth/authorize?state=xyz")),
            "https://backend.example/api/mcp/oauth/authorize?state=xyz"
        );
        assert_eq!(
            safe_auth_return_to(
                public_base,
                Some("https://attacker.example/api/mcp/oauth/authorize")
            ),
            "/dashboard"
        );
        assert_eq!(
            safe_auth_return_to(public_base, Some("https://backend.example/api/auth/logout")),
            "/dashboard"
        );
        assert_eq!(
            safe_auth_return_to(public_base, Some("/dashboard?tab=recent")),
            "/dashboard?tab=recent"
        );
    }

    #[test]
    fn accepts_only_s256_shaped_pkce_challenges() {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(b"verifier"));
        assert!(is_valid_code_challenge(&challenge));
        assert!(!is_valid_code_challenge("plain-verifier"));
        assert!(!is_valid_code_challenge(&format!("{}=", &challenge[..42])));
    }

    #[test]
    fn mobile_redirect_adds_the_query_to_the_app_uri() {
        let redirect = mobile_redirect("sketchflow://auth", &[("error", "cancelled")]).unwrap();
        let response = axum::response::IntoResponse::into_response(redirect);
        assert_eq!(
            response.headers()[header::LOCATION],
            "sketchflow://auth?error=cancelled"
        );
    }

    #[test]
    fn signed_oauth_state_round_trips_and_rejects_tampering() {
        let state = OAuthState {
            nonce: "random-oauth-state".to_string(),
            code_verifier: Some("a".repeat(64)),
            mode: "register".to_string(),
            return_to: "/dashboard?tab=recent".to_string(),
            issued_at: Utc::now().timestamp(),
            invite_token: Some("invite-token".to_string()),
            mobile_code_challenge: None,
        };
        let cookie = sign_oauth_state(&state, "test-secret").unwrap();

        assert_eq!(
            verify_oauth_state(&cookie, "test-secret").map(|decoded| decoded.nonce),
            Some("random-oauth-state".to_string())
        );
        assert!(verify_oauth_state(&cookie, "different-secret").is_none());
    }

    #[test]
    fn github_email_must_be_verified_and_primary() {
        let emails = vec![
            GithubEmail {
                email: "private@example.com".to_string(),
                primary: true,
                verified: false,
            },
            GithubEmail {
                email: "secondary@example.com".to_string(),
                primary: false,
                verified: true,
            },
            GithubEmail {
                email: "USER@Example.COM".to_string(),
                primary: true,
                verified: true,
            },
        ];

        assert_eq!(
            verified_primary_github_email(emails),
            Some("user@example.com".to_string())
        );
    }

    #[test]
    fn rejects_github_email_list_without_a_verified_primary_address() {
        let emails = vec![GithubEmail {
            email: "not-an-email".to_string(),
            primary: true,
            verified: true,
        }];

        assert_eq!(verified_primary_github_email(emails), None);
    }

    /// Only the sign-in that creates an account is welcomed: a returning
    /// sign-in, the loser of two simultaneous first sign-ins, and a refused
    /// sign-up (email already taken) are not.
    #[tokio::test]
    #[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
    async fn oauth_sign_in_reports_only_new_accounts_as_created() {
        use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
        use std::{str::FromStr, sync::Arc};

        let url =
            std::env::var("DASHBOARD_TEST_DATABASE_URL").expect("set DASHBOARD_TEST_DATABASE_URL");
        let options = PgConnectOptions::from_str(&url).unwrap();
        assert!(matches!(
            options.get_host(),
            "127.0.0.1" | "localhost" | "::1"
        ));
        assert!(options.get_database().unwrap().ends_with("_test"));
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let schema = format!("oauth_test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let db = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let state = AppState {
            db: db.clone(),
            config: Arc::new(crate::config::AppConfig::from_env()),
            collaboration: crate::routes::collaboration::CollaborationHub::default(),
            cache: crate::cache::RedisCache::default(),
            seat_billing: Arc::new(crate::workspaces::testing::RecordingSeatBilling::default()),
            mailer: Arc::new(crate::workspaces::testing::RecordingMailer::default()),
        };
        let sign_in = |provider: &'static str, id: &'static str, email: &'static str| {
            let state = state.clone();
            async move {
                find_or_create_oauth_user(&state, provider, id, email, Some("Ada"), None, provider)
                    .await
            }
        };

        let first = sign_in("google", "g-1", "ada@test.invalid").await.unwrap();
        assert!(first.created);
        let again = sign_in("google", "g-1", "Ada@Test.invalid").await.unwrap();
        assert!(!again.created);
        assert_eq!(again.user.id, first.user.id);

        // Another provider with an email that already has an account is refused.
        let taken = sign_in("github", "gh-1", "ada@test.invalid").await;
        assert!(matches!(taken, Err(AppError::Conflict(_))));

        // Two first sign-ins at once: one account, welcomed once.
        let (a, b) = tokio::join!(
            sign_in("github", "gh-2", "grace@test.invalid"),
            sign_in("github", "gh-2", "grace@test.invalid")
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.user.id, b.user.id);
        assert_eq!([a.created, b.created].iter().filter(|c| **c).count(), 1);

        db.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }
}

#[cfg(test)]
#[path = "mobile_auth_tests.rs"]
mod mobile_auth_tests;
