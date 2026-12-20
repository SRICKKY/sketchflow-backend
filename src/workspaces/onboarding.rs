//! Getting people into a workspace. Every new workspace is paid: "Create
//! workspace" saves a checkout, and the workspace is created from it once
//! Paddle confirms the payment. A signup from an invite link joins that
//! workspace; any other signup starts with no workspace. An existing user
//! accepting an invite joins and switches to it.

use chrono::Utc;
use serde::Serialize;
use sqlx::{FromRow, PgPool, Postgres, Transaction};

use super::{
    load_workspace, new_id, seats::hash_invite_token, InviteStatus, Workspace, WorkspaceRole,
};
use crate::error::{AppError, AppResult};

fn slug_for(name: &str, id: &str) -> String {
    let base: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let base = base.trim_matches('-').chars().take(32).collect::<String>();
    if base.is_empty() {
        id.to_lowercase()
    } else {
        format!("{base}-{}", id.to_lowercase())
    }
}

pub fn workspace_name(value: &str) -> AppResult<String> {
    let name = value.trim();
    let length = name.chars().count();
    if !(2..=40).contains(&length) {
        return Err(AppError::BadRequest(
            "Workspace name must be 2 to 40 characters.".into(),
        ));
    }
    Ok(name.to_string())
}

async fn set_last_active(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    workspace_id: &str,
) -> AppResult<()> {
    sqlx::query("UPDATE users SET last_active_workspace_id=$2 WHERE id=$1")
        .bind(user_id)
        .bind(workspace_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A checkout started from "Create workspace": the workspace's name, plan
/// and seats, saved until Paddle confirms the payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedCheckout {
    pub checkout_id: String,
    pub workspace_id: String,
    pub name: String,
}

/// Saves a checkout for a new workspace. Nothing is created yet: the
/// workspace exists only once the payment is confirmed
/// (`provision_from_checkout`).
pub async fn start_workspace_checkout(
    db: &PgPool,
    user_id: &str,
    name: &str,
    interval: super::BillingInterval,
    seats: i64,
) -> AppResult<StartedCheckout> {
    let name = workspace_name(name)?;
    if !(1..=1000).contains(&seats) {
        return Err(AppError::BadRequest(
            "Choose between 1 and 1000 seats.".into(),
        ));
    }
    let checkout_id = new_id();
    let workspace_id = new_id();
    sqlx::query(
        "INSERT INTO workspace_checkouts(id,user_id,workspace_id,name,billing_interval,seats)
         VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind(&checkout_id)
    .bind(user_id)
    .bind(&workspace_id)
    .bind(&name)
    .bind(interval)
    .bind(seats as i32)
    .execute(db)
    .await?;
    Ok(StartedCheckout {
        checkout_id,
        workspace_id,
        name,
    })
}

/// Creates the workspace a paid checkout was for, with the buyer as owner,
/// and makes it their active workspace. Returns whether it was created now;
/// a checkout that already became a workspace (or none at all) changes
/// nothing, so a replayed payment event is harmless. The plan itself is
/// applied by the subscription event that follows in the same transaction.
pub async fn provision_from_checkout(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: &str,
) -> AppResult<bool> {
    let checkout: Option<(String, String, String)> = sqlx::query_as(
        "SELECT id,user_id,name FROM workspace_checkouts
         WHERE workspace_id=$1 AND status='PENDING' FOR UPDATE",
    )
    .bind(workspace_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((checkout_id, user_id, name)) = checkout else {
        return Ok(false);
    };
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=$1)")
        .bind(workspace_id)
        .fetch_one(&mut **tx)
        .await?;
    if !exists {
        sqlx::query(
            "INSERT INTO workspaces(id,name,slug,created_by_id,owner_id,is_personal)
             VALUES($1,$2,$3,$4,$4,false)",
        )
        .bind(workspace_id)
        .bind(&name)
        .bind(slug_for(&name, workspace_id))
        .bind(&user_id)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO workspace_members(id,workspace_id,user_id,role,is_billable,seat_status)
             VALUES($1,$2,$3,'OWNER',true,'ACTIVE')",
        )
        .bind(new_id())
        .bind(workspace_id)
        .bind(&user_id)
        .execute(&mut **tx)
        .await?;
        set_last_active(tx, &user_id, workspace_id).await?;
    }
    sqlx::query(
        "UPDATE workspace_checkouts SET status='COMPLETED', completed_at=now() WHERE id=$1",
    )
    .bind(&checkout_id)
    .execute(&mut **tx)
    .await?;
    Ok(!exists)
}

/// The saved checkout `checkout_id` if it belongs to `user_id`:
/// `(workspace id, completed)`.
pub async fn checkout_for_user(
    db: &PgPool,
    user_id: &str,
    checkout_id: &str,
) -> AppResult<(String, bool)> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT workspace_id,status FROM workspace_checkouts WHERE id=$1 AND user_id=$2",
    )
    .bind(checkout_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    let (workspace_id, status) =
        row.ok_or_else(|| AppError::NotFound("Checkout not found.".into()))?;
    Ok((workspace_id, status == "COMPLETED"))
}

#[derive(Debug, FromRow)]
struct InvitationRow {
    id: String,
    workspace_id: String,
    email: String,
    role: WorkspaceRole,
    status: InviteStatus,
    expires_at: chrono::DateTime<Utc>,
    invited_by: Option<String>,
}

/// Accepts an invitation for `user_id`: checks it is open and meant for the
/// user's email, adds the membership with the invited role, and switches
/// the user to the workspace. Accepting moves a pending seat to an active
/// one, so the seat count (and Paddle quantity) doesn't change.
pub async fn accept_invitation(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    token: &str,
) -> AppResult<Workspace> {
    let invitation = sqlx::query_as::<_, InvitationRow>(
        "SELECT id,workspace_id,email,role,status,expires_at,invited_by FROM workspace_invitations
         WHERE token_hash=$1 FOR UPDATE",
    )
    .bind(hash_invite_token(token.trim()))
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::NotFound("This invitation link isn't valid.".into()))?;
    join_from_invitation(tx, user_id, invitation).await
}

/// Accepts one of the user's own open invitations without its link. The
/// invitation's email must match theirs and the address must be verified
/// (by Google, GitHub or a password reset): without the link, nothing else
/// shows they own that inbox.
pub async fn accept_pending_invitation(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    invitation_id: &str,
) -> AppResult<Workspace> {
    let invitation = own_invitation(tx, user_id, invitation_id).await?;
    let verified: bool =
        sqlx::query_scalar("SELECT email_verified IS NOT NULL FROM users WHERE id=$1")
            .bind(user_id)
            .fetch_one(&mut **tx)
            .await?;
    if !verified {
        return Err(AppError::Forbidden(format!(
            "Open the invitation email sent to {} to join this workspace.",
            invitation.email
        )));
    }
    join_from_invitation(tx, user_id, invitation).await
}

/// A new link for one of the user's own open invitations, to email again.
pub struct ReissuedInvitation {
    pub token: String,
    pub email: String,
    pub role: WorkspaceRole,
    pub workspace_id: String,
    pub inviter_name: Option<String>,
}

/// Gives one of the user's own open invitations a new link, so it can be
/// emailed again. The old link stops working.
pub async fn reissue_pending_invitation(
    db: &PgPool,
    user_id: &str,
    invitation_id: &str,
) -> AppResult<ReissuedInvitation> {
    let mut tx = db.begin().await?;
    let invitation = own_invitation(&mut tx, user_id, invitation_id).await?;
    if invitation.status != InviteStatus::Pending || invitation.expires_at <= Utc::now() {
        return Err(AppError::Conflict(
            "This invitation can't be sent again. Ask for a new one.".into(),
        ));
    }
    let token = super::seats::new_invite_token();
    sqlx::query("UPDATE workspace_invitations SET token_hash=$2 WHERE id=$1")
        .bind(&invitation.id)
        .bind(hash_invite_token(&token))
        .execute(&mut *tx)
        .await?;
    let inviter_name: Option<String> = match &invitation.invited_by {
        Some(id) => sqlx::query_scalar("SELECT name FROM users WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten(),
        None => None,
    };
    tx.commit().await?;
    Ok(ReissuedInvitation {
        token,
        email: invitation.email,
        role: invitation.role,
        workspace_id: invitation.workspace_id,
        inviter_name,
    })
}

/// The invitation `invitation_id`, locked, if it was sent to the user's
/// email. Anyone else's reads as not found.
async fn own_invitation(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    invitation_id: &str,
) -> AppResult<InvitationRow> {
    sqlx::query_as::<_, InvitationRow>(
        "SELECT i.id,i.workspace_id,i.email,i.role,i.status,i.expires_at,i.invited_by
         FROM workspace_invitations i JOIN users u ON lower(u.email)=lower(i.email)
         WHERE i.id=$1 AND u.id=$2 FOR UPDATE OF i",
    )
    .bind(invitation_id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Invitation not found.".into()))
}

/// An open invitation sent to the user's email, shown so they can join
/// without the link.
#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct PendingInvitation {
    pub id: String,
    pub workspace_name: String,
    pub inviter_name: Option<String>,
    pub role: WorkspaceRole,
    pub expires_at: chrono::DateTime<Utc>,
}

/// The open invitations sent to the user's email for workspaces they aren't
/// in yet, newest first.
pub async fn pending_invitations_for(
    db: &PgPool,
    user_id: &str,
) -> AppResult<Vec<PendingInvitation>> {
    Ok(sqlx::query_as::<_, PendingInvitation>(
        "SELECT i.id,
                CASE WHEN w.is_personal
                     THEN COALESCE(NULLIF(owner.name,''),owner.email) || '''s workspace'
                     ELSE w.name END AS workspace_name,
                inviter.name AS inviter_name, i.role, i.expires_at
         FROM workspace_invitations i
         JOIN users me ON me.id=$1 AND lower(me.email)=lower(i.email)
         JOIN workspaces w ON w.id=i.workspace_id
         JOIN users owner ON owner.id=w.owner_id
         LEFT JOIN users inviter ON inviter.id=i.invited_by
         WHERE i.status='PENDING' AND i.expires_at>now()
           AND NOT EXISTS (SELECT 1 FROM workspace_members m
                           WHERE m.workspace_id=i.workspace_id AND m.user_id=$1)
         ORDER BY i.expires_at DESC, i.id",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?)
}

/// Adds the user to the invitation's workspace with the invited role
/// (taking the seat it holds), marks it accepted and switches to it.
async fn join_from_invitation(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    invitation: InvitationRow,
) -> AppResult<Workspace> {
    match invitation.status {
        InviteStatus::Pending if invitation.expires_at > Utc::now() => {}
        InviteStatus::Pending => {
            return Err(AppError::Conflict(
                "This invitation has expired. Ask for a new one.".into(),
            ))
        }
        InviteStatus::SuspendedByPlan => {
            return Err(AppError::Conflict(
                "This invitation is paused until the workspace is on Pro again.".into(),
            ))
        }
        InviteStatus::Accepted | InviteStatus::Revoked => {
            return Err(AppError::Conflict(
                "This invitation has already been used or withdrawn.".into(),
            ))
        }
    }
    let user_email: String = sqlx::query_scalar("SELECT lower(email) FROM users WHERE id=$1")
        .bind(user_id)
        .fetch_one(&mut **tx)
        .await?;
    if user_email != invitation.email.to_lowercase() {
        return Err(AppError::Forbidden(format!(
            "This invitation is for {}. Sign in with that email to accept it.",
            invitation.email
        )));
    }
    let joined = sqlx::query(
        "INSERT INTO workspace_members(id,workspace_id,user_id,role,is_billable,seat_status)
         VALUES($1,$2,$3,$4,$5,'ACTIVE')
         ON CONFLICT (workspace_id,user_id) DO NOTHING",
    )
    .bind(new_id())
    .bind(&invitation.workspace_id)
    .bind(user_id)
    .bind(invitation.role)
    .bind(invitation.role.is_billable())
    .execute(&mut **tx)
    .await?;
    if joined.rows_affected() > 0 {
        super::activity::record_member_joined(tx, &invitation.workspace_id, user_id).await?;
    }
    sqlx::query("UPDATE workspace_invitations SET status='ACCEPTED' WHERE id=$1")
        .bind(&invitation.id)
        .execute(&mut **tx)
        .await?;
    set_last_active(tx, user_id, &invitation.workspace_id).await?;
    let workspace = load_workspace(&mut **tx, &invitation.workspace_id).await?;
    if let Some(inviter) = invitation.invited_by {
        let actor_name: Option<String> =
            sqlx::query_scalar("SELECT COALESCE(name,email) FROM users WHERE id=$1")
                .bind(&inviter)
                .fetch_optional(&mut **tx)
                .await?;
        crate::routes::notifications::write(
            tx,
            crate::routes::notifications::NewNotification {
                actor_id: inviter,
                actor_name,
                recipient_ids: vec![user_id.to_string()],
                notification_type: crate::routes::notifications::NotificationType::WorkspaceJoined,
                event_key: format!("workspace-joined:{}", invitation.id),
                board_id: None,
                workspace_id: Some(workspace.id.clone()),
                comment_id: None,
                resource_name: workspace.name.clone(),
                role: Some(invitation.role.as_str().to_string()),
            },
        )
        .await?;
    }
    Ok(workspace)
}

/// Runs right after an account is created. With a usable invite token the
/// user joins that workspace. Otherwise they have no workspace yet: every
/// workspace is paid, so they create one (with payment) or use the free
/// local canvas.
pub async fn handle_post_registration(
    db: &PgPool,
    user_id: &str,
    invite_token: Option<&str>,
) -> AppResult<Option<Workspace>> {
    let Some(token) = invite_token.filter(|token| !token.trim().is_empty()) else {
        return Ok(None);
    };
    let mut tx = db.begin().await?;
    match accept_invitation(&mut tx, user_id, token).await {
        Ok(workspace) => {
            tx.commit().await?;
            Ok(Some(workspace))
        }
        Err(error) => {
            tracing::info!(
                subsystem = "workspaces",
                event = "signup_invite_not_used",
                error = %error,
                "Invite token not usable at signup"
            );
            Ok(None)
        }
    }
}

/// What an invite link shows before it is accepted.
#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct InvitationPreview {
    pub workspace_name: String,
    pub inviter_name: Option<String>,
    pub email: String,
    pub role: WorkspaceRole,
    pub status: InviteStatus,
    pub expired: bool,
}

pub async fn preview_invitation(db: &PgPool, token: &str) -> AppResult<InvitationPreview> {
    sqlx::query_as::<_, InvitationPreview>(
        "SELECT CASE WHEN w.is_personal
                     THEN COALESCE(NULLIF(owner.name,''),owner.email) || '''s workspace'
                     ELSE w.name END AS workspace_name,
                u.name AS inviter_name, i.email, i.role, i.status,
                (i.expires_at<=now()) AS expired
         FROM workspace_invitations i
         JOIN workspaces w ON w.id=i.workspace_id
         JOIN users owner ON owner.id=w.owner_id
         LEFT JOIN users u ON u.id=i.invited_by
         WHERE i.token_hash=$1",
    )
    .bind(hash_invite_token(token.trim()))
    .fetch_optional(db)
    .await?
    .ok_or_else(|| AppError::NotFound("This invitation link isn't valid.".into()))
}

/// The name to show people outside a workspace, such as in an invitation:
/// personal workspaces are all called "Personal", so they read as
/// "<owner>'s workspace" instead.
pub async fn display_name(db: &PgPool, workspace_id: &str) -> AppResult<String> {
    Ok(sqlx::query_scalar(
        "SELECT CASE WHEN w.is_personal
                     THEN COALESCE(NULLIF(owner.name,''),owner.email) || '''s workspace'
                     ELSE w.name END
         FROM workspaces w JOIN users owner ON owner.id=w.owner_id
         WHERE w.id=$1",
    )
    .bind(workspace_id)
    .fetch_one(db)
    .await?)
}

/// The workspace a request acts in when it doesn't name one: the user's last
/// active workspace if they still have an active seat there, else their
/// first such workspace. A user with none gets `WORKSPACE_REQUIRED`.
pub async fn resolve_active_workspace(db: &PgPool, user_id: &str) -> AppResult<Workspace> {
    let candidate: Option<String> = sqlx::query_scalar(
        "SELECT m.workspace_id FROM workspace_members m JOIN users u ON u.id=m.user_id
         WHERE m.user_id=$1 AND m.seat_status='ACTIVE'
         ORDER BY (m.workspace_id = u.last_active_workspace_id) DESC, m.created_at, m.id
         LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    match candidate {
        Some(workspace_id) => load_workspace(db, &workspace_id).await,
        None => Err(AppError::workspace_required()),
    }
}

/// Switches the user's active workspace.
pub async fn switch_workspace(db: &PgPool, user_id: &str, workspace_id: &str) -> AppResult<()> {
    super::require_member(db, workspace_id, user_id, WorkspaceRole::Guest).await?;
    sqlx::query("UPDATE users SET last_active_workspace_id=$2 WHERE id=$1")
        .bind(user_id)
        .bind(workspace_id)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_names() {
        assert_eq!(slug_for("Acme Design!", "AbC1"), "acme-design-abc1");
        assert_eq!(slug_for("???", "abc"), "abc");
        assert!(workspace_name("a").is_err());
        assert!(workspace_name(&"a".repeat(41)).is_err());
        assert_eq!(workspace_name("  Acme ").unwrap(), "Acme");
    }
}
