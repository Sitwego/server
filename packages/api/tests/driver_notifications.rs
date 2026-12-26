//! Activation and document rejection notices, from the admin's decision to
//! the push gateway and the email provider.
//!
//! Needs a REAL PostgreSQL (`TEST_DATABASE_URL`): that a notice is stored with
//! the decision, once, is guaranteed by the transaction and a unique
//! constraint. Gorush and Resend are fakes. Every assertion is scoped to a
//! driver the test created.

mod common;

use std::sync::Arc;

use api::email::EmailService;
use api::jobs::driver_notifications::{
    Delivery, DriverContacts, EmailRecipient,
};
use api::queries::admin::docs::{AdminDocuments, DocKind};
use api::queries::driver_notifications::{
    RejectedDocument, enqueue_activation, enqueue_rejection,
};
use api::queries::profile::{PersonalDetailsUpdate, ProfileQueries};
use api::schemas::docs::{DocumentRejectReason, DocumentReviewStatus};
use db_store::Database;
use notif_api::GorushClient;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{
    connect, seed_driver, seed_driver_document, seed_identity_document,
    set_driver_photo,
};

const LICENSE: &str = "DRIVING_LICENSE";

/// Addresses with these prefixes are refused by the fake email provider.
const OUTAGE: &str = "outage-";
const REFUSED: &str = "refused-";

fn stmt(sql: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

#[derive(Debug, FromQueryResult)]
struct Row {
    kind: String,
    channel: String,
    status: String,
    attempts: i32,
    last_error: Option<String>,
}

async fn rows(db: &Database, driver: &str) -> Vec<Row> {
    db.conn()
        .query_all(stmt(
            "SELECT kind, channel, status, attempts, last_error \
             FROM driver_notifications WHERE driver_id = $1 ORDER BY id",
            vec![driver.into()],
        ))
        .await
        .expect("read notifications")
        .iter()
        .map(|r| Row::from_query_result(r, "").unwrap())
        .collect()
}

async fn row(db: &Database, driver: &str, channel: &str) -> Row {
    let mut found: Vec<Row> = rows(db, driver)
        .await
        .into_iter()
        .filter(|r| r.channel == channel)
        .collect();
    assert_eq!(found.len(), 1, "expected one {channel} row: {found:?}");
    found.remove(0)
}

async fn make_due(db: &Database, driver: &str) {
    db.conn()
        .execute(stmt(
            "UPDATE driver_notifications SET next_attempt_at = NOW() \
             WHERE driver_id = $1",
            vec![driver.into()],
        ))
        .await
        .expect("make due");
}

fn token_of(driver: &str) -> String {
    format!("token-{driver}")
}

async fn seed_driver_with_token(db: &Database) -> String {
    let driver = seed_driver(db).await;
    db.conn()
        .execute(stmt(
            "UPDATE profile SET device_token = $2, \
                    client_device_type = 'android' WHERE id = $1",
            vec![driver.clone().into(), token_of(&driver).into()],
        ))
        .await
        .expect("set device token");
    driver
}

async fn reject(
    db: &Database,
    kind: DocKind,
    doc_id: i64,
    code: DocumentRejectReason,
    note: Option<&str>,
) -> Result<(), AppError> {
    db.review_document(
        kind,
        doc_id,
        DocumentReviewStatus::Rejected,
        "admin",
        Some(code),
        note,
    )
    .await
}

struct Contacts {
    prefix: &'static str,
}

impl DriverContacts for Contacts {
    async fn email_recipient(
        &self,
        driver_id: &str,
    ) -> anyhow::Result<Option<EmailRecipient>> {
        Ok(Some(EmailRecipient {
            email: address(self.prefix, driver_id),
            first_name: "Asha".into(),
        }))
    }
}

fn address(prefix: &str, driver_id: &str) -> String {
    format!("{prefix}{driver_id}@example.com")
}

/// One fake Resend for the whole binary: the SDK reads its base URL from the
/// environment, which tests running side by side share.
async fn resend() -> &'static MockServer {
    static SERVER: OnceCell<MockServer> = OnceCell::const_new();
    SERVER
        .get_or_init(|| async {
            let server = MockServer::start().await;
            for (prefix, status, name) in [
                (OUTAGE, 500, "internal_server_error"),
                (REFUSED, 422, "invalid_parameter"),
            ] {
                Mock::given(method("POST"))
                    .and(path("/emails"))
                    .and(body_string_contains(prefix))
                    .respond_with(ResponseTemplate::new(status).set_body_json(
                        json!({
                            "statusCode": status, "name": name, "message": "no"
                        }),
                    ))
                    .mount(&server)
                    .await;
            }
            Mock::given(method("POST"))
                .and(path("/emails"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "id": "email-1" })),
                )
                .mount(&server)
                .await;
            // SAFETY: set once, before this binary builds any Resend client,
            // and nothing else here reads the environment concurrently.
            unsafe { std::env::set_var("RESEND_BASE_URL", server.uri()) };
            server
        })
        .await
}

struct World {
    db: Arc<Database>,
    gorush: MockServer,
    push: GorushClient,
    email: EmailService,
    contacts: Contacts,
}

impl World {
    async fn new() -> Self {
        Self::with(
            ResponseTemplate::new(200).set_body_json(
                json!({ "counts": 1, "success": "ok", "logs": [] }),
            ),
            "",
        )
        .await
    }

    async fn with(
        gorush: ResponseTemplate,
        email_prefix: &'static str,
    ) -> Self {
        let db = connect().await;
        resend().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/push"))
            .respond_with(gorush)
            .mount(&server)
            .await;
        Self {
            db,
            push: GorushClient::new(server.uri()),
            gorush: server,
            email: EmailService::new("re_test", "Sit We Go <a@b.com>", true),
            contacts: Contacts {
                prefix: email_prefix,
            },
        }
    }

    async fn deliver(&self, driver: &str) -> usize {
        Delivery {
            db: &self.db,
            push: &self.push,
            email: &self.email,
            contacts: &self.contacts,
        }
        .run(Some(driver))
        .await
    }

    async fn pushes(&self) -> Vec<Value> {
        self.gorush
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                r.body_json::<Value>().unwrap()["notifications"][0].clone()
            })
            .collect()
    }

    /// Emails sent to this driver: the body and the idempotency key.
    async fn emails(&self, driver: &str) -> Vec<(Value, String)> {
        let to = address(self.contacts.prefix, driver);
        resend()
            .await
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let key = r.headers.get("idempotency-key");
                (
                    r.body_json::<Value>().unwrap(),
                    key.map(|k| k.to_str().unwrap().to_string())
                        .unwrap_or_default(),
                )
            })
            .filter(|(body, _)| body["to"] == json!([to]))
            .collect()
    }
}

// -------------------------------------------------------------- activation --

#[tokio::test]
async fn activating_a_driver_sends_one_push_and_no_second_email() {
    let w = World::new().await;
    let driver = seed_driver_with_token(&w.db).await;
    w.db.activate_driver(&driver, true).await.unwrap();

    assert_eq!(w.deliver(&driver).await, 1);
    let pushes = w.pushes().await;
    assert_eq!(pushes.len(), 1);
    let push = &pushes[0];
    assert_eq!(push["tokens"], json!([token_of(&driver)]));
    assert_eq!(push["title"], "Your account is active! 🎉");
    assert_eq!(
        push["message"],
        "Welcome to SitWeGo! Your account has been approved. Go online and \
         start accepting ride requests."
    );
    assert_eq!(push["data"]["type"], "DRIVER_ACTIVATED");
    assert_eq!(push["data"]["driver_id"], driver.as_str());
    assert_eq!(push["data"]["action"], "OPEN_HOME");
    assert_eq!(push["android"]["notification"]["click_action"], "OPEN_APP");
    assert!(w.emails(&driver).await.is_empty());

    let row = row(&w.db, &driver, "push").await;
    assert_eq!(
        (row.kind.as_str(), row.status.as_str()),
        ("DRIVER_ACTIVATED", "sent")
    );
    assert_eq!(w.deliver(&driver).await, 0, "a sent notice is finished");
}

#[tokio::test]
async fn only_a_real_activation_notifies() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    db.activate_driver(&driver, false).await.unwrap();
    assert!(
        rows(&db, &driver).await.is_empty(),
        "a revocation is silent"
    );

    db.activate_driver(&driver, true).await.unwrap();
    db.activate_driver(&driver, true).await.unwrap();
    db.update_driver_personal_details(
        &driver,
        PersonalDetailsUpdate {
            first_name: "New".into(),
            middle_name: None,
            last_name: "Name".into(),
            date_of_birth: time::Date::from_ordinal_date(1990, 1).unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(rows(&db, &driver).await.len(), 1);

    db.activate_driver(&driver, false).await.unwrap();
    db.activate_driver(&driver, true).await.unwrap();
    assert_eq!(rows(&db, &driver).await.len(), 2, "active again is news");
}

#[tokio::test]
async fn concurrent_activations_notify_once_and_all_succeed() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let results = futures::future::join_all(
        (0..4).map(|_| db.activate_driver(&driver, true)),
    )
    .await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(rows(&db, &driver).await.len(), 1);
}

#[tokio::test]
async fn an_activation_revoked_before_delivery_is_not_announced() {
    let w = World::new().await;
    let driver = seed_driver_with_token(&w.db).await;
    w.db.activate_driver(&driver, true).await.unwrap();
    w.db.activate_driver(&driver, false).await.unwrap();
    w.deliver(&driver).await;
    assert!(w.pushes().await.is_empty());
    assert_eq!(row(&w.db, &driver, "push").await.status, "skipped");
}

// --------------------------------------------------------------- rejection --

#[tokio::test]
async fn a_rejection_reaches_its_owner_by_push_and_email() {
    let w = World::new().await;
    let driver = seed_driver_with_token(&w.db).await;
    let bystander = seed_driver_with_token(&w.db).await;
    seed_driver_document(&w.db, &bystander, LICENSE).await;
    let doc = seed_driver_document(&w.db, &driver, LICENSE).await;
    reject(
        &w.db,
        DocKind::Document,
        doc,
        DocumentRejectReason::Other,
        Some("The image is <b>blurry</b>"),
    )
    .await
    .unwrap();

    assert_eq!(w.deliver(&driver).await, 2);
    assert_eq!(w.deliver(&bystander).await, 0);

    let pushes = w.pushes().await;
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0]["tokens"], json!([token_of(&driver)]));
    assert_eq!(pushes[0]["title"], "Document requires attention");
    assert_eq!(
        pushes[0]["message"],
        "Your driving licence was rejected. The image is <b>blurry</b>. \
         Please upload a corrected document."
    );
    let data = &pushes[0]["data"];
    assert_eq!(data["type"], "DRIVER_DOCUMENT_REJECTED");
    assert_eq!(data["document_id"], doc.to_string());
    assert_eq!(data["document_type"], "DrivingLicense");
    assert_eq!(data["action"], "OPEN_DOCUMENT");

    let emails = w.emails(&driver).await;
    assert_eq!(emails.len(), 1);
    let (email, key) = &emails[0];
    assert_eq!(
        email["subject"],
        "Action required – Update your driving licence"
    );
    let html = email["html"].as_str().unwrap();
    assert!(html.contains("Hi Asha,"));
    assert!(html.contains("&lt;b&gt;blurry&lt;/b&gt;"), "{html}");
    assert!(!html.contains("<b>blurry"));
    assert!(key.starts_with("driver-notification/"));
}

#[tokio::test]
async fn repeated_and_refused_reviews_add_nothing() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, LICENSE).await;
    let blurry = DocumentRejectReason::ImageUnreadable;

    let no_reason = db
        .review_document(
            DocKind::Document,
            doc,
            DocumentReviewStatus::Rejected,
            "admin",
            None,
            None,
        )
        .await;
    assert!(matches!(no_reason, Err(AppError::ValidationError(_))));
    assert!(rows(&db, &driver).await.is_empty());

    reject(&db, DocKind::Document, doc, blurry, None).await.unwrap();
    let again = reject(&db, DocKind::Document, doc, blurry, None).await;
    assert!(matches!(again, Err(AppError::Conflict(_))));
    assert_eq!(rows(&db, &driver).await.len(), 2, "one push, one email");

    let approved = seed_driver_document(&db, &driver, "PSV_BADGE").await;
    db.review_document(
        DocKind::Document,
        approved,
        DocumentReviewStatus::Approved,
        "admin",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(rows(&db, &driver).await.len(), 2, "approval is silent");
}

#[tokio::test]
async fn concurrent_rejections_notify_once() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, LICENSE).await;
    let results = futures::future::join_all((0..4).map(|_| {
        reject(
            &db,
            DocKind::Document,
            doc,
            DocumentRejectReason::ImageUnreadable,
            None,
        )
    }))
    .await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(rows(&db, &driver).await.len(), 2);
}

#[tokio::test]
async fn a_resubmission_rejected_again_notifies_again() {
    let w = World::new().await;
    let driver = seed_driver_with_token(&w.db).await;
    for reason in [
        DocumentRejectReason::ImageUnreadable,
        DocumentRejectReason::ExpiredDocument,
    ] {
        let doc = seed_driver_document(&w.db, &driver, LICENSE).await;
        reject(&w.db, DocKind::Document, doc, reason, None).await.unwrap();
        assert_eq!(w.deliver(&driver).await, 2);
    }
    let pushes = w.pushes().await;
    assert_eq!(pushes.len(), 2);
    assert_ne!(
        pushes[0]["data"]["document_id"],
        pushes[1]["data"]["document_id"]
    );
    assert!(pushes[1]["message"].as_str().unwrap().contains("has expired."));
    assert_eq!(w.emails(&driver).await.len(), 2);
}

/// The two document tables number their rows separately, so the same id can
/// exist in both; the photo has no row at all.
#[tokio::test]
async fn each_rejected_document_of_a_driver_gets_its_own_notice() {
    let w = World::new().await;
    let driver = seed_driver_with_token(&w.db).await;
    let blurry = DocumentRejectReason::ImageUnreadable;
    let license = seed_driver_document(&w.db, &driver, LICENSE).await;
    let badge = seed_driver_document(&w.db, &driver, "PSV_BADGE").await;
    let id_card =
        seed_identity_document(&w.db, &driver, "national_id", true).await;
    reject(&w.db, DocKind::Document, license, blurry, None).await.unwrap();
    reject(&w.db, DocKind::Document, badge, blurry, None).await.unwrap();
    reject(&w.db, DocKind::Identity, id_card, blurry, None).await.unwrap();
    set_driver_photo(&w.db, &driver, "PENDING", None).await;
    w.db.review_driver_photo(
        &driver,
        DocumentReviewStatus::Rejected,
        "admin",
        Some(blurry),
        None,
    )
    .await
    .unwrap();

    assert_eq!(w.deliver(&driver).await, 8);
    let messages: Vec<String> = w
        .pushes()
        .await
        .iter()
        .map(|p| p["message"].as_str().unwrap().to_string())
        .collect();
    for name in [
        "driving licence",
        "PSV badge",
        "national ID",
        "profile photo",
    ] {
        let start = format!("Your {name} was rejected.");
        let n = messages.iter().filter(|m| m.starts_with(&start)).count();
        assert_eq!(n, 1, "{name}: {messages:?}");
    }
    assert_eq!(w.emails(&driver).await.len(), 4);
}

#[tokio::test]
async fn a_rolled_back_decision_notifies_nobody() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let document = RejectedDocument {
        document_kind: "DOCUMENT".into(),
        document_id: Some(1),
        document_type: "Kra".into(),
        reason_code: Some(DocumentRejectReason::Other),
        reason_note: Some("no".into()),
    };
    let key = format!("rolled-back:{driver}");
    let result: utils::Result<()> = db
        .transaction(|tx| {
            let (driver, key, document) = (&driver, &key, &document);
            async move {
                enqueue_activation(&*tx, driver).await?;
                enqueue_rejection(&*tx, driver, key, document).await?;
                Err(anyhow::anyhow!("the decision failed").into())
            }
        })
        .await;
    assert!(result.is_err());
    assert!(rows(&db, &driver).await.is_empty());
}

// ---------------------------------------------------------------- delivery --

async fn rejected_license(w: &World, with_token: bool) -> String {
    let driver = if with_token {
        seed_driver_with_token(&w.db).await
    } else {
        seed_driver(&w.db).await
    };
    let doc = seed_driver_document(&w.db, &driver, LICENSE).await;
    reject(
        &w.db,
        DocKind::Document,
        doc,
        DocumentRejectReason::ImageUnreadable,
        None,
    )
    .await
    .unwrap();
    driver
}

#[tokio::test]
async fn a_driver_without_a_device_token_still_gets_the_email() {
    let w = World::new().await;
    let driver = rejected_license(&w, false).await;
    w.deliver(&driver).await;
    assert!(w.pushes().await.is_empty());
    let push = row(&w.db, &driver, "push").await;
    assert_eq!(push.status, "skipped");
    assert_eq!(push.last_error.as_deref(), Some("no_device_token"));
    assert_eq!(row(&w.db, &driver, "email").await.status, "sent");
}

#[tokio::test]
async fn an_expired_device_token_is_not_retried() {
    let w = World::with(
        ResponseTemplate::new(200).set_body_json(json!({
            "counts": 1, "success": "ok",
            "logs": [{
                "type": "failed-push",
                "error": "Requested entity was not found.",
            }],
        })),
        "",
    )
    .await;
    let driver = rejected_license(&w, true).await;
    w.deliver(&driver).await;
    let push = row(&w.db, &driver, "push").await;
    assert_eq!(push.status, "skipped");
    assert_eq!(push.last_error.as_deref(), Some("device_token_expired"));
    assert_eq!(row(&w.db, &driver, "email").await.status, "sent");
}

#[tokio::test]
async fn an_email_outage_does_not_hold_back_or_repeat_the_push() {
    let ok = ResponseTemplate::new(200)
        .set_body_json(json!({ "counts": 1, "success": "ok", "logs": [] }));
    let mut w = World::with(ok, OUTAGE).await;
    let driver = rejected_license(&w, true).await;
    w.deliver(&driver).await;
    assert_eq!(row(&w.db, &driver, "push").await.status, "sent");
    let email = row(&w.db, &driver, "email").await;
    assert_eq!((email.status.as_str(), email.attempts), ("pending", 1));
    assert_eq!(email.last_error.as_deref(), Some("email_provider"));
    assert_eq!(w.deliver(&driver).await, 0, "the retry waits its turn");
    let failed_key = w.emails(&driver).await[0].1.clone();

    w.contacts.prefix = "";
    make_due(&w.db, &driver).await;
    assert_eq!(w.deliver(&driver).await, 1);
    assert_eq!(row(&w.db, &driver, "email").await.status, "sent");
    assert_eq!(w.pushes().await.len(), 1);
    assert_eq!(
        w.emails(&driver).await[0].1,
        failed_key,
        "same key on retry"
    );
}

#[tokio::test]
async fn an_email_the_provider_refuses_is_not_retried() {
    let ok = ResponseTemplate::new(200)
        .set_body_json(json!({ "counts": 1, "success": "ok", "logs": [] }));
    let w = World::with(ok, REFUSED).await;
    let driver = rejected_license(&w, true).await;
    w.deliver(&driver).await;
    let email = row(&w.db, &driver, "email").await;
    assert_eq!(email.status, "failed");
    assert_eq!(email.last_error.as_deref(), Some("email_refused"));
}

#[tokio::test]
async fn a_push_outage_does_not_hold_back_the_email_and_ends() {
    // A JSON error body, which the client decodes as an empty response.
    let w = World::with(
        ResponseTemplate::new(500).set_body_json(json!({ "message": "down" })),
        "",
    )
    .await;
    let driver = rejected_license(&w, true).await;
    w.deliver(&driver).await;
    assert_eq!(row(&w.db, &driver, "email").await.status, "sent");
    let push = row(&w.db, &driver, "push").await;
    assert_eq!((push.status.as_str(), push.attempts), ("pending", 1));

    for _ in 0..20 {
        make_due(&w.db, &driver).await;
        w.deliver(&driver).await;
    }
    let push = row(&w.db, &driver, "push").await;
    assert_eq!((push.status.as_str(), push.attempts), ("failed", 8));
    assert_eq!(w.pushes().await.len(), 8);
    assert_eq!(w.emails(&driver).await.len(), 1);
}

#[tokio::test]
async fn deliveries_running_side_by_side_send_once() {
    let w = World::new().await;
    let driver = rejected_license(&w, true).await;
    futures::future::join_all((0..4).map(|_| w.deliver(&driver))).await;
    assert_eq!(w.pushes().await.len(), 1);
    assert_eq!(w.emails(&driver).await.len(), 1);
}
