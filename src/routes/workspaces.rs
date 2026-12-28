//! Workspace API: switching, members and seats, invitations, the Free-plan
//! board selection, and the workspace's Pro subscription.

use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    http::StatusCode,
    routing::{delete, get, patch, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use tower_cookies::Cookies;

use crate::{
    auth::session,
    email,
    error::{AppError, AppResult},
    extract::AppJson,
    routes::invoices::InvoiceResponse,
    state::AppState,
    workspaces::{
        self,
        activity::{ActivityPage, MAX_PAGE},
        lifecycle, load_workspace, lock_workspace, onboarding, require_member,
        seats::{self, Invitation},
        BillingInterval, BillingStatus, PlanTier, SeatStatus, Workspace, WorkspaceRole,
        FREE_MAX_BOARDS, INVITE_TTL_DAYS,
    },
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/workspaces", get(list).post(create))
        .route(
            "/api/workspaces/checkout",
            post(start_new_workspace_checkout),
        )
        .route(
            "/api/workspaces/checkouts/{checkout_id}/confirm",
            post(confirm_new_workspace_checkout),
        )
        .route(
            "/api/workspaces/{id}",
            get(detail).patch(rename).delete(remove),
        )
        .route("/api/workspaces/{id}/settings", patch(update_settings))
        .route("/api/workspaces/{id}/activate", post(activate))
        .route("/api/workspaces/{id}/members", get(members))
        .route(
            "/api/workspaces/{id}/members/{member_id}",
            patch(change_member_role).delete(remove_member),
        )
        .route("/api/workspaces/{id}/leave", post(leave))
        .route("/api/workspaces/{id}/activity", get(activity))
        .route(
            "/api/workspaces/{id}/invitations",
            get(invitations).post(invite),
        )
        .route(
            "/api/workspaces/{id}/invitations/{invitation_id}",
            delete(revoke),
        )
        .route("/api/workspaces/{id}/billing/checkout", post(checkout))
        .route("/api/workspaces/{id}/billing/summary", get(billing_summary))
        .route(
            "/api/workspaces/{id}/billing/seat-preview",
            get(seat_preview),
        )
        .route(
            "/api/workspaces/{id}/billing/confirm",
            post(confirm_checkout),
        )
        .route("/api/workspaces/{id}/billing/cancel", post(cancel))
        .route("/api/workspaces/{id}/billing/invoices", get(invoices))
        .route(
            "/api/workspaces/{id}/billing/payment-method",
            get(payment_method),
        )
        .route(
            "/api/workspaces/{id}/billing/interval",
            get(interval_preview).post(change_interval),
        )
        .route(
            "/api/workspaces/{id}/billing/refund",
            get(refund_offer).post(cancel_with_refund),
        )
        .route("/api/billing/workspaces", get(owned_workspaces))
        .route("/api/workspaces/{id}/billing/resume", post(resume))
        .route("/api/invitations/{token}", get(preview_invitation))
        .route("/api/invitations/{token}/accept", post(accept_invitation))
        .route("/api/me/invitations", get(my_invitations))
        .route(
            "/api/me/invitations/{invitation_id}/accept",
            post(accept_my_invitation),
        )
        .route(
            "/api/me/invitations/{invitation_id}/resend",
            post(resend_my_invitation),
        )
}

/// One workspace as the switcher shows it.
#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceListItem {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub role: WorkspaceRole,
    pub seat_status: SeatStatus,
    pub is_personal: bool,
    pub plan_tier: PlanTier,
    pub billing_status: BillingStatus,
    pub requires_board_selection: bool,
    #[sqlx(skip)]
    pub is_pro: bool,
}

pub async fn workspace_items(state: &AppState, user_id: &str) -> AppResult<Vec<WorkspaceListItem>> {
    let mut items = sqlx::query_as::<_, WorkspaceListItem>(
        "SELECT w.id,w.name,w.slug,m.role,m.seat_status,w.is_personal,w.plan_tier,
                w.billing_status,w.requires_board_selection
         FROM workspace_members m JOIN workspaces w ON w.id=m.workspace_id
         WHERE m.user_id=$1
         ORDER BY w.is_personal DESC, m.created_at, w.id",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;
    for item in &mut items {
        item.is_pro = workspaces::plan_is_pro(item.plan_tier, item.billing_status);
    }
    Ok(items)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListResponse {
    items: Vec<WorkspaceListItem>,
    /// `None` when the user isn't in any workspace yet.
    active_workspace_id: Option<String>,
}

async fn list(State(state): State<AppState>, cookies: Cookies) -> AppResult<Json<ListResponse>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let active = match onboarding::resolve_active_workspace(&state.db, &user.id).await {
        Ok(workspace) => Some(workspace.id),
        Err(AppError::Coded {
            code: "WORKSPACE_REQUIRED",
            ..
        }) => None,
        Err(error) => return Err(error),
    };
    Ok(Json(ListResponse {
        items: workspace_items(&state, &user.id).await?,
        active_workspace_id: active,
    }))
}

#[derive(Deserialize)]
struct ActivityQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn activity(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(id): Path<String>,
    query: Result<Query<ActivityQuery>, QueryRejection>,
) -> AppResult<Json<ActivityPage>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let Query(query) =
        query.map_err(|_| AppError::BadRequest("Invalid query parameters.".into()))?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(AppError::BadRequest(format!(
            "limit must be between 1 and {MAX_PAGE}."
        )));
    }
    require_member(&state.db, &id, &user.id, WorkspaceRole::Guest).await?;
    Ok(Json(
        workspaces::activity::list(&state.db, &id, limit, query.cursor.as_deref()).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameInput {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SettingsInput {
    /// Email people when they're @mentioned in a comment.
    mention_emails: Option<bool>,
}

/// Members a workspace needs before mention emails can be turned on: with
/// fewer, there is no one else to mention.
const MENTION_EMAILS_MIN_MEMBERS: i64 = 2;

/// Workspace settings an owner or admin changes.
async fn update_settings(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<SettingsInput>,
) -> AppResult<Json<Workspace>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let Some(mention_emails) = input.mention_emails else {
        return Err(AppError::BadRequest("No settings changes supplied.".into()));
    };
    let mut tx = state.db.begin().await?;
    lock_workspace(&mut tx, &workspace_id).await?;
    require_member(&mut *tx, &workspace_id, &user.id, WorkspaceRole::Admin).await?;
    if mention_emails {
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM workspace_members WHERE workspace_id=$1")
                .bind(&workspace_id)
                .fetch_one(&mut *tx)
                .await?;
        if members < MENTION_EMAILS_MIN_MEMBERS {
            return Err(AppError::Conflict(
                "Invite someone to this workspace before turning on mention emails.".into(),
            ));
        }
    }
    sqlx::query("UPDATE workspaces SET mention_emails=$2, updated_at=now() WHERE id=$1")
        .bind(&workspace_id)
        .bind(mention_emails)
        .execute(&mut *tx)
        .await?;
    let workspace = load_workspace(&mut *tx, &workspace_id).await?;
    tx.commit().await?;
    Ok(Json(workspace))
}

/// Free workspaces can no longer be created: every workspace is paid from
/// the start (`POST /api/workspaces/checkout`).
async fn create(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(_input): AppJson<NameInput>,
) -> AppResult<(StatusCode, Json<Workspace>)> {
    session::require_current_user(&cookies, &state).await?;
    Err(AppError::Coded {
        status: 410,
        code: "WORKSPACE_PAYMENT_REQUIRED",
        message: "New workspaces start on Pro. Choose a plan and seats to create one.".into(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewWorkspaceInput {
    name: String,
    interval: BillingInterval,
    seats: i64,
    /// The buyer's country as the browser sees it ("IN"), so checkout opens
    /// in the local currency where that unlocks a payment method (UPI).
    #[serde(default)]
    country: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NewWorkspaceCheckout {
    checkout_id: String,
    #[serde(flatten)]
    order: workspaces::billing::PaddleCheckout,
}

/// "Create workspace": saves the name, plan and seats and opens a Paddle
/// checkout for them. The workspace is created only once the payment is
/// confirmed, by `confirm_new_workspace_checkout` or Paddle's webhook.
async fn start_new_workspace_checkout(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(input): AppJson<NewWorkspaceInput>,
) -> AppResult<(StatusCode, Json<NewWorkspaceCheckout>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    let started = onboarding::start_workspace_checkout(
        &state.db,
        &user.id,
        &input.name,
        input.interval,
        input.seats,
    )
    .await?;
    let order = state
        .seat_billing
        .create_checkout(
            &started.workspace_id,
            input.interval,
            input.seats,
            &user.email,
            input.country.as_deref(),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(NewWorkspaceCheckout {
            checkout_id: started.checkout_id,
            order,
        }),
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NewWorkspaceStatus {
    /// The workspace, once the payment is confirmed and it exists.
    workspace_id: Option<String>,
}

/// Called right after Paddle's checkout completes for a new workspace. Asks
/// Paddle whether the payment went through and, once it has, creates the
/// workspace on Pro. Safe to call repeatedly; until the payment is
/// confirmed `workspaceId` is `null`.
async fn confirm_new_workspace_checkout(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(checkout_id): Path<String>,
    AppJson(input): AppJson<ConfirmInput>,
) -> AppResult<Json<NewWorkspaceStatus>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let (workspace_id, completed) =
        onboarding::checkout_for_user(&state.db, &user.id, &checkout_id).await?;
    if completed {
        return Ok(Json(NewWorkspaceStatus {
            workspace_id: Some(workspace_id),
        }));
    }
    let Some(paid) = state
        .seat_billing
        .checkout_subscription(input.transaction_id.trim())
        .await?
    else {
        return Ok(Json(NewWorkspaceStatus { workspace_id: None }));
    };
    let outcome =
        workspaces::billing::apply_checkout_subscription(&state.db, &workspace_id, paid.clone())
            .await?;
    workspaces::notifier::send_in_background(
        state.db.clone(),
        state.mailer.clone(),
        state.config.frontend_base_url.clone(),
        outcome.emails,
    );
    if let Some(owner) =
        workspaces::billing::record_workspace_invoice(&state.db, &paid.transaction).await?
    {
        crate::routes::billing::forget_invoices(&state, &owner).await;
    }
    let (_, completed) = onboarding::checkout_for_user(&state.db, &user.id, &checkout_id).await?;
    Ok(Json(NewWorkspaceStatus {
        workspace_id: completed.then_some(workspace_id),
    }))
}

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct MemberItem {
    pub id: String,
    pub user_id: String,
    pub name: Option<String>,
    pub email: String,
    pub image: Option<String>,
    pub role: WorkspaceRole,
    pub is_billable: bool,
    pub seat_status: SeatStatus,
    pub joined_at: DateTime<Utc>,
}

async fn member_items(state: &AppState, workspace_id: &str) -> AppResult<Vec<MemberItem>> {
    Ok(sqlx::query_as::<_, MemberItem>(
        "SELECT m.id,m.user_id,u.name,u.email,u.image,m.role,m.is_billable,m.seat_status,
                m.created_at AS joined_at
         FROM workspace_members m JOIN users u ON u.id=m.user_id
         WHERE m.workspace_id=$1 ORDER BY m.created_at,m.id",
    )
    .bind(workspace_id)
    .fetch_all(&state.db)
    .await?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Seats {
    /// Billable seats in use, including pending billable invitations.
    used: i64,
    /// Seats paid for (1 on Free).
    limit: i32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceDetail {
    workspace: Workspace,
    is_pro: bool,
    role: WorkspaceRole,
    seats: Seats,
    board_count: i64,
    max_boards: Option<i64>,
    members: Vec<MemberItem>,
}

async fn detail(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<WorkspaceDetail>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let role = require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Guest).await?;
    let mut workspace = load_workspace(&state.db, &workspace_id).await?;
    if role < WorkspaceRole::Admin {
        // Only admins see how to fix billing.
        workspace.paddle_update_payment_url = None;
    }
    let mut tx = state.db.begin().await?;
    let used = lifecycle::billable_seat_count(&mut tx, &workspace_id).await?;
    let board_count = lifecycle::board_count(&mut tx, &workspace_id).await?;
    tx.commit().await?;
    let is_pro = workspace.is_pro();
    Ok(Json(WorkspaceDetail {
        seats: Seats {
            used,
            limit: workspace.seat_limit,
        },
        board_count,
        max_boards: (!is_pro).then_some(FREE_MAX_BOARDS),
        is_pro,
        role,
        members: member_items(&state, &workspace_id).await?,
        workspace,
    }))
}

async fn rename(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<NameInput>,
) -> AppResult<Json<Workspace>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let name = onboarding::workspace_name(&input.name)?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Admin).await?;
    sqlx::query("UPDATE workspaces SET name=$2,updated_at=now() WHERE id=$1")
        .bind(&workspace_id)
        .bind(name)
        .execute(&state.db)
        .await?;
    let workspace = load_workspace(&state.db, &workspace_id).await?;
    // The payer's cached invoice list names the workspace.
    crate::routes::billing::forget_invoices(&state, &workspace.owner_id).await;
    Ok(Json(workspace))
}

async fn remove(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let mut tx = state.db.begin().await?;
    let workspace = lock_workspace(&mut tx, &workspace_id).await?;
    require_member(&mut *tx, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    if workspace.is_personal {
        return Err(AppError::Conflict(
            "Your personal workspace can't be deleted. Delete its boards instead.".into(),
        ));
    }
    if workspace.is_pro() && !workspace.cancel_at_period_end {
        return Err(AppError::Conflict(
            "Cancel the Pro plan before deleting this workspace.".into(),
        ));
    }
    let affected: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM workspace_members WHERE workspace_id=$1")
            .bind(&workspace_id)
            .fetch_all(&mut *tx)
            .await?;
    // The payer keeps the invoices, under the workspace's last name.
    sqlx::query("UPDATE invoices SET workspace_name=$2 WHERE workspace_id=$1")
        .bind(&workspace_id)
        .bind(&workspace.name)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM workspaces WHERE id=$1")
        .bind(&workspace_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::routes::billing::forget_invoices(&state, &workspace.owner_id).await;
    for user_id in affected {
        crate::routes::dashboard::invalidate_dashboard_counts_cache(&state.cache, &user_id).await;
    }
    Ok(Json(json!({ "success": true })))
}

async fn activate(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    onboarding::switch_workspace(&state.db, &user.id, &workspace_id).await?;
    Ok(Json(json!({ "activeWorkspaceId": workspace_id })))
}

#[derive(Serialize)]
struct Items<T> {
    items: Vec<T>,
}

async fn members(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Items<MemberItem>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Guest).await?;
    Ok(Json(Items {
        items: member_items(&state, &workspace_id).await?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleInput {
    role: String,
}

async fn change_member_role(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((workspace_id, member_id)): Path<(String, String)>,
    AppJson(input): AppJson<RoleInput>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let (user_id, role) = seats::change_role(
        &state.db,
        state.seat_billing.as_ref(),
        &user.id,
        &workspace_id,
        &member_id,
        &input.role,
    )
    .await?;
    crate::routes::dashboard::invalidate_dashboard_counts_cache(&state.cache, &user_id).await;
    Ok(Json(json!({ "id": member_id, "role": role })))
}

/// Ends live editing sessions a member no longer has access to.
async fn revoke_board_sessions(
    state: &AppState,
    workspace_id: &str,
    user_id: &str,
) -> AppResult<()> {
    let boards: Vec<String> = sqlx::query_scalar(
        "SELECT b.id FROM boards b
         WHERE b.workspace_id=$1 AND b.owner_id<>$2
           AND NOT EXISTS (SELECT 1 FROM board_members bm WHERE bm.board_id=b.id AND bm.user_id=$2)",
    )
    .bind(workspace_id)
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;
    for board_id in boards {
        state
            .collaboration
            .revoke_board_access(&board_id, user_id)
            .await;
    }
    crate::routes::dashboard::invalidate_dashboard_counts_cache(&state.cache, user_id).await;
    Ok(())
}

async fn remove_member(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((workspace_id, member_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let removed = seats::remove_member(
        &state.db,
        state.seat_billing.as_ref(),
        &user.id,
        &workspace_id,
        &member_id,
    )
    .await?;
    revoke_board_sessions(&state, &workspace_id, &removed).await?;
    Ok(Json(json!({ "success": true })))
}

async fn leave(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let member_id: String =
        sqlx::query_scalar("SELECT id FROM workspace_members WHERE workspace_id=$1 AND user_id=$2")
            .bind(&workspace_id)
            .bind(&user.id)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| AppError::NotFound("Workspace not found.".into()))?;
    seats::remove_member(
        &state.db,
        state.seat_billing.as_ref(),
        &user.id,
        &workspace_id,
        &member_id,
    )
    .await
    .map_err(|error| match error {
        AppError::Forbidden(_) => {
            AppError::Forbidden("The owner must delete the workspace instead of leaving.".into())
        }
        other => other,
    })?;
    revoke_board_sessions(&state, &workspace_id, &user.id).await?;
    Ok(Json(json!({ "success": true })))
}

async fn invitations(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Items<Invitation>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok(Json(Items {
        items: seats::list_invitations(&state.db, &user.id, &workspace_id).await?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteInput {
    email: String,
    role: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InviteResponse {
    invitation: Invitation,
    /// The link to share; also emailed to the invitee.
    invite_url: String,
    seats_used: i64,
}

fn invite_url(state: &AppState, token: &str) -> String {
    format!(
        "{}/invite/{token}",
        state.config.frontend_base_url.trim_end_matches('/')
    )
}

async fn invite(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<InviteInput>,
) -> AppResult<(StatusCode, Json<InviteResponse>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    let created = seats::invite_member(
        &state.db,
        state.seat_billing.as_ref(),
        &user.id,
        &workspace_id,
        &input.email,
        &input.role,
    )
    .await?;
    let url = invite_url(&state, &created.token);
    let workspace_name = onboarding::display_name(&state.db, &created.workspace.id).await?;
    let message = email::workspace_invitation(
        &created.invitation.email,
        user.name.as_deref(),
        &workspace_name,
        created.invitation.role.as_str(),
        &url,
        INVITE_TTL_DAYS,
    );
    let mailer = state.mailer.clone();
    tokio::spawn(async move {
        if let Err(error) = mailer.send(message).await {
            tracing::error!(
                subsystem = "workspaces",
                event = "invitation_email_failed",
                error = ?error,
                "Invitation email could not be sent"
            );
        }
    });
    Ok((
        StatusCode::CREATED,
        Json(InviteResponse {
            invitation: created.invitation,
            invite_url: url,
            seats_used: created.seats,
        }),
    ))
}

async fn revoke(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((workspace_id, invitation_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let seats = seats::revoke_invitation(
        &state.db,
        state.seat_billing.as_ref(),
        &user.id,
        &workspace_id,
        &invitation_id,
    )
    .await?;
    Ok(Json(json!({ "success": true, "seatsUsed": seats })))
}

async fn preview_invitation(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> AppResult<Json<onboarding::InvitationPreview>> {
    Ok(Json(
        onboarding::preview_invitation(&state.db, &token).await?,
    ))
}

async fn accept_invitation(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(token): Path<String>,
) -> AppResult<Json<Workspace>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let mut tx = state.db.begin().await?;
    let workspace = onboarding::accept_invitation(&mut tx, &user.id, &token).await?;
    tx.commit().await?;
    crate::routes::dashboard::invalidate_dashboard_counts_cache(&state.cache, &user.id).await;
    Ok(Json(workspace))
}

/// The open invitations sent to the signed-in user's email, so someone who
/// signed up without the invite link can still take their seat.
async fn my_invitations(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<Vec<onboarding::PendingInvitation>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok(Json(
        onboarding::pending_invitations_for(&state.db, &user.id).await?,
    ))
}

async fn accept_my_invitation(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(invitation_id): Path<String>,
) -> AppResult<Json<Workspace>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let mut tx = state.db.begin().await?;
    let workspace =
        onboarding::accept_pending_invitation(&mut tx, &user.id, &invitation_id).await?;
    tx.commit().await?;
    crate::routes::dashboard::invalidate_dashboard_counts_cache(&state.cache, &user.id).await;
    Ok(Json(workspace))
}

/// Emails one of the user's own invitations to them again with a new link:
/// how someone whose email isn't verified joins without the original email.
async fn resend_my_invitation(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(invitation_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let reissued =
        onboarding::reissue_pending_invitation(&state.db, &user.id, &invitation_id).await?;
    let url = invite_url(&state, &reissued.token);
    let workspace_name = onboarding::display_name(&state.db, &reissued.workspace_id).await?;
    let message = email::workspace_invitation(
        &reissued.email,
        reissued.inviter_name.as_deref(),
        &workspace_name,
        reissued.role.as_str(),
        &url,
        INVITE_TTL_DAYS,
    );
    let mailer = state.mailer.clone();
    tokio::spawn(async move {
        if let Err(error) = mailer.send(message).await {
            tracing::error!(
                subsystem = "workspaces",
                event = "invitation_email_failed",
                error = ?error,
                "Invitation email could not be sent again"
            );
        }
    });
    Ok(Json(json!({ "sent": true })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutInput {
    interval: BillingInterval,
    /// See `NewWorkspaceInput::country`.
    #[serde(default)]
    country: Option<String>,
}

async fn checkout(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<CheckoutInput>,
) -> AppResult<Json<workspaces::billing::PaddleCheckout>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    let workspace = load_workspace(&state.db, &workspace_id).await?;
    if workspace.is_pro() {
        return Err(AppError::Conflict(
            "This workspace is already on Pro.".into(),
        ));
    }
    // Seats to buy: everyone who had one before (suspended members and
    // invitations come back on upgrade), and at least the owner.
    let seats: i64 = sqlx::query_scalar(
        "SELECT GREATEST(1,
            (SELECT count(*) FROM workspace_members WHERE workspace_id=$1 AND is_billable)
          + (SELECT count(*) FROM workspace_invitations
             WHERE workspace_id=$1 AND status IN ('PENDING','SUSPENDED_BY_PLAN')
               AND role::text<>'GUEST' AND expires_at>now()))",
    )
    .bind(&workspace_id)
    .fetch_one(&state.db)
    .await?;
    Ok(Json(
        state
            .seat_billing
            .create_checkout(
                &workspace_id,
                input.interval,
                seats,
                &user.email,
                input.country.as_deref(),
            )
            .await?,
    ))
}

/// The workspace's subscription, for an admin: Pro with a Paddle
/// subscription, or `None` on Free.
async fn admin_subscription(
    state: &AppState,
    cookies: &Cookies,
    workspace_id: &str,
) -> AppResult<Option<(Workspace, String, BillingInterval)>> {
    let user = session::require_current_user(cookies, state).await?;
    require_member(&state.db, workspace_id, &user.id, WorkspaceRole::Admin).await?;
    let workspace = load_workspace(&state.db, workspace_id).await?;
    if !workspace.is_pro() {
        return Ok(None);
    }
    match (
        workspace.paddle_subscription_id.clone(),
        workspace.billing_interval,
    ) {
        (Some(subscription), Some(interval)) => Ok(Some((workspace, subscription, interval))),
        _ => Ok(None),
    }
}

/// Price per seat and the next renewal, for the Members & Teams card.
/// Free workspaces have no charges: every amount is 0.
async fn billing_summary(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<workspaces::billing::SeatCosts>> {
    let Some((workspace, subscription, _)) =
        admin_subscription(&state, &cookies, &workspace_id).await?
    else {
        return Ok(Json(workspaces::billing::SeatCosts::default()));
    };
    let mut costs = state.seat_billing.billing_summary(&subscription).await?;
    if costs.seats == 0 {
        costs.seats = i64::from(workspace.seat_limit);
    }
    Ok(Json(costs))
}

/// Every invoice paid for this workspace, newest first. Admins see them too,
/// not only the owner who pays.
async fn invoices(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Vec<InvoiceResponse>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Admin).await?;
    let invoices = crate::billing::list_invoices_for_workspace(&state.db, &workspace_id).await?;
    Ok(Json(invoices.into_iter().map(Into::into).collect()))
}

/// How Pro is paid for; `null` without a subscription. Only the owner gets
/// the update link: it opens their own Paddle portal.
async fn payment_method(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Option<workspaces::billing::PaymentMethod>>> {
    let Some((workspace, subscription, _)) =
        admin_subscription(&state, &cookies, &workspace_id).await?
    else {
        return Ok(Json(None));
    };
    let user = session::require_current_user(&cookies, &state).await?;
    let mut method = state.seat_billing.payment_method(&subscription).await?;
    if workspace.owner_id != user.id {
        method.update_url = None;
    }
    Ok(Json(Some(method)))
}

/// What switching to the other billing period would cost: the charge now (or
/// the credit left over) and the price from then on. Nothing is changed.
async fn interval_preview(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<workspaces::billing::SeatCosts>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    let workspace = load_workspace(&state.db, &workspace_id).await?;
    let subscription = workspaces::billing::interval_change_subscription(&workspace)?;
    let other = match workspace.billing_interval {
        Some(BillingInterval::Year) => BillingInterval::Month,
        _ => BillingInterval::Year,
    };
    Ok(Json(
        state
            .seat_billing
            .preview_seats(&subscription, other, i64::from(workspace.seat_limit))
            .await?,
    ))
}

async fn change_interval(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<CheckoutInput>,
) -> AppResult<Json<Workspace>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    workspaces::billing::change_interval(
        &state.db,
        &*state.seat_billing,
        &workspace_id,
        input.interval,
    )
    .await?;
    Ok(Json(load_workspace(&state.db, &workspace_id).await?))
}

/// What cancelling now would refund: an annual plan's price within 15 days of
/// buying it, otherwise nothing. Nothing is changed.
async fn refund_offer(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<workspaces::billing::RefundOffer>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    let workspace = load_workspace(&state.db, &workspace_id).await?;
    Ok(Json(
        workspaces::billing::refund_offer(&*state.seat_billing, &workspace).await?,
    ))
}

/// Cancels an annual plan now and refunds it.
async fn cancel_with_refund(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<workspaces::billing::RefundOffer>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    let result =
        workspaces::billing::cancel_with_refund(&state.db, &*state.seat_billing, &workspace_id)
            .await;
    // Even a failure can have refunded a payment first.
    crate::routes::billing::forget_invoices(&state, &user.id).await;
    Ok(Json(result?))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnedWorkspace {
    #[serde(flatten)]
    workspace: Workspace,
    is_pro: bool,
}

#[derive(Serialize)]
struct OwnedWorkspaces {
    items: Vec<OwnedWorkspace>,
}

/// The workspaces the signed-in user owns, and so pays for, with their plans.
async fn owned_workspaces(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<OwnedWorkspaces>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let workspaces = sqlx::query_as::<_, Workspace>(&format!(
        "SELECT {} FROM workspaces w WHERE w.owner_id=$1
         ORDER BY w.is_personal DESC, w.created_at, w.id",
        workspaces::WORKSPACE_COLUMNS
    ))
    .bind(&user.id)
    .fetch_all(&state.db)
    .await?;
    let items = workspaces
        .into_iter()
        .map(|workspace| OwnedWorkspace {
            is_pro: workspace.is_pro(),
            workspace,
        })
        .collect();
    Ok(Json(OwnedWorkspaces { items }))
}

/// What inviting one more Member or Admin would cost: the prorated charge
/// now and the next renewal with the extra seat. Nothing is changed.
/// Guests are free, so the UI doesn't ask for them.
async fn seat_preview(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<workspaces::billing::SeatCosts>> {
    let Some((workspace, subscription, interval)) =
        admin_subscription(&state, &cookies, &workspace_id).await?
    else {
        return Ok(Json(workspaces::billing::SeatCosts::default()));
    };
    let mut tx = state.db.begin().await?;
    let seats_after = lifecycle::billable_seat_count(&mut tx, &workspace_id)
        .await?
        .max(1)
        + 1;
    tx.commit().await?;
    if seats_after <= i64::from(workspace.seat_limit) {
        // A seat is already paid for and unused: no charge.
        let mut costs = state.seat_billing.billing_summary(&subscription).await?;
        costs.charge_now_minor = 0;
        return Ok(Json(costs));
    }
    Ok(Json(
        state
            .seat_billing
            .preview_seats(&subscription, interval, seats_after)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ConfirmInput {
    transaction_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfirmResponse {
    is_pro: bool,
}

/// Called by the UI right after Paddle's checkout completes. Asks Paddle
/// whether the transaction is paid and, once it is, applies the new
/// subscription without waiting for the webhook. Safe to call repeatedly.
async fn confirm_checkout(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<ConfirmInput>,
) -> AppResult<Json<ConfirmResponse>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Owner).await?;
    let already_pro = load_workspace(&state.db, &workspace_id).await?.is_pro();
    let Some(paid) = state
        .seat_billing
        .checkout_subscription(input.transaction_id.trim())
        .await?
    else {
        return Ok(Json(ConfirmResponse {
            is_pro: already_pro,
        }));
    };
    if paid.workspace_id.as_deref() != Some(workspace_id.as_str()) {
        return Err(AppError::Forbidden(
            "This payment was made for a different workspace.".into(),
        ));
    }
    if let Some(owner) =
        workspaces::billing::record_workspace_invoice(&state.db, &paid.transaction).await?
    {
        crate::routes::billing::forget_invoices(&state, &owner).await;
    }
    if already_pro {
        return Ok(Json(ConfirmResponse { is_pro: true }));
    }
    let outcome =
        workspaces::billing::apply_checkout_subscription(&state.db, &workspace_id, paid).await?;
    workspaces::notifier::send_in_background(
        state.db.clone(),
        state.mailer.clone(),
        state.config.frontend_base_url.clone(),
        outcome.emails,
    );
    Ok(Json(ConfirmResponse {
        is_pro: load_workspace(&state.db, &workspace_id).await?.is_pro(),
    }))
}

async fn owner_subscription(
    state: &AppState,
    cookies: &Cookies,
    workspace_id: &str,
) -> AppResult<String> {
    let user = session::require_current_user(cookies, state).await?;
    require_member(&state.db, workspace_id, &user.id, WorkspaceRole::Owner).await?;
    let workspace = load_workspace(&state.db, workspace_id).await?;
    match (workspace.is_pro(), workspace.paddle_subscription_id) {
        (true, Some(id)) => Ok(id),
        _ => Err(AppError::BadRequest(
            "This workspace has no Pro subscription.".into(),
        )),
    }
}

async fn cancel(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Value>> {
    let subscription = owner_subscription(&state, &cookies, &workspace_id).await?;
    state
        .seat_billing
        .cancel_at_period_end(&subscription)
        .await?;
    sqlx::query("UPDATE workspaces SET cancel_at_period_end=true, updated_at=now() WHERE id=$1")
        .bind(&workspace_id)
        .execute(&state.db)
        .await?;
    Ok(Json(json!({ "cancelAtPeriodEnd": true })))
}

async fn resume(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Value>> {
    let subscription = owner_subscription(&state, &cookies, &workspace_id).await?;
    state.seat_billing.resume(&subscription).await?;
    sqlx::query("UPDATE workspaces SET cancel_at_period_end=false, updated_at=now() WHERE id=$1")
        .bind(&workspace_id)
        .execute(&state.db)
        .await?;
    Ok(Json(json!({ "cancelAtPeriodEnd": false })))
}
