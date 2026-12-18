//! EC-specific consent gating.
//!
//! This module provides the public consent-check API for the EC subsystem.
//! The underlying logic lives in [`crate::consent::allows_ec_creation`]; this
//! wrapper exists so that EC callers can import from `ec::consent` and the
//! eventual migration path (renaming, adding EC-specific conditions) is
//! contained here.

use crate::consent::ConsentContext;

/// Determines whether Edge Cookie creation is permitted based on the
/// user's consent and detected jurisdiction.
///
/// This is the canonical entry point for EC consent checks. It delegates
/// to [`crate::consent::allows_ec_creation`] today but may diverge as
/// EC-specific consent rules evolve.
///
/// See [`crate::consent::allows_ec_creation`] for the full decision matrix.
#[must_use]
pub fn ec_consent_granted(consent_context: &ConsentContext) -> bool {
    crate::consent::allows_ec_creation(consent_context)
}

/// Returns `true` when the request carries an explicit EC withdrawal signal.
///
/// This is intentionally stricter than [`ec_consent_granted`]. A fail-closed
/// result such as unknown jurisdiction or missing consent data must not be
/// treated as an authoritative withdrawal of an already-issued EC.
#[must_use]
pub fn ec_consent_withdrawn(consent_context: &ConsentContext) -> bool {
    crate::consent::has_explicit_ec_withdrawal(consent_context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::jurisdiction::Jurisdiction;

    #[test]
    fn no_signal_policy_distinguishes_minting_from_withdrawal() {
        for (jurisdiction, mint, withdraw) in [
            (Jurisdiction::NonRegulated, true, false),
            (Jurisdiction::Unknown, false, false),
        ] {
            let ctx = ConsentContext {
                jurisdiction,
                ..ConsentContext::default()
            };

            assert_eq!(
                ec_consent_granted(&ctx),
                mint,
                "{}: should decide EC minting",
                ctx.jurisdiction
            );
            assert_eq!(
                ec_consent_withdrawn(&ctx),
                withdraw,
                "{}: should decide explicit withdrawal",
                ctx.jurisdiction
            );
        }
    }
}
