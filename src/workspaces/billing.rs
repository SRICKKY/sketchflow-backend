//! Paddle for workspaces: a per-seat recurring subscription per workspace.
//!
//! `SeatBilling` is the outbound side (checkout, seat quantity, cancel), a
//! trait so tests can swap in a recorder. `handle_webhook_event` is the
//! inbound side: it turns Paddle subscription events into plan changes,
//! once per event id, and says which billing emails to send.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

use super::{
    lifecycle::{self, ActiveSubscription},
    lock_workspace, BillingInterval, BillingStatus, BoxFuture, EmailType,
};
use crate::{
    billing::{self as legacy, paddle},
    config::AppConfig,
    error::{AppError, AppResult},
};

/// What the UI needs to open Paddle's checkout for a transaction.
pub use crate::billing::paddle::PaddleCheckout;

pub trait SeatBilling: Send + Sync {
    /// A checkout for `seats` seats; completing it creates the subscription.
    fn create_checkout<'a>(
        &'a self,
        workspace_id: &'a str,
        interval: BillingInterval,
        seats: i64,
        customer_email: &'a str,
    ) -> BoxFuture<'a, AppResult<PaddleCheckout>>;

    /// Sets the subscription's seat quantity, prorated immediately.
    fn set_seat_quantity<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Cancels at the end of the current billing period.
    fn cancel_at_period_end<'a>(&'a self, subscription_id: &'a str)
        -> BoxFuture<'a, AppResult<()>>;

    /// Removes a scheduled cancellation.
    fn resume<'a>(&'a self, subscription_id: &'a str) -> BoxFuture<'a, AppResult<()>>;
}

fn legacy_interval(interval: BillingInterval) -> legacy::BillingInterval {
    match interval {
        BillingInterval::Month => legacy::BillingInterval::Month,
        BillingInterval::Year => legacy::BillingInterval::Year,
    }
}

fn subscription_path(subscription_id: &str, suffix: &str) -> AppResult<String> {
    if !subscription_id.starts_with("sub_") || !paddle::valid_path_id(subscription_id) {
        return Err(AppError::BadRequest("Invalid Paddle subscription.".into()));
    }
    Ok(format!("/subscriptions/{subscription_id}{suffix}"))
}

/// The real Paddle Billing API. The configured monthly and yearly prices are
/// recurring per-seat prices.
pub struct PaddleSeatBilling {
    pub config: Arc<AppConfig>,
}

impl SeatBilling for PaddleSeatBilling {
    fn create_checkout<'a>(
        &'a self,
        workspace_id: &'a str,
        interval: BillingInterval,
        seats: i64,
        customer_email: &'a str,
    ) -> BoxFuture<'a, AppResult<PaddleCheckout>> {
        Box::pin(async move {
            let config = &*self.config;
            let client_token = paddle::required_config(
                config.paddle_client_token.as_deref(),
                "PADDLE_CLIENT_TOKEN",
            )?;
            let price_id = paddle::configured_price_id(config, legacy_interval(interval))?;
            let body = json!({
                "collection_mode": "automatic",
                "currency_code": "USD",
                "items": [{ "price_id": price_id, "quantity": seats.max(1) }],
                "custom_data": { "sketchflow_workspace_id": workspace_id },
            });
            let _ = customer_email; // Paddle checkout asks for the email itself.
            let value = paddle::paddle_request(
                config,
                "/transactions",
                reqwest::Method::POST,
                Some(body),
                Some(&cuid2::create_id()),
            )
            .await?;
            let transaction_id = value
                .pointer("/data/id")
                .and_then(Value::as_str)
                .filter(|id| id.starts_with("txn_") && paddle::valid_path_id(id))
                .ok_or_else(|| {
                    AppError::Gateway(502, "Paddle returned an invalid transaction ID.".into())
                })?;
            Ok(PaddleCheckout {
                transaction_id: transaction_id.to_string(),
                client_token: client_token.to_string(),
                environment: config.paddle_environment.clone(),
            })
        })
    }

    fn set_seat_quantity<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let config = &*self.config;
            let price_id = paddle::configured_price_id(config, legacy_interval(interval))?;
            paddle::paddle_request(
                config,
                &subscription_path(subscription_id, "")?,
                reqwest::Method::PATCH,
                Some(json!({
                    "items": [{ "price_id": price_id, "quantity": seats.max(1) }],
                    "proration_billing_mode": "prorated_immediately",
                })),
                None,
            )
            .await?;
            Ok(())
        })
    }

    fn cancel_at_period_end<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            paddle::paddle_request(
                &self.config,
                &subscription_path(subscription_id, "/cancel")?,
                reqwest::Method::POST,
                Some(json!({ "effective_from": "next_billing_period" })),
                None,
            )
            .await?;
            Ok(())
        })
    }

    fn resume<'a>(&'a self, subscription_id: &'a str) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            paddle::paddle_request(
                &self.config,
                &subscription_path(subscription_id, "")?,
                reqwest::Method::PATCH,
                Some(json!({ "scheduled_change": null })),
                None,
            )
            .await?;
            Ok(())
        })
    }
}

/// A billing email the webhook decided to send, deduplicated by
/// `(subscription, type, period end)` when it is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedEmail {
    pub workspace_id: String,
    pub subscription_id: String,
    pub email_type: EmailType,
    pub period_end: DateTime<Utc>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct WebhookOutcome {
    /// This event id was already processed.
    pub duplicate: bool,
    /// The workspace the event changed, if any.
    pub workspace_id: Option<String>,
    pub emails: Vec<QueuedEmail>,
}

fn parse_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    value
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

fn parse_status(value: Option<&str>) -> Option<BillingStatus> {
    match value? {
        "active" => Some(BillingStatus::Active),
        "trialing" => Some(BillingStatus::Trialing),
        "past_due" => Some(BillingStatus::PastDue),
        "canceled" => Some(BillingStatus::Canceled),
        _ => None,
    }
}

fn parse_interval(data: &Value) -> Option<BillingInterval> {
    let interval = data
        .pointer("/billing_cycle/interval")
        .or_else(|| data.pointer("/items/0/price/billing_cycle/interval"))
        .and_then(Value::as_str)?;
    match interval {
        "month" => Some(BillingInterval::Month),
        "year" => Some(BillingInterval::Year),
        _ => None,
    }
}

/// Reads a Paddle subscription object (a `subscription.*` event's `data`).
pub fn parse_subscription(data: &Value) -> Option<ActiveSubscription> {
    let subscription_id = data.get("id").and_then(Value::as_str)?.to_string();
    let status = parse_status(data.get("status").and_then(Value::as_str))?;
    let seats = data
        .get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("quantity").and_then(Value::as_i64))
                .sum::<i64>()
        })
        .filter(|seats| *seats > 0)
        .unwrap_or(1);
    let cancel_at_period_end = data
        .pointer("/scheduled_change/action")
        .and_then(Value::as_str)
        == Some("cancel");
    Some(ActiveSubscription {
        subscription_id,
        customer_id: data
            .get("customer_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        status,
        interval: parse_interval(data),
        seats,
        current_period_end: parse_time(data.pointer("/current_billing_period/ends_at"))
            .or_else(|| parse_time(data.pointer("/scheduled_change/effective_at"))),
        cancel_at_period_end,
        update_payment_url: data
            .pointer("/management_urls/update_payment_method")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Finds the workspace an event is about: the checkout's custom data first,
/// then the stored subscription id.
async fn find_workspace(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    data: &Value,
    subscription_id: Option<&str>,
) -> AppResult<Option<String>> {
    if let Some(id) = data
        .pointer("/custom_data/sketchflow_workspace_id")
        .and_then(Value::as_str)
    {
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM workspaces WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
        if exists.is_some() {
            return Ok(exists);
        }
    }
    let Some(subscription_id) = subscription_id else {
        return Ok(None);
    };
    Ok(
        sqlx::query_scalar("SELECT id FROM workspaces WHERE paddle_subscription_id=$1")
            .bind(subscription_id)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

const UNKNOWN_PERIOD_END: &str = "1970-01-01T00:00:00Z";

fn period_end_or_epoch(value: Option<DateTime<Utc>>) -> DateTime<Utc> {
    value.unwrap_or_else(|| UNKNOWN_PERIOD_END.parse().expect("valid epoch"))
}

/// Applies one verified Paddle event. Idempotent: an event id is recorded in
/// the same transaction as its effect, so a replay changes nothing, and a
/// `subscription.*` event older than the last one applied is ignored.
pub async fn handle_webhook_event(db: &PgPool, event: &Value) -> AppResult<WebhookOutcome> {
    let event_id = event
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| AppError::BadRequest("Paddle webhook event ID is missing.".into()))?;
    let event_type = event
        .get("event_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let handled = matches!(
        event_type,
        "subscription.created"
            | "subscription.activated"
            | "subscription.updated"
            | "subscription.resumed"
            | "subscription.trialing"
            | "subscription.past_due"
            | "subscription.canceled"
            | "transaction.payment_failed"
    );
    if !handled {
        return Ok(WebhookOutcome::default());
    }
    let data = event.get("data").cloned().unwrap_or(Value::Null);
    let occurred_at = parse_time(event.get("occurred_at"));

    let mut tx = db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO paddle_webhook_events(event_id,event_type) VALUES($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(event_id)
    .bind(event_type)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(WebhookOutcome {
            duplicate: true,
            ..WebhookOutcome::default()
        });
    }

    let mut outcome = WebhookOutcome::default();
    if event_type == "transaction.payment_failed" {
        let subscription_id = data.get("subscription_id").and_then(Value::as_str);
        if let Some(workspace_id) = find_workspace(&mut tx, &data, subscription_id).await? {
            let workspace = lock_workspace(&mut tx, &workspace_id).await?;
            if workspace.is_pro() {
                lifecycle::mark_past_due(&mut tx, &workspace_id, None).await?;
                if let Some(subscription_id) = workspace.paddle_subscription_id.clone() {
                    outcome.emails.push(QueuedEmail {
                        workspace_id: workspace_id.clone(),
                        subscription_id,
                        email_type: EmailType::PaymentFailedPastDue,
                        period_end: period_end_or_epoch(workspace.current_period_end),
                    });
                }
            }
            outcome.workspace_id = Some(workspace_id);
        }
        tx.commit().await?;
        return Ok(outcome);
    }

    let subscription = parse_subscription(&data)
        .ok_or_else(|| AppError::BadRequest("Paddle subscription payload is invalid.".into()))?;
    let Some(workspace_id) =
        find_workspace(&mut tx, &data, Some(&subscription.subscription_id)).await?
    else {
        tracing::warn!(
            subsystem = "billing",
            event = "paddle_subscription_without_workspace",
            event_type,
            "Paddle subscription event matched no workspace"
        );
        tx.commit().await?;
        return Ok(outcome);
    };
    let workspace = lock_workspace(&mut tx, &workspace_id).await?;
    let last_applied: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT paddle_event_at FROM workspaces WHERE id=$1")
            .bind(&workspace_id)
            .fetch_one(&mut *tx)
            .await?;
    if let (Some(last), Some(now)) = (last_applied, occurred_at) {
        if now < last {
            tx.commit().await?;
            return Ok(WebhookOutcome {
                workspace_id: Some(workspace_id),
                ..WebhookOutcome::default()
            });
        }
    }
    if let Some(occurred_at) = occurred_at {
        sqlx::query("UPDATE workspaces SET paddle_event_at=$2 WHERE id=$1")
            .bind(&workspace_id)
            .bind(occurred_at)
            .execute(&mut *tx)
            .await?;
    }

    let canceled =
        event_type == "subscription.canceled" || subscription.status == BillingStatus::Canceled;
    let past_due = !canceled
        && (event_type == "subscription.past_due" || subscription.status == BillingStatus::PastDue);
    if canceled {
        if workspace.is_pro()
            && workspace.paddle_subscription_id.as_deref()
                == Some(subscription.subscription_id.as_str())
        {
            lifecycle::downgrade_to_free(&mut tx, &workspace_id).await?;
            outcome.emails.push(QueuedEmail {
                workspace_id: workspace_id.clone(),
                subscription_id: subscription.subscription_id.clone(),
                email_type: EmailType::SubscriptionExpiredDowngrade,
                period_end: period_end_or_epoch(
                    subscription
                        .current_period_end
                        .or(workspace.current_period_end),
                ),
            });
        }
    } else if past_due && workspace.is_pro() {
        lifecycle::mark_past_due(
            &mut tx,
            &workspace_id,
            subscription.update_payment_url.as_deref(),
        )
        .await?;
        outcome.emails.push(QueuedEmail {
            workspace_id: workspace_id.clone(),
            subscription_id: subscription.subscription_id.clone(),
            email_type: EmailType::PaymentFailedPastDue,
            period_end: period_end_or_epoch(
                subscription
                    .current_period_end
                    .or(workspace.current_period_end),
            ),
        });
    } else {
        lifecycle::activate_pro(&mut tx, &workspace_id, &subscription).await?;
    }
    tx.commit().await?;
    outcome.workspace_id = Some(workspace_id);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_paddle_subscription() {
        let data = json!({
            "id": "sub_01h",
            "status": "active",
            "customer_id": "ctm_01h",
            "billing_cycle": { "interval": "year", "frequency": 1 },
            "items": [{ "quantity": 4, "price": { "id": "pri_1" } }],
            "current_billing_period": { "starts_at": "2026-01-01T00:00:00Z", "ends_at": "2027-01-01T00:00:00Z" },
            "scheduled_change": { "action": "cancel", "effective_at": "2027-01-01T00:00:00Z" },
            "management_urls": { "update_payment_method": "https://pay.example/update" },
            "custom_data": { "sketchflow_workspace_id": "ws1" }
        });
        let subscription = parse_subscription(&data).unwrap();
        assert_eq!(subscription.subscription_id, "sub_01h");
        assert_eq!(subscription.status, BillingStatus::Active);
        assert_eq!(subscription.interval, Some(BillingInterval::Year));
        assert_eq!(subscription.seats, 4);
        assert!(subscription.cancel_at_period_end);
        assert_eq!(
            subscription.current_period_end.unwrap().to_rfc3339(),
            "2027-01-01T00:00:00+00:00"
        );
        assert_eq!(
            subscription.update_payment_url.as_deref(),
            Some("https://pay.example/update")
        );
        assert!(parse_subscription(&json!({"id": "sub_1", "status": "paused"})).is_none());
    }

    #[test]
    fn rejects_unsafe_subscription_ids() {
        assert!(subscription_path("sub_01h", "/cancel").is_ok());
        assert!(subscription_path("../x", "").is_err());
        assert!(subscription_path("txn_01", "").is_err());
    }
}
