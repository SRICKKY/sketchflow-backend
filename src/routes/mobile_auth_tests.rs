//! Sign-in for the mobile app: the session token in the response body and
//! bearer requests. These need Postgres: set DASHBOARD_TEST_DATABASE_URL to a
//! loopback database whose name ends in `_test`, then run
//! `cargo test -- --ignored mobile_auth`.

use super::*;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    middleware,
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::{str::FromStr, sync::Arc};
use tower::ServiceExt;
use tower_cookies::CookieManagerLayer;

struct TestDb {
    admin: PgPool,
    schema: String,
    state: AppState,
}

impl TestDb {
    async fn new() -> Self {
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
        let schema = format!("mobile_auth_test_{}", Uuid::new_v4().simple());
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
            db,
            config: Arc::new(crate::config::AppConfig::from_env()),
            collaboration: crate::routes::collaboration::CollaborationHub::default(),
            cache: crate::cache::RedisCache::default(),
            seat_billing: Arc::new(crate::workspaces::testing::RecordingSeatBilling::default()),
            mailer: Arc::new(crate::workspaces::testing::RecordingMailer::default()),
        };
        Self {
            admin,
            schema,
            state,
        }
    }

    async fn drop_schema(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(&self.admin)
            .await
            .unwrap();
    }
}

/// The auth routes with the same cookie and bearer layers as main.rs.
fn app(state: AppState) -> Router {
    Router::new()
        .route("/api/auth/register", post(register))
        .route("/api/auth/login", post(login))
        .route("/api/auth/session", get(get_session))
        .route("/api/auth/mobile/exchange", post(mobile_exchange))
        .route("/api/auth/github/start", get(github_start))
        .with_state(state)
        .layer(CookieManagerLayer::new())
        .layer(middleware::from_fn(crate::auth::bearer::bearer_session))
}

struct Reply {
    status: StatusCode,
    set_cookie: bool,
    body: Value,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let set_cookie = response.headers().contains_key(header::SET_COOKIE);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    Reply {
        status,
        set_cookie,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

fn post_json(path: &str, body: Value, mobile: bool) -> Request<Body> {
    let mut builder = Request::post(path).header("content-type", "application/json");
    if mobile {
        builder = builder.header(crate::auth::bearer::CLIENT_HEADER, "mobile");
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn session_with_bearer(token: &str) -> Request<Body> {
    Request::get("/api/auth/session")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
#[ignore = "needs DASHBOARD_TEST_DATABASE_URL"]
async fn mobile_auth_returns_a_token_instead_of_a_cookie() {
    let db = TestDb::new().await;
    let app = app(db.state.clone());
    let account = json!({ "email": "ada@test.invalid", "password": "correct horse" });

    let registered = send(&app, post_json("/api/auth/register", account.clone(), true)).await;
    assert_eq!(registered.status, StatusCode::OK, "{}", registered.body);
    assert!(!registered.set_cookie, "the app gets no cookie");
    let token = registered.body["token"].as_str().expect("token").to_owned();

    let session = send(&app, session_with_bearer(&token)).await;
    assert_eq!(session.body["user"]["email"], "ada@test.invalid");

    let mobile_login = send(&app, post_json("/api/auth/login", account.clone(), true)).await;
    assert!(mobile_login.body["token"].is_string());
    assert!(!mobile_login.set_cookie);

    // The browser keeps getting a cookie and never sees the token.
    let web_login = send(&app, post_json("/api/auth/login", account, false)).await;
    assert_eq!(web_login.status, StatusCode::OK);
    assert!(web_login.set_cookie);
    assert!(web_login.body.get("token").is_none(), "{}", web_login.body);

    db.drop_schema().await;
}

#[tokio::test]
#[ignore = "needs DASHBOARD_TEST_DATABASE_URL"]
async fn mobile_auth_bearer_token_wins_over_a_cookie_and_bad_tokens_sign_no_one_in() {
    let db = TestDb::new().await;
    let app = app(db.state.clone());
    let register = |email: &str| {
        post_json(
            "/api/auth/register",
            json!({ "email": email, "password": "correct horse" }),
            true,
        )
    };
    let ada = send(&app, register("ada@test.invalid")).await.body["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let grace = send(&app, register("grace@test.invalid")).await.body["token"]
        .as_str()
        .unwrap()
        .to_owned();

    let both = Request::get("/api/auth/session")
        .header("authorization", format!("Bearer {ada}"))
        .header("cookie", format!("sketchflow_session={grace}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&app, both).await.body["user"]["email"],
        "ada@test.invalid"
    );

    let mut tampered = ada.clone();
    tampered.pop();
    tampered.push(if ada.ends_with('A') { 'B' } else { 'A' });
    let session = send(&app, session_with_bearer(&tampered)).await;
    assert!(session.body["user"].is_null(), "{}", session.body);

    db.drop_schema().await;
}

const VERIFIER: &str = "a-long-random-pkce-verifier-made-by-the-mobile-app-0123456789";

fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Runs the end of a Google/GitHub sign-in started by the app and returns
/// the one-time code from the redirect to sketchflow://auth.
async fn mobile_oauth_code(state: &AppState, user_id: &str) -> String {
    let oauth_state = OAuthState {
        nonce: "nonce".to_owned(),
        code_verifier: None,
        mode: "login".to_owned(),
        return_to: "sketchflow://auth".to_owned(),
        issued_at: Utc::now().timestamp(),
        invite_token: None,
        mobile_code_challenge: Some(challenge_for(VERIFIER)),
    };
    let cookies = Cookies::default();
    let url = finish_oauth_sign_in(state, &cookies, &oauth_state, user_id)
        .await
        .unwrap();
    assert_eq!(url.scheme(), "sketchflow");
    assert!(cookies.list().is_empty(), "the app gets no cookie");
    url.query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.into_owned())
        .expect("code")
}

fn exchange(code: &str, verifier: &str) -> Request<Body> {
    post_json(
        "/api/auth/mobile/exchange",
        json!({ "code": code, "codeVerifier": verifier }),
        false,
    )
}

#[tokio::test]
#[ignore = "needs DASHBOARD_TEST_DATABASE_URL"]
async fn mobile_auth_oauth_code_is_swapped_once_for_a_token() {
    let db = TestDb::new().await;
    let app = app(db.state.clone());
    let registered = send(
        &app,
        post_json(
            "/api/auth/register",
            json!({ "email": "ada@test.invalid", "password": "correct horse" }),
            true,
        ),
    )
    .await;
    let user_id = registered.body["user"]["id"].as_str().unwrap().to_owned();

    let code = mobile_oauth_code(&db.state, &user_id).await;
    let swapped = send(&app, exchange(&code, VERIFIER)).await;
    assert_eq!(swapped.status, StatusCode::OK, "{}", swapped.body);
    let token = swapped.body["token"].as_str().unwrap();
    let session = send(&app, session_with_bearer(token)).await;
    assert_eq!(session.body["user"]["id"], user_id.as_str());

    let again = send(&app, exchange(&code, VERIFIER)).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST, "a code works once");

    // The wrong verifier fails, and uses the code up.
    let code = mobile_oauth_code(&db.state, &user_id).await;
    let wrong = send(&app, exchange(&code, "another-apps-guess")).await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST);
    let right_after = send(&app, exchange(&code, VERIFIER)).await;
    assert_eq!(right_after.status, StatusCode::BAD_REQUEST);

    // An expired code fails.
    let code = mobile_oauth_code(&db.state, &user_id).await;
    sqlx::query("UPDATE mobile_auth_codes SET expires_at = now() - interval '1 second' WHERE code_hash = $1")
        .bind(hash_mobile_auth_code(&code))
        .execute(&db.state.db)
        .await
        .unwrap();
    let expired = send(&app, exchange(&code, VERIFIER)).await;
    assert_eq!(expired.status, StatusCode::BAD_REQUEST);
    assert!(expired.body["error"].is_string());

    db.drop_schema().await;
}

#[tokio::test]
#[ignore = "needs DASHBOARD_TEST_DATABASE_URL"]
async fn mobile_auth_start_without_a_pkce_challenge_returns_to_the_app_with_an_error() {
    let db = TestDb::new().await;
    let app = app(db.state.clone());
    let response = app
        .clone()
        .oneshot(
            Request::get("/api/auth/github/start?return_to=sketchflow%3A%2F%2Fauth")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(
        location,
        "sketchflow://auth?error=invalid_request&provider=github"
    );
    db.drop_schema().await;
}
