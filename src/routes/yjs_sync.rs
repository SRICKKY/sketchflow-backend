use std::sync::Arc;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{header::ORIGIN, HeaderMap},
    response::Response,
    Json,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;
use tower_cookies::Cookies;

use crate::{
    auth::session,
    authz::{self, BoardRole},
    error::{AppError, AppResult},
    models::User,
    state::AppState,
    workspaces::{self, Feature},
    ws::board_room::RoomSession,
};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct TokenQuery {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetUploadBody {
    mime_type: String,
    byte_size: i64,
    natural_width: i32,
    natural_height: i32,
}

/// Paid-board sync. `wss://…/ws/boards/:board_id?token=…`
pub async fn websocket(
    State(state): State<AppState>,
    Path(board_id): Path<String>,
    Query(query): Query<TokenQuery>,
    cookies: Cookies,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> AppResult<Response> {
    validate_origin(&state, &headers)?;
    let user = authenticate(&state, &cookies, query.token.as_deref()).await?;
    let access =
        authz::require_board_role_even_if_locked(&state.db, &board_id, &user.id, BoardRole::Viewer)
            .await?;
    let is_pro = crate::workspaces::board_is_pro(&state.db, &board_id).await?;
    workspaces::require_feature(is_pro, Feature::CloudSync)?;
    let workspace_id: String =
        sqlx::query_scalar("SELECT workspace_id FROM boards WHERE id = $1")
            .bind(&board_id)
            .fetch_one(&state.db)
            .await?;
    let can_edit = access.role >= BoardRole::Editor && !access.locked;
    let (session, hello) = state
        .yjs_rooms
        .connect(&board_id, &workspace_id)
        .await?;
    Ok(ws
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, session, hello, can_edit)))
}

/// Presigned upload for a pasted image on a paid board.
pub async fn upload_url(
    State(state): State<AppState>,
    Path(board_id): Path<String>,
    cookies: Cookies,
    Json(body): Json<AssetUploadBody>,
) -> AppResult<Json<crate::routes::uploads::PresignUploadResponse>> {
    let is_pro = crate::workspaces::board_is_pro(&state.db, &board_id).await?;
    workspaces::require_feature(is_pro, Feature::CloudSync)?;
    crate::routes::uploads::presign_upload(
        State(state),
        cookies,
        Json(crate::routes::uploads::PresignUploadRequest {
            board_id,
            mime_type: body.mime_type,
            byte_size: body.byte_size,
            natural_width: body.natural_width,
            natural_height: body.natural_height,
        }),
    )
    .await
}

async fn handle_socket(
    socket: WebSocket,
    session: Arc<RoomSession>,
    hello: Vec<u8>,
    can_edit: bool,
) {
    let (mut sink, mut stream) = socket.split();
    if sink.send(Message::Binary(hello.into())).await.is_err() {
        session.leave().await;
        return;
    }
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let writer = tokio::spawn(async move {
        while let Some(frame) = outbound_rx.recv().await {
            if sink.send(Message::Binary(frame.into())).await.is_err() {
                break;
            }
        }
    });
    let reader = session.clone();
    let pump = tokio::spawn(async move {
        while let Some(frame) = reader.recv().await {
            if outbound_tx.send(frame).is_err() {
                break;
            }
        }
    });
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Binary(bytes) => session.handle_frame(&bytes, can_edit),
            Message::Close(_) => break,
            _ => {}
        }
    }
    session.leave().await;
    pump.abort();
    writer.abort();
}

async fn authenticate(
    state: &AppState,
    cookies: &Cookies,
    token: Option<&str>,
) -> AppResult<User> {
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        return session::user_for_token(state, token).await;
    }
    session::require_current_user(cookies, state).await
}

fn validate_origin(state: &AppState, headers: &HeaderMap) -> AppResult<()> {
    let origin = headers
        .get(ORIGIN)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| AppError::Forbidden("WebSocket origin is not allowed.".to_string()))?;
    if state
        .config
        .cors_allowed_origins
        .iter()
        .any(|allowed| allowed == origin)
    {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "WebSocket origin is not allowed.".to_string(),
        ))
    }
}
