//! Page calls through Twilio: placing one, and asking later whether a person
//! answered it.
//!
//! Twilio accepting a call says nothing about anyone picking up. The call's
//! own record does, so the sweep reads it back once the phone has stopped
//! ringing. That needs no webhook into us.

use std::time::Duration;

use utils::http_reqwest::ReqwClient;

pub const DEFAULT_API_BASE: &str = "https://api.twilio.com";

/// How long Twilio lets an on-call phone ring before giving up.
const RING_SECS: u32 = 30;
/// How long Twilio may listen before deciding person or machine. Short: the
/// alert starts only after it decides.
const MACHINE_DETECTION_SECS: u32 = 4;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// What became of a page call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallOutcome {
    /// Still queued, ringing or talking.
    Pending,
    Answered,
    /// Nobody picked up, or a machine did. Carries Twilio's word for it.
    Unanswered(String),
}

/// Reads a Twilio call resource. When Twilio cannot tell who answered, a
/// person is assumed: the incident still escalates on its timers until
/// somebody acknowledges it.
pub fn call_outcome(call: &serde_json::Value) -> CallOutcome {
    let answered_by = call["answered_by"].as_str().unwrap_or_default();
    match call["status"].as_str().unwrap_or_default() {
        "completed" => {
            if answered_by.starts_with("machine") || answered_by == "fax" {
                CallOutcome::Unanswered("voicemail".to_string())
            } else {
                CallOutcome::Answered
            }
        }
        "busy" | "no-answer" | "failed" | "canceled" => {
            CallOutcome::Unanswered(
                call["status"].as_str().unwrap_or_default().to_string(),
            )
        }
        _ => CallOutcome::Pending,
    }
}

pub struct TwilioVoice<'a> {
    pub base: &'a str,
    pub account_sid: &'a str,
    pub auth_token: &'a str,
}

impl TwilioVoice<'_> {
    fn client() -> Result<ReqwClient, String> {
        ReqwClient::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| format!("http client: {e}"))
    }

    fn calls_url(&self, tail: &str) -> String {
        format!(
            "{}/2010-04-01/Accounts/{}/Calls{tail}.json",
            self.base.trim_end_matches('/'),
            self.account_sid
        )
    }

    /// Rings `to` and plays `twiml`. Returns the call SID.
    pub async fn place(
        &self,
        from: &str,
        to: &str,
        twiml: &str,
    ) -> Result<String, String> {
        let response = Self::client()?
            .post(self.calls_url(""))
            .basic_auth(self.account_sid, Some(self.auth_token))
            .form(&[
                ("To", to),
                ("From", from),
                ("Twiml", twiml),
                ("Timeout", &RING_SECS.to_string()),
                ("MachineDetection", "Enable"),
                (
                    "MachineDetectionTimeout",
                    &MACHINE_DETECTION_SECS.to_string(),
                ),
            ])
            .send()
            .await
            .map_err(|e| format!("Twilio unreachable: {e}"))?;
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        if status.is_success() {
            body["sid"].as_str().map(str::to_owned).ok_or_else(|| {
                "Twilio accepted the call but returned no SID".into()
            })
        } else {
            Err(match body["code"].as_i64() {
                Some(code) => format!(
                    "Twilio {code}: {}",
                    body["message"].as_str().unwrap_or("call rejected")
                ),
                None => format!("Twilio {status}"),
            })
        }
    }

    pub async fn outcome(&self, call_sid: &str) -> Result<CallOutcome, String> {
        let response = Self::client()?
            .get(self.calls_url(&format!("/{call_sid}")))
            .basic_auth(self.account_sid, Some(self.auth_token))
            .send()
            .await
            .map_err(|e| format!("Twilio unreachable: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("Twilio {status}"));
        }
        let call = response
            .json()
            .await
            .map_err(|e| format!("unreadable call record: {e}"))?;
        Ok(call_outcome(&call))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Form, Path, State};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn only_a_person_counts_as_an_answer() {
        let of = |status: &str, by: Value| {
            call_outcome(&json!({ "status": status, "answered_by": by }))
        };
        assert_eq!(of("completed", json!("human")), CallOutcome::Answered);
        assert_eq!(of("completed", json!("unknown")), CallOutcome::Answered);
        assert_eq!(of("completed", Value::Null), CallOutcome::Answered);
        assert_eq!(
            of("completed", json!("machine_start")),
            CallOutcome::Unanswered("voicemail".into())
        );
        for s in ["busy", "no-answer", "failed", "canceled"] {
            assert_eq!(of(s, Value::Null), CallOutcome::Unanswered(s.into()));
        }
        for s in ["queued", "ringing", "in-progress", "something-new"] {
            assert_eq!(of(s, Value::Null), CallOutcome::Pending);
        }
    }

    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    /// A stand-in for Twilio: no test ever dials a real number.
    async fn fake_twilio(seen: Seen) -> String {
        let app = Router::new()
            .route(
                "/2010-04-01/Accounts/{acct}/Calls.json",
                post(
                    |State(seen): State<Seen>,
                     Form(form): Form<Vec<(String, String)>>| async move {
                        seen.lock().unwrap().extend(form);
                        Json(json!({ "sid": "CAtest" }))
                    },
                ),
            )
            .route(
                "/2010-04-01/Accounts/{acct}/Calls/{sid}",
                get(|Path((_, sid)): Path<(String, String)>| async move {
                    assert_eq!(sid, "CAtest.json");
                    Json(json!({ "status": "no-answer" }))
                }),
            )
            .with_state(seen);
        let listener =
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn places_a_call_and_reads_back_its_outcome() {
        let seen = Seen::default();
        let base = fake_twilio(seen.clone()).await;
        let voice = TwilioVoice {
            base: &base,
            account_sid: "ACtest",
            auth_token: "t",
        };
        let sid =
            voice.place("+15005550006", "+254700000000", "<Response/>").await;
        assert_eq!(sid.as_deref(), Ok("CAtest"));
        let form = seen.lock().unwrap().clone();
        assert!(form.contains(&("To".into(), "+254700000000".into())));
        assert!(form.contains(&("MachineDetection".into(), "Enable".into())));
        assert_eq!(
            voice.outcome("CAtest").await,
            Ok(CallOutcome::Unanswered("no-answer".into()))
        );
    }

    #[tokio::test]
    async fn an_unreachable_provider_is_an_error_not_an_answer() {
        let voice = TwilioVoice {
            base: "http://127.0.0.1:9",
            account_sid: "ACtest",
            auth_token: "t",
        };
        assert!(voice.outcome("CAtest").await.is_err());
        assert!(voice.place("+1", "+2", "x").await.is_err());
    }
}
