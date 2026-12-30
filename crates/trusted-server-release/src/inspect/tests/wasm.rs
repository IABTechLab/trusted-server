//! Core Wasm inspection tests.

use super::builders::{section, wasm_module};
use super::*;

#[test]
fn reviewed_host_imports_are_accepted() {
    let cases: [(&str, &[(&str, &str)]); 4] = [
        ("import-free", &[]),
        (
            "WASI and downstream request",
            &[
                ("wasi_snapshot_preview1", "fd_write"),
                ("fastly_http_req", "send"),
                ("fastly_http_req", "body_downstream_get"),
            ],
        ),
        (
            "asynchronous I/O",
            &[
                ("fastly_async_io", "is_ready"),
                ("fastly_async_io", "select"),
            ],
        ),
        ("SDK initialization", &[("fastly_abi", "init")]),
    ];
    for (label, imports) in cases {
        let result = inspect_wasm(&wasm_module(imports));
        assert!(
            result.is_ok(),
            "should accept the {label} module: {result:?}"
        );
    }
}

#[test]
fn unknown_import_module_is_rejected() {
    for module in [
        "wasi:http/types@0.3.0",
        "spin:example/key-value",
        "env",
        "fastly_example",
        "fastly_async_io_extra",
        "FASTLY_ASYNC_IO",
        "fastly_async_io/v1",
        "fastly_backend",
        "fastly_abi_extra",
    ] {
        let bytes = wasm_module(&[("wasi_snapshot_preview1", "fd_write"), (module, "call")]);

        assert_eq!(
            violation(inspect_wasm(&bytes)),
            Violation::Import,
            "should reject {module}"
        );
    }
}

#[test]
fn non_function_import_is_rejected() {
    for module in ["fastly_log", "fastly_async_io", "fastly_abi"] {
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        let mut body = vec![1];
        for name in [module, "memory"] {
            body.push(u8::try_from(name.len()).expect("should fit"));
            body.extend_from_slice(name.as_bytes());
        }
        body.extend_from_slice(&[2, 0, 1]);
        section(&mut bytes, 2, &body);

        assert_eq!(
            violation(inspect_wasm(&bytes)),
            Violation::Import,
            "should reject non-function imports from {module}"
        );
    }
}

#[test]
fn component_is_rejected() {
    assert_eq!(
        violation(inspect_wasm(b"\0asm\x0d\0\x01\0")),
        Violation::Encoding,
        "should reject a component before validation"
    );
}

#[test]
fn non_wasm_is_rejected() {
    for bytes in [
        &b""[..],
        b"\0asm",
        b"\0asm\x02\0\0\0",
        b"\x7fELF\x02\x01\x01\0",
    ] {
        assert_eq!(violation(inspect_wasm(bytes)), Violation::Encoding);
    }
}

#[test]
fn invalid_core_module_is_rejected() {
    let mut import_without_type = b"\0asm\x01\0\0\0".to_vec();
    section(&mut import_without_type, 2, &[1, 1, b'a', 1, b'b', 0, 0]);
    let mut unknown_section = b"\0asm\x01\0\0\0".to_vec();
    section(&mut unknown_section, 99, &[0]);

    for bytes in [import_without_type, unknown_section] {
        assert_eq!(violation(inspect_wasm(&bytes)), Violation::Validation);
    }
}

/// Prefix lengths that end on a section boundary and so form a valid module:
/// the bare header and the header plus the type section.
const SECTION_BOUNDARIES: [usize; 2] = [8, 14];

#[test]
fn truncated_modules_are_handled_without_panic() {
    let bytes = wasm_module(&[
        ("fastly_log", "write"),
        ("wasi_snapshot_preview1", "fd_write"),
    ]);

    for length in 0..bytes.len() {
        let truncated = &bytes[..length];
        let result = inspect_wasm(truncated);
        assert!(
            result.is_err() || SECTION_BOUNDARIES.contains(&length),
            "should reject the module truncated to {length} bytes"
        );
    }
}
