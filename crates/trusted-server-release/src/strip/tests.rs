use std::fs;

use tempfile::tempdir;

use super::{release_module, strip_module};

const HEADER: &[u8] = b"\0asm\x01\0\0\0";
/// One empty function; the code section length uses two LEB128 bytes.
const CODE: &[u8] = &[1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0, 10, 0x84, 0, 1, 2, 0, 0x0b];

fn custom(name: &str, data: &[u8]) -> Vec<u8> {
    let size = u8::try_from(1 + name.len() + data.len()).expect("should fit one LEB128 byte");
    assert!(size < 0x80, "should fit one LEB128 byte");
    let mut out = vec![
        0,
        size,
        u8::try_from(name.len()).expect("should fit one LEB128 byte"),
    ];
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    out
}

fn linked() -> Vec<u8> {
    [
        HEADER.to_vec(),
        custom(".debug_info", &[b'x'; 96]),
        CODE.to_vec(),
        custom("name", b"\0\x02\x01a"),
        custom(".debug_line", b""),
        custom("other.debug_info", b"keep"),
    ]
    .concat()
}

#[test]
fn removes_only_debug_sections_and_keeps_original_framing() {
    let expected = [
        HEADER.to_vec(),
        CODE.to_vec(),
        custom("name", b"\0\x02\x01a"),
        custom("other.debug_info", b"keep"),
    ]
    .concat();
    let released = release_module(&linked()).expect("should strip a valid module");
    assert_eq!(
        released, expected,
        "should keep code, names and unrelated custom sections byte for byte"
    );
    assert!(
        release_module(&released).is_err(),
        "should reject a module without debug sections"
    );
}

#[test]
fn rejects_truncated_or_malformed_modules() {
    let linked = linked();
    for bytes in [
        linked[..linked.len() - 1].to_vec(),
        [linked.clone(), vec![0, 1, 9]].concat(),
        b"not wasm".to_vec(),
        Vec::new(),
    ] {
        assert!(
            release_module(&bytes).is_err(),
            "should reject an invalid module"
        );
    }
}

#[test]
fn refuses_planted_configuration_in_removed_sections_and_existing_output() {
    let directory = tempdir().expect("should create strip fixture");
    let input = directory.path().join("linked.wasm");
    let output = directory.path().join("released.wasm");
    let contaminated = [
        linked(),
        custom(".debug_str", b"phase1-origin-canary.example.com"),
    ]
    .concat();
    fs::write(&input, contaminated).expect("should write contaminated module");
    let error = strip_module(&input, &output).expect_err("should scan the linked module");
    assert!(
        format!("{error:?}").contains("operator configuration"),
        "should name the planted configuration: {error:?}"
    );
    assert!(!output.exists(), "should not write a rejected module");

    fs::write(&input, linked()).expect("should write linked module");
    strip_module(&input, &output).expect("should write the released module");
    assert_eq!(
        fs::read(&input).expect("should read linked module"),
        linked(),
        "should leave the linked module unchanged"
    );
    assert!(
        strip_module(&input, &output).is_err(),
        "should refuse existing output"
    );
}
