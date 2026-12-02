use std::fmt;
use std::str::FromStr;

use ticket_core::{Error, Result};

/// A GitHub repository, `owner/name`.
///
/// Both parts are restricted to the characters GitHub allows, which also
/// keeps them safe to put in API paths unescaped. Comparison is
/// case-insensitive, as on GitHub.
#[derive(Debug, Clone)]
pub struct GitHubRepo {
    owner: String,
    name: String,
}

impl GitHubRepo {
    /// Parses `owner/name`.
    pub fn parse(value: &str) -> Result<Self> {
        let invalid = || {
            Error::Config(format!(
                "`{value}` is not a GitHub repository; expected `owner/name`"
            ))
        };
        let (owner, name) = value.trim().split_once('/').ok_or_else(invalid)?;
        let owner_ok = !owner.is_empty()
            && owner.len() <= 39
            && !owner.starts_with('-')
            && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let name_ok = !name.is_empty()
            && name.len() <= 100
            && name != "."
            && name != ".."
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !(owner_ok && name_ok) {
            return Err(invalid());
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// The account or organisation.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The repository name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Lower-cased `owner/name`, for case-insensitive lookups.
    pub(crate) fn key(&self) -> String {
        format!("{}/{}", self.owner, self.name).to_ascii_lowercase()
    }
}

impl PartialEq for GitHubRepo {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for GitHubRepo {}

impl std::hash::Hash for GitHubRepo {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl FromStr for GitHubRepo {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl fmt::Display for GitHubRepo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_owner_and_name() {
        let repo = GitHubRepo::parse("acme/web-app.v2").unwrap();
        assert_eq!(repo.owner(), "acme");
        assert_eq!(repo.name(), "web-app.v2");
        assert_eq!(repo.to_string(), "acme/web-app.v2");
        assert_eq!(repo, GitHubRepo::parse("ACME/Web-App.v2").unwrap());
    }

    #[test]
    fn rejects_anything_that_could_escape_an_api_path() {
        for bad in [
            "acme",
            "acme/",
            "/web",
            "acme/web/extra",
            "acme/..",
            "acme/.",
            "-acme/web",
            "ac me/web",
            "acme/web?x=1",
            "acme/web#x",
            "acme%2fweb/x",
            "acme_x/web",
        ] {
            assert!(GitHubRepo::parse(bad).is_err(), "{bad}");
        }
    }
}
