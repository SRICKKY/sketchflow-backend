//! Slides saved for reuse from the presentation panel's "Pick a slide
//! template" window. A template is one frame plus everything inside it.
//!
//! - Personal templates (`workspaceId` unset) belong to their creator and are
//!   available on every plan.
//! - Workspace templates are shared with the workspace's members. Like other
//!   workspace features they need an active Pro subscription.
//!
//! Curated templates ship with the UI and are not stored here.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tower_cookies::Cookies;

use super::dashboard::{id, name, validate_template_elements, workspace_role};
use crate::{
    auth::session,
    error::{AppError, AppResult},
    extract::AppJson,
    state::AppState,
};

pub const MAX_ELEMENTS: usize = 1_000;
pub const MAX_PERSONAL_TEMPLATES: i64 = 100;
pub const MAX_WORKSPACE_TEMPLATES: i64 = 200;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/slide-templates",
            get(list_slide_templates).post(create_slide_template),
        )
        .route("/api/slide-templates/{id}", delete(delete_slide_template))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Personal,
    Workspace,
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    scope: Scope,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlideTemplateInput {
    name: String,
    #[serde(default)]
    workspace_id: Option<String>,
    elements: Vec<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlideTemplate {
    id: String,
    name: String,
    elements: Vec<Value>,
    workspace_id: Option<String>,
    workspace_name: Option<String>,
    can_delete: bool,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct Items<T> {
    items: Vec<T>,
}

type Row = (
    String,
    String,
    Value,
    Option<String>,
    Option<String>,
    bool,
    DateTime<Utc>,
);

fn to_template(row: Row) -> AppResult<SlideTemplate> {
    let (id, name, elements, workspace_id, workspace_name, can_delete, created_at) = row;
    let elements = elements.as_array().cloned().ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!(
            "persisted slide template elements are not an array"
        ))
    })?;
    Ok(SlideTemplate {
        id,
        name,
        elements,
        workspace_id,
        workspace_name,
        can_delete,
        created_at,
    })
}

/// A slide template is exactly one top-level frame and what sits inside it.
/// Images are left out because their files belong to the board they came from.
pub(crate) fn check_slide_elements(elements: &[Value]) -> AppResult<()> {
    if elements.is_empty() || elements.len() > MAX_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "A slide template holds 1 to {MAX_ELEMENTS} elements."
        )));
    }
    if elements.iter().any(|e| e["type"] == "image") {
        return Err(AppError::BadRequest(
            "Slide templates can't include images yet. Remove the images and try again.".into(),
        ));
    }
    let frames = elements
        .iter()
        .filter(|e| e["type"] == "frame" && e["frameId"].as_str().is_none())
        .count();
    if frames != 1 {
        return Err(AppError::BadRequest(
            "A slide template must contain exactly one slide frame.".into(),
        ));
    }
    validate_template_elements(elements)
}

async fn list_slide_templates(
    State(state): State<AppState>,
    cookies: Cookies,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Items<SlideTemplate>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let rows: Vec<Row> = match query.scope {
        Scope::Personal => {
            sqlx::query_as(
                "SELECT id,name,elements,NULL::text,NULL::text,true,created_at
                 FROM slide_templates
                 WHERE created_by_id=$1 AND workspace_id IS NULL
                 ORDER BY created_at DESC,id",
            )
            .bind(&user.id)
            .fetch_all(&state.db)
            .await?
        }
        Scope::Workspace => {
            // Shared templates come from the user's Pro workspaces only.
            sqlx::query_as(
                "SELECT st.id,st.name,st.elements,st.workspace_id,w.name,
                        st.created_by_id=$1 OR m.role::text IN ('OWNER','ADMIN'),
                        st.created_at
                 FROM slide_templates st
                 JOIN workspaces w ON w.id=st.workspace_id
                 JOIN workspace_members m ON m.workspace_id=st.workspace_id AND m.user_id=$1
                 WHERE m.seat_status='ACTIVE' AND w.plan_tier='PRO'
                   AND w.billing_status IN ('ACTIVE','PAST_DUE','TRIALING')
                 ORDER BY st.created_at DESC,st.id",
            )
            .bind(&user.id)
            .fetch_all(&state.db)
            .await?
        }
    };
    let items = rows
        .into_iter()
        .map(to_template)
        .collect::<AppResult<Vec<_>>>()?;
    Ok(Json(Items { items }))
}

async fn create_slide_template(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(input): AppJson<SlideTemplateInput>,
) -> AppResult<(StatusCode, Json<SlideTemplate>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    let name = name(&input.name, 80)?;
    check_slide_elements(&input.elements)?;

    let workspace_name = match &input.workspace_id {
        Some(workspace_id) => {
            workspace_role(&state.db, workspace_id, &user.id, "MEMBER").await?;
            let workspace = crate::workspaces::load_workspace(&state.db, workspace_id).await?;
            crate::workspaces::require_feature(
                workspace.is_pro(),
                crate::workspaces::Feature::Organisation,
            )?;
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM slide_templates WHERE workspace_id=$1")
                    .bind(workspace_id)
                    .fetch_one(&state.db)
                    .await?;
            if count >= MAX_WORKSPACE_TEMPLATES {
                return Err(AppError::BadRequest(format!(
                    "This workspace already has {MAX_WORKSPACE_TEMPLATES} slide templates. Delete one to save another."
                )));
            }
            sqlx::query_scalar::<_, String>("SELECT name FROM workspaces WHERE id=$1")
                .bind(workspace_id)
                .fetch_optional(&state.db)
                .await?
        }
        None => {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM slide_templates WHERE created_by_id=$1 AND workspace_id IS NULL",
            )
            .bind(&user.id)
            .fetch_one(&state.db)
            .await?;
            if count >= MAX_PERSONAL_TEMPLATES {
                return Err(AppError::BadRequest(format!(
                    "You already have {MAX_PERSONAL_TEMPLATES} personal slide templates. Delete one to save another."
                )));
            }
            None
        }
    };

    let template_id = id();
    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO slide_templates(id,name,created_by_id,workspace_id,elements)
         VALUES($1,$2,$3,$4,$5) RETURNING created_at",
    )
    .bind(&template_id)
    .bind(&name)
    .bind(&user.id)
    .bind(&input.workspace_id)
    .bind(json!(input.elements))
    .fetch_one(&state.db)
    .await?;
    tracing::info!(
        service = "sketchflow-api",
        subsystem = "slide_templates",
        event = "slide_template_saved",
        workspace = input.workspace_id.is_some(),
        elements = input.elements.len(),
        "Slide template saved"
    );
    Ok((
        StatusCode::CREATED,
        Json(SlideTemplate {
            id: template_id,
            name,
            elements: input.elements,
            workspace_id: input.workspace_id,
            workspace_name,
            can_delete: true,
            created_at,
        }),
    ))
}

async fn delete_slide_template(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(template_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let result = sqlx::query(
        "DELETE FROM slide_templates st
         WHERE st.id=$1 AND (
             st.created_by_id=$2 OR EXISTS (
                 SELECT 1 FROM workspace_members wm
                 WHERE wm.workspace_id=st.workspace_id AND wm.user_id=$2
                   AND wm.role::text IN ('OWNER','ADMIN')
             )
         )",
    )
    .bind(&template_id)
    .bind(&user.id)
    .execute(&state.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Slide template not found.".into()));
    }
    Ok(Json(json!({ "success": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: &str) -> Value {
        json!({
            "id": id, "type": "frame", "x": 0, "y": 0, "width": 1600, "height": 900,
            "rotation": 0, "strokeColor": "#ced4da", "backgroundColor": "#ffffff",
            "strokeWidth": 1, "opacity": 1, "fillStyle": "solid", "strokeStyle": "solid",
            "roughness": 0, "seed": 1, "groupId": null, "zIndex": 1, "locked": false,
            "name": "Slide"
        })
    }

    fn rect(id: &str, frame_id: &str) -> Value {
        json!({
            "id": id, "type": "rectangle", "x": 100, "y": 100, "width": 200, "height": 100,
            "rotation": 0, "strokeColor": "#1e1e1e", "backgroundColor": "transparent",
            "strokeWidth": 2, "opacity": 1, "fillStyle": "none", "strokeStyle": "solid",
            "roughness": 1, "seed": 2, "groupId": null, "frameId": frame_id,
            "zIndex": 2, "locked": false
        })
    }

    #[test]
    fn accepts_one_frame_with_contents() {
        assert!(check_slide_elements(&[frame("f1"), rect("r1", "f1")]).is_ok());
    }

    #[test]
    fn rejects_empty_missing_or_extra_frames() {
        assert!(check_slide_elements(&[]).is_err());
        assert!(check_slide_elements(&[rect("r1", "f1")]).is_err());
        assert!(check_slide_elements(&[frame("f1"), frame("f2")]).is_err());
    }

    #[test]
    fn rejects_images() {
        let mut image = rect("i1", "f1");
        image["type"] = json!("image");
        let error = check_slide_elements(&[frame("f1"), image]).unwrap_err();
        assert!(error.to_string().contains("images"));
    }

    #[test]
    fn rejects_too_many_elements() {
        let mut elements = vec![frame("f1")];
        elements.extend((0..MAX_ELEMENTS).map(|i| rect(&format!("r{i}"), "f1")));
        assert!(check_slide_elements(&elements).is_err());
    }
}
