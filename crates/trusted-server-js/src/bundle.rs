use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use hex::encode;
use sha2::{Digest as _, Sha256};

include!(concat!(env!("OUT_DIR"), "/tsjs_modules.rs"));

/// Return the JS bundle content for a given module ID (e.g., "core", "prebid").
#[must_use]
#[inline]
pub fn module_bundle(id: &str) -> Option<&'static str> {
    module_meta_map().get(id).map(|module| module.bundle)
}

/// Return all available module IDs, in discovery order (core first).
#[must_use]
#[inline]
pub const fn all_module_ids() -> &'static [&'static str] {
    &ALL_MODULE_IDS
}

/// Concatenate core + the requested integration modules into a single JS string.
///
/// Core is always included first regardless of whether it appears in `ids`.
/// Each IIFE is separated by `;\n` for safety.
#[must_use]
#[inline]
pub fn concatenate_modules(ids: &[&str]) -> String {
    let ordered_ids = concatenated_module_ids(ids);
    let mut body = String::new();
    visit_concatenated_module_parts(&ordered_ids, |part| body.push_str(part));
    body
}

/// SHA-256 hash of the concatenated modules, for cache-busting URLs.
///
/// The default bundle and full template fingerprint input have build-time
/// digests. Other ordered selections stream the same bytes as
/// [`concatenate_modules`] into the hash and memoize the result per instance.
#[must_use]
#[inline]
pub fn concatenated_hash(ids: &[&str]) -> String {
    let key = concatenated_module_ids(ids);
    if key == ["core", "creative"] {
        return DEFAULT_HASH.to_owned();
    }
    if key == ALL_MODULE_IDS {
        return ALL_HASH.to_owned();
    }
    if let Some(hash) = lock_concatenated_hash_cache().get(&key).cloned() {
        return hash;
    }

    let hash = hash_concatenated_modules(&key);
    lock_concatenated_hash_cache().insert(key, hash.clone());
    hash
}

/// SHA-256 hash of a single module's content (without prepending core).
///
/// Used for cache-busting URLs of deferred modules served individually.
#[must_use]
#[inline]
pub fn single_module_hash(id: &str) -> Option<&'static str> {
    module_meta_map().get(id).map(|module| module.sha256)
}

fn concatenated_module_ids(ids: &[&str]) -> Vec<&'static str> {
    let map = module_meta_map();
    let mut ordered = Vec::new();

    if let Some(core) = map.get("core") {
        ordered.push(core.id);
    }

    for id in ids {
        if *id == "core" {
            continue;
        }
        if let Some(module) = map.get(*id) {
            ordered.push(module.id);
        }
    }

    ordered
}

fn hash_concatenated_modules(ids: &[&'static str]) -> String {
    #[cfg(test)]
    tests::STREAMING_CALLS.with(|calls| calls.set(calls.get() + 1));
    let mut hasher = Sha256::new();
    visit_concatenated_module_parts(ids, |part| hasher.update(part.as_bytes()));
    encode(hasher.finalize())
}

fn visit_concatenated_module_parts<F>(ids: &[&'static str], mut visit: F)
where
    F: FnMut(&'static str),
{
    let map = module_meta_map();
    let mut first = true;

    for id in ids {
        let Some(module) = map.get(*id) else {
            continue;
        };
        if first {
            first = false;
        } else {
            visit(";\n");
        }
        visit(module.bundle);
    }
}

fn module_meta_map() -> &'static HashMap<&'static str, &'static TsjsModuleMeta> {
    static MAP: OnceLock<HashMap<&'static str, &'static TsjsModuleMeta>> = OnceLock::new();
    MAP.get_or_init(|| {
        TSJS_MODULES
            .iter()
            .map(|module| (module.id, module))
            .collect()
    })
}

fn lock_concatenated_hash_cache() -> MutexGuard<'static, HashMap<Vec<&'static str>, String>> {
    match concatenated_hash_cache().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn concatenated_hash_cache() -> &'static Mutex<HashMap<Vec<&'static str>, String>> {
    static CACHE: OnceLock<Mutex<HashMap<Vec<&'static str>, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static STREAMING_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        encode(Sha256::digest(bytes))
    }

    #[test]
    fn generated_module_ids_and_hashes_match_bundle_table() {
        let from_modules: Vec<&str> = TSJS_MODULES.iter().map(|module| module.id).collect();
        assert_eq!(
            all_module_ids(),
            from_modules.as_slice(),
            "the generated ID list should match the generated module table"
        );

        for id in all_module_ids() {
            let bundle = module_bundle(id).expect("should have module bundle");
            let generated_hash = single_module_hash(id).expect("should have generated hash");

            assert_eq!(
                generated_hash,
                sha256_hex(bundle.as_bytes()),
                "generated hash for module {id} should match included bundle bytes"
            );
        }
    }

    #[test]
    fn common_bundles_skip_runtime_hashing() {
        for ids in [&["creative"][..], all_module_ids()] {
            let key = concatenated_module_ids(ids);
            let expected = hash_concatenated_modules(&key);
            let before = STREAMING_CALLS.get();
            let actual = concatenated_hash(ids);
            assert_eq!(
                STREAMING_CALLS.get(),
                before,
                "should use the precomputed digest for {ids:?}"
            );
            assert_eq!(
                actual, expected,
                "should match the streaming digest for {ids:?}"
            );
            assert!(
                !lock_concatenated_hash_cache().contains_key(&key),
                "should serve {ids:?} without a runtime cache entry"
            );
        }
    }

    #[test]
    fn concatenated_hash_matches_concatenated_bundle_contents() {
        let all = all_module_ids();
        for ids in [
            &[][..],
            &["creative"],
            &["creative", "gpt"],
            &["gpt", "creative"],
            &["creative", "core", "unknown", "creative"],
            all,
        ] {
            let expected = std::iter::once("core")
                .chain(
                    ids.iter()
                        .copied()
                        .filter(|id| !matches!(*id, "core" | "unknown")),
                )
                .map(|id| module_bundle(id).expect("should find known module"))
                .collect::<Vec<_>>()
                .join(";\n");
            assert!(
                concatenate_modules(ids) == expected,
                "should preserve order, duplicates and separators for {ids:?}"
            );
            assert_eq!(
                concatenated_hash(ids),
                sha256_hex(expected.as_bytes()),
                "should hash the expected bundle bytes for {ids:?}"
            );
        }
    }
}
