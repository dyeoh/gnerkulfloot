//! The `apple` adapter: Sign in with Apple.
//!
//! Apple is an OpenID Connect provider with two quirks. Its client secret is a
//! short-lived JWT we sign with the key from the developer account, and asking
//! for the email means Apple returns with a form POST instead of a redirect.

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use time::OffsetDateTime;

use super::{
    ProviderError,
    oidc::{ClientSecret, Oidc, ec_key},
};
use crate::config::AppleConfig;

const ISSUER: &str = "https://appleid.apple.com";
/// Apple accepts secrets valid for up to six months; ours only need to last one request.
const SECRET_TTL_SECS: i64 = 300;

#[derive(Serialize)]
struct SecretClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    aud: &'static str,
    iat: i64,
    exp: i64,
}

/// Builds the adapter, checking the private key can be read.
pub fn new(cfg: &AppleConfig) -> anyhow::Result<Oidc> {
    let key = ec_key(&cfg.private_key).map_err(|e| anyhow::anyhow!("private_key isn't a valid .p8 key: {e}"))?;
    let (team_id, key_id, client_id) = (cfg.team_id.clone(), cfg.key_id.clone(), cfg.client_id.clone());
    let secret = ClientSecret::Signed(Box::new(move || {
        client_secret(&key, &team_id, &key_id, &client_id, OffsetDateTime::now_utc())
    }));
    let issuer = cfg.issuer.as_deref().unwrap_or(ISSUER);
    Ok(Oidc::build(&cfg.name, issuer, &cfg.client_id, secret)?.with_params(&[("response_mode", "form_post")], false))
}

fn client_secret(
    key: &EncodingKey,
    team_id: &str,
    key_id: &str,
    client_id: &str,
    now: OffsetDateTime,
) -> Result<String, ProviderError> {
    let header = Header {
        kid: Some(key_id.to_owned()),
        ..Header::new(Algorithm::ES256)
    };
    let claims = SecretClaims {
        iss: team_id,
        sub: client_id,
        aud: ISSUER,
        iat: now.unix_timestamp(),
        exp: now.unix_timestamp() + SECRET_TTL_SECS,
    };
    jsonwebtoken::encode(&header, &claims, key).map_err(|e| ProviderError(format!("signing Apple client secret: {e}")))
}

#[cfg(test)]
mod tests {
    use jsonwebtoken::{DecodingKey, Validation, jwk::Jwk};
    use serde_json::Value;

    use super::*;

    #[test]
    fn client_secret_is_an_es256_jwt_apple_accepts() {
        let pem = include_str!("../../../tests/fixtures/test-ec-key.pem");
        let key = ec_key(pem).unwrap();
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let jwt = client_secret(&key, "TEAM123", "KEY456", "com.example.shop.web", now).unwrap();

        let header = jsonwebtoken::decode_header(&jwt).unwrap();
        assert_eq!(header.alg, Algorithm::ES256);
        assert_eq!(header.kid.as_deref(), Some("KEY456"));

        let public = DecodingKey::from_jwk(&Jwk::from_encoding_key(&key, Algorithm::ES256).unwrap()).unwrap();
        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_audience(&[ISSUER]);
        validation.validate_exp = false; // `now` is in the future
        let claims = jsonwebtoken::decode::<Value>(&jwt, &public, &validation)
            .unwrap()
            .claims;
        assert_eq!(claims["iss"], "TEAM123");
        assert_eq!(claims["sub"], "com.example.shop.web");
        assert_eq!(claims["aud"], ISSUER);
        assert_eq!(
            claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
            SECRET_TTL_SECS
        );
    }

    #[test]
    fn keys_pasted_with_escaped_newlines_still_load() {
        let pem = include_str!("../../../tests/fixtures/test-ec-key.pem");
        assert!(ec_key(&pem.replace('\n', "\\n")).is_ok());
        assert!(ec_key("not a key").is_err());
    }
}
