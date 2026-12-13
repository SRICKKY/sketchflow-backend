//! Plan state changes for a workspace: counting seats, dropping to Free,
//! coming back to Pro, and choosing which boards stay editable on Free.
//!
//! Every function here runs inside the caller's transaction, after the
//! workspace row was locked with `lock_workspace`.

use chrono::{DateTime, Utc};
use sqlx::{Postgres, Transaction};

use super::{BillingInterval, BillingStatus, FREE_MAX_BOARDS, FREE_SEAT_LIMIT};
use crate::error::{AppError, AppResult};

type Tx<'a> = Transaction<'a, Postgres>;

/// Billable seats: OWNER, ADMIN and MEMBER with an active seat, plus pending
/// billable invitations that haven't expired. This is the Paddle quantity.
pub async fn billable_seat_count(tx: &mut Tx<'_>, workspace_id: &str) -> AppResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT
            (SELECT count(*) FROM workspace_members
             WHERE workspace_id=$1 AND is_billable AND seat_status='ACTIVE')
          + (SELECT count(*) FROM workspace_invitations
             WHERE workspace_id=$1 AND status='PENDING' AND role::text<>'GUEST' AND expires_at>now())",
    )
    .bind(workspace_id)
    .fetch_one(&mut **tx)
    .await?)
}

/// Non-deleted boards in the workspace.
pub async fn board_count(tx: &mut Tx<'_>, workspace_id: &str) -> AppResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM boards WHERE workspace_id=$1 AND deleted_at IS NULL",
    )
    .bind(workspace_id)
    .fetch_one(&mut **tx)
    .await?)
}

/// Keeps the `FREE_MAX_BOARDS` most recently edited boards editable and
/// makes the rest read-only. Returns how many boards were locked.
pub async fn lock_boards_beyond_free_limit(tx: &mut Tx<'_>, workspace_id: &str) -> AppResult<i64> {
    let locked: i64 = sqlx::query_scalar(
        "WITH ranked AS (
            SELECT id, row_number() OVER (ORDER BY updated_at DESC, id DESC) AS position
            FROM boards WHERE workspace_id=$1 AND deleted_at IS NULL
         ), updated AS (
            UPDATE boards b SET is_locked = (r.position > $2)
            FROM ranked r WHERE r.id=b.id
            RETURNING b.is_locked
         )
         SELECT count(*) FILTER (WHERE is_locked) FROM updated",
    )
    .bind(workspace_id)
    .bind(FREE_MAX_BOARDS)
    .fetch_one(&mut **tx)
    .await?;
    Ok(locked)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Downgrade {
    pub locked_boards: i64,
    pub suspended_members: i64,
    pub suspended_invitations: i64,
}

/// Stage 2: the subscription ended. The workspace becomes FREE without
/// deleting anything: boards past the free three turn read-only, and every
/// billable member except the owner (and every pending billable invitation)
/// is suspended, so the team comes back as it was on re-subscribing.
pub async fn downgrade_to_free(tx: &mut Tx<'_>, workspace_id: &str) -> AppResult<Downgrade> {
    let locked_boards = lock_boards_beyond_free_limit(tx, workspace_id).await?;
    sqlx::query(
        "UPDATE workspaces SET plan_tier='FREE', billing_status='CANCELED', seat_limit=$2,
            cancel_at_period_end=false, paddle_update_payment_url=NULL,
            requires_board_selection=$3, updated_at=now()
         WHERE id=$1",
    )
    .bind(workspace_id)
    .bind(FREE_SEAT_LIMIT)
    .bind(locked_boards > 0)
    .execute(&mut **tx)
    .await?;
    let suspended_members = sqlx::query(
        "UPDATE workspace_members m SET seat_status='SUSPENDED_BY_PLAN'
         FROM workspaces w
         WHERE w.id=m.workspace_id AND m.workspace_id=$1 AND m.is_billable
           AND m.user_id<>w.owner_id AND m.seat_status='ACTIVE'",
    )
    .bind(workspace_id)
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;
    let suspended_invitations = sqlx::query(
        "UPDATE workspace_invitations SET status='SUSPENDED_BY_PLAN'
         WHERE workspace_id=$1 AND status='PENDING' AND role::text<>'GUEST'",
    )
    .bind(workspace_id)
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;
    Ok(Downgrade {
        locked_boards,
        suspended_members,
        suspended_invitations,
    })
}

/// What Paddle says the subscription is.
#[derive(Debug, Clone)]
pub struct ActiveSubscription {
    pub subscription_id: String,
    pub customer_id: Option<String>,
    pub status: BillingStatus,
    pub interval: Option<BillingInterval>,
    pub seats: i64,
    pub current_period_end: Option<DateTime<Utc>>,
    pub cancel_at_period_end: bool,
    pub update_payment_url: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reactivation {
    pub restored_members: i64,
    pub restored_invitations: i64,
}

/// Turns the workspace PRO with `subscription`'s state: every board becomes
/// editable again and suspended members, then suspended invitations, are
/// restored in the order they joined, up to the seats paid for.
pub async fn activate_pro(
    tx: &mut Tx<'_>,
    workspace_id: &str,
    subscription: &ActiveSubscription,
) -> AppResult<Reactivation> {
    let seats = subscription.seats.max(1);
    sqlx::query(
        "UPDATE workspaces SET plan_tier='PRO', billing_status=$2, billing_interval=$3,
            seat_limit=$4, cancel_at_period_end=$5, requires_board_selection=false,
            paddle_subscription_id=$6, paddle_customer_id=COALESCE($7,paddle_customer_id),
            paddle_update_payment_url=$8, current_period_end=$9, updated_at=now()
         WHERE id=$1",
    )
    .bind(workspace_id)
    .bind(subscription.status)
    .bind(subscription.interval)
    .bind(i32::try_from(seats).unwrap_or(i32::MAX))
    .bind(subscription.cancel_at_period_end)
    .bind(&subscription.subscription_id)
    .bind(&subscription.customer_id)
    .bind(&subscription.update_payment_url)
    .bind(subscription.current_period_end)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE boards SET is_locked=false WHERE workspace_id=$1 AND is_locked")
        .bind(workspace_id)
        .execute(&mut **tx)
        .await?;

    let used = billable_seat_count(tx, workspace_id).await?;
    let room = (seats - used).max(0);
    let restored_members = sqlx::query(
        "UPDATE workspace_members SET seat_status='ACTIVE' WHERE id IN (
            SELECT id FROM workspace_members
            WHERE workspace_id=$1 AND seat_status='SUSPENDED_BY_PLAN'
            ORDER BY created_at, id LIMIT $2)",
    )
    .bind(workspace_id)
    .bind(room)
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;
    let restored_invitations = sqlx::query(
        "UPDATE workspace_invitations SET status='PENDING' WHERE id IN (
            SELECT id FROM workspace_invitations
            WHERE workspace_id=$1 AND status='SUSPENDED_BY_PLAN' AND expires_at>now()
            ORDER BY created_at, id LIMIT $2)",
    )
    .bind(workspace_id)
    .bind(room - restored_members)
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;
    Ok(Reactivation {
        restored_members,
        restored_invitations,
    })
}

/// Stage 1: a renewal payment failed. Pro stays on while Paddle retries;
/// only the status and the "update payment method" link change.
pub async fn mark_past_due(
    tx: &mut Tx<'_>,
    workspace_id: &str,
    update_payment_url: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE workspaces SET billing_status='PAST_DUE',
            paddle_update_payment_url=COALESCE($2,paddle_update_payment_url), updated_at=now()
         WHERE id=$1 AND plan_tier='PRO'",
    )
    .bind(workspace_id)
    .bind(update_payment_url)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The owner or an admin picks up to three boards to keep editable on Free;
/// every other board in the workspace becomes read-only.
pub async fn select_active_boards(
    tx: &mut Tx<'_>,
    workspace_id: &str,
    board_ids: &[String],
) -> AppResult<()> {
    let mut unique = board_ids.to_vec();
    unique.sort();
    unique.dedup();
    if unique.is_empty() || unique.len() as i64 > FREE_MAX_BOARDS {
        return Err(AppError::BadRequest(format!(
            "Choose between 1 and {FREE_MAX_BOARDS} boards to keep editable."
        )));
    }
    let found: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM boards WHERE workspace_id=$1 AND deleted_at IS NULL AND id=ANY($2)",
    )
    .bind(workspace_id)
    .bind(&unique)
    .fetch_one(&mut **tx)
    .await?;
    if found != unique.len() as i64 {
        return Err(AppError::BadRequest(
            "Choose boards from this workspace.".into(),
        ));
    }
    sqlx::query(
        "UPDATE boards SET is_locked = NOT (id = ANY($2)) WHERE workspace_id=$1 AND deleted_at IS NULL",
    )
    .bind(workspace_id)
    .bind(&unique)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE workspaces SET requires_board_selection=false, updated_at=now() WHERE id=$1",
    )
    .bind(workspace_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Whether a board coming back from the trash into a Free workspace must
/// stay read-only because three boards are already editable.
pub async fn restored_board_must_lock(tx: &mut Tx<'_>, workspace_id: &str) -> AppResult<bool> {
    let (is_pro, editable): (bool, i64) = sqlx::query_as(
        "SELECT (w.plan_tier='PRO' AND w.billing_status<>'CANCELED'),
                (SELECT count(*) FROM boards b
                 WHERE b.workspace_id=w.id AND b.deleted_at IS NULL AND NOT b.is_locked)
         FROM workspaces w WHERE w.id=$1",
    )
    .bind(workspace_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(!is_pro && editable >= FREE_MAX_BOARDS)
}
