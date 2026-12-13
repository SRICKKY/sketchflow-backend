//! Billing emails to a workspace's owner and admins, sent at most once per
//! subscription, email type and billing period: the
//! `subscription_email_logs` row is inserted with `ON CONFLICT DO NOTHING`
//! first, and mail goes out only when that insert won.
//!
//! `run_billing_notifications` is the daily job: annual renewal reminders 7
//! days and 1 day ahead, and a reminder 1 day before a scheduled cancellation.

use std::{sync::Arc, time::Duration as StdDuration};

use chrono::{DateTime, Duration, Utc};
use sqlx::{FromRow, PgPool};

use super::{billing::QueuedEmail, new_id, BoxFuture, EmailType};
use crate::{
    config::AppConfig,
    email::{self, Email},
    error::AppResult,
};

pub trait Mailer: Send + Sync {
    fn send<'a>(&'a self, email: Email) -> BoxFuture<'a, AppResult<()>>;
}

/// Sends through the configured transport (`EMAIL_DELIVERY`).
pub struct ConfiguredMailer {
    pub config: Arc<AppConfig>,
}

impl Mailer for ConfiguredMailer {
    fn send<'a>(&'a self, email: Email) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move { email::send(&self.config, &email).await })
    }
}

#[derive(Debug, FromRow)]
struct Recipient {
    email: String,
    name: Option<String>,
}

#[derive(Debug, FromRow)]
struct NoticeWorkspace {
    name: String,
    slug: String,
    seat_limit: i32,
    paddle_update_payment_url: Option<String>,
    cancel_at_period_end: bool,
}

fn date(value: DateTime<Utc>) -> String {
    value.format("%-d %B %Y").to_string()
}

fn notice(
    kind: EmailType,
    workspace: &NoticeWorkspace,
    period_end: DateTime<Utc>,
    frontend: &str,
) -> (String, Vec<String>, &'static str, String) {
    let billing_url = format!("{frontend}/dashboard?view=billing");
    match kind {
        EmailType::AnnualRenewal7d => (
            format!("{} renews in 7 days", workspace.name),
            vec![
                format!(
                    "Your annual Pro plan for {} renews on {}.",
                    workspace.name,
                    date(period_end)
                ),
                format!(
                    "It will renew for {} active seat{}. Remove members or pending invitations before then if you need fewer.",
                    workspace.seat_limit,
                    if workspace.seat_limit == 1 { "" } else { "s" }
                ),
            ],
            "Review billing",
            billing_url,
        ),
        EmailType::AnnualRenewal1d => {
            let first = if workspace.cancel_at_period_end {
                format!(
                    "Your Pro plan for {} ends tomorrow, {}. The workspace then moves to the Free plan.",
                    workspace.name,
                    date(period_end)
                )
            } else {
                format!(
                    "Your annual Pro plan for {} renews tomorrow, {}, for {} seat{}.",
                    workspace.name,
                    date(period_end),
                    workspace.seat_limit,
                    if workspace.seat_limit == 1 { "" } else { "s" }
                )
            };
            (
                format!("{}: Pro plan changes tomorrow", workspace.name),
                vec![first],
                "Review billing",
                billing_url,
            )
        }
        EmailType::PaymentFailedPastDue => (
            format!("Payment failed for {}", workspace.name),
            vec![
                format!(
                    "We couldn't take the latest payment for {}. Pro stays on while we retry.",
                    workspace.name
                ),
                "Update the payment method to keep your team's seats and boards as they are.".into(),
            ],
            "Update payment method",
            workspace
                .paddle_update_payment_url
                .clone()
                .unwrap_or(billing_url),
        ),
        EmailType::SubscriptionExpiredDowngrade => (
            format!("{} is now on the Free plan", workspace.name),
            vec![
                format!(
                    "The Pro plan for {} has ended, so the workspace is on the Free plan.",
                    workspace.name
                ),
                "No boards were deleted. Three boards stay editable and the rest are read-only; members' seats are paused, not removed. Upgrading restores everything.".into(),
            ],
            "Choose your active boards",
            format!("{frontend}/w/{}/boards?select_active=true", workspace.slug),
        ),
    }
}

/// Records and sends one billing email to the workspace's owner and admins.
/// Returns whether it was sent now (false if it went out before).
pub async fn send_billing_email(
    db: &PgPool,
    mailer: &dyn Mailer,
    frontend_base_url: &str,
    queued: &QueuedEmail,
) -> AppResult<bool> {
    let inserted = sqlx::query(
        "INSERT INTO subscription_email_logs(id,workspace_id,paddle_subscription_id,email_type,billing_period_end)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(new_id())
    .bind(&queued.workspace_id)
    .bind(&queued.subscription_id)
    .bind(queued.email_type)
    .bind(queued.period_end)
    .execute(db)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(false);
    }
    let workspace = sqlx::query_as::<_, NoticeWorkspace>(
        "SELECT name,slug,seat_limit,paddle_update_payment_url,cancel_at_period_end FROM workspaces WHERE id=$1",
    )
    .bind(&queued.workspace_id)
    .fetch_one(db)
    .await?;
    let recipients = sqlx::query_as::<_, Recipient>(
        "SELECT u.email,u.name FROM workspace_members m JOIN users u ON u.id=m.user_id
         WHERE m.workspace_id=$1 AND m.role::text IN ('OWNER','ADMIN') AND m.seat_status='ACTIVE'
         ORDER BY m.created_at",
    )
    .bind(&queued.workspace_id)
    .fetch_all(db)
    .await?;
    let frontend = frontend_base_url.trim_end_matches('/');
    let (subject, lines, label, url) =
        notice(queued.email_type, &workspace, queued.period_end, frontend);
    for recipient in recipients {
        let message = email::billing_notice(
            &recipient.email,
            recipient.name.as_deref(),
            &subject,
            &lines,
            label,
            &url,
        );
        if let Err(error) = mailer.send(message).await {
            tracing::error!(
                subsystem = "billing",
                event = "billing_email_failed",
                error = ?error,
                "Billing email could not be sent"
            );
        }
    }
    Ok(true)
}

/// Sends the webhook's emails without holding up Paddle's request.
pub fn send_in_background(
    db: PgPool,
    mailer: Arc<dyn Mailer>,
    frontend_base_url: String,
    emails: Vec<QueuedEmail>,
) {
    if emails.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for queued in emails {
            if let Err(error) =
                send_billing_email(&db, mailer.as_ref(), &frontend_base_url, &queued).await
            {
                tracing::error!(
                    subsystem = "billing",
                    event = "billing_email_failed",
                    error = ?error,
                    "Billing email could not be queued"
                );
            }
        }
    });
}

#[derive(Debug, FromRow)]
struct Renewal {
    id: String,
    paddle_subscription_id: String,
    current_period_end: DateTime<Utc>,
    is_annual: bool,
    cancel_at_period_end: bool,
}

/// One pass of the daily job. Returns how many emails were sent; running it
/// twice in the same period sends nothing the second time.
pub async fn run_billing_notifications(
    db: &PgPool,
    mailer: &dyn Mailer,
    frontend_base_url: &str,
    now: DateTime<Utc>,
) -> AppResult<usize> {
    let due = sqlx::query_as::<_, Renewal>(
        "SELECT id,paddle_subscription_id,current_period_end,
                (billing_interval='YEAR') AS is_annual, cancel_at_period_end
         FROM workspaces
         WHERE plan_tier='PRO' AND billing_status<>'CANCELED'
           AND paddle_subscription_id IS NOT NULL
           AND current_period_end > $1 AND current_period_end <= $2",
    )
    .bind(now)
    .bind(now + Duration::days(7))
    .fetch_all(db)
    .await?;
    let mut sent = 0;
    for workspace in due {
        let within_a_day = workspace.current_period_end <= now + Duration::days(1);
        let kind = if within_a_day && (workspace.is_annual || workspace.cancel_at_period_end) {
            EmailType::AnnualRenewal1d
        } else if workspace.is_annual && !within_a_day {
            EmailType::AnnualRenewal7d
        } else {
            continue;
        };
        let queued = QueuedEmail {
            workspace_id: workspace.id,
            subscription_id: workspace.paddle_subscription_id,
            email_type: kind,
            period_end: workspace.current_period_end,
        };
        if send_billing_email(db, mailer, frontend_base_url, &queued).await? {
            sent += 1;
        }
    }
    Ok(sent)
}

/// Runs the daily job in the background for the life of the server.
pub fn spawn_daily_worker(db: PgPool, mailer: Arc<dyn Mailer>, frontend_base_url: String) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(StdDuration::from_secs(60 * 60 * 24));
        loop {
            ticker.tick().await;
            match run_billing_notifications(&db, mailer.as_ref(), &frontend_base_url, Utc::now())
                .await
            {
                Ok(sent) => tracing::info!(
                    subsystem = "billing",
                    event = "billing_notifications_run",
                    sent,
                    "Billing notification pass finished"
                ),
                Err(error) => tracing::error!(
                    subsystem = "billing",
                    event = "billing_notifications_failed",
                    error = ?error,
                    "Billing notification pass failed"
                ),
            }
        }
    });
}
