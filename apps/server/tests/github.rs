//! The GitHub loop end to end: a ticket is triaged and fixed, the fix is
//! pushed to a real git remote and opened as a draft pull request on a local
//! server that answers like the GitHub API, and a signed `pull_request`
//! webhook for the merge resolves the ticket and teaches the knowledge base.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use chrono::{Duration, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use tempfile::TempDir;
use ticket_client::Client;
use ticket_client::api::{
    HistoricalTicket, ImportHistoryRequest, Severity, SubmitTicketRequest, TicketId, TicketStatus,
};
use ticket_core::{Category, ClientId, ExternalRef, FixResult, Resolution, TicketKind};
use ticket_server::{AppConfig, build, router};
use tokio::net::TcpListener;

const SECRET: &str = "webhook-s3cret";
const BUGGY: &str = "def total(items):\n    return sum(items)\n";
const PATCH: &str = "--- a/cart.py\n+++ b/cart.py\n@@ -1,2 +1,2 @@\n def total(items):\n-    return sum(items)\n+    return sum(items or [])\n";
const MERGED_DIFF: &str = "diff --git a/cart.py b/cart.py\n--- a/cart.py\n+++ b/cart.py\n@@ -1,2 +1,2 @@\n def total(items):\n-    return sum(items)\n+    return sum(items or [])\n";

fn run(cwd: &Path, program: &str, args: &[&str]) {
    let output = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@test")
        .output()
        .unwrap_or_else(|e| panic!("{program} is installed: {e}"));
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A bare remote whose `main` has the buggy cart.
fn remote(dir: &Path) -> String {
    let seed = dir.join("seed");
    std::fs::create_dir(&seed).unwrap();
    run(
        &seed,
        "git",
        &["-c", "init.defaultBranch=main", "init", "--quiet"],
    );
    std::fs::write(seed.join("cart.py"), BUGGY).unwrap();
    run(&seed, "git", &["add", "--all"]);
    run(&seed, "git", &["commit", "--quiet", "-m", "initial"]);
    let remote = dir.join("shop.git").to_str().unwrap().to_owned();
    run(
        dir,
        "git",
        &[
            "init",
            "--quiet",
            "--bare",
            "--initial-branch=main",
            &remote,
        ],
    );
    run(&seed, "git", &["push", "--quiet", &remote, "main"]);
    remote
}

#[derive(Default)]
struct Fake {
    pulls: Vec<Value>,
}

/// Answers the handful of GitHub endpoints the service calls.
async fn fake_github(fake: Arc<Mutex<Fake>>) -> String {
    let app = Router::new()
        .route(
            "/repos/acme/shop/installation",
            get(|| async { Json(json!({ "id": 7 })) }),
        )
        .route(
            "/app/installations/7/access_tokens",
            post(|| async {
                let expires_at = (Utc::now() + Duration::hours(1)).to_rfc3339();
                (
                    StatusCode::CREATED,
                    Json(json!({ "token": "ghs_test", "expires_at": expires_at })),
                )
            }),
        )
        .route(
            "/repos/acme/shop/pulls",
            post(move |Json(body): Json<Value>| async move {
                fake.lock().unwrap().pulls.push(body);
                (
                    StatusCode::CREATED,
                    Json(
                        json!({ "number": 17, "html_url": "https://github.com/acme/shop/pull/17" }),
                    ),
                )
            }),
        )
        .route("/repos/acme/shop/pulls/17", get(|| async { MERGED_DIFF }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct Server {
    _dir: TempDir,
    url: String,
    client: Client,
    fake: Arc<Mutex<Fake>>,
}

async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("app.pem");
    run(
        dir.path(),
        "openssl",
        &[
            "genrsa",
            "-traditional",
            "-out",
            key.to_str().unwrap(),
            "2048",
        ],
    );
    let remote = remote(dir.path());
    let fake = Arc::new(Mutex::new(Fake::default()));
    let api_url = fake_github(Arc::clone(&fake)).await;
    let toml = format!(
        r#"
[server]
auto_triage = false

[database]
url = "memory"

[escalation.intermediate]
name = "L2 Support"

[escalation.default_expert]
name = "Platform On-Call"

[connectors.github]
app_id = 4242
private_key_path = "{key}"
webhook_secret = "{SECRET}"
api_url = "{api_url}"

[git]
cache_dir = "{cache}"
workspace_dir = "{workspaces}"

[repositories.shop]
remote = "{remote}"
components = ["checkout"]
github = "acme/shop"

[fixes]
enabled = true
"#,
        key = key.display(),
        cache = dir.path().join("cache").display(),
        workspaces = dir.path().join("workspaces").display(),
    );
    let config = AppConfig::from_toml(&toml).unwrap();
    let app = build(&config).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(app.state)).await.unwrap() });
    let url = format!("http://{addr}");
    Server {
        _dir: dir,
        client: Client::new(url.clone()).unwrap(),
        url,
        fake,
    }
}

/// Triages and fixes a checkout crash, returning the ticket id.
async fn fixed_ticket(s: &Server) -> TicketId {
    s.client
        .import_history(&ImportHistoryRequest {
            tickets: vec![HistoricalTicket {
                title: "Checkout returns 500 on empty cart".into(),
                description: "Submitting checkout with an empty cart crashes with a 500 error."
                    .into(),
                category: Some(Category::new("billing").unwrap()),
                severity: Severity::High,
                resolution: Resolution {
                    summary: "Guard against an empty cart in cart.total.".into(),
                    automatable: false,
                    resolved_by: None,
                    patch: Some(PATCH.into()),
                },
            }],
        })
        .await
        .unwrap();
    let mut request = SubmitTicketRequest::new(
        ClientId::new("acme").unwrap(),
        "Checkout returns 500 on empty cart again",
        "Submitting checkout with an empty cart crashes with a 500 error.",
    );
    request.kind = TicketKind::Bug;
    request.components = vec!["checkout".into()];
    request.external_ref = Some(ExternalRef::new("jira-acme", "SHOP-40"));
    let id = s.client.submit_ticket(&request).await.unwrap().id;
    s.client.triage_ticket(id).await.unwrap();
    let view = s.client.fix_ticket(id).await.unwrap();
    let Some(FixResult::Proposed { change_request, .. }) = view.fix.map(|f| f.result) else {
        panic!("expected a proposed fix");
    };
    assert_eq!(change_request.id, "17");
    assert_eq!(
        change_request.url.as_deref(),
        Some("https://github.com/acme/shop/pull/17")
    );
    id
}

fn merged_payload(branch: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "action": "closed",
        "number": 17,
        "pull_request": {
            "number": 17,
            "html_url": "https://github.com/acme/shop/pull/17",
            "merged": true,
            "merged_by": { "login": "octo-reviewer" },
            "head": { "ref": branch, "repo": { "id": 1, "full_name": "acme/shop" } },
            "base": { "ref": "main", "repo": { "id": 1, "full_name": "acme/shop" } }
        },
        "repository": { "id": 1, "full_name": "acme/shop" },
        "sender": { "login": "octo-reviewer" }
    }))
    .unwrap()
}

async fn deliver(s: &Server, event: &str, body: &[u8], secret: &str) -> u16 {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    reqwest::Client::new()
        .post(format!("{}/v1/webhooks/github", s.url))
        .header("X-GitHub-Event", event)
        .header(
            "X-Hub-Signature-256",
            format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
        )
        .body(body.to_vec())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn fix_opens_a_draft_pull_request_and_its_merge_resolves_the_ticket() {
    let s = server().await;
    let id = fixed_ticket(&s).await;
    {
        let fake = s.fake.lock().unwrap();
        assert_eq!(fake.pulls.len(), 1);
        assert_eq!(fake.pulls[0]["draft"], true);
        assert_eq!(fake.pulls[0]["head"], format!("ticket/{id}"));
        assert_eq!(fake.pulls[0]["base"], "main");
    }
    let knowledge = s.client.health().await.unwrap().knowledge_entries;

    let body = merged_payload(&format!("ticket/{id}"));
    assert_eq!(deliver(&s, "pull_request", &body, "wrong").await, 401);
    assert_eq!(
        s.client.get_ticket(id).await.unwrap().ticket.status,
        TicketStatus::Forwarded
    );

    assert_eq!(deliver(&s, "pull_request", &body, SECRET).await, 202);
    let view = s.client.get_ticket(id).await.unwrap();
    assert_eq!(view.ticket.status, TicketStatus::Resolved);
    assert_eq!(
        s.client.health().await.unwrap().knowledge_entries,
        knowledge + 1
    );

    // GitHub retries deliveries; a second one changes nothing.
    assert_eq!(deliver(&s, "pull_request", &body, SECRET).await, 200);
    assert_eq!(
        s.client.health().await.unwrap().knowledge_entries,
        knowledge + 1
    );
}

#[tokio::test]
async fn unrelated_deliveries_are_acknowledged_and_ignored() {
    let s = server().await;
    assert_eq!(deliver(&s, "ping", b"{\"zen\":\"x\"}", SECRET).await, 200);
    assert_eq!(deliver(&s, "push", b"{}", SECRET).await, 200);
    let feature = merged_payload("feature/checkout");
    assert_eq!(deliver(&s, "pull_request", &feature, SECRET).await, 200);
    let unknown = merged_payload(&format!("ticket/{}", TicketId::new()));
    assert_eq!(deliver(&s, "pull_request", &unknown, SECRET).await, 200);
    assert_eq!(deliver(&s, "pull_request", b"{bad", SECRET).await, 422);
}

#[tokio::test]
async fn a_bad_github_setup_fails_at_startup() {
    let base = r#"
[database]
url = "memory"
[escalation.intermediate]
name = "L2"
[escalation.default_expert]
name = "Platform"
"#;
    let bad_key = format!(
        "{base}\n[connectors.github]\napp_id = 1\nwebhook_secret = \"x\"\nprivate_key = \"-----BEGIN RSA PRIVATE KEY-----\\nAAAA\\n-----END RSA PRIVATE KEY-----\"\n"
    );
    let err = build(&AppConfig::from_toml(&bad_key).unwrap())
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("private key"), "{err:#}");

    let bad_mapping = format!(
        "{base}\n[repositories.shop]\nremote = \"git@github.com:acme/shop.git\"\ngithub = \"acme/shop/extra\"\n"
    );
    let err = build(&AppConfig::from_toml(&bad_mapping).unwrap())
        .await
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("repositories.shop.github"),
        "{err:#}"
    );
}

#[tokio::test]
async fn the_webhook_is_absent_without_a_github_app() {
    let config = AppConfig::from_toml(
        "[database]\nurl = \"memory\"\n[escalation.intermediate]\nname = \"L2\"\n[escalation.default_expert]\nname = \"P\"\n",
    )
    .unwrap();
    let app = build(&config).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(app.state)).await.unwrap() });
    let status = reqwest::Client::new()
        .post(format!("http://{addr}/v1/webhooks/github"))
        .body("{}")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 404);
}
