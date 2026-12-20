//! Text to diagram routes, and the workspace's saved AI provider API key.
//! Keys name their provider (`anthropic`, `openai`, `xai`); only Anthropic
//! is supported for now, and the others are listed as coming soon.
//!
//! - `GET    /api/workspaces/{id}/ai-key`: whether the workspace has a key
//!   (its last 4 characters only); any member.
//! - `PUT    /api/workspaces/{id}/ai-key`: save or replace it; the owner only.
//!   Checked with Anthropic first, then stored encrypted.
//! - `DELETE /api/workspaces/{id}/ai-key`: remove it; the owner only.
//! - `POST   /api/boards/{id}/ai/diagram`: generate Mermaid for the board
//!   (or, with `edit`, change the diagram the panel shows),
//!   with the key sent by the browser (used for this request only, never
//!   stored) or else the workspace's saved key; editors.

use axum::{
    extract::{Path, State},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tower_cookies::Cookies;

use crate::{
    ai::{
        diagram::{self, DiagramRequest, GeneratedDiagram},
        keys::{self, KeyCipher, SavedKeyInfo},
        provider::AiProvider,
    },
    auth::session,
    authz::{self, BoardRole},
    error::{AppError, AppResult},
    extract::AppJson,
    state::AppState,
    workspaces::{require_member, WorkspaceRole},
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/workspaces/{id}/ai-key",
            get(get_key).put(put_key).delete(delete_key),
        )
        .route("/api/boards/{id}/ai/diagram", post(generate))
}

fn cipher(state: &AppState) -> AppResult<KeyCipher> {
    KeyCipher::from_config(state.config.ai_key_encryption_key.as_deref())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyStatus {
    /// The saved key, if any: never the key itself.
    saved: Option<SavedKeyInfo>,
    /// Whether this member may save, replace or remove it.
    can_manage: bool,
    /// Whether this server can store keys at all.
    can_save: bool,
}

/// Only the owner adds, replaces or removes the workspace's key: the
/// provider bills that key for every member's diagrams.
async fn require_owner(state: &AppState, workspace_id: &str, user_id: &str) -> AppResult<()> {
    let role = require_member(&state.db, workspace_id, user_id, WorkspaceRole::Guest).await?;
    if role != WorkspaceRole::Owner {
        return Err(AppError::Forbidden(
            "Only the workspace owner can change its Anthropic API key.".into(),
        ));
    }
    Ok(())
}

async fn get_key(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<KeyStatus>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let role = require_member(&state.db, &workspace_id, &user.id, WorkspaceRole::Guest).await?;
    Ok(Json(KeyStatus {
        saved: keys::saved_key_info(&state.db, &workspace_id).await?,
        can_manage: role == WorkspaceRole::Owner,
        can_save: cipher(&state).is_ok(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct KeyInput {
    /// Anthropic when left out.
    #[serde(default)]
    provider: AiProvider,
    /// Named `apiKey` so request logging redacts it.
    api_key: String,
}

async fn put_key(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
    AppJson(input): AppJson<KeyInput>,
) -> AppResult<Json<SavedKeyInfo>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_owner(&state, &workspace_id, &user.id).await?;
    let cipher = cipher(&state)?;
    let provider = input.provider.require_supported()?;
    let key = provider.normalize_key(&input.api_key)?;
    diagram::verify_key(provider, &key).await?;
    let saved = keys::save_key(&state.db, &cipher, &workspace_id, &user.id, provider, &key).await?;
    tracing::info!(
        subsystem = "ai",
        event = "workspace_key_saved",
        workspace_id = %workspace_id,
        user_id = %user.id,
        provider = provider.id(),
        "Workspace AI API key saved"
    );
    Ok(Json(saved))
}

async fn delete_key(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(workspace_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_owner(&state, &workspace_id, &user.id).await?;
    let removed = keys::delete_key(&state.db, &workspace_id).await?;
    if removed {
        tracing::info!(
            subsystem = "ai",
            event = "workspace_key_removed",
            workspace_id = %workspace_id,
            user_id = %user.id,
            "Workspace AI API key removed"
        );
    }
    Ok(Json(json!({ "removed": removed })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EditInput {
    /// The diagram the person is changing, as Mermaid.
    mermaid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FixInput {
    mermaid: String,
    error: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GenerateInput {
    /// The description. Named `prompt` so request logging redacts it.
    prompt: String,
    /// A key kept in the user's browser: used for this request, never stored.
    #[serde(default)]
    api_key: Option<String>,
    /// The browser key's provider; Anthropic when left out.
    #[serde(default)]
    provider: AiProvider,
    /// Changes this diagram as `prompt` says, instead of drawing a new one.
    #[serde(default)]
    edit: Option<EditInput>,
    /// Asks the model to correct code that didn't render.
    #[serde(default)]
    fix: Option<FixInput>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateResponse {
    #[serde(flatten)]
    diagram: GeneratedDiagram,
    /// Which key paid for it: "browser" or "workspace".
    key_source: &'static str,
    provider: AiProvider,
}

fn key_required() -> AppError {
    AppError::Coded {
        status: 409,
        code: "AI_KEY_REQUIRED",
        message: "Add an API key to use Text to diagram.".into(),
    }
}

async fn generate(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    AppJson(input): AppJson<GenerateInput>,
) -> AppResult<Json<GenerateResponse>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Editor).await?;
    let prompt = diagram::check_prompt(&input.prompt)?;

    let (provider, api_key, key_source) = match input.api_key.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => {
            let provider = input.provider.require_supported()?;
            (provider, provider.normalize_key(key)?, "browser")
        }
        _ => {
            let workspace_id: Option<String> =
                sqlx::query_scalar("SELECT workspace_id FROM boards WHERE id=$1")
                    .bind(&board_id)
                    .fetch_optional(&state.db)
                    .await?
                    .flatten();
            let workspace_id = workspace_id.ok_or_else(key_required)?;
            let cipher = cipher(&state).map_err(|_| key_required())?;
            let (provider, key) = keys::load_key(&state.db, &cipher, &workspace_id)
                .await?
                .ok_or_else(key_required)?;
            (provider, key, "workspace")
        }
    };

    let request = match (&input.fix, &input.edit) {
        (Some(fix), _) => DiagramRequest::Fix {
            description: prompt,
            mermaid: &fix.mermaid,
            error: &fix.error,
        },
        (None, Some(edit)) => DiagramRequest::Edit {
            instruction: prompt,
            mermaid: &edit.mermaid,
        },
        (None, None) => DiagramRequest::Describe(prompt),
    };
    let diagram = diagram::generate(provider, &api_key, request).await?;
    Ok(Json(GenerateResponse {
        diagram,
        key_source,
        provider,
    }))
}
