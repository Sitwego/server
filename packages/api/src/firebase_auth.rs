//! Server-side proof that a rider owns the phone number they log in with.
//!
//! The rider app verifies the SMS code with Firebase Phone Auth on the device,
//! then calls `/login-customer`. Until this module existed the server took the
//! phone number on trust, so anyone who knew a rider's number could sign in as
//! them. The app now forwards the Firebase ID token it was issued, and this
//! checks it the way Firebase documents for third-party backends: RS256 under
//! one of Google's published keys, `aud` = our project, `iss` = Firebase for
//! our project, unexpired, and a `phone_number` claim matching the login.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet,
};
use serde::Deserialize;
use tokio::sync::RwLock;
use utils::http_reqwest::ReqwClient;

const JWKS_URL: &str = "https://www.googleapis.com/service_accounts/v1/jwk/securetoken@system.gserviceaccount.com";
/// Google rotates these keys every few hours and publishes overlapping sets,
/// so an hour is comfortably inside a key's life. A token signed by a key we
/// have not seen yet triggers one early refetch.
const JWKS_TTL: Duration = Duration::from_secs(3600);
/// Seconds of clock skew tolerated on `exp` and `auth_time`.
const LEEWAY_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofError {
    /// The request carried no ID token (current app builds).
    Missing,
    /// `FIREBASE_PROJECT_ID` is not set, so nothing can be verified.
    Unconfigured,
    /// Google's signing keys could not be fetched.
    KeysUnavailable,
    /// The token failed signature, audience, issuer or expiry checks.
    Invalid,
    /// A valid token, but for a different phone number than the login.
    PhoneMismatch,
}

impl ProofError {
    /// Stable value for the `reason` log field.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Unconfigured => "unconfigured",
            Self::KeysUnavailable => "keys_unavailable",
            Self::Invalid => "invalid",
            Self::PhoneMismatch => "phone_mismatch",
        }
    }
}

#[derive(Debug, Deserialize)]
struct FirebaseClaims {
    sub: String,
    phone_number: Option<String>,
    auth_time: Option<u64>,
}

/// Only the digits, so `+254 700 000000` and `254700000000` compare equal.
fn digits(phone: &str) -> String {
    phone.chars().filter(char::is_ascii_digit).collect()
}

/// Verifies `token` against an already-fetched key set. Pure apart from the
/// clock, which is what the tests drive.
pub fn verify_with_keys(
    token: &str,
    keys: &JwkSet,
    project_id: &str,
    phone_number: &str,
) -> Result<(), ProofError> {
    let header = decode_header(token).map_err(|_| ProofError::Invalid)?;
    if header.alg != Algorithm::RS256 {
        return Err(ProofError::Invalid);
    }
    let jwk = header
        .kid
        .as_deref()
        .and_then(|kid| keys.find(kid))
        .ok_or(ProofError::Invalid)?;
    let key = DecodingKey::from_jwk(jwk).map_err(|_| ProofError::Invalid)?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = LEEWAY_SECS;
    validation.set_audience(&[project_id]);
    validation
        .set_issuer(&[format!("https://securetoken.google.com/{project_id}")]);
    validation.set_required_spec_claims(&["exp", "iat", "aud", "iss", "sub"]);

    let claims = decode::<FirebaseClaims>(token, &key, &validation)
        .map_err(|_| ProofError::Invalid)?
        .claims;
    if claims.sub.is_empty() {
        return Err(ProofError::Invalid);
    }
    let now = jsonwebtoken::get_current_timestamp();
    if claims.auth_time.is_some_and(|t| t > now + LEEWAY_SECS) {
        return Err(ProofError::Invalid);
    }

    let claimed = digits(phone_number);
    match claims.phone_number.as_deref().map(digits) {
        Some(proven) if !claimed.is_empty() && proven == claimed => Ok(()),
        _ => Err(ProofError::PhoneMismatch),
    }
}

static KEYS: RwLock<Option<(Instant, JwkSet)>> = RwLock::const_new(None);

fn http() -> &'static ReqwClient {
    static CLIENT: OnceLock<ReqwClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
        ReqwClient::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default()
    })
}

async fn fetch_keys() -> Result<JwkSet, ProofError> {
    let keys = http()
        .get(JWKS_URL)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|err| {
            tracing::error!(tag = "firebase_jwks_fetch_failed", "{err:?}");
            ProofError::KeysUnavailable
        })?
        .json::<JwkSet>()
        .await
        .map_err(|err| {
            tracing::error!(tag = "firebase_jwks_parse_failed", "{err:?}");
            ProofError::KeysUnavailable
        })?;
    *KEYS.write().await = Some((Instant::now(), keys.clone()));
    Ok(keys)
}

async fn cached_keys() -> Option<JwkSet> {
    match &*KEYS.read().await {
        Some((at, keys)) if at.elapsed() < JWKS_TTL => Some(keys.clone()),
        _ => None,
    }
}

/// Checks a login's Firebase ID token, fetching Google's keys as needed.
pub async fn verify_rider_phone(
    token: Option<&str>,
    project_id: &str,
    phone_number: &str,
) -> Result<(), ProofError> {
    if project_id.is_empty() {
        return Err(ProofError::Unconfigured);
    }
    let token = token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or(ProofError::Missing)?;

    let keys = match cached_keys().await {
        Some(keys) => keys,
        None => fetch_keys().await?,
    };
    // A token signed by a key newer than our cache: refetch once.
    let kid_known = decode_header(token)
        .ok()
        .and_then(|h| h.kid)
        .is_some_and(|kid| keys.find(&kid).is_some());
    let keys = if kid_known { keys } else { fetch_keys().await? };

    verify_with_keys(token, &keys, project_id, phone_number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode, get_current_timestamp};
    use serde_json::json;

    // A throwaway 2048-bit key generated for these tests only. It signs
    // nothing outside this module.
    const TEST_PRIVATE_KEY: &str =
        include_str!("../tests/fixtures/firebase_test_key.pem");
    const TEST_JWKS: &str =
        include_str!("../tests/fixtures/firebase_test_jwks.json");
    const PROJECT: &str = "sitwego-test";
    const PHONE: &str = "+254700000001";

    fn keys() -> JwkSet {
        serde_json::from_str(TEST_JWKS).unwrap()
    }

    fn sign(claims: serde_json::Value, kid: &str) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        encode(
            &header,
            &claims,
            &EncodingKey::from_rsa_pem(TEST_PRIVATE_KEY.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    fn claims() -> serde_json::Value {
        let now = get_current_timestamp();
        json!({
            "iss": format!("https://securetoken.google.com/{PROJECT}"),
            "aud": PROJECT,
            "sub": "firebase-uid-1",
            "iat": now,
            "exp": now + 3600,
            "auth_time": now,
            "phone_number": PHONE,
        })
    }

    #[test]
    fn a_genuine_token_for_this_phone_is_accepted() {
        let token = sign(claims(), "test-key");
        assert_eq!(verify_with_keys(&token, &keys(), PROJECT, PHONE), Ok(()));
        // Formatting differences in the login body do not matter.
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, "254 700 000001"),
            Ok(())
        );
    }

    /// The attack this closes: proving one number and logging in as another.
    #[test]
    fn a_token_for_another_phone_is_refused() {
        let token = sign(claims(), "test-key");
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, "+254711111111"),
            Err(ProofError::PhoneMismatch)
        );
    }

    #[test]
    fn a_token_without_a_phone_claim_is_refused() {
        let mut c = claims();
        c.as_object_mut().unwrap().remove("phone_number");
        let token = sign(c, "test-key");
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, PHONE),
            Err(ProofError::PhoneMismatch)
        );
    }

    #[test]
    fn a_token_for_another_firebase_project_is_refused() {
        let mut c = claims();
        c["aud"] = json!("someone-elses-app");
        c["iss"] = json!("https://securetoken.google.com/someone-elses-app");
        let token = sign(c, "test-key");
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, PHONE),
            Err(ProofError::Invalid)
        );
    }

    #[test]
    fn a_wrong_issuer_is_refused() {
        let mut c = claims();
        c["iss"] = json!("https://evil.example");
        let token = sign(c, "test-key");
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, PHONE),
            Err(ProofError::Invalid)
        );
    }

    #[test]
    fn an_expired_token_is_refused() {
        let mut c = claims();
        let past = get_current_timestamp() - 7200;
        c["iat"] = json!(past);
        c["exp"] = json!(past + 600);
        let token = sign(c, "test-key");
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, PHONE),
            Err(ProofError::Invalid)
        );
    }

    #[test]
    fn a_key_we_do_not_hold_is_refused() {
        let token = sign(claims(), "unknown-kid");
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, PHONE),
            Err(ProofError::Invalid)
        );
    }

    /// Phone B's payload under phone A's signature.
    #[test]
    fn a_spliced_token_is_refused() {
        let token = sign(claims(), "test-key");
        let mut other = claims();
        other["phone_number"] = json!("+254711111111");
        let other = sign(other, "test-key");
        let mut parts: Vec<&str> = token.split('.').collect();
        parts[1] = other.split('.').nth(1).unwrap();
        let forged = parts.join(".");
        assert_eq!(
            verify_with_keys(&forged, &keys(), PROJECT, "+254711111111"),
            Err(ProofError::Invalid)
        );
    }

    /// HS256 signed with the public key's bytes: the classic algorithm
    /// confusion attack.
    #[test]
    fn a_non_rs256_token_is_refused() {
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("test-key".to_string());
        let token = encode(
            &header,
            &claims(),
            &EncodingKey::from_secret(TEST_JWKS.as_bytes()),
        )
        .unwrap();
        assert_eq!(
            verify_with_keys(&token, &keys(), PROJECT, PHONE),
            Err(ProofError::Invalid)
        );
    }

    #[test]
    fn garbage_is_refused() {
        assert_eq!(
            verify_with_keys("not.a.jwt", &keys(), PROJECT, PHONE),
            Err(ProofError::Invalid)
        );
    }

    #[tokio::test]
    async fn no_token_and_no_configuration_are_reported_without_network() {
        assert_eq!(
            verify_rider_phone(None, PROJECT, PHONE).await,
            Err(ProofError::Missing)
        );
        assert_eq!(
            verify_rider_phone(Some("  "), PROJECT, PHONE).await,
            Err(ProofError::Missing)
        );
        assert_eq!(
            verify_rider_phone(Some("x"), "", PHONE).await,
            Err(ProofError::Unconfigured)
        );
    }
}
