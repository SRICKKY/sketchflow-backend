use std::time::{Duration, Instant};

use axum::{body::Bytes, extract::State, http::HeaderMap, Json};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_cookies::Cookies;

use crate::{
    auth::session,
    billing::{self, get_billing_state, BillingStatus},
    error::{AppError, AppResult},
    state::AppState,
};

const BILLING_PAGE_CACHE_TTL_SECONDS: u64 = 5 * 60 * 60;

pub(crate) fn billing_overview_cache_key(user_id: &str) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:billing-overview:{user_id}",
        crate::request_logging::app_environment()
    )
}

pub(crate) fn invoice_list_cache_key(user_id: &str) -> String {
    format!(
        "sketchflow:api-cache:v1:{}:billing-invoices:{user_id}",
        crate::request_logging::app_environment()
    )
}

fn billing_overview_cache_ttl(
    status: &str,
    expires_at: Option<chrono::DateTime<Utc>>,
) -> Option<Duration> {
    let max_ttl = Duration::from_secs(BILLING_PAGE_CACHE_TTL_SECONDS);
    if status != "active" {
        return Some(max_ttl);
    }

    match expires_at {
        Some(expires_at) => (expires_at - Utc::now())
            .to_std()
            .ok()
            .filter(|ttl| !ttl.is_zero())
            .map(|ttl| ttl.min(max_ttl)),
        None => Some(max_ttl),
    }
}

pub(crate) async fn invalidate_user_billing_caches(
    cache: &crate::cache::RedisCache,
    user_id: &str,
) {
    for (cache_name, key) in [
        ("billing_overview", billing_overview_cache_key(user_id)),
        ("billing_invoices", invoice_list_cache_key(user_id)),
    ] {
        if let Err(error) = cache.delete(&key).await {
            tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_invalidation_failed",
                cache = cache_name,
                %error,
                "Billing cache will expire by TTL"
            );
        }
    }
    crate::routes::dashboard::invalidate_dashboard_counts_cache(cache, user_id).await;
}

struct PaymentAttempt {
    provider: String,
    operation: &'static str,
    started: Instant,
    event_type: Option<String>,
    succeeded: bool,
}

impl PaymentAttempt {
    fn new(provider: impl Into<String>, operation: &'static str) -> Self {
        Self {
            provider: provider.into(),
            operation,
            started: Instant::now(),
            event_type: None,
            succeeded: false,
        }
    }

    fn set_event_type(&mut self, event_type: &str) {
        self.event_type = Some(event_type.to_owned());
    }

    fn succeed(mut self) {
        self.succeeded = true;
        tracing::info!(
            subsystem = "payments",
            event = "payment_operation_succeeded",
            provider = %self.provider,
            operation = self.operation,
            event_type = self.event_type.as_deref().unwrap_or("none"),
            duration_ms = self.started.elapsed().as_millis() as u64,
            "Payment operation succeeded"
        );
    }
}

impl Drop for PaymentAttempt {
    fn drop(&mut self) {
        if !self.succeeded {
            tracing::warn!(
                subsystem = "payments",
                event = "payment_operation_failed",
                provider = %self.provider,
                operation = self.operation,
                event_type = self.event_type.as_deref().unwrap_or("unknown"),
                duration_ms = self.started.elapsed().as_millis() as u64,
                "Payment operation failed"
            );
        }
    }
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BillingOverviewResponse {
    pub status: String,
    pub plan: String,
    pub interval: Option<String>,
    #[serde(rename = "lifetimePro")]
    pub lifetime_pro: bool,
    pub starts_at: Option<String>,
    pub expires_at: Option<String>,
}

/// Return the signed-in user's current billing period and plan status.
#[utoipa::path(
    get,
    path = "/api/billing/overview",
    tag = "billing",
    responses(
        (status = 200, description = "Billing overview", body = BillingOverviewResponse),
        (status = 401, description = "Not signed in")
    )
)]
pub async fn billing_overview(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Json<BillingOverviewResponse>> {
    let user = session::optional_current_user(&cookies, &state)
        .await?
        .ok_or_else(|| AppError::Unauthorized("Sign in to view billing.".to_string()))?;
    let cache_key = billing_overview_cache_key(&user.id);
    match state
        .cache
        .get_json::<BillingOverviewResponse>(&cache_key)
        .await
    {
        Ok(Some(response)) => return Ok(Json(response)),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            subsystem = "cache",
            event = "redis_cache_read_failed",
            cache = "billing_overview",
            %error,
            "Loading billing overview from PostgreSQL"
        ),
    }

    let billing = get_billing_state(&state.db, &user.id).await?;
    let status = match billing.status {
        BillingStatus::Free => "free",
        BillingStatus::Active => "active",
        BillingStatus::Expired => "expired",
    };

    let cache_ttl = billing_overview_cache_ttl(status, billing.expires_at);
    let response = BillingOverviewResponse {
        status: status.to_string(),
        plan: billing.plan.to_string(),
        interval: billing.interval.map(|value| value.as_str().to_string()),
        lifetime_pro: billing.lifetime_pro,
        starts_at: billing.starts_at.map(|value| value.to_rfc3339()),
        expires_at: billing.expires_at.map(|value| value.to_rfc3339()),
    };
    if let Some(ttl) = cache_ttl {
        if let Err(error) = state.cache.set_json(&cache_key, &response, ttl).await {
            tracing::warn!(
                subsystem = "cache",
                event = "redis_cache_write_failed",
                cache = "billing_overview",
                %error,
                "Billing overview response was not cached"
            );
        }
    }

    Ok(Json(response))
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PaddleWebhookResponse {
    pub received: bool,
}

/// Receive Paddle transaction events after validating the signature over the raw body.
#[utoipa::path(
    post,
    path = "/api/paddle/webhook",
    tag = "billing",
    params(
        ("Paddle-Signature" = String, Header, description = "Paddle webhook signature")
    ),
    request_body(content = String, content_type = "application/json"),
    responses(
        (status = 200, description = "Webhook acknowledged", body = PaddleWebhookResponse),
        (status = 400, description = "Invalid webhook payload"),
        (status = 403, description = "Invalid webhook signature"),
        (status = 503, description = "Webhook secret not configured")
    )
)]
pub async fn paddle_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> AppResult<Json<PaddleWebhookResponse>> {
    let mut attempt = PaymentAttempt::new("paddle", "webhook_processing");
    let signature = headers
        .get("Paddle-Signature")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| AppError::BadRequest("Paddle-Signature header is required.".into()))?;
    let secret = billing::paddle::webhook_secret(&state.config)?;
    if !billing::paddle::webhook_signature_matches(&raw_body, signature, secret) {
        return Err(AppError::Forbidden(
            "Invalid Paddle webhook signature.".to_string(),
        ));
    }

    let event: Value = serde_json::from_slice(&raw_body)
        .map_err(|_| AppError::BadRequest("Paddle webhook payload is invalid.".into()))?;
    // Workspace subscriptions: seats, renewals, payment failures, cancellation.
    let outcome = crate::workspaces::billing::handle_webhook_event(&state.db, &event).await?;
    crate::workspaces::notifier::send_in_background(
        state.db.clone(),
        state.mailer.clone(),
        state.config.frontend_base_url.clone(),
        outcome.emails,
    );
    let workspace_checkout = event
        .pointer("/data/custom_data/sketchflow_workspace_id")
        .and_then(Value::as_str)
        .is_some();
    if outcome.duplicate || outcome.workspace_id.is_some() || workspace_checkout {
        attempt.set_event_type("workspace_subscription");
        attempt.succeed();
        return Ok(Json(PaddleWebhookResponse { received: true }));
    }
    let event_type = event.get("event_type").and_then(Value::as_str);
    if event_type == Some("transaction.completed") {
        attempt.set_event_type("transaction.completed");
    } else if matches!(
        event_type,
        Some("adjustment.created") | Some("adjustment.updated")
    ) {
        attempt.set_event_type("adjustment");
    } else if event_type.is_some() {
        attempt.set_event_type("other");
    }
    if event_type == Some("transaction.completed") {
        let transaction_id = event
            .get("data")
            .and_then(|data| data.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                AppError::BadRequest("Paddle webhook transaction ID is missing.".into())
            })?;
        billing::paddle::complete_transaction(&state.db, &state.config, transaction_id, None)
            .await?;
        invalidate_paddle_payment_caches(&state, transaction_id).await?;
    } else if matches!(
        event_type,
        Some("adjustment.created") | Some("adjustment.updated")
    ) {
        let data = event.get("data");
        let action = data
            .and_then(|data| data.get("action"))
            .and_then(Value::as_str);
        let status = data
            .and_then(|data| data.get("status"))
            .and_then(Value::as_str);
        let transaction_id = data
            .and_then(|data| data.get("transaction_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty());
        if let (Some(action), Some(transaction_id)) = (action, transaction_id) {
            let revoke_status = if action == "chargeback" {
                Some("chargeback")
            } else if action == "refund" && status == Some("approved") {
                Some("refunded")
            } else {
                None
            };
            if let Some(revoke_status) = revoke_status {
                billing::revoke_lifetime_purchase(&state.db, transaction_id, revoke_status).await?;
                invalidate_paddle_payment_caches(&state, transaction_id).await?;
            }
        }
    }

    attempt.succeed();
    Ok(Json(PaddleWebhookResponse { received: true }))
}

async fn invalidate_paddle_payment_caches(state: &AppState, transaction_id: &str) -> AppResult<()> {
    let user_id = billing::user_id_for_gateway_payment(&state.db, transaction_id).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_cache_keys_include_environment_and_user() {
        let overview_key = billing_overview_cache_key("user-123");
        let invoices_key = invoice_list_cache_key("user-123");

        assert!(overview_key.contains(":billing-overview:user-123"));
        assert!(invoices_key.contains(":billing-invoices:user-123"));
        assert!(overview_key.contains(crate::request_logging::app_environment()));
        assert!(invoices_key.contains(crate::request_logging::app_environment()));
    }

    #[test]
    fn active_billing_cache_expires_no_later_than_the_subscription() {
        let expires_at = Utc::now() + chrono::Duration::minutes(10);
        let ttl = billing_overview_cache_ttl("active", Some(expires_at)).unwrap();

        assert!(ttl <= Duration::from_secs(10 * 60));
        assert!(!ttl.is_zero());
    }

    #[test]
    fn non_active_billing_cache_uses_the_five_hour_ttl() {
        assert_eq!(
            billing_overview_cache_ttl("expired", None),
            Some(Duration::from_secs(BILLING_PAGE_CACHE_TTL_SECONDS))
        );
    }
}
