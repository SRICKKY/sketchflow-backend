//! `WorkspaceContext`: the signed-in user plus the workspace a request acts
//! in, taken from the `x-workspace-id` header or, without one, the user's
//! active workspace. Extracting it checks the user has an active seat there.

use axum::{extract::FromRequestParts, http::request::Parts};
use sqlx::{Postgres, Transaction};
use tower_cookies::Cookies;

use super::{lifecycle, onboarding, require_member, Workspace, WorkspaceRole, FREE_MAX_BOARDS};
use crate::{
    auth::session,
    error::{AppError, AppResult},
    models::User,
    state::AppState,
};

pub const WORKSPACE_HEADER: &str = "x-workspace-id";

pub struct WorkspaceContext {
    pub user: User,
    pub workspace: Workspace,
    pub role: WorkspaceRole,
}

impl WorkspaceContext {
    pub async fn resolve(
        state: &AppState,
        user: User,
        workspace_id: Option<&str>,
    ) -> AppResult<Self> {
        let workspace = match workspace_id {
            Some(id) => super::load_workspace(&state.db, id)
                .await
                .map_err(|_| AppError::NotFound("Workspace not found.".into()))?,
            None => onboarding::resolve_active_workspace(&state.db, &user.id).await?,
        };
        let role = require_member(&state.db, &workspace.id, &user.id, WorkspaceRole::Guest).await?;
        Ok(Self {
            user,
            workspace,
            role,
        })
    }

    pub fn is_pro(&self) -> bool {
        self.workspace.is_pro()
    }

    /// Members and above can create boards, on Pro only: Free workspaces
    /// (from before every workspace was paid) are read-only. Call inside the
    /// creating transaction after locking the workspace row.
    pub async fn check_board_creation_limit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> AppResult<()> {
        if self.role < WorkspaceRole::Member {
            return Err(AppError::Forbidden(
                "Guests can view boards but can't create them.".into(),
            ));
        }
        if self.is_pro() {
            return Ok(());
        }
        if lifecycle::board_count(tx, &self.workspace.id).await? >= FREE_MAX_BOARDS {
            return Err(AppError::upgrade_required(
                "This workspace is read-only on the Free plan. Upgrade it to Pro to create boards.",
            ));
        }
        Ok(())
    }
}

pub fn header_workspace_id(parts: &Parts) -> Option<String> {
    parts
        .headers
        .get(WORKSPACE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .map(str::to_string)
}

impl FromRequestParts<AppState> for WorkspaceContext {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let cookies = Cookies::from_request_parts(parts, state)
            .await
            .map_err(|_| AppError::Unauthorized("Sign in to continue.".into()))?;
        let user = session::require_current_user(&cookies, state).await?;
        let workspace_id = header_workspace_id(parts);
        WorkspaceContext::resolve(state, user, workspace_id.as_deref()).await
    }
}
