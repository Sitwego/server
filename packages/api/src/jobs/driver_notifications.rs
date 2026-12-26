//! Delivers the `driver_notifications` outbox: activation and document
//! rejection notices.
//!
//! The admin handlers start a delivery as soon as their decision is stored;
//! the sweep picks up whatever that missed or could not send. Push and email
//! are separate rows, so one failing never holds back or repeats the other,
//! and nothing here can touch the decision itself.
//!
//! An email repeat is dropped by the provider (idempotency key). A push whose
//! acknowledgement was lost can be sent twice; it carries a tag, so on Android
//! the second replaces the first.

use std::sync::Arc;
use std::time::Duration;

use db_store::Database;
use email_api::DocumentRejectedEmail;
use notif_api::{GorushClient, NotificationBuilder, Platform};
use sea_orm::EntityTrait;
use tracing::{error, info, warn};

use crate::APIContext;
use crate::email::{EmailSendError, EmailService};
use crate::notif::driver_account::{self, AccountPush};
use crate::queries::admin::drivers::AdminDrivers;
use crate::queries::driver_notifications::{
    self as outbox, CHANNEL_EMAIL, CHANNEL_PUSH, DRIVER_ACTIVATED,
    DRIVER_DOCUMENT_REJECTED, DueNotification, RejectedDocument,
};
use crate::schemas::{driver, profile};

const BATCH: i64 = 20;

/// The wait after the first failure; it doubles up to 64 times this.
const RETRY_BASE_SECS: i64 = 30;

/// About an hour of retries.
const MAX_ATTEMPTS: i32 = 8;

/// Shorter than `RETRY_BASE_SECS`, so a send is over before its row is due
/// again.
const SEND_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Sent,
    /// There is nobody to send to, or nothing worth sending any more.
    Skipped(&'static str),
    /// Trying again would fail the same way.
    Failed(&'static str),
    Retry(&'static str),
}

pub struct EmailRecipient {
    pub email: String,
    pub first_name: String,
}

/// Where a driver's email address comes from. Addresses are envelope-encrypted
/// with KMS, which tests have no access to.
pub trait DriverContacts: Sync {
    /// `Ok(None)` when the driver has no usable address.
    fn email_recipient(
        &self,
        driver_id: &str,
    ) -> impl Future<Output = anyhow::Result<Option<EmailRecipient>>> + Send;
}

impl DriverContacts for Database {
    async fn email_recipient(
        &self,
        driver_id: &str,
    ) -> anyhow::Result<Option<EmailRecipient>> {
        let Some(detail) = self
            .get_driver_detail(driver_id)
            .await
            .map_err(|e| anyhow::anyhow!("driver lookup: {e}"))?
        else {
            return Ok(None);
        };
        let email = detail
            .contact_email()
            .await
            .map_err(|e| anyhow::anyhow!("contact decryption: {e}"))?;
        Ok(email.map(|email| EmailRecipient {
            email,
            first_name: detail.first_name.unwrap_or_default(),
        }))
    }
}

pub struct Delivery<'a, C> {
    pub db: &'a Database,
    pub push: &'a GorushClient,
    pub email: &'a EmailService,
    pub contacts: &'a C,
}

impl<C: DriverContacts> Delivery<'_, C> {
    /// Attempts everything due, for one driver or for all. Returns how many
    /// notifications it attempted.
    pub async fn run(&self, driver_id: Option<&str>) -> usize {
        let mut attempted = 0;
        loop {
            let due = match outbox::claim_due(
                self.db,
                driver_id,
                RETRY_BASE_SECS,
                BATCH,
            )
            .await
            {
                Ok(due) => due,
                Err(err) => {
                    error!(
                        tag = "driver_notification",
                        error = %err,
                        "Cannot read due notifications"
                    );
                    return attempted;
                }
            };
            attempted += due.len();
            futures::future::join_all(due.iter().map(|n| self.attempt(n)))
                .await;
            if (due.len() as i64) < BATCH {
                return attempted;
            }
        }
    }

    async fn attempt(&self, n: &DueNotification) {
        info!(
            tag = "driver_notification",
            id = n.id,
            driver_id = %n.driver_id,
            kind = %n.kind,
            channel = %n.channel,
            attempt = n.attempts,
            "Dispatching"
        );
        let outcome = tokio::time::timeout(SEND_TIMEOUT, self.send(n))
            .await
            .unwrap_or(Outcome::Retry("timeout"));
        let outcome = match outcome {
            Outcome::Retry(reason) if n.attempts >= MAX_ATTEMPTS => {
                Outcome::Failed(reason)
            }
            other => other,
        };

        let stored = match outcome {
            Outcome::Sent => {
                info!(
                    tag = "driver_notification",
                    id = n.id,
                    driver_id = %n.driver_id,
                    kind = %n.kind,
                    channel = %n.channel,
                    "Sent"
                );
                outbox::complete(self.db, n.id, "sent", None).await
            }
            Outcome::Skipped(reason) => {
                info!(
                    tag = "driver_notification",
                    id = n.id,
                    driver_id = %n.driver_id,
                    kind = %n.kind,
                    channel = %n.channel,
                    reason,
                    "Skipped"
                );
                outbox::complete(self.db, n.id, "skipped", Some(reason)).await
            }
            Outcome::Failed(reason) => {
                error!(
                    tag = "driver_notification",
                    id = n.id,
                    driver_id = %n.driver_id,
                    kind = %n.kind,
                    channel = %n.channel,
                    attempt = n.attempts,
                    reason,
                    "Failed; giving up"
                );
                outbox::complete(self.db, n.id, "failed", Some(reason)).await
            }
            Outcome::Retry(reason) => {
                warn!(
                    tag = "driver_notification",
                    id = n.id,
                    driver_id = %n.driver_id,
                    kind = %n.kind,
                    channel = %n.channel,
                    attempt = n.attempts,
                    reason,
                    "Failed; will retry"
                );
                outbox::note_retry(self.db, n.id, reason).await
            }
        };
        if let Err(err) = stored {
            error!(
                tag = "driver_notification",
                id = n.id,
                error = %err,
                "Cannot record a delivery outcome"
            );
        }
    }

    async fn send(&self, n: &DueNotification) -> Outcome {
        match (n.kind.as_str(), n.channel.as_str()) {
            (DRIVER_ACTIVATED, CHANNEL_PUSH) => {
                match self.is_active(&n.driver_id).await {
                    Ok(true) => {}
                    Ok(false) => return Outcome::Skipped("no_longer_active"),
                    Err(_) => return Outcome::Retry("database"),
                }
                self.send_push(n, driver_account::activated(&n.driver_id)).await
            }
            (DRIVER_DOCUMENT_REJECTED, channel) => {
                let Ok(document) = serde_json::from_value::<RejectedDocument>(
                    n.payload.clone(),
                ) else {
                    return Outcome::Failed("bad_payload");
                };
                match channel {
                    CHANNEL_PUSH => {
                        let push = driver_account::document_rejected(
                            &n.driver_id,
                            &document,
                        );
                        self.send_push(n, push).await
                    }
                    CHANNEL_EMAIL => {
                        self.send_rejection_email(n, &document).await
                    }
                    _ => Outcome::Failed("unknown_channel"),
                }
            }
            _ => Outcome::Failed("unknown_notification"),
        }
    }

    /// A late retry must not congratulate a driver whose activation has been
    /// revoked in the meantime.
    async fn is_active(&self, driver_id: &str) -> Result<bool, sea_orm::DbErr> {
        let row =
            driver::Entity::find_by_id(driver_id).one(self.db.conn()).await?;
        Ok(row.is_some_and(|d| d.activated == Some(true)))
    }

    async fn send_push(
        &self,
        n: &DueNotification,
        push: AccountPush,
    ) -> Outcome {
        let profile = match profile::Entity::find_by_id(&n.driver_id)
            .one(self.db.conn())
            .await
        {
            Ok(Some(profile)) => profile,
            Ok(None) => return Outcome::Skipped("no_profile"),
            Err(_) => return Outcome::Retry("database"),
        };
        let Some(token) = profile.device_token.filter(|t| !t.trim().is_empty())
        else {
            return Outcome::Skipped("no_device_token");
        };
        let device = profile.client_device_type.unwrap_or_default();
        let platform = if device.to_lowercase().contains("ios") {
            Platform::Ios
        } else {
            Platform::Android
        };

        let builder =
            NotificationBuilder::new().token(token).platform(platform);
        let Ok(notification) = push.configure(builder).build() else {
            return Outcome::Failed("bad_push");
        };
        match self.push.send(notification).await {
            Ok(sent) if sent.token_is_gone() => {
                Outcome::Skipped("device_token_expired")
            }
            // An error status with a JSON body also decodes as a response, so
            // anything but an explicit "ok" is a push that was not taken.
            Ok(sent)
                if sent.success.as_deref() == Some("ok")
                    && !sent.has_failures() =>
            {
                Outcome::Sent
            }
            Ok(_) => Outcome::Retry("push_not_accepted"),
            Err(_) => Outcome::Retry("push_gateway"),
        }
    }

    async fn send_rejection_email(
        &self,
        n: &DueNotification,
        document: &RejectedDocument,
    ) -> Outcome {
        if !self.email.is_enabled() {
            return Outcome::Skipped("email_disabled");
        }
        let recipient = match self.contacts.email_recipient(&n.driver_id).await
        {
            Ok(Some(recipient)) => recipient,
            Ok(None) => return Outcome::Skipped("no_email_address"),
            Err(err) => {
                warn!(
                    tag = "driver_notification",
                    id = n.id,
                    error = %err,
                    "Cannot read the driver's email address"
                );
                return Outcome::Retry("contact_lookup");
            }
        };
        let rendered = DocumentRejectedEmail {
            first_name: recipient.first_name,
            document_name: driver_account::document_name(document),
            reason: driver_account::reason_text(document),
        }
        .render_email();
        let Ok(rendered) = rendered else {
            return Outcome::Failed("email_render");
        };
        let sent = self
            .email
            .send_rendered(
                rendered,
                vec![recipient.email],
                None,
                None,
                Some(format!("driver-notification/{}", n.id)),
            )
            .await;
        match sent {
            Ok(_) => Outcome::Sent,
            Err(EmailSendError::Send(err)) if !err.is_permanent() => {
                Outcome::Retry("email_provider")
            }
            Err(EmailSendError::Send(_)) => Outcome::Failed("email_refused"),
            Err(_) => Outcome::Failed("email_build"),
        }
    }
}

async fn deliver(ctx: &APIContext) {
    Delivery {
        db: &ctx.db,
        push: &ctx.notif,
        email: &ctx.email,
        contacts: &*ctx.db,
    }
    .run(None)
    .await;
}

/// Delivers what is due now, off the request path. Call after the decision is
/// committed.
pub fn spawn_delivery(ctx: &Arc<APIContext>) {
    let ctx = ctx.clone();
    tokio::spawn(async move { deliver(&ctx).await });
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("*/15 * * * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move { deliver(&ctx).await })
        }))
        .build()?;
    scheduler.add(job).await?;
    info!(
        tag = "driver_notification",
        "Driver notification delivery scheduled (every 15 seconds)"
    );
    Ok(())
}
