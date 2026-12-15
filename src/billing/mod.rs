use chrono::{DateTime, Datelike, Utc};
use sqlx::PgPool;

use crate::{config::AppConfig, error::AppError};

pub mod invoice_pdf;
pub mod limits;
pub mod paddle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BillingInterval {
    Month,
    Year,
}

impl BillingInterval {
    pub fn as_str(self) -> &'static str {
        match self {
            BillingInterval::Month => "month",
            BillingInterval::Year => "year",
        }
    }

    pub fn parse(value: &str) -> Self {
        if value == "year" {
            BillingInterval::Year
        } else {
            BillingInterval::Month
        }
    }
}

/// Test-mode INR paise amounts, mirroring the hardcoded values in the
/// Next.js `checkoutAmountMinor` helper.
pub fn checkout_amount_minor(config: &AppConfig, interval: BillingInterval) -> i64 {
    match interval {
        BillingInterval::Month => config.plan_price_month_minor,
        BillingInterval::Year => config.plan_price_year_minor,
    }
}

pub fn add_billing_period(from: DateTime<Utc>, interval: BillingInterval) -> DateTime<Utc> {
    match interval {
        BillingInterval::Year => shift_years(from, 1),
        BillingInterval::Month => shift_months(from, 1),
    }
}

fn shift_years(from: DateTime<Utc>, delta: i32) -> DateTime<Utc> {
    from.with_year(from.year() + delta).unwrap_or(from)
}

fn shift_months(from: DateTime<Utc>, delta: i32) -> DateTime<Utc> {
    let total = from.month() as i32 - 1 + delta;
    let year = from.year() + total.div_euclid(12);
    let month = total.rem_euclid(12) + 1;
    from.with_year(year)
        .and_then(|d| d.with_month(month as u32))
        .unwrap_or(from)
}

pub(crate) fn invoice_number(paid_at: DateTime<Utc>, unique: &str) -> String {
    let suffix: String = unique
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .chars()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>()
        .to_uppercase();
    format!(
        "INV-{:04}{:02}{:02}-{}",
        paid_at.year(),
        paid_at.month(),
        paid_at.day(),
        if suffix.is_empty() { "PAID" } else { &suffix }
    )
}

pub struct ActivatedSubscription {
    pub interval: BillingInterval,
    pub expires_at: DateTime<Utc>,
}

/// Idempotently activates (or re-confirms) a Pro subscription for a
/// successful Razorpay payment, mirroring `activateProSubscription`.
pub async fn activate_pro_subscription(
    db: &PgPool,
    user_id: &str,
    interval: BillingInterval,
    payment_id: &str,
    gateway_order_id: &str,
    gateway_payment_id: &str,
    amount_minor: i64,
    currency: &str,
) -> Result<ActivatedSubscription, AppError> {
    #[derive(sqlx::FromRow)]
    struct ExistingRow {
        interval: String,
        expires_at: DateTime<Utc>,
    }
    let existing = sqlx::query_as::<_, ExistingRow>(
        r#"SELECT interval, expires_at FROM subscriptions WHERE payment_id = $1"#,
    )
    .bind(payment_id)
    .fetch_optional(db)
    .await?;

    if let Some(existing) = existing {
        return Ok(ActivatedSubscription {
            interval: BillingInterval::parse(&existing.interval),
            expires_at: existing.expires_at,
        });
    }

    let starts_at = Utc::now();
    let expires_at = add_billing_period(starts_at, interval);
    let currency = {
        let trimmed = currency.trim().to_uppercase();
        if trimmed.is_empty() {
            "INR".to_string()
        } else {
            trimmed
        }
    };
    let amount_minor = if amount_minor > 0 {
        amount_minor
    } else {
        50_000
    };

    let mut tx = db.begin().await?;

    sqlx::query(
        r#"UPDATE subscriptions SET status = 'superseded', updated_at = now()
           WHERE user_id = $1 AND status = 'active'"#,
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    let subscription_id = cuid2::create_id();
    sqlx::query(
        r#"INSERT INTO subscriptions
           (id, user_id, interval, status, starts_at, expires_at, payment_id, gateway_order_id, gateway_payment_id)
           VALUES ($1, $2, $3, 'active', $4, $5, $6, $7, $8)"#,
    )
    .bind(&subscription_id)
    .bind(user_id)
    .bind(interval.as_str())
    .bind(starts_at)
    .bind(expires_at)
    .bind(payment_id)
    .bind(gateway_order_id)
    .bind(gateway_payment_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"UPDATE users SET plan = 'pro', plan_expires_at = $2, updated_at = now() WHERE id = $1"#,
    )
    .bind(user_id)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;

    let invoice_id = cuid2::create_id();
    sqlx::query(
        r#"INSERT INTO invoices
           (id, user_id, subscription_id, number, interval, amount_minor, currency, status, paid_at, period_start, period_end, gateway_order_id, gateway_payment_id)
           VALUES ($1, $2, $3, $4, $5, $6, $7, 'paid', $8, $9, $10, $11, $12)"#,
    )
    .bind(&invoice_id)
    .bind(user_id)
    .bind(&subscription_id)
    .bind(invoice_number(starts_at, &subscription_id))
    .bind(interval.as_str())
    .bind(amount_minor)
    .bind(&currency)
    .bind(starts_at)
    .bind(starts_at)
    .bind(expires_at)
    .bind(gateway_order_id)
    .bind(gateway_payment_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ActivatedSubscription {
        interval,
        expires_at,
    })
}

/// A single invoice row, scoped to the user that owns it. Mirrors `InvoiceRecord`
/// from `server/billing.ts`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InvoiceRecord {
    pub id: String,
    pub number: String,
    pub interval: String,
    pub amount_minor: i32,
    pub currency: String,
    pub status: String,
    pub paid_at: Option<DateTime<Utc>>,
    pub period_start: Option<DateTime<Utc>>,
    pub period_end: Option<DateTime<Utc>>,
    pub gateway_order_id: Option<String>,
    pub gateway_payment_id: Option<String>,
    /// The workspace it paid for; `None` once that workspace is deleted, and
    /// for payments made before plans belonged to workspaces.
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    /// Who paid, which is not always who is reading it.
    pub billed_to_name: Option<String>,
    pub billed_to_email: String,
}

const SELECT_INVOICES: &str =
    "SELECT i.id, i.number, i.interval, i.amount_minor, i.currency, i.status, i.paid_at,
            i.period_start, i.period_end, i.gateway_order_id, i.gateway_payment_id,
            i.workspace_id, COALESCE(w.name, i.workspace_name) AS workspace_name,
            u.name AS billed_to_name, u.email AS billed_to_email
     FROM invoices i
     JOIN users u ON u.id = i.user_id
     LEFT JOIN workspaces w ON w.id = i.workspace_id";

#[derive(sqlx::FromRow)]
struct SubscriptionInvoiceSource {
    id: String,
    interval: String,
    starts_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    payment_id: String,
    gateway_order_id: Option<String>,
    gateway_payment_id: Option<String>,
}

async fn backfill_invoices_for_user(
    db: &PgPool,
    config: &AppConfig,
    user_id: &str,
) -> Result<(), AppError> {
    let subscriptions = sqlx::query_as::<_, SubscriptionInvoiceSource>(
        r#"SELECT id, interval, starts_at, expires_at, payment_id,
                  gateway_order_id, gateway_payment_id
           FROM subscriptions
           WHERE user_id = $1
           ORDER BY starts_at ASC"#,
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;

    for subscription in subscriptions {
        let interval = BillingInterval::parse(&subscription.interval);
        let payment_id = subscription
            .gateway_payment_id
            .as_deref()
            .unwrap_or(&subscription.payment_id);
        let invoice_id = cuid2::create_id();
        let number = invoice_number(subscription.starts_at, &subscription.id);
        sqlx::query(
            r#"INSERT INTO invoices
               (id, user_id, subscription_id, number, interval, amount_minor, currency,
                status, paid_at, period_start, period_end, gateway_order_id, gateway_payment_id)
               SELECT $1, $2, $3, $4, $5, $6, 'INR', 'paid', $7, $7, $8, $9, $10
               WHERE NOT EXISTS (
                   SELECT 1 FROM invoices
                   WHERE subscription_id = $3 OR gateway_payment_id = $10
               )
               ON CONFLICT DO NOTHING"#,
        )
        .bind(invoice_id)
        .bind(user_id)
        .bind(&subscription.id)
        .bind(number)
        .bind(interval.as_str())
        .bind(checkout_amount_minor(config, interval))
        .bind(subscription.starts_at)
        .bind(subscription.expires_at)
        .bind(subscription.gateway_order_id.as_deref())
        .bind(payment_id)
        .execute(db)
        .await?;
    }

    Ok(())
}

/// Return a user's invoices, creating missing records for prior subscriptions
/// so historical payments remain downloadable.
pub async fn list_invoices_for_user(
    db: &PgPool,
    config: &AppConfig,
    user_id: &str,
) -> Result<Vec<InvoiceRecord>, AppError> {
    backfill_invoices_for_user(db, config, user_id).await?;
    let invoices = sqlx::query_as::<_, InvoiceRecord>(&format!(
        "{SELECT_INVOICES} WHERE i.user_id = $1 ORDER BY i.paid_at DESC, i.id DESC"
    ))
    .bind(user_id)
    .fetch_all(db)
    .await?;

    Ok(invoices)
}

/// Every invoice paid for a workspace, newest first, whoever paid it. The
/// caller checks that the reader is an admin there.
pub async fn list_invoices_for_workspace(
    db: &PgPool,
    workspace_id: &str,
) -> Result<Vec<InvoiceRecord>, AppError> {
    Ok(sqlx::query_as::<_, InvoiceRecord>(&format!(
        "{SELECT_INVOICES} WHERE i.workspace_id = $1 ORDER BY i.paid_at DESC, i.id DESC"
    ))
    .bind(workspace_id)
    .fetch_all(db)
    .await?)
}

pub async fn user_id_for_gateway_payment(
    db: &PgPool,
    gateway_payment_id: &str,
) -> Result<Option<String>, AppError> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT user_id FROM invoices WHERE gateway_payment_id = $1 LIMIT 1",
    )
    .bind(gateway_payment_id)
    .fetch_optional(db)
    .await?)
}

/// Fetch an invoice by id, for the person who paid it or an admin of the
/// workspace it paid for.
pub async fn get_invoice_for_user(
    db: &PgPool,
    config: &AppConfig,
    user_id: &str,
    invoice_id: &str,
) -> Result<Option<InvoiceRecord>, AppError> {
    backfill_invoices_for_user(db, config, user_id).await?;
    let invoice = sqlx::query_as::<_, InvoiceRecord>(&format!(
        "{SELECT_INVOICES}
         WHERE i.id = $1 AND (i.user_id = $2 OR EXISTS (
             SELECT 1 FROM workspace_members m
             WHERE m.workspace_id = i.workspace_id AND m.user_id = $2
               AND m.role::text IN ('OWNER', 'ADMIN') AND m.seat_status = 'ACTIVE'))"
    ))
    .bind(invoice_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;

    Ok(invoice)
}
