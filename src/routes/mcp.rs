mod fonts;
mod frames;
mod groups;
mod icons;
mod image;
mod labels;
pub mod oauth;
mod ops;
mod presentation;
mod render;
pub(crate) use render::render_thumbnail;
mod rough;
mod routing;
pub(crate) mod workspaces;

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::State,
    http::{header, request::Parts, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use chrono::{DateTime, Utc};
use rmcp::{
    handler::server::{tool::Extension as McpExtension, wrapper::Parameters},
    model::{CallToolResult, ContentBlock},
    tool, tool_router,
    transport::streamable_http_server::{
        session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tower::Service;

use crate::{
    authz::{self, BoardRole},
    editor::{schema, store},
    error::{AppError, AppResult},
    routes::{
        collaboration::{self, ElementBatch},
        dashboard,
    },
    state::AppState,
    workspaces::WorkspaceRole,
};

pub const MCP_READ_SCOPE: &str = "boards:read";
pub const MCP_WRITE_SCOPE: &str = "boards:write";
const MAX_DRAW_ELEMENTS: usize = 100;
const MAX_BOARD_PAGE_SIZE: usize = 250;
const MAX_COORDINATE: f64 = 1_000_000.0;

#[derive(Clone, Debug)]
pub struct McpPrincipal {
    user_id: String,
    client_id: String,
    grant_id: String,
    scopes: Vec<String>,
}

impl McpPrincipal {
    fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|granted| granted == scope)
    }
}

#[derive(Clone)]
struct McpHttpState {
    app: AppState,
    service: StreamableHttpService<McpServer, NeverSessionManager>,
    resource_metadata_url: String,
}

#[derive(Clone)]
struct McpServer {
    app: AppState,
}

pub fn router(app: AppState) -> Router {
    let public_base = app.config.public_base_url.trim_end_matches('/');
    let public_url = reqwest::Url::parse(public_base)
        .expect("PUBLIC_BASE_URL must be a valid URL for the MCP server");
    let mut allowed_host = public_url
        .host_str()
        .expect("PUBLIC_BASE_URL must include a host")
        .to_owned();
    if let Some(port) = public_url.port() {
        allowed_host.push(':');
        allowed_host.push_str(&port.to_string());
    }

    let service_app = app.clone();
    let http_config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(2 * 1024 * 1024)
        .with_allowed_hosts([allowed_host])
        .with_allowed_origins(app.config.cors_allowed_origins.clone())
        .enforce_origin_validation()
        .with_sse_keep_alive(Some(Duration::from_secs(15)));
    let service = StreamableHttpService::new(
        move || {
            Ok(McpServer {
                app: service_app.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        http_config,
    );
    let resource_metadata_url =
        format!("{public_base}/.well-known/oauth-protected-resource/api/mcp");

    Router::new()
        .route("/api/mcp", any(mcp_endpoint))
        .with_state(Arc::new(McpHttpState {
            app,
            service,
            resource_metadata_url,
        }))
}

async fn mcp_endpoint(
    State(state): State<Arc<McpHttpState>>,
    mut request: Request<Body>,
) -> Response {
    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
        });
    let Some(bearer) = bearer else {
        return unauthorized(&state.resource_metadata_url);
    };
    let principal = match authenticate_access_token(&state.app, bearer).await {
        Ok(Some(principal)) => principal,
        Ok(None) => return unauthorized(&state.resource_metadata_url),
        Err(error) => {
            tracing::error!(
                subsystem = "mcp",
                event = "access_token_lookup_failed",
                error = %error,
                "Could not authenticate MCP request"
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    request.extensions_mut().insert(principal);
    let response = match state.service.clone().call(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, Body::new(body))
}

fn unauthorized(resource_metadata_url: &str) -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    let challenge =
        format!("Bearer resource_metadata=\"{resource_metadata_url}\", scope=\"{MCP_READ_SCOPE} {MCP_WRITE_SCOPE}\"");
    if let Ok(value) = challenge.parse() {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

async fn authenticate_access_token(app: &AppState, token: &str) -> AppResult<Option<McpPrincipal>> {
    let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
    sqlx::query_as::<_, (String, String, String, Vec<String>)>(
        "SELECT g.user_id, g.client_id, g.id, g.scopes
         FROM mcp_oauth_access_tokens t
         JOIN mcp_oauth_grants g ON g.id = t.grant_id
         WHERE t.token_hash = $1 AND t.expires_at > now()
           AND t.revoked_at IS NULL AND g.revoked_at IS NULL",
    )
    .bind(token_hash)
    .fetch_optional(&app.db)
    .await
    .map(|principal| {
        principal.map(|(user_id, client_id, grant_id, scopes)| McpPrincipal {
            user_id,
            client_id,
            grant_id,
            scopes,
        })
    })
    .map_err(AppError::from)
}

fn principal_from_parts(parts: &Parts) -> Result<McpPrincipal, ErrorData> {
    parts
        .extensions
        .get::<McpPrincipal>()
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("MCP principal is missing.", None))
}

fn tool_error(error: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.to_string())])
}

fn structured_result(value: Value) -> CallToolResult {
    CallToolResult::structured(value)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListBoardsInput {
    #[schemars(description = "Zero-based offset into the accessible board list.")]
    offset: Option<i64>,
    #[schemars(description = "Maximum boards to return (1-100).")]
    limit: Option<i64>,
    #[schemars(
        description = "Only boards in this workspace. Get IDs from list_workspaces. Omit for every board you can open."
    )]
    workspace_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListWorkspacesInput {}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct BoardListEntry {
    id: String,
    name: String,
    role: String,
    revision: i64,
    updated_at: DateTime<Utc>,
    workspace_id: Option<String>,
    workspace_name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetBoardInput {
    board_id: String,
    #[schemars(description = "Zero-based offset into the board elements.")]
    offset: Option<usize>,
    #[schemars(description = "Maximum elements to return (1-250).")]
    limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ShapeKind {
    Rectangle,
    Ellipse,
    Diamond,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ElementStyle {
    #[schemars(description = "Outline or text colour, hex such as \"#1e1e1e\".")]
    stroke_color: Option<String>,
    #[schemars(description = "Fill colour, hex such as \"#a5d8ff\", or \"transparent\".")]
    background_color: Option<String>,
    #[schemars(description = "Outline width: 1 thin, 2 (default), 4 bold.")]
    stroke_width: Option<f64>,
    #[schemars(description = "0 (transparent) to 1 (default).")]
    opacity: Option<f64>,
    #[schemars(description = "solid (default), hachure, cross-hatch or none.")]
    fill_style: Option<String>,
    #[schemars(description = "solid (default), dashed or dotted.")]
    stroke_style: Option<String>,
    #[schemars(description = "Corners: sharp, round or soft (default).")]
    roundness: Option<String>,
    #[schemars(
        description = "How hand-drawn outlines look: 0 clean (default), 1 sketchy, 2 very sketchy. Pair 1 with fontFamily \"sketch\" for a whiteboard look."
    )]
    roughness: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShapeInput {
    shape: ShapeKind,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    style: Option<ElementStyle>,
    #[schemars(
        description = "Text inside the shape, centred. It wraps to the shape's width and shrinks from fontSize toward minFontSize until it fits. It moves, resizes and is deleted with the shape."
    )]
    label: Option<String>,
    #[schemars(description = "Largest label font size, 8-200. Default 16.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    font_size: Option<f64>,
    #[schemars(description = "Smallest size the label may shrink to, 8-200. Default 10.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    min_font_size: Option<f64>,
    #[schemars(
        description = "Label font: sans (default), serif, mono, sketch, display or script."
    )]
    font_family: Option<FontFamily>,
    #[schemars(description = "Label weight: normal (default) or bold.")]
    font_weight: Option<FontWeight>,
    #[schemars(description = "Label alignment: center (default), left or right.")]
    text_align: Option<TextAlign>,
    #[schemars(description = "Hex label colour. Defaults to the shape's stroke colour.")]
    label_color: Option<String>,
    #[schemars(
        description = "Icon ID from search_icons to draw inside the shape, grouped with it."
    )]
    icon: Option<String>,
    #[schemars(
        description = "top (default with a label), left (label to its right) or center (icon only)."
    )]
    icon_position: Option<ops::IconPositionInput>,
    #[schemars(
        description = "Icon size, 12-256. Default about a third of the shape's smaller side."
    )]
    #[serde(default, deserialize_with = "lenient_f64")]
    icon_size: Option<f64>,
    #[schemars(
        description = "Grow the shape to fit the label at fontSize instead of shrinking the text."
    )]
    auto_size: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrawShapesInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    shapes: Vec<ShapeInput>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PointInput {
    x: f64,
    y: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrawFreehandInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    points: Vec<PointInput>,
    style: Option<ElementStyle>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrawConnectorInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    kind: ConnectorKind,
    start: PointInput,
    end: PointInput,
    #[schemars(
        description = "Optional id of the shape or icon the connector starts at. The start snaps to its edge facing the other end, and arrows stay attached when it moves."
    )]
    start_element_id: Option<String>,
    #[schemars(
        description = "Optional id of the shape or icon the connector ends at, as for startElementId."
    )]
    end_element_id: Option<String>,
    style: Option<ElementStyle>,
    #[schemars(description = "Text on the arrow, on a white background; it moves with the arrow.")]
    label: Option<String>,
    #[schemars(description = "Label font size, 8-200. Default 16.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    font_size: Option<f64>,
    #[schemars(description = "Where the label sits along the path, 0-1. Default: the middle.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    label_position: Option<f64>,
    #[schemars(
        description = "orthogonal (default for arrows, routes around shapes), curved, or straight (default for lines)."
    )]
    routing: Option<ops::RoutingInput>,
    #[schemars(description = "top, right, bottom, left or auto (default) side of startElementId.")]
    start_side: Option<ops::SideInput>,
    #[schemars(description = "top, right, bottom, left or auto (default) side of endElementId.")]
    end_side: Option<ops::SideInput>,
    #[schemars(description = "end (default for arrows), start, both or none.")]
    arrowheads: Option<ops::ArrowheadsInput>,
    #[schemars(
        description = "Arrowhead shape: arrow (open chevron, default), triangle (filled) or dot."
    )]
    arrowhead_style: Option<ops::ArrowheadStyleInput>,
    #[schemars(description = "Draw the connector dashed.")]
    dashed: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ConnectorKind {
    Line,
    Arrow,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AddTextInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    x: f64,
    y: f64,
    #[schemars(description = "Text to show. Use \\n for line breaks; long lines wrap to `width`.")]
    text: String,
    #[schemars(
        description = "Wrap width in world units. Omit to size the box to the text without wrapping."
    )]
    width: Option<f64>,
    #[schemars(description = "Font size in world units (8-200). Default 20.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    font_size: Option<f64>,
    #[schemars(
        description = "sans (default), serif, mono, sketch (handwritten), display or script."
    )]
    font_family: Option<FontFamily>,
    #[schemars(description = "normal (default) or bold.")]
    font_weight: Option<FontWeight>,
    #[schemars(description = "normal (default) or italic.")]
    font_style: Option<FontStyle>,
    #[schemars(description = "left (default), center or right.")]
    text_align: Option<TextAlign>,
    #[schemars(description = "Stroke color is the text color.")]
    style: Option<ElementStyle>,
}

/// Font fields shared by `add_text` and `update_elements`. (Inlined in the
/// inputs: serde's `flatten` cannot be combined with `deny_unknown_fields`.)
#[derive(Debug, Default, Clone, Copy)]
struct TextFont {
    font_size: Option<f64>,
    font_family: Option<FontFamily>,
    font_weight: Option<FontWeight>,
    font_style: Option<FontStyle>,
    text_align: Option<TextAlign>,
}

impl TextFont {
    fn is_empty(&self) -> bool {
        self.font_size.is_none()
            && self.font_family.is_none()
            && self.font_weight.is_none()
            && self.font_style.is_none()
            && self.text_align.is_none()
    }

    /// Write the requested font fields onto a text or note element.
    fn apply(&self, element: &mut Map<String, Value>) -> AppResult<()> {
        if let Some(size) = self.font_size {
            if !size.is_finite() || !(MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&size) {
                return Err(AppError::BadRequest(format!(
                    "Font size must be between {MIN_FONT_SIZE} and {MAX_FONT_SIZE}."
                )));
            }
            element.insert("fontSize".into(), json!(size));
        }
        if let Some(family) = self.font_family {
            element.insert("fontFamily".into(), json!(family.as_str()));
        }
        if let Some(weight) = self.font_weight {
            element.insert("fontWeight".into(), json!(weight.as_str()));
        }
        if let Some(style) = self.font_style {
            element.insert("fontStyle".into(), json!(style.as_str()));
        }
        if let Some(align) = self.text_align {
            element.insert("textAlign".into(), json!(align.as_str()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum FontFamily {
    Sans,
    Serif,
    Mono,
    Sketch,
    Display,
    Script,
    /// Lilita One: a chunky display face for titles.
    Heading,
}

impl FontFamily {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sans => "sans",
            Self::Serif => "serif",
            Self::Mono => "mono",
            Self::Sketch => "sketch",
            Self::Display => "display",
            Self::Script => "script",
            Self::Heading => "heading",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum FontWeight {
    Normal,
    Bold,
}

impl FontWeight {
    fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Bold => "bold",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum FontStyle {
    Normal,
    Italic,
}

impl FontStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Italic => "italic",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum TextAlign {
    Left,
    Center,
    Right,
}

impl TextAlign {
    fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateElementInput {
    #[schemars(
        description = "ID of the element to change. In apply_operations, also a ref from an earlier op."
    )]
    id: String,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    rotation: Option<f64>,
    stroke_color: Option<String>,
    background_color: Option<String>,
    opacity: Option<f64>,
    #[schemars(description = "Outline width: 1 thin, 2, 4 bold.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    stroke_width: Option<f64>,
    #[schemars(description = "solid, hachure, cross-hatch or none.")]
    fill_style: Option<String>,
    #[schemars(description = "solid, dashed or dotted.")]
    stroke_style: Option<String>,
    #[schemars(description = "Corners: sharp, round or soft.")]
    roundness: Option<String>,
    #[schemars(description = "0 clean, 1 sketchy, 2 very sketchy.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    roughness: Option<f64>,
    text: Option<String>,
    #[schemars(
        description = "Label of a shape, arrow or icon: sets or replaces it (refitted to the shape), or \"\" removes it. Font fields then style the label."
    )]
    label: Option<String>,
    // Font fields apply to text and note elements, or to the label of a
    // shape, arrow or icon.
    #[schemars(description = "Font size in world units (8-200). Default 20.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    font_size: Option<f64>,
    #[schemars(
        description = "sans (default), serif, mono, sketch (handwritten), display or script."
    )]
    font_family: Option<FontFamily>,
    #[schemars(description = "normal (default) or bold.")]
    font_weight: Option<FontWeight>,
    #[schemars(description = "normal (default) or italic.")]
    font_style: Option<FontStyle>,
    #[schemars(description = "left (default), center or right.")]
    text_align: Option<TextAlign>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateElementsInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    updates: Vec<UpdateElementInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeleteElementsInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    element_ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateBoardInput {
    #[schemars(description = "Board name, up to 80 characters. Defaults to \"Untitled board\".")]
    name: Option<String>,
    #[schemars(
        description = "Workspace ID to create the board in, from list_workspaces. Omit to use the workspace the user last had open in SketchFlow (isDefault), which may be shared with their team."
    )]
    workspace_id: Option<String>,
}

impl McpServer {
    /// Resolves the caller for a tool call. MCP is a Pro feature, so a
    /// caller whose plan is not active gets an upgrade message instead of
    /// the tool result, even if they connected while on Pro.
    async fn authorize_tool(
        &self,
        parts: &Parts,
        scope: &str,
        missing_scope: &str,
    ) -> Result<Result<McpPrincipal, CallToolResult>, ErrorData> {
        let principal = principal_from_parts(parts)?;
        match store::user_has_pro_workspace(&self.app.db, &principal.user_id).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(
                    subsystem = "mcp",
                    event = "mcp_pro_required",
                    user_id = %principal.user_id,
                    client_id = %principal.client_id,
                    "MCP tool call refused: plan is not Pro"
                );
                return Ok(Err(tool_error(pro_required_message(
                    &self.app.config.frontend_base_url,
                ))));
            }
            Err(error) => {
                tracing::error!(
                    subsystem = "mcp",
                    event = "mcp_plan_lookup_failed",
                    error = %error,
                    "Could not check the plan for an MCP tool call"
                );
                return Ok(Err(tool_error(
                    "Could not verify your SketchFlow plan. Please try again.",
                )));
            }
        }
        if !principal.has_scope(scope) {
            return Ok(Err(tool_error(missing_scope)));
        }
        Ok(Ok(principal))
    }
}

/// The message a non-Pro caller sees in their AI client.
pub(crate) fn pro_required_message(frontend_base_url: &str) -> String {
    format!(
        "SketchFlow MCP is a Pro feature. Upgrade to Pro (monthly or annual) at {}/payment to let AI agents read and draw on your boards.",
        frontend_base_url.trim_end_matches('/')
    )
}

#[tool_router(server_handler)]
impl McpServer {
    #[tool(
        name = "list_boards",
        description = "List boards the authenticated user can view in Pro workspaces, newest change first, each with its workspace. Pass workspaceId to list one workspace's boards. Use the returned board ID with get_board or drawing tools."
    )]
    async fn list_boards(
        &self,
        Parameters(input): Parameters<ListBoardsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_READ_SCOPE,
                "This authorization does not include boards:read.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        let offset = input.offset.unwrap_or(0).clamp(0, 100_000);
        let limit = input.limit.unwrap_or(50).clamp(1, 100);
        match list_accessible_boards(
            &self.app,
            &principal,
            input.workspace_id.as_deref(),
            offset,
            limit,
        )
        .await
        {
            Ok(boards) => {
                audit_read(&principal, "list_boards", None);
                Ok(structured_result(json!({ "boards": boards })))
            }
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "list_workspaces",
        description = "List the workspaces the user belongs to, with each one's ID, name, plan and the user's role. canDraw says whether you can create boards and draw there: it needs the Pro plan and a role above guest. isDefault marks the workspace create_board uses when none is named. Drawing tools only need a board ID, so there is no need to switch workspaces."
    )]
    async fn list_workspaces(
        &self,
        Parameters(_input): Parameters<ListWorkspacesInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_READ_SCOPE,
                "This authorization does not include boards:read.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match workspaces::list_workspaces(&self.app.db, &principal.user_id).await {
            Ok(entries) => {
                audit_read(&principal, "list_workspaces", None);
                Ok(structured_result(json!({ "workspaces": entries })))
            }
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "get_board",
        description = "Read a board snapshot and revision. Elements are paginated; pass base_revision from this result when writing. A shape, connector or icon's text appears as its `label` field ({id, text, fontSize, ...}) and a shape's icon as its `icon` field ({id, iconId, position, size}), not as separate elements: change them with update_elements `label` or by moving the shape. To see the board as an image, use render_board."
    )]
    async fn get_board(
        &self,
        Parameters(input): Parameters<GetBoardInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_READ_SCOPE,
                "This authorization does not include boards:read.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match get_board_snapshot(&self.app, &principal, input).await {
            Ok(snapshot) => {
                audit_read(&principal, "get_board", snapshot["boardId"].as_str());
                Ok(structured_result(snapshot))
            }
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "render_board",
        description = "Draw a board, or part of it, as a PNG image so you can check a diagram after drawing it. Defaults to the whole drawing with padding, scaled to at most 2048 pixels on the long side. Pass region (world coordinates) or elementIds to zoom in, and debug: true to overlay each element's bounding box and ID. The text part of the result gives the region, scale and revision drawn."
    )]
    async fn render_board(
        &self,
        Parameters(input): Parameters<render::RenderBoardInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_READ_SCOPE,
                "This authorization does not include boards:read.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match render::render_board(&self.app, &principal, input).await {
            Ok(rendered) => {
                audit_read(
                    &principal,
                    "render_board",
                    rendered.summary["boardId"].as_str(),
                );
                Ok(CallToolResult::success(vec![
                    ContentBlock::image(
                        base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            &rendered.png,
                        ),
                        "image/png",
                    ),
                    ContentBlock::text(rendered.summary.to_string()),
                ]))
            }
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "create_board",
        description = "Create a new, empty board owned by the user and return its ID, workspace, revision 0 and link. When the user names a workspace, get its ID from list_workspaces and pass it as workspaceId. The workspace must be on Pro. Each call creates a separate board, so do not repeat a call that succeeded. Draw on it with the drawing tools, using base_revision from this result."
    )]
    async fn create_board(
        &self,
        Parameters(input): Parameters<CreateBoardInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Creating boards requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match create_board(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "apply_operations",
        description = "Apply many drawing operations in one atomic call: one revision bump, all or nothing. Each op has an \"op\" kind: shape, text, code, entity, icon, connector, freehand, frame, image, update, delete, group or ungroup, with the same fields as the matching single tool. A code op draws a block of code in a monospaced font, coloured by its language, such as {\"op\":\"code\",\"x\":0,\"y\":0,\"language\":\"json\",\"code\":\"{\\n  \\\"id\\\": 1\\n}\"}; use it for API examples, schemas and config; its height fits the code. A table op draws rows and columns of text from rows, such as {\"op\":\"table\",\"x\":0,\"y\":0,\"rows\":[[\"Tier\",\"RPS\"],[\"API\",\"12k\"]]}; the first row is a bold header unless headerRow is false, and the height fits the rows. Use it for capacity estimates, comparisons and API lists. An entity op draws a data-modelling entity (a box with a bold title, a divider and its fields, grouped) from a title and a list of fields, such as {\"op\":\"entity\",\"ref\":\"user\",\"x\":0,\"y\":0,\"title\":\"User\",\"fields\":[\"id: uuid PK\",\"email: text\"]}; its ref names the box, so connectors can join entities. Give created elements a \"ref\" and use it in later ops wherever an element ID goes (connector from/to, update id, delete/group ids), so a whole diagram needs one call. Using a ref before the op that defines it is an error. On failure nothing is saved and the error names the failing op, as ops[i]. The result has revision, refs ({ref: elementId}) and one entry per op in results. Shapes take a label (wrapped and shrunk to fit) and an icon from search_icons; connectors take a label and route around shapes, and arrows bound to a moved shape re-route. Example ops: [{\"op\":\"shape\",\"ref\":\"kafka\",\"x\":320,\"y\":200,\"w\":200,\"h\":96,\"label\":\"Kafka\",\"icon\":\"generic/layers\"}, {\"op\":\"shape\",\"ref\":\"flink\",\"x\":620,\"y\":200,\"w\":200,\"h\":96,\"label\":\"Flink\"}, {\"op\":\"connector\",\"from\":\"kafka\",\"to\":\"flink\",\"label\":\"consume\"}]. Warnings such as label_overflow or connector_crosses_shape come back on the op's result. Check the result with render_board. Design tips: for a hand-drawn whiteboard look give shapes style.roughness 1 and labels fontFamily \"sketch\"; keep 60-120 units between shapes in a row; use one accent colour plus neutrals, with pale fills (#e7f5ff, #ebfbee, #fff9db) and darker strokes of the same hue; give headings fontFamily \"heading\" (a chunky display face) at fontSize 32-48 and body 18-24; connectors take arrowheadStyle \"triangle\" for filled heads; put \\n\\n in text for a blank line; draw a pale background panel or frame to group related shapes."
    )]
    async fn apply_operations(
        &self,
        Parameters(input): Parameters<ops::ApplyOperationsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match apply_operations(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "draw_shapes",
        description = "Create rectangle, ellipse, or diamond elements on a board. Coordinates are canvas world coordinates. To draw a whole diagram (shapes, text, icons, connectors, frames) in one call, use apply_operations."
    )]
    async fn draw_shapes(
        &self,
        Parameters(input): Parameters<DrawShapesInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match draw_shapes(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "draw_freehand",
        description = "Create a freehand stroke from absolute canvas world-coordinate points."
    )]
    async fn draw_freehand(
        &self,
        Parameters(input): Parameters<DrawFreehandInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match draw_freehand(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "draw_connector",
        description = "Create a line or arrow between two absolute canvas world-coordinate points. Pass startElementId and endElementId (ids from draw_shapes, add_icon or get_board) to join shapes or icons: the ends snap to their facing edges (or startSide/endSide), arrows route around other shapes, and they stay attached and re-route when the shapes move."
    )]
    async fn draw_connector(
        &self,
        Parameters(input): Parameters<DrawConnectorInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match draw_connector(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "search_icons",
        description = "Search SketchFlow's icon library: generic tech icons (user, browser, server, database, cache, queue, load balancer, CDN, API, cloud, lock…), flow and business icons (done, decision, idea, target, growth…), UI wireframe icons (dashboard, menu, table…), outline shapes (triangle, hexagon, star, heart, cloud, cube, cylinder, flowchart symbols such as document, terminator, delay or manual input, block arrows, chevrons, speech bubbles, banners and braces; UML, BPMN, ER and C4 shapes), hand-drawn doodles (curved arrows, underlines, circle marks, highlights, sparkles), education and science icons (atom, DNA, flask, pi, formula…), brand logos for named technologies (PostgreSQL, Redis, Kafka, Docker, GitHub, Stripe…) and social and marketing logos (X, Instagram, WhatsApp, Substack, HubSpot…), emoji stickers (thumbs up, party, warning…) and markers (numbers 0–10 for steps, A/B, arrows, pins), hand-drawn people for personas and journeys (customer, developer, frustrated person…), country and region flags (United States, India, European Union…) and Kubernetes icons. Prefer a logo when the diagram names a specific product. Returns icon ids, names and packs to use with add_icon."
    )]
    async fn search_icons(
        &self,
        Parameters(input): Parameters<icons::SearchIconsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(denied) = self
            .authorize_tool(
                &parts,
                MCP_READ_SCOPE,
                "This authorization does not include boards:read.",
            )
            .await?
        {
            return Ok(denied);
        }
        match icons::search_icons(input) {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "add_icon",
        description = "Place an icon from the library (find ids with search_icons) on a board, with an optional label underneath. Returns elementId, which draw_connector accepts as startElementId or endElementId. Icons are 64x64 unless size is given."
    )]
    async fn add_icon(
        &self,
        Parameters(input): Parameters<icons::AddIconInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match icons::add_icon(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "add_text",
        description = "Add a text element at a canvas world-coordinate position. Set fontSize, fontFamily (sans, serif, mono, sketch, display, script), fontWeight, fontStyle and textAlign for headings and styled notes. The box height is computed from the lines; pass width to wrap long text."
    )]
    async fn add_text(
        &self,
        Parameters(input): Parameters<AddTextInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match add_text(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "update_elements",
        description = "Move, resize, rotate, recolor, or edit text on existing elements, including font size, family, weight, style and alignment of text and notes. Text boxes are re-fitted to their lines unless height is given. Moving a frame moves the elements inside it; a moved element joins the frame it lands in. Only allowlisted fields can be changed."
    )]
    async fn update_elements(
        &self,
        Parameters(input): Parameters<UpdateElementsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Editing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match update_elements(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "delete_elements",
        description = "Delete one or more unlocked elements from a board. Deleting a frame keeps the elements inside it."
    )]
    async fn delete_elements(
        &self,
        Parameters(input): Parameters<DeleteElementsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Deleting requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match delete_elements(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "group_elements",
        description = "Group elements so they select and move together in the editor, such as a box and its label. An element already in a group brings its whole group, so groups merge rather than split. Needs at least 2 elements; locked elements cannot be grouped."
    )]
    async fn group_elements(
        &self,
        Parameters(input): Parameters<groups::GroupElementsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Editing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match groups::group_elements(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "ungroup_elements",
        description = "Dissolve the groups that the given elements belong to. Pass any one member of each group; every member is ungrouped."
    )]
    async fn ungroup_elements(
        &self,
        Parameters(input): Parameters<groups::UngroupElementsInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Editing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match groups::ungroup_elements(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "create_frame",
        description = "Add a frame: a named, tinted region that groups the elements inside it, like a section, column or artboard. Unlocked elements lying fully inside it join it, and later drawings join the frame under their centre. Moving the frame with update_elements moves its contents. Draw frames before or after their content."
    )]
    async fn create_frame(
        &self,
        Parameters(input): Parameters<frames::CreateFrameInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match frames::create_frame(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "add_image",
        description = "Place a PNG, JPEG, GIF or WebP image on a board, from a public http(s) URL or from base64 data (for local files or generated images). The image is stored with the board. Omit width and height to fit it within 800x800 at its natural aspect ratio, or give one of them to scale it."
    )]
    async fn add_image(
        &self,
        Parameters(input): Parameters<image::AddImageInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Drawing requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match image::add_image(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "get_presentation",
        description = "Read a board's saved slideshow: its slides in presentation order (each a rectangle in canvas world coordinates with name, transition, duration, speaker notes and animations, its build steps in play order; elementId is the frame a slide follows), auto-play and animation settings, and the board revision to pass to set_presentation. Frames not listed here still show as slides in the editor, after the listed ones."
    )]
    async fn get_presentation(
        &self,
        Parameters(input): Parameters<presentation::GetPresentationInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_READ_SCOPE,
                "This authorization does not include boards:read.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match presentation::get_presentation(&self.app, &principal, input).await {
            Ok(result) => {
                audit_read(&principal, "get_presentation", result["boardId"].as_str());
                Ok(structured_result(result))
            }
            Err(error) => Ok(tool_error(error)),
        }
    }

    #[tool(
        name = "set_presentation",
        description = "Create, reorder, edit or remove a board's slides. Every frame on the board is a slide in the editor, so the usual way to build a deck is one frame per slide (create_frame or the frame op; 1600x900 side by side works well) with its content inside, then pass each frame's id as frameId here to set the order, transitions and speaker notes. Draw each slide's content first: new slides get build animations by default (the top row, usually the title, shows at once and each lower row slides up on the next click). Set a slide's animations to choose the steps and effects yourself, [] for none, or autoAnimate true to rebuild the default steps after changing a slide. A slide without frameId is a bare rectangle. Pass the complete slide list in order; keep a slide by its id, omit id to add one. Call get_presentation first and pass its revision as baseRevision."
    )]
    async fn set_presentation(
        &self,
        Parameters(input): Parameters<presentation::SetPresentationInput>,
        McpExtension(parts): McpExtension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = match self
            .authorize_tool(
                &parts,
                MCP_WRITE_SCOPE,
                "Editing slides requires the separate boards:write authorization.",
            )
            .await?
        {
            Ok(principal) => principal,
            Err(denied) => return Ok(denied),
        };
        match presentation::set_presentation(&self.app, &principal, input).await {
            Ok(result) => Ok(structured_result(result)),
            Err(error) => Ok(tool_error(error)),
        }
    }
}

async fn list_accessible_boards(
    app: &AppState,
    principal: &McpPrincipal,
    workspace_id: Option<&str>,
    offset: i64,
    limit: i64,
) -> AppResult<Vec<BoardListEntry>> {
    if let Some(workspace_id) = workspace_id {
        // Say why, rather than returning an empty list.
        workspaces::require_ai_workspace(
            &app.db,
            &principal.user_id,
            Some(workspace_id),
            WorkspaceRole::Guest,
            &app.config.frontend_base_url,
        )
        .await?;
    }
    // AI drawing is a Pro feature: boards in Free workspaces aren't offered.
    let board_ids = sqlx::query_scalar::<_, String>(
        "SELECT b.id FROM boards b
         JOIN workspaces w ON w.id = b.workspace_id
         WHERE b.deleted_at IS NULL
           AND w.plan_tier = 'PRO' AND w.billing_status <> 'CANCELED'
           AND ($2::text IS NULL OR b.workspace_id = $2)
           AND (
           b.owner_id = $1
           OR EXISTS (
             SELECT 1 FROM board_members bm
             WHERE bm.board_id = b.id AND bm.user_id = $1
           )
           OR EXISTS (
             SELECT 1 FROM workspace_members wm
             WHERE wm.workspace_id = b.workspace_id AND wm.user_id = $1
           )
         )
         ORDER BY b.updated_at DESC, b.id DESC
         OFFSET $3 LIMIT $4",
    )
    .bind(&principal.user_id)
    .bind(workspace_id)
    .bind(offset)
    .bind(limit)
    .fetch_all(&app.db)
    .await?;

    let mut result = Vec::with_capacity(board_ids.len());
    for board_id in board_ids {
        let Some(access) = authz::get_board_access(&app.db, &board_id, &principal.user_id).await?
        else {
            continue;
        };
        let entry = sqlx::query_as::<_, BoardListEntry>(&format!(
            "SELECT b.id, b.name, $3::text AS role,
                    COALESCE(s.revision, 0) AS revision, b.updated_at,
                    b.workspace_id, {} AS workspace_name
             FROM boards b
             LEFT JOIN board_collaboration_state s ON s.board_id = b.id
             LEFT JOIN workspaces w ON w.id = b.workspace_id
             LEFT JOIN users wo ON wo.id = w.owner_id
             WHERE b.id = $2 AND b.deleted_at IS NULL",
            workspaces::WORKSPACE_NAME_SQL
        ))
        .bind(&principal.user_id)
        .bind(&board_id)
        .bind(role_name(access.role))
        .fetch_optional(&app.db)
        .await?;
        if let Some(entry) = entry {
            result.push(entry);
        }
    }
    Ok(result)
}

async fn create_board(
    app: &AppState,
    principal: &McpPrincipal,
    input: CreateBoardInput,
) -> AppResult<Value> {
    // Refuse before creating: the agent couldn't draw on a board in a Free
    // workspace, and it would use up one of that workspace's boards.
    let workspace = workspaces::require_ai_workspace(
        &app.db,
        &principal.user_id,
        input.workspace_id.as_deref(),
        WorkspaceRole::Member,
        &app.config.frontend_base_url,
    )
    .await?;
    let summary =
        dashboard::create_empty_board(app, &principal.user_id, input.name, Some(workspace.id))
            .await?;
    let summary =
        serde_json::to_value(summary).map_err(|error| AppError::Internal(error.into()))?;
    let board_id = summary["id"].as_str().unwrap_or_default().to_owned();
    tracing::info!(
        subsystem = "mcp",
        event = "board_created",
        user_id = %principal.user_id,
        client_id = %principal.client_id,
        grant_id = %principal.grant_id,
        board_id = %board_id,
        "MCP board created"
    );
    Ok(json!({
        "boardId": board_id,
        "name": summary["name"],
        "workspaceId": summary["workspaceId"],
        "revision": 0,
        "url": format!(
            "{}/board/{}",
            app.config.frontend_base_url.trim_end_matches('/'),
            board_id
        ),
    }))
}

/// Board access for MCP tools: the usual role check, plus AI drawing being a
/// Pro feature of the board's workspace.
pub(crate) async fn require_ai_board_role(
    db: &sqlx::PgPool,
    board_id: &str,
    user_id: &str,
    min_role: BoardRole,
) -> AppResult<authz::BoardAccess> {
    let access = authz::require_board_role(db, board_id, user_id, min_role).await?;
    crate::workspaces::require_feature(
        store::board_is_pro(db, board_id).await?,
        crate::workspaces::Feature::AiDrawing,
    )?;
    Ok(access)
}

async fn get_board_snapshot(
    app: &AppState,
    principal: &McpPrincipal,
    input: GetBoardInput,
) -> AppResult<Value> {
    require_ai_board_role(
        &app.db,
        &input.board_id,
        &principal.user_id,
        BoardRole::Viewer,
    )
    .await?;
    let snapshot = collaboration::load_snapshot(app, &input.board_id).await?;
    let all = labels::fold(&snapshot.elements);
    let offset = input.offset.unwrap_or(0).min(all.len());
    let limit = input.limit.unwrap_or(100).clamp(1, MAX_BOARD_PAGE_SIZE);
    let end = offset.saturating_add(limit).min(all.len());
    let elements = &all[offset..end];
    let board_name = sqlx::query_scalar::<_, String>(
        "SELECT name FROM boards WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(&input.board_id)
    .fetch_optional(&app.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Board not found.".into()))?;
    Ok(json!({
        "boardId": snapshot.board_id,
        "name": board_name,
        "revision": snapshot.revision,
        "totalElements": all.len(),
        "offset": offset,
        "elements": elements,
        "nextOffset": (end < all.len()).then_some(end),
    }))
}

/// Runs a single-operation tool's operations and returns the batch result,
/// with errors exactly as the tool reported them before batching existed.
async fn run_single(
    app: &AppState,
    principal: &McpPrincipal,
    (board_id, base_revision, client_operation_id): (&str, i64, &str),
    tool: &'static str,
    ops: Vec<ops::Operation>,
) -> AppResult<ops::Outcome> {
    ops::run(
        app,
        principal,
        board_id,
        base_revision,
        client_operation_id,
        tool,
        ops,
    )
    .await
    .map_err(ops::RunError::into_single)
}

async fn draw_shapes(
    app: &AppState,
    principal: &McpPrincipal,
    input: DrawShapesInput,
) -> AppResult<Value> {
    if input.shapes.is_empty() || input.shapes.len() > MAX_DRAW_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "Provide between 1 and {MAX_DRAW_ELEMENTS} shapes."
        )));
    }
    let shapes = input
        .shapes
        .into_iter()
        .map(|shape| {
            ops::Operation::Shape(ops::ShapeOp {
                reference: None,
                shape: Some(shape.shape),
                x: shape.x,
                y: shape.y,
                width: shape.width,
                height: shape.height,
                style: shape.style,
                label: shape.label,
                font_size: shape.font_size,
                min_font_size: shape.min_font_size,
                font_family: shape.font_family,
                font_weight: shape.font_weight,
                text_align: shape.text_align,
                label_color: shape.label_color,
                icon: shape.icon,
                icon_position: shape.icon_position,
                icon_size: shape.icon_size,
                auto_size: shape.auto_size,
            })
        })
        .collect();
    let key = (
        input.board_id.as_str(),
        input.base_revision,
        input.client_operation_id.as_str(),
    );
    Ok(run_single(app, principal, key, "draw_shapes", shapes)
        .await?
        .result)
}

async fn draw_freehand(
    app: &AppState,
    principal: &McpPrincipal,
    input: DrawFreehandInput,
) -> AppResult<Value> {
    let op = ops::Operation::Freehand(ops::FreehandOp {
        reference: None,
        points: input.points,
        style: input.style,
    });
    let key = (
        input.board_id.as_str(),
        input.base_revision,
        input.client_operation_id.as_str(),
    );
    Ok(run_single(app, principal, key, "draw_freehand", vec![op])
        .await?
        .result)
}

async fn draw_connector(
    app: &AppState,
    principal: &McpPrincipal,
    input: DrawConnectorInput,
) -> AppResult<Value> {
    let op = ops::Operation::Connector(ops::ConnectorOp {
        reference: None,
        kind: Some(input.kind),
        from: input.start_element_id,
        to: input.end_element_id,
        start: Some(input.start),
        end: Some(input.end),
        style: input.style,
        label: input.label,
        font_size: input.font_size,
        label_position: input.label_position,
        routing: input.routing,
        start_side: input.start_side,
        end_side: input.end_side,
        arrowheads: input.arrowheads,
        arrowhead_style: input.arrowhead_style,
        dashed: input.dashed,
    });
    let key = (
        input.board_id.as_str(),
        input.base_revision,
        input.client_operation_id.as_str(),
    );
    Ok(run_single(app, principal, key, "draw_connector", vec![op])
        .await?
        .result)
}

async fn add_text(
    app: &AppState,
    principal: &McpPrincipal,
    input: AddTextInput,
) -> AppResult<Value> {
    let op = ops::Operation::Text(ops::TextOp {
        reference: None,
        x: input.x,
        y: input.y,
        text: input.text,
        width: input.width,
        font_size: input.font_size,
        font_family: input.font_family,
        font_weight: input.font_weight,
        font_style: input.font_style,
        text_align: input.text_align,
        style: input.style,
    });
    let key = (
        input.board_id.as_str(),
        input.base_revision,
        input.client_operation_id.as_str(),
    );
    Ok(run_single(app, principal, key, "add_text", vec![op])
        .await?
        .result)
}

async fn update_elements(
    app: &AppState,
    principal: &McpPrincipal,
    input: UpdateElementsInput,
) -> AppResult<Value> {
    if input.updates.is_empty() || input.updates.len() > MAX_DRAW_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "Provide between 1 and {MAX_DRAW_ELEMENTS} element updates."
        )));
    }
    let mut seen = std::collections::HashSet::new();
    if input
        .updates
        .iter()
        .any(|update| !seen.insert(update.id.as_str()))
    {
        return Err(AppError::BadRequest("Duplicate element ID.".into()));
    }
    let updates = input
        .updates
        .into_iter()
        .map(ops::Operation::Update)
        .collect();
    let key = (
        input.board_id.as_str(),
        input.base_revision,
        input.client_operation_id.as_str(),
    );
    Ok(run_single(app, principal, key, "update_elements", updates)
        .await?
        .result)
}

async fn delete_elements(
    app: &AppState,
    principal: &McpPrincipal,
    input: DeleteElementsInput,
) -> AppResult<Value> {
    if input.element_ids.is_empty() || input.element_ids.len() > MAX_DRAW_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "Provide between 1 and {MAX_DRAW_ELEMENTS} element IDs."
        )));
    }
    let op = ops::Operation::Delete(ops::IdsOp {
        ids: input.element_ids,
    });
    let key = (
        input.board_id.as_str(),
        input.base_revision,
        input.client_operation_id.as_str(),
    );
    Ok(run_single(app, principal, key, "delete_elements", vec![op])
        .await?
        .result)
}

async fn apply_operations(
    app: &AppState,
    principal: &McpPrincipal,
    input: ops::ApplyOperationsInput,
) -> AppResult<Value> {
    let outcome = ops::run(
        app,
        principal,
        &input.board_id,
        input.base_revision,
        &input.client_operation_id,
        "apply_operations",
        input.ops,
    )
    .await
    .map_err(ops::RunError::into_batch)?;
    let mut result = outcome.result;
    result["results"] = Value::Array(outcome.results);
    Ok(result)
}

async fn apply_mcp_batch(
    app: &AppState,
    principal: &McpPrincipal,
    board_id: &str,
    tool_name: &'static str,
    client_operation_id: &str,
    base_revision: i64,
    upserts: Vec<Value>,
    deleted_ids: Vec<String>,
) -> AppResult<Value> {
    if !principal.has_scope(MCP_WRITE_SCOPE) {
        return Err(AppError::Forbidden(
            "This authorization does not include boards:write.".into(),
        ));
    }
    require_ai_board_role(&app.db, board_id, &principal.user_id, BoardRole::Editor).await?;
    store::validate_client_operation_id(client_operation_id)?;
    let svg_limit = if schema::contains_svg(&upserts) {
        schema::svg_element_limit(store::board_is_pro(&app.db, board_id).await?)
    } else {
        schema::SVG_ELEMENT_PRO_MAX
    };
    let upserts = schema::elements_with_svg_limit(&upserts, "Invalid canvas data", svg_limit)?;
    let batch = collaboration::validate_operation(
        client_operation_id,
        ElementBatch {
            upserts,
            deleted_ids,
        },
    )?;
    let operation = store::apply_patch(
        &app.db,
        board_id,
        &principal.user_id,
        client_operation_id,
        Some(base_revision),
        batch,
    )
    .await?;
    collaboration::broadcast_editor_operation(&app.collaboration, board_id, &operation, false)
        .await;
    if !operation.replayed {
        store::maybe_create_auto_version(&app.db, board_id, &principal.user_id).await;
    }
    tracing::info!(
        subsystem = "mcp",
        event = "board_operation_applied",
        user_id = %principal.user_id,
        client_id = %principal.client_id,
        grant_id = %principal.grant_id,
        board_id,
        tool = tool_name,
        operation_id = %operation.client_operation_id,
        revision = operation.revision,
        replayed = operation.replayed,
        "MCP board operation applied"
    );
    Ok(json!({
        "boardId": board_id,
        "operationId": operation.client_operation_id,
        "revision": operation.revision,
        "upsertedIds": operation.batch.upserts.iter().filter_map(|element| {
            element.get("id").and_then(Value::as_str)
        }).collect::<Vec<_>>(),
        "deletedIds": operation.batch.deleted_ids,
        "replayed": operation.replayed,
    }))
}

async fn require_mcp_write_access(
    app: &AppState,
    principal: &McpPrincipal,
    board_id: &str,
) -> AppResult<()> {
    if !principal.has_scope(MCP_WRITE_SCOPE) {
        return Err(AppError::Forbidden(
            "This authorization does not include boards:write.".into(),
        ));
    }
    require_ai_board_role(&app.db, board_id, &principal.user_id, BoardRole::Editor).await?;
    Ok(())
}

/// The box of a shape or icon a connector end attaches to.
#[derive(Debug, Clone, Copy)]
struct ConnectorTarget {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

fn connector_target(elements: &[Value], id: Option<&str>) -> AppResult<Option<ConnectorTarget>> {
    let Some(id) = id else {
        return Ok(None);
    };
    let element = elements
        .iter()
        .find(|element| element["id"].as_str() == Some(id))
        .ok_or_else(|| {
            AppError::BadRequest(format!("No element on this board has the id \"{id}\"."))
        })?;
    let kind = element["type"].as_str().unwrap_or_default();
    if matches!(kind, "line" | "arrow" | "freehand" | "text") {
        return Err(AppError::BadRequest(format!(
            "Connectors attach to shapes, icons, images and frames, not to a {kind}."
        )));
    }
    let number = |key: &str| element[key].as_f64().unwrap_or(0.0);
    Ok(Some(ConnectorTarget {
        x: number("x"),
        y: number("y"),
        width: number("width"),
        height: number("height"),
    }))
}

/// The ink new elements start with, matching the editor's default
/// (sketchflow-ui `src/constants/colors.ts`, Open Color palette).
pub(crate) const DEFAULT_INK: &str = "#1e1e1e";

fn base_element(
    element_type: &str,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    z_index: i64,
) -> Map<String, Value> {
    let element = json!({
        "id": cuid2::create_id(),
        "type": element_type,
        "x": x,
        "y": y,
        "width": width,
        "height": height,
        "rotation": 0,
        "strokeColor": DEFAULT_INK,
        "backgroundColor": "transparent",
        "strokeWidth": 2,
        "opacity": 1,
        "fillStyle": "solid",
        "strokeStyle": "solid",
        "roundness": "soft",
        "roughness": 0,
        "seed": rand::random::<u32>() as i64,
        "groupId": null,
        "frameId": null,
        "zIndex": z_index,
        "locked": false,
    })
    .as_object()
    .expect("base element is a JSON object")
    .clone();
    element
}

fn assign_mcp_identity(element: &mut Map<String, Value>, client_operation_id: &str, index: usize) {
    let mut hasher = Sha256::new();
    hasher.update(client_operation_id.as_bytes());
    hasher.update((index as u64).to_be_bytes());
    let digest = hasher.finalize();
    element.insert(
        "id".into(),
        json!(format!("mcp_{}", hex::encode(&digest[..16]))),
    );
    element.insert(
        "seed".into(),
        json!(u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as i64),
    );
}

fn apply_style(element: &mut Map<String, Value>, style: Option<ElementStyle>) {
    let Some(style) = style else {
        return;
    };
    set_optional_string(element, "strokeColor", style.stroke_color);
    set_optional_string(element, "backgroundColor", style.background_color);
    set_optional(element, "strokeWidth", style.stroke_width);
    set_optional(element, "opacity", style.opacity);
    set_optional_string(element, "fillStyle", style.fill_style);
    set_optional_string(element, "strokeStyle", style.stroke_style);
    set_optional_string(element, "roundness", style.roundness);
    set_optional(element, "roughness", style.roughness);
}

/// Accept a number or a numeric string: some MCP clients stringify
/// arguments whose schema they have not refreshed.
fn lenient_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => Ok(number.as_f64()),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .map(Some)
            .map_err(|_| serde::de::Error::custom("fontSize must be a number")),
        Some(_) => Err(serde::de::Error::custom("fontSize must be a number")),
    }
}

const MIN_FONT_SIZE: f64 = 8.0;
const MAX_FONT_SIZE: f64 = 200.0;
/// Matches the canvas text renderer (`fontSize * 1.3` per line).
const TEXT_LINE_HEIGHT: f64 = 1.3;

/// Average glyph advance as a fraction of the font size. Deliberately a
/// little wide, so a server-side estimate errs toward an extra line rather
/// than text spilling out of its box.
fn average_char_width(family: &str, weight: &str) -> f64 {
    let base = match family {
        "mono" => 0.62,
        "serif" => 0.54,
        "sketch" => 0.58,
        _ => 0.56,
    };
    if weight == "bold" {
        base * 1.07
    } else {
        base
    }
}

/// Lines the canvas will draw: explicit `\n` breaks, then greedy word wrap
/// to `wrap_width` (the same algorithm as the UI's `wrapText`).
fn layout_text_lines(text: &str, char_width: f64, wrap_width: Option<f64>) -> Vec<f64> {
    let measure = |line: &str| line.chars().count() as f64 * char_width;
    let mut widths = Vec::new();
    for paragraph in text.split('\n') {
        let Some(max) = wrap_width.filter(|w| *w > 0.0) else {
            widths.push(measure(paragraph));
            continue;
        };
        let mut line = String::new();
        let mut rest = paragraph;
        while !rest.is_empty() {
            let token_len = rest
                .char_indices()
                .skip(1)
                .find(|(_, c)| c.is_whitespace() != rest.starts_with(char::is_whitespace))
                .map_or(rest.len(), |(i, _)| i);
            let (token, tail) = rest.split_at(token_len);
            rest = tail;
            let next = format!("{line}{token}");
            if !line.is_empty() && measure(&next) > max {
                widths.push(measure(line.trim_end()));
                line = token.trim_start().to_owned();
            } else {
                line = next;
            }
        }
        widths.push(measure(line.trim_end()));
    }
    widths
}

/// Size a text element's box to its content, mirroring the canvas layout:
/// wrapped (`autoResize: false`) boxes keep their width and grow in height;
/// auto-sized boxes take the width of their longest line.
fn fit_text_box(element: &mut Map<String, Value>) {
    let text = element.get("text").and_then(Value::as_str).unwrap_or("");
    let font_size = element
        .get("fontSize")
        .and_then(Value::as_f64)
        .unwrap_or(20.0);
    let family = element
        .get("fontFamily")
        .and_then(Value::as_str)
        .unwrap_or("sans");
    let weight = element
        .get("fontWeight")
        .and_then(Value::as_str)
        .unwrap_or("normal");
    let wraps = element.get("autoResize").and_then(Value::as_bool) == Some(false);
    let width = element.get("width").and_then(Value::as_f64).unwrap_or(0.0);
    let char_width = average_char_width(family, weight) * font_size;
    let lines = layout_text_lines(text, char_width, wraps.then_some(width));
    let height = (lines.len() as f64 * font_size * TEXT_LINE_HEIGHT).max(font_size);
    element.insert("height".into(), json!(height.ceil()));
    if !wraps {
        let widest = lines.iter().copied().fold(0.0_f64, f64::max);
        element.insert("width".into(), json!(widest.max(12.0).ceil()));
    }
}

fn set_optional(element: &mut Map<String, Value>, key: &str, value: Option<f64>) {
    if let Some(value) = value {
        element.insert(key.into(), json!(value));
    }
}

fn set_optional_string(element: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        element.insert(key.into(), json!(value));
    }
}

fn next_z_index(elements: &[Value]) -> i64 {
    elements
        .iter()
        .filter_map(|element| element.get("zIndex").and_then(Value::as_i64))
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

fn audit_read(principal: &McpPrincipal, tool: &str, board_id: Option<&str>) {
    tracing::info!(
        subsystem = "mcp",
        event = "board_read",
        user_id = %principal.user_id,
        client_id = %principal.client_id,
        grant_id = %principal.grant_id,
        tool,
        board_id,
        "MCP board read"
    );
}

fn validate_coordinate(value: f64) -> AppResult<()> {
    if !value.is_finite() || value.abs() > MAX_COORDINATE {
        return Err(AppError::BadRequest(
            "Canvas coordinates must be finite and within +/-1000000.".into(),
        ));
    }
    Ok(())
}

fn validate_geometry(x: f64, y: f64, width: f64, height: f64) -> AppResult<()> {
    validate_coordinate(x)?;
    validate_coordinate(y)?;
    if !width.is_finite()
        || !height.is_finite()
        || width.abs() > MAX_COORDINATE
        || height.abs() > MAX_COORDINATE
    {
        return Err(AppError::BadRequest(
            "Shape dimensions must be finite and within +/-1000000.".into(),
        ));
    }
    Ok(())
}

fn validate_point(point: &PointInput) -> AppResult<()> {
    validate_coordinate(point.x)?;
    validate_coordinate(point.y)
}

fn role_name(role: BoardRole) -> String {
    match role {
        BoardRole::Viewer => "viewer",
        BoardRole::Editor => "editor",
        BoardRole::Owner => "owner",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_element(text: &str, font_size: f64, wrap_width: Option<f64>) -> Map<String, Value> {
        let mut element = base_element("text", 0.0, 0.0, wrap_width.unwrap_or(160.0), 26.0, 1);
        element.insert("text".into(), json!(text));
        element.insert("fontSize".into(), json!(font_size));
        element.insert("fontFamily".into(), json!("sans"));
        element.insert("fontWeight".into(), json!("normal"));
        element.insert("autoResize".into(), json!(wrap_width.is_none()));
        element
    }

    fn height(element: &Map<String, Value>) -> f64 {
        element.get("height").and_then(Value::as_f64).unwrap()
    }

    #[test]
    fn connector_targets_must_be_boxes() {
        let elements = vec![
            json!({"id": "a", "type": "svg", "x": 0.0, "y": 0.0, "width": 64.0, "height": 64.0}),
            json!({"id": "t", "type": "text", "x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0}),
        ];
        let target = connector_target(&elements, Some("a")).unwrap().unwrap();
        assert_eq!((target.x, target.width, target.height), (0.0, 64.0, 64.0));
        assert!(connector_target(&elements, None).unwrap().is_none());
        assert!(connector_target(&elements, Some("missing")).is_err());
        assert!(connector_target(&elements, Some("t")).is_err());
    }

    #[test]
    fn pro_required_message_links_to_pricing() {
        let message = pro_required_message("https://sketchflow.online/");
        assert!(message.contains("Pro feature"));
        assert!(message.contains("https://sketchflow.online/payment"));
    }

    #[test]
    fn text_box_height_counts_explicit_lines() {
        let mut one = text_element("Title", 20.0, None);
        fit_text_box(&mut one);
        assert_eq!(height(&one), 26.0);

        let mut six = text_element("a\nb\nc\nd\ne\nf", 20.0, None);
        fit_text_box(&mut six);
        assert_eq!(height(&six), 156.0);

        let mut big = text_element("Heading", 40.0, None);
        fit_text_box(&mut big);
        assert_eq!(height(&big), 52.0);
    }

    #[test]
    fn text_box_wraps_long_lines_to_the_given_width() {
        // ~11.2 units per char at 20px sans: 30 chars fit in 340, 60 do not.
        let words = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
        let mut wrapped = text_element(words, 20.0, Some(340.0));
        fit_text_box(&mut wrapped);
        assert!(height(&wrapped) >= 52.0, "long line should wrap");
        assert_eq!(wrapped.get("width").and_then(Value::as_f64), Some(340.0));

        let mut unwrapped = text_element(words, 20.0, None);
        fit_text_box(&mut unwrapped);
        assert_eq!(height(&unwrapped), 26.0);
        assert!(unwrapped.get("width").and_then(Value::as_f64).unwrap() > 340.0);
    }

    #[test]
    fn add_text_accepts_font_fields_and_rejects_unknown_ones() {
        let input: AddTextInput = serde_json::from_value(json!({
            "boardId": "b", "baseRevision": 1, "clientOperationId": "op",
            "x": 0, "y": 0, "text": "Hi",
            "fontSize": 48, "fontFamily": "serif", "fontWeight": "bold",
            "fontStyle": "italic", "textAlign": "center"
        }))
        .unwrap();
        assert_eq!(input.font_size, Some(48.0));
        let stringified: AddTextInput = serde_json::from_value(json!({
            "boardId": "b", "baseRevision": 1, "clientOperationId": "op",
            "x": 0, "y": 0, "text": "Hi", "fontSize": "32"
        }))
        .unwrap();
        assert_eq!(stringified.font_size, Some(32.0));
        assert!(matches!(input.font_family, Some(FontFamily::Serif)));
        assert!(serde_json::from_value::<AddTextInput>(json!({
            "boardId": "b", "baseRevision": 1, "clientOperationId": "op",
            "x": 0, "y": 0, "text": "Hi", "fontColor": "red"
        }))
        .is_err());
        assert!(serde_json::from_value::<AddTextInput>(json!({
            "boardId": "b", "baseRevision": 1, "clientOperationId": "op",
            "x": 0, "y": 0, "text": "Hi", "fontFamily": "comic"
        }))
        .is_err());
    }

    #[test]
    fn font_size_is_bounded() {
        let mut element = text_element("x", 20.0, None);
        let font = TextFont {
            font_size: Some(500.0),
            ..TextFont::default()
        };
        assert!(font.apply(&mut element).is_err());
    }

    #[test]
    fn generated_shape_has_default_style_and_identity_fields() {
        let element = base_element("rectangle", 10.0, 20.0, 80.0, 40.0, 2);
        assert_eq!(
            element.get("type").and_then(Value::as_str),
            Some("rectangle")
        );
        assert_eq!(
            element.get("strokeColor").and_then(Value::as_str),
            Some(DEFAULT_INK)
        );
        assert_eq!(element.get("locked").and_then(Value::as_bool), Some(false));
        assert_eq!(element.get("zIndex").and_then(Value::as_i64), Some(2));
    }

    #[test]
    fn generated_shapes_pass_the_shared_canvas_schema() {
        let elements: Vec<Value> = ["rectangle", "ellipse", "diamond"]
            .into_iter()
            .map(|kind| Value::Object(base_element(kind, 10.0, 20.0, 80.0, 40.0, 1)))
            .collect();
        assert!(schema::elements_with_svg_limit(
            &elements,
            "Invalid canvas data",
            schema::SVG_ELEMENT_PRO_MAX
        )
        .is_ok());
    }

    #[test]
    fn generated_strokes_connectors_and_text_pass_the_shared_schema() {
        let mut line = base_element("line", 10.0, 20.0, 80.0, 40.0, 1);
        line.insert(
            "points".into(),
            json!([{"x": 0.0, "y": 0.0}, {"x": 80.0, "y": 40.0}]),
        );
        let mut arrow = base_element("arrow", 10.0, 20.0, 80.0, 40.0, 2);
        arrow.insert(
            "points".into(),
            json!([{"x": 0.0, "y": 0.0}, {"x": 80.0, "y": 40.0}]),
        );
        arrow.insert("startArrowhead".into(), json!("none"));
        arrow.insert("endArrowhead".into(), json!("arrow"));
        arrow.insert("startBinding".into(), Value::Null);
        arrow.insert("endBinding".into(), Value::Null);
        arrow.insert("arrowType".into(), json!("elbow"));
        arrow.insert("routing".into(), json!("elbow"));
        let mut freehand = base_element("freehand", 10.0, 20.0, 80.0, 40.0, 3);
        freehand.insert(
            "points".into(),
            json!([{"x": 0.0, "y": 0.0}, {"x": 80.0, "y": 40.0}]),
        );
        let mut text = base_element("text", 10.0, 20.0, 160.0, 26.0, 4);
        text.extend(
            json!({
                "text": "Agent text",
                "fontSize": 20,
                "fontFamily": "sans",
                "fontWeight": "normal",
                "fontStyle": "normal",
                "textAlign": "left",
                "verticalAlign": "top",
                "autoResize": false,
            })
            .as_object()
            .expect("test text fields are an object")
            .clone(),
        );
        let elements: Vec<Value> = [line, arrow, freehand, text]
            .into_iter()
            .map(Value::Object)
            .collect();
        assert!(schema::elements_with_svg_limit(
            &elements,
            "Invalid canvas data",
            schema::SVG_ELEMENT_PRO_MAX
        )
        .is_ok());
    }

    #[test]
    fn update_tool_rejects_fields_outside_its_allowlist() {
        let update = serde_json::from_value::<UpdateElementInput>(json!({
            "id": "element-1",
            "locked": false,
        }));
        assert!(update.is_err());
    }

    #[test]
    fn create_board_input_is_optional_and_strict() {
        let empty = serde_json::from_value::<CreateBoardInput>(json!({})).unwrap();
        assert!(empty.name.is_none() && empty.workspace_id.is_none());
        let named = serde_json::from_value::<CreateBoardInput>(json!({
            "name": "Roadmap",
            "workspaceId": "ws_1",
        }))
        .unwrap();
        assert_eq!(named.name.as_deref(), Some("Roadmap"));
        assert_eq!(named.workspace_id.as_deref(), Some("ws_1"));
        // Templates are a separate tool; an unknown field must not be ignored.
        assert!(serde_json::from_value::<CreateBoardInput>(json!({
            "templateId": "tpl_1",
        }))
        .is_err());
    }

    #[test]
    fn generated_element_identity_is_stable_for_operation_retries() {
        let mut first = base_element("rectangle", 10.0, 20.0, 80.0, 40.0, 1);
        let mut retry = base_element("rectangle", 10.0, 20.0, 80.0, 40.0, 1);
        assign_mcp_identity(&mut first, "operation-1", 0);
        assign_mcp_identity(&mut retry, "operation-1", 0);
        assert_eq!(first["id"], retry["id"]);
        assert_eq!(first["seed"], retry["seed"]);
        assign_mcp_identity(&mut retry, "operation-2", 0);
        assert_ne!(first["id"], retry["id"]);
    }

    #[test]
    fn coordinate_validation_rejects_nonfinite_and_extreme_positions() {
        assert!(validate_coordinate(0.0).is_ok());
        assert!(validate_coordinate(f64::NAN).is_err());
        assert!(validate_coordinate(MAX_COORDINATE + 1.0).is_err());
    }

    #[test]
    fn principal_scopes_are_checked_exactly() {
        let principal = McpPrincipal {
            user_id: "user-1".into(),
            client_id: "client-1".into(),
            grant_id: "grant-1".into(),
            scopes: vec![MCP_READ_SCOPE.into()],
        };
        assert!(principal.has_scope(MCP_READ_SCOPE));
        assert!(!principal.has_scope(MCP_WRITE_SCOPE));
    }

    #[test]
    fn tool_operation_ids_use_the_revisioned_writer_constraints() {
        assert!(store::validate_client_operation_id("agent-op_123").is_ok());
        assert!(store::validate_client_operation_id("bad id").is_err());
    }
}
