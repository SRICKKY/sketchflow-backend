//! Workspaces for MCP callers: which ones they belong to, and which ones an
//! agent can draw in. Agents name a workspace on each call; nothing here
//! changes the user's active workspace in the dashboard.

use serde::Serialize;
use sqlx::{FromRow, PgPool};

use crate::{
    error::{AppError, AppResult},
    workspaces::{
        load_workspace, onboarding, plan_is_pro, require_member, BillingStatus, PlanTier,
        Workspace, WorkspaceRole,
    },
};

/// A workspace's name as the user `$1` knows it, for queries joining
/// `workspaces w` and its owner `wo`. Personal workspaces are stored with a
/// generic name, so someone else's is named after its owner.
pub(super) const WORKSPACE_NAME_SQL: &str = "CASE
    WHEN w.is_personal AND w.owner_id=$1 THEN 'Personal workspace'
    WHEN w.is_personal THEN COALESCE(NULLIF(wo.name,''),wo.email)||'''s workspace'
    ELSE w.name END";

#[derive(Debug, FromRow)]
struct WorkspaceRow {
    id: String,
    name: String,
    role: WorkspaceRole,
    plan_tier: PlanTier,
    billing_status: BillingStatus,
    is_default: bool,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceEntry {
    pub id: String,
    pub name: String,
    pub role: &'static str,
    pub plan: &'static str,
    /// Whether an agent can create boards and draw here: Pro, and not a guest.
    pub can_draw: bool,
    /// Where `create_board` puts a board when no workspace is named.
    pub is_default: bool,
}

/// The workspaces the user has an active seat in, default first.
pub(crate) async fn list_workspaces(db: &PgPool, user_id: &str) -> AppResult<Vec<WorkspaceEntry>> {
    // Same order as `onboarding::resolve_active_workspace`, whose first row
    // is the workspace used when none is named.
    let rows = sqlx::query_as::<_, WorkspaceRow>(&format!(
        "SELECT w.id, {WORKSPACE_NAME_SQL} AS name, m.role, w.plan_tier, w.billing_status,
                ROW_NUMBER() OVER (
                  ORDER BY (m.workspace_id = u.last_active_workspace_id) DESC NULLS LAST,
                           m.created_at, m.id
                ) = 1 AS is_default
         FROM workspace_members m
         JOIN workspaces w ON w.id=m.workspace_id
         JOIN users u ON u.id=m.user_id
         LEFT JOIN users wo ON wo.id=w.owner_id
         WHERE m.user_id=$1 AND m.seat_status='ACTIVE'
         ORDER BY is_default DESC, m.created_at, m.id"
    ))
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let pro = plan_is_pro(row.plan_tier, row.billing_status);
            WorkspaceEntry {
                id: row.id,
                name: row.name,
                role: row.role.as_str(),
                plan: if pro { "PRO" } else { "FREE" },
                can_draw: pro && row.role >= WorkspaceRole::Member,
                is_default: row.is_default,
            }
        })
        .collect())
}

/// The named workspace, or the user's active one, if its plan includes AI
/// drawing and the user has at least `min_role` there.
pub(crate) async fn require_ai_workspace(
    db: &PgPool,
    user_id: &str,
    workspace_id: Option<&str>,
    min_role: WorkspaceRole,
    frontend_base_url: &str,
) -> AppResult<Workspace> {
    let workspace = match workspace_id {
        Some(id) => load_workspace(db, id).await?,
        None => onboarding::resolve_active_workspace(db, user_id).await?,
    };
    let role = require_member(db, &workspace.id, user_id, WorkspaceRole::Guest).await?;
    if role < min_role {
        return Err(AppError::Forbidden(
            "Guests can view boards but can't create them. Use list_workspaces to find a workspace with canDraw true."
                .into(),
        ));
    }
    if !workspace.is_pro() {
        let name = if workspace.is_personal && workspace.owner_id == user_id {
            "Personal workspace".to_string()
        } else {
            onboarding::display_name(db, &workspace.id).await?
        };
        return Err(AppError::upgrade_required(format!(
            "\"{name}\" is on the Free plan, and AI drawing needs Pro. Upgrade it at {}/payment, or use a workspace with canDraw true from list_workspaces.",
            frontend_base_url.trim_end_matches('/')
        )));
    }
    Ok(workspace)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{
        create_board, list_accessible_boards, CreateBoardInput, ListWorkspacesInput, McpPrincipal,
    };
    use super::*;
    use crate::workspaces::{
        integration_tests::{add_member, boards, last_active, pro_workspace, state, test_db, user},
        testing::{personal_workspace, RecordingMailer, RecordingSeatBilling},
    };

    fn principal(user_id: &str) -> McpPrincipal {
        McpPrincipal {
            user_id: user_id.into(),
            client_id: "client".into(),
            grant_id: "grant".into(),
            scopes: vec![],
        }
    }

    fn board_input(workspace_id: Option<&str>) -> CreateBoardInput {
        serde_json::from_value(json!({ "name": "Plan", "workspaceId": workspace_id })).unwrap()
    }

    #[test]
    fn list_workspaces_takes_no_arguments() {
        assert!(serde_json::from_value::<ListWorkspacesInput>(json!({})).is_ok());
        assert!(serde_json::from_value::<ListWorkspacesInput>(json!({ "id": "x" })).is_err());
    }

    /// Ada owns a Free personal workspace (their default) and Pro `acme`, is
    /// a member of Bo's Pro `beta`, a guest in Pro `gamma`, and has no seat
    /// in Pro `delta`.
    async fn setup() -> (PgPool, crate::state::AppState, String) {
        let db = test_db().await;
        user(&db, "ada").await;
        user(&db, "bo").await;
        personal_workspace(&db, "ada", false).await;
        let personal = "pwada".to_string();
        pro_workspace(&db, "acme", "ada", 1, "MONTH").await;
        for id in ["beta", "gamma", "delta"] {
            pro_workspace(&db, id, "bo", 2, "MONTH").await;
        }
        add_member(&db, "beta", "ada", "MEMBER").await;
        add_member(&db, "gamma", "ada", "GUEST").await;
        let app = state(
            &db,
            &RecordingSeatBilling::default(),
            &RecordingMailer::default(),
        );
        (db, app, personal)
    }

    #[tokio::test]
    #[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
    async fn lists_each_workspace_with_where_agents_can_draw() {
        let (db, _app, personal) = setup().await;
        let found = list_workspaces(&db, "ada").await.unwrap();
        assert_eq!(found[0].id, personal);
        assert_eq!(found[0].name, "Personal workspace");
        assert!(found[0].is_default && !found[0].can_draw);
        assert_eq!(found[0].plan, "FREE");
        let mut rest: Vec<_> = found[1..]
            .iter()
            .map(|w| (w.id.as_str(), w.role, w.can_draw, w.is_default))
            .collect();
        rest.sort();
        assert_eq!(
            rest,
            [
                ("acme", "OWNER", true, false),
                ("beta", "MEMBER", true, false),
                ("gamma", "GUEST", false, false),
            ]
        );
    }

    #[tokio::test]
    #[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
    async fn creates_boards_only_where_agents_can_draw() {
        let (db, app, personal) = setup().await;
        let ada = principal("ada");
        let made = create_board(&app, &ada, board_input(Some("beta")))
            .await
            .unwrap();
        assert_eq!(made["workspaceId"], "beta");
        // Naming a workspace doesn't move the user's dashboard to it.
        assert_eq!(
            last_active(&db, "ada").await.as_deref(),
            Some(personal.as_str())
        );

        // The default is the Free personal workspace: refused, nothing made.
        for target in [None, Some(personal.as_str())] {
            let error = create_board(&app, &ada, board_input(target))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("\"Personal workspace\" is on the Free plan"));
            assert!(error.contains("list_workspaces"));
        }
        assert!(create_board(&app, &ada, board_input(Some("gamma")))
            .await
            .is_err());
        assert!(create_board(&app, &ada, board_input(Some("delta")))
            .await
            .is_err());
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM boards")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(total, 1);

        sqlx::query("UPDATE users SET last_active_workspace_id='acme' WHERE id='ada'")
            .execute(&db)
            .await
            .unwrap();
        let made = create_board(&app, &ada, board_input(None)).await.unwrap();
        assert_eq!(made["workspaceId"], "acme");
    }

    #[tokio::test]
    #[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
    async fn lists_boards_with_their_workspace_and_filters_by_it() {
        let (db, app, personal) = setup().await;
        let ada = principal("ada");
        boards(&db, &personal, "ada", 2).await;
        boards(&db, "acme", "ada", 2).await;
        boards(&db, "beta", "bo", 1).await;
        boards(&db, "delta", "bo", 1).await;

        // Free boards are left out before paging, so a page is never short.
        let page = list_accessible_boards(&app, &ada, None, 0, 3)
            .await
            .unwrap();
        assert_eq!(page.len(), 3);
        assert!(page
            .iter()
            .all(|b| matches!(b.workspace_name.as_deref(), Some("acme" | "beta"))));

        let beta = list_accessible_boards(&app, &ada, Some("beta"), 0, 50)
            .await
            .unwrap();
        assert_eq!(beta.len(), 1);
        assert_eq!(beta[0].workspace_id.as_deref(), Some("beta"));

        for hidden in [personal.as_str(), "delta"] {
            assert!(list_accessible_boards(&app, &ada, Some(hidden), 0, 50)
                .await
                .is_err());
        }
    }
}
