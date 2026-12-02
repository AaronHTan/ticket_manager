use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::json;
use ticket_core::ports::{CodeHost, GitCredentials, GitHttpAuth};
use ticket_core::{BranchName, ChangeRequest, ChangeRequestRef, Error, RepoId, Resolution, Result};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::config::GitHubConfig;
use crate::jwt::AppKey;
use crate::repo::GitHubRepo;
use crate::webhook::verify_signature;

/// System name used in [`Error::Upstream`].
const SYSTEM: &str = "github";
/// Installation tokens are refreshed when they have less than this left.
const TOKEN_REFRESH_MARGIN: TimeDelta = TimeDelta::minutes(5);
/// Upper bound on response bodies quoted in errors.
const MAX_ERROR_BODY: usize = 500;

/// A GitHub App acting on the repositories it is mapped to.
///
/// * As a [`CodeHost`] it opens pull requests (drafts by default) for pushed
///   ticket branches. Repositories without a GitHub mapping go to `fallback`.
/// * As [`GitCredentials`] it gives git a short-lived installation token for
///   HTTPS clone, fetch and push, scoped to the repository owner's URL.
/// * For webhooks it checks signatures, maps GitHub repositories back to
///   repository ids and fetches merged diffs.
pub struct GitHubClient {
    http: reqwest::Client,
    api_url: String,
    /// Always ends with `/`.
    web_url: String,
    draft: bool,
    webhook_secret: String,
    key: AppKey,
    repos: BTreeMap<RepoId, GitHubRepo>,
    by_github: HashMap<GitHubRepo, RepoId>,
    fallback: Arc<dyn CodeHost>,
    cache: Mutex<TokenCache>,
}

#[derive(Default)]
struct TokenCache {
    installations: HashMap<GitHubRepo, u64>,
    tokens: HashMap<u64, CachedToken>,
}

struct CachedToken {
    token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
}

#[derive(Deserialize)]
struct AccessToken {
    token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct PullRequest {
    number: u64,
    html_url: String,
}

impl PullRequest {
    fn into_ref(self) -> ChangeRequestRef {
        ChangeRequestRef {
            id: self.number.to_string(),
            url: Some(self.html_url),
        }
    }
}

impl GitHubClient {
    /// Request timeout for GitHub API calls.
    pub const TIMEOUT: Duration = Duration::from_secs(20);

    /// Creates a client for the app in `config`, acting on `repos`.
    ///
    /// Fails on invalid configuration or an unusable private key, so a bad
    /// setup is caught at start-up rather than on the first fix.
    pub fn new(
        config: &GitHubConfig,
        repos: BTreeMap<RepoId, GitHubRepo>,
        fallback: Arc<dyn CodeHost>,
    ) -> Result<Self> {
        config.validate()?;
        let key = AppKey::from_pem(config.app_id, &config.private_key_pem()?)?;
        let http = reqwest::Client::builder()
            .timeout(Self::TIMEOUT)
            .user_agent(concat!("ticket-handler/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| Error::upstream(SYSTEM, e))?;
        let mut by_github = HashMap::new();
        for (id, repo) in &repos {
            if let Some(other) = by_github.insert(repo.clone(), id.clone()) {
                return Err(Error::Config(format!(
                    "repositories `{other}` and `{id}` both map to GitHub repository `{repo}`"
                )));
            }
        }
        Ok(Self {
            http,
            api_url: config.api_url.trim_end_matches('/').to_owned(),
            web_url: format!("{}/", config.web_url.trim_end_matches('/')),
            draft: config.draft,
            webhook_secret: config.webhook_secret.clone(),
            key,
            repos,
            by_github,
            fallback,
            cache: Mutex::new(TokenCache::default()),
        })
    }

    /// The configured repository a GitHub repository corresponds to.
    #[must_use]
    pub fn repo_id(&self, repo: &GitHubRepo) -> Option<&RepoId> {
        self.by_github.get(repo)
    }

    /// The GitHub repository a configured repository corresponds to.
    #[must_use]
    pub fn github_repo(&self, id: &RepoId) -> Option<&GitHubRepo> {
        self.repos.get(id)
    }

    /// Checks a webhook delivery's `X-Hub-Signature-256` header.
    #[must_use]
    pub fn verify_webhook(&self, body: &[u8], signature: &str) -> bool {
        verify_signature(&self.webhook_secret, body, signature)
    }

    /// Web URL of a pull request.
    #[must_use]
    pub fn pull_request_url(&self, repo: &GitHubRepo, number: u64) -> String {
        format!(
            "{}{}/{}/pull/{number}",
            self.web_url,
            repo.owner(),
            repo.name()
        )
    }

    /// The change a pull request makes, as a unified diff. `None` when the
    /// diff is larger than a [`Resolution`] patch may be, or not text.
    pub async fn pull_diff(&self, id: &RepoId, number: u64) -> Result<Option<String>> {
        let repo = self.mapped(id)?;
        let token = self.installation_token(repo).await?;
        let response = self
            .send(
                self.http
                    .get(self.repo_url(repo, &format!("/pulls/{number}")))
                    .bearer_auth(token)
                    .header("Accept", "application/vnd.github.diff"),
            )
            .await?;
        let response = check(response).await?;
        if response
            .content_length()
            .is_some_and(|len| len > Resolution::MAX_PATCH_LEN as u64)
        {
            return Ok(None);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::upstream(SYSTEM, e))?;
        if bytes.len() > Resolution::MAX_PATCH_LEN {
            return Ok(None);
        }
        Ok(String::from_utf8(bytes.to_vec()).ok())
    }

    fn mapped(&self, id: &RepoId) -> Result<&GitHubRepo> {
        self.repos
            .get(id)
            .ok_or_else(|| Error::Config(format!("repository `{id}` has no GitHub mapping")))
    }

    fn repo_url(&self, repo: &GitHubRepo, suffix: &str) -> String {
        format!(
            "{}/repos/{}/{}{suffix}",
            self.api_url,
            repo.owner(),
            repo.name()
        )
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response> {
        request
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|e| Error::upstream(SYSTEM, e))
    }

    /// An installation access token for `repo`, from the cache when it has
    /// more than [`TOKEN_REFRESH_MARGIN`] left.
    async fn installation_token(&self, repo: &GitHubRepo) -> Result<String> {
        // Held across the requests so concurrent fixes share one refresh.
        let mut cache = self.cache.lock().await;
        let installation = match cache.installations.get(repo) {
            Some(id) => *id,
            None => {
                let id = self.find_installation(repo).await?;
                cache.installations.insert(repo.clone(), id);
                id
            }
        };
        if let Some(cached) = cache.tokens.get(&installation)
            && cached.expires_at - Utc::now() > TOKEN_REFRESH_MARGIN
        {
            return Ok(cached.token.clone());
        }
        let response = self
            .send(
                self.http
                    .post(format!(
                        "{}/app/installations/{installation}/access_tokens",
                        self.api_url
                    ))
                    .bearer_auth(self.key.jwt(Utc::now().timestamp())?)
                    .header("Accept", "application/vnd.github+json"),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            // The app was uninstalled or reinstalled; look it up again next time.
            cache.installations.remove(repo);
        }
        let token: AccessToken = json_body(check(response).await?).await?;
        debug!(%repo, installation, expires_at = %token.expires_at, "installation token issued");
        cache.tokens.insert(
            installation,
            CachedToken {
                token: token.token.clone(),
                expires_at: token.expires_at,
            },
        );
        Ok(token.token)
    }

    async fn find_installation(&self, repo: &GitHubRepo) -> Result<u64> {
        let response = self
            .send(
                self.http
                    .get(self.repo_url(repo, "/installation"))
                    .bearer_auth(self.key.jwt(Utc::now().timestamp())?)
                    .header("Accept", "application/vnd.github+json"),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(Error::Config(format!(
                "the GitHub App is not installed on `{repo}`"
            )));
        }
        let installation: Installation = json_body(check(response).await?).await?;
        Ok(installation.id)
    }

    async fn create_pull(
        &self,
        repo: &GitHubRepo,
        token: &str,
        request: &ChangeRequest,
        draft: bool,
    ) -> Result<std::result::Result<PullRequest, String>> {
        let response = self
            .send(
                self.http
                    .post(self.repo_url(repo, "/pulls"))
                    .bearer_auth(token)
                    .header("Accept", "application/vnd.github+json")
                    .json(&json!({
                        "title": request.title,
                        "body": request.body,
                        "head": request.branch.as_str(),
                        "base": request.base.as_str(),
                        "draft": draft,
                        "maintainer_can_modify": false,
                    })),
            )
            .await?;
        if response.status() == StatusCode::UNPROCESSABLE_ENTITY {
            return Ok(Err(response.text().await.unwrap_or_default()));
        }
        Ok(Ok(json_body(check(response).await?).await?))
    }

    async fn find_open_pull(
        &self,
        repo: &GitHubRepo,
        token: &str,
        branch: &BranchName,
    ) -> Result<Option<PullRequest>> {
        // Owner and branch characters are restricted by `GitHubRepo` and
        // `BranchName` to ones that need no escaping in a query string.
        let url = self.repo_url(
            repo,
            &format!(
                "/pulls?head={}:{}&state=open&per_page=1",
                repo.owner(),
                branch
            ),
        );
        let response = self
            .send(
                self.http
                    .get(url)
                    .bearer_auth(token)
                    .header("Accept", "application/vnd.github+json"),
            )
            .await?;
        let pulls: Vec<PullRequest> = json_body(check(response).await?).await?;
        Ok(pulls.into_iter().next())
    }
}

#[async_trait]
impl CodeHost for GitHubClient {
    async fn open_change_request(&self, request: &ChangeRequest) -> Result<ChangeRequestRef> {
        let Some(repo) = self.repos.get(&request.repo) else {
            return self.fallback.open_change_request(request).await;
        };
        if request.branch == request.base {
            return Err(Error::Validation(
                "a change request needs a branch other than its base".into(),
            ));
        }
        let token = self.installation_token(repo).await?;
        let mut draft = self.draft;
        let rejection = match self.create_pull(repo, &token, request, draft).await? {
            Ok(pull) => return Ok(opened(repo, pull)),
            Err(rejection) => rejection,
        };
        let rejection = if draft && rejection.contains("Draft pull requests are not supported") {
            warn!(%repo, "draft pull requests are not available; opening a regular one");
            draft = false;
            match self.create_pull(repo, &token, request, draft).await? {
                Ok(pull) => return Ok(opened(repo, pull)),
                Err(rejection) => rejection,
            }
        } else {
            rejection
        };
        if rejection.contains("already exists")
            && let Some(pull) = self.find_open_pull(repo, &token, &request.branch).await?
        {
            info!(%repo, number = pull.number, "pull request already open");
            return Ok(pull.into_ref());
        }
        Err(Error::upstream(
            SYSTEM,
            format!(
                "creating a pull request in {repo} failed (HTTP 422): {}",
                truncate(rejection)
            ),
        ))
    }
}

fn opened(repo: &GitHubRepo, pull: PullRequest) -> ChangeRequestRef {
    info!(%repo, number = pull.number, url = %pull.html_url, "pull request opened");
    pull.into_ref()
}

#[async_trait]
impl GitCredentials for GitHubClient {
    async fn http_auth(&self, id: &RepoId) -> Result<Option<GitHttpAuth>> {
        let Some(repo) = self.repos.get(id) else {
            return Ok(None);
        };
        let token = self.installation_token(repo).await?;
        let basic = STANDARD.encode(format!("x-access-token:{token}"));
        Ok(Some(GitHttpAuth {
            // Git matches whole path segments, so the owner prefix covers
            // `owner/name` and `owner/name.git` alike.
            url_prefix: format!("{}{}/", self.web_url, repo.owner()),
            header: format!("Authorization: Basic {basic}"),
        }))
    }
}

async fn check(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    Err(Error::upstream(
        SYSTEM,
        format!("HTTP {status}: {}", truncate(body)),
    ))
}

async fn json_body<T: serde::de::DeserializeOwned>(response: Response) -> Result<T> {
    response
        .json()
        .await
        .map_err(|e| Error::upstream(SYSTEM, format!("unexpected response: {e}")))
}

fn truncate(mut body: String) -> String {
    if body.len() > MAX_ERROR_BODY {
        let mut end = MAX_ERROR_BODY;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
        body.push_str("...");
    }
    body
}
