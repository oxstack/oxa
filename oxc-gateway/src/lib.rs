//! Opt-in, engine-independent cloud gateway building blocks.
#![forbid(unsafe_code)]
#[cfg(feature = "anthropic-gateway")]
pub mod gateway;
#[cfg(feature = "anthropic-gateway")]
mod history;
#[cfg(feature = "anthropic-gateway")]
pub mod runtime;
#[cfg(feature = "share")]
pub mod share;

#[cfg(feature = "cloud-only")]
pub mod catalog;
#[cfg(all(feature = "anthropic-client", feature = "ledger"))]
mod catalog_cache;
#[cfg(feature = "anthropic-gateway")]
pub mod catalog_discovery;
#[cfg(feature = "ledger")]
pub mod ledger;
#[cfg(all(feature = "anthropic-client", feature = "ledger"))]
pub mod model_rules;
#[cfg(feature = "ledger")]
pub mod monthly_credit;
#[cfg(feature = "upstream-openai")]
pub mod openai;
#[cfg(all(feature = "anthropic-client", feature = "ledger"))]
pub mod opencode;
#[cfg(feature = "policy")]
pub mod policy;
#[cfg(feature = "pricing")]
pub mod pricing;
#[cfg(all(feature = "anthropic-client", feature = "ledger"))]
pub mod rate_limits;

#[cfg(any(
    feature = "upstream-openai",
    all(feature = "anthropic-client", feature = "ledger")
))]
fn openai_quota_code(code: &str) -> bool {
    matches!(
        code,
        "credit_balance_exhausted"
            | "organization_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_usage_limit_exceeded"
            | "insufficient_quota"
    )
}

#[cfg(feature = "accounting")]
pub mod accounting;
#[cfg(feature = "accounting")]
pub mod billing;
#[cfg(feature = "accounting")]
mod reservations;
#[cfg(feature = "accounting")]
pub mod spend;

#[cfg(feature = "secrets")]
pub mod redaction;
#[cfg(feature = "secrets")]
pub mod secrets;

#[cfg(feature = "upstream-anthropic-request")]
pub mod anthropic_request;
#[cfg(feature = "upstream-anthropic-stream")]
pub mod anthropic_stream;

#[cfg(feature = "anthropic-client")]
pub mod anthropic_client;

#[cfg(all(feature = "anthropic-client", feature = "pricing"))]
pub mod openrouter;
#[cfg(all(feature = "anthropic-client", feature = "pricing"))]
pub mod status;

/// Private, opt-in trusted-terminal diagnostic facts.
#[cfg(all(feature = "anthropic-client", feature = "ledger"))]
pub mod diagnostics;

#[cfg(all(test, any(feature = "upstream-openai", feature = "anthropic-gateway")))]
#[allow(dead_code)]
#[path = "../tests/common/openai.rs"]
pub(crate) mod mock_openai;
