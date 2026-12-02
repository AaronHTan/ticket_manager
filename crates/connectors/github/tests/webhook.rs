//! Parses webhook payloads shaped like real GitHub deliveries.

use ticket_core::{ChangeRequestEvent, TicketId};
use ticket_github::{GitHubEvent, GitHubRepo, parse_webhook, verify_signature};

const TICKET: &str = "0193a4b2-7c1e-7d3f-9a50-2b6f1c0d8e11";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn ticket() -> TicketId {
    TICKET.parse().unwrap()
}

#[test]
fn merged_pull_request() {
    let event = parse_webhook("pull_request", &fixture("pull_request_closed_merged.json")).unwrap();
    assert_eq!(
        event,
        GitHubEvent::PullRequest {
            repo: GitHubRepo::parse("acme/web-app").unwrap(),
            number: 17,
            url: Some("https://github.com/acme/web-app/pull/17".into()),
            ticket: ticket(),
            event: ChangeRequestEvent::Merged {
                by: Some("octo-reviewer".into()),
                patch: None,
            },
        }
    );
}

#[test]
fn closed_without_merging() {
    let body = String::from_utf8(fixture("pull_request_closed_merged.json"))
        .unwrap()
        .replace("\"merged\": true", "\"merged\": false");
    let GitHubEvent::PullRequest { event, .. } =
        parse_webhook("pull_request", body.as_bytes()).unwrap()
    else {
        panic!("expected a pull request event");
    };
    assert_eq!(
        event,
        ChangeRequestEvent::Closed {
            by: Some("octo-reviewer".into())
        }
    );
}

#[test]
fn other_pull_request_actions_are_ignored() {
    let body = String::from_utf8(fixture("pull_request_closed_merged.json"))
        .unwrap()
        .replace("\"action\": \"closed\"", "\"action\": \"synchronize\"");
    assert!(matches!(
        parse_webhook("pull_request", body.as_bytes()).unwrap(),
        GitHubEvent::Ignored(_)
    ));
}

#[test]
fn review_requesting_changes() {
    let event = parse_webhook(
        "pull_request_review",
        &fixture("pull_request_review_changes_requested.json"),
    )
    .unwrap();
    let GitHubEvent::PullRequest {
        number,
        ticket: t,
        event,
        ..
    } = event
    else {
        panic!("expected a pull request event");
    };
    assert_eq!((number, t), (17, ticket()));
    assert_eq!(
        event,
        ChangeRequestEvent::Reviewed {
            by: "octo-reviewer".into(),
            approved: false,
            comment: Some("Please add a test for the zero-discount case.".into()),
        }
    );

    let commented = String::from_utf8(fixture("pull_request_review_changes_requested.json"))
        .unwrap()
        .replace("\"changes_requested\"", "\"commented\"");
    assert!(matches!(
        parse_webhook("pull_request_review", commented.as_bytes()).unwrap(),
        GitHubEvent::Ignored(_)
    ));
}

#[test]
fn failed_check_suite() {
    let event = parse_webhook("check_suite", &fixture("check_suite_failed.json")).unwrap();
    let GitHubEvent::PullRequest {
        number, url, event, ..
    } = event
    else {
        panic!("expected a pull request event");
    };
    assert_eq!(number, 17);
    assert_eq!(url, None, "check suites carry no web URL");
    assert_eq!(
        event,
        ChangeRequestEvent::ChecksFailed {
            conclusion: "failure".into()
        }
    );

    let passed = String::from_utf8(fixture("check_suite_failed.json"))
        .unwrap()
        .replace("\"conclusion\": \"failure\"", "\"conclusion\": \"success\"");
    assert!(matches!(
        parse_webhook("check_suite", passed.as_bytes()).unwrap(),
        GitHubEvent::Ignored(_)
    ));
}

#[test]
fn forks_and_other_branches_are_ignored() {
    assert!(matches!(
        parse_webhook("pull_request", &fixture("pull_request_from_fork.json")).unwrap(),
        GitHubEvent::Ignored(_)
    ));
    let feature = String::from_utf8(fixture("pull_request_closed_merged.json"))
        .unwrap()
        .replace(&format!("ticket/{TICKET}"), "feature/checkout");
    assert!(matches!(
        parse_webhook("pull_request", feature.as_bytes()).unwrap(),
        GitHubEvent::Ignored(_)
    ));
}

#[test]
fn ping_unknown_and_malformed_events() {
    assert_eq!(parse_webhook("ping", b"{}").unwrap(), GitHubEvent::Ping);
    assert!(matches!(
        parse_webhook("push", b"{}").unwrap(),
        GitHubEvent::Ignored(_)
    ));
    assert!(parse_webhook("pull_request", b"{not json").is_err());
}

#[test]
fn signatures() {
    use hmac::{Hmac, KeyInit, Mac};
    let body = fixture("pull_request_closed_merged.json");
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"s3cret").unwrap();
    mac.update(&body);
    let header = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    assert!(verify_signature("s3cret", &body, &header));
    assert!(!verify_signature("other", &body, &header));
    assert!(!verify_signature("s3cret", b"tampered", &header));
    assert!(!verify_signature("s3cret", &body, ""));
    assert!(!verify_signature("s3cret", &body, "sha1=abc"));
}
