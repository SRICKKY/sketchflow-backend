//! Database-backed tests for workspace subscriptions: onboarding across
//! workspaces, plan isolation, seat billing under concurrency, the billing
//! lifecycle, and exactly-once webhooks and emails.
//!
//! Like the other DB tests they need an explicit loopback Postgres whose
//! database name ends in `_test`: set `DASHBOARD_TEST_DATABASE_URL` and run
//! `cargo test -- --ignored`. Each test works in its own throwaway schema.

use std::{str::FromStr, sync::Arc};

use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    PgPool,
};

use super::{
    billing::{
        apply_checkout_subscription, handle_webhook_event, record_workspace_invoice,
        CheckoutSubscription,
    },
    context::WorkspaceContext,
    load_workspace,
    notifier::{run_billing_notifications, send_billing_email},
    onboarding::{
        accept_invitation, accept_pending_invitation, checkout_for_user, display_name,
        handle_post_registration, pending_invitations_for, preview_invitation,
        reissue_pending_invitation, resolve_active_workspace, start_workspace_checkout,
        switch_workspace,
    },
    require_feature,
    seats::invite_member,
    testing::{personal_workspace, RecordingMailer, RecordingSeatBilling},
    BillingInterval, BillingStatus, EmailType, Feature, PlanTier, SeatStatus, WorkspaceRole,
};
use crate::{error::AppError, models::user::User, state::AppState};

pub(crate) async fn test_db() -> PgPool {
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
    let schema = format!("workspace_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let db = PgPoolOptions::new()
        .max_connections(10)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    db
}

pub(crate) fn state(
    db: &PgPool,
    billing: &RecordingSeatBilling,
    mailer: &RecordingMailer,
) -> AppState {
    AppState {
        db: db.clone(),
        config: Arc::new(crate::config::AppConfig::from_env()),
        collaboration: crate::routes::collaboration::CollaborationHub::default(),
        cache: crate::cache::RedisCache::default(),
        seat_billing: Arc::new(billing.clone()),
        mailer: Arc::new(mailer.clone()),
    }
}

pub(crate) async fn user(db: &PgPool, id: &str) {
    sqlx::query("INSERT INTO users(id,name,email) VALUES($1,$1,$2)")
        .bind(id)
        .bind(format!("{id}@test.invalid"))
        .execute(db)
        .await
        .unwrap();
}

async fn load_user(db: &PgPool, id: &str) -> User {
    sqlx::query_as("SELECT * FROM users WHERE id=$1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// A Pro workspace owned by `owner`, billed for `seats` seats through the
/// Paddle subscription `sub_<id>`.
pub(crate) async fn pro_workspace(db: &PgPool, id: &str, owner: &str, seats: i32, interval: &str) {
    sqlx::query(
        "INSERT INTO workspaces(id,name,slug,created_by_id,owner_id,plan_tier,billing_status,
                                seat_limit,billing_interval,paddle_subscription_id,current_period_end)
         VALUES($1,$1,$1,$2,$2,'PRO','ACTIVE',$3,$4::workspace_billing_interval,'sub_'||$1,
                now()+interval '30 days')",
    )
    .bind(id)
    .bind(owner)
    .bind(seats)
    .bind(interval)
    .execute(db)
    .await
    .unwrap();
    add_member(db, id, owner, "OWNER").await;
}

pub(crate) async fn add_member(db: &PgPool, workspace: &str, user_id: &str, role: &str) {
    sqlx::query(
        "INSERT INTO workspace_members(id,workspace_id,user_id,role,is_billable,seat_status)
         VALUES($1||':'||$2,$1,$2,$3::workspace_role,$3<>'GUEST','ACTIVE')",
    )
    .bind(workspace)
    .bind(user_id)
    .bind(role)
    .execute(db)
    .await
    .unwrap();
}

pub(crate) async fn boards(db: &PgPool, workspace: &str, owner: &str, count: i32) {
    sqlx::query(
        "INSERT INTO boards(id,name,owner_id,workspace_id,updated_at)
         SELECT $1||'-board-'||n,'Board '||n,$2,$1,
                '2026-01-01T00:00:00Z'::timestamptz+n*interval '1 hour'
         FROM generate_series(1,$3) n",
    )
    .bind(workspace)
    .bind(owner)
    .bind(count)
    .execute(db)
    .await
    .unwrap();
}

pub(crate) async fn last_active(db: &PgPool, user_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT last_active_workspace_id FROM users WHERE id=$1")
        .bind(user_id)
        .fetch_one(db)
        .await
        .unwrap()
}

fn assert_upgrade_required(result: Result<(), AppError>) {
    match result {
        Err(AppError::Coded { status, code, .. }) => {
            assert_eq!((status, code), (402, "UPGRADE_REQUIRED"))
        }
        other => panic!("expected UPGRADE_REQUIRED, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn invited_signup_joins_three_pro_workspaces_without_a_personal_one() {
    let db = test_db().await;
    let billing = RecordingSeatBilling::default();
    for (workspace, owner) in [("acme", "o1"), ("globex", "o2"), ("initech", "o3")] {
        user(&db, owner).await;
        pro_workspace(&db, workspace, owner, 1, "MONTH").await;
    }
    user(&db, "newbie").await;

    // Signs up through the first invite: joins Acme, gets no personal workspace.
    let first = invite_member(&db, &billing, "o1", "acme", "newbie@test.invalid", "MEMBER")
        .await
        .unwrap();
    let joined = handle_post_registration(&db, "newbie", Some(&first.token))
        .await
        .unwrap();
    assert_eq!(
        joined.map(|workspace| workspace.id).as_deref(),
        Some("acme")
    );
    let owned: i64 = sqlx::query_scalar("SELECT count(*) FROM workspaces WHERE owner_id=$1")
        .bind("newbie")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(owned, 0);
    assert_eq!(last_active(&db, "newbie").await.as_deref(), Some("acme"));

    // Each later invite switches them to the workspace they just joined.
    for (workspace, owner) in [("globex", "o2"), ("initech", "o3")] {
        let invite = invite_member(
            &db,
            &billing,
            owner,
            workspace,
            "newbie@test.invalid",
            "MEMBER",
        )
        .await
        .unwrap();
        let mut tx = db.begin().await.unwrap();
        accept_invitation(&mut tx, "newbie", &invite.token)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(last_active(&db, "newbie").await.as_deref(), Some(workspace));
    }

    // Switching back works, and every workspace gives full Pro access.
    switch_workspace(&db, "newbie", "acme").await.unwrap();
    assert_eq!(last_active(&db, "newbie").await.as_deref(), Some("acme"));
    let state = state(&db, &billing, &RecordingMailer::default());
    for workspace in ["acme", "globex", "initech"] {
        let ctx =
            WorkspaceContext::resolve(&state, load_user(&db, "newbie").await, Some(workspace))
                .await
                .unwrap();
        assert!(ctx.is_pro());
        require_feature(ctx.is_pro(), Feature::AiDrawing).unwrap();
    }
    // Their seats were billed to each owner: one more seat per workspace.
    let quantities = billing.quantities.lock().unwrap().clone();
    assert_eq!(
        quantities,
        vec![
            ("sub_acme".to_string(), 2),
            ("sub_globex".to_string(), 2),
            ("sub_initech".to_string(), 2),
        ]
    );
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn plan_limits_follow_the_workspace_not_the_user() {
    let db = test_db().await;
    let billing = RecordingSeatBilling::default();
    let state = state(&db, &billing, &RecordingMailer::default());
    user(&db, "dual").await;
    user(&db, "boss").await;
    // Workspace A: dual's own Free workspace, already at three boards.
    personal_workspace(&db, "dual", false).await;
    boards(&db, "pwdual", "dual", 3).await;
    // Workspace B: someone else's Pro workspace, where dual is a member.
    pro_workspace(&db, "bigco", "boss", 2, "MONTH").await;
    add_member(&db, "bigco", "dual", "MEMBER").await;

    let free = WorkspaceContext::resolve(&state, load_user(&db, "dual").await, Some("pwdual"))
        .await
        .unwrap();
    assert!(!free.is_pro());
    assert_upgrade_required(require_feature(free.is_pro(), Feature::AiDrawing));
    assert_upgrade_required(require_feature(free.is_pro(), Feature::VersionHistory));
    let mut tx = db.begin().await.unwrap();
    assert_upgrade_required(free.check_board_creation_limit(&mut tx).await);
    tx.rollback().await.unwrap();

    let pro = WorkspaceContext::resolve(&state, load_user(&db, "dual").await, Some("bigco"))
        .await
        .unwrap();
    assert!(pro.is_pro());
    require_feature(pro.is_pro(), Feature::AiDrawing).unwrap();
    require_feature(pro.is_pro(), Feature::VersionHistory).unwrap();
    boards(&db, "bigco", "boss", 10).await;
    let mut tx = db.begin().await.unwrap();
    pro.check_board_creation_limit(&mut tx).await.unwrap();
    tx.rollback().await.unwrap();

    // A Free workspace can't take paid members, only guests.
    assert!(matches!(
        invite_member(&db, &billing, "dual", "pwdual", "x@test.invalid", "MEMBER").await,
        Err(AppError::Coded { status: 402, .. })
    ));
    invite_member(&db, &billing, "dual", "pwdual", "x@test.invalid", "GUEST")
        .await
        .unwrap();
    assert!(billing.quantities.lock().unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn concurrent_invites_bill_one_seat_each_in_order() {
    let db = test_db().await;
    let billing = RecordingSeatBilling::default();
    user(&db, "owner").await;
    pro_workspace(&db, "team", "owner", 1, "MONTH").await;

    let (a, b) = tokio::join!(
        invite_member(&db, &billing, "owner", "team", "a@test.invalid", "MEMBER"),
        invite_member(&db, &billing, "owner", "team", "b@test.invalid", "MEMBER"),
    );
    a.unwrap();
    b.unwrap();
    // The workspace row lock makes the two seat changes take turns: Paddle
    // sees 2 then 3, never 2 twice.
    assert_eq!(
        billing.quantities.lock().unwrap().clone(),
        vec![("sub_team".to_string(), 2), ("sub_team".to_string(), 3)]
    );
    let workspace = load_workspace(&db, "team").await.unwrap();
    assert_eq!(workspace.seat_limit, 3);
}

fn payment_failed(event_id: &str, subscription: &str) -> Value {
    json!({
        "event_id": event_id,
        "event_type": "transaction.payment_failed",
        "occurred_at": Utc::now().to_rfc3339(),
        "data": { "id": "txn_failed", "subscription_id": subscription }
    })
}

fn canceled(event_id: &str, subscription: &str, period_end: &str) -> Value {
    json!({
        "event_id": event_id,
        "event_type": "subscription.canceled",
        "occurred_at": Utc::now().to_rfc3339(),
        "data": {
            "id": subscription,
            "status": "canceled",
            "customer_id": "ctm_1",
            "items": [{ "quantity": 3, "price": { "billing_cycle": { "interval": "month" } } }],
            "current_billing_period": { "ends_at": period_end }
        }
    })
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn payment_failure_then_cancellation_downgrades_without_deleting() {
    let db = test_db().await;
    for id in ["owner", "m1", "m2"] {
        user(&db, id).await;
    }
    pro_workspace(&db, "studio", "owner", 3, "MONTH").await;
    add_member(&db, "studio", "m1", "MEMBER").await;
    add_member(&db, "studio", "m2", "ADMIN").await;
    boards(&db, "studio", "owner", 5).await;

    // Payment fails: past due, but Pro keeps working and the owner is told.
    let failed = handle_webhook_event(&db, &payment_failed("evt_fail", "sub_studio"))
        .await
        .unwrap();
    let workspace = load_workspace(&db, "studio").await.unwrap();
    assert_eq!(workspace.billing_status, BillingStatus::PastDue);
    assert!(workspace.is_pro());
    assert_eq!(failed.emails.len(), 1);
    assert_eq!(failed.emails[0].email_type, EmailType::PaymentFailedPastDue);

    // The subscription ends: back to Free, nothing deleted.
    let ended = handle_webhook_event(
        &db,
        &canceled("evt_cancel", "sub_studio", "2026-12-31T00:00:00Z"),
    )
    .await
    .unwrap();
    assert_eq!(
        ended.emails[0].email_type,
        EmailType::SubscriptionExpiredDowngrade
    );
    let workspace = load_workspace(&db, "studio").await.unwrap();
    assert_eq!(workspace.plan_tier, PlanTier::Free);
    assert_eq!(workspace.billing_status, BillingStatus::Canceled);
    assert_eq!(workspace.seat_limit, 1);
    // Free workspaces are read-only: every board locks, nothing to choose.
    assert!(!workspace.requires_board_selection);

    let locks: Vec<(String, bool)> =
        sqlx::query_as("SELECT id,is_locked FROM boards WHERE workspace_id='studio' ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(locks.len(), 5);
    for (id, locked) in &locks {
        assert!(*locked, "{id}");
    }
    let seats: Vec<(String, SeatStatus)> = sqlx::query_as(
        "SELECT user_id,seat_status FROM workspace_members WHERE workspace_id='studio' ORDER BY user_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        seats,
        vec![
            ("m1".to_string(), SeatStatus::SuspendedByPlan),
            ("m2".to_string(), SeatStatus::SuspendedByPlan),
            ("owner".to_string(), SeatStatus::Active),
        ]
    );
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn replayed_webhooks_and_reruns_send_each_email_once() {
    let db = test_db().await;
    let mailer = RecordingMailer::default();
    user(&db, "owner").await;
    user(&db, "admin").await;
    pro_workspace(&db, "yearly", "owner", 2, "YEAR").await;
    add_member(&db, "yearly", "admin", "ADMIN").await;

    // Paddle retries both events; only the first delivery does anything.
    let mut queued = Vec::new();
    for _ in 0..3 {
        queued.extend(
            handle_webhook_event(&db, &payment_failed("evt_fail", "sub_yearly"))
                .await
                .unwrap()
                .emails,
        );
        queued.extend(
            handle_webhook_event(
                &db,
                &canceled("evt_cancel", "sub_yearly", "2026-12-31T00:00:00Z"),
            )
            .await
            .unwrap()
            .emails,
        );
    }
    assert_eq!(queued.len(), 2);
    // Even if the same email is queued twice, the log lets one through.
    for email in queued.iter().chain(queued.iter()) {
        send_billing_email(&db, &mailer, "https://app.test", email)
            .await
            .unwrap();
    }
    // Two emails, to the owner only: once the workspace is back on Free the
    // admin's seat is suspended, and suspended members get no billing mail.
    assert_eq!(mailer.sent.lock().unwrap().len(), 2);

    // The daily job, run twice in one period, sends one renewal reminder.
    user(&db, "renewer").await;
    pro_workspace(&db, "annual", "renewer", 1, "YEAR").await;
    sqlx::query(
        "UPDATE workspaces SET current_period_end=now()+interval '5 days' WHERE id='annual'",
    )
    .execute(&db)
    .await
    .unwrap();
    let now = Utc::now();
    assert_eq!(
        run_billing_notifications(&db, &mailer, "https://app.test", now)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        run_billing_notifications(&db, &mailer, "https://app.test", now + Duration::hours(6))
            .await
            .unwrap(),
        0
    );
    let logged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM subscription_email_logs WHERE paddle_subscription_id='sub_annual'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(logged, 1);
    assert_eq!(mailer.sent.lock().unwrap().len(), 3);
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn invitations_name_a_personal_workspace_after_its_owner() {
    let db = test_db().await;
    let billing = RecordingSeatBilling::default();
    user(&db, "olive").await;
    personal_workspace(&db, "olive", false).await;
    pro_workspace(&db, "acme", "olive", 1, "MONTH").await;

    let personal = invite_member(
        &db,
        &billing,
        "olive",
        "pwolive",
        "guest@test.invalid",
        "GUEST",
    )
    .await
    .unwrap();
    let preview = preview_invitation(&db, &personal.token).await.unwrap();
    assert_eq!(preview.workspace_name, "olive's workspace");
    assert_eq!(
        display_name(&db, "pwolive").await.unwrap(),
        "olive's workspace"
    );
    // Named workspaces keep their own name.
    assert_eq!(display_name(&db, "acme").await.unwrap(), "acme");
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn a_confirmed_checkout_makes_the_workspace_pro_without_a_webhook() {
    let db = test_db().await;
    user(&db, "pat").await;
    personal_workspace(&db, "pat", false).await;
    let paid = |workspace: &str| CheckoutSubscription {
        workspace_id: Some(workspace.to_string()),
        subscription: json!({
            "id": "sub_paid",
            "status": "active",
            "customer_id": "ctm_pat",
            "updated_at": Utc::now().to_rfc3339(),
            "items": [{ "quantity": 1, "price": { "billing_cycle": { "interval": "month" } } }],
            "current_billing_period": { "ends_at": (Utc::now() + Duration::days(30)).to_rfc3339() }
        }),
        transaction: json!({}),
    };

    // A payment made for another workspace can't be applied here.
    assert!(matches!(
        apply_checkout_subscription(&db, "pwpat", paid("someone-else")).await,
        Err(AppError::Forbidden(_))
    ));
    assert!(!load_workspace(&db, "pwpat").await.unwrap().is_pro());

    apply_checkout_subscription(&db, "pwpat", paid("pwpat"))
        .await
        .unwrap();
    let workspace = load_workspace(&db, "pwpat").await.unwrap();
    assert!(workspace.is_pro());
    assert_eq!(
        workspace.paddle_subscription_id.as_deref(),
        Some("sub_paid")
    );

    // Confirming again (the UI polls) is a no-op.
    apply_checkout_subscription(&db, "pwpat", paid("pwpat"))
        .await
        .unwrap();
    assert!(load_workspace(&db, "pwpat").await.unwrap().is_pro());
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn paid_workspace_transactions_become_one_invoice_each_for_the_owner() {
    let db = test_db().await;
    user(&db, "pia").await;
    personal_workspace(&db, "pia", false).await;
    let transaction = json!({
        "id": "txn_first",
        "status": "completed",
        "subscription_id": "sub_pia",
        "currency_code": "USD",
        "billed_at": "2026-12-13T08:54:00Z",
        "custom_data": { "sketchflow_workspace_id": "pwpia" },
        "details": { "totals": { "grand_total": "590" } },
        "billing_period": { "starts_at": "2026-12-13T08:54:00Z", "ends_at": "2027-01-13T08:54:00Z" },
        "items": [{ "price": { "billing_cycle": { "interval": "month" } } }]
    });
    assert_eq!(
        record_workspace_invoice(&db, &transaction)
            .await
            .unwrap()
            .as_deref(),
        Some("pia")
    );
    // The webhook and the confirm step may both report it: still one invoice.
    assert_eq!(
        record_workspace_invoice(&db, &transaction).await.unwrap(),
        None
    );
    let invoices =
        crate::billing::list_invoices_for_user(&db, &crate::config::AppConfig::from_env(), "pia")
            .await
            .unwrap();
    assert_eq!(invoices.len(), 1);
    assert_eq!(invoices[0].amount_minor, 590);
    assert_eq!(invoices[0].interval, "month");
    // An unpaid transaction is not an invoice.
    let draft = json!({ "id": "txn_draft", "status": "draft",
                        "custom_data": { "sketchflow_workspace_id": "pwpia" } });
    assert_eq!(record_workspace_invoice(&db, &draft).await.unwrap(), None);
}

/// GET `path` as `user_id` through the real routes.
async fn get_json(state: &AppState, user_id: &str, path: &str) -> (u16, Value) {
    use tower::ServiceExt;
    let app = crate::routes::workspaces::router()
        .route(
            "/api/billing/invoices/{invoice_id}",
            axum::routing::get(crate::routes::invoices::get_invoice),
        )
        .layer(tower_cookies::CookieManagerLayer::new())
        .with_state(state.clone());
    let token = crate::auth::jwt::issue_token(user_id, &state.config.jwt_secret, 1).unwrap();
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri(path)
                .header("cookie", format!("sketchflow_session={token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn each_workspace_shows_only_its_own_billing() {
    let db = test_db().await;
    for id in ["oli", "ada", "mem", "out"] {
        user(&db, id).await;
        personal_workspace(&db, id, false).await;
    }
    pro_workspace(&db, "acme", "oli", 3, "MONTH").await;
    pro_workspace(&db, "beta", "oli", 1, "YEAR").await;
    add_member(&db, "acme", "ada", "ADMIN").await;
    add_member(&db, "acme", "mem", "MEMBER").await;
    // The renewal carries no custom data, only the subscription.
    for (id, data) in [
        ("txn_acme", json!({ "subscription_id": "sub_acme" })),
        (
            "txn_beta",
            json!({ "custom_data": { "sketchflow_workspace_id": "beta" } }),
        ),
    ] {
        let mut transaction = data;
        transaction["id"] = json!(id);
        transaction["status"] = json!("completed");
        transaction["billed_at"] = json!("2026-12-13T08:54:00Z");
        record_workspace_invoice(&db, &transaction).await.unwrap();
    }
    let state = state(
        &db,
        &RecordingSeatBilling::default(),
        &RecordingMailer::default(),
    );

    let invoices = "/api/workspaces/acme/billing/invoices";
    let (status, body) = get_json(&state, "oli", invoices).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["gatewayPaymentId"], "txn_acme");
    assert_eq!(body[0]["workspaceName"], "acme");
    let acme = format!("/api/billing/invoices/{}", body[0]["id"].as_str().unwrap());
    let (_, beta) = get_json(&state, "oli", "/api/workspaces/beta/billing/invoices").await;
    let beta = format!("/api/billing/invoices/{}", beta[0]["id"].as_str().unwrap());

    // An admin sees this workspace's billing, named for the payer, and
    // nothing of the owner's other workspace.
    assert_eq!(get_json(&state, "ada", invoices).await.0, 200);
    let (status, body) = get_json(&state, "ada", &acme).await;
    assert_eq!(status, 200);
    assert_eq!(body["billedToEmail"], "oli@test.invalid");
    assert_eq!(get_json(&state, "ada", &beta).await.0, 404);
    assert_eq!(get_json(&state, "mem", invoices).await.0, 403);
    assert_eq!(get_json(&state, "mem", &acme).await.0, 404);
    assert_eq!(get_json(&state, "out", invoices).await.0, 404);
    assert_eq!(get_json(&state, "out", &acme).await.0, 404);

    // Only the owner gets the link into their Paddle portal.
    let method = "/api/workspaces/acme/billing/payment-method";
    let (_, body) = get_json(&state, "oli", method).await;
    assert_eq!(body["updateUrl"], "https://pay.example/update");
    let (_, body) = get_json(&state, "ada", method).await;
    assert_eq!(body["last4"], "4242");
    assert_eq!(body["updateUrl"], Value::Null);
    assert_eq!(get_json(&state, "mem", method).await.0, 403);
    let (status, body) = get_json(
        &state,
        "oli",
        "/api/workspaces/pwoli/billing/payment-method",
    )
    .await;
    assert_eq!((status, body), (200, Value::Null));

    let (_, owned) = get_json(&state, "oli", "/api/billing/workspaces").await;
    let ids: Vec<_> = owned["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["id"].as_str().unwrap(), item["isPro"] == true))
        .collect();
    assert_eq!(ids, [("pwoli", false), ("acme", true), ("beta", true)]);
    let (_, owned) = get_json(&state, "ada", "/api/billing/workspaces").await;
    assert_eq!(owned["items"].as_array().unwrap().len(), 1);

    // The payer keeps the invoice of a deleted workspace; its admins don't.
    sqlx::query("DELETE FROM workspaces WHERE id='acme'")
        .execute(&db)
        .await
        .unwrap();
    let (status, body) = get_json(&state, "oli", &acme).await;
    assert_eq!(status, 200);
    assert_eq!(body["workspaceId"], Value::Null);
    assert_eq!(body["workspaceName"], "acme");
    assert_eq!(get_json(&state, "ada", &acme).await.0, 404);
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn the_owner_switches_between_monthly_and_yearly() {
    use super::billing::change_interval;
    use super::BillingInterval::{Month, Year};
    let db = test_db().await;
    for id in ["oli", "ada"] {
        user(&db, id).await;
        personal_workspace(&db, id, false).await;
    }
    pro_workspace(&db, "acme", "oli", 3, "MONTH").await;
    add_member(&db, "acme", "ada", "ADMIN").await;
    let billing = RecordingSeatBilling::default();
    let state = state(&db, &billing, &RecordingMailer::default());

    let preview = "/api/workspaces/acme/billing/interval";
    let (status, costs) = get_json(&state, "oli", preview).await;
    assert_eq!((status, &costs["interval"]), (200, &json!("YEAR")));
    assert_eq!(costs["seats"], 3);
    assert_eq!(get_json(&state, "ada", preview).await.0, 403);

    // Two clicks at once: one change, one refusal.
    let (first, second) = tokio::join!(
        change_interval(&db, &billing, "acme", Year),
        change_interval(&db, &billing, "acme", Year),
    );
    assert!(first.is_ok() != second.is_ok());
    assert_eq!(
        *billing.quantities.lock().unwrap(),
        [("sub_acme".to_string(), 3)]
    );
    let workspace = super::load_workspace(&db, "acme").await.unwrap();
    assert_eq!(workspace.billing_interval, Some(Year));
    assert_eq!(workspace.seat_limit, 3);
    assert_eq!(
        workspace.current_period_end.unwrap().to_rfc3339(),
        "2027-12-14T00:00:00+00:00"
    );

    // A webhook from before the switch arrives late and is ignored.
    let late = json!({
        "event_id": "evt_late", "event_type": "subscription.updated",
        "occurred_at": "2026-12-13T00:00:00Z",
        "data": { "id": "sub_acme", "status": "active", "items": [{ "quantity": 3 }],
                  "billing_cycle": { "interval": "month" } }
    });
    handle_webhook_event(&db, &late).await.unwrap();
    let workspace = super::load_workspace(&db, "acme").await.unwrap();
    assert_eq!(workspace.billing_interval, Some(Year));

    // Not while cancelled, past due, or on Free; Paddle isn't called.
    for change in [
        "cancel_at_period_end=true",
        "cancel_at_period_end=false, billing_status='PAST_DUE'",
    ] {
        sqlx::query(&format!("UPDATE workspaces SET {change} WHERE id='acme'"))
            .execute(&db)
            .await
            .unwrap();
        assert!(matches!(
            change_interval(&db, &billing, "acme", Month).await,
            Err(AppError::Conflict(_))
        ));
    }
    assert!(change_interval(&db, &billing, "pwoli", Year).await.is_err());
    assert_eq!(billing.quantities.lock().unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn an_annual_plan_is_refunded_once_and_ends_now() {
    use super::billing::{apply_refund_event, cancel_with_refund};
    let db = test_db().await;
    for id in ["oli", "ada"] {
        user(&db, id).await;
        personal_workspace(&db, id, false).await;
    }
    pro_workspace(&db, "acme", "oli", 3, "YEAR").await;
    add_member(&db, "acme", "ada", "ADMIN").await;
    let billing = RecordingSeatBilling::default();
    let state = state(&db, &billing, &RecordingMailer::default());
    let path = "/api/workspaces/acme/billing/refund";
    let pay = |days_ago: i64| {
        json!({ "id": "txn_year", "status": "completed", "subscription_id": "sub_acme",
            "billed_at": (chrono::Utc::now() - chrono::Duration::days(days_ago)).to_rfc3339(),
            "currency_code": "USD",
            "items": [{ "quantity": 3, "price": { "billing_cycle": { "interval": "year" } } }],
            "details": { "totals": { "grand_total": "17700" } } })
    };
    let invoice_status = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM invoices WHERE gateway_payment_id='txn_year'",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };

    // Too late: refused, and Pro stays.
    *billing.transactions.lock().unwrap() = vec![pay(16)];
    assert_eq!(get_json(&state, "oli", path).await.1["eligible"], false);
    assert!(matches!(
        cancel_with_refund(&db, &billing, "acme").await,
        Err(AppError::Conflict(_))
    ));

    // Monthly: refused, whatever was paid.
    *billing.transactions.lock().unwrap() = vec![pay(2)];
    for interval in ["MONTH", "YEAR"] {
        sqlx::query(&format!(
            "UPDATE workspaces SET billing_interval='{interval}' WHERE id='acme'"
        ))
        .execute(&db)
        .await
        .unwrap();
        if interval == "MONTH" {
            assert!(cancel_with_refund(&db, &billing, "acme").await.is_err());
        }
    }
    assert!(billing.refunded.lock().unwrap().is_empty());
    assert!(super::load_workspace(&db, "acme").await.unwrap().is_pro());

    record_workspace_invoice(&db, &pay(2)).await.unwrap();
    let (status, offer) = get_json(&state, "oli", path).await;
    assert_eq!((status, &offer["amountMinor"]), (200, &json!(17700)));
    assert_eq!(get_json(&state, "ada", path).await.0, 403);

    // Two clicks at once refund once.
    let (first, second) = tokio::join!(
        cancel_with_refund(&db, &billing, "acme"),
        cancel_with_refund(&db, &billing, "acme"),
    );
    assert!(first.is_ok() != second.is_ok());
    assert_eq!(*billing.refunded.lock().unwrap(), ["txn_year"]);
    assert_eq!(*billing.canceled.lock().unwrap(), ["sub_acme"]);
    assert!(!super::load_workspace(&db, "acme").await.unwrap().is_pro());
    assert_eq!(invoice_status().await, "refund pending");

    // A webhook from before the refund doesn't bring Pro back.
    let late = json!({
        "event_id": "evt_late_refund", "event_type": "subscription.updated",
        "occurred_at": (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        "data": { "id": "sub_acme", "status": "active", "items": [{ "quantity": 3 }],
                  "billing_cycle": { "interval": "year" } }
    });
    handle_webhook_event(&db, &late).await.unwrap();
    assert!(!super::load_workspace(&db, "acme").await.unwrap().is_pro());

    let mut decision = json!({ "action": "refund", "type": "partial", "status": "approved",
        "transaction_id": "txn_year" });
    assert_eq!(apply_refund_event(&db, &decision).await.unwrap(), None);
    decision["type"] = json!("full");
    assert_eq!(
        apply_refund_event(&db, &decision).await.unwrap().as_deref(),
        Some("oli")
    );
    assert_eq!(invoice_status().await, "refunded");
}

fn first_payment(event_id: &str, event_type: &str, workspace: &str, subscription: &str) -> Value {
    json!({
        "event_id": event_id,
        "event_type": event_type,
        "occurred_at": Utc::now().to_rfc3339(),
        "data": {
            "id": subscription,
            "status": if event_type == "subscription.canceled" { "canceled" } else { "active" },
            "customer_id": "ctm_new",
            "custom_data": { "sketchflow_workspace_id": workspace },
            "items": [{ "quantity": 4, "price": { "billing_cycle": { "interval": "year" } } }],
            "current_billing_period": { "ends_at": (Utc::now() + Duration::days(365)).to_rfc3339() }
        }
    })
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn a_new_workspace_exists_only_after_its_payment() {
    let db = test_db().await;
    user(&db, "nina").await;

    // A signup without an invite has no workspace: there is nowhere to save.
    assert!(handle_post_registration(&db, "nina", None)
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        resolve_active_workspace(&db, "nina").await,
        Err(AppError::Coded {
            code: "WORKSPACE_REQUIRED",
            ..
        })
    ));

    // Bad input is refused before anything is saved.
    assert!(matches!(
        start_workspace_checkout(&db, "nina", "Studio", BillingInterval::Year, 0).await,
        Err(AppError::BadRequest(_))
    ));
    let started = start_workspace_checkout(&db, "nina", "  Studio  ", BillingInterval::Year, 4)
        .await
        .unwrap();
    assert_eq!(started.name, "Studio");
    let count = |db: PgPool| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM workspaces")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(
        count(db.clone()).await,
        0,
        "nothing is created before payment"
    );
    assert_eq!(
        checkout_for_user(&db, "nina", &started.checkout_id)
            .await
            .unwrap(),
        (started.workspace_id.clone(), false)
    );
    // Someone else can't read it.
    user(&db, "otto").await;
    assert!(matches!(
        checkout_for_user(&db, "otto", &started.checkout_id).await,
        Err(AppError::NotFound(_))
    ));

    // A canceled subscription never creates the workspace.
    handle_webhook_event(
        &db,
        &first_payment(
            "evt_cancel_first",
            "subscription.canceled",
            &started.workspace_id,
            "sub_new",
        ),
    )
    .await
    .unwrap();
    assert_eq!(count(db.clone()).await, 0);

    // Paddle confirms the payment: the workspace is created on Pro with the
    // seats bought, owned by the buyer, and becomes their active workspace.
    let outcome = handle_webhook_event(
        &db,
        &first_payment(
            "evt_paid",
            "subscription.activated",
            &started.workspace_id,
            "sub_new",
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.workspace_id.as_deref(),
        Some(started.workspace_id.as_str())
    );
    let workspace = load_workspace(&db, &started.workspace_id).await.unwrap();
    assert!(workspace.is_pro());
    assert_eq!(workspace.name, "Studio");
    assert_eq!(workspace.owner_id, "nina");
    assert_eq!(workspace.seat_limit, 4);
    assert_eq!(workspace.billing_interval, Some(BillingInterval::Year));
    assert!(!workspace.is_personal);
    let role = super::require_member(&db, &started.workspace_id, "nina", WorkspaceRole::Owner)
        .await
        .unwrap();
    assert_eq!(role, WorkspaceRole::Owner);
    assert_eq!(
        resolve_active_workspace(&db, "nina").await.unwrap().id,
        started.workspace_id
    );
    assert_eq!(
        checkout_for_user(&db, "nina", &started.checkout_id)
            .await
            .unwrap(),
        (started.workspace_id.clone(), true)
    );

    // Later events for the same subscription don't create it twice.
    handle_webhook_event(
        &db,
        &first_payment(
            "evt_updated",
            "subscription.updated",
            &started.workspace_id,
            "sub_new",
        ),
    )
    .await
    .unwrap();
    assert_eq!(count(db.clone()).await, 1);
    let owners: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM workspace_members WHERE workspace_id=$1 AND role='OWNER'",
    )
    .bind(&started.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(owners, 1);
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn a_signup_without_the_invite_link_still_takes_its_seat() {
    let db = test_db().await;
    let billing = RecordingSeatBilling::default();
    user(&db, "owner").await;
    pro_workspace(&db, "acme", "owner", 1, "MONTH").await;
    user(&db, "newbie").await;
    user(&db, "stranger").await;
    let invite = invite_member(
        &db,
        &billing,
        "owner",
        "acme",
        "newbie@test.invalid",
        "MEMBER",
    )
    .await
    .unwrap();

    // Signed up from the home page: no workspace, but the invitation shows.
    assert!(handle_post_registration(&db, "newbie", None)
        .await
        .unwrap()
        .is_none());
    let pending = pending_invitations_for(&db, "newbie").await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].workspace_name, "acme");
    assert!(pending_invitations_for(&db, "stranger")
        .await
        .unwrap()
        .is_empty());
    let id = pending[0].id.clone();

    // Someone else can't take it, and an unverified email can't either.
    let mut tx = db.begin().await.unwrap();
    assert!(matches!(
        accept_pending_invitation(&mut tx, "stranger", &id).await,
        Err(AppError::NotFound(_))
    ));
    tx.rollback().await.unwrap();
    let mut tx = db.begin().await.unwrap();
    assert!(matches!(
        accept_pending_invitation(&mut tx, "newbie", &id).await,
        Err(AppError::Forbidden(_))
    ));
    tx.rollback().await.unwrap();

    // Resending gives a new link and the old one stops working.
    let reissued = reissue_pending_invitation(&db, "newbie", &id)
        .await
        .unwrap();
    assert_eq!(reissued.email, "newbie@test.invalid");
    assert!(preview_invitation(&db, &invite.token).await.is_err());
    assert!(preview_invitation(&db, &reissued.token).await.is_ok());

    // Once the email is verified, they join on the seat already paid for.
    sqlx::query("UPDATE users SET email_verified=now() WHERE id='newbie'")
        .execute(&db)
        .await
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    let workspace = accept_pending_invitation(&mut tx, "newbie", &id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(workspace.id, "acme");
    assert_eq!(
        resolve_active_workspace(&db, "newbie").await.unwrap().id,
        "acme"
    );
    assert!(pending_invitations_for(&db, "newbie")
        .await
        .unwrap()
        .is_empty());
    // The seat was billed when the invite was sent; joining adds none.
    assert_eq!(
        billing.quantities.lock().unwrap().clone(),
        vec![("sub_acme".to_string(), 2)]
    );
}

/// Sends `body` to `path` with `method` as `user_id` through the workspace routes.
async fn send_json(
    state: &AppState,
    user_id: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (u16, Value) {
    use tower::ServiceExt;
    let app = crate::routes::workspaces::router()
        .layer(tower_cookies::CookieManagerLayer::new())
        .with_state(state.clone());
    let token = crate::auth::jwt::issue_token(user_id, &state.config.jwt_secret, 1).unwrap();
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", format!("sketchflow_session={token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn mention_emails_are_off_until_an_admin_turns_them_on_with_someone_to_mention() {
    let db = test_db().await;
    for id in ["own", "mem"] {
        user(&db, id).await;
    }
    pro_workspace(&db, "team", "own", 2, "MONTH").await;
    boards(&db, "team", "own", 1).await;
    let mailer = RecordingMailer::default();
    let state = state(&db, &RecordingSeatBilling::default(), &mailer);
    let settings = "/api/workspaces/team/settings";
    let mention = |recipients: &[&str]| crate::routes::editor::MentionEmails {
        board_id: "team-board-1".into(),
        board_name: "Board 1".into(),
        comment_id: "c1".into(),
        comment: "@mem can you check this?".into(),
        actor_id: "own".into(),
        actor_name: Some("Own".into()),
        recipient_ids: recipients.iter().map(|id| id.to_string()).collect(),
    };

    // Off by default: a mention sends no email.
    let (_, detail) = get_json(&state, "own", "/api/workspaces/team").await;
    assert_eq!(detail["workspace"]["mentionEmails"], false);
    crate::routes::editor::queue_mention_emails(&state, mention(&["mem"]))
        .await
        .unwrap();
    assert!(mailer.sent.lock().unwrap().is_empty());

    // Alone in the workspace, the owner can't turn it on.
    let (status, body) = send_json(
        &state,
        "own",
        "PATCH",
        settings,
        json!({ "mentionEmails": true }),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        body["error"],
        "Invite someone to this workspace before turning on mention emails."
    );

    // With a member, only an owner or admin can.
    add_member(&db, "team", "mem", "MEMBER").await;
    let (status, _) = send_json(
        &state,
        "mem",
        "PATCH",
        settings,
        json!({ "mentionEmails": true }),
    )
    .await;
    assert_eq!(status, 403);
    let (status, body) = send_json(
        &state,
        "own",
        "PATCH",
        settings,
        json!({ "mentionEmails": true }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["mentionEmails"], true);

    // Now the person mentioned gets an email; the author mentioning
    // themselves doesn't.
    crate::routes::editor::queue_mention_emails(&state, mention(&["mem", "own"]))
        .await
        .unwrap();
    {
        let sent = mailer.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "mem@test.invalid");
        assert_eq!(sent[0].subject, "Own mentioned you on Board 1");
        assert!(sent[0].text.contains("/board/team-board-1?comment=c1"));
        assert!(sent[0].text.contains("@mem can you check this?"));
    }

    // Turning it off always works, and stops the emails.
    let (status, body) = send_json(
        &state,
        "own",
        "PATCH",
        settings,
        json!({ "mentionEmails": false }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["mentionEmails"], false);
    crate::routes::editor::queue_mention_emails(&state, mention(&["mem"]))
        .await
        .unwrap();
    assert_eq!(mailer.sent.lock().unwrap().len(), 1);

    // Unknown or empty changes are refused.
    let (status, _) = send_json(&state, "own", "PATCH", settings, json!({ "other": true })).await;
    assert_eq!(status, 400);
    let (status, _) = send_json(&state, "own", "PATCH", settings, json!({})).await;
    assert_eq!(status, 400);
}
