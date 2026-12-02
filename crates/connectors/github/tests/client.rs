//! Drives `GitHubClient` against a local HTTP server that answers like the
//! GitHub REST API. Keys are real RSA keys made with the `openssl` CLI, and
//! the server checks every app JWT's signature with the public half.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;
use ticket_core::ports::{CodeHost, GitCredentials};
use ticket_core::{BranchName, ChangeRequest, ChangeRequestRef, RepoId, Result, TicketId};
use ticket_github::{GitHubClient, GitHubConfig, GitHubRepo};

const APP_ID: u64 = 4242;
const INSTALLATION: u64 = 31337;
const DIFF: &str =
    "diff --git a/cart.py b/cart.py\n--- a/cart.py\n+++ b/cart.py\n@@ -1 +1 @@\n-x\n+y\n";

/// How the fake answers `POST /pulls`.
#[derive(Clone, Copy, PartialEq)]
enum PullMode {
    Create,
    AlreadyExists,
    DraftUnsupported,
}

struct Fake {
    public_key: Vec<u8>,
    token_lifetime: Duration,
    pull_mode: PullMode,
    installation_lookups: usize,
    tokens_issued: usize,
    pull_bodies: Vec<Value>,
    pull_auth: Vec<String>,
    list_queries: Vec<BTreeMap<String, String>>,
}

type Shared = Arc<Mutex<Fake>>;

fn verify_jwt(fake: &Fake, headers: &HeaderMap) -> bool {
    let Some(jwt) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
    let key = ring::signature::UnparsedPublicKey::new(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        &fake.public_key,
    );
    if key
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
        .is_err()
    {
        return false;
    }
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    let now = Utc::now().timestamp();
    claims["iss"].as_str() == Some(APP_ID.to_string().as_str())
        && claims["iat"].as_i64().unwrap() <= now
        && claims["exp"].as_i64().unwrap() > now
        && claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap() <= 600
}

async fn installation(
    State(fake): State<Shared>,
    UrlPath((owner, repo)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut fake = fake.lock().unwrap();
    if !verify_jwt(&fake, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if (owner.as_str(), repo.as_str()) != ("acme", "web-app") {
        return StatusCode::NOT_FOUND.into_response();
    }
    fake.installation_lookups += 1;
    Json(json!({ "id": INSTALLATION, "app_id": APP_ID })).into_response()
}

async fn access_token(
    State(fake): State<Shared>,
    UrlPath(id): UrlPath<u64>,
    headers: HeaderMap,
) -> Response {
    let mut fake = fake.lock().unwrap();
    if id != INSTALLATION || !verify_jwt(&fake, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    fake.tokens_issued += 1;
    let expires_at = Utc::now() + fake.token_lifetime;
    (
        StatusCode::CREATED,
        Json(json!({
            "token": format!("ghs_token{}", fake.tokens_issued),
            "expires_at": expires_at.to_rfc3339(),
        })),
    )
        .into_response()
}

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn create_pull(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut fake = fake.lock().unwrap();
    fake.pull_auth.push(bearer(&headers));
    fake.pull_bodies.push(body.clone());
    let rejection = |message: &str| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "message": "Validation Failed",
                "errors": [{ "resource": "PullRequest", "code": "custom", "message": message }],
            })),
        )
            .into_response()
    };
    match fake.pull_mode {
        PullMode::AlreadyExists => rejection("A pull request already exists for acme:ticket/x."),
        PullMode::DraftUnsupported if body["draft"] == true => {
            rejection("Draft pull requests are not supported in this repository.")
        }
        _ => (
            StatusCode::CREATED,
            Json(json!({ "number": 17, "html_url": "https://github.com/acme/web-app/pull/17" })),
        )
            .into_response(),
    }
}

async fn list_pulls(
    State(fake): State<Shared>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    fake.lock().unwrap().list_queries.push(query);
    Json(json!([{ "number": 9, "html_url": "https://github.com/acme/web-app/pull/9" }]))
        .into_response()
}

async fn pull(UrlPath(number): UrlPath<u64>, headers: HeaderMap) -> Response {
    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    match (number, accept) {
        (17, "application/vnd.github.diff") => DIFF.into_response(),
        (18, "application/vnd.github.diff") => "x".repeat(300 * 1024).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// An RSA key pair: the private key as PEM (PKCS#1 or PKCS#8) and the public
/// key as DER `RSAPublicKey`.
fn keypair(dir: &Path, pkcs8: bool) -> (String, Vec<u8>) {
    let pem = dir.join(if pkcs8 { "app8.pem" } else { "app.pem" });
    let der = dir.join("public.der");
    let mut genrsa = Command::new("openssl");
    genrsa.arg("genrsa");
    if !pkcs8 {
        genrsa.arg("-traditional");
    }
    let status = genrsa
        .args(["-out", pem.to_str().unwrap(), "2048"])
        .output()
        .expect("openssl is installed");
    assert!(status.status.success(), "{status:?}");
    let status = Command::new("openssl")
        .args([
            "rsa",
            "-in",
            pem.to_str().unwrap(),
            "-RSAPublicKey_out",
            "-outform",
            "DER",
        ])
        .args(["-out", der.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    (
        std::fs::read_to_string(pem).unwrap(),
        std::fs::read(der).unwrap(),
    )
}

struct Recorder(Mutex<Vec<ChangeRequest>>);

#[async_trait::async_trait]
impl CodeHost for Recorder {
    async fn open_change_request(&self, request: &ChangeRequest) -> Result<ChangeRequestRef> {
        self.0.lock().unwrap().push(request.clone());
        Ok(ChangeRequestRef {
            id: "fallback".into(),
            url: None,
        })
    }
}

struct Harness {
    _dir: TempDir,
    fake: Shared,
    client: GitHubClient,
    fallback: Arc<Recorder>,
}

async fn harness(pull_mode: PullMode, token_lifetime: Duration, pkcs8: bool) -> Harness {
    let dir = TempDir::new().unwrap();
    let (pem, public_key) = keypair(dir.path(), pkcs8);
    let fake = Arc::new(Mutex::new(Fake {
        public_key,
        token_lifetime,
        pull_mode,
        installation_lookups: 0,
        tokens_issued: 0,
        pull_bodies: Vec::new(),
        pull_auth: Vec::new(),
        list_queries: Vec::new(),
    }));
    let app = Router::new()
        .route("/repos/{owner}/{repo}/installation", get(installation))
        .route("/app/installations/{id}/access_tokens", post(access_token))
        .route(
            "/repos/acme/web-app/pulls",
            post(create_pull).get(list_pulls),
        )
        .route("/repos/acme/web-app/pulls/{number}", get(pull))
        .with_state(Arc::clone(&fake));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // The key goes through the one-line form an environment variable would use.
    let config = GitHubConfig {
        app_id: APP_ID,
        private_key: Some(pem.replace('\n', "\\n")),
        private_key_path: None,
        webhook_secret: "s3cret".into(),
        api_url: format!("http://{addr}/"),
        web_url: "https://github.com".into(),
        draft: true,
    };
    let repos = BTreeMap::from([(
        RepoId::new("web-app").unwrap(),
        GitHubRepo::parse("acme/web-app").unwrap(),
    )]);
    let fallback = Arc::new(Recorder(Mutex::new(Vec::new())));
    let client = GitHubClient::new(&config, repos, fallback.clone()).unwrap();
    Harness {
        _dir: dir,
        fake,
        client,
        fallback,
    }
}

fn request(repo: &str) -> ChangeRequest {
    ChangeRequest {
        repo: RepoId::new(repo).unwrap(),
        branch: BranchName::for_ticket(TicketId::new()),
        base: BranchName::new("main").unwrap(),
        title: "Fix OPS-12: Checkout total ignores discount".into(),
        body: "Automated change.".into(),
    }
}

#[tokio::test]
async fn opens_a_draft_pull_request_with_an_installation_token() {
    let h = harness(PullMode::Create, Duration::hours(1), false).await;
    let req = request("web-app");
    let opened = h.client.open_change_request(&req).await.unwrap();
    assert_eq!(opened.id, "17");
    assert_eq!(
        opened.url.as_deref(),
        Some("https://github.com/acme/web-app/pull/17")
    );

    let fake = h.fake.lock().unwrap();
    assert_eq!(fake.pull_auth, vec!["Bearer ghs_token1".to_owned()]);
    let body = &fake.pull_bodies[0];
    assert_eq!(body["draft"], true);
    assert_eq!(body["head"], req.branch.as_str());
    assert_eq!(body["base"], "main");
    assert_eq!(body["title"], req.title);
    assert_eq!(body["maintainer_can_modify"], false);
}

#[tokio::test]
async fn tokens_are_cached_until_close_to_expiry() {
    let h = harness(PullMode::Create, Duration::hours(1), true).await;
    let repo = RepoId::new("web-app").unwrap();
    let first = h.client.http_auth(&repo).await.unwrap().unwrap();
    let second = h.client.http_auth(&repo).await.unwrap().unwrap();
    assert_eq!(first, second);
    assert_eq!(first.url_prefix, "https://github.com/acme/");
    assert_eq!(
        first.header,
        format!(
            "Authorization: Basic {}",
            STANDARD.encode("x-access-token:ghs_token1")
        )
    );
    {
        let fake = h.fake.lock().unwrap();
        assert_eq!((fake.installation_lookups, fake.tokens_issued), (1, 1));
    }

    // A token about to expire is replaced; the installation id stays cached.
    let h = harness(PullMode::Create, Duration::minutes(2), false).await;
    h.client.http_auth(&repo).await.unwrap();
    h.client.http_auth(&repo).await.unwrap();
    let fake = h.fake.lock().unwrap();
    assert_eq!((fake.installation_lookups, fake.tokens_issued), (1, 2));
}

#[tokio::test]
async fn unmapped_repositories_use_the_fallback_and_host_credentials() {
    let h = harness(PullMode::Create, Duration::hours(1), false).await;
    let opened = h
        .client
        .open_change_request(&request("internal-tool"))
        .await
        .unwrap();
    assert_eq!(opened.id, "fallback");
    assert_eq!(h.fallback.0.lock().unwrap().len(), 1);
    assert_eq!(
        h.client
            .http_auth(&RepoId::new("internal-tool").unwrap())
            .await
            .unwrap(),
        None
    );
    assert_eq!(h.fake.lock().unwrap().tokens_issued, 0);
}

#[tokio::test]
async fn an_existing_pull_request_is_reused() {
    let h = harness(PullMode::AlreadyExists, Duration::hours(1), false).await;
    let req = request("web-app");
    let opened = h.client.open_change_request(&req).await.unwrap();
    assert_eq!(opened.id, "9");
    let fake = h.fake.lock().unwrap();
    let query = &fake.list_queries[0];
    assert_eq!(query["head"], format!("acme:{}", req.branch));
    assert_eq!(query["state"], "open");
}

#[tokio::test]
async fn falls_back_to_a_regular_pull_request_without_draft_support() {
    let h = harness(PullMode::DraftUnsupported, Duration::hours(1), false).await;
    let opened = h
        .client
        .open_change_request(&request("web-app"))
        .await
        .unwrap();
    assert_eq!(opened.id, "17");
    let fake = h.fake.lock().unwrap();
    let drafts: Vec<_> = fake
        .pull_bodies
        .iter()
        .map(|b| b["draft"].clone())
        .collect();
    assert_eq!(drafts, vec![json!(true), json!(false)]);
}

#[tokio::test]
async fn fetches_merged_diffs_within_the_patch_limit() {
    let h = harness(PullMode::Create, Duration::hours(1), false).await;
    let repo = RepoId::new("web-app").unwrap();
    assert_eq!(
        h.client.pull_diff(&repo, 17).await.unwrap().as_deref(),
        Some(DIFF)
    );
    assert_eq!(
        h.client.pull_diff(&repo, 18).await.unwrap(),
        None,
        "too large"
    );
    assert!(h.client.pull_diff(&repo, 99).await.is_err());
}

#[tokio::test]
async fn maps_repositories_both_ways() {
    let h = harness(PullMode::Create, Duration::hours(1), false).await;
    let id = RepoId::new("web-app").unwrap();
    assert_eq!(
        h.client
            .repo_id(&GitHubRepo::parse("Acme/Web-App").unwrap()),
        Some(&id)
    );
    assert_eq!(
        h.client.repo_id(&GitHubRepo::parse("acme/other").unwrap()),
        None
    );
    assert_eq!(
        h.client
            .pull_request_url(h.client.github_repo(&id).unwrap(), 5),
        "https://github.com/acme/web-app/pull/5"
    );
}
