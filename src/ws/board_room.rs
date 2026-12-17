use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use sqlx::PgPool;
use tokio::sync::mpsc;
use yrs::Doc;

use super::doc::{apply_doc_update, doc_from_snapshot, encode_full_state, encode_state_vector, encode_update_since};
use super::framing::{encode_frame, AWARENESS, SYNC_STEP_1, SYNC_STEP_2, UPDATE};
use crate::error::{AppError, AppResult};

const FLUSH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

struct Peer {
    id: u64,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

struct BoardRoom {
    board_id: String,
    workspace_id: String,
    doc: Mutex<Doc>,
    peers: Mutex<Vec<Peer>>,
    next_peer: AtomicU64,
    dirty: AtomicBool,
    evicting: AtomicBool,
}

impl BoardRoom {
    fn apply_client_frame(&self, peer_id: u64, frame: &[u8], can_edit: bool) -> Vec<Vec<u8>> {
        let Some((kind, payload)) = super::framing::decode_frame(frame) else {
            return Vec::new();
        };
        if kind == AWARENESS {
            return vec![encode_frame(AWARENESS, payload)];
        }
        let doc = self.doc.lock().expect("board document lock");
        if kind == SYNC_STEP_1 {
            let update = encode_update_since(&doc, payload).unwrap_or_default();
            return vec![encode_frame(SYNC_STEP_2, &update)];
        }
        if !can_edit || (kind != SYNC_STEP_2 && kind != UPDATE) {
            return Vec::new();
        }
        if apply_doc_update(&doc, payload).is_err() {
            return Vec::new();
        }
        drop(doc);
        self.dirty.store(true, Ordering::Release);
        let _ = peer_id;
        vec![encode_frame(UPDATE, payload)]
    }

    fn state_vector_frame(&self) -> Vec<u8> {
        let doc = self.doc.lock().expect("board document lock");
        encode_frame(SYNC_STEP_1, &encode_state_vector(&doc))
    }

    fn add_peer(&self, tx: mpsc::UnboundedSender<Vec<u8>>) -> u64 {
        let id = self.next_peer.fetch_add(1, Ordering::Relaxed) + 1;
        self.peers.lock().expect("peer list").push(Peer { id, tx });
        id
    }

    fn remove_peer(&self, id: u64) {
        self.peers
            .lock()
            .expect("peer list")
            .retain(|peer| peer.id != id);
    }

    fn peer_count(&self) -> usize {
        self.peers.lock().expect("peer list").len()
    }

    fn broadcast(&self, frame: Vec<u8>, except: u64) {
        self.peers.lock().expect("peer list").retain(|peer| {
            if peer.id == except {
                return true;
            }
            peer.tx.send(frame.clone()).is_ok()
        });
    }

    async fn persist(&self, db: &PgPool) -> AppResult<()> {
        let state = {
            let doc = self.doc.lock().expect("board document lock");
            encode_full_state(&doc)
        };
        sqlx::query(
            r#"
            INSERT INTO board_snapshots (board_id, workspace_id, ydoc_state, version, updated_at)
            VALUES ($1, $2, $3, 1, now())
            ON CONFLICT (board_id) DO UPDATE
            SET ydoc_state = EXCLUDED.ydoc_state,
                workspace_id = EXCLUDED.workspace_id,
                version = board_snapshots.version + 1,
                updated_at = now()
            "#,
        )
        .bind(&self.board_id)
        .bind(&self.workspace_id)
        .bind(state)
        .execute(db)
        .await?;
        Ok(())
    }
}

/// In-memory paid rooms. A room is created for the first viewer and dropped
/// after the last socket leaves, once its document has been written.
#[derive(Clone)]
pub struct RoomManager {
    rooms: Arc<DashMap<String, Arc<BoardRoom>>>,
    db: PgPool,
}

impl RoomManager {
    pub fn new(db: PgPool) -> Self {
        Self {
            rooms: Arc::new(DashMap::new()),
            db,
        }
    }

    pub async fn connect(
        &self,
        board_id: &str,
        workspace_id: &str,
    ) -> AppResult<(Arc<RoomSession>, Vec<u8>)> {
        let room = self.room(board_id, workspace_id).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        let peer_id = room.add_peer(tx);
        let hello = room.state_vector_frame();
        Ok((
            Arc::new(RoomSession {
                room,
                peer_id,
                incoming: tokio::sync::Mutex::new(rx),
                manager: self.clone(),
            }),
            hello,
        ))
    }

    async fn room(&self, board_id: &str, workspace_id: &str) -> AppResult<Arc<BoardRoom>> {
        if let Some(existing) = self.rooms.get(board_id) {
            return Ok(existing.clone());
        }
        let snapshot: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT ydoc_state FROM board_snapshots WHERE board_id = $1")
                .bind(board_id)
                .fetch_optional(&self.db)
                .await?;
        let doc = doc_from_snapshot(snapshot.as_deref()).map_err(|error| {
            AppError::Internal(anyhow::anyhow!("could not open the board document: {error}"))
        })?;
        let created = Arc::new(BoardRoom {
            board_id: board_id.to_string(),
            workspace_id: workspace_id.to_string(),
            doc: Mutex::new(doc),
            peers: Mutex::new(Vec::new()),
            next_peer: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            evicting: AtomicBool::new(false),
        });
        let room = self
            .rooms
            .entry(board_id.to_string())
            .or_insert_with(|| created.clone())
            .clone();
        if Arc::ptr_eq(&room, &created) {
            self.spawn_flusher(room.clone());
        }
        Ok(room)
    }

    fn spawn_flusher(&self, room: Arc<BoardRoom>) {
        let rooms = Arc::clone(&self.rooms);
        let db = self.db.clone();
        let board_id = room.board_id.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(FLUSH_EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if room.evicting.load(Ordering::Acquire) || !rooms.contains_key(&board_id) {
                    break;
                }
                if room.dirty.swap(false, Ordering::AcqRel) && room.persist(&db).await.is_err() {
                    room.dirty.store(true, Ordering::Release);
                    tracing::warn!(
                        service = "sketchflow-api",
                        subsystem = "yjs",
                        event = "snapshot_flush_failed",
                        board_id = %board_id,
                        "Could not save the board snapshot"
                    );
                }
            }
        });
    }
}

/// One socket's membership in a room.
pub struct RoomSession {
    room: Arc<BoardRoom>,
    peer_id: u64,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    manager: RoomManager,
}

impl RoomSession {
    pub fn handle_frame(&self, frame: &[u8], can_edit: bool) {
        let outgoing = self.room.apply_client_frame(self.peer_id, frame, can_edit);
        for frame in outgoing {
            let kind = frame.first().copied();
            if kind == Some(SYNC_STEP_2) {
                let _ = self
                    .room
                    .peers
                    .lock()
                    .expect("peer list")
                    .iter()
                    .find(|peer| peer.id == self.peer_id)
                    .map(|peer| peer.tx.send(frame));
            } else {
                self.room.broadcast(frame, self.peer_id);
            }
        }
    }

    pub async fn recv(&self) -> Option<Vec<u8>> {
        self.incoming.lock().await.recv().await
    }

    pub async fn leave(self: &Arc<Self>) {
        self.room.remove_peer(self.peer_id);
        if self.room.peer_count() == 0
            && self
                .room
                .evicting
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            if self.room.persist(&self.manager.db).await.is_err() {
                tracing::warn!(
                    service = "sketchflow-api",
                    subsystem = "yjs",
                    event = "final_snapshot_failed",
                    board_id = %self.room.board_id,
                    "Could not save the board snapshot before closing the room"
                );
            }
            self.manager.rooms.remove(&self.room.board_id);
        }
    }
}
