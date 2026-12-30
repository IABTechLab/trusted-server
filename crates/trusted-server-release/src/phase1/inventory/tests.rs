use std::fs;

use tempfile::tempdir;

use super::*;

fn cyclone(name: &str) -> Value {
    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {"component": {
            "type": "application", "name": name, "version": "1.2.3", "bom-ref": "root",
            "components": [{"type": "library", "name": format!("{name}-nested"), "bom-ref": "nested"}]
        }},
        "components": [{
            "type": "library", "name": format!("{name}-dependency"), "bom-ref": "dependency"
        }],
        "dependencies": [{"ref": "root", "dependsOn": ["dependency"]}],
    })
}

fn fixture() -> (Value, Value) {
    let merged = json!({
        "metadata": {
            "component": {"name": "example.wasm", "version": "1.0.0", "purl": "pkg:cargo/example@1.0.0"},
            "properties": [{"name": COVERAGE_NAME, "value": "Fixture coverage."}]
        },
        "components": [{
            "name": "example-package", "version": "1.0.0", "purl": "pkg:npm/example-package@1.0.0",
            "components": [{"name": "example-nested"}]
        }]
    });
    let spdx = json!({
        "spdxVersion": "SPDX-2.3",
        "SPDXID": DOCUMENT_ID,
        "packages": [{
            "SPDXID": "SPDXRef-Package",
            "name": "example-package",
            "versionInfo": "1.0.0",
            "licenseDeclared": "Apache-2.0  OR  MIT",
            "externalRefs": [{"referenceType": "purl", "referenceLocator": "pkg:npm/example-package@1.0.0"}]
        }, {
            "SPDXID": "SPDXRef-Nested",
            "name": "example-nested",
            "licenseConcluded": "MIT"
        }],
        "creationInfo": {"created": "2026-01-01T12:34:56.9290415Z", "creators": ["Tool: example-converter"]}
    });
    (merged, spdx)
}

#[test]
fn retains_both_inventories_and_namespaces_equal_references() {
    let merged = merge_inventories(cyclone("cargo"), cyclone("npm"), "example.wasm")
        .expect("should merge both independent inventories");
    assert_eq!(merged["metadata"]["component"]["name"], "example.wasm");
    assert_eq!(merged["metadata"]["component"]["version"], "1.2.3");
    assert!(merged["metadata"]["component"].get("components").is_none());
    assert!(merged.get("dependencies").is_none());
    let parts = merged["components"]
        .as_array()
        .expect("should retain both inventories");
    let names: Vec<_> = parts
        .iter()
        .map(|part| part["name"].as_str().expect("should keep names"))
        .collect();
    assert_eq!(
        names,
        ["cargo-dependency", "cargo-nested", "npm", "npm-dependency"]
    );
    assert_eq!(parts[2]["components"][0]["name"], "npm-nested");
    let ids: BTreeSet<_> = parts
        .iter()
        .map(|part| part["bom-ref"].as_str().expect("should namespace the IDs"))
        .collect();
    assert_eq!(ids.len(), parts.len(), "should keep one ID per component");
    assert!(ids.iter().all(|id| {
        id.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }));
    assert_eq!(merged["metadata"]["properties"][0]["value"], COVERAGE);
    let error = merge_inventories(json!({}), cyclone("npm"), "example.wasm")
        .expect_err("should require CycloneDX and its root");
    assert!(format!("{error:?}").contains("CycloneDX"));
}

#[test]
fn completes_spdx_without_changing_inventory_contract() {
    let (inventory, mut spdx) = fixture();
    complete_spdx(&mut spdx, &inventory, "fictional-sha256", "11.0.0")
        .expect("should complete SPDX 2.3");
    assert_eq!(spdx["documentDescribes"], json!([ARTIFACT_ID]));
    assert_eq!(
        spdx["relationships"],
        json!([{
            "spdxElementId": DOCUMENT_ID,
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": ARTIFACT_ID
        }])
    );
    assert_eq!(
        spdx["packages"][2],
        json!({
            "SPDXID": ARTIFACT_ID, "name": "example.wasm", "versionInfo": "1.0.0",
            "downloadLocation": "NOASSERTION", "filesAnalyzed": false,
            "licenseConcluded": "NOASSERTION", "licenseDeclared": "NOASSERTION",
            "copyrightText": "NOASSERTION",
            "externalRefs": [{
                "referenceCategory": "PACKAGE-MANAGER", "referenceType": "purl",
                "referenceLocator": "pkg:cargo/example@1.0.0"
            }],
            "checksums": [{"algorithm": "SHA256", "checksumValue": "fictional-sha256"}]
        })
    );
    assert_eq!(spdx["packages"][0]["licenseDeclared"], "Apache-2.0 OR MIT");
    assert_eq!(spdx["creationInfo"]["comment"], "Fixture coverage.");
    assert_eq!(spdx["creationInfo"]["created"], "2026-01-01T12:34:56Z");
    assert_eq!(
        spdx["creationInfo"]["creators"],
        json!([
            "Tool: example-converter",
            "Tool: cargo-cyclonedx-0.5.9",
            "Tool: cyclonedx-cli-0.33.1",
            "Tool: trusted-server-phase1",
            "Tool: npm-11.0.0",
        ])
    );
    let error = complete_spdx(&mut spdx, &inventory, "fictional-sha256", "11.0.0")
        .expect_err("should refuse to add the artifact twice");
    assert!(format!("{error:?}").contains("Duplicate SPDX package identity"));
}

#[test]
fn rejects_missing_or_duplicate_package_identities_and_lost_coverage() {
    type Mutate = fn(&mut Value, &mut Value);
    let cases: [(&str, Mutate); 11] = [
        ("Duplicate SPDX package identity", |spdx, _| {
            spdx["packages"][1]["SPDXID"] = json!("SPDXRef-Package")
        }),
        ("Invalid SPDX package identifier", |spdx, _| {
            spdx["packages"][0]["SPDXID"] = json!("SPDXRef-/example")
        }),
        ("SPDX lost component identity", |spdx, _| {
            spdx["packages"][0]["name"] = json!("foreign-package")
        }),
        ("SPDX lost component identity", |spdx, _| {
            spdx["packages"][0]["versionInfo"] = json!("2.0.0")
        }),
        ("SPDX lost component identity", |spdx, _| {
            spdx["packages"][0]["externalRefs"] = json!([])
        }),
        ("SPDX lost component identity", |spdx, _| {
            spdx["packages"][1]["name"] = json!("lost-nested")
        }),
        ("SPDX lost component identity", |_, inventory| {
            inventory["components"][0]["components"]
                .as_array_mut()
                .expect("should have nested components")
                .push(json!({"name":"example-nested"}))
        }),
        ("Expected an SPDX 2.3 document", |spdx, _| {
            spdx["spdxVersion"] = json!("SPDX-2.2")
        }),
        ("Expected an SPDX 2.3 document", |spdx, _| {
            spdx["SPDXID"] = json!("SPDXRef-Other")
        }),
        ("Invalid inventory component identity", |_, inventory| {
            inventory["components"][0]["purl"] = json!(12)
        }),
        ("Missing conservative inventory coverage", |_, inventory| {
            inventory["metadata"]["properties"] = json!([])
        }),
    ];
    for (diagnostic, mutate) in cases {
        let (mut inventory, mut spdx) = fixture();
        mutate(&mut spdx, &mut inventory);
        let error = complete_spdx(&mut spdx, &inventory, "fictional-sha256", "11.0.0")
            .expect_err("should reject malformed SPDX or lost inventory");
        assert!(format!("{error:?}").contains(diagnostic), "{error:?}");
    }
}

#[test]
fn validation_rescans_the_actual_binary_and_retains_input_on_rejection() {
    let scratch = tempdir().expect("should create a private fixture directory");
    let binary = scratch.path().join("example.wasm");
    let inventory = scratch.path().join("combined.json");
    let spdx = scratch.path().join("example.spdx.json");
    let (merged, document) = fixture();
    let original = document.to_string();
    fs::write(&inventory, merged.to_string()).expect("should write inventory");
    fs::write(&spdx, &original).expect("should write SPDX");
    fs::write(&binary, b"fictional phase1-permission-policy-canary binary")
        .expect("should write contaminated binary");
    let error =
        validate_spdx(&spdx, &binary, &inventory, "11.0.0").expect_err("should reject the canary");
    assert!(format!("{error:?}").contains("operator configuration"));
    assert_eq!(
        fs::read_to_string(&spdx).expect("should read SPDX input"),
        original
    );
    let actual_bytes = b"fictional clean binary";
    fs::write(&binary, actual_bytes).expect("should write accepted binary");
    validate_spdx(&spdx, &binary, &inventory, "11.0.0")
        .expect("should replace SPDX after validating");
    let completed = read_json(&spdx, Role::Spdx).expect("should read completed SPDX");
    assert_eq!(
        completed["packages"][2]["checksums"][0]["checksumValue"],
        hex::encode(Sha256::digest(actual_bytes)),
    );
}
