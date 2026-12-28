//! Test doubles: a Paddle that records seat changes and a mailbox.

use std::sync::{Arc, Mutex};

use super::{
    billing::{CheckoutSubscription, PaddleCheckout, PaymentMethod, SeatBilling, SeatCosts},
    notifier::Mailer,
    BillingInterval, BoxFuture,
};
use crate::{email::Email, error::AppResult};

/// Records every seat quantity sent to "Paddle", in order.
#[derive(Default, Clone)]
pub struct RecordingSeatBilling {
    pub quantities: Arc<Mutex<Vec<(String, i64)>>>,
    pub canceled: Arc<Mutex<Vec<String>>>,
    /// What `transactions` reports, and which were refunded.
    pub transactions: Arc<Mutex<Vec<serde_json::Value>>>,
    pub refunded: Arc<Mutex<Vec<String>>>,
    /// What `checkout_subscription` reports: `None` until a test "pays".
    pub paid_checkout: Arc<Mutex<Option<CheckoutSubscription>>>,
}

impl SeatBilling for RecordingSeatBilling {
    fn create_checkout<'a>(
        &'a self,
        _workspace_id: &'a str,
        _interval: BillingInterval,
        _seats: i64,
        _customer_email: &'a str,
        _country: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<PaddleCheckout>> {
        Box::pin(async move {
            Ok(PaddleCheckout {
                transaction_id: "txn_test".into(),
                client_token: "test_token".into(),
                environment: "sandbox".into(),
            })
        })
    }

    fn set_seat_quantity<'a>(
        &'a self,
        subscription_id: &'a str,
        _interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            // A short pause widens the window two racing invites would need.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.quantities
                .lock()
                .unwrap()
                .push((subscription_id.to_string(), seats));
            Ok(())
        })
    }

    fn change_interval<'a>(
        &'a self,
        subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<serde_json::Value>> {
        Box::pin(async move {
            self.set_seat_quantity(subscription_id, interval, seats)
                .await?;
            let (name, ends_at) = match interval {
                BillingInterval::Month => ("month", "2027-01-14T00:00:00Z"),
                BillingInterval::Year => ("year", "2027-12-14T00:00:00Z"),
            };
            Ok(serde_json::json!({
                "id": subscription_id,
                "status": "active",
                "updated_at": "2026-12-14T00:00:00Z",
                "billing_cycle": { "interval": name },
                "items": [{ "quantity": seats }],
                "current_billing_period": { "ends_at": ends_at },
            }))
        })
    }

    fn cancel_at_period_end<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.canceled
                .lock()
                .unwrap()
                .push(subscription_id.to_string());
            Ok(())
        })
    }

    fn cancel_now<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<serde_json::Value>> {
        Box::pin(async move {
            self.cancel_at_period_end(subscription_id).await?;
            Ok(serde_json::json!({
                "id": subscription_id,
                "status": "canceled",
                "updated_at": chrono::Utc::now().to_rfc3339(),
            }))
        })
    }

    fn transactions<'a>(
        &'a self,
        _subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<Vec<serde_json::Value>>> {
        Box::pin(async move { Ok(self.transactions.lock().unwrap().clone()) })
    }

    fn refund_transaction<'a>(
        &'a self,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, AppResult<serde_json::Value>> {
        Box::pin(async move {
            self.refunded
                .lock()
                .unwrap()
                .push(transaction_id.to_string());
            Ok(serde_json::json!({ "status": "pending_approval" }))
        })
    }

    fn resume<'a>(&'a self, _subscription_id: &'a str) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn preview_seats<'a>(
        &'a self,
        _subscription_id: &'a str,
        interval: BillingInterval,
        seats: i64,
    ) -> BoxFuture<'a, AppResult<SeatCosts>> {
        Box::pin(async move {
            Ok(SeatCosts {
                currency: "USD".into(),
                interval: Some(interval),
                price_per_seat_minor: 500,
                seats,
                charge_now_minor: 500,
                credit_minor: 0,
                period_total_minor: 500 * seats,
                next_charge_minor: 500 * seats,
                next_billed_at: None,
            })
        })
    }

    fn billing_summary<'a>(
        &'a self,
        _subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<SeatCosts>> {
        Box::pin(async move { Ok(SeatCosts::default()) })
    }

    fn payment_method<'a>(
        &'a self,
        _subscription_id: &'a str,
    ) -> BoxFuture<'a, AppResult<PaymentMethod>> {
        Box::pin(async move {
            Ok(PaymentMethod {
                kind: Some("card".into()),
                last4: Some("4242".into()),
                update_url: Some("https://pay.example/update".into()),
                ..PaymentMethod::default()
            })
        })
    }

    fn checkout_subscription<'a>(
        &'a self,
        _transaction_id: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<CheckoutSubscription>>> {
        Box::pin(async move { Ok(self.paid_checkout.lock().unwrap().clone()) })
    }
}

/// Keeps every email instead of sending it.
#[derive(Default, Clone)]
pub struct RecordingMailer {
    pub sent: Arc<Mutex<Vec<Email>>>,
}

impl Mailer for RecordingMailer {
    fn send<'a>(&'a self, email: Email) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(email);
            Ok(())
        })
    }
}

/// Gives a test user the personal workspace a real sign-up creates
/// (`pw<user id>`), on Pro when `pro` is true.
pub async fn personal_workspace(db: &sqlx::PgPool, user_id: &str, pro: bool) {
    sqlx::query(
        "INSERT INTO workspaces(id,name,slug,created_by_id,owner_id,is_personal,plan_tier,
                                billing_status,seat_limit,billing_interval,current_period_end)
         VALUES('pw'||$1,'Personal','personal-'||lower($1),$1,$1,true,
                CASE WHEN $2 THEN 'PRO' ELSE 'FREE' END::plan_tier,'ACTIVE',
                CASE WHEN $2 THEN 5 ELSE 1 END,
                CASE WHEN $2 THEN 'MONTH'::workspace_billing_interval END,
                CASE WHEN $2 THEN now()+interval '30 days' END)",
    )
    .bind(user_id)
    .bind(pro)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(id,workspace_id,user_id,role,is_billable,seat_status)
         VALUES('pm'||$1,'pw'||$1,$1,'OWNER',true,'ACTIVE')",
    )
    .bind(user_id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("UPDATE users SET last_active_workspace_id='pw'||id WHERE id=$1")
        .bind(user_id)
        .execute(db)
        .await
        .unwrap();
}

/// Test schemas only: a board inserted without a workspace goes into its
/// owner's personal workspace, so fixtures can keep their short inserts.
pub async fn default_boards_to_personal_workspace(db: &sqlx::PgPool) {
    sqlx::query(
        "CREATE FUNCTION test_board_workspace() RETURNS trigger AS $$
         BEGIN
           IF NEW.workspace_id IS NULL THEN NEW.workspace_id := 'pw' || NEW.owner_id; END IF;
           RETURN NEW;
         END $$ LANGUAGE plpgsql",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER test_board_workspace BEFORE INSERT ON boards
         FOR EACH ROW EXECUTE FUNCTION test_board_workspace()",
    )
    .execute(db)
    .await
    .unwrap();
}
