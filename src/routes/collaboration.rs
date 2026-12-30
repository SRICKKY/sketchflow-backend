use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Extension, Path, State,
    },
    http::{header::ORIGIN, HeaderMap},
    response::Response,
    Json,
};
use futures_util::{SinkExt, StreamExt};
use redis::{aio::ConnectionManager, AsyncCommands, Client as RedisClient};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::time::{Duration, Instant};
use tower_cookies::Cookies;

use crate::{
    auth::{bearer::BearerSession, session},
    authz::{self, BoardRole},
    error::{AppError, AppResult},
    models::User,
    request_logging::RequestId,
    state::AppState,
};

// Bound connection memory, payload validation work, and operation history growth.
const MAX_MESSAGE_BYTES: usize = 2 * 1_048_576;
const MAX_BATCH_ELEMENTS: usize = 500;
const MAX_SELECTION_SIZE: usize = 100;
const ROOM_CAPACITY: usize = 256;
const MAX_MESSAGES_PER_SECOND: usize = 60;
const SNAPSHOT_CACHE_TTL_SECONDS: u64 = 5 * 60 * 60;

// Version the JSON protocol and shared Redis channel independently of the HTTP API.
const PROTOCOL_VERSION: u64 = 1;
const REDIS_CHANNEL: &str = "sketchflow:collaboration:v1";

// Canvas element types accepted from clients; unknown types cannot be persisted.
const ALLOWED_ELEMENT_TYPES: [&str; 12] = [
    "rectangle",
    "ellipse",
    "diamond",
    "line",
    "arrow",
    "freehand",
    "text",
    "image",
    "note",
    "frame",
    "embed",
    "svg",
];

#[derive(Clone, Default)]
/// Routes collaboration events between local WebSocket rooms and optional Redis.
pub struct CollaborationHub {
    // Local socket groups receive events from the current process.
    rooms: Arc<Mutex<HashMap<String, broadcast::Sender<String>>>>,
    // Recent presence events let newly joined sockets initialize their collaborator list.
    presence: Arc<Mutex<HashMap<String, HashMap<String, ActivePresence>>>>,
    // Shared publisher is present only when Redis fan-out is configured.
    redis_publisher: Option<ConnectionManager>,
}

#[derive(Clone)]
struct ActivePresence {
    joined: String,
    updated: Option<String>,
    user_id: String,
    following_user_id: Option<String>,
    bounds: Option<Value>,
    bounds_updated_at: Option<Instant>,
}

fn clear_bounds_if_unfollowed(
    participants: &mut HashMap<String, ActivePresence>,
    leader_user_id: &str,
) {
    if participants
        .values()
        .any(|participant| participant.following_user_id.as_deref() == Some(leader_user_id))
    {
        return;
    }
    for participant in participants
        .values_mut()
        .filter(|participant| participant.user_id == leader_user_id)
    {
        participant.bounds = None;
        participant.bounds_updated_at = None;
    }
}

fn message_is_for_user(message: &Value, user_id: &str) -> bool {
    match message.get("targetUserIds").and_then(Value::as_array) {
        Some(targets) => targets
            .iter()
            .any(|target| target.as_str() == Some(user_id)),
        None => true,
    }
}

// Redis envelopes carry the board routing key separately from the client protocol event.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RedisEvent {
    board_id: String,
    message: String,
}

impl CollaborationHub {
    /// Connects the publisher and subscriber before serving requests, then starts the relay.
    pub async fn with_redis(redis_url: &str) -> redis::RedisResult<Self> {
        let client = RedisClient::open(redis_url)?;
        let publisher = ConnectionManager::new(client.clone()).await?;
        let mut subscriber = client.get_async_pubsub().await?;
        subscriber.subscribe(REDIS_CHANNEL).await?;

        let hub = Self {
            rooms: Arc::new(Mutex::new(HashMap::new())),
            presence: Arc::new(Mutex::new(HashMap::new())),
            redis_publisher: Some(publisher),
        };
        tokio::spawn(run_redis_subscriber(client, subscriber, hub.clone()));
        Ok(hub)
    }

    /// Adds a local socket to the board's broadcast room, creating the room if needed.
    async fn subscribe(
        &self,
        board_id: &str,
    ) -> (broadcast::Sender<String>, broadcast::Receiver<String>) {
        let mut rooms = self.rooms.lock().await;
        let sender = rooms
            .entry(board_id.to_string())
            .or_insert_with(|| broadcast::channel(ROOM_CAPACITY).0)
            .clone();
        let receiver = sender.subscribe();
        (sender, receiver)
    }

    /// Returns the active local room sender, or a temporary sender when no
    /// socket is connected. The temporary room is deliberately not retained.
    async fn room(&self, board_id: &str) -> broadcast::Sender<String> {
        if let Some(sender) = self.rooms.lock().await.get(board_id).cloned() {
            return sender;
        }
        broadcast::channel(ROOM_CAPACITY).0
    }

    /// Releases a room from memory after its final local socket disconnects.
    async fn remove_if_empty(&self, board_id: &str, sender: &broadcast::Sender<String>) {
        let mut rooms = self.rooms.lock().await;
        if sender.receiver_count() == 0 {
            rooms.remove(board_id);
            self.presence.lock().await.remove(board_id);
        }
    }

    /// Publishes a board-scoped event so every backend instance can relay it to local sockets.
    async fn publish(&self, board_id: &str, message: String) -> redis::RedisResult<()> {
        let Some(publisher) = &self.redis_publisher else {
            return Ok(());
        };
        let event = serde_json::to_string(&RedisEvent {
            board_id: board_id.to_string(),
            message,
        })
        .expect("Redis collaboration event is serializable");
        let mut connection = publisher.clone();
        connection.publish(REDIS_CHANNEL, event).await
    }

    /// Sends a received Redis event only to sockets connected to this board on this instance.
    async fn publish_local(&self, board_id: &str, message: String) {
        let sender = self.rooms.lock().await.get(board_id).cloned();
        if let Some(sender) = sender {
            self.record_presence(board_id, &message).await;
            let _ = sender.send(message);
        }
    }

    async fn record_presence(&self, board_id: &str, message: &str) {
        let event: Value = match serde_json::from_str(message) {
            Ok(event) => event,
            Err(error) => {
                tracing::warn!(
                    subsystem = "websocket",
                    event = "presence_registry_update_failed",
                    board_id,
                    %error,
                    "Could not decode collaboration event for presence registry"
                );
                return;
            }
        };
        let Some(event_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        let Some(connection_id) = event.get("connectionId").and_then(Value::as_str) else {
            return;
        };

        let mut presence = self.presence.lock().await;
        match event_type {
            "presence_joined" => {
                presence.entry(board_id.to_string()).or_default().insert(
                    connection_id.to_string(),
                    ActivePresence {
                        joined: message.to_string(),
                        updated: None,
                        user_id: event
                            .get("userId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        following_user_id: None,
                        bounds: None,
                        bounds_updated_at: None,
                    },
                );
            }
            "presence_updated" => {
                let mut previous_follow_target = None;
                let joined = serde_json::to_string(&json!({
                    "type": "presence_joined",
                    "protocolVersion": event.get("protocolVersion"),
                    "connectionId": connection_id,
                    "userId": event.get("userId"),
                    "name": event.get("name"),
                    "image": event.get("image"),
                }))
                .expect("presence registry event is serializable");
                let board_presence = presence.entry(board_id.to_string()).or_default();
                let participant = board_presence
                    .entry(connection_id.to_string())
                    .or_insert_with(|| ActivePresence {
                        joined,
                        updated: None,
                        user_id: event
                            .get("userId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        following_user_id: None,
                        bounds: None,
                        bounds_updated_at: None,
                    });
                if let Some(bounds) = event.get("bounds").filter(|bounds| !bounds.is_null()) {
                    participant.bounds = Some(bounds.clone());
                    participant.bounds_updated_at = Some(Instant::now());
                }
                if !event
                    .get("targetUserIds")
                    .is_some_and(|targets| !targets.is_null())
                {
                    if let Some(following_user_id) =
                        event.get("followingUserId").and_then(Value::as_str)
                    {
                        if participant.following_user_id.as_deref() != Some(following_user_id) {
                            previous_follow_target = participant.following_user_id.clone();
                        }
                        participant.following_user_id = Some(following_user_id.to_string());
                    } else if event.get("followingUserId").is_some() {
                        previous_follow_target = participant.following_user_id.clone();
                        participant.following_user_id = None;
                    }
                    let mut public_event = event.clone();
                    if let Some(object) = public_event.as_object_mut() {
                        object.remove("bounds");
                        object.remove("targetUserIds");
                    }
                    participant.updated = Some(public_event.to_string());
                }
                if let Some(previous_target) = previous_follow_target {
                    if let Some(participants) = presence.get_mut(board_id) {
                        clear_bounds_if_unfollowed(participants, &previous_target);
                    }
                }
            }
            "presence_left" => {
                if let Some(board_presence) = presence.get_mut(board_id) {
                    let previous_follow_target = board_presence
                        .get(connection_id)
                        .and_then(|participant| participant.following_user_id.clone());
                    board_presence.remove(connection_id);
                    if board_presence.is_empty() {
                        presence.remove(board_id);
                    } else if let Some(previous_target) = previous_follow_target {
                        clear_bounds_if_unfollowed(board_presence, &previous_target);
                    }
                }
            }
            _ => {}
        }
    }

    async fn presence_snapshot(&self, board_id: &str) -> Vec<String> {
        self.presence
            .lock()
            .await
            .get(board_id)
            .map(|participants| {
                participants
                    .values()
                    .flat_map(|participant| {
                        std::iter::once(participant.joined.clone())
                            .chain(participant.updated.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn followers_of(&self, board_id: &str, leader_user_id: &str) -> Vec<String> {
        let presence = self.presence.lock().await;
        let mut followers = HashSet::new();
        if let Some(participants) = presence.get(board_id) {
            for participant in participants.values() {
                if participant.following_user_id.as_deref() == Some(leader_user_id)
                    && participant.user_id != leader_user_id
                {
                    followers.insert(participant.user_id.clone());
                }
            }
        }
        followers.into_iter().collect()
    }

    async fn set_follow_target_if_acyclic(
        &self,
        board_id: &str,
        connection_id: &str,
        follower_user_id: &str,
        leader_user_id: Option<&str>,
    ) -> bool {
        let mut presence = self.presence.lock().await;
        let Some(participants) = presence.get_mut(board_id) else {
            return leader_user_id.is_none();
        };
        let Some(current) = participants.get_mut(connection_id) else {
            return false;
        };
        let previous = current.following_user_id.clone();
        current.following_user_id = leader_user_id.map(str::to_string);
        let Some(leader_user_id) = leader_user_id else {
            if let Some(previous_target) = previous {
                clear_bounds_if_unfollowed(participants, &previous_target);
            }
            return true;
        };

        let mut following_by_user = HashMap::<String, Vec<String>>::new();
        for participant in participants.values() {
            if let Some(target) = &participant.following_user_id {
                following_by_user
                    .entry(participant.user_id.clone())
                    .or_default()
                    .push(target.clone());
            }
        }
        let mut pending = vec![leader_user_id.to_string()];
        let mut visited = HashSet::new();
        while let Some(user_id) = pending.pop() {
            if user_id == follower_user_id {
                if let Some(current) = participants.get_mut(connection_id) {
                    current.following_user_id = previous;
                }
                return false;
            }
            if !visited.insert(user_id.clone()) {
                continue;
            }
            if let Some(targets) = following_by_user.get(&user_id) {
                pending.extend(targets.iter().cloned());
            }
        }
        if let Some(previous_target) = previous {
            if previous_target != leader_user_id {
                clear_bounds_if_unfollowed(participants, &previous_target);
            }
        }
        true
    }

    async fn latest_bounds_message(
        &self,
        board_id: &str,
        leader_user_id: &str,
        follower_user_id: &str,
    ) -> Option<String> {
        let presence = self.presence.lock().await;
        let participant = presence
            .get(board_id)?
            .values()
            .filter(|participant| {
                participant.user_id == leader_user_id && participant.bounds.is_some()
            })
            .max_by_key(|participant| participant.bounds_updated_at)?;
        let mut event: Value = serde_json::from_str(participant.updated.as_deref()?).ok()?;
        let object = event.as_object_mut()?;
        object.insert("bounds".to_string(), participant.bounds.clone()?);
        object.insert("targetUserIds".to_string(), json!([follower_user_id]));
        Some(event.to_string())
    }

    /// Notifies connected clients on every instance that a user's board access was revoked.
    pub async fn revoke_board_access(&self, board_id: &str, user_id: &str) {
        let message = serialize_server_message(&ServerMessage::AccessRevoked {
            user_id: user_id.to_string(),
            message: "Your permission to view this canvas has been revoked.".to_string(),
        });
        let room = self.room(board_id).await;
        if self.redis_publisher.is_none() {
            let _ = room.send(message);
        } else if let Err(error) = self.publish(board_id, message.clone()).await {
            tracing::error!(
                subsystem = "websocket",
                event = "redis_access_revocation_publish_failed",
                board_id,
                %error,
                "Failed to publish board access revocation"
            );
            let _ = room.send(message);
        }
    }

    /// Tells local clients to reload a snapshot after this instance may have missed events.
    async fn require_local_resync(&self) {
        let rooms = self.rooms.lock().await;
        let message = serialize_server_message(&ServerMessage::ResyncRequired);
        for sender in rooms.values() {
            let _ = sender.send(message.clone());
        }
    }
}

/// Subscribes to shared collaboration events and reconnects with bounded backoff on failure.
#[tracing::instrument(
    skip_all,
    fields(
        service = "sketchflow-api",
        environment = %crate::request_logging::app_environment(),
        subsystem = "websocket",
        component = "redis_subscriber"
    )
)]
async fn run_redis_subscriber(
    client: RedisClient,
    mut subscriber: redis::aio::PubSub,
    hub: CollaborationHub,
) {
    let mut retry_delay = Duration::from_millis(500);
    loop {
        let mut messages = subscriber.on_message();
        while let Some(message) = messages.next().await {
            match message.get_payload::<String>() {
                Ok(payload) => match serde_json::from_str::<RedisEvent>(&payload) {
                    Ok(event) => hub.publish_local(&event.board_id, event.message).await,
                    Err(error) => tracing::warn!(
                        event = "redis_event_malformed",
                        %error,
                        "Ignoring malformed Redis collaboration event"
                    ),
                },
                Err(error) => tracing::warn!(
                    event = "redis_payload_invalid",
                    %error,
                    "Ignoring invalid Redis collaboration payload"
                ),
            }
        }
        drop(messages);

        tracing::warn!(
            event = "redis_subscription_disconnected",
            retry_delay_ms = retry_delay.as_millis(),
            "Redis collaboration subscription disconnected; reconnecting"
        );
        tokio::time::sleep(retry_delay).await;
        match client.get_async_pubsub().await {
            Ok(mut next_subscriber) => match next_subscriber.subscribe(REDIS_CHANNEL).await {
                Ok(()) => {
                    subscriber = next_subscriber;
                    retry_delay = Duration::from_millis(500);
                    tracing::info!(
                        event = "redis_subscription_reconnected",
                        "Redis collaboration subscription reconnected"
                    );
                    hub.require_local_resync().await;
                }
                Err(error) => {
                    tracing::warn!(
                        event = "redis_resubscribe_failed",
                        %error,
                        "Failed to resubscribe to Redis collaboration channel"
                    );
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(15));
                }
            },
            Err(error) => {
                tracing::warn!(
                    event = "redis_reconnect_failed",
                    %error,
                    "Failed to reconnect Redis collaboration subscriber"
                );
                retry_delay = (retry_delay * 2).min(Duration::from_secs(15));
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
/// The canvas changes carried by an operation: full replacements and element deletions.
pub struct ElementBatch {
    pub upserts: Vec<Value>,
    pub deleted_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
/// Client requests accepted by the WebSocket protocol.
enum ClientMessage {
    /// Applies one revisioned set of canvas changes.
    ApplyOperation {
        #[serde(rename = "clientOperationId")]
        client_operation_id: String,
        #[serde(default, rename = "baseRevision")]
        base_revision: Option<i64>,
        batch: ElementBatch,
    },
    /// Shares transient cursor and selection state with other board participants.
    Presence {
        cursor: Option<Point>,
        #[serde(default, rename = "selectedIds")]
        selected_ids: Vec<String>,
        #[serde(default, rename = "followingUserId")]
        following_user_id: Option<String>,
        #[serde(default)]
        bounds: Option<SceneBounds>,
    },
    /// Broadcasts a temporary canvas state without persisting it.
    Preview { sequence: u64, batch: ElementBatch },
    /// Answers the application-level heartbeat without changing board state.
    Ping,
}

/// A cursor location in canvas/world coordinates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Point {
    x: f64,
    y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SceneBounds {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
/// Events sent by the server to collaboration clients.
enum ServerMessage {
    /// Identifies this connection and its permissions before the initial snapshot.
    Connected {
        board_id: String,
        connection_id: String,
        role: String,
    },
    /// Supplies the current persisted document and revision for initial sync.
    Snapshot {
        board_id: String,
        revision: i64,
        elements: Vec<Value>,
    },
    /// Confirms a committed operation and broadcasts its assigned revision.
    OperationApplied {
        revision: i64,
        client_operation_id: String,
        actor_id: String,
        batch: ElementBatch,
    },
    /// Relays a temporary canvas state to peers without changing the document.
    PreviewUpdated {
        connection_id: String,
        user_id: String,
        sequence: u64,
        batch: ElementBatch,
    },
    /// Announces a newly connected participant.
    PresenceJoined {
        connection_id: String,
        user_id: String,
        name: Option<String>,
        image: Option<String>,
    },
    /// Updates a participant's ephemeral cursor and selection.
    PresenceUpdated {
        connection_id: String,
        user_id: String,
        name: Option<String>,
        image: Option<String>,
        cursor: Option<Point>,
        selected_ids: Vec<String>,
        following_user_id: Option<String>,
        bounds: Option<SceneBounds>,
        target_user_ids: Option<Vec<String>>,
    },
    /// Removes a participant from the live presence list.
    PresenceLeft {
        connection_id: String,
        user_id: String,
    },
    /// Removes a participant from a board immediately after access is revoked.
    AccessRevoked { user_id: String, message: String },
    /// Response to a client heartbeat.
    Pong,
    /// Reports a rejected request or protocol problem.
    Error { message: String },
    /// Indicates that the client must fetch a fresh snapshot before continuing.
    ResyncRequired,
    /// Tells clients that a board comment thread changed so they refetch comments.
    CommentsChanged {
        actor_id: String,
        comment_id: String,
        action: String,
    },
}

/// REST response body containing a consistent board snapshot and its revision.
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotResponse {
    pub board_id: String,
    pub revision: i64,
    pub elements: Vec<Value>,
}

/// Minimal database projection for a canvas element in a snapshot.
#[derive(Debug, sqlx::FromRow)]
struct ElementRow {
    data: Value,
}

/// Fetches a board snapshot and its collaboration revision.
#[utoipa::path(
    get,
    path = "/api/boards/{boardId}/snapshot",
    tag = "collaboration",
    params(("boardId" = String, Path, description = "Board ID")),
    responses(
        (status = 200, description = "Current board snapshot", body = SnapshotResponse),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Insufficient board role"),
        (status = 404, description = "Board not found")
    )
)]
pub async fn snapshot(
    State(state): State<AppState>,
    Path(board_id): Path<String>,
    cookies: Cookies,
) -> AppResult<Json<SnapshotResponse>> {
    let total_started = Instant::now();
    let auth_started = Instant::now();
    // Viewer permission is enough to read a document, but never to submit edits.
    let user = session::require_current_user(&cookies, &state).await?;
    let auth_ms = auth_started.elapsed().as_secs_f64() * 1000.0;

    let authorization_started = Instant::now();
    authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let authorization_ms = authorization_started.elapsed().as_secs_f64() * 1000.0;

    let revision_lookup_started = Instant::now();
    let revision = sqlx::query_scalar::<_, i64>(
        "SELECT revision FROM board_collaboration_state WHERE board_id = $1",
    )
    .bind(&board_id)
    .fetch_optional(&state.db)
    .await?;
    let revision_lookup_ms = revision_lookup_started.elapsed().as_secs_f64() * 1000.0;

    let mut snapshot_cache_read_ms = 0.0;
    let mut snapshot_cache_hit = false;
    let mut cached_snapshot = None;
    if let Some(revision) = revision {
        let cache_key = snapshot_cache_key(&board_id, revision);
        let cache_read_started = Instant::now();
        match state.cache.get_json::<SnapshotResponse>(&cache_key).await {
            Ok(Some(snapshot))
                if snapshot.board_id == board_id && snapshot.revision == revision =>
            {
                cached_snapshot = Some(snapshot);
            }
            Ok(Some(_)) => tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_value_mismatch",
                cache = "board_snapshot",
                "Ignoring snapshot cache entry with mismatched revision"
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_read_failed",
                cache = "board_snapshot",
                %error,
                "Falling back to PostgreSQL for board snapshot"
            ),
        }
        snapshot_cache_read_ms = cache_read_started.elapsed().as_secs_f64() * 1000.0;
    }

    let mut snapshot_load_ms = 0.0;
    let mut snapshot_cache_write_ms = 0.0;
    let result = if let Some(snapshot) = cached_snapshot {
        snapshot_cache_hit = true;
        snapshot
    } else {
        let snapshot_load_started = Instant::now();
        let result = load_snapshot(&state, &board_id).await?;
        snapshot_load_ms = snapshot_load_started.elapsed().as_secs_f64() * 1000.0;

        let cache_key = snapshot_cache_key(&board_id, result.revision);
        let cache_write_started = Instant::now();
        if let Err(error) = state
            .cache
            .set_json(
                &cache_key,
                &result,
                Duration::from_secs(SNAPSHOT_CACHE_TTL_SECONDS),
            )
            .await
        {
            tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_write_failed",
                cache = "board_snapshot",
                %error,
                "Board snapshot was not cached"
            );
        }
        snapshot_cache_write_ms = cache_write_started.elapsed().as_secs_f64() * 1000.0;
        result
    };

    tracing::info!(
        subsystem = "collaboration",
        event = "snapshot_timing",
        auth_ms,
        authorization_ms,
        revision_lookup_ms,
        snapshot_cache_read_ms,
        snapshot_cache_hit,
        snapshot_load_ms,
        snapshot_cache_write_ms,
        element_count = result.elements.len(),
        total_ms = total_started.elapsed().as_secs_f64() * 1000.0,
        "Snapshot stage timings"
    );

    Ok(Json(result))
}

pub(crate) fn snapshot_cache_key(board_id: &str, revision: i64) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:board-snapshot:{board_id}:{revision}",
        crate::request_logging::app_environment()
    )
}

/// Opens an authenticated, board-scoped WebSocket for document operations and presence.
pub async fn websocket(
    State(state): State<AppState>,
    Path(board_id): Path<String>,
    cookies: Cookies,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    request_id: Option<Extension<RequestId>>,
    bearer: Option<Extension<BearerSession>>,
) -> AppResult<Response> {
    // WebSockets do not receive browser CORS enforcement, so validate Origin explicitly.
    validate_origin(&state, &headers, bearer.is_some())?;
    let user = session::require_current_user(&cookies, &state).await?;
    let access =
        authz::require_board_role(&state.db, &board_id, &user.id, BoardRole::Viewer).await?;
    let is_pro = crate::editor::store::board_is_pro(&state.db, &board_id).await?;
    let request_id = request_id
        .map(|Extension(request_id)| request_id.0)
        .unwrap_or_else(crate::request_logging::generate_request_id);
    Ok(ws
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            handle_socket(
                socket,
                state,
                board_id,
                user,
                access.role,
                is_pro,
                request_id,
            )
        }))
}

/// Rejects browser WebSocket handshakes from origins outside the configured allowlist.
fn validate_origin(state: &AppState, headers: &HeaderMap, bearer: bool) -> AppResult<()> {
    if origin_allowed(&state.config.cors_allowed_origins, headers, bearer) {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "WebSocket origin is not allowed.".to_string(),
        ))
    }
}

/// A browser always sends Origin on a WebSocket, and it must be one of ours,
/// so another site can't open the socket with a visitor's cookie. The mobile
/// app sends no Origin; it is let in only when it signed in with a bearer
/// token, which a browser can't attach to a WebSocket.
fn origin_allowed(allowed_origins: &[String], headers: &HeaderMap, bearer: bool) -> bool {
    match headers.get(ORIGIN) {
        None => bearer,
        Some(origin) => origin
            .to_str()
            .is_ok_and(|origin| allowed_origins.iter().any(|allowed| allowed == origin)),
    }
}

#[tracing::instrument(
    skip_all,
    fields(
        service = "sketchflow-api",
        environment = %crate::request_logging::app_environment(),
        request_id = %request_id,
        subsystem = "websocket",
        board_id = %board_id,
        user_id = %user.id,
        connection_id = tracing::field::Empty
    )
)]
async fn handle_socket(
    mut socket: WebSocket,
    state: AppState,
    board_id: String,
    user: User,
    role: BoardRole,
    mut is_pro: bool,
    request_id: String,
) {
    let connection_started = Instant::now();
    let connection_id = cuid2::create_id();
    let presence_name = display_presence_name(user.name.as_deref(), &user.email);
    tracing::Span::current().record("connection_id", tracing::field::display(&connection_id));
    tracing::info!(event = "connection_started", "WebSocket connection started");
    // Subscribe before reading the snapshot so updates arriving during sync are buffered.
    let (room_tx, mut room_rx) = state.collaboration.subscribe(&board_id).await;

    let snapshot = match load_snapshot(&state, &board_id).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(
                event = "connection_failed",
                reason = "snapshot_failed",
                %error,
                "WebSocket connection setup failed"
            );
            let _ = send_message(
                &mut socket,
                &ServerMessage::Error {
                    message: error.to_string(),
                },
            )
            .await;
            drop(room_rx);
            state
                .collaboration
                .remove_if_empty(&board_id, &room_tx)
                .await;
            return;
        }
    };

    let connected = ServerMessage::Connected {
        board_id: board_id.clone(),
        connection_id: connection_id.clone(),
        role: role.as_str().to_string(),
    };
    // Send connection metadata and the initial document before announcing presence.
    if send_message(&mut socket, &connected).await.is_err()
        || send_message(
            &mut socket,
            &ServerMessage::Snapshot {
                board_id: board_id.clone(),
                revision: snapshot.revision,
                elements: snapshot.elements,
            },
        )
        .await
        .is_err()
    {
        tracing::warn!(
            event = "connection_failed",
            reason = "initial_sync_failed",
            "WebSocket initial synchronization failed"
        );
        drop(room_rx);
        state
            .collaboration
            .remove_if_empty(&board_id, &room_tx)
            .await;
        return;
    }

    for presence_message in state.collaboration.presence_snapshot(&board_id).await {
        if socket
            .send(Message::Text(presence_message.into()))
            .await
            .is_err()
        {
            tracing::warn!(
                event = "connection_failed",
                reason = "presence_sync_failed",
                "WebSocket presence synchronization failed"
            );
            drop(room_rx);
            state
                .collaboration
                .remove_if_empty(&board_id, &room_tx)
                .await;
            return;
        }
    }

    publish_message(
        &state.collaboration,
        &board_id,
        &room_tx,
        &ServerMessage::PresenceJoined {
            connection_id: connection_id.clone(),
            user_id: user.id.clone(),
            name: Some(presence_name.clone()),
            image: user.image.clone(),
        },
    )
    .await;
    tracing::info!(event = "connection_established", "WebSocket connected");

    let (mut socket_sender, mut socket_receiver) = socket.split();
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<Message>(64);
    let writer_task = tokio::spawn(async move {
        while let Some(message) = outgoing_rx.recv().await {
            if socket_sender.send(message).await.is_err() {
                break;
            }
        }
    });

    let mut rate_window = Instant::now();
    let mut messages_in_window = 0;
    let mut last_activity = Instant::now();
    let mut heartbeat_check = tokio::time::interval(Duration::from_secs(15));
    heartbeat_check.tick().await;
    // Refresh membership so removed or downgraded users lose access on open sockets.
    let mut authorization_check = tokio::time::interval(Duration::from_secs(30));
    authorization_check.tick().await;

    let mut disconnect_reason = "socket_ended";
    loop {
        tokio::select! {
            incoming = socket_receiver.next() => {
                let Some(Ok(message)) = incoming else {
                    disconnect_reason = "socket_closed_or_receive_failed";
                    break;
                };
                last_activity = Instant::now();
                match message {
                    Message::Text(text) => {
                        let now = Instant::now();
                        if now.duration_since(rate_window) >= Duration::from_secs(1) {
                            rate_window = now;
                            messages_in_window = 0;
                        }
                        messages_in_window += 1;
                        if messages_in_window > MAX_MESSAGES_PER_SECOND {
                            disconnect_reason = "rate_limited";
                            tracing::warn!(
                                event = "collaboration_rate_limited",
                                "Collaboration client exceeded its message rate"
                            );
                            let _ = queue_message(&outgoing_tx, &ServerMessage::Error {
                                message: "Too many collaboration messages.".to_string(),
                            });
                            break;
                        }

                        let envelope = match serde_json::from_str::<Value>(text.as_str()) {
                            Ok(value) => value,
                            Err(_) => {
                                tracing::warn!(
                                    event = "collaboration_message_rejected",
                                    reason = "invalid_json",
                                    payload_bytes = text.len(),
                                    "Rejected malformed collaboration message"
                                );
                                if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                    message: "Invalid collaboration message.".to_string(),
                                }) {
                                    break;
                                }
                                continue;
                            }
                        };
                        if envelope
                            .get("protocolVersion")
                            .and_then(Value::as_u64)
                            != Some(PROTOCOL_VERSION)
                        {
                            tracing::warn!(
                                event = "collaboration_message_rejected",
                                reason = "unsupported_protocol_version",
                                "Rejected unsupported collaboration protocol version"
                            );
                            if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                message: "Unsupported collaboration protocol version.".to_string(),
                            }) {
                                break;
                            }
                            continue;
                        }
                        // Decode only after the envelope version is known to be supported.
                        let client_message = match serde_json::from_value::<ClientMessage>(envelope) {
                            Ok(message) => message,
                            Err(_) => {
                                tracing::warn!(
                                    event = "collaboration_message_rejected",
                                    reason = "invalid_message_shape",
                                    "Rejected invalid collaboration message"
                                );
                                if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                    message: "Invalid collaboration message.".to_string(),
                                }) {
                                    break;
                                }
                                continue;
                            }
                        };
                        let message_type = match &client_message {
                            ClientMessage::ApplyOperation { .. } => "apply_operation",
                            ClientMessage::Preview { .. } => "preview",
                            ClientMessage::Presence { .. } => "presence",
                            ClientMessage::Ping => "ping",
                        };
                        tracing::debug!(
                            event = "collaboration_event_received",
                            message_type,
                            payload_bytes = text.len(),
                            "Collaboration event received"
                        );
                        match client_message {
                            ClientMessage::ApplyOperation { client_operation_id, base_revision, batch } => {
                                // Reject viewers early, then re-check database authorization before each write.
                                if role < BoardRole::Editor {
                                    if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                        message: "You do not have permission to edit this board.".to_string(),
                                    }) {
                                        break;
                                    }
                                    continue;
                                }
                                let operation = async {
                                    authz::require_board_role(
                                        &state.db,
                                        &board_id,
                                        &user.id,
                                        BoardRole::Editor,
                                    )
                                    .await?;
                                    let svg_limit = if crate::editor::schema::contains_svg(
                                        &batch.upserts,
                                    ) {
                                        crate::editor::schema::svg_element_limit(
                                            crate::editor::store::board_is_pro(
                                                &state.db, &board_id,
                                            )
                                            .await?,
                                        )
                                    } else {
                                        crate::editor::schema::SVG_ELEMENT_PRO_MAX
                                    };
                                    let batch = validate_operation_with_svg_limit(
                                        &client_operation_id,
                                        batch,
                                        svg_limit,
                                    )?;
                                    persist_operation(
                                        &state,
                                        &board_id,
                                        &user.id,
                                        &client_operation_id,
                                        base_revision,
                                        batch,
                                    )
                                    .await
                                }
                                .await;
                                match operation {
                                    // Persist before publishing so peers never observe an uncommitted change.
                                    Ok(operation) => {
                                        tracing::info!(
                                            subsystem = "board_sync",
                                            event = "collaboration_operation_applied",
                                            board_id = %board_id,
                                            request_id = %request_id,
                                            actor_id = %user.id,
                                            outcome = if operation.replayed { "replayed" } else { "applied" },
                                            revision = operation.revision,
                                            upsert_count = operation.batch.upserts.len(),
                                            delete_count = operation.batch.deleted_ids.len(),
                                            replayed = operation.replayed,
                                            "Collaboration operation applied"
                                        );
                                        publish_message(
                                            &state.collaboration,
                                            &board_id,
                                            &room_tx,
                                            &ServerMessage::OperationApplied {
                                                revision: operation.revision,
                                                client_operation_id: operation.client_operation_id,
                                                actor_id: operation.actor_id,
                                                batch: operation.batch,
                                            },
                                        ).await
                                    }
                                    Err(error) => {
                                        let outcome = match &error {
                                            crate::error::AppError::RevisionConflict { .. } => {
                                                "revision_conflict"
                                            }
                                            crate::error::AppError::Conflict(message)
                                                if message.starts_with("Client operation ID") =>
                                            {
                                                "operation_id_reused"
                                            }
                                            crate::error::AppError::Conflict(_) => "conflict",
                                            _ => "failed",
                                        };
                                        tracing::warn!(
                                            subsystem = "board_sync",
                                            event = "collaboration_operation_failed",
                                            board_id = %board_id,
                                            request_id = %request_id,
                                            actor_id = %user.id,
                                            outcome,
                                            reason = "operation_rejected_or_persistence_failed",
                                            "Collaboration operation failed"
                                        );
                                        if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                            message: error.to_string(),
                                        }) {
                                            break;
                                        }
                                    }
                                }
                            }
                            ClientMessage::Preview { sequence, batch } => {
                                if role < BoardRole::Editor {
                                    let _ = queue_message(
                                        &outgoing_tx,
                                        &ServerMessage::Error {
                                            message: "You do not have permission to publish previews."
                                                .to_string(),
                                        },
                                    );
                                    break;
                                }
                                match validate_preview_with_svg_limit(
                                    batch,
                                    crate::editor::schema::svg_element_limit(is_pro),
                                ) {
                                    Ok(batch) => publish_message(
                                        &state.collaboration,
                                        &board_id,
                                        &room_tx,
                                        &ServerMessage::PreviewUpdated {
                                            connection_id: connection_id.clone(),
                                            user_id: user.id.clone(),
                                            sequence,
                                            batch,
                                        },
                                    ).await,
                                    Err(error) => {
                                        if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                            message: error.to_string(),
                                        }) {
                                            break;
                                        }
                                    }
                                }
                            }
                            ClientMessage::Presence {
                                cursor,
                                selected_ids,
                                following_user_id,
                                bounds,
                            } => {
                                match validate_presence(
                                    cursor,
                                    selected_ids,
                                    following_user_id,
                                    bounds,
                                ) {
                                    Ok((cursor, selected_ids, following_user_id, bounds)) => {
                                        if following_user_id.as_deref() == Some(user.id.as_str()) {
                                            if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                                message: "You cannot follow yourself.".to_string(),
                                            }) {
                                                break;
                                            }
                                            continue;
                                        }
                                        if !state
                                            .collaboration
                                            .set_follow_target_if_acyclic(
                                                &board_id,
                                                &connection_id,
                                                &user.id,
                                                following_user_id.as_deref(),
                                            )
                                            .await
                                        {
                                            if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                                message: "Can't follow: that would create a follow loop.".to_string(),
                                            }) {
                                                break;
                                            }
                                            continue;
                                        }
                                        publish_message(
                                            &state.collaboration,
                                            &board_id,
                                            &room_tx,
                                            &ServerMessage::PresenceUpdated {
                                                connection_id: connection_id.clone(),
                                                user_id: user.id.clone(),
                                                name: Some(presence_name.clone()),
                                                image: user.image.clone(),
                                                cursor: cursor.clone(),
                                                selected_ids: selected_ids.clone(),
                                                following_user_id: following_user_id.clone(),
                                                bounds: None,
                                                target_user_ids: None,
                                            },
                                        ).await;

                                        if let Some(leader_user_id) = following_user_id.as_deref() {
                                            if let Some(cached) = state
                                                .collaboration
                                                .latest_bounds_message(
                                                    &board_id,
                                                    leader_user_id,
                                                    &user.id,
                                                )
                                                .await
                                            {
                                                publish_serialized_message(
                                                    &state.collaboration,
                                                    &board_id,
                                                    &room_tx,
                                                    cached,
                                                )
                                                .await;
                                            }
                                        }

                                        if let Some(bounds) = bounds {
                                            let followers = state
                                                .collaboration
                                                .followers_of(&board_id, &user.id)
                                                .await;
                                            if !followers.is_empty() {
                                                publish_message(
                                                    &state.collaboration,
                                                    &board_id,
                                                    &room_tx,
                                                    &ServerMessage::PresenceUpdated {
                                                        connection_id: connection_id.clone(),
                                                        user_id: user.id.clone(),
                                                        name: Some(presence_name.clone()),
                                                        image: user.image.clone(),
                                                        cursor,
                                                        selected_ids,
                                                        following_user_id,
                                                        bounds: Some(bounds),
                                                        target_user_ids: Some(followers),
                                                    },
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        if !queue_message(&outgoing_tx, &ServerMessage::Error {
                                            message: error.to_string(),
                                        }) {
                                            break;
                                        }
                                    }
                                }
                            }
                            ClientMessage::Ping => {
                                if !queue_message(&outgoing_tx, &ServerMessage::Pong) {
                                    break;
                                }
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        if outgoing_tx.try_send(Message::Pong(payload)).is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => {
                        disconnect_reason = "client_closed";
                        break;
                    }
                    Message::Binary(_) => {
                        tracing::warn!(
                            event = "collaboration_message_rejected",
                            reason = "binary_message_unsupported",
                            "Rejected binary collaboration message"
                        );
                        if !queue_message(&outgoing_tx, &ServerMessage::Error {
                            message: "Binary collaboration messages are not supported.".to_string(),
                        }) {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                }
            }
            _ = authorization_check.tick() => {
                match authz::get_board_access(&state.db, &board_id, &user.id).await {
                    Ok(Some(access)) if access.role >= BoardRole::Viewer => {
                        match crate::editor::store::board_is_pro(&state.db, &board_id).await {
                            Ok(current_plan) => is_pro = current_plan,
                            Err(error) => {
                                tracing::warn!(
                                    event = "connection_plan_check_failed",
                                    error = %error,
                                    "Failed to refresh collaboration plan"
                                );
                                disconnect_reason = "plan_check_failed";
                                break;
                            }
                        }
                    }
                    Ok(_) => {
                        disconnect_reason = "authorization_revoked";
                        tracing::info!(
                            event = "connection_authorization_revoked",
                            "Closing collaboration connection after access revocation"
                        );
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(
                            event = "connection_authorization_check_failed",
                            error = %error,
                            "Failed to refresh collaboration authorization"
                        );
                        disconnect_reason = "authorization_check_failed";
                        break;
                    }
                }
            }
            _ = heartbeat_check.tick() => {
                if last_activity.elapsed() > Duration::from_secs(60) {
                    tracing::info!(
                        event = "connection_idle_timeout",
                        "Closing inactive collaboration connection"
                    );
                    disconnect_reason = "idle_timeout";
                    break;
                }
            }
            outgoing = room_rx.recv() => {
                match outgoing {
                    Ok(text) => {
                        if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            if !message_is_for_user(&value, &user.id) {
                                continue;
                            }
                        }
                        if outgoing_tx
                            .try_send(Message::Text(text.into()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // A slow socket may have missed events; disconnect it so it can resync.
                        disconnect_reason = "client_lagged";
                        tracing::warn!(
                            event = "connection_client_lagged",
                            "Disconnecting slow collaboration client"
                        );
                        let _ = queue_message(&outgoing_tx, &ServerMessage::ResyncRequired);
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        disconnect_reason = "room_closed";
                        break;
                    }
                }
            }
        }
    }

    publish_message(
        &state.collaboration,
        &board_id,
        &room_tx,
        &ServerMessage::PresenceLeft {
            connection_id,
            user_id: user.id,
        },
    )
    .await;
    tracing::info!(
        event = "connection_disconnected",
        reason = disconnect_reason,
        duration_ms = connection_started.elapsed().as_millis() as u64,
        "WebSocket disconnected"
    );
    drop(outgoing_tx);
    writer_task.abort();
    let _ = writer_task.await;
    // Broadcast departure before releasing the room receiver and its resources.
    drop(room_rx);
    state
        .collaboration
        .remove_if_empty(&board_id, &room_tx)
        .await;
}

/// Checks operation IDs, batch limits, element types, and duplicate IDs before persistence.
pub(crate) fn validate_operation(
    client_operation_id: &str,
    batch: ElementBatch,
) -> AppResult<ElementBatch> {
    validate_operation_with_svg_limit(
        client_operation_id,
        batch,
        crate::editor::schema::SVG_ELEMENT_PRO_MAX,
    )
}

pub(super) fn validate_operation_with_svg_limit(
    client_operation_id: &str,
    batch: ElementBatch,
    svg_element_max: usize,
) -> AppResult<ElementBatch> {
    // Operation IDs are constrained because they are persisted as idempotency keys.
    if client_operation_id.is_empty()
        || client_operation_id.len() > 128
        || !client_operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(AppError::BadRequest(
            "Invalid client operation ID.".to_string(),
        ));
    }
    // Bound each batch and require actual content before iterating its elements.
    if batch.upserts.len() > MAX_BATCH_ELEMENTS || batch.deleted_ids.len() > MAX_BATCH_ELEMENTS {
        return Err(AppError::BadRequest(
            "Operation contains too many elements.".to_string(),
        ));
    }
    if batch.upserts.is_empty() && batch.deleted_ids.is_empty() {
        return Err(AppError::BadRequest(
            "Operation must change at least one element.".to_string(),
        ));
    }

    // An element may be changed or deleted only once within one batch.
    let mut ids = HashSet::new();
    for element in &batch.upserts {
        let id = element
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or_else(|| AppError::BadRequest("Invalid element ID.".to_string()))?;
        let element_type = element
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::BadRequest("Invalid element type.".to_string()))?;
        if !ALLOWED_ELEMENT_TYPES.contains(&element_type) {
            return Err(AppError::BadRequest(
                "Unsupported canvas element type.".to_string(),
            ));
        }
        if element_type == "svg" {
            crate::editor::schema::element_with_svg_limit(element, "element", svg_element_max)
                .map_err(|detail| AppError::BadRequest(format!("Invalid SVG element: {detail}")))?;
        }
        if !ids.insert(id.to_string()) {
            return Err(AppError::BadRequest(
                "Operation contains duplicate element IDs.".to_string(),
            ));
        }
    }
    for id in &batch.deleted_ids {
        if id.is_empty() || id.len() > 128 || !ids.insert(id.clone()) {
            return Err(AppError::BadRequest(
                "Operation contains an invalid or duplicate element ID.".to_string(),
            ));
        }
    }
    Ok(batch)
}

#[cfg(test)]
fn validate_preview(batch: ElementBatch) -> AppResult<ElementBatch> {
    validate_preview_with_svg_limit(batch, crate::editor::schema::SVG_ELEMENT_PRO_MAX)
}

fn validate_preview_with_svg_limit(
    batch: ElementBatch,
    svg_element_max: usize,
) -> AppResult<ElementBatch> {
    if batch.upserts.is_empty() && batch.deleted_ids.is_empty() {
        return Ok(batch);
    }
    validate_operation_with_svg_limit("preview", batch, svg_element_max)
}

/// Checks transient cursor and selection values before they are broadcast.
fn validate_presence(
    cursor: Option<Point>,
    selected_ids: Vec<String>,
    following_user_id: Option<String>,
    bounds: Option<SceneBounds>,
) -> AppResult<(
    Option<Point>,
    Vec<String>,
    Option<String>,
    Option<SceneBounds>,
)> {
    // Presence is ephemeral, but still bounded and checked before being fanned out.
    if selected_ids.len() > MAX_SELECTION_SIZE
        || selected_ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 128)
    {
        return Err(AppError::BadRequest(
            "Invalid presence selection.".to_string(),
        ));
    }
    if cursor
        .as_ref()
        .is_some_and(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return Err(AppError::BadRequest("Invalid cursor position.".to_string()));
    }
    if following_user_id
        .as_ref()
        .is_some_and(|user_id| user_id.is_empty() || user_id.len() > 128)
    {
        return Err(AppError::BadRequest("Invalid follow target.".to_string()));
    }
    if bounds.as_ref().is_some_and(|bounds| {
        !bounds.x1.is_finite()
            || !bounds.y1.is_finite()
            || !bounds.x2.is_finite()
            || !bounds.y2.is_finite()
            || bounds.x1 >= bounds.x2
            || bounds.y1 >= bounds.y2
    }) {
        return Err(AppError::BadRequest("Invalid viewport bounds.".to_string()));
    }
    Ok((cursor, selected_ids, following_user_id, bounds))
}

fn display_presence_name(name: Option<&str>, email: &str) -> String {
    name.map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| {
            email
                .split_once('@')
                .map(|(username, _)| username.trim())
                .filter(|username| !username.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "User".to_string())
}

/// Reads board elements with the revision that identifies their persisted state.
pub(crate) async fn load_snapshot(state: &AppState, board_id: &str) -> AppResult<SnapshotResponse> {
    // Older boards may not yet have a collaboration revision row.
    sqlx::query(
        r#"INSERT INTO board_collaboration_state (board_id, revision)
           SELECT id, 0 FROM boards WHERE id = $1
           ON CONFLICT (board_id) DO NOTHING"#,
    )
    .bind(board_id)
    .execute(&state.db)
    .await?;

    let mut tx = state.db.begin().await?;
    // Read revision and elements from one database snapshot so they cannot disagree.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let revision = sqlx::query_scalar::<_, i64>(
        "SELECT revision FROM board_collaboration_state WHERE board_id = $1",
    )
    .bind(board_id)
    .fetch_one(&mut *tx)
    .await?;
    let rows = sqlx::query_as::<_, ElementRow>(
        "SELECT data FROM board_elements WHERE board_id = $1 ORDER BY created_at ASC, element_id ASC",
    )
    .bind(board_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(SnapshotResponse {
        board_id: board_id.to_string(),
        revision,
        elements: rows.into_iter().map(|row| row.data).collect(),
    })
}

/// Applies and records one operation atomically, allocating its board revision.
async fn persist_operation(
    state: &AppState,
    board_id: &str,
    actor_id: &str,
    client_operation_id: &str,
    base_revision: Option<i64>,
    batch: ElementBatch,
) -> AppResult<crate::editor::store::AppliedOperation> {
    let operation = crate::editor::store::apply_patch(
        &state.db,
        board_id,
        actor_id,
        client_operation_id,
        base_revision,
        batch,
    )
    .await?;
    if !operation.replayed {
        crate::editor::store::maybe_create_auto_version(&state.db, board_id, actor_id).await;
    }
    Ok(operation)
}

pub async fn broadcast_editor_operation(
    hub: &CollaborationHub,
    board_id: &str,
    operation: &crate::editor::store::AppliedOperation,
    resync: bool,
) {
    if operation.replayed {
        return;
    }
    let room = hub.room(board_id).await;
    publish_message(
        hub,
        board_id,
        &room,
        &ServerMessage::OperationApplied {
            revision: operation.revision,
            client_operation_id: operation.client_operation_id.clone(),
            actor_id: operation.actor_id.clone(),
            batch: operation.batch.clone(),
        },
    )
    .await;
    if resync {
        publish_message(hub, board_id, &room, &ServerMessage::ResyncRequired).await;
    }
}

/// Tells every live client on a board that its comments changed.
///
/// The event carries no comment content: comment payloads are viewer-specific
/// (edit rights, unread state), so clients refetch the list themselves.
pub async fn broadcast_comments_changed(
    hub: &CollaborationHub,
    board_id: &str,
    actor_id: &str,
    comment_id: &str,
    action: &str,
) {
    let room = hub.room(board_id).await;
    publish_message(
        hub,
        board_id,
        &room,
        &ServerMessage::CommentsChanged {
            actor_id: actor_id.to_owned(),
            comment_id: comment_id.to_owned(),
            action: action.to_owned(),
        },
    )
    .await;
}

/// Serializes and sends one protocol-versioned message to a WebSocket.
async fn send_message(socket: &mut WebSocket, message: &ServerMessage) -> Result<(), axum::Error> {
    let json = serialize_server_message(message);
    socket.send(Message::Text(json.into())).await
}

/// Queues a protocol message without blocking the connection's read loop.
fn queue_message(sender: &mpsc::Sender<Message>, message: &ServerMessage) -> bool {
    sender
        .try_send(Message::Text(serialize_server_message(message).into()))
        .is_ok()
}

/// Fans an event out locally or through Redis, asking local clients to resync on failure.
async fn publish_message(
    hub: &CollaborationHub,
    board_id: &str,
    local_sender: &broadcast::Sender<String>,
    message: &ServerMessage,
) {
    let json = serialize_server_message(message);
    publish_serialized_message(hub, board_id, local_sender, json).await;
}

async fn publish_serialized_message(
    hub: &CollaborationHub,
    board_id: &str,
    local_sender: &broadcast::Sender<String>,
    json: String,
) {
    hub.record_presence(board_id, &json).await;
    if hub.redis_publisher.is_none() {
        // Without Redis, this process is the complete collaboration cluster.
        let _ = local_sender.send(json);
        return;
    }
    // With Redis, this instance's subscriber delivers the event locally as well as remotely.
    if let Err(error) = hub.publish(board_id, json).await {
        tracing::error!(
            subsystem = "websocket",
            event = "collaboration_event_publish_failed",
            board_id,
            %error,
            "Failed to publish collaboration event; local clients must resync"
        );
        let resync = serialize_server_message(&ServerMessage::ResyncRequired);
        let _ = local_sender.send(resync);
    }
}

/// Converts a server event to the common JSON envelope used by every transport.
fn serialize_server_message(message: &ServerMessage) -> String {
    // Attach the protocol version uniformly so every server event is versioned.
    let mut value = serde_json::to_value(message).expect("server message is serializable");
    value
        .as_object_mut()
        .expect("server messages serialize as objects")
        .insert("protocolVersion".to_string(), json!(PROTOCOL_VERSION));
    serde_json::to_string(&value).expect("server message is serializable")
}

/// Maps database authorization roles to the stable role names in the wire protocol.
impl BoardRole {
    fn as_str(self) -> &'static str {
        match self {
            BoardRole::Viewer => "viewer",
            BoardRole::Editor => "editor",
            BoardRole::Owner => "owner",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_origin_must_be_ours_and_only_bearer_sessions_may_omit_it() {
        let allowed = vec!["https://sketchflow.online".to_string()];
        let with_origin = |origin: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, origin.parse().unwrap());
            headers
        };
        let ours = with_origin("https://sketchflow.online");
        let other = with_origin("https://evil.example");
        let none = HeaderMap::new();

        assert!(origin_allowed(&allowed, &ours, false));
        assert!(!origin_allowed(&allowed, &other, false));
        // A bearer token doesn't excuse a foreign Origin.
        assert!(!origin_allowed(&allowed, &other, true));
        // No Origin: the mobile app with its bearer token, never a cookie.
        assert!(origin_allowed(&allowed, &none, true));
        assert!(!origin_allowed(&allowed, &none, false));
    }

    fn element(id: &str, element_type: &str) -> Value {
        json!({"id": id, "type": element_type})
    }

    fn svg_element(id: &str, text_len: usize) -> Value {
        json!({
            "id": id,
            "type": "svg",
            "x": 0,
            "y": 0,
            "width": 100,
            "height": 100,
            "rotation": 0,
            "strokeColor": "#000",
            "backgroundColor": "transparent",
            "strokeWidth": 1,
            "opacity": 1,
            "fillStyle": "solid",
            "strokeStyle": "solid",
            "roughness": 0,
            "seed": 1,
            "groupId": null,
            "frameId": null,
            "zIndex": 0,
            "locked": false,
            "svg": format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\"><text>{}</text></svg>",
                "x".repeat(text_len)
            )
        })
    }

    #[test]
    fn validates_well_formed_element_batches() {
        let batch = ElementBatch {
            upserts: vec![element("el-1", "rectangle")],
            deleted_ids: vec!["el-2".to_string()],
        };
        assert!(validate_operation("client-1", batch).is_ok());
    }

    #[test]
    fn collaboration_operations_use_the_account_svg_limit() {
        let batch = || ElementBatch {
            upserts: vec![svg_element(
                "svg-1",
                crate::editor::schema::SVG_ELEMENT_FREE_MAX + 1,
            )],
            deleted_ids: vec![],
        };

        assert!(validate_operation_with_svg_limit(
            "client-1",
            batch(),
            crate::editor::schema::svg_element_limit(false),
        )
        .is_err());
        assert!(validate_operation_with_svg_limit(
            "client-1",
            batch(),
            crate::editor::schema::svg_element_limit(true),
        )
        .is_ok());
    }

    #[test]
    fn rejects_duplicate_or_unsupported_elements() {
        let duplicate = ElementBatch {
            upserts: vec![element("same", "rectangle"), element("same", "ellipse")],
            deleted_ids: vec![],
        };
        assert!(validate_operation("client-1", duplicate).is_err());

        let unsupported = ElementBatch {
            upserts: vec![element("el-1", "script")],
            deleted_ids: vec![],
        };
        assert!(validate_operation("client-1", unsupported).is_err());
    }

    #[test]
    fn rejects_ambiguous_empty_and_invalid_operation_ids() {
        let empty = ElementBatch {
            upserts: vec![],
            deleted_ids: vec![],
        };
        assert!(validate_operation("client-1", empty.clone()).is_err());
        assert!(validate_operation("invalid id", empty).is_err());
    }

    #[test]
    fn rejects_invalid_presence_coordinates_and_oversized_selection() {
        let point = Point {
            x: f64::INFINITY,
            y: 10.0,
        };
        assert!(validate_presence(Some(point), vec![], None, None).is_err());
        assert!(validate_presence(
            None,
            vec!["element".to_string(); MAX_SELECTION_SIZE + 1],
            None,
            None,
        )
        .is_err());
    }

    #[test]
    fn validates_ephemeral_preview_batches_without_document_operation_ids() {
        let message = serde_json::from_value::<ClientMessage>(json!({
            "type": "preview",
            "sequence": 3,
            "batch": {
                "upserts": [element("el-1", "rectangle")],
                "deletedIds": []
            }
        }))
        .unwrap();
        let ClientMessage::Preview { sequence, batch } = message else {
            panic!("expected preview request");
        };
        assert_eq!(sequence, 3);
        assert!(validate_operation("preview", batch).is_ok());
        assert!(validate_preview(ElementBatch {
            upserts: vec![],
            deleted_ids: vec![],
        })
        .is_ok());
    }

    #[test]
    fn includes_protocol_version_in_server_envelopes() {
        let message = serialize_server_message(&ServerMessage::Pong);
        let envelope: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(envelope["type"], "pong");
        assert_eq!(envelope["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn serializes_comments_changed_for_every_viewer() {
        let message = serialize_server_message(&ServerMessage::CommentsChanged {
            actor_id: "maya".into(),
            comment_id: "comment-1".into(),
            action: "created".into(),
        });
        let envelope: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(envelope["type"], "comments_changed");
        assert_eq!(envelope["actorId"], "maya");
        assert_eq!(envelope["commentId"], "comment-1");
        assert_eq!(envelope["action"], "created");
        assert!(message_is_for_user(&envelope, "sam"));
    }

    #[test]
    fn targeted_presence_is_delivered_only_to_current_followers() {
        let targeted = json!({"targetUserIds": ["follower"]});
        assert!(message_is_for_user(&targeted, "follower"));
        assert!(!message_is_for_user(&targeted, "other"));
        assert!(message_is_for_user(
            &json!({"targetUserIds": null}),
            "other"
        ));
    }

    #[test]
    fn serializes_targeted_access_revocation_events() {
        let message = serialize_server_message(&ServerMessage::AccessRevoked {
            user_id: "user-1".to_string(),
            message: "Your permission to view this canvas has been revoked.".to_string(),
        });
        let envelope: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(envelope["type"], "access_revoked");
        assert_eq!(envelope["userId"], "user-1");
        assert_eq!(
            envelope["message"],
            "Your permission to view this canvas has been revoked."
        );
        assert_eq!(envelope["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn presence_name_falls_back_to_the_users_email_name() {
        assert_eq!(
            display_presence_name(Some("  Alice  "), "alice@example.com"),
            "Alice"
        );
        assert_eq!(display_presence_name(None, "alice@example.com"), "alice");
        assert_eq!(display_presence_name(Some(" "), "not-an-email"), "User");
    }

    #[tokio::test]
    async fn presence_registry_replays_identity_and_latest_cursor() {
        let hub = CollaborationHub::default();
        let joined = serialize_server_message(&ServerMessage::PresenceJoined {
            connection_id: "connection-1".to_string(),
            user_id: "user-1".to_string(),
            name: Some("Alice".to_string()),
            image: Some("https://example.com/avatar.png".to_string()),
        });
        hub.record_presence("board-1", &joined).await;
        let updated = serialize_server_message(&ServerMessage::PresenceUpdated {
            connection_id: "connection-1".to_string(),
            user_id: "user-1".to_string(),
            name: Some("Alice".to_string()),
            image: Some("https://example.com/avatar.png".to_string()),
            cursor: Some(Point { x: 12.0, y: 34.0 }),
            selected_ids: vec![],
            following_user_id: None,
            bounds: None,
            target_user_ids: None,
        });
        hub.record_presence("board-1", &updated).await;

        let snapshot = hub.presence_snapshot("board-1").await;
        assert_eq!(snapshot.len(), 2);
        let joined: Value = serde_json::from_str(&snapshot[0]).unwrap();
        let updated: Value = serde_json::from_str(&snapshot[1]).unwrap();
        assert_eq!(joined["type"], "presence_joined");
        assert_eq!(joined["name"], "Alice");
        assert_eq!(joined["image"], "https://example.com/avatar.png");
        assert_eq!(updated["type"], "presence_updated");
        assert_eq!(updated["cursor"]["x"], 12.0);

        let left = serialize_server_message(&ServerMessage::PresenceLeft {
            connection_id: "connection-1".to_string(),
            user_id: "user-1".to_string(),
        });
        hub.record_presence("board-1", &left).await;
        assert!(hub.presence_snapshot("board-1").await.is_empty());
    }

    #[tokio::test]
    async fn routes_cached_bounds_only_to_followers_and_keeps_bounds_out_of_snapshots() {
        let hub = CollaborationHub::default();
        for (connection_id, user_id, following_user_id) in [
            ("leader-connection", "leader", None),
            ("follower-connection", "follower", Some("leader")),
        ] {
            let joined = serialize_server_message(&ServerMessage::PresenceJoined {
                connection_id: connection_id.to_string(),
                user_id: user_id.to_string(),
                name: Some(user_id.to_string()),
                image: None,
            });
            hub.record_presence("board-1", &joined).await;
            if user_id == "leader" {
                let general_update = serialize_server_message(&ServerMessage::PresenceUpdated {
                    connection_id: connection_id.to_string(),
                    user_id: user_id.to_string(),
                    name: Some(user_id.to_string()),
                    image: None,
                    cursor: None,
                    selected_ids: vec![],
                    following_user_id: None,
                    bounds: None,
                    target_user_ids: None,
                });
                hub.record_presence("board-1", &general_update).await;
            }
            let updated = serialize_server_message(&ServerMessage::PresenceUpdated {
                connection_id: connection_id.to_string(),
                user_id: user_id.to_string(),
                name: Some(user_id.to_string()),
                image: None,
                cursor: None,
                selected_ids: vec![],
                following_user_id: following_user_id.map(str::to_string),
                bounds: if user_id == "leader" {
                    Some(SceneBounds {
                        x1: 0.0,
                        y1: 10.0,
                        x2: 100.0,
                        y2: 110.0,
                    })
                } else {
                    None
                },
                target_user_ids: if user_id == "leader" {
                    Some(vec!["follower".to_string()])
                } else {
                    None
                },
            });
            hub.record_presence("board-1", &updated).await;
        }

        assert_eq!(
            hub.followers_of("board-1", "leader").await,
            vec!["follower".to_string()]
        );
        let cached = hub
            .latest_bounds_message("board-1", "leader", "follower")
            .await
            .unwrap();
        let cached: Value = serde_json::from_str(&cached).unwrap();
        assert_eq!(cached["bounds"]["x2"], 100.0);
        assert_eq!(cached["targetUserIds"][0], "follower");

        for message in hub.presence_snapshot("board-1").await {
            let message: Value = serde_json::from_str(&message).unwrap();
            assert!(message.get("bounds").is_none());
            assert!(message.get("targetUserIds").is_none());
        }
        assert!(
            hub.set_follow_target_if_acyclic("board-1", "follower-connection", "follower", None,)
                .await
        );
        assert!(hub
            .latest_bounds_message("board-1", "leader", "follower")
            .await
            .is_none());
    }

    #[tokio::test]
    async fn follow_registry_rejects_cycles_and_clears_unfollowed_edges() {
        let hub = CollaborationHub::default();
        for user_id in ["a", "b", "c"] {
            let joined = serialize_server_message(&ServerMessage::PresenceJoined {
                connection_id: format!("connection-{user_id}"),
                user_id: user_id.to_string(),
                name: Some(user_id.to_string()),
                image: None,
            });
            hub.record_presence("board-1", &joined).await;
        }

        assert!(
            hub.set_follow_target_if_acyclic("board-1", "connection-b", "b", Some("c"))
                .await
        );
        assert!(
            hub.set_follow_target_if_acyclic("board-1", "connection-a", "a", Some("b"))
                .await
        );
        assert!(
            !hub.set_follow_target_if_acyclic("board-1", "connection-c", "c", Some("a"))
                .await
        );
        assert_eq!(
            hub.followers_of("board-1", "c").await,
            vec!["b".to_string()]
        );
        assert!(
            hub.set_follow_target_if_acyclic("board-1", "connection-a", "a", None)
                .await
        );
        assert!(hub.followers_of("board-1", "b").await.is_empty());
    }

    #[tokio::test]
    async fn broadcasts_access_revocation_to_board_connections() {
        let hub = CollaborationHub::default();
        let (_, mut receiver) = hub.subscribe("board-1").await;

        hub.revoke_board_access("board-1", "user-1").await;

        let message: Value = serde_json::from_str(&receiver.recv().await.unwrap()).unwrap();
        assert_eq!(message["type"], "access_revoked");
        assert_eq!(message["userId"], "user-1");
    }

    #[test]
    fn redis_events_keep_board_routing_separate_from_protocol_message() {
        let event = RedisEvent {
            board_id: "board-1".to_string(),
            message: serialize_server_message(&ServerMessage::Pong),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["boardId"], "board-1");
        assert_eq!(
            serde_json::from_str::<Value>(json["message"].as_str().unwrap()).unwrap()["type"],
            "pong"
        );
    }

    #[test]
    fn redis_client_accepts_tls_urls_without_connecting() {
        assert!(RedisClient::open("rediss://example.invalid:6379").is_ok());
    }

    #[tokio::test]
    async fn a_slow_room_consumer_does_not_block_healthy_consumers() {
        let hub = CollaborationHub::default();
        let (sender, mut slow) = hub.subscribe("board-1").await;
        let (_, mut healthy) = hub.subscribe("board-1").await;

        for sequence in 0..=ROOM_CAPACITY {
            sender.send(sequence.to_string()).unwrap();
            assert_eq!(healthy.recv().await.unwrap(), sequence.to_string());
        }
        assert!(matches!(
            slow.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
    }
}
