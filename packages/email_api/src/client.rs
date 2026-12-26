use std::future::Future;

use resend_rs::{Resend as ResendSdk, types::CreateEmailBaseOptions};
use thiserror::Error;

use crate::types::EmailMessage;

// ── error ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
pub enum EmailError {
    #[error("Resend API error: {0}")]
    Resend(#[from] resend_rs::Error),
    #[error("email send failed: {0}")]
    Send(String),
}

impl EmailError {
    /// The provider refused this message itself, so sending it again cannot
    /// help. A bad key, a quota or an outage is not that.
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            Self::Resend(resend_rs::Error::Resend(e))
                if matches!(e.status_code, 400 | 413 | 422 | 451)
        )
    }
}

// ── trait ─────────────────────────────────────────────────────────────────────

pub trait EmailSender {
    fn send(
        &self,
        msg: EmailMessage,
    ) -> impl Future<Output = Result<EmailReceipt, EmailError>> + Send;
}

/// Normalised delivery receipt returned after a successful send.
#[derive(Debug, Clone)]
pub struct EmailReceipt {
    /// The Resend message ID (or provider equivalent).
    pub id: String,
}

// ── Resend client ─────────────────────────────────────────────────────────────

/// Client for the [Resend email API](https://resend.com/docs/send-with-rust).
#[derive(Debug, Clone)]
pub struct ResendClient {
    inner: ResendSdk,
}

impl ResendClient {
    /// `api_key` — your Resend API key (starts with `re_`).
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            inner: ResendSdk::new(api_key.into().as_str()),
        }
    }
}

impl EmailSender for ResendClient {
    async fn send(
        &self,
        msg: EmailMessage,
    ) -> Result<EmailReceipt, EmailError> {
        let mut req = CreateEmailBaseOptions::new(
            msg.from.as_str(),
            msg.to.as_slice(),
            msg.subject.as_str(),
        );

        if let Some(html) = &msg.html {
            req = req.with_html(html.as_str());
        }
        if let Some(text) = &msg.text {
            req = req.with_text(text.as_str());
        }
        if let Some(reply_to) = &msg.reply_to {
            req = req.with_reply(reply_to.as_str());
        }

        tracing::debug!(
            to = ?msg.to,
            subject = %msg.subject,
            "sending email via Resend"
        );

        let response = match &msg.idempotency_key {
            Some(key) => {
                self.inner.emails.send(req.with_idempotency_key(key)).await?
            }
            None => self.inner.emails.send(req).await?,
        };

        Ok(EmailReceipt {
            id: response.id.to_string(),
        })
    }
}
