use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;
use ticket_core::{Error, Result};

/// Settings for the GitHub App the service acts as.
///
/// Written under `[connectors.github]`. The app needs these repository
/// permissions: *Contents* (read and write, to push branches), *Pull
/// requests* (read and write) and *Checks* (read). Subscribe it to the
/// *Pull request*, *Pull request review* and *Check suite* events, with the
/// webhook URL pointing at `/v1/webhooks/github`.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubConfig {
    /// The app's numeric id, from its settings page.
    pub app_id: u64,
    /// The app's private key (PEM). Prefer the environment variable
    /// `TICKET_HANDLER_CONNECTORS__GITHUB__PRIVATE_KEY`. Literal `\n`
    /// sequences are read as newlines, so the key fits in one line.
    #[serde(default)]
    pub private_key: Option<String>,
    /// Path to the private key file, as an alternative to `private_key`.
    #[serde(default)]
    pub private_key_path: Option<PathBuf>,
    /// Secret configured on the app's webhook. Deliveries without a valid
    /// `X-Hub-Signature-256` are rejected.
    pub webhook_secret: String,
    /// REST API base URL. Change it for GitHub Enterprise Server
    /// (`https://ghe.example.com/api/v3`).
    #[serde(default = "default_api_url")]
    pub api_url: String,
    /// Web base URL that clone URLs start with. Git credentials are only
    /// ever sent to URLs under it.
    #[serde(default = "default_web_url")]
    pub web_url: String,
    /// Open pull requests as drafts, so a human marks them ready for review.
    #[serde(default = "default_draft")]
    pub draft: bool,
}

fn default_api_url() -> String {
    "https://api.github.com".into()
}

fn default_web_url() -> String {
    "https://github.com".into()
}

const fn default_draft() -> bool {
    true
}

impl GitHubConfig {
    /// Checks the settings that can be checked without network access.
    pub fn validate(&self) -> Result<()> {
        if self.app_id == 0 {
            return Err(Error::Config("connectors.github.app_id is required".into()));
        }
        if self.webhook_secret.trim().is_empty() {
            return Err(Error::Config(
                "connectors.github.webhook_secret must not be empty".into(),
            ));
        }
        for (key, url) in [("api_url", &self.api_url), ("web_url", &self.web_url)] {
            if !(url.starts_with("https://") || url.starts_with("http://"))
                || url.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(Error::Config(format!(
                    "connectors.github.{key} must be an http(s) URL"
                )));
            }
        }
        Ok(())
    }

    /// Reads the private key from `private_key` or `private_key_path`.
    /// Exactly one must be set.
    pub fn private_key_pem(&self) -> Result<String> {
        match (&self.private_key, &self.private_key_path) {
            (Some(key), None) if !key.trim().is_empty() => Ok(key.replace("\\n", "\n")),
            (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
                Error::Config(format!(
                    "connectors.github.private_key_path {}: {e}",
                    path.display()
                ))
            }),
            (Some(_), Some(_)) => Err(Error::Config(
                "set only one of connectors.github.private_key and private_key_path".into(),
            )),
            _ => Err(Error::Config(
                "connectors.github needs private_key or private_key_path".into(),
            )),
        }
    }
}

impl fmt::Debug for GitHubConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubConfig")
            .field("app_id", &self.app_id)
            .field(
                "private_key",
                &self.private_key.as_ref().map(|_| "<redacted>"),
            )
            .field("private_key_path", &self.private_key_path)
            .field("webhook_secret", &"<redacted>")
            .field("api_url", &self.api_url)
            .field("web_url", &self.web_url)
            .field("draft", &self.draft)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> GitHubConfig {
        GitHubConfig {
            app_id: 42,
            private_key: Some(
                "-----BEGIN RSA PRIVATE KEY-----\\nabc\\n-----END RSA PRIVATE KEY-----".into(),
            ),
            private_key_path: None,
            webhook_secret: "s3cret".into(),
            api_url: default_api_url(),
            web_url: default_web_url(),
            draft: true,
        }
    }

    #[test]
    fn validates_and_redacts() {
        let c = config();
        c.validate().unwrap();
        let debug = format!("{c:?}");
        assert!(
            !debug.contains("s3cret") && !debug.contains("abc"),
            "{debug}"
        );
        assert!(c.private_key_pem().unwrap().contains("\nabc\n"));

        let mut bad = config();
        bad.webhook_secret = " ".into();
        assert!(bad.validate().is_err());
        let mut bad = config();
        bad.api_url = "ftp://x".into();
        assert!(bad.validate().is_err());
        let mut bad = config();
        bad.private_key_path = Some("/nonexistent".into());
        assert!(bad.private_key_pem().is_err());
        bad.private_key = None;
        assert!(bad.private_key_pem().is_err());
    }
}
