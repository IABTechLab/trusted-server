// NOTE: This file is also included in build.rs via #[path].
// It must remain self-contained (no `crate::` imports).

//! A wrapper type that redacts sensitive values in [`Debug`] and [`fmt::Display`] output.
//!
//! Use [`Redacted`] for secrets, passwords, API keys, and other sensitive values
//! that must never appear in logs or error messages.

use core::fmt;

use serde::{Deserialize, Serialize};

/// Wraps a value so that [`Debug`] and [`fmt::Display`] print `[REDACTED]`
/// instead of the inner contents.
///
/// Access the real value via [`expose`](Redacted::expose). Callers must
/// never log or display the returned reference.
///
/// # Examples
///
/// ```
/// use trusted_server_core::redacted::Redacted;
///
/// let secret = Redacted::new("my-secret-key".to_string());
/// assert_eq!(format!("{:?}", secret), "[REDACTED]");
/// assert_eq!(secret.expose(), "my-secret-key");
/// ```
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    /// Creates a new [`Redacted`] value.
    #[allow(
        dead_code,
        reason = "used by the library crate but not by build.rs path inclusion"
    )]
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Exposes the inner value for use in operations that need the actual secret.
    ///
    /// Callers should never log or display the returned reference.
    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T: Default> Default for Redacted<T> {
    fn default() -> Self {
        Self(T::default())
    }
}

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl<T> fmt::Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl From<String> for Redacted<String> {
    fn from(value: String) -> Self {
        Self(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_redact_owned_and_nested_secrets() {
        #[derive(Debug)]
        #[allow(
            dead_code,
            reason = "test fixture fields are read only through derived Debug output"
        )]
        struct Config {
            name: String,
            api_key: Redacted<String>,
        }

        let secret = "secret-key-123";
        let config = Config {
            name: "test".to_owned(),
            api_key: Redacted::from(secret.to_owned()),
        };

        assert_eq!(
            format!("{:?}", config.api_key),
            "[REDACTED]",
            "Debug: should redact the secret"
        );
        assert_eq!(
            format!("{}", config.api_key),
            "[REDACTED]",
            "Display: should redact the secret"
        );
        let debug = format!("{config:?}");
        assert!(
            debug.contains("[REDACTED]"),
            "should contain [REDACTED] for the api_key field"
        );
        assert!(
            !debug.contains(secret),
            "should not contain the actual secret"
        );
        assert_eq!(
            config.api_key.expose(),
            secret,
            "should expose the original string unchanged after conversion"
        );
    }

    #[test]
    fn serde_roundtrip() {
        let secret = Redacted::new("serialize-me".to_owned());
        let json = serde_json::to_string(&secret).expect("should serialize");
        assert_eq!(json, "\"serialize-me\"", "should serialize transparently");

        let deserialized: Redacted<String> =
            serde_json::from_str(&json).expect("should deserialize");
        assert_eq!(
            deserialized.expose(),
            "serialize-me",
            "should deserialize transparently"
        );
    }
}
