//! A person's drawing library: shapes they saved from a board to reuse on
//! others, shown in the board sidebar's Library tab.
//!
//! - Items belong to one user and follow them to every board.
//! - Adding items needs the board being worked on to be in a Pro workspace.
//!   On Free boards the UI keeps new items in the browser instead, and uploads
//!   them here (`/api/library/import`) the next time the person opens a Pro
//!   board.
//! - Listing, renaming and deleting work on every plan, so items saved on Pro
//!   stay usable after a workspace moves to Free.

use axum::{
    extract::{Path, State},
    routing::{get, patch, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tower_cookies::Cookies;

use super::dashboard::{id, name, validate_template_elements};
use crate::{
    auth::session,
    authz::{require_board_role_even_if_locked, BoardRole},
    error::{AppError, AppResult},
    extract::AppJson,
    state::AppState,
};

pub const MAX_ITEMS: i64 = 200;
pub const MAX_ELEMENTS: usize = 500;
pub const MAX_NAME: usize = 80;
/// How many browser items one import may carry.
pub const MAX_IMPORT: usize = 200;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/library", get(list_items).post(create_item))
        .route("/api/library/import", post(import_items))
        .route("/api/library/{id}", patch(rename_item).delete(delete_item))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewItem {
    name: String,
    elements: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateInput {
    board_id: String,
    #[serde(flatten)]
    item: NewItem,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportInput {
    board_id: String,
    items: Vec<NewItem>,
}

#[derive(Debug, Deserialize)]
pub struct RenameInput {
    name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryItem {
    id: String,
    name: String,
    elements: Vec<Value>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct Items {
    items: Vec<LibraryItem>,
}

type Row = (String, String, Value, DateTime<Utc>);

fn to_item((id, name, elements, created_at): Row) -> AppResult<LibraryItem> {
    let elements = elements.as_array().cloned().ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!(
            "persisted library item elements are not an array"
        ))
    })?;
    Ok(LibraryItem {
        id,
        name,
        elements,
        created_at,
    })
}

/// A library item is 1 to MAX_ELEMENTS canvas elements. Images are left out
/// because their files belong to the board they came from.
pub(crate) fn check_item(item: &NewItem) -> AppResult<String> {
    let item_name = name(&item.name, MAX_NAME)?;
    if item.elements.is_empty() || item.elements.len() > MAX_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "A library item holds 1 to {MAX_ELEMENTS} elements."
        )));
    }
    if item.elements.iter().any(|e| e["type"] == "image") {
        return Err(AppError::BadRequest(
            "Library items can't include images yet. Remove the images and try again.".into(),
        ));
    }
    validate_template_elements(&item.elements)?;
    Ok(item_name)
}

/// Saving to the account library is a Pro feature of the board's workspace.
async fn require_pro_board(state: &AppState, board_id: &str, user_id: &str) -> AppResult<()> {
    require_board_role_even_if_locked(&state.db, board_id, user_id, BoardRole::Viewer).await?;
    if !crate::workspaces::board_is_pro(&state.db, board_id).await? {
        return Err(AppError::Forbidden(
            "Saving to your account library needs a Pro workspace. On Free boards your library is kept in this browser."
                .into(),
        ));
    }
    Ok(())
}

async fn all_items(state: &AppState, user_id: &str) -> AppResult<Vec<LibraryItem>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id,name,elements,created_at FROM library_items
         WHERE user_id=$1 ORDER BY created_at DESC,id",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;
    rows.into_iter().map(to_item).collect()
}

fn full_library() -> AppError {
    AppError::BadRequest(format!(
        "Your library already holds {MAX_ITEMS} items. Delete one to add another."
    ))
}

async fn list_items(State(state): State<AppState>, cookies: Cookies) -> AppResult<Json<Items>> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok(Json(Items {
        items: all_items(&state, &user.id).await?,
    }))
}

async fn create_item(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(input): AppJson<CreateInput>,
) -> AppResult<Json<LibraryItem>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let item_name = check_item(&input.item)?;
    require_pro_board(&state, &input.board_id, &user.id).await?;
    let mut tx = state.db.begin().await?;
    // Serialise saves per user so two at once can't pass the cap together.
    sqlx::query("SELECT 1 FROM users WHERE id=$1 FOR UPDATE")
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM library_items WHERE user_id=$1")
        .bind(&user.id)
        .fetch_one(&mut *tx)
        .await?;
    if count >= MAX_ITEMS {
        return Err(full_library());
    }
    let row: Row = sqlx::query_as(
        "INSERT INTO library_items(id,user_id,name,elements) VALUES ($1,$2,$3,$4)
         RETURNING id,name,elements,created_at",
    )
    .bind(id())
    .bind(&user.id)
    .bind(&item_name)
    .bind(Value::Array(input.item.elements))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(
        service = "sketchflow-api",
        subsystem = "library",
        event = "library_item_created",
        user_id = %user.id,
    );
    Ok(Json(to_item(row)?))
}

/// Upload items kept in the browser on Free boards. All or nothing: if they
/// don't all fit, nothing is saved and the browser keeps them.
async fn import_items(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(input): AppJson<ImportInput>,
) -> AppResult<Json<Items>> {
    let user = session::require_current_user(&cookies, &state).await?;
    if input.items.is_empty() || input.items.len() > MAX_IMPORT {
        return Err(AppError::BadRequest(format!(
            "Import 1 to {MAX_IMPORT} library items at a time."
        )));
    }
    let names = input
        .items
        .iter()
        .map(check_item)
        .collect::<AppResult<Vec<_>>>()?;
    require_pro_board(&state, &input.board_id, &user.id).await?;
    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT 1 FROM users WHERE id=$1 FOR UPDATE")
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM library_items WHERE user_id=$1")
        .bind(&user.id)
        .fetch_one(&mut *tx)
        .await?;
    if count + input.items.len() as i64 > MAX_ITEMS {
        return Err(AppError::BadRequest(format!(
            "Your library can hold {MAX_ITEMS} items, so these {} won't fit. Delete some items and open this board again.",
            input.items.len()
        )));
    }
    // Oldest first, so the browser's newest item ends up newest here too.
    let now = Utc::now();
    let total = input.items.len();
    for (index, (item, item_name)) in input.items.into_iter().zip(names).enumerate() {
        let created_at = now - chrono::Duration::milliseconds((total - index) as i64);
        sqlx::query(
            "INSERT INTO library_items(id,user_id,name,elements,created_at) VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(id())
        .bind(&user.id)
        .bind(&item_name)
        .bind(Value::Array(item.elements))
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    tracing::info!(
        service = "sketchflow-api",
        subsystem = "library",
        event = "library_items_imported",
        user_id = %user.id,
        count = total,
    );
    Ok(Json(Items {
        items: all_items(&state, &user.id).await?,
    }))
}

async fn rename_item(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(item_id): Path<String>,
    AppJson(input): AppJson<RenameInput>,
) -> AppResult<Json<LibraryItem>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let item_name = name(&input.name, MAX_NAME)?;
    let row: Option<Row> = sqlx::query_as(
        "UPDATE library_items SET name=$3 WHERE id=$1 AND user_id=$2
         RETURNING id,name,elements,created_at",
    )
    .bind(&item_id)
    .bind(&user.id)
    .bind(&item_name)
    .fetch_optional(&state.db)
    .await?;
    let row = row.ok_or_else(|| AppError::NotFound("Library item not found.".into()))?;
    Ok(Json(to_item(row)?))
}

async fn delete_item(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(item_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let result = sqlx::query("DELETE FROM library_items WHERE id=$1 AND user_id=$2")
        .bind(&item_id)
        .bind(&user.id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Library item not found.".into()));
    }
    Ok(Json(json!({ "success": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(id: &str) -> Value {
        json!({
            "id": id, "type": "rectangle", "x": 100, "y": 100, "width": 200, "height": 100,
            "rotation": 0, "strokeColor": "#1e1e1e", "backgroundColor": "transparent",
            "strokeWidth": 2, "opacity": 1, "fillStyle": "none", "strokeStyle": "solid",
            "roughness": 1, "seed": 2, "groupId": null, "zIndex": 2, "locked": false
        })
    }

    fn item(name: &str, elements: Vec<Value>) -> NewItem {
        NewItem {
            name: name.into(),
            elements,
        }
    }

    #[test]
    fn accepts_shapes_and_trims_the_name() {
        let checked = check_item(&item("  Server rack ", vec![rect("a"), rect("b")])).unwrap();
        assert_eq!(checked, "Server rack");
    }

    #[test]
    fn rejects_empty_items_and_blank_names() {
        assert!(check_item(&item("Empty", vec![])).is_err());
        assert!(check_item(&item("   ", vec![rect("a")])).is_err());
        assert!(check_item(&item(&"x".repeat(MAX_NAME + 1), vec![rect("a")])).is_err());
    }

    #[test]
    fn rejects_images() {
        let mut image = rect("i");
        image["type"] = json!("image");
        let error = check_item(&item("Photo", vec![image])).unwrap_err();
        assert!(error.to_string().contains("images"));
    }

    #[test]
    fn rejects_too_many_elements_and_duplicate_ids() {
        let many = (0..=MAX_ELEMENTS).map(|i| rect(&format!("r{i}"))).collect();
        assert!(check_item(&item("Big", many)).is_err());
        assert!(check_item(&item("Twins", vec![rect("a"), rect("a")])).is_err());
    }

    #[test]
    fn rejects_invalid_elements() {
        let mut broken = rect("a");
        broken["type"] = json!("teleporter");
        assert!(check_item(&item("Broken", vec![broken])).is_err());
    }
}
