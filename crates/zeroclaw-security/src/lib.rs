//! Security policy, approval, identity, audit, and sandboxing for ZeroClaw.

pub mod approval;
pub mod security;

// Phase 1a owns the catalog. Keep the old module call sites intact while
// the security crate switches to its shared localization implementation.
mod i18n {
    pub use zeroclaw_i18n::{get_required_cli_string, get_required_cli_string_with_args};
}
