use std::collections::BTreeSet;
use std::fmt;
use std::io::Write as _;
use std::path::Path;

use error_stack::Report;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use crate::documents::{Role, parse_json, read_bounded};
use crate::error::ReleaseError;

use super::binary::check_bytes;

const ARTIFACT_ID: &str = "SPDXRef-Artifact";
const DOCUMENT_ID: &str = "SPDXRef-DOCUMENT";
const COVERAGE_NAME: &str = "trusted-server:coverage";
const COVERAGE: &str = "Selected Cargo packages plus the installed npm build tree used for this release build. Conservative inventory: components may be removed by linking, tree-shaking or minification. External Prebid is not bundled; its installed package is a build-tree entry only. The inventory does not record dependency relationships. Native C/assembly, system libraries, Rust standard library and compiler runtimes are not completely inventoried. This dependency inventory does not provide complete composition evidence.";

fn invalid(reason: impl fmt::Display) -> Report<ReleaseError> {
    Report::new(ReleaseError::Document).attach(reason.to_string())
}

fn read_json(path: &Path, role: Role) -> Result<Value, Report<ReleaseError>> {
    let input = read_bounded(path, role)?;
    parse_json(&input.bytes, role)
}

fn write_json(
    path: &Path,
    document: &Value,
    role: Role,
    replace: bool,
) -> Result<(), Report<ReleaseError>> {
    let mut bytes = serde_json::to_vec_pretty(document).map_err(invalid)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > role.limit() {
        return Err(invalid("Output exceeds role byte limit"));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = NamedTempFile::new_in(parent).map_err(invalid)?;
    temporary.write_all(&bytes).map_err(invalid)?;
    if replace {
        temporary.persist(path).map_err(invalid)?;
    } else {
        temporary.persist_noclobber(path).map_err(invalid)?;
    }
    Ok(())
}

fn take_array(value: Option<Value>) -> Result<Vec<Value>, Report<ReleaseError>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => Ok(values),
        _ => Err(invalid("Invalid inventory component array")),
    }
}

fn object(value: &mut Value) -> Result<&mut Map<String, Value>, Report<ReleaseError>> {
    value
        .as_object_mut()
        .ok_or_else(|| invalid("Expected a JSON object"))
}

fn rename_references(value: &mut Value, namespace: &str) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                match child {
                    Value::String(reference) if key == "bom-ref" => {
                        let digest = hex::encode(Sha256::digest(reference.as_bytes()));
                        *reference = format!("{namespace}-{digest}");
                    }
                    _ => rename_references(child, namespace),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                rename_references(item, namespace);
            }
        }
        _ => {}
    }
}

fn namespace(bom: &mut Value, prefix: &str) -> Result<(), Report<ReleaseError>> {
    if bom["bomFormat"] != "CycloneDX"
        || bom["specVersion"] != "1.5"
        || !bom["metadata"]["component"]["bom-ref"]
            .as_str()
            .is_some_and(|reference| !reference.is_empty())
    {
        return Err(invalid("Expected CycloneDX 1.5 with a root component"));
    }
    rename_references(bom, prefix);
    Ok(())
}

fn merge_inventories(
    mut cargo: Value,
    mut npm: Value,
    binary_name: &str,
) -> Result<Value, Report<ReleaseError>> {
    namespace(&mut cargo, "cargo")?;
    namespace(&mut npm, "npm")?;
    let mut components = take_array(object(&mut cargo)?.remove("components"))?;
    let metadata = &mut cargo["metadata"];
    let root = object(&mut metadata["component"])?;
    // The nested Cargo root components are listed exactly once, at the top level.
    components.extend(take_array(root.remove("components"))?);
    root.insert("name".to_owned(), json!(binary_name));
    object(metadata)?.insert(
        "properties".to_owned(),
        json!([{"name": COVERAGE_NAME, "value": COVERAGE}]),
    );
    components.push(npm["metadata"]["component"].take());
    components.extend(take_array(object(&mut npm)?.remove("components"))?);
    // SPDX conversion does not retain the CycloneDX dependency relationships.
    Ok(json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": metadata.take(),
        "components": components,
    }))
}

/// Merges the internal build inventories before SPDX conversion.
///
/// # Errors
///
/// Returns an error for unreadable or invalid inputs, unsafe binary bytes,
/// or failure to create a fresh output.
pub(crate) fn merge(
    cargo: &Path,
    npm: &Path,
    binary: &Path,
    output: &Path,
) -> Result<(), Report<ReleaseError>> {
    check_bytes(&read_bounded(binary, Role::Executable)?.bytes)?;
    let binary_name = binary
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("Invalid release binary name"))?;
    let merged = merge_inventories(
        read_json(cargo, Role::Source)?,
        read_json(npm, Role::Source)?,
        binary_name,
    )?;
    write_json(output, &merged, Role::Source, false)
}

fn nonempty_string(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn components(value: &Value) -> Result<&[Value], Report<ReleaseError>> {
    if value.is_null() {
        return Ok(&[]);
    }
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("Invalid inventory component array"))
}

fn package_ids(packages: &[Value]) -> Result<(), Report<ReleaseError>> {
    let mut seen = BTreeSet::new();
    for package in packages {
        let id = package["SPDXID"]
            .as_str()
            .ok_or_else(|| invalid("Invalid SPDX package identifier"))?;
        let valid = id.strip_prefix("SPDXRef-").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        });
        if !valid {
            return Err(invalid("Invalid SPDX package identifier"));
        }
        if !seen.insert(id) {
            return Err(invalid("Duplicate SPDX package identity"));
        }
    }
    Ok(())
}

fn optional_identity(value: &Value) -> Result<Option<&str>, Report<ReleaseError>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok((!text.is_empty()).then_some(text)),
        _ => Err(invalid("Invalid inventory component identity")),
    }
}

fn require_inventory(
    inventory: &[Value],
    packages: &[Value],
    used: &mut [bool],
) -> Result<(), Report<ReleaseError>> {
    for component in inventory {
        let name = nonempty_string(&component["name"])
            .ok_or_else(|| invalid("Invalid inventory component identity"))?;
        let version = optional_identity(&component["version"])?;
        let purl = optional_identity(&component["purl"])?;
        let index = packages
            .iter()
            .zip(used.iter())
            .position(|(package, used)| {
                !used
                    && package["name"] == name
                    && version.is_none_or(|version| package["versionInfo"] == version)
                    && purl.is_none_or(|purl| {
                        package["externalRefs"].as_array().is_some_and(|refs| {
                            refs.iter().any(|reference| {
                                reference["referenceType"] == "purl"
                                    && reference["referenceLocator"] == purl
                            })
                        })
                    })
            })
            .ok_or_else(|| invalid("SPDX lost component identity or PURL"))?;
        used[index] = true;
        require_inventory(components(&component["components"])?, packages, used)?;
    }
    Ok(())
}

fn artifact_package(root: &Value, sha256: &str) -> Result<Value, Report<ReleaseError>> {
    let name =
        nonempty_string(&root["name"]).ok_or_else(|| invalid("Missing inventory root name"))?;
    let external_refs = match nonempty_string(&root["purl"]) {
        Some(purl) => json!([{
            "referenceCategory": "PACKAGE-MANAGER",
            "referenceType": "purl",
            "referenceLocator": purl,
        }]),
        None => json!([]),
    };
    let mut package = json!({
        "SPDXID": ARTIFACT_ID,
        "name": name,
        "downloadLocation": "NOASSERTION",
        "filesAnalyzed": false,
        "licenseConcluded": "NOASSERTION",
        "licenseDeclared": "NOASSERTION",
        "copyrightText": "NOASSERTION",
        "externalRefs": external_refs,
        "checksums": [{"algorithm": "SHA256", "checksumValue": sha256}],
    });
    if let Some(version) = root.get("version") {
        package["versionInfo"] = version.clone();
    }
    Ok(package)
}

fn normalize_creation(
    document: &mut Value,
    inventory: &Value,
    npm_version: &str,
) -> Result<(), Report<ReleaseError>> {
    let coverage = components(&inventory["metadata"]["properties"])?
        .iter()
        .find(|entry| entry["name"] == COVERAGE_NAME)
        .and_then(|entry| nonempty_string(&entry["value"]))
        .ok_or_else(|| invalid("Missing conservative inventory coverage"))?;
    if npm_version.trim().is_empty() {
        return Err(invalid("Missing npm version"));
    }
    if document["creationInfo"].is_null() {
        document["creationInfo"] = json!({});
    }
    let creation = &mut document["creationInfo"];
    if let Some(whole_second) = creation["created"]
        .as_str()
        .and_then(|created| created.strip_suffix('Z'))
        .and_then(|created| created.rsplit_once('.'))
        .filter(|(_, fraction)| {
            !fraction.is_empty() && fraction.bytes().all(|digit| digit.is_ascii_digit())
        })
        .map(|(whole_second, _)| format!("{whole_second}Z"))
    {
        creation["created"] = json!(whole_second);
    }
    let mut creators = take_array(object(creation)?.remove("creators"))?;
    creators.extend([
        json!("Tool: cargo-cyclonedx-0.5.9"),
        json!("Tool: cyclonedx-cli-0.33.1"),
        json!("Tool: trusted-server-phase1"),
    ]);
    let mut unique = Vec::new();
    for creator in creators {
        if !unique.contains(&creator) {
            unique.push(creator);
        }
    }
    unique.push(json!(format!("Tool: npm-{}", npm_version.trim())));
    creation["creators"] = json!(unique);
    creation["comment"] = match nonempty_string(&creation["comment"]) {
        Some(comment) => json!(format!("{comment}\n{coverage}")),
        None => json!(coverage),
    };
    Ok(())
}

fn complete_spdx(
    document: &mut Value,
    inventory: &Value,
    sha256: &str,
    npm_version: &str,
) -> Result<(), Report<ReleaseError>> {
    if document["spdxVersion"] != "SPDX-2.3" || document["SPDXID"] != DOCUMENT_ID {
        return Err(invalid("Expected an SPDX 2.3 document"));
    }
    let packages = document["packages"]
        .as_array_mut()
        .ok_or_else(|| invalid("Missing SPDX package inventory"))?;
    for package in packages.iter_mut() {
        for key in ["licenseDeclared", "licenseConcluded"] {
            if let Some(license) = package[key].as_str() {
                package[key] = json!(license.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
    }
    packages.push(artifact_package(
        &inventory["metadata"]["component"],
        sha256,
    )?);
    package_ids(packages)?;
    let mut used = vec![false; packages.len()];
    require_inventory(components(&inventory["components"])?, packages, &mut used)?;
    document["documentDescribes"] = json!([ARTIFACT_ID]);
    document["relationships"] = json!([{
        "spdxElementId": DOCUMENT_ID,
        "relationshipType": "DESCRIBES",
        "relatedSpdxElement": ARTIFACT_ID,
    }]);
    normalize_creation(document, inventory, npm_version)
}

/// Completes converted SPDX 2.3 and binds it to the final release binary.
///
/// # Errors
///
/// Returns an error for invalid SPDX, missing inventory identities, altered
/// binary bytes, or unsafe input and output files.
pub(crate) fn validate_spdx(
    spdx: &Path,
    binary: &Path,
    inventory: &Path,
    npm_version: &str,
) -> Result<(), Report<ReleaseError>> {
    let mut document = read_json(spdx, Role::Spdx)?;
    let inventory = read_json(inventory, Role::Source)?;
    let binary = read_bounded(binary, Role::Executable)?;
    check_bytes(&binary.bytes)?;
    complete_spdx(&mut document, &inventory, &binary.sha256, npm_version)?;
    write_json(spdx, &document, Role::Spdx, true)
}

#[cfg(test)]
mod tests;
