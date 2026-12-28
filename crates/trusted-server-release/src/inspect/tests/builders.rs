//! Hand-built Wasm fixtures.

/// Builds a core Wasm module importing `() -> ()` functions.
pub(super) fn wasm_module(imports: &[(&str, &str)]) -> Vec<u8> {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    if imports.is_empty() {
        return out;
    }
    section(&mut out, 1, &[1, 0x60, 0, 0]);
    let mut body = vec![u8::try_from(imports.len()).expect("should fit")];
    for (module, name) in imports {
        name_bytes(&mut body, module);
        name_bytes(&mut body, name);
        body.extend_from_slice(&[0, 0]);
    }
    section(&mut out, 2, &body);
    out
}

/// Appends a section with a single-byte LEB128 length.
pub(super) fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    out.push(u8::try_from(body.len()).expect("should fit one LEB128 byte"));
    out.extend_from_slice(body);
}

fn name_bytes(out: &mut Vec<u8>, text: &str) {
    out.push(u8::try_from(text.len()).expect("should fit one LEB128 byte"));
    out.extend_from_slice(text.as_bytes());
}
