//! Getting people into a workspace: an organic signup gets a free personal
//! workspace; a signup from an invite link joins that workspace instead (no
//! spare personal workspace); an existing user accepting an invite joins and
//! switches to it.

use chrono::Utc;
use serde::Serialize;
use sqlx::{FromRow, PgPool, Postgres, Transaction};

use super::{
    load_workspace, new_id, seats::hash_invite_token, InviteStatus, PlanTier, Workspace,
    WorkspaceRole,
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

/// Creates a FREE workspace owned by `user_id`, with the owner as its one
/// billable member, and makes it the user's active workspace.
pub async fn insert_free_workspace(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    name: &str,
    is_personal: bool,
) -> AppResult<Workspace> {
    let workspace_id = new_id();
    sqlx::query(
        "INSERT INTO workspaces(id,name,slug,created_by_id,owner_id,is_personal)
         VALUES($1,$2,$3,$4,$4,$5)",
    )
    .bind(&workspace_id)
    .bind(name)
    .bind(slug_for(name, &workspace_id))
    .bind(user_id)
    .bind(is_personal)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO workspace_members(id,workspace_id,user_id,role,is_billable,seat_status)
         VALUES($1,$2,$3,'OWNER',true,'ACTIVE')",
    )
    .bind(new_id())
    .bind(&workspace_id)
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    set_last_active(tx, user_id, &workspace_id).await?;
    load_workspace(&mut **tx, &workspace_id).await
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

async fn owns_free_workspace(tx: &mut Transaction<'_, Postgres>, user_id: &str) -> AppResult<bool> {
    // Lock the user so two creates at once can't both pass this check.
    sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM workspaces WHERE owner_id=$1 AND plan_tier=$2)",
    )
    .bind(user_id)
    .bind(PlanTier::Free)
    .fetch_one(&mut **tx)
    .await?)
}

/// "+ Create workspace". A user can own one free workspace; more need the
/// free one upgraded first.
pub async fn create_workspace_on_demand(
    db: &PgPool,
    user_id: &str,
    name: &str,
) -> AppResult<Workspace> {
    let name = workspace_name(name)?;
    let mut tx = db.begin().await?;
    if owns_free_workspace(&mut tx, user_id).await? {
        return Err(AppError::upgrade_required(
            "You already have a free workspace. Upgrade it to Pro to create another.",
        ));
    }
    let is_personal = !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM workspaces WHERE owner_id=$1 AND is_personal)",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    let workspace = insert_free_workspace(&mut tx, user_id, &name, is_personal).await?;
    tx.commit().await?;
    Ok(workspace)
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
/// user joins that workspace and gets no personal one; otherwise (or if the
/// token can't be used) they get a free personal workspace.
pub async fn handle_post_registration(
    db: &PgPool,
    user_id: &str,
    invite_token: Option<&str>,
) -> AppResult<Workspace> {
    if let Some(token) = invite_token.filter(|token| !token.trim().is_empty()) {
        let mut tx = db.begin().await?;
        match accept_invitation(&mut tx, user_id, token).await {
            Ok(workspace) => {
                tx.commit().await?;
                return Ok(workspace);
            }
            Err(error) => {
                tracing::info!(
                    subsystem = "workspaces",
                    event = "signup_invite_not_used",
                    error = %error,
                    "Invite token not usable at signup; creating a personal workspace"
                );
            }
        }
    }
    let mut tx = db.begin().await?;
    let workspace = insert_free_workspace(&mut tx, user_id, "Personal", true).await?;
    tx.commit().await?;
    Ok(workspace)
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
/// first such workspace, else a new free personal workspace.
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
    if let Some(workspace_id) = candidate {
        return load_workspace(db, &workspace_id).await;
    }
    let mut tx = db.begin().await?;
    if owns_free_workspace(&mut tx, user_id).await? {
        // Owns a workspace but has no active seat anywhere; can't happen for
        // owners, whose seat is never suspended. Fall through to their own.
        let id: String = sqlx::query_scalar(
            "SELECT id FROM workspaces WHERE owner_id=$1 ORDER BY created_at LIMIT 1",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        return load_workspace(db, &id).await;
    }
    let workspace = insert_free_workspace(&mut tx, user_id, "Personal", true).await?;
    tx.commit().await?;
    Ok(workspace)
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
