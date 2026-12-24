//! Core WebAssembly inspection for the Fastly Compute artifact.

use error_stack::Report;
use wasmparser::{Parser, Payload, TypeRef, Validator, WasmFeatures};

use super::{Violation, rejected};
use crate::error::ReleaseError;

/// Reviewed import modules of the Fastly Compute host ABI.
///
/// Observed in release builds of `trusted-server-adapter-fastly`: WASI
/// preview 1 plus these `fastly_*` hostcall modules. `EdgeZero` initializes
/// the SDK through `fastly_abi`, and the SDK also uses asynchronous I/O.
/// Adding a module changes the host ABI policy and requires review.
pub(crate) const FASTLY_IMPORT_MODULES: &[&str] = &[
    "fastly_abi",
    "fastly_async_io",
    "fastly_cache",
    "fastly_compute_runtime",
    "fastly_config_store",
    "fastly_erl",
    "fastly_geo",
    "fastly_http_body",
    "fastly_http_cache",
    "fastly_http_downstream",
    "fastly_http_req",
    "fastly_http_resp",
    "fastly_image_optimizer",
    "fastly_kv_store",
    "fastly_log",
    "fastly_purge",
    "fastly_secret_store",
    "wasi_snapshot_preview1",
];

/// Pinned validation feature set: the WebAssembly 2.0 specification.
const FEATURES: WasmFeatures = WasmFeatures::WASM2;

/// Inspects a final Fastly Compute Wasm artifact.
///
/// # Errors
///
/// Returns [`ReleaseError::Inspect`] with a [`Violation`] when the bytes are
/// a component or not a core module ([`Violation::Encoding`]), fail
/// validation under [`WasmFeatures::WASM2`] ([`Violation::Validation`]),
/// or import a non-function item or from a module outside
/// [`FASTLY_IMPORT_MODULES`] ([`Violation::Import`]).
pub(crate) fn inspect_wasm(bytes: &[u8]) -> Result<(), Report<ReleaseError>> {
    if Parser::is_component(bytes) {
        return Err(rejected(
            Violation::Encoding,
            "component, not a core module",
        ));
    }
    if !Parser::is_core_wasm(bytes) {
        return Err(rejected(Violation::Encoding, "missing core module header"));
    }
    Validator::new_with_features(FEATURES)
        .validate_all(bytes)
        .map_err(|error| rejected(Violation::Validation, error))?;
    require_reviewed_imports(bytes)
}

/// Rejects every import that is not a function from [`FASTLY_IMPORT_MODULES`].
fn require_reviewed_imports(bytes: &[u8]) -> Result<(), Report<ReleaseError>> {
    let parse_error = |error| rejected(Violation::Validation, error);
    for payload in Parser::new(0).parse_all(bytes) {
        let Payload::ImportSection(reader) = payload.map_err(parse_error)? else {
            continue;
        };
        for import in reader.into_imports() {
            let import = import.map_err(parse_error)?;
            if !matches!(import.ty, TypeRef::Func(_)) {
                return Err(rejected(
                    Violation::Import,
                    format!("non-function import {}::{}", import.module, import.name),
                ));
            }
            if !FASTLY_IMPORT_MODULES.contains(&import.module) {
                return Err(rejected(
                    Violation::Import,
                    format!("import module {:?}", import.module),
                ));
            }
        }
    }
    Ok(())
}
