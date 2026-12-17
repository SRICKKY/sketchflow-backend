use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};

pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    // One warm connection, and at most 10, fits a single API process on a
    // t3.small talking to a small RDS instance. Idle connections close after
    // 10 minutes; every connection is replaced after 30 minutes so a failover
    // does not leave the pool on a dead socket. A checkout still pings first.
    PgPoolOptions::new()
        .max_connections(10)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(3))
        .idle_timeout(Duration::from_secs(10 * 60))
        .max_lifetime(Duration::from_secs(30 * 60))
        .test_before_acquire(true)
        .acquire_slow_threshold(Duration::from_millis(50))
        .connect(database_url)
        .await
}
