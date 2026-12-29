//! Pure inspection of final Fastly Wasm bytes.
mod wasm;
use crate::error::ReleaseError;
use error_stack::Report;
use std::fmt;
pub(crate) use wasm::inspect_wasm;

/// The Wasm inspection rule violated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub(crate) enum Violation {
    #[display("artifact is not a core WebAssembly module")]
    Encoding,
    #[display("core WebAssembly module fails validation")]
    Validation,
    #[display("WebAssembly import is outside the reviewed host ABI")]
    Import,
}

fn rejected(violation: Violation, detail: impl fmt::Display) -> Report<ReleaseError> {
    Report::new(ReleaseError::Inspect)
        .attach(violation)
        .attach(detail.to_string())
}

#[cfg(test)]
mod tests;
