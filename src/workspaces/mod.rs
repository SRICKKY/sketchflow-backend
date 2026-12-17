//! Workspaces own plans. A workspace is FREE or PRO; PRO is paid for by the
//! workspace owner through one Paddle subscription whose quantity is the
//! number of billable seats (OWNER, ADMIN and MEMBER with an active seat, plus
//! pending billable invitations). GUESTs are free and view-only.
//!
//! Every board belongs to a workspace, so "is this Pro?" is always asked of
//! a workspace: `workspace_is_pro`, or `board_is_pro` for a board's workspace.

pub mod activity;
pub mod billing;
pub mod context;
#[cfg(test)]
pub(crate) mod integration_tests;
pub mod lifecycle;
pub mod notifier;
pub mod onboarding;
pub mod seats;
#[cfg(test)]
pub mod testing;

use std::{future::Future, pin::Pin};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool, Postgres};

use crate::error::{AppError, AppResult};

/// Boards a FREE workspace can keep editable.
pub const FREE_MAX_BOARDS: i64 = 3;
/// Billable seats on a FREE workspace: the owner alone.
pub const FREE_SEAT_LIMIT: i32 = 1;
/// How long an invitation link stays valid.
pub const INVITE_TTL_DAYS: i64 = 7;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "plan_tier", rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlanTier {
    Free,
    Pro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(
    type_name = "workspace_billing_interval",
    rename_all = "SCREAMING_SNAKE_CASE"
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BillingInterval {
    Month,
    Year,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(
    type_name = "workspace_billing_status",
    rename_all = "SCREAMING_SNAKE_CASE"
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BillingStatus {
    Active,
    PastDue,
    Canceled,
    Trialing,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, sqlx::Type,
)]
#[sqlx(type_name = "workspace_role", rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WorkspaceRole {
    // Declared lowest to highest so `>=` reads as "at least".
    Guest,
    Member,
    Admin,
    Owner,
}

impl WorkspaceRole {
    /// Whether this role takes a paid seat.
    pub fn is_billable(self) -> bool {
        self != WorkspaceRole::Guest
    }

    pub fn as_str(self) -> &'static str {
        match self {
            WorkspaceRole::Guest => "GUEST",
            WorkspaceRole::Member => "MEMBER",
            WorkspaceRole::Admin => "ADMIN",
            WorkspaceRole::Owner => "OWNER",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "GUEST" => Some(WorkspaceRole::Guest),
            "MEMBER" => Some(WorkspaceRole::Member),
            "ADMIN" => Some(WorkspaceRole::Admin),
            "OWNER" => Some(WorkspaceRole::Owner),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "seat_status", rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SeatStatus {
    Active,
    SuspendedByPlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "invite_status", rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum InviteStatus {
    Pending,
    Accepted,
    Revoked,
    SuspendedByPlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "subscription_email_type")]
pub enum EmailType {
    #[sqlx(rename = "ANNUAL_RENEWAL_7D")]
    #[serde(rename = "ANNUAL_RENEWAL_7D")]
    AnnualRenewal7d,
    #[sqlx(rename = "ANNUAL_RENEWAL_1D")]
    #[serde(rename = "ANNUAL_RENEWAL_1D")]
    AnnualRenewal1d,
    #[sqlx(rename = "PAYMENT_FAILED_PAST_DUE")]
    #[serde(rename = "PAYMENT_FAILED_PAST_DUE")]
    PaymentFailedPastDue,
    #[sqlx(rename = "SUBSCRIPTION_EXPIRED_DOWNGRADE")]
    #[serde(rename = "SUBSCRIPTION_EXPIRED_DOWNGRADE")]
    SubscriptionExpiredDowngrade,
}

/// A workspace row with its plan and billing state.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub owner_id: String,
    pub is_personal: bool,
    pub plan_tier: PlanTier,
    pub billing_interval: Option<BillingInterval>,
    pub billing_status: BillingStatus,
    pub cancel_at_period_end: bool,
    pub seat_limit: i32,
    pub requires_board_selection: bool,
    #[serde(skip_serializing)]
    pub paddle_subscription_id: Option<String>,
    #[serde(skip_serializing)]
    /// Kept for support lookups in Paddle; not used by the app itself.
    #[allow(dead_code)]
    pub paddle_customer_id: Option<String>,
    pub paddle_update_payment_url: Option<String>,
    pub current_period_end: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

pub const WORKSPACE_COLUMNS: &str = "w.id,w.name,w.slug,w.owner_id,w.is_personal,w.plan_tier,\
    w.billing_interval,w.billing_status,w.cancel_at_period_end,w.seat_limit,\
    w.requires_board_selection,w.paddle_subscription_id,w.paddle_customer_id,\
    w.paddle_update_payment_url,w.current_period_end,w.created_at";

impl Workspace {
    pub fn is_pro(&self) -> bool {
        plan_is_pro(self.plan_tier, self.billing_status)
    }
}

/// PRO stays on while Paddle retries a failed payment (PAST_DUE) and during
/// a trial; a CANCELED subscription is downgraded to FREE by the webhook.
pub fn plan_is_pro(plan: PlanTier, status: BillingStatus) -> bool {
    plan == PlanTier::Pro
        && matches!(
            status,
            BillingStatus::Active | BillingStatus::PastDue | BillingStatus::Trialing
        )
}

/// Paid capabilities a workspace's plan unlocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// Drawing through the MCP server (write tools).
    AiDrawing,
    /// Saved versions and restoring them.
    VersionHistory,
    /// Private collections and templates shared with the workspace.
    Organisation,
    /// View-only public links.
    PublicLinks,
    /// More than one billable seat.
    TeamSeats,
    /// Live Yjs sync and cloud snapshots for a paid workspace.
    CloudSync,
}

impl Feature {
    pub fn upgrade_message(self) -> &'static str {
        match self {
            Feature::AiDrawing => "AI drawing is part of Pro. Upgrade this workspace to use it.",
            Feature::VersionHistory => {
                "Version history is part of Pro. Upgrade this workspace to use it."
            }
            Feature::Organisation => {
                "Collections and shared templates are part of Pro. Upgrade this workspace to use them."
            }
            Feature::PublicLinks => {
                "Public links are part of Pro. Upgrade this workspace to share boards publicly."
            }
            Feature::TeamSeats => {
                "Free workspaces have one seat. Upgrade to Pro to invite members, or invite them as guests."
            }
            Feature::CloudSync => {
                "Live cloud sync is part of Pro. Upgrade this workspace to keep this board online."
            }
        }
    }
}

pub fn require_feature(is_pro: bool, feature: Feature) -> AppResult<()> {
    if is_pro {
        Ok(())
    } else {
        Err(AppError::upgrade_required(feature.upgrade_message()))
    }
}

pub async fn load_workspace<'e, E>(executor: E, workspace_id: &str) -> AppResult<Workspace>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    sqlx::query_as::<_, Workspace>(&format!(
        "SELECT {WORKSPACE_COLUMNS} FROM workspaces w WHERE w.id=$1"
    ))
    .bind(workspace_id)
    .fetch_optional(executor)
    .await?
    .ok_or_else(|| AppError::NotFound("Workspace not found.".into()))
}

/// Locks the workspace row for the rest of the transaction, so seat counts
/// and plan changes are calculated one at a time.
pub async fn lock_workspace(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    workspace_id: &str,
) -> AppResult<Workspace> {
    sqlx::query_as::<_, Workspace>(&format!(
        "SELECT {WORKSPACE_COLUMNS} FROM workspaces w WHERE w.id=$1 FOR UPDATE"
    ))
    .bind(workspace_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Workspace not found.".into()))
}

/// Whether the workspace a board belongs to is on Pro.
pub async fn board_is_pro(db: &PgPool, board_id: &str) -> AppResult<bool> {
    let row = sqlx::query_as::<_, (PlanTier, BillingStatus)>(
        "SELECT w.plan_tier,w.billing_status FROM boards b JOIN workspaces w ON w.id=b.workspace_id WHERE b.id=$1",
    )
    .bind(board_id)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some_and(|(plan, status)| plan_is_pro(plan, status)))
}

/// The signed-in member's row in a workspace.
#[derive(Debug, Clone, FromRow)]
pub struct Membership {
    pub role: WorkspaceRole,
    pub seat_status: SeatStatus,
}

pub async fn membership<'e, E>(
    executor: E,
    workspace_id: &str,
    user_id: &str,
) -> AppResult<Option<Membership>>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    Ok(sqlx::query_as::<_, Membership>(
        "SELECT role,seat_status FROM workspace_members WHERE workspace_id=$1 AND user_id=$2",
    )
    .bind(workspace_id)
    .bind(user_id)
    .fetch_optional(executor)
    .await?)
}

/// Requires an active seat with at least `min` role. Members whose seat was
/// suspended by a downgrade get `SEAT_SUSPENDED`.
pub async fn require_member<'e, E>(
    executor: E,
    workspace_id: &str,
    user_id: &str,
    min: WorkspaceRole,
) -> AppResult<WorkspaceRole>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    let member = membership(executor, workspace_id, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Workspace not found.".into()))?;
    if member.seat_status == SeatStatus::SuspendedByPlan {
        return Err(AppError::seat_suspended());
    }
    if member.role < min {
        return Err(AppError::Forbidden(
            "You do not have permission to do that.".into(),
        ));
    }
    Ok(member.role)
}

pub fn new_id() -> String {
    cuid2::create_id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pro_holds_through_past_due_and_trial_but_not_cancellation() {
        assert!(plan_is_pro(PlanTier::Pro, BillingStatus::Active));
        assert!(plan_is_pro(PlanTier::Pro, BillingStatus::PastDue));
        assert!(plan_is_pro(PlanTier::Pro, BillingStatus::Trialing));
        assert!(!plan_is_pro(PlanTier::Pro, BillingStatus::Canceled));
        assert!(!plan_is_pro(PlanTier::Free, BillingStatus::Active));
    }

    #[test]
    fn roles_order_and_guests_are_free() {
        assert!(WorkspaceRole::Owner > WorkspaceRole::Admin);
        assert!(WorkspaceRole::Admin > WorkspaceRole::Member);
        assert!(WorkspaceRole::Member > WorkspaceRole::Guest);
        assert!(!WorkspaceRole::Guest.is_billable());
        assert!(WorkspaceRole::Member.is_billable());
        for role in ["GUEST", "MEMBER", "ADMIN", "OWNER"] {
            assert_eq!(WorkspaceRole::parse(role).unwrap().as_str(), role);
        }
        assert!(WorkspaceRole::parse("EDITOR").is_none());
    }

    #[test]
    fn free_workspaces_need_an_upgrade_for_paid_features() {
        assert!(require_feature(true, Feature::AiDrawing).is_ok());
        let error = require_feature(false, Feature::VersionHistory).unwrap_err();
        assert!(matches!(
            error,
            AppError::Coded {
                code: "UPGRADE_REQUIRED",
                status: 402,
                ..
            }
        ));
    }
}
