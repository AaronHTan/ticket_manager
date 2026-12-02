//! GitHub connector, acting as a GitHub App.
//!
//! * **Outbound**: [`GitHubClient`] implements
//!   [`CodeHost`](ticket_core::ports::CodeHost) (opens draft pull requests
//!   for pushed ticket branches) and
//!   [`GitCredentials`](ticket_core::ports::GitCredentials) (short-lived
//!   installation tokens for HTTPS clone, fetch and push).
//! * **Inbound**: [`parse_webhook`] turns pull request, review and check
//!   suite deliveries for ticket branches into
//!   [`ChangeRequestEvent`](ticket_core::ChangeRequestEvent)s, and
//!   [`verify_signature`] authenticates them (HMAC-SHA256).
//!
//! The app authenticates with an RS256 JWT signed by its private key,
//! exchanges it for per-installation tokens and caches those until shortly
//! before they expire.

mod client;
mod config;
mod jwt;
mod repo;
mod webhook;

pub use client::GitHubClient;
pub use config::GitHubConfig;
pub use repo::GitHubRepo;
pub use webhook::{EVENT_HEADER, GitHubEvent, SIGNATURE_HEADER, parse_webhook, verify_signature};
