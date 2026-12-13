//! Board-role authorization.
//!
//! A user's role on a board comes from owning it, a direct share
//! (`board_members`), or an active seat in the board's workspace: OWNER,
//! ADMIN and MEMBER can edit, GUEST can view. A seat suspended by a Free
//! downgrade gives view-only access to the boards the user owns and nothing
//! else. A board locked by the Free plan (`boards.is_locked`) stays readable,
//! exportable and deletable, but can't be edited.

use sqlx::{FromRow, PgPool};

use crate::{
    error::AppError,
    workspaces::{SeatStatus, WorkspaceRole},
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
    is_locked: bool,
    direct_role: Option<String>,
    workspace_role: Option<WorkspaceRole>,
    seat_status: Option<SeatStatus>,
}

pub struct BoardAccess {
    pub owner_id: String,
    pub role: BoardRole,
    /// Read-only because the workspace is over the Free board limit.
    pub locked: bool,
}

fn resolve_role(row: &BoardRow, user_id: &str) -> Option<BoardRole> {
    let suspended = row.seat_status == Some(SeatStatus::SuspendedByPlan);
    let owner = (row.owner_id == user_id).then_some(if suspended {
        BoardRole::Viewer
    } else {
        BoardRole::Owner
    });
    let direct = row.direct_role.as_deref().and_then(BoardRole::from_db);
    let seat = match (row.workspace_role, suspended) {
        (Some(WorkspaceRole::Guest), false) => Some(BoardRole::Viewer),
        (Some(_), false) => Some(BoardRole::Editor),
        _ => None,
    };
    [owner, direct, seat].into_iter().flatten().max()
}

/// Resolves the signed-in user's role on a board, or `None` without access.
pub async fn get_board_access(
    db: &PgPool,
    board_id: &str,
    user_id: &str,
) -> Result<Option<BoardAccess>, AppError> {
    let Some(row) = sqlx::query_as::<_, BoardRow>(
        "SELECT b.owner_id, b.is_locked,
                bm.role::text AS direct_role, wm.role AS workspace_role, wm.seat_status
         FROM boards b
         LEFT JOIN board_members bm ON bm.board_id=b.id AND bm.user_id=$2
         LEFT JOIN workspace_members wm ON wm.workspace_id=b.workspace_id AND wm.user_id=$2
         WHERE b.id=$1 AND b.deleted_at IS NULL",
    )
    .bind(board_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let Some(role) = resolve_role(&row, user_id) else {
        return Ok(None);
    };
    Ok(Some(BoardAccess {
        owner_id: row.owner_id,
        role,
        locked: row.is_locked,
    }))
}

/// Requires at least `min_role`. Editing (`Editor` and above) a board locked
/// by the Free plan fails with `BOARD_LOCKED_BY_PLAN`.
pub async fn require_board_role(
    db: &PgPool,
    board_id: &str,
    user_id: &str,
    min_role: BoardRole,
) -> Result<BoardAccess, AppError> {
    let access = require_board_role_even_if_locked(db, board_id, user_id, min_role).await?;
    if access.locked && min_role >= BoardRole::Editor {
        return Err(AppError::board_locked());
    }
    Ok(access)
}

/// Like `require_board_role`, but allowed on a locked board: for viewing,
/// exporting and deleting, which stay available on Free.
pub async fn require_board_role_even_if_locked(
    db: &PgPool,
    board_id: &str,
    user_id: &str,
    min_role: BoardRole,
) -> Result<BoardAccess, AppError> {
    let access = get_board_access(db, board_id, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Board not found".to_string()))?;
    if access.role < min_role {
        return Err(AppError::Forbidden(
            "You do not have permission to do that.".to_string(),
        ));
    }
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        owner: &str,
        direct: Option<&str>,
        seat: Option<(WorkspaceRole, SeatStatus)>,
    ) -> BoardRow {
        BoardRow {
            owner_id: owner.into(),
            is_locked: false,
            direct_role: direct.map(str::to_string),
            workspace_role: seat.map(|s| s.0),
            seat_status: seat.map(|s| s.1),
        }
    }

    #[test]
    fn roles_come_from_ownership_shares_and_seats() {
        use SeatStatus::*;
        use WorkspaceRole::*;
        assert_eq!(
            resolve_role(&row("u", None, Some((Owner, Active))), "u"),
            Some(BoardRole::Owner)
        );
        assert_eq!(
            resolve_role(&row("o", None, Some((Member, Active))), "u"),
            Some(BoardRole::Editor)
        );
        assert_eq!(
            resolve_role(&row("o", None, Some((Guest, Active))), "u"),
            Some(BoardRole::Viewer)
        );
        assert_eq!(
            resolve_role(&row("o", None, Some((Member, SuspendedByPlan))), "u"),
            None
        );
        assert_eq!(
            resolve_role(&row("u", None, Some((Member, SuspendedByPlan))), "u"),
            Some(BoardRole::Viewer)
        );
        assert_eq!(
            resolve_role(&row("o", Some("EDITOR"), None), "u"),
            Some(BoardRole::Editor)
        );
        assert_eq!(
            resolve_role(&row("o", Some("VIEWER"), Some((Admin, Active))), "u"),
            Some(BoardRole::Editor)
        );
        assert_eq!(resolve_role(&row("o", None, None), "u"), None);
    }
}
