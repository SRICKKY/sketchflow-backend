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
        country: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<PaddleCheckout>>;

    /// Sets the subscription's seat quantity, prorated immediately.
    fn set_seat_quantity<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Switches between monthly and yearly now, keeping `seats`. Unused time
    /// is credited. Changes nothing if the payment fails. Returns Paddle's
    /// updated subscription object.
    fn change_interval<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<Value>>;

    /// Cancels at the end of the current billing period.
    fn cancel_at_period_end<'a>(&'a self, subscription_id: &'a str)
        -> BoxFuture<'a, AppResult<()>>;

    /// Cancels right away. Returns Paddle's updated subscription object.
    fn cancel_now<'a>(&'a self, subscription_id: &'a str) -> BoxFuture<'a, AppResult<Value>>;

    /// Every paid transaction of the subscription, with its adjustments.
    fn transactions<'a>(&'a self, subscription_id: &'a str)
        -> BoxFuture<'a, AppResult<Vec<Value>>>;

    /// Asks Paddle to refund a whole transaction. Returns the adjustment;
    /// Paddle may still have to approve it.
    fn refund_transaction<'a>(&'a self, transaction_id: &'a str)
        -> BoxFuture<'a, AppResult<Value>>;

    /// Removes a scheduled cancellation.
    fn resume<'a>(&'a self, subscription_id: &'a str) -> BoxFuture<'a, AppResult<()>>;

    /// What changing the subscription to `seats` seats would cost, without
    /// changing it.
    fn preview_seats<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<SeatCosts>>;

    /// The subscription's price per seat and next charge.
    fn billing_summary<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<SeatCosts>>;

    /// How the subscription is paid, and where the payer can change that.
    fn payment_method<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<PaymentMethod>>;

    /// The subscription a paid checkout created, as Paddle reports it now.
    /// `None` while the payment is still processing.
    fn checkout_subscription<'a>(
        &'a self,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<CheckoutSubscription>>>;
}

/// Money for a seat count, in minor units of `currency` (cents for USD).
/// For a preview, `charge_now_minor` is the prorated charge for the change;
/// for a summary it is 0.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeatCosts {
    pub currency: String,
    pub interval: Option<BillingInterval>,
    /// Price of one seat for one period, before tax.
    pub price_per_seat_minor: i64,
    pub seats: i64,
    pub charge_now_minor: i64,
    /// Unused time worth more than the new charge: kept as Paddle credit for
    /// later payments. Only set on a preview.
    pub credit_minor: i64,
    /// The price of all `seats` for one period, tax included.
    pub period_total_minor: i64,
    /// What the next renewal will charge: the period total less any Paddle
    /// credit.
    pub next_charge_minor: i64,
    pub next_billed_at: Option<DateTime<Utc>>,
}

/// The payment method of the latest successful payment. Card details are
/// `None` for other kinds, such as PayPal.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentMethod {
    /// Paddle's method type: "card", "paypal", "apple_pay"...
    pub kind: Option<String>,
    /// Paddle's card type: "visa", "mastercard"...
    pub brand: Option<String>,
    pub last4: Option<String>,
    pub expiry_month: Option<i64>,
    pub expiry_year: Option<i64>,
    /// Opens the payer's Paddle portal. The link expires, so it is read
    /// fresh each time and never stored.
    pub update_url: Option<String>,
}

/// Reads a subscription's transactions, newest first, for the method of the
/// latest payment that went through.
pub fn parse_payment_method(transactions: &Value) -> PaymentMethod {
    let payment = transactions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|transaction| transaction.get("payments").and_then(Value::as_array))
        .flatten()
        .find(|payment| payment.get("status").and_then(Value::as_str) == Some("captured"));
    let Some(details) = payment.and_then(|payment| payment.get("method_details")) else {
        return PaymentMethod::default();
    };
    let text = |path: &str| {
        details
            .pointer(path)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let number = |path: &str| details.pointer(path).and_then(Value::as_i64);
    PaymentMethod {
        kind: text("/type"),
        brand: text("/card/type"),
        last4: text("/card/last4"),
        expiry_month: number("/card/expiry_month"),
        expiry_year: number("/card/expiry_year"),
        update_url: None,
    }
}

/// An annual plan is refunded in full when its owner asks within this many
/// days of buying it. Monthly payments and renewals are not refunded. The UI's
/// Refund Policy page states the same number.
pub const ANNUAL_REFUND_DAYS: i64 = 15;

/// What cancelling an annual plan now would pay back.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefundOffer {
    pub eligible: bool,
    /// Within the 15 days, but part of the price was already turned into, or
    /// paid with, Paddle credit, so support has to work out the amount.
    pub contact_support: bool,
    pub amount_minor: i64,
    pub currency: String,
    /// When the 15 days end. `None` without an annual payment.
    pub refundable_until: Option<DateTime<Utc>>,
    /// Payments still to refund.
    #[serde(skip)]
    pub transaction_ids: Vec<String>,
}

fn buys_annual_plan(transaction: &Value) -> bool {
    transaction
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|item| {
            // Leaving the annual plan lists it with a negative quantity.
            item.get("quantity").and_then(Value::as_i64).unwrap_or(0) > 0
                && item
                    .pointer("/price/billing_cycle/interval")
                    .and_then(Value::as_str)
                    == Some("year")
        })
}

/// A refund that was asked for and not turned down.
fn already_refunded(transaction: &Value) -> bool {
    transaction
        .get("adjustments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|adjustment| {
            let text = |key: &str| adjustment.get(key).and_then(Value::as_str);
            text("action") == Some("refund") && text("status") != Some("rejected")
        })
}

/// Works out the refund from a subscription's transactions. The 15 days start
/// at its first annual payment, so renewals and switching away and back don't
/// restart them. Seats added to the annual plan since then are refunded too.
pub fn annual_refund(transactions: &[Value], now: DateTime<Utc>) -> RefundOffer {
    let mut paid: Vec<(DateTime<Utc>, &Value)> = transactions
        .iter()
        .filter_map(|transaction| Some((parse_time(transaction.get("billed_at"))?, transaction)))
        .collect();
    paid.sort_by_key(|(billed_at, _)| *billed_at);
    let Some(first) = paid.iter().position(|(_, item)| buys_annual_plan(item)) else {
        return RefundOffer::default();
    };
    let until = paid[first].0 + chrono::Duration::days(ANNUAL_REFUND_DAYS);
    let mut offer = RefundOffer {
        refundable_until: Some(until),
        currency: paid[first]
            .1
            .get("currency_code")
            .and_then(Value::as_str)
            .unwrap_or("USD")
            .to_string(),
        ..RefundOffer::default()
    };
    if now >= until {
        return offer;
    }
    for (_, transaction) in &paid[first..] {
        let total = |key: &str| minor(transaction.pointer(&format!("/details/totals/{key}")));
        if total("credit_to_balance") > 0 || total("credit") > 0 {
            offer.contact_support = true;
        }
        let amount = total("grand_total");
        if amount <= 0 || already_refunded(transaction) {
            continue;
        }
        if let Some(id) = transaction.get("id").and_then(Value::as_str) {
            offer.amount_minor += amount;
            offer.transaction_ids.push(id.to_string());
        }
    }
    if offer.contact_support {
        offer.amount_minor = 0;
        offer.transaction_ids.clear();
    }
    offer.eligible = !offer.contact_support;
    offer
}

fn minor(value: Option<&Value>) -> i64 {
    value
        .and_then(Value::as_str)
        .and_then(|amount| amount.parse::<i64>().ok())
        .unwrap_or(0)
}

/// One seat for one period, in the subscription's currency. The price's
/// `unit_price` is the base (USD) price, so a subscription billed in another
/// currency, such as INR, reads it from the recurring line item instead.
fn price_per_seat(data: &Value) -> i64 {
    let line = data
        .pointer("/recurring_transaction_details/line_items/0/unit_totals/subtotal")
        .or_else(|| data.pointer("/next_transaction/details/line_items/0/unit_totals/subtotal"));
    if let Some(amount) = line {
        return minor(Some(amount));
    }
    let currency = data.get("currency_code").and_then(Value::as_str);
    let price_currency = data
        .pointer("/items/0/price/unit_price/currency_code")
        .and_then(Value::as_str);
    match (currency, price_currency) {
        (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b) => 0,
        _ => minor(data.pointer("/items/0/price/unit_price/amount")),
    }
}

/// Reads a Paddle subscription, or a subscription preview, into seat costs.
pub fn parse_seat_costs(data: &Value) -> SeatCosts {
    let seats = data
        .get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("quantity").and_then(Value::as_i64))
                .sum::<i64>()
        })
        .unwrap_or(0);
    let next_totals = data
        .pointer("/recurring_transaction_details/totals")
        .or_else(|| data.pointer("/next_transaction/details/totals"));
    SeatCosts {
        currency: data
            .get("currency_code")
            .and_then(Value::as_str)
            .unwrap_or("USD")
            .to_string(),
        interval: parse_interval(data),
        price_per_seat_minor: price_per_seat(data),
        seats,
        charge_now_minor: minor(data.pointer("/immediate_transaction/details/totals/grand_total")),
        credit_minor: minor(
            data.pointer("/immediate_transaction/details/totals/credit_to_balance"),
        ),
        period_total_minor: minor(next_totals.and_then(|totals| totals.get("total"))),
        next_charge_minor: minor(next_totals.and_then(|totals| totals.get("grand_total"))),
        next_billed_at: parse_time(data.get("next_billed_at")),
    }
}

/// A paid checkout: the workspace it was bought for and Paddle's
/// subscription object.
#[derive(Debug, Clone)]
pub struct CheckoutSubscription {
    pub workspace_id: Option<String>,
    pub subscription: Value,
    /// Paddle's transaction object, recorded as the first invoice.
    pub transaction: Value,
}

/// Records a paid workspace transaction (the first payment or a renewal) as
/// an invoice for the workspace owner, who pays. Once per transaction.
/// Returns the owner's id when a new invoice was written.
pub async fn record_workspace_invoice(
    db: &PgPool,
    transaction: &Value,
) -> AppResult<Option<String>> {
    let Some(transaction_id) = transaction
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("txn_"))
    else {
        return Ok(None);
    };
    if !matches!(
        transaction.get("status").and_then(Value::as_str),
        Some("paid") | Some("completed")
    ) {
        return Ok(None);
    }
    let workspace_id = transaction
        .pointer("/custom_data/sketchflow_workspace_id")
        .and_then(Value::as_str);
    let subscription_id = transaction.get("subscription_id").and_then(Value::as_str);
    let workspace: Option<(String, String, String)> = sqlx::query_as(
        "SELECT owner_id, id, name FROM workspaces
         WHERE id = $1 OR ($2::text IS NOT NULL AND paddle_subscription_id = $2)
         ORDER BY (id = $1) DESC LIMIT 1",
    )
    .bind(workspace_id.unwrap_or(""))
    .bind(subscription_id)
    .fetch_optional(db)
    .await?;
    let Some((owner, workspace_id, workspace_name)) = workspace else {
        // The first payment for a new workspace can arrive before the
        // subscription event that creates it. Refuse for now so Paddle
        // sends it again once the workspace exists.
        if let Some(id) = workspace_id {
            let pending: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM workspace_checkouts
                 WHERE workspace_id=$1 AND status='PENDING')",
            )
            .bind(id)
            .fetch_one(db)
            .await?;
            if pending {
                return Err(AppError::ServiceUnavailable(
                    "The workspace for this payment isn't created yet.".into(),
                ));
            }
        }
        return Ok(None);
    };
    let amount_minor = transaction
        .pointer("/details/totals/grand_total")
        .and_then(Value::as_str)
        .and_then(|amount| amount.parse::<i32>().ok())
        .unwrap_or(0);
    let currency = transaction
        .get("currency_code")
        .and_then(Value::as_str)
        .unwrap_or("USD");
    let paid_at = parse_time(transaction.get("billed_at"))
        .or_else(|| parse_time(transaction.get("updated_at")))
        .unwrap_or_else(Utc::now);
    let period_start =
        parse_time(transaction.pointer("/billing_period/starts_at")).unwrap_or(paid_at);
    let period_end =
        parse_time(transaction.pointer("/billing_period/ends_at")).unwrap_or(period_start);
    let interval = match transaction
        .pointer("/items/0/price/billing_cycle/interval")
        .and_then(Value::as_str)
    {
        Some("year") => "year",
        _ => "month",
    };
    let inserted = sqlx::query(
        "INSERT INTO invoices
           (id, user_id, subscription_id, number, interval, amount_minor, currency, status,
            paid_at, period_start, period_end, gateway_order_id, gateway_payment_id,
            workspace_id, workspace_name)
         VALUES ($1, $2, NULL, $3, $4, $5, $6, 'paid', $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (gateway_payment_id) DO NOTHING",
    )
    .bind(cuid2::create_id())
    .bind(&owner)
    .bind(legacy::invoice_number(paid_at, transaction_id))
    .bind(interval)
    .bind(amount_minor)
    .bind(currency)
    .bind(paid_at)
    .bind(period_start)
    .bind(period_end)
    .bind(subscription_id)
    .bind(transaction_id)
    .bind(workspace_id)
    .bind(workspace_name)
    .execute(db)
    .await?
    .rows_affected();
    Ok((inserted > 0).then_some(owner))
}

/// Turns a paid checkout into the same change a `subscription.activated`
/// webhook makes, so a workspace becomes Pro right after payment even when
/// the webhook is late or can't arrive (local development).
pub async fn apply_checkout_subscription(
    db: &PgPool,
    workspace_id: &str,
    checkout: CheckoutSubscription,
) -> AppResult<WebhookOutcome> {
    if checkout.workspace_id.as_deref() != Some(workspace_id) {
        return Err(AppError::Forbidden(
            "This payment was made for a different workspace.".into(),
        ));
    }
    let mut data = checkout.subscription;
    let subscription_id = data
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("sub_"))
        .ok_or_else(|| AppError::Gateway(502, "Paddle returned an invalid subscription.".into()))?
        .to_string();
    let updated_at = data
        .get("updated_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(object) = data.as_object_mut() {
        let custom = object.entry("custom_data").or_insert_with(|| json!({}));
        if !custom.is_object() {
            *custom = json!({});
        }
        custom["sketchflow_workspace_id"] = json!(workspace_id);
    }
    let event = json!({
        "event_id": format!("checkout-confirm:{subscription_id}:{updated_at}"),
        "event_type": "subscription.activated",
        "occurred_at": if updated_at.is_empty() { Value::Null } else { json!(updated_at) },
        "data": data,
    });
    handle_webhook_event(db, &event).await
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

/// The currency a new checkout's transaction is created in. Customers in
/// India pay in INR, the only currency Paddle offers UPI for; everyone else
/// keeps paying in USD.
pub fn checkout_currency(country: Option<&str>) -> &'static str {
    match country.map(str::trim) {
        Some(code) if code.eq_ignore_ascii_case("IN") => "INR",
        _ => "USD",
    }
}

/// How a subscription change is billed. A UPI Autopay mandate only covers
/// its fixed renewal amount, so Paddle declines any charge taken right away;
/// for UPI the difference is added to the next renewal instead.
pub fn proration_mode_for(method: &PaymentMethod) -> &'static str {
    if method
        .kind
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("upi"))
    {
        "prorated_next_billing_period"
    } else {
        "prorated_immediately"
    }
}

impl PaddleSeatBilling {
    async fn proration_mode(&self, subscription_id: &str) -> AppResult<&'static str> {
        subscription_path(subscription_id, "")?; // validates the id
        let transactions = paddle::paddle_request(
            &self.config,
            &format!(
                "/transactions?subscription_id={subscription_id}&status=paid,completed&per_page=10"
            ),
            reqwest::Method::GET,
            None,
            None,
        )
        .await?;
        Ok(proration_mode_for(&parse_payment_method(
            transactions.get("data").unwrap_or(&Value::Null),
        )))
    }
}

impl SeatBilling for PaddleSeatBilling {
    fn create_checkout<'a>(
        &'a self,
        workspace_id: &'a str,
        interval: BillingInterval,
        seats: i64,
        customer_email: &'a str,
        country: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<PaddleCheckout>> {
        Box::pin(async move {
            let config = &*self.config;
            let client_token = paddle::required_config(
                config.paddle_client_token.as_deref(),
                "PADDLE_CLIENT_TOKEN",
            )?;
            let price_id = paddle::configured_price_id(config, legacy_interval(interval))?;
            // A one-time price would take the payment but start no
            // subscription, so refuse before the customer pays.
            let price = paddle::paddle_request(
                config,
                &format!("/prices/{price_id}"),
                reqwest::Method::GET,
                None,
                None,
            )
            .await?;
            if price
                .pointer("/data/billing_cycle")
                .is_none_or(Value::is_null)
            {
                tracing::error!(
                    subsystem = "billing",
                    event = "paddle_price_not_recurring",
                    price_id,
                    "Workspace checkout refused: PADDLE_PRICE_ID_MONTHLY and \
                     PADDLE_PRICE_ID_YEARLY must be recurring Paddle prices"
                );
                return Err(AppError::Gateway(
                    503,
                    "Checkout isn't available right now. Please try again later.".into(),
                ));
            }
            let _ = customer_email; // Paddle checkout asks for the email itself.
            let create = |currency: &'static str| {
                let body = json!({
                    "collection_mode": "automatic",
                    "currency_code": currency,
                    "items": [{ "price_id": price_id, "quantity": seats.max(1) }],
                    "custom_data": { "sketchflow_workspace_id": workspace_id },
                });
                let key = cuid2::create_id();
                async move {
                    paddle::paddle_request(
                        config,
                        "/transactions",
                        reqwest::Method::POST,
                        Some(body),
                        Some(&key),
                    )
                    .await
                }
            };
            let currency = checkout_currency(country);
            let value = match create(currency).await {
                Ok(value) => value,
                // INR needs an India price on the Paddle price (a country
                // override, or automatic currency conversion). Without one,
                // still sell in USD rather than refuse the checkout.
                Err(error) if currency != "USD" => {
                    tracing::warn!(
                        subsystem = "billing",
                        event = "paddle_local_currency_unavailable",
                        currency,
                        price_id,
                        error = %error,
                        "Paddle refused a checkout in the local currency; falling back to USD. \
                         Add an India (INR) price override or turn on automatic currency \
                         conversion so Indian customers can pay with UPI"
                    );
                    create("USD").await?
                }
                Err(error) => return Err(error),
            };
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
                    "proration_billing_mode": self.proration_mode(subscription_id).await?,
                })),
                None,
            )
            .await?;
            Ok(())
        })
    }

    fn change_interval<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<Value>> {
        Box::pin(async move {
            let config = &*self.config;
            let price_id = paddle::configured_price_id(config, legacy_interval(interval))?;
            let mut response = paddle::paddle_request(
                config,
                &subscription_path(subscription_id, "")?,
                reqwest::Method::PATCH,
                Some(json!({
                    "items": [{ "price_id": price_id, "quantity": seats.max(1) }],
                    "proration_billing_mode": self.proration_mode(subscription_id).await?,
                    "on_payment_failure": "prevent_change",
                })),
                None,
            )
            .await?;
            Ok(response["data"].take())
        })
    }

    fn preview_seats<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<SeatCosts>> {
        Box::pin(async move {
            let config = &*self.config;
            let price_id = paddle::configured_price_id(config, legacy_interval(interval))?;
            let preview = paddle::paddle_request(
                config,
                &subscription_path(subscription_id, "/preview")?,
                reqwest::Method::PATCH,
                Some(json!({
                    "items": [{ "price_id": price_id, "quantity": seats.max(1) }],
                    "proration_billing_mode": self.proration_mode(subscription_id).await?,
                })),
                None,
            )
            .await?;
            Ok(parse_seat_costs(
                preview.get("data").unwrap_or(&Value::Null),
            ))
        })
    }

    fn billing_summary<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<SeatCosts>> {
        Box::pin(async move {
            let subscription = paddle::paddle_request(
                &self.config,
                &subscription_path(
                    subscription_id,
                    "?include=next_transaction,recurring_transaction_details",
                )?,
                reqwest::Method::GET,
                None,
                None,
            )
            .await?;
            let mut costs = parse_seat_costs(subscription.get("data").unwrap_or(&Value::Null));
            costs.charge_now_minor = 0;
            Ok(costs)
        })
    }

    fn payment_method<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<PaymentMethod>> {
        Box::pin(async move {
            let path = subscription_path(subscription_id, "")?;
            let transactions_path = format!(
                "/transactions?subscription_id={subscription_id}&status=paid,completed&per_page=10"
            );
            let (subscription, transactions) = tokio::try_join!(
                paddle::paddle_request(&self.config, &path, reqwest::Method::GET, None, None),
                paddle::paddle_request(
                    &self.config,
                    &transactions_path,
                    reqwest::Method::GET,
                    None,
                    None,
                ),
            )?;
            let mut method = parse_payment_method(transactions.get("data").unwrap_or(&Value::Null));
            method.update_url = subscription
                .pointer("/data/management_urls/update_payment_method")
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(method)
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

    fn cancel_now<'a>(&'a self, subscription_id: &'a str) -> BoxFuture<'a, AppResult<Value>> {
        Box::pin(async move {
            let mut response = paddle::paddle_request(
                &self.config,
                &subscription_path(subscription_id, "/cancel")?,
                reqwest::Method::POST,
                Some(json!({ "effective_from": "immediately" })),
                None,
            )
            .await?;
            Ok(response["data"].take())
        })
    }

    fn transactions<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<Vec<Value>>> {
        Box::pin(async move {
            subscription_path(subscription_id, "")?;
            let mut found: Vec<Value> = Vec::new();
            let mut after = String::new();
            loop {
                let mut page = paddle::paddle_request(
                    &self.config,
                    &format!(
                        "/transactions?subscription_id={subscription_id}&status=paid,completed\
                         &include=adjustments&order_by=id[ASC]&per_page=30{after}"
                    ),
                    reqwest::Method::GET,
                    None,
                    None,
                )
                .await?;
                let more = page
                    .pointer("/meta/pagination/has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Value::Array(items) = page["data"].take() {
                    found.extend(items);
                }
                let last = found
                    .last()
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| paddle::valid_path_id(id))
                    .map(|id| format!("&after={id}"));
                match last {
                    Some(next) if more && next != after => after = next,
                    _ => return Ok(found),
                }
            }
        })
    }

    fn refund_transaction<'a>(
        &'a self,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, AppResult<Value>> {
        Box::pin(async move {
            let mut response = paddle::paddle_request(
                &self.config,
                "/adjustments",
                reqwest::Method::POST,
                Some(json!({
                    "action": "refund",
                    "type": "full",
                    "transaction_id": transaction_id,
                    "reason": "Annual plan cancelled within the refund period",
                })),
                None,
            )
            .await?;
            Ok(response["data"].take())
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

    fn checkout_subscription<'a>(
        &'a self,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<CheckoutSubscription>>> {
        Box::pin(async move {
            if !transaction_id.starts_with("txn_") || !paddle::valid_path_id(transaction_id) {
                return Err(AppError::BadRequest("Invalid Paddle transaction.".into()));
            }
            let transaction = paddle::paddle_request(
                &self.config,
                &format!("/transactions/{transaction_id}"),
                reqwest::Method::GET,
                None,
                None,
            )
            .await?;
            let data = transaction.get("data").cloned().unwrap_or(Value::Null);
            let paid = matches!(
                data.get("status").and_then(Value::as_str),
                Some("paid") | Some("completed")
            );
            if !paid {
                return Ok(None);
            }
            let Some(subscription_id) = data.get("subscription_id").and_then(Value::as_str) else {
                // Paddle only starts a subscription for recurring prices.
                tracing::error!(
                    subsystem = "billing",
                    event = "paddle_checkout_without_subscription",
                    transaction_id,
                    "Paddle took a workspace payment but started no subscription: \
                     PADDLE_PRICE_ID_MONTHLY and PADDLE_PRICE_ID_YEARLY must be recurring prices"
                );
                return Err(AppError::Gateway(
                    502,
                    "Your payment went through, but we couldn't start the subscription. \
                     Please contact support."
                        .into(),
                ));
            };
            let subscription = paddle::paddle_request(
                &self.config,
                &subscription_path(subscription_id, "")?,
                reqwest::Method::GET,
                None,
                None,
            )
            .await?;
            Ok(Some(CheckoutSubscription {
                workspace_id: data
                    .pointer("/custom_data/sketchflow_workspace_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                subscription: subscription.get("data").cloned().unwrap_or(Value::Null),
                transaction: data,
            }))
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

/// Switches a Pro workspace between monthly and yearly billing. The charge
/// and the renewal date come from Paddle's answer, so the workspace is right
/// at once; the `subscription.updated` webhook then confirms the same state.
pub async fn change_interval(
    db: &PgPool,
    billing: &dyn SeatBilling,
    workspace_id: &str,
    interval: BillingInterval,
) -> AppResult<()> {
    let mut tx = db.begin().await?;
    // Held until Paddle answers, so a double click or a seat change waits.
    let workspace = lock_workspace(&mut tx, workspace_id).await?;
    let subscription_id = interval_change_subscription(&workspace)?;
    if workspace.billing_interval == Some(interval) {
        return Err(AppError::Conflict(
            "This workspace already has that plan.".into(),
        ));
    }
    let data = billing
        .change_interval(&subscription_id, interval, i64::from(workspace.seat_limit))
        .await?;
    match parse_subscription(&data) {
        Some(subscription) if subscription.status != BillingStatus::Canceled => {
            lifecycle::activate_pro(&mut tx, workspace_id, &subscription).await?;
        }
        // Paddle accepted the change; the webhook brings the details.
        _ => {
            sqlx::query("UPDATE workspaces SET billing_interval=$2,updated_at=now() WHERE id=$1")
                .bind(workspace_id)
                .bind(interval)
                .execute(&mut *tx)
                .await?;
        }
    }
    if let Some(updated_at) = parse_time(data.get("updated_at")) {
        // An older webhook still on its way must not undo this.
        sqlx::query(
            "UPDATE workspaces SET paddle_event_at=GREATEST(paddle_event_at,$2) WHERE id=$1",
        )
        .bind(workspace_id)
        .bind(updated_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// What the workspace's owner would get back by cancelling now. Only Pro on
/// annual billing can get anything; Paddle isn't asked for the rest.
pub async fn refund_offer(
    billing: &dyn SeatBilling,
    workspace: &super::Workspace,
) -> AppResult<RefundOffer> {
    match &workspace.paddle_subscription_id {
        Some(subscription_id)
            if workspace.is_pro() && workspace.billing_interval == Some(BillingInterval::Year) =>
        {
            let transactions = billing.transactions(subscription_id).await?;
            Ok(annual_refund(&transactions, Utc::now()))
        }
        _ => Ok(RefundOffer::default()),
    }
}

/// Refunds an annual plan bought in the last 15 days and ends it now. The
/// refund is asked for first: if Paddle refuses it, the plan stays. If ending
/// the plan then fails, trying again skips what was already refunded.
pub async fn cancel_with_refund(
    db: &PgPool,
    billing: &dyn SeatBilling,
    workspace_id: &str,
) -> AppResult<RefundOffer> {
    let mut tx = db.begin().await?;
    // Held until Paddle answers, so a double click can't refund twice.
    let workspace = lock_workspace(&mut tx, workspace_id).await?;
    let offer = refund_offer(billing, &workspace).await?;
    let Some(subscription_id) = workspace
        .paddle_subscription_id
        .as_deref()
        .filter(|_| offer.eligible)
    else {
        return Err(AppError::Conflict(if offer.contact_support {
            "Part of this plan was paid with credit, so we need to work out the refund. \
             Please email help@sketchflow.online."
                .into()
        } else {
            format!(
                "Only annual plans can be refunded, within {ANNUAL_REFUND_DAYS} days of purchase."
            )
        }));
    };
    for transaction_id in &offer.transaction_ids {
        let adjustment = billing.refund_transaction(transaction_id).await?;
        // Outside `tx`: the refund stands even if a later step fails.
        set_refund_status(db, transaction_id, adjustment.get("status")).await?;
    }
    let data = billing.cancel_now(subscription_id).await?;
    lifecycle::downgrade_to_free(&mut tx, workspace_id).await?;
    // An older webhook still on its way must not turn Pro back on.
    sqlx::query("UPDATE workspaces SET paddle_event_at=GREATEST(paddle_event_at,$2) WHERE id=$1")
        .bind(workspace_id)
        .bind(parse_time(data.get("updated_at")).unwrap_or_else(Utc::now))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(
        subsystem = "billing",
        event = "annual_plan_refunded",
        workspace_id,
        amount_minor = offer.amount_minor,
        currency = %offer.currency,
        "Annual plan cancelled with a refund"
    );
    Ok(offer)
}

/// Shows a refund on the payment's invoice: "refund pending" until Paddle
/// approves it, back to "paid" if Paddle turns it down. Returns the payer.
async fn set_refund_status(
    db: &PgPool,
    transaction_id: &str,
    adjustment_status: Option<&Value>,
) -> AppResult<Option<String>> {
    let status = match adjustment_status.and_then(Value::as_str) {
        Some("approved") => "refunded",
        Some("rejected") => "paid",
        _ => "refund pending",
    };
    Ok(sqlx::query_scalar(
        "UPDATE invoices SET status=$2 WHERE gateway_payment_id=$1 RETURNING user_id",
    )
    .bind(transaction_id)
    .bind(status)
    .fetch_optional(db)
    .await?)
}

/// Applies Paddle's decision on a full refund (`adjustment.*` events) to the
/// invoice. Returns the payer, whose invoice list changed.
pub async fn apply_refund_event(db: &PgPool, adjustment: &Value) -> AppResult<Option<String>> {
    let text = |key: &str| adjustment.get(key).and_then(Value::as_str);
    let (Some("refund"), Some("full"), Some(transaction_id)) =
        (text("action"), text("type"), text("transaction_id"))
    else {
        return Ok(None);
    };
    // Events can arrive out of order; only a decision is worth recording.
    if !matches!(text("status"), Some("approved") | Some("rejected")) {
        return Ok(None);
    }
    set_refund_status(db, transaction_id, adjustment.get("status")).await
}

/// The subscription to switch, or why it can't be switched now.
pub fn interval_change_subscription(workspace: &super::Workspace) -> AppResult<String> {
    let Some(subscription_id) = workspace
        .paddle_subscription_id
        .clone()
        .filter(|_| workspace.is_pro())
    else {
        return Err(AppError::BadRequest(
            "This workspace has no Pro subscription.".into(),
        ));
    };
    if workspace.cancel_at_period_end {
        return Err(AppError::Conflict(
            "This subscription is cancelled. Choose Keep Pro before changing the plan.".into(),
        ));
    }
    if workspace.billing_status == BillingStatus::PastDue {
        return Err(AppError::Conflict(
            "The last payment didn't go through. Update the payment method before changing the plan."
                .into(),
        ));
    }
    Ok(subscription_id)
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
    // A first payment for a new workspace: create the workspace from its
    // saved checkout, so the plan below applies to it. A canceled
    // subscription never creates one.
    if event_type != "subscription.canceled" && subscription.status != BillingStatus::Canceled {
        if let Some(id) = data
            .pointer("/custom_data/sketchflow_workspace_id")
            .and_then(Value::as_str)
        {
            if super::onboarding::provision_from_checkout(&mut tx, id).await? {
                tracing::info!(
                    subsystem = "billing",
                    event = "workspace_provisioned_after_payment",
                    workspace_id = id,
                    "Created a paid workspace from its checkout"
                );
            }
        }
    }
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
    fn reads_seat_costs_from_a_paddle_subscription_preview() {
        // Shape of PATCH /subscriptions/{id}/preview going from 2 to 3 seats.
        let preview = json!({
            "currency_code": "USD",
            "next_billed_at": "2027-01-13T14:24:53.650183Z",
            "billing_cycle": { "frequency": 1, "interval": "month" },
            "items": [{ "quantity": 3, "price": { "unit_price": { "amount": "500", "currency_code": "USD" } } }],
            "immediate_transaction": { "details": { "totals": { "subtotal": "500", "grand_total": "590" } } },
            "next_transaction": { "details": { "totals": { "subtotal": "1500", "grand_total": "1770" } } },
            "recurring_transaction_details": { "totals": { "subtotal": "1500", "grand_total": "1770" } }
        });
        let costs = parse_seat_costs(&preview);
        assert_eq!(costs.currency, "USD");
        assert_eq!(costs.interval, Some(BillingInterval::Month));
        assert_eq!(costs.price_per_seat_minor, 500);
        assert_eq!(costs.seats, 3);
        assert_eq!(costs.charge_now_minor, 590);
        assert_eq!(costs.next_charge_minor, 1770);
        assert_eq!(costs.credit_minor, 0);
        assert!(costs.next_billed_at.is_some());

        // A plain subscription has no immediate charge.
        let summary = parse_seat_costs(&json!({
            "items": [{ "quantity": 2, "price": { "unit_price": { "amount": "5000" } } }],
            "billing_cycle": { "interval": "year" },
            "next_transaction": { "details": { "totals": { "subtotal": "10000", "grand_total": "11800" } } }
        }));
        assert_eq!(summary.charge_now_minor, 0);
        assert_eq!(summary.next_charge_minor, 11800);
        assert_eq!(summary.interval, Some(BillingInterval::Year));
    }

    #[test]
    fn reads_the_seat_price_of_a_subscription_billed_in_inr() {
        // The price's unit_price stays the USD base price; the line item
        // carries what one seat costs in the subscription's currency.
        let costs = parse_seat_costs(&json!({
            "currency_code": "INR",
            "items": [{ "quantity": 2, "price": { "unit_price": { "amount": "500", "currency_code": "USD" } } }],
            "recurring_transaction_details": {
                "line_items": [{ "unit_totals": { "subtotal": "44900" } }],
                "totals": { "total": "105964", "grand_total": "105964" }
            }
        }));
        assert_eq!(costs.currency, "INR");
        assert_eq!(costs.price_per_seat_minor, 44900);

        // Without a line item, a price in another currency isn't passed off
        // as the seat price.
        let unknown = parse_seat_costs(&json!({
            "currency_code": "INR",
            "items": [{ "quantity": 2, "price": { "unit_price": { "amount": "500", "currency_code": "USD" } } }]
        }));
        assert_eq!(unknown.price_per_seat_minor, 0);
    }

    #[test]
    fn checkouts_in_india_are_in_inr() {
        assert_eq!(checkout_currency(Some("IN")), "INR");
        assert_eq!(checkout_currency(Some(" in ")), "INR");
        assert_eq!(checkout_currency(Some("US")), "USD");
        assert_eq!(checkout_currency(None), "USD");
    }

    #[test]
    fn upi_subscriptions_move_changes_to_the_next_renewal() {
        let method = |kind: &str| PaymentMethod {
            kind: Some(kind.into()),
            ..PaymentMethod::default()
        };
        assert_eq!(
            proration_mode_for(&method("upi")),
            "prorated_next_billing_period"
        );
        assert_eq!(proration_mode_for(&method("card")), "prorated_immediately");
        assert_eq!(
            proration_mode_for(&PaymentMethod::default()),
            "prorated_immediately"
        );
    }

    #[test]
    fn annual_plans_are_refunded_for_15_days_from_the_first_annual_payment() {
        let transaction = |id: &str, billed_at: &str, interval: &str, total: &str| {
            json!({ "id": id, "billed_at": billed_at, "currency_code": "USD",
                "items": [{ "quantity": 1, "price": { "billing_cycle": { "interval": interval } } }],
                "details": { "totals": { "grand_total": total, "credit": "0", "credit_to_balance": "0" } } })
        };
        let at = |time: &str| parse_time(Some(&json!(time))).unwrap();
        let monthly = transaction("txn_m", "2026-11-30T00:00:00Z", "month", "590");
        assert_eq!(
            annual_refund(&[monthly.clone()], at("2026-12-01T00:00:00Z")),
            RefundOffer::default()
        );

        // Monthly, switched to annual, then a seat added. Any order.
        let mut all = vec![
            transaction("txn_seat", "2026-12-05T00:00:00Z", "year", "5800"),
            monthly,
            transaction("txn_y", "2026-12-01T00:00:00Z", "year", "5310"),
        ];
        let offer = annual_refund(&all, at("2026-12-15T23:59:59Z"));
        assert!(offer.eligible);
        assert_eq!(offer.amount_minor, 11110);
        assert_eq!(offer.transaction_ids, ["txn_y", "txn_seat"]);
        assert_eq!(offer.refundable_until, Some(at("2026-12-16T00:00:00Z")));
        assert!(!annual_refund(&all, at("2026-12-16T00:00:00Z")).eligible);

        // A renewal doesn't start a new 15 days.
        all.push(transaction(
            "txn_r",
            "2027-12-01T00:00:00Z",
            "year",
            "11800",
        ));
        assert!(!annual_refund(&all, at("2027-12-02T00:00:00Z")).eligible);
        all.pop();

        // Trying again skips what Paddle already refunded, unless turned down.
        all[2]["adjustments"] = json!([{ "action": "refund", "status": "pending_approval" }]);
        let retry = annual_refund(&all, at("2026-12-06T00:00:00Z"));
        assert!(retry.eligible);
        assert_eq!(retry.transaction_ids, ["txn_seat"]);
        all[2]["adjustments"][0]["status"] = json!("rejected");
        assert_eq!(
            annual_refund(&all, at("2026-12-06T00:00:00Z")).amount_minor,
            11110
        );

        // Removing a seat left credit: paying it all back would pay twice.
        let mut removed = transaction("txn_less", "2026-12-06T00:00:00Z", "year", "0");
        removed["details"]["totals"]["credit_to_balance"] = json!("5800");
        all.push(removed);
        let offer = annual_refund(&all, at("2026-12-07T00:00:00Z"));
        assert!(offer.contact_support && !offer.eligible);
        assert_eq!((offer.amount_minor, offer.transaction_ids.len()), (0, 0));
    }

    #[test]
    fn going_back_to_monthly_leaves_credit_and_charges_nothing() {
        // Totals Paddle's sandbox returned for 3 seats, yearly to monthly.
        let costs = parse_seat_costs(&json!({
            "items": [{ "quantity": 3, "price": { "unit_price": { "amount": "500" } } }],
            "billing_cycle": { "interval": "month" },
            "immediate_transaction": { "details": { "totals": {
                "total": "-15930", "grand_total": "0", "credit_to_balance": "15930" } } },
            "recurring_transaction_details": { "totals": { "total": "1770", "grand_total": "0" } }
        }));
        assert_eq!((costs.charge_now_minor, costs.credit_minor), (0, 15930));
        // The credit pays the next renewal, but the plan's price is the same.
        assert_eq!(
            (costs.period_total_minor, costs.next_charge_minor),
            (1770, 0)
        );
    }

    #[test]
    fn reads_the_method_of_the_latest_successful_payment() {
        let transactions = json!([
            { "id": "txn_3", "payments": [] },
            { "id": "txn_2", "payments": [
                { "status": "error", "method_details": { "type": "card",
                    "card": { "type": "visa", "last4": "0002", "expiry_month": 1, "expiry_year": 2030 } } },
                { "status": "captured", "method_details": { "type": "card",
                    "card": { "type": "mastercard", "last4": "8100", "expiry_month": 2, "expiry_year": 2033 } } }
            ] },
            { "id": "txn_1", "payments": [
                { "status": "captured", "method_details": { "type": "paypal", "card": null } }
            ] }
        ]);
        assert_eq!(
            parse_payment_method(&transactions),
            PaymentMethod {
                kind: Some("card".into()),
                brand: Some("mastercard".into()),
                last4: Some("8100".into()),
                expiry_month: Some(2),
                expiry_year: Some(2033),
                update_url: None,
            }
        );
        assert_eq!(parse_payment_method(&json!([])), PaymentMethod::default());
    }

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
