//! GitHub App JSON Web Tokens (RS256), signed with `ring`.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::json;
use ticket_core::{Error, Result};

/// GitHub rejects app tokens valid for more than ten minutes.
const LIFETIME_SECS: i64 = 9 * 60;
/// Back-dating `iat` absorbs clock drift between us and GitHub.
const CLOCK_SKEW_SECS: i64 = 60;

/// An app's signing key.
pub(crate) struct AppKey {
    app_id: u64,
    key: RsaKeyPair,
    rng: SystemRandom,
}

impl AppKey {
    /// Loads a PEM private key, either PKCS#1 (`BEGIN RSA PRIVATE KEY`, what
    /// GitHub hands out) or PKCS#8 (`BEGIN PRIVATE KEY`).
    pub(crate) fn from_pem(app_id: u64, pem: &str) -> Result<Self> {
        let (label, der) = decode_pem(pem)?;
        let key = match label.as_str() {
            "RSA PRIVATE KEY" => RsaKeyPair::from_der(&der),
            "PRIVATE KEY" => RsaKeyPair::from_pkcs8(&der),
            other => {
                return Err(Error::Config(format!(
                    "GitHub App private key: unsupported PEM block `{other}`"
                )));
            }
        }
        .map_err(|e| Error::Config(format!("GitHub App private key rejected: {e}")))?;
        Ok(Self {
            app_id,
            key,
            rng: SystemRandom::new(),
        })
    }

    /// A token that authenticates as the app itself, issued at `now` (Unix seconds).
    pub(crate) fn jwt(&self, now: i64) -> Result<String> {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = json!({
            "iat": now - CLOCK_SKEW_SECS,
            "exp": now + LIFETIME_SECS,
            "iss": self.app_id.to_string(),
        });
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let message = format!("{header}.{claims}");
        let mut signature = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &self.rng,
                message.as_bytes(),
                &mut signature,
            )
            .map_err(|_| Error::upstream("github", "signing the GitHub App token failed"))?;
        Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }
}

/// Returns the label and decoded body of the first PEM block in `pem`.
fn decode_pem(pem: &str) -> Result<(String, Vec<u8>)> {
    let invalid = |why: &str| Error::Config(format!("GitHub App private key: {why}"));
    let mut lines = pem.lines().map(str::trim).skip_while(|l| l.is_empty());
    let label = lines
        .next()
        .and_then(|l| l.strip_prefix("-----BEGIN "))
        .and_then(|l| l.strip_suffix("-----"))
        .ok_or_else(|| invalid("not a PEM block"))?
        .to_owned();
    let end = format!("-----END {label}-----");
    let mut body = String::new();
    let mut closed = false;
    for line in lines {
        if line == end {
            closed = true;
            break;
        }
        body.push_str(line);
    }
    if !closed {
        return Err(invalid("PEM block is not terminated"));
    }
    let der = STANDARD
        .decode(body)
        .map_err(|e| invalid(&format!("bad base64: {e}")))?;
    Ok((label, der))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_pem() {
        for bad in [
            "",
            "not a key",
            "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n",
            "-----BEGIN RSA PRIVATE KEY-----\n!!!\n-----END RSA PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----",
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----",
        ] {
            assert!(AppKey::from_pem(1, bad).is_err(), "{bad}");
        }
    }
}
