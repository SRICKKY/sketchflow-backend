use std::time::Duration;

use redis::{
    aio::{ConnectionManager, ConnectionManagerConfig},
    AsyncCommands, Client,
};
use serde::{de::DeserializeOwned, Serialize};

// Caps cached payloads at 1 MiB so a single large canvas or response doesn't exhaust
// ElastiCache memory, saturate network bandwidth, or trigger slow serialization stalls.
const MAX_CACHE_VALUE_BYTES: usize = 1_048_576;

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("Redis command failed: {0}")]
    Redis(#[from] redis::RedisError),
    #[error("Failed to serialize or deserialize cached JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Cache value is {size} bytes; maximum is {max} bytes")]
    ValueTooLarge { size: usize, max: usize },
}

// Wraps an Option<ConnectionManager> so caching can be cleanly disabled in local dev
// or tests without changing handler signatures, while cloning cheaply across Axum requests.
#[derive(Clone, Default)]
pub struct RedisCache {
    connection: Option<ConnectionManager>,
}

impl RedisCache {
    pub async fn connect(redis_url: &str) -> Result<Self, redis::RedisError> {
        let client = Client::open(redis_url)?;

        // A board snapshot can be up to 1 MiB. One second covers that read or write
        // inside the VPC without waiting on a dropped socket's TCP retransmit.
        // Three seconds covers a cold TLS handshake to ElastiCache at startup.
        let config = ConnectionManagerConfig::new()
            .set_response_timeout(Some(Duration::from_secs(1)))
            .set_connection_timeout(Some(Duration::from_secs(3)))
            .set_number_of_retries(2)
            .set_max_delay(Duration::from_millis(200));

        // Establishes a multiplexed, auto-reconnecting async connection manager that shares
        // a single underlying connection safely across all concurrent Tokio tasks.
        let connection = ConnectionManager::new_with_config(client, config).await?;
        Ok(Self {
            connection: Some(connection),
        })
    }

    pub async fn get_json<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, CacheError> {
        // Returns a cache miss immediately if Redis is not configured.
        let Some(connection) = &self.connection else {
            return Ok(None);
        };
        // Cloning ConnectionManager is O(1) (just an Arc/channel handle) and gives us a
        // mutable handle to send multiplexed commands without locking a connection pool.
        let mut connection = connection.clone();
        let value: Option<String> = connection.get(key).await?;
        value
            .map(|value| serde_json::from_str(&value).map_err(CacheError::from))
            .transpose()
    }

    pub async fn set_json<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> Result<(), CacheError> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        let value = serde_json::to_string(value)?;
        // Rejects oversized values before sending them over the network to protect both
        // ElastiCache memory limits and serialization/network latency.
        if value.len() > MAX_CACHE_VALUE_BYTES {
            return Err(CacheError::ValueTooLarge {
                size: value.len(),
                max: MAX_CACHE_VALUE_BYTES,
            });
        }
        // Redis SETEX returns an error if given a 0-second TTL; clamping sub-second durations
        // to 1 second prevents runtime failures when callers pass millisecond TTLs.
        let ttl_secs = ttl.as_secs().max(1);
        let mut connection = connection.clone();
        let _: () = connection.set_ex(key, value, ttl_secs).await?;
        Ok(())
    }

    pub async fn delete(&self, key: &str) -> Result<(), CacheError> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        let mut connection = connection.clone();
        let _: usize = connection.del(key).await?;
        Ok(())
    }

    /// Deletes every key matching a Redis glob `pattern`, walking the
    /// keyspace with SCAN so Redis is never blocked. Returns how many keys
    /// were deleted; a disabled cache deletes nothing.
    pub async fn delete_matching(&self, pattern: &str) -> Result<u64, CacheError> {
        let Some(connection) = &self.connection else {
            return Ok(0);
        };
        let mut connection = connection.clone();
        let mut cursor: u64 = 0;
        let mut deleted: u64 = 0;

        // SCAN walks the keyspace without blocking Redis. Delete each page as it
        // arrives so a large clear does not hold every key in memory first.
        loop {
            let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(500)
                .query_async(&mut connection)
                .await?;
            if !keys.is_empty() {
                let removed: u64 = connection.del(&keys).await?;
                deleted += removed;
            }
            if next == 0 {
                return Ok(deleted);
            }
            cursor = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RedisCache;
    use std::time::Duration;

    #[tokio::test]
    async fn disabled_cache_reads_as_miss_and_ignores_writes() {
        // Verifies that RedisCache::default() acts as a safe no-op when Redis is disabled.
        let cache = RedisCache::default();
        assert!(cache
            .get_json::<serde_json::Value>("test:key")
            .await
            .unwrap()
            .is_none());
        cache
            .set_json(
                "test:key",
                &serde_json::json!({"ok": true}),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        cache.delete("test:key").await.unwrap();
        assert_eq!(cache.delete_matching("test:*").await.unwrap(), 0);
    }
}
