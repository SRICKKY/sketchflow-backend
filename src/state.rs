use std::sync::Arc;

use sqlx::PgPool;

use crate::cache::RedisCache;
use crate::config::AppConfig;
use crate::routes::collaboration::CollaborationHub;
use crate::workspaces::{billing::SeatBilling, notifier::Mailer};
use crate::ws::RoomManager;

/// Shared application state injected into every handler via `State`.
#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub config: Arc<AppConfig>,
    pub collaboration: CollaborationHub,
    pub cache: RedisCache,
    /// Paddle per-seat subscriptions (a recorder in tests).
    pub seat_billing: Arc<dyn SeatBilling>,
    /// Billing and invitation email (a recorder in tests).
    pub mailer: Arc<dyn Mailer>,
    /// Paid Yjs rooms. Empty until a paid board opens a sync socket.
    pub yjs_rooms: RoomManager,
}
