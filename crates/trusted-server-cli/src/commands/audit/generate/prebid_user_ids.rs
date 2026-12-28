//! Prebid User ID module selection for the `ts audit generate` draft config.
//!
//! The audit reads `userSync.userIds` from each initialized Prebid.js global and
//! maps the configured entry names to the module stems `ts prebid client`
//! bundles. A vendor script or an EID source on the page is not proof that a
//! module is configured, so neither is consulted here.
//!
//! Omitting `[integrations.prebid.bundle.modules].user_id` selects the curated
//! default preset, while an empty array selects no User ID modules. The draft
//! therefore writes an array only when the page's configuration was read and
//! named at least one registered module. It never writes an empty array:
//! Prebid.js ignores an empty `userSync.userIds` list, so modules configured by
//! an earlier `setConfig` call keep running.

use std::collections::BTreeSet;

use crate::commands::audit::generate::collector::{PrebidUserIdConfig, PrebidUserIdEvidence};
use crate::error::{CliResult, cli_error};
use crate::prebid_bundle::{PrebidUserIdModuleRegistry, UserIdNameResolution};

use super::sanitized_comment_value;
use super::slot_toml::toml_string;

/// The commented bundle-modules block in the starter config that the draft
/// replaces. Kept verbatim so a change to the example fails a test instead of
/// silently dropping the detected selection.
const EXAMPLE_BUNDLE_MODULES_BLOCK: &str = "\
# [integrations.prebid.bundle.modules]
# bidder = [\"rubiconBidAdapter\"]
# Omit user_id for the curated default preset; use [] to select none.
# user_id = [\"sharedIdSystem\"]
";

/// The audit's conclusion about the page's Prebid User ID modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UserIdModuleDetection {
    /// What the draft config should do with `user_id`.
    pub(super) outcome: UserIdModuleOutcome,
    /// Configured names the registry does not map to exactly one module.
    pub(super) unmapped: Vec<String>,
    /// Problems with individual Prebid globals that did not block the outcome.
    pub(super) notes: Vec<String>,
    /// Whether a selection excludes modules from earlier `setConfig` calls:
    /// every global was read and set `retainConfig: false` with a non-empty
    /// list, so Prebid.js replaced its earlier submodules. Unmapped names can
    /// still name running modules the bundle will not include.
    pub(super) complete: bool,
}

/// What the draft config writes for `[integrations.prebid.bundle.modules].user_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UserIdModuleOutcome {
    /// The page shows no Prebid.js, so there is nothing to report.
    NotApplicable,
    /// Write these sorted, deduplicated stems; never empty.
    Selected(Vec<String>),
    /// Leave `user_id` unset, keeping the curated preset, for this reason.
    Inconclusive(String),
}

impl UserIdModuleDetection {
    fn inconclusive(reason: impl Into<String>) -> Self {
        Self {
            outcome: UserIdModuleOutcome::Inconclusive(reason.into()),
            unmapped: Vec::new(),
            notes: Vec::new(),
            complete: false,
        }
    }

    fn not_applicable() -> Self {
        Self {
            outcome: UserIdModuleOutcome::NotApplicable,
            unmapped: Vec::new(),
            notes: Vec::new(),
            complete: false,
        }
    }

    /// One line for the command summary, or `None` when Prebid is absent.
    pub(super) fn summary(&self) -> Option<String> {
        let mut line = match &self.outcome {
            UserIdModuleOutcome::NotApplicable => return None,
            UserIdModuleOutcome::Selected(stems) => stems.join(", "),
            UserIdModuleOutcome::Inconclusive(reason) => {
                format!("not written, curated preset kept ({reason})")
            }
        };
        if !self.unmapped.is_empty() {
            line.push_str(&format!("; unmapped: {}", self.unmapped.join(", ")));
        }
        // The line is printed with or without a written draft, so it carries
        // the notes itself rather than pointing at the draft's comments.
        for note in &self.notes {
            line.push_str(&format!("; note: {note}"));
        }
        Some(line)
    }
}

/// Maps the collected Prebid configuration to a draft `user_id` selection.
///
/// `page_has_prebid` is the script-evidence detection. It only decides whether
/// a page with no readable Prebid global deserves an inconclusive report; it is
/// never used as evidence that a module is configured.
pub(super) fn detect_user_id_modules(
    evidence: &PrebidUserIdEvidence,
    page_has_prebid: bool,
    registry: &PrebidUserIdModuleRegistry,
) -> UserIdModuleDetection {
    let instances = match evidence {
        PrebidUserIdEvidence::NotCollected if page_has_prebid => {
            return UserIdModuleDetection::inconclusive(
                "the Prebid configuration was not read from the page",
            );
        }
        PrebidUserIdEvidence::NotCollected => return UserIdModuleDetection::not_applicable(),
        PrebidUserIdEvidence::Failed { reason } => {
            return UserIdModuleDetection::inconclusive(reason.clone());
        }
        PrebidUserIdEvidence::Read { instances } => instances,
    };
    if instances.is_empty() {
        return if page_has_prebid {
            UserIdModuleDetection::inconclusive(
                "Prebid.js was detected in page scripts, but no Prebid global was found in \
                 the main frame",
            )
        } else {
            UserIdModuleDetection::not_applicable()
        };
    }

    let mut names: Vec<&str> = Vec::new();
    let mut listed_instances = 0_usize;
    let mut retaining_instances = 0_usize;
    let mut unreported = 0_usize;
    let mut empty_lists = Vec::new();
    let mut problems = Vec::new();
    for instance in instances {
        let global = &instance.global;
        match &instance.config {
            PrebidUserIdConfig::Listed {
                names: instance_names,
                unreported: instance_unreported,
                retain_config,
            } => {
                listed_instances += 1;
                if *retain_config {
                    retaining_instances += 1;
                }
                if instance_names.is_empty() && *instance_unreported == 0 {
                    empty_lists.push(global);
                }
                unreported += instance_unreported;
                for name in instance_names {
                    if !names.contains(&name.as_str()) {
                        names.push(name);
                    }
                }
            }
            PrebidUserIdConfig::NotInitialized => problems.push(format!(
                "`{global}` exists but Prebid.js had not initialized it"
            )),
            PrebidUserIdConfig::Unreadable => {
                problems.push(format!("`{global}.getConfig('userSync')` threw"));
            }
            PrebidUserIdConfig::Absent => problems.push(format!(
                "`{global}` had no userSync.userIds setting when read; it may be set later, \
                 only after consent, or removed by a later setConfig call that kept the \
                 modules running"
            )),
            PrebidUserIdConfig::Malformed => {
                problems.push(format!("`{global}` userSync.userIds is not an array"));
            }
        }
    }
    if unreported > 0 {
        problems.push(format!(
            "{unreported} userSync.userIds entr{} had no readable name",
            if unreported == 1 { "y" } else { "ies" }
        ));
    }

    let mut stems = BTreeSet::new();
    let mut unmapped = Vec::new();
    for name in &names {
        match registry.resolve(name) {
            UserIdNameResolution::Module(stem) => {
                stems.insert(stem);
            }
            UserIdNameResolution::Unknown | UserIdNameResolution::Ambiguous(_) => {
                unmapped.push((*name).to_string());
            }
        }
    }

    let outcome = if !stems.is_empty() {
        UserIdModuleOutcome::Selected(stems.into_iter().collect())
    } else if !names.is_empty() {
        UserIdModuleOutcome::Inconclusive(
            "no configured User ID name maps to a module in the User ID registry".to_string(),
        )
    } else if listed_instances > 0 && problems.is_empty() {
        // Prebid.js returns early from its submodule update when the new list
        // has no entries, so an empty list never removes a running module.
        UserIdModuleOutcome::Inconclusive(
            "the page configured an empty userSync.userIds list; Prebid.js ignores an \
             empty list, so modules configured by an earlier setConfig call keep running"
                .to_string(),
        )
    } else {
        return UserIdModuleDetection {
            outcome: UserIdModuleOutcome::Inconclusive(problems.join("; ")),
            unmapped,
            notes: Vec::new(),
            complete: false,
        };
    };
    // Prebid.js ignores an empty list, so beside another global's names the
    // empty global may still run modules from an earlier setConfig call.
    if !names.is_empty() {
        for global in empty_lists {
            problems.push(format!(
                "`{global}` configured an empty userSync.userIds list, which Prebid.js \
                 ignores, so modules from an earlier setConfig call may still run"
            ));
        }
    }

    let complete = matches!(outcome, UserIdModuleOutcome::Selected(_))
        && problems.is_empty()
        && retaining_instances == 0;
    UserIdModuleDetection {
        outcome,
        unmapped,
        notes: problems,
        complete,
    }
}

/// Writes the detected selection into the draft's bundle-modules block.
///
/// # Errors
///
/// Returns an error when the draft no longer contains the starter config's
/// commented `[integrations.prebid.bundle.modules]` block.
pub(super) fn apply_to_draft(draft: &str, detection: &UserIdModuleDetection) -> CliResult<String> {
    if detection.outcome == UserIdModuleOutcome::NotApplicable {
        return Ok(draft.to_string());
    }
    if draft.matches(EXAMPLE_BUNDLE_MODULES_BLOCK).count() != 1 {
        return cli_error(
            "the starter config no longer has exactly one commented \
             [integrations.prebid.bundle.modules] block to fill",
        );
    }
    Ok(draft.replacen(EXAMPLE_BUNDLE_MODULES_BLOCK, &render_block(detection), 1))
}

fn render_block(detection: &UserIdModuleDetection) -> String {
    let mut block = String::new();
    match &detection.outcome {
        UserIdModuleOutcome::Selected(stems) => {
            block.push_str("[integrations.prebid.bundle.modules]\n");
            block.push_str(
                "# `ts prebid client` requires a non-empty bidder list; add the publisher's\n\
                 # bidder adapter stems.\n\
                 # bidder = [\"rubiconBidAdapter\"]\n",
            );
            block.push_str(
                "# ts audit: mapped from the page's Prebid userSync.userIds configuration.\n",
            );
            if detection.complete {
                block.push_str(
                    "# The page set retainConfig: false, which replaces modules from earlier\n\
                     # setConfig calls when its entries are valid; unmapped names below may\n\
                     # still run unbundled.\n",
                );
            } else {
                block.push_str(
                    "# Modules configured only by an earlier setConfig call are not listed.\n",
                );
            }
            block.push_str("# Delete the line to use the curated preset; use [] to select none.\n");
            let quoted = stems
                .iter()
                .map(|stem| toml_string(stem))
                .collect::<Vec<_>>();
            block.push_str(&format!("user_id = [{}]\n", quoted.join(", ")));
        }
        UserIdModuleOutcome::Inconclusive(reason) => {
            block.push_str(EXAMPLE_BUNDLE_MODULES_BLOCK);
            block.push_str(&format!(
                "# ts audit left user_id unset, so the curated preset applies: {}\n",
                sanitized_comment_value(reason)
            ));
        }
        UserIdModuleOutcome::NotApplicable => return EXAMPLE_BUNDLE_MODULES_BLOCK.to_string(),
    }
    if !detection.unmapped.is_empty() {
        block.push_str(&format!(
            "# ts audit: configured on the page but not in the User ID registry, so not \
             bundled: {}\n",
            sanitized_comment_value(&detection.unmapped.join(", "))
        ));
    }
    for note in &detection.notes {
        block.push_str(&format!("# ts audit: {}\n", sanitized_comment_value(note)));
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::audit::generate::collector::PrebidInstanceUserIds;
    use crate::commands::config::init::EXAMPLE_CONFIG;

    /// The starter config with its placeholder publisher replaced, as the
    /// audit drafts it, so deploy validation can pass.
    fn publisher_draft() -> String {
        EXAMPLE_CONFIG
            .replace("\"example.com\"", "\"publisher.example.com\"")
            .replace("\".example.com\"", "\".publisher.example.com\"")
            .replace(
                "https://origin.example.com",
                "https://origin.publisher.example.com",
            )
            .replace(
                "https://ads.example.com",
                "https://ads.publisher.example.com",
            )
    }

    fn registry() -> PrebidUserIdModuleRegistry {
        PrebidUserIdModuleRegistry::embedded().expect("should parse the embedded registry")
    }

    fn listed(global: &str, names: &[&str], unreported: usize) -> PrebidInstanceUserIds {
        listed_with_retention(global, names, unreported, true)
    }

    fn listed_with_retention(
        global: &str,
        names: &[&str],
        unreported: usize,
        retain_config: bool,
    ) -> PrebidInstanceUserIds {
        PrebidInstanceUserIds {
            global: global.to_string(),
            config: PrebidUserIdConfig::Listed {
                names: names.iter().map(|name| (*name).to_string()).collect(),
                unreported,
                retain_config,
            },
        }
    }

    fn instance(global: &str, config: PrebidUserIdConfig) -> PrebidInstanceUserIds {
        PrebidInstanceUserIds {
            global: global.to_string(),
            config,
        }
    }

    fn read(instances: Vec<PrebidInstanceUserIds>) -> PrebidUserIdEvidence {
        PrebidUserIdEvidence::Read { instances }
    }

    fn detect(evidence: &PrebidUserIdEvidence) -> UserIdModuleDetection {
        detect_user_id_modules(evidence, true, &registry())
    }

    fn user_id_of(draft: &str) -> Option<Vec<String>> {
        let value = toml::from_str::<toml::Value>(draft).expect("draft should parse as TOML");
        value["integrations"]["prebid"]
            .get("bundle")
            .and_then(|bundle| bundle.get("modules"))
            .and_then(|modules| modules.get("user_id"))
            .map(|user_id| {
                user_id
                    .as_array()
                    .expect("user_id should be an array")
                    .iter()
                    .map(|stem| stem.as_str().expect("stem should be a string").to_string())
                    .collect()
            })
    }

    fn assert_draft_loads(draft: &str) {
        let warnings = super::super::validate::check_candidate(draft, draft)
            .expect("draft config should pass source-config validation");
        assert!(
            warnings.is_empty(),
            "draft should pass deploy validation, got {warnings:?}"
        );
    }

    #[test]
    fn known_names_and_aliases_map_to_deduplicated_sorted_stems() {
        let evidence = read(vec![listed(
            "pbjs",
            &["uid2", "sharedId", "pubCommonId"],
            0,
        )]);

        let detection = detect(&evidence);

        assert_eq!(
            detection.outcome,
            UserIdModuleOutcome::Selected(vec![
                "sharedIdSystem".to_string(),
                "uid2IdSystem".to_string()
            ]),
            "sharedId and its pubCommonId alias should collapse to one stem"
        );
        assert!(detection.unmapped.is_empty(), "should map every name");
    }

    #[test]
    fn name_matching_ignores_ascii_case_like_prebid() {
        let detection = detect(&read(vec![listed("pbjs", &["SHAREDID"], 0)]));

        assert_eq!(
            detection.outcome,
            UserIdModuleOutcome::Selected(vec!["sharedIdSystem".to_string()]),
            "should resolve a case variant the way Prebid.js does"
        );
    }

    #[test]
    fn unknown_names_are_reported_beside_mapped_stems() {
        let detection = detect(&read(vec![listed("pbjs", &["sharedId", "exampleId"], 0)]));

        assert_eq!(
            detection.outcome,
            UserIdModuleOutcome::Selected(vec!["sharedIdSystem".to_string()])
        );
        assert_eq!(
            detection.unmapped,
            ["exampleId"],
            "should report the unknown name"
        );
    }

    #[test]
    fn only_unknown_names_keep_the_curated_preset() {
        let detection = detect(&read(vec![listed("pbjs", &["exampleId"], 0)]));

        assert!(
            matches!(detection.outcome, UserIdModuleOutcome::Inconclusive(_)),
            "an empty mapped set must not become an empty user_id array"
        );
        assert_eq!(detection.unmapped, ["exampleId"]);
    }

    #[test]
    fn empty_lists_never_select_no_modules() {
        for retain_config in [true, false] {
            let detection = detect(&read(vec![listed_with_retention(
                "pbjs",
                &[],
                0,
                retain_config,
            )]));

            assert_eq!(
                detection.outcome,
                UserIdModuleOutcome::Inconclusive(
                    "the page configured an empty userSync.userIds list; Prebid.js ignores an \
                     empty list, so modules configured by an earlier setConfig call keep running"
                        .to_string()
                ),
                "Prebid.js ignores an empty list even with retainConfig {retain_config}, so \
                 earlier modules may still run"
            );
            assert!(
                detection.notes.is_empty(),
                "should report the empty list once"
            );
        }
    }

    #[test]
    fn an_empty_list_beside_a_named_list_keeps_the_selection_incomplete() {
        let detection = detect(&read(vec![
            listed_with_retention("pbjs", &[], 0, false),
            listed_with_retention("otherPbjs", &["uid2"], 0, false),
        ]));

        assert_eq!(
            detection.outcome,
            UserIdModuleOutcome::Selected(vec!["uid2IdSystem".to_string()]),
            "should still write the named global's module"
        );
        assert!(
            !detection.complete,
            "an ignored empty list may leave earlier modules running"
        );
        assert_eq!(
            detection.notes,
            [
                "`pbjs` configured an empty userSync.userIds list, which Prebid.js ignores, so \
                 modules from an earlier setConfig call may still run"
            ],
            "should note the empty global"
        );

        let draft = apply_to_draft(&publisher_draft(), &detection).expect("should fill the draft");

        assert!(
            draft
                .contains("# Modules configured only by an earlier setConfig call are not listed."),
            "should not claim that earlier modules were replaced"
        );
        assert!(
            draft.contains("# ts audit: `pbjs` configured an empty userSync.userIds list"),
            "should explain the empty global in the draft"
        );
        assert_draft_loads(&draft);
    }

    #[test]
    fn non_retaining_list_is_complete() {
        let complete = detect(&read(vec![listed_with_retention(
            "pbjs",
            &["sharedId"],
            0,
            false,
        )]));
        let lower_bound = detect(&read(vec![listed("pbjs", &["sharedId"], 0)]));

        assert!(complete.complete, "retainConfig false lists every module");
        assert!(
            !lower_bound.complete,
            "a retaining list may omit earlier modules"
        );
    }

    #[test]
    fn one_unreadable_global_keeps_a_selection_incomplete() {
        let detection = detect(&read(vec![
            listed_with_retention("pbjs", &["sharedId"], 0, false),
            instance("otherPbjs", PrebidUserIdConfig::Absent),
        ]));

        assert_eq!(
            detection.outcome,
            UserIdModuleOutcome::Selected(vec!["sharedIdSystem".to_string()])
        );
        assert!(!detection.complete, "an absent global may run more modules");
    }

    #[test]
    fn unreadable_configurations_are_inconclusive() {
        for config in [
            PrebidUserIdConfig::NotInitialized,
            PrebidUserIdConfig::Unreadable,
            PrebidUserIdConfig::Absent,
            PrebidUserIdConfig::Malformed,
        ] {
            let detection = detect(&read(vec![instance("pbjs", config.clone())]));

            assert!(
                matches!(detection.outcome, UserIdModuleOutcome::Inconclusive(_)),
                "{config:?} should not produce a selection"
            );
        }
    }

    #[test]
    fn nameless_entries_do_not_count_as_an_empty_list() {
        let detection = detect(&read(vec![listed_with_retention("pbjs", &[], 2, false)]));

        assert!(
            matches!(detection.outcome, UserIdModuleOutcome::Inconclusive(_)),
            "entries without readable names are not an explicitly empty list"
        );
    }

    #[test]
    fn an_empty_list_beside_an_unreadable_global_is_inconclusive() {
        let detection = detect(&read(vec![
            listed_with_retention("pbjs", &[], 0, false),
            instance("otherPbjs", PrebidUserIdConfig::NotInitialized),
        ]));

        assert!(
            matches!(detection.outcome, UserIdModuleOutcome::Inconclusive(_)),
            "one unreadable global makes an empty selection unprovable"
        );
    }

    #[test]
    fn names_from_several_globals_are_merged() {
        let detection = detect(&read(vec![
            listed("pbjs", &["sharedId"], 0),
            listed("otherPbjs", &["criteo"], 0),
            instance("thirdPbjs", PrebidUserIdConfig::Absent),
        ]));

        assert_eq!(
            detection.outcome,
            UserIdModuleOutcome::Selected(vec![
                "criteoIdSystem".to_string(),
                "sharedIdSystem".to_string()
            ])
        );
        assert_eq!(detection.notes.len(), 1, "should note the absent global");
    }

    #[test]
    fn unavailable_configuration_is_distinguished_from_no_prebid() {
        let registry = registry();
        let no_globals = read(Vec::new());
        let failed = PrebidUserIdEvidence::Failed {
            reason: "timed out".to_string(),
        };

        assert_eq!(
            detect_user_id_modules(&no_globals, false, &registry).outcome,
            UserIdModuleOutcome::NotApplicable,
            "a page without Prebid has nothing to report"
        );
        assert!(
            matches!(
                detect_user_id_modules(&no_globals, true, &registry).outcome,
                UserIdModuleOutcome::Inconclusive(_)
            ),
            "Prebid script evidence without a readable global is inconclusive"
        );
        assert_eq!(
            detect_user_id_modules(&failed, false, &registry).outcome,
            UserIdModuleOutcome::Inconclusive("timed out".to_string()),
            "a failed read never claims the page has no Prebid"
        );
    }

    #[test]
    fn starter_config_contains_the_bundle_modules_anchor_once() {
        assert_eq!(
            EXAMPLE_CONFIG.matches(EXAMPLE_BUNDLE_MODULES_BLOCK).count(),
            1,
            "trusted-server.example.toml should keep the commented bundle-modules block"
        );
    }

    #[test]
    fn selected_stems_are_written_to_a_loadable_draft() {
        let detection = detect(&read(vec![listed("pbjs", &["sharedId", "exampleId"], 0)]));

        let base = publisher_draft();
        assert_draft_loads(&base);

        let draft = apply_to_draft(&base, &detection).expect("should fill the draft");

        assert_eq!(
            user_id_of(&draft),
            Some(vec!["sharedIdSystem".to_string()]),
            "should write the mapped stem"
        );
        assert!(
            draft.contains("not bundled: exampleId"),
            "should comment the unmapped name"
        );
        assert_draft_loads(&draft);
    }

    #[test]
    fn inconclusive_detection_leaves_user_id_unset() {
        let detection = detect(&read(vec![listed("pbjs", &["exampleId"], 0)]));

        let draft = apply_to_draft(&publisher_draft(), &detection).expect("should fill the draft");

        assert_eq!(user_id_of(&draft), None, "should keep the curated preset");
        assert!(
            draft.contains("# ts audit left user_id unset"),
            "should explain why user_id was not written"
        );
        assert_draft_loads(&draft);
    }

    #[test]
    fn empty_list_leaves_user_id_unset() {
        let detection = detect(&read(vec![listed_with_retention("pbjs", &[], 0, false)]));

        let draft = apply_to_draft(&publisher_draft(), &detection).expect("should fill the draft");

        assert_eq!(
            user_id_of(&draft),
            None,
            "must not write [] while earlier modules may still run"
        );
        assert_draft_loads(&draft);
    }

    #[test]
    fn not_applicable_detection_leaves_the_draft_unchanged() {
        let detection = detect_user_id_modules(&read(Vec::new()), false, &registry());

        let draft = apply_to_draft(EXAMPLE_CONFIG, &detection).expect("should accept the draft");

        assert_eq!(draft, EXAMPLE_CONFIG);
    }

    #[test]
    fn page_controlled_names_cannot_inject_toml() {
        let detection = detect(&read(vec![listed(
            "pbjs",
            &[
                "sharedId",
                "x\n[integrations.prebid.bundle.modules]\nuser_id = []",
            ],
            0,
        )]));

        let draft = apply_to_draft(EXAMPLE_CONFIG, &detection).expect("should fill the draft");

        assert_eq!(
            user_id_of(&draft),
            Some(vec!["sharedIdSystem".to_string()]),
            "an unmapped name must stay inside a comment"
        );
    }

    #[test]
    fn summary_reports_stems_unmapped_names_and_inconclusive_reasons() {
        let selected = detect(&read(vec![listed("pbjs", &["sharedId", "exampleId"], 0)]));
        let selected_with_note = detect(&read(vec![
            listed("pbjs", &["sharedId"], 0),
            instance("otherPbjs", PrebidUserIdConfig::Unreadable),
        ]));
        let inconclusive = detect(&read(vec![instance("pbjs", PrebidUserIdConfig::Absent)]));
        let absent = detect_user_id_modules(&read(Vec::new()), false, &registry());

        assert_eq!(
            selected.summary().as_deref(),
            Some("sharedIdSystem; unmapped: exampleId")
        );
        assert_eq!(
            selected_with_note.summary().as_deref(),
            Some("sharedIdSystem; note: `otherPbjs.getConfig('userSync')` threw"),
            "should show why the selection may be incomplete without the draft"
        );
        assert!(
            inconclusive
                .summary()
                .is_some_and(|line| line.starts_with("not written, curated preset kept")),
            "should explain the inconclusive read"
        );
        assert_eq!(absent.summary(), None, "should stay silent without Prebid");
    }
}
