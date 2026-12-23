use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use tower_cookies::Cookies;
use validator::ValidateEmail;

use crate::{
    auth::session,
    authz::{self, BoardRole},
    billing::{self, limits::FREE_MAX_BOARD_MEMBERS},
    error::{AppError, AppResult},
    extract::AppJson,
    routes::notifications::{self, NewNotification, NotificationType},
    state::AppState,
    workspaces::{
        activity::{self, BoardEvent},
        context::WorkspaceContext,
    },
};

const TEMPLATES_CACHE_TTL_SECONDS: u64 = 24 * 60 * 60;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/dashboard", get(dashboard))
        .route("/api/boards", get(list_boards).post(create_board))
        .route(
            "/api/boards/{id}",
            get(get_board).patch(rename_board).delete(delete_board),
        )
        .route(
            "/api/boards/{id}/favorite",
            put(favorite_board).delete(unfavorite_board),
        )
        .route("/api/boards/{id}/duplicate", post(duplicate_board))
        .route("/api/boards/{id}/template", post(save_template))
        .route("/api/trash/{id}/restore", post(restore_board))
        .route(
            "/api/trash/{id}",
            axum::routing::delete(permanently_delete_board),
        )
        .route(
            "/api/collections",
            get(list_private_collections).post(create_private_collection),
        )
        .route(
            "/api/collections/{id}",
            axum::routing::delete(delete_private_collection),
        )
        .route(
            "/api/collections/{collection_id}/boards/{board_id}",
            put(add_board_to_collection).delete(remove_board_from_collection),
        )
        .route(
            "/api/boards/{id}/members",
            get(board_members).post(add_board_member),
        )
        .route(
            "/api/boards/{id}/members/{member_id}",
            axum::routing::patch(update_board_member).delete(remove_board_member),
        )
        .route("/api/templates", get(list_templates).post(import_template))
        .route(
            "/api/templates/{id}",
            axum::routing::delete(delete_template),
        )
}

#[derive(Debug, Deserialize, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct BoardSummary {
    id: String,
    name: String,
    owner_id: String,
    owner_name: Option<String>,
    workspace_id: Option<String>,
    role: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    element_count: i64,
    is_favorite: bool,
    #[serde(default)]
    locked: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    is_pro: bool,
    owned_boards: i64,
    max_owned_boards: Option<i64>,
    can_create_board: bool,
    can_save_templates: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DashboardCounts {
    favorites: i64,
    trash: i64,
}

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
struct PrivateCollectionSummary {
    id: String,
    name: String,
    board_count: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActiveWorkspace {
    #[serde(flatten)]
    workspace: crate::workspaces::Workspace,
    role: crate::workspaces::WorkspaceRole,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DashboardResponse {
    capabilities: Capabilities,
    active_workspace: ActiveWorkspace,
    workspaces: Vec<crate::routes::workspaces::WorkspaceListItem>,
    counts: DashboardCounts,
}

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    id: String,
    user_id: String,
    name: Option<String>,
    email: String,
    image: Option<String>,
    role: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Template {
    id: String,
    name: String,
    description: Option<String>,
    category: String,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    builtin: bool,
    #[serde(default, skip_serializing)]
    elements: Vec<Value>,
    #[serde(default)]
    preview_elements: Vec<Value>,
    #[serde(default)]
    element_count: usize,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    workspace_name: Option<String>,
    #[serde(default)]
    can_delete: bool,
}

#[derive(Deserialize, Serialize)]
struct Items<T> {
    items: Vec<T>,
}

async fn invalidate_template_cache(cache: &crate::cache::RedisCache, user_id: &str) {
    let cache_key = template_cache_key(user_id, "");
    if let Err(error) = cache.delete(&cache_key).await {
        tracing::warn!(
            subsystem = "cache",
            event = "redis_cache_invalidation_failed",
            cache = "user_templates",
            %error,
            "Saved-template cache will expire by TTL"
        );
    }
}

pub(crate) fn template_cache_key(user_id: &str, workspace_context: &str) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:saved-templates:{user_id}:{workspace_context}",
        crate::request_logging::app_environment()
    )
}

pub(crate) fn owned_boards_first_page_cache_key(user_id: &str) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:owned-boards:first-page:{user_id}",
        crate::request_logging::app_environment()
    )
}

pub(crate) fn dashboard_counts_cache_key(user_id: &str) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:dashboard-counts:{user_id}",
        crate::request_logging::app_environment()
    )
}

pub(crate) async fn invalidate_dashboard_counts_cache(
    cache: &crate::cache::RedisCache,
    user_id: &str,
) {
    let cache_key = dashboard_counts_cache_key(user_id);
    if let Err(error) = cache.delete(&cache_key).await {
        tracing::warn!(
            subsystem = "cache",
            event = "redis_cache_invalidation_failed",
            cache = "dashboard_counts",
            %error,
            "Dashboard counts cache will expire by TTL"
        );
    }
}

async fn invalidate_owned_boards_first_page_cache(cache: &crate::cache::RedisCache, user_id: &str) {
    let cache_key = owned_boards_first_page_cache_key(user_id);
    if let Err(error) = cache.delete(&cache_key).await {
        tracing::warn!(
            subsystem = "cache",
            event = "redis_cache_invalidation_failed",
            cache = "owned_boards_first_page",
            %error,
            "Owned-board list cache will expire by TTL"
        );
    }
    invalidate_dashboard_counts_cache(cache, user_id).await;
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardPage {
    items: Vec<BoardSummary>,
    next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoardCursor {
    #[serde(default = "default_board_cursor_sort")]
    sort_by: String,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    name: Option<String>,
    id: String,
}

fn default_board_cursor_sort() -> String {
    "updated".into()
}

impl BoardCursor {
    fn decode(value: &str) -> AppResult<Self> {
        let invalid = || AppError::BadRequest("Invalid board cursor.".into());
        if value.is_empty() || value.len() > 1024 {
            return Err(invalid());
        }
        let bytes = URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let valid_sort_key = match cursor.sort_by.as_str() {
            "updated" => cursor.updated_at.is_some_and(|updated_at| {
                updated_at.timestamp() >= 0 && updated_at.timestamp() <= 253402300799
            }),
            "name" => cursor
                .name
                .as_deref()
                .is_some_and(|name| !name.is_empty() && !name.chars().any(char::is_control)),
            _ => false,
        };
        if cursor.id.is_empty()
            || cursor.id.len() > 128
            || cursor.id.chars().any(char::is_control)
            || !valid_sort_key
        {
            return Err(invalid());
        }
        Ok(cursor)
    }

    fn encode(board: &BoardSummary, sort_by: &str) -> String {
        URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Self {
                sort_by: sort_by.into(),
                updated_at: (sort_by == "updated").then_some(board.updated_at),
                name: (sort_by == "name").then(|| board.name.clone()),
                id: board.id.clone(),
            })
            .expect("board cursor serializes"),
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoardInput {
    name: Option<String>,
    workspace_id: Option<String>,
    template_id: Option<String>,
    /// Starting elements. The UI ships the built-in templates and sends their
    /// elements here; they are validated like any canvas write and get fresh
    /// ids.
    elements: Option<Vec<Value>>,
}

/// Checks starting elements a client sends with a new board: no images
/// (they reference uploaded assets, which belong in the editor's upload
/// flow), the plan's SVG cap, and the canvas element schema.
async fn client_board_elements(
    state: &AppState,
    user_id: &str,
    elements: Vec<Value>,
) -> AppResult<Vec<Value>> {
    if elements.iter().any(|element| element["type"] == "image") {
        return Err(AppError::BadRequest(
            "Images can't be included when creating a board. Add them in the editor.".into(),
        ));
    }
    let svg_limit = if crate::editor::schema::contains_svg(&elements) {
        crate::editor::schema::svg_element_limit(is_pro(&state.db, user_id).await?)
    } else {
        crate::editor::schema::SVG_ELEMENT_PRO_MAX
    };
    crate::editor::schema::elements_with_svg_limit(&elements, "Invalid board data", svg_limit)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameInput {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateCollectionInput {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BoardQuery {
    scope: Option<String>,
    sort_by: Option<String>,
    workspace_id: Option<String>,
    collection_id: Option<String>,
    q: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberInput {
    email: String,
    role: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleInput {
    role: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateInput {
    name: String,
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportTemplateInput {
    name: String,
    description: Option<String>,
    elements: Vec<Value>,
}

fn template_description(value: Option<String>) -> AppResult<Option<String>> {
    let value = value.map(|d| d.trim().to_owned()).filter(|d| !d.is_empty());
    if value.as_ref().is_some_and(|d| d.chars().count() > 200) {
        return Err(AppError::BadRequest(
            "Description must contain at most 200 characters.".into(),
        ));
    }
    Ok(value)
}

pub(crate) fn validate_template_elements(elements: &[Value]) -> AppResult<()> {
    if elements.len() > 5_000 {
        return Err(AppError::BadRequest(
            "Templates support at most 5000 elements.".into(),
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for chunk in elements.chunks(500) {
        super::collaboration::validate_operation(
            "template",
            super::collaboration::ElementBatch {
                upserts: chunk.to_vec(),
                deleted_ids: vec![],
            },
        )?;
        for element in chunk {
            if !ids.insert(element["id"].as_str().unwrap()) {
                return Err(AppError::BadRequest(
                    "Template contains duplicate element IDs.".into(),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn id() -> String {
    cuid2::create_id()
}

pub(crate) fn name(value: &str, max: usize) -> AppResult<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max {
        return Err(AppError::BadRequest(format!(
            "Name must contain 1 to {max} characters."
        )));
    }
    Ok(value.to_owned())
}

fn member_role(value: &str, workspace: bool) -> AppResult<&str> {
    if (workspace && matches!(value, "ADMIN" | "MEMBER"))
        || (!workspace && matches!(value, "EDITOR" | "VIEWER"))
    {
        Ok(value)
    } else {
        Err(AppError::BadRequest(
            "Invalid member role. OWNER cannot be assigned.".into(),
        ))
    }
}

/// Whether the user's active workspace is on Pro. Plans belong to
/// workspaces; personal features (saved templates) follow the
/// workspace the user is working in.
async fn is_pro(db: &PgPool, user_id: &str) -> AppResult<bool> {
    match crate::workspaces::onboarding::resolve_active_workspace(db, user_id).await {
        Ok(workspace) => Ok(workspace.is_pro()),
        // No workspace yet: nothing Pro to offer.
        Err(AppError::Coded {
            code: "WORKSPACE_REQUIRED",
            ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) async fn workspace_role(
    db: &PgPool,
    workspace_id: &str,
    user_id: &str,
    min: &str,
) -> AppResult<String> {
    let min = crate::workspaces::WorkspaceRole::parse(min)
        .unwrap_or(crate::workspaces::WorkspaceRole::Owner);
    Ok(
        crate::workspaces::require_member(db, workspace_id, user_id, min)
            .await?
            .as_str()
            .to_string(),
    )
}

async fn lock_resource(
    tx: &mut Transaction<'_, Postgres>,
    resource: &str,
    resource_id: &str,
) -> AppResult<()> {
    let sql = match resource {
        "boards" => "SELECT id FROM boards WHERE id=$1 FOR UPDATE",
        "workspaces" => "SELECT id FROM workspaces WHERE id=$1 FOR UPDATE",
        _ => unreachable!(),
    };
    sqlx::query_scalar::<_, String>(sql)
        .bind(resource_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| AppError::NotFound("Resource not found".into()))?;
    Ok(())
}

async fn dashboard(
    State(state): State<AppState>,
    ctx: WorkspaceContext,
) -> AppResult<Json<DashboardResponse>> {
    let user = &ctx.user;
    let pro = ctx.is_pro();
    let workspace_id = ctx.workspace.id.clone();
    let (board_count, favorites, trash): (i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM boards WHERE workspace_id=$2 AND deleted_at IS NULL),
            (SELECT count(DISTINCT b.id)
             FROM board_favorites favorite
             JOIN boards b ON b.id=favorite.board_id
             LEFT JOIN board_members m ON m.board_id=b.id AND m.user_id=$1
             LEFT JOIN workspace_members wm ON wm.workspace_id=b.workspace_id AND wm.user_id=$1
                  AND wm.seat_status='ACTIVE'
             WHERE favorite.user_id=$1 AND b.deleted_at IS NULL
               AND (b.owner_id=$1 OR m.id IS NOT NULL OR wm.user_id IS NOT NULL)),
            (SELECT count(*) FROM boards b WHERE b.owner_id=$1 AND b.workspace_id=$2 AND b.deleted_at IS NOT NULL)",
    )
    .bind(&user.id)
    .bind(&workspace_id)
    .fetch_one(&state.db)
    .await?;
    let can_create_board = ctx.role >= crate::workspaces::WorkspaceRole::Member
        && (pro || board_count < crate::workspaces::FREE_MAX_BOARDS);
    let workspaces = crate::routes::workspaces::workspace_items(&state, &user.id).await?;
    Ok(Json(DashboardResponse {
        capabilities: Capabilities {
            is_pro: pro,
            owned_boards: board_count,
            max_owned_boards: (!pro).then_some(crate::workspaces::FREE_MAX_BOARDS),
            can_create_board,
            can_save_templates: pro,
        },
        active_workspace: ActiveWorkspace {
            role: ctx.role,
            workspace: ctx.workspace,
        },
        workspaces,
        counts: DashboardCounts { favorites, trash },
    }))
}

const BOARD_SELECT: &str = "SELECT b.id,b.name,b.owner_id,owner.name AS owner_name,b.workspace_id,b.created_at,b.updated_at,
    CASE WHEN b.owner_id=$1 THEN 'OWNER'
         WHEN m.role::text='EDITOR' OR wm.role::text IN ('OWNER','ADMIN','MEMBER') THEN 'EDITOR'
         ELSE 'VIEWER' END AS role,
    (SELECT count(*) FROM board_elements e WHERE e.board_id=b.id) AS element_count,
    (favorite.board_id IS NOT NULL) AS is_favorite,
    b.is_locked AS locked
    FROM boards b JOIN users owner ON owner.id=b.owner_id
    LEFT JOIN board_members m ON m.board_id=b.id AND m.user_id=$1
    LEFT JOIN workspace_members wm ON wm.workspace_id=b.workspace_id AND wm.user_id=$1 AND wm.seat_status='ACTIVE'
    LEFT JOIN board_favorites favorite ON favorite.board_id=b.id AND favorite.user_id=$1
    LEFT JOIN private_collection_boards cboard ON cboard.board_id=b.id AND cboard.owner_id=$1";

async fn board_summary(db: &PgPool, board_id: &str, user_id: &str) -> AppResult<BoardSummary> {
    authz::require_board_role(db, board_id, user_id, BoardRole::Viewer).await?;
    Ok(sqlx::query_as(&format!("{BOARD_SELECT} WHERE b.id=$2"))
        .bind(user_id)
        .bind(board_id)
        .fetch_one(db)
        .await?)
}

async fn list_boards(
    State(state): State<AppState>,
    cookies: Cookies,
    headers: axum::http::HeaderMap,
    query: Result<Query<BoardQuery>, axum::extract::rejection::QueryRejection>,
) -> AppResult<Json<BoardPage>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let Query(query) =
        query.map_err(|_| AppError::BadRequest("Invalid query parameters.".into()))?;
    let limit = query.limit.unwrap_or(12);
    if !(1..=100).contains(&limit) {
        return Err(AppError::BadRequest(
            "limit must be between 1 and 100.".into(),
        ));
    }
    let cursor = query
        .cursor
        .as_deref()
        .map(BoardCursor::decode)
        .transpose()?;
    let scope = query.scope.as_deref().unwrap_or("owned");
    if !matches!(scope, "owned" | "shared" | "favorites" | "trash") {
        return Err(AppError::BadRequest(
            "scope must be owned, shared, favorites, or trash.".into(),
        ));
    }
    let sort_by = query.sort_by.as_deref().unwrap_or("updated");
    if !matches!(sort_by, "updated" | "name") {
        return Err(AppError::BadRequest(
            "sortBy must be updated or name.".into(),
        ));
    }
    if cursor
        .as_ref()
        .is_some_and(|cursor| cursor.sort_by != sort_by)
    {
        return Err(AppError::BadRequest("Invalid board cursor.".into()));
    }
    if query.q.as_ref().is_some_and(|q| q.chars().count() > 200) {
        return Err(AppError::BadRequest(
            "Search must contain at most 200 characters.".into(),
        ));
    }
    // Boards are listed in a workspace: the one asked for, else the header's,
    // else the user's active workspace.
    let requested = query
        .workspace_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get(crate::workspaces::context::WORKSPACE_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let ctx = WorkspaceContext::resolve(&state, user, requested.as_deref()).await?;
    let user = &ctx.user;
    let workspace = ctx.workspace.id.as_str();
    let collection_id = query.collection_id.as_deref().filter(|s| !s.is_empty());
    if collection_id.is_some() && scope != "owned" {
        return Err(AppError::BadRequest(
            "Private collections can only filter owned boards.".into(),
        ));
    }
    if let Some(collection_id) = collection_id {
        require_collections_pro(ctx.is_pro())?;
        if owned_collection_workspace(&state.db, collection_id, &user.id).await? != workspace {
            return Err(AppError::NotFound("Collection not found".into()));
        }
    }
    let condition = match scope {
        // Shared directly with the user, outside workspaces they belong to.
        "shared" => "b.deleted_at IS NULL AND b.owner_id<>$1 AND m.id IS NOT NULL AND wm.user_id IS NULL AND $2::text IS NOT NULL",
        "favorites" => "b.deleted_at IS NULL AND favorite.board_id IS NOT NULL AND $2::text IS NOT NULL",
        "trash" => "b.deleted_at IS NOT NULL AND b.owner_id=$1 AND b.workspace_id=$2",
        _ => "b.deleted_at IS NULL AND b.workspace_id=$2",
    };
    let (cursor_filter, order_by) = if sort_by == "name" {
        (
            "AND ($4::text IS NULL OR (lower(b.name),b.id)>(lower($4),$5))",
            "lower(b.name) ASC,b.id ASC",
        )
    } else {
        (
            "AND ($4::timestamptz IS NULL OR (b.updated_at,b.id)<($4,$5))",
            "b.updated_at DESC,b.id DESC",
        )
    };
    let statement = format!(
        "{BOARD_SELECT} WHERE {condition}
        AND ($7::text IS NULL OR (b.owner_id=$1 AND cboard.collection_id=$7))
        AND (b.owner_id=$1 OR m.id IS NOT NULL OR wm.user_id IS NOT NULL)
        AND strpos(lower(b.name),lower($3))>0
        {cursor_filter}
        ORDER BY {order_by} LIMIT $6"
    );
    let search = query.q.unwrap_or_default();
    let mut board_query = sqlx::query_as::<_, BoardSummary>(&statement)
        .bind(&user.id)
        .bind(workspace)
        .bind(search.trim());
    if sort_by == "name" {
        board_query = board_query
            .bind(cursor.as_ref().and_then(|c| c.name.as_deref()))
            .bind(cursor.as_ref().map(|c| c.id.as_str()));
    } else {
        board_query = board_query
            .bind(cursor.as_ref().and_then(|c| c.updated_at))
            .bind(cursor.as_ref().map(|c| c.id.as_str()));
    }
    let mut items: Vec<BoardSummary> = board_query
        .bind(i64::from(limit) + 1)
        .bind(collection_id)
        .fetch_all(&state.db)
        .await?;
    let next_cursor = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items
            .last()
            .map(|board| BoardCursor::encode(board, sort_by))
    } else {
        None
    };
    Ok(Json(BoardPage { items, next_cursor }))
}

async fn get_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<BoardSummary>> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok(Json(board_summary(&state.db, &board_id, &user.id).await?))
}

async fn template(db: &PgPool, template_id: &str, user_id: &str) -> AppResult<Template> {
    let active_workspace_access = is_pro(db, user_id).await?;
    let row: Option<(
        String,
        String,
        Option<String>,
        String,
        Value,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT bt.id,bt.name,bt.description,bt.category,bt.elements,bt.workspace_id,w.name
         FROM board_templates bt
         LEFT JOIN workspaces w ON w.id=bt.workspace_id
         WHERE bt.id=$1 AND (
             bt.created_by_id=$2 OR ($3 AND EXISTS (
                 SELECT 1 FROM workspace_members wm
                 WHERE wm.workspace_id=bt.workspace_id AND wm.user_id=$2
             ))
         )",
    )
    .bind(template_id)
    .bind(user_id)
    .bind(active_workspace_access)
    .fetch_optional(db)
    .await?;
    let (id, name, description, category, elements, workspace_id, workspace_name) =
        row.ok_or_else(|| AppError::NotFound("Template not found".into()))?;
    let elements = elements
        .as_array()
        .cloned()
        .ok_or_else(|| AppError::BadRequest("Invalid template data.".into()))?;
    let preview_elements = elements.iter().take(50).cloned().collect();
    Ok(Template {
        id,
        name,
        description,
        category,
        thumbnail: Some("generated".into()),
        builtin: false,
        element_count: elements.len(),
        elements,
        preview_elements,
        workspace_id,
        workspace_name,
        can_delete: false,
    })
}

fn remint_elements(elements: Vec<Value>) -> AppResult<Vec<Value>> {
    validate_template_elements(&elements)?;
    let mut ids = std::collections::HashMap::new();
    for element in &elements {
        let old_id = element
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::BadRequest("Invalid element data.".into()))?;
        ids.insert(old_id.to_owned(), id());
    }
    let mut elements = elements;
    for element in &mut elements {
        let object = element
            .as_object_mut()
            .ok_or_else(|| AppError::BadRequest("Invalid element data.".into()))?;
        let old_id = object.get("id").and_then(Value::as_str).unwrap().to_owned();
        object.insert("id".into(), json!(ids[&old_id]));
        for field in ["frameId", "groupId"] {
            if let Some(old) = object.get(field).and_then(Value::as_str) {
                let new_id = ids.entry(old.to_owned()).or_insert_with(id).clone();
                object.insert(field.into(), json!(new_id));
            }
        }
        for field in ["startBinding", "endBinding"] {
            if let Some(binding) = object.get_mut(field).and_then(Value::as_object_mut) {
                if let Some(old) = binding.get("elementId").and_then(Value::as_str) {
                    let new_id = ids.get(old).cloned();
                    binding.insert("elementId".into(), json!(new_id));
                }
            }
        }
        // Bound text (labels on shapes and icons) follows its container.
        if let Some(old) = object.get("containerId").and_then(Value::as_str) {
            let new_id = ids.get(old).cloned();
            object.insert("containerId".into(), json!(new_id));
        }
        // A link to another copied element points at its copy.
        if let Some(target) = object
            .get("link")
            .and_then(Value::as_str)
            .and_then(crate::editor::schema::linked_element_id)
        {
            if let Some(new_id) = ids.get(target) {
                object.insert(
                    "link".into(),
                    json!(format!(
                        "{}{new_id}",
                        crate::editor::schema::ELEMENT_LINK_PREFIX
                    )),
                );
            }
        }
        if object.get("type").and_then(Value::as_str).is_none() {
            return Err(AppError::BadRequest("Invalid element type.".into()));
        }
    }
    Ok(elements)
}

async fn insert_board(
    state: &AppState,
    user_id: &str,
    input: BoardInput,
    elements: Vec<Value>,
    default_name: &str,
) -> AppResult<BoardSummary> {
    let board_name = name(input.name.as_deref().unwrap_or(default_name), 80)?;
    let user = sqlx::query_as::<_, crate::models::User>("SELECT * FROM users WHERE id=$1")
        .bind(user_id)
        .fetch_one(&state.db)
        .await?;
    let ctx = WorkspaceContext::resolve(state, user, input.workspace_id.as_deref()).await?;
    let workspace = ctx.workspace.id.as_str();
    let mut tx = state.db.begin().await?;
    // Lock the workspace before counting so concurrent creates can't pass the Free cap.
    crate::workspaces::lock_workspace(&mut tx, workspace).await?;
    ctx.check_board_creation_limit(&mut tx).await?;
    let pro = ctx.is_pro();
    let images = elements.iter().filter(|e| e["type"] == "image").count() as i64;
    if images > billing::limits::image_count_cap(pro) {
        return Err(AppError::Forbidden(
            "Template or board exceeds your plan's image limit.".into(),
        ));
    }
    let board_id = id();
    sqlx::query("INSERT INTO boards(id,name,owner_id,workspace_id) VALUES($1,$2,$3,$4)")
        .bind(&board_id)
        .bind(&board_name)
        .bind(user_id)
        .bind(workspace)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO board_members(id,board_id,user_id,role) VALUES($1,$2,$3,'OWNER')")
        .bind(id())
        .bind(&board_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    for element in remint_elements(elements)? {
        sqlx::query(
            "INSERT INTO board_elements(id,board_id,element_id,type,data) VALUES($1,$2,$3,$4,$5)",
        )
        .bind(id())
        .bind(&board_id)
        .bind(element["id"].as_str().unwrap())
        .bind(element["type"].as_str().unwrap())
        .bind(&element)
        .execute(&mut *tx)
        .await?;
    }
    // Initial content is revision zero; subsequent edits use the collaboration writer.
    sqlx::query("INSERT INTO board_collaboration_state(board_id,revision) VALUES($1,0)")
        .bind(&board_id)
        .execute(&mut *tx)
        .await?;
    activity::record_board_event(&mut tx, &board_id, user_id, BoardEvent::Created).await?;
    tx.commit().await?;
    invalidate_owned_boards_first_page_cache(&state.cache, user_id).await;
    board_summary(&state.db, &board_id, user_id).await
}

async fn create_board(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(mut input): AppJson<BoardInput>,
) -> AppResult<(StatusCode, Json<BoardSummary>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    if input.template_id.is_some() && input.elements.is_some() {
        return Err(AppError::BadRequest(
            "Choose a template or send elements, not both.".into(),
        ));
    }
    let (elements, default_name) = if let Some(elements) = input.elements.take() {
        (
            client_board_elements(&state, &user.id, elements).await?,
            "Untitled board".to_owned(),
        )
    } else {
        let selected = match input.template_id.as_deref() {
            Some(template_id) => Some(template(&state.db, template_id, &user.id).await?),
            None => None,
        };
        selected
            .map(|t| (t.elements, t.name))
            .unwrap_or((vec![], "Untitled board".into()))
    };
    Ok((
        StatusCode::CREATED,
        Json(insert_board(&state, &user.id, input, elements, &default_name).await?),
    ))
}

/// Creates an empty board owned by `user_id`, with the same name, workspace
/// and plan checks as the dashboard. Used by the MCP `create_board` tool.
pub(crate) async fn create_empty_board(
    state: &AppState,
    user_id: &str,
    name: Option<String>,
    workspace_id: Option<String>,
) -> AppResult<BoardSummary> {
    let input = BoardInput {
        name,
        workspace_id,
        template_id: None,
        elements: None,
    };
    insert_board(state, user_id, input, vec![], "Untitled board").await
}

async fn duplicate_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    AppJson(input): AppJson<BoardInput>,
) -> AppResult<(StatusCode, Json<BoardSummary>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    if input.template_id.is_some() {
        return Err(AppError::BadRequest(
            "templateId is not valid when duplicating a board.".into(),
        ));
    }
    let source = board_summary(&state.db, &board_id, &user.id).await?;
    let elements = sqlx::query_scalar(
        "SELECT data FROM board_elements WHERE board_id=$1 ORDER BY created_at,id",
    )
    .bind(&board_id)
    .fetch_all(&state.db)
    .await?;
    let default_name = format!(
        "{} (copy)",
        source.name.chars().take(73).collect::<String>()
    );
    Ok((
        StatusCode::CREATED,
        Json(insert_board(&state, &user.id, input, elements, &default_name).await?),
    ))
}

async fn rename_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    AppJson(input): AppJson<NameInput>,
) -> AppResult<Json<BoardSummary>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let name = name(&input.name, 80)?;
    let mut tx = state.db.begin().await?;
    lock_resource(&mut tx, "boards", &board_id).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Owner).await?;
    let previous: String = sqlx::query_scalar("SELECT name FROM boards WHERE id=$1")
        .bind(&board_id)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("UPDATE boards SET name=$2,updated_at=now() WHERE id=$1")
        .bind(&board_id)
        .bind(&name)
        .execute(&mut *tx)
        .await?;
    if previous != name {
        let event = BoardEvent::Renamed {
            previous: &previous,
        };
        activity::record_board_event(&mut tx, &board_id, &user.id, event).await?;
    }
    tx.commit().await?;
    invalidate_owned_boards_first_page_cache(&state.cache, &user.id).await;
    Ok(Json(board_summary(&state.db, &board_id, &user.id).await?))
}

async fn delete_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let mut tx = state.db.begin().await?;
    lock_resource(&mut tx, "boards", &board_id).await?;
    // Deleting stays available on boards the Free plan locked.
    authz::require_board_role_even_if_locked(&state.db, &board_id, &user.id, BoardRole::Owner)
        .await?;
    sqlx::query("UPDATE boards SET deleted_at=now(),updated_at=now() WHERE id=$1")
        .bind(&board_id)
        .execute(&mut *tx)
        .await?;
    activity::record_board_event(&mut tx, &board_id, &user.id, BoardEvent::Trashed).await?;
    tx.commit().await?;
    invalidate_owned_boards_first_page_cache(&state.cache, &user.id).await;
    Ok(Json(json!({"success":true})))
}

async fn restore_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, (String, Option<DateTime<Utc>>, String)>(
        "SELECT owner_id,deleted_at,workspace_id FROM boards WHERE id=$1 FOR UPDATE",
    )
    .bind(&board_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Board not found".into()))?;
    if row.0 != user.id {
        return Err(AppError::Forbidden(
            "Only the board owner can restore this board.".into(),
        ));
    }
    if row.1.is_none() {
        return Err(AppError::Conflict("Board is not in Trash.".into()));
    }
    crate::workspaces::lock_workspace(&mut tx, &row.2).await?;
    // On Free, a board restored past the three editable ones comes back read-only.
    let lock = crate::workspaces::lifecycle::restored_board_must_lock(&mut tx, &row.2).await?;
    sqlx::query("UPDATE boards SET deleted_at=NULL,is_locked=$2,updated_at=now() WHERE id=$1")
        .bind(&board_id)
        .bind(lock)
        .execute(&mut *tx)
        .await?;
    activity::record_board_event(&mut tx, &board_id, &user.id, BoardEvent::Restored).await?;
    tx.commit().await?;
    invalidate_owned_boards_first_page_cache(&state.cache, &user.id).await;
    Ok(Json(json!({"success":true})))
}

async fn permanently_delete_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, (String, Option<DateTime<Utc>>)>(
        "SELECT owner_id,deleted_at FROM boards WHERE id=$1 FOR UPDATE",
    )
    .bind(&board_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("Board not found".into()))?;
    if row.0 != user.id {
        return Err(AppError::Forbidden(
            "Only the board owner can permanently delete this board.".into(),
        ));
    }
    if row.1.is_none() {
        return Err(AppError::Conflict(
            "Move the board to Trash before permanently deleting it.".into(),
        ));
    }
    activity::record_board_deleted(&mut tx, &board_id, &user.id).await?;
    sqlx::query("DELETE FROM boards WHERE id=$1")
        .bind(&board_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    invalidate_owned_boards_first_page_cache(&state.cache, &user.id).await;
    Ok(Json(json!({"success":true})))
}

async fn favorite_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    sqlx::query(
        "INSERT INTO board_favorites(user_id,board_id) VALUES($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(&user.id)
    .bind(&board_id)
    .execute(&state.db)
    .await?;
    invalidate_owned_boards_first_page_cache(&state.cache, &user.id).await;
    Ok(Json(json!({"success":true,"isFavorite":true})))
}

async fn unfavorite_board(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    sqlx::query("DELETE FROM board_favorites WHERE user_id=$1 AND board_id=$2")
        .bind(&user.id)
        .bind(&board_id)
        .execute(&state.db)
        .await?;
    invalidate_owned_boards_first_page_cache(&state.cache, &user.id).await;
    Ok(Json(json!({"success":true,"isFavorite":false})))
}

fn require_collections_pro(is_pro: bool) -> AppResult<()> {
    crate::workspaces::require_feature(is_pro, crate::workspaces::Feature::Organisation)
}

/// The workspace a collection is in, if `user_id` owns the collection.
async fn owned_collection_workspace(
    db: &PgPool,
    collection_id: &str,
    user_id: &str,
) -> AppResult<String> {
    sqlx::query_scalar("SELECT workspace_id FROM private_collections WHERE id=$1 AND owner_id=$2")
        .bind(collection_id)
        .bind(user_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| AppError::NotFound("Collection not found".into()))
}

/// Checks the user owns the collection, still has a seat in its workspace,
/// and that workspace is on Pro. Returns the workspace id.
async fn require_usable_collection(
    db: &PgPool,
    collection_id: &str,
    user_id: &str,
) -> AppResult<String> {
    let workspace_id = owned_collection_workspace(db, collection_id, user_id).await?;
    workspace_role(db, &workspace_id, user_id, "GUEST").await?;
    let workspace = crate::workspaces::load_workspace(db, &workspace_id).await?;
    require_collections_pro(workspace.is_pro())?;
    Ok(workspace_id)
}

async fn list_private_collections(
    State(state): State<AppState>,
    ctx: WorkspaceContext,
) -> AppResult<Json<Items<PrivateCollectionSummary>>> {
    require_collections_pro(ctx.is_pro())?;
    let items = sqlx::query_as::<_, PrivateCollectionSummary>(
        "SELECT c.id,c.name,count(cb.board_id)::bigint AS board_count
         FROM private_collections c
         LEFT JOIN private_collection_boards cb
           ON cb.collection_id=c.id AND cb.owner_id=c.owner_id
         WHERE c.owner_id=$1 AND c.workspace_id=$2
         GROUP BY c.id
         ORDER BY c.created_at,c.id",
    )
    .bind(&ctx.user.id)
    .bind(&ctx.workspace.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(Items { items }))
}

async fn create_private_collection(
    State(state): State<AppState>,
    ctx: WorkspaceContext,
    AppJson(input): AppJson<PrivateCollectionInput>,
) -> AppResult<(StatusCode, Json<PrivateCollectionSummary>)> {
    require_collections_pro(ctx.is_pro())?;
    let collection_name = name(&input.name, 40)?;
    let collection_id = id();
    sqlx::query(
        "INSERT INTO private_collections(id,owner_id,workspace_id,name) VALUES($1,$2,$3,$4)",
    )
    .bind(&collection_id)
    .bind(&ctx.user.id)
    .bind(&ctx.workspace.id)
    .bind(collection_name)
    .execute(&state.db)
    .await?;
    let collection = sqlx::query_as::<_, PrivateCollectionSummary>(
        "SELECT id,name,0::bigint AS board_count FROM private_collections WHERE id=$1",
    )
    .bind(collection_id)
    .fetch_one(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(collection)))
}

async fn delete_private_collection(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(collection_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_usable_collection(&state.db, &collection_id, &user.id).await?;
    let result = sqlx::query("DELETE FROM private_collections WHERE id=$1 AND owner_id=$2")
        .bind(collection_id)
        .bind(&user.id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Collection not found".into()));
    }
    Ok(Json(json!({"success":true})))
}

async fn add_board_to_collection(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((collection_id, board_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let workspace_id = require_usable_collection(&state.db, &collection_id, &user.id).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Owner).await?;
    let board_workspace: String = sqlx::query_scalar("SELECT workspace_id FROM boards WHERE id=$1")
        .bind(&board_id)
        .fetch_one(&state.db)
        .await?;
    if board_workspace != workspace_id {
        return Err(AppError::BadRequest(
            "This board is in another workspace. Choose a collection from that workspace.".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO private_collection_boards(owner_id,board_id,collection_id)
         VALUES($1,$2,$3)
         ON CONFLICT(owner_id,board_id) DO UPDATE SET collection_id=EXCLUDED.collection_id",
    )
    .bind(&user.id)
    .bind(&board_id)
    .bind(&collection_id)
    .execute(&state.db)
    .await?;
    Ok(Json(json!({"success":true})))
}

async fn remove_board_from_collection(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((collection_id, board_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    require_usable_collection(&state.db, &collection_id, &user.id).await?;
    sqlx::query(
        "DELETE FROM private_collection_boards
         WHERE owner_id=$1 AND board_id=$2 AND collection_id=$3",
    )
    .bind(&user.id)
    .bind(board_id)
    .bind(collection_id)
    .execute(&state.db)
    .await?;
    Ok(Json(json!({"success":true})))
}

async fn list_templates(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<Items<Template>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let active_workspace_access = is_pro(&state.db, &user.id).await?;
    let memberships: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT w.id,w.name,m.role::text
         FROM workspaces w
         JOIN workspace_members m ON m.workspace_id=w.id
         WHERE m.user_id=$1
         ORDER BY w.id",
    )
    .bind(&user.id)
    .fetch_all(&state.db)
    .await?;
    let workspaces = if active_workspace_access {
        &memberships[..]
    } else {
        &[]
    };
    let workspace_context = workspaces
        .iter()
        .map(|(id, name, role)| format!("{id}:{name}:{role}"))
        .collect::<Vec<_>>()
        .join("|");
    let cacheable = memberships.is_empty();
    let cache_key = template_cache_key(&user.id, &workspace_context);
    if cacheable {
        match state.cache.get_json::<Items<Template>>(&cache_key).await {
            Ok(Some(items)) => return Ok(Json(items)),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_read_failed",
                cache = "user_templates",
                %error,
                "Falling back to PostgreSQL for templates"
            ),
        }
    }

    // Only saved templates: the UI ships the built-ins.
    let mut items = Vec::new();
    let rows: Vec<(
        String,
        String,
        Option<String>,
        String,
        Value,
        Option<String>,
        Option<String>,
        bool,
    )> = sqlx::query_as(
        "SELECT bt.id,bt.name,bt.description,
                CASE WHEN bt.workspace_id IS NULL THEN bt.category
                     ELSE 'Workspace: ' || w.name END,
                bt.elements,bt.workspace_id,w.name,
                bt.created_by_id=$1 OR EXISTS (
                    SELECT 1 FROM workspace_members wm
                    WHERE wm.workspace_id=bt.workspace_id AND wm.user_id=$1
                      AND wm.role::text IN ('OWNER','ADMIN')
                )
         FROM board_templates bt
         LEFT JOIN workspaces w ON w.id=bt.workspace_id
         WHERE bt.created_by_id=$1 OR ($2 AND EXISTS (
             SELECT 1 FROM workspace_members wm
             WHERE wm.workspace_id=bt.workspace_id AND wm.user_id=$1
         ))
         ORDER BY bt.created_at DESC,bt.id",
    )
    .bind(&user.id)
    .bind(active_workspace_access)
    .fetch_all(&state.db)
    .await?;
    for (id, name, description, category, elements, workspace_id, workspace_name, can_delete) in
        rows
    {
        let elements = elements.as_array().cloned().ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!(
                "persisted template elements are not an array"
            ))
        })?;
        let preview_elements = elements.iter().take(50).cloned().collect();
        items.push(Template {
            id,
            name,
            description,
            category,
            thumbnail: Some("generated".into()),
            builtin: false,
            element_count: elements.len(),
            elements,
            preview_elements,
            workspace_id,
            workspace_name,
            can_delete,
        });
    }
    let items = Items { items };
    if cacheable {
        if let Err(error) = state
            .cache
            .set_json(
                &cache_key,
                &items,
                std::time::Duration::from_secs(TEMPLATES_CACHE_TTL_SECONDS),
            )
            .await
        {
            tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_write_failed",
                cache = "user_templates",
                %error,
                "Templates were not cached"
            );
        }
    }
    Ok(Json(items))
}

async fn save_template(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
    AppJson(input): AppJson<TemplateInput>,
) -> AppResult<(StatusCode, Json<Template>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    if !is_pro(&state.db, &user.id).await? {
        return Err(AppError::Forbidden(
            "Saving templates requires an active Pro subscription.".into(),
        ));
    }
    let name = name(&input.name, 80)?;
    let description = template_description(input.description)?;
    let mut tx = state.db.begin().await?;
    lock_resource(&mut tx, "boards", &board_id).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Owner).await?;
    let elements: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM board_elements WHERE board_id=$1 ORDER BY created_at,id",
    )
    .bind(&board_id)
    .fetch_all(&mut *tx)
    .await?;
    let workspace_id: Option<String> =
        sqlx::query_scalar("SELECT workspace_id FROM boards WHERE id=$1")
            .bind(&board_id)
            .fetch_one(&mut *tx)
            .await?;
    let template_id = id();
    sqlx::query("INSERT INTO board_templates(id,name,description,created_by_id,elements,workspace_id) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(&template_id).bind(&name).bind(&description).bind(&user.id).bind(json!(elements)).bind(&workspace_id).execute(&mut *tx).await?;
    tx.commit().await?;
    invalidate_template_cache(&state.cache, &user.id).await;
    let preview_elements = elements.iter().take(50).cloned().collect();
    Ok((
        StatusCode::CREATED,
        Json(Template {
            id: template_id,
            name,
            description,
            category: if workspace_id.is_some() {
                "Workspace".into()
            } else {
                "Yours".into()
            },
            thumbnail: Some("generated".into()),
            builtin: false,
            element_count: elements.len(),
            elements,
            preview_elements,
            workspace_id,
            workspace_name: None,
            can_delete: true,
        }),
    ))
}

async fn delete_template(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(template_id): Path<String>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    let result = sqlx::query(
        "DELETE FROM board_templates bt
         WHERE bt.id=$1 AND (
             bt.created_by_id=$2 OR EXISTS (
                 SELECT 1 FROM workspace_members wm
                 WHERE wm.workspace_id=bt.workspace_id AND wm.user_id=$2
                   AND wm.role::text IN ('OWNER','ADMIN')
             )
         )",
    )
    .bind(template_id)
    .bind(&user.id)
    .execute(&state.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Template not found".into()));
    }
    invalidate_template_cache(&state.cache, &user.id).await;
    Ok(Json(json!({"success":true})))
}

async fn import_template(
    State(state): State<AppState>,
    cookies: Cookies,
    AppJson(input): AppJson<ImportTemplateInput>,
) -> AppResult<(StatusCode, Json<Template>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    if !is_pro(&state.db, &user.id).await? {
        return Err(AppError::Forbidden(
            "Saving templates requires an active Pro subscription.".into(),
        ));
    }
    let name = name(&input.name, 80)?;
    let description = template_description(input.description)?;
    validate_template_elements(&input.elements)?;
    let images = input
        .elements
        .iter()
        .filter(|e| e["type"] == "image")
        .count() as i64;
    if images > billing::limits::image_count_cap(true) {
        return Err(AppError::Forbidden(
            "Template exceeds your plan's image limit.".into(),
        ));
    }
    let template_id = id();
    sqlx::query("INSERT INTO board_templates(id,name,description,created_by_id,elements) VALUES($1,$2,$3,$4,$5)")
            .bind(&template_id).bind(&name).bind(&description).bind(&user.id).bind(json!(input.elements)).execute(&state.db).await?;
    invalidate_template_cache(&state.cache, &user.id).await;
    Ok((
        StatusCode::CREATED,
        Json(Template {
            id: template_id,
            name,
            description,
            category: "Yours".into(),
            builtin: false,
            element_count: input.elements.len(),
            elements: vec![],
            preview_elements: input.elements.iter().take(50).cloned().collect(),
            thumbnail: Some("generated".into()),
            workspace_id: None,
            workspace_name: None,
            can_delete: true,
        }),
    ))
}

async fn members(db: &PgPool, resource: &str, resource_id: &str) -> AppResult<Vec<Member>> {
    let sql = if resource == "boards" {
        "SELECT m.id,m.user_id,u.name,u.email,u.image,m.role::text AS role FROM board_members m JOIN users u ON u.id=m.user_id WHERE m.board_id=$1 ORDER BY m.created_at,m.id"
    } else {
        "SELECT m.id,m.user_id,u.name,u.email,u.image,m.role::text AS role FROM workspace_members m JOIN users u ON u.id=m.user_id WHERE m.workspace_id=$1 ORDER BY m.created_at,m.id"
    };
    Ok(sqlx::query_as(sql).bind(resource_id).fetch_all(db).await?)
}

async fn board_members(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(board_id): Path<String>,
) -> AppResult<Json<Items<Member>>> {
    let user = session::require_current_user(&cookies, &state).await?;
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    Ok(Json(Items {
        items: members(&state.db, "boards", &board_id).await?,
    }))
}

async fn add_member(
    state: &AppState,
    actor_id: &str,
    resource: &str,
    resource_id: &str,
    input: MemberInput,
) -> AppResult<Member> {
    let workspace = resource == "workspaces";
    let role = member_role(&input.role, workspace)?;
    let email = input.email.trim().to_lowercase();
    if email.len() > 254 || !email.validate_email() {
        return Err(AppError::BadRequest("Enter a valid email.".into()));
    }
    let mut tx = state.db.begin().await?;
    lock_resource(&mut tx, resource, resource_id).await?;
    let owner_id = if workspace {
        workspace_role(&state.db, resource_id, actor_id, "ADMIN").await?;
        None
    } else {
        Some(
            authz::require_board_role(&state.db, resource_id, actor_id, BoardRole::Owner)
                .await?
                .owner_id,
        )
    };
    let invitee: String = sqlx::query_scalar(
        "SELECT id FROM users WHERE lower(email)=$1 ORDER BY created_at,id LIMIT 1",
    )
    .bind(email)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("No SketchFlow account exists for that email.".into()))?;
    if owner_id.as_deref() == Some(invitee.as_str()) {
        return Err(AppError::Conflict(
            "That person is already the board owner.".into(),
        ));
    }
    if workspace && !is_pro(&state.db, &invitee).await? {
        return Err(AppError::Forbidden(
            "This user needs an active Pro subscription to join a workspace.".into(),
        ));
    }
    let existing = if workspace {
        "SELECT EXISTS(SELECT 1 FROM workspace_members WHERE workspace_id=$1 AND user_id=$2)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=$1 AND user_id=$2)"
    };
    if sqlx::query_scalar::<_, bool>(existing)
        .bind(resource_id)
        .bind(&invitee)
        .fetch_one(&mut *tx)
        .await?
    {
        return Err(AppError::Conflict(
            "That person is already a member.".into(),
        ));
    }
    if let Some(owner_id) = owner_id {
        if !is_pro(&state.db, &owner_id).await? {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*)+1 FROM board_members WHERE board_id=$1 AND user_id<>$2",
            )
            .bind(resource_id)
            .bind(&owner_id)
            .fetch_one(&mut *tx)
            .await?;
            if count >= FREE_MAX_BOARD_MEMBERS {
                return Err(AppError::Forbidden(
                    "Free plan includes 2 board members. Upgrade to Pro for unlimited members."
                        .into(),
                ));
            }
        }
    }
    let resource_name = if workspace {
        sqlx::query_scalar::<_, String>("SELECT name FROM workspaces WHERE id=$1")
            .bind(resource_id)
            .fetch_one(&mut *tx)
            .await?
    } else {
        sqlx::query_scalar::<_, String>("SELECT name FROM boards WHERE id=$1")
            .bind(resource_id)
            .fetch_one(&mut *tx)
            .await?
    };
    let actor_name = sqlx::query_scalar::<_, Option<String>>("SELECT name FROM users WHERE id=$1")
        .bind(actor_id)
        .fetch_one(&mut *tx)
        .await?;
    let member_id = id();
    let sql = if workspace {
        "INSERT INTO workspace_members(id,workspace_id,user_id,role) VALUES($1,$2,$3,$4::workspace_role)"
    } else {
        "INSERT INTO board_members(id,board_id,user_id,role) VALUES($1,$2,$3,$4::board_role)"
    };
    sqlx::query(sql)
        .bind(&member_id)
        .bind(resource_id)
        .bind(&invitee)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    notifications::write(
        &mut tx,
        NewNotification {
            actor_id: actor_id.to_string(),
            actor_name,
            recipient_ids: vec![invitee.clone()],
            notification_type: if workspace {
                NotificationType::WorkspaceJoined
            } else {
                NotificationType::BoardShared
            },
            event_key: if workspace {
                format!("workspace-joined:{member_id}")
            } else {
                format!("board-shared:{member_id}")
            },
            board_id: (!workspace).then(|| resource_id.to_string()),
            workspace_id: workspace.then(|| resource_id.to_string()),
            comment_id: None,
            resource_name,
            role: Some(role.to_string()),
        },
    )
    .await?;
    tx.commit().await?;
    let member = members(&state.db, resource, resource_id)
        .await?
        .into_iter()
        .find(|m| m.id == member_id)
        .ok_or_else(|| AppError::NotFound("Member not found".into()))?;
    invalidate_dashboard_counts_cache(&state.cache, &invitee).await;
    Ok(member)
}

async fn change_member(
    state: &AppState,
    actor_id: &str,
    resource: &str,
    resource_id: &str,
    member_id: &str,
    new_role: Option<&str>,
) -> AppResult<Option<Member>> {
    let workspace = resource == "workspaces";
    if let Some(role) = new_role {
        member_role(role, workspace)?;
    }
    let mut tx = state.db.begin().await?;
    lock_resource(&mut tx, resource, resource_id).await?;
    if workspace {
        workspace_role(&state.db, resource_id, actor_id, "ADMIN").await?;
    } else {
        authz::require_board_role(&state.db, resource_id, actor_id, BoardRole::Owner).await?;
    }
    let member = members(&state.db, resource, resource_id)
        .await?
        .into_iter()
        .find(|m| m.id == member_id)
        .ok_or_else(|| AppError::NotFound("Member not found".into()))?;
    if member.role == "OWNER" {
        return Err(AppError::Forbidden(
            "The owner cannot be removed or have their role changed.".into(),
        ));
    }
    let revoked_board_ids = if new_role.is_none() {
        if workspace {
            sqlx::query_scalar::<_, String>(
                "SELECT b.id FROM boards b
                 WHERE b.workspace_id=$1 AND b.owner_id<>$2
                   AND NOT EXISTS (
                       SELECT 1 FROM board_members bm
                       WHERE bm.board_id=b.id AND bm.user_id=$2
                   )",
            )
            .bind(resource_id)
            .bind(&member.user_id)
            .fetch_all(&mut *tx)
            .await?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if let Some(role) = new_role {
        let sql = if workspace {
            "UPDATE workspace_members SET role=$3::workspace_role WHERE workspace_id=$1 AND id=$2"
        } else {
            "UPDATE board_members SET role=$3::board_role WHERE board_id=$1 AND id=$2"
        };
        sqlx::query(sql)
            .bind(resource_id)
            .bind(member_id)
            .bind(role)
            .execute(&mut *tx)
            .await?;
        if !workspace && member.role != role {
            let board_name = sqlx::query_scalar::<_, String>("SELECT name FROM boards WHERE id=$1")
                .bind(resource_id)
                .fetch_one(&mut *tx)
                .await?;
            let actor_name =
                sqlx::query_scalar::<_, Option<String>>("SELECT name FROM users WHERE id=$1")
                    .bind(actor_id)
                    .fetch_one(&mut *tx)
                    .await?;
            notifications::write(
                &mut tx,
                NewNotification {
                    actor_id: actor_id.to_string(),
                    actor_name,
                    recipient_ids: vec![member.user_id.clone()],
                    notification_type: NotificationType::BoardRoleChanged,
                    event_key: format!("board-role:{}", id()),
                    board_id: Some(resource_id.to_string()),
                    workspace_id: None,
                    comment_id: None,
                    resource_name: board_name,
                    role: Some(role.to_string()),
                },
            )
            .await?;
        }
    } else {
        let sql = if workspace {
            "DELETE FROM workspace_members WHERE workspace_id=$1 AND id=$2"
        } else {
            "DELETE FROM board_members WHERE board_id=$1 AND id=$2"
        };
        sqlx::query(sql)
            .bind(resource_id)
            .bind(member_id)
            .execute(&mut *tx)
            .await?;
        let notification_sql = if workspace {
            "DELETE FROM notifications WHERE workspace_id=$1 AND recipient_id=$2"
        } else {
            "DELETE FROM notifications WHERE board_id=$1 AND recipient_id=$2"
        };
        sqlx::query(notification_sql)
            .bind(resource_id)
            .bind(&member.user_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    invalidate_dashboard_counts_cache(&state.cache, &member.user_id).await;
    for board_id in revoked_board_ids {
        state
            .collaboration
            .revoke_board_access(&board_id, &member.user_id)
            .await;
    }
    Ok(new_role.map(|role| Member {
        role: role.into(),
        ..member
    }))
}

async fn add_board_member(
    State(state): State<AppState>,
    cookies: Cookies,
    Path(resource_id): Path<String>,
    AppJson(input): AppJson<MemberInput>,
) -> AppResult<(StatusCode, Json<Member>)> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok((
        StatusCode::CREATED,
        Json(add_member(&state, &user.id, "boards", &resource_id, input).await?),
    ))
}

async fn update_board_member(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((resource_id, member_id)): Path<(String, String)>,
    AppJson(input): AppJson<RoleInput>,
) -> AppResult<Json<Member>> {
    let user = session::require_current_user(&cookies, &state).await?;
    Ok(Json(
        change_member(
            &state,
            &user.id,
            "boards",
            &resource_id,
            &member_id,
            Some(&input.role),
        )
        .await?
        .unwrap(),
    ))
}

async fn remove_board_member(
    State(state): State<AppState>,
    cookies: Cookies,
    Path((resource_id, member_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    let user = session::require_current_user(&cookies, &state).await?;
    change_member(&state, &user.id, "boards", &resource_id, &member_id, None).await?;
    Ok(Json(json!({"success":true})))
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;
