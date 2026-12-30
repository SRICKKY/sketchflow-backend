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
