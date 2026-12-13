//! Who takes a paid seat, and keeping Paddle's quantity in step.
//!
//! Every change runs in one transaction that first locks the workspace row
//! (`SELECT ... FOR UPDATE`), so two admins inviting at the same moment are
//! counted one after the other and Paddle sees each exact seat count. The
//! Paddle call happens before the commit: if Paddle refuses, nothing changes.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool, Postgres, Transaction};

use super::{
    billing::SeatBilling, lifecycle, lock_workspace, new_id, require_member, Feature, InviteStatus,
    Workspace, WorkspaceRole, INVITE_TTL_DAYS,
};
use crate::error::{AppError, AppResult};

pub fn new_invite_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

pub fn hash_invite_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Sets Paddle's quantity to the billable seat count when it changed, and
/// records it as the workspace's seat limit. Free workspaces have no
/// subscription and always one seat.
pub async fn sync_seat_quantity(
    tx: &mut Transaction<'_, Postgres>,
    billing: &dyn SeatBilling,
    workspace: &Workspace,
) -> AppResult<i64> {
    let seats = lifecycle::billable_seat_count(tx, &workspace.id)
        .await?
        .max(1);
    if !workspace.is_pro() {
        return Ok(seats);
    }
    if seats != i64::from(workspace.seat_limit) {
        if let (Some(subscription_id), Some(interval)) = (
            workspace.paddle_subscription_id.as_deref(),
            workspace.billing_interval,
        ) {
            billing
                .set_seat_quantity(subscription_id, interval, seats)
                .await?;
        }
        sqlx::query("UPDATE workspaces SET seat_limit=$2, updated_at=now() WHERE id=$1")
            .bind(&workspace.id)
            .bind(i32::try_from(seats).unwrap_or(i32::MAX))
            .execute(&mut **tx)
            .await?;
    }
    Ok(seats)
}

#[derive(Debug, Clone, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Invitation {
    pub id: String,
    pub workspace_id: String,
    pub email: String,
    pub role: WorkspaceRole,
    pub status: InviteStatus,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

const INVITATION_COLUMNS: &str = "id,workspace_id,email,role,status,expires_at,created_at";

pub struct CreatedInvitation {
    pub invitation: Invitation,
    /// The secret for the invite link. Only its hash is stored.
    pub token: String,
    pub workspace: Workspace,
    pub seats: i64,
}

fn invitable_role(value: &str) -> AppResult<WorkspaceRole> {
    match WorkspaceRole::parse(value) {
        Some(role) if role != WorkspaceRole::Owner => Ok(role),
        _ => Err(AppError::BadRequest(
            "Role must be ADMIN, MEMBER or GUEST.".into(),
        )),
    }
}

fn normalize_email(value: &str) -> AppResult<String> {
    use validator::ValidateEmail;
    let email = value.trim().to_lowercase();
    if email.len() > 254 || !email.validate_email() {
        return Err(AppError::BadRequest("Enter a valid email.".into()));
    }
    Ok(email)
}

/// Invites `email` to the workspace. A billable role on a Free workspace
/// needs an upgrade; on Pro it adds a seat to the subscription right away.
pub async fn invite_member(
    db: &PgPool,
    billing: &dyn SeatBilling,
    actor_id: &str,
    workspace_id: &str,
    email: &str,
    role: &str,
) -> AppResult<CreatedInvitation> {
    let role = invitable_role(role)?;
    let email = normalize_email(email)?;
    let mut tx = db.begin().await?;
    let workspace = lock_workspace(&mut tx, workspace_id).await?;
    let actor_role = require_member(&mut *tx, workspace_id, actor_id, WorkspaceRole::Admin).await?;
    if role == WorkspaceRole::Admin && actor_role < WorkspaceRole::Admin {
        return Err(AppError::Forbidden(
            "You do not have permission to do that.".into(),
        ));
    }
    if role.is_billable() && !workspace.is_pro() {
        return Err(AppError::upgrade_required(
            Feature::TeamSeats.upgrade_message(),
        ));
    }
    let already_member: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM workspace_members m JOIN users u ON u.id=m.user_id
                       WHERE m.workspace_id=$1 AND lower(u.email)=$2)",
    )
    .bind(workspace_id)
    .bind(&email)
    .fetch_one(&mut *tx)
    .await?;
    if already_member {
        return Err(AppError::Conflict(
            "That person is already a member.".into(),
        ));
    }
    // An old invitation that ran out frees its place for a new one.
    sqlx::query(
        "UPDATE workspace_invitations SET status='REVOKED'
         WHERE workspace_id=$1 AND lower(email)=$2 AND status='PENDING' AND expires_at<=now()",
    )
    .bind(workspace_id)
    .bind(&email)
    .execute(&mut *tx)
    .await?;
    let token = new_invite_token();
    let invitation = sqlx::query_as::<_, Invitation>(&format!(
        "INSERT INTO workspace_invitations(id,workspace_id,email,role,token_hash,invited_by,expires_at)
         VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING RETURNING {INVITATION_COLUMNS}"
    ))
    .bind(new_id())
    .bind(workspace_id)
    .bind(&email)
    .bind(role)
    .bind(hash_invite_token(&token))
    .bind(actor_id)
    .bind(Utc::now() + Duration::days(INVITE_TTL_DAYS))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::Conflict("That person already has an invitation.".into()))?;
    let seats = sync_seat_quantity(&mut tx, billing, &workspace).await?;
    tx.commit().await?;
    Ok(CreatedInvitation {
        invitation,
        token,
        workspace,
        seats,
    })
}

pub async fn list_invitations(
    db: &PgPool,
    actor_id: &str,
    workspace_id: &str,
) -> AppResult<Vec<Invitation>> {
    require_member(db, workspace_id, actor_id, WorkspaceRole::Admin).await?;
    Ok(sqlx::query_as::<_, Invitation>(&format!(
        "SELECT {INVITATION_COLUMNS} FROM workspace_invitations
         WHERE workspace_id=$1 AND status IN ('PENDING','SUSPENDED_BY_PLAN')
         ORDER BY created_at, id"
    ))
    .bind(workspace_id)
    .fetch_all(db)
    .await?)
}

/// Withdraws an invitation; a billable one gives its seat back.
pub async fn revoke_invitation(
    db: &PgPool,
    billing: &dyn SeatBilling,
    actor_id: &str,
    workspace_id: &str,
    invitation_id: &str,
) -> AppResult<i64> {
    let mut tx = db.begin().await?;
    let workspace = lock_workspace(&mut tx, workspace_id).await?;
    require_member(&mut *tx, workspace_id, actor_id, WorkspaceRole::Admin).await?;
    let revoked = sqlx::query(
        "UPDATE workspace_invitations SET status='REVOKED'
         WHERE id=$1 AND workspace_id=$2 AND status IN ('PENDING','SUSPENDED_BY_PLAN')",
    )
    .bind(invitation_id)
    .bind(workspace_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if revoked == 0 {
        return Err(AppError::NotFound("Invitation not found.".into()));
    }
    let seats = sync_seat_quantity(&mut tx, billing, &workspace).await?;
    tx.commit().await?;
    Ok(seats)
}

#[derive(Debug, Clone, FromRow)]
struct MemberRow {
    user_id: String,
    role: WorkspaceRole,
}

/// Removes a member (or, with `actor_id == member user`, leaves). The owner
/// can't be removed. Returns the removed member's user id.
pub async fn remove_member(
    db: &PgPool,
    billing: &dyn SeatBilling,
    actor_id: &str,
    workspace_id: &str,
    member_id: &str,
) -> AppResult<String> {
    let mut tx = db.begin().await?;
    let workspace = lock_workspace(&mut tx, workspace_id).await?;
    let member = sqlx::query_as::<_, MemberRow>(
        "SELECT user_id,role FROM workspace_members WHERE workspace_id=$1 AND id=$2",
    )
    .bind(workspace_id)
    .bind(member_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Member not found".into()))?;
    if member.user_id != actor_id {
        require_member(&mut *tx, workspace_id, actor_id, WorkspaceRole::Admin).await?;
    }
    if member.role == WorkspaceRole::Owner {
        return Err(AppError::Forbidden(
            "The owner can't be removed. Delete the workspace instead.".into(),
        ));
    }
    sqlx::query("DELETE FROM workspace_members WHERE workspace_id=$1 AND id=$2")
        .bind(workspace_id)
        .bind(member_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM notifications WHERE workspace_id=$1 AND recipient_id=$2")
        .bind(workspace_id)
        .bind(&member.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE users SET last_active_workspace_id=NULL WHERE id=$1 AND last_active_workspace_id=$2")
        .bind(&member.user_id)
        .bind(workspace_id)
        .execute(&mut *tx)
        .await?;
    sync_seat_quantity(&mut tx, billing, &workspace).await?;
    tx.commit().await?;
    Ok(member.user_id)
}

/// Changes a member's role. Moving between GUEST and a billable role adds or
/// frees a seat; promoting a guest on Free needs an upgrade.
pub async fn change_role(
    db: &PgPool,
    billing: &dyn SeatBilling,
    actor_id: &str,
    workspace_id: &str,
    member_id: &str,
    role: &str,
) -> AppResult<(String, WorkspaceRole)> {
    let role = invitable_role(role)?;
    let mut tx = db.begin().await?;
    let workspace = lock_workspace(&mut tx, workspace_id).await?;
    require_member(&mut *tx, workspace_id, actor_id, WorkspaceRole::Admin).await?;
    let member = sqlx::query_as::<_, MemberRow>(
        "SELECT user_id,role FROM workspace_members WHERE workspace_id=$1 AND id=$2",
    )
    .bind(workspace_id)
    .bind(member_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Member not found".into()))?;
    if member.role == WorkspaceRole::Owner {
        return Err(AppError::Forbidden(
            "The owner's role can't be changed.".into(),
        ));
    }
    if role.is_billable() && !member.role.is_billable() && !workspace.is_pro() {
        return Err(AppError::upgrade_required(
            Feature::TeamSeats.upgrade_message(),
        ));
    }
    sqlx::query(
        "UPDATE workspace_members SET role=$3, is_billable=$4 WHERE workspace_id=$1 AND id=$2",
    )
    .bind(workspace_id)
    .bind(member_id)
    .bind(role)
    .bind(role.is_billable())
    .execute(&mut *tx)
    .await?;
    sync_seat_quantity(&mut tx, billing, &workspace).await?;
    tx.commit().await?;
    Ok((member.user_id, role))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_tokens_are_random_and_only_hashes_are_kept() {
        let token = new_invite_token();
        assert_eq!(token.len(), 43);
        assert_ne!(token, new_invite_token());
        assert_eq!(hash_invite_token(&token).len(), 64);
        assert_ne!(hash_invite_token(&token), token);
    }

    #[test]
    fn owners_cannot_be_invited() {
        assert!(invitable_role("OWNER").is_err());
        assert!(invitable_role("EDITOR").is_err());
        assert_eq!(invitable_role("GUEST").unwrap(), WorkspaceRole::Guest);
        assert!(normalize_email("not-an-email").is_err());
        assert_eq!(
            normalize_email(" Ada@Example.COM ").unwrap(),
            "ada@example.com"
        );
    }
}
