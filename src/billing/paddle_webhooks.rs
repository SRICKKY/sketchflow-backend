use std::time::Duration;

use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    error::{AppError, AppResult},
    routes::billing::invalidate_user_billing_caches,
    state::AppState,
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const ERROR_POLL_INTERVAL: Duration = Duration::from_secs(5);
const MAX_ATTEMPTS: i32 = 12;

#[derive(Debug)]
pub struct ParsedPaddleEvent {
    pub event_id: String,
    pub event_type: String,
    pub payload: Value,
}

#[derive(Debug, FromRow)]
struct ClaimedEvent {
    id: i64,
    provider_event_id: String,
    event_type: String,
    payload: Value,
    attempts: i32,
}

pub fn parse_event(event: &Value) -> AppResult<Option<ParsedPaddleEvent>> {
    let Some(event_type) = event.get("event_type").and_then(Value::as_str) else {
        return Err(AppError::BadRequest(
            "Paddle webhook event type is missing.".into(),
        ));
    };

    let payload = match event_type {
        "transaction.completed" => {
            let transaction_id = required_string(
                event.get("data").and_then(|data| data.get("id")),
                "Paddle webhook transaction ID is missing.",
            )?;
            json!({ "transaction_id": transaction_id })
        }
        "adjustment.created" | "adjustment.updated" => {
            let data = event.get("data");
            let transaction_id = required_string(
                data.and_then(|data| data.get("transaction_id")),
                "Paddle webhook adjustment transaction ID is missing.",
            )?;
            let action = required_string(
                data.and_then(|data| data.get("action")),
                "Paddle webhook adjustment action is missing.",
            )?;
            let status = required_string(
                data.and_then(|data| data.get("status")),
                "Paddle webhook adjustment status is missing.",
            )?;
            json!({
                "transaction_id": transaction_id,
                "action": action,
                "status": status,
            })
        }
        _ => return Ok(None),
    };

    let event_id = required_string(event.get("event_id"), "Paddle webhook event ID is missing.")?;
    if event_id.len() > 255 {
        return Err(AppError::BadRequest(
            "Paddle webhook event ID is invalid.".into(),
        ));
    }

    Ok(Some(ParsedPaddleEvent {
        event_id,
        event_type: event_type.to_owned(),
        payload,
    }))
}

fn required_string(value: Option<&Value>, error: &str) -> AppResult<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| AppError::BadRequest(error.into()))
}

pub async fn enqueue(db: &sqlx::PgPool, event: &ParsedPaddleEvent) -> AppResult<bool> {
    let inserted = sqlx::query_scalar::<_, i64>(
        r#"INSERT INTO payment_webhook_events
               (provider, provider_event_id, event_type, payload)
           VALUES ('paddle', $1, $2, $3)
           ON CONFLICT (provider, provider_event_id) DO NOTHING
           RETURNING id"#,
    )
    .bind(&event.event_id)
    .bind(&event.event_type)
    .bind(&event.payload)
    .fetch_optional(db)
    .await?;
    Ok(inserted.is_some())
}

pub fn spawn_worker(state: AppState) {
    tokio::spawn(async move {
        tracing::info!(
            subsystem = "payments",
            event = "payment_webhook_worker_started",
            "Started Paddle webhook worker"
        );
        loop {
            match process_one(&state).await {
                Ok(true) => {}
                Ok(false) => tokio::time::sleep(POLL_INTERVAL).await,
                Err(error) => {
                    tracing::error!(
                        subsystem = "payments",
                        event = "payment_webhook_worker_poll_failed",
                        error = %error,
                        "Paddle webhook worker failed to claim an event"
                    );
                    tokio::time::sleep(ERROR_POLL_INTERVAL).await;
                }
            }
        }
    });
}

async fn process_one(state: &AppState) -> AppResult<bool> {
    let Some(event) = claim_next(&state.db).await? else {
        return Ok(false);
    };

    match process_event(state, &event).await {
        Ok(()) => {
            let result = sqlx::query(
                r#"UPDATE payment_webhook_events
                   SET status = 'processed', processed_at = now(),
                       lease_until = NULL, last_error = NULL
                   WHERE id = $1 AND status = 'processing'"#,
            )
            .bind(event.id)
            .execute(&state.db)
            .await?;
            if result.rows_affected() != 1 {
                return Err(AppError::Internal(anyhow::anyhow!(
                    "claimed Paddle webhook event was not marked processed"
                )));
            }
            tracing::info!(
                subsystem = "payments",
                event = "payment_webhook_event_processed",
                provider_event_id = %event.provider_event_id,
                provider_event_type = %event.event_type,
                attempts = event.attempts,
                "Processed Paddle webhook event"
            );
        }
        Err(error) => {
            let status = if event.attempts >= MAX_ATTEMPTS {
                "failed"
            } else {
                "pending"
            };
            let delay_seconds = retry_delay_seconds(event.attempts);
            let error_message: String = error.to_string().chars().take(1000).collect();
            sqlx::query(
                r#"UPDATE payment_webhook_events
                   SET status = $2, next_attempt_at = now() + ($3 * interval '1 second'),
                       lease_until = NULL, last_error = $4
                   WHERE id = $1 AND status = 'processing'"#,
            )
            .bind(event.id)
            .bind(status)
            .bind(delay_seconds)
            .bind(&error_message)
            .execute(&state.db)
            .await?;
            tracing::error!(
                subsystem = "payments",
                event = if status == "failed" {
                    "payment_webhook_event_failed"
                } else {
                    "payment_webhook_event_retry_scheduled"
                },
                provider_event_id = %event.provider_event_id,
                provider_event_type = %event.event_type,
                attempts = event.attempts,
                retry_delay_seconds = delay_seconds,
                error = %error,
                "Paddle webhook event processing failed"
            );
        }
    }
    Ok(true)
}

async fn claim_next(db: &sqlx::PgPool) -> AppResult<Option<ClaimedEvent>> {
    Ok(sqlx::query_as::<_, ClaimedEvent>(
        r#"WITH candidate AS (
               SELECT id
               FROM payment_webhook_events
               WHERE (status = 'pending' AND next_attempt_at <= now())
                  OR (status = 'processing' AND lease_until <= now())
               ORDER BY received_at, id
               FOR UPDATE SKIP LOCKED
               LIMIT 1
           )
           UPDATE payment_webhook_events AS event
           SET status = 'processing',
               attempts = event.attempts + 1,
               lease_until = now() + interval '5 minutes'
           FROM candidate
           WHERE event.id = candidate.id
           RETURNING event.id, event.provider_event_id, event.event_type,
                     event.payload, event.attempts"#,
    )
    .fetch_optional(db)
    .await?)
}

async fn process_event(state: &AppState, event: &ClaimedEvent) -> AppResult<()> {
    let transaction_id = required_string(
        event.payload.get("transaction_id"),
        "Queued Paddle event transaction ID is missing.",
    )?;
    match event.event_type.as_str() {
        "transaction.completed" => {
            crate::billing::paddle::complete_transaction(
                &state.db,
                &state.config,
                &transaction_id,
                None,
            )
            .await?;
            invalidate_paddle_payment_caches(state, &transaction_id).await?;
        }
        "adjustment.created" | "adjustment.updated" => {
            let action = event
                .payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let status = event
                .payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let revoke_status = if action == "chargeback" {
                Some("chargeback")
            } else if action == "refund" && status == "approved" {
                Some("refunded")
            } else {
                None
            };
            if let Some(revoke_status) = revoke_status {
                crate::billing::revoke_lifetime_purchase(&state.db, &transaction_id, revoke_status)
                    .await?;
                invalidate_paddle_payment_caches(state, &transaction_id).await?;
            }
        }
        _ => {
            return Err(AppError::Internal(anyhow::anyhow!(
                "unsupported event was inserted into the Paddle webhook inbox"
            )));
        }
    }
    Ok(())
}

async fn invalidate_paddle_payment_caches(state: &AppState, transaction_id: &str) -> AppResult<()> {
    let user_id = crate::billing::user_id_for_gateway_payment(&state.db, transaction_id).await?;
    if let Some(user_id) = user_id {
        invalidate_user_billing_caches(&state.cache, &user_id).await;
    } else {
        tracing::warn!(
            subsystem = "cache",
            event = "billing_cache_owner_not_found",
            "Unable to identify Paddle transaction owner for cache invalidation"
        );
    }
    Ok(())
}

fn retry_delay_seconds(attempts: i32) -> i64 {
    let exponent = attempts.saturating_sub(1).clamp(0, 8) as u32;
    (5_i64 * 2_i64.pow(exponent)).min(15 * 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_event_is_reduced_to_processing_fields() {
        let event = json!({
            "event_id": "evt_123",
            "event_type": "transaction.completed",
            "data": {
                "id": "txn_123",
                "customer_id": "ctm_private",
                "email": "private@example.com"
            }
        });

        let parsed = parse_event(&event).unwrap().unwrap();

        assert_eq!(parsed.event_id, "evt_123");
        assert_eq!(parsed.event_type, "transaction.completed");
        assert_eq!(parsed.payload, json!({ "transaction_id": "txn_123" }));
    }

    #[test]
    fn unsupported_event_types_are_not_queued() {
        let event = json!({ "event_type": "transaction.created" });
        assert!(parse_event(&event).unwrap().is_none());
    }

    #[test]
    fn retry_delay_is_exponential_and_capped() {
        assert_eq!(retry_delay_seconds(1), 5);
        assert_eq!(retry_delay_seconds(2), 10);
        assert_eq!(retry_delay_seconds(12), 15 * 60);
    }
}
