//! B2C — Business to Customer, the API that moves money OUT to a phone.
//!
//! Used to pay a driver the platform's share of a discounted ride once they ask
//! to withdraw it. Modelled on [`transaction_status`], which is the other
//! initiator-authenticated API in this crate and shares the same shape: an
//! encrypted `SecurityCredential`, a synchronous ACK, and the real outcome
//! delivered later to `ResultURL`.
//!
//! **The ACK is not a payment.** `ResponseCode == "0"` means Safaricom accepted
//! the request onto its queue, nothing more. The money may still fail, and the
//! only authoritative outcome arrives asynchronously at `ResultURL` (or, on the
//! platform's own timeout, at `QueueTimeOutURL`). Callers must treat the
//! `OriginatorConversationID` returned here as a correlation key to be stored
//! durably, not as a receipt.
//!
//! [`transaction_status`]: crate::mpesa::transaction_status

use crate::{
    MpesaResult,
    mpesa::mpesa_instance::{MpesaInstance, Request},
};
use derive_builder::Builder;
use serde::{Deserialize, Serialize, Serializer};
use url::Url;
use utils::http_reqwest::Method;

const REQUEST_URL: &str = "mpesa/b2c/v3/paymentrequest";

/// What kind of disbursement this is. Safaricom applies different limits and
/// charges per type, and the shortcode has to be enabled for the one you send.
///
/// The shared `Payment` suffix is Safaricom's, not ours: each variant name is
/// exactly the `CommandID` string that goes on the wire, and trimming them for
/// tidiness would break the correspondence the serialization tests below exist
/// to protect.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommandId {
    /// General business payment. What a wallet withdrawal is.
    #[default]
    BusinessPayment,
    /// Salary disbursement; allows paying an unregistered M-Pesa customer.
    SalaryPayment,
    /// Promotional payment, shown to the customer as a prize/promo message.
    PromotionPayment,
}

impl CommandId {
    pub fn as_str(&self) -> &'static str {
        match self {
            CommandId::BusinessPayment => "BusinessPayment",
            CommandId::SalaryPayment => "SalaryPayment",
            CommandId::PromotionPayment => "PromotionPayment",
        }
    }
}

impl Serialize for CommandId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Debug, Builder, Clone)]
#[builder(setter(into))]
pub struct B2c<'a> {
    #[builder(pattern = "immutable")]
    mpesa_instance: &'a MpesaInstance,
    /// The API operator username configured on the shortcode. Note this is
    /// sent as `InitiatorName`, unlike Transaction Status which sends
    /// `Initiator` — see [`B2cReq`].
    initiator_name: &'a str,
    #[builder(default)]
    command_id: CommandId,
    /// Whole KES to send.
    amount: u32,
    /// The organization shortcode the money leaves.
    party_a: &'a str,
    /// The recipient MSISDN, in `2547XXXXXXXX` form.
    party_b: &'a str,
    /// Endpoint that receives the final result. This is the only authoritative
    /// outcome; the ACK from [`B2c::call`] is not one.
    result_url: Url,
    /// Endpoint that receives the request if it times out on the M-Pesa side.
    queue_time_out_url: Url,
    /// Our own correlation id, echoed back on the result callback. Supplying it
    /// rather than letting Safaricom generate one is what makes the callback
    /// matchable to a local payout row.
    #[builder(setter(strip_option), default)]
    originator_conversation_id: Option<&'a str>,
    #[builder(default = "\"Sitwego payout\"")]
    remarks: &'a str,
    #[builder(default = "\"Payout\"")]
    occasion: &'a str,
}

/// The wire body.
///
/// Two field names here are traps, and both fail silently rather than loudly —
/// M-Pesa ignores keys it does not recognise and then rejects the request for a
/// missing mandatory field, or accepts it with the value dropped. The unit
/// tests below exist to pin them:
///
/// * `InitiatorName` — B2C spells it differently from Transaction Status in
///   this same crate, which sends `Initiator`.
/// * `Occassion` — Safaricom's own spelling, with the doubled `s`. Spelling it
///   correctly means the field never arrives.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct B2cReq<'a> {
    #[serde(
        rename = "OriginatorConversationID",
        skip_serializing_if = "Option::is_none"
    )]
    originator_conversation_id: Option<&'a str>,
    initiator_name: &'a str,
    security_credential: String,
    #[serde(rename = "CommandID")]
    command_id: CommandId,
    amount: u32,
    party_a: &'a str,
    party_b: &'a str,
    remarks: &'a str,
    #[serde(rename = "QueueTimeOutURL")]
    queue_time_out_url: Url,
    #[serde(rename = "ResultURL")]
    result_url: Url,
    /// Safaricom's spelling. Do not "fix" it.
    #[serde(rename = "Occassion")]
    occasion: &'a str,
}

/// The synchronous acknowledgement. See the module note: this says the request
/// was queued, not that anyone was paid.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct B2cResponse {
    #[serde(rename = "OriginatorConversationID")]
    pub originator_conversation_id: String,
    #[serde(rename = "ConversationID")]
    pub conversation_id: String,
    pub response_code: String,
    pub response_description: String,
}

impl<'a> B2c<'a> {
    #[allow(clippy::new_ret_no_self)]
    pub fn new(c: &'a MpesaInstance) -> B2cBuilder<'a> {
        B2cBuilder::default().mpesa_instance(c)
    }

    pub async fn call(self) -> MpesaResult<B2cResponse> {
        let security_credential =
            self.mpesa_instance.security_credential().await?;

        let req = B2cReq {
            originator_conversation_id: self.originator_conversation_id,
            initiator_name: self.initiator_name,
            security_credential,
            command_id: self.command_id,
            amount: self.amount,
            party_a: self.party_a,
            party_b: self.party_b,
            remarks: self.remarks,
            queue_time_out_url: self.queue_time_out_url,
            result_url: self.result_url,
            occasion: self.occasion,
        };

        self.mpesa_instance
            .send::<B2cReq, _>(Request {
                method: Method::POST,
                path: REQUEST_URL,
                body: req,
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req<'a>(occ_id: Option<&'a str>) -> B2cReq<'a> {
        B2cReq {
            originator_conversation_id: occ_id,
            initiator_name: "testapi",
            security_credential: "encrypted".to_string(),
            command_id: CommandId::BusinessPayment,
            amount: 50,
            party_a: "600782",
            party_b: "254708374149",
            remarks: "Sitwego payout",
            queue_time_out_url: Url::parse("https://example.com/timeout")
                .unwrap(),
            result_url: Url::parse("https://example.com/result").unwrap(),
            occasion: "Payout",
        }
    }

    #[test]
    fn serializes_expected_mpesa_fields() {
        let value = serde_json::to_value(req(None)).unwrap();

        assert_eq!(value["InitiatorName"], "testapi");
        assert_eq!(value["SecurityCredential"], "encrypted");
        assert_eq!(value["CommandID"], "BusinessPayment");
        assert_eq!(value["Amount"], 50);
        assert_eq!(value["PartyA"], "600782");
        assert_eq!(value["PartyB"], "254708374149");
        assert_eq!(value["Remarks"], "Sitwego payout");
        assert_eq!(value["ResultURL"], "https://example.com/result");
        assert_eq!(value["QueueTimeOutURL"], "https://example.com/timeout");
        // Omitted when we do not supply our own correlation id.
        assert!(value.get("OriginatorConversationID").is_none());
    }

    /// B2C sends `InitiatorName`; Transaction Status, in this same crate, sends
    /// `Initiator`. Copying that module's field name is the easy mistake and
    /// M-Pesa rejects it as a missing mandatory field, so pin it.
    #[test]
    fn the_initiator_field_is_not_named_initiator() {
        let value = serde_json::to_value(req(None)).unwrap();
        assert!(
            value.get("Initiator").is_none(),
            "B2C must send InitiatorName, not Initiator"
        );
        assert!(value.get("InitiatorName").is_some());
    }

    /// Safaricom spells it `Occassion`. Serialising the correct spelling means
    /// the field silently never arrives, so this guards against a well-meaning
    /// typo fix.
    #[test]
    fn the_occasion_field_keeps_safaricoms_spelling() {
        let value = serde_json::to_value(req(None)).unwrap();
        assert_eq!(value["Occassion"], "Payout");
        assert!(
            value.get("Occasion").is_none(),
            "the correctly-spelled key is not the one M-Pesa reads"
        );
    }

    /// Our correlation id has to reach the wire, because it is what ties the
    /// asynchronous result callback back to a local payout row. If it is
    /// dropped, money moves with no way to say whose it was.
    #[test]
    fn our_correlation_id_is_sent_when_supplied() {
        let value = serde_json::to_value(req(Some("01KABCDEF"))).unwrap();
        assert_eq!(value["OriginatorConversationID"], "01KABCDEF");
    }

    #[test]
    fn command_ids_serialize_as_mpesa_names() {
        assert_eq!(CommandId::BusinessPayment.as_str(), "BusinessPayment");
        assert_eq!(CommandId::SalaryPayment.as_str(), "SalaryPayment");
        assert_eq!(CommandId::PromotionPayment.as_str(), "PromotionPayment");
        assert_eq!(CommandId::default(), CommandId::BusinessPayment);
    }

    /// Live smoke test against the Safaricom Daraja sandbox. Ignored by default
    /// because it needs real credentials and network access. Run with:
    ///
    /// ```sh
    /// MPESA_CONSUMER_KEY=... MPESA_CONSUMER_SECRET=... \
    /// MPESA_SHORT_CODE=600XXX MPESA_INITIATOR_NAME=testapi \
    /// MPESA_INITIATOR_PASSWORD='Safaricom999!*!' \
    /// MPESA_CERT_PATH=./certs/mpesa_sandbox.cer \
    /// cargo test -p payment -- --ignored --nocapture b2c
    /// ```
    ///
    /// The ACK (`ResponseCode == "0"`) only confirms the request was queued —
    /// the real outcome is delivered asynchronously to `ResultURL`.
    #[tokio::test]
    #[ignore = "hits the M-Pesa sandbox; requires live credentials"]
    async fn sandbox_b2c_smoke() {
        let consumer_key = std::env::var("MPESA_CONSUMER_KEY")
            .expect("MPESA_CONSUMER_KEY must be set");
        let consumer_secret = std::env::var("MPESA_CONSUMER_SECRET")
            .expect("MPESA_CONSUMER_SECRET must be set");
        let short_code = std::env::var("MPESA_SHORT_CODE")
            .expect("MPESA_SHORT_CODE must be set");
        let initiator = std::env::var("MPESA_INITIATOR_NAME")
            .expect("MPESA_INITIATOR_NAME must be set");
        let recipient = std::env::var("MPESA_TEST_MSISDN")
            .unwrap_or_else(|_| "254708374149".to_string());

        let client = MpesaInstance::new(consumer_key, consumer_secret);

        let credential = client
            .security_credential()
            .await
            .expect("failed to build security credential");
        assert!(!credential.is_empty(), "security credential was empty");

        let res = client
            .b2c()
            .initiator_name(&*initiator)
            .command_id(CommandId::BusinessPayment)
            .amount(10u32)
            .party_a(&*short_code)
            .party_b(&*recipient)
            .result_url(
                Url::parse("https://example.com/mpesa/b2c/result").unwrap(),
            )
            .queue_time_out_url(
                Url::parse("https://example.com/mpesa/b2c/timeout").unwrap(),
            )
            .build()
            .expect("failed to build b2c request")
            .call()
            .await
            .expect("b2c call failed");

        println!("b2c ACK: {res:?}");
        assert_eq!(res.response_code, "0", "unexpected ACK: {res:?}");
    }
}
