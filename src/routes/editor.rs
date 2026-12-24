use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    routing::{get, patch, post, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tower_cookies::Cookies;

use crate::{
    auth::session,
    authz::{self, BoardRole},
    editor::{schema, store},
    error::{AppError, AppResult},
    extract::AppJson,
    request_logging::RequestId,
    routes::collaboration::{self, ElementBatch},
    routes::notifications::{self, NewNotification, NotificationType},
    state::AppState,
    workspaces::activity,
};

const COMMENT_EMOJIS: [&str; 12] = [
    "👍", "👀", "😊", "😀", "❤️", "🎉", "🙏", "✅", "🔥", "🚀", "👏", "😕",
];

fn request_id_value(request_id: Option<Extension<RequestId>>) -> String {
    request_id
        .map(|Extension(request_id)| request_id.0)
        .unwrap_or_else(crate::request_logging::generate_request_id)
}

fn log_sync_error(board_id: &str, actor_id: &str, request_id: &str, error: &AppError) {
    match error {
        AppError::RevisionConflict { code, revision, .. } => tracing::warn!(
            subsystem = "board_sync",
            event = "board_sync_write_conflict",
            board_id = %board_id,
            request_id = %request_id,
            actor_id = %actor_id,
            outcome = "conflict",
            code = *code,
            revision = *revision,
            "Board write rejected by revision check"
        ),
        AppError::Conflict(message) => tracing::warn!(
            subsystem = "board_sync",
            event = "board_sync_write_conflict",
            board_id = %board_id,
            request_id = %request_id,
            actor_id = %actor_id,
            outcome = "conflict",
            code = if message.starts_with("Client operation ID") {
                "OPERATION_ID_REUSED"
            } else {
                "CONFLICT"
            },
            "Board write rejected by conflict check"
        ),
        _ => {}
    }
}

fn log_sync_replay(board_id: &str, actor_id: &str, request_id: &str, replayed: bool) {
    if replayed {
        tracing::info!(
            subsystem = "board_sync",
            event = "board_sync_operation_replayed",
            board_id = %board_id,
            request_id = %request_id,
            actor_id = %actor_id,
            outcome = "replayed",
            "Previously applied board operation returned"
        );
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/boards/{board_id}/detail", get(board_detail))
        .route("/api/boards/{board_id}/elements", patch(patch_elements))
        .route("/api/boards/{board_id}/document", put(put_document))
        .route(
            "/api/boards/{board_id}/presentation",
            patch(patch_presentation),
        )
        .route(
            "/api/boards/{board_id}/versions",
            get(list_versions).post(create_version),
        )
        .route(
            "/api/boards/{board_id}/versions/{version_id}/restore",
            post(restore_version),
        )
        .route(
            "/api/boards/{board_id}/comments",
            get(list_comments).post(create_comment),
        )
        .route(
            "/api/boards/{board_id}/comments/{comment_id}",
            patch(update_comment).delete(delete_comment),
        )
        .route(
            "/api/boards/{board_id}/comments/{comment_id}/reactions",
            post(toggle_reaction),
        )
        .route(
            "/api/boards/{board_id}/comments/{comment_id}/read",
            post(mark_thread_read),
        )
        .route(
            "/api/boards/{board_id}/mentionable-users",
            get(list_mentionable_users),
        )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardDetail {
    id: String,
    name: String,
    workspace_name: Option<String>,
    workspace_id: Option<String>,
    owner_id: String,
    role: &'static str,
    updated_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    elements: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presentation: Option<Value>,
    members: Vec<BoardMember>,
    owner_is_pro: bool,
    /// Whether the editor should open the live connection: the board is
    /// shared with someone, or someone else is an active workspace member. A
    /// board only its owner can open needs no live updates, whatever the plan.
    live_collaboration: bool,
    /// Read-only because the workspace went back to Free and this board isn't
    /// one of the ones kept editable.
    locked: bool,
    revision: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardMember {
    id: String,
    user_id: String,
    email: String,
    image: Option<String>,
    name: Option<String>,
    role: String,
}

async fn board_detail(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<BoardDetail>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let access =
        authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let mut snapshot = state.db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *snapshot)
        .await?;
    let row = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
            DateTime<Utc>,
            Option<Value>,
            i64,
        ),
    >(
        "SELECT b.id, b.name, b.owner_id, w.name, b.workspace_id, b.updated_at, b.created_at,
                b.presentation, COALESCE(s.revision, 0)
         FROM boards b
         LEFT JOIN workspaces w ON w.id = b.workspace_id
         LEFT JOIN board_collaboration_state s ON s.board_id = b.id
         WHERE b.id = $1",
    )
    .bind(&board_id)
    .fetch_optional(&mut *snapshot)
    .await?
    .ok_or_else(|| AppError::NotFound("Board not found".into()))?;
    let members: Vec<BoardMember> = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            String,
        ),
    >(
        "SELECT COALESCE(m.id, owner.id), owner.id, owner.email, owner.image, owner.name,
                'OWNER'
         FROM boards b
         JOIN users owner ON owner.id = b.owner_id
         LEFT JOIN board_members m ON m.board_id = b.id AND m.user_id = owner.id
         WHERE b.id = $1
         UNION ALL
         SELECT m.id, u.id, u.email, u.image, u.name, m.role::text
         FROM board_members m
         JOIN users u ON u.id = m.user_id
         JOIN boards b ON b.id = m.board_id
         WHERE m.board_id = $1 AND m.user_id <> b.owner_id
         ORDER BY 6, 3",
    )
    .bind(&board_id)
    .fetch_all(&mut *snapshot)
    .await?
    .into_iter()
    .map(|(id, user_id, email, image, name, role)| BoardMember {
        id,
        user_id,
        email,
        image,
        name,
        role,
    })
    .collect();
    let elements = store::current_elements(&mut snapshot, &board_id).await?;
    let shared_workspace = match row.4.as_deref() {
        Some(workspace_id) => {
            sqlx::query_scalar::<_, bool>(
                "SELECT count(*) > 1 FROM workspace_members
                 WHERE workspace_id = $1 AND seat_status = 'ACTIVE'",
            )
            .bind(workspace_id)
            .fetch_one(&mut *snapshot)
            .await?
        }
        None => false,
    };
    snapshot.commit().await?;
    let owner_is_pro = store::board_is_pro(&state.db, &board_id).await?;
    // `members` starts with the owner, so more than one means someone was invited.
    let live_collaboration = shared_workspace || members.len() > 1;
    Ok(Json(BoardDetail {
        id: row.0,
        name: row.1,
        owner_id: row.2,
        workspace_name: row.3,
        workspace_id: row.4,
        updated_at: row.5,
        created_at: row.6,
        presentation: row.7,
        revision: row.8,
        members,
        elements,
        role: role_name(access.role),
        owner_is_pro,
        live_collaboration,
        locked: access.locked,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PatchElementsInput {
    base_revision: i64,
    client_operation_id: String,
    upserts: Vec<Value>,
    deleted_ids: Vec<String>,
}

async fn patch_elements(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    request_id: Option<Extension<RequestId>>,
    AppJson(input): AppJson<PatchElementsInput>,
) -> AppResult<Json<Value>> {
    let request_id = request_id_value(request_id);
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Editor).await?;
    store::validate_client_operation_id(&input.client_operation_id)?;
    let svg_limit = if schema::contains_svg(&input.upserts) {
        schema::svg_element_limit(store::board_is_pro(&state.db, &board_id).await?)
    } else {
        schema::SVG_ELEMENT_PRO_MAX
    };
    let upserts = schema::elements_with_svg_limit(&input.upserts, "Invalid board data", svg_limit)?;
    let batch = collaboration::validate_operation(
        &input.client_operation_id,
        ElementBatch {
            upserts,
            deleted_ids: input.deleted_ids,
        },
    )?;
    let operation = store::apply_patch(
        &state.db,
        &board_id,
        &user.id,
        &input.client_operation_id,
        Some(input.base_revision),
        batch,
    )
    .await
    .map_err(|error| {
        log_sync_error(&board_id, &user.id, &request_id, &error);
        error
    })?;
    log_sync_replay(&board_id, &user.id, &request_id, operation.replayed);
    collaboration::broadcast_editor_operation(&state.collaboration, &board_id, &operation, false)
        .await;
    if !operation.replayed {
        store::maybe_create_auto_version(&state.db, &board_id, &user.id).await;
    }
    Ok(Json(json!({ "revision": operation.revision })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DocumentInput {
    base_revision: i64,
    client_operation_id: String,
    elements: Vec<Value>,
    presentation: Option<Value>,
}

async fn put_document(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    request_id: Option<Extension<RequestId>>,
    AppJson(input): AppJson<DocumentInput>,
) -> AppResult<Json<Value>> {
    let request_id = request_id_value(request_id);
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Editor).await?;
    store::validate_client_operation_id(&input.client_operation_id)?;
    let svg_limit = if schema::contains_svg(&input.elements) {
        schema::svg_element_limit(store::board_is_pro(&state.db, &board_id).await?)
    } else {
        schema::SVG_ELEMENT_PRO_MAX
    };
    let elements =
        schema::elements_with_svg_limit(&input.elements, "Invalid board data", svg_limit)?;
    if elements.len() > 5_000 {
        return Err(AppError::BadRequest(
            "Boards support at most 5000 elements.".into(),
        ));
    }
    let presentation = input
        .presentation
        .as_ref()
        .map(schema::presentation)
        .transpose()?;
    let mut tx = state.db.begin().await?;
    let current = store::lock_revision(&mut tx, &board_id).await?;
    let request = json!({
        "kind": "document",
        "elements": elements,
        "presentation": presentation,
    });
    let operation = store::replace_elements(
        &mut tx,
        &state.db,
        &board_id,
        current,
        &user.id,
        &input.client_operation_id,
        Some(input.base_revision),
        elements,
        &request,
    )
    .await
    .map_err(|error| {
        log_sync_error(&board_id, &user.id, &request_id, &error);
        error
    })?;
    if let Some(presentation) = presentation {
        sqlx::query("UPDATE boards SET presentation = $2 WHERE id = $1")
            .bind(&board_id)
            .bind(presentation)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    log_sync_replay(&board_id, &user.id, &request_id, operation.replayed);
    collaboration::broadcast_editor_operation(
        &state.collaboration,
        &board_id,
        &operation,
        input.presentation.is_some(),
    )
    .await;
    if !operation.replayed {
        store::maybe_create_auto_version(&state.db, &board_id, &user.id).await;
    }
    Ok(Json(json!({ "revision": operation.revision })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PresentationInput {
    base_revision: i64,
    client_operation_id: String,
    presentation: Value,
}

async fn patch_presentation(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    request_id: Option<Extension<RequestId>>,
    AppJson(input): AppJson<PresentationInput>,
) -> AppResult<Json<Value>> {
    let request_id = request_id_value(request_id);
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Editor).await?;
    store::validate_client_operation_id(&input.client_operation_id)?;
    let presentation = schema::presentation(&input.presentation)?;
    let operation = store::save_presentation(
        &state.db,
        &board_id,
        &user.id,
        &input.client_operation_id,
        input.base_revision,
        presentation,
    )
    .await
    .map_err(|error| {
        log_sync_error(&board_id, &user.id, &request_id, &error);
        error
    })?;
    log_sync_replay(&board_id, &user.id, &request_id, operation.replayed);
    collaboration::broadcast_editor_operation(&state.collaboration, &board_id, &operation, true)
        .await;
    if !operation.replayed {
        store::maybe_create_auto_version(&state.db, &board_id, &user.id).await;
    }
    Ok(Json(json!({ "revision": operation.revision })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVersionInput {
    label: Option<String>,
}

async fn list_versions(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Vec<Value>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let is_pro = store::board_is_pro(&state.db, &board_id).await?;
    crate::workspaces::require_feature(is_pro, crate::workspaces::Feature::VersionHistory)?;
    let cap = store::version_cap(is_pro) as i64;
    let rows = sqlx::query_as::<
        _,
        (
            String,
            Option<String>,
            String,
            i32,
            DateTime<Utc>,
            Option<String>,
        ),
    >(
        "SELECT v.id, v.label, v.source, v.element_count, v.created_at, u.name
         FROM board_versions v JOIN users u ON u.id = v.created_by_id
         WHERE v.board_id = $1
         ORDER BY v.created_at DESC LIMIT $2",
    )
    .bind(&board_id)
    .bind(cap)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(id, label, source, count, created_at, name)| {
                json!({
                    "id": id,
                    "label": label,
                    "source": source,
                    "elementCount": count,
                    "createdAt": created_at,
                    "createdByName": name,
                })
            })
            .collect(),
    ))
}

async fn create_version(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    AppJson(input): AppJson<CreateVersionInput>,
) -> AppResult<StatusCode> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Editor).await?;
    crate::workspaces::require_feature(
        store::board_is_pro(&state.db, &board_id).await?,
        crate::workspaces::Feature::VersionHistory,
    )?;
    let label = input.label.map(|label| label.trim().to_owned());
    if label
        .as_ref()
        .is_some_and(|label| label.chars().count() > 80)
    {
        return Err(AppError::BadRequest("Version name is too long.".into()));
    }
    let mut tx = state.db.begin().await?;
    store::lock_revision(&mut tx, &board_id).await?;
    let created = store::snapshot_board(
        &mut tx,
        &state.db,
        &board_id,
        &user.id,
        "manual",
        label.as_deref(),
    )
    .await?;
    tx.commit().await?;
    if created.is_none() {
        return Err(AppError::BadRequest(
            "Cannot save a version of an empty board.".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestoreVersionInput {
    base_revision: i64,
    client_operation_id: String,
}

async fn restore_version(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((board_id, version_id)): Path<(String, String)>,
    request_id: Option<Extension<RequestId>>,
    AppJson(input): AppJson<RestoreVersionInput>,
) -> AppResult<Json<Value>> {
    let request_id = request_id_value(request_id);
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Editor).await?;
    store::validate_client_operation_id(&input.client_operation_id)?;
    let is_pro = store::board_is_pro(&state.db, &board_id).await?;
    crate::workspaces::require_feature(is_pro, crate::workspaces::Feature::VersionHistory)?;
    let cap = store::version_cap(is_pro) as i64;
    let version = sqlx::query_as::<_, (sqlx::types::Json<Vec<Value>>, Option<Value>)>(
        "SELECT elements, presentation FROM board_versions
         WHERE id = $1 AND board_id = $2
           AND id IN (SELECT id FROM board_versions WHERE board_id = $2 ORDER BY created_at DESC LIMIT $3)",
    )
    .bind(&version_id)
    .bind(&board_id)
    .bind(cap)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Version not found".into()))?;
    let svg_limit = if schema::contains_svg(&version.0 .0) {
        schema::svg_element_limit(store::board_is_pro(&state.db, &board_id).await?)
    } else {
        schema::SVG_ELEMENT_PRO_MAX
    };
    let elements =
        schema::elements_with_svg_limit(&version.0 .0, "Stored version is invalid", svg_limit)?;
    let presentation = version
        .1
        .map(|value| schema::presentation(&value))
        .transpose()?;
    let mut tx = state.db.begin().await?;
    let current = store::lock_revision(&mut tx, &board_id).await?;
    let already_applied = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM board_operations
         WHERE board_id = $1 AND actor_id = $2 AND client_operation_id = $3)",
    )
    .bind(&board_id)
    .bind(&user.id)
    .bind(&input.client_operation_id)
    .fetch_one(&mut *tx)
    .await?;
    if !already_applied {
        store::snapshot_board(
            &mut tx,
            &state.db,
            &board_id,
            &user.id,
            "restore",
            Some("Before restore"),
        )
        .await?;
    }
    let request = json!({
        "kind": "restore",
        "versionId": version_id,
        "elements": elements,
        "presentation": presentation,
    });
    let operation = store::replace_elements(
        &mut tx,
        &state.db,
        &board_id,
        current,
        &user.id,
        &input.client_operation_id,
        Some(input.base_revision),
        elements,
        &request,
    )
    .await
    .map_err(|error| {
        log_sync_error(&board_id, &user.id, &request_id, &error);
        error
    })?;
    sqlx::query("UPDATE boards SET presentation = $2 WHERE id = $1")
        .bind(&board_id)
        .bind(presentation)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    log_sync_replay(&board_id, &user.id, &request_id, operation.replayed);
    collaboration::broadcast_editor_operation(&state.collaboration, &board_id, &operation, true)
        .await;
    Ok(Json(json!({
        "revision": operation.revision,
        "elements": operation.batch.upserts,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommentInput {
    body: String,
    x: f64,
    y: f64,
    parent_id: Option<String>,
    /// Ids of the people @mentioned in the body. Each must be able to see the board.
    #[serde(default)]
    mentions: Vec<String>,
}

/// Someone a comment mentions, or who can be mentioned on a board.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct MentionUser {
    id: String,
    name: Option<String>,
    image: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CommentReactionSummary {
    emoji: String,
    count: usize,
    reacted_by_me: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardComment {
    id: String,
    board_id: String,
    author_id: String,
    author_name: Option<String>,
    author_image: Option<String>,
    parent_id: Option<String>,
    body: String,
    x: f64,
    y: f64,
    resolved: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    /// The people this comment @mentions.
    mentions: Vec<MentionUser>,
    /// On a thread's root comment: someone else has commented in the thread
    /// since the current user last opened it. Always false on replies.
    unread: bool,
    can_edit: bool,
    can_resolve: bool,
    can_delete: bool,
    reactions: Vec<CommentReactionSummary>,
}

type CommentRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    f64,
    f64,
    bool,
    DateTime<Utc>,
    DateTime<Utc>,
    Option<String>,
);

const MAX_MENTIONS: usize = 20;

/// People newly @mentioned in a saved comment, for the mention email.
pub(crate) struct MentionEmails {
    pub board_id: String,
    pub board_name: String,
    pub comment_id: String,
    pub comment: String,
    pub actor_id: String,
    pub actor_name: Option<String>,
    pub recipient_ids: Vec<String>,
}

/// Emails the people a comment newly mentions, when the board's workspace has
/// mention emails turned on (off by default). It runs after the comment is
/// saved and never fails the request: problems are logged.
fn send_mention_emails(state: &AppState, mention: MentionEmails) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = queue_mention_emails(&state, mention).await {
            tracing::warn!(
                subsystem = "email",
                event = "mention_emails_failed",
                error = ?error,
                "Mention emails could not be prepared"
            );
        }
    });
}

/// Who gets a mention email: everyone mentioned except the author, and no one
/// unless the workspace turned the emails on.
fn mention_email_recipients(enabled: bool, actor_id: &str, mentioned: &[String]) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    mentioned
        .iter()
        .filter(|id| id.as_str() != actor_id)
        .cloned()
        .collect()
}

pub(crate) async fn queue_mention_emails(
    state: &AppState,
    mention: MentionEmails,
) -> AppResult<()> {
    if mention.recipient_ids.is_empty() {
        return Ok(());
    }
    let enabled = sqlx::query_scalar::<_, bool>(
        "SELECT w.mention_emails FROM boards b JOIN workspaces w ON w.id = b.workspace_id
         WHERE b.id = $1",
    )
    .bind(&mention.board_id)
    .fetch_optional(&state.db)
    .await?
    .unwrap_or(false);
    let recipients = mention_email_recipients(enabled, &mention.actor_id, &mention.recipient_ids);
    if recipients.is_empty() {
        return Ok(());
    }
    let people = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT email, name FROM users WHERE id = ANY($1)",
    )
    .bind(&recipients)
    .fetch_all(&state.db)
    .await?;
    let url = format!(
        "{}/board/{}?comment={}",
        state.config.frontend_base_url.trim_end_matches('/'),
        mention.board_id,
        mention.comment_id
    );
    let actor = mention
        .actor_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("A teammate");
    for (to, name) in people {
        let email = crate::email::comment_mention(
            &to,
            name.as_deref(),
            actor,
            &mention.board_name,
            &mention.comment,
            &url,
        );
        if let Err(error) = state.mailer.send(email).await {
            tracing::error!(
                subsystem = "email",
                event = "mention_email_failed",
                error = ?error,
                "Mention email could not be sent"
            );
        }
    }
    Ok(())
}

async fn list_comments(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Vec<BoardComment>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let access =
        authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let rows = sqlx::query_as::<_, CommentRow>(
        "SELECT c.id, c.board_id, c.author_id, u.name, c.parent_id, c.body,
                c.x, c.y, c.resolved, c.created_at, c.updated_at, u.image
         FROM board_comments c JOIN users u ON u.id = c.author_id
         WHERE c.board_id = $1 ORDER BY c.created_at ASC",
    )
    .bind(&board_id)
    .fetch_all(&state.db)
    .await?;
    let mut mentions = comment_mentions_for_board(&state.db, &board_id).await?;
    // Threads with a comment from someone else newer than the user's last read.
    let unread: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT root.id
         FROM board_comments root
         LEFT JOIN comment_thread_reads r ON r.thread_id = root.id AND r.user_id = $2
         WHERE root.board_id = $1 AND root.parent_id IS NULL
           AND EXISTS (
               SELECT 1 FROM board_comments c
               WHERE (c.id = root.id OR c.parent_id = root.id)
                 AND c.author_id <> $2
                 AND c.created_at > COALESCE(r.read_at, '-infinity'::timestamptz)
           )",
    )
    .bind(&board_id)
    .bind(&user.id)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .collect();
    let reaction_rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT r.comment_id, r.emoji, r.user_id FROM comment_reactions r
         JOIN board_comments c ON c.id = r.comment_id WHERE c.board_id = $1",
    )
    .bind(&board_id)
    .fetch_all(&state.db)
    .await?;
    let mut reaction_map: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
    for (comment_id, emoji, user_id) in reaction_rows {
        reaction_map
            .entry(comment_id)
            .or_default()
            .entry(emoji)
            .or_default()
            .push(user_id);
    }
    Ok(Json(
        rows.into_iter()
            .map(|row| {
                let reactions = reaction_map.remove(&row.0).unwrap_or_default();
                let comment_mentions = mentions.remove(&row.0).unwrap_or_default();
                let is_unread = unread.contains(&row.0);
                let mut comment = comment_from_row(row, access.role, &user.id, reactions);
                comment.mentions = comment_mentions;
                comment.unread = is_unread;
                comment
            })
            .collect(),
    ))
}

async fn create_comment(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    AppJson(input): AppJson<CommentInput>,
) -> AppResult<Json<BoardComment>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let access =
        authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let body = validate_comment_body(input.body)?;
    if !input.x.is_finite() || !input.y.is_finite() {
        return Err(AppError::BadRequest("Invalid comment position.".into()));
    }
    let mut tx = state.db.begin().await?;
    let mentioned = validate_mentions(&mut tx, &board_id, input.mentions).await?;
    let mut recipient_candidates = vec![access.owner_id.clone()];
    if let Some(parent_id) = &input.parent_id {
        let parent = sqlx::query_as::<_, (Option<String>, String)>(
            "SELECT parent_id, board_id FROM board_comments WHERE id = $1",
        )
        .bind(parent_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound("Comment thread not found".into()))?;
        if parent.1 != board_id || parent.0.is_some() {
            return Err(AppError::NotFound("Comment thread not found".into()));
        }
        recipient_candidates = sqlx::query_scalar(
            "SELECT DISTINCT author_id FROM board_comments
             WHERE id=$1 OR parent_id=$1 ORDER BY author_id",
        )
        .bind(parent_id)
        .fetch_all(&mut *tx)
        .await?;
    }
    let board_name = sqlx::query_scalar::<_, String>("SELECT name FROM boards WHERE id=$1")
        .bind(&board_id)
        .fetch_one(&mut *tx)
        .await?;
    let mention_board_name = board_name.clone();
    let id = cuid2::create_id();
    let row = sqlx::query_as::<_, CommentRow>(
        "WITH inserted AS (
            INSERT INTO board_comments (id, board_id, author_id, parent_id, body, x, y)
            VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *
         )
         SELECT c.id, c.board_id, c.author_id, u.name, c.parent_id, c.body,
                c.x, c.y, c.resolved, c.created_at, c.updated_at, u.image
         FROM inserted c JOIN users u ON u.id = c.author_id",
    )
    .bind(&id)
    .bind(&board_id)
    .bind(&user.id)
    .bind(&input.parent_id)
    .bind(body)
    .bind(input.x)
    .bind(input.y)
    .fetch_one(&mut *tx)
    .await?;
    activity::record_ongoing(
        &mut tx,
        &board_id,
        &user.id,
        activity::OngoingEvent::Commented,
    )
    .await?;
    let mention_users = save_mentions(&mut tx, &row.0, &mentioned).await?;
    // The author has read their own thread.
    let thread_id = input.parent_id.clone().unwrap_or_else(|| row.0.clone());
    mark_read(&mut tx, &thread_id, &user.id).await?;
    // People who are mentioned get a mention notification instead.
    recipient_candidates.retain(|id| !mentioned.contains(id));
    let recipients =
        notifications::eligible_board_recipients(&mut tx, &board_id, &recipient_candidates).await?;
    notifications::write(
        &mut tx,
        NewNotification {
            actor_id: user.id.clone(),
            actor_name: row.3.clone(),
            recipient_ids: mentioned.clone(),
            notification_type: NotificationType::CommentMention,
            event_key: format!("mention:{}", row.0),
            board_id: Some(board_id.clone()),
            workspace_id: None,
            comment_id: Some(row.0.clone()),
            resource_name: board_name.clone(),
            role: None,
        },
    )
    .await?;
    notifications::write(
        &mut tx,
        NewNotification {
            actor_id: user.id.clone(),
            actor_name: row.3.clone(),
            recipient_ids: recipients,
            notification_type: if input.parent_id.is_some() {
                NotificationType::CommentReply
            } else {
                NotificationType::BoardComment
            },
            event_key: format!("comment:{}", row.0),
            board_id: Some(board_id),
            workspace_id: None,
            comment_id: Some(row.0.clone()),
            resource_name: board_name,
            role: None,
        },
    )
    .await?;
    tx.commit().await?;
    collaboration::broadcast_comments_changed(
        &state.collaboration,
        &row.1,
        &user.id,
        &row.0,
        "created",
    )
    .await;
    send_mention_emails(
        &state,
        MentionEmails {
            board_id: row.1.clone(),
            board_name: mention_board_name,
            comment_id: row.0.clone(),
            comment: row.5.clone(),
            actor_id: user.id.clone(),
            actor_name: row.3.clone(),
            recipient_ids: mentioned,
        },
    );
    let mut comment = comment_from_row(row, access.role, &user.id, HashMap::new());
    comment.mentions = mention_users;
    Ok(Json(comment))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateCommentInput {
    body: Option<String>,
    resolved: Option<bool>,
    /// With `body`: everyone the edited body mentions. Newly added people are notified.
    mentions: Option<Vec<String>>,
}

async fn update_comment(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((board_id, comment_id)): Path<(String, String)>,
    AppJson(input): AppJson<UpdateCommentInput>,
) -> AppResult<Json<BoardComment>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let access =
        authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    if input.mentions.is_some() && input.body.is_none() {
        return Err(AppError::BadRequest(
            "Mentions can only change with the comment text.".into(),
        ));
    }
    if input.body.is_none() && input.resolved.is_none() {
        return Err(AppError::BadRequest("No comment changes supplied.".into()));
    }
    let existing = sqlx::query_as::<_, (String, bool)>(
        "SELECT author_id, resolved FROM board_comments WHERE id = $1 AND board_id = $2",
    )
    .bind(&comment_id)
    .bind(&board_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Comment not found".into()))?;
    if input.body.is_some() && existing.0 != user.id {
        return Err(AppError::Forbidden(
            "You can only edit your own comments.".into(),
        ));
    }
    if input.resolved.is_some() && existing.0 != user.id && access.role < BoardRole::Editor {
        return Err(AppError::Forbidden(
            "You do not have permission to resolve that.".into(),
        ));
    }
    let body = input.body.map(validate_comment_body).transpose()?;
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, CommentRow>(
        "UPDATE board_comments SET
            body = COALESCE($3, body),
            resolved = COALESCE($4, resolved),
            updated_at = now()
         WHERE id = $1 AND board_id = $2
         RETURNING id, board_id, author_id,
            (SELECT name FROM users WHERE id = author_id), parent_id, body,
            x, y, resolved, created_at, updated_at,
            (SELECT image FROM users WHERE id = author_id)",
    )
    .bind(&comment_id)
    .bind(&board_id)
    .bind(body)
    .bind(input.resolved)
    .fetch_one(&mut *tx)
    .await?;
    let mut newly_mentioned: Option<(Vec<String>, String)> = None;
    if let Some(next) = input.mentions {
        let mentioned = validate_mentions(&mut tx, &board_id, next).await?;
        let previous: Vec<String> =
            sqlx::query_scalar("SELECT user_id FROM comment_mentions WHERE comment_id = $1")
                .bind(&comment_id)
                .fetch_all(&mut *tx)
                .await?;
        sqlx::query("DELETE FROM comment_mentions WHERE comment_id = $1")
            .bind(&comment_id)
            .execute(&mut *tx)
            .await?;
        save_mentions(&mut tx, &comment_id, &mentioned).await?;
        let added: Vec<String> = mentioned
            .into_iter()
            .filter(|id| !previous.contains(id))
            .collect();
        let board_name = sqlx::query_scalar::<_, String>("SELECT name FROM boards WHERE id=$1")
            .bind(&board_id)
            .fetch_one(&mut *tx)
            .await?;
        newly_mentioned = Some((added.clone(), board_name.clone()));
        notifications::write(
            &mut tx,
            NewNotification {
                actor_id: user.id.clone(),
                actor_name: row.3.clone(),
                recipient_ids: added,
                notification_type: NotificationType::CommentMention,
                event_key: format!("mention:{comment_id}"),
                board_id: Some(board_id.clone()),
                workspace_id: None,
                comment_id: Some(comment_id.clone()),
                resource_name: board_name,
                role: None,
            },
        )
        .await?;
    }
    let mentions: Vec<MentionUser> = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
        "SELECT u.id, u.name, u.image FROM comment_mentions m JOIN users u ON u.id = m.user_id
         WHERE m.comment_id = $1 ORDER BY u.name, u.id",
    )
    .bind(&comment_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(id, name, image)| MentionUser { id, name, image })
    .collect();
    tx.commit().await?;
    collaboration::broadcast_comments_changed(
        &state.collaboration,
        &board_id,
        &user.id,
        &comment_id,
        "updated",
    )
    .await;
    if let Some((recipient_ids, board_name)) = newly_mentioned {
        send_mention_emails(
            &state,
            MentionEmails {
                board_id: board_id.clone(),
                board_name,
                comment_id: comment_id.clone(),
                comment: row.5.clone(),
                actor_id: user.id.clone(),
                actor_name: row.3.clone(),
                recipient_ids,
            },
        );
    }
    let mut comment = comment_from_row(row, access.role, &user.id, HashMap::new());
    comment.mentions = mentions;
    Ok(Json(comment))
}

/// Marks a thread as read by the current user, up to now.
async fn mark_thread_read(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((board_id, comment_id)): Path<(String, String)>,
) -> AppResult<StatusCode> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role_even_if_locked(&state.db, &board_id, &user.id, BoardRole::Viewer)
        .await?;
    let mut tx = state.db.begin().await?;
    let root = sqlx::query_scalar::<_, Option<String>>(
        "SELECT parent_id FROM board_comments WHERE id = $1 AND board_id = $2",
    )
    .bind(&comment_id)
    .bind(&board_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Comment not found".into()))?;
    let thread_id = root.unwrap_or(comment_id);
    mark_read(&mut tx, &thread_id, &user.id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Everyone who can see the board, and so can be @mentioned on it: the owner,
/// people it is shared with, and the workspace's active members.
async fn list_mentionable_users(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Vec<MentionUser>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let users = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
        "SELECT u.id, u.name, u.image
         FROM users u
         JOIN boards b ON b.id = $1
         WHERE u.id = b.owner_id
            OR EXISTS (
                SELECT 1 FROM board_members bm
                WHERE bm.board_id = b.id AND bm.user_id = u.id
            )
            OR EXISTS (
                SELECT 1 FROM workspace_members wm
                WHERE wm.workspace_id = b.workspace_id
                  AND wm.user_id = u.id
                  AND wm.seat_status = 'ACTIVE'
            )
         ORDER BY lower(COALESCE(u.name, '')), u.id
         LIMIT 500",
    )
    .bind(&board_id)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .map(|(id, name, image)| MentionUser { id, name, image })
    .collect();
    Ok(Json(users))
}

async fn mark_read(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    thread_id: &str,
    user_id: &str,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO comment_thread_reads (thread_id, user_id, read_at) VALUES ($1, $2, now())
         ON CONFLICT (thread_id, user_id) DO UPDATE SET read_at = now()",
    )
    .bind(thread_id)
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Dedupes the mentioned ids and checks each person can see the board.
async fn validate_mentions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    board_id: &str,
    ids: Vec<String>,
) -> AppResult<Vec<String>> {
    let mut unique: Vec<String> = Vec::new();
    for id in ids {
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    if unique.len() > MAX_MENTIONS {
        return Err(AppError::BadRequest(format!(
            "A comment can mention at most {MAX_MENTIONS} people."
        )));
    }
    let eligible = notifications::eligible_board_recipients(tx, board_id, &unique).await?;
    if eligible.len() != unique.len() {
        return Err(AppError::BadRequest(
            "You can only mention people who can see this board.".into(),
        ));
    }
    Ok(unique)
}

async fn save_mentions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    comment_id: &str,
    mentioned: &[String],
) -> AppResult<Vec<MentionUser>> {
    if mentioned.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query(
        "INSERT INTO comment_mentions (comment_id, user_id)
         SELECT $1, unnest($2::text[]) ON CONFLICT DO NOTHING",
    )
    .bind(comment_id)
    .bind(mentioned)
    .execute(&mut **tx)
    .await?;
    Ok(
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT id, name, image FROM users WHERE id = ANY($1) ORDER BY name, id",
        )
        .bind(mentioned)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|(id, name, image)| MentionUser { id, name, image })
        .collect(),
    )
}

async fn comment_mentions_for_board(
    db: &sqlx::PgPool,
    board_id: &str,
) -> AppResult<HashMap<String, Vec<MentionUser>>> {
    let rows = sqlx::query_as::<_, (String, String, Option<String>, Option<String>)>(
        "SELECT m.comment_id, u.id, u.name, u.image
         FROM comment_mentions m
         JOIN board_comments c ON c.id = m.comment_id
         JOIN users u ON u.id = m.user_id
         WHERE c.board_id = $1
         ORDER BY u.name, u.id",
    )
    .bind(board_id)
    .fetch_all(db)
    .await?;
    let mut map: HashMap<String, Vec<MentionUser>> = HashMap::new();
    for (comment_id, id, name, image) in rows {
        map.entry(comment_id)
            .or_default()
            .push(MentionUser { id, name, image });
    }
    Ok(map)
}

async fn delete_comment(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((board_id, comment_id)): Path<(String, String)>,
) -> AppResult<StatusCode> {
    let user = session::require_current_user(&cookies, &state).await?;
    let access =
        authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let author_id = sqlx::query_scalar::<_, String>(
        "SELECT author_id FROM board_comments WHERE id = $1 AND board_id = $2",
    )
    .bind(&comment_id)
    .bind(&board_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Comment not found".into()))?;
    if author_id != user.id && access.role != BoardRole::Owner {
        return Err(AppError::Forbidden(
            "You do not have permission to delete that.".into(),
        ));
    }
    sqlx::query("DELETE FROM board_comments WHERE id = $1")
        .bind(&comment_id)
        .execute(&state.db)
        .await?;
    collaboration::broadcast_comments_changed(
        &state.collaboration,
        &board_id,
        &user.id,
        &comment_id,
        "deleted",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReactionInput {
    emoji: String,
}

async fn toggle_reaction(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((board_id, comment_id)): Path<(String, String)>,
    AppJson(input): AppJson<ReactionInput>,
) -> AppResult<Json<Vec<CommentReactionSummary>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    if !COMMENT_EMOJIS.contains(&input.emoji.as_str()) {
        return Err(AppError::BadRequest("Invalid reaction.".into()));
    }
    let mut tx = state.db.begin().await?;
    let comment = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT c.author_id, b.name, actor.name
         FROM board_comments c
         JOIN boards b ON b.id = c.board_id
         JOIN users actor ON actor.id = $3
         WHERE c.id = $1 AND c.board_id = $2
         FOR UPDATE OF c",
    )
    .bind(&comment_id)
    .bind(&board_id)
    .bind(&user.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Comment not found".into()))?;
    let reaction_id = sqlx::query_scalar::<_, String>(
        "INSERT INTO comment_reactions (id, comment_id, user_id, emoji)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (comment_id, user_id, emoji) DO NOTHING
         RETURNING id",
    )
    .bind(cuid2::create_id())
    .bind(&comment_id)
    .bind(&user.id)
    .bind(&input.emoji)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(reaction_id) = reaction_id {
        let recipients =
            notifications::eligible_board_recipients(&mut tx, &board_id, &[comment.0.clone()])
                .await?;
        notifications::write(
            &mut tx,
            NewNotification {
                actor_id: user.id.clone(),
                actor_name: comment.2,
                recipient_ids: recipients,
                notification_type: NotificationType::CommentReaction,
                event_key: format!("comment-reaction:{reaction_id}"),
                board_id: Some(board_id.clone()),
                workspace_id: None,
                comment_id: Some(comment_id.clone()),
                resource_name: comment.1,
                role: None,
            },
        )
        .await?;
    } else {
        sqlx::query(
            "DELETE FROM comment_reactions WHERE comment_id=$1 AND user_id=$2 AND emoji=$3",
        )
        .bind(&comment_id)
        .bind(&user.id)
        .bind(&input.emoji)
        .execute(&mut *tx)
        .await?;
    }
    let reactions = sqlx::query_as::<_, (String, String)>(
        "SELECT emoji, user_id FROM comment_reactions WHERE comment_id=$1",
    )
    .bind(&comment_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut summary: HashMap<String, (usize, bool)> = HashMap::new();
    for (emoji, user_id) in reactions {
        let entry = summary.entry(emoji).or_default();
        entry.0 += 1;
        entry.1 |= user_id == user.id;
    }
    let summary = Json(
        summary
            .into_iter()
            .map(|(emoji, (count, reacted_by_me))| CommentReactionSummary {
                emoji,
                count,
                reacted_by_me,
            })
            .collect(),
    );
    tx.commit().await?;
    collaboration::broadcast_comments_changed(
        &state.collaboration,
        &board_id,
        &user.id,
        &comment_id,
        "reacted",
    )
    .await;
    Ok(summary)
}

fn comment_from_row(
    row: CommentRow,
    role: BoardRole,
    user_id: &str,
    reactions: HashMap<String, Vec<String>>,
) -> BoardComment {
    let author_id = row.2;
    let can_edit = author_id == user_id;
    BoardComment {
        id: row.0,
        board_id: row.1,
        author_id: author_id.clone(),
        author_name: row.3,
        author_image: row.11,
        parent_id: row.4,
        body: row.5,
        x: row.6,
        y: row.7,
        resolved: row.8,
        created_at: row.9,
        updated_at: row.10,
        mentions: Vec::new(),
        unread: false,
        can_edit,
        can_resolve: can_edit || role >= BoardRole::Editor,
        can_delete: can_edit || role == BoardRole::Owner,
        reactions: reactions
            .into_iter()
            .map(|(emoji, users)| CommentReactionSummary {
                emoji,
                count: users.len(),
                reacted_by_me: users.iter().any(|id| id == user_id),
            })
            .collect(),
    }
}

fn validate_comment_body(body: String) -> AppResult<String> {
    let body = body.trim().to_owned();
    if body.is_empty() || body.chars().count() > 2_000 {
        return Err(AppError::BadRequest(
            "Comment must contain 1 to 2000 characters.".into(),
        ));
    }
    Ok(body)
}

fn role_name(role: BoardRole) -> &'static str {
    match role {
        BoardRole::Owner => "OWNER",
        BoardRole::Editor => "EDITOR",
        BoardRole::Viewer => "VIEWER",
    }
}

#[cfg(test)]
#[path = "editor_tests.rs"]
mod tests;

#[cfg(test)]
mod mention_email_tests {
    use super::mention_email_recipients;

    #[test]
    fn nobody_is_emailed_until_the_workspace_turns_it_on() {
        let mentioned = vec!["ana".to_owned(), "sam".to_owned()];
        assert!(mention_email_recipients(false, "ana", &mentioned).is_empty());
        assert_eq!(
            mention_email_recipients(true, "ana", &mentioned),
            vec!["sam"]
        );
        assert!(mention_email_recipients(true, "ana", &["ana".to_owned()]).is_empty());
    }
}
