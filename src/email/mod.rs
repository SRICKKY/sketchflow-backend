//! Transactional email (welcome and password reset) through Amazon SES.
//!
//! `EMAIL_DELIVERY` picks the transport: `ses` (default) sends through the
//! SES v2 API, `log` writes the message to the log for local development,
//! and `off` drops it. Messages come from `EMAIL_FROM`, by default
//! `SketchFlow <help@sketchflow.online>`; that address (or its domain) must
//! be a verified SES identity.

mod templates;

use std::sync::Arc;

use aws_credential_types::Credentials;
use aws_sdk_sesv2::{
    types::{Body, Content, Destination, EmailContent, Message},
    Client,
};
use tokio::sync::OnceCell;

use crate::{
    config::AppConfig,
    error::{AppError, AppResult},
};

pub use templates::{
    billing_notice, comment_mention, password_reset, welcome, workspace_invitation,
};

static SES_CLIENT: OnceCell<Client> = OnceCell::const_new();

/// A rendered message, ready to send.
#[derive(Debug, Clone)]
pub struct Email {
    pub to: String,
    pub subject: String,
    pub html: String,
    pub text: String,
}

/// Sends `email` now and reports failure to the caller.
pub async fn send(config: &AppConfig, email: &Email) -> AppResult<()> {
    match config.email_delivery.as_str() {
        "off" => Ok(()),
        "log" => {
            tracing::info!(
                subsystem = "email",
                event = "email_logged",
                to = %email.to,
                subject = %email.subject,
                body = %email.text,
                "Email not sent (EMAIL_DELIVERY=log)"
            );
            Ok(())
        }
        _ => send_with_ses(config, email).await,
    }
}

/// Sends `email` without making the caller wait, logging any failure.
/// Used where the response must not depend on (or reveal) whether mail was
/// sent, and where a slow mail service must not slow the request down.
pub fn send_in_background(config: Arc<AppConfig>, email: Email, kind: &'static str) {
    tokio::spawn(async move {
        match send(&config, &email).await {
            Ok(()) if config.email_delivery != "ses" => {}
            Ok(()) => tracing::info!(
                subsystem = "email",
                event = "email_sent",
                kind,
                "Email sent"
            ),
            Err(error) => tracing::error!(
                subsystem = "email",
                event = "email_failed",
                kind,
                error = ?error,
                "Email could not be sent"
            ),
        }
    });
}

async fn send_with_ses(config: &AppConfig, email: &Email) -> AppResult<()> {
    let client = ses_client(config).await?;
    let text = |data: &str| {
        Content::builder()
            .data(data)
            .charset("UTF-8")
            .build()
            .map_err(|error| AppError::Internal(anyhow::anyhow!("invalid email content: {error}")))
    };
    let message = Message::builder()
        .subject(text(&email.subject)?)
        .body(
            Body::builder()
                .html(text(&email.html)?)
                .text(text(&email.text)?)
                .build(),
        )
        .build();
    client
        .send_email()
        .from_email_address(&config.email_from)
        .destination(Destination::builder().to_addresses(&email.to).build())
        .set_reply_to_addresses(config.email_reply_to.clone().map(|address| vec![address]))
        .set_configuration_set_name(config.ses_configuration_set.clone())
        .content(EmailContent::builder().simple(message).build())
        .send()
        .await
        .map_err(|error| {
            AppError::Internal(anyhow::anyhow!(
                "SES send failed: {}",
                aws_sdk_sesv2::error::DisplayErrorContext(&error)
            ))
        })?;
    Ok(())
}

async fn ses_client(config: &AppConfig) -> AppResult<&'static Client> {
    SES_CLIENT
        .get_or_try_init(|| async {
            let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
            if let Some(region) = config.ses_region.as_deref() {
                loader = loader.region(aws_config::Region::new(region.to_string()));
            }
            if let (Some(access_key), Some(secret_key)) = (
                config.ses_access_key_id.as_deref(),
                config.ses_secret_access_key.as_deref(),
            ) {
                loader = loader.credentials_provider(Credentials::new(
                    access_key,
                    secret_key,
                    config.ses_session_token.clone(),
                    None,
                    "SES environment variables",
                ));
            }
            Ok::<_, AppError>(Client::new(&loader.load().await))
        })
        .await
}
