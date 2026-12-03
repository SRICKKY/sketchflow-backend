//! Board-role authorization helpers, mirroring the owner/board-member
//! portion of `@/server/authz.ts`.
//!
//! Access includes direct board ownership/membership and active-plan workspace
//! membership, matching the SketchFlow app's board access rules.

use sqlx::{FromRow, PgPool};

use crate::{
    billing::{self, limits::FREE_MAX_OWNED_BOARDS, BillingStatus},
    error::AppError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BoardRole {
    Viewer,
    Editor,
    Owner,
}

impl BoardRole {
    fn from_db(value: &str) -> Option<Self> {
        match value {
            "OWNER" => Some(Self::Owner),
            "EDITOR" => Some(Self::Editor),
            "VIEWER" => Some(Self::Viewer),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, FromRow)]
struct BoardRow {
    owner_id: String,
    workspace_id: Option<String>,
    within_free_limit: bool,
}

pub struct BoardAccess {
    pub owner_id: String,
    pub role: BoardRole,
    pub locked: bool,
}

/// Resolves the signed-in user's role from board ownership, direct membership,
/// or eligible workspace membership.
pub async fn get_board_access(
    db: &PgPool,
    board_id: &str,
    user_id: &str,
) -> Result<Option<BoardAccess>, AppError> {
    let Some(board) = sqlx::query_as::<_, BoardRow>(
        "SELECT b.owner_id, b.workspace_id,
                b.workspace_id IS NOT NULL OR b.id IN (
                    SELECT eligible.id FROM boards eligible
                    WHERE eligible.owner_id = b.owner_id
                      AND eligible.workspace_id IS NULL
                      AND eligible.deleted_at IS NULL
                    ORDER BY eligible.created_at ASC, eligible.id ASC
                    LIMIT $2
                ) AS within_free_limit
         FROM boards b
         WHERE b.id = $1 AND b.deleted_at IS NULL",
    )
    .bind(board_id)
    .bind(FREE_MAX_OWNED_BOARDS)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };

    let role = if board.owner_id == user_id {
        Some(BoardRole::Owner)
    } else {
        let direct_role = sqlx::query_scalar::<_, String>(
            "SELECT role::text FROM board_members WHERE board_id = $1 AND user_id = $2",
        )
        .bind(board_id)
        .bind(user_id)
        .fetch_optional(db)
        .await?
        .and_then(|role| BoardRole::from_db(&role));
        match direct_role {
            Some(role) => Some(role),
            None => workspace_fallback_role(db, board.workspace_id.as_deref(), user_id).await?,
        }
    };

    let Some(role) = role else {
        return Ok(None);
    };
    let locked =
        if board.owner_id == user_id && role == BoardRole::Owner && !board.within_free_limit {
            billing::get_billing_state(db, user_id).await?.status != BillingStatus::Active
        } else {
            false
        };

    Ok(Some(BoardAccess {
        owner_id: board.owner_id,
        role,
        locked,
    }))
}

pub async fn is_expired_owner_board_locked(
    db: &PgPool,
    board_id: &str,
    owner_id: &str,
) -> Result<bool, AppError> {
    let within_free_limit = sqlx::query_scalar::<_, bool>(
        "SELECT b.workspace_id IS NOT NULL OR b.id IN (
             SELECT eligible.id FROM boards eligible
             WHERE eligible.owner_id = b.owner_id
               AND eligible.workspace_id IS NULL
               AND eligible.deleted_at IS NULL
             ORDER BY eligible.created_at ASC, eligible.id ASC
             LIMIT $3
         )
         FROM boards b
         WHERE b.id = $1 AND b.owner_id = $2 AND b.deleted_at IS NULL",
    )
    .bind(board_id)
    .bind(owner_id)
    .bind(FREE_MAX_OWNED_BOARDS)
    .fetch_optional(db)
    .await?;
    let Some(within_free_limit) = within_free_limit else {
        return Ok(false);
    };
    if within_free_limit {
        return Ok(false);
    }

    Ok(billing::get_billing_state(db, owner_id).await?.status != BillingStatus::Active)
}

async fn workspace_fallback_role(
    db: &PgPool,
    workspace_id: Option<&str>,
    user_id: &str,
) -> Result<Option<BoardRole>, AppError> {
    let Some(workspace_id) = workspace_id else {
        return Ok(None);
    };
    let workspace_role = sqlx::query_scalar::<_, String>(
        "SELECT role::text FROM workspace_members WHERE workspace_id = $1 AND user_id = $2",
    )
    .bind(workspace_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    let Some(workspace_role) = workspace_role else {
        return Ok(None);
    };
    if crate::billing::get_billing_state(db, user_id).await?.status
        != crate::billing::BillingStatus::Active
    {
        return Ok(None);
    }
    Ok(match workspace_role.as_str() {
        "OWNER" | "ADMIN" => Some(BoardRole::Editor),
        "MEMBER" => Some(BoardRole::Viewer),
        _ => None,
    })
}

/// Requires the signed-in user to have at least `min_role` on `board_id`.
pub async fn require_board_role(
    db: &PgPool,
    board_id: &str,
    user_id: &str,
    min_role: BoardRole,
) -> Result<BoardAccess, AppError> {
    let access = get_board_access(db, board_id, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Board not found".to_string()))?;
    if access.locked {
        return Err(AppError::Forbidden(
            "This board is locked because it exceeds your plan's five-board limit. Subscribe to restore access."
                .to_string(),
        ));
    }
    if access.role < min_role {
        return Err(AppError::Forbidden(
            "You do not have permission to do that.".to_string(),
        ));
    }
    Ok(access)
}
