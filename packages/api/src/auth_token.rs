use anyhow::Result;
use jsonwebtoken::{
    DecodingKey, EncodingKey, Header, Validation, decode, encode,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::{Duration, OffsetDateTime};

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Claims {
    pub sub: String,
    pub exp: usize,
    pub iat: usize,
}

const TOKEN_LIFETIME: Duration = Duration::seconds(7_776_000);
// const REFRESH_TOKEN_LIFETIME: Duration = Duration::seconds(7_776_000); // 90 days
impl Claims {
    pub fn create_token(key: &str, id: &str) -> Result<String> {
        let now = OffsetDateTime::now_utc();
        let exp = (now + TOKEN_LIFETIME).unix_timestamp() as usize;
        let claims = Self {
            sub: id.to_string(),
            exp,
            iat: now.unix_timestamp() as usize,
        };

        Ok(encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(key.as_ref()),
        )?)
    }

    pub fn decode_token(
        token: &str,
        key: &str,
    ) -> Result<Self, ValidationTokenError> {
        let key = DecodingKey::from_secret(key.as_ref());

        match decode::<Self>(token, &key, &Validation::default()) {
            Ok(token) => Ok(token.claims),
            Err(e) => {
                if e.kind()
                    == &jsonwebtoken::errors::ErrorKind::ExpiredSignature
                {
                    Err(ValidationTokenError::Expired)
                } else {
                    Err(ValidationTokenError::JwtError(e))
                }
            }
        }
    }

    /// Who an expired token was issued to, for the log. The signature is
    /// still checked, so a forged token names nobody. Never use this to let a
    /// request through.
    pub fn expired_subject(token: &str, key: &str) -> Option<String> {
        let mut validation = Validation::default();
        validation.validate_exp = false;
        let key = DecodingKey::from_secret(key.as_ref());
        decode::<Self>(token, &key, &validation).ok().map(|t| t.claims.sub)
    }
}

#[derive(Error, Debug)]
pub enum ValidationTokenError {
    #[error("access token is expired")]
    Expired,
    #[error("access token validation error: {0}")]
    JwtError(#[from] jsonwebtoken::errors::Error),
    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_with_exp(key: &str, sub: &str, exp: usize) -> String {
        let claims = Claims {
            sub: sub.to_string(),
            exp,
            iat: 0,
        };
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(key.as_ref()),
        )
        .unwrap()
    }

    #[test]
    fn an_expired_token_still_names_its_owner_for_the_log() {
        let token = token_with_exp("k", "rider-1", 1);
        assert!(matches!(
            Claims::decode_token(&token, "k"),
            Err(ValidationTokenError::Expired)
        ));
        assert_eq!(
            Claims::expired_subject(&token, "k").as_deref(),
            Some("rider-1")
        );
    }

    #[test]
    fn a_token_signed_with_another_key_names_nobody() {
        let token = token_with_exp("other", "rider-1", 1);
        assert_eq!(Claims::expired_subject(&token, "k"), None);
    }
}
