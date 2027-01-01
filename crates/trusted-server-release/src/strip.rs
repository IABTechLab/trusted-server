//! Removes DWARF from the linked Fastly module without touching other bytes.

use std::io::Write as _;
use std::path::Path;

use error_stack::Report;
use wasmparser::{Parser, Payload};

use crate::documents::{Role, read_bounded};
use crate::error::ReleaseError;
use crate::inspect::inspect_wasm;
use crate::phase1;

/// Prefix of the custom sections that hold DWARF.
pub(crate) const DEBUG_PREFIX: &str = ".debug_";

fn rejected(message: impl std::fmt::Display) -> Report<ReleaseError> {
    Report::new(ReleaseError::Inspect).attach(message.to_string())
}

/// Copies every section except DWARF, keeping the original section framing.
///
/// Sections are copied with their original length encoding, including
/// non-minimal LEB128, so the result is the linked module minus whole sections.
///
/// # Errors
///
/// Rejects an invalid module or one without debug sections.
pub(crate) fn release_module(linked: &[u8]) -> Result<Vec<u8>, Report<ReleaseError>> {
    inspect_wasm(linked)?;
    let mut kept = Vec::with_capacity(linked.len());
    // Sections are contiguous, so each one starts where the previous one ended.
    let mut start = 0_usize;
    for payload in Parser::new(0).parse_all(linked) {
        let payload = payload.map_err(rejected)?;
        let end = match &payload {
            Payload::Version { range, .. } => range.end,
            other => match other.as_section() {
                Some((_, range)) => range.end,
                None => continue,
            },
        };
        let end = usize::try_from(end).map_err(rejected)?;
        let debug = matches!(
            &payload,
            Payload::CustomSection(section) if section.name().starts_with(DEBUG_PREFIX)
        );
        if !debug {
            kept.extend_from_slice(
                linked
                    .get(start..end)
                    .ok_or_else(|| rejected("Wasm section range is outside the module"))?,
            );
        }
        start = end;
    }
    if start != linked.len() {
        return Err(rejected("Wasm sections do not cover the module"));
    }
    if kept.len() == linked.len() {
        return Err(rejected("linked Wasm has no debug sections to remove"));
    }
    Ok(kept)
}

/// Writes the released module derived from the linked one.
///
/// # Errors
///
/// Rejects planted operator configuration anywhere in the linked module, an
/// invalid module, existing output, or a persistence failure.
pub(crate) fn strip_module(linked: &Path, output: &Path) -> Result<(), Report<ReleaseError>> {
    phase1::check(&[linked.to_path_buf()])?;
    let bytes = release_module(&read_bounded(linked, Role::Executable)?.bytes)?;
    let parent = output
        .parent()
        .ok_or_else(|| rejected("released Wasm needs a parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(rejected)?;
    temporary.write_all(&bytes).map_err(rejected)?;
    temporary.as_file().sync_all().map_err(rejected)?;
    temporary.persist_noclobber(output).map_err(rejected)?;
    if read_bounded(output, Role::Executable)?.bytes != bytes {
        return Err(rejected("released Wasm changed before handoff"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
