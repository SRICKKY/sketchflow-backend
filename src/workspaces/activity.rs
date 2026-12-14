//! Workspace activity: who created, edited, renamed, commented on or deleted
//! which board, and who joined. Entries are written in the same transaction
//! as the action, so a rolled-back change leaves no trace.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool, Postgres, Transaction};

use super::new_id;
use crate::error::{AppError, AppResult};

pub const MAX_PAGE: i64 = 50;

/// Something done once, such as renaming a board.
#[derive(Debug, Clone, Copy)]
pub enum BoardEvent<'a> {
    Created,
    Renamed { previous: &'a str },
    Trashed,
    Restored,
}

/// Something that happens in bursts. Repeats by the same person on the same
/// board within an hour update one entry instead of adding more.
#[derive(Debug, Clone, Copy)]
pub enum OngoingEvent {
    Edited,
    Commented,
}

pub async fn record_board_event(
    tx: &mut Transaction<'_, Postgres>,
    board_id: &str,
    actor_id: &str,
    event: BoardEvent<'_>,
) -> AppResult<()> {
    let (kind, detail) = match event {
        BoardEvent::Created => ("BOARD_CREATED", None),
        BoardEvent::Renamed { previous } => ("BOARD_RENAMED", Some(previous)),
        BoardEvent::Trashed => ("BOARD_TRASHED", None),
        BoardEvent::Restored => ("BOARD_RESTORED", None),
    };
    sqlx::query(
        "INSERT INTO workspace_activity(id,workspace_id,actor_id,kind,board_id,detail)
         SELECT $1,workspace_id,$3,$4,id,$5 FROM boards WHERE id=$2",
    )
    .bind(new_id())
    .bind(board_id)
    .bind(actor_id)
    .bind(kind)
    .bind(detail)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Runs on every canvas save, so an entry less than a minute old is left as
/// it is rather than rewritten.
pub async fn record_ongoing(
    tx: &mut Transaction<'_, Postgres>,
    board_id: &str,
    actor_id: &str,
    event: OngoingEvent,
) -> AppResult<()> {
    let kind = match event {
        OngoingEvent::Edited => "BOARD_EDITED",
        OngoingEvent::Commented => "BOARD_COMMENTED",
    };
    sqlx::query(
        "WITH recent AS (
            SELECT id, occurred_at FROM workspace_activity
            WHERE board_id=$2 AND actor_id=$3 AND kind=$4
              AND occurred_at > now() - interval '1 hour'
            ORDER BY occurred_at DESC LIMIT 1
         ), moved AS (
            UPDATE workspace_activity a SET occurred_at=now()
            FROM recent r
            WHERE a.id=r.id AND r.occurred_at < now() - interval '1 minute'
         )
         INSERT INTO workspace_activity(id,workspace_id,actor_id,kind,board_id)
         SELECT $1,workspace_id,$3,$4,id FROM boards
         WHERE id=$2 AND NOT EXISTS (SELECT 1 FROM recent)",
    )
    .bind(new_id())
    .bind(board_id)
    .bind(actor_id)
    .bind(kind)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Call before deleting the board row: its other entries go with it.
pub async fn record_board_deleted(
    tx: &mut Transaction<'_, Postgres>,
    board_id: &str,
    actor_id: &str,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO workspace_activity(id,workspace_id,actor_id,kind,detail)
         SELECT $1,workspace_id,$3,'BOARD_DELETED',name FROM boards WHERE id=$2",
    )
    .bind(new_id())
    .bind(board_id)
    .bind(actor_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn record_member_joined(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: &str,
    user_id: &str,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO workspace_activity(id,workspace_id,actor_id,kind)
         VALUES($1,$2,$3,'MEMBER_JOINED')",
    )
    .bind(new_id())
    .bind(workspace_id)
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    pub id: String,
    pub name: Option<String>,
    pub image: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityBoard {
    /// Missing once the board is permanently deleted.
    pub id: Option<String>,
    pub name: String,
    /// False while the board is in Trash or gone.
    pub available: bool,
    pub locked: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub created_at: DateTime<Utc>,
    pub actor: Actor,
    pub board: Option<ActivityBoard>,
    /// Only for BOARD_RENAMED.
    pub previous_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityPage {
    pub items: Vec<Activity>,
    pub next_cursor: Option<String>,
}

#[derive(FromRow)]
struct ActivityRow {
    id: String,
    kind: String,
    occurred_at: DateTime<Utc>,
    detail: Option<String>,
    actor_id: String,
    actor_name: Option<String>,
    actor_image: Option<String>,
    board_id: Option<String>,
    board_name: Option<String>,
    board_available: Option<bool>,
    board_locked: Option<bool>,
}

impl From<ActivityRow> for Activity {
    fn from(row: ActivityRow) -> Self {
        let deleted = row.kind == "BOARD_DELETED";
        let name = if deleted {
            row.detail.clone()
        } else {
            row.board_name
        };
        Self {
            board: name.map(|name| ActivityBoard {
                id: row.board_id,
                name,
                available: row.board_available.unwrap_or(false),
                locked: row.board_locked.unwrap_or(false),
            }),
            previous_name: row.detail.filter(|_| !deleted),
            id: row.id,
            kind: row.kind,
            created_at: row.occurred_at,
            actor: Actor {
                id: row.actor_id,
                name: row.actor_name,
                image: row.actor_image,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    at: DateTime<Utc>,
    id: String,
}

impl Cursor {
    fn decode(value: &str) -> AppResult<Self> {
        (value.len() <= 512)
            .then(|| URL_SAFE_NO_PAD.decode(value).ok())
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|cursor| {
                (0..=253402300799).contains(&cursor.at.timestamp())
                    && !cursor.id.chars().any(char::is_control)
            })
            .ok_or_else(|| AppError::BadRequest("Invalid activity cursor.".into()))
    }

    fn encode(item: &Activity) -> String {
        URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Self {
                at: item.created_at,
                id: item.id.clone(),
            })
            .expect("activity cursor serializes"),
        )
    }
}

/// A workspace's activity, newest first. The caller must have an active seat:
/// every seat, guests included, can open all of the workspace's boards.
pub async fn list(
    db: &PgPool,
    workspace_id: &str,
    limit: i64,
    cursor: Option<&str>,
) -> AppResult<ActivityPage> {
    let cursor = cursor.map(Cursor::decode).transpose()?;
    let rows = sqlx::query_as::<_, ActivityRow>(
        "SELECT a.id,a.kind,a.occurred_at,a.detail,
                u.id AS actor_id,u.name AS actor_name,u.image AS actor_image,
                b.id AS board_id,b.name AS board_name,
                b.deleted_at IS NULL AS board_available,b.is_locked AS board_locked
         FROM workspace_activity a
         JOIN users u ON u.id=a.actor_id
         LEFT JOIN boards b ON b.id=a.board_id
         WHERE a.workspace_id=$1
           AND ($2::timestamptz IS NULL OR (a.occurred_at,a.id)<($2,$3))
         ORDER BY a.occurred_at DESC,a.id DESC LIMIT $4",
    )
    .bind(workspace_id)
    .bind(cursor.as_ref().map(|cursor| cursor.at))
    .bind(cursor.as_ref().map(|cursor| cursor.id.as_str()))
    .bind(limit + 1)
    .fetch_all(db)
    .await?;
    let mut items: Vec<Activity> = rows.into_iter().map(Activity::from).collect();
    let more = items.len() as i64 > limit;
    items.truncate(limit as usize);
    Ok(ActivityPage {
        next_cursor: items.last().filter(|_| more).map(Cursor::encode),
        items,
    })
}
