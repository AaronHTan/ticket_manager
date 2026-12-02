//! Parsing and authenticating GitHub webhook deliveries.
//!
//! Only pull requests whose head branch is a ticket branch
//! (`ticket/<ticket-id>`) in the same repository are of interest. Pull
//! requests from forks are ignored even if their branch has that name.

use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;
use ticket_core::{BranchName, ChangeRequestEvent, Error, Result, TicketId};

use crate::repo::GitHubRepo;

/// Header carrying the webhook signature, as `sha256=<hex digest>`.
pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// Header naming the event type, such as `pull_request`.
pub const EVENT_HEADER: &str = "x-github-event";

/// Check-suite conclusions reported back to the ticket.
const FAILED_CONCLUSIONS: &[&str] = &["failure", "timed_out", "startup_failure"];

/// What a webhook delivery means for the handler.
#[derive(Debug, Clone, PartialEq)]
pub enum GitHubEvent {
    /// Something happened to a pull request from a ticket branch.
    PullRequest {
        /// Repository the pull request is in.
        repo: GitHubRepo,
        /// Pull request number.
        number: u64,
        /// Web URL, when the payload carries it.
        url: Option<String>,
        /// The ticket, from the head branch.
        ticket: TicketId,
        /// What happened. A `Merged` event never has a patch yet: the diff
        /// is fetched separately.
        event: ChangeRequestEvent,
    },
    /// GitHub's test delivery, sent when the webhook is created.
    Ping,
    /// An event the handler does not act on, with the reason.
    Ignored(String),
}

/// Verifies a `sha256=<hex>` HMAC signature over `body`.
#[must_use]
pub fn verify_signature(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(hex_digest) = header.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Ok(expected) = hex::decode(hex_digest) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

#[derive(Deserialize)]
struct Account {
    login: String,
}

#[derive(Deserialize)]
struct RepoRef {
    id: u64,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct Branch {
    #[serde(rename = "ref")]
    name: String,
    repo: Option<RepoRef>,
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merged_by: Option<Account>,
    head: Branch,
    base: Branch,
}

#[derive(Deserialize)]
struct PullRequestPayload {
    action: String,
    pull_request: Pull,
    repository: Repository,
    #[serde(default)]
    sender: Option<Account>,
}

#[derive(Deserialize)]
struct Review {
    state: String,
    #[serde(default)]
    body: Option<String>,
    user: Account,
}

#[derive(Deserialize)]
struct ReviewPayload {
    action: String,
    review: Review,
    pull_request: Pull,
    repository: Repository,
}

#[derive(Deserialize)]
struct CheckSuite {
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    pull_requests: Vec<Pull>,
}

#[derive(Deserialize)]
struct CheckSuitePayload {
    action: String,
    check_suite: CheckSuite,
    repository: Repository,
}

/// Interprets a delivery of type `event` (the `X-GitHub-Event` header).
pub fn parse_webhook(event: &str, body: &[u8]) -> Result<GitHubEvent> {
    match event {
        "ping" => Ok(GitHubEvent::Ping),
        "pull_request" => {
            let payload: PullRequestPayload = parse(event, body)?;
            if payload.action != "closed" {
                return ignored(format!("pull_request action `{}`", payload.action));
            }
            let pull = payload.pull_request;
            let event = if pull.merged {
                ChangeRequestEvent::Merged {
                    by: pull.merged_by.as_ref().map(|a| a.login.clone()),
                    patch: None,
                }
            } else {
                ChangeRequestEvent::Closed {
                    by: payload.sender.map(|a| a.login),
                }
            };
            pull_request_event(&payload.repository, pull, event)
        }
        "pull_request_review" => {
            let payload: ReviewPayload = parse(event, body)?;
            if payload.action != "submitted" {
                return ignored(format!("pull_request_review action `{}`", payload.action));
            }
            let review = payload.review;
            let approved = match review.state.to_ascii_lowercase().as_str() {
                "approved" => true,
                "changes_requested" => false,
                other => return ignored(format!("review state `{other}`")),
            };
            let event = ChangeRequestEvent::Reviewed {
                by: review.user.login,
                approved,
                comment: review.body.filter(|b| !b.trim().is_empty()),
            };
            pull_request_event(&payload.repository, payload.pull_request, event)
        }
        "check_suite" => {
            let payload: CheckSuitePayload = parse(event, body)?;
            if payload.action != "completed" {
                return ignored(format!("check_suite action `{}`", payload.action));
            }
            let conclusion = payload.check_suite.conclusion.unwrap_or_default();
            if !FAILED_CONCLUSIONS.contains(&conclusion.as_str()) {
                return ignored(format!("check suite concluded `{conclusion}`"));
            }
            let Some(pull) = payload
                .check_suite
                .pull_requests
                .into_iter()
                .find(|p| ticket_branch(p).is_some())
            else {
                return ignored("check suite is not for a ticket pull request".into());
            };
            pull_request_event(
                &payload.repository,
                pull,
                ChangeRequestEvent::ChecksFailed { conclusion },
            )
        }
        other => ignored(format!("event `{other}`")),
    }
}

fn parse<T: serde::de::DeserializeOwned>(event: &str, body: &[u8]) -> Result<T> {
    serde_json::from_slice(body)
        .map_err(|e| Error::Validation(format!("malformed GitHub `{event}` payload: {e}")))
}

fn ignored(reason: String) -> Result<GitHubEvent> {
    Ok(GitHubEvent::Ignored(reason))
}

/// The ticket a pull request's head branch belongs to, if it is a ticket
/// branch in the base repository (not a fork).
fn ticket_branch(pull: &Pull) -> Option<TicketId> {
    let same_repo = matches!(
        (&pull.head.repo, &pull.base.repo),
        (Some(head), Some(base)) if head.id == base.id
    );
    if !same_repo {
        return None;
    }
    BranchName::new(pull.head.name.as_str()).ok()?.ticket_id()
}

fn pull_request_event(
    repository: &Repository,
    pull: Pull,
    event: ChangeRequestEvent,
) -> Result<GitHubEvent> {
    let Some(ticket) = ticket_branch(&pull) else {
        return ignored(format!(
            "pull request #{} is not from a ticket branch in this repository",
            pull.number
        ));
    };
    let repo = GitHubRepo::parse(&repository.full_name)
        .map_err(|_| Error::Validation(format!("bad repository `{}`", repository.full_name)))?;
    Ok(GitHubEvent::PullRequest {
        repo,
        number: pull.number,
        url: pull.html_url,
        ticket,
        event,
    })
}
